"""Check the installed Rust exports and the A/B conversion path."""

from unittest.mock import MagicMock

import ab_testing
import telegram_reader
from telegram_reader import telegram_reader as native


def test_native_exports_and_conversion_dispatch():
    # The public transport helpers are async wrappers around blocking Rust calls.
    for name in set(telegram_reader.__all__) - {"fetch_messages", "send_message"}:
        assert getattr(telegram_reader, name) is getattr(native, name)

    variant = ab_testing.PromptVariant("control", "Hello")
    manager = ab_testing.ABTestManager(MagicMock(), "sales", "greeting", [variant])
    assert ab_testing._rust_detect_conversion is native.detect_conversion
    assert manager.detect_conversion("Хочу купить") == "purchase_intent"
