# Issue #1520 migration evidence

`inventory.json` records every legacy ecosystem directory, each Defaults domain
and other Defaults surface, and every Python module in `core_runtime`,
`tobkiri_host` and `tobkiri_protocol`. The aggregate Defaults row intentionally
overlaps its detailed rows. New Rust Harness components do not establish parity
for the old domain handlers.

Refresh after the baseline merge with `python -B migration/inventory.py --refresh`.
Check coverage with `python -B migration/inventory.py`. The final deletion gate is
`python -B migration/inventory.py --require-deletion-ready`; it fails until every
unit carries checked parity, vectors, or approved retirement evidence. Removing a
source does not remove its row or authorize retirement.

Fixture files are frozen input/output evidence, not snapshots of credentials,
approval records or user data. The development recorder must be given an explicit
legacy handler and reviewed fixtures; it never discovers or executes a provider.

## Verification and evidence index

This index describes the workflow definitions at source `09e1c8a5d60e760b4440fff0a6a46034679c0b21`.
There are **59** `issue-1520-*.yml` workflows at that source; the earlier review's
48-workflow count is historical. This is a routing and reproduction guide, not
an execution receipt. Current acceptance decisions and commit-specific run links
belong in [acceptance-status.md](../docs/migration/1520/acceptance-status.md).
A successful run at an earlier SHA never certifies a later HEAD.

