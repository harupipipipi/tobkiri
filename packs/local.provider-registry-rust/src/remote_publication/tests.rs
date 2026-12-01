use super::*;
use crate::failure::SourceError;
use ordered_python_compat::{dumps, loads};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const FIXTURE: &str = include_str!("../../evidence/remote-publication-python.json");
const FIXTURE_SHA256: &str = "bc2592705ebb0ec8fefe821cfa9536b79133c5f2cd37f84a7949b6c989e2f4c3";
fn fixture() -> Value {
    assert_eq!(
        format!("{:x}", Sha256::digest(FIXTURE.as_bytes())),
        FIXTURE_SHA256
    );
    serde_json::from_str(FIXTURE).unwrap()
}

#[test]
fn remote_publication_matches_original_save_bytes_errors_args_and_clock() {
    let fixture = fixture();
    assert_eq!(fixture["python_version"], "3.13.9");
    let mut checked = 0;
    for case in fixture["cases"].as_array().unwrap() {
        if !case["native_eligible"].as_bool().unwrap() {
            continue;
        }
        let mut clocks = 0;
        let actual = stage_remote_publication(
            case["profile"].as_str().unwrap(),
            case["prepared_record"].as_str().unwrap(),
            case["credential_handle"].as_str().unwrap(),
            case["expected_revision"].as_str().unwrap(),
            case["document"].as_str(),
            || {
                clocks += 1;
                Ok("2026-12-01T12:34:56Z".into())
            },
        );
        let expected = &case["outcome"];
        if expected["status"] == "ok" {
            let actual = actual.unwrap_or_else(|e| panic!("{}: {e:?}", case["id"]));
            assert_eq!(
                actual.owner_result,
                expected["owner_result"].as_str().unwrap(),
                "{}",
                case["id"]
            );
            assert_eq!(
                actual.document,
                expected["document"].as_str().unwrap(),
                "{}",
                case["id"]
            );
            let wire = encode_remote_publication_reply(&actual).unwrap();
            let wire: Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(wire["owner_result"], expected["owner_result"]);
            assert_eq!(wire["document"], expected["document"]);
        } else {
            let RemotePublicationError::Source(error) = actual.unwrap_err() else {
                panic!("{}: source failure was not retained", case["id"]);
            };
            assert_eq!(
                error.exception_class,
                expected["class"].as_str().unwrap(),
                "{}",
                case["id"]
            );
            assert_eq!(
                error.message,
                expected["message"].as_str().unwrap(),
                "{}",
                case["id"]
            );
            let args: Value =
                serde_json::from_str(&dumps(&PyValue::Array(error.args)).unwrap()).unwrap();
            assert_eq!(args, expected["args"], "{}", case["id"]);
        }
        assert_eq!(
            clocks,
            case["clock"].as_array().unwrap().len(),
            "{}",
            case["id"]
        );
        checked += 1;
    }
    assert_eq!(checked, 20);
}

#[test]
fn remote_publication_freezes_source_provenance_and_leaves_host_read_failures_outside_guest() {
    let fixture = fixture();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for source in fixture["sources"].as_array().unwrap() {
        let relative = source["path"].as_str().unwrap();
        let current = fs::read(root.join(relative)).unwrap();
        if format!("{:x}", Sha256::digest(&current)) == source["sha256"].as_str().unwrap() {
            continue;
        }
        let blob = format!("{}:{relative}", fixture["capture_commit"].as_str().unwrap());
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(["--no-replace-objects", "cat-file", "blob", &blob])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "missing captured source {relative}"
        );
        assert_eq!(
            format!("{:x}", Sha256::digest(&output.stdout)),
            source["sha256"].as_str().unwrap(),
            "{relative}"
        );
    }
    let host_failure = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["host_read_failure"] == true)
        .unwrap();
    assert_eq!(host_failure["outcome"]["class"], "PermissionError");
    assert_eq!(host_failure["writes"], 0);
    assert_eq!(host_failure["clock"], serde_json::json!([]));
    // No absent-document stand-in is replayed for a failed physical read.
    assert_eq!(host_failure["native_eligible"], false);
}

#[test]
fn remote_publication_defers_unsupported_domains_without_observing_a_clock() {
    for case in fixture()["cases"].as_array().unwrap() {
        if case["native_eligible"] == true || case["host_read_failure"] == true {
            continue;
        }
        assert_eq!(
            stage_remote_publication(
                "defaults",
                case["prepared_record"].as_str().unwrap(),
                case["credential_handle"].as_str().unwrap(),
                case["expected_revision"].as_str().unwrap(),
                case["document"].as_str(),
                || panic!("unsupported domain observed a clock")
            ),
            Err(RemotePublicationError::RequiresOwner),
            "{}",
            case["id"]
        );
    }
}

#[test]
fn remote_publication_rejects_secret_fields_and_unchecked_handle_before_clock() {
    let fixture = fixture();
    let base = &fixture["cases"][0];
    let mut prepared = loads(base["prepared_record"].as_str().unwrap()).unwrap();
    for (key, value) in [
        ("key_value", text("synthetic-forbidden")),
        ("api_key", text("synthetic-forbidden")),
        ("approval", PyValue::Bool(true)),
    ] {
        let mut record = prepared.clone();
        put(&mut record, key, value);
        assert_eq!(
            stage_remote_publication(
                "defaults",
                &dumps(&record).unwrap(),
                "credential:ack-opaque",
                "0",
                None,
                || panic!("secret fields observed a clock")
            ),
            Err(RemotePublicationError::RequiresOwner)
        );
    }
    put(
        &mut prepared,
        "metadata",
        PyValue::object([("api_key".into(), text("synthetic-forbidden"))]),
    );
    assert_eq!(
        stage_remote_publication(
            "defaults",
            &dumps(&prepared).unwrap(),
            "credential:ack-opaque",
            "0",
            None,
            || panic!("secret metadata observed a clock")
        ),
        Err(RemotePublicationError::RequiresOwner)
    );
    assert_eq!(
        stage_remote_publication(
            "defaults",
            base["prepared_record"].as_str().unwrap(),
            "opaque:unchecked",
            "0",
            None,
            || panic!("unchecked handle observed a clock")
        ),
        Err(RemotePublicationError::RequiresOwner)
    );
}

#[test]
fn remote_publication_bounds_the_entire_escaped_reply_and_keeps_clock_failure_closed() {
    let fixture = fixture();
    let base = &fixture["cases"][0];
    let record = base["prepared_record"].as_str().unwrap();
    assert_eq!(
        stage_remote_publication("defaults", record, "credential:ack", "0", None, || Err(
            SourceError::new("ClockUnavailable", "private clock detail")
        )),
        Err(RemotePublicationError::Clock)
    );
    assert_eq!(
        stage_remote_publication(
            "defaults",
            &" ".repeat(MAX_REMOTE_PUBLICATION_BYTES + 1),
            "credential:ack",
            "0",
            None,
            || panic!("input size observed a clock")
        ),
        Err(RemotePublicationError::Limit)
    );
    assert_eq!(
        encode_remote_publication_reply(&RemotePublicationProposal {
            document: "\n".repeat(MAX_REMOTE_PUBLICATION_BYTES / 2),
            owner_result: "{}".into()
        }),
        Err(RemotePublicationError::Limit)
    );
}
