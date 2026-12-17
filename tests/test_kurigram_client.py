"""Kurigram wrapper tests with a local stand-in for the optional SDK."""

import runpy
import sys
from datetime import datetime
from importlib import import_module
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, sentinel

import pytest


async def stream(*items):
    for item in items:
        yield item


@pytest.fixture
def sdk(monkeypatch, mock_env):
    client = Mock()
    for method in ("start", "stop", "get_me", "get_chat", "send_message", "delete_messages"):
        setattr(client, method, AsyncMock())
    sdk = SimpleNamespace(Client=Mock(return_value=client), filters=SimpleNamespace(all=sentinel.all))
    monkeypatch.setitem(sys.modules, "kurigram", sdk)
    monkeypatch.setitem(sys.modules, "kurigram.types", SimpleNamespace(Message=object, Chat=object, User=object))
    monkeypatch.setitem(sys.modules, "kurigram.errors", SimpleNamespace(SessionPasswordNeeded=Exception))
    return sdk


@pytest.fixture
def wrapper(sdk):
    return import_module("integrations.kurigram_client").KurigramClient


def test_kurigram_requires_sdk(monkeypatch):
    monkeypatch.setitem(sys.modules, "kurigram", None)
    module = import_module("integrations.kurigram_client")
    with pytest.raises(ImportError, match="Kurigram not installed"):
        module.KurigramClient()


async def test_context_manager_uses_credentials_and_stops_on_error(wrapper, sdk):
    client = wrapper("custom", api_id=7, api_hash="hash")
    sdk.Client.assert_called_once_with(name="custom", api_id=7, api_hash="hash")
    with pytest.raises(RuntimeError, match="failed read"):
        async with client as connected:
            assert connected is client
            client.client.start.assert_awaited_once_with()
            raise RuntimeError("failed read")
    client.client.stop.assert_awaited_once_with()


async def test_history_and_message_operations(wrapper, sdk):
    client = wrapper()
    sdk.Client.assert_called_once_with(name="kurigram_session", api_id=12345, api_hash="test_hash_abc123")
    api = client.client
    api.get_chat_history.return_value = stream(sentinel.newer, sentinel.older)
    messages = [msg async for msg in client.iter_messages("channel", limit=2, offset_id=42)]
    assert messages == [sentinel.newer, sentinel.older]
    api.get_chat_history.assert_called_once_with("channel", limit=2, offset_id=42)

    assert await client.send_message(7, "hello", reply_to_message_id=9) is api.send_message.return_value
    api.send_message.assert_awaited_once_with(7, "hello", reply_to_message_id=9)
    api.delete_messages.return_value = 2
    assert await client.delete_messages(7, [10, 11]) == 2
    api.delete_messages.assert_awaited_once_with(7, [10, 11])


def test_message_decorator_defaults_to_all_and_accepts_a_filter(wrapper):
    client = wrapper()
    assert client.on_message() is client.client.on_message.return_value
    client.client.on_message.assert_called_once_with(sentinel.all)
    client.on_message(sentinel.text)
    client.client.on_message.assert_called_with(sentinel.text)


async def test_markdown_export_orders_messages_and_skips_media(wrapper, tmp_path):
    client = wrapper()
    api = client.client
    api.get_chat.return_value = SimpleNamespace(title="Study group")

    def message(text, minute, user=None):
        return SimpleNamespace(text=text, from_user=user, date=datetime(2024, 2, 29, 9, minute))

    api.get_chat_history.return_value = stream(
        message("🌱", 5),
        message(None, 4),
        message("Third", 3, SimpleNamespace(first_name=None, username=None, id=22)),
        message("Second", 2, SimpleNamespace(first_name=None, username="lee")),
        message("First\nnext", 1, SimpleNamespace(first_name="Sam")),
    )
    path = tmp_path / "chat.md"
    content = await client.export_chat_to_markdown(5, limit=8, output_file=str(path))
    api.get_chat.assert_awaited_once_with(5)
    api.get_chat_history.assert_called_once_with(5, limit=8, offset_id=0)
    assert (
        path.read_text(encoding="utf-8")
        == content
        == (
            "# Study group\n\n"
            "**29.02.2024 09:01:00** Sam:\n> First\n> next\n\n"
            "**29.02.2024 09:02:00** lee:\n> Second\n\n"
            "**29.02.2024 09:03:00** 22:\n> Third\n\n"
            "**29.02.2024 09:05:00** Unknown:\n> 🌱\n"
        )
    )


async def test_empty_private_chat_uses_first_name(wrapper):
    client = wrapper()
    client.client.get_chat.return_value = SimpleNamespace(first_name="Alex")
    client.client.get_chat_history.return_value = stream()
    assert await client.export_chat_to_markdown("alex") == "# Alex\n"


def test_main_displays_account_and_chats(sdk, capsys):
    api = sdk.Client.return_value
    api.get_me.return_value = SimpleNamespace(first_name="Sam", username="sam")
    api.get_dialogs.return_value = stream(
        SimpleNamespace(chat=SimpleNamespace(id=1, title="Team")),
        SimpleNamespace(chat=SimpleNamespace(id=2, first_name="Lee")),
    )
    runpy.run_path(import_module("integrations.kurigram_client").__file__, run_name="__main__")
    api.get_dialogs.assert_called_once_with(limit=10)
    output = capsys.readouterr().out
    assert "Logged in as: Sam (@sam)" in output
    assert "Top 2 chats:\n  - Team (ID: 1)\n  - Lee (ID: 2)" in output
    api.stop.assert_awaited_once_with()
