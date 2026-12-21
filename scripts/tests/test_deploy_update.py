#!/usr/bin/env python3
"""Fault-injection tests for the real deploy/update.sh updater.

Drives deploy/update.sh --artifact against isolated temp app dirs, a stub
systemctl, and a real localhost HTTP server. Covers the happy path and every
transactional rollback trigger: restart failure, mid-swap failure after
binaries moved, and both health-gate endpoints (/api/health and /).
"""

import http.server
import os
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parents[2]
UPDATE_SH = REPO_ROOT / "deploy" / "update.sh"


def make_artifact(path, rev, marker):
    """Build a flasher artifact tarball with the expected layout."""
    stage = path.parent / f"stage-{rev}"
    (stage / "bin").mkdir(parents=True)
    (stage / "dist").mkdir()
    for name in ("flasher", "flasher-migrate"):
        binary = stage / "bin" / name
        binary.write_text(f"#!/bin/sh\necho '{rev} {name}'\n")
        binary.chmod(0o755)
    (stage / "dist" / "index.html").write_text(
        "<!doctype html><html><head><title>Flasher</title></head>"
        f'<body><div id="app-skeleton">{marker} {rev}</div></body></html>\n'
    )
    (stage / "MANIFEST").write_text(
        "app=flasher\n"
        f"rev={rev}\n"
        "tree=clean\n"
        "built=2026-01-01T00:00:00Z\n"
        "builder=test\n"
        "glibc_max=2.34\n"
    )
    with tarfile.open(path, "w:gz") as tar:
        for name in ("MANIFEST", "bin", "dist"):
            tar.add(stage / name, arcname=name)
    return path


class FlasherHTTPServer:
    """Real localhost HTTP server serving the app dir's dist/index.html."""

    def __init__(self, app_dir):
        self.app_dir = Path(app_dir)
        self.health_status = 200
        self.root_status = 200
        self.root_override = None
        self.health_requests = 0
        self.health_requested = threading.Event()
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/api/health":
                    outer.health_requests += 1
                    outer.health_requested.set()
                    status = outer.health_status
                    body = b'{"status":"ok"}'
                elif self.path == "/":
                    status = outer.root_status
                    if outer.root_override is not None:
                        body = outer.root_override
                    else:
                        try:
                            body = (outer.app_dir / "dist" / "index.html").read_bytes()
                        except OSError:
                            body = b""
                    if status == 404:
                        body = b"not found"
                else:
                    status = 404
                    body = b"not found"
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, _format, *_args):
                return

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_exc):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


class DeployUpdateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.app = self.root / "app"
        self.fakebin = self.root / "fakebin"
        self.app.mkdir()
        self.fakebin.mkdir()
        self.systemctl_log = self.root / "systemctl.log"
        self.fail_marker = self.root / "systemctl-failed-once"
        self.write_systemctl_stub()
        self.install_release(self.app, "v1", "ONE")
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()

    def write_systemctl_stub(self):
        stub = self.fakebin / "systemctl"
        stub.write_text(
            "#!/usr/bin/env bash\n"
            "printf '%s\\n' \"$*\" >> \"$SYSTEMCTL_LOG\"\n"
            "if [[ ${1:-} == restart && ${2:-} == flasher ]]; then\n"
            "    if [[ ${FAKE_SYSTEMCTL_FAIL_FIRST:-0} == 1 "
            "&& ! -e $SYSTEMCTL_FAIL_MARKER ]]; then\n"
            "        : > \"$SYSTEMCTL_FAIL_MARKER\"\n"
            "        exit 1\n"
            "    fi\n"
            "fi\n"
            "exit 0\n"
        )
        stub.chmod(0o755)

    def install_release(self, app_dir, rev, marker):
        (app_dir / "dist").mkdir(parents=True, exist_ok=True)
        for name in ("flasher", "flasher-migrate"):
            binary = app_dir / name
            binary.write_text(f"#!/bin/sh\necho '{rev} {name}'\n")
            binary.chmod(0o755)
        (app_dir / "dist" / "index.html").write_text(
            "<!doctype html><html><head><title>Flasher</title></head>"
            f'<body><div id="app-skeleton">{marker} {rev}</div></body></html>\n'
        )

    def build_artifact(self, rev, marker):
        return make_artifact(self.artifacts / f"flasher-{rev}.tar.gz", rev, marker)

    def read(self, path):
        return Path(path).read_text()

    def assert_release(self, rev, marker):
        self.assertIn(f"{rev} flasher", self.read(self.app / "flasher"))
        self.assertIn(f"{rev} flasher-migrate", self.read(self.app / "flasher-migrate"))
        index = self.read(self.app / "dist" / "index.html")
        self.assertIn(marker, index)
        self.assertIn(f"<title>Flasher</title>", index)

    def systemctl_restarts(self):
        if not self.systemctl_log.exists():
            return []
        lines = self.systemctl_log.read_text().splitlines()
        return [line for line in lines if line == "restart flasher"]

    def update_env(self, server, extra_env=None, path_prefix=None):
        env = {
            key: value for key, value in os.environ.items()
            if not key.startswith("FLASHER_")
        }
        env.update(
            {
                "FLASHER_APP_DIR": str(self.app),
                "FLASHER_SRC_DIR": str(self.root / "src"),
                "FLASHER_SYSTEMCTL_BIN": str(self.fakebin / "systemctl"),
                "FLASHER_JOURNALCTL_BIN": shutil.which("true") or "/bin/true",
                "FLASHER_HEALTH_URL": f"http://127.0.0.1:{server.port}/api/health",
                "FLASHER_ROOT_URL": f"http://127.0.0.1:{server.port}/",
                "FLASHER_HEALTH_ATTEMPTS": "2",
                "FLASHER_HEALTH_INTERVAL": "0",
                "SYSTEMCTL_LOG": str(self.systemctl_log),
                "SYSTEMCTL_FAIL_MARKER": str(self.fail_marker),
            }
        )
        if extra_env:
            env.update(extra_env)
        if path_prefix:
            env["PATH"] = f"{path_prefix}:{env['PATH']}"
        return env

    def run_update(self, artifact, server, extra_env=None, path_prefix=None):
        env = self.update_env(server, extra_env, path_prefix)
        return subprocess.run(
            ["bash", str(UPDATE_SH), "--artifact", str(artifact)],
            capture_output=True,
            text=True,
            env=env,
            timeout=30,
        )

    def test_happy_path_upgrades_and_keeps_prev(self):
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            result = self.run_update(artifact, server)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("flasher v2 is up", result.stdout)
        self.assert_release("v2", "TWO")
        self.assert_release_in(self.app / ".prev", "v1", "ONE")
        self.assertEqual(len(self.systemctl_restarts()), 1)
        self.assertFalse((self.app / "dist.old").exists())

    def assert_release_in(self, app_dir, rev, marker):
        self.assertIn(f"{rev} flasher", self.read(app_dir / "flasher"))
        self.assertIn(f"{rev} flasher-migrate", self.read(app_dir / "flasher-migrate"))
        self.assertIn(marker, self.read(app_dir / "dist" / "index.html"))

    def test_systemctl_restart_failure_triggers_complete_rollback(self):
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            result = self.run_update(
                artifact, server, extra_env={"FAKE_SYSTEMCTL_FAIL_FIRST": "1"}
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rolling back", result.stderr)
        self.assert_release("v1", "ONE")
        self.assertEqual(len(self.systemctl_restarts()), 2)

    def test_mid_swap_failure_after_binaries_moved_rolls_back(self):
        artifact = self.build_artifact("v2", "TWO")
        faultbin = self.root / "faultbin"
        faultbin.mkdir()
        real_mv = shutil.which("mv")
        wrapper = faultbin / "mv"
        wrapper.write_text(
            "#!/usr/bin/env bash\n"
            "set -eu\n"
            "if [[ ${1:-} == \"$MV_FAIL_SRC\" && ${2:-} == \"$MV_FAIL_DST\" ]]; then\n"
            "    echo \"fault: injected mv failure $1 -> $2\" >&2\n"
            "    exit 1\n"
            "fi\n"
            f"exec '{real_mv}' \"$@\"\n"
        )
        wrapper.chmod(0o755)
        env = {
            "MV_FAIL_SRC": str(self.app / ".dist.new"),
            "MV_FAIL_DST": str(self.app / "dist"),
        }
        with FlasherHTTPServer(self.app) as server:
            result = self.run_update(
                artifact, server, extra_env=env, path_prefix=str(faultbin)
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fault: injected mv failure", result.stderr)
        self.assertIn("rolling back", result.stderr)
        # Complete v1 restore: no mixed v1/v2 binaries or dist.
        self.assert_release("v1", "ONE")
        # The swap failed before the deploy restart; rollback restarts v1 once.
        self.assertEqual(len(self.systemctl_restarts()), 1)
        self.assertFalse((self.app / "dist.old").exists())

    def test_health_endpoint_failure_triggers_rollback(self):
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            server.health_status = 500
            result = self.run_update(artifact, server)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("did not become healthy", result.stderr)
        self.assert_release("v1", "ONE")
        self.assertEqual(len(self.systemctl_restarts()), 2)

    def test_root_404_rolls_back(self):
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            server.root_status = 404
            result = self.run_update(artifact, server)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("did not become healthy", result.stderr)
        self.assert_release("v1", "ONE")
        self.assertEqual(len(self.systemctl_restarts()), 2)

    def test_root_without_app_title_rolls_back(self):
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            server.root_override = b"<html><body>broken dist</body></html>"
            result = self.run_update(artifact, server)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("did not become healthy", result.stderr)
        self.assert_release("v1", "ONE")
        self.assertEqual(len(self.systemctl_restarts()), 2)

    def test_rollback_removes_new_flasher_migrate_when_absent_before(self):
        (self.app / "flasher-migrate").unlink()
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            server.health_status = 500
            result = self.run_update(artifact, server)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rolling back", result.stderr)
        self.assertIn("v1 flasher", self.read(self.app / "flasher"))
        self.assertFalse((self.app / "flasher-migrate").exists())
        self.assertIn("ONE", self.read(self.app / "dist" / "index.html"))
        self.assertEqual(len(self.systemctl_restarts()), 2)

    def test_rollback_removes_new_dist_when_absent_before(self):
        shutil.rmtree(self.app / "dist")
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            server.health_status = 500
            result = self.run_update(artifact, server)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rolling back", result.stderr)
        self.assertIn("v1 flasher", self.read(self.app / "flasher"))
        self.assertIn("v1 flasher-migrate", self.read(self.app / "flasher-migrate"))
        self.assertFalse((self.app / "dist").exists())
        self.assertFalse((self.app / "dist.old").exists())
        self.assertEqual(len(self.systemctl_restarts()), 2)

    def test_first_ever_deploy_failure_removes_all_installed_files(self):
        for name in ("flasher", "flasher-migrate"):
            (self.app / name).unlink()
        shutil.rmtree(self.app / "dist")
        artifact = self.build_artifact("v2", "TWO")
        with FlasherHTTPServer(self.app) as server:
            server.health_status = 500
            result = self.run_update(artifact, server)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("first deploy", result.stderr)
        self.assertFalse((self.app / "flasher").exists())
        self.assertFalse((self.app / "flasher-migrate").exists())
        self.assertFalse((self.app / "dist").exists())
        self.assertFalse((self.app / ".prev").exists())
        self.assertEqual(
            [path for path in self.app.rglob("*") if path.is_file()], []
        )
        # Only the deploy restart happened; rollback had no previous binary.
        self.assertEqual(len(self.systemctl_restarts()), 1)

    def test_sigterm_during_health_wait_rolls_back_and_cleans_temp(self):
        artifact = self.build_artifact("v2", "TWO")
        tmpdir = self.root / "updater-tmp"
        tmpdir.mkdir()
        with FlasherHTTPServer(self.app) as server:
            server.health_status = 500
            env = self.update_env(
                server,
                extra_env={
                    "FLASHER_HEALTH_ATTEMPTS": "30",
                    "FLASHER_HEALTH_INTERVAL": "1",
                    "TMPDIR": str(tmpdir),
                },
            )
            proc = subprocess.Popen(
                ["bash", str(UPDATE_SH), "--artifact", str(artifact)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=env,
            )
            try:
                self.assertTrue(
                    server.health_requested.wait(timeout=10),
                    "updater never reached the health gate",
                )
                proc.send_signal(signal.SIGTERM)
                stdout, stderr = proc.communicate(timeout=30)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=10)
        self.assertEqual(proc.returncode, 143, stdout + stderr)
        self.assertIn("rolling back", stderr)
        self.assert_release("v1", "ONE")
        self.assertEqual(len(self.systemctl_restarts()), 2)
        self.assertEqual(list(tmpdir.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
