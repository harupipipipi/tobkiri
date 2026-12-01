import {useEffect, useRef, useState, type ReactNode} from 'react';
import {AlertCircle, AlertTriangle} from 'lucide-react';
import {
  cancelPackVM,
  cleanupPackVM,
  consentPackVM,
  fetchPackVMProgress,
  preparePackVM,
  provisionPackVM,
  stopPackVM,
} from '@/src/lib/hostClient';
import type {
  ApiPackVMConsent,
  ApiPackVMDoctor,
  ApiPackVMOperation,
  ApiPackVMProvisioningPlan,
} from '@/src/lib/apiTypes';
import {
  cleanupConfirmationForInstance,
  clearPackVMOperationId,
  formatPackVMBytes,
  formatPackVMRecoveryError,
  isCanonicalPackVMOperationId,
  operationIsPolling,
  operationStatusLabel,
  readPackVMOperationId,
  stopConfirmationForInstance,
  userSafePackVMError,
  writePackVMOperationId,
} from '@/src/lib/packvmLifecycle';
import {useAppStore} from '@/src/store';
import {Badge} from '@/src/components/ui/Badge';
import {Button} from '@/src/components/ui/Button';
import {CopyErrorButton} from '@/src/components/ui/CopyErrorButton';
import {Card, CardContent, CardDescription, CardHeader, CardTitle} from '@/src/components/ui/Card';
import {Input} from '@/src/components/ui/Input';
import {PackDiagnostics} from './PackDiagnostics';

type PendingAction = 'prepare' | 'consent' | 'provision' | 'status' | 'cancel' | 'stop' | 'cleanup';

function statusVariant(doctor: ApiPackVMDoctor | null): 'success' | 'warning' | 'secondary' {
  if (doctor?.ready) return 'success';
  if (doctor) return 'warning';
  return 'secondary';
}

function safeUserError(error: unknown, fallback: string): string {
  const message = userSafePackVMError(error);
  return message || fallback;
}

function savedOperationCannotResume(error: unknown): boolean {
  const data = error && typeof error === 'object' && 'data' in error
    ? (error as {data?: unknown}).data
    : null;
  const code = data && typeof data === 'object' && 'code' in data
    ? (data as {code?: unknown}).code
    : null;
  if (code === 'INVALID_REQUEST') return true;
  const message = error instanceof Error ? error.message : '';
  return /operation_id is unknown|unknown.*operation|operation.*unknown|operation.*not found|not found|stale or tampered|session.*(?:mismatch|invalid)|different session/i.test(message);
}

function digestRow(label: string, value: string): ReactNode {
  return (
    <div>
      <dt className="font-medium text-text-main">{label}</dt>
      <dd className="mt-1 break-all font-mono">{value}</dd>
    </div>
  );
}

function typedFailureDiagnosticText(operation: ApiPackVMOperation): string | null {
  const diagnostic = operation.diagnostic;
  if (!operation.error_type && !diagnostic) return null;
  const lines: string[] = [];
  if (operation.error_type) {
    lines.push(`Failure type: ${userSafePackVMError(operation.error_type)}`);
  }
  if (diagnostic) {
    lines.push(`Diagnostic code: ${userSafePackVMError(diagnostic.code)}`);
    lines.push(`Stage: ${userSafePackVMError(diagnostic.stage)}`);
    lines.push(
      `Process result: ${userSafePackVMError(diagnostic.kind)}${
        diagnostic.exit_code === null ? '' : ` (${diagnostic.exit_code})`
      }`,
    );
    if (diagnostic.stderr) {
      lines.push(`Host diagnostic: ${userSafePackVMError(diagnostic.stderr)}`);
    }
  }
  return lines.join('\n');
}

