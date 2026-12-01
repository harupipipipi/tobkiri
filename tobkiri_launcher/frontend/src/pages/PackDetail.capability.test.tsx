import assert from 'node:assert/strict';
import test from 'node:test';
import {act} from 'react';
import {createRoot, type Root} from 'react-dom/client';
import {JSDOM} from 'jsdom';
import {MemoryRouter, Route, Routes} from 'react-router';

import {type Pack, useAppStore} from '@/src/store';
import type {ApiDynamicFrontendCatalog, ApiPackVMDoctor, PackControlBinding} from '@/src/lib/apiTypes';
import {readPackVMOperationId, writePackVMOperationId} from '@/src/lib/packvmLifecycle';
import {PackDetail} from './PackDetail';

const operation = {
  operationId: 'rumi_file_inspect_pack.file-inspect',
  contractId: 'tobkiri.service.file.inspect.v1',
  providerId: 'rumi_file_inspect_pack.file-inspect.service',
  capabilities: ['file.inspect'],
  inputSchema: {},
  invokable: true,
};

const pack: Pack = {
  id: 'rumi_file_inspect_pack',
  name: 'Tobkiri File Inspect',
  version: '1.0.0',
  type: 'community',
  installed: true,
  enabled: true,
  description: 'Inspect workspace files.',
  artifactDigest: 'sha256:artifact',
  profileId: 'profile-a',
  workspaceId: 'workspace-a',
  profileRevision: 'sha256:profile',
  planDigest: 'sha256:plan',
  catalogRevision: 'catalog-a',
  approvalStatus: 'approved',
  approvalReason: null,
  approved: true,
  hashValid: true,
  criticalChanged: false,
  approvalIssues: [],
  capabilities: [{name: 'file.inspect', description: 'Inspect files.'}],
  operations: [operation],
  flows: [operation.operationId],
  dependencies: [],
};

const catalog: ApiDynamicFrontendCatalog = {
  version: 'rumi.ui.contribution.v1',
  profile_id: 'profile-a',
  profile_revision: 'sha256:profile',
  activation_id: 'activation:profile-a',
  plan_hash: 'sha256:plan',
  contributions: [{
    contribution_id: 'file-inspect',
    owner_pack_id: pack.id,
    label: operation.operationId,
    operation_id: operation.operationId,
    action_contract: operation.contractId,
  }],
  diagnostics: [],
  quarantined_pack_ids: [],
  catalog_hash: 'sha256:catalog',
};

const activePackBinding: PackControlBinding = {
  profile_id: pack.profileId,
  workspace_id: pack.workspaceId,
  profile_revision: pack.profileRevision,
  plan_digest: pack.planDigest,
  catalog_revision: pack.catalogRevision,
};

const healthyDoctor: ApiPackVMDoctor = {
  ready: true,
  backend_id: 'tobkiri.python-pack-v4',
  platform: 'macos',
  instance: 'tobkiri-packvm-v4',
  reason: null,
  attestation_digest: `sha256:${'a'.repeat(64)}`,
};

function createSurface(): {dom: JSDOM; container: HTMLElement; root: Root} {
  const dom = new JSDOM('<!doctype html><html><body><div id="root"></div></body></html>', {
    url: `http://localhost/packs/${pack.id}`,
  });
  Object.defineProperties(globalThis, {
    window: {value: dom.window, configurable: true},
    document: {value: dom.window.document, configurable: true},
    navigator: {value: dom.window.navigator, configurable: true},
    localStorage: {value: dom.window.localStorage, configurable: true},
  });
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  const container = dom.window.document.querySelector<HTMLElement>('#root');
  assert.ok(container);
  return {dom, container, root: createRoot(container)};
}

async function renderDetail(root: Root): Promise<void> {
  await act(async () => {
    root.render(
      <MemoryRouter initialEntries={[`/packs/${pack.id}`]}>
        <Routes>
          <Route path="/packs/:id" element={<PackDetail />} />
        </Routes>
      </MemoryRouter>,
    );
  });
}

