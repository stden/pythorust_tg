"""Exercise the real MCP handlers with isolated Telegram helpers and session files."""

import fcntl
import importlib
import runpy
import sys
from datetime import datetime, timezone
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, Mock, call

import pytest
import yaml


@pytest.fixture
def mcp(monkeypatch, tmp_path, mock_telegram_client):
    export_helpers = ModuleType("chat_export_utils")
    export_helpers.collect_reaction_breakdown = Mock(return_value={"👍": 2})
    export_helpers.load_chats_from_config = Mock(return_value={})
    export_helpers.resolve_sender_name = AsyncMock(return_value="Test sender")
    session_helpers = ModuleType("telegram_session")
    mock_telegram_client.__aexit__.return_value = False
    session_helpers.LOCK_FILE = tmp_path / "session.lock"
    session_helpers.get_client = Mock(return_value=mock_telegram_client)
    session_helpers.known_senders = {101: "Test sender"}
    monkeypatch.setitem(sys.modules, "chat_export_utils", export_helpers)
    monkeypatch.setitem(sys.modules, "telegram_session", session_helpers)
    monkeypatch.delitem(sys.modules, "mcp_telegram_server", raising=False)
    monkeypatch.setattr("dotenv.load_dotenv", lambda: False)
    monkeypatch.setenv("MCP_TELEGRAM_LIMIT", "2")
    monkeypatch.setenv("MCP_TELEGRAM_MAX_LIMIT", "10")
    monkeypatch.setenv("MCP_TELEGRAM_LOCK_RETRY", "0")

    module = importlib.import_module("mcp_telegram_server")
    module.CONFIG_PATH = tmp_path / "config.yml"
    try:
        yield module
    finally:
        sys.modules.pop("mcp_telegram_server", None)


def test_mcp_entrypoint_starts_registered_server(mcp, monkeypatch):
    run = Mock()
    monkeypatch.setattr(mcp.MCPServer, "run", run)
    runpy.run_path(mcp.__file__, run_name="__main__")
    run.assert_called_once_with()


async def test_mcp_server_registers_tools_without_exposing_context(mcp):
    tools = {tool.name: tool for tool in await mcp.server.list_tools()}
    assert set(tools) == {"list_configured_chats", "fetch_recent_messages", "send_message"}
    assert "ctx" not in tools["fetch_recent_messages"].input_schema["properties"]
    resources = await mcp.server.list_resources()
    assert [str(resource.uri) for resource in resources] == ["resource://telegram/chats"]


def test_chat_resource_matches_list_without_opening_session(mcp):
    mcp.CONFIG_PATH.write_text("chats:\n  news: {type: channel, id: 7, title: News}\n  bot: {username: demo}\n")
    mcp.load_chats_from_config.return_value = {"news": 7, "bot": "@demo"}
    expected = [
        {"name": "news", "type": "channel", "id": 7, "title": "News"},
        {"name": "bot", "type": "unknown", "username": "demo"},
    ]
    assert mcp.list_configured_chats() == expected
    assert yaml.safe_load(mcp.configured_chats_resource()) == {"configured": expected, "source": str(mcp.CONFIG_PATH)}
    assert mcp._resolve_chat(" bot ").target == "@demo"
    with pytest.raises(ValueError, match="Available: bot, news"):
        mcp._resolve_chat("missing")
    mcp.get_client.assert_not_called()


def test_missing_or_invalid_config_lists_no_chats(mcp):
    assert mcp.list_configured_chats() == []
    mcp.load_chats_from_config.assert_not_called()
    mcp.CONFIG_PATH.touch()
    mcp.load_chats_from_config.side_effect = ValueError("invalid")
    assert mcp.list_configured_chats() == []
    mcp.load_chats_from_config.assert_called_once_with(str(mcp.CONFIG_PATH), silent_missing=True, skip_invalid=True)


