#![cfg(unix)]

use super::*;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::{fs::MetadataExt, process::ExitStatusExt},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
};
use tobkiri_canon::AllocationError;

const PROFILE: &str = "prof_original_turn";
const TURN: &str = "turn-original";
const REQUEST_ID: &str = "saved-turn.original";
const CONVERSATION: &str = "conversation-original";
const SOURCE_DIGEST: &str =
    "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const RUNTIME_BYTES: u64 = 64 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(10);

const ORIGINAL_TURNS_SCHEMA: &str = "CREATE TABLE turns (
    id TEXT PRIMARY KEY, request_id TEXT NOT NULL UNIQUE,
    updated_at INTEGER NOT NULL, body TEXT NOT NULL
)";

#[derive(Default)]
struct BoundedBudget(AtomicU64);

impl AllocationBudget for BoundedBudget {
    fn reserve(&self, request: AllocationRequest) -> std::result::Result<(), AllocationError> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |occupied| {
                occupied
                    .checked_add(request.bytes)
                    .filter(|total| *total <= RUNTIME_BYTES)
            })
            .map(|_| ())
            .map_err(|_| AllocationError::Limit)
    }

    fn release(&self, bytes: u64) {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |occupied| {
                occupied.checked_sub(bytes)
            })
            .expect("allocation owner released more capacity than it reserved");
    }
}

struct OriginalStore {
    _temp: tempfile::TempDir,
    root: DataRoot,
    profile: ProfileId,
    database: PathBuf,
}

