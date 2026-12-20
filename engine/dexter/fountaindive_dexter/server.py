"""One loopback v106 motor stream, with capture independent of inference."""

import asyncio
import logging
from collections import deque
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from contextlib import asynccontextmanager, suppress
from dataclasses import asdict, dataclass, field
from enum import StrEnum
from http import HTTPStatus
from time import perf_counter_ns
from typing import Protocol

import msgpack
from dexter_server.config import MAX_MESSAGE_BYTES, MODEL_NAME, PLAY_NUMBERS, PROBE_INSTRUCTION
from dexter_server.session import read_jpeg_hw
from vla_protocol import messages as wire
from websockets.asyncio.server import ServerConnection
from websockets.asyncio.server import serve as listen
from websockets.exceptions import ConnectionClosed

from .capture import Capture, CaptureRing, Step
from .model import ACTION_OFFSET, CHUNK_SIZE, CONTROL_HZ, Prediction


class Platform(StrEnum):
    LINUX = "linux"
    MACOS = "macos"
    WINDOWS = "windows"


class Motor(Protocol):
    def run(self, step: Step) -> Prediction: ...


CONFIG = wire.ServerConfigMessage(
    control_hz=CONTROL_HZ,
    image_schedule=wire.ImageSchedule(CHUNK_SIZE, 1, 1, image_on_every_capture=True),
    play=PLAY_NUMBERS,
    combine=wire.CombineRule(wire.CombineRuleName.PLAY_STEPS, {}),
    model=MODEL_NAME,
    protocol_version=106,
)


@dataclass
class Session:
    id: str
    motor: Motor
    history: CaptureRing = field(default_factory=CaptureRing)
    instructions: deque[wire.InstructionMessage] = field(default_factory=deque)
    pending: Step | None = None

    def instruct(self, message: wire.InstructionMessage) -> None:
        if self.instructions and message.frame_id < self.instructions[-1].frame_id:
            raise ValueError("Out-of-order instruction")
        self.instructions.append(message)

    def observe(self, frame: Capture, request: bool) -> None:
        if not self.instructions or frame.frame_id < self.instructions[0].frame_id:
            raise ValueError("Observation needs an instruction")
        self.history.append(frame)
        while len(self.instructions) > 1 and self.instructions[1].frame_id <= frame.frame_id:
            self.instructions.popleft()
            self.pending = None
        if request:
            # Bound latency under load by retaining only the newest pending request.
            self.pending = self.history.snapshot(self.instructions[0].text)


def configure(raw: dict) -> None:
    if raw.get("type") != "config" or wire.read_int(raw, "protocol_version") != 106:
        raise ValueError("Expected v106 config")
    Platform(wire.read_str(raw, "platform"))
    if "features" in raw:
        wire.read_features(raw, "features")
    if "package_version" in raw:
        wire.read_str(raw, "package_version")


