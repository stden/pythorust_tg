"""Start the package and verify its native Python bindings."""

import sys
from importlib.machinery import ExtensionFileLoader

from behave import given, then


@given("the Python interpreter is available")
def step_python_available(context):
    assert sys.version_info >= (3, 11)


@then("standard library modules should be importable")
def step_stdlib_importable(context):
    import json
    from datetime import date

    assert json.dumps(date(2024, 2, 29).isoformat()) == '"2024-02-29"'


@given("the project root is in the Python path")
def step_project_root_in_path(context):
    from tests.cli import ROOT

    assert str(ROOT) in sys.path


@then("the core module should be importable without errors")
def step_core_module_importable(context):
    from telegram_reader import telegram_reader, sanitize_filename

    assert isinstance(telegram_reader.__loader__, ExtensionFileLoader)
    assert sanitize_filename("Hi there!") == "Hi_there"
