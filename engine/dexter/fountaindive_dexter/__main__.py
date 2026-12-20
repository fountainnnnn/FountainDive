"""Serve Dexter-1 v106 on loopback with a local checkpoint."""

import argparse
import asyncio
from contextlib import suppress
from pathlib import Path


async def run(args) -> None:
    from .model import load_engine
    from .server import serve

    factory = load_engine(args.model_dir, args.device, args.compile_vision)
    async with serve(factory, args.port) as server:
        await server.serve_forever()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--device", required=True, help="Inference device, e.g. cuda:0")
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument(
        "--compile-vision", action="store_true", help="Compile fixed-size ViT blocks"
    )
    args = parser.parse_args()
    if not args.model_dir.is_dir():
        parser.error("--model-dir must be a local Dexter-1 snapshot")
    with suppress(KeyboardInterrupt):
        asyncio.run(run(args))


if __name__ == "__main__":
    main()
