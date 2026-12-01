"""Small DATA-only tests for the isolated native oracle import namespace."""

from __future__ import annotations

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location(
    "profile_resolution_native_oracle_test_subject",
    HERE / "profile_resolution_native_oracle.py",
)
ORACLE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = ORACLE
SPEC.loader.exec_module(ORACLE)


def blob_id(raw):
    return hashlib.sha1(
        b"blob " + str(len(raw)).encode() + b"\0" + raw, usedforsecurity=False
    ).hexdigest()


class BlobReader:
    def __init__(self, files):
        self.stdin = io.BytesIO()
        output = bytearray()
        for raw in files.values():
            oid = blob_id(raw).encode()
            output += oid + b" blob " + str(len(raw)).encode() + b"\n"
            output += raw + b"\n"
        self.stdout = io.BytesIO(output)

    def wait(self, timeout=None):
        return 0

    def kill(self):
        pass


class ImportNamespaceTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        root = Path(self.temporary.name).resolve()
        self.baseline, self.candidate, self.work = (
            root / "baseline",
            root / "candidate",
            root / "work",
        )
        self.work.mkdir()
        self.original = {
            "source_commit": ORACLE.BASELINE,
            "source_tree": "1" * 40,
            "source_clean": True,
        }
        self.current = {
            "source_commit": "2" * 40,
            "source_tree": "3" * 40,
            "source_clean": True,
        }
        self.frozen = {
            name: json.dumps({"original": ordinal}).encode()
            for ordinal, name in enumerate(ORACLE.FROZEN_CATALOGS)
        }
        self.files = {
            "tobkiri_runtime/core_runtime/fixture.py": b"CURRENT_CODE = True\n",
            "tobkiri_runtime/schemas/fixture.schema.json": b'{"type":"object"}',
            "tobkiri_runtime/tobkiri_protocol/schemas/fixture.schema.json": b"{}",
            **{name: b'{"current":true}' for name in self.frozen},
        }
        for checkout in (self.baseline, self.candidate):
            for name, raw in self.files.items():
                path = checkout / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(
                    self.frozen.get(name, raw) if checkout == self.baseline else raw
                )
                path.chmod(0o644)
        expected = {
            name: hashlib.sha256(raw).hexdigest() for name, raw in self.frozen.items()
        }
        self.enterContext(mock.patch.object(ORACLE, "FROZEN_CATALOGS", expected))
        self.enterContext(
            mock.patch.object(ORACLE, "clean_source", side_effect=self.source_identity)
        )
        self.enterContext(
            mock.patch.object(ORACLE.subprocess, "run", side_effect=self.list_files)
        )
        self.enterContext(
            mock.patch.object(
                ORACLE.subprocess,
                "Popen",
                side_effect=lambda *a, **k: BlobReader(self.files),
            )
        )

    def source_identity(self, root, expected=None):
        identity = self.original if root == self.baseline else self.current
        if expected is not None:
            self.assertEqual(expected, identity["source_commit"])
        return identity

    def list_files(self, command, **kwargs):
        self.assertIn("--no-replace-objects", command)
        self.assertIn(self.current["source_commit"], command)
        output = b"".join(
            f"100644 blob {blob_id(raw)} {len(raw)}\t{name}".encode() + b"\0"
            for name, raw in self.files.items()
        )
        return subprocess.CompletedProcess(command, 0, stdout=output)

    def stage(self):
        return ORACLE.stage_import_namespace(self.baseline, self.candidate, self.work)

    def test_current_code_and_only_frozen_pair_are_staged_without_checkout_writes(self):
        namespace = self.stage()
        for name, current in self.files.items():
            self.assertEqual((self.candidate / name).read_bytes(), current)
            self.assertEqual(
                (namespace / name).read_bytes(), self.frozen.get(name, current)
            )
        record = json.loads((self.work / "namespace-inputs.json").read_bytes())
        self.assertEqual(record["candidate_source"], self.current)
        self.assertEqual(record["original_source"], self.original)
        self.assertEqual(set(record["frozen_catalogs"]), set(self.frozen))
        self.assertEqual(
            ORACLE.verified_import_namespace(self.candidate, self.work), namespace
        )

    def test_changed_git_blob_payload_is_rejected(self):
        reader = BlobReader(self.files)
        payload = reader.stdout.getvalue().replace(
            b"CURRENT_CODE = True", b"CURRENT_CODE = Lies", 1
        )
        reader.stdout = io.BytesIO(payload)
        with mock.patch.object(ORACLE.subprocess, "Popen", return_value=reader):
            with self.assertRaisesRegex(ValueError, "blob content differs"):
                self.stage()

    def test_original_catalog_tamper_is_not_rebased_to_the_current_hash(self):
        name = next(iter(self.frozen))
        (self.baseline / name).write_bytes(b"tampered")
        with self.assertRaisesRegex(ValueError, "original oracle catalog hash changed"):
            self.stage()

    def test_other_schema_resources_must_remain_identical(self):
        self.files["tobkiri_runtime/schemas/fixture.schema.json"] = b'{"type":"null"}'
        with self.assertRaisesRegex(
            ValueError, "original schema resource bytes differ"
        ):
            self.stage()

    def test_namespace_code_or_catalog_tamper_is_rejected_before_import(self):
        namespace = self.stage()
        for name in (next(iter(self.files)), next(iter(self.frozen))):
            path = namespace / name
            original = path.read_bytes()
            path.write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError, "namespace identity differs"):
                ORACLE.verified_import_namespace(self.candidate, self.work)
            path.write_bytes(original)

    def test_candidate_source_provenance_is_not_the_staging_directory(self):
        self.stage()
        self.current = {**self.current, "source_tree": "4" * 40}
        with self.assertRaisesRegex(ValueError, "namespace identity differs"):
            ORACLE.verified_import_namespace(self.candidate, self.work)

    def test_namespace_inside_the_checkout_is_rejected(self):
        self.work = self.candidate / "scratch"
        with self.assertRaisesRegex(ValueError, "fresh physical import namespace"):
            self.stage()

    def test_copy_has_explicit_file_byte_and_inventory_bounds(self):
        for limit in (
            "NAMESPACE_FILE_LIMIT",
            "NAMESPACE_BYTES_LIMIT",
            "NAMESPACE_ENTRY_LIMIT",
        ):
            with self.subTest(limit=limit), mock.patch.object(ORACLE, limit, 0):
                with self.assertRaises(ValueError):
                    self.stage()


