import assert from 'node:assert/strict';
import test from 'node:test';
import {act} from 'react';
import {createRoot, type Root} from 'react-dom/client';
import {JSDOM} from 'jsdom';
import {MemoryRouter} from 'react-router';

import type {ApiPresentationState} from '@/src/lib/apiTypes';
import {useAppStore} from '@/src/store';
import {ShellLaunchCard} from './ShellLaunchCard';

const state = (status: 'materialized' | 'blocked'): ApiPresentationState => ({
  catalog: {
    schema: 'io.tobkiri.launcher.presentation-catalog.v1',
    generator: 'test',
    generator_version: '1.0.0',
    default_profile_id: 'defaults-modern',
    default_profile_source: 'profiles/defaults-modern.profile.yaml',
    default_profile_digest: 'sha256:profile',
    default_selection: {
      base_pack_id: 'defaults-basepack',
      shell_provider_id: 'shell.tauri.default',
    },
    contract_revisions: [],
    source_manifest_digests: {},
    base_packs: [],
    shell_providers: [{
      provider_id: 'shell.tauri.default',
      display_name: 'Tobkiri Desktop Shell',
      contract_id: 'app.shell.v1',
      contract_revision_digest: 'sha256:shell',
      experience_role: 'shell',
      presentation_kind: 'packaged_process',
      presentation_family: 'graphical',
      technology: 'tauri',
      capabilities: ['navigation', 'commands'],
      consumes_contracts: ['conversation.turn.v1'],
      contributions: [],
      artifact_variants: [],
      artifact: null,
      approval: {
        state: 'verified',
        provider_trust: 'verified',
        grant_state: 'available',
        authority_mode: 'lease_only',
        execution_domain: 'shell',
        effect_scope: ['conversation.turn.v1'],
        blast_radius: 'selected shell',
      },
    }],
    generated_at: 1,
  },
  selection: {
    base_pack_id: 'defaults-basepack',
    shell_provider_id: 'shell.tauri.default',
  },
  materialization: {
    status,
    base_pack_id: 'defaults-basepack',
    shell_provider_id: 'shell.tauri.default',
    selected_contributions: [],
    artifact: null,
    reason: status === 'blocked' ? 'surface disabled by test state' : null,
  },
});