class Connection:
    def __init__(self, ws: ServerConnection, factory: Callable[[], Motor], executor):
        self.ws = ws
        self.factory = factory
        self.executor = executor
        self.view: wire.Rect | None = None
        self.warmed = False
        self.session: Session | None = None
        self.output: asyncio.Task | None = None

    async def send(self, kind: str, **fields) -> None:
        await self.ws.send(msgpack.packb({"type": kind, **fields}, use_bin_type=True))

    async def run(self) -> None:
        try:
            configure(wire.unpack(await self.ws.recv()))
            await self.send("server_config", **CONFIG.to_map())
            async for payload in self.ws:
                await self.dispatch(wire.unpack(payload))
        except ConnectionClosed:
            pass
        except (ValueError, TypeError, KeyError):
            await self.ws.close(wire.CLOSE_REFUSED, "Invalid v106 message or session state")
        finally:
            await self.end()

    async def end(self) -> None:
        self.session = None
        if self.output:
            self.output.cancel()
            with suppress(asyncio.CancelledError, ConnectionClosed):
                await self.output
            self.output = None

    def check_frame(self, jpeg: bytes | None) -> None:
        if self.view is None or not jpeg or read_jpeg_hw(jpeg) != (self.view.h, self.view.w):
            raise ValueError("JPEG does not match the negotiated view")

    async def set_view(self, raw: dict) -> None:
        if self.session is not None:
            await self.send("view_refused", reason="End the session before changing views")
            return
        self.view = None
        self.warmed = False
        try:
            view = wire.ViewMessage.from_map(raw)
        except ValueError:
            await self.send(
                "view_refused", reason="Expected positive display and wanted rectangles"
            )
            return
        d, w = view.display, view.wanted
        if not (d.x <= w.x <= d.x + d.w - w.w and d.y <= w.y <= d.y + d.h - w.h):
            await self.send("view_refused", reason="Requested capture lies outside the display")
            return
        if w.w * w.h > 8192 * 4320 or max(w.w, w.h) > 200 * min(w.w, w.h):
            await self.send("view_refused", reason="Unsupported capture size or aspect ratio")
            return
        self.view = w
        await self.send("view_set", capture=w.to_map())

    async def dispatch(self, raw: dict) -> None:
        kind = raw.get("type")
        if kind == "keepalive":
            return
        if kind == "view":
            await self.set_view(raw)
            return
        if kind == "warmup" and not self.session:
            jpeg = wire.WarmupMessage.from_map(raw).jpeg
            self.check_frame(jpeg)
            probe = CaptureRing()
            probe.append(Capture(0, 0, jpeg, (0.5, 0.5, 0, 0, 0)))
            if not await self.infer(self.factory(), probe.snapshot(PROBE_INSTRUCTION), "probe"):
                return
            self.warmed = True
            await self.send("warmup_done")
            return

        sid = wire.validate_session_id(wire.read_str(raw, "session_id"))
        if kind == "session_begin" and self.warmed and self.session is None:
            self.session = Session(sid, self.factory())
            await self.send("session_ready", session_id=sid)
            return
        session = self.session
        if not session or session.id != sid:
            raise ValueError("Inactive session")
        if kind == "session_end":
            await self.end()
            await self.send("session_ended", session_id=sid)
        elif kind == "instruction":
            session.instruct(wire.InstructionMessage.from_map(raw))
        elif kind == "obs":
            obs = wire.ObsMessage.from_map(raw)
            self.check_frame(obs.jpeg)
            oid = (
                wire.read_int(raw, "observation_id")
                if "observation_id" in raw
                else obs.frame_id
            )
            session.observe(Capture(obs.frame_id, obs.t, obs.jpeg, obs.state, oid), obs.request)
            await self.send(
                "obs_ack", session_id=sid, frame_id=obs.frame_id, observation_id=oid
            )
            if obs.request and (self.output is None or self.output.done()):
                self.output = asyncio.create_task(self.predict(session))
        else:
            raise ValueError("Unexpected message")

    async def infer(self, motor: Motor, step: Step, sid: str) -> dict | None:
        started = perf_counter_ns()
        try:
            result = await asyncio.get_running_loop().run_in_executor(
                self.executor, motor.run, step
            )
            elapsed = (perf_counter_ns() - started) / 1_000_000
            if len(result.rows) != CHUNK_SIZE:
                raise ValueError("Expected four action rows")
            fields = dict(
                session_id=sid,
                rows=result.rows,
                first_frame_id=step.new.frame_id + ACTION_OFFSET,
                read_frame_id=step.new.frame_id,
                old_frame_id=step.old.frame_id,
                observation_id=step.new.observation_id,
                inference_ms=elapsed,
                step_status=result.status.value,
                cache=asdict(result.cache),
            )
            wire.ActionsMessage.from_map(fields)
            return fields
        except Exception:
            logging.exception("Dexter forward failed")
            await self.ws.close(wire.CLOSE_MODEL_FAILED, "Inference failed")
            return None

    async def predict(self, session: Session) -> None:
        while session.pending is not None:
            step, session.pending = session.pending, None
            instruction = session.instructions[0]
            fields = await self.infer(session.motor, step, session.id)
            if fields is None:
                return
            if session.instructions[0] is instruction:
                await self.send("actions", **fields)


def route(ws, request):
    if request.path == "/healthz":
        return ws.respond(HTTPStatus.OK, "ok\n")
    if request.path != "/ws":
        return ws.respond(HTTPStatus.NOT_FOUND, "Expected /ws\n")


@asynccontextmanager
async def serve(factory: Callable[[], Motor], port: int = 8765):
    with ThreadPoolExecutor(max_workers=1, thread_name_prefix="dexter") as executor:

        async def handle(ws):
            await Connection(ws, factory, executor).run()

        async with listen(
            handle,
            "127.0.0.1",
            port,
            process_request=route,
            compression=None,
            max_size=MAX_MESSAGE_BYTES,
        ) as server:
            yield server
