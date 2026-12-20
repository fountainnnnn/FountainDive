"""Dexter-1 adapter. Only the two vision segments survive between forward passes."""

from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from pathlib import Path

import numpy as np
import torch
from dexter_model import inference, prefix
from dexter_model.config import SOURCE_SCREEN_WH, VISION_TEMPORAL_PATCH_FRAMES
from dexter_model.episode import format_task_prompt, place_history_clicks
from dexter_model.policy import to_unit_float
from dexter_server import runner
from dexter_server.session import decide_step_status
from lerobot.utils.constants import OBS_LANGUAGE_ATTENTION_MASK, OBS_LANGUAGE_TOKENS, OBS_STATE
from torch import Tensor
from vla_protocol.messages import StepStatus

from .capture import FRAME_STRIDE_MS, HISTORY_ROWS, Step
from .vision import CacheStats, Vision, VisionCache, stage, vision_block

CONTROL_HZ = 30
ACTION_OFFSET = 2
CHUNK_SIZE = 4


@dataclass(frozen=True)
class Prediction:
    rows: list[list[float]]
    status: StepStatus
    cache: CacheStats


def load_engine(directory: Path, device: str, compile_vision: bool) -> Callable[[], "Dexter"]:
    """Share the read-only policy, but give warmup and each session fresh caches."""
    directory = runner.require_model_dir(directory)
    runner.bind_thread(torch.device(device))
    with runner.loadable_checkpoint(directory) as checkpoint:
        policy, processor, stats = inference.load_policy_and_preprocessor_for_inference(
            checkpoint, device
        )
    backend = inference.setup_backend(policy, processor, stats["action"], pointer_fp32=True)
    validate_checkpoint(backend)
    block = vision_block(prefix.encode_same_size_images, compile_vision=compile_vision)
    return partial(Dexter, backend, block)


def validate_checkpoint(backend: inference.PyTorchBackend) -> None:
    config = backend.policy.config
    vision = backend.policy.model.vlm_with_expert.vlm.config.vision_config
    runner.require_dexter_config(config)
    inference.validate_pointer_normalization(config, backend.action_stats)
    if (
        config.input_frame_stride_ms != FRAME_STRIDE_MS
        or config.n_history_cursor_states != HISTORY_ROWS
        or config.history_stride != 1
        or config.control_hz != CONTROL_HZ
        or config.action_offset != ACTION_OFFSET
        or config.chunk_size != CHUNK_SIZE
        or vision.temporal_patch_size != 2
        or VISION_TEMPORAL_PATCH_FRAMES != 2
    ):
        raise ValueError("Expected Dexter-1's two-frame, four-action timing configuration")


def encode_images(backend, block, device: torch.device, images: Tensor) -> Tensor:
    backbone = backend.policy.model.vlm_with_expert
    spec = backend.image_pipeline.native
    pixels = to_unit_float(stage(images, device))
    stats = backend.rows.stats
    if len(images) == VISION_TEMPORAL_PATCH_FRAMES:
        pixels = prefix.prepare_pixels_native(pixels, stats, spec.max_pixels)
    else:
        pixels = prefix.prepare_pixels_exact(pixels, stats, spec.fovea_render_px)
    patches, _, grid = backbone.prepare_one_image(pixels)
    return block(backbone.vision_tower(), patches, grid, 1).unsqueeze(0)


def mouse_history(step: Step, click_hold_ms: int) -> tuple[Tensor, Tensor]:
    # Subtract the monotonic clock origin before converting timestamps to fp32.
    times = np.asarray(step.times, dtype=np.float64) - step.new.t
    placed = place_history_clicks(
        np.asarray(step.states, dtype=np.float32),
        times,
        1 / CONTROL_HZ,
        CONTROL_HZ,
        click_hold_ms,
    )
    indices = np.arange(len(times) - HISTORY_ROWS, len(times)).clip(min=0)
    dt = torch.tensor(times[indices], dtype=torch.float32)
    return torch.from_numpy(placed[indices]), dt.unsqueeze(0)


