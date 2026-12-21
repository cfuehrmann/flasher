#!/usr/bin/env python3
"""Unit/integration tests for the scripts/ helpers (stdlib unittest only).

Covers scripts/reap-targets (dry-run, lock fail-closed, symlink refusal,
legacy + generation-aware cache audit, gate-latest protection),
scripts/e2e-threads (clamping + FLASHER_E2E_THREADS override),
scripts/mutants-check (live / dead / invalid patterns), and
scripts/resolve-mutants-file (path normalization + fail-closed validation).
"""

import fcntl
import importlib.machinery
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

SCRIPTS = Path(__file__).resolve().parent.parent
DAY = 86400.0


def load_module(name, filename):
    loader = importlib.machinery.SourceFileLoader(name, str(SCRIPTS / filename))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


reap = load_module("reap_targets", "reap-targets")
mutants_check = load_module("mutants_check", "mutants-check")
resolver = load_module("resolve_mutants_file", "resolve-mutants-file")


def set_mtime_tree(root: Path, when: float) -> None:
    for dirpath, _dirnames, filenames in os.walk(root):
        for name in filenames:
            p = Path(dirpath) / name
            if not p.is_symlink():
                os.utime(p, (when, when))
        os.utime(dirpath, (when, when))


def make_file(path: Path, content=b"x") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)
    return path


def entries_for(cats, category):
    return [entry for _prof, entry, _sz in cats[category]]


class ReapCacheAuditTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / "target"
        self.prof = self.root / "debug"
        (self.prof / "build").mkdir(parents=True)
        self.now = time.time()

    def audit(self, age_days=7):
        return reap.audit_primary_cache(self.root, age_days, self.now)

    def test_legacy_layout_requires_nested_1100_layout(self):
        deps = make_file(self.prof / "deps" / "libfoo.rlib")
        set_mtime_tree(self.prof / "deps", self.now - 30 * DAY)
        cats = self.audit()
        self.assertEqual(entries_for(cats, "legacy_deps_fingerprint"), [])
        # Add nested 1.100 layout: <crate>/<16hex>
        nested = make_file(
            self.prof / "build" / "somecrate" / "0123456789abcdef" / "out.txt"
        )
        set_mtime_tree(self.prof / "build" / "somecrate", self.now - 1 * DAY)
        cats = self.audit()
        self.assertIn(self.prof / "deps", entries_for(cats, "legacy_deps_fingerprint"))
        self.assertTrue(deps.exists())
        self.assertTrue(nested.exists())

    def test_legacy_layout_requires_age(self):
        make_file(self.prof / "deps" / "libfoo.rlib")
        make_file(self.prof / "build" / "somecrate" / "0123456789abcdef" / "out.txt")
        set_mtime_tree(self.prof / "deps", self.now - 1 * DAY)
        set_mtime_tree(self.prof / "build" / "somecrate", self.now)
        cats = self.audit()
        self.assertEqual(entries_for(cats, "legacy_deps_fingerprint"), [])

    def test_legacy_flat_build_requires_nested_layout(self):
        flat = self.prof / "build" / "somecrate-0123456789abcdef"
        make_file(flat / "out.txt")
        set_mtime_tree(flat, self.now - 30 * DAY)
        cats = self.audit()
        self.assertEqual(entries_for(cats, "legacy_flat_build"), [])
        make_file(self.prof / "build" / "othercrate" / "aaaaaaaaaaaaaaaa" / "o.txt")
        set_mtime_tree(self.prof / "build" / "othercrate", self.now - 1 * DAY)
        cats = self.audit()
        self.assertIn(flat, entries_for(cats, "legacy_flat_build"))

    def test_generation_aware_preserves_same_generation_and_prunes_older(self):
        base = self.prof / "build" / "somecrate"
        newest = make_file(base / "1111111111111111" / "out.txt")
        same_gen = make_file(base / "2222222222222222" / "out.txt")
        older_gen = make_file(base / "3333333333333333" / "out.txt")
        set_mtime_tree(base / "1111111111111111", self.now - 1 * DAY)
        set_mtime_tree(base / "2222222222222222", self.now - 2 * DAY)
        set_mtime_tree(base / "3333333333333333", self.now - 20 * DAY)
        cats = self.audit()
        pruned = entries_for(cats, "superseded_build_hashes")
        self.assertIn(base / "3333333333333333", pruned)
        self.assertNotIn(base / "1111111111111111", pruned)
        self.assertNotIn(base / "2222222222222222", pruned)
        for p in (newest, same_gen, older_gen):
            self.assertTrue(p.exists())

    def test_idle_generation_prunes_all_older_hashes(self):
        base = self.prof / "build" / "somecrate"
        hashes = [f"{i:016x}" for i in range(1, 6)]
        paths = []
        for idx, h in enumerate(hashes):
            paths.append(make_file(base / h / "out.txt"))
            # Span four hours, all well past the 7-day cutoff.
            age = 8 * DAY + idx * 3600
            set_mtime_tree(base / h, self.now - age)
        cats = self.audit()
        pruned = entries_for(cats, "superseded_build_hashes")
        self.assertEqual(
            pruned, [base / h for h in hashes[1:]]
        )
        self.assertNotIn(base / hashes[0], pruned)
        for p in paths:
            self.assertTrue(p.exists())

    def test_active_generation_keeps_all_recent_hashes(self):
        base = self.prof / "build" / "somecrate"
        hashes = [f"{i + 10:016x}" for i in range(3)]
        paths = []
        for h in hashes:
            paths.append(make_file(base / h / "out.txt"))
        # Newest 1 day old; older entries around 2 days old.
        set_mtime_tree(base / hashes[0], self.now - 1 * DAY)
        set_mtime_tree(base / hashes[1], self.now - 2 * DAY)
        set_mtime_tree(base / hashes[2], self.now - 2 * DAY - 4 * 3600)
        cats = self.audit()
        self.assertEqual(entries_for(cats, "superseded_build_hashes"), [])
        for p in paths:
            self.assertTrue(p.exists())

    def test_active_generation_preserves_same_generation_past_cutoff(self):
        base = self.prof / "build" / "somecrate"
        newest = make_file(base / "aaaaaaaaaaaaaaaa" / "out.txt")
        same_gen = make_file(base / "bbbbbbbbbbbbbbbb" / "out.txt")
        older_gen = make_file(base / "cccccccccccccccc" / "out.txt")
        # Active crate: newest is fresh, same-gen is older than the cutoff but
        # within age_secs of newest, older-gen is both past cutoff and older.
        set_mtime_tree(base / "aaaaaaaaaaaaaaaa", self.now - 1 * DAY)
        set_mtime_tree(base / "bbbbbbbbbbbbbbbb", self.now - 7.5 * DAY)
        set_mtime_tree(base / "cccccccccccccccc", self.now - 9 * DAY)
        cats = self.audit()
        pruned = entries_for(cats, "superseded_build_hashes")
        self.assertEqual(pruned, [base / "cccccccccccccccc"])
        self.assertNotIn(base / "bbbbbbbbbbbbbbbb", pruned)
        for p in (newest, same_gen, older_gen):
            self.assertTrue(p.exists())

    def test_apply_recheck_keeps_sole_hash_when_newest_disappears(self):
        base = self.prof / "build" / "somecrate"
        make_file(base / "1111111111111111" / "out.txt")
        make_file(base / "2222222222222222" / "out.txt")
        when = self.now - 8 * DAY
        set_mtime_tree(base / "1111111111111111", when)
        set_mtime_tree(base / "2222222222222222", when)
        cats = self.audit()
        planned = [
            (entry, "superseded_build_hashes")
            for entry in entries_for(cats, "superseded_build_hashes")
        ]
        self.assertEqual(len(planned), 1)
        planned_entry = planned[0][0]
        retained = (
            base / "2222222222222222"
            if planned_entry == base / "1111111111111111"
            else base / "1111111111111111"
        )
        self.assertTrue(retained.exists())
        # The retained equal-mtime sibling disappears before apply runs.
        shutil.rmtree(retained)
        removed, freed = reap.prune_profile_cache(
            self.root, self.prof, planned, 7
        )
        self.assertEqual((removed, freed), (0, 0))
        self.assertTrue(planned_entry.exists())
        self.assertEqual(
            [p.name for p in base.iterdir()], [planned_entry.name]
        )

    def test_apply_recheck_preserves_same_generation_after_idle_to_active(self):
        base = self.prof / "build" / "somecrate"
        newest = make_file(base / "aaaaaaaaaaaaaaaa" / "out.txt")
        older = make_file(base / "bbbbbbbbbbbbbbbb" / "out.txt")
        set_mtime_tree(base / "aaaaaaaaaaaaaaaa", self.now - 8 * DAY)
        set_mtime_tree(base / "bbbbbbbbbbbbbbbb", self.now - 8 * DAY - 3600)
        cats = self.audit()
        planned = [
            (entry, "superseded_build_hashes")
            for entry in entries_for(cats, "superseded_build_hashes")
        ]
        self.assertEqual(
            planned, [(base / "bbbbbbbbbbbbbbbb", "superseded_build_hashes")]
        )
        # A fresh build arrives before apply. The newest is now 4d old (active),
        # so the 8d-old hash is within the same-generation window and retained.
        fresh = make_file(base / "cccccccccccccccc" / "out.txt")
        set_mtime_tree(base / "cccccccccccccccc", self.now - 4 * DAY)
        removed, freed = reap.prune_profile_cache(
            self.root, self.prof, planned, 7
        )
        self.assertEqual((removed, freed), (0, 0))
        for p in (newest, older, fresh):
            self.assertTrue(p.exists())

    def test_symlink_entries_are_never_candidates(self):
        outside = make_file(Path(self.tmp.name) / "outside" / "keep.txt")
        set_mtime_tree(Path(self.tmp.name) / "outside", self.now - 30 * DAY)
        link = self.prof / "build" / "somecrate-0123456789abcdef"
        link.parent.mkdir(parents=True, exist_ok=True)
        os.symlink(Path(self.tmp.name) / "outside", link)
        make_file(self.prof / "build" / "othercrate" / "aaaaaaaaaaaaaaaa" / "o.txt")
        set_mtime_tree(self.prof / "build" / "othercrate", self.now - 1 * DAY)
        cats = self.audit()
        self.assertEqual(entries_for(cats, "legacy_flat_build"), [])
        self.assertTrue(link.is_symlink())
        self.assertTrue(outside.exists())

    def test_symlinked_target_root_is_ignored(self):
        real = Path(self.tmp.name) / "real-target"
        make_file(real / "debug" / "deps" / "x.rlib")
        link_root = Path(self.tmp.name) / "link-target"
        os.symlink(real, link_root)
        cats = reap.audit_primary_cache(link_root, 7, self.now)
        for items in cats.values():
            self.assertEqual(items, [])


