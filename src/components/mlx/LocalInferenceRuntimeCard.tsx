import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { confirm } from '../../lib/dialog';
import {
  Activity,
  Box,
  Database,
  History,
  Loader2,
  Play,
  RefreshCw,
  RotateCcw,
  Server,
  Square,
} from 'lucide-react';
import { useTranslation } from '../../i18n/i18nContext';
import type {
  LocalInferenceRuntimeKind,
  RuntimeLaunchConfig,
  ServingConfigHistoryEntry,
} from '../../types/ipc';
import {
  confirmAndRevertEntry,
  filterHistoryByFamily,
  findPreviousVerifiedEntry,
  type RevertHistoryEntry,
} from '../../hooks/useServingRollback';

type RuntimeKind = LocalInferenceRuntimeKind;

// `omlx serve --memory-guard` requires one of these values (bare `--memory-guard` fails
// argparse — measured against installed oMLX 0.6.4). Keep in sync with
// MEMORY_GUARD_TIERS in src-tauri/src/services/local_inference.rs.
const MEMORY_GUARD_TIERS = ['off', 'safe', 'balanced', 'aggressive'] as const;
type MemoryGuardTier = (typeof MEMORY_GUARD_TIERS)[number];

interface RuntimeCapabilities {
  openai_chat: boolean;
  openai_responses: boolean;
  anthropic_messages: boolean;
  embeddings: boolean;
  rerank: boolean;
  multi_model: boolean;
  model_load_unload: boolean;
  model_pinning: boolean;
  model_ttl: boolean;
  continuous_batching: boolean;
  tiered_kv_cache: boolean;
  mcp: boolean;
}

interface RuntimeProbe {
  runtime: RuntimeKind;
  installed: boolean;
  executable?: string;
  version?: string;
  endpoint: string;
  managed_by_kubemetal: boolean;
  capabilities: RuntimeCapabilities;
  detail?: string;
}

interface ManagedRuntimeProcess {
  runtime: RuntimeKind;
  pid: number;
  endpoint: string;
  running: boolean;
  config: RuntimeLaunchConfig;
  config_fingerprint: string;
}

interface LocalInferenceStatus {
  preferred_runtime?: RuntimeKind;
  runtimes: RuntimeProbe[];
  managed_process?: ManagedRuntimeProcess;
}

interface RuntimeModel {
  id: string;
  display_name?: string;
  model_path?: string;
  loaded: boolean;
  loading: boolean;
  pinned?: boolean;
  is_default?: boolean;
  model_type?: string;
  engine_type?: string;
  estimated_size?: number;
  actual_size?: number;
  alias?: string;
  ttl_seconds?: number;
}

interface RuntimeLiveStatus {
  runtime: RuntimeKind;
  endpoint: string;
  reachable: boolean;
  healthy: boolean;
  health_status_code?: number;
  health_detail?: string;
  models: RuntimeModel[];
}

interface RuntimeActionResult {
  ok: boolean;
  status_code?: number;
  detail?: string;
}

interface CacheInspection {
  path: string;
  exists: boolean;
  bytes: number;
  files: number;
  directories: number;
  partial: boolean;
  errors: string[];
}

const inputClass =
  'w-full px-3 py-2 rounded-md bg-surfaceRaised text-ink text-caption border border-hairline/8 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary';
const buttonClass =
  'inline-flex items-center justify-center gap-1.5 px-3 py-2 rounded-md text-caption font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50 disabled:cursor-not-allowed';

