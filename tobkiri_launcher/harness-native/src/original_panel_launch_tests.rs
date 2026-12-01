use super::*;
use crate::original_authority::definitions::tests::with_setup_source;
use serde_json::{Value, json};

fn fixture(epoch: Option<Value>, budget: &Arc<dyn AllocationBudget>) -> OriginalActiveProfile {
    let parse = |value: &Value| {
        CoreValue::parse_guest(&serde_json::to_vec(value).unwrap(), budget).unwrap()
    };
    let mut identity = json!({
        "profile_id": "defaults",
        "profile_revision": "revision-a",
        "activation_id": "activation:a",
        "plan_digest": "plan-a",
    });
    if let Some(epoch) = epoch {
        identity["security_epoch"] = epoch;
    }
    OriginalActiveProfile {
        identity: parse(&identity),
        profile: parse(&json!({"profile_id": "defaults"})),
        lock: parse(&json!({})),
        plan: parse(&json!({"catalog_revision": "catalog-a"})),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn panel_capture_matches_the_entire_admitted_launch_identity() {
    with_setup_source(|_, _, _, budget| {
        let active = fixture(Some(json!(7)), budget);
        let expected = [
            "defaults",
            "revision-a",
            "activation:a",
            "plan-a",
            "catalog-a",
        ];
        let bind = |[profile, revision, activation, plan, catalog]: [&str; 5]| {
            active.panel_auth_binding(profile, revision, activation, plan, catalog)
        };
        let bound = bind(expected).unwrap();
        assert_eq!(bound.security_epoch(), 7);
        for field in 0..expected.len() {
            let mut different = expected;
            different[field] = "stale";
            assert!(bind(different).is_err(), "field {field}");
        }
    });
}

#[tokio::test(flavor = "current_thread")]
async fn panel_capture_requires_a_positive_observed_authority_epoch() {
    with_setup_source(|_, _, _, budget| {
        for invalid in [None, Some(json!(0)), Some(json!(-1)), Some(json!("7"))] {
            let active = fixture(invalid, budget);
            assert!(
                active
                    .panel_auth_binding(
                        "defaults",
                        "revision-a",
                        "activation:a",
                        "plan-a",
                        "catalog-a"
                    )
                    .is_err()
            );
        }
    });
}
