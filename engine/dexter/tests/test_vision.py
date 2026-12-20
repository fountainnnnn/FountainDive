from io import BytesIO

import torch
from dexter_model.episode import NativeFrameSpec, decode_jpeg_chw
from PIL import Image

from fountaindive_dexter.vision import VisionCache, stage, vision_block

SPEC = NativeFrameSpec(
    factor=8, min_pixels=64, max_pixels=4096, fovea_crop_px=16, fovea_render_px=32
)


def jpeg(colour):
    out = BytesIO()
    Image.new("RGB", (64, 32), colour).save(out, "JPEG", quality=95)
    return out.getvalue()


def temporal_encoder(images):
    assert images.device.type == "cpu"
    pixels = images.float() / 255
    if len(pixels) == 1:
        return pixels.mean((-1, -2))
    old, new = pixels
    # Non-separable, order-sensitive temporal mixing.
    return (old * new + 2 * old - new).mean((-1, -2))


def test_ordered_pair_hit_matches_uncached_mixed_tokens():
    cache = VisionCache(SPEC, temporal_encoder)
    a, b = jpeg("#e83030"), jpeg("#3268ae")
    reference = temporal_encoder(torch.stack([decode_jpeg_chw(a), decode_jpeg_chw(b)]))
    cold = cache.encode(a, b, (0.5, 0.5))
    hit = cache.encode(a, b, (0.5, 0.5))
    assert not cold.cache.global_hit
    assert cold.cache.frame_misses == 2
    assert hit.cache.global_hit and hit.cache.fovea_hit
    assert hit.cache.frame_hits == 2
    assert torch.max(torch.abs(hit.frames - reference)).item() <= 1e-3
    assert torch.equal(cold.frames, hit.frames)
    assert torch.equal(cold.fovea, hit.fovea)


def test_same_new_frame_with_changed_history_and_reversed_pairs_miss_global_cache():
    encodes = []

    def encoder(images):
        encodes.append(len(images))
        return temporal_encoder(images)

    cache = VisionCache(SPEC, encoder)
    a, b, c = jpeg("red"), jpeg("blue"), jpeg("green")
    first = cache.encode(a, b, (0.5, 0.5))
    changed = cache.encode(c, b, (0.5, 0.5))
    reverse = cache.encode(b, a, (0.5, 0.5))
    replay = cache.encode(a, b, (0.5, 0.5))
    assert not changed.cache.global_hit
    assert changed.cache.fovea_hit and changed.cache.frame_hits == 1
    assert not reverse.cache.global_hit
    assert replay.cache.global_hit
    assert not torch.equal(changed.frames, first.frames)
    assert not torch.equal(reverse.frames, first.frames)
    assert encodes == [2, 1, 2, 2, 1]
    for old, new, result in [(c, b, changed), (b, a, reverse), (a, b, replay)]:
        reference = temporal_encoder(torch.stack([decode_jpeg_chw(old), decode_jpeg_chw(new)]))
        torch.testing.assert_close(result.frames, reference, atol=1e-3, rtol=0)


def test_crop_cache_tracks_pixels_but_always_refreshes_position():
    image = Image.new("RGB", (64, 32), "white")
    image.paste("black", (32, 0, 64, 32))
    buf = BytesIO()
    image.save(buf, "JPEG")
    data = buf.getvalue()
    cache = VisionCache(SPEC, temporal_encoder)
    left = cache.encode(data, data, (0.125, 0.5))
    moved = cache.encode(data, data, (0.25, 0.5))
    right = cache.encode(data, data, (0.75, 0.5))
    assert left.cache.frame_hits == left.cache.frame_misses == 1
    assert moved.cache.global_hit and moved.cache.fovea_hit
    assert not torch.equal(left.box, moved.box)
    assert torch.equal(left.fovea, moved.fovea)
    assert right.cache.global_hit and not right.cache.fovea_hit
    assert not torch.equal(right.fovea, moved.fovea)


def test_distinct_jpeg_bytes_with_identical_pixels_miss_pair_but_hit_crop():
    cache = VisionCache(SPEC, temporal_encoder)
    frame = jpeg("yellow")
    cache.encode(frame, frame, (0.5, 0.5))
    padded = cache.encode(frame, frame + b"\0", (0.5, 0.5))
    assert not padded.cache.global_hit
    assert padded.cache.frame_misses == 1
    assert padded.cache.fovea_hit


def test_evicted_entries_recompute_the_same_result():
    cache = VisionCache(SPEC, temporal_encoder)
    a, b = jpeg("white"), jpeg("black")
    first = cache.encode(a, b, (0.4, 0.7))
    for i in range(1, 12):
        newer = jpeg((i * 18, 128, 0))
        cache.encode(newer, newer, (0.3, 0.5))
    replay = cache.encode(a, b, (0.4, 0.7))
    assert replay.cache.frame_misses == 2
    assert not replay.cache.global_hit and not replay.cache.fovea_hit
    assert torch.equal(first.frames, replay.frames)
    assert torch.equal(first.fovea, replay.fovea)


def test_cpu_staging_and_eager_encoder_never_use_cuda():
    tensor = torch.ones(2, 3, 32, 32)
    block = vision_block(temporal_encoder, compile_vision=False)
    result = block(stage(tensor, torch.device("cpu")))
    assert torch.equal(result, temporal_encoder(tensor))
    assert not torch.cuda.is_initialized()


def test_compiled_replay_cannot_overwrite_cached_tokens(monkeypatch):
    scratch = torch.zeros(1)

    def mock_compile(block, *, backend, fullgraph, dynamic):
        assert backend == "cudagraphs"
        assert fullgraph and not dynamic
        return lambda x: scratch.copy_(block(x))

    monkeypatch.setattr(torch, "compile", mock_compile)
    compiled = vision_block(torch.sum, compile_vision=True)
    first = compiled(torch.tensor([1, 2]))
    second = compiled(torch.tensor([3, 4]))
    assert (first.item(), second.item()) == (3, 7)


def test_pinned_transfer_is_non_blocking_with_mock_storage():
    class MockHost:
        device = torch.device("cpu")

        def __init__(self, pinned=False):
            self.pinned = pinned

        def is_pinned(self):
            return self.pinned

        def pin_memory(self):
            assert not self.pinned
            return MockHost(pinned=True)

        def to(self, device, *, non_blocking):
            assert self.pinned and device.type == "cuda" and non_blocking
            return "staged"

    for pinned in [False, True]:
        assert stage(MockHost(pinned), torch.device("cuda")) == "staged"
    assert not torch.cuda.is_initialized()
