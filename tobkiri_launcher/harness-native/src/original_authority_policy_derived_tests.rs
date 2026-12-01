use super::*;
use rusqlite::types::Value as SqlValue;
use std::os::unix::fs::PermissionsExt;

#[derive(serde::Deserialize)]
struct ExpectedCommand {
    selection_id: String,
    request_id: String,
    request_digest: String,
    base_scope: Value,
    profile_revision: String,
    capture_digest: String,
}

impl ExpectedCommand {
    fn canonical_scope(&self) -> anyhow::Result<Vec<u8>> {
        let mut scope = self.base_scope.clone();
        scope.sort_all_objects();
        Ok(serde_json::to_vec(&scope)?)
    }

    fn expected<'a>(
        &'a self,
        base_scope_json: &'a [u8],
    ) -> policy_derived::ExpectedConsumedSelection<'a> {
        policy_derived::ExpectedConsumedSelection {
            selection_id: &self.selection_id,
            request_id: &self.request_id,
            request_digest: &self.request_digest,
            base_scope_json,
            profile_revision: &self.profile_revision,
            capture_digest: &self.capture_digest,
        }
    }
}

/// Compare the finite Rust transaction guard with the original Python Store.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires independent original policy-derived guard fixtures"]
async fn original_policy_derived_guard_reference_driver() -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    struct Reference {
        format: String,
        original_head: String,
        clock: f64,
        cases: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        root: String,
        grant_id: String,
        settling: bool,
        outcome: String,
        reason: Option<String>,
    }

    let manifest = std::env::var_os("TOBKIRI_ORIGINAL_POLICY_DERIVED_GUARD_FIXTURES")
        .ok_or_else(|| anyhow::anyhow!("original policy-derived guard fixtures required"))?;
    let manifest = PathBuf::from(manifest).canonicalize()?;
    let bytes = std::fs::read(&manifest)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024, "fixture manifest is too large");
    let reference: Reference = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(reference.format == "io.tobkiri.original-policy-derived-guard.v1");
    anyhow::ensure!(reference.original_head == "1cf025f1eeab31a3daa2861b1f26a025c6954b6e");
    anyhow::ensure!(reference.clock.is_finite() && reference.cases.len() >= 31);
    let fixtures = manifest.parent().expect("fixture directory");
    let scratch = tempfile::tempdir()?;
    let owner = RuntimeOwner::open(scratch.path().canonicalize()?.join("runtime"))?;
    let fixture = Fixture {
        clock: reference.clock,
        mutation: BTreeMap::new(),
        after_close_fault: false,
    };
    let mut matched = 0;
    for case in reference.cases {
        let directory = Path::new(&case.root);
        let mut components = directory.components();
        anyhow::ensure!(matches!(
            (components.next(), components.next()),
            (Some(std::path::Component::Normal(_)), None)
        ));
        let root = fixtures.join(directory).canonicalize()?;
        anyhow::ensure!(root.parent() == Some(fixtures));
        let path = root.join("authority/v4.sqlite3");
        let before = Digest::hash(&std::fs::read(&path)?);
        let source = Source {
            _selected: File::open(&root)?,
            root,
            live: Arc::new(AtomicBool::new(true)),
        };
        let invocation = owner.begin_native_setup()?;
        let cancellation = CoreCancellation::new_with_control(invocation.control())?;
        let control = invocation
            .control()
            .reserve(tobkiri_gate::ControlKind::Context, 4096)?;
        let cleanup = Arc::new(io::CleanupState::new(control));
        let operation = Operation {
            owner: &source,
            invocation: &invocation,
            cancellation: &cancellation,
            deadline: invocation.deadline()?,
            pid: std::process::id(),
            cleanup: cleanup.clone(),
            fixture: Some(&fixture),
        };
        if case.name == "genuine-selection" {
            io::with_existing_store_async(&operation, &source.root, async |store| {
                let db = store.connection(OriginalAuthorityStage::Audit)?;
                let error =
                    policy_derived::check_policy_derived_guard(&db, &case.grant_id, case.settling)
                        .err()
                        .expect("an autocommit connection must not authenticate this grant");
                assert_eq!(error.message, "original authority transaction is required");
                db.complete(Ok(()))
            })
            .await?;
        }
        let outcome = io::with_existing_write_transaction(
            &operation,
            &source.root,
            OriginalAuthorityStage::Audit,
            |db| {
                let entry =
                    policy_derived::check_policy_derived_guard(db, &case.grant_id, case.settling)?;
                if let Some(entry) = entry {
                    let (document, node) = entry.document();
                    assert!(
                        document
                            .get(node, "state")
                            .is_some_and(|state| document.string_is(state, "settled"))
                    );
                    return Ok(true);
                }
                Ok(false)
            },
        );
        let (actual, reason) = match outcome.as_ref() {
            Ok(true) => ("allowed", None),
            Ok(false) => ("ordinary", None),
            Err(error) => (
                match error.class {
                    "core_runtime.authority.v4_models.AuthorityDenied" => "denied",
                    "core_runtime.authority.store_contracts.AuthorityStoreError" => "store_error",
                    _ => "other_error",
                },
                Some(error.message.as_str()),
            ),
        };
        assert_eq!(
            (actual, reason),
            (case.outcome.as_str(), case.reason.as_deref()),
            "{}: {outcome:?}",
            case.name
        );
        if case.name == "genuine-selection" {
            // A real write before a denied guard must be rolled back together
            // with the rest of the eventual settlement transaction.
            let fault = io::with_existing_write_transaction(
                &operation, &source.root, OriginalAuthorityStage::Audit,
                |db| {
                    db.execute("INSERT INTO authority_meta(key,value) VALUES ('rollback-probe','inserted')", [])?;
                    let _ = policy_derived::check_policy_derived_guard(db, "policy-derived-v1-invalid", true)?;
                    Ok(())
                }
            ).expect_err("failed guard must abort the transaction");
            assert_eq!(fault.message, "policy grant locator malformed");

            let cancelled = io::with_existing_write_transaction(
                &operation,
                &source.root,
                OriginalAuthorityStage::Audit,
                |db| {
                    db.execute(
                        "INSERT INTO authority_meta(key,value) VALUES ('rollback-probe','inserted')",
                        [],
                    )?;
                    cancellation.cancel();
                    Ok(())
                },
            )
            .expect_err("cancellation at commit must roll back the transaction");
            assert!(matches!(
                cancelled.cause,
                Some(OriginalAuthorityCause::Cancelled)
            ));
        }
        assert_eq!(
            Digest::hash(&std::fs::read(&path)?),
            before,
            "{}",
            case.name
        );
        assert!(!path.with_extension("sqlite3-wal").exists());
        assert!(cleanup.receipt().verified(), "{}", case.name);
        matched += 1;
    }
    eprintln!("Matched {matched} original policy-derived guard cases");
    Ok(())
}

