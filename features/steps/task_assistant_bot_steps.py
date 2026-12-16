"""Run strict allowlist checks before the Bot API can be reached."""

from behave import when, then, use_step_matcher

from tests.cli import run_cli


@when("I launch the task assistant without an allowlist")
def step_missing_allowlist(context):
    context.result = run_cli(context.workdir, "task_assistant_bot")


@then('startup rejects "{setting}"')
def step_rejected(context, setting):
    assert context.result.returncode != 0
    assert setting in context.result.stderr, context.result.stderr


use_step_matcher("re")


@when(r'I launch the task assistant with allowed users "(?P<users>[^"]*)"')
def step_custom_allowlist(context, users):
    context.result = run_cli(context.workdir, "task_assistant_bot", ALLOWED_USERS=users)


use_step_matcher("parse")
