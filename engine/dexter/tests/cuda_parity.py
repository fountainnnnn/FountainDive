"""CUDA-only child of test_gpu. Compare the worker with Dexter's native, uncached policy."""

import sys
from pathlib import Path

import numpy as np
import torch
from dexter_model.episode import decode_jpeg_chw, format_task_prompt
from dexter_model.inference import move_to_device
from dexter_server.session import decide_step_status

from fountaindive_dexter.capture import Capture, CaptureRing
from fountaindive_dexter.model import load_engine


@torch.inference_mode()
def verify(checkpoint: Path, old: bytes, new: bytes):
    factory = load_engine(checkpoint, "cuda:0", compile_vision=True)
    engine = factory()
    backend = engine.backend
    assert engine.device.type == "cuda"
    ring = CaptureRing()
    for i in range(60):
        ring.append(Capture(i, i / 30, old if i < 54 else new, (0.36, 0.76, 0.0, 0.0, 0.0)))
    step = ring.snapshot("Click Close")
    assert step.old.jpeg == old and step.new.jpeg == new

    # Independent from the worker's resize, crop, prefix assembly and compiled block.
    decoded = [decode_jpeg_chw(old), decode_jpeg_chw(new)]
    height, width = decoded[1].shape[-2:]
    batch = backend.prepare_batch(
        [decoded],
        [[torch.tensor(state) for state in step.states]],
        [format_task_prompt(step.instruction, "pc", width, height)],
        obs_times_B=[list(step.times)],
    )
    native = {k: move_to_device(v, engine.device) for k, v in batch.batch.items()}
    policy = backend.policy
    encode = policy.model.vlm_with_expert.embed_images_native
    with torch.autocast("cuda", torch.bfloat16):
        pixels = policy.prepare_images(native)
        frames = encode(pixels)[0]
        swapped_frames = encode([pixels[0][-1:].repeat(2, 1, 1, 1)])[0]
        fovea = encode(policy.prepare_fovea_native(native))[0]
        # Exercise replay after graph warmup, with different inputs and fresh caches.
        for image in (old, new):
            factory().cache.encode(image, image, step.new.state[:2])
    rows, _, _, _, status = backend.run_prepared(batch)
    cold = engine.run(step)
    hit = engine.run(step)
    assert not cold.cache.global_hit and not cold.cache.fovea_hit
    assert hit.cache.global_hit and hit.cache.fovea_hit
    assert cold.status == hit.status == decide_step_status(tuple(status[0]))
    with torch.autocast("cuda", torch.bfloat16):
        swapped = engine.cache.encode(new, new, step.new.state[:2])
        cached = engine.cache.encode(old, new, step.new.state[:2])
    assert not swapped.cache.global_hit and swapped.cache.fovea_hit
    assert cached.cache.global_hit and cached.cache.fovea_hit
    assert not torch.equal(swapped.frames, cached.frames)
    assert cached.frames.is_cuda and cached.fovea.is_cuda
    assert cached.fovea.shape[1] == 441
    errors = {
        "global": (cached.frames.float() - frames.float()).abs().max().item(),
        "changed_pair": (swapped.frames.float() - swapped_frames.float()).abs().max().item(),
        "fovea": (cached.fovea.float() - fovea.float()).abs().max().item(),
        "cold_rows": float(np.max(np.abs(np.asarray(cold.rows) - rows[0]))),
        "hit_rows": float(np.max(np.abs(np.asarray(hit.rows) - rows[0]))),
    }
    print("CUDA maximum absolute differences", errors, "changed old frame", swapped.cache)
    assert all(error <= 1e-3 for error in errors.values())


if __name__ == "__main__":
    verify(Path(sys.argv[1]), Path(sys.argv[2]).read_bytes(), Path(sys.argv[3]).read_bytes())