/// Run settlement on independent copies of the exact Python Store inputs.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires independent original policy-derived settlement fixtures"]
async fn original_policy_derived_settlement_reference_driver() -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    struct Reference {
        format: String,
        original_head: String,
        clock: f64,
        settlements: Vec<Case>,
        #[serde(default)]
        consumed: Vec<serde::de::IgnoredAny>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        root: String,
        grant_id: String,
        selection_id: String,
        expected_revision: i64,
        grant_json: String,
        selection_json: String,
        outcome: String,
        reason: Option<String>,
        before: Value,
        after: Value,
        expected_consumed: Option<ExpectedCommand>,
    }

    let manifest = std::env::var_os("TOBKIRI_ORIGINAL_POLICY_DERIVED_GUARD_FIXTURES")
        .ok_or_else(|| anyhow::anyhow!("original policy-derived settlement fixtures required"))?;
    let manifest = PathBuf::from(manifest).canonicalize()?;
    let bytes = std::fs::read(&manifest)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024, "fixture manifest is too large");
    let reference: Reference = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(reference.format == "io.tobkiri.original-policy-derived-guard.v1");
    anyhow::ensure!(reference.original_head == "1cf025f1eeab31a3daa2861b1f26a025c6954b6e");
    anyhow::ensure!(reference.clock.is_finite() && reference.settlements.len() >= 6);
    let fixtures = manifest.parent().expect("fixture directory");
    let scratch = tempfile::tempdir()?;
    let scratch_root = scratch.path().canonicalize()?;
    let owner = RuntimeOwner::open(scratch_root.join("runtime"))?;
    let fixture = Fixture {
        clock: reference.clock,
        mutation: BTreeMap::new(),
        after_close_fault: false,
    };
    let mut matched = 0;
    let mut composed = 0;
    let verify_composition = !reference.consumed.is_empty();
    for (index, case) in reference.settlements.into_iter().enumerate() {
        let original = fixture_path(fixtures, &case.root)?;
        let root = scratch_root.join(format!("case-{index}"));
        let authority = root.join("authority");
        std::fs::create_dir_all(&authority)?;
        for dir in [&root, &authority] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        for name in ["v4.sqlite3", "v4.key", ".v4.sqlite3.lifecycle.lock"] {
            std::fs::copy(original.join("authority").join(name), authority.join(name))?;
        }
        let grant_json = std::fs::read(fixture_path(fixtures, &case.grant_json)?)?;
        let selection_json = std::fs::read(fixture_path(fixtures, &case.selection_json)?)?;
        let source = Source {
            _selected: File::open(&root)?,
            root,
            live: Arc::new(AtomicBool::new(true)),
        };
        let invocation = owner.begin_native_setup()?;
        let cancellation = CoreCancellation::new_with_control(invocation.control())?;
        let control = invocation
            .control()
            .reserve(tobkiri_gate::ControlKind::Context, 4096)?;
        let cleanup = Arc::new(io::CleanupState::new(control));
        let operation = Operation {
            owner: &source,
            invocation: &invocation,
            cancellation: &cancellation,
            deadline: invocation.deadline()?,
            pid: std::process::id(),
            cleanup: cleanup.clone(),
            fixture: Some(&fixture),
        };
        let before =
            observe_settlement(&operation, &source.root, &case.selection_id, &case.grant_id)
                .await?;
        assert_eq!(before, case.before, "{} input", case.name);
        let commit = || policy_derived::Commit {
            selection_id: &case.selection_id,
            expected_revision: case.expected_revision,
            selection_json: &selection_json,
            grant_id: &case.grant_id,
            grant_json: &grant_json,
        };
        let outcome = if let Some(expected) = case.expected_consumed.as_ref()
            && case.outcome == "committed"
        {
            composed += 1;
            let scope = expected.canonical_scope()?;
            let mut wrong = expected.expected(&scope);
            wrong.request_digest =
                "sha256:0000000000000000000000000000000000000000000000000000000000000000";
            let refusal = PreparedOriginalPolicyDerivedGrant {
                selection: wrong,
                commit: commit(),
            }
            .settle_bound(&operation)
            .expect_err("a different command cannot update the selection");
            assert_eq!(refusal.message, "selected policy request binding changed");
            assert_eq!(
                observe_settlement(&operation, &source.root, &case.selection_id, &case.grant_id)
                    .await?,
                before,
                "consumed selection refusal writes no rows",
            );
            let mut wrong_proposal = serde_json::from_slice::<Value>(&selection_json)?;
            wrong_proposal["policy_derived_grants"][&case.grant_id]["root_receipt_digest"] =
                Value::String(
                    "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                        .into(),
                );
            wrong_proposal.sort_all_objects();
            let wrong_proposal = serde_json::to_vec(&wrong_proposal)?;
            let refusal = PreparedOriginalPolicyDerivedGrant {
                selection: expected.expected(&scope),
                commit: policy_derived::Commit {
                    selection_json: &wrong_proposal,
                    ..commit()
                },
            }
            .settle_bound(&operation)
            .expect_err("prepared row must use the same authenticated receipt");
            assert_eq!(
                refusal.message,
                "policy delegation is not covered by actual native boundary"
            );
            assert_eq!(
                observe_settlement(&operation, &source.root, &case.selection_id, &case.grant_id)
                    .await?,
                before,
                "receipt substitution writes no rows",
            );
            PreparedOriginalPolicyDerivedGrant {
                selection: expected.expected(&scope),
                commit: commit(),
            }
            .settle_bound(&operation)
        } else {
            io::with_existing_write_transaction(
                &operation,
                &source.root,
                OriginalAuthorityStage::Audit,
                |db| policy_derived::apply_store_reference(db, commit()),
            )
        };
        let (actual, reason) = match outcome.as_ref() {
            Ok(()) => ("committed", None),
            Err(error) => (
                match error.class {
                    "core_runtime.authority.v4_models.AuthorityDenied" => "denied",
                    "core_runtime.authority.store_contracts.AuthorityStoreError" => "store_error",
                    "core_runtime.authority.store_contracts.AuditUnavailable" => {
                        "audit_unavailable"
                    }
                    "sqlite3.IntegrityError" => "integrity_error",
                    _ => "other_error",
                },
                Some(error.message.as_str()),
            ),
        };
        assert_eq!(
            (actual, reason),
            (case.outcome.as_str(), case.reason.as_deref()),
            "{}: {outcome:?}",
            case.name
        );
        let after =
            observe_settlement(&operation, &source.root, &case.selection_id, &case.grant_id)
                .await?;
        assert_eq!(after, case.after, "{} durable outcome", case.name);
        assert!(cleanup.receipt().verified(), "{}", case.name);
        matched += 1;
    }
    anyhow::ensure!(
        !verify_composition || composed > 0,
        "composed settlement case missing"
    );
    eprintln!("Matched {matched} original policy-derived settlement cases");
    Ok(())
}

