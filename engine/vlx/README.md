# FountainDive SystemOne worker

Run from `engine/vlx`. This Python 3.12 environment has its own Transformers
and flash-linear-attention versions. Keep it separate from Dexter.

```sh
/usr/bin/python3.12 -m venv .venv
.venv/bin/python -m pip install -r requirements.txt
.venv/bin/python -m pip check
CUDA_VISIBLE_DEVICES="" HF_HUB_OFFLINE=1 .venv/bin/pytest -q
```

The CPU tests inject a deterministic `decide(record)` backend into
`fountaindive_vlx.create_app`. They exercise FastAPI over HTTPX's ASGI transport
without importing the checkpoint runtime or loading weights.

On Linux x86-64 the requirements pin the upstream causal-conv1d 1.7.0
wheel for CPython 3.12, CUDA 12 and Torch 2.10 with the C++11 ABI. Without
this extension the model uses the reference PyTorch convolution.

## Live run

Use a trusted, complete local
[VLX-Decide-1.0-2B snapshot](https://huggingface.co/omlab/VLX-Decide-1.0-2B/tree/722d3d681936bdd8c662fde74d673a9407034d73).
The loader runs the snapshot's custom Python code with `trust_remote_code=True`
and asks the runtime for full weight verification. The HTTP listener starts
after model loading. During live GPU verification, stop Dexter first and
reserve the GPU for this worker alone.

```sh
.venv/bin/python -m fountaindive_vlx --model-dir /path/to/VLX-Decide-1.0-2B --device cuda:0
curl -fsS http://127.0.0.1:8000/healthz
```

## Opt-in GPU tests

Run from `engine/vlx` with port 8000 free. Confirm Dexter has exited and
released its GPU memory before starting this suite. The CLI below downloads
the exact snapshot into the Hugging Face cache. The tests load it offline.

```sh
.venv/bin/hf download omlab/VLX-Decide-1.0-2B --revision 722d3d681936bdd8c662fde74d673a9407034d73
nvidia-smi --query-compute-apps=pid,process_name,used_gpu_memory --format=csv
FOUNTAINDIVE_RUN_GPU_TESTS=1 .venv/bin/pytest -m gpu -q -s
nvidia-smi --query-compute-apps=pid,process_name,used_gpu_memory --format=csv
```

The tests start the production HTTP process and send real Pluma screenshots
from an isolated 1280 × 800 Xvfb desktop. `tests/fixtures/replace-open.png`
shows the Replace dialog over a sample document. `replace-closed.png` shows
the same document after Escape. The negative control repeats the first
image. A third check asks for a subsequent Select All operation that has
yet to happen. The test interprets each probability at a 0.5 threshold.
It records the first request separately and reports the median of the
next five calls per scenario.

### RTX 4090 verification

With Torch 2.10.0+cu128 and causal-conv1d 1.7.0, the first
`/v1/systemone` request took 25,463.52 ms with empty Triton, Inductor
and CUDA kernel caches. A separate run with populated caches took
993.65 ms for its first request. The 20 ms `nvidia-smi` samples peaked at
5,866 MiB for the server process in the cold run.

| Scenario | Final effect | Final stop | Warm median ms |
| --- | ---: | ---: | ---: |
| Replace closed | 0.998787 | 0.996870 | 400.117 |
| Replace still open | 0.001438 | 0.001396 | 394.702 |
| Replace closed, Select All pending | 0.998419 | 0.331254 | 402.719 |

All six labels matched across the three scenarios and their repetitions.
This checks the two questions on a single document and dialog.

## Contract

`GET /healthz` returns `{"status":"ok"}`. Send JSON to `POST /v1/systemone`.
The following example builds an actual request from two local screenshots.

```sh
.venv/bin/python - <<'PY'
from base64 import b64encode
from pathlib import Path
import httpx

def png(path):
    return "data:image/png;base64," + b64encode(Path(path).read_bytes()).decode()

response = httpx.post("http://127.0.0.1:8000/v1/systemone", json={
    "state": {"goal": "Open the Downloads folder"},
    "before": png("before.png"),
    "after": png("after.png"),
    "questions": {
        "effect": {"noul": "Did the folder change to Downloads?"},
        "stop": {"noul": "Is the requested folder open?"},
    },
}, timeout=30)
response.raise_for_status()
print(response.json())
PY
```

`state` accepts text or a JSON object. The worker also accepts the native
`images: [before, after]` field and `{"type":"noul","instructions":"…"}`
questions. Supply exactly two PNG, JPEG or WebP data URLs. Each image is
limited to 32 MiB of base64 and 8192 × 4320 pixels by area. The service
passes two decoded RGB images in order and both questions in one model call.

`answers.effect.noul` and `answers.stop.noul` are probabilities in [0, 1].
`usage.latency_ms` measures image decoding, waiting for the shared model
and inference. The caller chooses verdict thresholds. Invalid inputs return
422, invalid model answers return 502 and model execution failures return 503.
