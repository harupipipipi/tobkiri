use super::*;
use crate::{failure::SourceError, legacy_publication::MAX_PUBLICATION_BYTES};
use ordered_python_compat::loads as loads_fixture;
use serde_json::Value;
use std::cell::Cell;

const TIMESTAMP: &str = "2026-12-01T12:34:56Z";
const FIXTURE: &str = include_str!("../../evidence/legacy-model-access-publication.python.v1.json");

fn observed_case() -> Value {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    fixture["cases"][0].clone()
}

fn value<'a>(case: &'a Value, field: &str) -> &'a str {
    case[field].as_str().expect("raw original fixture string")
}

#[test]
fn locked_model_access_matches_original_python_bytes_results_and_clock_order() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    assert_eq!(
        fixture["format"],
        "tobkiri.provider-model-access-publication.python.v1"
    );
    assert_eq!(fixture["network_attempts"], serde_json::json!([]));
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 22);
    let mut outcomes = [0; 3];
    for case in cases {
        let id = value(case, "id");
        assert_eq!(case["reads"], 1, "{id}");
        let clocks = Cell::new(0);
        let result = stage_model_access_publication(
            value(case, "profile"),
            value(case, "provider_instance_id"),
            value(case, "policy"),
            value(case, "expected_revision"),
            case["document"].as_str(),
            || {
                clocks.set(clocks.get() + 1);
                Ok(TIMESTAMP.into())
            },
        );
        if case["native_eligible"] == false {
            assert_eq!(result, Err(PublicationError::RequiresOwner), "{id}");
            assert_eq!(clocks.get(), 0, "{id}");
            outcomes[0] += 1;
            continue;
        }
        assert_eq!(
            clocks.get(),
            case["clock"].as_array().unwrap().len(),
            "{id}"
        );
        let outcome = &case["outcome"];
        if outcome["status"] == "ok" {
            let proposal = result.unwrap_or_else(|error| panic!("{id}: {error:?}"));
            assert_eq!(proposal.document, value(outcome, "document"), "{id}");
            assert_eq!(
                proposal.owner_result,
                value(outcome, "owner_result"),
                "{id}"
            );
            assert_eq!(case["writes"], 1, "{id}");
            outcomes[1] += 1;
        } else {
            let Err(PublicationError::Source(error)) = result else {
                panic!("{id}: expected original exception, got {result:?}")
            };
            assert_eq!(error.exception_class, value(outcome, "class"), "{id}");
            assert_eq!(error.message, value(outcome, "message"), "{id}");
            assert_eq!(
                PyValue::Array(error.args),
                loads_fixture(&outcome["args"].to_string()).unwrap(),
                "{id}"
            );
            assert_eq!(case["writes"], 0, "{id}");
            outcomes[2] += 1;
        }
    }
    assert_eq!(outcomes, [3, 9, 10]);
}

#[test]
fn mutation_rejects_revision_outside_approved_request_domain_before_clock() {
    let case = observed_case();
    for revision in ["true", "4.0", "\"4\"", "-1", "9007199254740992"] {
        assert_eq!(
            stage_model_access_publication(
                value(&case, "profile"),
                value(&case, "provider_instance_id"),
                value(&case, "policy"),
                revision,
                case["document"].as_str(),
                || panic!("clock observed for unsupported approved revision"),
            ),
            Err(PublicationError::RequiresOwner),
            "{revision}"
        );
    }
}

#[test]
fn distinguish_limit_before_mutation_from_escaped_limit_after_clock() {
    let case = observed_case();
    let invoke = |document: &str, clock: &mut dyn FnMut() -> Result<_, SourceError>| {
        stage_model_access_publication(
            value(&case, "profile"),
            value(&case, "provider_instance_id"),
            value(&case, "policy"),
            value(&case, "expected_revision"),
            Some(document),
            clock,
        )
    };
    assert_eq!(
        invoke(&" ".repeat(MAX_PUBLICATION_BYTES + 1), &mut || {
            panic!("input limit observed the clock")
        }),
        Err(PublicationError::Limit)
    );
    let mut raw: Value = serde_json::from_str(value(&case, "document")).unwrap();
    raw["escape"] = Value::String("\n".repeat(360_000));
    let raw = serde_json::to_string(&raw).unwrap();
    assert!(raw.len() < MAX_PUBLICATION_BYTES);
    let clocks = Cell::new(0);
    assert!(matches!(
        invoke(&raw, &mut || {
            clocks.set(clocks.get() + 1);
            Ok(TIMESTAMP.into())
        }),
        Err(PublicationError::Limit)
    ));
    assert_eq!(clocks.get(), 1);
}