function createSurface(): {dom: JSDOM; container: HTMLElement; root: Root} {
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
  const invokeCalls: string[] = [];
  Object.defineProperty(dom.window, '__TAURI__', {
    configurable: true,
    value: {
      core: {
        invoke: async (command: string) => {
          invokeCalls.push(command);
          if (command === 'get_presentation_catalog') return state('materialized');
          return {
            status: 'launched',
            provider_id: 'shell.tauri.default',
            artifact_id: 'shell-arm64',
            message: 'Research A launched',
          };
        },
      },
    },
  });
  const container = dom.window.document.querySelector<HTMLElement>('#root');
  assert.ok(container);
  const root = createRoot(container);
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
  (dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls = invokeCalls;
  return {dom, container, root};
}

async function renderCard(root: Root): Promise<void> {
  await act(async () => {
    root.render(
      <MemoryRouter>
        <ShellLaunchCard
          profileDisplayName="Research A"
          profileId="work-a"
          runtimeReady
        />
      </MemoryRouter>,
    );
    await Promise.resolve();
  });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

test('selected Shell exposes the Profile launch action', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  const toasts: string[] = [];
  useAppStore.setState({
    addToast: (message, type) => {
      if (type === 'success') toasts.push(message);
    },
  });

  try {
    await renderCard(root);
    const button = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.ok(button);
    assert.equal(button.disabled, false);
    await act(async () => button.click());
    assert.match(container.textContent ?? '', /Tobkiri Desktop Shell/);
    assert.deepEqual(
      (dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls,
      ['get_presentation_catalog', 'launch_selected_presentation'],
    );
    assert.deepEqual(toasts, ['Research A launched']);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('selected Shell shows a sanitized native launch rejection', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  Object.defineProperty(dom.window, '__TAURI__', {
    configurable: true,
    value: {
      core: {
        invoke: async (command: string) => {
          if (command === 'get_presentation_catalog') return state('materialized');
          throw 'selected presentation could not be launched';
        },
      },
    },
  });

  try {
    await renderCard(root);
    const button = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.ok(button);
    await act(async () => button.click());
    assert.match(container.textContent ?? '', /selected presentation could not be launched/);
    assert.doesNotMatch(container.textContent ?? '', /could not verify the selected Profile launch surface/);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('disabled selected Shell keeps Profile launch unavailable', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  Object.defineProperty(dom.window, '__TAURI__', {
    configurable: true,
    value: {
      core: {
        invoke: async (command: string) => {
          if (command === 'get_presentation_catalog') return state('blocked');
          throw new Error('launch must not be called');
        },
      },
    },
  });

  try {
    await renderCard(root);
    const button = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.ok(button);
    assert.equal(button.disabled, true);
    assert.match(container.textContent ?? '', /surface disabled by test state/);
    await act(async () => button.click());
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('Profile launch does not require an optional Conversation contribution', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  const originalFetch = globalThis.fetch;
  const fetchCalls: string[] = [];
  globalThis.fetch = (async (input) => {
    fetchCalls.push(String(input));
    throw new Error('frontend catalog must not be requested');
  }) as typeof fetch;

  try {
    await renderCard(root);
    const button = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.ok(button);
    assert.equal(button.disabled, false);
    await act(async () => button.click());
    assert.deepEqual(fetchCalls, []);
    assert.deepEqual((dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls, [
      'get_presentation_catalog',
      'launch_selected_presentation',
    ]);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    globalThis.fetch = originalFetch;
    dom.window.close();
  }
});

test('unsupported Windows PackVM doctor disables Shell launch and links the issue', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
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
    await renderCard(root);
    const launch = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.ok(launch?.disabled);
    assert.match(container.textContent ?? '', /bundled QEMU\/WHPX/);
    assert.doesNotMatch(container.textContent ?? '', /Docker/);
    const issue = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Windows support issue #1494'),
    );
    assert.ok(issue);
    await act(async () => issue.click());
    assert.deepEqual((dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls, [
      'get_presentation_catalog', 'open_external_url',
    ]);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('unknown PackVM doctor leaves launch preparation to the Host', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  useAppStore.setState({
    packVmDoctor: null,
    refreshPackVMDoctor: async () => null,
  });
  try {
    await renderCard(root);
    const launch = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.equal(launch?.disabled, false);
    assert.match(container.textContent ?? '', /Shell verified/);
    assert.deepEqual((dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls, [
      'get_presentation_catalog',
    ]);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('VM-disabled Shell launches without requesting the legacy doctor', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  let doctorCalls = 0;
  useAppStore.setState({
    packVmDisabled: true,
    packVmDoctor: null,
    refreshPackVMDoctor: async () => { doctorCalls += 1; return null; },
  });
  try {
    await renderCard(root);
    const launch = container.querySelector<HTMLButtonElement>('button[aria-label="Launch Research A"]');
    assert.ok(launch);
    assert.equal(launch.disabled, false);
    await act(async () => launch.click());
    assert.equal(doctorCalls, 0);
    assert.deepEqual((dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls, [
      'get_presentation_catalog', 'launch_selected_presentation',
    ]);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('recoverable macOS PackVM state guides the user without blocking launch', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  useAppStore.setState({
    packVmDoctor: {
      ready: false,
      backend_id: 'macos-vz',
      platform: 'macos-arm64',
      instance: 'tobkiri-packvm-v4',
      reason: 'PackVM is not provisioned',
      attestation_digest: null,
    },
  });
  try {
    await renderCard(root);
    const launch = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.textContent?.includes('Launch Research A'),
    );
    assert.equal(launch?.disabled, false);
    assert.match(container.textContent ?? '', /Launch may prepare it/);
    assert.deepEqual((dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls, [
      'get_presentation_catalog',
    ]);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('Japanese labels preserve the native Shell launch action', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  useAppStore.setState({profile: {...previousState.profile, language: 'ja'}});
  try {
    await renderCard(root);
    const launch = [...container.querySelectorAll<HTMLButtonElement>('button')].find(
      (candidate) => candidate.getAttribute('aria-label') === 'Research Aを起動',
    );
    assert.ok(launch);
    assert.equal(launch.disabled, false);
    assert.match(container.textContent ?? '', /Shell確認済み/);
    await act(async () => launch.click());
    assert.deepEqual((dom.window as unknown as {__invokeCalls?: string[]}).__invokeCalls, [
      'get_presentation_catalog', 'launch_selected_presentation',
    ]);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});
