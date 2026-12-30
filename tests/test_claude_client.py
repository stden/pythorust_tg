"""Offline checks for the Anthropic Messages API adapter."""

import json
import runpy

import httpx
import pytest

from integrations.claude_client import ClaudeClient, ClaudeMessage, ClaudeResponse, quick_chat

MESSAGES_URL = "https://api.anthropic.com/v1/messages"
REPLY = {
    "content": [{"text": "Blue"}],
    "model": "claude-revision",
    "usage": {"input_tokens": 8, "output_tokens": 1},
    "stop_reason": "end_turn",
}


def test_claude_requires_key(monkeypatch):
    monkeypatch.delenv("ANTHROPIC_API_KEY", raising=False)
    with pytest.raises(ValueError, match="ANTHROPIC_API_KEY"):
        ClaudeClient()


async def test_quick_chat_resolves_alias_and_sends_only_current_message(mock_env, respx_mock):
    route = respx_mock.post(MESSAGES_URL).respond(json=REPLY)
    assert await quick_chat("Color?", model="claude-3-haiku") == "Blue"

    request = route.calls.last.request
    assert request.headers["x-api-key"] == mock_env["ANTHROPIC_API_KEY"]
    assert request.headers["anthropic-version"] == "2023-06-01"
    payload = json.loads(request.content)
    assert payload["model"] == "claude-3-haiku-20240307"
    assert payload["messages"] == [{"role": "user", "content": "Color?"}]
    assert "system" not in payload


async def test_chat_full_preserves_history_and_usage(mock_env, respx_mock):
    route = respx_mock.post(MESSAGES_URL).respond(json=REPLY)
    client = ClaudeClient(model="custom", max_tokens=50, temperature=0)
    response = await client.chat_full("Color?", system="Be brief", history=[ClaudeMessage("assistant", "Sky")])

    assert response == ClaudeResponse("Blue", "claude-revision", 8, 1, "end_turn")
    assert json.loads(route.calls.last.request.content) == {
        "model": "custom",
        "max_tokens": 50,
        "temperature": 0,
        "system": "Be brief",
        "messages": [{"role": "assistant", "content": "Sky"}, {"role": "user", "content": "Color?"}],
    }


async def test_chat_stream_yields_only_text_deltas(mock_env, respx_mock):
    route = respx_mock.post(MESSAGES_URL).respond(
        text='event: message_start\ndata: {"type":"message_start"}\n\n'
        'data: {"type":"content_block_delta","delta":{"text":"Bl"}}\n\n'
        'data: {"type":"content_block_delta","delta":{"text":"ue"}}\n'
    )
    stream = ClaudeClient().chat_stream("Color?", system="Be brief", history=[ClaudeMessage("assistant", "Sky")])
    assert [chunk async for chunk in stream] == ["Bl", "ue"]
    payload = json.loads(route.calls.last.request.content)
    assert payload["stream"] is True
    assert payload["system"] == "Be brief"
    assert payload["messages"] == [{"role": "assistant", "content": "Sky"}, {"role": "user", "content": "Color?"}]


async def test_chat_stream_raises_on_rate_limit(mock_env, respx_mock):
    respx_mock.post(MESSAGES_URL).respond(429)
    with pytest.raises(httpx.HTTPStatusError, match="429"):
        await anext(ClaudeClient().chat_stream("Hello"))


@pytest.mark.parametrize(
    ("image", "source", "system"),
    [
        ("https://example.org/a.png", {"type": "url", "url": "https://example.org/a.png"}, None),
        ("data:image/png;base64,YQ==", {"type": "base64", "media_type": "image/png", "data": "YQ=="}, "Be brief"),
    ],
)
async def test_analyze_image_encodes_source(mock_env, respx_mock, image, source, system):
    route = respx_mock.post(MESSAGES_URL).respond(json=REPLY)
    assert await ClaudeClient().analyze_image(image, "Color?", system=system) == "Blue"
    payload = json.loads(route.calls.last.request.content)
    assert payload.get("system") == system
    assert payload["messages"][0]["content"] == [
        {"type": "image", "source": source},
        {"type": "text", "text": "Color?"},
    ]


def test_claude_example_reports_response_and_missing_key(mock_env, monkeypatch, respx_mock, capsys):
    respx_mock.post(MESSAGES_URL).respond(json=REPLY)
    runpy.run_module("integrations.claude_client", run_name="__main__")
    assert "Claude: Blue" in capsys.readouterr().out

    monkeypatch.delenv("ANTHROPIC_API_KEY")
    runpy.run_module("integrations.claude_client", run_name="__main__")
    assert "Установите ANTHROPIC_API_KEY" in capsys.readouterr().out
