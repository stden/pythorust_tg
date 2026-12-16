"""Exercise the actual aggregate job on the supported Linux CI runner."""

import json
import os
from pathlib import Path
import subprocess

import pytest
import yaml


# BaseLoader preserves GitHub's "on" key as a string.
WORKFLOW = yaml.load((Path(__file__).parents[1] / ".github/workflows/ci-cd.yml").read_text(), Loader=yaml.BaseLoader)
JOBS = WORKFLOW["jobs"]
GATE = JOBS["ci-status"]
REQUIRED = {"python", "rust-test", "rust-clippy", "rust-fmt", "rust-coverage"}


def test_release_requires_all_checks():
    assert set(GATE["needs"]) == REQUIRED
    assert GATE["if"] == "always()"
    for job in ("build-python", "build-rust"):
        assert JOBS[job]["needs"] == "ci-status"


def test_manual_validation_on_a_tag_cannot_publish():
    assert "workflow_dispatch" in WORKFLOW["on"]
    for job in ("build-python", "build-rust", "release"):
        assert JOBS[job]["if"] == "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"


@pytest.mark.parametrize("event", ["pull_request", "push", "workflow_dispatch"])
def test_gate_rejects_missing_cancelled_and_unexpectedly_skipped_jobs(event):
    script = next(step["run"] for step in GATE["steps"] if "CHECKS" in step.get("env", {}))

    def check(results, expected):
        checks = {name: {"result": result} for name, result in results.items()}
        run = subprocess.run(
            ["bash", "-ec", script],
            env={"PATH": os.environ["PATH"], "EVENT": event, "CHECKS": json.dumps(checks)},
            capture_output=True,
            text=True,
            timeout=5,
        )
        assert run.returncode == expected, (results, run.stdout, run.stderr)

    passing = dict.fromkeys(REQUIRED, "success")
    if event == "pull_request":
        passing["rust-coverage"] = "skipped"
    check(passing, 0)
    for job in REQUIRED:
        check({name: state for name, state in passing.items() if name != job}, 1)
        for state in ("failure", "cancelled", "skipped", "success"):
            if state != passing[job]:
                check({**passing, job: state}, 1)
