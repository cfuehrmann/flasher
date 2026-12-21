#!/usr/bin/env python3
"""Tests for scripts/pre-commit and the mise gate log verdict.

Stdlib unittest only, auto-discovered by `python3 -m unittest discover -s
scripts/tests`. The pre-commit hook runs in a throwaway git repo with a stubbed
`mise` binary; the gate task runs the real mise executable against the task body
extracted from the repo's mise.toml with stubbed sub-tasks.
"""

import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

SCRIPTS = Path(__file__).resolve().parent.parent
REPO_ROOT = SCRIPTS.parent


def run_git(cwd, *args):
    return subprocess.run(
        ["git", *args], cwd=cwd, check=True, capture_output=True, text=True
    )


class PreCommitTests(unittest.TestCase):
    """Drive the real scripts/pre-commit in a throwaway repo with stub mise."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.repo = root / "repo"
        self.bin = root / "bin"
        self.mise_log = root / "mise.log"
        self.mise_env_log = root / "mise-env.log"
        (self.repo / "scripts").mkdir(parents=True)
        self.bin.mkdir()
        hook = self.repo / "scripts" / "pre-commit"
        shutil.copy2(SCRIPTS / "pre-commit", hook)
        hook.chmod(0o755)
        run_git(self.repo, "init", "-q", "-b", "master")
        run_git(self.repo, "config", "user.email", "test@example.invalid")
        run_git(self.repo, "config", "user.name", "Test")
        (self.repo / "README.md").write_text("seed\n")
        core_lib = self.repo / "crates" / "flasher-core" / "src" / "lib.rs"
        core_lib.parent.mkdir(parents=True)
        core_lib.write_text("// seed\n")
        run_git(self.repo, "add", ".")
        run_git(self.repo, "commit", "-qm", "init")

        mise = self.bin / "mise"
        mise.write_text(
            """#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> "$MISE_LOG"
printf 'GIT_DIR=%s GIT_INDEX_FILE=%s GIT_WORK_TREE=%s\\n' \\
    "${GIT_DIR-<unset>}" "${GIT_INDEX_FILE-<unset>}" "${GIT_WORK_TREE-<unset>}" \\
    >> "${MISE_ENV_LOG:-/dev/null}"
case "${1:-} ${2:-}" in
    "run fmt")
        if [[ -n "${MISE_FMT_TOUCH:-}" && -f "$MISE_FMT_TOUCH" ]]; then
            printf '// fmt\\n' >> "$MISE_FMT_TOUCH"
        fi
        exit "${MISE_FMT_EXIT:-0}"
        ;;
    "run mutants-check")
        exit "${MISE_MUTANTS_CHECK_EXIT:-0}"
        ;;
    "run gate"|"run rust-gate")
        exit "${MISE_GATE_EXIT:-0}"
        ;;
