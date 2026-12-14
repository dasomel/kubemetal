import React, { useEffect, useRef, useState } from 'react';
import { Check, Copy, Gauge, Loader2 } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { useTranslation } from '../../i18n/i18nContext';
import type { BenchmarkHostEvidence, GpuBenchmarkResult } from '../../types/ipc';

// src-tauri/src/services/gpu_benchmark.rs 의 "Cannot run GPU benchmark while ..." 에러
// 문구를 그대로 미러링한다 — 그쪽 문구가 바뀌면 이 접두사도 같이 바뀌어야 한다.
const workloadBlockedPrefix = 'Cannot run GPU benchmark while ';

type HostRow = {
  labelKey: string;
  value: string | number | null;
  reason: string | null;
  source: string;
};

/** Rust의 BenchmarkHostEvidence 행들. null 값은 `*_error` 이유와 함께 "확인 불가"로 보인다. */
function hostRows(host: BenchmarkHostEvidence): HostRow[] {
  return [
    {
      labelKey: 'mlx.gpuBenchmarkHostChip',
      value: host.chip,
      reason: host.hardware_spec_error ?? host.chip_error,
      source: host.sources.chip,
    },
    {
      labelKey: 'mlx.gpuBenchmarkHostGpuCores',
      value: host.gpu_cores,
      reason: host.hardware_spec_error ?? host.gpu_cores_error,
      source: host.sources.gpu_cores,
    },
    {
      labelKey: 'mlx.gpuBenchmarkHostOsVersion',
      value: host.os_version,
      reason: host.os_version_error,
      source: host.sources.os_version,
    },
    {
      labelKey: 'mlx.gpuBenchmarkHostMlxVersion',
      value: host.mlx_version,
      reason: host.mlx_version_error,
      source: host.sources.mlx_version,
    },
    {
      labelKey: 'mlx.gpuBenchmarkHostMlxDevice',
      value: host.mlx_device,
      reason: null,
      source: host.sources.mlx_device,
    },
  ];
}

export const BenchmarkHostEvidenceList: React.FC<{ host: BenchmarkHostEvidence }> = ({ host }) => {
  const { t } = useTranslation();
  return (
    <div>
      <div className="text-label uppercase text-inkFaint mb-1">{t('mlx.gpuBenchmarkHostTitle')}</div>
      <dl className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-2">
        {hostRows(host).map(row => (
          <div key={row.labelKey} className="rounded-lg bg-surfaceRaised p-3" title={t('mlx.gpuBenchmarkHostSource', { source: row.source })}>
            <dt className="text-caption text-inkMuted">{t(row.labelKey)}</dt>
            {row.value !== null ? (
              <dd className="text-bodyStrong text-ink mt-1 break-words">{row.value}</dd>
            ) : (
              <dd className="text-caption text-warning mt-1 break-words">
                {t('mlx.gpuBenchmarkHostUnavailable', { reason: row.reason ?? '—' })}
              </dd>
            )}
          </div>
        ))}
      </dl>
    </div>
  );
};

