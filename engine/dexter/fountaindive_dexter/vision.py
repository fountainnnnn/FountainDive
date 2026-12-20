"""Exact, bounded vision caches for a single model and session."""

from collections import OrderedDict
from collections.abc import Callable
from dataclasses import dataclass
from hashlib import sha256

import torch
from dexter_model.episode import NativeFrameSpec, crop_clamped, decode_jpeg_chw, resize_native
from torch import Tensor
from torchvision.transforms.v2.functional import resize


def stage(tensor: Tensor, device: torch.device) -> Tensor:
    """Stage host tensors in pinned memory only on the CUDA transfer path."""
    if tensor.device.type == "cpu" and device.type == "cuda":
        host = tensor if tensor.is_pinned() else tensor.pin_memory()
        return host.to(device, non_blocking=True)
    return tensor.to(device)


def vision_block(block: Callable, *, compile_vision: bool) -> Callable:
    if not compile_vision:
        return block
    # Capture the native kernels. Inductor fusion changes BF16 rounding at the
    # first vision LayerNorm and the resulting embeddings diverge across layers.
    compiled = torch.compile(block, backend="cudagraphs", fullgraph=True, dynamic=False)

    def encode(*args) -> Tensor:
        # CUDA graph replays can overwrite the previous output's storage.
        return compiled(*args).clone()

    return encode


@dataclass(frozen=True)
class CacheStats:
    frame_hits: int
    frame_misses: int
    global_hit: bool
    fovea_hit: bool


@dataclass(frozen=True)
class Vision:
    frames: Tensor
    fovea: Tensor
    box: Tensor
    source_wh: tuple[int, int]
    grid: tuple[int, int]
    cache: CacheStats


class _LRU[K, V]:
    def __init__(self, capacity: int):
        self.capacity = capacity
        self.entries = OrderedDict[K, V]()

    def fetch(self, key: K, compute: Callable[[], V]) -> tuple[V, bool]:
        if key in self.entries:
            self.entries.move_to_end(key)
            return self.entries[key], True
        value = compute()
        self.entries[key] = value
        if len(self.entries) > self.capacity:
            self.entries.popitem(last=False)
        return value, False


class VisionCache:
    def __init__(self, spec: NativeFrameSpec, encoder: Callable[[Tensor], Tensor]):
        self.spec = spec
        self.encoder = encoder
        self._frames = _LRU[bytes, tuple[Tensor, Tensor]](8)
        self._global = _LRU[tuple[bytes, bytes], Tensor](4)
        self._fovea = _LRU[bytes, Tensor](4)

    def _decode(self, data: bytes) -> tuple[Tensor, Tensor]:
        rgb = decode_jpeg_chw(data)
        return rgb, resize_native(rgb, self.spec)

    @torch.inference_mode()
    def encode(self, old: bytes, new: bytes, cursor: tuple[float, float]) -> Vision:
        pair = sha256(old).digest(), sha256(new).digest()
        (_, earlier), hit_old = self._frames.fetch(pair[0], lambda: self._decode(old))
        (rgb, latest), hit_new = self._frames.fetch(pair[1], lambda: self._decode(new))

        # Temporal patches mix both frames before the first vision block.
        frames, global_hit = self._global.fetch(
            pair, lambda: self.encoder(torch.stack((earlier, latest)))
        )
        crop, box = crop_clamped(rgb, torch.tensor(cursor), self.spec.fovea_crop_px)
        size = self.spec.fovea_render_px
        fovea, fovea_hit = self._fovea.fetch(
            sha256(crop.contiguous().numpy()).digest(),
            lambda: self.encoder(resize(crop, [size, size], antialias=True).unsqueeze(0)),
        )

        # Position belongs to this observation even when the crop pixels are identical.
        hits = hit_old + hit_new
        height, width = latest.shape[-2:]
        return Vision(
            frames,
            fovea,
            box,
            (rgb.shape[2], rgb.shape[1]),
            (height // self.spec.factor, width // self.spec.factor),
            CacheStats(hits, 2 - hits, global_hit, fovea_hit),
        )
