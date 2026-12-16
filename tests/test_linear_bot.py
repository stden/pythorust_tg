"""Exercise the Telegram bot startup and the production Linear GraphQL client."""

from tests.cli import local_api, run_cli


def test_linear_bot_requires_a_session(tmp_path):
    result = run_cli(tmp_path, "linear_bot", LINEAR_TEAM_KEY="ENG", LINEAR_API_KEY="test")
    assert result.returncode != 0
    assert "absent.session" in result.stderr
    assert not (tmp_path / "absent.session").exists()


def test_linear_cli_creates_issue_with_team_priority_and_labels(tmp_path):
    team = {"data": {"team": {"id": "42", "key": "ENG"}}}
    issue = {"id": "1", "title": "Login", "identifier": "ENG-1", "url": "https://example.invalid/1"}
    with local_api(team, {"data": {"issueCreate": {"success": True, "issue": issue}}}) as (url, requests):
        result = run_cli(
            tmp_path,
            "telegram_reader",
            "linear",
            "--title",
            " Login ",
            "--priority",
            "7",
            "--labels",
            " bug, urgent ",
            "--description",
            " Login failed ",
            LINEAR_API_KEY="offline",
            LINEAR_API_URL=url + "/graphql",
            LINEAR_TEAM_KEY="ENG",
        )
    assert result.returncode == 0, result.stderr
    assert "ENG-1 https://example.invalid/1" in result.stdout
    assert [path for path, _ in requests] == ["/graphql", "/graphql"]
    assert requests[0][1]["variables"] == {"key": "ENG"}
    payload = requests[1][1]["variables"]["input"]
    assert payload["teamId"] == "42"
    assert payload["title"] == "Login"
    assert payload["description"] == "Login failed"
    assert payload["priority"] == 4
    assert payload["labelIds"] == ["bug", "urgent"]


def test_linear_cli_does_not_report_success_after_graphql_error(tmp_path):
    with local_api({"errors": [{"message": "team access denied"}]}) as (url, requests):
        result = run_cli(
            tmp_path,
            "telegram_reader",
            "linear",
            "--title",
            "Login",
            LINEAR_API_KEY="offline",
            LINEAR_API_URL=url,
            LINEAR_TEAM_KEY="ENG",
        )
    assert len(requests) == 1
    assert result.returncode != 0
    assert "team access denied" in result.stderr
    assert "Создана задача" not in result.stdout
