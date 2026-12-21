#!/usr/bin/env python3
"""Unit tests for scripts/precompress-dist (stdlib unittest only).

Covers: q11 sidecars for wasm/js/css/html (incl. subdirectories),
orphan/stale `.br` removal, non-matching files left alone, missing
dist dir, missing brotli binary, and empty dist failing loudly.
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
SCRIPT = SCRIPTS / "precompress-dist"
BROTLI = shutil.which("brotli")


def run_script(dist, brotli_bin=None):
    env = dict(os.environ)
    if brotli_bin is not None:
        env["BROTLI_BIN"] = brotli_bin
    return subprocess.run(
        [str(SCRIPT), str(dist)], capture_output=True, text=True, env=env
    )


@unittest.skipUnless(BROTLI, "brotli binary not available")
class PrecompressDistTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dist = Path(self.tmp.name) / "dist"
        self.dist.mkdir()

    def write(self, name, content):
        path = self.dist / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        return path

    def decompress(self, sidecar):
        result = subprocess.run(
            [BROTLI, "-d", "-c", str(sidecar)],
            capture_output=True,
            check=True,
        )
        return result.stdout

    def test_sidecars_for_each_asset_kind_round_trip(self):
        files = {
            "app-0123456789abcdef_bg.wasm": b"\x00asm" + b"w" * 64,
            "app-0123456789abcdef.js": b"console.log(1);\n" * 16,
            "style.css": b"body { margin: 0; }\n" * 16,
            "index.html": b"<html>hi</html>\n" * 16,
            "katex/katex.min.css": b".katex{font:1em}" * 16,
        }
        for name, content in files.items():
            self.write(name, content)
        self.write("robots.txt", b"User-agent: *\n")

        result = run_script(self.dist)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("precompressed 5 file(s)", result.stdout)
        for name, content in files.items():
            sidecar = self.dist / (name + ".br")
            self.assertTrue(sidecar.exists(), name)
            self.assertEqual(self.decompress(sidecar), content, name)
        # Non-matching files get no sidecar.
        self.assertFalse((self.dist / "robots.txt.br").exists())

    def test_stale_and_orphan_sidecars_are_removed(self):
        self.write("app.wasm", b"fresh")
        self.write("app.wasm.br", b"stale junk")
        self.write("gone.js.br", b"orphan")

        result = run_script(self.dist)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((self.dist / "gone.js.br").exists())
        self.assertEqual(self.decompress(self.dist / "app.wasm.br"), b"fresh")

    def test_missing_dist_dir_fails_loudly(self):
        result = run_script(self.dist / "nope")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("dist directory not found", result.stderr)

    def test_missing_brotli_fails_loudly(self):
        self.write("app.wasm", b"data")
        # BROTLI_BIN points nowhere and PATH has no brotli either, so
        # the script must fail loudly instead of silently skipping.
        env = dict(os.environ)
        env["BROTLI_BIN"] = "/nonexistent/brotli"
        env["PATH"] = "/nonexistent"
        result = subprocess.run(
            ["/bin/bash", str(SCRIPT), str(self.dist)],
            capture_output=True,
            text=True,
            env=env,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("brotli not found", result.stderr)
        self.assertFalse((self.dist / "app.wasm.br").exists())

    def test_empty_dist_fails_loudly(self):
        result = run_script(self.dist)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no .wasm/.js/.css/.html files", result.stderr)


if __name__ == "__main__":
    unittest.main()
