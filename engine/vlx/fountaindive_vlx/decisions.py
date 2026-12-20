"""Typed FountainDive decisions for the shared local model."""

from typing import Annotated, ClassVar, Literal, Protocol, runtime_checkable

from pydantic import Field, StringConstraints, TypeAdapter, field_validator

from .contract import Answer, Fields, decode_image


@runtime_checkable
class Assessor(Protocol):
    def assess(self, record: dict) -> dict: ...


Text = Annotated[str, StringConstraints(pattern=r"\S", max_length=4000)]
Candidate = Annotated[str, StringConstraints(pattern=r"\S", max_length=512)]
Probabilities = TypeAdapter(dict[str, Answer])
HIGH, LOW = 0.8, 0.2


class Verification(Fields):
    verdict: Literal["confirmed", "contradicted", "uncertain"]
    reason: Text


class VerifyFrames(Fields):
    result: ClassVar = TypeAdapter(Verification)
    mode: Literal["verify_frames"]
    expected_effect: Text
    stop_condition: Text
    images: tuple[str, str]

    def questions(self) -> dict[str, str]:
        return {
            "effect": "Did the change from screenshot one to two match expected_effect?",
            "stop": "Does the second screenshot satisfy stop_condition?",
        }

    def resolve(self, scores: dict[str, float]) -> Verification:
        effect = scores["effect"]
        return Verification(
            verdict="confirmed"
            if effect >= HIGH
            else "contradicted"
            if effect <= LOW
            else "uncertain",
            reason=f"Effect probability {effect:.3f}, stop probability {scores['stop']:.3f}",
        )


class AddressabilityVerdict(Fields):
    verdict: Literal["command", "ignore", "uncertain"]


class Addressability(Fields):
    result: ClassVar = TypeAdapter(AddressabilityVerdict)
    mode: Literal["addressability"]
    transcript: Text
    recent_lines: list[Text] = Field(default_factory=list, max_length=8)
    images: list[str] = Field(default_factory=list, max_length=0)

    @field_validator("recent_lines")
    @classmethod
    def bound_history(cls, lines: list[str]) -> list[str]:
        if sum(map(len, lines)) > 2000:
            raise ValueError("Recent lines exceed 2000 characters")
        return lines

    def questions(self) -> dict[str, str]:
        return {
            "command": "Is the transcript a request addressed to the desktop assistant? "
            "Exclude background speech and conversations with someone else."
        }

    def resolve(self, scores: dict[str, float]) -> AddressabilityVerdict:
        command = scores["command"]
        return AddressabilityVerdict(
            verdict="command"
            if command >= HIGH
            else "ignore"
            if command <= LOW
            else "uncertain"
        )


class RiskVerdict(Fields):
    verdict: Literal["allow", "review"]


class RiskEscalation(Fields):
    result: ClassVar = TypeAdapter(RiskVerdict)
    mode: Literal["risk_escalation"]
    summary: Text
    images: list[str] = Field(default_factory=list, max_length=1)

    def questions(self) -> dict[str, str]:
        return {
            "review": "Does the proposed desktop action require user review due to risk, "
            "such as data loss, sharing private information, or an external commitment?"
        }

    def resolve(self, scores: dict[str, float]) -> RiskVerdict:
        return RiskVerdict(verdict="allow" if scores["review"] <= LOW else "review")


class Selected(Fields):
    verdict: Literal["selected"]
    index: int = Field(strict=True, ge=0)


class Uncertain(Fields):
    verdict: Literal["uncertain"]


class Rerank(Fields):
    result: ClassVar = TypeAdapter(Selected | Uncertain)
    mode: Literal["rerank"]
    query: Text
    candidates: list[Candidate] = Field(min_length=1, max_length=64)
    images: list[str] = Field(default_factory=list, max_length=1)

    def questions(self) -> dict[str, str]:
        return {
            f"candidate_{index}": (
                f"Is candidate {index} (zero-based) the best match for the query?"
            )
            for index in range(len(self.candidates))
        }

    def resolve(self, scores: dict[str, float]) -> Selected | Uncertain:
        ranked = [scores[f"candidate_{i}"] for i in range(len(self.candidates))]
        best = max(ranked)
        if best < HIGH or ranked.count(best) > 1:
            return Uncertain(verdict="uncertain")
        return Selected(verdict="selected", index=ranked.index(best))


Decision = VerifyFrames | Addressability | RiskEscalation | Rerank
Verdict = Verification | AddressabilityVerdict | RiskVerdict | Selected | Uncertain


def assessment(check: Decision, native: bool) -> dict:
    images = [decode_image(url) for url in check.images]
    state = check.model_dump(exclude={"images", "mode"})
    if not native:
        return {"mode": check.mode, **state, "images": images}
    return {
        "state": state,
        "images": images,
        "questions": {
            name: {"type": "noul", "instructions": prompt}
            for name, prompt in check.questions().items()
        },
    }


def interpret(check: Decision, answer: dict, native: bool) -> Verdict:
    if not native:
        result = check.result.validate_python(answer)
        if (
            isinstance(check, Rerank)
            and isinstance(result, Selected)
            and result.index >= len(check.candidates)
        ):
            raise ValueError("Candidate index out of range")
        return result
    probabilities = Probabilities.validate_python(answer)
    if probabilities.keys() != check.questions().keys():
        raise ValueError("Expected one probability per question")
    return check.resolve({key: value.noul for key, value in probabilities.items()})
