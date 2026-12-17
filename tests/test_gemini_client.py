"""Offline checks for Gemini content generation, streaming and images."""

import json
import runpy

import httpx
import pytest

from integrations.gemini_client import GeminiClient, GeminiMessage, GeminiResponse, quick_chat

MODELS = "https://generativelanguage.googleapis.com/v1beta/models"
GENERATE = f"{MODELS}/gemini-2.0-flash:generateContent"
STREAM = f"{MODELS}/gemini-2.0-flash:streamGenerateContent"
ANSWER = {"content": {"parts": [{"text": "Blue"}]}}


def test_gemini_requires_key(monkeypatch):
    monkeypatch.delenv("GOOGLE_API_KEY", raising=False)
    with pytest.raises(ValueError, match="GOOGLE_API_KEY"):
        GeminiClient()


async def test_quick_chat_resolves_model_alias(mock_env, respx_mock):
    route = respx_mock.post(f"{MODELS}/gemini-3.0-pro:generateContent").respond(json={"candidates": [ANSWER]})
    assert await quick_chat("Color?", model="gemini-3-pro") == "Blue"
    request = route.calls.last.request
    assert request.url.params["key"] == mock_env["GOOGLE_API_KEY"]
    payload = json.loads(request.content)
    assert payload["contents"] == [{"role": "user", "parts": [{"text": "Color?"}]}]
    assert "systemInstruction" not in payload


async def test_chat_full_preserves_context_and_usage(mock_env, respx_mock):
    route = respx_mock.post(GENERATE).respond(
        json={
            "candidates": [{**ANSWER, "finishReason": "MAX_TOKENS"}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 1},
        }
    )
    client = GeminiClient(max_output_tokens=1, temperature=0)
    reply = await client.chat_full("Color?", system="Be brief", history=[GeminiMessage("model", "Sky")])
    assert reply == GeminiResponse("Blue", "gemini-2.0-flash", "MAX_TOKENS", 10, 1)
    assert json.loads(route.calls.last.request.content) == {
        "generationConfig": {"temperature": 0, "maxOutputTokens": 1},
        "systemInstruction": {"parts": [{"text": "Be brief"}]},
        "contents": [
            {"role": "model", "parts": [{"text": "Sky"}]},
            {"role": "user", "parts": [{"text": "Color?"}]},
        ],
    }


async def test_chat_stream_ignores_metadata_and_nontext_parts(mock_env, respx_mock):
    route = respx_mock.post(STREAM).respond(
        text=': ping\n\ndata: {"usageMetadata":{}}\n'
        'data: {"candidates":[{"content":{"parts":[]}}]}\n'
        'data: {"candidates":[{"content":{"parts":[{"inlineData":{}}]}}]}\n'
        'data: {"candidates":[{"content":{"parts":[{"text":"Blue"}]}}]}\n'
    )
    stream = GeminiClient().chat_stream("Color?", system="Be brief", history=[GeminiMessage("model", "Sky")])
    assert [chunk async for chunk in stream] == ["Blue"]
    request = route.calls.last.request
    assert request.url.params["alt"] == "sse"
    assert request.url.params["key"] == mock_env["GOOGLE_API_KEY"]
    payload = json.loads(request.content)
    assert payload["systemInstruction"] == {"parts": [{"text": "Be brief"}]}
    assert payload["contents"][0] == {"role": "model", "parts": [{"text": "Sky"}]}


async def test_chat_stream_raises_on_auth_error(mock_env, respx_mock):
    respx_mock.post(STREAM).respond(403)
    with pytest.raises(httpx.HTTPStatusError, match="403"):
        await anext(GeminiClient().chat_stream("Hello"))


@pytest.mark.parametrize("system", [None, "Be brief"])
async def test_analyze_image_encodes_bytes_and_prompt(mock_env, respx_mock, system):
    route = respx_mock.post(GENERATE).respond(json={"candidates": [ANSWER]})
    assert await GeminiClient().analyze_image(b"abc", "Color?", mime_type="image/png", system=system) == "Blue"
    payload = json.loads(route.calls.last.request.content)
    assert payload.get("systemInstruction") == ({"parts": [{"text": system}]} if system else None)
    assert payload["contents"][0]["parts"] == [
        {"inlineData": {"mimeType": "image/png", "data": "YWJj"}},
        {"text": "Color?"},
    ]


async def test_generate_image_decodes_prediction(mock_env, respx_mock):
    route = respx_mock.post(f"{MODELS}/imagen-3.0-generate-002:predict").respond(
        json={"predictions": [{"bytesBase64Encoded": "AP8="}]}
    )
    assert await GeminiClient().generate_image("Sky", aspect_ratio="16:9") == b"\x00\xff"
    assert json.loads(route.calls.last.request.content) == {
        "instances": [{"prompt": "Sky"}],
        "parameters": {"aspectRatio": "16:9", "sampleCount": 1},
    }


def test_gemini_example_reports_response_and_missing_key(mock_env, monkeypatch, respx_mock, capsys):
    respx_mock.post(GENERATE).respond(json={"candidates": [ANSWER]})
    runpy.run_module("integrations.gemini_client", run_name="__main__")
    assert "Gemini: Blue" in capsys.readouterr().out

    monkeypatch.delenv("GOOGLE_API_KEY")
    runpy.run_module("integrations.gemini_client", run_name="__main__")
    assert "Установите GOOGLE_API_KEY" in capsys.readouterr().out