impl OriginalStore {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = DataRoot::open_existing(temp.path().canonicalize().unwrap()).unwrap();
        let profile = ProfileId::parse(PROFILE).unwrap();
        let database = root.path().join(database_path(&profile));
        Self {
            _temp: temp,
            root,
            profile,
            database,
        }
    }

    fn initialize(&self, original: &Value) {
        fs::create_dir_all(self.database.parent().unwrap()).unwrap();
        let connection = Connection::open(&self.database).unwrap();
        connection.execute_batch(ORIGINAL_TURNS_SCHEMA).unwrap();
        connection
            .execute(
                "INSERT INTO turns VALUES (?1, ?2, ?3, ?4)",
                params![
                    TURN,
                    REQUEST_ID,
                    original["updated_at"].as_i64().unwrap(),
                    original.to_string()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO turns VALUES (?1, ?2, ?3, ?4)",
                params!["unrelated", "request-other", 50, "{}"],
            )
            .unwrap();
    }

    fn row(&self) -> (String, i64, String) {
        let connection = Connection::open(&self.database).unwrap();
        connection
            .query_row(
                "SELECT request_id, updated_at, body FROM turns WHERE id = ?1",
                [TURN],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    fn settle(
        &self,
        expected_revision: Option<u64>,
        budget: &Arc<dyn AllocationBudget>,
        guard: impl FnMut() -> Result<()> + Send + 'static,
        clock: impl FnMut() -> Result<i64>,
    ) -> Result<CoreBuffer> {
        let reference = result_reference().to_string();
        settle_legacy_saved_turn_with_clock(
            &self.root,
            &self.profile,
            &request(expected_revision, reference.as_bytes()),
            budget,
            Instant::now() + WAIT,
            guard,
            clock,
        )
    }

    fn identity(&self) -> (u64, u64) {
        let metadata = fs::metadata(&self.database).unwrap();
        (metadata.dev(), metadata.ino())
    }

    fn journal(&self) -> PathBuf {
        self.database.with_file_name("turns.sqlite3-journal")
    }
}

fn request(
    expected_revision: Option<u64>,
    reference: &[u8],
) -> LegacySavedTurnSettlementRequest<'_> {
    LegacySavedTurnSettlementRequest {
        turn_id: TURN,
        input_digest: SOURCE_DIGEST,
        expected_revision,
        result_reference: reference,
    }
}

fn running_turn() -> Value {
    json!({
        "id": TURN,
        "request_id": REQUEST_ID,
        "profile_id": PROFILE,
        "conversation_id": CONVERSATION,
        "conversation_revision": 4,
        "status": "running",
        "revision": 2,
        "created_at": 50,
        "updated_at": 51,
        "input_digest": SOURCE_DIGEST,
        "guidance": [],
        "handoff": null,
        "result_reference": null,
        "error": null,
        "events": [
            {"sequence": 0, "name": "turn.queued", "at": 50, "details": {}},
            {"sequence": 1, "name": "turn.running", "at": 51, "details": {}}
        ],
    })
}

fn result_reference() -> Value {
    let message_id = |role| {
        let identity = serde_json::to_vec(&[CONVERSATION, TURN, role]).unwrap();
        let digest = Digest::hash(&identity);
        format!("message:{}", &digest.as_str()["sha256:".len()..])
    };
    json!({
        "conversation_id": CONVERSATION,
        "conversation_revision": 6,
        "user_message_id": message_id("user"),
        "assistant_message_id": message_id("assistant"),
        "outcome_digest": Digest::hash(b"original outcome").as_str(),
    })
}

#[test]
fn original_read_preserves_exact_bytes_and_distinguishes_missing_data() {
    let store = OriginalStore::new();
    let bounded = Arc::new(BoundedBudget::default());
    let budget: Arc<dyn AllocationBudget> = bounded.clone();
    let read = |id| {
        read_legacy_saved_turn(
            &store.root,
            &store.profile,
            id,
            &budget,
            Instant::now() + WAIT,
            || Ok(()),
            |row| {
                assert_eq!(row.profile_id, PROFILE);
                assert_eq!(row.turn_id, TURN);
                assert_eq!(row.request_id, REQUEST_ID);
                assert_eq!(bounded.0.load(Ordering::Acquire), SQLITE_WORK_BYTES);
                CoreBuffer::copy_from(row.body.as_bytes(), &budget).map_err(|_| Error::Capacity)
            },
        )
    };

    assert!(read(TURN).unwrap().is_none());
    assert!(!store.database.parent().unwrap().exists());
    let original = running_turn();
    store.initialize(&original);
    let bytes = fs::read(&store.database).unwrap();
    let metadata = fs::metadata(&store.database).unwrap();
    store
        .root
        .with_existing_read_only_database(&database_path(&store.profile), |connection| {
            assert!(connection.is_readonly("main").unwrap());
        })
        .unwrap();
    for id in ["not-present", "読み取り", "turn-original' OR 1=1 --"] {
        assert!(read(id).unwrap().is_none());
    }
    let row = read(TURN).unwrap().unwrap();
    assert_eq!(row.as_bytes(), original.to_string().as_bytes());
    drop(row);
    assert_eq!(bounded.0.load(Ordering::Acquire), 0);
    assert_eq!(fs::read(&store.database).unwrap(), bytes);
    let current = fs::metadata(&store.database).unwrap();
    assert_eq!(
        (current.dev(), current.ino()),
        (metadata.dev(), metadata.ino())
    );
    assert_eq!(current.mode(), metadata.mode());
    assert_eq!(
        fs::read_dir(store.database.parent().unwrap())
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn original_read_rejects_unsafe_paths_and_malformed_physical_data() {
    let store = OriginalStore::new();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let read = || {
        read_legacy_saved_turn(
            &store.root,
            &store.profile,
            TURN,
            &budget,
            Instant::now() + WAIT,
            || Ok(()),
            |_| -> Result<()> { panic!("unsafe or malformed rows must never reach the evaluator") },
        )
    };
    let other = OriginalStore::new();
    other.initialize(&running_turn());
    let before = fs::read(&other.database).unwrap();
    let parent = store.database.parent().unwrap();
    fs::create_dir_all(parent.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(other.database.parent().unwrap(), parent).unwrap();
    assert_eq!(read().unwrap_err(), Error::Storage);
    fs::remove_file(parent).unwrap();
    fs::create_dir(parent).unwrap();

    std::os::unix::fs::symlink(&other.database, &store.database).unwrap();
    assert_eq!(read().unwrap_err(), Error::Storage);
    fs::remove_file(&store.database).unwrap();
    fs::hard_link(&other.database, &store.database).unwrap();
    assert_eq!(read().unwrap_err(), Error::Storage);
    fs::remove_file(&store.database).unwrap();
    assert_eq!(fs::read(&other.database).unwrap(), before);

    fs::write(&store.database, b"not a SQLite database").unwrap();
    assert_eq!(read().unwrap_err(), Error::InvalidRecord);
    fs::remove_file(&store.database).unwrap();
    store.initialize(&running_turn());
    std::os::unix::fs::symlink(&other.database, store.journal()).unwrap();
    assert_eq!(read().unwrap_err(), Error::Storage);
    fs::remove_file(store.journal()).unwrap();
    assert_eq!(fs::read(&other.database).unwrap(), before);

    let connection = Connection::open(&store.database).unwrap();
    connection
        .execute(
            "UPDATE turns SET body = CAST(x'FF' AS TEXT) WHERE id = ?1",
            [TURN],
        )
        .unwrap();
    assert_eq!(read().unwrap_err(), Error::InvalidRecord);
    for size in [RECORD_LIMIT + 1, RECORD_LIMIT * 2] {
        connection
            .execute(
                "UPDATE turns SET body = ?1 WHERE id = ?2",
                params!["X".repeat(size), TURN],
            )
            .unwrap();
        assert_eq!(read().unwrap_err(), Error::InvalidRecord);
    }
}

#[test]
fn original_read_never_recovers_or_returns_stale_rows_from_an_active_wal() {
    let store = OriginalStore::new();
    store.initialize(&running_turn());
    let connection = Connection::open(&store.database).unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    connection
        .execute(
            "UPDATE turns SET body = ?1 WHERE id = ?2",
            params!["{}", TURN],
        )
        .unwrap();
    let wal = store.database.with_file_name("turns.sqlite3-wal");
    let shm = store.database.with_file_name("turns.sqlite3-shm");
    let body_and_wal = (fs::read(&store.database).unwrap(), fs::read(&wal).unwrap());
    let shm_len = fs::metadata(&shm).unwrap().len();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let result = read_legacy_saved_turn(
        &store.root,
        &store.profile,
        TURN,
        &budget,
        Instant::now() + WAIT,
        || Ok(()),
        |_| -> Result<()> { panic!("WAL-backed owner must never expose stale data") },
    );
    assert_eq!(result.unwrap_err(), Error::Storage);
    assert_eq!(fs::read(&store.database).unwrap(), body_and_wal.0);
    assert_eq!(fs::read(&wal).unwrap(), body_and_wal.1);
    assert_eq!(fs::metadata(&shm).unwrap().len(), shm_len);
    assert!(!store.journal().exists());
}

#[test]
fn original_read_obeys_its_capacity_guard_and_deadline_under_contention() {
    let store = OriginalStore::new();
    store.initialize(&running_turn());
    let exhausted: Arc<dyn AllocationBudget> =
        Arc::new(BoundedBudget(AtomicU64::new(RUNTIME_BYTES)));
    let evaluate = |_: OriginalSavedTurnRow<'_>| -> Result<()> {
        panic!("read must finish without evaluating the row")
    };
    assert_eq!(
        read_legacy_saved_turn(
            &store.root,
            &store.profile,
            TURN,
            &exhausted,
            Instant::now() + WAIT,
            || Ok(()),
            evaluate,
        )
        .unwrap_err(),
        Error::Capacity
    );

    let mut writer = Connection::open(&store.database).unwrap();
    let lock = writer
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .unwrap();
    let bounded = Arc::new(BoundedBudget::default());
    let budget: Arc<dyn AllocationBudget> = bounded.clone();
    let mut checks = 0;
    assert_eq!(
        read_legacy_saved_turn(
            &store.root,
            &store.profile,
            TURN,
            &budget,
            Instant::now() + WAIT,
            || {
                checks += 1;
                if checks >= 3 {
                    Err(Error::Revoked)
                } else {
                    Ok(())
                }
            },
            evaluate,
        )
        .unwrap_err(),
        Error::Revoked
    );
    assert!(checks >= 3);
    assert_eq!(
        read_legacy_saved_turn(
            &store.root,
            &store.profile,
            TURN,
            &budget,
            Instant::now() + Duration::from_millis(50),
            || Ok(()),
            evaluate,
        )
        .unwrap_err(),
        Error::Revoked
    );
    assert_eq!(bounded.0.load(Ordering::Acquire), 0);
    lock.rollback().unwrap();
    assert!(!store.journal().exists());
}

#[test]
fn settles_the_original_file_and_exact_stale_replay_preserves_its_bytes() {
    let store = OriginalStore::new();
    let mut original = running_turn();
    original["status"] = json!("waiting");
    original["events"].as_array_mut().unwrap().push(json!({
        "sequence": 2, "name": "turn.waiting", "at": 52, "details": {"phase": "reconciliation_required"}
    }));
    original["revision"] = json!(3);
    original["updated_at"] = json!(52);
    store.initialize(&original);
    let identity = store.identity();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let mut ticks = [100, 101].into_iter();
    let output = store
        .settle(Some(3), &budget, || Ok(()), || Ok(ticks.next().unwrap()))
        .unwrap();
    assert_eq!(store.identity(), identity);
    let (request_id, updated_at, body) = store.row();
    assert_eq!(request_id, REQUEST_ID);
    assert_eq!(updated_at, 100);
    assert_eq!(body.as_bytes(), output.as_bytes());
    let settled: Value = serde_json::from_str(&body).unwrap();
    let mut expected = original;
    expected["status"] = json!("completed");
    expected["revision"] = json!(4);
    expected["updated_at"] = json!(100);
    expected["result_reference"] = result_reference();
    expected["events"].as_array_mut().unwrap().push(json!({
        "sequence": 3, "name": "turn.completed", "at": 101,
        "details": {"result_reference": result_reference()},
    }));
    assert_eq!(settled, expected);

    let connection = Connection::open(&store.database).unwrap();
    let schema: Vec<String> = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(schema, ["turns"]);
    let unrelated: String = connection
        .query_row("SELECT body FROM turns WHERE id = 'unrelated'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(unrelated, "{}");
    drop(connection);

    let committed = fs::read(&store.database).unwrap();
    let replay = store
        .settle(
            Some(1),
            &budget,
            || Ok(()),
            || panic!("replay must not observe the clock"),
        )
        .unwrap();
    assert_eq!(replay.as_bytes(), output.as_bytes());
    assert_eq!(fs::read(&store.database).unwrap(), committed);
    assert_eq!(store.identity(), identity);
    assert!(!store.journal().exists());
}

#[test]
fn revocation_after_the_real_update_rolls_back() {
    let store = OriginalStore::new();
    let original = running_turn();
    store.initialize(&original);
    let before = fs::read(&store.database).unwrap();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let observed_update = Arc::new(AtomicBool::new(false));
    let hook_observed_update = Arc::clone(&observed_update);
    let journal = store.journal();
    let error = store
        .settle(
            Some(2),
            &budget,
            move || {
                if journal.exists() {
                    hook_observed_update.store(true, Ordering::Release);
                    return Err(Error::Revoked);
                }
                Ok(())
            },
            || Ok(150),
        )
        .unwrap_err();
    assert!(observed_update.load(Ordering::Acquire));
    assert_eq!(error, Error::Revoked);
    assert!(!store.journal().exists());
    assert_eq!(fs::read(&store.database).unwrap(), before);
    assert_eq!(store.row().2, original.to_string());
}

#[test]
fn missing_database_and_symlink_targets_are_never_created_or_changed() {
    let store = OriginalStore::new();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let settle = || store.settle(None, &budget, || Ok(()), || Ok(150));
    assert_eq!(settle().unwrap_err(), Error::NotFound);
    assert!(!store.database.parent().unwrap().exists());

    let external = OriginalStore::new();
    external.initialize(&running_turn());
    let before = fs::read(&external.database).unwrap();
    fs::create_dir_all(store.database.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&external.database, &store.database).unwrap();
    assert_eq!(settle().unwrap_err(), Error::Storage);
    assert_eq!(fs::read(&external.database).unwrap(), before);
    fs::remove_file(&store.database).unwrap();

    store.initialize(&running_turn());
    let before_local = fs::read(&store.database).unwrap();
    std::os::unix::fs::symlink(&external.database, store.journal()).unwrap();
    assert_eq!(settle().unwrap_err(), Error::Storage);
    assert_eq!(fs::read(&external.database).unwrap(), before);
    assert_eq!(fs::read(&store.database).unwrap(), before_local);
}

#[test]
fn unavailable_output_capacity_is_detected_before_writing() {
    let store = OriginalStore::new();
    let original = running_turn();
    store.initialize(&original);
    let before = fs::read(&store.database).unwrap();
    let other_work = RUNTIME_BYTES - SQLITE_WORK_BYTES - TRANSITION_WORK_BYTES;
    let bounded = Arc::new(BoundedBudget(AtomicU64::new(other_work)));
    let budget: Arc<dyn AllocationBudget> = bounded.clone();
    let mut observed_clock = false;
    let error = store
        .settle(
            Some(2),
            &budget,
            || Ok(()),
            || {
                observed_clock = true;
                Ok(150)
            },
        )
        .unwrap_err();
    assert!(
        observed_clock,
        "temporary transition was funded before output failed"
    );
    assert_eq!(error, Error::Capacity);
    assert_eq!(bounded.0.load(Ordering::Acquire), other_work);
    assert_eq!(fs::read(&store.database).unwrap(), before);
    assert!(!store.journal().exists());
}

#[test]
fn settlement_reads_stop_after_the_independent_sqlite_writer_releases_its_lock() {
    let store = OriginalStore::new();
    let mut stopped = running_turn();
    store.initialize(&stopped);
    stopped["revision"] = json!(3);
    stopped["updated_at"] = json!(52);
    stopped["events"].as_array_mut().unwrap().push(json!({
        "sequence": 2, "name": "turn.cancellation_requested", "at": 52,
        "details": {"phase": "nested_cancellation_requested"},
    }));

    let mut stop = Connection::open(&store.database).unwrap();
    let stop_transaction = stop
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    stop_transaction
        .execute(
            "UPDATE turns SET updated_at = 52, body = ?1 WHERE id = ?2",
            params![stopped.to_string(), TURN],
        )
        .unwrap();
    let (signal, contention) = mpsc::channel();
    thread::scope(|scope| {
        let settlement = scope.spawn(|| {
            let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
            let mut checks = 0;
            store.settle(
                Some(2),
                &budget,
                move || {
                    checks += 1;
                    if checks == 3 {
                        signal.send(()).unwrap();
                    }
                    Ok(())
                },
                || panic!("a stale capture must never construct an update"),
            )
        });
        contention.recv_timeout(WAIT).unwrap();
        stop_transaction.commit().unwrap();
        assert_eq!(settlement.join().unwrap().unwrap_err(), Error::Conflict);
    });
    drop(stop);
    assert_eq!(store.row().2, stopped.to_string());

    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let settled = store.settle(None, &budget, || Ok(()), || Ok(150)).unwrap();
    let body: Value = serde_json::from_slice(settled.as_bytes()).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["revision"], 4);
    assert_eq!(body["events"][2], stopped["events"][2]);
    assert_eq!(body["events"][3]["name"], "turn.completed");
}

#[test]
fn an_independent_reader_blocks_the_exclusive_commit_without_changing_the_row() {
    let store = OriginalStore::new();
    let original = running_turn();
    store.initialize(&original);
    let before = fs::read(&store.database).unwrap();
    let mut reader = Connection::open(&store.database).unwrap();
    let read_transaction = reader.transaction().unwrap();
    let snapshot: String = read_transaction
        .query_row("SELECT body FROM turns WHERE id = ?1", [TURN], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(snapshot, original.to_string());

    let commit_guard_reached = Arc::new(AtomicBool::new(false));
    let observed_commit = Arc::clone(&commit_guard_reached);
    let journal = store.journal();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let error = store
        .settle(
            Some(2),
            &budget,
            move || {
                if journal.exists() {
                    observed_commit.store(true, Ordering::Release);
                }
                Ok(())
            },
            || Ok(150),
        )
        .unwrap_err();
    assert_eq!(error, Error::CommitUnconfirmed);
    assert!(!commit_guard_reached.load(Ordering::Acquire));
    read_transaction.rollback().unwrap();
    drop(reader);
    assert_eq!(store.row().2, snapshot);
    assert_eq!(fs::read(&store.database).unwrap(), before);
    assert!(!store.journal().exists());
}

#[test]
fn a_reader_delays_the_final_authority_check_until_exclusive_commit() {
    let store = OriginalStore::new();
    store.initialize(&running_turn());
    let before = fs::read(&store.database).unwrap();
    let mut reader = Connection::open(&store.database).unwrap();
    let read_transaction = reader.transaction().unwrap();
    read_transaction
        .query_row("SELECT body FROM turns WHERE id = ?1", [TURN], |row| {
            row.get::<_, String>(0)
        })
        .unwrap();

    let revoked = Arc::new(AtomicBool::new(false));
    let (published, observed) = mpsc::channel();
    thread::scope(|scope| {
        let settlement = scope.spawn(|| {
            let revoked = Arc::clone(&revoked);
            let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
            store.settle(
                Some(2),
                &budget,
                move || {
                    if revoked.load(Ordering::Acquire) {
                        published.send(()).unwrap();
                        return Err(Error::Revoked);
                    }
                    Ok(())
                },
                || Ok(150),
            )
        });
        let deadline = Instant::now() + WAIT;
        while !store.journal().exists() {
            assert!(Instant::now() < deadline, "writer did not reach commit");
            thread::sleep(Duration::from_millis(5));
        }
        revoked.store(true, Ordering::Release);
        assert!(observed.try_recv().is_err());
        read_transaction.rollback().unwrap();
        observed.recv_timeout(WAIT).unwrap();
        assert_eq!(settlement.join().unwrap().unwrap_err(), Error::Revoked);
    });
    drop(reader);
    assert_eq!(fs::read(&store.database).unwrap(), before);
    assert!(!store.journal().exists());
}

#[test]
#[ignore = "uses the original Python owner as a differential oracle"]
fn settlement_matches_the_original_python_owner_byte_for_byte() {
    const ORACLE: &str = r#"
import json
import sqlite3
import sys
from pathlib import Path
from ecosystem.rumi_turn_runtime_pack.runtime import durable, turns

root, profile, turn, source_digest, reference = sys.argv[1:]
times = iter((100, 101, 102))
durable._now_ms = turns._now_ms = lambda: next(times)
owner = durable.DurableTurnRuntime(profile, user_data_root=Path(root))
owner.settle_saved_from_receipt(
    turn, input_digest=source_digest, result_reference=json.loads(reference),
)
with sqlite3.connect(owner.path) as connection:
    body = connection.execute("SELECT body FROM turns WHERE id = ?", (turn,)).fetchone()[0]
sys.stdout.buffer.write(body.encode("utf-8"))
"#;
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tobkiri_runtime");
    let python = std::env::var_os("TOBKIRI_TURN_ORACLE_PYTHON").unwrap_or_else(|| "python3".into());

    for state in ["running", "waiting", "stop-requested"] {
        let mut initial = running_turn();
        initial["opaque"] = serde_json::from_str(
            r#"{"large":123456789123456789123456789,"negative_zero":-0.0,"name":"会話"}"#,
        )
        .unwrap();
        if state == "waiting" {
            initial["status"] = json!("waiting");
            initial["revision"] = json!(3);
            initial["events"].as_array_mut().unwrap().push(json!({
                "sequence": 2, "name": "turn.waiting", "at": 52, "details": {}
            }));
        } else if state == "stop-requested" {
            initial["revision"] = json!(3);
            initial["events"].as_array_mut().unwrap().push(json!({
                "sequence": 2, "name": "turn.cancellation_requested", "at": 52,
                "details": {"phase": "nested_cancellation_requested"}
            }));
            initial["guidance"] = json!([
                {"id": "auto", "status": "queued", "value": {"auto_send": true}},
                {"id": "manual", "status": "queued", "value": {"auto_send": false}}
            ]);
        }

        let original = OriginalStore::new();
        let native = OriginalStore::new();
        original.initialize(&initial);
        native.initialize(&initial);
        let oracle = Command::new(&python)
            .args(["-B", "-c", ORACLE])
            .arg(original.root.path())
            .args([
                PROFILE,
                TURN,
                SOURCE_DIGEST,
                &result_reference().to_string(),
            ])
            .env("PYTHONPATH", &runtime)
            .current_dir(&runtime)
            .output()
            .unwrap();
        assert!(
            oracle.status.success(),
            "{state}: {}",
            String::from_utf8_lossy(&oracle.stderr)
        );
        let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
        let mut ticks = [100, 101, 102].into_iter();
        let output = native
            .settle(None, &budget, || Ok(()), || Ok(ticks.next().unwrap()))
            .unwrap();
        assert_eq!(output.as_bytes(), oracle.stdout, "{state}");
        assert_eq!(native.row(), original.row(), "{state}");
    }
}

struct KillChild(Child);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the built and verified saved-turn Wasm Pack archive"]
async fn actual_wasm_proposes_settlement_under_the_original_sqlite_lock() -> anyhow::Result<()> {
    use std::collections::BTreeMap;
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
    use tobkiri_wasm::WasmEngine;

    struct Proof;
    impl NativeSetupLease for Proof {
        fn validate(&self) -> std::result::Result<(), GateError> {
            Ok(())
        }
        fn allocation_domain(&self) -> Digest {
            Digest::hash(b"original saved turn local Wasm proof")
        }
    }

    let source = std::env::var_os("TOBKIRI_TURN_WASM_PACK")
        .expect("provide the built local.saved-turn-runtime.tpk");
    let pack = tobkiri_core::pack::verify_tpk(&fs::read(source)?, &BTreeMap::new())?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-settlement@1.0")?;
    let operation = OpName::parse("prepare")?;
    let original = OriginalStore::new();
    original.initialize(&running_turn());
    let initial_bytes = fs::read(&original.database)?;
    let reference = result_reference().to_string();
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(Proof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let runtime = tokio::runtime::Handle::current();
    let offered = Arc::new(AtomicU64::new(0));
    let mut completed_bytes = None;

    for (revision, permit) in [(1, true), (2, false), (2, true), (1, false)] {
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let budget = wasm.allocation_owners().graph().clone();
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &operation,
                &original.profile,
                deadline,
                3,
            )
            .await?;
        let request = request(Some(revision), reference.as_bytes());
        let offered_here = Arc::clone(&offered);
        let journal = original.journal();
        let current = tokio::task::block_in_place(|| {
            settle_legacy_saved_turn_from_admitted_port(
                &original.root,
                &original.profile,
                &request,
                &budget,
                deadline,
                move |phase| {
                    if phase == OriginalSavedTurnCheck::Publish {
                        assert!(
                            journal.is_file(),
                            "publication belongs inside the SQLite commit"
                        );
                        offered_here.fetch_add(1, Ordering::AcqRel);
                        if !permit {
                            return Err(Error::Revoked);
                        }
                    }
                    Ok(())
                },
                |row| {
                    runtime.block_on(invoke_original_saved_turn_port(
                        port, row, &request, &budget,
                    ))
                },
            )
        });
        match (revision, permit) {
            (1, true) => assert_eq!(current.unwrap_err(), Error::Conflict),
            (2, false) => assert_eq!(current.unwrap_err(), Error::Revoked),
            (2, true) => {
                let output = current?;
                let row: Value = serde_json::from_slice(output.as_bytes())?;
                assert_eq!(row["revision"], 3);
                assert_eq!(row["status"], "completed");
                assert_eq!(output.as_bytes(), original.row().2.as_bytes());
                completed_bytes = Some(fs::read(&original.database)?);
            }
            (1, false) => {
                assert_eq!(current?.as_bytes(), original.row().2.as_bytes());
                assert_eq!(
                    fs::read(&original.database)?,
                    *completed_bytes.as_ref().unwrap()
                );
            }
            _ => unreachable!(),
        }
        if completed_bytes.is_none() {
            assert_eq!(fs::read(&original.database)?, initial_bytes);
        }
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    assert_eq!(offered.load(Ordering::Acquire), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the built saved-turn Wasm Pack with its read declaration"]
async fn actual_wasm_reads_existing_owner_bytes_without_publication() -> anyhow::Result<()> {
    use std::collections::BTreeMap;
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
    use tobkiri_wasm::WasmEngine;

    struct Proof;
    impl NativeSetupLease for Proof {
        fn validate(&self) -> std::result::Result<(), GateError> {
            Ok(())
        }
        fn allocation_domain(&self) -> Digest {
            Digest::hash(b"original saved turn read Wasm proof")
        }
    }

    let source = std::env::var_os("TOBKIRI_TURN_WASM_PACK")
        .expect("provide the built local.saved-turn-runtime.tpk");
    let pack = tobkiri_core::pack::verify_tpk(&fs::read(source)?, &BTreeMap::new())?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-read@1.0")?;
    let operation = OpName::parse("validate")?;
    let original = OriginalStore::new();
    let mut document = running_turn();
    document["historical"] = serde_json::from_str(
        r#"{"z":123456789012345678901234567890,"unicode":"日本語","space":" "}"#,
    )?;
    original.initialize(&document);
    let initial_bytes = fs::read(&original.database)?;
    let row_bytes = original.row().2;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(Proof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let runtime = tokio::runtime::Handle::current();

    for (turn, expected) in [(TURN, Some(row_bytes.as_bytes())), ("absent", None)] {
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let budget = wasm.allocation_owners().graph().clone();
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &operation,
                &original.profile,
                deadline,
                0,
            )
            .await?;
        let observed = tokio::task::block_in_place(|| {
            read_legacy_saved_turn(
                &original.root,
                &original.profile,
                turn,
                &budget,
                deadline,
                || Ok(()),
                |row| runtime.block_on(invoke_original_saved_turn_read_port(port, row, &budget)),
            )
        })?;
        assert_eq!(observed.as_ref().map(CoreBuffer::as_bytes), expected);
        assert_eq!(fs::read(&original.database)?, initial_bytes);
        assert!(!original.journal().exists());
        drop(observed);
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the verified saved-turn Wasm Pack with cancellation"]
async fn actual_wasm_cancellation_records_intent_and_confirms_under_writer_lock()
-> anyhow::Result<()> {
    use std::collections::BTreeMap;
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
    use tobkiri_wasm::WasmEngine;

    struct Proof;
    impl NativeSetupLease for Proof {
        fn validate(&self) -> std::result::Result<(), GateError> {
            Ok(())
        }
        fn allocation_domain(&self) -> Digest {
            Digest::hash(b"saved turn cancellation test owner")
        }
    }

    let source = std::env::var_os("TOBKIRI_TURN_WASM_PACK")
        .expect("provide the built local.saved-turn-runtime.tpk");
    let pack = tobkiri_core::pack::verify_tpk(&fs::read(source)?, &BTreeMap::new())?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-cancellation@1.0")?;
    let original = OriginalStore::new();
    original.initialize(&running_turn());
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(Proof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let runtime = tokio::runtime::Handle::current();

    for (operation, allow, offered, expected) in [
        ("confirm", true, false, Err(Error::Conflict)),
        ("request", false, true, Err(Error::Revoked)),
        ("request", true, true, Ok("turn.cancellation_requested")),
        ("request", false, false, Ok("turn.cancellation_requested")),
        ("confirm", false, true, Err(Error::Revoked)),
        ("confirm", true, true, Ok("turn.cancelled")),
        ("confirm", false, false, Ok("turn.cancelled")),
        ("request", true, false, Err(Error::Conflict)),
    ] {
        let before = fs::read(&original.database)?;
        let before_body = original.row().2;
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let budget = wasm.allocation_owners().graph().clone();
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &OpName::parse(operation)?,
                &original.profile,
                deadline,
                2,
            )
            .await?;
        let offers = Arc::new(AtomicU64::new(0));
        let offers_at_lock = Arc::clone(&offers);
        let guard = move |phase| {
            if phase == OriginalSavedTurnCheck::Publish {
                offers_at_lock.fetch_add(1, Ordering::Relaxed);
                if !allow {
                    return Err(Error::Revoked);
                }
            }
            Ok(())
        };
        let result = tokio::task::block_in_place(|| {
            cancel_legacy_saved_turn_from_admitted_port(
                &original.root,
                &original.profile,
                TURN,
                &budget,
                deadline,
                guard,
                |row| {
                    runtime.block_on(invoke_original_saved_turn_cancellation_port(
                        port, row, &budget,
                    ))
                },
            )
        });
        assert_eq!(
            offers.load(Ordering::Relaxed),
            u64::from(offered),
            "{operation} with permit {allow}: {result:?}"
        );
        let mut changed = false;
        match expected {
            Err(error) => assert_eq!(result.unwrap_err(), error, "{operation}"),
            Ok(last_event) => {
                let body = result?;
                let stored = original.row();
                assert_eq!(stored.2.as_bytes(), body.as_bytes());
                let record: serde_json::Value = serde_json::from_slice(body.as_bytes())?;
                let previous: serde_json::Value = serde_json::from_str(&before_body)?;
                let events = record["events"].as_array().unwrap();
                assert_eq!(events.last().unwrap()["name"], last_event);
                assert_eq!(
                    record["status"],
                    if operation == "request" {
                        "running"
                    } else {
                        "cancelled"
                    }
                );
                assert_eq!(
                    record["revision"].as_u64().unwrap(),
                    previous["revision"].as_u64().unwrap() + u64::from(offered)
                );
                changed = offered;
            }
        }
        if !changed {
            assert_eq!(fs::read(&original.database)?, before);
        }
        assert!(!original.journal().exists());
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the verified saved-turn Wasm Pack with guidance stop"]
async fn actual_wasm_guidance_stop_fences_both_rows_with_one_publication() -> anyhow::Result<()> {
    use std::collections::BTreeMap;
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
    use tobkiri_wasm::WasmEngine;

    struct Proof;
    impl NativeSetupLease for Proof {
        fn validate(&self) -> std::result::Result<(), GateError> {
            Ok(())
        }
        fn allocation_domain(&self) -> Digest {
            Digest::hash(b"saved turn guidance stop test owner")
        }
    }

    let source = std::env::var_os("TOBKIRI_TURN_WASM_PACK")
        .expect("provide the built local.saved-turn-runtime.tpk");
    let pack = tobkiri_core::pack::verify_tpk(&fs::read(source)?, &BTreeMap::new())?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-guidance-stop@1.0")?;
    let operation = OpName::parse("prepare")?;
    let original = OriginalStore::new();
    let child_id = "linked-child";
    let mut parent = running_turn();
    parent["status"] = json!("completed");
    parent["guidance"] = json!([
        {"id": "auto", "status": "queued", "value": {"auto_send": true}},
        {"id": "manual", "status": "queued", "value": {"auto_send": false}},
        {"id": "reserved", "status": "consumed", "followup_turn_id": child_id,
         "followup_source_turn_id": TURN}
    ]);
    original.initialize(&parent);
    let mut child = running_turn();
    child["id"] = json!(child_id);
    child["request_id"] = json!("saved-turn.linked");
    child["guidance_parent_turn_id"] = json!(TURN);
    child["guidance_id"] = json!("reserved");
    child["guidance_source_turn_id"] = json!(TURN);
    child["guidance"] = json!([{"id": "next", "status": "queued", "value": {"auto_send": true}}]);
    {
        let connection = Connection::open(&original.database)?;
        connection.execute(
            "INSERT INTO turns VALUES (?1, ?2, ?3, ?4)",
            params![
                child_id,
                "saved-turn.linked",
                child["updated_at"].as_i64(),
                child.to_string()
            ],
        )?;
    }

    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(Proof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let runtime = tokio::runtime::Handle::current();
    let database_id = original.identity();
    for (expected_child, allow, expected_offers, expected) in [
        (None, true, 0, Err(Error::Conflict)),
        (Some(child_id), false, 1, Err(Error::Revoked)),
        (Some(child_id), true, 1, Ok(1)),
        (Some(child_id), false, 0, Ok(0)),
    ] {
        let before = fs::read(&original.database)?;
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let budget = wasm.allocation_owners().graph().clone();
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &operation,
                &original.profile,
                deadline,
                3,
            )
            .await?;
        let offers = Arc::new(AtomicU64::new(0));
        let lock_offers = Arc::clone(&offers);
        let outcome = tokio::task::block_in_place(|| {
            prepare_legacy_guidance_stop_from_admitted_port(
                &original.root,
                &original.profile,
                TURN,
                expected_child,
                &budget,
                deadline,
                move |phase| {
                    if phase == OriginalSavedTurnCheck::Publish {
                        lock_offers.fetch_add(1, Ordering::Relaxed);
                        if !allow {
                            return Err(Error::Revoked);
                        }
                    }
                    Ok(())
                },
                |rows| {
                    assert_eq!(rows.len(), 2, "the unrelated invalid row must not be read");
                    runtime.block_on(invoke_original_guidance_stop_port(
                        port,
                        TURN,
                        expected_child,
                        rows,
                        &budget,
                    ))
                },
            )
        });
        assert_eq!(offers.load(Ordering::Relaxed), expected_offers);
        match expected {
            Err(error) => assert!(
                matches!(outcome, Err(actual) if actual == error),
                "{outcome:?}"
            ),
            Ok(count) => {
                let receipt = outcome?.expect("the linked active child still exists");
                assert_eq!(receipt.active_turn_id.as_deref(), Some(child_id));
                assert_eq!(receipt.cancelled_guidance, count);
            }
        }
        if expected != Ok(1) {
            assert_eq!(fs::read(&original.database)?, before);
        }
        assert_eq!(original.identity(), database_id);
        assert!(!original.journal().exists());
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }

    let (_, parent_updated_at, parent_json) = original.row();
    let parent_saved: Value = serde_json::from_str(&parent_json)?;
    assert_eq!(parent_saved["status"], "completed");
    assert_eq!(parent_saved["guidance"][0]["status"], "failed");
    assert_eq!(parent_saved["guidance"][0]["updated_at"], parent_updated_at);
    assert_eq!(parent_saved["guidance"][1]["status"], "queued");
    assert_eq!(
        parent_saved["events"].as_array().unwrap().last().unwrap()["name"],
        "turn.guidance_cancelled"
    );
    let connection = Connection::open(&original.database)?;
    let child_json: String =
        connection.query_row("SELECT body FROM turns WHERE id = ?1", [child_id], |row| {
            row.get(0)
        })?;
    let child_saved: Value = serde_json::from_str(&child_json)?;
    assert_eq!(child_saved["status"], "running");
    assert_eq!(child_saved["guidance"][0]["status"], "queued");
    assert_eq!(
        child_saved["events"].as_array().unwrap().last().unwrap()["name"],
        "turn.cancellation_requested"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the verified saved-turn Wasm Pack with begin and claim"]
async fn actual_wasm_starts_and_claims_in_the_original_sqlite_owner() -> anyhow::Result<()> {
    use std::collections::BTreeMap;
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
    use tobkiri_wasm::WasmEngine;

    struct Proof;
    impl NativeSetupLease for Proof {
        fn validate(&self) -> std::result::Result<(), GateError> {
            Ok(())
        }
        fn allocation_domain(&self) -> Digest {
            Digest::hash(b"original saved turn start Wasm proof")
        }
    }
    let source = std::env::var_os("TOBKIRI_TURN_WASM_PACK")
        .expect("provide the built local.saved-turn-runtime.tpk");
    let pack = tobkiri_core::pack::verify_tpk(&fs::read(source)?, &BTreeMap::new())?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-start@1.0")?;
    let original = OriginalStore::new();
    let connection = initialize_saved_input_store(&original)?;
    let source = Digest::hash(b"the original request before owner projection");
    connection.execute(
        "INSERT INTO saved_inputs VALUES (?1, ?2, ?3, '{}')",
        params![TURN, source.as_str(), SOURCE_DIGEST],
    )?;
    drop(connection);
    let request = LegacySavedTurnStartRequest {
        turn_id: TURN,
        conversation_id: CONVERSATION,
        conversation_revision: 7,
        input_digest: SOURCE_DIGEST,
    };
    let request_id = request.request_id(PROFILE)?;
    let start_input = OriginalSavedTurnStartInput {
        request,
        source_digest: source.as_str(),
    };
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(Proof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let runtime = tokio::runtime::Handle::current();
    let offered = Arc::new(AtomicU64::new(0));
    let mut durable = fs::read(&original.database)?;

    for (begins, permit, replay) in [
        (true, true, false),
        (true, false, true),
        (false, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let operation = OpName::parse(if begins { "begin" } else { "claim" })?;
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let budget = wasm.allocation_owners().graph().clone();
        let mut port = Some(
            wasm.prepare_declared_read_only_port(
                &pack,
                &shape,
                &operation,
                &original.profile,
                deadline,
                2,
            )
            .await?,
        );
        let offered_here = Arc::clone(&offered);
        let guard = move |phase| {
            if phase == OriginalSavedTurnCheck::Publish {
                offered_here.fetch_add(1, Ordering::AcqRel);
                if !permit {
                    return Err(Error::Revoked);
                }
            }
            Ok(())
        };
        let observed = tokio::task::block_in_place(|| {
            let evaluate = |step: OriginalSavedTurnStartStep<'_>| {
                let port = port.take().ok_or(Error::Storage)?;
                match step {
                    OriginalSavedTurnStartStep::Begin => runtime.block_on(
                        invoke_original_saved_turn_begin_port(port, &request, &budget),
                    ),
                    OriginalSavedTurnStartStep::Claim(row) => runtime.block_on(
                        invoke_original_saved_turn_claim_port(port, row, &request, &budget),
                    ),
                }
            };
            let execute = if begins {
                begin_legacy_saved_turn_from_admitted_port
            } else {
                claim_legacy_saved_turn_from_admitted_port
            };
            execute(
                &original.root,
                &original.profile,
                &start_input,
                &budget,
                deadline,
                guard,
                evaluate,
            )
        });
        if !permit && !replay {
            assert!(matches!(observed, Err(Error::Revoked)));
        } else {
            let OriginalSavedTurnStartOutcome::Turn { body, claimed } = observed? else {
                panic!("the established owner unexpectedly required compatibility");
            };
            assert_eq!(claimed, !begins && !replay);
            let (indexed_id, updated_at, row) = original.row();
            assert_eq!(indexed_id, request_id);
            assert_eq!(body.as_bytes(), row.as_bytes());
            let parsed: Value = serde_json::from_str(&row)?;
            let (status, revision, event) = if begins {
                ("queued", 1, "turn.queued")
            } else {
                ("running", 2, "turn.running")
            };
            assert_eq!(parsed["status"], status);
            assert_eq!(parsed["revision"], revision);
            assert_eq!(parsed["updated_at"], updated_at);
            assert_eq!(parsed["events"][revision - 1]["name"], event);
        }
        let current = fs::read(&original.database)?;
        if !permit {
            assert_eq!(current, durable);
        }
        durable = current;
        assert!(!original.journal().exists());
        drop(port);
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    assert_eq!(offered.load(Ordering::Acquire), 3);
    Ok(())
}

fn initialize_saved_input_store(original: &OriginalStore) -> anyhow::Result<Connection> {
    fs::create_dir_all(original.database.parent().unwrap())?;
    let connection = Connection::open(&original.database)?;
    connection.execute_batch(super::start_tests::LEGACY_SCHEMA)?;
    Ok(connection)
}

struct SavedInputProof;

impl tobkiri_gate::NativeSetupLease for SavedInputProof {
    fn validate(&self) -> std::result::Result<(), tobkiri_gate::GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"original saved input Wasm proof")
    }
}

fn saved_input_test_pack(
    staging: &tempfile::TempDir,
) -> anyhow::Result<tobkiri_core::pack::VerifiedPack> {
    use std::collections::BTreeMap;
    use tobkiri_core::pack::{generate_manifest, verify_directory, verify_tpk};

    if let Some(path) = std::env::var_os("TOBKIRI_TURN_WASM_PACK") {
        Ok(verify_tpk(&fs::read(path)?, &BTreeMap::new())?)
    } else {
        let wasm = std::env::var_os("TOBKIRI_TURN_WASM_COMPONENT")
            .expect("provide the source-built local.saved-turn-runtime component");
        let path = staging.path().canonicalize()?;
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = repository.join("packs/local.saved-turn-runtime-rust");
        fs::create_dir_all(path.join("wit/deps"))?;
        fs::copy(wasm, path.join("component.wasm"))?;
        fs::copy(
            repository.join("crates/tobkiri-wit/wit/core-v1-2/core.wit"),
            path.join("wit/deps/core.wit"),
        )?;
        for name in [
            "pack.wit",
            "legacy-input.shape.json",
            "legacy-start.shape.json",
            "legacy-read.shape.json",
            "legacy-settlement.shape.json",
        ] {
            fs::copy(source.join("wit").join(name), path.join("wit").join(name))?;
        }
        let manifest = generate_manifest(&path, &fs::read(source.join("pack.draft.json"))?)?;
        fs::write(path.join("pack.json"), manifest)?;
        Ok(verify_directory(&path, &BTreeMap::new())?)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the source-built saved-turn component with the input port"]
async fn actual_wasm_initializes_the_original_store_and_recovers_saved_input() -> anyhow::Result<()>
{
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl};
    use tobkiri_wasm::WasmEngine;

    let staging = tempfile::tempdir()?;
    let pack = saved_input_test_pack(&staging)?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-input@1.0")?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(SavedInputProof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let original = OriginalStore::new();
    assert!(!original.database.parent().unwrap().exists());
    let source = json!({"request": {
        "conversation_id": CONVERSATION, "conversation_revision": 7,
        "turn_id": TURN, "content": "日本語で答えて"
    }})
    .to_string();
    let source_digest = tobkiri_canon::digest(
        &tobkiri_canon::parse(source.as_bytes(), tobkiri_canon::Variant::StrictV1)?,
        tobkiri_canon::Variant::StrictV1,
    )?;
    let funded: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let invocation = account.begin()?;
    let deadline = invocation.deadline()?;
    let mut wasm = engine.native_setup_store(invocation, ())?;
    let operation = OpName::parse("identify")?;
    let identity = invoke_original_saved_input_identify_port(
        wasm.prepare_declared_read_only_port(
            &pack,
            &shape,
            &operation,
            &original.profile,
            deadline,
            0,
        )
        .await?,
        &source,
        &funded,
    )
    .await?;
    assert_eq!(identity.turn_id.as_bytes(), TURN.as_bytes());
    assert_eq!(identity.source_digest, source_digest);
    drop(wasm);

    let invocation = account.begin()?;
    let deadline = invocation.deadline()?;
    let mut wasm = engine.native_setup_store(invocation, ())?;
    let operation = OpName::parse("prepare")?;
    let projection = invoke_original_saved_input_prepare_port(
        wasm.prepare_declared_read_only_port(
            &pack,
            &shape,
            &operation,
            &original.profile,
            deadline,
            0,
        )
        .await?,
        &source,
        &source,
        &funded,
    )
    .await?;
    let expected = json!({"kind": "tobkiri.saved.input-projection.v1", "task_context": null,
        "resolved_chat_references": null, "target_settings": {}});
    assert_eq!(
        serde_json::from_slice::<Value>(projection.context.as_bytes())?,
        expected
    );
    assert_eq!(projection.accepted_digest, source_digest);
    drop(wasm);

    let operation = OpName::parse("recover")?;
    let offered = Arc::new(AtomicU64::new(0));
    let runtime = tokio::runtime::Handle::current();
    for projection in [Some(projection), None] {
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &operation,
                &original.profile,
                deadline,
                0,
            )
            .await?;
        let offered_here = Arc::clone(&offered);
        let outcome = tokio::task::block_in_place(|| {
            let recover = |row: OriginalSavedInputRow<'_>| {
                runtime.block_on(invoke_original_saved_input_recover_port(
                    port, &source, row, &funded,
                ))
            };
            if let Some(projection) = projection {
                let journal = original.journal();
                capture_legacy_saved_input_from_admitted_port(
                    &original.root,
                    &original.profile,
                    &identity,
                    &funded,
                    (deadline, move |phase| {
                        if phase == OriginalSavedTurnCheck::Publish {
                            assert!(journal.is_file());
                            offered_here.fetch_add(1, Ordering::AcqRel);
                        }
                        Ok(())
                    }),
                    || Ok(projection),
                    recover,
                )
            } else {
                read_legacy_saved_input_from_admitted_port(
                    &original.root,
                    &original.profile,
                    &identity,
                    &funded,
                    deadline,
                    || Ok(()),
                    recover,
                )
            }
        })?;
        let OriginalSavedInputOutcome::Accepted(accepted) = outcome else {
            panic!("the verified port did not recover the input");
        };
        assert_eq!(Digest::hash(accepted.as_bytes()), source_digest);
        assert_eq!(
            serde_json::from_slice::<Value>(accepted.as_bytes())?,
            serde_json::from_str::<Value>(&source)?
        );
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    assert_eq!(offered.load(Ordering::Acquire), 1);
    let connection = Connection::open(&original.database)?;
    let rows: i64 =
        connection.query_row("SELECT COUNT(*) FROM saved_inputs", [], |row| row.get(0))?;
    assert_eq!(rows, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the source-built saved-turn component with the input port"]
async fn actual_wasm_binds_context_to_queued_delivery_and_calendar_turns() -> anyhow::Result<()> {
    use tobkiri_canon::ids::{OpName, ShapeRef};
    use tobkiri_gate::{CapacityLedger, CoreControl};
    use tobkiri_wasm::WasmEngine;

    let staging = tempfile::tempdir()?;
    let pack = saved_input_test_pack(&staging)?;
    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-input@1.0")?;
    let prepare = OpName::parse("prepare")?;
    let recover = OpName::parse("recover")?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(SavedInputProof)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let runtime = tokio::runtime::Handle::current();
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let source = json!({"request": {
        "conversation_id": CONVERSATION, "conversation_revision": 7,
        "turn_id": TURN, "content": "次の作業を確認して"
    }});
    let mut accepted = source.clone();
    accepted["request"]["task_context"] = json!({
        "version": "tobkiri.saved-task-context.v1", "source_id": "source",
        "conversation_id": CONVERSATION, "recipient_id": format!("conversation:{CONVERSATION}"),
        "input_id": TURN, "source_revision": 3, "generation": 1,
        "items": [{"id": "item", "kind": "todo", "body": "ログを確認する"}]
    });
    let source = source.to_string();
    let expected = accepted.to_string();

    for origin in ["delivery_provenance", "calendar_preparation"] {
        let original = OriginalStore::new();
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let projection = invoke_original_saved_input_prepare_port(
            wasm.prepare_declared_read_only_port(
                &pack,
                &shape,
                &prepare,
                &original.profile,
                deadline,
                0,
            )
            .await?,
            &source,
            &expected,
            &budget,
        )
        .await?;
        drop(wasm);
        let identity = OriginalSavedInputIdentity {
            turn_id: projection.identity.turn_id.share(),
            source_digest: projection.identity.source_digest.clone(),
        };
        let previous = LegacySavedTurnStartRequest {
            turn_id: TURN,
            conversation_id: CONVERSATION,
            conversation_revision: 7,
            input_digest: identity.source_digest.as_str(),
        };
        let request_id = previous.request_id(original.profile.as_str())?;
        let Transition::Commit { updated_at, body } =
            previous.begin(original.profile.as_str(), &mut || Ok(250))?
        else {
            panic!("the queued fixture did not produce a Turn row");
        };
        let mut queued: Value = serde_json::from_slice(&body)?;
        queued[origin] = json!({"id": "owner-scheduled"});
        let connection = initialize_saved_input_store(&original)?;
        connection.execute(
            "INSERT INTO turns (id, request_id, updated_at, body) VALUES (?1, ?2, ?3, ?4)",
            params![TURN, request_id, updated_at, queued.to_string()],
        )?;
        drop(connection);

        let accepted_digest = projection.accepted_digest.clone();
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &recover,
                &original.profile,
                deadline,
                0,
            )
            .await?;
        let publications = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&publications);
        let outcome = tokio::task::block_in_place(|| {
            capture_legacy_saved_input_from_admitted_port(
                &original.root,
                &original.profile,
                &identity,
                &budget,
                (deadline, move |phase| {
                    if phase == OriginalSavedTurnCheck::Publish {
                        count.fetch_add(1, Ordering::AcqRel);
                    }
                    Ok(())
                }),
                || Ok(projection),
                |row| {
                    runtime.block_on(invoke_original_saved_input_recover_port(
                        port, &source, row, &budget,
                    ))
                },
            )
        })?;
        let OriginalSavedInputOutcome::Accepted(body) = outcome else {
            panic!("{origin}: queued capture did not publish");
        };
        assert_eq!(serde_json::from_slice::<Value>(body.as_bytes())?, accepted);
        assert_eq!(publications.load(Ordering::Acquire), 1);
        drop(wasm);
        assert_eq!(account.snapshot()?.charged_bytes, 0);

        let input = OriginalSavedTurnStartInput {
            source_digest: identity.source_digest.as_str(),
            request: LegacySavedTurnStartRequest {
                input_digest: accepted_digest.as_str(),
                ..previous
            },
        };
        let begun = begin_legacy_saved_turn_from_admitted_port(
            &original.root,
            &original.profile,
            &input,
            &budget,
            Instant::now() + WAIT,
            |phase| {
                assert_eq!(phase, OriginalSavedTurnCheck::Live);
                Ok(())
            },
            |_| panic!("the existing queued row must be replayed"),
        )?;
        let OriginalSavedTurnStartOutcome::Turn {
            body,
            claimed: false,
        } = begun
        else {
            panic!("{origin}: queued capture did not retain the original begin identity");
        };
        queued["input_digest"] = json!(accepted_digest.as_str());
        assert_eq!(serde_json::from_slice::<Value>(body.as_bytes())?, queued);
        let (_, timestamp, _) = original.row();
        assert_eq!(timestamp, updated_at);
    }
    Ok(())
}

impl Drop for KillChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn real_process_death_before_and_after_commit_recovers_in_the_original_file() {
    for stage in ["before", "after"] {
        let store = OriginalStore::new();
        let mut original = running_turn();
        original["legacy_metadata"] = json!("x".repeat(800 * 1024));
        store.initialize(&original);
        let identity = store.identity();
        let ready = store.root.path().join("settlement-ready");
        let mut child = KillChild(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "original_saved_turn_settlement::tests::settlement_crash_child",
                ])
                .env("TOBKIRI_TEST_TURN_CRASH_ROOT", store.root.path())
                .env("TOBKIRI_TEST_TURN_CRASH_STAGE", stage)
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + WAIT;
        while !ready.exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "child exited before {stage} commit"
            );
            assert!(
                Instant::now() < deadline,
                "child failed to reach {stage} commit"
            );
            thread::sleep(Duration::from_millis(5));
        }
        if stage == "before" {
            assert!(fs::metadata(store.journal()).unwrap().len() > 512);
        }
        child.0.kill().unwrap();
        assert_eq!(child.0.wait().unwrap().signal(), Some(libc::SIGKILL));

        let row = store.row();
        let body: Value = serde_json::from_str(&row.2).unwrap();
        assert_eq!(store.identity(), identity);
        let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
        if stage == "before" {
            assert_eq!(body, original);
            assert_eq!(row.1, 51);
            store
                .settle(Some(2), &budget, || Ok(()), || Ok(150))
                .unwrap();
        } else {
            assert_eq!(body["status"], "completed");
            assert_eq!(body["revision"], 3);
            assert_eq!(body["result_reference"], result_reference());
            assert_eq!(body["legacy_metadata"], original["legacy_metadata"]);
            let committed = fs::read(&store.database).unwrap();
            let replay = store
                .settle(
                    Some(2),
                    &budget,
                    || Ok(()),
                    || panic!("committed row must replay"),
                )
                .unwrap();
            assert_eq!(replay.as_bytes(), row.2.as_bytes());
            assert_eq!(fs::read(&store.database).unwrap(), committed);
        }
        assert!(!store.journal().exists());
    }
}

#[test]
fn settlement_crash_child() {
    let Some(root) = std::env::var_os("TOBKIRI_TEST_TURN_CRASH_ROOT") else {
        return;
    };
    let root = DataRoot::open_existing(PathBuf::from(root)).unwrap();
    let profile = ProfileId::parse(PROFILE).unwrap();
    let stage = std::env::var("TOBKIRI_TEST_TURN_CRASH_STAGE").unwrap();
    let ready = root.path().join("settlement-ready");
    let journal = root
        .path()
        .join(database_path(&profile))
        .with_file_name("turns.sqlite3-journal");
    let checkpoint = move |ready: &Path| {
        fs::write(ready, b"ready").unwrap();
        thread::sleep(WAIT * 2);
        panic!("parent did not terminate settlement crash fixture")
    };
    let budget: Arc<dyn AllocationBudget> = Arc::new(BoundedBudget::default());
    let reference = result_reference().to_string();
    let precommit = stage == "before";
    let hook_ready = ready.clone();
    settle_legacy_saved_turn(
        &root,
        &profile,
        &request(Some(2), reference.as_bytes()),
        &budget,
        Instant::now() + WAIT,
        move || {
            if precommit && journal.exists() {
                checkpoint(&hook_ready);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(stage, "after");
    checkpoint(&ready);
}
