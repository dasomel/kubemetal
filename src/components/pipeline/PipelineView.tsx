import React, { useEffect } from 'react';
import { ACTIVE_TRAINING_STATUSES } from '../../lib/trainingStatus';
import { ChevronDown, ChevronRight, Server, Database, Cpu, Archive, Rocket, FlaskConical, ArrowUpRight, Bot } from 'lucide-react';
import { useColima } from '../../hooks/useColima';
import { useExternalTarget } from '../../hooks/useDeployTarget';
import { useForwards } from '../../hooks/useForwards';
import { ForwardNotice } from '../common/ForwardNotice';
import { errorText, isRefusal } from '../../lib/forwardRefusal';
import { savedForwardUrl } from '../../lib/forwards';
import { useModelHub } from '../../hooks/useModelHub';
import { useMlx } from '../../hooks/useMlx';
import { useRegisteredModels } from '../../hooks/useRegisteredModels';
import { usePrefect } from '../../hooks/usePrefect';
import { changeKey, clusterView, serviceKey, stackView } from '../../lib/clusterView';
import { useTranslation } from '../../i18n/i18nContext';
import { openEndpoint } from '../../lib/openEndpoint';
import { OrchestrationCard } from './OrchestrationCard';

type DotColor = 'success' | 'warning' | 'danger' | 'inkFaint';

interface StageInfo {
  key: string;
  icon: React.ElementType;
  title: string;
  /** 이 단계의 상태가 어느 클러스터 것인지. */
  scope?: string;
  dot: DotColor;
  statusText: string;
  detail?: string | null;
  hint?: string;
  link?: { label: string; url: string };
}

const dotClass: Record<DotColor, string> = {
  success: 'bg-success',
  warning: 'bg-warning',
  danger: 'bg-danger',
  inkFaint: 'bg-inkFaint',
};

const StageCard: React.FC<{ stage: StageInfo }> = ({ stage }) => {
  const Icon = stage.icon;
  return (
    <div className="flex-1 rounded-xl bg-surface p-4 @4xl:px-md @6xl:px-lg shadow-panel min-w-0 break-keep wrap-break-word">
      <div className="flex items-center gap-2 mb-3 @4xl:flex-col @4xl:items-start @4xl:gap-1">
        <Icon className="w-4 h-4 text-primary shrink-0" />
        <h3 className="text-bodyStrong text-ink min-w-0 max-w-full @4xl:tracking-tight @6xl:tracking-normal">{stage.title}</h3>
      </div>

      {stage.scope && <div className="text-caption text-inkMuted mb-1.5">{stage.scope}</div>}

      <div className="flex items-center gap-1.5 text-caption text-inkMuted mb-1.5">
        <span className={`w-2 h-2 rounded-full shrink-0 ${dotClass[stage.dot]}`} />
        <span className="min-w-0 leading-tight">{stage.statusText}</span>
      </div>

      {stage.detail && <div className="text-caption text-inkFaint mb-1.5 wrap-anywhere leading-tight">{stage.detail}</div>}

      {stage.link && (
        <button
          type="button"
          onClick={() => openEndpoint(stage.link!.url)}
          className="mt-1 px-2.5 py-1 rounded-md bg-surfaceRaised hover:brightness-95 text-primary text-caption flex items-center gap-1 max-w-full text-left wrap-anywhere focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
        >
          <span className="min-w-0">{stage.link.label}</span>
          <ArrowUpRight className="w-3 h-3 shrink-0" />
        </button>
      )}

      {stage.hint && <div className="text-caption text-inkFaint mt-2 pt-2 border-t border-hairline/8">{stage.hint}</div>}
    </div>
  );
};

const Connector: React.FC = () => (
  <div className="flex @4xl:flex-col items-center justify-center text-inkFaint shrink-0 py-1 @4xl:py-0">
    <ChevronDown className="w-5 h-5 @4xl:hidden" />
    <ChevronRight className="w-3 h-3 hidden @4xl:block" />
  </div>
);

