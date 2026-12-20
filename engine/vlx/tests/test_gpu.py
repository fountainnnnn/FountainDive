"""Live VLX-Decide HTTP verification on a controlled desktop transition."""

import signal
import subprocess
import sys
import time
from base64 import b64encode
from pathlib import Path
from statistics import median

import httpx
import pytest

ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture(scope="module")
def worker(gpu_env):
    from huggingface_hub import snapshot_download

    model = snapshot_download(
        "omlab/VLX-Decide-1.0-2B",
        revision="722d3d681936bdd8c662fde74d673a9407034d73",
        local_files_only=True,
    )
    cmd = [sys.executable, "-m", "fountaindive_vlx", "--model-dir", model, "--device", "cuda:0"]
    with (
        subprocess.Popen(cmd, cwd=ROOT, env=gpu_env) as process,
        httpx.Client(base_url="http://127.0.0.1:8000", trust_env=False, timeout=360) as client,
    ):
        try:
            deadline = time.monotonic() + 180
            while True:
                assert process.poll() is None, "VLX exited during startup"
                try:
                    health = client.get("/healthz", timeout=2)
                    assert health.status_code == 200 and health.json()["status"] == "ok"
                    break
                except httpx.ConnectError:
                    assert time.monotonic() < deadline, "VLX startup timed out"
                    time.sleep(0.1)
            print("VLX CUDA worker PID", process.pid)
            yield client
        finally:
            process.send_signal(signal.SIGINT)
            assert process.wait(timeout=60) == 0


def screenshot(state):
    png = ROOT / "tests" / "fixtures" / f"replace-{state}.png"
    return "data:image/png;base64," + b64encode(png.read_bytes()).decode("ascii")


@pytest.mark.gpu
@pytest.mark.parametrize(
    ("after", "select_all", "expected"),
    [
        ("closed", False, (True, True)),
        ("open", False, (False, False)),
        ("closed", True, (True, False)),
    ],
)
def test_live_dialog_verification(worker, after, select_all, expected):
    goal = "Close the Replace dialog to return to editing Project notes.txt."
    stop = (
        "In the second screenshot, is the editor unobstructed with no Replace dialog visible?"
    )
    if select_all:
        goal = "Close the Replace dialog and then select all text in Project notes.txt."
        stop = "In the second screenshot, is all document text selected (highlighted)?"
    payload = {
        "state": {
            "goal": goal,
            "screenshots": "The first image is before the action, the second is after.",
        },
        "before": screenshot("open"),
        "after": screenshot(after),
        "questions": {
            "effect": {"noul": "Did the Replace dialog disappear between the two screenshots?"},
            "stop": {"noul": stop},
        },
    }
    timings = []
    for _ in range(6):
        response = worker.post("/v1/systemone", json=payload)
        response.raise_for_status()
        body = response.json()
        timings.append(body["usage"]["latency_ms"])
        assert timings[-1] > 0
        for name, label in zip(("effect", "stop"), expected, strict=True):
            probability = body["answers"][name]["noul"]
            assert 0 <= probability <= 1
            assert (probability >= 0.5) == label, (name, body)
    print(
        goal,
        after,
        body["answers"],
        "latency_ms",
        timings,
        "warm median ms",
        median(timings[1:]),
    )