export const GpuBenchmarkCard: React.FC = () => {
  const { t } = useTranslation();
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<GpuBenchmarkResult | null>(null);
  const [copied, setCopied] = useState(false);
  const [blockedMessage, setBlockedMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const runBenchmark = async () => {
    setRunning(true);
    setResult(null);
    setCopied(false);
    setBlockedMessage(null);
    setError(null);

    try {
      const benchmarkResult = await invoke<GpuBenchmarkResult>('run_gpu_benchmark');
      if (!mountedRef.current) return;
      setResult(benchmarkResult);
    } catch (err) {
      if (!mountedRef.current) return;
      const message = String(err);
      if (message.startsWith(workloadBlockedPrefix)) {
        setBlockedMessage(message);
      } else {
        setError(message);
      }
    } finally {
      if (mountedRef.current) {
        setRunning(false);
      }
    }
  };

  return (
    <div className="animate-card-in rounded-xl bg-surface p-4 shadow-panel space-y-4">
      <div>
        <div className="text-label uppercase text-inkFaint mb-1">{t('mlx.gpuBenchmarkEyebrow')}</div>
        <h2 className="text-heading text-ink flex items-center gap-2">
          <Gauge className="w-4 h-4 text-primary" />
          <span>{t('mlx.gpuBenchmarkTitle')}</span>
        </h2>
        <p className="text-caption text-inkMuted mt-1">{t('mlx.gpuBenchmarkDescription')}</p>
      </div>

      <button
        type="button"
        onClick={runBenchmark}
        disabled={running}
        className="py-2.5 px-4 bg-primaryStrong hover:brightness-110 disabled:opacity-50 disabled:cursor-not-allowed text-inverse text-bodyStrong rounded-md transition-all flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
      >
        {running ? <Loader2 className="w-4 h-4 animate-spin" /> : <Gauge className="w-4 h-4" />}
        <span>{running ? t('mlx.gpuBenchmarkRunning') : t('mlx.gpuBenchmarkRun')}</span>
      </button>

      {blockedMessage && (
        <div className="rounded-lg bg-warning/10 p-3 text-caption text-warning" role="status">
          <div className="font-medium mb-1">{t('mlx.gpuBenchmarkBlocked')}</div>
          <div>{blockedMessage}</div>
        </div>
      )}

      {error && (
        <div className="rounded-lg bg-danger/10 p-3 text-caption text-danger" role="alert">
          <div className="font-medium mb-1">{t('mlx.gpuBenchmarkError')}</div>
          <div>{error}</div>
        </div>
      )}

      {result && (
        <div className="space-y-3">
          <dl className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-2">
            <div className="rounded-lg bg-surfaceRaised p-3">
              <dt className="text-caption text-inkMuted">{t('mlx.gpuBenchmarkGflops')}</dt>
              <dd className="text-bodyStrong text-ink mt-1">{result.gflops.toFixed(2)}</dd>
            </div>
            <div className="rounded-lg bg-surfaceRaised p-3">
              <dt className="text-caption text-inkMuted">{t('mlx.gpuBenchmarkMatrixDim')}</dt>
              <dd className="text-bodyStrong text-ink mt-1">{result.matrix_dim}</dd>
            </div>
            <div className="rounded-lg bg-surfaceRaised p-3">
              <dt className="text-caption text-inkMuted">{t('mlx.gpuBenchmarkIterations')}</dt>
              <dd className="text-bodyStrong text-ink mt-1">{result.iterations}</dd>
            </div>
            <div className="rounded-lg bg-surfaceRaised p-3">
              <dt className="text-caption text-inkMuted">{t('mlx.gpuBenchmarkPythonElapsed')}</dt>
              <dd className="text-bodyStrong text-ink mt-1">{result.python_elapsed_seconds.toFixed(2)}</dd>
            </div>
            <div className="rounded-lg bg-surfaceRaised p-3">
              <dt className="text-caption text-inkMuted">{t('mlx.gpuBenchmarkRustElapsed')}</dt>
              <dd className="text-bodyStrong text-ink mt-1">{result.rust_elapsed_seconds.toFixed(2)}</dd>
            </div>
          </dl>

          <BenchmarkHostEvidenceList host={result.host} />

          <div className="flex justify-end">
            <button
              type="button"
              onClick={async () => {
                setCopied(false);
                setError(null);
                try {
                  await navigator.clipboard.writeText(JSON.stringify(result, null, 2));
                  if (!mountedRef.current) return;
                  setCopied(true);
                  setTimeout(() => {
                    if (mountedRef.current) setCopied(false);
                  }, 2000);
                } catch (err) {
                  if (mountedRef.current) setError(String(err));
                }
              }}
              className="px-3 py-1.5 rounded-md bg-surfaceRaised hover:brightness-95 text-caption font-medium text-ink flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
            >
              {copied ? <Check className="w-3.5 h-3.5 text-success" /> : <Copy className="w-3.5 h-3.5" />}
              <span>{t(copied ? 'mlx.gpuBenchmarkCopied' : 'mlx.gpuBenchmarkCopy')}</span>
            </button>
          </div>
        </div>
      )}
    </div>
  );
};
