"""Run the published Dexter math with a tiny seeded CPU policy and a local tokenizer."""

from io import BytesIO
from types import SimpleNamespace
from unittest.mock import patch

import numpy as np
import pytest
import torch
from dexter_model import inference
from dexter_model.episode import decode_jpeg_chw, format_task_prompt
from dexter_model.policy import GuiVLAConfig, GuiVLAPolicy
from dexter_server.session import decide_step_status
from PIL import Image
from tokenizers import Tokenizer, models, pre_tokenizers
from transformers import AutoConfig, AutoProcessor, AutoTokenizer, PreTrainedTokenizerFast
from transformers.models.qwen3_5.configuration_qwen3_5 import Qwen3_5Config

from fountaindive_dexter.capture import Capture, CaptureRing
from fountaindive_dexter.model import Dexter, validate_checkpoint


@pytest.fixture(scope="module")
def backend():
    torch.random.default_generator.manual_seed(106)
    tokenizer = Tokenizer(models.WordLevel({"?": 0, "pad": 1, "Move": 2}, unk_token="?"))
    tokenizer.pre_tokenizer = pre_tokenizers.Whitespace()
    tokenizer = PreTrainedTokenizerFast(
        tokenizer_object=tokenizer, pad_token="pad", unk_token="?"
    )
    processor = SimpleNamespace(
        tokenizer=tokenizer,
        image_processor=SimpleNamespace(
            patch_size=16,
            merge_size=2,
            size={"shortest_edge": 65536, "longest_edge": 16777216},
            image_mean=[0.5] * 3,
            image_std=[0.5] * 3,
        ),
    )
    config = Qwen3_5Config(
        vision_start_token_id=3,
        vision_end_token_id=4,
        text_config=dict(
            vocab_size=16,
            hidden_size=64,
            intermediate_size=96,
            num_hidden_layers=2,
            num_attention_heads=4,
            num_key_value_heads=2,
            head_dim=16,
            linear_key_head_dim=16,
            linear_value_head_dim=16,
            linear_num_key_heads=2,
            linear_num_value_heads=2,
            layer_types=["linear_attention", "full_attention"],
        ),
        vision_config=dict(
            depth=1,
            hidden_size=64,
            intermediate_size=96,
            num_heads=4,
            out_hidden_size=64,
            patch_size=16,
            spatial_merge_size=2,
            temporal_patch_size=2,
            num_position_embeddings=256,
        ),
    )
    policy_config = GuiVLAConfig(
        device="cpu",
        vlm_model_name="tiny-dexter",
        history_stride=1,
        action_offset=2,
        control_hz=30,
        chunk_size=4,
        n_history_cursor_states=60,
        input_frame_stride_ms=200,
        enable_pointer_head=True,
        enable_intent_token=True,
        pointer_global_first=True,
        enable_task_status_head=True,
        pixel_mean_xy=(48.0, 32.0),
        pixel_scale_px=96.0,
        fovea_crop_px=224,
        fovea_render_px=672,
        tokenizer_max_length=64,
        resize_imgs_with_padding=None,
        max_image_pixels=518400,
        click_hold_ms=50,
    )
    stats = {
        field: {"mean": [0.5] * 5, "std": [0.5] * 5}
        for field in ("observation.state", "action")
    }
    with (
        patch.object(AutoConfig, "from_pretrained", return_value=config),
        patch.object(AutoProcessor, "from_pretrained", return_value=processor),
        patch.object(AutoTokenizer, "from_pretrained", return_value=tokenizer),
    ):
        policy = GuiVLAPolicy(policy_config).eval()
        preprocessor = inference.load_preprocessor(policy_config, stats)
    return inference.setup_backend(policy, preprocessor, stats["action"], pointer_fp32=True)


def image(seed, size):
    width, height = size
    pixels = np.random.default_rng(seed).integers(0, 256, (height, width, 3), dtype=np.uint8)
    out = BytesIO()
    Image.fromarray(pixels).save(out, "JPEG")
    return out.getvalue()


@pytest.mark.parametrize("size", [(1920, 1080), (1366, 768), (1080, 1920), (240, 180)])
def test_production_path_matches_upstream_uncached_cpu_forward(backend, size):
    validate_checkpoint(backend)
    old, new = image(42, size), image(43, size)
    ring = CaptureRing()
    for i in range(60):
        ring.append(Capture(i, i / 30, old if i < 59 else new, (i / 60, 0.4, 0, 0, 0)))
    step = ring.snapshot("Move")
    batch = backend.prepare_batch(
        [[decode_jpeg_chw(old), decode_jpeg_chw(new)]],
        [[torch.tensor(s) for s in step.states]],
        [format_task_prompt("Move", "pc", *size)],
        obs_times_B=[list(step.times)],
    )
    actions, _, _, _, status = backend.run_prepared(batch)
    engine = Dexter(backend)
    cold = engine.run(step)
    hit = engine.run(step)
    assert not cold.cache.global_hit
    assert hit.cache.global_hit and hit.cache.fovea_hit
    assert cold.status == hit.status == decide_step_status(tuple(status[0]))
    np.testing.assert_allclose(cold.rows, actions[0], atol=1e-3, rtol=0)
    np.testing.assert_allclose(hit.rows, actions[0], atol=1e-3, rtol=0)
    with torch.inference_mode():
        policy = backend.policy
        encode = policy.model.vlm_with_expert.embed_images_native
        frames, _, _ = encode(policy.prepare_images(batch.batch))
        fovea, _, _ = encode(policy.prepare_fovea_native(batch.batch))
        cached = engine.cache.encode(old, new, step.new.state[:2])
        assert cached.fovea.shape[1] == 441
        torch.testing.assert_close(cached.frames, frames, atol=1e-3, rtol=0)
        torch.testing.assert_close(cached.fovea, fovea, atol=1e-3, rtol=0)
    assert not torch.cuda.is_initialized()


def test_vision_hit_still_runs_fresh_multitoken_prefill(backend):
    ring = CaptureRing()
    ring.append(Capture(0, 0.0, image(5, (320, 240)), (0.5, 0.5, 0, 0, 0)))
    engine = Dexter(backend)
    calls = []

    def observe_prefill(layer, args, kwargs):
        calls.append((args[0].shape[1], kwargs["use_cache"], kwargs["past_key_values"]))

    layer = backend.policy.model.vlm_with_expert.language_model.layers[0]
    assert layer.layer_type == "linear_attention"
    with layer.register_forward_pre_hook(observe_prefill, with_kwargs=True):
        engine.run(ring.snapshot("Move"))
        changed = engine.run(ring.snapshot("Click the menu"))
    assert changed.cache.global_hit and changed.cache.fovea_hit
    assert len(calls) == 2
    assert all(n > 1 and not enabled and past is None for n, enabled, past in calls)
