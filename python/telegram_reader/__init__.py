"""Public API of the native Telegram reader.

The package requires the compiled extension. Run `uv sync --frozen` in a
source checkout or install a wheel. Telegram operations are awaitable.
"""

from __future__ import annotations

import asyncio

from . import telegram_reader as _native
from .telegram_reader import (
    ChatTarget,
    Message,
    RetentionMetrics,
    SendResult,
    SessionMetrics,
    build_message_text,
    check_session,
    collect_reactions_summary,
    contains_phone,
    detect_conversion,
    get_lock_file_path,
    is_meaningful_message,
    list_configured_chats,
    message_limit,
    parse_iso_datetime,
    parse_reactions,
    resolve_chat,
    sanitize_filename,
)


async def fetch_messages(chat: str | ChatTarget, limit: int = 50) -> list[Message]:
    """Read recent messages in newest-first order through the shared Rust session."""
    target = resolve_chat(chat) if isinstance(chat, str) else chat
    return await asyncio.to_thread(_native.fetch_messages, target, limit)


async def send_message(
    chat: str | ChatTarget, text: str, reply_to: int | None = None, silent: bool = False
) -> SendResult:
    """Send once. A transport timeout may mean Telegram accepted the message."""
    target = resolve_chat(chat) if isinstance(chat, str) else chat
    return await asyncio.to_thread(_native.send_message, target, text, reply_to, silent)


__all__ = [
    "ChatTarget",
    "Message",
    "SendResult",
    "SessionMetrics",
    "RetentionMetrics",
    "list_configured_chats",
    "resolve_chat",
    "check_session",
    "get_lock_file_path",
    "message_limit",
    "fetch_messages",
    "send_message",
    "sanitize_filename",
    "contains_phone",
    "detect_conversion",
    "is_meaningful_message",
    "parse_iso_datetime",
    "parse_reactions",
    "build_message_text",
    "collect_reactions_summary",
]