class Dexter:
    def __init__(self, backend: inference.PyTorchBackend, block=prefix.encode_same_size_images):
        self.backend = backend
        self.model = backend.policy.model
        self.config = self.model.config
        self.device = next(self.model.parameters()).device
        self.backbone = self.model.vlm_with_expert
        self.spec = backend.image_pipeline.native
        self.cache = VisionCache(self.spec, partial(encode_images, backend, block, self.device))

    def prepare(self, step: Step, vision: Vision):
        states, dt = mouse_history(step, self.config.click_hold_ms)
        sample = {
            OBS_STATE: states,
            SOURCE_SCREEN_WH: torch.tensor(vision.source_wh, dtype=torch.float32),
            "task": format_task_prompt(step.instruction, "pc", *vision.source_wh),
        }
        batch = inference.preprocess_sample(
            sample, self.backend.rows.preprocessor, HISTORY_ROWS
        )
        state = self.backend.policy.prepare_state(batch)
        side = self.spec.fovea_render_px // self.spec.factor
        inputs = prefix.LayoutInputs(
            lang_tokens=batch[OBS_LANGUAGE_TOKENS],
            lang_masks=batch[OBS_LANGUAGE_ATTENTION_MASK],
            state=state,
            obs_dt=dt,
            frame_grids=[vision.grid],
            fovea_grids=[(side, side)],
            fovea_boxes=vision.box[None],
        )
        layout = prefix.build_prefix_layout(prefix.read_layout_spec(self.model), inputs)
        return layout, stage(state, self.device), stage(batch[SOURCE_SCREEN_WH], self.device)

    def embed(self, layout: prefix.PrefixLayout, projected: Tensor, vision: Vision):
        counts = prefix.count_layout_tokens(layout)
        heads = prefix.count_head_slots(layout)
        layout = layout.to(self.device)
        text = self.backbone.embed_language_tokens(layout.token_ids)
        project = self.model.state_proj
        sources = {
            prefix.Segment.TEXT: text,
            prefix.Segment.FRAME: vision.frames.to(text.dtype),
            prefix.Segment.FOVEA: vision.fovea.to(text.dtype),
            prefix.Segment.STATE: project(projected.to(project.weight.dtype)).to(text.dtype),
            prefix.Segment.HEAD: self.model.head_tokens.weight[None].to(text.dtype),
        }
        slots = prefix.gather_slots(layout, sources)
        return prefix.assemble_prefix_batch(layout, slots, counts, heads)

    @torch.inference_mode()
    def run(self, step: Step) -> Prediction:
        if self.device.type == "cuda":
            torch.cuda.set_device(self.device)
        with torch.autocast(
            self.device.type, torch.bfloat16, enabled=self.device.type == "cuda"
        ):
            vision = self.cache.encode(step.old.jpeg, step.new.jpeg, step.new.state[:2])
            layout, state, wh = self.prepare(step, vision)
            projected = self.config.action_coordinates.encode(state, wh)
            tokens = self.embed(layout, projected, vision)
            # The pinned backbone runs full Gated-DeltaNet prefill with use_cache=False.
            hidden = self.model.encode_prefix(tokens)
            heads = self.model.predict_heads(hidden, tokens)
            actions = inference.decode_steps(self.model, heads, state, wh)
            outputs = inference.select_outputs(
                self.config, actions, {SOURCE_SCREEN_WH: wh}, self.backend.action_stats, heads
            )
            host = inference.HostCopy.start(outputs)
        rows, raw, _, status = inference.read_outputs(host.wait())
        if not np.isfinite(raw).all():
            raise ValueError("Non-finite Dexter prediction")
        return Prediction(rows[0].tolist(), decide_step_status(tuple(status[0])), vision.cache)
