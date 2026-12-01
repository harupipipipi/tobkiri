# Shell v4 release packaging

The checked-in presentation catalog is a declaration, not proof that a Shell
binary is installed. Unbuilt variants intentionally have no artifact path. A
production Launcher is built only from this post-build contract. The build
script requires an explicit mode. From the repository root, make a local
development package with:

```bash
bash scripts/build-and-sign.sh --mode local-dev
```

On macOS, the script selects the `app` bundle automatically. This debug build
is for local development; it does not create a production release artifact.

The helper builds the canonical Defaultspack frontend from
`tobkiri_runtime/ecosystem/defaultspack/webapp` and runs its strict
`check:shell-bundle` source/bundle drift check before staging or sealing
resources. It therefore requires the webapp's locked Node dependencies to be
installed (`npm ci` in that directory) before invocation.

## macOS artifact signing

The [GitHub tag-release workflow](../.github/workflows/release.yml) builds the
publishable OSS `production-v1` artifact with an explicit ad-hoc signature; it
is not Developer ID-signed or notarized. See the
[macOS artifact trust policy](docs/MACOS_ARTIFACT_POLICY.md)
for this artifact and the distinct non-publishable CI/E2E policy, and the
[release workflow guide](../scripts/RELEASE_WORKFLOW.md) for the consumer CI
steps.

An optional, credentialed Developer ID macOS release is a separate manual path.
From the repository root, run:

```bash
bash scripts/build-and-sign.sh --mode production
```

This path requires these signing and notarization values in the environment:
`APPLE_CERTIFICATE_BASE64`, `APPLE_CERTIFICATE_PASSWORD`,
`APPLE_SIGNING_IDENTITY` (a Developer ID Application identity), `APPLE_ID`,
`APPLE_PASSWORD` (an app-specific password), and `APPLE_TEAM_ID`. Windows
signing is a separate release-gate contract using
`WINDOWS_CERTIFICATE_BASE64`, `WINDOWS_CERTIFICATE_PASSWORD`, and
`WINDOWS_TIMESTAMP_URL`; these Windows inputs do not apply to the macOS
consumer CI workflow.

The production script above performs these lower-level macOS release steps:

1. Build the Shell with `src-tauri/tauri.shell.conf.json`.
2. Run `scripts/write_shell_build_output.py` with the exact release output,
   target platform/architecture, source identity, and source revision.
3. Run `scripts/package_presentation_artifact.py` with that manifest and a
   32-byte raw Ed25519 release key.
4. Set `TOBKIRI_PRESENTATION_RELEASE_ROOT` only for the outer Launcher build.
   A `PROFILE=release` build fails when this input is missing; only an explicit
   `cargo tauri dev` debug build may use the uninstalled declaration.

The materializer verifies the declared variant, executable, macOS bundle
identifier, and code signature. It emits an exact catalog plus
`shell_artifact_index.v4.json`, `shell_profile_lock.v4.json`,
`presentation_release.v4.json`, and the artifact under the fixed
`bundled/presentation-artifacts/<artifact-id>/` path. Path, tree SHA-256,
payload size, platform, architecture, source identity, and source revision are
bound together. The detached Ed25519 signature binds the exact catalog, index,
and lock bytes. This catalog signature is separate from the macOS code
signature: both checks are required, and neither signature replaces the other.

The cross-platform artifact-tree/file digest and byte-size contract is defined
in `ARTIFACT_INTEGRITY_V1.md` and exercised by shared Linux-file, Windows
`.exe`, and macOS `.app` vectors.

`build.rs` stages those fixed files and embeds that build's signer public key
and key id in the Launcher binary. The environment variable above is strictly
a build input; the running Launcher never reads it. Each CI target may describe
only the artifact it actually built and must not populate another platform.

At runtime, installed metadata is rejected unless the signature matches the
compile-time signer and every binding agrees. Symlinks, path escape, missing or
duplicate records, stale saved selections, digest/size changes, wrong platform,
and unapproved providers fail closed. Restart revalidates the catalog revision
and exact Base, Shell, platform artifact, and digest before launch. There is no
direct-command, `PATH`, environment, or development fallback.

Focused verification:

```text
python -m pytest scripts/tests/test_package_presentation_artifact.py \
  scripts/tests/test_verify_presentation_release.py -q
cargo test --locked --manifest-path src-tauri/Cargo.toml \
  presentation::tests --no-fail-fast
cargo test --locked --manifest-path src-tauri/Cargo.toml \
  --test build_script --no-fail-fast
```