esac
"""
        )
        mise.chmod(0o755)

    def run_hook(self, extra_env=None):
        env = dict(os.environ)
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        env["MISE_LOG"] = str(self.mise_log)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.repo / "scripts" / "pre-commit")],
            cwd=self.repo,
            capture_output=True,
            text=True,
            env=env,
        )

    def mise_calls(self):
        if not self.mise_log.exists():
            return []
        return self.mise_log.read_text().splitlines()

    def stage_file(self, relpath, content):
        path = self.repo / relpath
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        run_git(self.repo, "add", relpath)
        return path

    def assert_skips_all_checks(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("docs-only", result.stdout)
        self.assertEqual(self.mise_calls(), [])

    def test_docs_only_readme_skips_checks(self):
        self.stage_file("README.md", "updated\n")
        self.assert_skips_all_checks(self.run_hook())

    def test_docs_only_docs_dir_skips_checks(self):
        self.stage_file("docs/foo.md", "updated\n")
        self.assert_skips_all_checks(self.run_hook())

    def test_docs_only_license_skips_checks(self):
        self.stage_file("LICENSE", "license\n")
        self.assert_skips_all_checks(self.run_hook())

    def assert_runs_fmt_and_mutants_check_only(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.mise_calls()
        self.assertIn("run fmt", calls)
        self.assertIn("run mutants-check", calls)
        self.assertNotIn("run gate", calls)
        self.assertNotIn("run rust-gate", calls)

    def test_flasher_types_change_runs_fmt_and_mutants_check(self):
        self.stage_file("crates/flasher-types/src/lib.rs", "pub fn x() {}\n")
        self.assert_runs_fmt_and_mutants_check_only(self.run_hook())

    def test_flasher_server_change_runs_fmt_and_mutants_check(self):
        self.stage_file("crates/flasher-server/src/lib.rs", "pub fn x() {}\n")
        self.assert_runs_fmt_and_mutants_check_only(self.run_hook())

    def test_script_change_runs_fmt_and_mutants_check(self):
        self.stage_file("scripts/example.sh", "#!/bin/sh\ntrue\n")
        self.assert_runs_fmt_and_mutants_check_only(self.run_hook())

    def test_fully_staged_fmt_change_is_restaged(self):
        rel = "crates/flasher-core/src/lib.rs"
        path = self.stage_file(rel, "pub fn x() {}\n")
        result = self.run_hook({"MISE_FMT_TOUCH": str(path)})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("run mutants-check", self.mise_calls())
        indexed = subprocess.run(
            ["git", "show", f":{rel}"],
            cwd=self.repo,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        self.assertIn("// fmt", indexed)

    def test_deletion_only_still_runs_mutants_check(self):
        rel = "crates/flasher-core/src/lib.rs"
        run_git(self.repo, "rm", "-q", rel)
        result = self.run_hook()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.mise_calls()
        self.assertNotIn("run fmt", calls)
        self.assertIn("run mutants-check", calls)
        self.assertNotIn("run gate", calls)
        self.assertNotIn("run rust-gate", calls)

    def test_mutants_check_failure_propagates(self):
        self.stage_file("crates/flasher-core/src/lib.rs", "pub fn x() {}\n")
        result = self.run_hook({"MISE_MUTANTS_CHECK_EXIT": "3"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pre-commit: mutants-check FAILED", result.stderr)

    def test_fmt_failure_propagates_without_mutants_check(self):
        self.stage_file("crates/flasher-core/src/lib.rs", "pub fn x() {}\n")
        result = self.run_hook({"MISE_FMT_EXIT": "4"})
        self.assertNotEqual(result.returncode, 0)
        calls = self.mise_calls()
        self.assertIn("run fmt", calls)
        self.assertNotIn("run mutants-check", calls)

    def test_commit_only_path_runs_fmt_and_mutants_check_and_sanitizes_mise_env(self):
        self.stage_file("README.md", "updated\n")
        core_rel = "crates/flasher-core/src/lib.rs"
        core = self.repo / core_rel
        core.write_text("// unstaged change\n")
        hooks_dir = self.repo / ".git" / "hooks"
        hooks_dir.mkdir(exist_ok=True)
        hook = hooks_dir / "pre-commit"
        shutil.copy2(SCRIPTS / "pre-commit", hook)
        hook.chmod(0o755)
        env = dict(os.environ)
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        env["MISE_LOG"] = str(self.mise_log)
        env["MISE_ENV_LOG"] = str(self.mise_env_log)
        result = subprocess.run(
            ["git", "commit", "--only", "-m", "only core", core_rel],
            cwd=self.repo,
            capture_output=True,
            text=True,
            env=env,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.mise_calls()
        self.assertIn("run fmt", calls)
        self.assertIn("run mutants-check", calls)
        self.assertNotIn("run gate", calls)
        self.assertNotIn("run rust-gate", calls)
        self.assertNotIn("docs-only", result.stdout)
        env_lines = self.mise_env_log.read_text().splitlines()
        self.assertGreaterEqual(len(env_lines), 2)
        for line in env_lines:
            self.assertEqual(
                line,
                "GIT_DIR=<unset> GIT_INDEX_FILE=<unset> GIT_WORK_TREE=<unset>",
            )

    def test_partial_staging_fmt_aborts_without_sweeping(self):
        rel = "crates/flasher-store/src/lib.rs"
        path = self.stage_file(rel, "staged\n")
        path.write_text("staged\nunstaged\n")
        result = self.run_hook({"MISE_FMT_TOUCH": str(path)})
        self.assertNotEqual(result.returncode, 0)
        indexed = subprocess.run(
            ["git", "show", f":{rel}"],
            cwd=self.repo,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        self.assertEqual(indexed, "staged\n")
        self.assertIn("unstaged", path.read_text())
        self.assertIn("// fmt", path.read_text())
        self.assertIn(rel, result.stderr)
        self.assertIn("re-commit", result.stderr)
        self.assertNotIn("run mutants-check", self.mise_calls())
        self.assertNotIn("run gate", self.mise_calls())


class GateLogTests(unittest.TestCase):
    """Run the real mise gate task body with stubbed web/rust/e2e tasks."""

    def setUp(self):
        self.mise = shutil.which("mise")
        if self.mise is None:
            self.skipTest("mise executable not found")
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = Path(self.tmp.name) / "repo"
        self.repo.mkdir()
        run_git(self.repo, "init", "-q", "-b", "master")
        run_git(self.repo, "config", "user.email", "test@example.invalid")
        run_git(self.repo, "config", "user.name", "Test")
        (self.repo / "README.md").write_text("seed\n")
        run_git(self.repo, "add", ".")
        run_git(self.repo, "commit", "-qm", "init")
        with (REPO_ROOT / "mise.toml").open("rb") as f:
            self.tasks = tomllib.load(f)["tasks"]

    def write_gate_config(self, e2e_body="echo e2e ok"):
        gate_body = self.tasks["gate"]["run"]
        (self.repo / "mise.toml").write_text(
            f"""[tasks.web-gate]