Number the checkboxes in [issue #1520](https://github.com/harupipipipi/tobkiri/issues/1520)
from 1 to 20 in their original order. Each row below identifies supporting checks;
passing those checks closes the condition only when the full required behavior
and its product path have matching evidence.

| Acceptance condition | Start with these workflow suffixes | Remaining evidence to judge |
| --- | --- | --- |
| 1. No Pack/domain names in Core or hosts | `rust` foundation and complete gates | Static findings for the exact source; migration exceptions do not satisfy final deletion. |
| 2. Closed Core interface list | `acceptance-9-11-12`, `rust` | WIT versions, actual component imports and exact ABI admission. |
| 3. Chat without Defaults | `actual-chat`, `actual-1b` | Different Pack set, real Flow dispatch, preserved history; a mock API and real local model are separate observations. |
| 4. CLI Profile lifecycle | `actual-chat` | Actual create/run/publish/import CLI round trip and resulting artifacts. |
| 5. Every input follows editable Flow | `actual-chat`, `native-input-stack`, `capability-flow`, `harness-native`, `saved-project` | Same input before/after Flow edit, native source receipt and actual GUI/saved-input routes. |
| 6. Pack overlays and closed roles | `acceptance-6-7-8-10` | Insert/wrap/replace/delete and denied closed-role paths through Core. |
| 7. User overlays | `acceptance-6-7-8-10` | Closed/private steps plus separately approved User policy. |
| 8. Gate cannot be bypassed | `acceptance-6-7-8-10`, `security-regressions`, `native-group-review`, `thread-capabilities` | Actual effect dispatch, cancellation/revocation and trusted approval; diagnostics have narrower success criteria. |
| 9. Required loop defaults | `acceptance-9-11-12` | Invalid Profile rejection before head mutation. |
| 10. Conflicts preserve head and permit repair | `acceptance-6-7-8-10` | Single-slot and unordered-overlay conflicts, bound repair, stale repair and no authority widening. |
| 11. WIT or explicit untyped | `acceptance-9-11-12` | Manifest and Profile rejection, not only a parsed schema. |
| 12. Minor/major compatibility | `acceptance-9-11-12` | Compatible projection and major mismatch/adapters. |
| 13. Update delta/removal safety | `acceptance-13-16` | Added-only approvals and required-provider removal through Core. |
| 14. Profile-local storage tiers | `acceptance-13-16`, `storage-commit-fence`, `native-data-handoff`, `native-shared-state` | Actual Wasm persistence, per-writer/store approval, concurrency and commit/cleanup custody. |
| 15. Dangerous native/global storage | `acceptance-13-16`, `native-group-review`, `native-ui` | Explicit ceiling and trusted dangerous warning on the supported platform. |
| 16. Published Profile excludes private state | `acceptance-13-16`, `actual-chat`, `original-publication` | Allowlisted publication and fresh approval on import. Original publication comparisons cover their stated legacy interval. |
| 17. Isolated Pack UI, gated data | `actual-chat`, `native-ui`, `native-group-review`, `harness-native` | Real Webview origin/IPC and actual GUI routes; Core port tests alone are insufficient. |
| 18. Unmodified Pi extension | `pi-replay` | Pinned upstream source, adapter Pack and real Wasm execution. |
| 19. Remove Python runtime/PackVM from product | `rust` complete gate, `harness-native`, `saved-project` | Full inventory parity and actual packaged host contents. Producer builds, schema probes and historical migration candidates cannot close this condition. |
| 20. Python canonical/seal/digest bytes | `acceptance-9-11-12`, `rust` | Frozen original vectors for every retained recipe; do not regenerate expected bytes from Rust. |

The `original-*`, Profile-resolution, catalog, Python-producer, schema, clock,
Unicode and poll workflows below are supporting evidence for conditions 5,
8, 14, 16, 17, 19 and 20. Their finite intervals and diagnostic modes do not
replace the end-to-end acceptance rows.

### Select a source and reproduce a job

Every workflow below accepts `workflow_dispatch`. Select an explicit branch/tag
when dispatching and record the resolved run `head_sha`, run ID, attempt, job,
OS and inputs. For example, after choosing the source ref:

```sh
gh workflow run issue-1520-acceptance-9-11-12.yml --ref "$source_ref"
```

This command starts CI; verify its resolved head matches the intended source SHA.
For local reproduction use the same source, toolchain,
OS/filesystem, locked inputs and job preparation steps. The Pack prerequisites
are in [packs/README.md](../packs/README.md). Native ownership jobs can require
Darwin 24.6.0, arm64 and APFS; matching a runner label alone is insufficient.
Never replace an unsupported native-platform refusal with a different backend.

The following read-only helper prints the **exact local shell commands** from a
selected workflow, alongside its conditions, dependencies, env, working
directory and non-shell setup actions. It avoids copying long recipes that
would drift from the workflow. It needs the repository-pinned PyYAML 6.0.3.
Set CI path variables to isolated local directories; resolve input/matrix
expressions to the selected values, install the listed action-provided tools,
and execute prerequisite jobs and steps in order. Retain the same `--locked`,
`--ignored`, exact filters, environment pins and expected-test-count wrappers.
Some producer/oracle commands deliberately require CI custody (for example the
Unicode reference generator). Preserve those guards and run those stages in CI;
use their local source/unit checks and already authenticated fixtures for local
subsets. Do not manufacture CI environment flags to bypass the guard. Printing
a recipe does not execute it or prove that any test ran.

```sh
migration_recipe() {
  python3 - "$@" <<'PYTHON'
from pathlib import Path
import sys
import yaml

suffix, *selection = sys.argv[1:]
path = Path('.github/workflows') / f'issue-1520-{suffix}.yml'
doc = yaml.load(path.read_text(), Loader=yaml.BaseLoader)
print('workflow env:', doc.get('env', {}))
print('dispatch inputs:', doc.get('on', {}).get('workflow_dispatch', {}))
for name, job in doc['jobs'].items():
    if selection and name not in selection:
        continue
    print('JOB', name)
    for key in ('if', 'needs', 'runs-on', 'strategy', 'env', 'defaults', 'uses', 'with'):
        if key in job:
            print(key + ':', job[key])
    for step in job.get('steps', []):
        print('STEP', step.get('name', step.get('uses', 'shell')))
        for key in ('if', 'env', 'working-directory', 'shell', 'uses', 'with'):
            if key in step:
                print(key + ':', step[key])
        if 'run' in step:
            print(step['run'])
PYTHON
}
migration_recipe acceptance-9-11-12 focused-replay
```

For the central gates, the local commands are:

```sh
python3 -B tools/quality/issue_1520_gate.py --stage foundation
python3 -B tools/quality/issue_1520_gate.py --stage complete
python3 -B migration/inventory.py
python3 -B migration/inventory.py --require-deletion-ready
```

These static gates do not run all workflow jobs. The complete/deletion gates
must remain failing while requirements lack evidence; passing foundation means
only that its narrower boundary checks passed.

### Workflow inventory

In the trigger column, `N` is push to `codex/issue-1520-native-shared-state`,
`R` is push to `codex/issue-1520-rust-core`, `A` is push to
`claude/issue-1520-artifact-archive`, and `T` is push to
`codex/issue-1520-thread-capability-probe`. `D` means manual dispatch, `PR` means
a pull request targeting `soon`, and `call` means reusable workflow invocation.
Push and PR path filters, job `if` guards and dispatch inputs remain authoritative
in the linked YAML. A push to another branch does not implicitly run these jobs.
For each suffix, `migration_recipe <suffix>` prints every job's local commands;
append a listed job key to select one. Artifact names may contain run or matrix
expressions; use the actual resolved name from that run.

| Workflow suffix and local recipe argument | Trigger | OS | Job keys | Retained evidence | Required judgment |
| --- | --- | --- | --- | --- | --- |
| [acceptance-13-16](../.github/workflows/issue-1520-acceptance-13-16.yml) | N, D | macos-15 | `acceptance-13-16` | `issue-1520-acceptance-13-16` | All selected update, tier, dangerous-permission and publication tests pass. |
| [acceptance-6-7-8-10](../.github/workflows/issue-1520-acceptance-6-7-8-10.yml) | N, D | macos-15 | `acceptance-6-7-8-10` | `issue-1520-acceptance-6-7-8-10` | All selected overlay, Gate and conflict/repair tests pass. |
| [acceptance-9-11-12](../.github/workflows/issue-1520-acceptance-9-11-12.yml) | N, D | ubuntu-latest | `focused-replay` | `issue-1520-core-abi-and-python-vectors` | Exact ABI, frozen vectors, loop/WIT/version checks pass. |
| [actual-1b](../.github/workflows/issue-1520-actual-1b.yml) | N, D | macos-15 | `actual-1b` | `issue-1520-actual-1b` | Real model plus separate mock structured-tool checks pass; save/reload/cancel and cleanup are inspected. |
| [actual-chat](../.github/workflows/issue-1520-actual-chat.yml) | N, D | macos-15 | `actual-chat` | `issue-1520-actual-chat` | Different-Pack chat, edited Flow, local API and actual CLI round trips pass. |
| [app-schema-caller](../.github/workflows/issue-1520-app-schema-caller.yml) | N, D | ubuntu-22.04 | `native-caller-contract` | `app-schema-caller-reference` | Original/current/kernel/backend caller observations match their selected corpus. |
| [artifact-archive](../.github/workflows/issue-1520-artifact-archive.yml) | A, D | ubuntu-22.04 | `archive` | `archive-${{ matrix.kind }}`; `archive-${{ matrix.kind }}-provenance` | Pinned bytes and provenance preserved; no parity claim. |
| [bundle-catalog-kernel](../.github/workflows/issue-1520-bundle-catalog-kernel.yml) | N, D | ubuntu-22.04 | `actual-app-wasm` | schema-mode-specific evidence (see YAML) | Judge each selected cold/full operation and diagnostic mode separately; inspect fuel and cleanup. |
| [bundle-catalog](../.github/workflows/issue-1520-bundle-catalog.yml) | N, R, D | ubuntu-22.04, macos-15 | `build-two-worlds`, `compare-original-data`, `request-component-build`, `ordinary-profile-flow` | `app-bundle-catalog-components`; `app-bundle-catalog-native-comparison-${{ matrix.os }}`; `catalog-input-component`; `ordinary-bundle-catalog-flow` | Full native comparison and ordinary Profile Flow pass separately; inspect cleanup independently. |
| [capability-flow](../.github/workflows/issue-1520-capability-flow.yml) | N, R, D | macos-15 | `actual-ordinary-flow` | `ordinary-capability-flow` | Ordinary admitted input/Flow matches projection and rejects bypasses. |
| [capability-projection](../.github/workflows/issue-1520-capability-projection.yml) | N, R, D | ubuntu-22.04, macos-15 | `build-two-worlds`, `compare-original-data` | `app-capability-projection-components`; `app-capability-projection-native-comparison` | Pinned two-world projection comparison matches; no complete catalog claim. |
| [harness-native](../.github/workflows/issue-1520-harness-native.yml) | R, D, call | ubuntu-22.04, macos-15, called workflow | `build-whole-native-harness`, `execute-original-native-bootstrap`, `build-native-registry-packs`, `package-native-setup-dmg` | whole-native-harness component/runtime, Registry Packs and comparison receipts | Required build/runtime/Registry/package jobs pass; installed GUI acceptance is separate. |
| [native-data-handoff](../.github/workflows/issue-1520-native-data-handoff.yml) | N, D | ubuntu-22.04, macos-15 | `launcher-lock`, `cancellation-lineage`, `same-invocation` | Job logs; no dedicated upload step | Selected lock-only or actual cancellation/owner-custody mode passes; keep scopes separate. |
| [native-group-review](../.github/workflows/issue-1520-native-group-review.yml) | N, D | ubuntu-22.04, macos-15 | `portable-contract`, `actual-macos-host` | Job logs; no dedicated upload step | Portable policy and actual macOS trusted review/WebKit tests pass. |
| [native-input-stack-import-diagnostics](../.github/workflows/issue-1520-native-input-stack-import-diagnostics.yml) | D | ubuntu-22.04, macos-15 | `build-import-diagnostics`, `actual-native-import-diagnostics` | `native-input-stack-import-diagnostics-build-candidate`; `native-input-stack-import-diagnostics-native-evidence` | Expected original-stack failure is observed; this is not successful input execution. |
| [native-input-stack](../.github/workflows/issue-1520-native-input-stack.yml) | R, D | ubuntu-22.04, macos-15 | `build-original-stack`, `actual-native-stack` | `original-native-input-stack-candidate`; `actual-native-input-stack-evidence` | Original-stack actual native operation succeeds with its original oracle and terminal custody. |
| [native-shared-state](../.github/workflows/issue-1520-native-shared-state.yml) | N, R, D | macos-15 | `actual-native-capacity` | `native-shared-state-capacity` | Actual native capacity, concurrent work, owner fence and retained results pass. |
| [native-ui](../.github/workflows/issue-1520-native-ui.yml) | R, D | macos-15 | `native-ipc` | `native-ipc-observation-${{ github.run_attempt }}` | Actual native IPC observations and supervision complete; judge observed UI interval only. |
| [original-authority](../.github/workflows/issue-1520-original-authority.yml) | N, D | ubuntu-22.04, macos-15 | `actual-original-context` | `original-authority-reference-${{ matrix.os }}` | Original/native comparison matches in native mode; reference mode records original only. |
| [original-bootstrap-identity](../.github/workflows/issue-1520-original-bootstrap-identity.yml) | N, D | ubuntu-22.04, macos-15 | `original-identity` | `original-bootstrap-identity-reference-${{ matrix.os }}` | Original identity oracle and selected native checks pass for the finite identity interval. |
| [original-catalog-prefix](../.github/workflows/issue-1520-original-catalog-prefix.yml) | N, D | ubuntu-22.04, macos-15 | `original-catalog-prefix` | `original-catalog-prefix-${{ matrix.os }}` | Original catalog-prefix fixtures produced; no native parity claim. |
| [original-denied-factory](../.github/workflows/issue-1520-original-denied-factory.yml) | N, D | ubuntu-22.04, macos-15 | `original-factory` | `original-denied-factory-reference-${{ matrix.os }}` | Original denied-factory fixtures produced; no native parity claim. |
| [original-profile-definitions](../.github/workflows/issue-1520-original-profile-definitions.yml) | N, D | ubuntu-22.04, macos-15 | `original-profile-definitions` | `original-profile-definitions-${{ matrix.os }}` | Native definitions/state/cleanup comparisons match the independent original fixtures. |
| [original-publication-identity](../.github/workflows/issue-1520-original-publication-identity.yml) | N, D | ubuntu-22.04, macos-15 | `original-publication-identity` | `original-publication-identity-reference-${{ matrix.os }}` | Original publication-identity fixtures produced; no native parity claim. |
| [original-publication](../.github/workflows/issue-1520-original-publication.yml) | N, D | ubuntu-22.04, macos-15 | `original-prelude` | `original-publication-reference-${{ matrix.os }}` | Finite native publication/recovery observations and independent state/key checks match. |
| [original-recovery-errors](../.github/workflows/issue-1520-original-recovery-errors.yml) | N, D | ubuntu-22.04, macos-15 | `original-recovery-errors` | `original-recovery-errors-${{ matrix.os }}` | Original exception/cause observations and portable mechanics pass; actual product recovery is separate. |
| [original-setup-active-authority](../.github/workflows/issue-1520-original-setup-active-authority.yml) | N, D | ubuntu-22.04, macos-15 | `original-setup-active-authority` | `original-setup-active-authority-${{ matrix.os }}` | Original active-Authority/factory observations produced; no native parity claim. |
| [original-setup-candidate](../.github/workflows/issue-1520-original-setup-candidate.yml) | N, D | ubuntu-22.04, macos-15 | `original-setup-candidate` | `original-setup-candidate-${{ matrix.os }}` | Native candidate observations and cleanup match independent original fixtures. |
| [original-setup-reference](../.github/workflows/issue-1520-original-setup-reference.yml) | N, D | ubuntu-22.04 | `unchanged-original` | `original-setup-review-reference` | Original Setup review fixtures produced; no native parity claim. |
| [original-setup-resolver-prefix](../.github/workflows/issue-1520-original-setup-resolver-prefix.yml) | N, D | ubuntu-22.04, macos-15 | `original-setup-resolver-prefix` | `original-setup-resolver-prefix-${{ matrix.os }}` | Original resolver-prefix fixtures and selected native tests pass; later resolver work is separate. |
| [pi-replay](../.github/workflows/issue-1520-pi-replay.yml) | N, D | macos-15 | `pi-replay` | `issue-1520-pi-replay` | Pinned unmodified extension executes through adapter and real Wasm/Core. |
| [profile-resolution-oracle](../.github/workflows/issue-1520-profile-resolution-oracle.yml) | R, D | ubuntu-22.04 | `original-native-comparison` | `profile-resolution-native-oracle-evidence`; `profile-resolution-original-pickles-ci-only` | Original/current Profile observations match and original source/fixture identities hold. |
| [python313-components](../.github/workflows/issue-1520-python313-components.yml) | R, D | ubuntu-22.04 | `original-five-components` | `original-five-components-and-shared-code`; `original-five-build-evidence` | Five real components, shared modules and source inventories verified; no runtime parity claim. |
| [python313-native](../.github/workflows/issue-1520-python313-native.yml) | R, D | macos-15 | `original-five-native` | `original-five-native-evidence` | Same-Core five-Pack strict replay has no unexplained differences; integrity tests alone are insufficient. |
| [python313-sharing](../.github/workflows/issue-1520-python313-sharing.yml) | R, D | ubuntu-22.04 | `original-graph-sharing` | `original-five-sharing-evidence` | Exact shared-code transformation and size checks pass; measurement is not semantic parity. |
| [python313](../.github/workflows/issue-1520-python313.yml) | R, D | ubuntu-22.04 | `pinned-producer-native` | `python313-producer-cli`; `python313-original-components`; `python313-producer-rebuild` | Pinned original producer/component build receipts pass; runtime comparison is separate. |
| [rust](../.github/workflows/issue-1520-rust.yml) | R, PR, D | ubuntu-latest, macos-latest, macos-15, ubuntu-24.04 | `foundations`, `macos-native-capture-check`, `verified-platform-runtime`, `official-python-parity`, `optional-private-sqlite-experiment`, `migration-completion` | runtime, Registry, original-Python replay and parity receipts (see YAML) | Foundation, supported runtime, original parity, optional SQL and complete results remain separate. |
| [saved-project](../.github/workflows/issue-1520-saved-project.yml) | N, D | ubuntu-22.04, macos-15 | `saved-owner-boundaries`, `saved-composer-boundaries`, `generated-source` | `saved-project-generated-source-${{ github.sha }}` | Saved-owner/composer boundaries and generated-source integrity pass; GUI product receipt is separate. |
| [schema-kernel-lock](../.github/workflows/issue-1520-schema-kernel-lock.yml) | N, D | ubuntu-22.04 | `resolve-source-lock` | `schema-kernel-source-lock` | Manifest/lock/registry checksum receipt passes; compiled/loaded/parity remain false. |
| [schema-kernel-probe](../.github/workflows/issue-1520-schema-kernel-probe.yml) | N, D | ubuntu-22.04 | `actual-extension` | `schema-kernel-build-evidence` | Selected kernel source/build/native/Wasm comparison assertions pass; no automatic product adoption. |
| [security-regressions](../.github/workflows/issue-1520-security-regressions.yml) | N, PR, D | ubuntu-22.04, macos-15 | `legacy-security` | `issue-1520-security-${{ matrix.os }}` | Every configured legacy security subset passes on both selected OSes. |
| [setup-python](../.github/workflows/issue-1520-setup-python.yml) | R, D | ubuntu-22.04, macos-15 | `setup-source-and-build`, `native-core` | `original-harness-setup-wasm-candidate`; `original-harness-setup-native-core-evidence` | Pinned Setup source/build and actual Core comparison pass separately. |
| [storage-commit-fence](../.github/workflows/issue-1520-storage-commit-fence.yml) | N, R, D | macos-15 | `actual-sqlite-epoch-fence` | `storage-commit-fence-evidence` | Actual SQLite epoch/commit/cancellation/rollback tests pass. |
| [thread-capabilities](../.github/workflows/issue-1520-thread-capabilities.yml) | R, T, D | ubuntu-22.04, macos-15 | `build-diagnostic`, `actual-diagnostic` | `thread-capabilities-candidate`; `actual-thread-capabilities-diagnostic` | Selected isolated diagnostic assertions and supervision pass; inspect expected failures. |
| [ui-clock](../.github/workflows/issue-1520-ui-clock.yml) | R, D | ubuntu-22.04 | `ui-clock-producer`, `schema-comparison` | `python313-ui-wall-clock-producer-cli`; `ui-wall-clock-producer-evidence`; `ui-wall-clock-candidate-evidence`; `ui-wall-clock-inactive-component` | Pinned wall-clock producer and original-schema comparison pass; candidate stays inactive. |
| [ui-empty-poll-helper](../.github/workflows/issue-1520-ui-empty-poll-helper.yml) | R, D | ubuntu-22.04 | `isolated-c-helper` | `ui-empty-poll-c-helper-build-evidence`; `ui-empty-poll-c-helper-inactive-binary` | Real raw C helper and source/build receipt produced; comparison is separate. |
| [ui-empty-poll-schema](../.github/workflows/issue-1520-ui-empty-poll-schema.yml) | R, D | ubuntu-22.04 | `actual-inactive-poll-schema` | `ui-empty-poll-schema-candidate-evidence`; `ui-empty-poll-schema-inactive-component` | Inactive poll candidate matches full original schema corpus in the unchanged budget. |
| [ui-empty-poll](../.github/workflows/issue-1520-ui-empty-poll.yml) | R, D | ubuntu-22.04 | `isolated-libc-build` | `ui-empty-poll-libc-build-evidence`; `ui-empty-poll-libc-inactive-binary` | Isolated pinned libc build and receipt pass; no schema/runtime parity claim. |
| [ui-monotonic-schema](../.github/workflows/issue-1520-ui-monotonic-schema.yml) | R, D | ubuntu-22.04 | `actual-monotonic-schema` | `ui-monotonic-schema-candidate-evidence`; `ui-monotonic-schema-inactive-component` | Monotonic candidate matches full original schema corpus; activation is separate. |
| [ui-monotonic](../.github/workflows/issue-1520-ui-monotonic.yml) | R, D | ubuntu-22.04 | `ui-monotonic-producer`, `schema-comparison` | `python313-ui-monotonic-clock-producer-cli`; `ui-monotonic-clock-producer-evidence`; `ui-monotonic-clock-candidate-evidence`; `ui-monotonic-clock-inactive-component` | Clock producer and actual schema comparison pass; candidate stays inactive. |
| [ui-poll-graph](../.github/workflows/issue-1520-ui-poll-graph.yml) | R, D | ubuntu-22.04 | `actual-module-graph` | `ui-empty-poll-all-module-graph-evidence` | All decoded module inputs and namespaces verified; read-only observations only. |
| [ui-poll-producers](../.github/workflows/issue-1520-ui-poll-producers.yml) | R, D | ubuntu-22.04 | `paired-producers` | `ui-empty-poll-paired-producers-inactive`; `ui-empty-poll-paired-producer-build-evidence` | Paired producers differ only in the permitted asset and retain all unchanged pins. |
| [ui-poll-reference](../.github/workflows/issue-1520-ui-poll-reference.yml) | R, D | ubuntu-22.04 | `actual-c-reference` | `ui-empty-poll-reference-evidence`; `ui-empty-poll-reference-linked-modules-inactive` | Same raw C cases observed in two genuine WASIp2 Stores with authenticated inputs. |
| [ui-rpds](../.github/workflows/issue-1520-ui-rpds.yml) | R, D | ubuntu-22.04 | `actual-rpds` | `ui-rpds-candidate-evidence`; `ui-rpds-inactive-component` | Real pinned extension builds and executes after preinitialization; candidate stays inactive. |
| [ui-schema-code-cache](../.github/workflows/issue-1520-ui-schema-code-cache.yml) | D | ubuntu-22.04 | `diagnostic-only-schema-preinit-code-cache` | `ui-schema-preinit-code-cache-diagnostic-evidence` | Selected preinit/code-cache diagnostic assertions pass; no schema parity promotion. |
| [ui-schema-exception-diagnostics](../.github/workflows/issue-1520-ui-schema-exception-diagnostics.yml) | R, D | ubuntu-22.04 | `actual-inactive-poll-schema-diagnostics` | `ui-schema-exception-diagnostics-evidence` | Selected schema exception diagnostic assertions pass; no product promotion. |
| [ui-schema](../.github/workflows/issue-1520-ui-schema.yml) | R, D | ubuntu-22.04 | `actual-schema` | `ui-schema-candidate-evidence`; `ui-schema-inactive-component` | Complete original schema comparison matches; inactive artifact is not product adoption. |
| [ui-stage-profile](../.github/workflows/issue-1520-ui-stage-profile.yml) | R, D | ubuntu-22.04 | `diagnostic-only-schema-stage-profile` | `ui-schema-stage-profile-diagnostic-evidence` | Unchanged corpus diagnostic profile and supervision pass; no parity promotion. |
| [unicode15-1](../.github/workflows/issue-1520-unicode15-1.yml) | N, D | ubuntu-22.04, macos-15 | `reference`, `native-primitives` | `unicode15-1-generated-reference`; `unicode15-1-native-observations-${{ matrix.os }}` | Fresh official-source tables and complete native primitive observations match. |

### Oracle and artifact identity

For every executed row, record the source `head_sha` separately from the original
oracle revision and any predecessor producer revision. Also record the selected
mode, actual input/output paths, bytes and SHA-256. Recompute file hashes after
download and compare them to authenticated receipts before execution. An Actions
archive digest and each decoded file digest are different checks. A green
artifact upload or an expired artifact link is not a comparison receipt.

| Evidence family | Oracle / SHA authority | What to retain and judge |
| --- | --- | --- |
| Frozen codec/seal cases | [migration/fixtures](fixtures) and [Canon vectors](../crates/tobkiri-canon/tests/vectors.rs) | Original fixture bytes, source SHA, exact test count, test log and wrapper receipt. |
| Original authority/setup/publication | Independent checkout `1cf025f1eeab31a3daa2861b1f26a025c6954b6e`; exact original dependency lock selected by each workflow | `summary.json`, native observations, comparison result, original key retention and independently inspected filesystem/cleanup. Reference-only modes do not prove native parity. |
| App schema / catalog original callers | Independent checkout `54e7da008997a3eb45876cbe18459dba9902cc9d` (capability projection uses `bf8cf14664580b7ca226b56d7bd5a311a19f44b4`) | Original cases and source/resource SHA-256, `component.build.json`, `components-build.json`, actual native comparison and ordinary Profile Flow result. |
| Archived producer / rpds | [artifact-archive-pins.json](../tools/python313-producer/artifact-archive-pins.json), authenticated by [artifact_archive.py](../tools/python313-producer/artifact_archive.py) | Original and archive run/head/job/artifact identity, provenance and all decoded file hashes. Preservation alone proves no runtime behavior. |
| Original five-Pack replay | Captured plans/source pins under [2026-10-20-finalization](../tools/python313-producer/trials/2026-10-20-finalization) and preserved-source hashes selected by the workflow | Complete source catalog size, transformed component/module hashes, same-Core replay and strict differences. The [2026-10-25 checkpoint](../docs/migration/1520/acceptance-status.md#coherent-original-five-pack-native-checkpoint-2026-10-25) attempted 215 cases with six differences; it is not a pass. |
| Poll supplier / raw C / module graph | [empty-poll-comparison-inputs.json](../tools/python313-producer/empty-poll-comparison-inputs.json), [schema-poll-reference-inputs.json](../tools/python313-producer/schema-poll-reference-inputs.json), [poll-graph-inputs.json](../tools/python313-producer/poll-graph-inputs.json) | Authenticated supplier run and archive SHA, per-file hashes, paired-producer identity and actual C/schema/module observations. Diagnostic/inactive candidates are not production artifacts. |
| Profile resolution / provider / model | Exact original ref and pins in `profile-resolution-oracle`; [Provider receipt](../packs/local.provider-registry-rust/evidence/original-python/receipt.json); [Model evidence](../packs/local.model-registry-rust/evidence) | Original/native comparison and source SHA, saved Registry records, real Wasm resolution and approved mutation. |
| Pi extension | Upstream commit, source bytes and provenance in [Pi compatibility guide](../packs/local.pi-adapter/COMPAT.md) and fixture manifests | Unmodified source hashes, adapter/component identities and actual gated replay. |
| Unicode primitives | Primary Unicode/CPython source hashes verified by [unicode15_1_reference.py](../tools/unicode15_1_reference.py) | Fresh generated tables, official normalization corpus, all-code-point observations and native comparison. |
| Real local model | Model download SHA and llama.cpp source revision in `actual-1b` | Authenticated loopback server, actual model run, stream/save/reload, cancellation, separate mock structured-tool result and terminal/cleanup receipts. |
| Packaged product | Package job's exact source and actual DMG/Wasm/Registry/sealed-runtime digests | Installed-copy Setup, trusted approval, API/model configuration, saved chat and truthful Stop. A packaged candidate or source test does not prove these GUI operations. |

Where a digest is produced by the run rather than committed in advance, retain
its producer receipt and verified byte count; do not fill in a guessed SHA.
To review a result use `gh run view "$run_id" --json headSha,event,conclusion,jobs`
and the artifact's authenticated provenance. Correlate the selected source with
`git rev-parse HEAD`; document changed files when using a local dirty checkout.
Run conclusions can include expected-failure diagnostics, so also read the
operation result described below.

### Distinct success criteria

| Check | Required result | What it does not establish |
| --- | --- | --- |
| `rust` / `foundations`, `--stage foundation` | All required static/source regressions pass at the recorded SHA. | Final migration, all supported-platform runtime jobs or Python removal. |
| `rust` / `migration-completion`, `--stage complete` | Every final boundary and migration inventory requirement passes without bypassing missing evidence. | An earlier foundation success cannot substitute for this result. |
| `native-input-stack-import-diagnostics` | The test `import_audit_diagnostic_preserves_the_original_python_stack_failure` observes the expected original-stack failure with its import/custody evidence. | Green CI means the failure was observed; it does not mean the original input stack executes successfully. |
| `bundle-catalog` / native comparison | The complete original output and read behavior match in the unchanged one-call budget. Inspect the actual operation outcome and all differences. | Source identity or successful component generation alone. |
| `bundle-catalog` / ordinary Profile Flow | Real admitted input and Flow complete the full catalog; unapproved/bypass routes are denied. | A native-only diagnostic does not prove Profile/product activation. |
| Catalog cleanup receipt | Actual Store/connection/work and retained capacity reach the documented terminal state, including failure/cancellation cases. | Cleanup can succeed after the catalog exhausts fuel. It does not turn that execution into a successful catalog result. |
| `bundle-catalog-kernel` diagnostic modes, `ui-stage-profile`, `ui-schema-code-cache`, `ui-schema-exception-diagnostics`, `thread-capabilities` | The selected diagnostic's own assertions and output/provenance pass; inspect flags and expected failures in its recipe. | No automatic promotion to production or full schema/catalog parity. |
| `schema-kernel-lock`, `artifact-archive`, producer/build-only jobs | Source/lock/checksum or artifact-production/preservation checks pass. | Compilation when not performed, actual guest execution, semantic equality or final product acceptance. |

Attach an executed result to the acceptance ledger only with its exact source,
run/job/attempt, mode, OS, oracle SHA, artifact SHA and semantic outcome. Keep
unexecuted, failed, expected-failure diagnostic and passed scopes distinct.
