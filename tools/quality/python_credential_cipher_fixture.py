#!/usr/bin/env python3
"""Capture the original Fernet and record MAC using synthetic key material."""

from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
from pathlib import Path
import sys
import tempfile
from typing import Any

from cryptography.fernet import Fernet, InvalidToken

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = (
    ROOT / "crates/tobkiri-store/tests/fixtures/legacy-credential-cipher.python.v1.json"
)
KEY = base64.urlsafe_b64encode(bytes(range(32)))


def _edited(
    key: bytes, token: bytes, index: int, *, authenticate: bool = False
) -> bytes:
    raw = bytearray(base64.urlsafe_b64decode(token))
    raw[index] ^= 1
    if authenticate:
        signing_key = base64.urlsafe_b64decode(key)[:16]
        raw[-32:] = hmac.digest(signing_key, raw[:-32], "sha256")
    return base64.urlsafe_b64encode(raw)


def _ascii64(value: bytes) -> str:
    return base64.b64encode(value).decode("ascii")


def _fixture() -> dict[str, Any]:
    sys.path.insert(0, str(ROOT / "tobkiri_runtime"))
    from tobkiri_host.credential_store import HostCredentialMaterialStore

    fernet = Fernet(KEY)
    iv = bytes(range(16, 32))
    material = '{"key_value":"synthetic-日本語-🔒","extra":-0.0}'.encode()
    record_token = fernet._encrypt_from_parts(material, 1_700_000_000, iv)
    two_blocks = fernet._encrypt_from_parts(b"x" * 16, 170, iv)
    without_padding = two_blocks.rstrip(b"=")
    assert without_padding != two_blocks

    def token_case(key: bytes, token: bytes) -> dict[str, str | None]:
        try:
            plain = Fernet(key).decrypt(token)
        except (ValueError, InvalidToken):
            plain = None
        return {
            "key_input_b64": _ascii64(key),
            "token_input_b64": _ascii64(token),
            "plaintext_b64": _ascii64(plain) if plain is not None else None,
        }

    def decode_case(value: bytes) -> dict[str, str | None]:
        try:
            decoded = base64.urlsafe_b64decode(value)
        except ValueError:
            decoded = None
        return {
            "input_b64": _ascii64(value),
            "decoded_b64": _ascii64(decoded) if decoded is not None else None,
        }

    # Invoke the actual record MAC method with a supplied synthetic cipher.
    # Constructing a live owner would create key files and private directories.
    owner = HostCredentialMaterialStore.__new__(HostCredentialMaterialStore)
    owner._fernet = lambda: fernet
    record = {
        "provider_instance_id": "provider.synthetic",
        "profile_id": "defaults",
        "scopes": ["ai.stream", "ai.generate"],
        "key_version": 1,
        "ciphertext": record_token.decode("ascii"),
        "record_mac": "omitted-before-authentication",
        "unknown_future_metadata": {"日本語": -0.0, "integer": 2**64 + 1},
    }
    unsigned = json.dumps(
        {key: value for key, value in record.items() if key != "record_mac"},
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
        allow_nan=False,
    ).encode("utf-8")
    record_mac = owner._record_mac(record)
    with tempfile.TemporaryDirectory(prefix="tobkiri-credential-fixture-") as root:
        path = Path(root) / "credential.json"
        owner._write_backup(path, {**record, "record_mac": record_mac})
        on_disk = path.read_bytes()
    return {
        "format": "tobkiri.legacy-credential-cipher.python.v1",
        "tokens": {
            "material": token_case(KEY, record_token),
            "no-token-ttl-epoch": token_case(
                KEY, fernet._encrypt_from_parts(b"", 0, iv)
            ),
            "no-token-ttl-future": token_case(
                KEY, fernet._encrypt_from_parts(b"future", 2**64 - 1, iv)
            ),
            "python-carrier-members": token_case(
                b"\t" + KEY + b"ignored",
                record_token[:13] + b"!\r\n" + record_token[13:],
            ),
            "wrong-key": token_case(
                base64.urlsafe_b64encode(bytes([7]) * 32), record_token
            ),
            "truncated-key": token_case(KEY[:-2], record_token),
            "version": token_case(
                KEY, _edited(KEY, record_token, 0, authenticate=True)
            ),
            "signature": token_case(KEY, _edited(KEY, record_token, -1)),
            "iv": token_case(KEY, _edited(KEY, record_token, 9)),
            "ciphertext": token_case(KEY, _edited(KEY, record_token, 25)),
            "authenticated-invalid-padding": token_case(
                KEY, _edited(KEY, two_blocks, 40, authenticate=True)
            ),
            "no-base64-padding": token_case(KEY, without_padding),
            "truncated-token": token_case(KEY, record_token[:-4]),
        },
        "base64": [
            decode_case(value)
            for value in (
                b"",
                b"====",
                b"Zg",
                b"Zg=",
                b"Zg==",
                b"Zh==",
                b"=Z!g=Z=",
                b"Zg====more",
                b"Z= g==",
                b"\xffZg==",
                b"--__",
                b"++//",
                b"Zg==Zg==",
            )
        ],
        "record_mac": {
            "key_input_b64": _ascii64(KEY),
            "unsigned_b64": _ascii64(unsigned),
            "stored_b64": _ascii64(on_disk),
            "mac": record_mac,
            "unsigned_sha256": hashlib.sha256(unsigned).hexdigest(),
        },
    }


def main() -> int:
    """Generate or check deterministic synthetic crypto fixtures."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    text = json.dumps(_fixture(), sort_keys=True, indent=2) + "\n"
    if args.check:
        if FIXTURE.read_text(encoding="utf-8") != text:
            parser.error("the synthetic Python credential cipher fixture differs")
    else:
        FIXTURE.parent.mkdir(parents=True, exist_ok=True)
        FIXTURE.write_text(text, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
