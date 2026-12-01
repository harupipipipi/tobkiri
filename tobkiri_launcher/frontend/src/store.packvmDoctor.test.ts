import assert from 'node:assert/strict';
import {afterEach, beforeEach, test} from 'node:test';

import type {ApiPackVMDoctor} from './lib/apiTypes';
import {setRuntimeDispatchStatus} from './lib/runtimeDispatchGate';
import {useAppStore} from './store';

const readyDoctor: ApiPackVMDoctor = {
  ready: true,
  backend_id: 'tobkiri.python-pack-v4',
  platform: 'macos',
  instance: 'tobkiri-packvm-v4',
  reason: null,
  attestation_digest: 'sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
};

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
};

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((nextResolve) => {
    resolve = nextResolve;
  });
  return {promise, resolve};
}

function jsonResponse(data: unknown): Response {
  return new Response(JSON.stringify({success: true, data}), {
    headers: {'Content-Type': 'application/json'},
  });
}

async function flush(): Promise<void> {
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
}

function projectionCounter(): {
  loadPacks: () => Promise<void>;
  loadFrontendCatalog: () => Promise<void>;
  counts: {packs: number; catalog: number};
  release: () => void;
} {
  const packGate = deferred<void>();
  const catalogGate = deferred<void>();
  let packFlight: Promise<void> | null = null;
  let catalogFlight: Promise<void> | null = null;
  const counts = {packs: 0, catalog: 0};
  return {
    loadPacks: () => {
      if (!packFlight) {
        counts.packs += 1;
        packFlight = packGate.promise.finally(() => { packFlight = null; });
      }
      return packFlight;
    },
    loadFrontendCatalog: () => {
      if (!catalogFlight) {
        counts.catalog += 1;
        catalogFlight = catalogGate.promise.finally(() => { catalogFlight = null; });
      }
      return catalogFlight;
    },
    counts,
    release: () => {
      packGate.resolve();
      catalogGate.resolve();
    },
  };
}

let previousState: ReturnType<typeof useAppStore.getState>;
let originalFetch: typeof fetch;
let previousWindow: Window | undefined;

beforeEach(() => {
  previousState = useAppStore.getState();
  originalFetch = globalThis.fetch;
  previousWindow = globalThis.window;
  Object.defineProperty(globalThis, 'window', {
    value: {location: {href: 'http://localhost/panel/setup'}},
    configurable: true,
  });
  setRuntimeDispatchStatus('runtime_ready');
});

afterEach(() => {
  globalThis.fetch = originalFetch;
  useAppStore.setState(previousState, true);
  setRuntimeDispatchStatus('unknown');
  if (previousWindow) {
    Object.defineProperty(globalThis, 'window', {
      value: previousWindow,
      configurable: true,
    });
  } else {
    Reflect.deleteProperty(globalThis, 'window');
  }
});

function installDoctorResponse(): {gate: Deferred<Response>; requests: number[]} {
  const gate = deferred<Response>();
  const requests = [0];
  globalThis.fetch = (async (input) => {
    const url = new URL(String(input), 'http://localhost');
    assert.equal(url.pathname, '/api/v4/packvm/doctor');
    requests[0] += 1;
    return gate.promise;
  }) as typeof fetch;
  return {gate, requests};
}

function configureProjections(counter: ReturnType<typeof projectionCounter>): void {
  useAppStore.setState({
    packVmDoctor: null,
    packVmDoctorLoading: false,
    packVmError: null,
    frontendCatalog: null,
    frontendCatalogError: null,
    loadPacks: counter.loadPacks,
    loadFrontendCatalog: counter.loadFrontendCatalog,
  });
}

function publishRuntimePolicy(packVmDisabled: boolean): void {
  useAppStore.getState().setRuntimeHealth({
    status: 'ok', needs_setup: false, panel_ready: true, runtime_ready: true,
    runtime_status: 'runtime_ready', runtime_error: null, packvm_disabled: packVmDisabled,
    host_catalog_verified: true, profile_ceremony_available: true,
    active_profile_ready: true, launch_ready: true, defaults_bootstrap_required: false,
  });
}

test('a queued Doctor stays scoped to its original Kernel policy', async (t) => {
  const legacy = installDoctorResponse();
  t.after(() => legacy.gate.resolve(jsonResponse(readyDoctor)));
  const oldRefresh = useAppStore.getState().refreshPackVMDoctor({reconcile: false});
  await flush();
  assert.equal(legacy.requests[0], 1);

  publishRuntimePolicy(true);
  const disabled = useAppStore.getState();
  assert.equal(await disabled.refreshPackVMDoctor(), null);
  disabled.setPackVMDoctor(readyDoctor);
  assert.equal(useAppStore.getState().packVmDoctor, null);
  await assert.rejects(
    disabled.invokePackOperation('sample-pack', 'sample-operation', {}),
    /requires an installed, approved, enabled Pack/,
  );
  assert.equal(legacy.requests[0], 1);

  publishRuntimePolicy(false);
  const current = installDoctorResponse();
  t.after(() => current.gate.resolve(jsonResponse(readyDoctor)));
  const currentRefresh = useAppStore.getState().refreshPackVMDoctor({reconcile: false});
  await flush();
  assert.equal(current.requests[0], 1);
  legacy.gate.resolve(jsonResponse(readyDoctor));
  assert.equal(await oldRefresh, null);
  assert.equal(useAppStore.getState().packVmDoctor, null);
  assert.equal(useAppStore.getState().packVmDoctorLoading, true);

  current.gate.resolve(jsonResponse(readyDoctor));
  assert.deepEqual(await currentRefresh, readyDoctor);
  assert.deepEqual(useAppStore.getState().packVmDoctor, readyDoctor);
});

