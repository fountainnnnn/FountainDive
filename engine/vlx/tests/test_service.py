import asyncio
import threading
from base64 import b64encode
from io import BytesIO

import httpx
import pytest
from PIL import Image

from fountaindive_vlx import create_app


def request(model, method, path, **kwargs):
    async def send():
        transport = httpx.ASGITransport(app=create_app(model))
        async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
            return await client.request(method, path, **kwargs)

    return asyncio.run(send())


def test_health_requires_no_inference():
    response = request(object(), "GET", "/healthz")
    assert response.status_code == 200
    assert response.json() == {"status": "ok"}


def image_url(colour, fmt="PNG"):
    buf = BytesIO()
    Image.new("RGB", (12, 8), colour).save(buf, fmt)
    return f"data:image/{fmt.lower()};base64," + b64encode(buf.getvalue()).decode()


@pytest.fixture
def payload():
    return {
        "state": {"goal": "Switch to dark mode"},
        "before": image_url("white"),
        "after": image_url("black", "JPEG"),
        "questions": {
            "effect": {"noul": "Did the background change?"},
            "stop": {"noul": "Is the goal complete?"},
        },
    }


class MockDecider:
    def decide(self, record):
        assert record["state"] == {"goal": "Switch to dark mode"}
        assert record["questions"] == {
            "effect": {"type": "noul", "instructions": "Did the background change?"},
            "stop": {"type": "noul", "instructions": "Is the goal complete?"},
        }
        before, after = record["images"]
        assert before.mode == after.mode == "RGB"
        assert before.getpixel((0, 0)) == (255, 255, 255)
        assert after.getpixel((0, 0)) == (0, 0, 0)
        return {
            "effect": {"type": "noul", "noul": 0.95},
            "stop": {"type": "noul", "noul": 0.25},
        }


