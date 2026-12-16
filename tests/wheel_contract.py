"""Run with the isolated interpreter after installing the built wheel."""

import asyncio
import os
import sys
import tempfile
from contextlib import chdir
from importlib.machinery import ExtensionFileLoader
from pathlib import Path

import telegram_reader as reader
from telegram_reader import telegram_reader as native


def test_native_exports():
    assert isinstance(native.__loader__, ExtensionFileLoader)
    assert Path(native.__file__).resolve().is_relative_to(Path(sys.prefix).resolve()), native.__file__
    classes = {"ChatTarget", "Message", "SendResult", "SessionMetrics", "RetentionMetrics"}
    functions = {
        "check_session",
        "get_lock_file_path",
        "message_limit",
        "list_configured_chats",
        "resolve_chat",
        "fetch_messages",
        "send_message",
        "build_message_text",
        "collect_reactions_summary",
        "contains_phone",
        "detect_conversion",
        "is_meaningful_message",
        "parse_iso_datetime",
        "parse_reactions",
        "sanitize_filename",
    }
    assert set(reader.__all__) >= classes | functions
    for name in classes | functions:
        assert callable(getattr(reader, name)), name
        assert callable(getattr(native, name)), name
    for name in classes:
        assert getattr(reader, name) is getattr(native, name)


def test_native_conversions():
    assert reader.sanitize_filename("Мир! 🌐", max_length=5) == "Ми"
    assert reader.parse_iso_datetime("2024-02-29T13:02:09Z")["iso"] == "2024-02-29T13:02:09+00:00"
    assert reader.parse_iso_datetime("2024-02-30T00:00:00") is None
    reactions = [{"emoji": "👍", "count": 2}, {"emoji": "🔥", "count": 3}]
    assert reader.parse_reactions(reactions) == {"total": 5, "emojis": "👍🔥", "breakdown": reactions}
    assert reader.build_message_text(None, True) == "[Media]"
    assert reader.collect_reactions_summary(["👍", "🔥"]) == "👍🔥"
    assert reader.contains_phone("+49 123 456 7890")
    assert reader.detect_conversion("Хочу купить") == "purchase_intent"
    assert not reader.is_meaningful_message("  /start")

    session = reader.SessionMetrics(1, 2, "sample", "2024-01-01")
    session.attach_message("/start", "incoming")
    assert not session.is_engaged()
    session.attach_message("+49 123 456 7890", "incoming")
    assert session.is_engaged() and session.phone_shared and session.total_messages() == 2
    retention = reader.RetentionMetrics(10, 4)
    retention.d1_returned = 3
    assert retention.d1_rate() == 75.0


async def test_offline_session():
    with tempfile.TemporaryDirectory() as directory, chdir(directory):
        os.environ["TELEGRAM_SESSION_FILE"] = str(Path(directory, "absent.session"))
        Path("config.yml").write_text("chats:\n  news:\n    type: channel\n    id: 7000000001\n    title: Новости\n")
        expected = {"name": "news", "id": 7000000001, "type": "channel", "title": "Новости"}
        assert [chat.to_dict() for chat in reader.list_configured_chats()] == [expected]
        assert reader.resolve_chat(" news ").to_dict() == expected
        assert reader.resolve_chat("@sample").username == "sample"
        assert not reader.check_session()
        assert Path(reader.get_lock_file_path()) == Path(directory, "absent.lock").resolve()
        for operation in (reader.fetch_messages("news", limit=1), reader.send_message("news", "offline")):
            try:
                await operation
            except RuntimeError as error:
                assert "absent.session" in str(error), error
            else:
                raise AssertionError("Operation succeeded without a session")


if __name__ == "__main__":
    test_native_exports()
    test_native_conversions()
    asyncio.run(test_offline_session())
