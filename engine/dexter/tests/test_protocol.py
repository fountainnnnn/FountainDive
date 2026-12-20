import asyncio
import threading
from contextlib import asynccontextmanager
from io import BytesIO

import msgpack
import pytest
from dexter_model.episode import NativeFrameSpec
from PIL import Image
from vla_protocol import messages as wire
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosedError, InvalidStatus

from fountaindive_dexter.model import Prediction
from fountaindive_dexter.server import serve
from fountaindive_dexter.vision import VisionCache

DISPLAY = {"x": 0, "y": 0, "w": 1920, "h": 1080}
VIEW = {"x": 50, "y": 120, "w": 128, "h": 96}
SID = "windows-1"
ROWS = [[0.2 + i / 10, 0.5, int(i == 1), 0, 0] for i in range(4)]


def jpeg(colour):
    buffer = BytesIO()
    Image.new("RGB", (128, 96), colour).save(buffer, "JPEG")
    return buffer.getvalue()


class MockMotor:
    def __init__(self):
        self.cache = VisionCache(
            NativeFrameSpec(8, 64, 16384, 16, 32), lambda images: images.float().mean()
        )

    def run(self, step):
        vision = self.cache.encode(step.old.jpeg, step.new.jpeg, step.new.state[:2])
        return Prediction(ROWS, wire.StepStatus.COMPLETE, vision.cache)


@asynccontextmanager
async def connection(factory=MockMotor):
    async with asyncio.timeout(6), serve(factory, port=0) as server:
        port = server.sockets[0].getsockname()[1]
        async with connect(f"ws://127.0.0.1:{port}/ws", proxy=None) as ws:
            yield ws


async def send(ws, message_type, **fields):
    await ws.send(msgpack.packb({"type": message_type, **fields}, use_bin_type=True))


async def receive(ws, expected):
    data = await ws.recv()
    assert isinstance(data, bytes)
    wire.decode(data)  # Must also parse with the upstream v106 decoder.
    raw = msgpack.unpackb(data, raw=False)
    assert raw["type"] == expected
    return raw


async def configure(ws, platform="windows"):
    await send(
        ws,
        "config",
        platform=platform,
        protocol_version=106,
        package_version="0.1.0",
        features=[],
    )
    config = await receive(ws, "server_config")
    assert config["protocol_version"] == 106
    assert config["control_hz"] == 30
    assert config["image_schedule"]["request_stride"] == 4
    assert config["image_schedule"]["image_on_every_capture"]


async def begin(ws):
    await send(ws, "view", display=DISPLAY, wanted=VIEW)
    assert (await receive(ws, "view_set"))["capture"] == VIEW
    await send(ws, "warmup", frame=jpeg("red"))
    await receive(ws, "warmup_done")
    await send(ws, "session_begin", session_id=SID)
    assert (await receive(ws, "session_ready"))["session_id"] == SID
    await send(ws, "instruction", session_id=SID, text="Select File", frame_id=0)


async def observe(ws, frame_id, seconds, colour, request=True):
    await send(
        ws,
        "obs",
        frame_id=frame_id,
        t=seconds,
        session_id=SID,
        frame=jpeg(colour),
        request=request,
        state=[0.2, 0.6, 0, 0, 0],
    )
    ack = await receive(ws, "obs_ack")
    assert (ack["session_id"], ack["frame_id"]) == (SID, frame_id)


