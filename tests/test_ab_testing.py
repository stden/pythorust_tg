"""Prompt assignments and conversions with the database driver replaced."""

import sys
from importlib import import_module
from unittest.mock import MagicMock, Mock

import pytest


@pytest.fixture
def experiment(monkeypatch):
    # Force the fallback even on machines that have the extension installed.
    monkeypatch.setitem(sys.modules, "telegram_reader", None)
    monkeypatch.delitem(sys.modules, "ab_testing", raising=False)
    try:
        yield import_module("ab_testing")
    finally:
        sys.modules.pop("ab_testing", None)


@pytest.fixture
def manager(experiment):
    variants = [experiment.PromptVariant("control", "Hi"), experiment.PromptVariant("new", "Hello", weight=3)]
    db = MagicMock()
    manager = experiment.ABTestManager(db, "sales", "greeting", variants)
    db.conn.commit.assert_called_once_with()
    cursor = db.conn.cursor.return_value.__enter__.return_value
    assert "CREATE TABLE IF NOT EXISTS bot_experiments" in cursor.execute.call_args.args[0]
    db.reset_mock()
    return manager, cursor


def test_empty_experiment_rejected_before_connecting(experiment):
    db = Mock()
    with pytest.raises(ValueError, match="At least one"):
        experiment.ABTestManager(db, "sales", "greeting", [])
    db.ensure_connection.assert_not_called()


@pytest.mark.parametrize(("pick", "variant"), [(1, "control"), (1.01, "new"), (4, "new")])
def test_weighted_assignment_saved_once(manager, experiment, monkeypatch, pick, variant):
    ab, cursor = manager
    draw = Mock(return_value=pick)
    monkeypatch.setattr(experiment.random, "uniform", draw)
    cursor.fetchone.side_effect = [None, {"variant": variant}]

    assigned = ab.get_or_assign_variant(7, 42)
    assert assigned.name == variant
    insert, params = cursor.execute.call_args.args
    assert "INSERT INTO bot_experiments" in insert
    assert params == ("sales", "greeting", 42, 7, variant)

    assert ab.get_or_assign_variant(7, 42) is assigned
    select, params = cursor.execute.call_args.args
    assert "ORDER BY assigned_at DESC" in select
    assert params == ["sales", "greeting", 42, 7]
    draw.assert_called_once_with(0, 4)
    ab.db.conn.commit.assert_called_once_with()


def test_assignment_without_session_rejects_retired_variant(manager):
    ab, cursor = manager
    cursor.fetchone.return_value = {"variant": "retired"}
    with pytest.raises(ValueError, match="Unknown variant: retired"):
        ab.get_or_assign_variant(7, None)
    query, params = cursor.execute.call_args.args
    assert "session_id =" not in query
    assert params == ["sales", "greeting", 7]
    ab.db.conn.commit.assert_not_called()


def test_upper_bound_uses_last_variant_despite_roundoff(experiment, monkeypatch):
    # Ten additions of 0.1 fall just below the exact upper bound of 1.0.
    variants = [experiment.PromptVariant(str(i), "Hello", weight=0.1) for i in range(10)]
    ab = experiment.ABTestManager(MagicMock(), "sales", "greeting", variants)
    monkeypatch.setattr(experiment.random, "uniform", lambda start, end: 1.0)
    assert ab._choose_variant() is variants[-1]


def test_lookup_by_session_only(manager):
    ab, cursor = manager
    cursor.fetchone.return_value = {"variant": "new"}
    assert ab._fetch_assigned_variant(42, None) == "new"
    query, params = cursor.execute.call_args.args
    assert "user_id =" not in query
    assert params == ["sales", "greeting", 42]


@pytest.mark.parametrize(
    ("text", "reason"),
    [
        ("", None),
        ("БЕРУ! +1 (202) 555-0100", "phone_shared"),
        ("Хочу купить", "purchase_intent"),
        ("Давай, доставка", "checkout_details"),
        ("Сколько стоит доставка?", None),
    ],
)
def test_conversion_is_recorded_only_for_intent(manager, text, reason):
    ab, cursor = manager
    assert ab.detect_and_mark_conversion(42, text) == reason
    if reason:
        update, params = cursor.execute.call_args.args
        assert "SET conversion = 1" in update
        assert params == (reason, None, 42, "sales", "greeting")
        ab.db.conn.commit.assert_called_once_with()
    else:
        cursor.execute.assert_not_called()


def test_close_and_conversion_require_a_session(manager):
    ab, cursor = manager
    ab.close_assignment(None)
    ab.mark_conversion(None)
    cursor.execute.assert_not_called()
    ab.close_assignment(42)
    query, params = cursor.execute.call_args.args
    assert "closed_at = COALESCE" in query
    assert params == (42, "sales", "greeting")
    ab.db.conn.commit.assert_called_once_with()
