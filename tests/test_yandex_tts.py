"""SpeechKit request and local audio file handling without network calls."""

import runpy
from importlib import import_module
from unittest.mock import Mock

import pytest


@pytest.fixture
def speechkit(mock_env, monkeypatch):
    module = import_module("integrations.yandex_tts")
    post = Mock(return_value=Mock(status_code=200, content=b"audio"))
    monkeypatch.setattr(module.requests, "post", post)
    return module


def test_speechkit_requires_credentials(speechkit, monkeypatch, tmp_path):
    monkeypatch.setattr(speechkit, "YANDEX_API_KEY", "")
    with pytest.raises(ValueError, match="YANDEX_API_KEY"):
        speechkit.text_to_speech("Hi", str(tmp_path / "voice.mp3"))
    speechkit.requests.post.assert_not_called()


def test_text_to_speech_sends_voice_settings_and_writes_response(speechkit, tmp_path, mock_env):
    path = tmp_path / "speech.ogg"
    result = speechkit.text_to_speech("Hi", str(path), voice="test", emotion="good", speed=1.5, format="oggopus")
    assert result == str(path)
    assert path.read_bytes() == b"audio"
    speechkit.requests.post.assert_called_once_with(
        speechkit.TTS_URL,
        headers={"Authorization": f"Api-Key {mock_env['YANDEX_API_KEY']}"},
        data={
            "text": "Hi",
            "lang": "ru-RU",
            "voice": "test",
            "emotion": "good",
            "speed": "1.5",
            "format": "oggopus",
            "folderId": mock_env["YANDEX_FOLDER_ID"],
        },
    )


def test_ssml_synthesis_prefers_iam_token(speechkit, tmp_path, mock_env, monkeypatch):
    monkeypatch.setattr(speechkit, "YANDEX_IAM_TOKEN", "test-token")
    path = tmp_path / "speech.mp3"
    ssml = "<speak>Hello</speak>"
    assert speechkit.text_to_speech_ssml(ssml, str(path)) == str(path)
    assert path.read_bytes() == b"audio"
    speechkit.requests.post.assert_called_once_with(
        speechkit.TTS_URL,
        headers={"Authorization": "Bearer test-token"},
        data={
            "ssml": ssml,
            "lang": "ru-RU",
            "voice": "neutral",
            "format": "mp3",
            "folderId": mock_env["YANDEX_FOLDER_ID"],
        },
    )


@pytest.mark.parametrize(("response", "expected"), [({"result": "two"}, "two"), ({}, "")])
def test_speech_to_text_sends_bytes_and_recognizes_silence(speechkit, tmp_path, mock_env, response, expected):
    path = tmp_path / "input.ogg"
    path.write_bytes(b"\x00\x01")
    speechkit.requests.post.return_value.json.return_value = response
    assert speechkit.speech_to_text(str(path), language="en-US", topic="numbers") == expected
    speechkit.requests.post.assert_called_once_with(
        speechkit.STT_URL,
        headers={"Authorization": f"Api-Key {mock_env['YANDEX_API_KEY']}"},
        params={"lang": "en-US", "topic": "numbers", "folderId": mock_env["YANDEX_FOLDER_ID"]},
        data=b"\x00\x01",
    )


@pytest.mark.parametrize("method", ["text_to_speech", "text_to_speech_ssml"])
def test_failed_synthesis_leaves_existing_file_intact(speechkit, tmp_path, method):
    path = tmp_path / "voice.mp3"
    path.write_bytes(b"original")
    speechkit.requests.post.return_value = Mock(status_code=429, text="slow down")
    with pytest.raises(Exception, match="Yandex TTS error: 429 - slow down"):
        getattr(speechkit, method)("text", str(path))
    assert path.read_bytes() == b"original"


def test_failed_recognition_reports_service_error(speechkit, tmp_path):
    path = tmp_path / "empty.ogg"
    path.touch()
    speechkit.requests.post.return_value = Mock(status_code=400, text="empty input")
    with pytest.raises(Exception, match="Yandex STT error: 400 - empty input"):
        speechkit.speech_to_text(str(path))


def test_list_voices_prints_registered_descriptions(speechkit, monkeypatch, capsys):
    monkeypatch.setattr(speechkit, "VOICES_RU", {"test": "demo voice"})
    speechkit.list_voices()
    assert "test: demo voice" in capsys.readouterr().out


@pytest.mark.parametrize(
    ("status", "expected"),
    [(None, "Credentials не установлены"), (200, "Аудио сохранено"), (403, "Yandex TTS error: 403")],
)
def test_speechkit_example_handles_credentials_and_service_errors(
    speechkit, monkeypatch, tmp_path, capsys, status, expected
):
    if status is None:
        monkeypatch.delenv("YANDEX_API_KEY")
    speechkit.requests.post.return_value.status_code = status
    output = tmp_path / "example.mp3"
    # Redirect the example's fixed output path without replacing open in other modules.
    runpy.run_path(speechkit.__file__, run_name="__main__", init_globals={"open": lambda path, mode: output.open(mode)})
    assert expected in capsys.readouterr().out
    assert speechkit.requests.post.called == (status is not None)
    if status == 200:
        assert output.read_bytes() == b"audio"
    else:
        assert not output.exists()
