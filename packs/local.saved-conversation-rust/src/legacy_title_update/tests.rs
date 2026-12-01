use super::{TitleUpdateError, propose};
use serde_json::{Value, json};

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../../fixtures/legacy-title-update-oracle.json"
    ))
    .unwrap()
}

#[test]
fn title_proposals_match_original_owner_response_and_published_bytes() {
    let oracle = oracle();
    for case in oracle["accepted"].as_array().unwrap() {
        let mut clocks = case["clock_ms"].as_array().unwrap().iter();
        let reply = propose(
            oracle["profile"].as_str().unwrap(),
            case["document"].as_str().unwrap(),
            case["request_json"].as_str().unwrap(),
            || {
                Ok(clocks
                    .next()
                    .expect("unexpected clock read")
                    .as_i64()
                    .unwrap())
            },
        )
        .unwrap_or_else(|error| panic!("{}: {error:?}", case["name"]));
        assert!(clocks.next().is_none(), "{}: clock reads", case["name"]);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            reply["owner_result"], case["owner_result"],
            "{}",
            case["name"]
        );
        assert_eq!(
            reply["next_document"], case["next_document"],
            "{}",
            case["name"]
        );
    }
}

#[test]
fn stale_or_invalid_context_never_produces_a_proposal_or_reads_the_clock() {
    let oracle = oracle();
    for case in oracle["rejected"].as_array().unwrap() {
        assert!(case["clock_ms"].as_array().unwrap().is_empty());
        let expected = match case["name"].as_str().unwrap() {
            "stale_revision" => TitleUpdateError::Conflict,
            "unknown_target" => TitleUpdateError::TargetNotFound,
            "missing_parent" => TitleUpdateError::ParentNotFound,
            "invalid_link" => TitleUpdateError::ContextIdentity,
            "self_parent" => TitleUpdateError::SelfParent,
            name => panic!("unknown oracle rejection: {name}"),
        };
        assert_eq!(
            propose(
                "defaults",
                case["document"].as_str().unwrap(),
                case["request_json"].as_str().unwrap(),
                || panic!("clock on rejection")
            ),
            Err(expected),
            "{}: {}",
            case["name"],
            case["python_message"],
        );
    }
}

#[test]
fn rejects_other_mutations_and_nonexact_request_revisions_before_evaluation() {
    let oracle = oracle();
    let case = &oracle["accepted"][0];
    let request = case["request"].clone();
    let mut invalid = Vec::new();
    for revision in [json!(0), json!(-1), json!(true), json!(2.0), json!("2")] {
        let mut candidate = request.clone();
        candidate["expected_conversation_revision"] = revision;
        invalid.push(candidate);
    }
    for patch in [
        json!({}),
        json!({"title": "x", "model_reference": "other"}),
        json!({"is_archived": true}),
    ] {
        let mut candidate = request.clone();
        candidate["patch"] = patch;
        invalid.push(candidate);
    }
    let mut candidate = request.clone();
    candidate["approved"] = json!(true);
    invalid.push(candidate);
    for candidate in invalid {
        assert_eq!(
            propose(
                "defaults",
                case["document"].as_str().unwrap(),
                &candidate.to_string(),
                || panic!("clock on invalid request")
            ),
            Err(TitleUpdateError::Invalid)
        );
    }
}

#[test]
fn refuses_foreign_profiles_unsupported_codec_and_original_relinking() {
    let oracle = oracle();
    let case = &oracle["accepted"][0];
    let document = case["document"].as_str().unwrap();
    let request = case["request"].to_string();
    assert_eq!(
        propose("other", document, &request, || panic!(
            "clock on foreign profile"
        )),
        Err(TitleUpdateError::Profile)
    );
    let unsupported = request.replace("会話 🌱", "\\ud800");
    assert_eq!(
        propose("defaults", document, &unsupported, || panic!(
            "clock on unsupported codec"
        )),
        Err(TitleUpdateError::Compatibility)
    );
    let mut state: Value = serde_json::from_str(document).unwrap();
    state["conversations"]["one"]["parent_conversation_id"] = json!(" other ");
    assert_eq!(
        propose("defaults", &state.to_string(), &request, || panic!(
            "clock on relink"
        )),
        Err(TitleUpdateError::Compatibility)
    );
}

#[test]
fn propagates_clock_failure_and_enforces_complete_envelope_bound() {
    let oracle = oracle();
    let case = &oracle["accepted"][0];
    let document = case["document"].as_str().unwrap();
    assert_eq!(
        propose("defaults", document, &case["request"].to_string(), || Err(
            TitleUpdateError::Resource
        )),
        Err(TitleUpdateError::Resource)
    );
    let mut request = case["request"].clone();
    request["patch"]["title"] = json!("x".repeat(600_000));
    assert_eq!(
        propose("defaults", document, &request.to_string(), || Ok(1)),
        Err(TitleUpdateError::Limit)
    );
    assert_eq!(
        propose("defaults", document, &"x".repeat(1_048_577), || panic!(
            "clock on size rejection"
        )),
        Err(TitleUpdateError::Limit)
    );
}

#[test]
fn context_source_failures_keep_the_original_distinctions_before_the_clock() {
    let oracle = oracle();
    let case = oracle["accepted"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "linked_target")
        .unwrap();
    for (field, value, expected) in [
        ("version", "other", TitleUpdateError::ContextLink),
        ("slot", "../bad", TitleUpdateError::ContextIdentity),
        (
            "parent_conversation_id",
            "one",
            TitleUpdateError::ContextParent,
        ),
    ] {
        let mut state: Value = serde_json::from_str(case["document"].as_str().unwrap()).unwrap();
        state["conversations"]["one"]["context_link"][field] = json!(value);
        assert_eq!(
            propose(
                "defaults",
                &state.to_string(),
                case["request_json"].as_str().unwrap(),
                || panic!("clock on invalid context")
            ),
            Err(expected)
        );
    }
}
