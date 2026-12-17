"""The Python shim must expose native functions and degrade cleanly without a wheel."""

import sys
from importlib import import_module
from pathlib import Path
from unittest.mock import MagicMock, Mock, patch

import pytest


@pytest.fixture
def shim(monkeypatch):
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[1] / "python"))
    with patch.dict(sys.modules):
        sys.modules.pop("telegram_reader", None)
        sys.modules.pop("ab_testing", None)
        yield


def test_missing_extension_warns_and_exports_nothing(shim, monkeypatch):
    monkeypatch.setitem(sys.modules, "telegram_reader.telegram_reader", None)
    with pytest.warns(ImportWarning, match="Rust extension not found"):
        reader = import_module("telegram_reader")
    assert reader.__all__ == []


def test_native_exports_and_conversion_dispatch(shim, monkeypatch):
    native = Mock()
    native.detect_conversion.return_value = "purchase_intent"
    monkeypatch.setitem(sys.modules, "telegram_reader.telegram_reader", native)
    reader = import_module("telegram_reader")
    assert {"ChatTarget", "SessionMetrics", "resolve_chat", "detect_conversion"} <= set(reader.__all__)
    for name in reader.__all__:
        assert getattr(reader, name) is getattr(native, name)

    experiment = import_module("ab_testing")
    variant = experiment.PromptVariant("control", "Hello")
    manager = experiment.ABTestManager(MagicMock(), "sales", "greeting", [variant])
    assert manager.detect_conversion("Беру") == "purchase_intent"
    native.detect_conversion.assert_called_once_with("Беру")
