"""Test shipped prompts and the actual native analytics interface."""

from behave import given, when, then

import telegram_reader
from integrations.prompts import load_prompt
from tests.cli import run_cli


@when("I start the sales bot without a token")
def step_sales_without_token(context):
    context.result = run_cli(context.workdir, "sales_bot")


@when("I load the control prompt")
def step_sales_prompt(context):
    context.prompt = load_prompt("sales_bot.md")


@then('the row for "{model}" contains "{price}" and "{feature}"')
def step_model(context, model, price, feature):
    row = next(row for row in context.prompt.splitlines() if model in row)
    assert price in row and feature in row


@then('the sales instructions contain "{stage}"')
def step_stage(context, stage):
    assert stage in context.prompt


@given("a new sales analytics session")
def step_session(context):
    context.metrics = telegram_reader.SessionMetrics(1, 123, "sales_bot", "2024-01-01")


@when("the following messages are recorded")
def step_messages(context):
    for row in context.table:
        context.metrics.attach_message(row["text"], row["direction"])


@then("there are {messages:d} messages and {turns:d} customer turns")
def step_counts(context, messages, turns):
    assert context.metrics.total_messages() == messages
    assert context.metrics.non_command_in == turns
    assert context.metrics.is_multi_turn() == (turns >= 2)


@then("the session records a phone number")
def step_shared(context):
    assert context.metrics.phone_shared


@when('I classify the sales message "{message}"')
def step_classify(context, message):
    context.reason = telegram_reader.detect_conversion(message)


@then('the conversion reason is "{reason}"')
def step_reason(context, reason):
    assert context.reason == (None if reason == "none" else reason)
