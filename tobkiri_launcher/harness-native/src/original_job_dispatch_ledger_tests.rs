use super::*;
use serde_json::{Value as Json, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use tobkiri_canon::AllocationError;

const KEY: &str = "calendar-lease:7";

struct Budget {
    used: AtomicU64,
    limit: u64,
}

impl Budget {
    fn new(limit: u64) -> Self {
        Self {
            used: AtomicU64::new(0),
            limit,
        }
    }
}

impl AllocationBudget for Budget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(request.bytes)
                    .filter(|total| *total <= self.limit)
            })
            .map(drop)
            .map_err(|_| AllocationError::Limit)
    }

    fn release(&self, bytes: u64) {
        assert!(self.used.fetch_sub(bytes, Ordering::AcqRel) >= bytes);
    }
}

struct State {
    _directory: tempfile::TempDir,
    root: DataRoot,
    profile: ProfileId,
    file: PathBuf,
    budget: Arc<dyn AllocationBudget>,
}

impl State {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = DataRoot::open_existing(temp.path().canonicalize().unwrap()).unwrap();
        let profile = ProfileId::parse("prof_calendar_broker").unwrap();
        let file = root
            .path()
            .join("packs")
            .join(directory().as_str())
            .join("profiles")
            .join(profile.as_str())
            .join("dispatch-ledger.json");
        Self {
            _directory: temp,
            root,
            profile,
            file,
            budget: Arc::new(Budget::new(64 * 1024 * 1024)),
        }
    }

    fn seed(&self) -> Json {
        let payload = json!({"request":"calendar note 🕰️", "threshold":-2.5});
        let envelope = json!({
            "action_id":"chat.saved",
            "idempotency_key": KEY,
            "lease_id":"7",
            "payload": payload,
            "profile_id": self.profile.as_str(),
            "schedule_id":"calendar-lease",
            "version": ENVELOPE_VERSION,
        });
        let provider = json!({"operation_id":"turn.status", "principal_id":"original"});
        let row = json!({
            "action_id":"chat.saved",
            "idempotency_key":KEY,
            "dispatch_envelope":envelope,
            "dispatch_envelope_digest":digest(&envelope).as_str(),
            "payload_hash":digest(&json!({"action_id":"chat.saved","payload":payload})).hex(),
            "operation_id":"turn.status",
            "provider_binding":provider,
            "provider_binding_digest":digest(&provider).as_str(),
            "result":null,
            "status":"waiting_approval",
            "updated_at_ms":0,
        });
        let doc = json!({
            "version":VERSION,
            "entries":{
                KEY:row,
                "another-job":{"state":"finished","score":1.0e-7, "more":340282366920938463463374607431768211455u128},
            },
            "legacy_extra": true,
        });
        self.write(&doc);
        doc
    }

    fn write(&self, value: &Json) {
        fs::create_dir_all(self.file.parent().unwrap()).unwrap();
        fs::write(&self.file, serde_json::to_vec(value).unwrap()).unwrap();
    }

    fn written(&self) -> Json {
        serde_json::from_slice(&fs::read(&self.file).unwrap()).unwrap()
    }

    fn read(&self, key: &str) -> Result<CoreBuffer> {
        Ok(match self.read_status(key)? {
            OriginalJobDispatchStatusRead::Observed(row) => row,
            OriginalJobDispatchStatusRead::Final(_) => panic!("expected a retained observation"),
        })
    }

    fn read_status(&self, key: &str) -> Result<OriginalJobDispatchStatusRead> {
        read_original_job_dispatch_entry(
            &self.root,
            &self.profile,
            key,
            &self.budget,
            Instant::now() + Duration::from_secs(2),
            |_| Ok(()),
        )
    }

    fn settle(
        &self,
        row: &CoreBuffer,
        guard: impl FnMut(OriginalSavedTurnCheck) -> Result<()>,
    ) -> Result<CoreBuffer> {
        settle_original_job_dispatch_status(
            &self.root,
            &self.profile,
            KEY,
            row.as_bytes(),
            "completed",
            br#"{"status":"completed","text":"done"}"#,
            &self.budget,
            Instant::now() + Duration::from_secs(2),
            guard,
        )
    }
}