const humanBytes = (value?: number) => {
  if (!value) return value === 0 ? '0 B' : '—';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let size = value;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${size.toFixed(unit > 1 ? 1 : 0)} ${units[unit]}`;
};

// Second element is the i18n key of the display label; the capability key drives the filter.
const capabilityLabels: Array<[keyof RuntimeCapabilities, string]> = [
  ['multi_model', 'mlx.inference.runtime.cap.multiModel'],
  ['continuous_batching', 'mlx.inference.runtime.cap.continuousBatching'],
  ['tiered_kv_cache', 'mlx.inference.runtime.cap.tieredKvCache'],
  ['openai_chat', 'mlx.inference.runtime.cap.openaiChat'],
  ['anthropic_messages', 'mlx.inference.runtime.cap.anthropicMessages'],
  ['embeddings', 'mlx.inference.runtime.cap.embeddings'],
  ['rerank', 'mlx.inference.runtime.cap.rerank'],
  ['mcp', 'mlx.inference.runtime.cap.mcp'],
];

export interface LocalInferenceRuntimeCardProps {
  servingHistory?: ServingConfigHistoryEntry[];
  historyError?: string | null;
  reverting?: boolean;
  revertingEntryId?: string | null;
  onRevertHistoryEntry?: RevertHistoryEntry;
  onRefreshHistory?: () => Promise<void> | void;
}

export const LocalInferenceRuntimeCard: React.FC<LocalInferenceRuntimeCardProps> = ({
  servingHistory = [],
  historyError = null,
  reverting = false,
  revertingEntryId = null,
  onRevertHistoryEntry,
  onRefreshHistory,
}) => {
  const { t } = useTranslation();
  const [status, setStatus] = useState<LocalInferenceStatus>();
  const [live, setLive] = useState<RuntimeLiveStatus>();
  const [cacheEvidence, setCacheEvidence] = useState<CacheInspection>();
  const [busy, setBusy] = useState<string>();
  const [error, setError] = useState<string>();
  const [port, setPort] = useState(8000);
  const [modelDir, setModelDir] = useState('~/.kubemetal/models');
  const [apiKey, setApiKey] = useState('');
  const [cacheEnabled, setCacheEnabled] = useState(true);
  const [ssdCacheDir, setSsdCacheDir] = useState('~/.omlx/cache');
  const [ssdCacheSize, setSsdCacheSize] = useState('20GB');
  const [hotCacheSize, setHotCacheSize] = useState('4GB');
  const [maxConcurrency, setMaxConcurrency] = useState(4);
  const [memoryGuardTier, setMemoryGuardTier] = useState<MemoryGuardTier>('balanced');
  const [modelTtl, setModelTtl] = useState<Record<string, string>>({});
  const [modelAlias, setModelAlias] = useState<Record<string, string>>({});
  const revertInFlightRef = useRef(false);

  const endpoint = status?.managed_process?.endpoint ?? `http://127.0.0.1:${port}`;
  const omlx = useMemo(() => status?.runtimes.find((runtime) => runtime.runtime === 'omlx'), [status]);

  const refresh = useCallback(async () => {
    try {
      const next = await invoke<LocalInferenceStatus>('get_local_inference_status');
      setStatus(next);
      const target = next.managed_process?.endpoint ?? `http://127.0.0.1:${port}`;
      const runtime: RuntimeKind = next.managed_process?.runtime ?? 'omlx';
      const nextLive = await invoke<RuntimeLiveStatus>('probe_local_inference_live', {
        request: {
          runtime,
          endpoint: target,
          api_key: apiKey || null,
        },
      });
      setLive(nextLive);
      setError(undefined);
    } catch (e) {
      setError(String(e));
    }
  }, [apiKey, port]);

  const inspectCache = useCallback(async () => {
    if (!cacheEnabled || !ssdCacheDir.trim()) {
      setCacheEvidence(undefined);
      return;
    }
    try {
      const evidence = await invoke<CacheInspection>('inspect_local_inference_cache', {
        request: { path: ssdCacheDir.trim() },
      });
      setCacheEvidence(evidence);
    } catch (e) {
      setError(String(e));
    }
  }, [cacheEnabled, ssdCacheDir]);

  useEffect(() => {
    refresh();
  }, [refresh]);

  useEffect(() => {
    const timer = window.setInterval(refresh, 5000);
    return () => window.clearInterval(timer);
  }, [refresh]);

  const run = async (name: string, action: () => Promise<unknown>) => {
    setBusy(name);
    setError(undefined);
    try {
      await action();
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(undefined);
    }
  };

  const runtimeConfig = (): RuntimeLaunchConfig => ({
    runtime: 'omlx' as const,
    port,
    model_dir: modelDir || null,
    cache_enabled: cacheEnabled,
    paged_ssd_cache_dir: cacheEnabled && ssdCacheDir ? ssdCacheDir : null,
    paged_ssd_cache_max_size: cacheEnabled && ssdCacheSize ? ssdCacheSize : null,
    hot_cache_max_size: cacheEnabled && hotCacheSize ? hotCacheSize : null,
    max_concurrent_requests: maxConcurrency,
    memory_guard_tier: memoryGuardTier,
  });

  const omlxHistory = filterHistoryByFamily(servingHistory, 'omlx');
  const previousOmlxEntry = findPreviousVerifiedEntry(
    omlxHistory,
    'omlx',
    status?.managed_process?.config,
  );

  const syncFormFromOmlxConfig = (cfg: RuntimeLaunchConfig) => {
    setPort(cfg.port);
    setModelDir(cfg.model_dir ?? '');
    setCacheEnabled(cfg.cache_enabled);
    setSsdCacheDir(cfg.paged_ssd_cache_dir ?? '');
    setSsdCacheSize(cfg.paged_ssd_cache_max_size ?? '');
    setHotCacheSize(cfg.hot_cache_max_size ?? '');
    setMaxConcurrency(cfg.max_concurrent_requests ?? 4);
    if (
      cfg.memory_guard_tier &&
      (MEMORY_GUARD_TIERS as readonly string[]).includes(cfg.memory_guard_tier)
    ) {
      setMemoryGuardTier(cfg.memory_guard_tier as MemoryGuardTier);
    }
  };

  const handleRevertOmlxEntry = async (entry: ServingConfigHistoryEntry) => {
    if (!onRevertHistoryEntry || !entry.omlx || !!busy || reverting) return;
    const cfg = entry.omlx;
    const cacheLabel = cfg.cache_enabled
      ? t('mlx.serving.history.omlxCacheOn', {
          ssd: cfg.paged_ssd_cache_max_size || '—',
          hot: cfg.hot_cache_max_size || '—',
        })
      : t('mlx.serving.history.omlxCacheOff');
    try {
      const reverted = await confirmAndRevertEntry({
        entry,
        inFlightRef: revertInFlightRef,
        confirmFn: confirm,
        confirmTitle: t('mlx.serving.revertDialogTitle'),
        confirmMessage: t('mlx.serving.history.confirmOmlxMsg', {
          startedAt: entry.started_at,
          port: cfg.port,
          modelDir: cfg.model_dir || '—',
          memoryGuard: cfg.memory_guard_tier || '—',
          cache: cacheLabel,
          status: entry.health_verified
            ? t('mlx.serving.history.verified')
            : t('mlx.serving.history.unverified'),
        }),
        unverifiedWarningTitle: t('mlx.serving.history.unverifiedWarningTitle'),
        unverifiedWarningMessage: t('mlx.serving.history.unverifiedWarningMsg', {
          startedAt: entry.started_at,
        }),
        onProceed: onRevertHistoryEntry,
      });
      if (reverted) syncFormFromOmlxConfig(cfg);
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  };

  const start = () =>
    run('start', async () => {
      await invoke('start_local_inference_runtime', {
        config: runtimeConfig(),
      });
      await onRefreshHistory?.();
    });

  const stop = () =>
    run('stop', async () => {
      await invoke('stop_local_inference_runtime');
      await onRefreshHistory?.();
    });

  const restart = () =>
    run('restart', async () => {
      if (status?.managed_process) {
        await invoke('stop_local_inference_runtime');
      }
      await invoke('start_local_inference_runtime', { config: runtimeConfig() });
      await onRefreshHistory?.();
    });

  const modelAction = (model: RuntimeModel, action: 'load' | 'unload') =>
    run(`${action}:${model.id}`, async () => {
      const result = await invoke<RuntimeActionResult>(`${action}_omlx_model`, {
        request: {
          endpoint,
          model_id: model.id,
          api_key: apiKey || null,
        },
      });
      if (!result.ok) {
        throw new Error(
          result.detail ||
            t(action === 'load' ? 'mlx.inference.runtime.loadFailed' : 'mlx.inference.runtime.unloadFailed', {
              status: String(result.status_code),
            }),
        );
      }
    });

  const updateModel = (model: RuntimeModel, patch: Record<string, unknown>, op: string) =>
    run(`${op}:${model.id}`, async () => {
      const result = await invoke<RuntimeActionResult>('set_omlx_model_settings_sparse', {
        request: {
          endpoint,
          model_id: model.id,
          patch,
          api_key: apiKey || null,
        },
      });
      if (!result.ok) {
        throw new Error(result.detail || t('mlx.inference.runtime.settingsFailed', { status: String(result.status_code) }));
      }
    });

  return (
    <div className="rounded-xl bg-surface p-4 shadow-panel space-y-4">
      <div className="flex items-start justify-between gap-3">
        <div>
          <div className="text-label uppercase text-inkFaint mb-1">{t('mlx.inference.runtime.eyebrow')}</div>
          <h2 className="text-heading text-ink flex items-center gap-2">
            <Server className="w-4 h-4 text-primary" />
            {t('mlx.inference.runtime.title')}
          </h2>
          <p className="text-caption text-inkMuted mt-1">
            {t('mlx.inference.runtime.ownershipHint')}
          </p>
        </div>
        <button className={`${buttonClass} bg-surfaceRaised text-ink`} onClick={refresh} disabled={!!busy}>
          <RefreshCw className={`w-3.5 h-3.5 ${busy ? 'animate-spin' : ''}`} /> {t('mlx.inference.runtime.refresh')}
        </button>
      </div>

      {error && <div className="rounded-md bg-danger/10 px-3 py-2 text-caption text-danger break-all">{error}</div>}

      <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
        {status?.runtimes.map((runtime) => (
          <div key={runtime.runtime} className="rounded-lg bg-surfaceRaised p-3">
            <div className="flex items-center justify-between gap-2">
              <div className="font-medium text-body text-ink">{runtime.runtime === 'omlx' ? 'oMLX' : 'mlx-lm'}</div>
              <span className={`text-caption ${runtime.installed ? 'text-success' : 'text-inkFaint'}`}>
                {runtime.installed ? runtime.version || t('mlx.inference.runtime.installed') : t('mlx.inference.runtime.notDetected')}
              </span>
            </div>
            <div className="mt-2 flex flex-wrap gap-1">
              {capabilityLabels
                .filter(([key]) => runtime.capabilities[key])
                .map(([, label]) => (
                  <span key={label} className="px-2 py-0.5 rounded bg-surface text-inkMuted text-[11px]">
                    {t(label)}
                  </span>
                ))}
            </div>
          </div>
        ))}
      </div>

      <div className="rounded-lg border border-hairline/8 p-3 space-y-3">
        <div className="flex flex-wrap items-center gap-3 text-caption">
          <span className={`inline-flex items-center gap-1.5 ${live?.healthy ? 'text-success' : 'text-inkMuted'}`}>
            <Activity className="w-3.5 h-3.5" />
            {live?.healthy
              ? t('mlx.inference.runtime.healthy')
              : live?.reachable
                ? t('mlx.inference.runtime.reachable', { code: String(live.health_status_code) })
                : t('mlx.inference.runtime.unreachable')}
          </span>
          <span className="font-mono text-inkMuted">{endpoint}</span>
          {status?.managed_process && (
            <span className="text-inkFaint">{t('mlx.inference.runtime.managedPid', { pid: status.managed_process.pid })}</span>
          )}
        </div>

        <div className="grid grid-cols-1 md:grid-cols-4 gap-2">
          <label className="text-caption text-inkMuted">
            {t('mlx.inference.runtime.port')}
            <input className={`${inputClass} mt-1`} type="number" min={1} max={65535} value={port} onChange={(e) => setPort(Number(e.target.value))} disabled={!!status?.managed_process} />
          </label>
          <label className="text-caption text-inkMuted md:col-span-2">
            {t('mlx.inference.runtime.modelDir')}
            <input className={`${inputClass} mt-1`} value={modelDir} onChange={(e) => setModelDir(e.target.value)} disabled={!!status?.managed_process} />
          </label>
          <label className="text-caption text-inkMuted">
            {t('mlx.inference.runtime.maxConcurrency')}
            <input className={`${inputClass} mt-1`} type="number" min={1} max={1024} value={maxConcurrency} onChange={(e) => setMaxConcurrency(Number(e.target.value))} disabled={!!status?.managed_process} />
          </label>
        </div>

        <div className="grid grid-cols-1 md:grid-cols-3 gap-2">
          <label className="text-caption text-inkMuted">
            {t('mlx.inference.runtime.ssdCacheDir')}
            <input className={`${inputClass} mt-1`} value={ssdCacheDir} onChange={(e) => setSsdCacheDir(e.target.value)} disabled={!cacheEnabled || !!status?.managed_process} />
          </label>
          <label className="text-caption text-inkMuted">
            {t('mlx.inference.runtime.ssdCacheMax')}
            <input className={`${inputClass} mt-1`} value={ssdCacheSize} onChange={(e) => setSsdCacheSize(e.target.value)} disabled={!cacheEnabled || !!status?.managed_process} />
          </label>
          <label className="text-caption text-inkMuted">
            {t('mlx.inference.runtime.hotCacheMax')}
            <input className={`${inputClass} mt-1`} value={hotCacheSize} onChange={(e) => setHotCacheSize(e.target.value)} disabled={!cacheEnabled || !!status?.managed_process} />
          </label>
        </div>

        <div className="flex flex-wrap gap-4 text-caption text-inkMuted">
          <label className="inline-flex items-center gap-2">
            <input type="checkbox" checked={cacheEnabled} onChange={(e) => setCacheEnabled(e.target.checked)} disabled={!!status?.managed_process} />
            {t('mlx.inference.runtime.tieredKvCache')}
          </label>
          <label className="inline-flex items-center gap-2">
            {t('mlx.inference.runtime.memoryGuard')}
            <select
              className={`${inputClass} w-auto py-1`}
              value={memoryGuardTier}
              onChange={(e) => setMemoryGuardTier(e.target.value as MemoryGuardTier)}
              disabled={!!status?.managed_process}
            >
              {MEMORY_GUARD_TIERS.map((tier) => (
                <option key={tier} value={tier}>
                  {tier}
                </option>
              ))}
            </select>
          </label>
          <button className={`${buttonClass} bg-surfaceRaised text-ink`} onClick={inspectCache} disabled={!cacheEnabled || !ssdCacheDir.trim()}>
            <Database className="w-3.5 h-3.5" /> {t('mlx.inference.runtime.inspectCache')}
          </button>
          {cacheEvidence && (
            <span className="self-center text-inkFaint">
              {cacheEvidence.exists
                ? t('mlx.inference.runtime.cacheSummary', { size: humanBytes(cacheEvidence.bytes), files: cacheEvidence.files })
                : t('mlx.inference.runtime.cacheMissing')}
              {cacheEvidence.partial ? ` · ${t('mlx.inference.runtime.cachePartial')}` : ''}
            </span>
          )}
        </div>

        <div className="grid grid-cols-1 gap-2">
          <label className="text-caption text-inkMuted">
            {t('mlx.inference.runtime.apiKey')}
            <input
              className={`${inputClass} mt-1`}
              type="password"
              autoComplete="off"
              value={apiKey}
              onChange={(e) => setApiKey(e.target.value)}
              placeholder={t('mlx.inference.runtime.apiKeyPlaceholder')}
            />
          </label>
        </div>

        <div className="flex flex-wrap gap-2">
          {status?.managed_process ? (
            <>
              <button className={`${buttonClass} bg-danger text-inverse`} onClick={stop} disabled={!!busy || reverting}>
                {busy === 'stop' ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Square className="w-3.5 h-3.5" />} {t('mlx.inference.runtime.stop')}
              </button>
              <button className={`${buttonClass} bg-surfaceRaised text-ink`} onClick={restart} disabled={!!busy || reverting}>
                {busy === 'restart' ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <RefreshCw className="w-3.5 h-3.5" />} {t('mlx.inference.runtime.restart')}
              </button>
            </>
          ) : (
            <button className={`${buttonClass} bg-primaryStrong text-inverse`} onClick={start} disabled={!!busy || reverting || !omlx?.installed}>
              {busy === 'start' ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Play className="w-3.5 h-3.5" />} {t('mlx.inference.runtime.start')}
            </button>
          )}
          {onRevertHistoryEntry && (
            <button
              type="button"
              className={`${buttonClass} bg-surfaceRaised text-ink border border-hairline/8`}
              onClick={() => previousOmlxEntry && handleRevertOmlxEntry(previousOmlxEntry)}
              disabled={!previousOmlxEntry || !!busy || reverting || !omlx?.installed}
              title={
                previousOmlxEntry?.omlx
                  ? `:${previousOmlxEntry.omlx.port} · ${previousOmlxEntry.omlx.model_dir || '—'}`
                  : t('mlx.serving.history.noPreviousVerified')
              }
            >
              {reverting ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <RotateCcw className="w-3.5 h-3.5 text-inkMuted" />}
              <span>{t('mlx.serving.history.revertPreviousBtn')}</span>
            </button>
          )}
        </div>
      </div>

      {(onRevertHistoryEntry || omlxHistory.length > 0 || historyError) && (
        <div className="rounded-lg border border-hairline/8 p-3 space-y-2.5">
          <div className="flex items-center gap-2">
            <History className="w-3.5 h-3.5 text-inkMuted" />
            <h3 className="text-caption font-semibold text-ink">{t('mlx.serving.history.omlxTitle')}</h3>
          </div>
          {historyError ? (
            <div role="alert" className="rounded-md bg-danger/10 px-3 py-2 text-caption text-danger break-all whitespace-pre-line">
              {t('mlx.serving.history.loadFailed', { error: historyError })}
            </div>
          ) : omlxHistory.length === 0 ? (
            <div className="rounded-lg bg-surfaceRaised px-3 py-2 text-caption text-inkFaint">
              {t('mlx.serving.history.empty')}
            </div>
          ) : (
            <div className="space-y-2 max-h-56 overflow-y-auto pr-1">
              {omlxHistory.map((entry) => {
                const cfg = entry.omlx;
                if (!cfg) return null;
                const isCurrent = entry.fingerprint === status?.managed_process?.config_fingerprint;
                const isEntryReverting = revertingEntryId === entry.id;
                return (
                  <div
                    key={entry.id}
                    className="rounded-lg bg-surfaceRaised p-2.5 flex flex-col sm:flex-row sm:items-center justify-between gap-2"
                  >
                    <div className="min-w-0 space-y-0.5">
                      <div className="flex flex-wrap items-center gap-1.5 text-caption">
                        <span className="font-mono text-inkFaint">{entry.started_at}</span>
                        <span
                          className={`px-1.5 py-0.5 rounded text-[11px] font-medium ${
                            entry.health_verified
                              ? 'bg-success/10 text-success'
                              : 'bg-warning/10 text-warning'
                          }`}
                        >
                          {entry.health_verified
                            ? t('mlx.serving.history.verified')
                            : t('mlx.serving.history.unverified')}
                        </span>
                        {isCurrent && (
                          <span className="px-1.5 py-0.5 rounded text-[11px] bg-primary/10 text-primary">
                            {t('mlx.serving.history.current')}
                          </span>
                        )}
                      </div>
                      <div className="text-caption text-ink truncate">
                        {`:${cfg.port} · ${cfg.model_dir || '—'} · guard:${cfg.memory_guard_tier || '—'} · ${
                          cfg.cache_enabled
                            ? `SSD ${cfg.paged_ssd_cache_max_size || '—'}`
                            : t('mlx.serving.history.omlxCacheOff')
                        }`}
                      </div>
                    </div>
                    {onRevertHistoryEntry && (
                      <button
                        type="button"
                        onClick={() => handleRevertOmlxEntry(entry)}
                        disabled={!!busy || reverting || !omlx?.installed || isCurrent}
                        className="shrink-0 py-1.5 px-2.5 rounded-md bg-surface hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed text-ink text-caption font-medium border border-hairline/8 inline-flex items-center gap-1 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                      >
                        {isEntryReverting ? (
                          <Loader2 className="w-3 h-3 animate-spin" />
                        ) : (
                          <RotateCcw className="w-3 h-3 text-inkMuted" />
                        )}
                        <span>{t('mlx.serving.history.revertEntryBtn')}</span>
                      </button>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}

      <div>
        <div className="flex items-center gap-2 mb-2">
          <Box className="w-4 h-4 text-primary" />
          <h3 className="text-body font-medium text-ink">{t('mlx.inference.runtime.modelPool')}</h3>
          <span className="text-caption text-inkFaint">{t('mlx.inference.runtime.discovered', { count: live?.models.length || 0 })}</span>
        </div>
        {!live?.reachable ? (
          <div className="rounded-lg bg-surfaceRaised p-3 text-caption text-inkMuted">{t('mlx.inference.runtime.poolUnreachable')}</div>
        ) : live.models.length === 0 ? (
          <div className="rounded-lg bg-surfaceRaised p-3 text-caption text-inkMuted">{t('mlx.inference.runtime.poolEmpty')}</div>
        ) : (
          <div className="space-y-2">
            {live.models.map((model) => {
              const ttlValue = modelTtl[model.id] ?? String(model.ttl_seconds ?? '');
              const aliasValue = modelAlias[model.id] ?? model.alias ?? '';
              const actionBusy = busy?.endsWith(`:${model.id}`);
              return (
                <div key={model.id} className="rounded-lg bg-surfaceRaised p-3 grid grid-cols-1 lg:grid-cols-[1fr_auto] gap-3">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium text-body text-ink truncate">{model.display_name || model.id}</span>
                      <span className={`text-[11px] px-2 py-0.5 rounded ${model.loaded ? 'bg-success/10 text-success' : 'bg-surface text-inkFaint'}`}>
                        {model.loading
                          ? t('mlx.inference.runtime.loading')
                          : model.loaded
                            ? t('mlx.inference.runtime.loaded')
                            : t('mlx.inference.runtime.unloaded')}
                      </span>
                      {model.pinned && <span className="text-[11px] px-2 py-0.5 rounded bg-primary/10 text-primary">{t('mlx.inference.runtime.pinned')}</span>}
                      {model.is_default && <span className="text-[11px] px-2 py-0.5 rounded bg-surface text-inkMuted">{t('mlx.inference.runtime.default')}</span>}
                    </div>
                    <div className="mt-1 text-caption text-inkFaint flex flex-wrap gap-x-3">
                      <span>{model.model_type || model.engine_type || t('mlx.inference.runtime.modelFallback')}</span>
                      <span>{humanBytes(model.actual_size || model.estimated_size)}</span>
                      {model.alias && <span>{t('mlx.inference.runtime.aliasValue', { alias: model.alias })}</span>}
                    </div>
                  </div>
                  <div className="flex flex-wrap items-end gap-2">
                    <label className="text-[11px] text-inkFaint w-28">
                      {t('mlx.inference.runtime.aliasLabel')}
                      <input className={`${inputClass} mt-1 py-1.5`} value={aliasValue} onChange={(e) => setModelAlias((current) => ({ ...current, [model.id]: e.target.value }))} />
                    </label>
                    <button className={`${buttonClass} bg-surface text-ink`} disabled={!!actionBusy || !aliasValue.trim()} onClick={() => updateModel(model, { model_alias: aliasValue.trim() }, 'alias')}>
                      {t('mlx.inference.runtime.aliasApply')}
                    </button>
                    <label className="text-[11px] text-inkFaint w-24">
                      {t('mlx.inference.runtime.ttlLabel')}
                      <input className={`${inputClass} mt-1 py-1.5`} value={ttlValue} onChange={(e) => setModelTtl((current) => ({ ...current, [model.id]: e.target.value }))} />
                    </label>
                    <button className={`${buttonClass} bg-surface text-ink`} disabled={!!actionBusy || !ttlValue.trim() || !Number.isFinite(Number(ttlValue)) || Number(ttlValue) < 0} onClick={() => updateModel(model, { ttl_seconds: Number(ttlValue) }, 'ttl')}>
                      {t('mlx.inference.runtime.ttlApply')}
                    </button>
                    <button className={`${buttonClass} bg-surface text-ink`} disabled={!!actionBusy} onClick={() => updateModel(model, { is_pinned: !model.pinned }, 'pin')}>
                      {model.pinned ? t('mlx.inference.runtime.unpin') : t('mlx.inference.runtime.pin')}
                    </button>
                    <button className={`${buttonClass} bg-surface text-ink`} disabled={!!actionBusy || !!model.is_default} onClick={() => updateModel(model, { is_default: true }, 'default')}>
                      {model.is_default ? t('mlx.inference.runtime.default') : t('mlx.inference.runtime.setDefault')}
                    </button>
                    <button className={`${buttonClass} ${model.loaded ? 'bg-danger/10 text-danger' : 'bg-primaryStrong text-inverse'}`} disabled={!!actionBusy || model.loading} onClick={() => modelAction(model, model.loaded ? 'unload' : 'load')}>
                      {actionBusy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : model.loaded ? <Square className="w-3.5 h-3.5" /> : <Play className="w-3.5 h-3.5" />}
                      {model.loaded ? t('mlx.inference.runtime.unload') : t('mlx.inference.runtime.load')}
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>

      <div className="flex items-start gap-2 rounded-lg bg-surfaceRaised p-3 text-caption text-inkMuted">
        <Database className="w-4 h-4 mt-0.5 shrink-0" />
        <span>
          {t('mlx.inference.runtime.cacheFootnote')}
        </span>
      </div>
    </div>
  );
};
