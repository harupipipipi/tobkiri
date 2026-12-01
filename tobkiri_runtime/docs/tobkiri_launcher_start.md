# Tobkiri Launcher start guide

Tobkiri Launcher is the desktop shell for the Tobkiri runtime. The packaged
macOS app can be opened from Finder. For source development in a checkout,
start it from `tobkiri_launcher/frontend` so the shell can find and launch the
local runtime kernel. The interface displays **Tobkiri Harness**. Existing
Profiles and Launcher API values use the compatibility identifiers `defaults`
and `defaultspack`.

## Open an already built Launcher on Windows

If the Launcher has already been built in this checkout, it can be started
without a terminal:

1. Open File Explorer and navigate to the checkout's
   `tobkiri_launcher\src-tauri\target\x86_64-pc-windows-msvc\debug` folder.
2. Double-click `tobkiri-launcher.exe`.
3. If setup is offered, choose **Open Setup**, review the listed Profile,
   select its confirmation checkbox, and choose **Activate Tobkiri Harness**.
   Submit it only once. Verification can take several minutes while
   the Host restarts; if **Verify activation** becomes available, choose it.
   Do not submit the Profile again while verification is pending. An existing
   active Profile may hide **Open Setup**. If the Launcher instead reports a
   stale Profile revision or unavailable Host Pack service, stop and record
   that error; this is not a verified activation or a usable Pack catalog.

The current Windows build can activate a Profile but cannot provision the
PackVM needed to launch Defaultspack Chat and Pack functions. Home disables
**Launch** and links to [Windows PackVM support issue #1494](https://github.com/harupipipipi/tobkiri/issues/1494).
Docker Desktop exposing `/dev/kvm` to Linux containers does not provide this
Launcher with a Windows PackVM backend. Use the Apple Silicon macOS package
below for a complete GUI and PackVM test until Windows support is implemented.

The executable exists only after the Windows development build has completed.
An executable left in this folder can predate the current checkout. Its version
label does not identify the source commit, so an old executable cannot prove
current-HEAD behavior. Build the intended revision before acceptance testing.
For a normal installed copy, open **Tobkiri Launcher** from the Start menu.

## Open a packaged Launcher on Apple Silicon macOS

Use a completed macOS DMG installer. The ordinary release DMG contains
**Tobkiri Launcher.app**. A DMG downloaded from the **Desktop Installers**
workflow contains **Tobkiri Launcher CI E2E.app** and is marked
non-publishable; use it only to test that workflow's build. These packaged apps
include the signed PackVM helper and its provisioning manifests. For a local
**Tobkiri Launcher Developer.app**, use the complete source build command below
to include and verify those files.

1. In Finder, double-click the DMG, then drag the app onto its **Applications**
   shortcut. Open **Applications** in Finder and double-click the copied app.
   This distribution is ad-hoc signed and not notarized. If macOS blocks the
   first open, and you trust the copy you downloaded, use **System Settings** →
   **Privacy & Security** → **Open Anyway**, then confirm **Open**. See
   [Apple's instructions](https://support.apple.com/en-us/102445).
2. In the Launcher, choose **Open Setup**. Review the Profile, select
   its confirmation checkbox, and choose **Activate Tobkiri Harness**. If
   prompted, choose **Verify activation**.
3. Open **Packs** → **Tobkiri Host Pack Control** and find **PackVM lifecycle**.
   On Apple Silicon, choose
   **Prepare plan** if the doctor says **Not ready**. Review the displayed image
   source, size, digests, and required free space. The guest image is not in
   the DMG; first-time provisioning may download the pinned 3 GiB image.
4. If the plan is available and you agree with those facts, select its approval
   checkbox, choose **Record explicit consent**, then **Provision PackVM**.
   Wait for provisioning to finish and for the doctor to show
   **Healthy and attested**. If it remains **Not ready**, read the displayed
   reason before trying again.
5. Return to **Home** and choose **Launch Tobkiri Harness** to open the
   Defaultspack interface.

The installer workflow checks the packaged helper and Launcher startup, but a
successful workflow does not by itself show that a PackVM guest can boot on
your Mac. Follow the in-app status for that device.

## Reconcile a verified activation or review bundled additions

If Setup reports **Activation is verified; runtime surfaces need
reconciliation**, choose **Retry runtime reconciliation**. It rereads the
committed Profile and refreshes runtime health and Pack projections. The
legacy runtime also checks the PackVM doctor. Setup resubmission belongs to a
new Profile review.

If Setup offers **Include new bundled Profile Packs and operation bindings**,
select it only to review those additions. Setup refreshes the proposed
Profile and clears the previous confirmation. Review the updated Packs and
bindings, then confirm the new review before choosing **Activate Tobkiri
Harness**.

If Setup cannot verify the active Profile or the Host reports a stale
revision, stop at the error and copy the displayed details. Wait until Setup
can confirm the committed Profile before launching the Harness.

## Build and start from source

For a complete Apple Silicon macOS desktop without Docker, first install the
root README dependencies, including the repo `.venv`, then run:

```bash
source .venv/bin/activate
cd tobkiri_launcher/frontend
npm ci
npm run desktop
```

This builds the current checkout as **Tobkiri Launcher Developer.app**, stages
and ad-hoc signs the native PackVM helper, and verifies its manifest and code
signature before launching. It uses the existing development authority checks
and separate development data. Commit source edits before starting so the
Defaults bundle can be bound to the exact source commit. Use the same command
again after changing source. `npm run desktop -- --build-only` prepares the app
without opening it.

For later starts without source changes, open the built app from the repo root:

```bash
open "tobkiri_launcher/src-tauri/target/aarch64-apple-darwin/debug/bundle/macos/Tobkiri Launcher Developer.app"
```

Keep the checkout and `.venv` in place. This starts the existing verified build
and retains its development Profile and PackVM data without another build.

Complete **Open Setup**, then open **Packs → Tobkiri Host Pack Control →
PackVM lifecycle → Prepare plan**, review and approve the plan, and provision
PackVM. After it reports **Healthy and attested**, use
**Home → Launch Tobkiri Harness**. A visible
Launcher window alone does not mean the Defaults runtime is ready.

The raw `npm run tauri -- dev` command remains available for Launcher UI
iteration, but does not bundle the native PackVM helper. It is not the complete
Docker-free desktop startup path.

The launcher owns the kernel bootstrap and panel connection. `defaultspack`
is opened from the launcher after the panel is ready; starting a second
kernel manually can cause bootstrap `401` responses or a blank panel.

For current Host checks and PackVM diagnostics, see the
[operations guide](./operations.md#トラブルシューティング). The older
[Rumi Viewer start guide](./rumi_viewer_start.md) is retained as history; its
`Open Defaultspack` flow and development commands do not describe the current
Tobkiri Launcher procedure.

If PackVM reports a changed storage device number, use **Prepare plan** in its
lifecycle panel. A storage re-registration proposal is available only when the
authenticated registration, directory paths and inodes, private ownership, and
original image still verify. Review both storage locations and the previous and
current device numbers. Legacy registrations contain no volume UUID, so these
checks cannot establish whether storage was moved or restored.

Only if you recognize the displayed storage, select the additional storage
confirmation as well as the registration confirmation, then record consent and
update the registration once. This retains the original registration and leaves
the image, VM disks, firmware, domain files, and user data in place. It does not
start or restart a VM. A changed path, inode, owner, or image remains unavailable;
do not edit the attestation or delete the VM to work around that refusal.
