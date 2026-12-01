import { useEffect, useState } from 'react';
import { useParams, useNavigate } from 'react-router';
import { type PackOperation, useAppStore } from '@/src/store';
import { useT } from '@/src/lib/i18n';
import { Button } from '@/src/components/ui/Button';
import { CopyErrorButton } from '@/src/components/ui/CopyErrorButton';
import { Badge } from '@/src/components/ui/Badge';
import { Switch } from '@/src/components/ui/Switch';
import { Card, CardHeader, CardTitle, CardContent } from '@/src/components/ui/Card';
import { panelRoutes } from '@/src/lib/routes';
import {AlertCircle, ArrowLeft, CircleHelp} from 'lucide-react';
import { InlineLoadError } from '@/src/components/ui/InlineLoadError';
import { FileInspectOperation } from '@/src/components/packs/FileInspectOperation';
import { PackDiagnostics } from '@/src/components/packs/PackDiagnostics';
import { PackVMLifecyclePanel } from '@/src/components/packs/PackVMLifecyclePanel';
import { PackVMAcceptanceOperation } from '@/src/components/packs/PackVMAcceptanceOperation';
import { PackScopeSummary } from '@/src/components/packs/PackScopeSummary';
import { InspectedProfileNotice } from '@/src/components/advanced/InspectedProfileNotice';
import { isProfileMutationBlocked, useProfileSelection } from '@/src/lib/profileSelection';
import { userSafePackVMError } from '@/src/lib/packvmLifecycle';
import { findCapturedPackOperation, isPackInCatalogScope } from '@/src/lib/packScope';

