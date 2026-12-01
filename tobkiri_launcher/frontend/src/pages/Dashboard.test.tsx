import assert from 'node:assert/strict';
import test from 'node:test';
import {act} from 'react';
import {createRoot, type Root} from 'react-dom/client';
import {JSDOM} from 'jsdom';
import {MemoryRouter, useLocation} from 'react-router';

import {
  copyTextToClipboard,
  nextDuplicateProfileId,
  Dashboard,
} from './Dashboard';
import type {NamedProfileRegistry} from '@/src/lib/api';
import {DialogContainer} from '@/src/components/ui/DialogContainer';
import {RequestTimeoutError} from '@/src/lib/getRequestCoordinator';
import {getRuntimeDispatchStatus, setRuntimeDispatchStatus} from '@/src/lib/runtimeDispatchGate';
import {ToastContainer} from '@/src/components/ui/ToastContainer';
import {useAppStore} from '@/src/store';

function DashboardLocationProbe() {
  const location = useLocation();
  return <output data-testid="dashboard-location">{location.pathname}{location.search}{location.hash}</output>;
}

const digest = (character: string): string => `sha256:${character.repeat(64)}`;

const dashboardRequestPath = `/api/contracts/defaultspack/${encodeURIComponent('GET /api/home/dashboard')}`;

function profileRecord(profileId: string, displayName: string, revision: string) {
  const resolved = profileId === 'defaults';
  return {
    profile_id: profileId,
    profile_revision: revision,
    profile: {
      profile_id: profileId,
      display_name: displayName,
      profile_api_version: 'io.tobkiri.profile.v4',
      state: resolved ? 'resolved' : 'needs_resolution',
      mode: 'interactive',
      catalog_revision: resolved ? digest('c') : null,
      base: {
        pack_id: 'defaults-basepack',
        artifact_digest: resolved ? digest('d') : null,
        definition_revision: resolved ? digest('e') : null,
      },
      shell: resolved ? {
        provider_id: 'shell.tauri.default',
        pack_id: 'shell.tauri.default',
        artifact_digest: digest('f'),
        definition_revision: digest('1'),
      } : null,
      packs: [{pack_id: 'defaultspack', artifact_digest: resolved ? digest('2') : null}],
    },
    order: profileId === 'defaults' ? 0 : 1,
    parent_revision: null,
    tombstone: false,
    created_at: 1,
    updated_at: 1,
    legacy_ids: [],
  };
}

function profileRegistry(): NamedProfileRegistry {
  return {
    profile_registry_api_version: 'io.tobkiri.profile-registry.v4',
    generation: 1,
    active_profile_id: 'defaults',
    active_profile_revision: digest('e'),
    profiles: [
      profileRecord('defaults', 'Defaults Profile', digest('a')),
      profileRecord('research', 'Research Profile', digest('b')),
    ],
  };
}

function legacyFixtureProfileRecord(
  profileId: string,
  displayName: string,
  order: number,
): ReturnType<typeof profileRecord> {
  return {
    profile_id: profileId,
    profile_revision: digest(String(order)),
    profile: {
      profile_id: profileId,
      display_name: displayName,
      profile_api_version: 'io.tobkiri.profile.v4',
      state: 'needs_resolution',
      mode: 'interactive',
      catalog_revision: null,
      base: {pack_id: 'defaultspack', artifact_digest: null, definition_revision: null},
      shell: null,
      packs: [{pack_id: 'defaultspack', artifact_digest: null}],
    },
    order,
    parent_revision: null,
    tombstone: false,
    created_at: order,
    updated_at: order,
    legacy_ids: [profileId],
  };
}

function legacyFixtureRegistry(): NamedProfileRegistry {
  return {
    profile_registry_api_version: 'io.tobkiri.profile-registry.v4',
    generation: 7,
    active_profile_id: null,
    active_profile_revision: null,
    profiles: [
      {
        ...profileRecord('defaults', 'Tobkiri Defaults', digest('a')),
        profile: {
          ...profileRecord('defaults', 'Tobkiri Defaults', digest('a')).profile,
          base: {
            pack_id: 'defaultspack',
            artifact_digest: digest('b'),
            definition_revision: digest('c'),
          },
          catalog_revision: digest('d'),
          shell: {
            provider_id: 'shell.tauri.default',
            pack_id: 'defaultspack',
            artifact_digest: digest('e'),
            definition_revision: digest('f'),
          },
          packs: [{pack_id: 'defaultspack', artifact_digest: digest('1')}],
        },
        order: 0,
      },
      legacyFixtureProfileRecord('default-profile', 'Default Profile', 1),
      legacyFixtureProfileRecord('new-custom-profile', 'New custom profile', 2),
      legacyFixtureProfileRecord('new-custom-profile-2', 'New custom profile 2', 3),
    ],
  };
}

function createDashboardDom(): {dom: JSDOM; container: HTMLElement; root: Root} {
  const dom = new JSDOM('<!doctype html><html><body><div id="root"></div></body></html>', {
    url: 'http://localhost/panel/',
  });
  Object.defineProperties(globalThis, {
    window: {value: dom.window, configurable: true},
    document: {value: dom.window.document, configurable: true},
    navigator: {value: dom.window.navigator, configurable: true},
    localStorage: {value: dom.window.localStorage, configurable: true},
    sessionStorage: {value: dom.window.sessionStorage, configurable: true},
  });
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  const doctor = {
    ready: true,
    backend_id: 'macos-vz',
    platform: 'macos-arm64',
    instance: 'tobkiri-packvm-v4',
    reason: null,
    attestation_digest: 'a'.repeat(64),
  };
  useAppStore.setState({
    packVmDoctor: doctor,
    packVmDoctorLoading: false,
    refreshPackVMDoctor: async () => doctor,
  });
  const container = dom.window.document.querySelector<HTMLElement>('#root');
  assert.ok(container);
  return {dom, container, root: createRoot(container)};
}

