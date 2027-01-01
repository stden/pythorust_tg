"""Whisper and Telegram voice handling with local audio and fake clients."""

import runpy
import sys
from importlib import import_module
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

import httpx
import pytest

import voice_utils as voice


@pytest.fixture
def transcriptions(monkeypatch, mock_env):
    create = AsyncMock(return_value=SimpleNamespace(text=" hello \n"))
    client = Mock()
    client.return_value.audio.transcriptions.create = create
    monkeypatch.setattr(voice, "AsyncOpenAI", client)
    monkeypatch.setattr(voice, "_default_recognizer", None)
    return create


def test_recognizer_requires_sdk_and_key(monkeypatch):
    monkeypatch.delenv("OPENAI_API_KEY", raising=False)
    with pytest.raises(ValueError, match="OPENAI_API_KEY"):
        voice.VoiceRecognizer()
    with patch.dict(sys.modules, {"openai": None}):
        sys.modules.pop("voice_utils")
        with pytest.raises(ImportError, match="openai package required"):
            import_module("voice_utils").VoiceRecognizer()


def test_voice_example_lists_supported_formats(monkeypatch, mock_env, capsys):
    client = Mock()
    monkeypatch.setattr(voice.openai, "AsyncOpenAI", client)
    runpy.run_path(voice.__file__, run_name="__main__")
    client.assert_called_once_with(api_key=mock_env["OPENAI_API_KEY"])
    assert "ogg" in capsys.readouterr().out
    client.return_value.audio.transcriptions.create.assert_not_called()


async def test_quick_transcription_reuses_client_for_bytes_and_files(tmp_path, transcriptions, mock_env):
    path = tmp_path / "sample.WAV"
    path.write_bytes(b"sample")

    def transcribe(*, file, model):
        assert model == "whisper-1"
        assert file.read() == b"sample"
        return SimpleNamespace(text="  hello\n")

    transcriptions.side_effect = transcribe
    assert await voice.transcribe(b"sample", ".OGG") == "hello"
    uploaded = transcriptions.await_args.kwargs["file"]
    assert uploaded.closed and uploaded.name.endswith(".ogg")
    assert not Path(uploaded.name).exists()
    assert await voice.transcribe(path) == "hello"
    assert path.exists()
    voice.AsyncOpenAI.assert_called_once_with(api_key=mock_env["OPENAI_API_KEY"])


async def test_language_and_prompt_can_be_overridden(tmp_path, transcriptions, caplog):
    recognizer = voice.VoiceRecognizer(api_key="explicit", model="custom", language="de", prompt="Morgen")
    voice.AsyncOpenAI.assert_called_once_with(api_key="explicit")
    file = tmp_path / "sound.raw"
    with pytest.raises(FileNotFoundError, match="sound.raw"):
        await recognizer.transcribe_file(file)
    file.touch()
    assert await recognizer.transcribe_file(file) == "hello"
    options = transcriptions.await_args.kwargs
    assert (options["language"], options["prompt"], options["model"]) == ("de", "Morgen", "custom")
    assert "Format 'raw'" in caplog.text

    await recognizer.transcribe_bytes(b"sound", "pcm", language="en", prompt="Morning")
    options = transcriptions.await_args.kwargs
    assert (options["language"], options["prompt"]) == ("en", "Morning")
    assert "Format 'pcm'" in caplog.text


@pytest.mark.parametrize("api_error", [True, False])
async def test_failed_transcription_propagates_error_and_removes_upload(api_error, transcriptions, caplog):
    request = httpx.Request("POST", "https://example.org/transcriptions")
    error = voice.openai.APIError("offline", request, body=None) if api_error else OSError("offline")
    transcriptions.side_effect = error
    with pytest.raises(type(error), match="offline"):
        await voice.TelegramVoiceHandler().process_audio_bytes(b"recording", "mp3")
    uploaded = transcriptions.await_args.kwargs["file"]
    assert uploaded.closed and not Path(uploaded.name).exists()
    assert ("OpenAI API error" if api_error else "Transcription error") in caplog.text


@pytest.mark.parametrize("adapter", ["aiogram", "ptb"])
async def test_telegram_voice_download_and_cleanup(adapter):
    recognizer = AsyncMock()
    recognizer.transcribe_file.return_value = "hello"
    handler = voice.TelegramVoiceHandler(recognizer)
    message = SimpleNamespace(voice=None)
    bot = AsyncMock()
    remote = bot.get_file.return_value
    remote.file_path = "remote/voice.ogg"
    if adapter == "aiogram":
        process = handler.process_voice_aiogram
        args = (message, bot)
        download = bot.download_file
    else:
        process = handler.process_voice_ptb
        args = (SimpleNamespace(message=message), SimpleNamespace(bot=bot))
        download = remote.download_to_drive

    with pytest.raises(ValueError, match="no voice"):
        await process(*args)
    bot.get_file.assert_not_awaited()

    def write_audio(*args):
        Path(args[-1]).write_bytes(b"recording")

    def interrupt_download(*args):
        write_audio(*args)
        raise OSError("interrupted")

    download.side_effect = write_audio
    message.voice = SimpleNamespace(file_id="recording", duration=3)
    assert await process(*args) == ("hello", 3)
    bot.get_file.assert_awaited_once_with("recording")
    path = recognizer.transcribe_file.await_args.args[0]
    assert download.await_args.args[-1] == path
    assert not Path(path).exists()

    download.side_effect = interrupt_download
    with pytest.raises(OSError, match="interrupted"):
        await process(*args)
    assert not Path(download.await_args.args[-1]).exists()
    recognizer.transcribe_file.assert_awaited_once()
