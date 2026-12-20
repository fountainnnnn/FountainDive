import os

import pytest

_devices = os.environ.get("CUDA_VISIBLE_DEVICES", "0")
os.environ["CUDA_VISIBLE_DEVICES"] = ""
os.environ["HF_HUB_OFFLINE"] = "1"


@pytest.fixture(scope="module")
def gpu_env():
    if os.environ.get("FOUNTAINDIVE_RUN_GPU_TESTS") != "1":
        pytest.skip("Set FOUNTAINDIVE_RUN_GPU_TESTS=1 for live CUDA checks")
    return {**os.environ, "CUDA_VISIBLE_DEVICES": _devices}
