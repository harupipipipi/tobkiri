use super::*;
use sha2::{Digest as _, Sha256};
use std::{fs, path::Path};

const FIXTURE: &[u8] = include_bytes!("../../evidence/model-access-effect-python.json");
const FIXTURE_SHA256: &str = "eb94884de4533b1405ed2c0ce42ccd6ffc8780b5199b77913a0d7f6ccd3c3744";

#[test]
fn original_model_access_effect_observations_preserve_exact_frozen_data() {
    assert_eq!(format!("{:x}", Sha256::digest(FIXTURE)), FIXTURE_SHA256);
    let fixture: serde_json::Value = serde_json::from_slice(FIXTURE).unwrap();
    assert_eq!(fixture["format"], "tobkiri.model-access-effect.python.v1");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sources = fixture["sources"].as_object().unwrap();
    assert_eq!(sources.len(), 7);
    for (path, digest) in sources {
        assert_eq!(
            format!("{:x}", Sha256::digest(fs::read(root.join(path)).unwrap())),
            digest.as_str().unwrap(),
            "original source changed: {path}",
        );
    }
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 35);
    let mut successes = 0;
    let mut canonical_failures = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let parse = |field: &str| {
            tobkiri_canon::parse(
                &serde_json::to_vec(&case[field]).unwrap(),
                Variant::LegacyFloat,
            )
            .unwrap()
        };
        let request = parse("request");
        let plan = parse("plan");
        let actual = model_access_execute_payload(&request, &plan);
        match case["outcome"]["status"].as_str().unwrap() {
            "ok" => {
                let actual = actual.unwrap_or_else(|error| panic!("{name}: {error}"));
                assert!(std::ptr::eq(actual.request, &request), "{name}");
                assert!(std::ptr::eq(actual.plan, &plan), "{name}");
                assert_eq!(
                    case["outcome"]["value"]["request"], case["request"],
                    "{name}"
                );
                assert_eq!(case["outcome"]["value"]["plan"], case["plan"], "{name}");
                successes += 1;
            }
            "error" if case["outcome"]["class"] == "CanonicalizationError" => {
                // Core's existing strict canonical error is retained separately;
                // this helper does not translate Python's parser diagnostics.
                assert!(
                    matches!(actual, Err(ModelAccessEffectError::Canonical(_))),
                    "{name}: {actual:?}"
                );
                canonical_failures += 1;
            }
            "error" => {
                assert_eq!(case["outcome"]["class"], "ValueError", "{name}");
                let error = actual.expect_err(name);
                assert!(
                    matches!(error, ModelAccessEffectError::InvalidPlan),
                    "{name}: {error}"
                );
                assert_eq!(error.to_string(), case["outcome"]["message"], "{name}");
            }
            other => panic!("unknown outcome {other}"),
        }
    }
    assert_eq!(successes, 7);
    assert_eq!(canonical_failures, 2);
}

#[test]
fn nonobject_model_access_effect_inputs_never_make_a_payload() {
    for value in [
        CanonValue::Null,
        CanonValue::Bool(true),
        CanonValue::Arr(vec![]),
    ] {
        assert!(matches!(
            model_access_execute_payload(&value, &value),
            Err(ModelAccessEffectError::InvalidPlan)
        ));
    }
}