def test_systemone_batches_both_questions_on_ordered_rgb_images(payload):
    response = request(MockDecider(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 200
    body = response.json()
    assert body["answers"]["effect"] == {"type": "noul", "noul": 0.95}
    assert body["answers"]["stop"] == {"type": "noul", "noul": 0.25}
    assert body["usage"]["latency_ms"] > 0


def test_native_systemone_format(payload):
    payload["images"] = [payload.pop("before"), payload.pop("after")]
    payload["questions"] = {
        k: {"type": "noul", "instructions": q["noul"]} for k, q in payload["questions"].items()
    }
    response = request(MockDecider(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 200
    assert response.json()["answers"]["stop"]["noul"] == 0.25


@pytest.mark.parametrize(("fmt", "mime"), [("JPEG", "jpg"), ("WEBP", "webp")])
def test_image_data_url_formats(payload, fmt, mime):
    payload["before"] = image_url("white", fmt).replace(f"image/{fmt.lower()}", f"image/{mime}")
    response = request(MockDecider(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 200


def test_health_remains_responsive_during_a_model_call(payload):
    entered = threading.Event()
    release = threading.Event()

    class SlowDecider(MockDecider):
        def decide(self, record):
            entered.set()
            assert release.wait(4)
            return super().decide(record)

    async def run():
        transport = httpx.ASGITransport(app=create_app(SlowDecider()))
        async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
            task = asyncio.create_task(client.post("/v1/systemone", json=payload))
            try:
                assert await asyncio.to_thread(entered.wait, 2)
                response = await asyncio.wait_for(client.get("/healthz"), 2)
                assert response.status_code == 200
            finally:
                release.set()
            assert (await task).status_code == 200

    asyncio.run(run())


@pytest.mark.parametrize(
    "invalid",
    [
        "https://example.com/screen.jpg",
        "/local/screen.png",
        "data:text/plain;base64,AA==",
        "data:image/jpeg;base64,%%%",
        "data:image/png;base64,",
        "data:image/png;base64,bm90YW5pbWFnZQ==",
        image_url("white").replace("png", "jpeg"),
        image_url("blue", "JPEG")[:-48],
    ],
)
def test_rejects_invalid_images_before_inference(payload, invalid):
    payload["after"] = invalid
    response = request(object(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 422
    assert "base64," not in response.text


@pytest.mark.parametrize(
    "fields",
    [
        {"state": []},
        {"before": None},
        {"images": ["ambiguous", "extra"]},
        {"questions": {}},
        {"questions": {"effect": {"noul": "Done?"}}},
        {"questions": {"effect": {"noul": " "}, "stop": {"noul": "Done?"}}},
        {"questions": {"effect": {"noul": True}, "stop": {"noul": 0.3}}},
        {
            "questions": {
                "effect": {"type": "choice", "instructions": "Done?"},
                "stop": {"noul": "Done?"},
            }
        },
    ],
)
def test_malformed_requests_do_not_echo_screen_contents(payload, fields):
    response = request(object(), "POST", "/v1/systemone", json=payload | fields)
    assert response.status_code == 422
    assert "base64," not in response.text


def test_bad_json_and_missing_state_are_client_errors(payload):
    response = request(
        object(),
        "POST",
        "/v1/systemone",
        content=b'{"state":',
        headers={"Content-Type": "application/json"},
    )
    assert response.status_code == 422
    del payload["state"]
    response = request(object(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 422
    assert "base64," not in response.text


@pytest.mark.parametrize("value", [True, -0.01, 1.1, float("nan"), "0.7", None])
def test_invalid_model_output_never_becomes_a_verdict(payload, value):
    class InvalidDecider:
        def decide(self, record):
            return {
                "effect": {"type": "noul", "noul": value},
                "stop": {"type": "noul", "noul": 0.0},
            }

    response = request(InvalidDecider(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 502
    assert "answers" not in response.json()


def test_backend_failure_is_distinct_from_bad_input(payload):
    class FailingDecider:
        def decide(self, record):
            raise RuntimeError("internal model details")

    response = request(FailingDecider(), "POST", "/v1/systemone", json=payload)
    assert response.status_code == 503
    assert "internal model details" not in response.text


def test_decider_assesses_ordered_rgb_frames(payload):
    check = {
        "mode": "verify_frames",
        "expected_effect": "Background changed",
        "stop_condition": "Dark mode enabled",
        "images": [payload["before"], payload["after"]],
    }

    class Assessor:
        def assess(self, record):
            before, after = record.pop("images")
            assert before.mode == after.mode == "RGB"
            assert before.getpixel((0, 0)) == (255, 255, 255)
            assert after.getpixel((0, 0)) == (0, 0, 0)
            assert record == {
                "mode": "verify_frames",
                "expected_effect": "Background changed",
                "stop_condition": "Dark mode enabled",
            }
            return {"verdict": "confirmed", "reason": "The background is now dark."}

    response = request(Assessor(), "POST", "/v1/decider", json=check)
    assert response.status_code == 200
    assert response.json() == {"verdict": "confirmed", "reason": "The background is now dark."}


@pytest.mark.parametrize(
    ("effect", "stop", "verdict"),
    [(0.8, 0.1, "confirmed"), (0.2, 0.9, "contradicted"), (0.5, 0.9, "uncertain")],
)
def test_decider_verifies_effect_independently_of_stop(payload, effect, stop, verdict):
    class Model:
        def decide(self, record):
            assert record["state"] == {
                "expected_effect": "Background changed",
                "stop_condition": "Dark mode enabled",
            }
            assert len(record["images"]) == 2
            assert record["questions"].keys() == {"effect", "stop"}
            for question in record["questions"].values():
                assert question["type"] == "noul" and question["instructions"]
            return {
                "effect": {"type": "noul", "noul": effect},
                "stop": {"type": "noul", "noul": stop},
            }

    check = {
        "mode": "verify_frames",
        "expected_effect": "Background changed",
        "stop_condition": "Dark mode enabled",
        "images": [payload["before"], payload["after"]],
    }
    response = request(Model(), "POST", "/v1/decider", json=check)
    assert response.status_code == 200
    assert response.json()["verdict"] == verdict
    assert response.json()["reason"]


@pytest.mark.parametrize(
    ("score", "verdict"), [(0.8, "command"), (0.2, "ignore"), (0.5, "uncertain")]
)
def test_decider_addressability_uses_transcript_and_recent_lines(score, verdict):
    class Model:
        def decide(self, record):
            assert record["images"] == []
            assert record["state"] == {"transcript": "Now open it.", "recent_lines": ["Notes"]}
            assert record["questions"]["command"]["type"] == "noul"
            return {"command": {"type": "noul", "noul": score}}

    check = {"mode": "addressability", "transcript": "Now open it.", "recent_lines": ["Notes"]}
    response = request(Model(), "POST", "/v1/decider", json=check)
    assert response.status_code == 200
    assert response.json() == {"verdict": verdict}


@pytest.mark.parametrize(
    ("score", "pictured", "verdict"),
    [(0.2, False, "allow"), (0.3, True, "review"), (0.9, False, "review")],
)
def test_decider_escalates_ambiguous_risk(score, pictured, verdict):
    class Model:
        def decide(self, record):
            assert record["state"] == {"summary": "Send mail"}
            if pictured:
                assert record["images"][0].mode == "RGB"
            else:
                assert record["images"] == []
            assert record["questions"]["review"]["type"] == "noul"
            return {"review": {"type": "noul", "noul": score}}

    check = {"mode": "risk_escalation", "summary": "Send mail"}
    if pictured:
        check["images"] = [image_url("blue")]
    response = request(Model(), "POST", "/v1/decider", json=check)
    assert response.status_code == 200
    assert response.json() == {"verdict": verdict}


@pytest.mark.parametrize(
    ("scores", "expected"),
    [
        ([0.1, 0.8], {"verdict": "selected", "index": 1}),
        ([0.6, 0.1], {"verdict": "uncertain"}),
        ([0.9, 0.9], {"verdict": "uncertain"}),
    ],
)
def test_decider_selects_only_a_unique_confident_candidate(scores, expected):
    class Model:
        def decide(self, record):
            assert record["state"] == {"query": "Open notes", "candidates": ["Music", "Notes"]}
            assert record["questions"].keys() == {"candidate_0", "candidate_1"}
            return {
                "candidate_0": {"type": "noul", "noul": scores[0]},
                "candidate_1": {"type": "noul", "noul": scores[1]},
            }

    check = {"mode": "rerank", "query": "Open notes", "candidates": ["Music", "Notes"]}
    response = request(Model(), "POST", "/v1/decider", json=check)
    assert response.status_code == 200
    assert response.json() == expected


@pytest.mark.parametrize(
    "check",
    [
        {"mode": "sensitive-value"},
        {"mode": "addressability", "transcript": "Hello", "sensitive-value": True},
        {"mode": "addressability", "transcript": " ", "recent_lines": []},
        {"mode": "addressability", "transcript": "a" * 4001},
        {"mode": "addressability", "transcript": "Hi", "recent_lines": ["a"] * 9},
        {"mode": "addressability", "transcript": "Hi", "recent_lines": ["a" * 2001]},
        {"mode": "addressability", "transcript": "Hi", "images": [image_url("red")]},
        {"mode": "risk_escalation", "summary": True},
        {"mode": "risk_escalation", "summary": "Send", "images": [image_url("red")] * 2},
        {"mode": "risk_escalation", "summary": "Send", "images": ["file:///sensitive-value"]},
        {"mode": "rerank", "query": "Find", "candidates": []},
        {"mode": "rerank", "query": "Find", "candidates": ["a"] * 65},
        {"mode": "rerank", "query": "Find", "candidates": ["a" * 513]},
        {"mode": "rerank", "query": "Find", "candidates": [" "]},
        {"mode": "rerank", "query": "Find", "candidates": ["a"], "images": ["a", "b"]},
        {
            "mode": "verify_frames",
            "expected_effect": "Updated",
            "stop_condition": "Done",
            "images": [image_url("blue")],
        },
    ],
)
def test_decider_rejects_invalid_modes_and_payloads_without_echoing_inputs(check):
    response = request(object(), "POST", "/v1/decider", json=check)
    assert response.status_code == 422
    assert "sensitive-value" not in response.text
    assert "base64," not in response.text


@pytest.mark.parametrize(
    "answer",
    [
        {"verdict": "selected", "index": 1},
        {"verdict": "selected", "index": True},
        {"verdict": "selected", "index": -1},
        {"verdict": "selected"},
        {"verdict": "uncertain", "index": 0},
        {"verdict": "allow"},
        {"verdict": "sensitive-value"},
    ],
)
def test_decider_rejects_invalid_or_out_of_range_assessments(answer):
    class Assessor:
        def assess(self, record):
            return answer

    check = {"mode": "rerank", "query": "Open notes", "candidates": ["Notes"]}
    response = request(Assessor(), "POST", "/v1/decider", json=check)
    assert response.status_code == 502
    assert "sensitive-value" not in response.text
    assert "verdict" not in response.json()


@pytest.mark.parametrize(
    "answer",
    [
        {},
        {"command": {"type": "noul", "noul": True}},
        {"command": {"type": "noul", "noul": float("nan")}},
        {"command": {"type": "noul", "noul": "sensitive-value"}},
        {"command": {"type": "noul", "noul": 1.1}},
        {"other": {"type": "noul", "noul": 0.9}},
    ],
)
def test_decider_rejects_invalid_native_probabilities(answer):
    class Model:
        def decide(self, record):
            return answer

    check = {"mode": "addressability", "transcript": "Hello"}
    response = request(Model(), "POST", "/v1/decider", json=check)
    assert response.status_code == 502
    assert "sensitive-value" not in response.text
    assert "verdict" not in response.json()


def test_decider_hides_backend_errors():
    class Assessor:
        def assess(self, record):
            raise RuntimeError("sensitive-value")

    check = {"mode": "risk_escalation", "summary": "Send mail"}
    response = request(Assessor(), "POST", "/v1/decider", json=check)
    assert response.status_code == 503
    assert "sensitive-value" not in response.text
    assert "verdict" not in response.json()


def test_decider_bounds_recent_lines_by_total_unicode_characters():
    class Assessor:
        def assess(self, record):
            return {"verdict": "command"}

    check = {
        "mode": "addressability",
        "transcript": "打开",
        "recent_lines": ["文" * 1000, "📂" * 1000],
        "images": [],
    }
    response = request(Assessor(), "POST", "/v1/decider", json=check)
    assert response.status_code == 200
    assert response.json() == {"verdict": "command"}
    check["recent_lines"].append("字")
    response = request(Assessor(), "POST", "/v1/decider", json=check)
    assert response.status_code == 422
    assert "文" not in response.text
