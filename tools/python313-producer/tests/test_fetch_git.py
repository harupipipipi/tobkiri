from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time
from typing import Any, Iterator
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fetch_git as git


class GitInputTests(unittest.TestCase):
    @contextmanager
    def local_child(
        self, code: str, *, maximum: int = 4, timeout: float = 3
    ) -> Iterator[list[subprocess.Popen[bytes]]]:
        """Run a small local Python child in place of Git; never fetch inputs."""
        children: list[subprocess.Popen[bytes]] = []
        popen = subprocess.Popen

        def spawn(command: list[str], **keywords: Any) -> subprocess.Popen[bytes]:
            child = popen(command, **keywords)
            child.wait = Mock(wraps=child.wait)
            children.append(child)
            return child

        with patch.object(git, "GIT", (sys.executable, "-B", "-c", code)), \
                patch.object(git, "MAX_OUTPUT", maximum), \
                patch.object(git, "READ_TIMEOUT", timeout), \
                patch.object(git.subprocess, "Popen", side_effect=spawn):
            yield children

    def test_local_read_keeps_exact_bytes_and_uses_remaining_deadline(self) -> None:
        with self.local_child("import os; os.write(1, b'1234')") as children:
            self.assertEqual(git.read_git(Path("/unused"), "cat-file"), b"1234")
        child = children[0]
        self.assertEqual(child.returncode, 0)
        self.assertTrue(child.stdout.closed)
        self.assertGreater(child.wait.call_args_list[0].kwargs["timeout"], 0)
        self.assertLess(child.wait.call_args_list[0].kwargs["timeout"], 3)

    def test_stalled_children_time_out_and_are_reaped(self) -> None:
        for code in ("import time; time.sleep(3)",
                     "import os, time; os.close(1); time.sleep(3)"):
            with self.subTest(code=code), \
                    self.local_child(code, timeout=0.1) as children:
                started = time.monotonic()
                with self.assertRaises(subprocess.TimeoutExpired):
                    git.read_git(Path("/unused"), "cat-file")
                self.assertLess(time.monotonic() - started, 1)
                self.assertIsNotNone(children[0].returncode)
                self.assertTrue(children[0].stdout.closed)

    def test_output_overflow_and_failed_read_preserve_errors_and_reap(self) -> None:
        cases = (("import os, time; os.write(1, b'12345'); time.sleep(3)", "bound"),
                 ("import sys; sys.exit(2)", "read failed"))
        for code, error in cases:
            with self.subTest(error=error), self.local_child(code) as children:
                with self.assertRaisesRegex(ValueError, error):
                    git.read_git(Path("/unused"), "cat-file")
                self.assertIsNotNone(children[0].returncode)
                self.assertNotEqual(children[0].returncode, 0)
                self.assertTrue(children[0].stdout.closed)

    def test_exact_commit_bytes_and_unique_tree_header_required(self):
        tree = "a" * 40
        data = f"tree {tree}\nauthor Test\ncommitter Test\n\nmessage\n".encode()
        identity = hashlib.sha1(b"commit " + str(len(data)).encode() + b"\0" + data).hexdigest()
        git.validate_commit(data, identity, tree)
        for changed, changed_id, changed_tree in ((data + b"x", identity, tree),
                                                  (data, "b" * 40, tree),
                                                  (data, identity, "b" * 40)):
            with self.assertRaises(ValueError):
                git.validate_commit(changed, changed_id, changed_tree)
        duplicated = f"tree {tree}\ntree {tree}\n\nmessage\n".encode()
        duplicate_id = hashlib.sha1(b"commit " + str(len(duplicated)).encode() + b"\0" + duplicated).hexdigest()
        with self.assertRaisesRegex(ValueError, "root tree"):
            git.validate_commit(duplicated, duplicate_id, tree)

    def test_only_two_explicit_fetches_and_no_inherited_authority_or_checkout(self):
        work = Path("/tmp/space ' $(must-not-run)")
        lines = [shlex.split(line) for line in git.script(work).splitlines()]
        exports = [word for line in lines if line[0] == "export" for word in line[1:]]
        self.assertIn("HOME=" + str(work / "home"), exports)
        self.assertIn("GIT_CONFIG_GLOBAL=/dev/null", exports)
        self.assertIn("GIT_CONFIG_NOSYSTEM=1", exports)
        self.assertIn("GIT_TERMINAL_PROMPT=0", exports)
        self.assertIn("GIT_ALLOW_PROTOCOL=https", exports)
        fetches = [line for line in lines if "fetch" in line]
        self.assertEqual(len(fetches), 2)
        for command, entry in zip(fetches, git.INPUTS):
            self.assertNotIn("--depth=1", command)
            self.assertIn("--no-recurse-submodules", command)
            self.assertEqual(command[-2:], [entry["url"], "+" + entry["commit"] + ":refs/tobkiri/input"])
            self.assertIn("core.hooksPath=/dev/null", command)
            self.assertIn("credential.helper=", command)
            self.assertIn("fetch.fsckObjects=true", command)
        self.assertFalse(any("checkout" in line or "cargo" in line for line in lines))

    def test_root_pin_matches_historical_dependency_receipt(self):
        recorded = json.loads((Path(git.__file__).parent /
            "trials/2026-10-19/producer-receipt.json").read_text())["sources"]
        self.assertEqual(git.INPUTS[0]["commit"], recorded["approved_wit_dylib_git_commit"])
        self.assertEqual(git.INPUTS[0]["tree"], recorded["approved_git_tree"])
        self.assertEqual(git.INPUTS[1]["url"], "https://github.com/WebAssembly/testsuite")

    def test_local_run_never_fetches_or_creates_output(self):
        with tempfile.TemporaryDirectory() as directory, \
                patch.object(git.sys, "platform", "darwin"), \
                patch.object(git, "run_stage", side_effect=AssertionError("fetch started")):
            destination = Path(directory) / "new"
            with self.assertRaisesRegex(ValueError, "Linux CI"):
                git.acquire(destination)
            self.assertFalse(destination.exists())


if __name__ == "__main__":
    unittest.main()
