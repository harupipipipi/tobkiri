//! Durable cancellation intent and confirmation transitions for saved turns.

use super::{
    Error, ObjectFields, Result, Transition, append_event, check_structure_bound, commit,
    exact_u64, integer, load_record, object, string,
};
use ordered_python_compat::PyValue;

/// Select which durable cancellation transition to prepare for a saved turn.
///
/// Confirmation records only the Host's verified-drain outcome. The caller
/// must keep the drain check in its trusted cancellation path; this value does
/// not carry or create evidence that a worker stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacySavedTurnCancellation {
    /// Persist a request to cancel without claiming that execution stopped.
    Request,
    /// Persist cancellation after the trusted Host verified the execution drain.
    Confirm,
}

impl LegacySavedTurnCancellation {
    /// Prepare the original saved-turn cancellation transition for one indexed
    /// row from the current Profile.
    ///
    /// The owner must apply a returned commit under the same write lock used to
    /// read `body`. Replays do not rewrite the row or sample the clock. A
    /// confirmation is safe only when called by the existing Host path after
    /// it has independently verified the worker drain.
    pub fn prepare(
        self,
        profile: &str,
        turn_id: &str,
        request_id: &str,
        body: &[u8],
        clock: &mut impl FnMut() -> Result<i64>,
    ) -> Result<Transition> {
        let turn = load_record(profile, turn_id, request_id, body)?;
        if !request_id.starts_with("saved-turn.") || turn.get("input_digest").is_none() {
            return Err(Error::Revoked);
        }
        self.prepare_indexed(turn, clock)
    }

    pub(super) fn prepare_indexed(
        self,
        mut turn: PyValue,
        clock: &mut impl FnMut() -> Result<i64>,
    ) -> Result<Transition> {
        let status = turn.string("status").ok_or(Error::InvalidRecord)?;
        if status == "cancelled" && self == Self::Confirm {
            return Ok(Transition::Replay);
        }
        if matches!(status, "completed" | "failed" | "cancelled") {
            return Err(Error::Conflict);
        }
        let requested = turn
            .array("events")
            .ok_or(Error::InvalidRecord)?
            .iter()
            .any(|event| event.string("name") == Some("turn.cancellation_requested"));
        let (name, phase) = match self {
            Self::Request if requested => return Ok(Transition::Replay),
            Self::Request => (
                "turn.cancellation_requested",
                "nested_cancellation_requested",
            ),
            Self::Confirm if !requested => return Err(Error::Conflict),
            Self::Confirm => ("turn.cancelled", "nested_cancellation_confirmed"),
        };
        let revision = next_revision(&turn)?;
        let updated_at = clock()?;
        let event_at = clock()?;
        if self == Self::Confirm {
            turn.set("status", string("cancelled"))?;
        }
        turn.set("revision", integer(revision))?;
        turn.set("updated_at", integer(updated_at))?;
        append_event(
            &mut turn,
            name,
            event_at,
            object([("phase", string(phase))]),
        )?;
        commit_checked(&turn, updated_at)
    }
}

pub(super) fn next_revision(turn: &PyValue) -> Result<u64> {
    turn.get("revision")
        .and_then(exact_u64)
        .and_then(|revision| revision.checked_add(1))
        .ok_or(Error::RequiresLegacyCodec)
}

