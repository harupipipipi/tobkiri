//! Authentication of the original Host's Fernet credential material.

use aes::Aes128;
use base64::{
    Engine as _, alphabet,
    engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE},
};
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tobkiri_canon::{CanonValue, Variant};
use zeroize::Zeroizing;

const VERSION: u8 = 0x80;
const IV_OFFSET: usize = 9;
const HEADER_BYTES: usize = 25;
const TAG_BYTES: usize = 32;
const BLOCK_BYTES: usize = 16;
const SIGNING_KEY_BYTES: usize = 16;
const KEY_BYTES: usize = 32;
const LEGACY_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

/// Closed errors from authenticating an existing credential record or token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LegacyCredentialCipherError {
    /// The original Fernet key bytes did not decode to the required key size.
    #[error("invalid existing credential key")]
    InvalidKey,
    /// The original record's supplied authentication tag did not verify.
    #[error("credential record failed authentication")]
    InvalidRecord,
    /// Authentication, framing, or decryption of a material token failed.
    #[error("credential material cannot be decrypted")]
    InvalidToken,
}

/// A native, in-memory key for existing credential storage. The caller retains
/// custody of files, authorization, record decoding, and expiration checks.
pub struct LegacyCredentialCipher {
    key: Zeroizing<[u8; KEY_BYTES]>,
}

/// An original selected record with its MAC input prepared before key lookup.
pub struct PreparedLegacyCredentialRecord {
    unsigned: CanonValue,
    mac_input: Zeroizing<Vec<u8>>,
    supplied_tag: Option<CanonValue>,
}

impl PreparedLegacyCredentialRecord {
    /// Serialize the selected record using the original compact JSON format.
    /// The supplied tag is retained for the later authentication step.
    pub fn prepare(record: CanonValue) -> Result<Self, LegacyCredentialCipherError> {
        use LegacyCredentialCipherError::InvalidRecord;
        let CanonValue::Obj(mut fields) = record else {
            return Err(InvalidRecord);
        };
        let supplied_tag = fields.remove("record_mac");
        let unsigned = CanonValue::Obj(fields);
        let mac_input = Zeroizing::new(
            tobkiri_canon::encode(&unsigned, Variant::LegacyFloat).map_err(|_| InvalidRecord)?,
        );
        Ok(Self {
            unsigned,
            mac_input,
            supplied_tag,
        })
    }

    /// Authenticate the prepared bytes against the original Host signing key.
    pub fn authenticate(
        self,
        cipher: &LegacyCredentialCipher,
    ) -> Result<CanonValue, LegacyCredentialCipherError> {
        use LegacyCredentialCipherError::InvalidRecord;
        let tag = match self.supplied_tag {
            Some(CanonValue::Str(tag) | CanonValue::BigInt(tag)) => tag,
            _ => return Err(InvalidRecord),
        };
        cipher.verify_record(&self.mac_input, tag.as_bytes())?;
        Ok(self.unsigned)
    }
}

impl LegacyCredentialCipher {
    /// Decode bytes from an existing Fernet key file. This performs no I/O.
    pub fn from_existing_key(encoded: &[u8]) -> Result<Self, LegacyCredentialCipherError> {
        let decoded =
            python_urlsafe_decode(encoded).ok_or(LegacyCredentialCipherError::InvalidKey)?;
        if decoded.len() != KEY_BYTES {
            return Err(LegacyCredentialCipherError::InvalidKey);
        }
        let mut key = Zeroizing::new([0; KEY_BYTES]);
        key.copy_from_slice(&decoded);
        Ok(Self { key })
    }

    /// Authenticate a parsed original record and return its verified fields.
    /// The caller supplies LegacyFloat JSON from the checked store document.
    pub fn authenticate_stored_record(
        &self,
        record: CanonValue,
    ) -> Result<CanonValue, LegacyCredentialCipherError> {
        PreparedLegacyCredentialRecord::prepare(record)?.authenticate(self)
    }

