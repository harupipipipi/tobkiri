use super::*;
use rusqlite::{Connection, TransactionBehavior};
use std::{cell::Cell, fs, sync::Arc};
use tobkiri_canon::Digest;
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};

struct Owner;

impl NativeSetupLease for Owner {
    fn validate(&self) -> std::result::Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"reviewer settings test owner")
    }
}

fn invocation() -> Result<NativeSetupInvocation> {
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(Owner)))?;
    Ok(account.begin()?)
}

#[test]
fn the_selected_model_and_revision_follow_legacy_python_json() -> Result<()> {
    for (document, model, revision) in [
        (r#"{}"#, Some(""), "0"),
        (
            r#"{"tools":{"approval_reviewer_model":"\u001c　日本\u00a0"},"_settings_revision":-0}"#,
            Some("日本"),
            "0",
        ),
        (
            r#"{"tools":{"approval_reviewer_model":"old"},"\u0074ools":{"approval_reviewer_model":"old","approval_reviewer_\u006dodel":"🪶","opaque":NaN},"_settings_revision":2,"_settings_\u0072evision":18446744073709551616,"private":[Infinity,-Infinity,1e9999,"\ud800"]}"#,
            Some("🪶"),
            "18446744073709551616",
        ),
        (
            r#"{"tools":{"approval_reviewer_model":"old"},"tools":[0],"_settings_revision":1}"#,
            Some(""),
            "1",
        ),
        (
            r#"{"tools":{"approval_reviewer_model":{"private":"\udc00"}}}"#,
            Some(""),
            "0",
        ),
        (
            r#"{"tools":{"approval_reviewer_model":" \ud83d\udc08 "}}"#,
            Some("🐈"),
            "0",
        ),
        (
            r#"{"tools":{"approval_reviewer_model":" \ud800 "}}"#,
            None,
            "0",
        ),
        (
            r#"{"tools":{"approval_reviewer_model":" \\ud800 "}}"#,
            Some(r"\ud800"),
            "0",
        ),
    ] {
        let actual = decode_observation(document.as_bytes())?;
        assert_eq!(actual.model.as_deref().map(pystrip), model);
        assert_eq!(actual.revision, revision);
    }
    let digits = "7".repeat(4300);
    let raw = format!(r#"{{"_settings_revision":{digits}}}"#);
    assert_eq!(decode_observation(raw.as_bytes())?.revision, digits);
    Ok(())
}

#[test]
fn malformed_private_fields_are_distinct_from_an_invalid_revision() {
    use OriginalReviewerConfigurationError::{Corrupt, InvalidRevision};

    for token in ["-1", "false", "null", "2.0", "1e1", "NaN", "\"1\"", "[]"] {
        let raw = format!(r#"{{"_settings_revision":{token}}}"#);
        let error = decode_observation(raw.as_bytes()).err().unwrap();
        assert_eq!(error.downcast_ref(), Some(&InvalidRevision), "{token}");
    }
    let oversized_integer = format!(r#"{{"private":{},"private":null}}"#, "1".repeat(4301));
    for malformed in [
        b"[]".as_slice(),
        br#"{"tools":[],"private":[0,]}"#,
        br#"{"tools":[],"private":"\x00"}"#,
        b"\xff",
        b"\xef\xbb\xbf{}",
        oversized_integer.as_bytes(),
    ] {
        let error = decode_observation(malformed).err().unwrap();
        assert_eq!(error.downcast_ref(), Some(&Corrupt));
    }
}

#[test]
fn configuration_guard_reads_only_the_latest_primary_inside_an_open_transaction() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    let store = DataRoot::open_legacy_registry(&root)?;
    let directory = root.join(SETTINGS_DIRECTORY);
    let primary = directory.join("frontend_settings.json");
    let backup = directory.join("frontend_settings.json.bak");
    let invocation = invocation()?;
    let mut guard = OriginalReviewerConfigurationGuard::prepare(&store, &invocation)?;
    let charge = invocation.capacity_snapshot()?.charged_bytes;
    assert_eq!(charge, OBSERVATION_BYTES);
    assert!(!directory.exists());
    assert!(guard.matches("", "0", || Ok(()))?);
    assert!(!guard.has_selection(|| Ok(()))?);
    assert!(!directory.exists());

    fs::create_dir_all(&directory)?;
    let snapshot = |model: &str, revision: u32| {
        format!(
            r#"{{"tools":{{"approval_reviewer_model":"{model}"}},"_settings_revision":{revision}}}"#
        )
    };
    let backup_bytes = snapshot("other", 42);
    fs::write(&backup, &backup_bytes)?;
    fs::write(&primary, snapshot("reviewer", 1))?;
    let mut connection = Connection::open_in_memory()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    assert!(guard.has_selection(|| Ok(()))?);
    assert!(guard.matches("reviewer", "1", || Ok(()))?);
    let unrelated_edit = r#"{"tools":{"approval_reviewer_model":" reviewer ","private":NaN},"_settings_revision":1}"#;
    fs::write(&primary, unrelated_edit)?;
    assert!(guard.matches("reviewer", "1", || Ok(()))?);
    let next = directory.join("next");
    let changed_model = snapshot("different", 1);
    fs::write(&next, &changed_model)?;
    fs::rename(&next, &primary)?;
    assert!(!guard.matches("reviewer", "1", || Ok(()))?);
    assert!(guard.matches("different", "1", || Ok(()))?);
    let changed_revision = snapshot("different", 2);
    fs::write(&next, &changed_revision)?;
    fs::rename(&next, &primary)?;
    assert!(!guard.matches("different", "1", || Ok(()))?);
    assert!(guard.matches("different", "2", || Ok(()))?);
    transaction.commit()?;
    assert_eq!(fs::read_to_string(&primary)?, changed_revision);
    assert_eq!(fs::read_to_string(&backup)?, backup_bytes);
    assert!(!directory.join("frontend_settings.json.lock").exists());
    assert_eq!(invocation.capacity_snapshot()?.charged_bytes, charge);
    drop(guard);
    assert_eq!(invocation.capacity_snapshot()?.charged_bytes, 0);
    assert!(invocation.capacity_snapshot()?.peak_charged_bytes <= 64 * 1024 * 1024);
    Ok(())
}

#[test]
fn configuration_guard_checks_currentness_before_and_after_reading() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    let store = DataRoot::open_legacy_registry(&root)?;
    let directory = root.join(SETTINGS_DIRECTORY);
    fs::create_dir_all(&directory)?;
    let primary = directory.join("frontend_settings.json");
    fs::write(&primary, "broken")?;
    let mut guard = OriginalReviewerConfigurationGuard::prepare(&store, &invocation()?)?;
    let calls = Cell::new(0);
    let fence = |stop| {
        let next = calls.get() + 1;
        calls.set(next);
        if next == stop {
            anyhow::bail!("caller retired")
        }
        Ok(())
    };
    let pre = guard.matches("", "0", || fence(1)).unwrap_err();
    assert_eq!(pre.to_string(), "caller retired");
    assert_eq!(calls.get(), 1);
    assert_eq!(fs::read_to_string(&primary)?, "broken");
    calls.set(0);
    fs::write(&primary, "{}")?;
    let post = guard.matches("", "0", || fence(2)).unwrap_err();
    assert_eq!(post.to_string(), "caller retired");
    assert_eq!(calls.get(), 2);
    assert!(!directory.join("frontend_settings.json.lock").exists());
    Ok(())
}

#[test]
fn configuration_guard_reports_file_and_capacity_refusals_separately() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    let store = DataRoot::open_legacy_registry(&root)?;
    let invocation = invocation()?;
    let full = invocation.reserve(CapacityKind::Runtime, 64 * 1024 * 1024)?;
    let error = OriginalReviewerConfigurationGuard::prepare(&store, &invocation)
        .err()
        .unwrap();
    assert!(matches!(error.downcast_ref(), Some(GateError::Limit(_))));
    assert!(!root.join(SETTINGS_DIRECTORY).exists());
    drop(full);

    let mut guard = OriginalReviewerConfigurationGuard::prepare(&store, &invocation)?;
    let directory = root.join(SETTINGS_DIRECTORY);
    fs::create_dir_all(&directory)?;
    let primary = directory.join("frontend_settings.json");
    let backup = directory.join("frontend_settings.json.bak");
    let alias = directory.join("alias.json");
    fs::write(&backup, "{}")?;
    fs::write(&primary, "bad")?;
    let error = guard.matches("", "0", || Ok(())).unwrap_err();
    assert_eq!(
        error.downcast_ref(),
        Some(&OriginalReviewerConfigurationError::Corrupt)
    );
    let oversized = vec![b' '; crate::original_frontend_settings::DOCUMENT_BYTES as usize + 1];
    fs::write(&primary, &oversized)?;
    let error = guard.has_selection(|| Ok(())).unwrap_err();
    assert_eq!(
        error.downcast_ref(),
        Some(&OriginalReviewerConfigurationError::RequiresLegacyCodec)
    );
    assert_eq!(fs::read(&primary)?, oversized);
    let deep = format!(
        r#"{{"private":{}null{}}}"#,
        "[".repeat(300),
        "]".repeat(300)
    );
    fs::write(&primary, &deep)?;
    let error = guard.has_selection(|| Ok(())).unwrap_err();
    assert_eq!(
        error.downcast_ref(),
        Some(&OriginalReviewerConfigurationError::RequiresLegacyCodec)
    );
    let many_nodes = format!(
        r#"{{"private":[{}null],"tools":{{"approval_reviewer_model":"kept"}}}}"#,
        "0,".repeat(80_000)
    );
    fs::write(&primary, many_nodes)?;
    assert!(guard.matches("kept", "0", || Ok(()))?);
    fs::remove_file(&primary)?;
    fs::write(&alias, "{}")?;
    std::os::unix::fs::symlink(&alias, &primary)?;
    let error = guard.has_selection(|| Ok(())).unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(StoreError::Denied(_))));
    fs::remove_file(&primary)?;
    fs::write(
        &primary,
        r#"{"tools":{"approval_reviewer_model":"\ud800"}}"#,
    )?;
    assert!(guard.has_selection(|| Ok(()))?);
    assert!(!guard.matches("", "0", || Ok(()))?);
    assert!(!guard.matches("�", "0", || Ok(()))?);
    assert_eq!(fs::read_to_string(&backup)?, "{}");
    assert!(!directory.join("frontend_settings.json.lock").exists());
    Ok(())
}
