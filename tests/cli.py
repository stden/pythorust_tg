"""Shared process and loopback fixtures for pytest and Behave CLI contracts."""

import json
import os
import subprocess
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread

ROOT = Path(__file__).resolve().parents[1]
BIN_DIR = (ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "debug").resolve()


def run_cli(directory, binary, *args, stdin="", **settings):
    """Run a real binary without inheriting operator credentials or local config."""
    (directory / ".env").touch()
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(directory),
        "TELEGRAM_SESSION_FILE": str(directory / "absent.session"),
        "LINEAR_API_URL": "http://127.0.0.1:0/graphql",
        "OPENAI_BASE_URL": "http://127.0.0.1:0",
        "N8N_URL": "http://127.0.0.1:0",
        "TOKIO_WORKER_THREADS": "2",
        **settings,
    }
    return subprocess.run(
        [BIN_DIR / binary, *args], input=stdin, env=env, cwd=directory, text=True, capture_output=True, timeout=10
    )


@contextmanager
def local_api(*responses):
    """Serve scripted JSON at the HTTP boundary and record the actual requests."""
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.record(None)

        def do_POST(self):
            self.record(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))

        def record(self, payload):
            requests.append((self.path, payload))
            if len(requests) > len(responses):
                self.send_error(500, "Unexpected request")
                return
            body = json.dumps(responses[len(requests) - 1]).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01})
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            worker.join()
