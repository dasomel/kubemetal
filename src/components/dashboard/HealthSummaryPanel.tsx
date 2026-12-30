import React, { useCallback, useEffect, useRef, useState } from 'react';
import { AlertTriangle, Check, CheckCircle2, Copy, Loader2, RefreshCw, ShieldCheck } from 'lucide-react';
import { useTranslation } from '../../i18n/i18nContext';
import { dateLocale } from '../../lib/dateLocale';
import { useColima } from '../../hooks/useColima';
import { changeKey, clusterView, stackView } from '../../lib/clusterView';
import { errorText } from '../../lib/forwardRefusal';
import { useSupportBundle } from '../../hooks/useSupportBundle';
import { onDeployTargetSaved } from '../../hooks/useDeployTarget';
import { HealthCorrelation } from './HealthCorrelation';
import type { ComponentHealth, HealthState } from '../../types/ipc';
import {
  createHealthSummaryController,
  defaultHealthSummarySource,
  getHealthStateVisuals,
  type HealthSummaryState,
  initialHealthSummaryState,
} from './healthSummaryState';

const UNKNOWN_COMPONENT_HEALTH: ComponentHealth = {
  status: 'unknown',
  cause_code: null,
  cause_detail: null,
};

export const HealthSummaryPanel: React.FC = () => {
  const [state, setState] = useState<HealthSummaryState>(initialHealthSummaryState);
  const controllerRef = useRef<ReturnType<typeof createHealthSummaryController> | null>(null);

  const { status, failed, requested, stackOutdated } = useColima();
  const view = clusterView(status, failed, requested);
  const stack = stackView(view, status, stackOutdated);
  const changing = changeKey(view);
  // What of the shared read the summary judges: a difference makes the summary old.
  const cluster = changing ? 'changing' : stack === 'checking' ? null : [
    stack, status?.kubernetes_active, status?.mlflow_ready, status?.seaweedfs_ready,
    status?.artifact_store_wired, status?.stack_provisioned,
  ].join(':');

  useEffect(() => {
    const controller = createHealthSummaryController(defaultHealthSummarySource, setState);
    controllerRef.current = controller;
    void controller.fetch();
    const unsubscribe = onDeployTargetSaved(() => void controller.targetSaved());
    return () => {
      unsubscribe();
      controller.dispose();
    };
  }, []);

  useEffect(() => {
    void controllerRef.current?.observe(cluster);
  }, [cluster]);

  const handleRefresh = useCallback(() => {
    void controllerRef.current?.fetch();
  }, []);

  return (
    <HealthSummaryView state={state} onRefresh={handleRefresh}
      changing={status?.vm_change_running ?? requested}>
      <SnapshotSupportBundle snapshotId={state.summary?.correlation_id} />
    </HealthSummaryView>
  );
};

// D22 (#17): the keyed subtree owns bundle requests/results for one displayed ID.
// Refresh unmounts it, fencing late IPC completions; cost: prior results clear on refresh.
const SnapshotSupportBundle: React.FC<{ snapshotId?: string }> = ({ snapshotId }) => {
  const bundle = useSupportBundle(snapshotId);
  const [copied, setCopied] = useState(false);
  const [externalPath, setExternalPath] = useState('');
  return <SupportBundleSection bundle={bundle} copied={copied} setCopied={setCopied}
    externalPath={externalPath} setExternalPath={setExternalPath} />;
};

