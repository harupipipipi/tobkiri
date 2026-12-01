//! Compare guided stop decisions with the original CPython SQLite owner.

use super::{Error, LegacyGuidanceStopRow, prepare_legacy_guidance_stop};

const ORACLE: &str = include_str!("../fixtures/legacy-guidance-stop-oracle.json");

#[test]
fn agrees_with_the_original_owner_on_chains_replays_and_refusals() {
    let cases: serde_json::Value = serde_json::from_str(ORACLE).unwrap();
    for case in cases.as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let profile = case["profile"].as_str().unwrap();
        let root_turn_id = case["root_turn_id"].as_str().unwrap();
        let expected_active_turn_id = case["expected_active_turn_id"].as_str();
        let rows: Vec<LegacyGuidanceStopRow<'_>> = case["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| LegacyGuidanceStopRow {
                turn_id: row["turn_id"].as_str().unwrap(),
                request_id: row["request_id"].as_str().unwrap(),
                body: row["body"].as_str().unwrap(),
            })
            .collect();
        let clock_values: Vec<i64> = case["clock"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_i64().unwrap())
            .collect();
        let mut clock_reads = 0;
        let actual = prepare_legacy_guidance_stop(
            profile,
            root_turn_id,
            expected_active_turn_id,
            &rows,
            &mut || {
                let value = *clock_values
                    .get(clock_reads)
                    .expect("unexpected guided-stop clock sample");
                clock_reads += 1;
                Ok(value)
            },
        );
        assert_eq!(clock_reads, clock_values.len(), "unused clock in {name}");

        if let Some(error) = case["error"].as_str() {
            let expected = match error {
                "conflict" => Error::Conflict,
                "not-found" => Error::NotFound,
                "invalid-record" => Error::InvalidRecord,
                "revoked" => Error::Revoked,
                "requires-legacy-codec" => Error::RequiresLegacyCodec,
                _ => panic!("invalid oracle error for {name}: {error}"),
            };
            assert_eq!(actual.unwrap_err(), expected, "{name}");
            continue;
        }

        match (case["outcome"].is_null(), actual.unwrap()) {
            (true, None) => {}
            (false, Some(plan)) => {
                let expected = &case["outcome"];
                assert_eq!(
                    plan.active_turn_id.as_deref(),
                    expected["active_turn_id"].as_str(),
                    "{name} active child",
                );
                assert_eq!(
                    plan.cancelled_guidance,
                    expected["cancelled_guidance"].as_u64().unwrap(),
                    "{name} cancellation count",
                );
                let expected_replacements = expected["replacements"].as_array().unwrap();
                assert_eq!(
                    plan.replacements.len(),
                    expected_replacements.len(),
                    "{name} replacement count",
                );
                for (replacement, expected) in plan.replacements.iter().zip(expected_replacements) {
                    assert_eq!(
                        replacement.turn_id,
                        expected["turn_id"].as_str().unwrap(),
                        "{name} replacement order",
                    );
                    assert_eq!(
                        replacement.updated_at,
                        expected["updated_at"].as_i64().unwrap(),
                        "{name} replacement timestamp",
                    );
                    assert_eq!(
                        replacement.body.as_slice(),
                        expected["body"].as_str().unwrap().as_bytes(),
                        "{name} exact persisted owner row",
                    );
                }
            }
            _ => panic!("{name}: Rust decision differs from the original owner"),
        }
    }
}
