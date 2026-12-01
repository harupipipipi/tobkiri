import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {resolve} from 'node:path';
import test from 'node:test';
import React from 'react';
import {renderToString} from 'react-dom/server';
import {MemoryRouter, Route, Routes} from 'react-router';
import {parseDefaultsSetupState} from '../lib/defaultsSetup';
import {DefaultsReview} from './DefaultsReview';
import {NativeSetupReview} from './NativeSetupReview';

const setupSource = readFileSync(resolve(import.meta.dirname, 'Setup.tsx'), 'utf8');
const appSource = readFileSync(resolve(import.meta.dirname, '..', 'App.tsx'), 'utf8');

test('the panel setup route renders the Defaults v4 review component', () => {
  const html = renderToString(
    <MemoryRouter initialEntries={['/setup']}>
      <Routes><Route path="/setup" element={<DefaultsReview
        setup={null}
        reviewed={false}
        activating={false}
        error={null}
        onReviewedChange={() => undefined}
        onActivate={() => undefined}
      />} /></Routes>
    </MemoryRouter>,
  );

  assert.match(html, /Tobkiri Harness setup/);
  assert.match(html, /Activate Tobkiri Harness/);
  assert.match(html, /Loading verified catalog/);
});

test('the setup component exposes verification instead of replay after an ambiguous commit', () => {
  const html = renderToString(
    <DefaultsReview
      setup={null}
      reviewed={true}
      activating={false}
      activationCommitted={true}
      error="The activation response could not be confirmed."
      onRecover={() => undefined}
      onReviewedChange={() => undefined}
      onActivate={() => undefined}
    />,
  );

  assert.match(html, /Activation was submitted; verification is required/);
  assert.match(html, /Tobkiri will check the setup status again using the existing submission/);
  assert.match(html, /Verify activation/);
  assert.match(html, /data-error-icon="activation-verification-required"/);
  assert.match(html, /lucide-clock-3/);
  assert.match(html, /aria-label="Copy activation verification status"/);
  assert.match(html, /lucide-copy/);
});

test('setup activation is explicit and followed by selected presentation materialization', () => {
  assert.match(setupSource, /activateDefaultsProfile/);
  const reviewSource = readFileSync(resolve(import.meta.dirname, 'DefaultsReview.tsx'), 'utf8');
  assert.match(reviewSource, /type="checkbox"/);
  assert.match(reviewSource, /disabled=\{!reviewed \|\| activating \|\| !canActivate\}/);
  assert.match(reviewSource, /Tobkiri will check the setup status again using the existing submission/);
  assert.match(setupSource, /PresentationSelector/);
  assert.match(setupSource, /selectPresentation/);
  assert.match(setupSource, /navigate\(panelRoutes\.home\)/);
  assert.match(setupSource, /typeof error === 'string' && error\.trim\(\)/);
  assert.match(setupSource, /refreshRuntimeHealth/);
  assert.match(setupSource, /reconcileDefaultsRuntime/);
  assert.match(setupSource, /refreshMountedRuntimeSurfaces/);
  assert.match(setupSource, /refreshPackVMDoctor\(\{reconcile: false\}\)/);
  assert.match(setupSource, /loadPacks\(false, \{skipMutationReconciliation: true\}\)/);
  assert.match(setupSource, /formatPackVMRecoveryError/);
  assert.match(setupSource, /activationInFlightRef/);
  assert.match(setupSource, /runtimeStatus.*runtime_ready/);
  assert.match(setupSource, /activateDefaultsWithRecovery/);
  assert.match(setupSource, /recoverDefaultsActivation/);
  assert.match(setupSource, /fetchAuthoritativeSetup: \(remainingMs\) => fetchDefaultsSetupState\(\{waitForRestart: true, timeoutMs: remainingMs\}\)/);
  assert.match(setupSource, /\{committedActivation: activationCommitted\}/);
});

test('activation denial remains visible and disables confirmation controls', () => {
  const fixture = JSON.parse(readFileSync(new URL(
    '../../../../tobkiri_runtime/tobkiri_protocol/fixtures/defaults_setup_v4.canonical.json',
    import.meta.url,
  ), 'utf8'));
  fixture.state = 'activation_denied';
  fixture.denial_diagnostic = 'Profile revision is stale';
  const html = renderToString(<DefaultsReview
    setup={parseDefaultsSetupState(fixture)}
    reviewed={false}
    activating={false}
    error={null}
    onReviewedChange={() => undefined}
    onActivate={() => undefined}
  />);

  assert.match(html, /Profile revision is stale/);
  assert.match(html, /data-error-icon="activation-denied"/);
  assert.match(html, /lucide-shield-alert/);
  assert.match(html, /lucide-copy/);
  assert.match(html, /disabled=""/);
});

