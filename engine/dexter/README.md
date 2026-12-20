# FountainDive Dexter worker

Run from `engine/dexter`. This Conda environment uses Python 3.13 and pins
the [Dexter model and protocol packages](https://github.com/Steelman-Labs/dexter/tree/959f53a545d23359ad28ee374ba9b7fcd1718692)
to one Apache-2.0 revision.

```sh
conda create -y -p "$PWD/.venv" python=3.13
.venv/bin/python -m pip install -r requirements.txt
.venv/bin/python -m pip check
CUDA_VISIBLE_DEVICES="" HF_HUB_OFFLINE=1 .venv/bin/pytest -q
```

The default tests run offline on CPU. They use loopback WebSockets and a seeded
miniature policy to compare cached vision tokens, status and four action
rows with the upstream uncached forward pass.

## Live run

Use a complete local [Dexter-1-0.8B snapshot](https://huggingface.co/SteelmanLabs/Dexter-1-0.8B/tree/145b45ae6225c1623f0da38c93705b7cb0a6a4c6)
containing `pretrained_model/` and `processor/`. Start only when the GPU is
free and VLX is stopped. Use Ctrl+C to release the model before switching workers.

```sh
.venv/bin/python -m fountaindive_dexter --model-dir /path/to/Dexter-1-0.8B --device cuda:0
curl -fsS http://127.0.0.1:8765/healthz
```

The optional `--compile-vision` switch uses
`torch.compile(backend="cudagraphs", fullgraph=True, dynamic=False)` for
fixed-size vision blocks. CUDA graphs replay the native kernels. On the
RTX 4090 with Torch 2.10, Inductor's `reduce-overhead` mode changed BF16
results starting at the first vision LayerNorm. Warm up the target capture
size before collecting timings. The worker stages host tensors in pinned
memory for non-blocking CUDA transfers.

## Opt-in GPU tests

Use a free GPU and port 8765. Run these commands from `engine/dexter` before
starting VLX. The first command fills the Hugging Face cache. The tests use
that revision offline and run each CUDA check in its own subprocess.

```sh
.venv/bin/hf download SteelmanLabs/Dexter-1-0.8B --revision 145b45ae6225c1623f0da38c93705b7cb0a6a4c6
FOUNTAINDIVE_RUN_GPU_TESTS=1 .venv/bin/pytest -m gpu -q -s
nvidia-smi --query-compute-apps=pid,process_name,used_gpu_memory --format=csv
```

The parity check compares the compiled worker against the upstream uncached
policy, including a change to the older frame. Absolute tolerance is 0.001
with zero relative tolerance. The WebSocket test uses the two Pluma screenshots
in `../vlx/tests/fixtures/`, converted to JPEG at quality 90. It warms up once
and logs 30 sessions. Each session measures a cold pair, an exact hit and a
different historical frame with an unchanged current image. The printed
latencies come from the worker. Model loading and warmup are separate.

### RTX 4090 verification

One run with Torch 2.10.0+cu128 and the pinned model used 1280 × 800
captures. The 30 sessions yielded 30 samples per condition. P95 uses the
nearest rank. These timings describe this replay on a desktop GPU.

| Step | Frame hits / misses | Global hit | Fovea hit | Median ms | P95 ms |
| --- | --- | --- | --- | ---: | ---: |
| Cold | 0 / 2 | No | No | 72.562 | 74.000 |
| Exact repeat | 2 / 0 | Yes | Yes | 43.451 | 44.858 |
| Older frame changed | 2 / 0 | No | Yes | 45.922 | 47.216 |

The single warmup took 2,502 ms with the compiler cache populated. Maximum
absolute error was 0 for both sets of global tokens, the 441 fovea tokens
and the cold and cached action rows. At 20 ms sampling intervals,
`nvidia-smi` reported peaks of 3,078 MiB for the server process and
3,108 MiB for the separate process comparing with the uncached policy.

## Binary WebSocket contract

Connect to `ws://127.0.0.1:8765/ws`. Each binary message contains one MessagePack
map with a string `type`. Use bin values for JPEG bytes. The worker never
injects pointer input itself.

| Client message | Fields | Worker response |
| --- | --- | --- |
| `config` | `protocol_version=106`, `platform` (`linux`, `macos`, `windows`), `package_version`, `features=[]` | `server_config` with `control_hz=30`, play settings and image schedule |
| `view` | `display` and `wanted` rectangles in pixels, each with `x,y,w,h` | `view_set.capture` or `view_refused.reason` |
| `warmup` | `frame` matching the accepted capture size | `warmup_done` after a probe forward |
| `session_begin` | `session_id` | `session_ready` |
| `instruction` | `session_id`, `text`, first applicable `frame_id` | Takes effect on the specified frame |
| `obs` | `session_id`, increasing `frame_id`, monotonic `t` in seconds, `frame`, `state=[x,y,left,right,scroll]`, boolean `request`, optional integer `observation_id` | `obs_ack` for each capture, then `actions` for inference requests |
| `session_end` | `session_id` | `session_ended` and suppression of late results |

Use normalized pointer coordinates and numeric button values. Send a JPEG
on every capture, including those with `request=false`. A view must lie
inside its display and fit 8192 × 4320 pixels by area with aspect ratio at
most 200. A refused view can be corrected on the same socket. Change views
between sessions and repeat warmup. Invalid packets or session transitions
close with 4400. Model failures close with 1011.

The receiver continues collecting history while the model runs. Under load
the newest queued request replaces older waiting requests. `actions` echoes
`session_id` and `observation_id` (defaults to `frame_id`), identifies
`old_frame_id` and `read_frame_id`, and reports `step_status` as `none`,
`complete` or `impossible`. Its four `rows` have the same shape as `state`.
`first_frame_id = read_frame_id + 2`. For zero-based row `i`, schedule the
row at `(first_frame_id + i - read_frame_id) / control_hz` seconds after
the observation was captured.

## Exact cache semantics

```mermaid
flowchart LR
  obs["Timestamped captures"] --> ring["60-row history"]
  ring --> frames["Decode and resize by JPEG digest"]
  frames --> pair["Global ViT by ordered old and new digests"]
  frames --> crop["Fovea ViT by crop pixel digest"]
  pair --> prefix["Fresh prefix and action heads"]
  crop --> prefix
  ring --> state["Mouse states and timestamps"]
  state --> prefix
  task["Instruction and current crop position"] --> prefix
  prefix --> rows["Four timed rows"]
```

Select the last capture at or before `t - 200 ms`. If the session has
insufficient history, repeat the newest image. Temporal patches span both
frames. Changing either byte digest or the order invalidates the global
embedding. Identical fovea pixels reuse the crop embedding at the current
location. Text, history and Gated-DeltaNet prefill run afresh with
`use_cache=False`. Each session starts with empty caches, including after warmup.

`actions.inference_ms` measures elapsed wall time through preprocessing,
vision, prediction and host readback. The per-step `cache` map reports
`frame_hits`, `frame_misses`, `global_hit` and `fovea_hit`. A repeated
image can give one frame hit even on a cold first step. Group vision timings
by the two embedding flags so partial hits stay distinguishable.
