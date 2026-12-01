# Tobkiri Store

Core-owned persistence; Packs receive grant-backed handles rather than key custody.

For SQL commit uncertainty, pending data moves, exact Profile-save recovery and
audit redelivery, see the [state-unknown operations guide](../../docs/migration/1520/store-recovery.md).

## Linux Vault key custody

`DefaultKeyProvider` fixes each Profile's key backend in the private, non-secret
`profiles/<Profile>/vault.key-backend` record. The choices are the OS keychain or
`profiles/<Profile>/vault.key` (mode `0600`). `secrets.vault` remains encrypted with
the original Profile-bound key. macOS and Windows continue using the OS keychain.

For a new Vault, an available keychain is selected, including when it reports
that its entry does not exist yet. If the keychain is unavailable, Linux selects
the private local file instead. The backend record is atomically saved before
key creation, under the same Profile lock used by other Vault operations. A
failed or interrupted first initialization therefore retries the selected
backend. A keychain write failure does not select a local replacement.

Existing Linux Profiles without this record are identified before any key is
created or replaced. If encrypted data exists, existing key candidates are
checked against its authentication tag and Profile binding. Only one matching
backend permits selection. An existing local key is preserved when a recovered
keychain reports no entry. Both matching backends, or two existing keys without
ciphertext to identify their owner, produce an ambiguity error. No matching key,
invalid metadata, or inaccessible existing storage also fails without replacing
keys or ciphertext.

### Recovering access

1. Preserve the selected Profile's encrypted Vault, backend record, and local key
   file when present, with their private permissions. Preserve the corresponding
   OS keychain entry too. Backups containing keys need the same protection as the
   original key storage; recovery does not require displaying any key or secret.
2. For a selected keychain that is locked or unavailable, restore access to the
   same OS account/keychain environment and retry. No fallback key is created,
   and recovery uses the original keychain entry. For a selected local backend,
   keychain failure or recovery does not change access or inspect the keychain.
3. If the selected key is missing while `secrets.vault` exists, restore that
   original key from a known-good protected backup. The provider refuses to
   generate a replacement because it could not decrypt the saved data.
4. For an unmarked legacy Profile with an ambiguity or authentication error,
   retain both key sources and the ciphertext. Restore a coherent known-good
   backup or obtain a reviewed recovery procedure that establishes the original
   key custody. There is currently no automatic migration or ambiguity-repair
   command. Do not guess by editing/deleting the backend record, deleting key
   files, or creating a new OS keychain entry.

The backend record contains the format version and backend name only. It does
not contain a key, secret, or permission to migrate custody.

The deterministic `vault::vault_key_backend::tests` suite uses a fake keychain
and temporary Profiles, including encrypted legacy fixtures, outage/recovery,
missing keys, ambiguity, interrupted initialization, and simultaneous first
opens. It runs on Unix hosts without accessing their real OS keychains.
