"""Exercise post-exit custody with synthetic files; no compiler or guest runs."""

from contextlib import ExitStack
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import build_schema  # noqa: E402


class PostExitInputTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.paths = {}
        for name in ("inputs", "producer", "rpds", "validation", "stdlib"):
            directory = self.root / name
            directory.mkdir()
            (directory / "data").write_text(name)
            self.paths[name] = directory
        producer = self.paths["producer"]
        (producer / "cli-build.json").write_text(
            '{"format":"synthetic-build","outcome":"success"}'
        )
        (producer / "cli-source.json").write_text('{"format":"synthetic-source"}')
        self.source = self.root / "source"
        self.source.mkdir()
        (self.source / "probe.py").write_text("# synthetic original\n")
        for name in ("control", "composition", "consumer"):
            path = self.root / name
            path.write_text(name)
            self.paths[name] = path
        for name in (
            "poll_bundle",
            "poll_authentication",
            "poll_reference_report",
            "poll_reference_authentication",
        ):
            path = self.root / name
            path.write_text(name)
            self.paths[name] = path
        self.events = []
        self.expected_inputs = self.input_identities()
        self.expected_predecessor = self.poll_identities()
        self.arguments = {
            **{
                name: self.paths[name]
                for name in (
                    "inputs",
                    "producer",
                    "rpds",
                    "validation",
                    "stdlib",
                    "poll_bundle",
                    "poll_authentication",
                    "poll_reference_report",
                    "poll_reference_authentication",
                )
            },
            "allow_ui_wall_clock": True,
            "allow_ui_monotonic_clock": True,
            "allow_inactive_ui_libc": True,
            "allow_ci_link_trace": True,
            "poll_predecessor": self.expected_predecessor,
            "identities": {**self.expected_inputs, "poll": self.expected_predecessor},
            "source": self.source,
            "scripts": build_schema.fetch_sdk.inventory(self.source),
            "control": self.paths["control"],
            "control_identity": build_schema.fingerprint(self.paths["control"]),
            "composition": self.paths["composition"],
            "composition_identity": build_schema.fingerprint(self.paths["composition"]),
            "native_data_consumer": self.paths["consumer"],
            "native_identity": build_schema.fingerprint(self.paths["consumer"]),
        }
        stack = self.enterContext(ExitStack())
        self.inputs_check = stack.enter_context(
            patch.object(build_schema, "verify_inputs", side_effect=self.verify_inputs)
        )
        self.poll_check = stack.enter_context(
            patch.object(
                build_schema,
                "verify_inactive_poll_predecessors",
                side_effect=self.verify_poll,
            )
        )

    def input_identities(self):
        return {
            name: build_schema.fingerprint(self.paths[name] / "data")
            for name in ("inputs", "producer", "rpds", "validation", "stdlib")
        }

    def poll_identities(self):
        return {
            name: build_schema.fingerprint(self.paths[name])
            for name in (
                "poll_bundle",
                "poll_authentication",
                "poll_reference_report",
                "poll_reference_authentication",
            )
        }

    def verify_inputs(self, *args, **kwargs):
        self.events.append("inputs-rechecked")
        return self.input_identities()

    def verify_poll(self, *args, **kwargs):
        self.events.append("poll-rechecked")
        predecessor = self.poll_identities()
        return predecessor, {"poll": predecessor}

    def guard(self, report):
        return build_schema._reauthenticate_after_exit(
            report, lambda: build_schema._verify_captured_inputs(**self.arguments)
        )

    def test_diagnostic_failure_is_same_exception_after_real_reauthentication(self):
        report = {"outcome": "failed", "production_enabled": False}
        original = ValueError("diagnostic-only comparison never accepts a candidate")
        with self.assertRaises(ValueError) as caught:
            with self.guard(report):
                self.events.append("child-exited")
                raise original
        self.assertIs(caught.exception, original)
        self.assertEqual(
            self.events, ["child-exited", "inputs-rechecked", "poll-rechecked"]
        )
        self.assertEqual(
            report["post_exit_input_reauthentication"], {"outcome": "success"}
        )
        self.assertEqual(report["outcome"], "failed")
        self.assertFalse(report["production_enabled"])
        self.inputs_check.assert_called_once_with(
            *(
                self.paths[name]
                for name in ("inputs", "producer", "rpds", "validation", "stdlib")
            ),
            allow_ui_wall_clock=True,
            allow_ui_monotonic_clock=True,
            allow_inactive_ui_libc=True,
            allow_ci_link_trace=True,
        )
        self.poll_check.assert_called_once()

    def test_each_mutation_is_detected_after_failed_child_without_replacing_it(self):
        names = (
            "inputs",
            "producer",
            "rpds",
            "validation",
            "stdlib",
            "source",
            "control",
            "composition",
            "consumer",
            "poll_bundle",
            "poll_authentication",
            "poll_reference_report",
            "poll_reference_authentication",
        )
        for name in names:
            with self.subTest(name=name):
                path = self.paths.get(name, self.source)
                if name in ("inputs", "producer", "rpds", "validation", "stdlib"):
                    path /= "data"
                elif name == "source":
                    path /= "probe.py"
                before = path.read_bytes()
                original = RuntimeError("isolated schema component failed")
                report = {}
                try:
                    with self.assertRaises(RuntimeError) as caught:
                        with self.guard(report):
                            path.write_bytes(before + b"changed")
                            raise original
                    self.assertIs(caught.exception, original)
                    self.assertEqual(
                        report["post_exit_input_reauthentication"],
                        {
                            "outcome": "failed",
                            "error_type": "ValueError",
                        },
                    )
                    self.assertIn("reauthentication failed", original.__notes__[0])
                finally:
                    path.write_bytes(before)

    def test_mutation_after_zero_exit_cannot_be_success(self):
        report = {}
        with self.assertRaisesRegex(ValueError, "captured schema input"):
            with self.guard(report):
                self.paths["consumer"].write_text("changed")
        self.assertEqual(
            report["post_exit_input_reauthentication"]["outcome"], "failed"
        )

    def test_reauthentication_exception_preserves_cleanup_failure(self):
        original = RuntimeError("physical cleanup not confirmed")
        self.inputs_check.side_effect = OSError("synthetic read failure")
        report = {}
        with self.assertRaises(RuntimeError) as caught:
            with self.guard(report):
                raise original
        self.assertIs(caught.exception, original)
        self.assertEqual(
            report["post_exit_input_reauthentication"],
            {
                "outcome": "failed",
                "error_type": "OSError",
            },
        )

    def test_reauthentication_exception_after_zero_exit_propagates(self):
        original = OSError("synthetic read failure")
        self.inputs_check.side_effect = original
        report = {}
        with self.assertRaises(OSError) as caught:
            with self.guard(report):
                pass
        self.assertIs(caught.exception, original)
        self.assertEqual(
            report["post_exit_input_reauthentication"]["outcome"], "failed"
        )

    def test_unchanged_success_and_legacy_without_native_or_poll(self):
        self.arguments.update(
            allow_inactive_ui_libc=False,
            identities=self.expected_inputs,
            native_data_consumer=None,
            native_identity=None,
        )
        report = {}
        with self.guard(report):
            pass
        self.assertEqual(
            report["post_exit_input_reauthentication"], {"outcome": "success"}
        )
        self.poll_check.assert_not_called()


