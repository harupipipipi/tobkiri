use super::{SettingsViewError, project};
use ordered_python_compat::{PyValue, loads};

const PRESENTATION: &str = include_str!("../../local.application-presentation-rust/data/ui.json");

fn parse_output(output: &str) -> PyValue {
    loads(output).expect("projection emits finite ordered JSON")
}

fn settings_values(output: &PyValue) -> &PyValue {
    output
        .get("values")
        .expect("Settings response contains values")
}

#[test]
fn missing_document_keeps_empty_defaults_and_original_sections() {
    let response = parse_output(&project(false, None, PRESENTATION).unwrap());
    let source = loads(PRESENTATION).unwrap();

    assert_eq!(response.get("sections"), source.get("sections"));
    assert_eq!(
        settings_values(&response)
            .get("general")
            .and_then(|value| value.get("language")),
        Some(&PyValue::String("ja".into()))
    );
    assert_eq!(
        response.get("document_revision"),
        Some(&PyValue::Int("0".into()))
    );
}

#[test]
fn public_values_keep_python_duplicate_and_float_semantics_without_private_leaks() {
    let document = r#"{
      "general": {
        "language": "ja",
        "\u006canguage": "en",
        "private_note": "PRIVATE_VALUE_SENTINEL",
        "legacy_private": "\ud800"
      },
      "computer_use_haze": {"opacity": 0.625, "unused": NaN},
      "apis": {"api_keys": ["CREDENTIAL_SENTINEL"]},
      "external_output": {
        "output_provider": "discord",
        "external_tokens": ["EXTERNAL_TOKEN_SENTINEL"]
      },
      "unknown_namespace": {"private": "UNKNOWN_VALUE_SENTINEL"},
      "_settings_revision": 3,
      "\u005fsettings_revision": 7
    }"#;
    let response = parse_output(&project(false, Some(document), PRESENTATION).unwrap());
    let values = settings_values(&response);

    assert_eq!(
        values
            .get("general")
            .and_then(|value| value.get("language")),
        Some(&PyValue::String("en".into()))
    );
    assert_eq!(
        values
            .get("computer_use_haze")
            .and_then(|value| value.get("opacity")),
        Some(&PyValue::Float(0.625))
    );
    assert_eq!(
        values
            .get("external_output")
            .and_then(|value| value.get("output_provider")),
        Some(&PyValue::String("discord".into()))
    );
    assert_eq!(values.get("apis"), Some(&PyValue::Object(Vec::new())));
    assert_eq!(values.get("unknown_namespace"), None);
    assert!(
        values
            .get("general")
            .and_then(|value| value.get("private_note"))
            .is_none()
    );
    assert!(
        values
            .get("external_output")
            .and_then(|value| value.get("external_tokens"))
            .is_none()
    );
    assert_eq!(
        response.get("document_revision"),
        Some(&PyValue::Int("7".into()))
    );
    let encoded = ordered_python_compat::dumps(&response).unwrap();
    assert!(!encoded.contains("PRIVATE_VALUE_SENTINEL"));
    assert!(!encoded.contains("CREDENTIAL_SENTINEL"));
    assert!(!encoded.contains("EXTERNAL_TOKEN_SENTINEL"));
    assert!(!encoded.contains("UNKNOWN_VALUE_SENTINEL"));
}

#[test]
fn full_catalog_keeps_the_original_catalog_envelope_and_settings_projection() {
    let response = parse_output(&project(true, None, PRESENTATION).unwrap());
    let presentation = loads(PRESENTATION).unwrap();
    let definitions = presentation.get("definitions").unwrap();
    let sidebar = response.get("sidebar").unwrap();
    let expected_items = definitions
        .get("sidebar_primary_items")
        .unwrap()
        .as_array()
        .unwrap()
        .len()
        + definitions
            .get("sidebar_system_items")
            .unwrap()
            .as_array()
            .unwrap()
            .len();

    assert_eq!(
        response.get("app").and_then(|app| app.get("name")),
        Some(&PyValue::String("Tobkiri".into()))
    );
    assert_eq!(response.get("shell"), definitions.get("shell"));
    assert_eq!(
        response
            .get("chat_rendering")
            .and_then(|value| value.get("renderers")),
        definitions.get("chat_renderers")
    );
    assert_eq!(
        sidebar
            .get("items")
            .and_then(PyValue::as_array)
            .map(<[_]>::len),
        Some(expected_items)
    );
    assert!(response.get("settings").is_some());
}

#[test]
fn invalid_revision_and_corrupt_primary_are_reported_without_backup_recovery() {
    assert_eq!(
        project(false, Some(r#"{"_settings_revision":true}"#), PRESENTATION),
        Err(SettingsViewError::Invalid(
            "saved settings document revision is invalid"
        ))
    );
    assert_eq!(
        project(false, Some("{broken"), PRESENTATION),
        Err(SettingsViewError::Invalid(
            "frontend settings snapshot is corrupt"
        ))
    );
}

#[test]
fn oversized_owner_document_and_presentation_are_bounded() {
    let oversized_document = " ".repeat(1024 * 1024 + 1);
    let oversized_presentation = " ".repeat(1024 * 1024 + 1);
    assert_eq!(
        project(false, Some(&oversized_document), PRESENTATION),
        Err(SettingsViewError::LimitExceeded)
    );
    assert_eq!(
        project(false, None, &oversized_presentation),
        Err(SettingsViewError::LimitExceeded)
    );
}