def run_git(cwd, *args):
    subprocess.run(["git", *args], cwd=cwd, check=True,
                   capture_output=True, text=True)


class ReapIntegrationTests(unittest.TestCase):
    """Drive the real scripts/reap-targets CLI in a throwaway git repo."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = Path(self.tmp.name) / "repo"
        (self.repo / "scripts").mkdir(parents=True)
        shutil.copy2(SCRIPTS / "reap-targets", self.repo / "scripts" / "reap-targets")
        os.chmod(self.repo / "scripts" / "reap-targets", 0o755)
        run_git(self.repo, "init", "-q", "-b", "master")
        run_git(self.repo, "config", "user.email", "test@example.invalid")
        run_git(self.repo, "config", "user.name", "Test")
        (self.repo / "README").write_text("x\n")
        (self.repo / ".gitignore").write_text(
            "/target/\n/frontends/leptos/target/\n"
        )
        run_git(self.repo, "add", ".")
        run_git(self.repo, "commit", "-qm", "init")
        self.now = time.time()

    def run_reap(self, *args):
        return subprocess.run(
            [str(self.repo / "scripts" / "reap-targets"), *args],
            cwd=self.repo, capture_output=True, text=True,
        )

    def make_cache_entry(self):
        prof = self.repo / "target" / "debug"
        nested = prof / "build" / "somecrate" / "0123456789abcdef"
        make_file(nested / "out.txt")
        deps = prof / "deps"
        victim = make_file(deps / "libfoo.rlib")
        set_mtime_tree(deps, self.now - 30 * DAY)
        set_mtime_tree(prof / "build" / "somecrate", self.now - 1 * DAY)
        return prof, victim

    def test_dry_run_makes_no_deletions(self):
        _prof, victim = self.make_cache_entry()
        log = make_file(self.repo / "test-output" / "gate-20000101-000000.log", b"log")
        result = self.run_reap("--prune-cache", "--prune-logs", "--max-logs", "0")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(victim.exists())
        self.assertTrue(log.exists())

    def test_lock_held_skips_profile_fail_closed(self):
        prof, victim = self.make_cache_entry()
        lock = self.repo / "target" / ".cargo-lock"
        lock.parent.mkdir(parents=True, exist_ok=True)
        lock.touch()
        fd = os.open(str(lock), os.O_RDONLY)
        self.addCleanup(os.close, fd)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        result = self.run_reap("--apply", "--prune-cache")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Cargo lock busy", result.stderr)
        self.assertTrue(victim.exists())
        self.assertTrue(prof.exists())

    def make_linked_stale_worktree(self):
        """Linked worktree whose clean HEAD is an ancestor of origin/master."""
        wt = Path(self.tmp.name) / "wt"
        run_git(self.repo, "worktree", "add", "-q", "-b", "old", str(wt), "HEAD")
        (self.repo / "README").write_text("y\n")
        run_git(self.repo, "add", "README")
        run_git(self.repo, "commit", "-qm", "advance")
        run_git(self.repo, "update-ref", "refs/remotes/origin/master", "HEAD")
        target = wt / "target"
        make_file(target / "debug" / "artifact.bin")
        return wt, target

    def assert_linked_target_lock_skips(self, lock_rel):
        wt, target = self.make_linked_stale_worktree()
        lock = target / lock_rel
        lock.parent.mkdir(parents=True, exist_ok=True)
        lock.touch()
        fd = os.open(str(lock), os.O_RDONLY)
        self.addCleanup(os.close, fd)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)

        dry = self.run_reap()
        self.assertEqual(dry.returncode, 0, dry.stdout + dry.stderr)
        self.assertIn("verdict: ELIGIBLE", dry.stdout)

        result = self.run_reap("--apply")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Cargo/Trunk lock busy or unreadable", result.stderr)
        self.assertIn(str(target), result.stderr)
        self.assertTrue(target.exists())
        self.assertTrue(lock.exists())
        self.assertTrue(wt.exists())

    def test_linked_target_locked_profile_lock_is_skipped(self):
        self.assert_linked_target_lock_skips("debug/.cargo-lock")

    def test_linked_target_locked_root_lock_is_skipped(self):
        self.assert_linked_target_lock_skips(".cargo-lock")

    def test_apply_prunes_stale_cache_and_preserves_symlink_target(self):
        _prof, victim = self.make_cache_entry()
        outside = make_file(Path(self.tmp.name) / "outside" / "keep.txt")
        set_mtime_tree(Path(self.tmp.name) / "outside", self.now - 30 * DAY)
        link = self.repo / "target" / "debug" / "build" / "flatcrate-0123456789abcdef"
        os.symlink(Path(self.tmp.name) / "outside", link)
        result = self.run_reap("--apply", "--prune-cache")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(victim.exists())
        self.assertTrue(link.is_symlink())
        self.assertTrue(outside.exists())

    def test_apply_prunes_idle_group_keeping_newest_hash(self):
        prof = self.repo / "target" / "debug"
        base = prof / "build" / "somecrate"
        hashes = [f"{i:016x}" for i in range(1, 6)]
        for idx, h in enumerate(hashes):
            make_file(base / h / "out.txt")
            age = 8 * DAY + idx * 3600
            set_mtime_tree(base / h, time.time() - age)
        result = self.run_reap("--apply", "--prune-cache")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("pruned 4 stale primary cache dir(s)", result.stdout)
        self.assertTrue((base / hashes[0]).exists())
        for h in hashes[1:]:
            self.assertFalse((base / h).exists())

    def test_gate_latest_log_target_is_protected(self):
        out = self.repo / "test-output"
        out.mkdir(parents=True)
        oldest = make_file(out / "gate-20000101-000000.log", b"oldest")
        middle = make_file(out / "gate-20000102-000000.log", b"middle")
        newest = make_file(out / "gate-20000103-000000.log", b"newest")
        for p, age in ((oldest, 30), (middle, 20), (newest, 10)):
            t = self.now - age * DAY
            os.utime(p, (t, t))
        os.symlink(oldest.name, out / "gate-latest.log")
        result = self.run_reap("--apply", "--prune-logs", "--max-logs", "1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        # gate-latest.log points at `oldest`: protected even though it is
        # beyond the keep limit. `middle` is pruned, `newest` kept.
        self.assertTrue(oldest.exists())
        self.assertTrue(newest.exists())
        self.assertFalse(middle.exists())
        self.assertTrue((out / "gate-latest.log").is_symlink())


class DoctorTests(unittest.TestCase):
    """Drive scripts/doctor with fake same-path binaries and mise pins."""

    PINS = """\
