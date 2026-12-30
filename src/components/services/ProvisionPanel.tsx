import React from 'react';
import { Boxes, ExternalLink, RefreshCw, Zap, ArrowUpRight, Radio } from 'lucide-react';
import { useColima } from '../../hooks/useColima';
import { useDeployTarget } from '../../hooks/useDeployTarget';
import { useHostPorts } from '../../hooks/useHostPorts';
import { usePrefect } from '../../hooks/usePrefect';
import { useServiceAccess } from '../../hooks/useServiceAccess';
import { useForwards } from '../../hooks/useForwards';
import { changeKey, clusterView, serviceKey, stackKnown, stackView } from '../../lib/clusterView';
import { useTranslation } from '../../i18n/i18nContext';
import { errorText } from '../../lib/forwardRefusal';
import { confirmDeployOperation } from '../../lib/confirmDeployOperation';
import { dashboardEndpoints } from '../../lib/dashboardEndpoints';
import { isExternalTarget } from '../../lib/deployTargetScope';
import { canStopForwards, forwardStateText, forwardSummary, PORT_FORWARD_TOTAL } from '../../lib/forwards';
import { openEndpoint } from '../../lib/openEndpoint';
import { ForwardNotice } from '../common/ForwardNotice';
import type { OperationSummary } from '../../types/ipc';