test('presentation load failures have one reachable diagnostic with an icon and copy action', () => {
  assert.match(setupSource, /presentationError \? <div role="alert"/);
  assert.match(setupSource, /data-error-icon="presentation"/);
  assert.match(setupSource, /CopyErrorButton label="Copy presentation error" text=\{presentationError\}/);
  assert.doesNotMatch(setupSource, /role=\{presentationError \? 'alert' : 'status'\}/);
  assert.doesNotMatch(setupSource, /\{presentationError \? <AlertCircle/);
});

test('reconfirmation setup copy exposes only the Host-owned bootstrap ceremony', () => {
  const reviewSource = readFileSync(resolve(import.meta.dirname, 'DefaultsReview.tsx'), 'utf8');
  assert.match(reviewSource, /Profile reconfirmation required/);
  assert.match(reviewSource, /required_transaction/);
  assert.match(reviewSource, /Tobkiri uses the revisions, operations, and permissions shown here/);
  assert.doesNotMatch(reviewSource, /profile\.change\.(resolve|review|approve|activate)/);
});

test('review displays the exact Host confirmation and every operation binding', () => {
  const fixture = JSON.parse(readFileSync(new URL(
    '../../../../tobkiri_runtime/tobkiri_protocol/fixtures/defaults_setup_v4.canonical.json',
    import.meta.url,
  ), 'utf8'));
  const setup = parseDefaultsSetupState(fixture);
  const html = renderToString(<DefaultsReview setup={setup} reviewed={false}
    activating={false} error={null} nativeSlotGeneration={2} onReviewedChange={() => undefined}
    onActivate={() => { throw new Error('render must not activate'); }} />);
  const confirmation = setup.recommended_default_profile.confirmation;
  assert.ok(html.includes(confirmation.confirmation_digest));
  assert.ok(html.includes(`<span hidden="" data-native-setup-review-anchor="${confirmation.confirmation_digest}"`));
  assert.match(html, /<input[^>]*type="checkbox"/);
  assert.ok(html.includes(confirmation.profile_revision));
  assert.ok(html.includes(confirmation.authority_snapshot_digest));
  assert.match(html, /Check the permissions for this activation/);
  assert.match(html, /Permission state version/);
  assert.doesNotMatch(html, /authority\.snapshot|SecurityEpoch/);
  for (const binding of confirmation.bindings) {
    assert.ok(html.includes(binding.operation_id));
    assert.ok(html.includes(binding.caller_function_id));
    assert.ok(html.includes(binding.function_principal.contract_revision_digest));
    assert.ok(html.includes(binding.requested_scope_digest));
  }
  assert.match(html, /Confirmed operation bindings/);
  assert.match(html, /disabled=""/);
  assert.doesNotMatch(html, /<details[^>]*\sopen(?:\s|>)/);
});

test('isolated setup review validates the listing and exposes no activation actions', () => {
  const listing = JSON.parse(readFileSync(new URL(
    '../../../../tobkiri_runtime/tobkiri_protocol/fixtures/defaults_setup_v4.canonical.json',
    import.meta.url,
  ), 'utf8'));
  const html = renderToString(<NativeSetupReview listing={listing} />);
  const confirmation = listing.recommended_default_profile.confirmation;
  assert.ok(html.includes(confirmation.confirmation_digest));
  assert.match(html, /Confirmed operation bindings/);
  assert.match(html, /<input[^>]*type="checkbox"[^>]*disabled=""/);
  assert.match(html, /<button[^>]*disabled=""[^>]*>Activate Tobkiri Harness<\/button>/);

  listing.state = 'activation_denied';
  listing.denial_diagnostic = '<script>invalid review</script>';
  const denied = renderToString(<NativeSetupReview listing={listing} />);
  assert.ok(denied.includes('&lt;script&gt;invalid review&lt;/script&gt;'));
  assert.doesNotMatch(denied, /<script|Copy activation denial|Verify activation/);
  listing.recommended_default_profile.confirmation.confirmation_digest = 'unbound';
  const invalid = renderToString(<NativeSetupReview listing={listing} />);
  assert.match(invalid, /The Setup review could not be displayed/);
  assert.doesNotMatch(invalid, /Confirmed operation bindings|Copy setup error/);
});

test('native Setup review displays complete Core details as inert text before one confirmation', () => {
  const listing = JSON.parse(readFileSync(new URL(
    '../../../../tobkiri_runtime/tobkiri_protocol/fixtures/defaults_setup_v4.canonical.json',
    import.meta.url,
  ), 'utf8'));
  const coreReview = '{"format":"tobkiri.native-profile-review/1","definition":{"name":"Core candidate","description":"<script>not markup</script>"},"large_integer":18446744073709551615,"permissions":["filesystem.read"]}';
  const html = renderToString(<NativeSetupReview listing={listing} interactive
    coreReview={coreReview} />);
  const coreReviewIndex = html.indexOf('Core Profile review');
  const setupReviewIndex = html.indexOf('Activate Tobkiri Harness');
  assert.ok(coreReviewIndex >= 0 && coreReviewIndex < setupReviewIndex);
  assert.match(html, /aria-label="Complete Core Profile review details"/);
  assert.match(html, /&lt;script&gt;not markup&lt;\/script&gt;/);
  assert.doesNotMatch(html, /<script>not markup<\/script>/);
  assert.ok(html.includes('18446744073709551615'));
  assert.match(html, /I confirm the Core Profile review above/);
  assert.equal((html.match(/data-native-setup-confirm/g) ?? []).length, 1);
  assert.equal((html.match(/data-native-setup-reviewed/g) ?? []).length, 1);
});

test('the current GUI has no dependency on retired setup-pack routing', () => {
  assert.doesNotMatch(setupSource, /setupPack|setup_pack|\/setup\?return_to/);
  assert.doesNotMatch(appSource, /hasSelectedSetupPack|setupPacks/);
  assert.doesNotMatch(appSource, /fetchDefaultsSetupState/);
  assert.doesNotMatch(appSource, /profile_reconfirmation_required/);
});
