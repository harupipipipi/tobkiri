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
        return build_schema._reauthenticate_on_stage_failure(
            report, lambda: build_schema._verify_captured_inputs(**self.arguments)
        )

    def authenticate_success(self, report):
        build_schema._record_input_reauthentication(
            report,
            lambda: build_schema._verify_captured_inputs(**self.arguments),
            disposition="observed-output-read",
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
            report["post_exit_input_reauthentication"],
            {"outcome": "success", "disposition": "supervised-stage-failure"},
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
                            "disposition": "supervised-stage-failure",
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
            self.authenticate_success(report)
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
                "disposition": "supervised-stage-failure",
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
            self.authenticate_success(report)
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
        self.inputs_check.assert_not_called()
        self.assertNotIn("post_exit_input_reauthentication", report)
        self.authenticate_success(report)
        self.assertEqual(
            report["post_exit_input_reauthentication"],
            {"outcome": "success", "disposition": "observed-output-read"},
        )
        self.inputs_check.assert_called_once()
        self.poll_check.assert_not_called()


class ControllerPostExitTests(unittest.TestCase):
    def test_controller_reauthenticates_after_supervised_failure_and_keeps_failure(
        self,
    ):
        result = self.controller(stage_fails=True)
        self.assertIs(result["caught"], result["original"])
        self.assertEqual(
            result["events"],
            [
                "authenticated",
                "schema-original-native",
                "schema-component-import-run",
                "reauthenticated",
            ],
        )
        self.assertEqual(
            result["report"]["post_exit_input_reauthentication"],
            {
                "outcome": "success",
                "disposition": "supervised-stage-failure",
            },
        )
        self.assert_failure_stays_failure(result)

    def test_controller_records_mutation_but_preserves_supervised_failure(self):
        result = self.controller(stage_fails=True, mutation="stage")
        self.assertIs(result["caught"], result["original"])
        self.assertEqual(
            result["report"]["post_exit_input_reauthentication"],
            {
                "outcome": "failed",
                "disposition": "supervised-stage-failure",
                "error_type": "ValueError",
            },
        )
        self.assertIn("reauthentication failed", result["original"].__notes__[0])
        self.assert_failure_stays_failure(result)

    def test_success_reauthenticates_once_after_observation_and_trace_reads(self):
        result = self.controller(stage_fails=False)
        self.assertIsNone(result["caught"])
        self.assertEqual(
            result["events"],
            [
                "authenticated",
                "schema-original-native",
                "schema-component-import-run",
                "observed-read",
                "trace-read",
                "reauthenticated",
            ],
        )
        self.assertEqual(result["poll_calls"], 2)
        self.assertEqual(result["report"]["outcome"], "success")
        self.assertTrue(result["report"]["trace_observed"])
        self.assertEqual(
            result["report"]["post_exit_input_reauthentication"],
            {
                "outcome": "success",
                "disposition": "observed-output-read",
            },
        )
        self.assertFalse(result["report"]["production_enabled"])

    def test_source_mutated_during_either_output_read_cannot_pass_reauthentication(
        self,
    ):
        for mutation in ("observed-read", "trace-read"):
            with self.subTest(mutation=mutation):
                result = self.controller(stage_fails=False, mutation=mutation)
                self.assertIsInstance(result["caught"], ValueError)
                self.assertIn("captured schema input", str(result["caught"]))
                self.assertEqual(
                    result["events"],
                    [
                        "authenticated",
                        "schema-original-native",
                        "schema-component-import-run",
                        "observed-read",
                        "trace-read",
                        "reauthenticated",
                    ],
                )
                self.assertEqual(result["poll_calls"], 2)
                self.assertEqual(result["report"]["outcome"], "failed")
                self.assertEqual(
                    result["report"]["post_exit_input_reauthentication"],
                    {
                        "outcome": "failed",
                        "disposition": "observed-output-read",
                        "error_type": "ValueError",
                    },
                )
                self.assertFalse(result["report"]["guest_executed"])
                self.assertFalse(result["report"]["production_enabled"])

    def assert_failure_stays_failure(self, result):
        report = result["report"]
        self.assertEqual(result["events"].count("reauthenticated"), 1)
        self.assertEqual(result["poll_calls"], 2)
        self.assertEqual(report["outcome"], "failed")
        self.assertTrue(report["schema_preinit_code_cache"]["diagnostic_only"])
        self.assertFalse(
            report["schema_preinit_code_cache"]["original_acceptance_claimed"]
        )
        self.assertFalse(result["observed"]["passed"])
        self.assertFalse(report["guest_executed"])
        self.assertFalse(report["production_enabled"])

    def controller(self, *, stage_fails, mutation=None):
        """Run the real controller; only external execution/auth suppliers are stubs."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            here = root / "tools/python313-producer"
            source = here / "schema_probe"
            source.mkdir(parents=True)
            source_file = source / "probe.py"
            source_file.write_text("# synthetic original\n")
            composition = root / "sdk/python/composition.py"
            composition.parent.mkdir(parents=True)
            composition.write_text("# synthetic composition\n")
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
            original_report = build_schema.runtime_inputs.report
            original_fingerprint = build_schema.fingerprint

            def verify(*args, **kwargs):
                events.append("reauthenticated" if events else "authenticated")
                return {"synthetic-input": "original"}

            def read_report(path):
                value = original_report(path)
                if path == destination / "work/schema.json":
                    events.append("observed-read")
                    if mutation == "observed-read":
                        source_file.write_text(
                            "# changed during observed output read\n"
                        )
                return value

            def fingerprint(path, *args, **kwargs):
                value = original_fingerprint(path, *args, **kwargs)
                if path == destination / "work/stage/component.wasm":
                    events.append("trace-read")
                    if mutation == "trace-read":
                        source_file.write_text("# changed during trace output read\n")
                return value

            def stage(name, command, work, evidence):
                events.append(name)
                if name == "schema-original-native":
                    (work / "native.json").write_text("{}")
                    return {"outcome": "success"}
                if mutation == "stage":
                    consumer.write_text("synthetic consumer changed after child exit")
                if stage_fails:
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
                component = work / "stage/component.wasm"
                component.parent.mkdir()
                component.write_text("synthetic component; never executed")
                identity = original_fingerprint(component)
                (work / "schema.json").write_text(
                    json.dumps(
                        {
                            "outcome": "success",
                            "passed": True,
                            "link_input_trace": {
                                "format": "tobkiri.ci-link-input-observation/1",
                                "actual_input_observation": True,
                                "stage": "pre-snapshot Linker output and final CLI component recorded separately",
                                "libraries": [{"synthetic": True}],
                                "preinit_component": identity,
                                "final_component": identity,
                                "total_bytes": identity["bytes"],
                                "final_provider_resolution_verified": False,
                                "production_enabled": False,
                            },
                        }
                    )
                )
                return {"outcome": "success"}

            caught = None
            with (
                patch.object(build_schema, "HERE", here),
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
                patch.object(
                    build_schema.runtime_inputs, "report", side_effect=read_report
                ),
                patch.object(build_schema, "fingerprint", side_effect=fingerprint),
            ):
                try:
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
                        schema_preinit_code_cache=stage_fails,
                        native_data_consumer=consumer if stage_fails else None,
                        poll_bundle=root,
                        poll_authentication=root,
                        poll_reference_report=root,
                        poll_reference_authentication=root,
                    )
                except BaseException as error:
                    caught = error
            return {
                "caught": caught,
                "original": original,
                "events": events,
                "poll_calls": poll.call_count,
                "report": json.loads((destination / "schema-build.json").read_bytes()),
                "observed": json.loads((destination / "work/schema.json").read_bytes()),
            }


if __name__ == "__main__":
    unittest.main()