aqua:EmbarkStudios/cargo-deny          0.22.3
aqua:bnjbvr/cargo-machete              0.10.1
aqua:mozilla/sccache                   0.14.0
aqua:nextest-rs/nextest/cargo-nextest  0.9.151
github:sourcefrog/cargo-mutants        27.1.0
github:trunk-rs/trunk                  0.22.2
rust                                   1.100.1
"""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.repo = root / "repo"
        self.bin = root / "bin"
        self.repo.mkdir()
        self.bin.mkdir()
        run_git(self.repo, "init", "-q", "-b", "master")
        run_git(self.repo, "config", "user.email", "test@example.invalid")
        run_git(self.repo, "config", "user.name", "Test")
        (self.repo / "README").write_text("x\n")
        run_git(self.repo, "add", ".")
        run_git(self.repo, "commit", "-qm", "init")

        self.write_tool(
            "mise",
            """#!/usr/bin/env bash
set -euo pipefail
bin_dir=$(cd "$(dirname "$0")" && pwd)
case "${1:-}" in
    ls) cat "$bin_dir/pins.txt" ;;
    which) echo "$bin_dir/${2:?}" ;;
    *) exit 1 ;;
esac
""",
        )
        (self.bin / "pins.txt").write_text(self.PINS)
        self.set_cargo_version("1.100.1")
        self.write_tool("trunk", "#!/usr/bin/env bash\necho 'trunk 0.22.2 (fake)'\n")
        self.write_tool(
            "cargo-nextest",
            "#!/usr/bin/env bash\necho 'cargo-nextest 0.9.151 (fake)'\n",
        )
        self.write_tool(
            "cargo-machete",
            "#!/usr/bin/env bash\necho 'cargo-machete 0.10.1 (fake)'\n",
        )
        self.write_tool(
            "cargo-deny",
            "#!/usr/bin/env bash\necho 'cargo-deny 0.22.3 (fake)'\n",
        )
        self.write_tool(
            "cargo-mutants",
            "#!/usr/bin/env bash\necho 'cargo-mutants 27.1.0 (fake)'\n",
        )
        self.write_tool(
            "sccache",
            "#!/usr/bin/env bash\necho 'sccache 0.14.0 (fake)'\n",
        )

    def write_tool(self, name, body):
        path = self.bin / name
        path.write_text(body)
        path.chmod(0o755)
        return path

    def set_cargo_version(self, version):
        self.write_tool(
            "cargo",
            f"""#!/usr/bin/env bash
