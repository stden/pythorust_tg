"""Check the legacy OpenAI helper contracts with the SDK boundary mocked."""

from importlib import import_module
from unittest.mock import AsyncMock, Mock

import pytest


@pytest.fixture
def api(mock_env, monkeypatch):
    # The helper reads these defaults on import. Keep local .env files out of the tests.
    monkeypatch.setattr("dotenv.load_dotenv", lambda: False)
    monkeypatch.setenv("OPENAI_MODEL", "test-model")
    monkeypatch.setenv("OPENAI_TIMEOUT", "15")
    monkeypatch.setenv("OPENAI_TEMPERATURE", "0.5")
    module = import_module("integrations.openai_client")
    monkeypatch.setattr(module, "AsyncOpenAI", Mock())
    monkeypatch.setattr(module, "OpenAI", Mock())
    return module


def test_openai_requires_key_for_both_clients(api, monkeypatch):
    monkeypatch.delenv("OPENAI_API_KEY")
    with pytest.raises(ValueError, match="OPENAI_API_KEY"):
        api.OpenAIClient()
    with pytest.raises(ValueError, match="OPENAI_API_KEY"):
        api.transcribe_audio("missing.ogg")


async def test_chat_completion_preserves_raw_response_and_overrides(api, mock_env):
    client = api.OpenAIClient()
    api.AsyncOpenAI.assert_called_once_with(api_key=mock_env["OPENAI_API_KEY"], timeout=15)
    create = client.client.chat.completions.create = AsyncMock()
    messages = [{"role": "user", "content": "Hello"}]
    result = await client.chat_completion(messages, model="other", temperature=0, seed=3)
    assert result is create.return_value
    create.assert_awaited_once_with(messages=messages, model="other", temperature=0, seed=3)


async def test_chat_completion_extracts_text_and_forwards_options(api):
    create = api.AsyncOpenAI.return_value.chat.completions.create = AsyncMock()
    create.return_value.choices = [Mock()]
    create.return_value.choices[0].message.content = "Hi"
    messages = [{"role": "user", "content": "Hello"}]
    assert await api.chat_completion(messages, api_key="override", max_tokens=50, top_p=0.8) == "Hi"
    api.AsyncOpenAI.assert_called_once_with(api_key="override", timeout=15)
    create.assert_awaited_once_with(messages=messages, model="test-model", temperature=0.5, max_tokens=50, top_p=0.8)


@pytest.mark.parametrize("context", ["", "Returning customer"])
async def test_sales_agent_adds_optional_context_only_to_system_prompt(api, monkeypatch, context):
    completion = AsyncMock(return_value="Welcome")
    monkeypatch.setattr(api, "chat_completion", completion)
    assert await api.sales_agent_response("Hello", context) == "Welcome"
    system, user = completion.await_args.args[0]
    assert system["role"] == "system"
    if context:
        assert system["content"].endswith(f"Контекст: {context}")
    else:
        assert "Контекст:" not in system["content"]
    assert user == {"role": "user", "content": "Hello"}
    assert completion.await_args.kwargs == {"temperature": 0.8}


def test_transcribe_audio_reads_binary_input_and_closes_file(api, tmp_path):
    path = tmp_path / "voice.ogg"
    path.write_bytes(b"\x00\xff")
    transcribe = api.OpenAI.return_value.audio.transcriptions.create

    def recognize(*, model, language, file):
        assert (model, language, file.read()) == ("whisper-1", "en", b"\x00\xff")
        return Mock(text="Hello")

    transcribe.side_effect = recognize
    assert api.transcribe_audio(str(path), language="en", api_key="explicit") == "Hello"
    api.OpenAI.assert_called_once_with(api_key="explicit")
    assert transcribe.call_args.kwargs["file"].closed


def test_text_to_speech_streams_to_requested_path(api, mock_env, tmp_path):
    path = str(tmp_path / "speech.mp3")
    create = api.OpenAI.return_value.audio.speech.create
    assert api.text_to_speech("Hello", path, voice="echo") == path
    api.OpenAI.assert_called_once_with(api_key=mock_env["OPENAI_API_KEY"])
    create.assert_called_once_with(model="tts-1", voice="echo", input="Hello")
    create.return_value.stream_to_file.assert_called_once_with(path)