export const HealthSummaryView: React.FC<{
  state: HealthSummaryState;
  onRefresh: () => void;
  /** #419: the start or stop under way. No verdict taken before it says anything meanwhile. */
  changing?: string | null;
  children?: React.ReactNode;
}> = ({ state: shown, onRefresh, changing, children }) => {
  const { t, language } = useTranslation();
  const changingKey = changing ? `cluster.changing.${changing}` : null;
  const state = changingKey && shown.summary ? { ...shown, stale: true } : shown;
  const valueLabel = (value: boolean) => t(value ? 'health.value.yes' : 'health.value.no');
  const unavailable = t('health.value.unavailable');

  return (
    <section className="animate-card-in rounded-xl bg-surface p-4 shadow-panel" aria-labelledby="health-summary-title">
      <div className="flex items-start justify-between gap-3 mb-4">
        <div>
          <h2 id="health-summary-title" className="text-heading text-ink">{t('health.title')}</h2>
          <p className="text-caption text-inkMuted mt-0.5">{t('health.subtitle')}</p>
        </div>
        <button
          type="button"
          onClick={onRefresh}
          disabled={state.loading}
          className="shrink-0 px-3 py-1.5 rounded-md bg-surfaceRaised hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed text-ink text-caption font-medium flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
        >
          {state.loading ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <RefreshCw className="w-3.5 h-3.5" />}
          <span>{state.loading ? t('health.refreshing') : t('health.refresh')}</span>
        </button>
      </div>

      {state.error !== null && (
        <p className="rounded-lg bg-surfaceRaised p-3 text-caption text-danger flex gap-2" role="alert">
          <AlertTriangle className="w-4 h-4 shrink-0" />
          <span>{t('health.fetchFailed', { error: state.error })}</span>
        </p>
      )}

      {state.summary && (() => {
        const overallDetail = state.summary.overall_detail;
        const overallVisuals = getHealthStateVisuals(overallDetail.status, state.stale);
        const deployTargetHealth = state.summary.components.deploy_target ?? UNKNOWN_COMPONENT_HEALTH;
        const { components } = state.summary;
        // The backend copies the worst component's verdict, so the first equal one is its source.
        const source = ([
          ['health.component.colima', components.colima],
          ['health.component.guardrails', components.guardrails],
          ['health.component.kagent', components.kagent],
          [state.summary.deploy_target ? 'health.component.deployTarget' : 'health.component.deployTargetUnknown', components.deploy_target],
        ] as const).find(([, health]) => health != null
          && overallDetail.cause_code != null
          && health.status === overallDetail.status
          && health.cause_code === overallDetail.cause_code
          && health.cause_detail === overallDetail.cause_detail)?.[0];
        return (
          <>
            <div
              className="flex flex-wrap items-center gap-2 mb-3 text-caption text-inkMuted"
              data-health-overall={state.stale ? 'stale' : overallDetail.status}
            >
              <StatusIndicator dotClass={overallVisuals.dotClass} />
              {state.stale ? (
                <span className="text-bodyStrong text-ink">{t(changingKey ?? 'health.currentUnavailable')}</span>
              ) : (
                <>
                  <span className="text-bodyStrong text-ink">
                    {t(`health.state.${overallDetail.status}`)}
                  </span>
                  <StatusBadge status={overallDetail.status} />
                  {source && <span>{t('health.source', { component: t(source) })}</span>}
                  {overallDetail.cause_code && (
                    <span className={overallVisuals.causeClass}>
                      {t(`health.cause.${overallDetail.cause_code}`)}
                      {overallDetail.cause_detail ? ` · ${errorText(overallDetail.cause_detail, t)}` : ''}
                    </span>
                  )}
                </>
              )}
              {state.fetchedAt && <span className="text-inkFaint">{t('health.fetchedAt', { time: new Date(state.fetchedAt).toLocaleTimeString(dateLocale(language)) })}</span>}
            </div>
            <HealthCorrelation snapshot={state.summary} />
            {state.stale && <p className="text-caption text-inkMuted mb-3">{t('health.previousSnapshot')}</p>}

            <div className="grid grid-cols-1 lg:grid-cols-3 gap-3">
              <HealthComponent
                componentId="cluster"
                title={t('health.component.colima')}
                health={state.summary.components.colima}
                error={state.summary.colima_error}
                stale={state.stale}
              >
                {state.summary.colima && !state.summary.colima.status_probe_error && (
                  <StatusLines lines={[
                    [t('health.colima.running'), state.summary.colima.is_running],
                    [t('health.colima.kubernetes'), state.summary.colima.kubernetes_active],
                    // D22: a failed deploy query observed nothing about the stack, and without
                    // K3s there was none (#419).
                    ...(state.summary.colima.stack_probe_error
                      || !state.summary.colima.kubernetes_active ? [] : [
                      [t('health.colima.stackProvisioned'), state.summary.colima.stack_provisioned],
                      [t('health.colima.mlflow'), state.summary.colima.mlflow_ready],
                      [t('health.colima.seaweedfs'), state.summary.colima.seaweedfs_ready],
                      [t('health.colima.artifactStore'), state.summary.colima.artifact_store_wired],
                    ] as [string, boolean][]),
                  ]} valueLabel={valueLabel} />
                )}
              </HealthComponent>

              <HealthComponent
                componentId="guardrails"
                title={t('health.component.guardrails')}
                health={state.summary.components.guardrails}
                error={state.summary.guardrails_error}
                stale={state.stale}
              >
                {state.summary.guardrails && (
                  <div className="space-y-1 text-caption text-inkMuted">
                    <p>{t('health.guardrails.memoryPressure', { level: t(`health.memoryPressure.${state.summary.guardrails.memory_pressure_level}`) })}</p>
                    <p>{t('health.guardrails.thermal', { state: state.summary.guardrails.thermal_state ? t(`health.thermal.${state.summary.guardrails.thermal_state}`) : unavailable })}</p>
                  </div>
                )}
              </HealthComponent>

              <HealthComponent
                componentId="kagent"
                title={t('health.component.kagent')}
                health={state.summary.components.kagent}
                error={state.summary.kagent_error}
                stale={state.stale}
              >
                {state.summary.kagent && (
                  <div className="space-y-1 text-caption text-inkMuted">
                    <p>{t('health.kagent.context', { context: state.summary.kagent.target_context })}</p>
                    <p>{t('health.kagent.installed')}: {valueLabel(state.summary.kagent.kagent_installed)}</p>
                    <p>{t('health.kagent.ready')}: {valueLabel(state.summary.kagent.kagent_ready)}</p>
                    <p>{t('health.kagent.podIssues', { count: state.summary.kagent.pod_issues_count })}</p>
                    {state.summary.kagent.kagent_pending_pods > 0 && (
                      <p>{t('health.kagent.pendingPods', { count: state.summary.kagent.kagent_pending_pods })}</p>
                    )}
                  </div>
                )}
              </HealthComponent>
            </div>

            {state.summary.deploy_target_error != null && (
              <div className="mt-3">
                <HealthComponent
                  componentId="deploy-target"
                  title={t('health.component.deployTargetUnknown')}
                  health={deployTargetHealth}
                  error={state.summary.deploy_target_error}
                  stale={state.stale}
                >
                  {null}
                </HealthComponent>
              </div>
            )}

            {state.summary.deploy_target && (
              <div className="mt-3">
                <HealthComponent
                  componentId="deploy-target"
                  title={t('health.component.deployTarget')}
                  health={deployTargetHealth}
                  error={state.summary.deploy_target.kagent_error}
                  stale={state.stale}
                >
                  <div className="space-y-1 text-caption text-inkMuted">
                    <p>{t('health.kagent.context', { context: state.summary.deploy_target.context })}</p>
                    <p>{t('health.deployTarget.level', { level: t(`health.deployTarget.level.${state.summary.deploy_target.integration_level}`) })}</p>
                    {state.summary.deploy_target.kagent && (
                      <>
                        <p>{t('health.kagent.installed')}: {valueLabel(state.summary.deploy_target.kagent.kagent_installed)}</p>
                        <p>{t('health.kagent.ready')}: {valueLabel(state.summary.deploy_target.kagent.kagent_ready)}</p>
                        {state.summary.deploy_target.kagent.kagent_pending_pods > 0 && (
                          <p>{t('health.kagent.pendingPods', { count: state.summary.deploy_target.kagent.kagent_pending_pods })}</p>
                        )}
                        {state.summary.deploy_target.integration_level === 'full-stack' ? (
                          <p>{t('health.kagent.podIssues', { count: state.summary.deploy_target.kagent.pod_issues_count })}</p>
                        ) : (
                          <p className="text-inkFaint">{t('health.deployTarget.agentOnlyNote')}</p>
                        )}
                      </>
                    )}
                  </div>
                </HealthComponent>
              </div>
            )}
          </>
        );
      })()}

      {!state.loading && (
        <React.Fragment key={state.summary?.correlation_id ?? 'unlinked'}>{children}</React.Fragment>
      )}
    </section>
  );
};