function failureDiagnostic(operation: ApiPackVMOperation): ReactNode {
  const diagnostic = operation.diagnostic;
  const copiedDiagnostic = typedFailureDiagnosticText(operation);
  if (!copiedDiagnostic) return null;
  return (
    <div
      className="mt-3 rounded-lg border border-red-300/50 bg-red-500/5 p-3 text-xs text-text-muted"
      aria-label="Typed PackVM failure diagnostic"
      role="alert"
    >
      <div className="flex items-start gap-2">
        <AlertCircle aria-hidden="true" className="mt-0.5 h-4 w-4 shrink-0 text-destructive" />
        <dl className="min-w-0 flex-1 grid gap-2 sm:grid-cols-2">
          {operation.error_type ? (
            <div>
              <dt className="font-medium text-text-main">Failure type</dt>
              <dd className="mt-1 break-all font-mono">{userSafePackVMError(operation.error_type)}</dd>
            </div>
          ) : null}
          {diagnostic ? (
            <>
              <div>
                <dt className="font-medium text-text-main">Diagnostic code</dt>
                <dd className="mt-1 break-all font-mono">{userSafePackVMError(diagnostic.code)}</dd>
              </div>
              <div>
                <dt className="font-medium text-text-main">Stage</dt>
                <dd className="mt-1 break-all font-mono">{userSafePackVMError(diagnostic.stage)}</dd>
              </div>
              <div>
                <dt className="font-medium text-text-main">Process result</dt>
                <dd className="mt-1 break-all font-mono">
                  {userSafePackVMError(diagnostic.kind)}
                  {diagnostic.exit_code === null ? '' : ` (${diagnostic.exit_code})`}
                </dd>
              </div>
              {diagnostic.stderr ? (
                <div className="sm:col-span-2">
                  <dt className="font-medium text-text-main">Host diagnostic</dt>
                  <dd className="mt-1 whitespace-pre-wrap break-words">{userSafePackVMError(diagnostic.stderr)}</dd>
                </div>
              ) : null}
            </>
          ) : null}
        </dl>
        <CopyErrorButton
          label="Copy typed PackVM failure diagnostic"
          text={copiedDiagnostic}
        />
      </div>
    </div>
  );
}

export function PackVMLifecyclePanel() {
  const packVmDisabled = useAppStore((state) => state.packVmDisabled);
  if (packVmDisabled) {
    return (
      <Card aria-labelledby="packvm-lifecycle-title">
        <CardHeader>
          <CardTitle id="packvm-lifecycle-title">PackVM lifecycle</CardTitle>
          <CardDescription>PackVM is disabled in this Tobkiri build.</CardDescription>
        </CardHeader>
      </Card>
    );
  }
  return <LegacyPackVMLifecyclePanel />;
}

