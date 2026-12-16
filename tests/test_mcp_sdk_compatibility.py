"""Contract tests for the installed MCP server and its Rust chat adapter."""

import sys
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import pytest
import yaml
from mcp import ClientSession
from mcp.client.stdio import StdioServerParameters, stdio_client

import mcp_telegram_server
from telegram_reader.mcp import TelegramTools


@pytest.fixture
def config(tmp_path):
    path = tmp_path / "config.yml"
    path.write_text("chats:\n  news:\n    type: channel\n    title: Новости\n    id: 7000000001\n")
    return path


async def test_mcp_legacy_entry_point_registers_tools_and_resources():
    tools = {tool.name: tool for tool in await mcp_telegram_server.server.list_tools()}
    assert set(tools) == {"list_configured_chats", "fetch_recent_messages", "send_message"}
    assert set(tools["fetch_recent_messages"].input_schema["properties"]) == {"chat", "limit"}
    assert set(tools["send_message"].input_schema["properties"]) == {"chat", "text", "reply_to", "silent"}
    resources = await mcp_telegram_server.server.list_resources()
    assert [str(resource.uri) for resource in resources] == ["resource://telegram/chats"]


async def test_installed_server_responds_over_stdio(config):
    params = StdioServerParameters(
        command=sys.executable,
        args=["-I", "-m", "telegram_reader.mcp"],
        cwd=config.parent,
        env={"TELEGRAM_SESSION_FILE": str(config.parent / "absent.session")},
    )
    async with stdio_client(params) as streams, ClientSession(*streams, read_timeout_seconds=10) as client:
        response = await client.initialize()
        assert response.server_info.name == "telegram-chat-mcp"
        resources = await client.read_resource("resource://telegram/chats")
        expected = {"name": "news", "type": "channel", "id": 7000000001, "title": "Новости"}
        assert yaml.safe_load(resources.contents[0].text) == {"configured": [expected], "source": str(config)}
        result = await client.call_tool("list_configured_chats")
        assert not result.is_error
        assert result.structured_content == {"result": [expected]}
        missing = await client.call_tool("fetch_recent_messages", {"chat": "news"})
        assert missing.is_error
        assert not (config.parent / "absent.session").exists()


async def test_mcp_uses_native_missing_session_errors_and_rejects_bad_config(config, monkeypatch):
    monkeypatch.setenv("TELEGRAM_SESSION_FILE", str(config.parent / "missing.session"))
    tools = TelegramTools(config)
    with pytest.raises(RuntimeError, match="missing.session"):
        await tools.fetch_recent_messages("news")
    with pytest.raises(RuntimeError, match="missing.session"):
        await tools.send_message("news", "offline")
    config.write_text("chats: [")
    with pytest.raises(RuntimeError, match="Failed to parse config"):
        tools.list_configured_chats()


async def test_read_clamps_limit_and_reports_progress(config):
    message = Mock()
    message.to_dict.return_value = {"id": 11, "text": "Hi", "reactions": {"👍": 2}}
    transport = AsyncMock()
    transport.fetch_messages.return_value = [message]
    tools = TelegramTools(config, transport)
    ctx = AsyncMock()
    result = await tools.fetch_recent_messages(" news ", limit=0, ctx=ctx)
    assert result["chat"] == {"name": "news", "id": 7000000001, "type": "channel", "title": "Новости"}
    assert result["messages"] == [message.to_dict.return_value]
    assert result["limit"] == 1
    assert [event.args for event in ctx.report_progress.await_args_list] == [(0, 1), (1, 1)]
    assert transport.fetch_messages.await_args.args[0].id == 7000000001
    assert transport.fetch_messages.await_args.kwargs == {"limit": 1}


async def test_send_forwards_metadata_and_rejects_bad_requests(config):
    transport = AsyncMock()
    transport.send_message.return_value = SimpleNamespace(message_id=3, date="2024-01-01T10:00:00Z")
    tools = TelegramTools(config, transport)
    with pytest.raises(ValueError, match="empty"):
        await tools.send_message("news", "  ")
    with pytest.raises(RuntimeError, match="not found"):
        await tools.send_message("missing", "hello")
    transport.send_message.assert_not_awaited()

    result = await tools.send_message("@team", " Hello ", reply_to=12, silent=True)
    target, text = transport.send_message.await_args.args
    assert target.username == "team" and text == "Hello"
    assert transport.send_message.await_args.kwargs == {"reply_to": 12, "silent": True}
    assert result == {
        "chat": {"name": "@team", "username": "team", "type": "username"},
        "message_id": 3,
        "date": "2024-01-01T10:00:00Z",
        "reply_to": 12,
        "silent": True,
    }


async def test_session_contention_can_retry_but_send_timeout_cannot(config, monkeypatch):
    monkeypatch.setattr("telegram_reader.mcp.LOCK_RETRY_SECONDS", 0.001)
    transport = AsyncMock()
    transport.send_message.side_effect = [BlockingIOError("locked"), TimeoutError("unknown delivery")]
    with pytest.raises(TimeoutError, match="unknown delivery"):
        await TelegramTools(config, transport).send_message("1234", "send once")
    assert transport.send_message.await_count == 2