/// Compare Rust with the genuine original Host's committed selection validation.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires independent consumed native selection fixtures"]
async fn original_consumed_policy_selection_reference_driver() -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    struct Reference {
        format: String,
        original_head: String,
        consumed: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        root: String,
        clock: f64,
        outcome: String,
        reason: Option<String>,
        #[serde(flatten)]
        expected: ExpectedCommand,
    }
    let path = std::env::var_os("TOBKIRI_ORIGINAL_POLICY_DERIVED_GUARD_FIXTURES")
        .ok_or_else(|| anyhow::anyhow!("original consumed policy selection fixtures required"))?;
    let manifest = PathBuf::from(path).canonicalize()?;
    let bytes = std::fs::read(&manifest)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024);
    let reference: Reference = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(reference.format == "io.tobkiri.original-policy-derived-guard.v1");
    anyhow::ensure!(reference.original_head == "1cf025f1eeab31a3daa2861b1f26a025c6954b6e");
    anyhow::ensure!(reference.consumed.len() >= 30);
    let fixtures = manifest.parent().expect("fixture directory");
    let scratch = tempfile::tempdir()?;
    let owner = RuntimeOwner::open(scratch.path().canonicalize()?.join("runtime"))?;
    let mut matched = 0;
    for case in reference.consumed {
        let root = fixture_path(fixtures, &case.root)?;
        let db_path = root.join("authority/v4.sqlite3");
        let before = Digest::hash(&std::fs::read(&db_path)?);
        let source = Source {
            _selected: File::open(&root)?,
            root,
            live: Arc::new(AtomicBool::new(true)),
        };
        let fixture = Fixture {
            clock: case.clock,
            mutation: BTreeMap::new(),
            after_close_fault: false,
        };
        let invocation = owner.begin_native_setup()?;
        let cancellation = CoreCancellation::new_with_control(invocation.control())?;
        let control = invocation
            .control()
            .reserve(tobkiri_gate::ControlKind::Context, 4096)?;
        let cleanup = Arc::new(io::CleanupState::new(control));
        let operation = Operation {
            owner: &source,
            invocation: &invocation,
            cancellation: &cancellation,
            deadline: invocation.deadline()?,
            pid: std::process::id(),
            cleanup: cleanup.clone(),
            fixture: Some(&fixture),
        };
        let scope = case.expected.canonical_scope()?;
        let expected = case.expected.expected(&scope);
        let outcome = io::with_existing_write_transaction(
            &operation,
            &source.root,
            OriginalAuthorityStage::Audit,
            |db| policy_derived::authenticate_consumed_selection(db, &expected).map(|_| ()),
        );
        let (actual, reason) = match outcome.as_ref() {
            Ok(()) => ("allowed", None),
            Err(error) => (
                match error.class {
                    "core_runtime.authority.v4_models.AuthorityDenied" => "denied",
                    "core_runtime.authority.store_contracts.AuthorityStoreError" => "store_error",
                    _ => "other_error",
                },
                Some(error.message.as_str()),
            ),
        };
        assert_eq!(
            (actual, reason),
            (case.outcome.as_str(), case.reason.as_deref()),
            "{}: {outcome:?}",
            case.name,
        );
        assert_eq!(
            Digest::hash(&std::fs::read(&db_path)?),
            before,
            "{}",
            case.name
        );
        assert!(!db_path.with_extension("sqlite3-wal").exists());
        assert!(cleanup.receipt().verified(), "{}", case.name);
        matched += 1;
    }
    eprintln!("Matched {matched} original consumed policy selection cases");
    Ok(())
}

