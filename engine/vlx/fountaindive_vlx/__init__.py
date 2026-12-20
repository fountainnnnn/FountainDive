"""HTTP adapter for a loaded VLX-Decide model."""

from threading import Lock
from time import perf_counter_ns
from typing import Annotated, Protocol

from fastapi import Body, FastAPI, HTTPException
from fastapi.exceptions import RequestValidationError
from fastapi.responses import JSONResponse
from PIL import Image
from pydantic import ValidationError

from .contract import Check, NativeCheck, Result, Usage, record
from .decisions import Assessor, Decision, Verdict, assessment, interpret


class Decider(Protocol):
    def decide(self, record: dict) -> dict: ...


def create_app(model: Decider | Assessor) -> FastAPI:
    app = FastAPI(title="FountainDive SystemOne")
    lock = Lock()

    @app.exception_handler(RequestValidationError)
    async def invalid_request(request, exc):
        if request.scope.get("endpoint") is decider:
            # A discriminator error can include an untrusted mode or extra key in its message.
            return JSONResponse(status_code=422, content={"detail": "Invalid decision request"})
        # FastAPI's default error body can include the full submitted screenshots.
        errors = [{"loc": e["loc"], "msg": e["msg"]} for e in exc.errors()]
        return JSONResponse(status_code=422, content={"detail": errors})

    @app.get("/healthz")
    async def health() -> dict[str, str]:
        return {"status": "ok"}

    @app.post("/v1/systemone")
    def systemone(check: Check | NativeCheck) -> Result:
        if isinstance(model, Assessor) and not hasattr(model, "decide"):
            raise HTTPException(501, "Use /v1/decider for assessor models")
        started = perf_counter_ns()
        try:
            inputs = record(check)
        except (ValueError, OSError, Image.DecompressionBombError) as exc:
            raise HTTPException(422, "Invalid before or after image") from exc
        try:
            with lock:
                answers = model.decide(inputs)
        except (ValueError, RuntimeError, OSError) as exc:
            raise HTTPException(503, "Verification failed") from exc
        elapsed_ms = (perf_counter_ns() - started) / 1_000_000
        try:
            return Result(answers=answers, usage=Usage(latency_ms=elapsed_ms))
        except ValidationError as exc:
            raise HTTPException(502, "Invalid verifier response") from exc

    @app.post("/v1/decider")
    def decider(check: Annotated[Decision, Body(discriminator="mode")]) -> Verdict:
        native = not isinstance(model, Assessor)
        try:
            inputs = assessment(check, native)
        except (ValueError, OSError, Image.DecompressionBombError) as exc:
            raise HTTPException(422, "Invalid decision image") from exc
        try:
            with lock:
                answer = model.decide(inputs) if native else model.assess(inputs)
        except Exception as exc:
            raise HTTPException(503, "Decision failed") from exc
        try:
            return interpret(check, answer, native)
        except ValueError as exc:
            raise HTTPException(502, "Invalid decision response") from exc

    return app