@pytest.mark.parametrize("platform", ["windows", "linux", "macos"])
def test_binary_v106_round_trip_and_cache_telemetry(platform):
    async def run():
        async with connection() as ws:
            await configure(ws, platform)
            await begin(ws)
            await observe(ws, 7, 0.0, "red", request=False)
            await observe(ws, 13, 0.2, "blue")
            action = await receive(ws, "actions")
            assert action["session_id"] == SID
            assert action["read_frame_id"] == 13
            assert action["first_frame_id"] == 15
            assert action["old_frame_id"] == 7
            assert action["rows"] == ROWS
            assert action["inference_ms"] > 0
            assert action["step_status"] == "complete"
            assert action["cache"] == {
                "frame_misses": 2,
                "frame_hits": 0,
                "global_hit": False,
                "fovea_hit": False,
            }
            await observe(ws, 14, 0.24, "blue")
            hit = await receive(ws, "actions")
            assert hit["cache"] == {
                "frame_misses": 0,
                "frame_hits": 2,
                "global_hit": True,
                "fovea_hit": True,
            }
            await observe(ws, 20, 0.41, "blue")
            changed = await receive(ws, "actions")
            assert changed["old_frame_id"] == 13
            assert not changed["cache"]["global_hit"]
            assert changed["cache"]["fovea_hit"]
            await send(ws, "session_end", session_id=SID)
            assert (await receive(ws, "session_ended"))["session_id"] == SID

    asyncio.run(run())


def test_bad_view_can_be_corrected_and_live_view_cannot_be_overwritten():
    async def run():
        async with connection() as ws:
            await configure(ws)
            for wanted in [
                VIEW | {"w": 0},
                VIEW | {"h": True},
                VIEW | {"x": -1},
                VIEW | {"y": 1080},
                VIEW | {"w": 1921},
                {},
            ]:
                await send(ws, "view", display=DISPLAY, wanted=wanted)
                assert (await receive(ws, "view_refused"))["reason"]
            await begin(ws)
            await send(ws, "view", display=DISPLAY, wanted=DISPLAY)
            assert (await receive(ws, "view_refused"))["reason"]
            await observe(ws, 5, 0.1, "red")
            action = await receive(ws, "actions")
            assert action["read_frame_id"] == action["old_frame_id"] == 5

    asyncio.run(run())


@pytest.mark.parametrize(
    "packet",
    [
        "text",
        b"\xc1",
        msgpack.packb([]),
        msgpack.packb({"type": "config", "protocol_version": 105, "platform": "linux"}),
        msgpack.packb({"type": "config", "protocol_version": 106, "platform": "unknown"}),
    ],
)
def test_only_binary_v106_clients_with_supported_platforms_are_accepted(packet):
    async def run():
        async with connection() as ws:
            await ws.send(packet)
            with pytest.raises(ConnectionClosedError):
                await ws.recv()
            assert ws.close_code == 4400

    asyncio.run(run())


@pytest.mark.parametrize(
    "case", ["no_warmup", "wrong_session", "bad_jpeg", "bad_state", "duplicate"]
)
def test_rejects_invalid_session_or_observation(case):
    async def run():
        async with connection() as ws:
            await configure(ws)
            if case == "no_warmup":
                await send(ws, "session_begin", session_id=SID)
            else:
                await begin(ws)
                if case == "wrong_session":
                    await send(ws, "session_end", session_id="different")
                else:
                    if case == "duplicate":
                        await observe(ws, 8, 0.1, "red", request=False)
                    await send(
                        ws,
                        "obs",
                        frame_id=8,
                        t=0.2,
                        session_id=SID,
                        frame=b"broken" if case == "bad_jpeg" else jpeg("red"),
                        request=True,
                        state=[1, 2] if case == "bad_state" else [0] * 5,
                    )
            with pytest.raises(ConnectionClosedError):
                await ws.recv()
            assert ws.close_code == 4400

    asyncio.run(run())


