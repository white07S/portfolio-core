"""The tracked-files check against real repositories, and the ignore rules that go with it."""

import contextlib
import io
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from check_tracked_files import MAX_BYTES, ROOT, main


class TrackedFilesTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.git("init", "-q")

    def git(self, *args):
        return subprocess.run(
            ["git", "-c", "core.excludesFile=/dev/null", *args],
            cwd=self.root, check=True, capture_output=True, text=True,
        ).stdout

    def write(self, path, size=1):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(b"x" * size)

    def check(self, *paths):
        self.git("add", "-f", "--", *paths)
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors):
            status = main(self.root)
        return status, errors.getvalue()

    def test_source_files_up_to_the_limit_pass(self):
        self.write("src/lib.rs")
        self.write("data/at-limit.bin", MAX_BYTES)
        self.write("src/target.rs")
        self.write("target_weights.rs")
        self.assertEqual(self.check("."), (0, ""))

    def test_tracked_build_output_is_named(self):
        paths = ["target/debug/app", "a/target-ci/x", "web/node_modules/p/i.js", "o/a.o", "l.rlib", "m.rmeta"]
        for path in paths:
            self.write(path)
        status, errors = self.check(*paths)
        self.assertEqual(status, 1)
        for path in paths:
            self.assertIn(f"build output: {path!r}", errors)

    def test_large_file_is_named(self):
        self.write("data/big file.bin", MAX_BYTES + 1)
        status, errors = self.check(".")
        self.assertEqual(status, 1)
        self.assertIn("'data/big file.bin'", errors)

    def test_ignore_rules_cover_build_output_at_any_level(self):
        shutil.copy(ROOT / ".gitignore", self.root)
        for path in ["target/a", "deep/er/target-ci/a", "web/node_modules/a", "x/a.o", "x/a.rlib", "x/a.rmeta"]:
            self.write(path)
        self.write("src/lib.rs")
        untracked = self.git("ls-files", "--others", "--exclude-standard").splitlines()
        self.assertEqual(untracked, [".gitignore", "src/lib.rs"])


if __name__ == "__main__":
    unittest.main()
