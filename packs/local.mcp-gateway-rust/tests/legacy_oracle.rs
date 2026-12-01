use serde_json::Value;
use tobkiri_pack_mcp_gateway_rust::{prepare_call, project_result};

#[test]
fn gateway_matches_the_original_request_and_public_result() {
    let frozen: Value = serde_json::from_str(include_str!("legacy-cases.json")).unwrap();
    assert_eq!(frozen["format"], "tobkiri.mcp-gateway-python-oracle/1");
    for case in frozen["cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let actual = match case["operation"].as_str().unwrap() {
            "prepare-call" => prepare_call(input),
            "project-result" => project_result(input),
            _ => panic!("unknown MCP gateway operation"),
        };
        assert_eq!(
            actual.as_deref().ok(),
            case["expected"].as_str(),
            "{}: {actual:?}",
            case["name"]
        );
    }
}