def test_health_probe_and_ws_route():
    async def run():
        async with serve(MockMotor, port=0) as server:
            port = server.sockets[0].getsockname()[1]
            reader, writer = await asyncio.open_connection("127.0.0.1", port)
            writer.write(
                b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            await writer.drain()
            data = await asyncio.wait_for(reader.read(), 3)
            writer.close()
            await writer.wait_closed()
            assert data.startswith(b"HTTP/1.1 200") and data.endswith(b"ok\n")
            with pytest.raises(InvalidStatus) as err:
                await connect(f"ws://127.0.0.1:{port}/wrong", proxy=None)
            assert err.value.response.status_code == 404

    asyncio.run(run())


def test_acks_continue_during_inference_and_ended_session_cannot_publish():
    entered = threading.Event()
    release = threading.Event()

    class SlowMotor(MockMotor):
        def run(self, step):
            if step.new.frame_id == 8:
                entered.set()
                assert release.wait(4)
            return super().run(step)

    async def run():
        async with connection(SlowMotor) as ws:
            await configure(ws)
            await begin(ws)
            await observe(ws, 8, 0, "red")
            try:
                assert await asyncio.to_thread(entered.wait, 2)
                await observe(ws, 9, 0.1, "blue")
                await send(ws, "session_end", session_id=SID)
                await receive(ws, "session_ended")
                await send(ws, "session_begin", session_id=SID)
                await receive(ws, "session_ready")
            finally:
                release.set()
            await send(ws, "instruction", session_id=SID, text="New action", frame_id=0)
            await observe(ws, 1, 0, "red")
            action = await receive(ws, "actions")
            assert action["read_frame_id"] == 1
            assert not action["cache"]["global_hit"]

    asyncio.run(run())


def test_instruction_switch_takes_effect_at_its_frame_and_echoes_observation_id():
    seen = []

    class RecordingMotor(MockMotor):
        def run(self, step):
            seen.append(step.instruction)
            return super().run(step)

    async def run():
        async with connection(RecordingMotor) as ws:
            await configure(ws)
            await begin(ws)
            await send(ws, "instruction", session_id=SID, text="Open menu", frame_id=10)
            for i in (9, 10):
                await send(
                    ws,
                    "obs",
                    frame_id=i,
                    observation_id=9000 + i,
                    t=i / 30,
                    session_id=SID,
                    frame=jpeg("blue"),
                    request=True,
                    state=[0] * 5,
                )
                ack = await receive(ws, "obs_ack")
                action = await receive(ws, "actions")
                assert action["read_frame_id"] == i
                assert ack["observation_id"] == action["observation_id"] == 9000 + i
            assert seen[-2:] == ["Select File", "Open menu"]

    asyncio.run(run())


def test_backpressure_keeps_capture_history_and_discards_superseded_work():
    entered = threading.Event()
    release = threading.Event()
    seen = []

    class SlowMotor(MockMotor):
        def run(self, step):
            seen.append(step.new.frame_id)
            if step.new.frame_id == 1:
                entered.set()
                assert release.wait(4)
            return super().run(step)

    async def run():
        async with connection(SlowMotor) as ws:
            await configure(ws)
            await begin(ws)
            await observe(ws, 1, 0, "red")
            try:
                assert await asyncio.to_thread(entered.wait, 2)
                await send(ws, "instruction", session_id=SID, text="Move", frame_id=2)
                await observe(ws, 2, 0.10, "blue")
                await observe(ws, 3, 0.15, "green")
                await observe(ws, 4, 0.30, "white")
            finally:
                release.set()
            action = await receive(ws, "actions")
            assert (action["old_frame_id"], action["read_frame_id"]) == (2, 4)
            assert seen == [0, 1, 4]  # warmup, interrupted forward, newest request

    asyncio.run(run())


@pytest.mark.parametrize("failure", ["warmup", "row_count", "nonfinite"])
def test_invalid_model_output_fails_closed_without_actions(failure):
    class BrokenMotor(MockMotor):
        def run(self, step):
            if failure == "warmup":
                raise ValueError("diagnostic")
            pred = super().run(step)
            if step.new.frame_id == 0:
                return pred
            bad = ROWS[:3] if failure == "row_count" else [[0] * 4 + [float("nan")]] * 4
            return Prediction(bad, pred.status, pred.cache)

    async def run():
        async with connection(BrokenMotor) as ws:
            await configure(ws)
            with pytest.raises(ConnectionClosedError):
                await begin(ws)
                await observe(ws, 2, 0.1, "blue")
                await ws.recv()
            assert ws.close_code == 1011
            assert "diagnostic" not in ws.close_reason

    asyncio.run(run())