fn digest(value: &Json) -> Digest {
    Digest::hash(&serde_json::to_vec(value).unwrap())
}

fn refresh_envelope_digests(row: &mut Json) {
    row["dispatch_envelope_digest"] = json!(digest(&row["dispatch_envelope"]).as_str());
    row["payload_hash"] = json!(
        digest(&json!({
            "action_id":row["dispatch_envelope"]["action_id"],
            "payload":row["dispatch_envelope"]["payload"],
        }))
        .hex()
    );
}

#[test]
fn an_absent_ledger_or_row_returns_null_without_creating_storage() {
    let state = State::new();
    assert_eq!(state.read(KEY).unwrap().as_bytes(), b"null");
    assert!(!state.file.parent().unwrap().exists());
    state.seed();
    assert_eq!(state.read("missing").unwrap().as_bytes(), b"null");
    assert!(!state.file.parent().unwrap().join("locks").exists());
}

#[test]
fn verified_terminal_rows_are_final_without_inspecting_provider_metadata_or_writing() {
    let state = State::new();
    for status in ["ok", "completed", "failed", "cancelled"] {
        for provider in [None, Some(json!({"operation_id":false, "unexpected":[1]}))] {
            let mut document = state.seed();
            let row = &mut document["entries"][KEY];
            row["status"] = json!(status);
            row["result"] = json!({"text":"応答", "large":"x".repeat(70 * 1024)});
            row["opaque"] = json!([true, 0.5, "retained"]);
            row["operation_id"] = json!(["invalid"]);
            row["provider_binding_digest"] = json!("invalid");
            if let Some(provider) = provider {
                row["provider_binding"] = provider;
            } else {
                row.as_object_mut().unwrap().remove("provider_binding");
            }
            state.write(&document);
            let before = fs::read(&state.file).unwrap();
            let mut checks = 0;
            let response = read_original_job_dispatch_entry(
                &state.root,
                &state.profile,
                KEY,
                &state.budget,
                Instant::now() + Duration::from_secs(2),
                |phase| {
                    assert!(matches!(phase, Live));
                    checks += 1;
                    Ok(())
                },
            )
            .unwrap();
            let OriginalJobDispatchStatusRead::Final(response) = response else {
                panic!("valid terminal row was not final: {status}");
            };
            assert_eq!(checks, 2);
            assert_eq!(
                serde_json::from_slice::<Json>(response.as_bytes()).unwrap(),
                document["entries"][KEY],
            );
            assert_eq!(fs::read(&state.file).unwrap(), before);
            assert!(!state.file.parent().unwrap().join("locks").exists());
        }
    }
}

#[test]
fn nonterminal_or_unhashable_statuses_remain_observations_for_the_pinned_broker() {
    let state = State::new();
    for status in [
        json!("accepted"),
        json!("running"),
        json!("waiting"),
        json!("waiting_approval"),
        json!("reconciliation_required"),
        json!("cancellation_pending"),
        json!("unknown"),
        json!("unavailable"),
        json!("future-status"),
        Json::Null,
        json!(true),
        json!(4),
        json!([]),
        json!({}),
    ] {
        let mut document = state.seed();
        document["entries"][KEY]["status"] = status;
        state.write(&document);
        let row = state.read(KEY).unwrap();
        assert_eq!(
            serde_json::from_slice::<Json>(row.as_bytes()).unwrap(),
            document["entries"][KEY],
        );
    }
    let mut document = state.seed();
    document["entries"][KEY]
        .as_object_mut()
        .unwrap()
        .remove("status");
    state.write(&document);
    state.read(KEY).unwrap();
    document["entries"][KEY] = Json::Null;
    state.write(&document);
    assert_eq!(state.read(KEY).unwrap().as_bytes(), b"null");
}