run = 'echo web-gate ok'

[tasks.rust-gate]
run = 'echo rust-gate ok'

[tasks.e2e]
run = {e2e_body!r}

[tasks.gate]
run = '''{gate_body}'''
"""
        )

    def run_gate(self, extra_env=None):
        env = dict(os.environ)
        env.pop("MISE_LOG", None)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [self.mise, "run", "gate"],
            cwd=self.repo,
            capture_output=True,
            text=True,
            env=env,
        )

    def test_gate_log_contains_verdict_head_and_duration(self):
        self.write_gate_config()
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        latest = self.repo / "test-output" / "gate-latest.log"
        self.assertTrue(latest.is_symlink())
        text = latest.read_text()
        self.assertIn("GATE: PASS", text)
        self.assertIn("HEAD", text)
        self.assertRegex(text, r"duration \d+s")
        head = run_git(self.repo, "rev-parse", "--short", "HEAD").stdout.strip()
        self.assertIn(head, text)
        self.assertIn("GATE: PASS", result.stdout)
        self.assertLess(len(text.splitlines()), 400)

    def test_gate_failure_still_writes_log_with_fail_verdict(self):
        self.write_gate_config(e2e_body="echo e2e failed; exit 7")
        result = self.run_gate()
        self.assertNotEqual(result.returncode, 0)
        latest = self.repo / "test-output" / "gate-latest.log"
        self.assertTrue(latest.is_symlink())
        text = latest.read_text()
        self.assertIn("GATE: FAIL", text)
        self.assertIn("HEAD", text)
        self.assertRegex(text, r"duration \d+s")

    def test_web_gate_starts_with_fmt_check(self):
        body = self.tasks["web-gate"]["run"]
        fmt = "cargo fmt --manifest-path frontends/leptos/Cargo.toml -- --check"
        self.assertIn(fmt, body)
        self.assertLess(body.index(fmt), body.index("cargo clippy"))

    def test_rust_gate_starts_with_fmt_check(self):
        body = self.tasks["rust-gate"]["run"]
        fmt = "cargo fmt --all -- --check"
        self.assertIn(fmt, body)
        self.assertLess(body.index(fmt), body.index("cargo machete"))

    def test_rust_gate_uses_hide_inclusion_graph_for_both_deny_runs(self):
        body = self.tasks["rust-gate"]["run"]
        self.assertEqual(body.count("cargo deny check --hide-inclusion-graph"), 2)

    def test_gate_fails_when_tee_fails(self):
        self.write_gate_config()
        stub_bin = Path(self.tmp.name) / "stub-bin"
        stub_bin.mkdir()
        tee = stub_bin / "tee"
        tee.write_text("#!/usr/bin/env bash\ncat >/dev/null\nexit 42\n")
        tee.chmod(0o755)
        result = self.run_gate(
            {"PATH": f"{stub_bin}:{os.environ['PATH']}"}
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tee", result.stderr)


if __name__ == "__main__":
    unittest.main()