export function PackDetail() {
  const t = useT();
  const { id } = useParams();
  const navigate = useNavigate();
  const packs = useAppStore(state => state.packs);
  const packCatalogBinding = useAppStore(state => state.packCatalogBinding);
  const packsLoading = useAppStore(state => state.packsLoading);
  const packsError = useAppStore(state => state.packsError);
  const packTogglePending = useAppStore(state => state.packTogglePending);
  const packInstallPending = useAppStore(state => state.packInstallPending);
  const packApprovalPending = useAppStore(state => state.packApprovalPending);
  const packMutationUnknown = useAppStore(state => state.packMutationUnknown);
  const packLegacyRecovery = useAppStore(state => state.packLegacyRecovery);
  const packOperationUnknown = useAppStore(state => state.packOperationUnknown);
  const frontendCatalog = useAppStore(state => state.frontendCatalog);
  const frontendCatalogLoading = useAppStore(state => state.frontendCatalogLoading);
  const frontendCatalogError = useAppStore(state => state.frontendCatalogError);
  const packVmDisabled = useAppStore(state => state.packVmDisabled);
  const runtimeReady = useAppStore(state => state.runtimeReady);
  const packVmDoctor = useAppStore(state => state.packVmDisabled ? null : state.packVmDoctor);
  const packOperationPending = useAppStore(state => state.packOperationPending);
  const loadPacks = useAppStore(state => state.loadPacks);
  const loadFrontendCatalog = useAppStore(state => state.loadFrontendCatalog);
  const invokePackOperation = useAppStore(state => state.invokePackOperation);
  const installPack = useAppStore(state => state.installPack);
  const approvePack = useAppStore(state => state.approvePack);
  const revokePackApproval = useAppStore(state => state.revokePackApproval);
  const showDialog = useAppStore(state => state.showDialog);
  const togglePack = useAppStore(state => state.togglePack);
  const addToast = useAppStore(state => state.addToast);
  const clearAbsentLegacyPackMutation = useAppStore(
    state => state.clearAbsentLegacyPackMutation,
  );
  const verifyPackMutationStatus = useAppStore(state => state.verifyPackMutationStatus);
  const [installing, setInstalling] = useState(false);
  const [approving, setApproving] = useState(false);
  const [verifyingStatus, setVerifyingStatus] = useState(false);
  const {selectedProfileId} = useProfileSelection();

  const pack = packs.find(p => p.id === id);
  const unknownPackMutation = pack
    ? Object.values(packMutationUnknown).find((record) => record.metadata.pack_id === pack.id)
    : undefined;
  const legacyRecovery = unknownPackMutation
    ? packLegacyRecovery[unknownPackMutation.key]
    : undefined;
  const unknownPackRecords = pack
    ? [
      ...Object.values(packMutationUnknown),
      ...Object.values(packOperationUnknown),
    ].filter((record) => (
      record.metadata.pack_id === pack.id && !packLegacyRecovery[record.key]
    ))
    : [];
  const mutationResultUnknown = Boolean(
    pack && (
      unknownPackMutation
      || Object.values(packOperationUnknown).some((record) => record.metadata.pack_id === pack.id)
    ),
  );

  useEffect(() => {
    if (packs.length === 0) void loadPacks();
  }, [packs.length, loadPacks]);

  useEffect(() => {
    if (packVmDoctor?.ready || (packVmDisabled && runtimeReady)) {
      void loadFrontendCatalog();
    }
  }, [
    loadFrontendCatalog,
    packVmDoctor,
    packVmDisabled,
    runtimeReady,
    pack?.id,
    pack?.installed,
    pack?.approved,
    pack?.enabled,
    pack?.approvalStatus,
  ]);

  if (packsLoading && packs.length === 0) {
    return (
      <div className="flex flex-1 flex-col gap-5 p-6" role="status" aria-label={t('pack.loading')}>
        <div className="h-8 w-64 animate-pulse rounded bg-bg-hover" />
        <div className="grid gap-6 lg:grid-cols-2">
          {[0, 1, 2].map((item) => <div key={item} className="h-48 animate-pulse rounded-xl border border-border bg-bg-card" />)}
        </div>
      </div>
    );
  }

  if (packsError && !pack) {
    return (
      <div className="flex flex-1 items-center justify-center p-6">
        <div className="w-full max-w-xl">
          <InlineLoadError
            title="Pack details could not be loaded"
            message={packsError}
            onRetry={() => void loadPacks()}
            retrying={packsLoading}
          />
        </div>
      </div>
    );
  }

  if (!pack) {
    return (
      <div className="flex-1 flex items-center justify-center">
        <div className="text-center">
          <p className="text-sm font-medium text-text-main">Pack not found</p>
          <Button className="mt-3" variant="outline" onClick={() => navigate(panelRoutes.packs)}>Back to packs</Button>
        </div>
      </div>
    );
  }

  const packScopeAuthoritative = isPackInCatalogScope(pack, packCatalogBinding);
  const profileTransitionPending = Object.values(packTogglePending).some(Boolean);
  const scopedProfileId = packCatalogBinding?.profile_id ?? 'unavailable';
  const profileWriteBlocked = isProfileMutationBlocked(selectedProfileId, scopedProfileId === 'unavailable' ? null : scopedProfileId);
  const guardedOperationInvoke = (operationId: string, payload: Record<string, unknown>) => {
    if (profileWriteBlocked) {
      return Promise.reject(new Error(
        `Profile-scoped write locked: the inspected Profile "${selectedProfileId}" is not ` +
        `the active execution Profile "${scopedProfileId}". Activate it on the Profile page ` +
        'before invoking.',
      ));
    }
    return invokePackOperation(pack.id, operationId, payload);
  };

  const handleToggle = async () => {
    if (!packScopeAuthoritative) return;
    const key = pack.enabled ? 'packs.toggle_off' : 'packs.toggle_on';
    if (await togglePack(pack.id)) addToast(t(key, { name: pack.name }), 'success');
  };

  const handleInstall = async () => {
    setInstalling(true);
    try {
      await installPack(pack.id);
    } finally {
      setInstalling(false);
    }
  };

  const handleApprove = async () => {
    setApproving(true);
    try {
      await approvePack(pack.id);
    } finally {
      setApproving(false);
    }
  };

  const handleVerifyStatus = async () => {
    setVerifyingStatus(true);
    try {
      for (const record of unknownPackRecords) {
        await verifyPackMutationStatus(record.key);
      }
    } finally {
      setVerifyingStatus(false);
    }
  };

  const approvalRevoked = pack.approvalStatus === 'revoked'
    || pack.approvalReason === 'approval_revoked'
    || pack.approvalIssues.includes('approval_revoked');

  const diagnostics = (frontendCatalog?.diagnostics ?? []).filter((diagnostic) => (
    diagnostic.owner_pack_id === pack.id || diagnostic.pack_id === pack.id
  ));
  const backendUnavailableForOperation = (operationId: string) => diagnostics.some((diagnostic) => (
    diagnostic.code === 'production_backend_unavailable'
    && diagnostic.operation_id === operationId
  ));
  const contributionForOperation = (operation: PackOperation) => {
    const {operationId, contractId} = operation;
    if (!packScopeAuthoritative || backendUnavailableForOperation(operationId)) return null;
    if (packVmDisabled) return findCapturedPackOperation(frontendCatalog, pack, operation);
    return frontendCatalog?.contributions.find((contribution) => (
        contribution.owner_pack_id === pack.id
        && contribution.action_contract === contractId
        && (
          contribution.operation_id === operationId
          || contribution.contribution_id === operationId
          || contribution.label === operationId
        )
    ));
  };
  const declaredOperations = pack.operations ?? [];
  const operations = packVmDisabled
    ? declaredOperations.filter((operation) => contributionForOperation(operation))
    : (packVmDoctor?.ready ? declaredOperations : []);

  const handleRevoke = () => {
    if (!packScopeAuthoritative || !pack.installed || !pack.approved || pack.type === 'core' || pack.required) return;
    showDialog({
      title: `Revoke ${pack.name} approval?`,
      message: `This will revoke Tobkiri approval and access for ${pack.name}. The Pack will be disabled, and its capabilities will be unavailable until a new approval succeeds.`,
      confirmText: 'Revoke approval',
      confirmPendingText: 'Revoking approval…',
      cancelText: 'Keep approval',
      onConfirm: () => revokePackApproval(pack.id),
    });
  };

  return (
    <div className="flex-1 overflow-y-auto page-enter">
      <div className="mx-auto max-w-4xl px-6 py-8 flex flex-col gap-6">
        {/* Header */}
        <div className="flex items-center justify-between gap-4">
          <div className="flex items-center gap-3 min-w-0">
            <Button variant="ghost" size="icon" onClick={() => navigate(panelRoutes.packs)} aria-label="Back to packs">
              <ArrowLeft className="h-4 w-4" />
            </Button>
            <div className="min-w-0">
              <div className="flex items-center gap-2 flex-wrap">
                <h1 className="text-xl font-semibold tracking-tight text-text-main">{pack.name}</h1>
                <Badge variant="outline">{pack.version}</Badge>
                <Badge variant={pack.type === 'core' ? 'default' : 'secondary'}>{pack.type}</Badge>
                <Badge variant={pack.installed ? 'success' : 'outline'}>
                  {pack.installed ? 'Installed' : 'Available'}
                </Badge>
                <Badge variant={packScopeAuthoritative ? (pack.approved ? 'success' : approvalRevoked ? 'destructive' : 'warning') : profileTransitionPending ? 'secondary' : 'warning'}>
                  {packScopeAuthoritative
                    ? (pack.approved ? 'Approved' : approvalRevoked ? 'Approval revoked' : 'Needs approval')
                    : profileTransitionPending ? 'Updating Profile' : 'Profile state unavailable'}
                </Badge>
              </div>
              <p className="mt-0.5 text-sm text-text-muted">{pack.description}</p>
            </div>
          </div>
          <div className="flex items-center gap-3 shrink-0">
            {!pack.installed ? (
              <Button
                size="sm"
                onClick={() => void handleInstall()}
                loading={installing || Boolean(packInstallPending[pack.id])}
                disabled={!packScopeAuthoritative || profileWriteBlocked || mutationResultUnknown}
              >
                Install
              </Button>
            ) : !pack.approved ? (
              <div className="flex items-center gap-3">
                {approvalRevoked ? (
                  <span className="max-w-56 text-right text-xs text-text-muted" role="status">
                    Tobkiri approval revoked. Approve again before enabling this Pack.
                  </span>
                ) : null}
                <Button size="sm" onClick={() => void handleApprove()} loading={approving} disabled={!packScopeAuthoritative || profileWriteBlocked || mutationResultUnknown}>
                  Approve
                </Button>
              </div>
            ) : pack.required ? (
              <Badge variant={packScopeAuthoritative ? 'secondary' : 'warning'}>
                {packScopeAuthoritative
                  ? `Required by active execution Profile · ${scopedProfileId}`
                  : 'Profile-scoped requirement unavailable'}
              </Badge>
            ) : !packScopeAuthoritative ? (
              <Badge variant={profileTransitionPending ? 'secondary' : 'warning'}>
                {profileTransitionPending ? 'Updating Profile' : 'Profile-scoped Pack actions unavailable'}
              </Badge>
            ) : (
              <>
                <Button
                  variant="destructive"
                  size="sm"
                  className="min-h-11"
                  onClick={handleRevoke}
                  loading={Boolean(packApprovalPending[pack.id])}
                  aria-busy={Boolean(packApprovalPending[pack.id])}
                  disabled={!packScopeAuthoritative || profileWriteBlocked || pack.type === 'core' || Boolean(packApprovalPending[pack.id]) || mutationResultUnknown}
                  aria-label={`Revoke approval for ${pack.name}`}
                  title={pack.type === 'core' ? 'Core Packs cannot have approval revoked.' : undefined}
                >
                  {packApprovalPending[pack.id] ? 'Revoking approval…' : 'Revoke approval'}
                </Button>
                <span className="text-sm text-text-muted">{pack.enabled ? t('packs.enabled') : t('packs.disabled')}</span>
                <Switch
                  checked={pack.enabled}
                  disabled={
                    !packScopeAuthoritative
                    || profileWriteBlocked
                    || pack.type === 'core'
                    || Boolean(packTogglePending[pack.id])
                    || Boolean(packApprovalPending[pack.id])
                    || mutationResultUnknown
                  }
                  onCheckedChange={() => { void handleToggle(); }}
                  aria-label={`Toggle ${pack.name}`}
                  aria-busy={Boolean(packTogglePending[pack.id])}
                  title={pack.type === 'core' ? 'Core Packs cannot be disabled.' : undefined}
                />
              </>
            )}
          </div>
        </div>
        <PackScopeSummary binding={packCatalogBinding} pack={pack} stale={Boolean(packsError)} transitioning={profileTransitionPending} />
        <InspectedProfileNotice surfaceProfileId={packCatalogBinding?.profile_id ?? null} />
        {mutationResultUnknown ? (
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-amber-300/70 bg-amber-50/70 px-4 py-3 text-sm text-amber-800 dark:border-amber-800/60 dark:bg-amber-950/20 dark:text-amber-200" role="alert">
            <CircleHelp className="h-4 w-4 shrink-0 text-amber-600" aria-hidden="true" data-error-icon="pack-mutation-unknown" />
            <span className="min-w-0 flex-1">
              {legacyRecovery
                ? 'This legacy recovery lock is absent from the current data root and contradicts the authoritative catalog.'
                : 'The result of a Pack mutation is unknown. Refresh the authoritative catalog before trying again.'}
            </span>
            <CopyErrorButton label="Copy unknown Pack mutation result" text="The result of a Pack mutation is unknown. Refresh the authoritative catalog before trying again." />
            {legacyRecovery ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => showDialog({
                  title: 'Clear stale recovery lock?',
                  message: 'Tobkiri verified that this legacy request does not exist in the current data root and that the authoritative catalog does not show its expected result. Clearing removes only this exact local recovery lock. It does not install, approve, enable, disable, or send any Pack request.',
                  confirmText: 'Clear local lock',
                  cancelText: 'Keep lock',
                  onConfirm: () => clearAbsentLegacyPackMutation(
                    legacyRecovery.key,
                    legacyRecovery.requestId,
                  ),
                })}
              >
                Review recovery
              </Button>
            ) : null}
            {unknownPackRecords.length > 0 ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                loading={verifyingStatus}
                disabled={verifyingStatus}
                onClick={() => void handleVerifyStatus()}
              >
                Verify status
              </Button>
            ) : null}
            <Button type="button" variant="outline" size="sm" onClick={() => void loadPacks(true)}>Refresh catalog</Button>
          </div>
        ) : null}

        <Card>
          <CardHeader>
            <CardTitle>v4 artifact binding</CardTitle>
          </CardHeader>
          <CardContent>
            <dl className="grid gap-3 text-xs text-text-muted sm:grid-cols-2">
              <div>
                <dt className="font-medium text-text-main">Artifact digest</dt>
                <dd className="mt-1 break-all font-mono">{pack.artifactDigest || 'Unavailable'}</dd>
              </div>
              <div>
                <dt className="font-medium text-text-main">Catalog revision</dt>
                <dd className="mt-1 break-all font-mono">{pack.catalogRevision || 'Unavailable'}</dd>
              </div>
              <div>
                <dt className="font-medium text-text-main">Profile revision</dt>
                <dd className="mt-1 break-all font-mono">{pack.profileRevision || 'Unavailable'}</dd>
              </div>
              <div>
                <dt className="font-medium text-text-main">Plan digest</dt>
                <dd className="mt-1 break-all font-mono">{pack.planDigest || 'Unavailable'}</dd>
              </div>
            </dl>
          </CardContent>
        </Card>

        <PackVMLifecyclePanel />

        {/* Content grid */}
        <div className="grid gap-6 lg:grid-cols-2">
          <Card>
            <CardHeader>
              <CardTitle>{t('pack.capabilities')}</CardTitle>
            </CardHeader>
            <CardContent>
              {pack.capabilities.length === 0 ? (
                <p className="text-sm text-text-muted">No capabilities registered.</p>
              ) : (
                <ul className="space-y-3">
                  {pack.capabilities.map((cap, i) => (
                    <li key={i} className="flex flex-col gap-0.5">
                      <span className="text-sm font-medium text-text-main">{cap.name}</span>
                      <span className="text-xs text-text-muted">{cap.description}</span>
                    </li>
                  ))}
                </ul>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>{t('pack.flows')}</CardTitle>
            </CardHeader>
            <CardContent>
              {pack.flows.length === 0 ? (
                <p className="text-sm text-text-muted">No flows available.</p>
              ) : (
                <ul className="space-y-2">
                  {pack.flows.map((flow, i) => (
                    <li key={i} className="rounded-lg border border-border p-3">
                      <span className="text-sm font-medium text-text-main">{flow}</span>
                    </li>
                  ))}
                </ul>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>{t('pack.dependencies')}</CardTitle>
            </CardHeader>
            <CardContent>
              {pack.dependencies.length === 0 ? (
                <p className="text-sm text-text-muted">No dependencies.</p>
              ) : (
                <div className="flex flex-wrap gap-2">
                  {pack.dependencies.map((dep, i) => (
                    <Badge key={i} variant="secondary">{dep}</Badge>
                  ))}
                </div>
              )}
            </CardContent>
          </Card>
        </div>

        <PackDiagnostics diagnostics={diagnostics} />

        <Card>
          <CardHeader>
            <CardTitle>Declared operations</CardTitle>
            <p className="text-sm leading-relaxed text-text-muted">
              Operations are callable only when Tobkiri exposes the Pack contribution in the current verified v4 catalog.
            </p>
          </CardHeader>
          <CardContent>
            {!packVmDisabled && !packVmDoctor?.ready ? (
              <p className="text-sm text-text-muted" role="status">
                Pack operations are hidden until PackVM doctor reports a healthy attestation.
              </p>
            ) : frontendCatalogLoading ? (
              <p className="text-sm text-text-muted" role="status">Loading the verified capability catalog…</p>
            ) : frontendCatalogError ? (
              <div className="flex items-start gap-2 text-sm text-destructive" role="alert">
                <AlertCircle aria-hidden="true" className="mt-0.5 h-4 w-4 shrink-0" />
                <p className="min-w-0 flex-1 break-words">{userSafePackVMError(frontendCatalogError)}</p>
                <CopyErrorButton label="Copy PackVM catalog error" text={userSafePackVMError(frontendCatalogError)} />
              </div>
            ) : operations.length === 0 ? (
              <p className="text-sm text-text-muted">
                {packVmDisabled
                  ? 'No Pack operations are available in the current Profile.'
                  : 'No operations declared by this Pack.'}
              </p>
            ) : (
              <ul className="space-y-3">
                {operations.map((operation) => {
                  const contribution = contributionForOperation(operation);
                  const callable = operation.invokable
                    && Boolean(contribution)
                    && packScopeAuthoritative
                    && !approvalRevoked
                    && !backendUnavailableForOperation(operation.operationId);
                  return (
                    <li className="rounded-lg border border-border p-3" key={operation.operationId}>
                      <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="min-w-0">
                          <p className="break-all text-sm font-medium text-text-main">{operation.operationId}</p>
                          <p className="mt-1 break-all text-xs text-text-muted">Contract: {operation.contractId}</p>
                          <p className="mt-1 break-all text-xs text-text-muted">Provider: {operation.providerId}</p>
                        </div>
                        <Badge variant={callable ? 'success' : 'secondary'}>
                          {callable ? 'Callable' : 'Not callable'}
                        </Badge>
                      </div>
                      {operation.capabilities.length > 0 ? (
                        <div className="mt-3 flex flex-wrap gap-2">
                          {operation.capabilities.map((capability) => (
                            <Badge key={capability} variant="outline">{capability}</Badge>
                          ))}
                        </div>
                      ) : null}
                      {!callable ? (
                        <p className="mt-3 text-xs text-text-muted">
                          {approvalRevoked
                            ? 'Approval is revoked; invocation is unavailable.'
                            : !packScopeAuthoritative
                              ? 'The active execution Profile scope does not match this Pack; invocation is unavailable.'
                            : backendUnavailableForOperation(operation.operationId)
                              ? 'The production backend for this operation is unavailable.'
                              : operation.invokable
                                ? 'Waiting for a verified Pack contribution from Tobkiri.'
                                : 'Tobkiri has not exposed a verified capability route.'}
                        </p>
                      ) : null}
                    </li>
                  );
                })}
              </ul>
            )}
          </CardContent>
        </Card>

        {operations.map((operation) => operation.operationId === 'rumi_file_inspect_pack.file-inspect' ? (
          <FileInspectOperation
            key={`${operation.operationId}-surface`}
            operation={operation}
            pack={pack}
            contributionVerified={Boolean(contributionForOperation(operation))
              && packScopeAuthoritative
              && !backendUnavailableForOperation(operation.operationId)
              && !frontendCatalog?.quarantined_pack_ids.includes(pack.id)}
            pending={Boolean(packOperationPending[`${pack.id}:${operation.operationId}`])
              || Object.values(packOperationUnknown).some((record) => (
                record.metadata.pack_id === pack.id
                && record.metadata.operation_id === operation.operationId
              ))}
            onInvoke={(payload) => guardedOperationInvoke(operation.operationId, payload)}
          />
        ) : null)}
        {operations.map((operation) => operation.operationId === 'tobkiri_packvm_sandbox_qa_pack.probe_isolation' ? (
          <PackVMAcceptanceOperation
            key={`${operation.operationId}-acceptance-surface`}
            operation={operation}
            pack={pack}
            contributionVerified={Boolean(contributionForOperation(operation))
              && packScopeAuthoritative
              && !backendUnavailableForOperation(operation.operationId)
              && !frontendCatalog?.quarantined_pack_ids.includes(pack.id)}
            pending={Boolean(packOperationPending[`${pack.id}:${operation.operationId}`])
              || Object.values(packOperationUnknown).some((record) => (
                record.metadata.pack_id === pack.id
                && record.metadata.operation_id === operation.operationId
              ))}
            onInvoke={(payload) => guardedOperationInvoke(operation.operationId, payload)}
          />
        ) : null)}
      </div>
    </div>
  );
}
