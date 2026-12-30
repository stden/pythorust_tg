"""Keep local analyzer settings out of tests that assume the defaults."""

import pytest


@pytest.fixture(autouse=True)
def clear_analyzer_settings(monkeypatch):
    for key in (
        "CHAT_ANALYZER_LLM_PROVIDER",
        "CHAT_ANALYZER_MODEL",
        "ANALYSIS_RESULTS_DIR",
        "CHAT_ANALYZER_OUTPUT_DIR",
    ):
        monkeypatch.delenv(key, raising=False)
