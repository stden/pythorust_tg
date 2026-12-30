import asyncio
import json
import runpy
import sys
from datetime import datetime
from types import SimpleNamespace
from unittest.mock import MagicMock, AsyncMock, patch

import pytest

from chat_analysis.analyzer import ChatAnalyzer, AnalyzerConfig, run_cli
from chat_analysis.models import ChatAnalysisResult, Topic, ActivityMetrics


@pytest.fixture
def config(tmp_path):
    return AnalyzerConfig(output_dir=tmp_path / "output", verbose=False, llm_provider="openai", model="gpt-3.5-turbo")


@pytest.fixture
def analyzer(config):
    mock_openai = MagicMock()
    mock_anthropic = MagicMock()
    mock_google = MagicMock()

    with patch.dict(
        "sys.modules",
        {
            "openai": mock_openai,
            "anthropic": mock_anthropic,
            "google": mock_google,
            "google.generativeai": mock_google.generativeai,
        },
    ):
        return ChatAnalyzer(config)


@pytest.mark.asyncio
async def test_analyzer_init(tmp_path):
    output_dir = tmp_path / "custom_output"
    config = AnalyzerConfig(output_dir=output_dir)
    with patch.dict("sys.modules", {"openai": MagicMock()}):
        ChatAnalyzer(config)
    assert output_dir.exists()


@pytest.mark.asyncio
async def test_analyze_chat_success(analyzer):
    chat_id = "test_chat"

    # Mock MessageFetcher
    mock_fetcher = MagicMock()
    mock_messages = [MagicMock()]
    mock_fetcher.get_messages = AsyncMock(return_value=mock_messages)
    mock_fetcher.format_messages_for_llm = MagicMock(return_value="formatted text")
    mock_fetcher.get_metadata = MagicMock(return_value={"meta": "data"})
    mock_fetcher.__aenter__ = AsyncMock(return_value=mock_fetcher)

    # Mock LLMAnalyzer
    mock_result = ChatAnalysisResult(
        chat_name=chat_id,
        analyzed_at=datetime.now(),
        category="Tech",
        subcategories=["AI"],
        summary="A summary",
        sentiment="positive",
        activity_level="high",
        professionalism="professional",
        topics=[Topic(name="T1", mentions=5, sentiment="pos", key_message_ids=[123])],
        discussions=[],
        key_participants=[],
        insights=["I1"],
        activity_metrics=ActivityMetrics(
            total_messages=1,
            active_users=1,
            messages_per_day=1.0,
            avg_message_length=10.0,
            media_percentage=0.0,
            reactions_count=0,
        ),
    )

    with (
        patch("chat_analysis.analyzer.MessageFetcher", return_value=mock_fetcher),
        patch.object(analyzer.llm_analyzer, "analyze", return_value=mock_result),
    ):
        result = await analyzer.analyze_chat(chat_id)

        assert result == mock_result
        mock_fetcher.get_messages.assert_called_once_with(chat_id)
        analyzer.llm_analyzer.analyze.assert_called_once()

        # Check files were saved
        json_files = list(analyzer.config.output_dir.glob("*.json"))
        md_files = list(analyzer.config.output_dir.glob("*.md"))
        assert len(json_files) == 1
        assert len(md_files) == 1


@pytest.mark.asyncio
async def test_analyze_chat_no_messages(analyzer):
    with patch("chat_analysis.analyzer.MessageFetcher") as factory:
        fetcher = factory.return_value
        fetcher.__aenter__.return_value.get_messages = AsyncMock(return_value=[])
        with pytest.raises(ValueError, match="No messages found in chat 'empty_chat'"):
            await analyzer.analyze_chat("empty_chat")
        fetcher.__aexit__.assert_awaited_once()
        fetcher.__aenter__.return_value.format_messages_for_llm.assert_not_called()
    assert not list(analyzer.config.output_dir.iterdir())