if [[ "${{1:-}}" == "mutants" ]]; then
    echo "cargo-mutants 27.1.0 (fake)"
else
    echo "cargo {version} (fake)"
fi
""",
        )

    def set_cargo_probe_failure(self):
        self.write_tool(
            "cargo",
            """#!/usr/bin/env bash
if [[ "${1:-}" == "mutants" ]]; then
    echo "cargo-mutants 27.1.0 (fake)"
    exit 0
fi
exit 1
""",
        )

    def run_doctor(self):
        env = dict(os.environ)
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        return subprocess.run(
            [str(SCRIPTS / "doctor")],
            cwd=self.repo,
            capture_output=True,
            text=True,
            env=env,
        )

    def test_same_path_matching_version_passes(self):
        result = self.run_doctor()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("doctor: PASS", result.stdout)

    def test_same_path_wrong_version_fails(self):
        self.set_cargo_version("9.9.9")
        result = self.run_doctor()
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("cargo:", result.stderr)
        self.assertIn("9.9.9", result.stderr)
        self.assertIn("pin '1.100.1'", result.stderr)
        self.assertIn("doctor: FAIL", result.stderr)

    def test_same_path_failed_version_probe_fails(self):
        self.set_cargo_probe_failure()
        result = self.run_doctor()
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("cargo: version probe failed", result.stderr)
        self.assertIn("pin '1.100.1'", result.stderr)
        self.assertIn("doctor: FAIL", result.stderr)

    def test_sccache_same_path_wrong_version_fails(self):
        self.write_tool(
            "sccache",
            "#!/usr/bin/env bash\necho 'sccache 9.9.9 (fake)'\n",
        )
        result = self.run_doctor()
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("sccache:", result.stderr)
        self.assertIn("9.9.9", result.stderr)
        self.assertIn("pin '0.14.0'", result.stderr)
        self.assertIn("doctor: FAIL", result.stderr)

    def test_same_path_nonzero_probe_with_matching_version_fails(self):
        self.write_tool(
            "cargo",
            """#!/usr/bin/env bash
