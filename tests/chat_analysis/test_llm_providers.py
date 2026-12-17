"""Check the request and response contracts for each chat analysis provider."""

import sys
from unittest.mock import MagicMock, call, patch

import pytest

from chat_analysis import AnalyzerConfig, LLMAnalyzer
from chat_analysis.llm_providers import LLMProviderFactory


@pytest.fixture(params=["factory", "analyzer"])
def call_provider(request):
    """Exercise both the provider classes and the analyzer's built-in clients."""

    def invoke(name):
        config = AnalyzerConfig(llm_provider=name, model="test-model", temperature=0.8, max_tokens=125)
        if request.param == "factory":
            return LLMProviderFactory.create(name).call("hello", config)
        return LLMAnalyzer(config)._call_llm("hello")

    return invoke


def test_openai_request(call_provider, monkeypatch, mock_env):
    sdk = MagicMock()
    monkeypatch.setitem(sys.modules, "openai", sdk)
    create = sdk.OpenAI.return_value.chat.completions.create
    create.return_value.choices[0].message.content = "openai response"

    assert call_provider("openai") == "openai response"
    sdk.OpenAI.assert_called_once_with(api_key=mock_env["OPENAI_API_KEY"])
    messages = create.call_args.kwargs["messages"]
    assert messages[0]["role"] == "system" and "JSON" in messages[0]["content"]
    assert messages[1:] == [{"role": "user", "content": "hello"}]
    create.assert_called_once_with(model="test-model", messages=messages, temperature=0.8, max_tokens=125)


def test_claude_request(call_provider, monkeypatch, mock_env):
    sdk = MagicMock()
    monkeypatch.setitem(sys.modules, "anthropic", sdk)
    create = sdk.Anthropic.return_value.messages.create
    create.return_value.content[0].text = "claude response"

    assert call_provider("claude") == "claude response"
    sdk.Anthropic.assert_called_once_with(api_key=mock_env["ANTHROPIC_API_KEY"])
    create.assert_called_once_with(
        model="test-model", messages=[{"role": "user", "content": "hello"}], temperature=0.8, max_tokens=125
    )


@pytest.fixture
def gemini(monkeypatch, mock_env):
    google = MagicMock()
    sdk = google.generativeai
    monkeypatch.setitem(sys.modules, "google", google)
    monkeypatch.setitem(sys.modules, "google.generativeai", sdk)
    return sdk


def test_gemini_request(call_provider, gemini, mock_env):
    generate = gemini.GenerativeModel.return_value.generate_content
    generate.return_value.text = "gemini response"

    assert call_provider("gemini") == "gemini response"
    gemini.configure.assert_called_once_with(api_key=mock_env["GOOGLE_API_KEY"])
    gemini.GenerativeModel.assert_called_once_with("test-model")
    generate.assert_called_once_with("hello", generation_config={"temperature": 0.8, "max_output_tokens": 125})


def test_gemini_reuses_model_until_name_changes(gemini):
    provider = LLMProviderFactory.create("gemini")
    config = AnalyzerConfig(model="first")
    gemini.GenerativeModel.return_value._model_name = "first"

    provider.call("hello", config)
    provider.call("again", config)
    config.model = "second"
    provider.call("goodbye", config)
    assert gemini.GenerativeModel.call_args_list == [call("first"), call("second")]


def test_factory_rejects_unknown_provider_and_missing_key(monkeypatch):
    with pytest.raises(ValueError, match="Unsupported LLM provider: unknown"):
        LLMProviderFactory.create("unknown")
    monkeypatch.delenv("ANTHROPIC_API_KEY", raising=False)
    with pytest.raises(ValueError, match="ANTHROPIC_API_KEY"):
        LLMProviderFactory.create("claude")


def test_factory_registered_provider_receives_key(mock_env):
    replacement = MagicMock()
    with patch.dict(LLMProviderFactory._providers):
        LLMProviderFactory.register_provider("openai", replacement)
        assert LLMProviderFactory.create("openai") is replacement.return_value
    replacement.assert_called_once_with(mock_env["OPENAI_API_KEY"])
