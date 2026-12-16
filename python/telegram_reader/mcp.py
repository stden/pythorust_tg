"""MCP 2 adapter using the same Rust Telegram session as the CLI."""

from __future__ import annotations

import asyncio
import os
from pathlib import Path
from typing import Any

import yaml
from dotenv import load_dotenv
from mcp.server.mcpserver import Context, MCPServer

import telegram_reader

load_dotenv(Path.cwd() / ".env")

DEFAULT_LIMIT = int(os.getenv("MCP_TELEGRAM_LIMIT", "50"))
MAX_LIMIT = int(os.getenv("MCP_TELEGRAM_MAX_LIMIT", "200"))
LOCK_RETRY_SECONDS = float(os.getenv("MCP_TELEGRAM_LOCK_RETRY", "0.25"))


async def _with_session(operation, *args, **kwargs):
    # The Rust adapter raises BlockingIOError only before acquiring the session.
    # Never replay an operation if Telegram could already have received it.
    loop = asyncio.get_running_loop()
    deadline = loop.time() + 10
    while True:
        try:
            return await operation(*args, **kwargs)
        except BlockingIOError:
            if LOCK_RETRY_SECONDS <= 0 or loop.time() + LOCK_RETRY_SECONDS > deadline:
                raise
            await asyncio.sleep(LOCK_RETRY_SECONDS)


class TelegramTools:
    """Resolve chat identities in Rust. Only the network boundary is injectable."""

    def __init__(self, config_path: Path, transport=telegram_reader):
        self.config_path = config_path
        self.transport = transport
        self.server = MCPServer(
            name="telegram-chat-mcp",
            instructions="Read and respond to Telegram chats using the Rust CLI session.",
        )
        self.server.resource("resource://telegram/chats")(self.configured_chats_resource)
        self.server.tool()(self.list_configured_chats)
        self.server.tool()(self.fetch_recent_messages)
        self.server.tool()(self.send_message)

    def configured_chats_resource(self) -> str:
        """Expose configured chats without connecting to Telegram."""
        payload = {"configured": self.list_configured_chats(), "source": str(self.config_path)}
        return yaml.safe_dump(payload, sort_keys=False)

    def list_configured_chats(self) -> list[dict[str, Any]]:
        """List configured aliases, titles and chat identifiers without network requests."""
        return [target.to_dict() for target in telegram_reader.list_configured_chats(self.config_path)]

    async def fetch_recent_messages(
        self, chat: str, limit: int = DEFAULT_LIMIT, ctx: Context | None = None
    ) -> dict[str, Any]:
        """Read recent messages. MCP_TELEGRAM_MAX_LIMIT caps the request."""
        limit = max(1, min(limit, MAX_LIMIT))
        target = telegram_reader.resolve_chat(chat, self.config_path)
        if ctx:
            await ctx.report_progress(0, limit, message=f"Reading last {limit} messages from {target.name}")
        messages = await _with_session(self.transport.fetch_messages, target, limit=limit)
        if ctx:
            await ctx.report_progress(limit, limit, message="Messages loaded")
        return {"chat": target.to_dict(), "limit": limit, "messages": [message.to_dict() for message in messages]}

    async def send_message(
        self, chat: str, text: str, reply_to: int | None = None, silent: bool = False
    ) -> dict[str, Any]:
        """Send a text message. Optionally reply to a message or silence notifications."""
        if not text.strip():
            raise ValueError("Text message cannot be empty.")
        target = telegram_reader.resolve_chat(chat, self.config_path)
        sent = await _with_session(self.transport.send_message, target, text.strip(), reply_to=reply_to, silent=silent)
        return {
            "chat": target.to_dict(),
            "message_id": sent.message_id,
            "date": sent.date,
            "reply_to": reply_to,
            "silent": silent,
        }


def main():
    TelegramTools(Path.cwd() / "config.yml").server.run()


if __name__ == "__main__":
    main()