const HealthComponent: React.FC<{
  componentId: string;
  title: string;
  health: ComponentHealth;
  error: string | null;
  stale: boolean;
  children: React.ReactNode;
}> = ({
  componentId,
  title,
  health,
  error,
  stale,
  children,
}) => {
  const { t } = useTranslation();
  const visuals = getHealthStateVisuals(health.status, stale);
  const causeLabel = health.cause_code ? t(`health.cause.${health.cause_code}`) : null;
  const detailText = error ?? health.cause_detail;

  return (
    <div
      className="rounded-lg bg-surfaceRaised p-3 min-w-0"
      data-health-component={componentId}
      data-health-status={stale ? 'stale' : health.status}
    >
      <div className="flex items-center justify-between gap-2 mb-2">
        <div className="flex items-center gap-1.5 min-w-0">
          <StatusIndicator dotClass={visuals.dotClass} />
          <h3 className="text-bodyStrong text-ink truncate">{title}</h3>
        </div>
        {!stale && <StatusBadge status={health.status} />}
      </div>
      {error ? (
        <div className={`text-caption ${!stale && health.status === 'failed' ? 'text-danger' : visuals.causeClass}`}>
          {!stale && <p className="font-medium">{causeLabel ?? t('health.probeFailed')}</p>}
          <p className="mt-1 break-words">{errorText(error, t)}</p>
        </div>
      ) : (
        <>
          {!stale && (causeLabel || detailText) && (
            <div className={`text-caption mb-1.5 ${visuals.causeClass}`}>
              {causeLabel && <p className="font-medium">{causeLabel}</p>}
              {detailText && <p className="mt-0.5 text-inkFaint break-words">{errorText(detailText, t)}</p>}
            </div>
          )}
          {children ?? <p className="text-caption text-inkFaint">{t('health.noResult')}</p>}
        </>
      )}
    </div>
  );
};