class RetainedContractTests(unittest.TestCase):
    def test_original_pins_guards_and_separate_current_validation_remain(self):
        self.assertEqual(ORACLE.BASELINE, "e15caf5c9a3255a87b4b48dcc24617d305a3681b")
        self.assertEqual(ORACLE.DISK_FLOOR, 8 * 1024 * 1024 * 1024)
        self.assertEqual(ORACLE.LIMIT, 4 * 1024 * 1024)
        self.assertEqual(
            set(ORACLE.FROZEN_CATALOGS.values()),
            {
                "991055d2ab398e321517441cf93ed8473c80c2351106b62f4d17b5022fbbdd39",
                "b995e9a146132dd22775b4ef336d93dab118cda341cf65d678a8e0505e99f9e9",
            },
        )
        source = Path(ORACLE.__file__).read_text()
        for original in (
            'sys.platform != "linux"',
            'os.environ.get("GITHUB_ACTIONS") != "true"',
            'pair("forward")',
            'pair("reverse", reverse=True)',
            '"catalog-authentication"',
            '"cas-content"',
            '"same_shared_fixture_bytes": True',
            'identity(legacy)["sha256"]',
        ):
            self.assertIn(original, source)
        workflow = (
            HERE.parents[1]
            / ".github/workflows/issue-1520-profile-resolution-oracle.yml"
        ).read_text()
        current = workflow.split(
            "name: Verify the current catalog and saved progress independently", 1
        )[1]
        current = current.split("      - name:", 1)[0]
        for required in (
            "working-directory: candidate/tobkiri_runtime",
            "scripts/migrate_pack_artifacts_v4.py --check",
            "scripts/generate_executable_source_registry_v1.py --check",
            "scripts/generate_defaultspack_v4_bundle.py --check",
            "tests/test_saved_tool_progress_schemas.py",
            "tests/test_saved_tool_progress_captured.py",
        ):
            self.assertIn(required, current)
        self.assertNotIn("candidate-import", current)


if __name__ == "__main__":
    unittest.main()