    /// Authenticate the original sorted, compact JSON bytes without `record_mac`.
    /// The supplied tag uses the original lowercase hexadecimal encoding.
    pub fn verify_record(
        &self,
        original_unsigned_json: &[u8],
        lowercase_mac: &[u8],
    ) -> Result<(), LegacyCredentialCipherError> {
        use LegacyCredentialCipherError::InvalidRecord;
        if lowercase_mac.len() != TAG_BYTES * 2
            || !lowercase_mac
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(InvalidRecord);
        }
        let mut tag = [0; TAG_BYTES];
        hex::decode_to_slice(lowercase_mac, &mut tag).map_err(|_| InvalidRecord)?;
        self.authenticate(original_unsigned_json, &tag)
            .ok_or(InvalidRecord)
    }

    /// Lend authenticated plaintext only for the duration of the callback.
    /// The original record owner checks expiration independently of token age.
    pub fn with_material<T>(
        &self,
        encoded: &[u8],
        consume: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, LegacyCredentialCipherError> {
        use LegacyCredentialCipherError::InvalidToken;
        let mut token = python_urlsafe_decode(encoded).ok_or(InvalidToken)?;
        if token.len() < HEADER_BYTES + BLOCK_BYTES + TAG_BYTES || token[0] != VERSION {
            return Err(InvalidToken);
        }
        let authenticated_bytes = token.len() - TAG_BYTES;
        let (authenticated, tag) = token.split_at_mut(authenticated_bytes);
        self.authenticate(authenticated, tag).ok_or(InvalidToken)?;
        let (header, ciphertext) = authenticated.split_at_mut(HEADER_BYTES);
        let decryptor = cbc::Decryptor::<Aes128>::new_from_slices(
            &self.key[SIGNING_KEY_BYTES..],
            &header[IV_OFFSET..],
        )
        .map_err(|_| InvalidToken)?;
        let plaintext = decryptor
            .decrypt_padded_mut::<Pkcs7>(ciphertext)
            .map_err(|_| InvalidToken)?;
        Ok(consume(plaintext))
    }

    fn authenticate(&self, data: &[u8], expected: &[u8]) -> Option<()> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key[..SIGNING_KEY_BYTES]).ok()?;
        mac.update(data);
        mac.verify_slice(expected).ok()
    }
}

fn python_urlsafe_decode(encoded: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    if let Some(decoded) = decode_secret(&URL_SAFE, encoded) {
        return Some(decoded);
    }

    // Python's non-strict urlsafe_b64decode also accepts the standard alphabet
    // and ignores nonalphabet bytes. The first complete padding ends the input.
    let mut normalized = Zeroizing::new(Vec::new());
    normalized.try_reserve_exact(encoded.len()).ok()?;
    let mut partial = 0;
    let mut padding = 0;
    for byte in encoded.iter().copied() {
        let value = match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => byte,
            b'+' => b'-',
            b'/' => b'_',
            b'=' if partial >= 2 => {
                padding += 1;
                if partial + padding == 4 {
                    let padded_length = normalized.len() + padding;
                    normalized.resize(padded_length, b'=');
                    partial = 0;
                    break;
                }
                continue;
            }
            _ => continue,
        };
        normalized.push(value);
        partial = (partial + 1) % 4;
        padding = 0;
    }
    if partial != 0 {
        return None;
    }
    decode_secret(&LEGACY_BASE64, normalized.as_slice())
}

fn decode_secret(engine: &GeneralPurpose, encoded: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let capacity = base64::decoded_len_estimate(encoded.len());
    let mut decoded = Zeroizing::new(Vec::new());
    decoded.try_reserve_exact(capacity).ok()?;
    decoded.resize(capacity, 0);
    let size = engine.decode_slice(encoded, decoded.as_mut_slice()).ok()?;
    decoded.truncate(size);
    Some(decoded)
}

#[cfg(test)]
#[path = "legacy_credential_cipher/tests.rs"]
mod tests;