function configureStore(currentPack: Pack, currentCatalog = catalog): void {
  useAppStore.setState({
    packs: [currentPack],
    packCatalogBinding: activePackBinding,
    packsLoading: false,
    packsError: null,
    frontendCatalog: currentCatalog,
    frontendCatalogLoading: false,
    frontendCatalogError: null,
    packVmDoctor: healthyDoctor,
    packVmDoctorLoading: false,
    refreshPackVMDoctor: async () => healthyDoctor,
    packOperationPending: {},
    packMutationUnknown: {},
    packOperationUnknown: {},
    loadPacks: async () => {},
    loadFrontendCatalog: async () => {},
    invokePackOperation: async () => ({ok: true}),
    installPack: async () => {},
    approvePack: async () => {},
    revokePackApproval: async () => {},
    togglePack: async () => false,
  });
}

test('PackDetail keeps hook order when a direct-link catalog arrives after loading', async () => {
  const previousState = useAppStore.getState();
  const previousConsoleError = console.error;
  const {dom, container, root} = createSurface();
  const renderErrors: string[] = [];
  let finishLoading: (() => void) | undefined;
  let loadCalls = 0;
  configureStore(pack);
  useAppStore.setState({
    packs: [],
    packCatalogBinding: null,
    packsLoading: true,
    frontendCatalog: null,
    packVmDisabled: true,
    runtimeReady: false,
    packVmDoctor: null,
    loadPacks: async () => {
      loadCalls += 1;
      await new Promise<void>((resolve) => { finishLoading = resolve; });
      useAppStore.setState({
        packs: [pack],
        packCatalogBinding: activePackBinding,
        packsLoading: false,
        frontendCatalog: catalog,
      });
    },
  });
  console.error = (...args: unknown[]) => { renderErrors.push(args.map(String).join(' ')); };

  try {
    await renderDetail(root);
    assert.ok(container.querySelector('[role="status"]'));
    assert.equal(container.querySelector('h1'), null);
    assert.equal(loadCalls, 1);
    const resolveLoad = finishLoading;
    assert.ok(resolveLoad);

    await act(async () => { resolveLoad(); });
    assert.equal(container.querySelector('h1')?.textContent, pack.name);
    assert.equal(container.querySelector('[role="status"]'), null);
    assert.ok(container.querySelector('[role="switch"]'));
    assert.doesNotMatch(
      renderErrors.join('\n'),
      /change in the order of Hooks|Rendered (?:more|fewer) hooks|Invalid hook call/i,
    );
  } finally {
    act(() => root.unmount());
    console.error = previousConsoleError;
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail displays declared capabilities and the verified file operation surface', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  configureStore(pack);

  try {
    await renderDetail(root);
    assert.match(container.textContent ?? '', /file\.inspect/);
    assert.match(container.textContent ?? '', /rumi_file_inspect_pack\.file-inspect/);
    assert.match(container.textContent ?? '', /tobkiri\.service\.file\.inspect\.v1/);
    assert.ok(container.querySelector('#file-inspect-path'));
    assert.equal(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled, true);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail in a VM-disabled build preserves Pack controls without starting legacy VM work', async () => {
  const previousState = useAppStore.getState();
  const previousFetch = globalThis.fetch;
  const {dom, container, root} = createSurface();
  const previousOperation = '11111111-1111-4111-8111-111111111111';
  writePackVMOperationId(previousOperation);
  configureStore(pack);
  const calls: string[] = [];
  globalThis.fetch = (async (input) => {
    calls.push(String(input));
    throw new Error('Unexpected HTTP request');
  }) as typeof fetch;
  useAppStore.setState({
    packVmDisabled: true,
    runtimeReady: true,
    refreshPackVMDoctor: async () => { calls.push('doctor'); return healthyDoctor; },
    loadFrontendCatalog: async () => { calls.push('catalog'); },
  });

  try {
    await renderDetail(root);
    assert.match(container.textContent ?? '', /PackVM is disabled in this Tobkiri build/);
    assert.match(container.textContent ?? '', /file\.inspect/);
    assert.ok(container.querySelector('[role="switch"]'));
    assert.ok(container.querySelector('[aria-label^="Revoke approval"]'));
    assert.equal(container.querySelector('#file-inspect-path'), null);
    assert.doesNotMatch(container.textContent ?? '', /Prepare plan|Checking PackVM health/);
    assert.deepEqual(calls, ['catalog']);
    assert.equal(readPackVMOperationId(), previousOperation);
  } finally {
    act(() => root.unmount());
    globalThis.fetch = previousFetch;
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail shows only an exact captured action when PackVM is disabled', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  const action = {
    ...catalog.contributions[0], kind: 'action', mode: 'declarative',
    provider_id: operation.providerId,
    resolved_profile_id: catalog.profile_id,
    resolved_profile_revision: catalog.profile_revision,
    resolved_activation_id: catalog.activation_id,
    resolved_plan_hash: catalog.plan_hash,
  };
  configureStore(pack, {...catalog, contributions: [action]});
  useAppStore.setState({packVmDisabled: true, runtimeReady: true, packVmDoctor: null});
  try {
    await renderDetail(root);
    assert.ok(container.querySelector('#file-inspect-path'));
    for (const contributions of [
      [{...action, kind: 'route'}],
      [{...action, provider_id: 'previous.provider'}],
      [{...action, resolved_activation_id: 'activation:previous'}],
      [action, {...action, contribution_id: 'duplicate-action'}],
      [],
    ]) {
      await act(async () => { useAppStore.setState({frontendCatalog: {...catalog, contributions}}); });
      assert.equal(container.querySelector('#file-inspect-path'), null);
    }
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail keeps the file operation unavailable after approval revocation', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  configureStore({
    ...pack,
    enabled: false,
    approved: false,
    approvalStatus: 'revoked',
    approvalReason: 'approval_revoked',
    approvalIssues: ['approval_revoked'],
  });

  try {
    await renderDetail(root);
    assert.match(container.textContent ?? '', /Approval revoked/);
    assert.match(container.textContent ?? '', /approval is revoked/i);
    assert.equal(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled, true);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail renders typed backend-unavailable diagnostics without exposing invocation', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  configureStore(pack, {
    ...catalog,
    diagnostics: [{
      code: 'production_backend_unavailable',
      pack_id: pack.id,
      operation_id: operation.operationId,
      message: 'Authenticated production backend is unavailable.',
    }],
  });

  try {
    await renderDetail(root);
    assert.match(container.textContent ?? '', /Capability diagnostics/);
    assert.match(container.textContent ?? '', /Authenticated production backend is unavailable/);
    assert.match(container.textContent ?? '', /production backend for this operation is unavailable/);
    assert.match(container.textContent ?? '', /Invocation remains unavailable/);
    assert.equal(container.querySelector('[role="alert"]')?.textContent?.includes(
      'production_backend_unavailable',
    ), true);
    assert.equal(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled, true);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail exposes required Profile Packs without revoke or toggle actions', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  configureStore({...pack, required: true});

  try {
    await renderDetail(root);
    assert.match(container.textContent ?? '', /Required by active execution Profile · profile-a/);
    assert.match(container.textContent ?? '', /Installed Packs are shared on this device/);
    assert.equal(container.querySelector('[role="switch"]'), null);
    assert.equal(container.querySelector('[aria-label^="Revoke approval"]'), null);
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});

test('PackDetail exposes unknown mutation results with a separate status icon and copy action', async () => {
  const previousState = useAppStore.getState();
  const {dom, container, root} = createSurface();
  configureStore(pack);
  useAppStore.setState({
    packMutationUnknown: {
      'pack:toggle:rumi_file_inspect_pack:disable': {
        key: 'pack:toggle:rumi_file_inspect_pack:disable',
        requestId: 'b461a9e3-ae97-4c0e-bc2e-818e23554631',
        state: 'unknown',
        createdAt: 1,
        metadata: {kind: 'pack.toggle', pack_id: pack.id},
      },
    },
  });

  try {
    await renderDetail(root);
    assert.match(container.textContent ?? '', /The result of a Pack mutation is unknown/);
    assert.ok(container.querySelector('[data-error-icon="pack-mutation-unknown"]'));
    const copy = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Copy unknown Pack mutation result"]',
    );
    assert.ok(copy);
    assert.ok(copy.querySelector('svg.lucide-copy'));
  } finally {
    act(() => root.unmount());
    useAppStore.setState(previousState, true);
    dom.window.close();
  }
});
