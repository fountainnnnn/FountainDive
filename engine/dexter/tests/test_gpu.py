"""Live CUDA checks. No model or CUDA initialization in the pytest process."""

import signal
import subprocess
import sys
import time
from http.client import HTTPConnection
from pathlib import Path
from statistics import median

import msgpack
import pytest
from PIL import Image
from vla_protocol import messages as wire
from websockets.sync.client import connect

ROOT = Path(__file__).resolve().parents[1]
SCREENS = ROOT.parent / "vlx" / "tests" / "fixtures"


@pytest.fixture(scope="module")
def model_dir(gpu_env):
    from huggingface_hub import snapshot_download

    return snapshot_download(
        "SteelmanLabs/Dexter-1-0.8B",
        revision="145b45ae6225c1623f0da38c93705b7cb0a6a4c6",
        local_files_only=True,
    )


@pytest.fixture
def captures(tmp_path):
    paths = []
    for state in ("closed", "open"):
        jpeg = tmp_path / f"{state}.jpg"
        with Image.open(SCREENS / f"replace-{state}.png") as image:
            image.convert("RGB").save(jpeg, quality=90)
        paths.append(jpeg)
    return paths


@pytest.mark.gpu
def test_compiled_cuda_parity(gpu_env, model_dir, captures):
    subprocess.run(
        [sys.executable, "tests/cuda_parity.py", model_dir, *captures],
        cwd=ROOT,
        env=gpu_env | {"PYTHONPATH": str(ROOT)},
        check=True,
        timeout=600,
    )


@pytest.fixture
def worker(gpu_env, model_dir):
    cmd = [
        sys.executable,
        "-m",
        "fountaindive_dexter",
        "--model-dir",
        model_dir,
        "--device",
        "cuda:0",
        "--compile-vision",
    ]
    with subprocess.Popen(cmd, cwd=ROOT, env=gpu_env) as process:
        try:
            deadline = time.monotonic() + 180
            while True:
                assert process.poll() is None, "Dexter exited during startup"
                client = HTTPConnection("127.0.0.1", 8765, timeout=2)
                try:
                    client.request("GET", "/healthz")
                    assert client.getresponse().read() == b"ok\n"
                    break
                except ConnectionRefusedError:
                    assert time.monotonic() < deadline, "Dexter startup timed out"
                    time.sleep(0.1)
                finally:
                    client.close()
            print("Dexter CUDA worker PID", process.pid)
            with connect("ws://127.0.0.1:8765/ws", proxy=None) as socket:
                yield socket
        finally:
            process.send_signal(signal.SIGINT)
            assert process.wait(timeout=60) == 0


def exchange(socket, kind, expected, **fields):
    socket.send(msgpack.packb({"type": kind, **fields}, use_bin_type=True))
    reply = msgpack.unpackb(socket.recv(timeout=360), raw=False)
    assert reply["type"] == expected
    return reply


def burst(socket, session, old, new):
    sid = f"gpu-{session}"
    exchange(socket, "session_begin", "session_ready", session_id=sid)
    socket.send(wire.encode(wire.InstructionMessage(sid, "Click Close", 0)))
    timings = []
    for i in range(13):
        request = i in (6, 7, 12)
        oid = 100 * session + i
        ack = exchange(
            socket,
            "obs",
            "obs_ack",
            session_id=sid,
            frame_id=i,
            observation_id=oid,
            t=i / 30,
            frame=old if i < 6 else new,
            state=[0.36, 0.76, 0, 0, 0],
            request=request,
        )
        assert (ack["frame_id"], ack["observation_id"]) == (i, oid)
        if not request:
            continue
        data = msgpack.unpackb(socket.recv(timeout=360), raw=False)
        assert data["type"] == "actions" and data["observation_id"] == oid
        result = wire.ActionsMessage.from_map(data)
        assert result.session_id == sid and len(result.rows) == 4
        assert result.step_status is not None and result.inference_ms > 0
        assert (data["old_frame_id"], result.read_frame_id, result.first_frame_id) == (
            i - 6,
            i,
            i + 2,
        )
        assert data["cache"] == {
            "frame_hits": 0 if i == 6 else 2,
            "frame_misses": 2 if i == 6 else 0,
            "global_hit": i == 7,
            "fovea_hit": i != 6,
        }
        timings.append(result.inference_ms)
        print(sid, i, result.step_status.value, result.inference_ms, "ms", data["cache"])
    assert exchange(socket, "session_end", "session_ended", session_id=sid)["session_id"] == sid
    return timings


@pytest.mark.gpu
def test_live_cuda_websocket(worker, captures):
    old, new = (path.read_bytes() for path in captures)
    cfg = exchange(
        worker,
        "config",
        "server_config",
        platform="linux",
        package_version="0.1.0",
        protocol_version=106,
        features=[],
    )
    assert cfg["protocol_version"] == 106 and cfg["control_hz"] == 30
    with Image.open(captures[0]) as image:
        rect = dict(x=0, y=0, w=image.width, h=image.height)
    assert exchange(worker, "view", "view_set", display=rect, wanted=rect)["capture"] == rect
    started = time.monotonic()
    exchange(worker, "warmup", "warmup_done", frame=new)
    print("Warmup wall ms", (time.monotonic() - started) * 1000)
    samples = [burst(worker, i, old, new) for i in range(30)]
    medians = [median(group) for group in zip(*samples, strict=True)]
    print("Median inference_ms (cold, hit, old swapped)", medians)
