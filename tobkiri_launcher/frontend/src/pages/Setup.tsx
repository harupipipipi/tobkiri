import {useCallback, useEffect, useRef, useState} from 'react';
import {useNavigate} from 'react-router';
import {AlertCircle} from 'lucide-react';
import {useAppStore} from '@/src/store';
import {Button} from '@/src/components/ui/Button';
import {CopyErrorButton} from '@/src/components/ui/CopyErrorButton';
import {PresentationSelector} from '@/src/components/presentation/PresentationSelector';
import {DevelopmentHostHandover} from '@/src/components/advanced/DevelopmentHostHandover';
import {TobkiriLoader, TobkiriLoadingMark} from '@/src/components/ui/TobkiriLoader';
import {panelRoutes} from '@/src/lib/routes';
import {
  activateDefaultsProfile,
  fetchDefaultsSetupState,
  type DefaultsConfirmation,
  type DefaultsSetupState,
} from '@/src/lib/defaultsSetup';
import {
  activateDefaultsWithRecovery,
  recoverDefaultsActivation,
} from '@/src/lib/defaultsActivationRecovery';
import {
  fetchPresentationState,
  isDesktopShellAvailable,
  launchSelectedPresentation,
  selectPresentation,
} from '@/src/lib/desktopHost';
import {fetchNamedProfiles, reconcileDefaultsRuntime} from '@/src/lib/hostClient';
import {
  fetchDesktopSetupRoute,
  nativeSetupRejectionMessage,
  startNativeSetupReview,
  type NativeSetupListing,
  type DesktopSetupRoute,
} from '@/src/lib/nativeSetup';
import {refreshMountedRuntimeSurfaces} from '@/src/lib/runtimeSurfaceRefresh';
import type {ApiPresentationSelection, ApiPresentationState} from '@/src/lib/apiTypes';
import {
  defaultPresentationSelection,
  normalizePresentationSelection,
} from '@/src/lib/presentation';
import {LAUNCHER_DISPLAY_NAME} from '@/src/lib/launcherBrand';
import {formatPackVMRecoveryError} from '@/src/lib/packvmLifecycle';
import {DefaultsReview} from './DefaultsReview';

function message(error: unknown, fallback: string): string {
  if (typeof error === 'string' && error.trim()) return error;
  return error instanceof Error && error.message.trim() ? error.message : fallback;
}