async def test_fetch_clamps_limit_and_reports_progress(mcp, mock_telegram_client, sample_telegram_message):
    client = mock_telegram_client
    message = sample_telegram_message
    message.date = datetime(2026, 1, 1, tzinfo=timezone.utc)
    message.message = None
    message.media = object()
    client.get_messages.return_value = [message]
    ctx = SimpleNamespace(report_progress=AsyncMock())
    result = await mcp.fetch_recent_messages(" @demo ", 999, ctx)
    client.get_entity.assert_awaited_once_with("@demo")
    client.get_messages.assert_awaited_once_with(client.get_entity.return_value, limit=10)
    assert ctx.report_progress.await_args_list == [
        call(0, 10, message="Reading last 10 messages from @demo"),
        call(10, 10, message="Messages loaded"),
    ]
    assert result == {
        "chat": {"name": "@demo", "type": "username", "username": "demo"},
        "limit": 10,
        "messages": [
            {
                "id": message.id,
                "sender_id": message.sender_id,
                "sender": "Test sender",
                "date": "2026-01-01T00:00:00+00:00",
                "text": message.raw_text,
                "reply_to": None,
                "views": message.views,
                "forwards": message.forwards,
                "reactions": {"👍": 2},
                "has_media": True,
            }
        ],
    }
    cache = mcp.resolve_sender_name.await_args.args[1]
    assert cache == mcp.known_senders and cache is not mcp.known_senders
    assert not mcp.LOCK_FILE.exists()


async def test_fetch_without_progress_uses_minimum_limit(mcp, mock_telegram_client):
    mock_telegram_client.get_messages.return_value = []
    result = await mcp.fetch_recent_messages("123", 0)
    assert result["limit"] == 1
    assert result["messages"] == []


async def test_send_silent_reply_to_numeric_id(mcp, mock_telegram_client):
    client = mock_telegram_client
    client.send_message.return_value = SimpleNamespace(id=42, date=datetime(2026, 1, 1, tzinfo=timezone.utc))
    sent = await mcp.send_message("123", " hi ", reply_to=9, silent=True)
    client.get_entity.assert_awaited_once_with(123)
    client.send_message.assert_awaited_once_with(client.get_entity.return_value, "hi", reply_to=9, silent=True)
    assert sent == {
        "chat": {"name": "123", "type": "user", "id": 123},
        "message_id": 42,
        "date": "2026-01-01T00:00:00+00:00",
        "reply_to": 9,
        "silent": True,
    }


async def test_invalid_input_never_opens_session(mcp):
    with pytest.raises(ValueError, match="cannot be empty"):
        await mcp.send_message("@demo", "  ")
    with pytest.raises(ValueError, match="identifier is required"):
        await mcp.fetch_recent_messages(" ")
    mcp.get_client.assert_not_called()


@pytest.mark.parametrize("missing", [False, True])
async def test_session_errors_release_lock_without_sending(mcp, mock_telegram_client, missing):
    if missing:
        mcp.get_client.side_effect = SystemExit(1)
    else:
        mock_telegram_client.is_user_authorized.return_value = False
    with pytest.raises(RuntimeError, match="init-session" if missing else "not authorized"):
        await mcp.send_message("@demo", "Hello")
    mock_telegram_client.send_message.assert_not_awaited()
    assert not mcp.LOCK_FILE.exists()


async def test_lock_retries_contention_and_tolerates_removed_file(mcp):
    with mcp.LOCK_FILE.open("w") as owner:
        fcntl.flock(owner, fcntl.LOCK_EX)
        sleep = AsyncMock(side_effect=lambda delay: fcntl.flock(owner, fcntl.LOCK_UN))
        mcp.asyncio = SimpleNamespace(sleep=sleep)
        async with mcp.AsyncSessionLock(mcp.LOCK_FILE, retry_seconds=0.1) as lock:
            sleep.assert_awaited_once_with(0.1)
            mcp.LOCK_FILE.unlink()
        assert lock.handle.closed


async def test_unacquired_lock_cleanup_leaves_existing_file_alone(mcp):
    mcp.LOCK_FILE.write_text("owner")
    lock = mcp.AsyncSessionLock(mcp.LOCK_FILE)
    await lock.__aexit__(None, None, None)
    assert mcp.LOCK_FILE.read_text() == "owner"
