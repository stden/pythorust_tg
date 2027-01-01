"""Test the compiled-in consultation instructions, without simulating an LLM."""

from behave import when, then

from integrations.prompts import load_prompt
from tests.cli import run_cli


@when("I start the credit expert bot without a token")
def step_credit_without_token(context):
    context.result = run_cli(context.workdir, "credit_expert_bot")


@when("I read the credit expert system prompt")
def step_credit_prompt(context):
    context.prompt = load_prompt("credit_expert_bot.md")


@then('it includes the credit guidance "{guidance}"')
def step_credit_guidance(context, guidance):
    assert guidance in context.prompt
