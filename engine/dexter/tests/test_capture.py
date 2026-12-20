import pytest

from fountaindive_dexter.capture import Capture, CaptureRing


def sample(frame_id, seconds):
    return Capture(frame_id, seconds, bytes([frame_id]), (0.5, 0.5, 0, 0, 0))


def test_pair_uses_capture_time_even_with_dropped_frames():
    ring = CaptureRing()
    for frame in [sample(1, 0.05), sample(3, 0.10), sample(7, 0.101), sample(20, 0.30)]:
        ring.append(frame)
    old, new = ring.pair()
    assert (old.frame_id, new.frame_id) == (3, 20)
    ring.append(sample(21, 0.34))
    assert ring.pair()[0].frame_id == 7


def test_warmup_and_eviction_repeat_newest_when_no_history_qualifies():
    ring = CaptureRing(capacity=2)
    first = sample(1, 0.0)
    ring.append(first)
    assert ring.pair() == (first, first)
    second = sample(2, 0.21)
    ring.append(second)
    assert ring.pair() == (first, second)
    newest = sample(3, 0.25)
    ring.append(newest)
    assert ring.pair() == (newest, newest)


@pytest.mark.parametrize("bad", [sample(1, 1.1), sample(2, 0.9), sample(3, float("nan"))])
def test_invalid_observations_leave_ring_unchanged(bad):
    ring = CaptureRing()
    first = sample(1, 1.0)
    ring.append(first)
    with pytest.raises(ValueError):
        ring.append(bad)
    assert ring.pair() == (first, first)


def test_step_keeps_last_sixty_mouse_rows_and_cannot_change_during_inference():
    ring = CaptureRing()
    for i in range(90):
        ring.append(sample(i, i / 30))
    step = ring.snapshot("Move")
    ring.append(sample(90, 3.0))
    assert len(step.states) == 60
    assert step.times == tuple(i / 30 for i in range(30, 90))
    assert step.old.frame_id == 83
    assert step.new.frame_id == 89