fn fixture_path(root: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let path = Path::new(name);
    anyhow::ensure!(
        path.components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    );
    let path = root.join(path).canonicalize()?;
    anyhow::ensure!(path.starts_with(root) && path != root);
    Ok(path)
}

async fn observe_settlement<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    root: &Path,
    selection_id: &str,
    grant_id: &str,
) -> Result<Value> {
    io::with_existing_store_async(op, root, async |store| {
        use rusqlite::params;
        let stage = OriginalAuthorityStage::Audit;
        let malformed = || OriginalAuthorityError::unsupported(stage, "invalid fixture row");
        let db = store.connection(stage)?;
        let outcome = (|| {
            db.execute("BEGIN", [])?;
            schema::verify_existing(store, &db)?;
            let decode = |digest: &str, blob: &[u8]| -> Result<Value> {
                let document = schema::decoded(store, blob)?;
                let canonical = json::canonical(&document, None, op)?;
                assert_eq!(Digest::hash(&canonical).as_str(), digest);
                serde_json::from_slice(&canonical).map_err(|_| malformed())
            };
            let selection = db.query(
                "SELECT revision,payload_digest,encrypted_payload FROM host_pending_effects WHERE effect_id=?",
                [selection_id],
            )?;
            let selection = match selection.rows.first().map(Vec::as_slice) {
                Some([SqlValue::Integer(revision), SqlValue::Text(digest), SqlValue::Blob(blob)]) => {
                    json!([revision, decode(digest, blob)?])
                }
                None => Value::Null,
                _ => return Err(malformed()),
            };
            let grant = db.query(
                "SELECT record_digest,encrypted_payload FROM authority_records WHERE record_type=? AND record_id=?",
                params!["grant", grant_id],
            )?;
            let grant = match grant.rows.first().map(Vec::as_slice) {
                Some([SqlValue::Text(digest), SqlValue::Blob(blob)]) => decode(digest, blob)?,
                None => Value::Null,
                _ => return Err(malformed()),
            };
            let usage = db.query(
                "SELECT reserved_uses,committed_uses FROM grant_usage WHERE grant_id=?",
                [grant_id],
            )?;
            let usage = match usage.rows.first().map(Vec::as_slice) {
                Some([SqlValue::Integer(reserved), SqlValue::Integer(committed)]) => json!([reserved, committed]),
                None => Value::Null,
                _ => return Err(malformed()),
            };
            let audit_count = db.query("SELECT count(*) FROM authority_audit", [])?;
            let Some([SqlValue::Integer(count)]) = audit_count.rows.first().map(Vec::as_slice) else {
                return Err(malformed());
            };
            let audit = db.query("SELECT event_id,event_type,event_state,encrypted_payload FROM authority_audit ORDER BY sequence DESC LIMIT 2", [])?;
            let mut tail = Vec::new();
            for row in audit.rows.iter().rev() {
                let [SqlValue::Text(id), SqlValue::Text(kind), SqlValue::Text(state), SqlValue::Blob(blob)] = row.as_slice() else {
                    return Err(malformed());
                };
                if kind == "policy_derived_authority" {
                    assert!(id.starts_with("policy-derived-"));
                }
                let document = schema::decoded(store, blob)?;
                let payload: Value = serde_json::from_slice(
                    &json::canonical(&document, None, op)?,
                ).map_err(|_| malformed())?;
                tail.push(json!({"type":kind, "state":state, "payload":payload}));
            }
            Ok(json!({
                "selection":selection,
                "grant":grant,
                "grant_usage":usage,
                "audit":{"count":count,"tail":tail},
            }))
        })();
        db.complete(outcome)
    }).await
}

