from base64 import b64decode
from io import BytesIO
from typing import Annotated, Literal

from PIL import Image
from pydantic import BaseModel, ConfigDict, Field, JsonValue, StringConstraints


class Fields(BaseModel):
    model_config = ConfigDict(extra="forbid")


Instruction = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1)]


class Question(Fields):
    noul: Instruction


class NativeQuestion(Fields):
    type: Literal["noul"]
    instructions: Instruction


class Questions(Fields):
    effect: Question | NativeQuestion
    stop: Question | NativeQuestion

    def native(self) -> dict:
        return {
            name: (
                {"type": "noul", "instructions": q.noul}
                if isinstance(q, Question)
                else q.model_dump()
            )
            for name, q in self
        }


class NativeCheck(Fields):
    state: str | dict[str, JsonValue]
    images: tuple[str, str]
    questions: Questions


class Check(Fields):
    state: str | dict[str, JsonValue]
    before: str
    after: str
    questions: Questions


def record(check: Check | NativeCheck) -> dict:
    images = check.images if isinstance(check, NativeCheck) else (check.before, check.after)
    return {
        "state": check.state,
        "images": [decode_image(url) for url in images],
        "questions": check.questions.native(),
    }


class Answer(Fields):
    type: Literal["noul"]
    noul: float = Field(strict=True, ge=0, le=1)


class Answers(Fields):
    effect: Answer
    stop: Answer


class Usage(Fields):
    latency_ms: float


class Result(Fields):
    answers: Answers
    usage: Usage


def decode_image(url: str) -> Image.Image:
    header, _, data = url.partition(",")
    fmt = {
        "data:image/png;base64": "PNG",
        "data:image/jpeg;base64": "JPEG",
        "data:image/jpg;base64": "JPEG",
        "data:image/webp;base64": "WEBP",
    }.get(header.lower())
    if not fmt or not data or len(data) > 32 * 1024 * 1024:
        raise ValueError("Expected an image data URL")
    with Image.open(BytesIO(b64decode(data, validate=True)), formats=[fmt]) as image:
        if image.width * image.height > 8192 * 4320:
            raise ValueError("Image exceeds 8K")
        return image.convert("RGB")
