"""Use independent scratch directories for CLI and configuration scenarios."""

import os
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch


def before_all(context):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


def before_scenario(context, scenario):
    scratch = tempfile.TemporaryDirectory()
    context.workdir = Path(scratch.name)
    context.add_cleanup(scratch.cleanup)
    settings = patch.dict(os.environ, GITHUB_ACTIONS="false", PYTHON_DOTENV_DISABLED="1")
    settings.start()
    context.add_cleanup(settings.stop)
    for key in ("OPENAI_MODEL", "AI_CONSULTANT_MODEL", "OPENAI_API_KEY"):
        os.environ.pop(key, None)