class ControllerPostExitTests(unittest.TestCase):
    def test_controller_reauthenticates_after_supervised_failure_and_keeps_failure(
        self,
    ):
        self.controller_failure(mutate=False)

    def test_controller_records_mutation_but_preserves_supervised_failure(self):
        self.controller_failure(mutate=True)

    def controller_failure(self, *, mutate):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            inputs, stdlib = root / "inputs", root / "stdlib"
            inputs.mkdir()
            stdlib.mkdir()
            (inputs / "schema-inputs.json").write_text(
                '{"outcome":"success","inputs":[]}'
            )
            (stdlib / "stdlib-inputs.json").write_text('{"outcome":"success"}')
            binary = root / "work/target/release/componentize-py"
            binary.parent.mkdir(parents=True)
            binary.write_text("synthetic producer; never executed")
            (root / "cli-build.json").write_text('{"outcome":"success"}')
            (root / "cli-source.json").write_text('{"format":"synthetic-source"}')
            predecessor = {"candidate_cli": build_schema.fingerprint(binary)}
            consumer = root / "consumer"
            consumer.write_text("synthetic consumer; never executed")
            destination = root / "diagnostic"
            original = RuntimeError("isolated schema-component-import-run build failed")
            events = []

            def verify(*args, **kwargs):
                events.append("reauthenticated" if len(events) else "authenticated")
                return {"synthetic-input": "original"}

            def stage(name, command, work, evidence):
                events.append(name)
                if name == "schema-original-native":
                    (work / "native.json").write_text("{}")
                    return {"outcome": "success"}
                if mutate:
                    consumer.write_text("synthetic consumer changed after child exit")
                (work / "schema.json").write_text(
                    json.dumps(
                        {
                            "outcome": "diagnostic_only",
                            "passed": False,
                            "diagnostic_only": True,
                            "production_enabled": False,
                            "original_acceptance_claimed": False,
                        }
                    )
                )
                raise original

            with (
                patch.object(build_schema.sys, "platform", "linux"),
                patch.object(build_schema.sys, "version_info", (3, 13, 16)),
                patch.dict("os.environ", {"GITHUB_ACTIONS": "true"}),
                patch.object(
                    build_schema.shutil,
                    "disk_usage",
                    return_value=type(
                        "Usage", (), {"free": build_schema.fetch_schema.DISK_FLOOR}
                    )(),
                ),
                patch.object(build_schema, "verify_inputs", side_effect=verify),
                patch.object(
                    build_schema,
                    "verify_inactive_poll_predecessors",
                    return_value=(predecessor, {"poll": "synthetic"}),
                ) as poll,
                patch.object(
                    build_schema, "sandbox_command", return_value=["not-executed"]
                ),
                patch.object(build_schema, "run_stage", side_effect=stage),
                self.assertRaises(RuntimeError) as caught,
            ):
                build_schema.run(
                    inputs,
                    root,
                    root,
                    root,
                    stdlib,
                    destination,
                    allow_ui_wall_clock=True,
                    allow_ui_monotonic_clock=True,
                    allow_inactive_ui_libc=True,
                    allow_ci_link_trace=True,
                    schema_preinit_code_cache=True,
                    native_data_consumer=consumer,
                    poll_bundle=root,
                    poll_authentication=root,
                    poll_reference_report=root,
                    poll_reference_authentication=root,
                )
            self.assertIs(caught.exception, original)
            self.assertEqual(poll.call_count, 2)
            self.assertEqual(
                events,
                [
                    "authenticated",
                    "schema-original-native",
                    "schema-component-import-run",
                    "reauthenticated",
                ],
            )
            report = json.loads((destination / "schema-build.json").read_bytes())
            self.assertEqual(report["outcome"], "failed")
            self.assertEqual(
                report["post_exit_input_reauthentication"],
                {"outcome": "failed", "error_type": "ValueError"}
                if mutate
                else {"outcome": "success"},
            )
            if mutate:
                self.assertIn("reauthentication failed", original.__notes__[0])
            self.assertTrue(report["schema_preinit_code_cache"]["diagnostic_only"])
            self.assertFalse(
                report["schema_preinit_code_cache"]["original_acceptance_claimed"]
            )
            observed = json.loads((destination / "work/schema.json").read_bytes())
            self.assertFalse(observed["passed"])
            self.assertFalse(report["guest_executed"])
            self.assertFalse(report["production_enabled"])


if __name__ == "__main__":
    unittest.main()
