"""Exercise the CLI boundary. Rust tests cover message selection and AI replies."""

from tests.cli import run_cli


def test_autoanswer_requires_provider_credentials_before_opening_a_session(tmp_path):
    result = run_cli(tmp_path, "telegram_reader", "auto-answer", "--model", "offline")
    assert result.returncode != 0
    assert "OPENAI_API_KEY" in result.stderr
    assert not list(tmp_path.glob("*.session"))


def test_autoanswer_never_creates_a_session_for_unauthorized_requests(tmp_path):
    result = run_cli(tmp_path, "telegram_reader", "auto-answer", OPENAI_API_KEY="test")
    assert result.returncode != 0
    assert "absent.session" in result.stderr
    assert not (tmp_path / "absent.session").exists()