#[test]
fn incomplete_or_tampered_terminal_bindings_remain_observations() {
    let state = State::new();
    type Change = fn(&mut Json);
    let changes: &[(&str, Change)] = &[
        ("missing envelope", |row| {
            row.as_object_mut().unwrap().remove("dispatch_envelope");
        }),
        ("null envelope", |row| row["dispatch_envelope"] = Json::Null),
        ("array envelope", |row| row["dispatch_envelope"] = json!([])),
        ("missing envelope digest", |row| {
            row.as_object_mut()
                .unwrap()
                .remove("dispatch_envelope_digest");
        }),
        ("null envelope digest", |row| {
            row["dispatch_envelope_digest"] = Json::Null
        }),
        ("changed envelope digest", |row| {
            row["dispatch_envelope_digest"] = json!("sha256:wrong")
        }),
        ("changed payload hash", |row| {
            row["payload_hash"] = json!("wrong")
        }),
        ("changed row action", |row| {
            row["action_id"] = json!("other")
        }),
        ("changed row key", |row| {
            row["idempotency_key"] = json!("other")
        }),
        ("extra envelope field", |row| {
            row["dispatch_envelope"]["extra"] = json!(true);
            refresh_envelope_digests(row);
        }),
        ("missing envelope field", |row| {
            row["dispatch_envelope"]
                .as_object_mut()
                .unwrap()
                .remove("version");
            refresh_envelope_digests(row);
        }),
        ("changed version", |row| {
            row["dispatch_envelope"]["version"] = json!("other");
            refresh_envelope_digests(row);
        }),
        ("changed profile", |row| {
            row["dispatch_envelope"]["profile_id"] = json!("other");
            refresh_envelope_digests(row);
        }),
        ("changed envelope action", |row| {
            row["dispatch_envelope"]["action_id"] = json!("other");
            refresh_envelope_digests(row);
        }),
        ("changed envelope key", |row| {
            row["dispatch_envelope"]["idempotency_key"] = json!("other");
            refresh_envelope_digests(row);
        }),
        ("nonobject payload", |row| {
            row["dispatch_envelope"]["payload"] = json!([]);
            refresh_envelope_digests(row);
        }),
        ("nested authority", |row| {
            row["dispatch_envelope"]["payload"]["nested"] = json!([{"approved":false}]);
            refresh_envelope_digests(row);
        }),
        ("oversized envelope", |row| {
            row["dispatch_envelope"]["payload"]["large"] = json!("x".repeat(ENVELOPE_LIMIT));
            refresh_envelope_digests(row);
        }),
        ("nonstring schedule", |row| {
            row["dispatch_envelope"]["schedule_id"] = json!(5);
            refresh_envelope_digests(row);
        }),
        ("nonstring lease", |row| {
            row["dispatch_envelope"]["lease_id"] = json!(7);
            refresh_envelope_digests(row);
        }),
        ("changed schedule", |row| {
            row["dispatch_envelope"]["schedule_id"] = json!("calendar");
            refresh_envelope_digests(row);
        }),
        ("changed lease", |row| {
            row["dispatch_envelope"]["lease_id"] = json!("8");
            refresh_envelope_digests(row);
        }),
    ];
    for (name, change) in changes {
        let mut document = state.seed();
        let row = &mut document["entries"][KEY];
        row["status"] = json!("completed");
        change(row);
        state.write(&document);
        let before = fs::read(&state.file).unwrap();
        let response = state.read_status(KEY).unwrap();
        let OriginalJobDispatchStatusRead::Observed(response) = response else {
            panic!("unsupported terminal row became final: {name}");
        };
        assert_eq!(
            serde_json::from_slice::<Json>(response.as_bytes()).unwrap(),
            document["entries"][KEY],
            "{name}",
        );
        assert_eq!(fs::read(&state.file).unwrap(), before, "{name}");
    }
}

