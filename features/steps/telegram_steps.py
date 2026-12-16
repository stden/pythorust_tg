"""Exercise the wheel's config loader in a temporary working directory."""

import os
from contextlib import chdir

from behave import given, when, then

import telegram_reader


@given('the configuration is loaded from "{config_file}"')
def step_load_config(context, config_file):
    directory = chdir(context.workdir)
    directory.__enter__()
    context.add_cleanup(directory.__exit__, None, None, None)
    context.path = context.workdir / config_file
    context.path.write_text("chats: {}\n")


@given('the environment variable "{var_name}" is set to "{value}"')
def step_set_env_var(context, var_name, value):
    os.environ[var_name] = value


@given('a chat "{chat_name}" exists')
def step_chat_exists(context, chat_name):
    context.path.write_text(f"chats:\n  {chat_name}:\n    type: channel\n    id: 12345\n")


@when("I request the message limit")
def step_get_message_limit(context):
    context.message_limit = telegram_reader.message_limit()


@when('I request settings for chat "{chat_name}"')
def step_get_chat_settings(context, chat_name):
    context.chat_settings = next(
        (chat for chat in telegram_reader.list_configured_chats() if chat.name == chat_name), None
    )


@then("the limit equals {limit:d} messages")
def step_check_limit(context, limit):
    assert context.message_limit == limit


@then('the chat type is "{chat_type}"')
def step_check_chat_type(context, chat_type):
    assert context.chat_settings.kind == chat_type


@then("an empty result is returned")
def step_check_empty_result(context):
    assert context.chat_settings is None
