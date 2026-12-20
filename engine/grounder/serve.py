"""Serve one local vision model on the OpenAI chat completions endpoint."""

import argparse
import base64
import inspect
import json
import logging
import math
from io import BytesIO
from threading import Lock
from time import perf_counter_ns

import uvicorn
from fastapi import FastAPI, HTTPException
from PIL import Image


def remote_code(config):
    return bool(config.get("auto_map"))


def decode_png(url):
    prefix = "data:image/png;base64,"
    if not isinstance(url, str) or not url.startswith(prefix):
        raise ValueError("Expected an inline PNG")
    raw = base64.b64decode(url[len(prefix):], validate=True)
    with Image.open(BytesIO(raw), formats=["PNG"]) as image:
        if image.width * image.height > 8192 * 4320:
            raise ValueError("Image too large")
        return image.convert("RGB")


def conversation(messages):
    result = []
    has_image = False
    for message in messages:
        role = message["role"]
        if role not in ("system", "user", "assistant"):
            raise ValueError("Invalid role")
        parts = message["content"]
        if isinstance(parts, str):
            parts = [{"type": "text", "text": parts}]
        content = []
        for part in parts:
            if part["type"] == "text" and isinstance(part["text"], str):
                content.append({"type": "text", "text": part["text"]})
            elif part["type"] == "image_url":
                image = decode_png(part["image_url"]["url"])
                content.append({"type": "image", "image": image})
                has_image = True
            else:
                raise ValueError("Invalid message content")
        result.append({"role": role, "content": content})
    if not has_image:
        raise ValueError("Missing screenshot")
    return result


def chat_inputs(processor, messages):
    template = processor.apply_chat_template
    params = inspect.signature(template).parameters
    options = {}
    if "enable_thinking" in params or any(p.kind == p.VAR_KEYWORD for p in params.values()):
        options["enable_thinking"] = False
    return template(
        messages, add_generation_prompt=True, tokenize=True,
        return_tensors="pt", return_dict=True, **options,
    )


def generation_eos_ids(model, processor) -> list[int]:
    ids = []
    config = getattr(model, "config", None)
    tokenizer = getattr(processor, "tokenizer", None)

    def can_add(token_id):
        return type(token_id) is int and token_id >= 0 and token_id not in ids

    sources = (
        getattr(model, "generation_config", None), config,
        getattr(config, "text_config", None), tokenizer,
    )
    for source in sources:
        value = getattr(source, "eos_token_id", None)
        candidates = value if isinstance(value, (list, tuple)) else (value,)
        for token_id in candidates:
            if can_add(token_id):
                ids.append(token_id)

    marker = "<|im_end|>"
    lookup = getattr(tokenizer, "convert_tokens_to_ids", None)
    token_id = lookup(marker) if callable(lookup) else None
    if can_add(token_id) and token_id != getattr(tokenizer, "unk_token_id", None):
        special = getattr(tokenizer, "all_special_tokens", None) or ()
        added = getattr(tokenizer, "added_tokens_decoder", None) or {}
        if marker in special or getattr(added.get(token_id), "special", False) is True:
            ids.append(token_id)
    return ids


def normalize_answer(messages, answer: str) -> str:
    content = next((m["content"] for m in reversed(messages) if m["role"] == "user"), [])
    text = content if isinstance(content, str) else "\n".join(
        part["text"] for part in content if part["type"] == "text"
    )
    if "Localize the UI element" not in text or '"space":"norm1000"' not in text:
        return answer
    try:
        point = json.loads(answer.strip())
    except ValueError:
        return answer
    if not isinstance(point, dict) or point.keys() != {"x", "y"}:
        return answer
    if not all(type(v) is int or (isinstance(v, float) and math.isfinite(v)) for v in point.values()):
        return answer
    return json.dumps({"x": point["x"], "y": point["y"], "space": "norm1000"}, separators=(",", ":"))


def create_app(model_id, generate, memory):
    app = FastAPI(title="FountainDive Grounder")
    lock = Lock()

    @app.get("/health")
    def health():
        return {"model": model_id, **memory()}

    @app.post("/v1/chat/completions")
    def complete(request: dict):
        if request.get("model", model_id) != model_id or request.get("stream", False):
            raise HTTPException(422, "Expected the loaded model and a non-streaming request")
        start = perf_counter_ns()
        try:
            messages = conversation(request["messages"])
        except (KeyError, TypeError, ValueError, OSError, Image.DecompressionBombError) as exc:
            raise HTTPException(422, "Expected chat messages with an inline PNG") from exc
        with lock:
            answer = generate(messages)
        answer = normalize_answer(messages, answer)
        elapsed = (perf_counter_ns() - start) / 1_000_000
        return {
            "model": model_id,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": answer}}],
            "usage": {"latency_ms": elapsed},
        }

    return app


def model_dtype(torch_mod, target_device):
    return torch_mod.float32 if getattr(target_device, "type", None) == "cpu" else torch_mod.bfloat16


def memory_stats(torch_mod, target_device):
    if getattr(target_device, "type", None) == "cuda":
        return {
            "device": str(target_device),
            "allocated_mib": torch_mod.cuda.memory_allocated(target_device) / 2**20,
            "reserved_mib": torch_mod.cuda.memory_reserved(target_device) / 2**20,
            "max_allocated_mib": torch_mod.cuda.max_memory_allocated(target_device) / 2**20,
        }
    return {"device": str(target_device)}


def load(model_id, max_new_tokens, device="cuda:0"):
    import torch
    from transformers import AutoModelForImageTextToText, AutoProcessor, PreTrainedConfig

    device = device.strip()
    if not device:
        raise ValueError("--device must not be empty")
    target_device = torch.device(device)
    dtype = model_dtype(torch, target_device)
    config, _ = PreTrainedConfig.get_config_dict(model_id)
    options = {"trust_remote_code": remote_code(config), "revision": config.get("_commit_hash")}
    logging.info("Using %s at %s on %s", model_id, options["revision"], target_device)
    processor = AutoProcessor.from_pretrained(model_id, **options)
    model = AutoModelForImageTextToText.from_pretrained(
        model_id, dtype=dtype, device_map=str(target_device), **options,
    ).eval()
    generation_options = {"max_new_tokens": max_new_tokens, "do_sample": False}
    if eos_ids := generation_eos_ids(model, processor):
        generation_options["eos_token_id"] = eos_ids

    @torch.inference_mode()
    def generate(messages):
        inputs = chat_inputs(processor, messages).to(device=target_device, dtype=dtype)
        output = model.generate(**inputs, **generation_options)
        new_tokens = output[0, inputs["input_ids"].shape[1]:]
        return processor.decode(new_tokens, skip_special_tokens=True)

    return create_app(model_id, generate, lambda: memory_stats(torch, target_device))


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", required=True)
    parser.add_argument("--host", default="127.0.0.1", choices=["127.0.0.1"])
    parser.add_argument("--port", type=int, default=8001)
    parser.add_argument("--max-new-tokens", type=int, default=128)
    parser.add_argument("--device", default="cuda:0")
    args = parser.parse_args(argv)
    if args.max_new_tokens <= 0:
        parser.error("--max-new-tokens must be positive")
    args.device = args.device.strip()
    if not args.device:
        parser.error("--device must not be empty")
    return args


def main():
    args = parse_args()
    logging.basicConfig(level=logging.INFO)
    app = load(args.model, args.max_new_tokens, args.device)
    uvicorn.run(app, host=args.host, port=args.port, ws="none")


if __name__ == "__main__":
    main()