#[test]
fn nonfinite_values_only_defer_final_projection_when_inside_the_envelope() {
    let state = State::new();
    let mut document = state.seed();
    document["entries"][KEY]["status"] = json!("completed");
    for number in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for inside_envelope in [false, true] {
            let Value::Obj(mut fields) =
                decode(&serde_json::to_vec(&document["entries"][KEY]).unwrap()).unwrap()
            else {
                unreachable!()
            };
            if inside_envelope {
                let Some(Value::Obj(envelope)) = fields.get_mut("dispatch_envelope") else {
                    unreachable!()
                };
                let Some(Value::Obj(payload)) = envelope.get_mut("payload") else {
                    unreachable!()
                };
                payload.insert("nested".into(), Value::Arr(vec![Value::Float(number)]));
                let envelope_digest = Digest::hash(
                    &encode(&Value::Obj(envelope.clone()), Variant::LegacyPackSig).unwrap(),
                );
                let payload_digest = Digest::hash(
                    &encode(
                        &Value::Obj(
                            ["action_id", "payload"]
                                .into_iter()
                                .map(|field| (field.to_owned(), envelope[field].clone()))
                                .collect(),
                        ),
                        Variant::LegacyPackSig,
                    )
                    .unwrap(),
                );
                fields.insert(
                    "dispatch_envelope_digest".into(),
                    Value::Str(envelope_digest.as_str().into()),
                );
                fields.insert(
                    "payload_hash".into(),
                    Value::Str(payload_digest.hex().into()),
                );
            } else {
                fields.insert("result".into(), Value::Arr(vec![Value::Float(number)]));
                fields.insert("opaque".into(), Value::Float(number));
            }
            let row = Value::Obj(fields);
            let expected = encode(&row, Variant::LegacyPackSig).unwrap();
            let Value::Obj(mut document) = decode(&serde_json::to_vec(&document).unwrap()).unwrap()
            else {
                unreachable!()
            };
            let Some(Value::Obj(entries)) = document.get_mut("entries") else {
                unreachable!()
            };
            entries.insert(KEY.into(), row);
            fs::write(
                &state.file,
                encode(&Value::Obj(document), Variant::LegacyPackSig).unwrap(),
            )
            .unwrap();
            let response = state.read_status(KEY).unwrap();
            let response = match response {
                OriginalJobDispatchStatusRead::Observed(row) if inside_envelope => row,
                OriginalJobDispatchStatusRead::Final(row) if !inside_envelope => row,
                _ => panic!("nonfinite handling changed for envelope={inside_envelope}"),
            };
            assert_eq!(response.as_bytes(), expected);
        }
    }
}