export const ProvisionPanel: React.FC<{
  /** Why the last deploy failed (`useProvisionError`, held by `App`). */
  deployError?: string | null;
  onDeployError?: (error: string | null) => void;
}> = ({ deployError, onDeployError }) => {
  const {
    status,
    failed: statusFailed,
    deploying,
    requested,
    stackOutdated,
    provisionStack,
    startPortForward,
    stopPortForward,
    refresh,
  } = useColima(onDeployError);
  const { t } = useTranslation();
  const [confirmingProvision, setConfirmingProvision] = React.useState(false);
  const [refreshing, setRefreshing] = React.useState(false);

  // 엔드포인트 목록의 URL 출처. 포워딩을 켜거나 끌 때마다 실제 포트가 바뀔 수 있으므로
  // 그 시점에 다시 읽는다(아래 start/stop 핸들러).
  const { services, error: servicesError, refresh: refreshServices } = useServiceAccess();
  const endpoints = dashboardEndpoints(services);

  React.useEffect(() => {
    void refreshServices();
  }, [refreshServices]);

  // 카드의 포트도 링크와 같은 시점에 다시 읽는다(#376).
  const { ports, refresh: refreshPorts } = useHostPorts();
  const {
    forwards,
    loaded: forwardsLoaded,
    failed: forwardsFailed,
    refresh: refreshForwards,
  } = useForwards();
  // #394: the button says what `get_forwards` reports, not what was last clicked. Forwards this
  // session does not track count when they lead to the saved target: Start replaces them.
  const forwarding = forwardSummary(forwards, forwardsLoaded && !forwardsFailed);
  const counts = {
    active: forwarding.saved,
    total: PORT_FORWARD_TOTAL,
    missing: forwarding.missing,
  };
  const forwardingLabel = forwardsFailed
    ? t('provision.forwardingUnknown')
    : forwarding.kind === 'active'
      ? t('provision.forwardingActive', counts)
      : forwarding.kind === 'partial'
        ? t('provision.forwardingPartial', counts)
        : t('provision.startForwardingBtn');
  const forwardingWarns = forwardsFailed || (forwards.length > 0 && forwarding.kind !== 'active');
  // The visible words first, then what a click does and, where they do not say it, the state.
  const forwardingName = [
    forwardingLabel,
    forwards.length > 0 && t('provision.restartForwardingAction'),
    !forwardsFailed && forwarding.saved === 0 && forwardStateText(t, forwarding),
  ].filter(Boolean).join(' — ');
  const portLabel = (...keys: string[]) =>
    keys.every((key) => ports[key])
      ? t('provision.port', { port: keys.map((key) => ports[key]).join('/') })
      : t('provision.portUnknown');

  const { target, managedContext } = useDeployTarget();
  // Both target and managedContext must be known before treating the target as external; while
  // either is missing or failed to load, fail safe toward Colima (no false L1 banner, no
  // forwarding during a Colima change, and Prefect masked on change / noK3s).
  const externalTarget = isExternalTarget(target, managedContext);

  const view = clusterView(status, statusFailed, requested);
  const stack = stackView(view, status, stackOutdated);
  const changing = changeKey(view);
  const isRunning = view === 'running';
  const k8sActive = status?.kubernetes_active ?? false;

  // colima 대상일 때만 VM 기동을 전제로 한다. 외부 클러스터는 이 앱이 수명주기를
  // 소유하지 않으므로 colima 상태로 버튼을 막으면 영영 배포할 수 없다(D26).
  const clusterUsable = externalTarget ? true : isRunning && k8sActive;
  const isL1 = externalTarget && (target?.integration_level ?? 'agent-only') === 'agent-only';

  // 브리지 주소를 하드코딩하지 않는다 — 대상마다 다르고, 미검증이면 그 사실을 드러내야 한다.
  const bridgeLabel =
    target?.bridge.kind === 'verified'
      ? target.bridge.host
      : target?.bridge.kind === 'unverified'
        ? t('provision.bridgeUnverified')
        : 'host.lima.internal';
  const mlflowReady = status?.mlflow_ready ?? false;
  const seaweedfsReady = status?.seaweedfs_ready ?? false;
  const artifactStoreWired = status?.artifact_store_wired ?? false;
  // D63, #412: a stack that was not read (yet) is not "not ready".
  const stackError = status?.stack_probe_error ?? null;
  const stackUnread = !!stackError || view === 'unread';
  const shownStackError = stack === 'unread' ? stackError : null;
  // #419: the same words as the pipeline, and nothing shows as up unless the stack was read.
  const known = stackKnown(stack);
  const mlflowUp = known && mlflowReady;
  const seaweedfsUp = known && seaweedfsReady;
  const mlflowText = t(serviceKey(stack, mlflowReady, status?.mlflow_progressing));
  const seaweedfsText = t(serviceKey(stack, seaweedfsReady, status?.seaweedfs_progressing));

  // 상태 카드의 MLflow/SeaweedFS는 항상 colima의 것이고 배포 버튼은 저장된 대상에 작동한다(#374).
  // 대상과 관리 컨텍스트를 둘 다 알기 전에는 외부 대상이라고 단정하지 않는다.
  const showColimaStatusNote = externalTarget;

  // 대시보드 카드이므로 마운트(탭 진입) 시 조회하고, 조회에 실패한 동안에만 30초마다 다시 읽는다.
  const { status: prefectStatus, failed: prefectFailed, refresh: refreshPrefect } = usePrefect(false);
  const prefectReady = prefectStatus?.server_ready ?? false;
  const prefectForward = forwards.find((forward) => forward.service === 'prefect');
  const prefectElsewhere = prefectForward && prefectForward.state !== 'saved'
    ? t(prefectForward.state === 'unknown' ? 'forward.unknownTarget' : 'forward.otherTarget')
    : null;
  // Without a forward to the saved target the server is not reachable from here, so nothing
  // shows as up (#387). That is not "Not Ready": the server was read as ready (#412).
  const prefectUp = prefectReady && prefectForward?.state === 'saved';
  const prefectError = prefectStatus?.server_probe_error ?? null;
  // #419: the server in Colima is on its way up or down with it, or has no K3s to run in.
  const prefectOfColima = externalTarget ? null
    : changing ? t(changing) : stack === 'noK3s' ? t('stack.noK3s') : null;
  const prefectText = prefectOfColima ?? (prefectError || prefectFailed
    ? t('provision.stackUnknown')
    : !prefectStatus
      ? t('cluster.checking')
      : !prefectReady
        ? t('provision.prefectNotReady')
        // An unread forward list says nothing about whether there is one.
        : prefectUp || !forwardsLoaded || forwardsFailed
          ? t('provision.prefectReady')
          : t('provision.prefectNotForwarded'));

  // #403: one read at mount would keep an error that the cluster has since left behind.
  // `forwards` is new on every read of them, which is when an external target may be back.
  const clusterSeen = status !== null;
  React.useEffect(() => {
    if (clusterSeen) void refreshPrefect();
  }, [clusterSeen, status?.is_running, status?.kubernetes_active, stackUnread, forwards, refreshPrefect]);

  const handleProvision = async () => {
    setConfirmingProvision(true);
    let confirmed: OperationSummary | null = null;
    try {
      confirmed = await confirmDeployOperation(t, 'provision_mlops_stack');
    } finally {
      setConfirmingProvision(false);
    }

    if (confirmed) {
      const intoColima = managedContext !== null
        ? confirmed.context === managedContext
        : confirmed.risk_class === 'local';
      await provisionStack(confirmed, intoColima);
    }
  };

  return (
    <div className="rounded-xl bg-surface p-4 shadow-panel">
      <div className="flex items-center justify-between mb-4">
        <h2 className="text-heading text-ink flex items-center gap-2">
          <Boxes className="w-4 h-4 text-primary" />
          <span>{t('provision.title')}</span>
        </h2>

        <button
          onClick={() => {
            setRefreshing(true);
            void Promise.all([refresh(), refreshForwards(), refreshServices(), refreshPrefect()])
              .finally(() => setRefreshing(false));
          }}
          aria-busy={refreshing}
          className="p-1.5 rounded-md bg-surfaceRaised hover:brightness-95 text-inkMuted hover:text-ink transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
          title={t('provision.refreshTooltip')}
        >
          <RefreshCw className={`w-4 h-4 ${refreshing ? 'animate-spin' : ''}`} />
        </button>
      </div>

      {showColimaStatusNote && (
        <p className="text-caption text-inkMuted mb-2">{t('provision.statusFromColima')}</p>
      )}

      {/* 스택 준비 상태 목록 */}
      <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-4 gap-2 mb-4">
        {/* MLflow */}
        <div className="p-3 rounded-lg bg-surfaceRaised flex items-center justify-between">
          <div>
            <div className="text-bodyStrong text-ink">{t('provision.mlflowTracking')}</div>
            <div className="text-caption text-inkFaint mt-0.5">{portLabel('mlflow')}</div>
          </div>
          <div className="flex flex-col items-end gap-1">
            <div className="flex items-center gap-1.5 text-caption text-inkMuted">
              <span className={`w-2 h-2 rounded-full ${mlflowUp ? 'bg-success' : 'bg-inkFaint'}`} />
              <span>{mlflowText}</span>
            </div>
            {/* One line says that neither was read. */}
            {known && (
              <div className={`flex items-center gap-1.5 text-caption ${artifactStoreWired ? 'text-success' : 'text-inkFaint'}`}>
                <span className={`w-2 h-2 rounded-full ${artifactStoreWired ? 'bg-success' : 'bg-inkFaint'}`} />
                <span>{artifactStoreWired ? t('provision.seaweedWired') : t('provision.seaweedPending')}</span>
              </div>
            )}
          </div>
        </div>

        {/* SeaweedFS */}
        <div className="p-3 rounded-lg bg-surfaceRaised flex items-center justify-between">
          <div>
            <div className="text-bodyStrong text-ink">{t('provision.seaweedfsStorage')}</div>
            <div className="text-caption text-inkFaint mt-0.5">{portLabel('seaweedfs-s3', 'seaweedfs-filer')}</div>
          </div>
          <div className="flex items-center gap-1.5 text-caption text-inkMuted">
            <span className={`w-2 h-2 rounded-full ${seaweedfsUp ? 'bg-success' : 'bg-inkFaint'}`} />
            <span>{seaweedfsText}</span>
          </div>
        </div>

        {/* GPU Bridge */}
        <div className="p-3 rounded-lg bg-surfaceRaised flex items-center justify-between">
          <div>
            <div className="text-bodyStrong text-ink">{t('provision.macGpuBridge')}</div>
            <div className="text-caption text-inkFaint mt-0.5">{bridgeLabel}</div>
          </div>
          <span
            className={`text-caption ${
              target?.bridge.kind === 'unverified' ? 'text-warning' : 'text-primary'
            }`}
          >
            {target?.bridge.kind === 'verified'
              ? t('provision.bridgeEndpoints')
              : t('provision.externalName')}
          </span>
        </div>

        {/* Prefect */}
        <div className="p-3 rounded-lg bg-surfaceRaised flex items-center justify-between">
          <div>
            <div className="text-bodyStrong text-ink">{t('provision.prefectOrchestration')}</div>
            <div className="text-caption text-inkFaint mt-0.5">{portLabel('prefect')}</div>
          </div>
          <div className="flex items-center gap-1.5 text-caption text-inkMuted">
            <span className={`w-2 h-2 rounded-full ${prefectElsewhere ? 'bg-warning' : prefectUp && !prefectOfColima ? 'bg-success' : 'bg-inkFaint'}`} />
            <span>{prefectElsewhere ?? prefectText}</span>
          </div>
        </div>
      </div>

      {stack === 'noK3s' && (
        <p className="text-caption text-warning mb-4">{t('stack.noK3sAdvice')}</p>
      )}

      {/* An error read for the target saved before says nothing about this one. */}
      {(shownStackError ?? prefectError) && (
        <p className="text-caption text-warning mb-4 break-words">{errorText(shownStackError ?? prefectError, t)}</p>
      )}

      {deployError && (
        <div role="alert" tabIndex={0} aria-label={t('provision.deployErrorLabel')} className="p-3 rounded-lg bg-danger/10 text-caption text-danger mb-4 whitespace-pre-wrap wrap-anywhere max-h-64 overflow-y-auto">
          {deployError}
        </div>
      )}

      {/* 액션 버튼 */}
      <div className="flex flex-wrap gap-3 mb-4">
        <button
          onClick={() => void handleProvision()}
          disabled={deploying || confirmingProvision || !clusterUsable || isL1}
          className="py-2.5 px-4 bg-primaryStrong hover:brightness-110 disabled:opacity-50 disabled:cursor-not-allowed text-inverse text-bodyStrong rounded-md transition-all flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
        >
          <Zap className="w-3.5 h-3.5" />
          <span>{t('provision.deployBtn')}</span>
        </button>

        <button
          onClick={() => void startPortForward().then(refreshPorts)}
          aria-label={forwardingName}
          disabled={deploying || !clusterUsable}
          className="py-2.5 px-4 bg-surfaceRaised hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed text-ink text-bodyStrong rounded-md transition-all flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
        >
          <Radio className={`w-3.5 h-3.5 ${forwardingWarns ? 'text-warning' : 'text-primary'}`} />
          <span>{forwardingLabel}</span>
        </button>

        <button
          onClick={() => void stopPortForward().then(refreshPorts)}
          disabled={deploying || (!clusterUsable && !forwardsFailed && !canStopForwards(forwards))}
          className="py-2.5 px-4 bg-surfaceRaised hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed text-inkMuted text-bodyStrong rounded-md transition-all focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
        >
          {t('provision.stopForwardingBtn')}
        </button>
      </div>

      {forwards.length > 0 && (
        <div className="mb-4 empty:hidden">
          <ForwardNotice forwards={forwards} />
        </div>
      )}

      {isL1 && (
        <div className="p-3 rounded-lg bg-surfaceRaised text-caption text-warning mb-4">
          {t('deployTarget.l1ProvisionBlocked')}
        </div>
      )}

      {/* 포트 바인딩 바로가기 가이드 */}
      <div className="pt-4 border-t border-hairline/8">
        <h3 className="text-label uppercase text-inkFaint mb-2 flex items-center gap-1.5">
          <ExternalLink className="w-3.5 h-3.5" /> {t('provision.hostEndpoints')}
        </h3>
        {/* URL은 백엔드가 실제로 잡은 호스트 포트에서 온다(`get_service_access`). D1 포트가
            점유돼 대체 포트로 밀렸을 때 여기에 옛 숫자를 박아두면 링크가 엉뚱한 곳으로 간다. */}
        <div className="flex flex-wrap gap-2 text-caption">
          {endpoints.length === 0 ? (
            <span className="px-3 py-1.5 rounded-md bg-surfaceRaised text-inkFaint">
              {servicesError
                ? t('access.fetchError', { error: servicesError })
                : t('provision.endpointsUnknown')}
            </span>
          ) : (
            endpoints.map((svc) =>
              svc.url ? (
                <button
                  key={svc.service}
                  type="button"
                  onClick={() => openEndpoint(svc.url)}
                  className="px-3 py-1.5 rounded-md bg-surfaceRaised hover:brightness-95 text-primary flex items-center gap-1 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                >
                  {svc.service} ({svc.url})
                  {(svc.health === 'other_target' || svc.health === 'unknown_target') && (
                    <span className="text-warning">
                      {t(svc.health === 'other_target' ? 'forward.otherTarget' : 'forward.unknownTarget')}
                    </span>
                  )}
                  <ArrowUpRight className="w-3 h-3" />
                </button>
              ) : (
                <span
                  key={svc.service}
                  className="px-3 py-1.5 rounded-md bg-surfaceRaised text-inkFaint"
                >
                  {svc.service} — {t(svc.health === 'unknown_target' ? 'forward.unknownTarget' : 'provision.endpointInactive')}
                </span>
              ),
            )
          )}
        </div>
      </div>
    </div>
  );
};
