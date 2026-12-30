"""Use the production Rust GraphQL client against a loopback endpoint."""

from behave import given, when, then

from tests.cli import local_api, run_cli


@given("I have a Linear API key")
def step_have_linear_key(context):
    context.linear_api_key = "offline"
    context.team_id = "team-123"


@given('the team_id is "{team_id}"')
def step_set_team_id(context, team_id):
    context.team_id = team_id


def create_issue(context, title, priority=2):
    team = {"data": {"team": {"id": context.team_id, "key": "TEST"}}}
    issue = {"id": "1", "identifier": "TEST-7", "title": title}
    with local_api(team, {"data": {"issueCreate": {"success": True, "issue": issue}}}) as (url, requests):
        context.result = run_cli(
            context.workdir,
            "telegram_reader",
            "linear",
            "--title",
            title,
            "--priority",
            str(priority),
            LINEAR_TEAM_KEY="TEST",
            LINEAR_API_KEY=context.linear_api_key,
            LINEAR_API_URL=url + "/graphql",
        )
    context.requests = requests


@when('I create an issue with title "{title}"')
def step_create_issue(context, title):
    create_issue(context, title)


@when("I create an issue with an empty title")
def step_create_issue_empty_title(context):
    create_issue(context, "  ")


@when("I create an issue with priority {priority:d}")
def step_create_issue_with_priority(context, priority):
    create_issue(context, "Prioritized", priority)


@then("the issue is created successfully")
def step_issue_created(context):
    assert context.result.returncode == 0, context.result.stderr
    assert "TEST-7" in context.result.stdout
    assert context.requests[1][1]["variables"]["input"]["teamId"] == context.team_id


@then("a validation error occurs")
def step_validation_error(context):
    assert context.result.returncode != 0
    assert "Заголовок задачи пустой" in context.result.stderr
    assert context.requests == []


@then("the issue priority is {priority:d}")
def step_check_priority(context, priority):
    assert context.result.returncode == 0, context.result.stderr
    assert context.requests[1][1]["variables"]["input"]["priority"] == priority


@when("I omit the Linear API key")
def step_omit_key(context):
    context.result = run_cli(context.workdir, "telegram_reader", "linear", "--title", "test", "--team", "TEST")


@then("the Linear client refuses to start")
def step_client_error(context):
    assert context.result.returncode != 0
    assert "LINEAR_API_KEY" in context.result.stderr