function LegacyPackVMLifecyclePanel() {
  const doctor = useAppStore((state) => state.packVmDoctor);
  const doctorLoading = useAppStore((state) => state.packVmDoctorLoading);
  const packVmError = useAppStore((state) => state.packVmError);
  const frontendCatalog = useAppStore((state) => state.frontendCatalog);
  const refreshPackVMDoctor = useAppStore((state) => state.refreshPackVMDoctor);
  const setPackVMDoctor = useAppStore((state) => state.setPackVMDoctor);
  const [plan, setPlan] = useState<ApiPackVMProvisioningPlan | null>(null);
  const [consent, setConsent] = useState<ApiPackVMConsent | null>(null);
  const [operation, setOperation] = useState<ApiPackVMOperation | null>(null);
  const [consentChecked, setConsentChecked] = useState(false);
  const [storageConsentChecked, setStorageConsentChecked] = useState(false);
  const [cleanupText, setCleanupText] = useState('');
  const [cleanupRequested, setCleanupRequested] = useState(false);
  const [restoring, setRestoring] = useState(false);
  const [pendingAction, setPendingAction] = useState<PendingAction | null>(null);
  const [lifecycleError, setLifecycleError] = useState<string | null>(null);
  const actionRef = useRef<PendingAction | null>(null);
  const restoreAttemptedRef = useRef(false);
  const settledOperationRef = useRef<string | null>(null);

  const beginAction = (action: PendingAction): boolean => {
    if (actionRef.current) return false;
    actionRef.current = action;
    setPendingAction(action);
    setLifecycleError(null);
    return true;
  };

  const finishAction = () => {
    actionRef.current = null;
    setPendingAction(null);
  };

  const verifyDoctorAfterSuccess = async (nextOperation: ApiPackVMOperation) => {
    if (settledOperationRef.current === nextOperation.operation_id) return;
    settledOperationRef.current = nextOperation.operation_id;
    const attested = await refreshPackVMDoctor();
    if (!attested?.ready) {
      setLifecycleError(
        'Provisioning reported success, but healthy PackVM attestation was not confirmed. Pack operations remain unavailable.',
      );
    }
  };

  const acceptOperation = async (
    nextOperation: ApiPackVMOperation,
    expectedOperationId: string,
  ) => {
    if (
      nextOperation.operation_id !== expectedOperationId
      || (
        nextOperation.operation_kind === 'provision'
        && plan
        && nextOperation.plan_digest !== plan.plan_digest
      )
    ) {
      clearPackVMOperationId();
      setPlan(null);
      setConsent(null);
      setConsentChecked(false);
      setStorageConsentChecked(false);
      setOperation(null);
      throw new Error('PackVM returned a stale or tampered operation record.');
    }
    setOperation(nextOperation);
    writePackVMOperationId(nextOperation.operation_id);
    if (nextOperation.state === 'succeeded' && nextOperation.operation_kind === 'provision') {
      await verifyDoctorAfterSuccess(nextOperation);
    } else if (nextOperation.state === 'succeeded' && nextOperation.operation_kind === 'cleanup') {
      const result = nextOperation.result;
      const currentDoctor = doctor ?? await refreshPackVMDoctor();
      if (!result || !currentDoctor || result.instance !== currentDoctor.instance) {
        throw new Error('PackVM returned a stale or tampered cleanup result.');
      }
      setPackVMDoctor({
        ...currentDoctor,
        ready: false,
        reason: result.missing
          ? 'PackVM cleanup confirmed the managed instance was already absent.'
          : 'PackVM instance was cleaned up.',
        attestation_digest: null,
      });
      clearPackVMOperationId();
      setPlan(null);
      setConsent(null);
      setCleanupRequested(false);
      setCleanupText('');
    }
  };

  const resumeOperation = async (operationId: string, action: PendingAction = 'status') => {
    if (!isCanonicalPackVMOperationId(operationId) || !beginAction(action)) return;
    try {
      const nextOperation = await fetchPackVMProgress(operationId);
      await acceptOperation(nextOperation, operationId);
    } catch (error) {
      if (savedOperationCannotResume(error)) {
        clearPackVMOperationId();
        setPlan(null);
        setConsent(null);
        setConsentChecked(false);
        setStorageConsentChecked(false);
        setOperation(null);
      }
      setLifecycleError(safeUserError(
        error,
        'The saved PackVM operation could not be resumed. Prepare a new plan before continuing.',
      ));
    } finally {
      finishAction();
    }
  };

  useEffect(() => {
    void refreshPackVMDoctor();
  }, [refreshPackVMDoctor]);

  useEffect(() => {
    if (restoreAttemptedRef.current) return;
    restoreAttemptedRef.current = true;
    const operationId = readPackVMOperationId();
    if (!operationId) return;
    setRestoring(true);
    void resumeOperation(operationId).finally(() => setRestoring(false));
  }, []);

  useEffect(() => {
    if (!operation || pendingAction || !operationIsPolling(operation.state)) return;
    const timer = window.setTimeout(() => {
      void resumeOperation(operation.operation_id);
    }, 750);
    return () => window.clearTimeout(timer);
  }, [operation?.operation_id, operation?.state, pendingAction]);

  const handlePrepare = async () => {
    if (!beginAction('prepare')) return;
    try {
      const nextPlan = await preparePackVM();
      setPlan(nextPlan);
      setConsent(null);
      setConsentChecked(false);
      setStorageConsentChecked(false);
      setOperation(null);
      clearPackVMOperationId();
      settledOperationRef.current = null;
    } catch (error) {
      setLifecycleError(safeUserError(error, 'PackVM provisioning plan could not be prepared.'));
    } finally {
      finishAction();
    }
  };

  const handleConsent = async () => {
    if (!plan || !consentChecked || (plan.storage_rebind && !storageConsentChecked)
      || !beginAction('consent')) return;
    try {
      const nextConsent = await consentPackVM({
        plan_digest: plan.plan_digest,
        ceremony_nonce: plan.ceremony_nonce,
        confirmation: plan.confirmation,
        approve_image_download: consentChecked,
        ...(plan.registration_update ? {
          previous_attestation_digest: plan.registration_update.previous_attestation_digest,
        } : {}),
        ...(plan.storage_rebind ? {storage_rebind_digest: plan.storage_rebind.digest} : {}),
      });
      if (
        nextConsent.plan_digest !== plan.plan_digest
        || nextConsent.image_digest !== plan.image_digest
        || nextConsent.image_size_bytes !== plan.image_size_bytes
        || nextConsent.image_source !== plan.image_source
        || nextConsent.image_download_approved !== consentChecked
        || (nextConsent.previous_attestation_digest ?? null)
          !== (plan.registration_update?.previous_attestation_digest ?? null)
        || (nextConsent.storage_rebind_digest ?? null) !== (plan.storage_rebind?.digest ?? null)
      ) {
        throw new Error('PackVM returned consent for a different pinned plan.');
      }
      setConsent(nextConsent);
    } catch (error) {
      setLifecycleError(safeUserError(error, 'PackVM consent was denied.'));
    } finally {
      finishAction();
    }
  };

  const handleProvision = async () => {
    if (!planIsAvailable || !plan || !consent || !beginAction('provision')) return;
    try {
      const operationId = globalThis.crypto?.randomUUID?.();
      if (!operationId || !isCanonicalPackVMOperationId(operationId)) {
        throw new Error('Tobkiri could not create a canonical PackVM operation identity.');
      }
      const nextOperation = await provisionPackVM({
        consent_id: consent.consent_id,
        operation_id: operationId,
      });
      await acceptOperation(nextOperation, operationId);
    } catch (error) {
      setLifecycleError(safeUserError(error, 'PackVM provisioning could not start.'));
    } finally {
      finishAction();
    }
  };

  const handleCancel = async () => {
    if (!operation || operation.state !== 'queued' || !beginAction('cancel')) return;
    try {
      const nextOperation = await cancelPackVM(operation.operation_id);
      if (nextOperation.state !== 'cancelled') {
        throw new Error('PackVM did not confirm cancellation.');
      }
      await acceptOperation(nextOperation, operation.operation_id);
    } catch (error) {
      setLifecycleError(safeUserError(error, 'PackVM cancellation was denied.'));
    } finally {
      finishAction();
    }
  };

  const handleStop = async () => {
    if (!doctor || !beginAction('stop')) return;
    try {
      const nextDoctor = await stopPackVM(stopConfirmationForInstance(doctor.instance));
      setPackVMDoctor(nextDoctor);
      setCleanupRequested(false);
      setCleanupText('');
    } catch (error) {
      setLifecycleError(safeUserError(error, 'PackVM stop was denied.'));
    } finally {
      finishAction();
    }
  };

  const handleCleanup = async () => {
    if (!doctor || cleanupText !== cleanupConfirmationForInstance(doctor.instance)) return;
    if (!beginAction('cleanup')) return;
    try {
      const cleanupOperationId = globalThis.crypto?.randomUUID?.();
      if (!cleanupOperationId || !isCanonicalPackVMOperationId(cleanupOperationId)) {
        throw new Error('Tobkiri could not create a canonical cleanup operation identity.');
      }
      const sourceOperationId = operation?.operation_kind === 'provision'
        && (operation.state === 'failed' || operation.state === 'interrupted')
        ? operation.operation_id
        : null;
      const nextOperation = await cleanupPackVM(
        cleanupText,
        cleanupOperationId,
        sourceOperationId,
      );
      await acceptOperation(nextOperation, cleanupOperationId);
    } catch (error) {
      setLifecycleError(safeUserError(error, 'PackVM cleanup was denied.'));
    } finally {
      finishAction();
    }
  };

  const operationStatus = operation
    ? `${operation.operation_kind === 'cleanup' ? 'Cleanup' : 'Provisioning'}: ${operationStatusLabel(operation.state, operation.operation_kind)}`
    : null;
  const cleanupConfirmation = doctor ? cleanupConfirmationForInstance(doctor.instance) : '';
  const hasActiveOperation = Boolean(operation && operationIsPolling(operation.state));
  const hostSupportsPackVM = doctor !== null
    && ['macos-arm64', 'linux-amd64', 'windows-amd64'].includes(doctor.platform);
  const canPrepareNewPlan = Boolean(
    hostSupportsPackVM
    && !doctor?.ready
    && !hasActiveOperation
    && (
      !operation
      || operation.state === 'failed'
      || operation.state === 'cancelled'
      || operation.state === 'succeeded'
    ),
  );
  const canPrepare = hostSupportsPackVM && !doctor?.ready && !hasActiveOperation && !pendingAction;
  const planIsAvailable = plan?.runtime_path_status === 'ready'
    && plan.launcher_reason === null
    && plan.image_source !== 'unavailable';
  const canConsent = Boolean(
    planIsAvailable && consentChecked && (!plan?.storage_rebind || storageConsentChecked)
      && !consent && !pendingAction,
  );
  const canProvision = Boolean(
    planIsAvailable && consent && !operation && !pendingAction,
  );

  return (
    <>
      <Card aria-labelledby="packvm-lifecycle-title">
        <CardHeader>
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div>
              <CardTitle id="packvm-lifecycle-title">PackVM lifecycle</CardTitle>
              <CardDescription>
                Provisioning is a Host-owned ceremony. Pack operations stay hidden until a fresh doctor check returns a healthy attestation.
              </CardDescription>
            </div>
            <Badge variant={statusVariant(doctor)} aria-live="polite">
              {doctor?.ready ? 'Healthy and attested' : doctor ? 'Not ready' : 'Not verified'}
            </Badge>
          </div>
        </CardHeader>
        <CardContent className="space-y-5">
          {doctorLoading ? (
            <p className="text-sm text-text-muted" role="status" aria-busy="true">
              Checking PackVM health…
            </p>
          ) : null}
          {packVmError ? (
            <div className="flex items-start gap-2 rounded-lg border border-amber-300 bg-amber-50 p-3 text-sm text-amber-800 dark:border-amber-900/40 dark:bg-amber-950/20 dark:text-amber-200" role="alert">
              <AlertTriangle aria-hidden="true" className="mt-0.5 h-4 w-4 shrink-0 text-amber-700 dark:text-amber-300" data-packvm-error-icon="readiness-warning" />
              <p className="min-w-0 flex-1 break-words">{formatPackVMRecoveryError(packVmError, safeUserError(packVmError, 'PackVM readiness could not be verified.'))}</p>
              <CopyErrorButton label="Copy PackVM readiness error" text={formatPackVMRecoveryError(packVmError, safeUserError(packVmError, 'PackVM readiness could not be verified.'))} />
            </div>
          ) : null}
          {lifecycleError ? (
            <div className="flex items-start gap-2 rounded-lg border border-red-300 bg-red-50 p-3 text-sm text-red-800 dark:border-red-900/40 dark:bg-red-950/20 dark:text-red-200" role="alert">
              <AlertCircle aria-hidden="true" className="mt-0.5 h-4 w-4 shrink-0" />
              <p className="min-w-0 flex-1 break-words">{lifecycleError}</p>
              <CopyErrorButton label="Copy PackVM lifecycle error" text={lifecycleError} />
            </div>
          ) : null}

          {doctor ? (
            <div className="rounded-lg border border-border bg-bg-main p-4">
              <div className="flex flex-wrap items-center justify-between gap-3">
                <div>
                  <p className="text-sm font-medium text-text-main">Doctor readiness</p>
                  <p className="mt-1 text-xs text-text-muted">
                    {doctor.ready
                      ? 'The authenticated PackVM supervisor answered the readiness check.'
                      : doctor.reason
                        ? formatPackVMRecoveryError(
                          doctor.reason,
                          userSafePackVMError(doctor.reason),
                        )
                        : 'The authenticated PackVM supervisor is not ready.'}
                  </p>
                </div>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => {
                    if (!beginAction('status')) return;
                    void refreshPackVMDoctor().finally(finishAction);
                  }}
                  disabled={Boolean(pendingAction)}
                  loading={pendingAction === 'status'}
                  aria-label="Run PackVM doctor again"
                >
                  Run doctor again
                </Button>
              </div>
              <dl className="mt-4 grid gap-3 text-xs text-text-muted sm:grid-cols-2">
                {digestRow('Backend', doctor.backend_id)}
                {digestRow('Instance', doctor.instance)}
                {digestRow('Platform', doctor.platform)}
                {doctor.attestation_digest
                  ? digestRow('Attestation digest', doctor.attestation_digest)
                  : null}
              </dl>
            </div>
          ) : null}

          {canPrepareNewPlan ? (
            <div className="rounded-lg border border-border p-4">
              <p className="text-sm font-medium text-text-main">Prepare a pinned provisioning plan</p>
              <p className="mt-1 text-sm leading-relaxed text-text-muted">
                Tobkiri will show the exact image source, size, digests, configuration, runner, and required disk space before asking for consent.
              </p>
              <Button
                className="mt-4"
                onClick={() => void handlePrepare()}
                disabled={!canPrepare}
                loading={pendingAction === 'prepare'}
              >
                {operation ? 'Prepare a new plan' : 'Prepare plan'}
              </Button>
            </div>
          ) : null}

          {plan ? (
            <div className="rounded-lg border border-border p-4">
              <div className="flex flex-wrap items-start justify-between gap-3">
                <div>
                  <p className="text-sm font-medium text-text-main">
                    {plan.storage_rebind ? 'Review the changed PackVM storage identity'
                      : plan.registration_update ? 'Update the existing PackVM registration' : 'Pinned plan'}
                  </p>
                  <p className="mt-1 text-xs text-text-muted">
                    Review these Host-provided facts before consenting. The Launcher never displays the Host executable path.
                  </p>
                </div>
                <Badge variant="outline">{plan.architecture}</Badge>
              </div>
              {plan.registration_update ? (
                <p className="mt-4 text-sm text-text-main">
                  Register the bundled helper and guest runner for future PackVM executions.
                  The existing image, VM disks, firmware, domain files, and user data will be preserved.
                  Existing VMs will not be restarted or reconnected by this update.
                </p>
              ) : null}
              <dl className="mt-4 grid gap-3 text-xs text-text-muted sm:grid-cols-2">
                {plan.registration_update ? <>
                  {digestRow('Previous registration', plan.registration_update.previous_attestation_digest)}
                  {digestRow('Previous configuration', plan.registration_update.previous_config_digest)}
                  {digestRow('Previous guest runner', plan.registration_update.previous_guest_runner_digest)}
                  {digestRow('Previous host build', plan.registration_update.previous_host_build_digest)}
                  {digestRow('New asset manifest', plan.registration_update.asset_manifest_digest)}
                </> : null}
                {plan.storage_rebind ? <>
                  {digestRow('Existing storage location', plan.storage_rebind.state_root)}
                  {digestRow('Existing instance location', plan.storage_rebind.instance_root)}
                  {digestRow('Previous device number', String(plan.storage_rebind.previous_device))}
                  {digestRow('Current device number', String(plan.storage_rebind.current_device))}
                  {digestRow('Unchanged storage inode', String(plan.storage_rebind.state_root_inode))}
                  {digestRow('Unchanged instance inode', String(plan.storage_rebind.instance_root_inode))}
                  {digestRow('Storage confirmation digest', plan.storage_rebind.digest)}
                </> : null}
                {digestRow('Image source', plan.image_source)}
                {digestRow('Image size', formatPackVMBytes(plan.image_size_bytes))}
                {digestRow('Image digest', plan.image_digest)}
                {digestRow('Configuration digest', plan.config_digest)}
                {digestRow('Guest runner digest', plan.guest_runner_digest)}
                {digestRow('Host build digest', plan.host_build_digest)}
                {digestRow('Plan digest', plan.plan_digest)}
                {digestRow('Required host free space', formatPackVMBytes(
                  plan.host_free_space_required_bytes,
                ))}
                {digestRow('Pinned image download', plan.image_download_required
                  ? formatPackVMBytes(plan.image_size_bytes)
                  : 'No image download required')}
              </dl>
              {plan.storage_rebind ? (
                <p className="mt-4 text-sm text-text-main" role="note">
                  The mounted device number changed. The Host verified the original registration,
                  directory paths and inodes, ownership, and immutable image. The old registration
                  has no volume UUID, so these checks do not prove that storage was never moved
                  or restored. Only continue if you recognize this existing storage and authorize
                  registering its current identity. The original registration will be retained.
                </p>
              ) : null}
              {plan.launcher_reason ? (
                <p className="mt-4 rounded-lg border border-amber-300 bg-amber-50 p-3 text-xs text-amber-800 dark:border-amber-900/40 dark:bg-amber-950/20 dark:text-amber-200" role="status">
                  {userSafePackVMError(plan.launcher_reason)}
                </p>
              ) : null}
              {planIsAvailable ? (
                <div className="mt-4 rounded-lg border border-border bg-bg-main p-3">
                  <p className="text-xs font-medium text-text-main">Exact confirmation phrase</p>
                  <p className="mt-1 break-all font-mono text-xs text-text-muted">
                    {userSafePackVMError(plan.confirmation)}
                  </p>
                </div>
              ) : null}
              {!consent && planIsAvailable ? (
                <div className="mt-4 space-y-3">
                  <label className="flex cursor-pointer items-start gap-3 text-sm text-text-main">
                    <input
                      type="checkbox"
                      className="mt-0.5 h-4 w-4 rounded border-border accent-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--ring-color)]"
                      checked={consentChecked}
                      onChange={(event) => setConsentChecked(event.target.checked)}
                      disabled={Boolean(pendingAction)}
                    />
                    <span>
                      {plan.registration_update
                        ? 'I reviewed the previous registration and new digests, and authorize this registration update while preserving existing VM files.'
                        : 'I reviewed this exact plan and authorize the pinned image action shown above.'}
                    </span>
                  </label>
                  {plan.storage_rebind ? (
                    <label className="flex cursor-pointer items-start gap-3 text-sm text-text-main">
                      <input
                        type="checkbox"
                        className="mt-0.5 h-4 w-4 rounded border-border accent-accent"
                        checked={storageConsentChecked}
                        onChange={(event) => setStorageConsentChecked(event.target.checked)}
                        disabled={Boolean(pendingAction)}
                      />
                      <span>I recognize this existing storage location and explicitly authorize its changed device identity.</span>
                    </label>
                  ) : null}
                  <Button
                    onClick={() => void handleConsent()}
                    disabled={!canConsent}
                    loading={pendingAction === 'consent'}
                  >
                    Record explicit consent
                  </Button>
                </div>
              ) : null}
            </div>
          ) : null}

          {consent ? (
            <div className="rounded-lg border border-emerald-300 bg-emerald-50 p-4 dark:border-emerald-900/40 dark:bg-emerald-950/20">
              <p className="text-sm font-medium text-emerald-800 dark:text-emerald-200">Plan consent recorded by Tobkiri</p>
              <p className="mt-1 text-xs text-emerald-700 dark:text-emerald-300">
                The consent is one-shot and is bound to the displayed plan digest. Provisioning can now be started once.
              </p>
              <Button
                className="mt-4"
                onClick={() => void handleProvision()}
                disabled={!canProvision}
                loading={pendingAction === 'provision'}
              >
                {plan?.registration_update ? 'Update registration' : 'Provision PackVM'}
              </Button>
            </div>
          ) : null}

          {restoring ? (
            <p className="text-sm text-text-muted" role="status" aria-busy="true">
              Resuming the saved PackVM operation status…
            </p>
          ) : null}

          {operation ? (
            <div className="rounded-lg border border-border p-4" aria-busy={pendingAction === 'status'}>
              <div className="flex flex-wrap items-start justify-between gap-3">
                <div>
                  <p className="text-sm font-medium text-text-main">
                    {operation.operation_kind === 'cleanup' ? 'Cleanup status' : 'Provisioning status'}
                  </p>
                  <p className="mt-1 break-all font-mono text-xs text-text-muted">
                    Operation {operation.operation_id}
                  </p>
                </div>
                <Badge variant={operation.state === 'succeeded' ? 'success' : operation.state === 'failed' ? 'destructive' : operation.state === 'interrupted' ? 'warning' : 'secondary'}>
                  {operationStatus}
                </Badge>
              </div>
              <ol
                className="mt-4 grid gap-2 text-xs text-text-muted sm:grid-cols-3"
                aria-label={operation.operation_kind === 'cleanup' ? 'Cleanup progress' : 'Provisioning progress'}
              >
                {(['queued', 'running', 'succeeded'] as const).map((state) => (
                  <li
                    key={state}
                    className={operation.state === state
                      ? 'rounded-md border border-accent bg-accent/10 p-2 font-medium text-text-main'
                      : operation.state === 'succeeded' && state !== 'succeeded'
                        ? 'rounded-md border border-emerald-300 bg-emerald-50 p-2 text-emerald-700 dark:border-emerald-900/40 dark:bg-emerald-950/20 dark:text-emerald-300'
                        : 'rounded-md border border-border p-2'}
                  >
                    {operationStatusLabel(state, operation.operation_kind)}
                  </li>
                ))}
              </ol>
              {operation.error ? (
                <div className="mt-3 flex items-start gap-2 text-sm text-destructive" role="alert">
                  <AlertCircle aria-hidden="true" className="mt-0.5 h-4 w-4 shrink-0" />
                  <p className="min-w-0 flex-1 break-words">{userSafePackVMError(operation.error)}</p>
                  <CopyErrorButton label="Copy PackVM operation error" text={userSafePackVMError(operation.error)} />
                </div>
              ) : null}
              {operation.state === 'failed' ? failureDiagnostic(operation) : null}
              {operation.state === 'queued' ? (
                <Button
                  className="mt-4"
                  variant="outline"
                  onClick={() => void handleCancel()}
                  disabled={Boolean(pendingAction)}
                  loading={pendingAction === 'cancel'}
                >
                  Cancel queued provisioning
                </Button>
              ) : null}
              {operation.state === 'interrupted' ? (
                <div className="mt-4 rounded-lg border border-amber-300 bg-amber-50 p-3 dark:border-amber-900/40 dark:bg-amber-950/20">
                  <p className="text-sm text-amber-800 dark:text-amber-200">
                    The Launcher restarted while this operation was in flight. Resume status to reattach to the persisted operation; no new approval or fallback is created.
                  </p>
                  <Button
                    className="mt-3"
                    variant="outline"
                    onClick={() => void resumeOperation(operation.operation_id)}
                    disabled={Boolean(pendingAction)}
                    loading={pendingAction === 'status'}
                  >
                    Resume status
                  </Button>
                </div>
              ) : null}
            </div>
          ) : null}

          {doctor && hostSupportsPackVM ? (
            <div className="flex flex-wrap items-center gap-3 border-t border-border pt-4">
              <Button
                variant="outline"
                onClick={() => void handleStop()}
                disabled={Boolean(pendingAction) || hasActiveOperation || !doctor.instance}
                loading={pendingAction === 'stop'}
              >
                Stop PackVM
              </Button>
              {!cleanupRequested ? (
                <Button
                  variant="destructive"
                  onClick={() => setCleanupRequested(true)}
                  disabled={Boolean(pendingAction) || hasActiveOperation || !doctor.instance}
                >
                  Clean up PackVM
                </Button>
              ) : null}
            </div>
          ) : null}

          {cleanupRequested && doctor && hostSupportsPackVM ? (
            <div className="rounded-lg border border-red-300 bg-red-50 p-4 dark:border-red-900/40 dark:bg-red-950/20" role="group" aria-labelledby="packvm-cleanup-title">
              <p id="packvm-cleanup-title" className="text-sm font-medium text-red-800 dark:text-red-200">
                Confirm PackVM cleanup
              </p>
              <p className="mt-1 text-xs text-red-700 dark:text-red-300">
                This deletes only the authenticated PackVM instance. Type the exact phrase to continue.
              </p>
              <Input
                className="mt-3 font-mono"
                label="Cleanup confirmation"
                value={cleanupText}
                onChange={(event) => setCleanupText(event.target.value)}
                onInput={(event) => setCleanupText(event.currentTarget.value)}
                placeholder={cleanupConfirmation}
                autoComplete="off"
                spellCheck={false}
                disabled={Boolean(pendingAction)}
              />
              <div className="mt-3 flex flex-wrap gap-3">
                <Button
                  variant="destructive"
                  onClick={() => void handleCleanup()}
                  disabled={cleanupText !== cleanupConfirmation || Boolean(pendingAction)}
                  loading={pendingAction === 'cleanup'}
                >
                  Delete authenticated PackVM
                </Button>
                <Button
                  variant="outline"
                  onClick={() => {
                    setCleanupRequested(false);
                    setCleanupText('');
                  }}
                  disabled={Boolean(pendingAction)}
                >
                  Keep PackVM
                </Button>
              </div>
            </div>
          ) : null}

          {!doctor?.ready ? (
            <p className="text-xs text-text-muted" role="status">
              No Pack operation is invokable until the authenticated doctor reports ready with an attestation digest.
            </p>
          ) : null}
        </CardContent>
      </Card>
      <PackDiagnostics diagnostics={frontendCatalog?.diagnostics ?? []} title="PackVM catalog diagnostics" />
    </>
  );
}