if [[ "${1:-}" == "mutants" ]]; then
    echo "cargo-mutants 27.1.0 (fake)"
    exit 0
fi
echo "cargo 1.100.1 (fake)"
exit 1
""",
        )
        result = self.run_doctor()
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("cargo: version probe failed", result.stderr)
        self.assertIn("exit 1", result.stderr)
        self.assertIn("pin '1.100.1'", result.stderr)
        self.assertIn("doctor: FAIL", result.stderr)


class E2eThreadsTests(unittest.TestCase):
    def run_threads(self, threads_env=None, cpus=None):
        env = dict(os.environ)
        env.pop("FLASHER_E2E_THREADS", None)
        tmp = None
        if cpus is not None:
            tmp = tempfile.TemporaryDirectory()
            self.addCleanup(tmp.cleanup)
            stub = Path(tmp.name) / "nproc"
            stub.write_text(f"#!/bin/sh\necho {cpus}\n")
            stub.chmod(0o755)
            env["PATH"] = f"{tmp.name}:{env['PATH']}"
        if threads_env is not None:
            env["FLASHER_E2E_THREADS"] = threads_env
        return subprocess.run(
            [str(SCRIPTS / "e2e-threads")], capture_output=True, text=True, env=env
        )

    def test_default_clamping(self):
        for cpus, expected in ((1, "4"), (3, "4"), (6, "4"), (8, "5"),
                               (12, "8"), (16, "8"), (32, "8")):
            result = self.run_threads(cpus=cpus)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), expected, f"cpus={cpus}")

    def test_valid_override_wins(self):
        result = self.run_threads(threads_env="7", cpus=2)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "7")

    def test_invalid_override_exits_2(self):
        for bad in ("0", "-1", "abc", "1.5", " 3", "3 "):
            result = self.run_threads(threads_env=bad)
            self.assertEqual(result.returncode, 2, f"value={bad!r}: {result.stdout}")
            self.assertIn("invalid FLASHER_E2E_THREADS", result.stderr)


class MutantsCheckTests(unittest.TestCase):
    LINES = [
        "src/main.rs:10:5: replace > with == in main",
        "src/markdown.rs:32:9: replace | with ^ in render_html",
        "src/groom.rs:20:1: replace foo -> Bar with ()",
    ]

    def test_live_pattern_passes(self):
        ok = mutants_check.check_registry(
            "test", [r"replace > with == in main"], self.LINES)
        self.assertTrue(ok)

    def test_dead_pattern_fails(self):
        ok = mutants_check.check_registry(
            "test", [r"replace nonexistent_operator in nowhere"], self.LINES)
        self.assertFalse(ok)

    def test_invalid_regex_fails(self):
        ok = mutants_check.check_registry(
            "test", ["replace (unclosed in main"], self.LINES)
        self.assertFalse(ok)

    def test_mixed_live_and_dead_fails(self):
        ok = mutants_check.check_registry(
            "test",
            [r"in main", r"dead_pattern_xyz"],
            self.LINES,
        )
        self.assertFalse(ok)


REPO_ROOT = SCRIPTS.parent


class ResolveNormalizeRootTests(unittest.TestCase):
    def norm(self, pattern, crate="flasher-core"):
        return resolver.normalize_root(crate, pattern, REPO_ROOT)

    def test_crate_relative_src(self):
        self.assertEqual(self.norm("src/lib.rs"), "crates/flasher-core/src/lib.rs")

    def test_workspace_relative(self):
        pattern = "crates/flasher-core/src/lib.rs"
        self.assertEqual(self.norm(pattern), pattern)

    def test_crate_name_prefixed(self):
        self.assertEqual(
            self.norm("flasher-core/src/lib.rs"), "crates/flasher-core/src/lib.rs")

    def test_leading_dot_slash_and_dot_segments(self):
        self.assertEqual(
            self.norm("./src/lib.rs"), "crates/flasher-core/src/lib.rs")
        self.assertEqual(
            self.norm("src/./lib.rs"), "crates/flasher-core/src/lib.rs")

    def test_absolute_under_repo_root(self):
        absolute = str(REPO_ROOT / "crates/flasher-core/src/lib.rs")
        self.assertEqual(self.norm(absolute), "crates/flasher-core/src/lib.rs")

    def test_globs_preserved(self):
        self.assertEqual(
            self.norm("src/m*.rs"), "crates/flasher-core/src/m*.rs")
        self.assertEqual(
            self.norm("crates/flasher-core/src/*.rs"),
            "crates/flasher-core/src/*.rs")
        self.assertEqual(
            self.norm("src/[a-z]?.rs"), "crates/flasher-core/src/[a-z]?.rs")

    def test_cross_crate_workspace_form_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("crates/flasher-core/src/lib.rs", crate="flasher-store")

    def test_cross_crate_name_form_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("flasher-core/src/lib.rs", crate="flasher-store")

    def test_web_path_rejected_in_root_mode(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("frontends/leptos/src/markdown.rs")

    def test_traversal_rejected(self):
        for pattern in ("../outside.rs", "src/../../outside.rs",
                        "crates/flasher-core/../flasher-store/src/lib.rs"):
            with self.assertRaises(resolver.ResolveError, msg=pattern):
                self.norm(pattern)

    def test_absolute_outside_repo_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("/etc/passwd")

    def test_unknown_crate_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("src/lib.rs", crate="nope-crate")

    def test_invalid_crate_names_rejected(self):
        for crate in ("..", "a/b", "a\\b", "", "   ", "a b", "../flasher-core"):
            with self.assertRaises(resolver.ResolveError, msg=repr(crate)):
                self.norm("src/lib.rs", crate=crate)

    def test_empty_pattern_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("")


class ResolveNormalizeWebTests(unittest.TestCase):
    def norm(self, pattern):
        return resolver.normalize_web(pattern, REPO_ROOT)

    def test_package_relative_src(self):
        self.assertEqual(self.norm("src/markdown.rs"), "src/markdown.rs")

    def test_repo_root_relative(self):
        self.assertEqual(
            self.norm("frontends/leptos/src/markdown.rs"), "src/markdown.rs")

    def test_leading_dot_slash(self):
        self.assertEqual(self.norm("./src/markdown.rs"), "src/markdown.rs")
        self.assertEqual(
            self.norm("./frontends/leptos/src/markdown.rs"), "src/markdown.rs")

    def test_absolute_under_repo_root(self):
        absolute = str(REPO_ROOT / "frontends/leptos/src/markdown.rs")
        self.assertEqual(self.norm(absolute), "src/markdown.rs")

    def test_globs_preserved(self):
        self.assertEqual(self.norm("src/m*.rs"), "src/m*.rs")
        self.assertEqual(
            self.norm("frontends/leptos/src/*.rs"), "src/*.rs")

    def test_root_crate_path_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("crates/flasher-core/src/lib.rs")

    def test_other_frontend_path_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("frontends/other/src/lib.rs")

    def test_traversal_rejected(self):
        for pattern in ("../outside.rs", "src/../../outside.rs",
                        "frontends/leptos/../../crates/flasher-core/src/lib.rs"):
            with self.assertRaises(resolver.ResolveError, msg=pattern):
                self.norm(pattern)

    def test_absolute_outside_repo_rejected(self):
        with self.assertRaises(resolver.ResolveError):
            self.norm("/etc/passwd")


class ResolveValidationTests(unittest.TestCase):
    """Fail-closed matching against --list-files, with cargo stubbed out."""

    def test_matching_file_resolves(self):
        original = resolver.list_files
        resolver.list_files = lambda crate, pattern, root=REPO_ROOT: [pattern]
        self.addCleanup(setattr, resolver, "list_files", original)
        self.assertEqual(
            resolver.resolve("flasher-core", "src/lib.rs", REPO_ROOT),
            "crates/flasher-core/src/lib.rs")

    def test_zero_match_fails_closed(self):
        original = resolver.list_files
        resolver.list_files = lambda crate, pattern, root=REPO_ROOT: []
        self.addCleanup(setattr, resolver, "list_files", original)
        with self.assertRaises(resolver.ResolveError):
            resolver.resolve("flasher-core", "src/nope.rs", REPO_ROOT)
        with self.assertRaises(resolver.ResolveError):
            resolver.resolve("flasher-core", "src/z*.rs", REPO_ROOT)


class ResolveCliTests(unittest.TestCase):
    """Drive the real resolver CLI (real cargo-mutants --list-files)."""

    def run_resolver(self, *args):
        return subprocess.run(
            [str(SCRIPTS / "resolve-mutants-file"), *args],
            cwd=REPO_ROOT, capture_output=True, text=True,
        )

    def test_root_forms_resolve_identically(self):
        crate_relative = self.run_resolver(
            "--crate", "flasher-core", "src/lib.rs")
        workspace_relative = self.run_resolver(
            "--crate", "flasher-core", "crates/flasher-core/src/lib.rs")
        for result in (crate_relative, workspace_relative):
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(result.stderr, "")
            self.assertEqual(
                result.stdout.strip(), "crates/flasher-core/src/lib.rs")
        self.assertEqual(crate_relative.stdout, workspace_relative.stdout)

    def test_web_forms_resolve_identically(self):
        package_relative = self.run_resolver("--web", "src/markdown.rs")
        repo_relative = self.run_resolver(
            "--web", "frontends/leptos/src/markdown.rs")
        for result in (package_relative, repo_relative):
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(result.stderr, "")
            self.assertEqual(result.stdout.strip(), "src/markdown.rs")
        self.assertEqual(package_relative.stdout, repo_relative.stdout)

    def test_glob_resolves_when_matching(self):
        result = self.run_resolver("--crate", "flasher-core", "src/*.rs")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.strip(), "crates/flasher-core/src/*.rs")
        web = self.run_resolver("--web", "src/m*.rs")
        self.assertEqual(web.returncode, 0, web.stdout + web.stderr)
        self.assertEqual(web.stdout.strip(), "src/m*.rs")

    def test_nonexistent_fails_closed(self):
        for args in (("--crate", "flasher-core", "src/nope.rs"),
                     ("--web", "src/nope.rs"),
                     ("--web", "frontends/leptos/src/nope.rs")):
            result = self.run_resolver(*args)
            self.assertNotEqual(result.returncode, 0, str(args))
            self.assertEqual(result.stdout, "")
            self.assertIn("matches no source file", result.stderr)

    def test_unmatched_glob_fails_closed(self):
        result = self.run_resolver("--crate", "flasher-core", "src/z*.rs")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_cross_crate_and_traversal_fail(self):
        for args in (("--crate", "flasher-store", "crates/flasher-core/src/lib.rs"),
                     ("--crate", "flasher-core", "../outside.rs"),
                     ("--web", "../outside.rs"),
                     ("--web", "crates/flasher-core/src/lib.rs")):
            result = self.run_resolver(*args)
            self.assertNotEqual(result.returncode, 0, str(args))
            self.assertEqual(result.stdout, "")

    def test_excluded_crate_fails_closed(self):
        # crates/flasher-e2e/** is in .cargo/mutants.toml exclude_globs;
        # validation without --no-config must list zero files for it.
        result = self.run_resolver("--crate", "flasher-e2e", "src/lib.rs")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_negated_class_glob_fails_closed(self):
        result = self.run_resolver("--web", "src/[^a-z]*.rs")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_brace_and_embedded_double_star_globs_accepted(self):
        for pattern in ("src/{api,auth}.rs", "src/**.rs"):
            result = self.run_resolver("--web", pattern)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(result.stdout.strip(), pattern)

    def test_invalid_glob_fails_closed(self):
        result = self.run_resolver("--web", "src/[.rs")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_dotdot_crate_and_whitespace_pattern_fail_closed(self):
        for args in (("--crate", "..", "src/lib.rs"),
                     ("--crate", "flasher-core", "   "),
                     ("--web", "   ")):
            result = self.run_resolver(*args)
            self.assertEqual(result.returncode, 1, str(args) + result.stdout + result.stderr)
            self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
