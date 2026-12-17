"""LightRAG backend selection and demo behavior without a model or database."""

import runpy
import sys
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, sentinel

import pytest

from integrations import lightrag_setup


DEPENDENCIES = ("lightrag", "tiktoken", "nano_vectordb", "neo4j", "faiss", "chromadb", "pymilvus")


@pytest.fixture
def sdk(monkeypatch):
    for dependency in DEPENDENCIES:
        monkeypatch.setitem(sys.modules, dependency, None)
    rag = SimpleNamespace(initialize_storages=AsyncMock(), ainsert=AsyncMock(), aquery=AsyncMock())
    sdk = SimpleNamespace(
        LightRAG=Mock(return_value=rag),
        QueryParam=SimpleNamespace,
        initialize_pipeline_status=AsyncMock(),
        gpt_4o_mini_complete=sentinel.complete,
        openai_embed=sentinel.openai_embed,
        ollama_model_complete=Mock(),
        ollama_embed=sentinel.ollama_embed,
    )
    for module in ("lightrag", "lightrag.kg.shared_storage", "lightrag.llm.openai", "lightrag.llm.ollama"):
        monkeypatch.setitem(sys.modules, module, sdk)
    return sdk


def test_main_prints_demo_instructions_without_running_demo(sdk, capsys):
    runpy.run_path(lightrag_setup.__file__, run_name="__main__")
    assert "asyncio.run(demo())" in capsys.readouterr().out
    sdk.LightRAG.assert_not_called()


async def test_missing_lightrag_prints_dependency_status_and_installation(monkeypatch, tmp_path, capsys):
    for name in DEPENDENCIES:
        monkeypatch.setitem(sys.modules, name, None if name == "lightrag" else SimpleNamespace())
    assert lightrag_setup.check_dependencies() == {name: name != "lightrag" for name in DEPENDENCIES}
    await lightrag_setup.demo()
    guide = capsys.readouterr().out
    assert "✗ lightrag" in guide
    assert "✓ tiktoken" in guide
    assert "pip install lightrag-hku tiktoken nano_vectordb" in guide
    directory = tmp_path / "store"
    assert await lightrag_setup.setup_lightrag(working_dir=str(directory)) is None
    assert not directory.exists()


async def test_no_model_provider_skips_initialization(sdk, tmp_path):
    assert await lightrag_setup.setup_lightrag(working_dir=str(tmp_path), use_openai=False) is None
    sdk.LightRAG.assert_not_called()
    sdk.initialize_pipeline_status.assert_not_awaited()


async def test_default_model_and_local_storage(sdk, tmp_path):
    directory = tmp_path / "db"
    rag = await lightrag_setup.setup_lightrag(working_dir=str(directory))
    assert directory.is_dir()
    sdk.LightRAG.assert_called_once_with(
        working_dir=str(directory), embedding_func=sentinel.openai_embed, llm_model_func=sentinel.complete
    )
    assert rag is sdk.LightRAG.return_value
    rag.initialize_storages.assert_awaited_once_with()
    sdk.initialize_pipeline_status.assert_awaited_once_with()


@pytest.mark.parametrize(
    ("vector", "implementation"), [("faiss", "FaissVectorDBStorage"), ("chroma", "ChromaVectorDBStorage")]
)
async def test_ollama_with_optional_vector_and_graph_stores(sdk, tmp_path, monkeypatch, vector, implementation):
    monkeypatch.setitem(sys.modules, f"lightrag.kg.{vector}_impl", SimpleNamespace(**{implementation: sentinel.vector}))
    monkeypatch.setitem(sys.modules, "lightrag.kg.neo4j_impl", SimpleNamespace(Neo4JStorage=sentinel.graph))
    await lightrag_setup.setup_lightrag(
        working_dir=str(tmp_path),
        use_openai=False,
        use_ollama=True,
        ollama_model="llama",
        vector_storage=vector,
        graph_storage="neo4j",
    )
    options = sdk.LightRAG.call_args.kwargs
    assert options["embedding_func"] is sentinel.ollama_embed
    assert options["vector_storage"] is sentinel.vector
    assert options["graph_storage"] is sentinel.graph
    assert options["llm_model_func"]("prompt", temperature=0) is sdk.ollama_model_complete.return_value
    sdk.ollama_model_complete.assert_called_once_with("prompt", model_name="llama", temperature=0)


@pytest.mark.parametrize("vector", ["faiss", "chroma", "unknown"])
async def test_unavailable_stores_fall_back_to_defaults(sdk, tmp_path, monkeypatch, vector):
    monkeypatch.setitem(sys.modules, f"lightrag.kg.{vector}_impl", None)
    monkeypatch.setitem(sys.modules, "lightrag.kg.neo4j_impl", None)
    await lightrag_setup.setup_lightrag(working_dir=str(tmp_path), vector_storage=vector, graph_storage="neo4j")
    options = sdk.LightRAG.call_args.kwargs
    assert "vector_storage" not in options
    assert "graph_storage" not in options


async def test_demo_returns_if_setup_fails(sdk, monkeypatch):
    monkeypatch.setattr(lightrag_setup, "setup_lightrag", AsyncMock(return_value=None))
    await lightrag_setup.demo()
    lightrag_setup.setup_lightrag.assert_awaited_once_with(working_dir="./demo_lightrag", use_openai=True)


async def test_demo_continues_after_query_error(sdk, tmp_path, monkeypatch, capsys):
    monkeypatch.chdir(tmp_path)
    rag = sdk.LightRAG.return_value
    rag.aquery.side_effect = ["a" * 250, RuntimeError("offline"), "ok", "ok", "done"]
    await lightrag_setup.demo()
    rag.ainsert.assert_awaited_once()
    assert "Центр Пример" in rag.ainsert.await_args.args[0]
    assert [query.kwargs["param"].mode for query in rag.aquery.await_args_list] == [
        "naive",
        "local",
        "global",
        "hybrid",
        "mix",
    ]
    output = capsys.readouterr().out
    assert "[naive]: " + "a" * 200 + "..." in output
    assert "[local]: Ошибка - offline" in output
    assert "[mix]: done" in output
