import {loadTauriInvoke} from './desktopHost';
import {parseDefaultsSetupState, type DefaultsSetupState} from './defaultsSetupContract';

export type DesktopSetupRoute = 'legacy' | 'native' | 'unavailable';
export type NativeSetupListing = DefaultsSetupState & {readonly registeredReview?: true};

export type NativeSetupReviewOptions = {
  readonly registeredConfirmationDigest?: string;
};

type NativeSetupReviewResult =
  | {readonly state: 'published' | 'verification_required' | 'unavailable'}
  | {readonly state: 'rejected'; readonly response: string};

export async function fetchDesktopSetupRoute(): Promise<DesktopSetupRoute> {
  try {
    const invoke = await loadTauriInvoke();
    const route = await invoke?.<unknown>('native_setup_route');
    return route === 'legacy' || route === 'native' ? route : 'unavailable';
  } catch {
    return 'unavailable';
  }
}

export async function fetchDesktopSetupListing(
  activeOnly = false,
  includeSourceAdditions = false,
): Promise<NativeSetupListing | null> {
  const invoke = await loadTauriInvoke();
  if (!invoke) return null;
  const result = await invoke<{source?: unknown; listing?: unknown; message?: unknown}>(
    'native_setup_listing', {activeOnly, includeSourceAdditions},
  );
  if (result?.source === 'http') return null;
  if (includeSourceAdditions && result?.source === 'rejected'
    && typeof result.message === 'string' && result.message.length <= 512 && result.message.trim()) {
    throw new Error(result.message);
  }
  const registeredReview = result?.source === 'registered_review';
  const registeredRecovered = result?.source === 'registered_recovered';
  if (registeredReview && (!includeSourceAdditions || activeOnly)) {
    throw new Error('The verified Tobkiri Setup listing has an invalid review scope.');
  }
  if (!result || (!registeredReview && !registeredRecovered && result.source !== 'native')
    || typeof result.listing !== 'string') {
    throw new Error('The verified Tobkiri Setup listing is unavailable.');
  }
  const listing = parseDefaultsSetupState(JSON.parse(result.listing));
  if (registeredReview) {
    if (listing.state !== 'review_required') {
      throw new Error('The verified registered Setup proposal is not reviewable.');
    }
    return {...listing, registeredReview: true};
  }
  if ((activeOnly || registeredRecovered) && listing.state !== 'active') {
    throw new Error('The verified Tobkiri Setup listing is not active.');
  }
  if (includeSourceAdditions && !registeredRecovered && listing.state === 'active') {
    throw new Error('The verified Tobkiri Setup listing requires a review of the proposed Pack additions.');
  }
  return listing;
}

export async function isDesktopSetupRuntimeReady(): Promise<boolean> {
  const invoke = await loadTauriInvoke();
  if (!invoke) return false;
  const ready = await invoke<unknown>('native_setup_runtime_ready');
  if (typeof ready !== 'boolean') {
    throw new Error('The verified Tobkiri Setup readiness is unavailable.');
  }
  return ready;
}

export async function startNativeSetupReview(
  options: NativeSetupReviewOptions = {},
): Promise<NativeSetupReviewResult> {
  const invoke = await loadTauriInvoke().catch((): null => null);
  if (!invoke) return {state: 'unavailable'};
  try {
    const result = options.registeredConfirmationDigest !== undefined
      ? await invoke<NativeSetupReviewResult>(
        'start_native_setup_review', {registeredConfirmationDigest: options.registeredConfirmationDigest},
      )
      : await invoke<NativeSetupReviewResult>('start_native_setup_review');
    if (result?.state === 'published' || result?.state === 'unavailable'
      || (result?.state === 'rejected' && typeof result.response === 'string')) {
      return result;
    }
  } catch {
    // A lost IPC reply may follow publication. Only Host state can resolve it.
  }
  return {state: 'verification_required'};
}

export function nativeSetupRejectionMessage(response: string): string {
  if (response.length <= 16_384) {
    try {
      const error: unknown = JSON.parse(response)?.error;
      if (typeof error === 'string' && error.length <= 512 && error.trim()) return error;
    } catch {
      // An invalid diagnostic can still accompany an explicit rejection.
    }
  }
  return 'Harness Profile activation was rejected.';
}