test('a previous Kernel cannot publish its VM catalog after the policy changes', async (t) => {
  const previous = deferred<Response>();
  const current = deferred<Response>();
  const routes: string[] = [];
  globalThis.fetch = (async (input) => {
    routes.push(String(input));
    return routes.length === 1 ? previous.promise : current.promise;
  }) as typeof fetch;
  const catalog = (profileId: string) => jsonResponse({
    dynamic_host: {
      profile_id: profileId, profile_revision: 'sha256:profile', activation_id: 'activation:active',
      plan_hash: 'sha256:plan', catalog_hash: 'sha256:catalog', contributions: [],
    },
  });
  t.after(() => {
    previous.resolve(catalog('previous-profile'));
    current.resolve(catalog('current-profile'));
  });

  useAppStore.getState().setPackVMDoctor(readyDoctor);
  const oldRead = useAppStore.getState().loadFrontendCatalog();
  await flush();
  assert.equal(routes.length, 1);

  publishRuntimePolicy(true);
  assert.equal(useAppStore.getState().frontendCatalogLoading, false);
  assert.equal(routes.length, 1);

  publishRuntimePolicy(false);
  useAppStore.getState().setPackVMDoctor(readyDoctor);
  const currentRead = useAppStore.getState().loadFrontendCatalog();
  await flush();
  assert.equal(routes.length, 2);
  previous.resolve(catalog('previous-profile'));
  await oldRead;
  assert.equal(useAppStore.getState().frontendCatalog, null);
  assert.equal(useAppStore.getState().frontendCatalogLoading, true);

  current.resolve(catalog('current-profile'));
  await currentRead;
  assert.equal(useAppStore.getState().frontendCatalog?.profile_id, 'current-profile');
});

test('same-mode doctor refreshes share one flight', {concurrency: false}, async () => {
  const counter = projectionCounter();
  configureProjections(counter);
  const doctor = installDoctorResponse();

  const first = useAppStore.getState().refreshPackVMDoctor({reconcile: false});
  const second = useAppStore.getState().refreshPackVMDoctor({reconcile: false});
  assert.strictEqual(first, second);
  await flush();
  assert.equal(doctor.requests[0], 1);
  doctor.gate.resolve(jsonResponse(readyDoctor));
  await Promise.all([first, second]);
  assert.deepEqual(counter.counts, {packs: 0, catalog: 0});
});

test('same reconcile-mode refreshes share doctor and projection work', {concurrency: false}, async () => {
  const counter = projectionCounter();
  configureProjections(counter);
  const doctor = installDoctorResponse();

  const first = useAppStore.getState().refreshPackVMDoctor();
  const second = useAppStore.getState().refreshPackVMDoctor({reconcile: true});
  assert.strictEqual(first, second);
  await flush();
  doctor.gate.resolve(jsonResponse(readyDoctor));
  await flush();
  assert.deepEqual(counter.counts, {packs: 1, catalog: 1});
  counter.release();
  await Promise.all([first, second]);
});

async function assertOppositeOrdering(
  firstOptions: {reconcile?: boolean},
  secondOptions: {reconcile?: boolean},
): Promise<void> {
  const counter = projectionCounter();
  configureProjections(counter);
  const doctor = installDoctorResponse();
  const first = useAppStore.getState().refreshPackVMDoctor(firstOptions);
  const second = useAppStore.getState().refreshPackVMDoctor(secondOptions);
  assert.notStrictEqual(first, second);
  await flush();
  assert.equal(doctor.requests[0], 1);
  doctor.gate.resolve(jsonResponse(readyDoctor));

  const recovery = firstOptions.reconcile === false ? first : second;
  await recovery;
  await flush();

  // Setup's explicit projection sequence must join any normal panel refresh
  // already in flight instead of forcing a second request.
  const setupPacks = useAppStore.getState().loadPacks(false, {
    skipMutationReconciliation: true,
  });
  const setupCatalog = useAppStore.getState().loadFrontendCatalog(false);
  assert.deepEqual(counter.counts, {packs: 1, catalog: 1});

  counter.release();
  await Promise.all([first, second, setupPacks, setupCatalog]);
}

test('observe-first recovery and panel refresh do not duplicate projections', {concurrency: false}, async () => {
  await assertOppositeOrdering(
    {reconcile: false},
    {reconcile: true},
  );
});

test('panel-first refresh is superseded semantically by recovery without duplicate projections', {concurrency: false}, async () => {
  await assertOppositeOrdering(
    {reconcile: true},
    {reconcile: false},
  );
});
