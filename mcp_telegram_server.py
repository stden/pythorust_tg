"""Backwards-compatible stdio entry point for the installed Telegram MCP adapter."""

from pathlib import Path

from dotenv import load_dotenv

load_dotenv()

from telegram_reader.mcp import TelegramTools

CONFIG_PATH = Path(__file__).with_name("config.yml")
_tools = TelegramTools(CONFIG_PATH)
server = _tools.server
configured_chats_resource = _tools.configured_chats_resource
list_configured_chats = _tools.list_configured_chats
fetch_recent_messages = _tools.fetch_recent_messages
send_message = _tools.send_message

if __name__ == "__main__":
    server.run()