const StatusLines: React.FC<{ lines: [string, boolean][]; valueLabel: (value: boolean) => string }> = ({
  lines,
  valueLabel,
}) => (
  <div className="space-y-1 text-caption text-inkMuted">
    {lines.map(([label, value]) => <p key={label}>{label}: {valueLabel(value)}</p>)}
  </div>
);

const StatusIndicator: React.FC<{ dotClass: string }> = ({ dotClass }) => (
  <span className={`w-2 h-2 rounded-full shrink-0 ${dotClass}`} />
);

const StatusBadge: React.FC<{ status: HealthState }> = ({ status }) => {
  const { t } = useTranslation();
  const visuals = getHealthStateVisuals(status);
  return (
    <span className={`shrink-0 rounded-sm px-1.5 py-0.5 text-label uppercase ${visuals.badgeClass}`}>
      {t(`health.state.${status}`)}
    </span>
  );
};

const SupportBundleSection: React.FC<{
  bundle: ReturnType<typeof useSupportBundle>;
  copied: boolean;
  setCopied: React.Dispatch<React.SetStateAction<boolean>>;
  externalPath: string;
  setExternalPath: React.Dispatch<React.SetStateAction<string>>;
}> = ({
  bundle,
  copied,
  setCopied,
  externalPath,
  setExternalPath,
}) => {
  const { t } = useTranslation();

  return (
    <div className="mt-4 space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        <button
          type="button"
          onClick={bundle.create}
          disabled={bundle.loading}
          className="px-3 py-2 rounded-md bg-surfaceRaised hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed text-ink text-caption font-medium flex items-center gap-2 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
        >
          {bundle.loading && <Loader2 className="w-4 h-4 animate-spin" aria-hidden="true" />}
          {t(bundle.loading ? 'health.bundle.creating' : 'health.bundle.create')}
        </button>
      </div>

      {bundle.error && (
        <p role="alert" className="text-caption text-danger break-words">
          {t('health.bundle.failed', { error: bundle.error })}
        </p>
      )}

      {bundle.result && (
        <div role="status" className="rounded-lg bg-surfaceRaised p-3 text-caption text-inkMuted space-y-2 break-words">
          <div className="space-y-1">
            <HealthCorrelation snapshot={bundle.result.manifest.health_snapshot} />
            <p>{t('health.bundle.created', { path: bundle.result.bundle_dir })}</p>
            <p>{t('health.bundle.manifest', { path: bundle.result.manifest_path })}</p>
            <p>{t('health.bundle.counts', { files: bundle.result.files_count, omitted: bundle.result.omitted_count })}</p>
            {bundle.result.redaction.review_before_sharing && <p className="text-inkFaint">{t('health.bundle.review')}</p>}
          </div>

          <div className="flex flex-wrap items-center gap-2 pt-1 border-t border-borderSubtle">
            <button
              type="button"
              onClick={async () => {
                if (bundle.result) {
                  await navigator.clipboard.writeText(bundle.result.bundle_dir);
                  setCopied(true);
                  setTimeout(() => setCopied(false), 2000);
                }
              }}
              className="px-2.5 py-1.5 rounded-md bg-surface text-ink text-caption font-medium flex items-center gap-1.5 hover:brightness-95 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
            >
              {copied ? <Check className="w-3.5 h-3.5 text-success" /> : <Copy className="w-3.5 h-3.5" />}
              <span>{t(copied ? 'health.bundle.copied' : 'health.bundle.copy')}</span>
            </button>

            <button
              type="button"
              onClick={() => bundle.verify()}
              disabled={bundle.verifying}
              className="px-2.5 py-1.5 rounded-md bg-surface text-ink text-caption font-medium flex items-center gap-1.5 hover:brightness-95 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
            >
              {bundle.verifying ? (
                <Loader2 className="w-3.5 h-3.5 animate-spin" />
              ) : (
                <ShieldCheck className="w-3.5 h-3.5" />
              )}
              <span>{t(bundle.verifying ? 'health.bundle.verifying' : 'health.bundle.verify')}</span>
            </button>
          </div>
        </div>
      )}

      {bundle.verificationReport && (
        <div
          role="status"
          className={`rounded-lg p-3 text-caption space-y-1.5 ${
            bundle.verificationReport.verified
              ? 'bg-success/10 text-success'
              : 'bg-danger/10 text-danger'
          }`}
        >
          <div className="flex items-center gap-1.5 font-medium">
            {bundle.verificationReport.verified ? (
              <CheckCircle2 className="w-4 h-4 shrink-0" />
            ) : (
              <AlertTriangle className="w-4 h-4 shrink-0" />
            )}
            <span>
              {t(
                bundle.verificationReport.verified
                  ? 'health.bundle.verifiedPass'
                  : 'health.bundle.verifiedFail',
                {
                  count: bundle.verificationReport.verified
                    ? bundle.verificationReport.files_checked
                    : bundle.verificationReport.problems.length,
                }
              )}
            </span>
          </div>
          <HealthCorrelation snapshot={bundle.verificationReport.health_snapshot} status={bundle.verificationReport.health_link_status} />
          {bundle.verificationReport.problems.length > 0 && (
            <ul className="list-disc list-inside space-y-0.5 text-inkMuted pl-2">
              {bundle.verificationReport.problems.slice(0, 5).map((p, idx) => (
                <li key={idx} className="break-words">
                  [{p.category}] {p.message}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {bundle.verifyError && (
        <p role="alert" className="text-caption text-danger break-words">
          {t('health.bundle.verifyError', { error: bundle.verifyError })}
        </p>
      )}

      <div className="pt-2 border-t border-borderSubtle">
        <div className="flex gap-2">
          <input
            type="text"
            value={externalPath}
            onChange={(e) => setExternalPath(e.target.value)}
            placeholder={t('health.bundle.importPlaceholder')}
            className="flex-1 px-2.5 py-1.5 rounded-md bg-surfaceRaised text-caption text-ink placeholder:text-inkFaint border border-borderSubtle focus:outline-none focus:ring-1 focus:ring-primary"
          />
          <button
            type="button"
            onClick={() => externalPath.trim() && bundle.verify(externalPath.trim())}
            disabled={bundle.verifying || !externalPath.trim()}
            className="px-3 py-1.5 rounded-md bg-surfaceRaised hover:brightness-95 disabled:opacity-50 text-caption font-medium text-ink shrink-0 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-primary"
          >
            {t('health.bundle.importVerify')}
          </button>
        </div>
      </div>
    </div>
  );
};