@pytest.mark.parametrize(
    ("format_name", "quiet", "extensions"),
    [("both", False, {".json", ".md"}), ("markdown", False, {".md"}), ("json", True, {".json"})],
)
def test_cli_analysis(tmp_path, monkeypatch, capsys, mock_env, mock_telegram_client, format_name, quiet, extensions):
    prompt = tmp_path / "prompt.md"
    prompt.write_text("Summarize the meeting", encoding="utf-8")
    output = tmp_path / "results"
    args = ["analyze", "@team", "--prompt", str(prompt), "--output-dir", str(output), "--output-format", format_name]
    monkeypatch.setattr(sys, "argv", args + (["--quiet"] if quiet else []))

    telegram = mock_telegram_client
    telegram.connect = AsyncMock()
    message = SimpleNamespace(
        date=datetime(2025, 1, 1), id=1, sender=object(), message="Review the release", media=None, reactions=None
    )
    telegram.iter_messages.return_value.__aiter__.return_value = [message]
    monkeypatch.setattr("chat_analysis.fetcher.TelegramClient", MagicMock(return_value=telegram))
    openai = MagicMock()
    monkeypatch.setitem(sys.modules, "openai", openai)
    create = openai.OpenAI.return_value.chat.completions.create
    create.return_value.choices[0].message.content = json.dumps(
        {"topics": [{"name": "Release", "mentions": 1}], "insights": ["Review pending"], "summary": "New version"}
    )

    assert run_cli() == 0
    telegram.disconnect.assert_awaited_once()
    request = create.call_args.kwargs["messages"][-1]["content"]
    assert request.startswith("Summarize the meeting")
    assert "Unknown: Review the release" in request
    assert {path.suffix for path in output.iterdir()} == extensions
    for path in output.iterdir():
        assert "New version" in path.read_text(encoding="utf-8")
    stdout = capsys.readouterr().out
    if quiet:
        assert stdout == ""
    else:
        assert "ANALYSIS SUMMARY" in stdout
        assert "Release (1 mentions, neutral)" in stdout
        assert "Review pending" in stdout
        assert "Total Messages: 1" in stdout


def test_module_exits_on_missing_prompt(monkeypatch, tmp_path, capsys):
    monkeypatch.setattr(sys, "argv", ["analyze", "@team", "--prompt", str(tmp_path / "missing.md")])
    monkeypatch.delitem(sys.modules, "chat_analysis.analyzer")
    monkeypatch.setattr("builtins.exit", sys.exit)  # Keep pytest's stdin open.
    with patch("chat_analysis.fetcher.MessageFetcher") as fetcher, pytest.raises(SystemExit) as exc:
        runpy.run_module("chat_analysis.analyzer", run_name="__main__")
    assert exc.value.code == 1
    fetcher.assert_not_called()
    assert "Prompt file not found" in capsys.readouterr().out


@pytest.mark.parametrize("quiet", [True, False])
def test_cli_failure_traceback_only_in_verbose_mode(monkeypatch, capsys, quiet):
    monkeypatch.setattr(sys, "argv", ["analyze", "@team"] + (["--quiet"] if quiet else []))
    with patch("chat_analysis.analyzer.ChatAnalyzer", side_effect=OSError("read only")):
        assert run_cli() == 1
    captured = capsys.readouterr()
    assert "Error: read only" in captured.out
    assert ("Traceback" in captured.err) is (not quiet)


def test_save_results_sanitization(analyzer):
    result = ChatAnalysisResult(
        chat_name="chat/with:special*chars",
        analyzed_at=datetime(2023, 1, 1, 12, 0, 0),
        category="C",
        subcategories=[],
        summary="S",
        sentiment="P",
        topics=[],
        insights=[],
        activity_level="L",
        professionalism="P",
        discussions=[],
        key_participants=[],
        activity_metrics=ActivityMetrics(0, 0, 0, 0, 0, 0),
    )

    asyncio.run(analyzer._save_results(result, result.chat_name))

    # Filename should be sanitized
    expected_part = "chat_with_special_chars"
    json_files = list(analyzer.config.output_dir.glob(f"*{expected_part}*.json"))
    assert len(json_files) == 1
    assert "20230101_120000" in json_files[0].name
