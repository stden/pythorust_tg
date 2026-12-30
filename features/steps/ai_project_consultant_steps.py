"""Inspect requests emitted by the Rust consultant in interactive mode."""

from behave import given, when, then

from tests.cli import local_api, run_cli


@given("a temporary knowledge base is prepared")
def step_prepare_tmp_kb(context):
    context.kb_path = context.workdir / "knowledge"
    context.kb_path.mkdir()


@given('a knowledge base file "{filename}" with content:')
def step_create_kb_file(context, filename):
    context.document = context.text
    (context.kb_path / filename).write_text(context.text, encoding="utf-8")


@when("I create a consultant with this knowledge base")
def step_create_consultant(context):
    context.consultant = ["ai_project_consultant", "--mode", "interactive", "--knowledge-base", str(context.kb_path)]


def consult(context, *commands):
    reply = {"choices": [{"message": {"role": "assistant", "content": "Check the backups."}}]}
    with local_api(*([reply] * len(commands))) as (url, requests):
        result = run_cli(
            context.workdir,
            *context.consultant,
            OPENAI_BASE_URL=url,
            OPENAI_API_KEY="test",
            stdin="\n".join([*commands, "/exit", ""]),
        )
    assert result.returncode == 0, result.stderr
    assert requests and all(path == "/chat/completions" for path, _ in requests), result.stdout
    context.calls = [payload["messages"] for _, payload in requests]
    context.response_text = result.stdout


@when("I index the knowledge base")
def step_index_kb(context):
    consult(context, context.document.split()[0])


@when('I run a consultation for query "{query}" with RAG')
def step_consult_with_rag(context, query):
    context.query = query
    consult(context, query, "/norag Follow up")
    assert len(context.calls) == 2
    assert context.calls[1][-3:] == [
        {"role": "user", "content": query},
        {"role": "assistant", "content": "Check the backups."},
        {"role": "user", "content": "Follow up"},
    ]


@when("I clear the conversation history")
def step_clear_history(context):
    consult(context, context.query, "/clear", "/norag After reset")


@then("at least {count:d} documents are found")
def step_found_docs(context, count):
    assert sum(context.document in item["content"] for item in context.calls[0]) >= count


@then("the knowledge base context is included in the messages")
def step_messages_have_context(context):
    assert any(item["role"] == "system" and context.document in item["content"] for item in context.calls[0])
    assert all(context.document not in item["content"] for item in context.calls[1])


@then('the response contains "{text}"')
def step_response_contains(context, text):
    assert text in context.response_text


@then("the conversation history is empty")
def step_history_empty(context):
    assert len(context.calls) == 2
    assert [item for item in context.calls[1] if item["role"] != "system"] == [
        {"role": "user", "content": "After reset"}
    ]
