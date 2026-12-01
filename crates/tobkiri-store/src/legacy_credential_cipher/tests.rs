use super::*;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use sha2::Digest;

fn original_fixture() -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/legacy-credential-cipher.python.v1.json"
    ))
    .unwrap();
    assert_eq!(
        fixture["format"],
        "tobkiri.legacy-credential-cipher.python.v1"
    );
    fixture
}

fn bytes(value: &Value) -> Vec<u8> {
    STANDARD.decode(value.as_str().unwrap()).unwrap()
}

#[test]
fn legacy_python_base64_matches_original_carrier_framing() {
    let fixture = original_fixture();
    for case in fixture["base64"].as_array().unwrap() {
        let actual = python_urlsafe_decode(&bytes(&case["input_b64"]));
        if case["decoded_b64"].is_null() {
            assert!(actual.is_none(), "input {}", case["input_b64"]);
        } else {
            assert_eq!(actual.unwrap().as_slice(), bytes(&case["decoded_b64"]));
        }
    }
}

#[test]
fn legacy_credential_cipher_lends_only_authenticated_python_plaintext() {
    let fixture = original_fixture();
    for (label, case) in fixture["tokens"].as_object().unwrap() {
        let key = bytes(&case["key_input_b64"]);
        if label == "truncated-key" {
            assert!(matches!(
                LegacyCredentialCipher::from_existing_key(&key),
                Err(LegacyCredentialCipherError::InvalidKey)
            ));
            continue;
        }
        let cipher = LegacyCredentialCipher::from_existing_key(&key).unwrap();
        let token = bytes(&case["token_input_b64"]);
        if case["plaintext_b64"].is_null() {
            assert_eq!(
                cipher.with_material(&token, |_| panic!("invalid synthetic token: {label}")),
                Err(LegacyCredentialCipherError::InvalidToken),
                "{label}"
            );
        } else {
            cipher
                .with_material(&token, |plain| {
                    assert_eq!(plain, bytes(&case["plaintext_b64"]), "{label}");
                })
                .unwrap();
        }
    }
}

#[test]
fn legacy_credential_metadata_matches_the_original_host_record_mac() {
    use LegacyCredentialCipherError::InvalidRecord;
    let fixture = original_fixture();
    let record = &fixture["record_mac"];
    let cipher =
        LegacyCredentialCipher::from_existing_key(&bytes(&record["key_input_b64"])).unwrap();
    let mut unsigned = bytes(&record["unsigned_b64"]);
    assert_eq!(
        hex::encode(Sha256::digest(&unsigned)),
        record["unsigned_sha256"]
    );
    let mac = record["mac"].as_str().unwrap();
    assert_eq!(cipher.verify_record(&unsigned, mac.as_bytes()), Ok(()));
    assert_eq!(
        cipher.verify_record(&unsigned, mac.to_ascii_uppercase().as_bytes()),
        Err(InvalidRecord)
    );
    unsigned[1] ^= 1;
    assert_eq!(
        cipher.verify_record(&unsigned, mac.as_bytes()),
        Err(InvalidRecord)
    );
}

#[test]
fn persisted_credential_fields_reencode_exactly_before_the_original_mac_check() {
    use LegacyCredentialCipherError::InvalidRecord;
    let fixture = original_fixture();
    let case = &fixture["record_mac"];
    let persisted = bytes(&case["stored_b64"]);
    let document = tobkiri_canon::parse(&persisted, Variant::LegacyFloat).unwrap();
    let prepared = PreparedLegacyCredentialRecord::prepare(document.clone()).unwrap();
    assert_eq!(prepared.mac_input.as_slice(), bytes(&case["unsigned_b64"]));
    let cipher = LegacyCredentialCipher::from_existing_key(&bytes(&case["key_input_b64"])).unwrap();
    let verified = prepared.authenticate(&cipher).unwrap();
    assert_eq!(
        tobkiri_canon::encode(&verified, Variant::LegacyFloat).unwrap(),
        bytes(&case["unsigned_b64"])
    );

    let CanonValue::Obj(mut fields) = document else {
        panic!("persisted credential fixture must be an object");
    };
    fields.insert("key_version".into(), CanonValue::Float(1.0));
    assert_eq!(
        cipher.authenticate_stored_record(CanonValue::Obj(fields.clone())),
        Err(InvalidRecord)
    );
    fields.insert("key_version".into(), CanonValue::Float(f64::INFINITY));
    assert_eq!(
        cipher.authenticate_stored_record(CanonValue::Obj(fields)),
        Err(InvalidRecord)
    );
}

#[test]
fn prepares_unsigned_fields_before_considering_a_missing_or_invalid_mac() {
    use LegacyCredentialCipherError::InvalidRecord;
    let fixture = original_fixture();
    let case = &fixture["record_mac"];
    let encoded = bytes(&case["stored_b64"]);
    let CanonValue::Obj(mut fields) = tobkiri_canon::parse(&encoded, Variant::LegacyFloat).unwrap()
    else {
        panic!("original fixture must be an object");
    };
    fields.remove("record_mac");
    let missing = PreparedLegacyCredentialRecord::prepare(CanonValue::Obj(fields.clone())).unwrap();
    fields.insert("record_mac".into(), CanonValue::Bool(true));
    let invalid = PreparedLegacyCredentialRecord::prepare(CanonValue::Obj(fields.clone())).unwrap();
    assert_eq!(missing.mac_input.as_slice(), invalid.mac_input.as_slice());
    assert_eq!(missing.mac_input.as_slice(), bytes(&case["unsigned_b64"]));
    fields.insert("expires_at".into(), CanonValue::Float(f64::INFINITY));
    assert!(matches!(
        PreparedLegacyCredentialRecord::prepare(CanonValue::Obj(fields)),
        Err(InvalidRecord)
    ));

    let cipher = LegacyCredentialCipher::from_existing_key(&bytes(&case["key_input_b64"])).unwrap();
    assert_eq!(missing.authenticate(&cipher), Err(InvalidRecord));
    assert_eq!(invalid.authenticate(&cipher), Err(InvalidRecord));
}