const bytesToHuman = (bytes: number): string => {
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(0)}MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)}GB`;
};

export const PipelineView: React.FC = () => {
  const {
    status: cluster, failed: clusterFailed, error: clusterError, requested, stackOutdated,
  } = useColima();
  const externalTarget = useExternalTarget();
  const { forwards } = useForwards();
  // #387: a link exists only when a forward to the saved target serves it.
  const mlflowUrl = savedForwardUrl(forwards, 'mlflow');
  const kagentUrl = savedForwardUrl(forwards, 'kagent-ui');
  const { localModels, downloads } = useModelHub();
  const { mlxStatus } = useMlx();
  const registered = useRegisteredModels();
  const { evalResults, evalError } = usePrefect(false);
  const { t } = useTranslation();

  useEffect(() => {
    registered.refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const view = clusterView(cluster, clusterFailed, requested);
  const stack = stackView(view, cluster, stackOutdated);
  const changing = changeKey(view);

  // ① 인프라
  const infraStage: StageInfo = (() => {
    const stage = { key: 'infra', icon: Server, title: t('pipeline.infraTitle') };
    if (changing) return { ...stage, dot: 'warning' as const, statusText: t(changing) };
    // D63: what was not read is neither stopped nor "not ready".
    if (stack === 'checking') {
      return { ...stage, dot: 'inkFaint' as const, statusText: t('cluster.checking') };
    }
    if (stack === 'unread') {
      // Why it was not read: the VM, else the call itself, else the stack.
      const why = view === 'unread'
        ? (cluster?.status_probe_error ?? clusterError)
        : cluster?.stack_probe_error;
      return {
        ...stage,
        dot: 'inkFaint' as const,
        statusText: t('pipeline.infraUnknown'),
        detail: why ? errorText(why, t) : null,
      };
    }
    if (stack === 'stopped') {
      return {
        ...stage,
        dot: 'inkFaint' as const,
        statusText: t('pipeline.infraWaiting'),
        hint: t('pipeline.infraHintDashboard'),
      };
    }
    if (stack === 'noK3s') {
      return {
        ...stage,
        dot: 'warning' as const,
        statusText: t('pipeline.infraNoK3s'),
        hint: t('stack.noK3sAdvice'),
      };
    }
    // #419: ready only when the stack was read as ready, as on the dashboard.
    if (stack === 'ready') {
      return {
        ...stage,
        dot: 'success' as const,
        statusText: t('pipeline.infraReady'),
        detail: t('pipeline.infraReadyDetail'),
      };
    }
    return {
      ...stage,
      dot: 'warning' as const,
      statusText: t(stack === 'notDeployed' ? 'pipeline.infraNotDeployed'
        : stack === 'rollingOut' ? 'pipeline.infraRollingOut' : 'pipeline.infraRunningPending'),
      detail: t('pipeline.infraDetailMlflowSeaweed', {
        mlflow: t(serviceKey(stack, cluster?.mlflow_ready, cluster?.mlflow_progressing)),
        seaweed: t(serviceKey(stack, cluster?.seaweedfs_ready, cluster?.seaweedfs_progressing)),
      }),
      // A rollout under way needs no second deploy.
      hint: stack === 'rollingOut' ? undefined : t('pipeline.infraHintProvision'),
    };
  })();

  // ② 모델 준비
  const activeDownloads = downloads.filter((d) => d.state === 'downloading');
  const modelPrepStage: StageInfo = (() => {
    if (activeDownloads.length > 0) {
      return {
        key: 'model',
        icon: Database,
        title: t('pipeline.modelPrepTitle'),
        dot: 'warning',
        statusText: t('pipeline.modelPrepDownloading', { count: activeDownloads.length }),
        detail: activeDownloads.map((d) => `${d.repo_id} ${d.done_files}/${d.total_files || '?'}`).join(', '),
      };
    }
    if (localModels.length === 0) {
      return {
        key: 'model',
        icon: Database,
        title: t('pipeline.modelPrepTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.modelPrepWaiting'),
        hint: t('pipeline.modelPrepHintHub'),
      };
    }
    return {
      key: 'model',
      icon: Database,
      title: t('pipeline.modelPrepTitle'),
      dot: 'success',
      statusText: t('pipeline.modelPrepReady', { count: localModels.length }),
      detail: t('pipeline.modelPrepTotalSize', { size: bytesToHuman(localModels.reduce((sum, m) => sum + m.size_bytes, 0)) }),
    };
  })();

  // ③ 학습
  const training = mlxStatus?.training;
  const trainingStage: StageInfo = (() => {
    if (!training) {
      return {
        key: 'train',
        icon: Cpu,
        title: t('pipeline.trainTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.trainWaiting'),
        hint: t('pipeline.trainHintStudio'),
      };
    }
    if (training.status === 'error') {
      return {
        key: 'train',
        icon: Cpu,
        title: t('pipeline.trainTitle'),
        dot: 'danger',
        statusText: t('pipeline.trainFailed'),
        detail: training.error,
      };
    }
    if (training.status === 'done') {
      return {
        key: 'train',
        icon: Cpu,
        title: t('pipeline.trainTitle'),
        dot: 'success',
        statusText: t('pipeline.trainDone'),
        detail: training.adapter_path ? t('pipeline.trainAdapter', { path: training.adapter_path }) : undefined,
      };
    }
    if (training.status === 'killed') {
      return {
        key: 'train',
        icon: Cpu,
        title: t('pipeline.trainTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.trainKilled'),
        detail: `iter ${training.current_iter}/${training.total_iters}`,
      };
    }
    // 남은 상태 중 알려진 running/paused*만 아래에서 "진행 중"으로 그린다. isTrainingActive는
    // 비종료 집합 전체(모르는 값 포함)를 활성으로 보고 Stop/폴링을 계속시키는 게 맞지만, 그
    // 판정을 여기 그대로 쓰면 모르는 상태도 "running (PID)"으로 표시돼 아래 주석과 어긋난다.
    // 그래서 표시 여부는 알려진 상태 집합으로 직접 가른다 — Stop 버튼과 폴링은 다른 곳에서
    // isTrainingActive 그대로 쓰여 계속 살아 있다.
    if (!(ACTIVE_TRAINING_STATUSES as readonly string[]).includes(training.status)) {
      return {
        key: 'train',
        icon: Cpu,
        title: t('pipeline.trainTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.trainUnknown', { status: training.status }),
      };
    }
    const paused = training.status.startsWith('paused');
    return {
      key: 'train',
      icon: Cpu,
      title: t('pipeline.trainTitle'),
      dot: 'warning',
      statusText: training.status === 'stopping'
        ? t('pipeline.trainStopping', { pid: training.pid })
        : paused
          ? t('pipeline.trainPaused', { pid: training.pid })
          : t('pipeline.trainRunning', { pid: training.pid }),
      detail: `iter ${training.current_iter}/${training.total_iters}${
        training.last_loss != null ? ` · loss ${training.last_loss.toFixed(4)}` : ''
      }`,
    };
  })();

  // ④ 등록
  const registerStage: StageInfo = (() => {
    if (registered.error) {
      return {
        key: 'register',
        icon: Archive,
        title: t('pipeline.registerTitle'),
        dot: 'danger',
        statusText: isRefusal(registered.error)
          ? t('pipeline.registerNotSaved')
          : t('pipeline.registerUnreachable'),
        hint: isRefusal(registered.error)
          ? errorText(registered.error, t)
          : t('pipeline.registerHintPortForward'),
      };
    }
    if (registered.models.length === 0) {
      return {
        key: 'register',
        icon: Archive,
        title: t('pipeline.registerTitle'),
        dot: 'inkFaint',
        statusText: registered.loading && !registered.loaded ? t('pipeline.registerChecking') : t('pipeline.registerWaiting'),
        hint: t('pipeline.registerHintHub'),
      };
    }
    const latest = registered.models[registered.models.length - 1];
    return {
      key: 'register',
      icon: Archive,
      title: t('pipeline.registerTitle'),
      dot: 'success',
      statusText: t('pipeline.registerReady', { count: registered.models.length }),
      detail: t('pipeline.registerLatest', { name: `${latest.name}${latest.latest_version ? ` v${latest.latest_version}` : ''}` }),
    };
  })();

  // ⑤ 서빙
  const serving = mlxStatus?.serving;
  const servingStage: StageInfo = serving
    ? {
        key: 'serve',
        icon: Rocket,
        title: t('pipeline.servingTitle'),
        dot: 'success',
        statusText: t('pipeline.servingRunning', { pid: serving.pid, port: serving.port }),
        detail: serving.model_path,
        link: { label: `http://127.0.0.1:${serving.port}/v1`, url: `http://127.0.0.1:${serving.port}/v1/models` },
        hint: t('pipeline.servingBaseUrlHint'),
      }
    : {
        key: 'serve',
        icon: Rocket,
        title: t('pipeline.servingTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.servingStopped'),
        hint: t('pipeline.servingHintStudio'),
      };

  // ⑥ 평가
  const evalStage: StageInfo =
    evalError && isRefusal(evalError)
      ? {
          key: 'eval',
          icon: FlaskConical,
          title: t('pipeline.evalTitle'),
          dot: 'danger',
          statusText: t('pipeline.evalUnavailable'),
          hint: errorText(evalError, t),
        }
      : evalResults.length > 0
      ? {
          key: 'eval',
          icon: FlaskConical,
          title: t('pipeline.evalTitle'),
          dot: 'success',
          statusText: t('pipeline.evalRecent', { count: Math.min(evalResults.length, 3) }),
          detail: evalResults
            .slice(0, 3)
            .map((m) => `${m.task} · ${m.metric} ${m.value.toFixed(3)}`)
            .join(' / '),
          link: mlflowUrl ? { label: 'MLflow UI', url: mlflowUrl } : undefined,
        }
      : {
          key: 'eval',
          icon: FlaskConical,
          title: t('pipeline.evalTitle'),
          dot: 'inkFaint',
          statusText: t('pipeline.evalNoHistory'),
          hint: t('pipeline.evalHintOrch'),
        };

  // ⑦ kagent 에이전틱 운영 — 이 뷰는 kagent 파드를 조회하지 않으므로 Ready/버전을
  // 주장하지 않는다. 실제 상태는 kagent Ops 탭이 kubectl 실측으로 보여준다.
  const kagentStage: StageInfo = changing || view === 'checking' || view === 'unread'
    ? {
        key: 'kagent',
        icon: Bot,
        title: t('pipeline.kagentTitle'),
        dot: changing ? 'warning' : 'inkFaint',
        statusText: t(changing ?? (view === 'checking' ? 'cluster.checking' : 'pipeline.infraUnknown')),
      }
    : stack === 'noK3s'
    ? {
        key: 'kagent',
        icon: Bot,
        title: t('pipeline.kagentTitle'),
        dot: 'inkFaint',
        statusText: t('stack.noK3s'),
      }
    : view === 'running'
    ? {
        key: 'kagent',
        icon: Bot,
        title: t('pipeline.kagentTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.kagentCheckTab'),
        hint: t('pipeline.kagentHint'),
        link: kagentUrl ? { label: 'kagent UI', url: kagentUrl } : undefined,
      }
    : {
        key: 'kagent',
        icon: Bot,
        title: t('pipeline.kagentTitle'),
        dot: 'inkFaint',
        statusText: t('pipeline.kagentClusterStopped'),
        hint: t('pipeline.kagentStartHint'),
      };

  if (externalTarget) infraStage.scope = t('pipeline.infraColimaScope');

  const stages = [infraStage, modelPrepStage, trainingStage, registerStage, servingStage, evalStage, kagentStage];

  return (
    <div className="space-y-4">
      <div className="rounded-xl bg-surface p-4 shadow-panel">
        <h2 className="text-heading text-ink mb-0.5">{t('pipeline.title')}</h2>
        <p className="text-caption text-inkMuted">
          {t('pipeline.subtitle')}
        </p>
      </div>

      <ForwardNotice forwards={forwards} />

      <OrchestrationCard />

      {/* #382: the sidebar takes part of the window, so the row/list switch follows the width
          of this area (@4xl = 56rem, the narrowest seven columns stay readable), not the viewport. */}
      <div className="@container">
        <div className="flex flex-col @4xl:flex-row items-stretch gap-1 @4xl:gap-0">
          {stages.map((stage, i) => (
            <React.Fragment key={stage.key}>
              <StageCard stage={stage} />
              {i < stages.length - 1 && <Connector />}
            </React.Fragment>
          ))}
        </div>
      </div>

      <div className="flex justify-end">
        <button
          type="button"
          onClick={() => registered.refresh()}
          disabled={registered.loading}
          className="px-3 py-1.5 rounded-md bg-surfaceRaised hover:brightness-95 disabled:opacity-50 text-caption text-inkMuted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
        >
          {registered.loading ? t('pipeline.refreshingModels') : t('pipeline.refreshModels')}
        </button>
      </div>
    </div>
  );
};
