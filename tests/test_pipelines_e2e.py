"""Cross-module integration and E2E pipeline tests."""

from __future__ import annotations

import json
import sqlite3
import threading
from contextlib import closing
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import parse_qs

import pytest
from telethon.tl.types import User

import ab_testing
from chat_analysis import AnalyzerConfig, ChatAnalyzer
from integrations import yandex_tts
from voice_utils import VoiceRecognizer


class _SQLiteCursorAdapter:
    """Adapt MySQL-style `%s` cursor calls to an SQLite DB connection."""

    def __init__(self, conn: sqlite3.Connection) -> None:
        self._conn = conn
        self._cur: sqlite3.Cursor | None = None

    def __enter__(self) -> _SQLiteCursorAdapter:
        self._cur = self._conn.cursor()
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        if self._cur is not None:
            self._cur.close()

    def execute(self, query: str, params=()) -> None:
        assert self._cur is not None
        if "CREATE TABLE IF NOT EXISTS bot_experiments" in query:
            self._cur.execute(
                """
                CREATE TABLE IF NOT EXISTS bot_experiments (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    bot_name TEXT NOT NULL,
                    experiment_name TEXT NOT NULL,
                    session_id INTEGER NULL,
                    user_id INTEGER NOT NULL,
                    variant TEXT NOT NULL,
                    conversion INTEGER DEFAULT 0,
                    conversion_reason TEXT NULL,
                    conversion_value INTEGER NULL,
                    assigned_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                    closed_at TIMESTAMP NULL
                )
                """
            )
            return
        self._cur.execute(query.replace("%s", "?"), tuple(params))

    def fetchone(self):
        assert self._cur is not None
        row = self._cur.fetchone()
        return dict(row) if row is not None else None


class _SQLiteConnProxy:
    def __init__(self, raw: sqlite3.Connection) -> None:
        self._raw = raw

    def cursor(self) -> _SQLiteCursorAdapter:
        return _SQLiteCursorAdapter(self._raw)

    def commit(self) -> None:
        self._raw.commit()


class _SQLiteDbAdapter:
    """Expose `.ensure_connection()` / `.conn.cursor()` over SQLite."""

    def __init__(self, db_path: Path) -> None:
        self._raw = sqlite3.connect(db_path)
        self._raw.row_factory = sqlite3.Row
        self.conn = _SQLiteConnProxy(self._raw)

    def ensure_connection(self) -> None:
        return None

    def close(self) -> None:
        self._raw.close()


