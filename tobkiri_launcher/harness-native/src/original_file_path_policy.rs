//! Original File name policy and Unix filesystem name ordering.

use anyhow::{Result, ensure};
use std::cmp::Ordering;

/// Validate an already normalized Unix File path without allocating or resolving it.
pub(crate) fn validate_original_file_path(path: &[u8], allow_root: bool) -> Result<()> {
    if allow_root && path == b"." {
        return Ok(());
    }
    ensure!(
        !path.is_empty() && !path.contains(&0),
        "invalid canonical workspace file path",
    );
    let mut components = path.split(|&byte| byte == b'/').peekable();
    while let Some(part) = components.next() {
        ensure!(
            !matches!(part, b"" | b"." | b".."),
            "absolute, traversing or noncanonical workspace paths are not accepted",
        );
        ensure!(
            ![
                ".git",
                ".rumi_snapshots",
                ".aws",
                ".azure",
                ".docker",
                ".gnupg",
                ".kube",
                ".ssh",
                "secrets",
            ]
            .iter()
            .any(|restricted| casefold_matches(part, restricted)),
            "protected or secret workspace paths are not readable",
        );
        if components.peek().is_none() {
            deny_secret_file(part)?;
        }
    }
    Ok(())
}

fn deny_secret_file(name: &[u8]) -> Result<()> {
    let tail = name
        .iter()
        .rposition(|&byte| byte == b'.')
        .map(|dot| &name[dot + 1..]);
    let has_suffix = |suffix: &str| tail.is_some_and(|tail| casefold_matches(tail, suffix));
    let is_env = casefold_matches(name, ".env")
        || (ascii_casefold(name).take(5).eq(b".env.".iter().copied())
            && !["example", "sample", "template"]
                .iter()
                .any(|suffix| has_suffix(suffix)));
    ensure!(
        !is_env
            && ![
                ".dockercfg",
                ".git-credentials",
                ".npmrc",
                ".pypirc",
                ".netrc",
                "credentials",
                "credentials.json",
                "id_dsa",
                "id_ecdsa",
                "id_ed25519",
                "id_rsa",
                "kubeconfig",
                "token",
                "tokens.json",
            ]
            .iter()
            .any(|restricted| casefold_matches(name, restricted))
            && !["key", "pem", "p12", "pfx", "crt"]
                .iter()
                .any(|suffix| has_suffix(suffix)),
        "secret workspace files are not readable",
    );
    Ok(())
}

fn casefold_matches(value: &[u8], pattern: &str) -> bool {
    if value.is_ascii() {
        return value.eq_ignore_ascii_case(pattern.as_bytes());
    }
    ascii_casefold(value).eq(pattern.bytes())
}

// These are all the non-ASCII scalars whose Unicode 15.1 casefold consists
// only of ASCII. Other scalars and surrogate-escaped bytes cannot match an
// ASCII target. Casefold does not introduce a dot.
fn ascii_casefold(value: &[u8]) -> impl Iterator<Item = u8> + '_ {
    unix_path_codepoints(value)
        .flat_map(|point| match char::from_u32(point) {
            Some('ß' | 'ẞ') => *b"ss\0",
            Some('ſ') => *b"s\0\0",
            Some('K') => *b"k\0\0",
            Some('ﬀ') => *b"ff\0",
            Some('ﬁ') => *b"fi\0",
            Some('ﬂ') => *b"fl\0",
            Some('ﬃ') => *b"ffi",
            Some('ﬄ') => *b"ffl",
            Some('ﬅ' | 'ﬆ') => *b"st\0",
            Some(character) if character.is_ascii() => [character.to_ascii_lowercase() as u8, 0, 0],
            _ => [u8::MAX, 0, 0],
        })
        .filter(|&byte| byte != 0)
}

/// Compare the Python strings obtained by decoding these Unix paths with surrogateescape.
pub(crate) fn compare_original_file_path(left: &[u8], right: &[u8]) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        return left.cmp(right);
    }
    unix_path_codepoints(left).cmp(unix_path_codepoints(right))
}

pub(crate) fn unix_path_codepoints(path: &[u8]) -> impl Iterator<Item = u32> + Clone + '_ {
    path.utf8_chunks().flat_map(|chunk| {
        chunk
            .valid()
            .chars()
            .map(u32::from)
            .chain(chunk.invalid().iter().map(|&byte| 0xdc00 + u32::from(byte)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_file_path_order_preserves_surrogateescape_codepoints() {
        let expected: [&[u8]; 7] = [
            b"a/z",
            "a/雪".as_bytes(),
            "a/\u{d7ff}".as_bytes(),
            b"a/\x80",
            b"a/\xff",
            "a/\u{e000}".as_bytes(),
            "a/😀雪".as_bytes(),
        ];
        let mut values = expected;
        values.reverse();
        values.sort_unstable_by(|left, right| compare_original_file_path(left, right));
        assert_eq!(values, expected);
        assert_eq!(
            unix_path_codepoints(b"\xe2\x82A\xed\xa0\x80").collect::<Vec<_>>(),
            [0xdce2, 0xdc82, 65, 0xdced, 0xdca0, 0xdc80],
        );
    }

    #[test]
    fn unix_file_policy_omits_protected_names_without_losing_raw_bytes() {
        for denied in [
            b".env.\xff".as_slice(),
            b"secret\xff.pem",
            b"Secrets/x",
            b"x/../y",
        ] {
            assert!(
                validate_original_file_path(denied, false).is_err(),
                "{denied:?}"
            );
        }
        for allowed in [b".env.\xff.sample".as_slice(), b"x\xff", b"a/Unix\\Name"] {
            assert!(
                validate_original_file_path(allowed, false).is_ok(),
                "{allowed:?}"
            );
        }
        assert!(validate_original_file_path("x/Kubeconfig".as_bytes(), false).is_err());
        assert!(validate_original_file_path(b".", true).is_ok());
        assert!(validate_original_file_path(b".", false).is_err());
        assert!(validate_original_file_path(b"./x", true).is_err());
    }
}