export function Setup() {
  const navigate = useNavigate();
  const setSetupDone = useAppStore((state) => state.setSetupDone);
  const addToast = useAppStore((state) => state.addToast);
  const runtimeStatus = useAppStore((state) => state.runtimeStatus);
  const refreshRuntimeHealth = useAppStore((state) => state.refreshRuntimeHealth);
  const refreshPackVMDoctor = useAppStore((state) => state.refreshPackVMDoctor);
  const loadPacks = useAppStore((state) => state.loadPacks);
  const loadFrontendCatalog = useAppStore((state) => state.loadFrontendCatalog);
  const [setup, setSetup] = useState<NativeSetupListing | null>(null);
  const [reviewed, setReviewed] = useState(false);
  const [includeSourceAdditions, setIncludeSourceAdditions] = useState(false);
  const [reviewLoading, setReviewLoading] = useState(false);
  const reviewGeneration = useRef(0);
  const [desktopSetupRoute, setDesktopSetupRoute] = useState<DesktopSetupRoute | null>(null);
  const [routeAttempt, setRouteAttempt] = useState(0);
  const [nativeReviewPending, setNativeReviewPending] = useState(false);
  const [nativeReviewFailed, setNativeReviewFailed] = useState(false);
  const attemptedNativeReview = useRef<number | undefined>(undefined);
  const mounted = useRef(false);
  const [activating, setActivating] = useState(false);
  const [activationPhase, setActivationPhase] = useState<'idle' | 'submitting' | 'verifying' | 'reconciling'>('idle');
  const [activationCommitted, setActivationCommitted] = useState(false);
  const [setupError, setSetupError] = useState<string | null>(null);
  const [profileRegistryActive, setProfileRegistryActive] = useState<boolean | null>(null);
  const [profileRegistryError, setProfileRegistryError] = useState<string | null>(null);
  const [handoverChoice, setHandoverChoice] = useState<'fresh' | 'migrate' | null>(null);
  const [handoverCompleted, setHandoverCompleted] = useState(false);
  const [handoverAttempted, setHandoverAttempted] = useState(false);
  const [handoverFlowStarted, setHandoverFlowStarted] = useState(false);
  const [handoverBusy, setHandoverBusy] = useState(false);
  const [reconciliationError, setReconciliationError] = useState<string | null>(null);
  const [presentation, setPresentation] = useState<ApiPresentationState | null>(null);
  const [selection, setSelection] = useState<ApiPresentationSelection | null>(null);
  const [presentationLoading, setPresentationLoading] = useState(false);
  const [presentationSaving, setPresentationSaving] = useState(false);
  const [presentationLaunching, setPresentationLaunching] = useState(false);
  const [presentationError, setPresentationError] = useState<string | null>(null);
  const [complete, setComplete] = useState(false);
  const activationInFlightRef = useRef(false);
  const handoverInFlightRef = useRef(false);
  const registeredActivationIdentity = useRef<Pick<
    DefaultsConfirmation, 'profile_revision' | 'plan_digest'
  > | null>(null);
  const profileReconfirmationRequired = runtimeStatus === 'profile_reconfirmation_required';
  const desktopShell = isDesktopShellAvailable();
  const setupRoute = desktopShell ? desktopSetupRoute : 'legacy';
  const registeredSourceAdditionsReview = includeSourceAdditions
    && setup?.registeredReview === true
    && setup.state === 'review_required';
  const missingRegisteredProfile = registeredSourceAdditionsReview && profileRegistryActive === false;
  const handoverEligible = desktopShell
    && setup?.state === 'review_required'
    && !activationCommitted
    && !profileReconfirmationRequired
    && !registeredSourceAdditionsReview
    && profileRegistryActive === false;
  const showHandoverChoice = handoverEligible || (handoverFlowStarted
    && desktopShell
    && !activationCommitted
    && !profileReconfirmationRequired
    && profileRegistryActive !== true);
  const handoverChoiceComplete = (handoverChoice === 'fresh' && !handoverAttempted)
    || (handoverChoice === 'migrate' && handoverCompleted);
  const activationAllowed = !desktopShell
    || profileRegistryActive === true
    || (profileRegistryActive === false && handoverChoiceComplete && !handoverBusy);
  const nativeSlotGeneration = (setupRoute === 'native'
    && !registeredSourceAdditionsReview
    && setup?.state === 'review_required' && !reviewLoading && !handoverBusy
    && !activating && !activationCommitted
    && (nativeReviewPending || (activationAllowed && !profileReconfirmationRequired))
    ? reviewGeneration.current : undefined)
    ?? (registeredSourceAdditionsReview && setupRoute === 'legacy'
      && profileRegistryActive === true && !reviewLoading && !handoverBusy
      && !activationCommitted
      ? reviewGeneration.current : undefined);
  const setupControlsLocked = activating || nativeReviewPending || activationCommitted;

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  useEffect(() => {
    if (!desktopShell) return;
    let live = true;
    void fetchDesktopSetupRoute().then((route) => {
      if (live) setDesktopSetupRoute(route);
    });
    return () => { live = false; };
  }, [desktopShell, routeAttempt]);

  const completeBrowserSetup = useCallback(() => {
    setSetupDone(true);
    navigate(panelRoutes.home, {replace: true});
  }, [navigate, setSetupDone]);

  const verifyRegisteredActivationIdentity = useCallback((next: DefaultsSetupState) => {
    const expected = registeredActivationIdentity.current;
    if (!expected || next.state !== 'active') return next;
    const actual = next.recommended_default_profile.confirmation;
    if (actual.profile_revision !== expected.profile_revision
      || actual.plan_digest !== expected.plan_digest) {
      throw new Error('The active Profile does not match the reviewed source additions.');
    }
    registeredActivationIdentity.current = null;
    return next;
  }, []);

  const loadPresentation = useCallback(async () => {
    setPresentationLoading(true);
    setPresentationError(null);
    setPresentation(null);
    setSelection(null);
    try {
      const next = await fetchPresentationState();
      setPresentation(next);
      setSelection(
        normalizePresentationSelection(next.catalog, next.selection)
          ?? defaultPresentationSelection(next.catalog),
      );
    } catch (error) {
      setPresentation(null);
      setSelection(null);
      setPresentationError(message(error, 'Presentation catalog could not be loaded.'));
    } finally {
      setPresentationLoading(false);
    }
  }, []);

  useEffect(() => {
    let live = true;
    const generation = ++reviewGeneration.current;
    void fetchDefaultsSetupState({waitForRestart: true, preferDesktopListing: desktopShell})
      .then((next) => {
        if (!live || generation !== reviewGeneration.current) return;
        setSetup(next);
        setActivationCommitted(next.state === 'active');
        if (next.state === 'active') {
          if (desktopShell) void loadPresentation();
          else completeBrowserSetup();
        }
      })
      .catch((error) => {
        if (live && generation === reviewGeneration.current) {
          setSetupError(message(error, 'Tobkiri Harness Profile could not be loaded.'));
        }
      });
    if (desktopShell) {
      const registryGeneration = reviewGeneration.current;
      void fetchNamedProfiles()
        .then((registry) => {
          if (live && registryGeneration === reviewGeneration.current) {
            setProfileRegistryActive(registry.active_profile_id !== null);
            setProfileRegistryError(null);
          }
        })
        .catch(() => {
          if (live && registryGeneration === reviewGeneration.current) {
            setProfileRegistryActive(null);
            setProfileRegistryError('The Host Profile registry could not be verified. Retry before choosing how to start.');
          }
        });
    } else {
      setProfileRegistryActive(true);
    }
    return () => { live = false; ++reviewGeneration.current; };
  }, [completeBrowserSetup, desktopShell, loadPresentation]);

  const reloadSetupAuthority = () => {
    if (activationInFlightRef.current || handoverInFlightRef.current) return;
    const generation = ++reviewGeneration.current;
    setSetup(null);
    setReviewed(false);
    setIncludeSourceAdditions(false);
    setSetupError(null);
    setNativeReviewFailed(false);
    setProfileRegistryError(null);
    setReviewLoading(true);
    void Promise.all([
      fetchDefaultsSetupState({preferDesktopListing: desktopShell}),
      fetchNamedProfiles(),
    ])
      .then(([nextSetup, registry]) => {
        if (generation !== reviewGeneration.current) return;
        setSetup(verifyRegisteredActivationIdentity(nextSetup));
        setProfileRegistryActive(registry.active_profile_id !== null);
        if (nextSetup.state === 'active') {
          setActivationCommitted(true);
          void loadPresentation();
        }
      })
      .catch((error) => {
        if (generation === reviewGeneration.current) {
          const detail = message(error, 'The Host Setup state could not be refreshed.');
          setSetupError(detail);
          setProfileRegistryError(detail);
          setProfileRegistryActive(null);
        }
      })
      .finally(() => {
        if (generation === reviewGeneration.current) setReviewLoading(false);
      });
  };

  const handleHandoverBusyChange = (busy: boolean) => {
    handoverInFlightRef.current = busy;
    setHandoverBusy(busy);
    if (busy) {
      setHandoverAttempted(true);
      ++reviewGeneration.current;
      setReviewed(false);
      setIncludeSourceAdditions(false);
      setSetupError(null);
      setReviewLoading(false);
      return;
    }

    reloadSetupAuthority();
  };

  const changeSourceAdditions = async (include: boolean) => {
    if (activationInFlightRef.current || handoverInFlightRef.current || activationCommitted) return;
    const generation = ++reviewGeneration.current;
    setIncludeSourceAdditions(include);
    setReviewed(false);
    setSetup(null);
    setSetupError(null);
    setReviewLoading(true);
    try {
      const next = await fetchDefaultsSetupState({
        includeSourceAdditions: include, preferDesktopListing: desktopShell,
      });
      if (generation === reviewGeneration.current) {
        setSetup(next);
        if (next.state === 'active') {
          setActivationCommitted(true);
          if (desktopShell) void loadPresentation();
          else completeBrowserSetup();
        }
      }
    } catch (error) {
      if (generation === reviewGeneration.current) {
        setSetupError(message(error, 'Updated Profile could not be reviewed.'));
      }
    } finally {
      if (generation === reviewGeneration.current) setReviewLoading(false);
    }
  };

  const reconcileActiveRuntime = useCallback(async () => {
    await reconcileDefaultsRuntime(desktopShell);
    await refreshRuntimeHealth();
    const runtimeState = useAppStore.getState();
    if (runtimeState.runtimeStatus !== 'runtime_ready') {
      throw new Error(formatPackVMRecoveryError(
        runtimeState.runtimeError,
        'Harness activation completed without a verified runtime dispatch map.',
      ));
    }

    // A legacy runtime still needs the doctor before loading its VM catalog.
    // The Host-owned Pack projection below is required in both modes.
    const packVmDoctor = runtimeState.packVmDisabled
      ? null
      : await refreshPackVMDoctor({reconcile: false});
    if (!runtimeState.packVmDisabled && !packVmDoctor) {
      const currentState = useAppStore.getState();
      throw new Error(formatPackVMRecoveryError(
        currentState.packVmError,
        'PackVM readiness could not be verified.',
      ));
    }

    await loadPacks(false, {skipMutationReconciliation: true});
    if (packVmDoctor?.ready) {
      await loadFrontendCatalog(false);
    }
    const refreshedState = useAppStore.getState();
    const projectionError = refreshedState.packsError
      || (packVmDoctor?.ready ? refreshedState.frontendCatalogError : null);
    if (projectionError) {
      throw new Error(formatPackVMRecoveryError(
        projectionError,
        'Authoritative Pack projections could not be reconciled.',
      ));
    }
    try {
      await refreshMountedRuntimeSurfaces();
    } catch (error) {
      throw new Error(formatPackVMRecoveryError(
        error,
        'Mounted runtime surfaces could not be reconciled.',
      ));
    }
  }, [desktopShell, loadFrontendCatalog, loadPacks, refreshMountedRuntimeSurfaces, refreshPackVMDoctor, refreshRuntimeHealth]);

  const applyRecoveryResult = useCallback(async (
    result: Awaited<ReturnType<typeof recoverDefaultsActivation>>,
  ) => {
    setSetup(result.state);
    // Recovery reads the committed/default candidate, never the opt-in proposal.
    setIncludeSourceAdditions(false);
    setReviewed(false);
    setActivationCommitted(result.activationCommitted);
    const failure = result.error
      ? message(result.error, 'Harness activation reconciliation failed.')
      : null;
    if (result.state?.state === 'active') {
      setSetupError(null);
      setReconciliationError(failure);
      if (failure) {
        addToast(failure, 'error');
      } else if (!desktopShell) {
        completeBrowserSetup();
      } else {
        await loadPresentation();
      }
      return;
    }
    setReconciliationError(null);
    setSetupError(failure);
    if (failure) addToast(failure, 'error');
  }, [addToast, completeBrowserSetup, desktopShell, loadPresentation]);

  const recoverActivation = useCallback(async (activationCommitted: boolean) => {
    if (activationInFlightRef.current || handoverInFlightRef.current) return;
    activationInFlightRef.current = true;
    if (activationCommitted) setActivationCommitted(true);
    setActivating(true);
    setActivationPhase('verifying');
    setSetupError(null);
    try {
      const result = await recoverDefaultsActivation({
        fetchAuthoritativeSetup: async (remainingMs) => verifyRegisteredActivationIdentity(
          await fetchDefaultsSetupState({
            waitForRestart: true, timeoutMs: remainingMs,
            preferDesktopListing: desktopShell, desktopActiveOnly: true,
          }),
        ),
        reconcileActiveRuntime,
        onActiveStateVerified: () => {
          if (mounted.current) setActivationPhase('reconciling');
        },
      }, {committedActivation: activationCommitted});
      if (mounted.current) await applyRecoveryResult(result);
    } finally {
      activationInFlightRef.current = false;
      if (mounted.current) {
        setActivating(false);
        setActivationPhase('idle');
      }
    }
  }, [applyRecoveryResult, desktopShell, reconcileActiveRuntime, verifyRegisteredActivationIdentity]);

  useEffect(() => {
    if (nativeSlotGeneration === undefined || nativeSlotGeneration !== reviewGeneration.current
      || attemptedNativeReview.current === nativeSlotGeneration
      || activationInFlightRef.current || handoverInFlightRef.current) return;
    // Keep the anchor mounted throughout the isolated review. The shared lock
    // also fences handover or proposal changes before React updates controls.
    attemptedNativeReview.current = nativeSlotGeneration;
    activationInFlightRef.current = true;
    setNativeReviewPending(true);
    const confirmation = registeredSourceAdditionsReview
      ? setup?.recommended_default_profile.confirmation
      : undefined;
    const review = confirmation
      ? startNativeSetupReview({registeredConfirmationDigest: confirmation.confirmation_digest})
      : startNativeSetupReview();
    void review.then((result) => {
      if (!mounted.current) return;
      activationInFlightRef.current = false;
      setNativeReviewPending(false);
      if (result.state === 'published' || result.state === 'verification_required') {
        if (confirmation) {
          registeredActivationIdentity.current = {
            profile_revision: confirmation.profile_revision,
            plan_digest: confirmation.plan_digest,
          };
        }
        void recoverActivation(true);
      } else if (nativeSlotGeneration === reviewGeneration.current) {
        setNativeReviewFailed(true);
        setSetupError(result.state === 'rejected'
          ? nativeSetupRejectionMessage(result.response)
          : 'The desktop Setup review is unavailable.');
      }
    });
  }, [nativeSlotGeneration, recoverActivation, registeredSourceAdditionsReview, setup]);

  const activate = async () => {
    if (registeredSourceAdditionsReview) return;
    if (setupRoute !== 'legacy' || handoverInFlightRef.current || !activationAllowed
      || activationCommitted || !setup || setup.state !== 'review_required' || !reviewed) return;
    if (activationInFlightRef.current) return;
    activationInFlightRef.current = true;
    setActivating(true);
    setActivationPhase('submitting');
    setSetupError(null);
    try {
      const result = await activateDefaultsWithRecovery({
        submitActivation: () => activateDefaultsProfile(
          setup.recommended_default_profile.confirmation, {includeSourceAdditions},
        ),
        onActivationCommitted: () => {
          setActivationCommitted(true);
        },
        onVerificationStarted: () => setActivationPhase('verifying'),
        fetchAuthoritativeSetup: (remainingMs) => fetchDefaultsSetupState({waitForRestart: true, timeoutMs: remainingMs}),
        reconcileActiveRuntime,
        onActiveStateVerified: () => setActivationPhase('reconciling'),
      });
      await applyRecoveryResult(result);
    } finally {
      activationInFlightRef.current = false;
      setActivating(false);
      setActivationPhase('idle');
    }
  };

  const savePresentation = async (nextSelection: ApiPresentationSelection) => {
    setPresentationSaving(true);
    setPresentationError(null);
    try {
      const next = await selectPresentation(nextSelection);
      setPresentation(next);
      setSelection(next.selection ?? nextSelection);
      setSetupDone(true);
      addToast('Presentation selection saved. The verified Shell is ready to launch.', 'success');
    } catch (error) {
      setPresentationError(message(error, 'Presentation selection could not be saved.'));
    } finally {
      setPresentationSaving(false);
    }
  };

  const launchPresentation = async () => {
    setPresentationLaunching(true);
    setPresentationError(null);
    try {
      const result = await launchSelectedPresentation();
      addToast(result.message || 'Selected Shell launched.', 'success');
      setComplete(true);
      window.setTimeout(() => navigate(panelRoutes.home), 500);
    } catch (error) {
      setPresentationError(message(error, 'Selected Shell launch was blocked.'));
    } finally {
      setPresentationLaunching(false);
    }
  };

  if (complete) {
    return <TobkiriLoader
      scope="screen"
      scene="startup"
      label="Runtime ready. Opening Tobkiri Launcher…"
    />;
  }

  if (setup?.state === 'active') {
    return <div className="min-h-screen bg-bg-main px-6 py-10"><div className="mx-auto max-w-4xl">
      <Header />
      {reconciliationError ? <div role="alert" className="rounded-xl border border-red-500/30 bg-red-500/10 p-6 text-sm text-red-500">
        <p className="flex items-center gap-2 font-medium text-text-main"><AlertCircle aria-hidden="true" className="h-4 w-4 shrink-0 text-destructive" />Activation is verified; runtime surfaces need reconciliation.</p>
        <div className="mt-2 flex items-start gap-2">
          <p className="min-w-0 flex-1 break-words">{reconciliationError}</p>
          <CopyErrorButton label="Copy runtime reconciliation error" text={reconciliationError} />
        </div>
        <div className="mt-4"><Button variant="outline" onClick={() => void recoverActivation(activationCommitted)} loading={activating}>Retry runtime reconciliation</Button></div>
      </div> : presentationLoading ? <div role="status" aria-busy="true" className="flex items-center gap-2 rounded-xl border border-border bg-bg-card p-6 text-sm text-text-muted">
        <TobkiriLoadingMark />
        Loading selected presentation…
      </div> : presentationError ? <div role="alert" className="rounded-xl border border-destructive/40 bg-destructive/5 p-6 text-sm text-destructive">
        <div className="flex items-start gap-2">
          <AlertCircle aria-hidden="true" className="mt-0.5 h-4 w-4 shrink-0" data-error-icon="presentation" />
          <p className="min-w-0 flex-1 break-words">{presentationError}</p>
          <CopyErrorButton label="Copy presentation error" text={presentationError} />
        </div>
        <div className="mt-4"><Button variant="outline" onClick={() => void loadPresentation()}>Retry</Button></div>
      </div> : presentation ? <PresentationSelector
        state={presentation}
        selection={selection}
        saving={presentationSaving}
        launching={presentationLaunching}
        error={presentationError}
        onSelectionChange={setSelection}
        onSave={savePresentation}
        onLaunch={launchPresentation}
      /> : <div role="status" className="flex items-center gap-2 rounded-xl border border-border bg-bg-card p-6 text-sm text-text-muted">
        <TobkiriLoadingMark />
        Loading selected presentation…
      </div>}
      {presentation?.selection && !reconciliationError && <div className="mt-4">
        <Button variant="outline" onClick={() => navigate(panelRoutes.packs)}>
          Open Packs to prepare PackVM
        </Button>
      </div>}
    </div></div>;
  }

  return <div className="min-h-screen bg-bg-main px-6 py-10"><div className="mx-auto max-w-3xl">
    <Header />
    {desktopShell && (profileRegistryError || missingRegisteredProfile) && <div role="alert" className="mb-6 rounded-lg border border-destructive/40 bg-destructive/5 p-4 text-sm text-destructive">
      <p>{profileRegistryError ?? 'The Host Profile registry has no active Profile for this review.'}</p>
      <Button className="mt-3" variant="outline" disabled={reviewLoading || setupControlsLocked} onClick={reloadSetupAuthority}>Retry Host Profile verification</Button>
    </div>}
    {setupRoute === 'unavailable' && !activationCommitted && <div role="alert" className="mb-6 rounded-lg border border-destructive/40 bg-destructive/5 p-4 text-sm text-destructive">
      <p>The desktop Setup route could not be verified.</p>
      <Button className="mt-3" variant="outline" onClick={() => {
        setDesktopSetupRoute(null);
        setRouteAttempt((attempt) => attempt + 1);
        if (!setup) reloadSetupAuthority();
      }}>Check desktop Setup again</Button>
    </div>}
    {activating && <p role="status" className="mb-4 rounded-lg border border-border bg-bg-card p-4 text-sm text-text-muted">
      {activationPhase === 'reconciling'
        ? 'Activated Profile verified. Checking runtime health and Pack surfaces…'
        : activationPhase === 'verifying'
          ? 'Checking the Host-owned Setup state. This can take up to five minutes after a cold restart…'
          : 'Submitting the reviewed Harness Profile…'}
    </p>}
    {profileReconfirmationRequired && !activationCommitted && <label className="mb-6 flex items-start gap-3 rounded-xl border border-border p-4 text-sm text-text-main">
      <input type="checkbox" checked={includeSourceAdditions} disabled={setupControlsLocked || reviewLoading}
        onChange={(event) => void changeSourceAdditions(event.target.checked)} />
      <span>Include new bundled Profile Packs and operation bindings in this review.
        Existing selections and settings are retained. Review the updated details below before activating.</span>
    </label>}
    {showHandoverChoice && <section className="mb-6 rounded-xl border border-border bg-bg-card p-5">
      <h2 className="font-medium text-text-main">Choose how to start this Profile</h2>
      <p className="mt-2 text-sm text-text-muted">Choose before activation. Activating a Profile prevents importing data from a previous development Host.</p>
      <label className="mt-4 flex items-start gap-3 text-sm text-text-main">
        <input type="radio" name="setup-handover-choice" checked={handoverChoice === 'fresh'} disabled={setupControlsLocked || handoverBusy || handoverAttempted || profileRegistryActive !== false || reviewLoading}
          onChange={() => { if (!activationInFlightRef.current) { setHandoverFlowStarted(true); setHandoverChoice('fresh'); } }} />
        <span>Start fresh without importing previous Host data.</span>
      </label>
      <label className="mt-3 flex items-start gap-3 text-sm text-text-main">
        <input type="radio" name="setup-handover-choice" checked={handoverChoice === 'migrate'} disabled={setupControlsLocked || handoverBusy || profileRegistryActive !== false || reviewLoading}
          onChange={() => { if (!activationInFlightRef.current) { setHandoverFlowStarted(true); setHandoverChoice('migrate'); setReviewed(false); } }} />
        <span>Review and migrate data from a previous development Host first.</span>
      </label>
      {handoverChoice === 'migrate' && <div className="mt-4">
        <DevelopmentHostHandover
          disabled={setupControlsLocked || profileRegistryActive !== false || reviewLoading}
          recoveryDisabled={setupControlsLocked}
          isBlocked={(recover) => activationInFlightRef.current || activationCommitted
            || (!recover && (profileRegistryActive !== false || reviewLoading))}
          onBusyChange={handleHandoverBusyChange}
          onCompleted={() => setHandoverCompleted(true)}
          onSafeCancellation={() => { setHandoverAttempted(false); setHandoverChoice(null); }}
        />
      </div>}
    </section>}
    <DefaultsReview
      nativeSlotGeneration={nativeSlotGeneration}
      setup={setup}
      reviewed={reviewed}
      activating={activating}
      activationCommitted={activationCommitted}
      error={setupError}
      reconfirmationRequired={profileReconfirmationRequired}
      activationAllowed={(!profileReconfirmationRequired || includeSourceAdditions) && activationAllowed}
      activationBlockedMessage={showHandoverChoice
        ? 'Choose to start fresh or review the previous Host migration before activation.'
        : undefined}
      onRecover={() => void recoverActivation(activationCommitted)}
      onReviewedChange={!registeredSourceAdditionsReview && setupRoute === 'legacy'
        ? setReviewed : undefined}
      onActivate={!registeredSourceAdditionsReview && setupRoute === 'legacy'
        ? () => void activate() : undefined}
    />
    {(nativeReviewFailed || (setupRoute === 'native' && !setup && setupError))
      && !activationCommitted && <div className="mt-4">
      <Button variant="outline" disabled={reviewLoading || setupControlsLocked || handoverBusy}
        onClick={reloadSetupAuthority}>Refresh desktop Setup review</Button>
    </div>}
  </div></div>;
}

function Header() {
  return <div className="mb-8 flex items-center gap-3 text-sm font-semibold text-text-main">
    <img src="/panel/assets/tobkiri-launcher-icon.png" alt="Tobkiri" data-asset-trust="bundled" className="h-9 w-9 rounded-lg border border-border" />
    {LAUNCHER_DISPLAY_NAME}
  </div>;
}
