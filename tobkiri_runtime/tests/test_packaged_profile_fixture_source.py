"""Test checkout selection for the signed Profile fixture, not the product gate."""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path

import pytest

from tests.conformance_support.packaged_profile import verify_fixture_source


def _git(executable: Path, root: Path, *args: str) -> None:
    subprocess.run(
        [
            str(executable), "-c", "core.hooksPath=/dev/null",
            "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false", *args,
        ],
        cwd=root,
        check=True,
        capture_output=True,
    )


@pytest.fixture
def checkouts(tmp_path: Path):
    executable = shutil.which("git")
    if not executable:
        pytest.skip("Git is required for clean-source fixture checks")
    git = Path(executable).resolve()
    original, alternate = tmp_path / "repo", tmp_path / "alternate"
    original.mkdir()
    _git(git, original, "init", "--quiet")
    runtime = original / "tobkiri_runtime"
    runtime.mkdir()
    (runtime / "test-input.txt").write_text("original", encoding="utf-8")
    _git(git, original, "add", "tobkiri_runtime/test-input.txt")
    _git(git, original, "commit", "--quiet", "-m", "Fixture source")
    _git(git, original, "worktree", "add", "--detach", str(alternate), "HEAD")
    return original, alternate, git


def test_alternate_source_keeps_working_edits_and_uses_same_head(checkouts) -> None:
    original, alternate, git = checkouts
    original_input = original / "tobkiri_runtime/test-input.txt"
    baseline = verify_fixture_source(original, git)
    original_input.write_text("work in progress", encoding="utf-8")
    with pytest.raises(ValueError, match="clean checkout"):
        verify_fixture_source(original, git)
    selected = verify_fixture_source(original, git, alternate)
    assert (selected.revision, selected.tree) == (baseline.revision, baseline.tree)
    assert selected.runtime_root == alternate.resolve() / "tobkiri_runtime"
    assert original_input.read_text(encoding="utf-8") == "work in progress"


def test_dirty_alternate_and_subdirectory_are_refused(checkouts) -> None:
    original, alternate, git = checkouts
    with pytest.raises(ValueError, match="checkout root"):
        verify_fixture_source(original, git, alternate / "tobkiri_runtime")
    (alternate / "untracked-input").touch()
    with pytest.raises(ValueError, match="clean checkout"):
        verify_fixture_source(original, git, alternate)


def test_alternate_commit_must_match_even_with_identical_tree(checkouts) -> None:
    original, alternate, git = checkouts
    expected = verify_fixture_source(original, git)
    _git(git, alternate, "commit", "--quiet", "--allow-empty", "-m", "Different HEAD")
    assert verify_fixture_source(alternate, git).tree == expected.tree
    with pytest.raises(ValueError, match="must match the test HEAD"):
        verify_fixture_source(original, git, alternate)
