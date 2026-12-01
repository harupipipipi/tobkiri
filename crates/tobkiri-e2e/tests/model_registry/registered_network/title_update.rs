//! Compare the staged title proposal while the real Conversation lock is held.

use super::*;
use anyhow::bail;
use std::time::{SystemTime, UNIX_EPOCH};

const ORACLE: &str = include_str!(
    "../../../../../packs/local.saved-conversation-rust/fixtures/legacy-title-update-oracle.json"
);

fn milliseconds_now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn frozen(case: &Value, key: &str) -> Result<String> {
    let field = case[key].as_str().context("frozen title oracle field")?;
    Ok(field.to_owned())
}

#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_title_publication_uses_the_final_guard_and_locked_document() -> Result<()> {
    use std::cell::Cell;

    let oracle: Value = serde_json::from_str(ORACLE)?;
    let case = &oracle["accepted"][0];
    let document = frozen(case, "document")?;
    let request = frozen(case, "request_json")?;
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let disk = DataRoot::open(&data)?;
    let profile = ProfileId::parse(oracle["profile"].as_str().context("frozen title Profile")?)?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: registry::pack(SAVED_PACK)?.pin,
        profile: &profile,
    };
    let relative = fixture.relative_path();
    let path = fixture.data.join(&relative);
    let lock = path
        .parent()
        .context("Conversation directory")?
        .join("locks/conversations.lock");

    for permit in [false, true] {
        disk.write_atomic(&relative, document.as_bytes())?;
        let (mut inspection, pack) = fixture.inspection()?;
        let mut owner = inspection.legacy_conversation_store(
            &fixture.data,
            profile.as_str(),
            original_conversation_store_directory(),
        )?;
        owner.observe_locked(inspection.allocation_budget()?, || Ok(()))?;
        let staged = inspection
            .stage_legacy_conversation_title_update(&pack, &owner, &request)
            .await?;
        let next = LiveConversationFixture::result_text(&staged, "next_document")?;
        inspection.finish().await?;
        let checkpoints = Cell::new(0);
        let published = owner.publish_original_conversation_title(next.as_bytes(), || {
            if !lock.is_file()
                || !std::fs::read(&path).is_ok_and(|bytes| bytes == document.as_bytes())
            {
                return Err(NativeArtifactError::Denied);
            }
            checkpoints.set(checkpoints.get() + 1);
            if checkpoints.get() == 2 && !permit {
                Err(NativeArtifactError::Denied)
            } else {
                Ok(())
            }
        });
        ensure!(checkpoints.get() == 2 && !lock.exists());
        let expected = if permit {
            published?;
            &next
        } else {
            ensure!(matches!(published, Err(NativeArtifactError::Denied)));
            &document
        };
        ensure!(std::fs::read(&path)? == expected.as_bytes());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the staged Conversation Registry Pack archive"]
async fn original_title_proposals_match_the_locked_owner() -> Result<()> {
    let oracle: Value = serde_json::from_str(ORACLE)?;
    let root = physical_temp()?;
    let data = root.path().join("owner");
    let disk = DataRoot::open(&data)?;
    let profile = ProfileId::parse(oracle["profile"].as_str().context("frozen title Profile")?)?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let fixture = LiveConversationFixture {
        core: &core,
        root: root.path(),
        data,
        pin: registry::pack(SAVED_PACK)?.pin,
        profile: &profile,
    };
    let relative = fixture.relative_path();
    let path = fixture.data.join(&relative);
    let lock = path
        .parent()
        .context("Conversation directory")?
        .join("locks/conversations.lock");
    let accepted = oracle["accepted"].as_array().context("accepted cases")?;
    let rejected = oracle["rejected"].as_array().context("rejected cases")?;
    ensure!(accepted.len() == 10 && rejected.len() == 5);

    for (index, case) in accepted.iter().chain(rejected).enumerate() {
        let name = frozen(case, "name")?;
        let document = frozen(case, "document")?;
        let request = frozen(case, "request_json")?;
        disk.write_atomic(&relative, document.as_bytes())?;
        let (mut inspection, pack) = fixture.inspection()?;
        tobkiri_wasm::verify_legacy_conversation_title_update_declaration(&pack)?;
        let mut owner = inspection.legacy_conversation_store(
            &fixture.data,
            profile.as_str(),
            original_conversation_store_directory(),
        )?;
        let snapshot = owner
            .observe_locked(inspection.allocation_budget()?, || Ok(()))?
            .context("locked title snapshot")?;
        ensure!(lock.is_file() && snapshot.as_bytes() == document.as_bytes());
        if index == 0 {
            let mut other = core.inspect_declared_artifacts(Source::new(root.path()))?;
            let failure = other
                .stage_legacy_conversation_title_update(&pack, &owner, &request)
                .await;
            ensure!(matches!(failure, Err(NativeArtifactError::Denied)));
            other.finish().await?;
        }

        let started = milliseconds_now()?;
        let proposed = inspection
            .stage_legacy_conversation_title_update(&pack, &owner, &request)
            .await;
        let ended = milliseconds_now()?;
        inspection.finish().await?;
        if index < accepted.len() {
            let proposal = proposed.with_context(|| format!("accepted case {name}"))?;
            let owner_result = LiveConversationFixture::result_text(&proposal, "owner_result")?;
            let next_document = LiveConversationFixture::result_text(&proposal, "next_document")?;
            let result: Value = serde_json::from_str(&owner_result)?;
            let timestamp = result["conversation"]["updated_at"]
                .as_u64()
                .context("original title timestamp")?;
            ensure!((started..=ended).contains(&timestamp), "{name}");
            let original_clock = case["clock_ms"][0].as_u64().context("frozen clock")?;
            for (key, bytes) in [
                ("owner_result", owner_result),
                ("next_document", next_document),
            ] {
                let expected = frozen(case, key)?;
                let before = original_clock.to_string();
                ensure!(expected.matches(&before).count() == 1);
                ensure!(
                    bytes == expected.replace(&before, &timestamp.to_string()),
                    "{name} {key}"
                );
            }
        } else {
            let (code, reason) = match name.as_str() {
                "stale_revision" => ("conflict", "conversation-title-revision-stale"),
                "unknown_target" => ("not-found", "conversation-title-target-missing"),
                "missing_parent" => ("not-found", "conversation-title-parent-missing"),
                "invalid_link" => ("invalid", "conversation-title-context-identity-invalid"),
                "self_parent" => ("invalid", "conversation-title-self-parent"),
                _ => bail!("unexpected original title rejection {name}"),
            };
            ensure!(
                matches!(
                    proposed,
                    Err(NativeArtifactError::ConversationRegistryRejected(ref error))
                        if error.code() == code
                            && error.conversation_title_update_code() == Some(reason)
                            && !error.conversation_title_update_needs_original_owner()
                ),
                "{name}: {proposed:?}"
            );
        }
        ensure!(lock.is_file() && fs::read(&path)? == document.as_bytes());
        drop(owner);
        ensure!(!lock.exists());
    }

    // The original owner would trim and relink this existing parent spelling.
    // The title proposal must decline before reading the clock or producing
    // bytes, leaving the original store and its exact fallback decision intact.
    let (case, id) = (&accepted[0], "one");
    let mut unsupported: Value = serde_json::from_str(&frozen(case, "document")?)?;
    unsupported["conversations"][id]["parent_conversation_id"] = Value::from(" other ");
    let unsupported = serde_json::to_string(&unsupported)?;
    disk.write_atomic(&relative, unsupported.as_bytes())?;
    let (mut inspection, pack) = fixture.inspection()?;
    let mut owner = inspection.legacy_conversation_store(
        &fixture.data,
        profile.as_str(),
        original_conversation_store_directory(),
    )?;
    owner.observe_locked(inspection.allocation_budget()?, || Ok(()))?;
    let proposed = inspection
        .stage_legacy_conversation_title_update(&pack, &owner, &frozen(case, "request_json")?)
        .await;
    inspection.finish().await?;
    ensure!(
        matches!(proposed, Err(NativeArtifactError::ConversationRegistryRejected(ref error))
            if error.conversation_title_update_needs_original_owner()
                && error.conversation_title_update_code() == Some("conversation-title-requires-legacy-owner")),
        "{proposed:?}"
    );
    ensure!(lock.is_file() && fs::read(&path)? == unsupported.as_bytes());
    drop(owner);
    ensure!(!lock.exists());
    Ok(())
}
