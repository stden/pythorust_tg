"""A/B compatibility must bootstrap exactly the versioned experiment schema."""

from pathlib import Path
from unittest.mock import MagicMock

from ab_testing import ABTestManager, PromptVariant


def test_legacy_manager_uses_current_experiment_ddl():
    migration = (Path(__file__).parents[1] / "migrations/002_create_bot_tables.sql").read_text()
    expected = migration[migration.index("CREATE TABLE IF NOT EXISTS bot_experiments") :].strip()
    db = MagicMock()
    ABTestManager(db, "sales", "greeting", [PromptVariant("a", "hello")])
    cursor = db.conn.cursor.return_value.__enter__.return_value
    cursor.execute.assert_called_once_with(expected)
    db.conn.commit.assert_called_once_with()
