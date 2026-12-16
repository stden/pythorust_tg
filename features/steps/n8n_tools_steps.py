"""Archive, inspect and prune files using the Rust n8n_backup executable."""

import json
import os
import tarfile
import time

from behave import given, when, then

from tests.cli import local_api, run_cli


@given("the backup directory is a temporary folder")
def step_backup_dir_temp(context):
    context.backup_dir = context.workdir / "backups"
    context.backup_dir.mkdir()
    context.settings = {"BACKUP_DIR": str(context.backup_dir)}


@given("the retention policy is {retention:d} days and max {max_count:d} backups")
def step_set_policy(context, retention, max_count):
    context.settings.update(RETENTION_DAYS=str(retention), MAX_BACKUPS=str(max_count))


@given("the API returns {wf_count:d} workflows and {cred_count:d} credential")
def step_mock_api_data(context, wf_count, cred_count):
    context.workflows = [{"id": str(i), "name": f"Flow {i}", "active": True} for i in range(wf_count)]
    context.credentials = [{"id": str(i), "name": f"Account {i}", "type": "http"} for i in range(cred_count)]


@given("backups exist with dates:")
def step_existing_backups(context):
    for row in context.table:
        path = context.backup_dir / row["name"]
        path.touch()
        timestamp = time.time() - int(row["days_ago"]) * 86400
        os.utime(path, (timestamp, timestamp))


@when("an N8N backup is created")
def step_create_backup(context):
    with local_api({"data": context.workflows}, {"data": context.credentials}) as (url, requests):
        result = run_cli(context.workdir, "n8n_backup", "backup", N8N_URL=url, N8N_API_KEY="test", **context.settings)
    assert result.returncode == 0, result.stderr
    assert [path for path, _ in requests] == ["/api/v1/workflows", "/api/v1/credentials"]


@when("backup cleanup runs")
def step_cleanup_backups(context):
    result = run_cli(context.workdir, "n8n_backup", "cleanup", **context.settings)
    assert result.returncode == 0, result.stderr


@when('restore is executed from "{filename}"')
def step_restore_backup(context, filename):
    context.restore = run_cli(
        context.workdir, "n8n_backup", "restore", "--file", context.backup_dir / filename, **context.settings
    )


@then("a backup archive is created")
def step_archive_created(context):
    (context.archive_path,) = context.backup_dir.glob("n8n_backup_*.tar.gz")


@then("the archive contains info for {wf_count:d} workflows and {cred_count:d} credential")
def step_archive_contents(context, wf_count, cred_count):
    with tarfile.open(context.archive_path, "r:gz") as archive:

        def read(name):
            member = next(path for path in archive.getnames() if path.endswith("/" + name))
            return json.load(archive.extractfile(member))

        info = read("backup_info.json")
        assert info["workflows_count"] == wf_count
        assert info["credentials_count"] == cred_count
        assert read("workflows.json") == context.workflows
        assert read("credentials_meta.json") == context.credentials


@then("{count:d} recent archives remain")
def step_count_backups(context, count):
    assert len(list(context.backup_dir.glob("n8n_backup_*.tar.gz"))) == count


@then('the archive "{filename}" is removed')
def step_backup_removed(context, filename):
    assert not (context.backup_dir / filename).exists()


@then("restore is unsuccessful")
def step_restore_failed(context):
    assert context.restore.returncode != 0
    assert "missing_backup.tar.gz" in context.restore.stderr
