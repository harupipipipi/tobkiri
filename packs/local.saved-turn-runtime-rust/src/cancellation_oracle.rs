//! Compare cancellation decisions with the original CPython SQLite owner.

use super::{Error, LegacySavedTurnCancellation, Transition};

const ORACLE: &str = include_str!("../fixtures/legacy-cancellation-oracle.json");

#[test]
fn agrees_with_the_original_owner_on_transitions_replays_and_refusals() {
    let cases: serde_json::Value = serde_json::from_str(ORACLE).unwrap();
    for case in cases.as_array().unwrap() {
        let text = |key: &str| case[key].as_str().unwrap();
        let name = text("name");
        let action = match text("action") {
            "request" => LegacySavedTurnCancellation::Request,
            "confirm" => LegacySavedTurnCancellation::Confirm,
            _ => panic!("invalid cancellation action: {name}"),
        };
        let mut clock = case["clock"].as_array().unwrap().iter();
        let before = text("before");
        let output = action.prepare(
            text("profile_id"),
            text("turn_id"),
            text("request_id"),
            before.as_bytes(),
            &mut || {
                Ok(clock
                    .next()
                    .expect("unexpected clock sample")
                    .as_i64()
                    .unwrap())
            },
        );
        assert!(clock.next().is_none(), "unused clock sample in {name}");
        match case["error"].as_str() {
            Some(error) => {
                let expected = match error {
                    "conflict" => Error::Conflict,
                    "revoked" => Error::Revoked,
                    "invalid-record" => Error::InvalidRecord,
                    _ => panic!("invalid cancellation error: {name}"),
                };
                assert_eq!(output.unwrap_err(), expected, "{name}");
            }
            None => match output.unwrap() {
                Transition::Replay => assert_eq!(before, text("after"), "{name}"),
                Transition::Commit { updated_at, body } => {
                    assert_eq!(body, text("after").as_bytes(), "{name}");
                    assert_eq!(Some(updated_at), case["clock"][0].as_i64(), "{name}");
                }
            },
        }
    }
}
