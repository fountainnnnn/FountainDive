"""Session-local history, indexed by the client's monotonic capture clock."""

from collections import deque
from dataclasses import dataclass
from math import isfinite

HISTORY_ROWS = 60
FRAME_STRIDE_MS = 200
Mouse = tuple[float, float, float, float, float]


@dataclass(frozen=True, slots=True)
class Capture:
    frame_id: int
    t: float  # seconds, as in a v106 obs
    jpeg: bytes
    state: Mouse
    observation_id: int | None = None


@dataclass(frozen=True, slots=True)
class Step:
    old: Capture
    new: Capture
    instruction: str
    times: tuple[float, ...]
    states: tuple[Mouse, ...]


class CaptureRing:
    def __init__(self, capacity: int = HISTORY_ROWS):
        if capacity < 1:
            raise ValueError("Empty capture ring")
        self._frames = deque[Capture](maxlen=capacity)

    def append(self, frame: Capture) -> None:
        if not isfinite(frame.t):
            raise ValueError("Non-finite timestamp")
        if self._frames:
            last = self._frames[-1]
            if frame.frame_id <= last.frame_id or frame.t < last.t:
                raise ValueError("Out-of-order observation")
        self._frames.append(frame)

    def pair(self) -> tuple[Capture, Capture]:
        newest = self._frames[-1]
        # Absorb round-off at e.g. 0.30 - 0.20. Never pick a later, nearer frame.
        cutoff = newest.t - FRAME_STRIDE_MS / 1000 + 1e-9
        old = next((f for f in reversed(self._frames) if f.t <= cutoff), newest)
        return old, newest

    def snapshot(self, instruction: str) -> Step:
        old, new = self.pair()
        recent = list(self._frames)[-HISTORY_ROWS:]
        return Step(
            old, new, instruction, tuple(f.t for f in recent), tuple(f.state for f in recent)
        )
