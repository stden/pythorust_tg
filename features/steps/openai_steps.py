"""Exercise the existing helper and replace only the remote OpenAI client."""

import asyncio
import os
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

from behave import given, when, then


@given("I have an OpenAI API key")
def step_have_openai_key(context):
    context.api_key = "test"


@given("the OpenAI API key is missing")
def step_no_openai_key(context):
    os.environ.pop("OPENAI_API_KEY", None)


@given('the system prompt is "{prompt}"')
def step_set_system_prompt(context, prompt):
    context.system_prompt = prompt


@when("I create an OpenAI client")
def step_create_openai_client(context):
    from integrations.openai_client import OpenAIClient

    context.openai_client = OpenAIClient(api_key=context.api_key)


@when("I create an OpenAI client without an API key")
def step_create_openai_client_no_key(context):
    from integrations.openai_client import OpenAIClient

    try:
        OpenAIClient()
    except ValueError as error:
        context.client_error = error


@when('I send the message "{message}"')
def step_send_message(context, message):
    from integrations.openai_client import chat_completion

    messages = [{"role": "system", "content": context.system_prompt}, {"role": "user", "content": message}]
    with patch("integrations.openai_client.AsyncOpenAI") as remote:
        choice = SimpleNamespace(message=SimpleNamespace(content="Welcome"))
        create = AsyncMock(return_value=SimpleNamespace(choices=[choice]))
        remote.return_value.chat.completions.create = create
        context.ai_response = asyncio.run(chat_completion(messages, api_key=context.api_key))
    create.assert_awaited_once()
    assert create.await_args.kwargs["messages"] == messages


@then("the client is created successfully")
def step_client_created(context):
    assert context.openai_client.api_key == context.api_key


@then('an error occurs "{error_message}"')
def step_check_error(context, error_message):
    assert error_message in str(context.client_error)


@then('the default model is "{model}"')
def step_check_default_model(context, model):
    assert context.openai_client.model == model


@then("the response contains text")
def step_response_has_text(context):
    assert context.ai_response == "Welcome"