def _start_local_api_server():
    """Run an offline HTTP server stubbing OpenAI chat/whisper and Yandex TTS."""
    requests_seen: list[dict] = []

    chat_response = {
        "id": "chatcmpl-e2e",
        "object": "chat.completion",
        "created": 1700000000,
        "model": "gpt-4o-mini",
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": json.dumps(
                        {
                            "category": "Engineering",
                            "subcategories": ["Testing", "CI"],
                            "sentiment": "positive",
                            "activity_level": "high",
                            "professionalism": "professional",
                            "topics": [
                                {
                                    "name": "Test Automation",
                                    "mentions": 2,
                                    "sentiment": "positive",
                                    "key_message_ids": [1, 2],
                                }
                            ],
                            "discussions": [
                                {
                                    "title": "Release Pipeline",
                                    "date": "2026-05-01",
                                    "participants": ["Alice Tester"],
                                    "messages_count": 2,
                                    "summary": "Planned integration tests.",
                                }
                            ],
                            "key_participants": [
                                {"name": "Alice Tester", "message_count": 2, "engagement_score": 9.5}
                            ],
                            "summary": "Team aligned on automated integration tests.",
                            "insights": ["Strong focus on verification."],
                            "recommendations": ["Keep E2E offline."],
                        }
                    ),
                },
                "finish_reason": "stop",
            }
        ],
        "usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30},
    }

    class _Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw_body = self.rfile.read(length)
            requests_seen.append(
                {
                    "path": self.path,
                    "auth": self.headers.get("Authorization"),
                    "body": raw_body,
                }
            )
            if self.path == "/v1/chat/completions":
                payload = json.dumps(chat_response).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(payload)
                return
            if self.path == "/v1/audio/transcriptions":
                payload = json.dumps({"text": "  Привет, тестовый запуск  "}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(payload)
                return
            if self.path == "/tts":
                self.send_response(200)
                self.send_header("Content-Type", "audio/mpeg")
                self.end_headers()
                self.wfile.write(b"ID3-SYNTH-AUDIO")
                return
            self.send_response(404)
            self.end_headers()

        def log_message(self, *_args) -> None:
            return None

    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, requests_seen


@pytest.mark.integration
def test_ab_testing_sqlite_e2e_lifecycle(tmp_path: Path, monkeypatch) -> None:
    db_file = tmp_path / "experiments.sqlite"
    db = _SQLiteDbAdapter(db_file)
    try:
        variants = [
            ab_testing.PromptVariant("control", "Standard prompt", weight=1.0),
            ab_testing.PromptVariant("challenger", "Warm prompt", weight=3.0),
        ]
        monkeypatch.setattr(ab_testing.random, "uniform", lambda _a, _b: 3.5)

        first_mgr = ab_testing.ABTestManager(db, "sales_bot", "opening_tone", variants)
        assigned = first_mgr.get_or_assign_variant(user_id=7001, session_id=9001)
        assert assigned.name == "challenger"

        # Re-create manager to verify persisted SQLite state survives across instances.
        second_mgr = ab_testing.ABTestManager(db, "sales_bot", "opening_tone", variants)
        persisted = second_mgr.get_or_assign_variant(user_id=7001, session_id=9001)
        assert persisted.name == "challenger"

        reason = second_mgr.detect_and_mark_conversion(9001, "БЕРУ! +372 5550101")
        assert reason == "phone_shared"
        second_mgr.mark_conversion(9001, reason, conversion_value=199)
        second_mgr.close_assignment(9001)
    finally:
        db.close()

    with closing(sqlite3.connect(db_file)) as check_conn:
        rows = check_conn.execute(
            "SELECT variant, conversion, conversion_reason, conversion_value, closed_at FROM bot_experiments"
        ).fetchall()
    assert len(rows) == 1
    assert rows[0][:4] == ("challenger", 1, "phone_shared", 199)
    assert rows[0][4] is not None


@pytest.mark.integration
async def test_chat_analysis_end_to_end_pipeline(tmp_path: Path, monkeypatch) -> None:
    server, seen = _start_local_api_server()
    base_url = f"http://127.0.0.1:{server.server_address[1]}"

    try:
        monkeypatch.delenv("CHAT_ANALYZER_LLM_PROVIDER", raising=False)
        monkeypatch.delenv("CHAT_ANALYZER_MODEL", raising=False)
        monkeypatch.setenv("OPENAI_API_KEY", "test-openai-key")
        monkeypatch.setenv("OPENAI_BASE_URL", f"{base_url}/v1")
        monkeypatch.setenv("TELEGRAM_API_ID", "12345")
        monkeypatch.setenv("TELEGRAM_API_HASH", "test-api-hash")

        sender = User(id=101, first_name="Alice", last_name="Tester", bot=False)
        fake_messages = [
            SimpleNamespace(
                id=1,
                date=datetime(2026, 5, 1, 10, 0, tzinfo=timezone.utc),
                message="Discussing deployment automation and test pipelines.",
                sender=sender,
                reactions=None,
                media=None,
            ),
            SimpleNamespace(
                id=2,
                date=datetime(2026, 5, 1, 10, 5, tzinfo=timezone.utc),
                message="Let us add integration tests for the release flow.",
                sender=sender,
                reactions=None,
                media=None,
            ),
        ]

        class _FakeTelegramClient:
            def __init__(self, *_args, **_kwargs) -> None:
                pass

            async def connect(self) -> None:
                return None

            async def disconnect(self) -> None:
                return None

            async def is_user_authorized(self) -> bool:
                return True

            async def get_entity(self, identifier: str):
                return SimpleNamespace(title=identifier)

            async def iter_messages(self, *_args, **_kwargs):
                for msg in fake_messages:
                    yield msg

        import chat_analysis.fetcher as fetcher_mod

        monkeypatch.setattr(fetcher_mod, "TelegramClient", _FakeTelegramClient)

        cfg = AnalyzerConfig(llm_provider="openai", output_dir=tmp_path, output_format="both", verbose=False)
        analyzer = ChatAnalyzer(cfg)
        result = await analyzer.analyze_chat("eng_chat", prompt_template="Analyze messages.")

        assert result.category == "Engineering"
        assert result.activity_metrics.total_messages == 2
        assert list(tmp_path.glob("eng_chat_*.json"))
        assert list(tmp_path.glob("eng_chat_*.md"))
        assert [r["path"] for r in seen] == ["/v1/chat/completions"]
    finally:
        server.shutdown()
        server.server_close()


@pytest.mark.integration
async def test_voice_recognition_to_yandex_tts_e2e(tmp_path: Path, monkeypatch) -> None:
    server, seen = _start_local_api_server()
    base_url = f"http://127.0.0.1:{server.server_address[1]}"

    try:
        monkeypatch.setenv("OPENAI_BASE_URL", f"{base_url}/v1")
        recognizer = VoiceRecognizer(api_key="whisper-test-key", language="ru")
        transcript = await recognizer.transcribe_bytes(b"FAKE-OGG-DATA", format="ogg")
        assert transcript == "Привет, тестовый запуск"

        monkeypatch.setattr(yandex_tts, "YANDEX_API_KEY", "yandex-test-key")
        monkeypatch.setattr(yandex_tts, "YANDEX_IAM_TOKEN", "")
        monkeypatch.setattr(yandex_tts, "YANDEX_FOLDER_ID", "folder-42")
        monkeypatch.setattr(yandex_tts, "TTS_URL", f"{base_url}/tts")

        out_audio = tmp_path / "reply.mp3"
        saved_path = yandex_tts.text_to_speech(transcript, str(out_audio), format="mp3")
        assert Path(saved_path).read_bytes() == b"ID3-SYNTH-AUDIO"
        assert [r["path"] for r in seen] == ["/v1/audio/transcriptions", "/tts"]
        assert seen[1]["auth"] == "Api-Key yandex-test-key"
        tts_form = parse_qs(seen[1]["body"].decode("utf-8"))
        assert tts_form["text"] == ["Привет, тестовый запуск"]
        assert tts_form["folderId"] == ["folder-42"]
    finally:
        server.shutdown()
        server.server_close()