/// Compare Rust's constructed objects with the real prepared Calculator operation
/// captured at the original Binder, then settle on the same copied database.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires original Full-mode Calculator mint fixtures"]
async fn original_full_calculator_grant_reference_driver() -> anyhow::Result<()> {
    use policy_derived::mint::{CalculatorProvider, RetainedCalculator, settle};

    #[derive(serde::Deserialize)]
    struct Reference {
        format: String,
        original_head: String,
        calculator: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        root: String,
        clock: f64,
        expected_consumed: ExpectedCommand,
        operation_json: String,
        provider_authority_id: String,
        expected_revision: i64,
        outcome: String,
        reason: Option<String>,
        grant_id: String,
        grant_json: Option<String>,
        selection_json: Option<String>,
    }
    let path = std::env::var_os("TOBKIRI_ORIGINAL_POLICY_DERIVED_GUARD_FIXTURES")
        .ok_or_else(|| anyhow::anyhow!("original Full Calculator fixtures required"))?;
    let manifest = PathBuf::from(path).canonicalize()?;
    let fixtures = manifest.parent().expect("fixture directory");
    let input = std::fs::read(&manifest)?;
    anyhow::ensure!(input.len() <= 1024 * 1024);
    let reference: Reference = serde_json::from_slice(&input)?;
    anyhow::ensure!(reference.format == "io.tobkiri.original-policy-derived-guard.v1");
    anyhow::ensure!(reference.original_head == "1cf025f1eeab31a3daa2861b1f26a025c6954b6e");
    anyhow::ensure!(reference.calculator.len() >= 3);
    let scratch = tempfile::tempdir()?;
    let scratch_root = scratch.path().canonicalize()?;
    let owner = RuntimeOwner::open(scratch_root.join("runtime"))?;
    let mut matched = 0;
    for (index, case) in reference.calculator.into_iter().enumerate() {
        let original = fixture_path(fixtures, &case.root)?;
        let root = scratch_root.join(format!("calculator-{index}"));
        let authority = root.join("authority");
        std::fs::create_dir_all(&authority)?;
        for dir in [&root, &authority] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        for name in ["v4.sqlite3", "v4.key", ".v4.sqlite3.lifecycle.lock"] {
            std::fs::copy(original.join("authority").join(name), authority.join(name))?;
        }
        let db_path = authority.join("v4.sqlite3");
        let mut unchanged = Some(Digest::hash(&std::fs::read(&db_path)?));
        let source = Source {
            _selected: File::open(&root)?,
            root,
            live: Arc::new(AtomicBool::new(true)),
        };
        let fixture = Fixture {
            clock: case.clock,
            mutation: BTreeMap::new(),
            after_close_fault: false,
        };
        let invocation = owner.begin_native_setup()?;
        let cancellation = CoreCancellation::new_with_control(invocation.control())?;
        let control = invocation
            .control()
            .reserve(tobkiri_gate::ControlKind::Context, 4096)?;
        let cleanup = Arc::new(io::CleanupState::new(control));
        let operation = Operation {
            owner: &source,
            invocation: &invocation,
            cancellation: &cancellation,
            deadline: invocation.deadline()?,
            pid: std::process::id(),
            cleanup: cleanup.clone(),
            fixture: Some(&fixture),
        };
        let scope = case.expected_consumed.canonical_scope()?;
        let expected = case.expected_consumed.expected(&scope);
        let operation_json = std::fs::read(fixture_path(fixtures, &case.operation_json)?)?;
        if case.outcome == "committed" {
            let mut changed: Value = serde_json::from_slice(&operation_json)?;
            changed["prepared_snapshot"]["normalized_payload"]["arguments"]["expression"] =
                json!("7 * 2");
            changed.sort_all_objects();
            let changed = serde_json::to_vec(&changed)?;
            let refusal = io::with_existing_write_transaction(
                &operation,
                &source.root,
                OriginalAuthorityStage::Audit,
                |db| {
                    settle(
                        db,
                        &expected,
                        RetainedCalculator {
                            operation_json: &changed,
                            provider: CalculatorProvider::Reference(&case.provider_authority_id),
                        },
                    )
                    .map(|_| ())
                },
            )
            .expect_err("changed prepared payload cannot consume approval");
            assert_eq!(
                refusal.message,
                "prepared invocation request digest changed"
            );
            assert_eq!(
                Some(Digest::hash(&std::fs::read(&db_path)?)),
                unchanged,
                "changed snapshot left durable state untouched"
            );
        }
        let outcome = io::with_existing_write_transaction(
            &operation,
            &source.root,
            OriginalAuthorityStage::Audit,
            |db| {
                let minted = settle(
                    db,
                    &expected,
                    RetainedCalculator {
                        operation_json: &operation_json,
                        provider: CalculatorProvider::Reference(&case.provider_authority_id),
                    },
                )?;
                Ok((
                    minted.id.clone(),
                    minted.revision,
                    Digest::hash(&minted.grant_json),
                    Digest::hash(&minted.selection_json),
                ))
            },
        );
        match outcome {
            Ok((id, revision, grant, selection)) => {
                assert_eq!(case.outcome, "committed", "{}", case.name);
                assert_eq!(id, case.grant_id, "{}", case.name);
                assert_eq!(revision, case.expected_revision, "{}", case.name);
                let grant_json = case.grant_json.as_deref().expect("committed grant");
                let selection_json = case.selection_json.as_deref().expect("committed selection");
                assert_eq!(
                    grant,
                    Digest::hash(&std::fs::read(fixture_path(fixtures, grant_json)?)?)
                );
                assert_eq!(
                    selection,
                    Digest::hash(&std::fs::read(fixture_path(fixtures, selection_json)?)?)
                );
                let observed =
                    observe_settlement(&operation, &source.root, expected.selection_id, &id)
                        .await?;
                assert_eq!(observed["selection"][0], revision + 1);
                assert_eq!(observed["grant_usage"], json!([0, 0]));
                assert_eq!(
                    observed["audit"]["tail"][1]["type"],
                    "policy_derived_authority"
                );
                unchanged = None;
            }
            Err(error) => {
                assert_eq!(
                    (case.outcome.as_str(), case.reason.as_deref()),
                    ("denied", Some(error.message.as_str())),
                    "{}: {error:?}",
                    case.name
                );
            }
        }
        if let Some(before) = unchanged {
            assert_eq!(
                Digest::hash(&std::fs::read(&db_path)?),
                before,
                "{}",
                case.name
            );
        }
        assert!(cleanup.receipt().verified(), "{}", case.name);
        matched += 1;
    }
    eprintln!("Matched {matched} original Full Calculator grant cases");
    Ok(())
}