#[test]
fn a_terminal_read_cannot_return_after_its_live_guard_is_revoked() {
    let state = State::new();
    let mut document = state.seed();
    document["entries"][KEY]["status"] = json!("completed");
    state.write(&document);
    let before = fs::read(&state.file).unwrap();
    let mut checks = 0;
    let result = read_original_job_dispatch_entry(
        &state.root,
        &state.profile,
        KEY,
        &state.budget,
        Instant::now() + Duration::from_secs(2),
        |phase| {
            assert!(matches!(phase, Live));
            checks += 1;
            if checks == 2 {
                return Err(Error::Denied.into());
            }
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err().downcast_ref(), Some(&Error::Denied));
    assert_eq!(checks, 2);
    assert_eq!(fs::read(&state.file).unwrap(), before);
    assert!(!state.file.parent().unwrap().join("locks").exists());
}

#[test]
fn a_pending_status_updates_only_its_row_and_keeps_legacy_numeric_data() {
    let state = State::new();
    let before = state.seed();
    let row = state.read(KEY).unwrap();
    assert_eq!(
        serde_json::from_slice::<Json>(row.as_bytes()).unwrap(),
        before["entries"][KEY],
    );
    let reply = state.settle(&row, |_| Ok(())).unwrap();
    let reply: Json = serde_json::from_slice(reply.as_bytes()).unwrap();
    let disk = state.written();
    assert_eq!(reply, disk["entries"][KEY]);
    assert_eq!(reply["status"], "completed");
    assert_eq!(reply["result"], json!({"status":"completed","text":"done"}));
    assert_eq!(reply["cancel_requested"], false);
    assert!(reply["updated_at_ms"].as_i64().unwrap() > 0);
    let decoded = |value: &Json| decode(&serde_json::to_vec(value).unwrap()).unwrap();
    assert_eq!(
        decoded(&disk["entries"]["another-job"]),
        decoded(&before["entries"]["another-job"]),
    );
    assert!(disk.get("legacy_extra").is_none());
}

#[test]
fn a_concurrent_confirmed_cancel_wins_over_the_older_provider_reply() {
    let state = State::new();
    let mut before = state.seed();
    let row = state.read(KEY).unwrap();
    before["entries"][KEY]["status"] = json!("cancelled");
    before["entries"][KEY]["result"] = json!({"status":"cancelled","winner":true});
    before["entries"][KEY]["cancel_requested"] = json!(true);
    state.write(&before);
    let reply = state.settle(&row, |_| Ok(())).unwrap();
    let reply: Json = serde_json::from_slice(reply.as_bytes()).unwrap();
    assert_eq!(reply["status"], "cancelled");
    assert_eq!(reply["result"], before["entries"][KEY]["result"]);
    assert_eq!(reply["cancel_requested"], true);
}

#[test]
fn a_changed_provider_or_revoked_publication_leaves_disk_bytes_alone() {
    let state = State::new();
    let mut changed = state.seed();
    let row = state.read(KEY).unwrap();
    changed["entries"][KEY]["provider_binding"]["principal_id"] = json!("other");
    let new_digest = digest(&changed["entries"][KEY]["provider_binding"]);
    changed["entries"][KEY]["provider_binding_digest"] = json!(new_digest.as_str());
    state.write(&changed);
    let before = fs::read(&state.file).unwrap();
    assert_eq!(
        state.settle(&row, |_| Ok(())).unwrap_err().downcast_ref(),
        Some(&Error::Denied),
    );
    assert_eq!(fs::read(&state.file).unwrap(), before);

    state.seed();
    let before = fs::read(&state.file).unwrap();
    let mut publication_checked = false;
    let reply = state.settle(&row, |phase| {
        if matches!(phase, Publish) {
            publication_checked = true;
            return Err(Error::Denied.into());
        }
        Ok(())
    });
    assert_eq!(reply.unwrap_err().downcast_ref(), Some(&Error::Denied));
    assert!(publication_checked);
    assert_eq!(fs::read(&state.file).unwrap(), before);
}

#[test]
fn no_publication_guard_runs_for_an_expired_or_malformed_record() {
    let state = State::new();
    let before = state.seed();
    let row = serde_json::to_vec(&before["entries"][KEY]).unwrap();
    let operation = |observed: &[u8], deadline: Instant| {
        settle_original_job_dispatch_status(
            &state.root,
            &state.profile,
            KEY,
            observed,
            "completed",
            b"{}",
            &state.budget,
            deadline,
            |phase| {
                assert!(matches!(phase, Live));
                Ok(())
            },
        )
    };
    assert_eq!(
        operation(&row, Instant::now()).unwrap_err().downcast_ref(),
        Some(&Error::Denied),
    );
    assert_eq!(
        operation(b"{}", Instant::now() + Duration::from_secs(2))
            .unwrap_err()
            .downcast_ref(),
        Some(&Error::Denied),
    );
    assert_eq!(state.written(), before);
}

#[test]
fn an_absent_row_after_observation_is_not_recreated() {
    let state = State::new();
    let mut original = state.seed();
    let row = state.read(KEY).unwrap();
    original["entries"].as_object_mut().unwrap().remove(KEY);
    state.write(&original);
    assert_eq!(
        state.settle(&row, |_| Ok(())).unwrap_err().downcast_ref(),
        Some(&Error::Denied),
    );
    assert_eq!(state.written(), original);
}

#[test]
fn an_equal_numeric_value_with_a_different_payload_hash_cannot_rebind_the_row() {
    let state = State::new();
    let mut original = state.seed();
    let set_zero = |document: &mut Json, number: f64| {
        let row = &mut document["entries"][KEY];
        row["dispatch_envelope"]["payload"]["threshold"] = json!(number);
        let envelope_digest = digest(&row["dispatch_envelope"]);
        row["dispatch_envelope_digest"] = json!(envelope_digest.as_str());
        let hash = digest(&json!({
            "action_id":"chat.saved",
            "payload":row["dispatch_envelope"]["payload"],
        }));
        row["payload_hash"] = json!(hash.hex());
    };
    set_zero(&mut original, -0.0);
    state.write(&original);
    let observed = state.read(KEY).unwrap();
    set_zero(&mut original, 0.0);
    state.write(&original);
    assert_eq!(
        state
            .settle(&observed, |_| Ok(()))
            .unwrap_err()
            .downcast_ref(),
        Some(&Error::Denied),
    );
    assert_eq!(state.written(), original);
}

#[test]
fn capacity_denial_releases_temporary_storage_without_touching_the_ledger() {
    let state = State::new();
    state.seed();
    let before = fs::read(&state.file).unwrap();
    let owner = Arc::new(Budget::new(4 * LEDGER_LIMIT as u64));
    let budget: Arc<dyn AllocationBudget> = owner.clone();
    let result = read_original_job_dispatch_entry(
        &state.root,
        &state.profile,
        KEY,
        &budget,
        Instant::now() + Duration::from_secs(2),
        |_| Ok(()),
    );
    assert_eq!(result.unwrap_err().downcast_ref(), Some(&Error::Capacity));
    assert_eq!(owner.used.load(Ordering::Acquire), 0);
    assert_eq!(fs::read(&state.file).unwrap(), before);
}

#[test]
#[ignore = "requires the original Broker's Python runtime"]
fn settlement_matches_the_original_python_broker_on_the_same_persisted_rows() {
    use std::{
        io::Write,
        path::Path,
        process::{Command, Stdio},
    };

    let state = State::new();
    let python = std::env::var_os("TOBKIRI_JOB_DISPATCH_ORACLE_PYTHON")
        .expect("set TOBKIRI_JOB_DISPATCH_ORACLE_PYTHON");
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tobkiri_runtime");
    let script = r#"
import json
from pathlib import Path
import sys
from ecosystem.rumi_job_action_broker_pack.runtime import broker

root, profile, key, updated_at_ms = sys.argv[1:]
broker._now_ms = lambda: int(updated_at_ms)
entry = json.load(sys.stdin)
entry["status"] = "completed"
entry["result"] = {"status": "completed", "text": "done"}
owner = broker.JobActionBroker(None, profile, root=Path(root), canonical=True)
json.dump(owner._finish(key, entry), sys.stdout, ensure_ascii=False)
"#;

    for cancelled in [false, true] {
        let mut original = state.seed();
        let observed = state.read(KEY).unwrap();
        if cancelled {
            original["entries"][KEY]["status"] = json!("cancelled");
            original["entries"][KEY]["result"] = json!({"status":"cancelled","winner":true});
            original["entries"][KEY]["cancel_requested"] = json!(true);
            state.write(&original);
        }
        let original_disk = fs::read_to_string(&state.file).unwrap().replace(
            r#""state":"finished""#,
            r#""nonfinite":NaN,"state":"finished""#,
        );
        fs::write(&state.file, &original_disk).unwrap();
        let native = state.settle(&observed, |_| Ok(())).unwrap();
        let native_row = object(decode(native.as_bytes()).unwrap()).unwrap();
        let Value::Int(updated_ms) = native_row["updated_at_ms"] else {
            panic!("update did not set a timestamp");
        };
        assert!(updated_ms > 0);
        let native_disk = fs::read(&state.file).unwrap();
        fs::write(&state.file, &original_disk).unwrap();

        let mut child = Command::new(&python)
            .current_dir(&runtime)
            .env_remove("OPENAI_API_KEY")
            .arg("-B")
            .arg("-c")
            .arg(script)
            .arg(state.root.path())
            .arg(state.profile.as_str())
            .arg(KEY)
            .arg(updated_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(observed.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        let legacy_disk = fs::read(&state.file).unwrap();

        assert_eq!(native_row, object(decode(&output.stdout).unwrap()).unwrap(),);
        assert!(
            std::str::from_utf8(&native_disk)
                .unwrap()
                .contains(r#""nonfinite": NaN"#)
        );
        assert_eq!(native_disk, legacy_disk);
    }
}