pub(super) fn commit_checked(turn: &PyValue, updated_at: i64) -> Result<Transition> {
    let transition = commit(turn, updated_at)?;
    if let Transition::Commit { body, .. } = &transition {
        check_structure_bound(body)?;
    }
    Ok(transition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordered_python_compat::loads;

    const PROFILE: &str = "defaults";
    const OTHER_PROFILE: &str = "other";
    const TURN: &str = "turn-1";
    const CONVERSATION: &str = "conversation-1";
    const REQUEST_ID: &str = "saved-turn.fixture";
    const INPUT_DIGEST: &str =
        "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const QUEUED_EVENT: &str = r#"{"sequence":0,"name":"turn.queued","at":10,"details":{}}"#;
    const REQUEST_EVENT: &str = r#"{"sequence":1,"name":"turn.cancellation_requested","at":20,"details":{"phase":"nested_cancellation_requested"}}"#;

    fn record(status: &str, revision: &str, events: &str) -> String {
        format!(
            concat!(
                r#"{{"id":"{}","request_id":"{}","profile_id":"{}","#,
                r#""conversation_id":"{}","conversation_revision":7,"#,
                r#""status":"{}","revision":{},"created_at":10,"updated_at":20,"#,
                r#""guidance":[],"handoff":null,"result_reference":null,"error":null,"events":[{}],"#,
                r#""input_digest":"{}","opaque":{{"note":"preserved","value":12345678901234567890}}}}"#,
            ),
            TURN, REQUEST_ID, PROFILE, CONVERSATION, status, revision, events, INPUT_DIGEST,
        )
    }

    fn apply(operation: LegacySavedTurnCancellation, body: &str) -> (Result<Transition>, usize) {
        let mut calls = 0;
        let result = operation.prepare(PROFILE, TURN, REQUEST_ID, body.as_bytes(), &mut || {
            calls += 1;
            Ok(100 + calls as i64)
        });
        (result, calls)
    }

    fn committed_body(result: Transition) -> (i64, Vec<u8>) {
        let Transition::Commit { updated_at, body } = result else {
            panic!("expected a cancellation commit");
        };
        (updated_at, body)
    }

    fn value(body: &[u8]) -> PyValue {
        loads(std::str::from_utf8(body).unwrap()).unwrap()
    }

    #[test]
    fn request_matches_original_running_and_waiting_transitions() {
        for status in ["queued", "running", "waiting"] {
            let body = record(status, "7", QUEUED_EVENT);
            let (result, calls) = apply(LegacySavedTurnCancellation::Request, &body);
            let (updated_at, body) = committed_body(result.unwrap());
            assert_eq!(calls, 2);
            assert_eq!(updated_at, 101);

            let turn = value(&body);
            assert_eq!(turn.get("status").and_then(PyValue::as_str), Some(status));
            assert_eq!(turn.get("revision"), Some(&integer(8)));
            assert_eq!(turn.get("updated_at"), Some(&integer(101)));
            assert_eq!(
                turn.get("opaque"),
                Some(&object([
                    ("note", string("preserved")),
                    ("value", integer(12_345_678_901_234_567_890_u64)),
                ]))
            );
            let events_offset = body
                .windows(b"\"events\"".len())
                .position(|window| window == b"\"events\"")
                .unwrap();
            let input_digest_offset = body
                .windows(b"\"input_digest\"".len())
                .position(|window| window == b"\"input_digest\"")
                .unwrap();
            let opaque_offset = body
                .windows(b"\"opaque\"".len())
                .position(|window| window == b"\"opaque\"")
                .unwrap();
            assert!(events_offset < input_digest_offset && input_digest_offset < opaque_offset);
            let events = turn.get("events").and_then(PyValue::as_array).unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].get("sequence"), Some(&integer(1)));
            assert_eq!(
                events[1].string("name"),
                Some("turn.cancellation_requested")
            );
            assert_eq!(events[1].get("at"), Some(&integer(102)));
            assert_eq!(
                events[1].get("details"),
                Some(&object([(
                    "phase",
                    string("nested_cancellation_requested"),
                )]))
            );
        }
    }

    #[test]
    fn repeated_request_replays_without_clock_or_row_rewrite() {
        let body = record("running", "8", &format!("{QUEUED_EVENT},{REQUEST_EVENT}"));
        let (result, calls) = apply(LegacySavedTurnCancellation::Request, &body);
        assert!(matches!(result, Ok(Transition::Replay)));
        assert_eq!(calls, 0);

        // The original owner treats the event name as its idempotency marker;
        // other event fields remain opaque to this transition.
        let opaque_request =
            r#"{"sequence":99,"name":"turn.cancellation_requested","unexpected":true}"#;
        let body = record("waiting", "8", opaque_request);
        let (result, calls) = apply(LegacySavedTurnCancellation::Request, &body);
        assert!(matches!(result, Ok(Transition::Replay)));
        assert_eq!(calls, 0);
    }

    #[test]
    fn request_rejects_terminal_rows_before_replay_checks() {
        for status in ["completed", "failed", "cancelled"] {
            let body = record(status, "8", REQUEST_EVENT);
            let (result, calls) = apply(LegacySavedTurnCancellation::Request, &body);
            assert_eq!(result.unwrap_err(), Error::Conflict, "{status}");
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn confirm_requires_request_and_commits_only_nonterminal_rows() {
        for status in ["queued", "running", "waiting"] {
            let body = record(status, "8", &format!("{QUEUED_EVENT},{REQUEST_EVENT}"));
            let (result, calls) = apply(LegacySavedTurnCancellation::Confirm, &body);
            let (updated_at, body) = committed_body(result.unwrap());
            assert_eq!(calls, 2);
            assert_eq!(updated_at, 101);

            let turn = value(&body);
            assert_eq!(
                turn.get("status").and_then(PyValue::as_str),
                Some("cancelled")
            );
            assert_eq!(turn.get("revision"), Some(&integer(9)));
            assert_eq!(turn.get("updated_at"), Some(&integer(101)));
            let events = turn.get("events").and_then(PyValue::as_array).unwrap();
            assert_eq!(events.len(), 3);
            assert_eq!(events[2].get("sequence"), Some(&integer(2)));
            assert_eq!(events[2].string("name"), Some("turn.cancelled"));
            assert_eq!(events[2].get("at"), Some(&integer(102)));
            assert_eq!(
                events[2].get("details"),
                Some(&object([(
                    "phase",
                    string("nested_cancellation_confirmed"),
                )]))
            );
        }

        let missing_intent = record("running", "8", QUEUED_EVENT);
        let (result, calls) = apply(LegacySavedTurnCancellation::Confirm, &missing_intent);
        assert_eq!(result.unwrap_err(), Error::Conflict);
        assert_eq!(calls, 0);

        for status in ["completed", "failed"] {
            let body = record(status, "8", &format!("{QUEUED_EVENT},{REQUEST_EVENT}"));
            let (result, calls) = apply(LegacySavedTurnCancellation::Confirm, &body);
            assert_eq!(result.unwrap_err(), Error::Conflict, "{status}");
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn confirmed_cancellation_replays_without_a_clock() {
        let body = record("cancelled", "9", QUEUED_EVENT);
        let (result, calls) = apply(LegacySavedTurnCancellation::Confirm, &body);
        assert!(matches!(result, Ok(Transition::Replay)));
        assert_eq!(calls, 0);
    }

    #[test]
    fn requires_the_current_profile_and_saved_input_identity() {
        let body = record("running", "8", QUEUED_EVENT);
        let wrong_profile = LegacySavedTurnCancellation::Request.prepare(
            OTHER_PROFILE,
            TURN,
            REQUEST_ID,
            body.as_bytes(),
            &mut || panic!("wrong Profile must not sample the clock"),
        );
        assert_eq!(wrong_profile.unwrap_err(), Error::InvalidRecord);

        let ordinary_id = body.replace(REQUEST_ID, "ordinary-request");
        let rejected = LegacySavedTurnCancellation::Request.prepare(
            PROFILE,
            TURN,
            "ordinary-request",
            ordinary_id.as_bytes(),
            &mut || panic!("an ordinary turn must not sample the clock"),
        );
        assert_eq!(rejected.unwrap_err(), Error::Revoked);

        let no_digest = body.replace(&format!(r#","input_digest":"{INPUT_DIGEST}""#), "");
        let rejected = LegacySavedTurnCancellation::Request.prepare(
            PROFILE,
            TURN,
            REQUEST_ID,
            no_digest.as_bytes(),
            &mut || panic!("a turn without saved input must not sample the clock"),
        );
        assert_eq!(rejected.unwrap_err(), Error::Revoked);
    }

    #[test]
    fn revision_overflow_uses_legacy_codec_without_sampling_clock() {
        let body = record("running", &u64::MAX.to_string(), QUEUED_EVENT);
        let result = LegacySavedTurnCancellation::Request.prepare(
            PROFILE,
            TURN,
            REQUEST_ID,
            body.as_bytes(),
            &mut || panic!("unrepresentable revision must not sample the clock"),
        );
        assert_eq!(result.unwrap_err(), Error::RequiresLegacyCodec);
    }
}