function jsonResponse(data: unknown): Response {
  return new Response(JSON.stringify({success: true, data}), {
    headers: {'Content-Type': 'application/json'},
  });
}

function dashboardProjection(enabled: number) {
  return {
    packs: {total: 141, enabled, disabled: 141 - enabled},
    flows: {total: 0},
    kernel: {status: 'running', uptime: null},
    profile: null,
  };
}

function buttonByLabel(container: HTMLElement, label: string): HTMLButtonElement {
  const button = container.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`);
  assert.ok(button, `missing button ${label}`);
  return button;
}

function linkByLabel(container: HTMLElement, label: string): HTMLAnchorElement {
  const link = container.querySelector<HTMLAnchorElement>(`a[aria-label="${label}"]`);
  assert.ok(link, `missing link ${label}`);
  return link;
}

function menuItemByText(text: string): HTMLElement {
  const item = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')]
    .find((candidate) => candidate.textContent?.includes(text));
  assert.ok(item, `missing menu item ${text}`);
  return item;
}

async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

function changeControlValue(
  dom: JSDOM,
  control: HTMLInputElement | HTMLSelectElement,
  value: string,
): void {
  control.value = value;
  control.dispatchEvent(new dom.window.Event('input', {bubbles: true}));
  control.dispatchEvent(new dom.window.Event('change', {bubbles: true}));
}

test('copyTextToClipboard copies the complete runtime error message', async () => {
  let copied = '';
  const success = await copyTextToClipboard('Kernel failed to start', {
    writeText: async (text: string) => {
      copied = text;
    },
  });

  assert.equal(success, true);
  assert.equal(copied, 'Kernel failed to start');
});

test('copyTextToClipboard returns false when the clipboard is unavailable', async () => {
  const success = await copyTextToClipboard('message', undefined);
  assert.equal(success, false);
});

test('Home retries Profile failures automatically while retaining manual refresh', async (context) => {
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  const previousState = useAppStore.getState();
  const {dom, container, root} = createDashboardDom();
  let requests = 0;
  let failing = true;
  const notices: string[] = [];
  try {
    context.mock.timers.enable({apis: ['setTimeout']});
    globalThis.fetch = (async (input, init) => {
      assert.equal(new URL(String(input), 'http://localhost').pathname, '/api/v4/profiles');
      assert.equal(init?.method ?? 'GET', 'GET');
      requests += 1;
      return failing
        ? new Response(JSON.stringify({success: false, error: 'Catalog temporarily unavailable'}), {
          status: 503, headers: {'Content-Type': 'application/json'},
        })
        : jsonResponse(profileRegistry());
    }) as typeof fetch;
    useAppStore.setState({
      runtimeReady: false,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      defaultsBootstrapRequired: false,
      toasts: [],
      addToast: (message, type) => {
        notices.push(message);
        previousState.addToast(message, type);
      },
    });
    await act(async () => root.render(<MemoryRouter><Dashboard /><ToastContainer /></MemoryRouter>));
    assert.equal(requests, 1);
    assert.equal(notices.length, 1);
    assert.match(container.querySelector('[role="alert"]')?.textContent ?? '', /Catalog temporarily unavailable/);
    assert.ok(container.querySelector('button[aria-label="Refresh Home and Profiles"]'));
    assert.ok([...container.querySelectorAll('button')].some((button) => button.textContent === 'Retry'));
    assert.ok(buttonByLabel(container, 'Add Profile').disabled);

    await act(async () => context.mock.timers.tick(3_000));
    assert.match(container.querySelector('[role="alert"]')?.textContent ?? '', /Catalog temporarily unavailable/, 'Inline error retains manual retry after the toast leaves');
    await act(async () => context.mock.timers.tick(2_000));
    assert.equal(requests, 2, 'Read is retried automatically');
    assert.equal(notices.length, 1, 'The same failure does not repeat its notification');

    failing = false;
    await act(async () => context.mock.timers.tick(10_000));
    assert.equal(requests, 3);
    assert.equal(buttonByLabel(container, 'Add Profile').disabled, false);
    assert.equal(container.querySelectorAll('[data-profile-card]').length, 2);
    assert.equal(container.querySelector('[role="alert"]'), null);

    failing = true;
    await act(async () => context.mock.timers.tick(30_000));
    assert.equal(notices.length, 2, 'A new failure after recovery is announced');
    assert.equal(container.querySelectorAll('[data-profile-card]').length, 2, 'Last accepted cards stay visible');
    assert.ok(buttonByLabel(container, 'Add Profile').disabled, 'Stale catalog cannot authorize writes');
  } finally {
    await act(async () => root.unmount());
    context.mock.timers.reset();
    dom.window.close();
    for (const key of ['fetch', 'window', 'document', 'navigator', 'localStorage', 'sessionStorage', 'IS_REACT_ACT_ENVIRONMENT']) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
    useAppStore.setState(previousState, true);
  }
});

test('duplicate Profile IDs are deterministic and never privilege Defaults', () => {
  assert.equal(nextDuplicateProfileId('work-a', ['defaults', 'work-a']), 'work-a-copy');
  assert.equal(
    nextDuplicateProfileId('work-a', ['work-a-copy', 'work-a-copy-2']),
    'work-a-copy-3',
  );
});

test('Home keeps a failed Shell launch visible with phase-specific recovery actions', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;

  try {
    globalThis.fetch = (async () => jsonResponse(profileRegistry())) as typeof fetch;
    useAppStore.setState({
      isSetupDone: true,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeDisconnected: false,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      defaultsBootstrapRequired: false,
      activeProfileReady: true,
      launchReady: true,
    });
    const {dom, container, root} = createDashboardDom();
    let attempts = 0;
    (dom.window as unknown as Window & {__TAURI__?: unknown}).__TAURI__ = {
      core: {
        invoke: async (command: string) => {
          assert.equal(command, 'launch_selected_presentation');
          attempts += 1;
          if (attempts === 1) {
            throw JSON.stringify({
              code: 'RUNTIME_BACKEND_UNAVAILABLE',
              action: 'open_packs_to_prepare_packvm',
            });
          }
          if (attempts === 2) {
            throw JSON.stringify({
              code: 'RUNTIME_PREPARATION_FAILED',
              action: 'review_packs_and_retry',
            });
          }
          if (attempts === 3) {
            throw JSON.stringify({
              code: 'PROFILE_RERESOLUTION_REQUIRED',
              action: 'reactivate_or_reresolve_profile',
            });
          }
          if (attempts === 4) throw 'private launch diagnostic';
          return {message: 'Shell launched.'};
        },
      },
    };

    try {
      await act(async () => root.render(<MemoryRouter><Dashboard /></MemoryRouter>));
      await settle();
      const launch = buttonByLabel(container, 'Launch Defaults Profile');
      assert.equal(launch.disabled, false);

      await act(async () => launch.click());
      assert.equal(launch.disabled, false);
      let alert = [...container.querySelectorAll('[role="alert"]')]
        .find((element) => element.textContent?.includes('Shell launch failed.'));
      assert.ok(alert);
      assert.match(alert.textContent ?? '', /runtime backend is unavailable/);
      assert.equal(alert.querySelector<HTMLAnchorElement>('a')?.getAttribute('href'), '/packs');

      await act(async () => launch.click());
      alert = [...container.querySelectorAll('[role="alert"]')]
        .find((element) => element.textContent?.includes('Shell launch failed.'));
      assert.ok(alert);
      assert.match(alert.textContent ?? '', /could not prepare Tobkiri Harness/);
      assert.equal(alert.querySelector<HTMLAnchorElement>('a')?.getAttribute('href'), '/packs');

      await act(async () => launch.click());
      alert = [...container.querySelectorAll('[role="alert"]')]
        .find((element) => element.textContent?.includes('Shell launch failed.'));
      assert.ok(alert);
      assert.match(alert.textContent ?? '', /Review and reactivate this Profile/);
      assert.equal(
        alert.querySelector<HTMLAnchorElement>('a')?.getAttribute('href'),
        '/profile?profile_id=defaults#profile-ceremony',
      );

      await act(async () => launch.click());
      alert = [...container.querySelectorAll('[role="alert"]')]
        .find((element) => element.textContent?.includes('Shell launch failed.'));
      assert.ok(alert);
      assert.doesNotMatch(alert.textContent ?? '', /private launch diagnostic/);
      assert.equal(alert.querySelector('a'), null);

      await act(async () => launch.click());
      assert.equal(attempts, 5);
      assert.equal(
        [...container.querySelectorAll('[role="alert"]')]
          .some((element) => element.textContent?.includes('Shell launch failed.')),
        false,
      );
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home does not advertise launch on an unsupported Windows PackVM host', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  globalThis.fetch = (async () => jsonResponse(profileRegistry())) as typeof fetch;
  useAppStore.setState({
    runtimeReady: true,
    runtimeStatus: 'runtime_ready',
    hostCatalogVerified: true,
    profileCeremonyAvailable: true,
    defaultsBootstrapRequired: false,
    activeProfileReady: true,
    launchReady: true,
  });
  const {dom, container, root} = createDashboardDom();
  let launches = 0;
  (dom.window as unknown as Window & {__TAURI__?: unknown}).__TAURI__ = {
    core: {invoke: async (command: string) => {
      if (command === 'launch_selected_presentation') launches += 1;
      return {};
    }},
  };
  useAppStore.setState({
    packVmDoctor: {
      ready: false,
      backend_id: 'macos-vz',
      platform: 'windows-amd64',
      instance: 'tobkiri-packvm-v4',
      reason: 'This build can provision PackVM only on macOS on Apple Silicon.',
      attestation_digest: null,
    },
  });
  try {
    await act(async () => root.render(<MemoryRouter><Dashboard /></MemoryRouter>));
    await settle();
    const launch = buttonByLabel(container, 'Launch Defaults Profile');
    assert.equal(launch.disabled, true);
    assert.match(container.textContent ?? '', /bundled QEMU\/WHPX/);
    assert.doesNotMatch(container.textContent ?? '', /Docker/);
    assert.match(container.textContent ?? '', /Profile verified/);
    assert.ok([...container.querySelectorAll('button')].some(
      (button) => button.textContent?.includes('Windows support issue #1494'),
    ));
    await act(async () => launch.click());
    assert.equal(launches, 0);

    // A stale legacy Doctor cannot add a provisioning requirement to a
    // runtime whose current Host reports that PackVM is disabled.
    await act(async () => { useAppStore.setState({packVmDisabled: true}); });
    assert.equal(buttonByLabel(container, 'Launch Defaults Profile').disabled, false);
    assert.doesNotMatch(container.textContent ?? '', /bundled QEMU\/WHPX/);
  } finally {
    await act(async () => root.unmount());
    dom.window.close();
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home keeps the Profile catalog visible while gating ceremony in unresolved states', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;

  try {
    globalThis.fetch = (async (input) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      assert.equal(path, '/api/v4/profiles');
      return jsonResponse(profileRegistry());
    }) as typeof fetch;

    const scenarios = [
      {
        name: 'needs_setup',
        isSetupDone: false,
        runtimeDisconnected: false,
        defaultsBootstrapRequired: false,
      },
      {
        name: 'disconnected',
        isSetupDone: true,
        runtimeDisconnected: true,
        defaultsBootstrapRequired: false,
      },
      {
        name: 'empty_bootstrap',
        isSetupDone: false,
        runtimeDisconnected: false,
        defaultsBootstrapRequired: true,
      },
    ] as const;

    for (const scenario of scenarios) {
      useAppStore.setState({
        isSetupDone: scenario.isSetupDone,
        runtimeReady: false,
        runtimeStatus: scenario.name === 'disconnected' ? 'error' : 'starting',
        runtimeError: scenario.name === 'disconnected' ? 'runtime disconnected' : null,
        runtimeDisconnected: scenario.runtimeDisconnected,
        lastRuntimeHealthyAt: null,
        hostCatalogVerified: true,
        profileCeremonyAvailable: scenario.name !== 'disconnected',
        defaultsBootstrapRequired: scenario.defaultsBootstrapRequired,
        activeProfileReady: false,
        launchReady: false,
      });
      const {dom, container, root} = createDashboardDom();
      try {
        await act(async () => {
          root.render(<MemoryRouter><Dashboard /></MemoryRouter>);
        });
        await settle();

        assert.match(container.textContent ?? '', /Profiles/, scenario.name);
        assert.match(container.textContent ?? '', /Defaults Profile/, scenario.name);
        assert.match(container.textContent ?? '', /Research Profile/, scenario.name);
        const summary = container.querySelector('[aria-label="Workspace summary"]');
        assert.ok(summary);
        assert.match(summary.textContent ?? '', /Not verified/, scenario.name);
        assert.doesNotMatch(summary.textContent ?? '', /Stopped|Running/, scenario.name);
        assert.ok(container.querySelector('input[aria-label="Search Profiles"]'));

        const addProfile = [...container.querySelectorAll('button')].find(
          (button) => button.textContent?.includes('Add Profile'),
        );
        assert.ok(addProfile, `${scenario.name}: Add Profile should be visible`);
        await act(async () => { addProfile.click(); });
        assert.ok(container.querySelector('input[aria-label="New Profile ID"]'));
        assert.ok(container.querySelector('select[aria-label="Source Profile"]'));

        assert.ok(container.querySelector('[data-testid="profile-grid"]'));
        assert.equal(container.querySelectorAll('[data-profile-card]').length, 2);
        assert.ok(container.querySelector('[data-profile-card="defaults"][data-profile-status="ready"]'));
        assert.ok(container.querySelector('[data-profile-card="research"][data-profile-status="error"]'));
        assert.equal(
          container.querySelector<HTMLAnchorElement>('a[aria-label="View included Packs for Defaults Profile"]')?.getAttribute('href'),
          '/profile?profile_id=defaults#profile-closure',
        );
        assert.equal(
          container.querySelector<HTMLAnchorElement>('a[aria-label="Edit Packs for Research Profile"]')?.getAttribute('href'),
          '/profile?profile_id=research#profile-packs',
        );

        await act(async () => { buttonByLabel(container, 'Open actions for Defaults Profile').click(); });
        assert.ok(menuItemByText('Rename'));
        assert.ok(menuItemByText('Active'));
        assert.ok(menuItemByText('Duplicate'));
        const defaultsDelete = menuItemByText('Delete') as HTMLButtonElement;
        assert.equal(defaultsDelete.disabled, true);
        await act(async () => { buttonByLabel(container, 'Open actions for Defaults Profile').click(); });

        await act(async () => { buttonByLabel(container, 'Open actions for Research Profile').click(); });
        const activate = menuItemByText('Set Active') as HTMLAnchorElement;
        assert.equal(activate.getAttribute('aria-label'), 'Activate Research Profile');
        if (scenario.name !== 'needs_setup') {
          assert.equal(activate.getAttribute('aria-disabled'), 'true', scenario.name);
          assert.equal(activate.getAttribute('tabindex'), '-1', scenario.name);
        } else {
          assert.notEqual(activate.getAttribute('aria-disabled'), 'true', scenario.name);
          assert.notEqual(activate.getAttribute('tabindex'), '-1', scenario.name);
          assert.equal(activate.getAttribute('href'), '/profile?profile_id=research#profile-ceremony');
        }
        assert.match(activate.textContent ?? '', /Set Active/);
        const researchDelete = menuItemByText('Delete') as HTMLButtonElement;
        assert.equal(researchDelete.disabled, false);
        assert.equal(buttonByLabel(container, 'Launch Defaults Profile').disabled, true, scenario.name);
        await act(async () => { researchDelete.click(); });
        assert.equal(useAppStore.getState().dialog?.title, 'Delete Research Profile?');
        await act(async () => useAppStore.getState().closeDialog());
      } finally {
        await act(async () => root.unmount());
        dom.window.close();
      }
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home exposes a fresh active-none catalog without privileging Defaults', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  const originalRegistry = legacyFixtureRegistry();
  const duplicateRequests: unknown[] = [];

  try {
    globalThis.fetch = (async (input, init) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      if (path === '/api/v4/profiles/duplicate') {
        const request = JSON.parse(String(init?.body));
        duplicateRequests.push(request);
        const copy = profileRecord(request.new_profile_id, request.display_name, digest('f'));
        return jsonResponse({
          ...originalRegistry,
          generation: 8,
          profiles: [...originalRegistry.profiles, copy],
          action: 'duplicate',
          changed_profile: copy,
        });
      }
      assert.equal(path, '/api/v4/profiles');
      return jsonResponse(originalRegistry);
    }) as typeof fetch;
    useAppStore.setState({
      isSetupDone: false,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeError: null,
      runtimeDisconnected: false,
      lastRuntimeHealthyAt: null,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      activeProfileReady: false,
      launchReady: false,
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => {
        root.render(<MemoryRouter><Dashboard /></MemoryRouter>);
      });
      await settle();

      assert.ok(container.querySelector('[data-testid="profile-grid"]'));
      assert.equal(container.querySelectorAll('[data-profile-card]').length, 4);
      for (const profileId of [
        'default-profile',
        'new-custom-profile',
        'new-custom-profile-2',
        'defaults',
      ]) {
        assert.ok(container.querySelector(`[data-profile-card="${profileId}"]`), profileId);
      }
      assert.match(container.textContent ?? '', /Tobkiri Harness/);
      assert.doesNotMatch(container.textContent ?? '', /Tobkiri Defaults/);
      assert.match(container.textContent ?? '', /No active execution Profile/);
      assert.doesNotMatch(container.textContent ?? '', /unsupported v4 definition/i);
      assert.ok(container.querySelector('input[aria-label="Search Profiles"]'));
      assert.ok([...container.querySelectorAll('button')].some(
        (button) => button.textContent?.includes('Add Profile'),
      ));

      for (const displayName of [
        'Tobkiri Harness',
        'Default Profile',
        'New custom profile',
        'New custom profile 2',
      ]) {
        assert.ok(buttonByLabel(container, `Launch ${displayName}`).disabled, displayName);
        assert.ok(linkByLabel(container, `Edit Packs for ${displayName}`));
        assert.ok(linkByLabel(container, `View included Packs for ${displayName}`));
      }

      await act(async () => {
        buttonByLabel(container, 'Open actions for New custom profile').click();
      });
      const activate = menuItemByText('Set Active') as HTMLAnchorElement;
      assert.equal(activate.getAttribute('href'), '/profile?profile_id=new-custom-profile#profile-ceremony');
      assert.notEqual(activate.getAttribute('aria-disabled'), 'true');
      assert.notEqual(activate.getAttribute('tabindex'), '-1');
      assert.equal(buttonByLabel(container, 'Launch New custom profile').disabled, true);

      await act(async () => {
        buttonByLabel(container, 'Open actions for New custom profile').click();
        buttonByLabel(container, 'Open actions for Tobkiri Harness').click();
      });
      const rename = document.querySelector<HTMLButtonElement>('button[title="Rename Tobkiri Harness"]');
      assert.ok(rename);
      await act(async () => rename.click());
      const nameInput = container.querySelector<HTMLInputElement>('input[aria-label="Display name for defaults"]');
      assert.equal(nameInput?.value, 'Tobkiri Defaults');
      const cancel = [...(nameInput?.form?.querySelectorAll('button') ?? [])]
        .find((button) => button.textContent === 'Cancel');
      assert.ok(cancel);
      await act(async () => { cancel.click(); });
      await act(async () => { buttonByLabel(container, 'Open actions for Tobkiri Harness').click(); });
      await act(async () => { (menuItemByText('Duplicate') as HTMLButtonElement).click(); });
      await settle();
      assert.deepEqual(duplicateRequests, [{
        profile_id: 'defaults',
        new_profile_id: 'defaults-copy',
        display_name: 'Tobkiri Harness Copy',
        expected_profile_revision: digest('a'),
        expected_store_generation: 7,
      }]);
      assert.equal(originalRegistry.profiles[0].profile.display_name, 'Tobkiri Defaults');
      assert.match(container.textContent ?? '', /Tobkiri Harness Copy/);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home keeps browsing selection separate from active execution', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;

  try {
    globalThis.fetch = (async () => jsonResponse(profileRegistry())) as typeof fetch;
    useAppStore.setState({
      isSetupDone: false,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeError: null,
      runtimeDisconnected: false,
      lastRuntimeHealthyAt: null,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      activeProfileReady: false,
      launchReady: false,
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => {
        root.render(<MemoryRouter initialEntries={['/?profile_id=research']}><Dashboard /></MemoryRouter>);
      });
      await settle();
      const defaultsCard = container.querySelector<HTMLElement>('[data-profile-card="defaults"]');
      const researchCard = container.querySelector<HTMLElement>('[data-profile-card="research"]');
      assert.ok(defaultsCard);
      assert.ok(researchCard);
      assert.match(defaultsCard.textContent ?? '', /Active execution/);
      assert.doesNotMatch(defaultsCard.textContent ?? '', /Selected browsing/);
      assert.match(researchCard.textContent ?? '', /Selected browsing/);
      assert.doesNotMatch(researchCard.textContent ?? '', /Active execution/);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home presents the deletion confirmation without deleting a Profile', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;

  try {
    globalThis.fetch = (async () => jsonResponse(profileRegistry())) as typeof fetch;
    useAppStore.setState({
      isSetupDone: true,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeError: null,
      runtimeDisconnected: false,
      lastRuntimeHealthyAt: null,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      activeProfileReady: false,
      launchReady: false,
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => {
        root.render(<MemoryRouter><><Dashboard /><DialogContainer /></></MemoryRouter>);
      });
      await settle();
      await act(async () => { buttonByLabel(container, 'Open actions for Research Profile').click(); });
      await act(async () => { menuItemByText('Delete').click(); });
      assert.equal(container.querySelector('[role="alertdialog"] h2')?.textContent, 'Delete Research Profile?');
      assert.equal(useAppStore.getState().dialog?.title, 'Delete Research Profile?');
      assert.ok(container.textContent?.includes('Keep Profile'));
      assert.ok(container.textContent?.includes('Delete Profile'));
      assert.equal(container.querySelector('[data-profile-card="research"]') !== null, true);
    } finally {
      await act(async () => useAppStore.getState().closeDialog());
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home requires an explicit source Profile and does not use registry order for Add', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  const requests: Array<{path: string; method: string; body: Record<string, unknown> | null}> = [];
  const reordered = profileRegistry();
  reordered.profiles = [...reordered.profiles].reverse();

  try {
    globalThis.fetch = (async (input, init) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      const method = init?.method ?? 'GET';
      const body = typeof init?.body === 'string' ? JSON.parse(init.body) as Record<string, unknown> : null;
      requests.push({path, method, body});
      if (path === '/api/v4/profiles') return jsonResponse(reordered);
      assert.equal(path, '/api/v4/profiles/create');
      assert.equal(method, 'POST');
      assert.equal(body?.source_profile_id, 'research');
      return jsonResponse({
        ...reordered,
        generation: 2,
        profiles: [...reordered.profiles, profileRecord('new-profile', 'New Profile', digest('9'))],
      });
    }) as typeof fetch;
    useAppStore.setState({
      isSetupDone: false,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeError: null,
      runtimeDisconnected: false,
      lastRuntimeHealthyAt: null,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      activeProfileReady: false,
      launchReady: false,
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => {
        root.render(<MemoryRouter><Dashboard /><DashboardLocationProbe /></MemoryRouter>);
      });
      await settle();
      await act(async () => {
        buttonByLabel(container, 'Add Profile').click();
      });

      const source = container.querySelector<HTMLSelectElement>('select[aria-label="Source Profile"]');
      assert.ok(source);
      assert.equal(source.value, '');
      assert.deepEqual(
        [...source.options].map((option) => option.value),
        ['', 'defaults', 'research'],
      );
      const createButton = [...container.querySelectorAll<HTMLButtonElement>('button')]
        .find((button) => button.textContent?.includes('Create') && button.form?.id === 'add-profile-form');
      assert.ok(createButton);

      const profileIdInput = container.querySelector<HTMLInputElement>('input[aria-label="New Profile ID"]');
      const profileNameInput = container.querySelector<HTMLInputElement>('input[aria-label="New Profile name"]');
      assert.ok(profileIdInput);
      assert.ok(profileNameInput);
      assert.equal(createButton.disabled, true, 'source selection is required before create');
      await act(async () => {
        changeControlValue(dom, source, 'research');
      });
      assert.equal(source.value, 'research');
      assert.equal(createButton.disabled, false);
      await act(async () => {
        changeControlValue(dom, profileIdInput, 'new-profile');
      });
      await act(async () => {
        changeControlValue(dom, profileNameInput, 'New Profile');
      });
      assert.equal(profileIdInput.value, 'new-profile');
      assert.equal(profileNameInput.value, 'New Profile');

      await act(async () => {
        createButton.click();
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
      await settle();

      assert.ok(requests.some((request) => request.path === '/api/v4/profiles/create'));
      assert.ok(
        container.querySelector('[data-profile-card="new-profile"]'),
        `text=${container.textContent} requests=${JSON.stringify(requests)}`,
      );
      assert.equal(container.querySelector('#add-profile-form'), null);
      assert.equal(container.querySelector('[data-testid="dashboard-location"]')?.textContent,
        '/profile?profile_id=new-profile#profile-packs');
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home keeps a verified catalog writable after a rejected Profile mutation', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  let updateRequests = 0;
  let updatePayload: Record<string, unknown> | null = null;

  try {
    globalThis.fetch = (async (input, init) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      if (path === '/api/v4/profiles') return jsonResponse(profileRegistry());
      assert.equal(path, '/api/v4/profiles/update');
      assert.equal(init?.method, 'POST');
      updateRequests += 1;
      updatePayload = typeof init?.body === 'string'
        ? JSON.parse(init.body) as Record<string, unknown>
        : null;
      return new Response(JSON.stringify({success: false, error: 'revision conflict'}), {
        headers: {'Content-Type': 'application/json'},
        status: 409,
      });
    }) as typeof fetch;
    useAppStore.setState({
      isSetupDone: true,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeError: null,
      runtimeDisconnected: false,
      lastRuntimeHealthyAt: null,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      activeProfileReady: false,
      launchReady: false,
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => {
        root.render(<MemoryRouter><Dashboard /></MemoryRouter>);
      });
      await settle();
      await act(async () => {
        buttonByLabel(container, 'Open actions for Research Profile').click();
      });
      await act(async () => {
        menuItemByText('Rename').click();
      });

      const nameInput = container.querySelector<HTMLInputElement>('input[aria-label="Display name for research"]');
      assert.ok(nameInput);
      await act(async () => {
        changeControlValue(dom, nameInput, 'Research Renamed');
      });
      await act(async () => {
        nameInput.closest('form')?.dispatchEvent(
          new dom.window.Event('submit', {bubbles: true, cancelable: true}),
        );
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
      await settle();

      assert.equal(updateRequests, 1);
      assert.equal(updatePayload?.display_name, 'Research Renamed');
      assert.match(container.textContent ?? '', /revision conflict/);
      assert.equal(buttonByLabel(container, 'Add Profile').disabled, false);
      assert.equal(
        linkByLabel(container, 'Edit Packs for Research Profile').getAttribute('href'),
        '/profile?profile_id=research#profile-packs',
      );
      await act(async () => {
        buttonByLabel(container, 'Open actions for Research Profile').click();
      });
      assert.equal((menuItemByText('Duplicate') as HTMLButtonElement).disabled, false);
      assert.equal((menuItemByText('Delete') as HTMLButtonElement).disabled, false);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home blocks reentrant Profile mutations and releases only the matching busy operation', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  let updateRequests = 0;
  let releaseUpdate!: (response: Response) => void;
  const pendingUpdate = new Promise<Response>((resolve) => { releaseUpdate = resolve; });

  try {
    globalThis.fetch = (async (input, init) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      if (path === '/api/v4/profiles') return jsonResponse(profileRegistry());
      assert.equal(path, '/api/v4/profiles/update');
      assert.equal(init?.method, 'POST');
      updateRequests += 1;
      return pendingUpdate;
    }) as typeof fetch;
    useAppStore.setState({
      isSetupDone: true,
      runtimeReady: false,
      runtimeStatus: 'starting',
      runtimeError: null,
      runtimeDisconnected: false,
      lastRuntimeHealthyAt: null,
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      activeProfileReady: false,
      launchReady: false,
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => {
        root.render(<MemoryRouter><Dashboard /></MemoryRouter>);
      });
      await settle();
      await act(async () => { buttonByLabel(container, 'Open actions for Research Profile').click(); });
      await act(async () => { menuItemByText('Rename').click(); });

      const nameInput = container.querySelector<HTMLInputElement>('input[aria-label="Display name for research"]');
      assert.ok(nameInput);
      await act(async () => {
        changeControlValue(dom, nameInput, 'Research Renamed');
      });
      const form = nameInput.closest('form');
      assert.ok(form);
      await act(async () => {
        form.dispatchEvent(new dom.window.Event('submit', {bubbles: true, cancelable: true}));
        form.dispatchEvent(new dom.window.Event('submit', {bubbles: true, cancelable: true}));
        await Promise.resolve();
      });

      assert.equal(updateRequests, 1, 'only the first mutation may reach the Host');
      assert.equal(buttonByLabel(container, 'Add Profile').disabled, true);
      await act(async () => { buttonByLabel(container, 'Open actions for Defaults Profile').click(); });
      assert.equal((menuItemByText('Duplicate') as HTMLButtonElement).disabled, true);

      const updated = profileRegistry();
      updated.generation = 2;
      updated.profiles[1] = profileRecord('research', 'Research Renamed', digest('b'));
      await act(async () => {
        releaseUpdate(jsonResponse(updated));
        await pendingUpdate;
      });
      await settle();

      assert.equal(buttonByLabel(container, 'Add Profile').disabled, false);
      assert.match(container.textContent ?? '', /Research Renamed/);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home waits for the verified Host catalog and reloads Profiles after readiness recovers', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  let profileReads = 0;
  let finishLateRead: ((response: Response) => void) | undefined;

  try {
    globalThis.fetch = (async (input) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      assert.equal(path, '/api/v4/profiles');
      profileReads += 1;
      if (profileReads === 1) {
        throw new RequestTimeoutError('GET request timed out after 30000ms: /api/v4/profiles');
      }
      if (profileReads === 2) {
        return new Promise<Response>((resolve) => { finishLateRead = resolve; });
      }
      return jsonResponse(profileRegistry());
    }) as typeof fetch;
    useAppStore.setState({
      runtimeReady: false,
      runtimeStatus: 'starting',
      hostCatalogVerified: false,
      profileCeremonyAvailable: false,
      packTogglePending: {},
    });
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => root.render(<MemoryRouter><Dashboard /></MemoryRouter>));
      await settle();
      assert.equal(profileReads, 0, 'do not compete with cold-start catalog verification');

      await act(async () => useAppStore.setState({hostCatalogVerified: true}));
      await settle();
      assert.equal(profileReads, 1);
      assert.match(container.textContent ?? '', /GET request timed out/);

      await act(async () => useAppStore.setState({hostCatalogVerified: false}));
      await settle();
      assert.equal(profileReads, 1, 'readiness loss must not start another Profile read');
      await act(async () => useAppStore.setState({hostCatalogVerified: true}));
      await settle();
      assert.equal(profileReads, 2, 'verified readiness recovery must refresh the failed read');

      await act(async () => useAppStore.setState({hostCatalogVerified: false}));
      await act(async () => {
        assert.ok(finishLateRead);
        finishLateRead(jsonResponse(profileRegistry()));
      });
      await settle();
      assert.doesNotMatch(container.textContent ?? '', /Defaults Profile/,
        'a response from before readiness loss must not restore the catalog');
      await act(async () => useAppStore.setState({hostCatalogVerified: true}));
      await settle();
      assert.equal(profileReads, 3);
      assert.match(container.textContent ?? '', /Defaults Profile/);
      assert.doesNotMatch(container.textContent ?? '', /GET request timed out/);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home shows Updating Profile on navigation during a Pack toggle and reloads both projections afterward', async () => {
  const previousState = useAppStore.getState();
  const previousDispatchStatus = getRuntimeDispatchStatus();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  const reads: string[] = [];

  try {
    globalThis.fetch = (async (input) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      reads.push(path);
      if (path === dashboardRequestPath) return jsonResponse(dashboardProjection(37));
      if (path === '/api/v4/profiles') return jsonResponse(profileRegistry());
      throw new Error(`Unexpected request: ${path}`);
    }) as typeof fetch;
    useAppStore.setState({
      runtimeReady: true,
      runtimeStatus: 'runtime_ready',
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      defaultsBootstrapRequired: false,
      packTogglePending: {'catalog-pack': true},
    });
    setRuntimeDispatchStatus('runtime_ready');
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => root.render(<MemoryRouter><Dashboard /></MemoryRouter>));
      await settle();
      assert.deepEqual(reads, []);
      assert.match(container.textContent ?? '', /Updating Profile/);
      assert.equal(container.querySelector('[role="alert"]'), null);

      await act(async () => useAppStore.setState({packTogglePending: {}}));
      await settle();
      assert.deepEqual(reads.sort(), [dashboardRequestPath, '/api/v4/profiles'].sort());
      assert.match(container.querySelector('[aria-label="Workspace summary"]')?.textContent ?? '', /37/);
      assert.match(container.textContent ?? '', /Defaults Profile/);
      assert.doesNotMatch(container.textContent ?? '', /Updating Profile/);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    setRuntimeDispatchStatus(previousDispatchStatus);
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home treats only in-flight Pack transition timeouts as pending and then recovers without manual Refresh', async () => {
  const previousState = useAppStore.getState();
  const previousDispatchStatus = getRuntimeDispatchStatus();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  let rejectDashboard: ((error: Error) => void) | undefined;
  let rejectProfiles: ((error: Error) => void) | undefined;
  let stableTimeout = false;
  const counts = {dashboard: 0, profiles: 0};

  try {
    globalThis.fetch = ((input) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      if (path === dashboardRequestPath) {
        counts.dashboard += 1;
        if (counts.dashboard === 1) {
          return new Promise<Response>((_resolve, reject) => { rejectDashboard = reject; });
        }
        return stableTimeout
          ? Promise.reject(new RequestTimeoutError('GET request timed out after 30000ms: dashboard'))
          : Promise.resolve(jsonResponse(dashboardProjection(37)));
      }
      if (path === '/api/v4/profiles') {
        counts.profiles += 1;
        if (counts.profiles === 1) {
          return new Promise<Response>((_resolve, reject) => { rejectProfiles = reject; });
        }
        return stableTimeout
          ? Promise.reject(new RequestTimeoutError('GET request timed out after 30000ms: profiles'))
          : Promise.resolve(jsonResponse(profileRegistry()));
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    }) as typeof fetch;
    useAppStore.setState({
      runtimeReady: true,
      runtimeStatus: 'runtime_ready',
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      defaultsBootstrapRequired: false,
      packTogglePending: {},
    });
    setRuntimeDispatchStatus('runtime_ready');
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => root.render(<MemoryRouter><Dashboard /></MemoryRouter>));
      assert.equal(counts.dashboard, 1);
      assert.equal(counts.profiles, 1);
      await act(async () => useAppStore.setState({packTogglePending: {'catalog-pack': true}}));
      await act(async () => {
        assert.ok(rejectDashboard);
        assert.ok(rejectProfiles);
        rejectDashboard(new RequestTimeoutError('GET request timed out after 30000ms: dashboard'));
        rejectProfiles(new RequestTimeoutError('GET request timed out after 30000ms: profiles'));
      });
      await settle();
      assert.match(container.textContent ?? '', /Updating Profile/);
      assert.doesNotMatch(container.textContent ?? '', /GET request timed out/);
      assert.equal(container.querySelector('[role="alert"]'), null);

      await act(async () => useAppStore.setState({packTogglePending: {}}));
      await settle();
      assert.equal(counts.dashboard, 2);
      assert.equal(counts.profiles, 2);
      assert.match(container.querySelector('[aria-label="Workspace summary"]')?.textContent ?? '', /37/);
      assert.match(container.textContent ?? '', /Defaults Profile/);

      stableTimeout = true;
      await act(async () => buttonByLabel(container, 'Refresh Home and Profiles').click());
      await settle();
      assert.equal(counts.dashboard, 3);
      assert.equal(counts.profiles, 3);
      assert.equal([...container.querySelectorAll('[role="alert"]')].filter((node) =>
        node.textContent?.includes('GET request timed out')).length, 2);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    setRuntimeDispatchStatus(previousDispatchStatus);
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});

test('Home discards an old successful GET that finishes during the Pack Profile transition', async () => {
  const previousState = useAppStore.getState();
  const previousDispatchStatus = getRuntimeDispatchStatus();
  const previousFetch = globalThis.fetch;
  const previousWindow = globalThis.window;
  const previousDocument = globalThis.document;
  const previousNavigator = globalThis.navigator;
  const previousLocalStorage = (globalThis as typeof globalThis & {localStorage?: unknown}).localStorage;
  const previousSessionStorage = (globalThis as typeof globalThis & {sessionStorage?: unknown}).sessionStorage;
  let resolveOldDashboard: ((response: Response) => void) | undefined;
  let resolveOldProfiles: ((response: Response) => void) | undefined;
  const counts = {dashboard: 0, profiles: 0};

  try {
    globalThis.fetch = ((input) => {
      const path = new URL(String(input), 'http://localhost').pathname;
      if (path === dashboardRequestPath) {
        counts.dashboard += 1;
        return counts.dashboard === 1
          ? new Promise<Response>((resolve) => { resolveOldDashboard = resolve; })
          : Promise.resolve(jsonResponse(dashboardProjection(37)));
      }
      if (path === '/api/v4/profiles') {
        counts.profiles += 1;
        return counts.profiles === 1
          ? new Promise<Response>((resolve) => { resolveOldProfiles = resolve; })
          : Promise.resolve(jsonResponse(profileRegistry()));
      }
      return Promise.reject(new Error(`Unexpected request: ${path}`));
    }) as typeof fetch;
    useAppStore.setState({
      runtimeReady: true,
      runtimeStatus: 'runtime_ready',
      hostCatalogVerified: true,
      profileCeremonyAvailable: true,
      defaultsBootstrapRequired: false,
      packTogglePending: {},
    });
    setRuntimeDispatchStatus('runtime_ready');
    const {dom, container, root} = createDashboardDom();
    try {
      await act(async () => root.render(<MemoryRouter><Dashboard /></MemoryRouter>));
      await act(async () => useAppStore.setState({packTogglePending: {'catalog-pack': true}}));
      await act(async () => {
        assert.ok(resolveOldDashboard);
        assert.ok(resolveOldProfiles);
        const oldRegistry = profileRegistry();
        oldRegistry.profiles[1] = profileRecord('research', 'Old Research Profile', digest('b'));
        resolveOldDashboard(jsonResponse(dashboardProjection(36)));
        resolveOldProfiles(jsonResponse(oldRegistry));
      });
      await settle();
      assert.match(container.textContent ?? '', /Updating Profile/);
      assert.doesNotMatch(container.textContent ?? '', /Old Research Profile/);
      assert.doesNotMatch(container.querySelector('[aria-label="Workspace summary"]')?.textContent ?? '', /36/);

      await act(async () => useAppStore.setState({packTogglePending: {}}));
      await settle();
      assert.equal(counts.dashboard, 2);
      assert.equal(counts.profiles, 2);
      assert.match(container.querySelector('[aria-label="Workspace summary"]')?.textContent ?? '', /37/);
      assert.match(container.textContent ?? '', /Research Profile/);
      assert.doesNotMatch(container.textContent ?? '', /Old Research Profile/);
    } finally {
      await act(async () => root.unmount());
      dom.window.close();
    }
  } finally {
    setRuntimeDispatchStatus(previousDispatchStatus);
    globalThis.fetch = previousFetch;
    Object.defineProperties(globalThis, {
      window: {value: previousWindow, configurable: true},
      document: {value: previousDocument, configurable: true},
      navigator: {value: previousNavigator, configurable: true},
      localStorage: {value: previousLocalStorage, configurable: true},
      sessionStorage: {value: previousSessionStorage, configurable: true},
    });
    useAppStore.setState(previousState, true);
  }
});
