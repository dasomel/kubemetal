import type { MlxRuntime } from '../types/ipc';

export const LATENCY_STORAGE_KEY = 'kubemetal.inferenceLatency.v1';
const LATENCY_STORAGE_VERSION = 1 as const;

export const MIN_BASELINE_SAMPLES = 5;
export const MAX_SAMPLES_PER_MODEL = 50;
export const MAX_MODELS = 20;

export type LatencyMetricKind = 'ttft' | 'total';

export interface LatencySample {
  kind: LatencyMetricKind;
  ms: number;
  timestamp: number;
}

export type LatencySampleInput = { kind?: LatencyMetricKind; ms: number };

export type LatencyBaselineStatus = 'collecting' | 'normal' | 'slow';

export interface LatencyEvaluation {
  status: LatencyBaselineStatus;
  medianMs: number | null;
  p95Ms: number | null;
  ratio: number | null;
  sampleCount: number;
}

export interface LatencyModelIdentity {
  runtime?: MlxRuntime | string | null;
  modelPath?: string | null;
  adapterPath?: string | null;
}

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

interface StoredModelLatencyEntry {
  key: string;
  updatedAt: number;
  samples: LatencySample[];
}

interface StoredLatencyStoreV1 {
  version: typeof LATENCY_STORAGE_VERSION;
  models: StoredModelLatencyEntry[];
}

interface LatencyStoreLoadResult {
  store: StoredLatencyStoreV1;
  /** D22: 손상된 JSON을 감지해 빈 저장소로 초기화했을 때 true. */
  corrupted: boolean;
  /** D22: 손상 초기화를 저장소에 쓰지 못했으면 false. */
  saved: boolean;
}

/**
 * 베이스 모델·LoRA 어댑터·런타임(mlx-lm vs mlx-vlm) 조합별로 기준선을 격리한다.
 * 포맷: `${runtime}|${modelPath}|${adapterPath ?? ''}`
 */
export function buildLatencyModelKey(identity: LatencyModelIdentity): string {
  const runtime = identity.runtime?.trim() || 'mlx-lm';
  const modelPath = identity.modelPath?.trim() || '';
  const adapterPath = identity.adapterPath?.trim() || '';
  return `${runtime}|${modelPath}|${adapterPath}`;
}

function quantile(sorted: ReadonlyArray<number>, p: number): number {
  const pos = (sorted.length - 1) * p;
  const lo = Math.floor(pos);
  const hi = Math.ceil(pos);
  if (lo === hi) return sorted[lo];
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
}

/**
 * 과거 완료 표본(history) 대비 현재 표본(sample)의 지연 이상치를 순수 판정한다.
 * - n < 5: 'collecting' (성급한 오탐 방지)
 * - n >= 5: metricMs > max(p50 * 2.5, p95 * 1.5) && metricMs >= p50 + 500 일 때만 'slow'
 * - 알려진 한계: p95가 임계식에 있어, 이력에 큰 이상치가 섞이면 이후 느린 요청이 덜 잡힌다.
 * - 스트리밍(ttft)과 비스트리밍(total) 표본이 함께 있을 때는 같은 kind끼리만 비교해 오염을 막는다.
 */
export function evaluateLatencySample(
  history: ReadonlyArray<LatencySampleInput>,
  sample: LatencySampleInput,
): LatencyEvaluation {
  const values: number[] = [];
  for (const item of history) {
    if (!Number.isFinite(item.ms) || item.ms < 0) continue;
    if (sample.kind && item.kind && item.kind !== sample.kind) continue;
    values.push(item.ms);
  }

  const sampleCount = values.length;
  if (sampleCount === 0) {
    return {
      status: 'collecting',
      medianMs: null,
      p95Ms: null,
      ratio: null,
      sampleCount: 0,
    };
  }

  const sorted = [...values].sort((a, b) => a - b);
  const p50 = quantile(sorted, 0.5);
  const p95 = quantile(sorted, 0.95);
  const medianMs = Math.round(p50);
  const p95Ms = Math.round(p95);

  if (!Number.isFinite(sample.ms) || sample.ms < 0) {
    return {
      status: 'collecting',
      medianMs,
      p95Ms,
      ratio: null,
      sampleCount,
    };
  }

  const ratio = p50 > 0 ? Math.round((sample.ms / p50) * 10) / 10 : null;

  if (sampleCount < MIN_BASELINE_SAMPLES) {
    return {
      status: 'collecting',
      medianMs,
      p95Ms,
      ratio,
      sampleCount,
    };
  }

  const isSlow =
    sample.ms > Math.max(p50 * 2.5, p95 * 1.5) &&
    sample.ms >= p50 + 500;

  return {
    status: isSlow ? 'slow' : 'normal',
    medianMs,
    p95Ms,
    ratio,
    sampleCount,
  };
}

function getDefaultStorage(): StorageLike | null {
  try {
    const candidate = globalThis.localStorage;
    if (
      candidate &&
      typeof candidate.getItem === 'function' &&
      typeof candidate.setItem === 'function'
    ) {
      return candidate;
    }
    return null;
  } catch {
    return null;
  }
}

function resolveStorage(storage?: StorageLike | null): StorageLike | null {
  return storage === undefined ? getDefaultStorage() : storage;
}

function emptyLatencyStore(): StoredLatencyStoreV1 {
  return { version: LATENCY_STORAGE_VERSION, models: [] };
}

function isValidLatencySample(value: unknown): value is LatencySample {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
  const candidate = value as Record<string, unknown>;
  return (
    (candidate.kind === 'ttft' || candidate.kind === 'total') &&
    typeof candidate.ms === 'number' &&
    Number.isFinite(candidate.ms) &&
    candidate.ms >= 0 &&
    typeof candidate.timestamp === 'number' &&
    Number.isFinite(candidate.timestamp) &&
    candidate.timestamp >= 0
  );
}

function isValidModelEntry(value: unknown): value is StoredModelLatencyEntry {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.key === 'string' &&
    candidate.key.length > 0 &&
    typeof candidate.updatedAt === 'number' &&
    Number.isFinite(candidate.updatedAt) &&
    Array.isArray(candidate.samples) &&
    candidate.samples.every(isValidLatencySample)
  );
}

function parseStoredLatencyStore(raw: string): StoredLatencyStoreV1 | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) return null;
  const record = parsed as Record<string, unknown>;
  if (record.version !== LATENCY_STORAGE_VERSION) return null;
  if (!Array.isArray(record.models) || !record.models.every(isValidModelEntry)) return null;

  const deduped = new Map<string, StoredModelLatencyEntry>();
  for (const entry of record.models) {
    deduped.delete(entry.key);
    deduped.set(entry.key, {
      key: entry.key,
      updatedAt: entry.updatedAt,
      samples: entry.samples.slice(-MAX_SAMPLES_PER_MODEL),
    });
  }
  return {
    version: LATENCY_STORAGE_VERSION,
    models: [...deduped.values()].slice(-MAX_MODELS),
  };
}

/** 저장에 성공했는지 반환한다 — 실패를 삼키고 성공으로 보고하지 않는다(D22). */
function safeWriteStore(storage: StorageLike | null, store: StoredLatencyStoreV1): boolean {
  if (!storage) return false;
  try {
    storage.setItem(LATENCY_STORAGE_KEY, JSON.stringify(store));
    return true;
  } catch {
    return false;
  }
}

export function loadLatencyStore(storage?: StorageLike | null): LatencyStoreLoadResult {
  const target = resolveStorage(storage);
  if (!target) {
    return { store: emptyLatencyStore(), corrupted: false, saved: true };
  }
  let raw: string | null;
  try {
    raw = target.getItem(LATENCY_STORAGE_KEY);
  } catch {
    return { store: emptyLatencyStore(), corrupted: false, saved: true };
  }
  if (raw === null) {
    return { store: emptyLatencyStore(), corrupted: false, saved: true };
  }
  const parsed = parseStoredLatencyStore(raw);
  if (!parsed) {
    const fresh = emptyLatencyStore();
    const saved = safeWriteStore(target, fresh);
    return { store: fresh, corrupted: true, saved };
  }
  return { store: parsed, corrupted: false, saved: true };
}

export function getModelLatencyHistory(
  modelKey: string,
  storage?: StorageLike | null,
): { samples: LatencySample[]; corrupted: boolean; saved: boolean } {
  const { store, corrupted, saved } = loadLatencyStore(storage);
  const found = store.models.find((entry) => entry.key === modelKey);
  return {
    samples: found ? [...found.samples] : [],
    corrupted,
    saved,
  };
}

/**
 * 정상 완료된 응답 표본을 기존 이력과 비교(evaluateLatencySample)한 뒤,
 * 모델당 최근 50건·최대 20모델 링버퍼 제약을 적용해 저장한다.
 */
export function recordLatencySample(
  modelKey: string,
  sample: LatencySample,
  storage?: StorageLike | null,
): {
  evaluation: LatencyEvaluation;
  samples: LatencySample[];
  corrupted: boolean;
  saved: boolean;
} {
  const target = resolveStorage(storage);
  const { store, corrupted } = loadLatencyStore(target);
  const existing = store.models.find((entry) => entry.key === modelKey);
  const priorSamples = existing ? existing.samples : [];
  const evaluation = evaluateLatencySample(priorSamples, sample);

  if (!modelKey || !isValidLatencySample(sample)) {
    return { evaluation, samples: [...priorSamples], corrupted, saved: false };
  }

  const nextSamples = [...priorSamples, sample].slice(-MAX_SAMPLES_PER_MODEL);
  const remainingModels = store.models.filter((entry) => entry.key !== modelKey);
  const nextModels = [
    ...remainingModels,
    {
      key: modelKey,
      updatedAt: sample.timestamp,
      samples: nextSamples,
    },
  ].slice(-MAX_MODELS);

  const saved = safeWriteStore(target, {
    version: LATENCY_STORAGE_VERSION,
    models: nextModels,
  });

  return {
    evaluation,
    samples: saved ? nextSamples : [...priorSamples],
    corrupted,
    saved,
  };
}

export function resetModelLatencyBaseline(
  modelKey: string,
  storage?: StorageLike | null,
): { corrupted: boolean; saved: boolean } {
  const target = resolveStorage(storage);
  const { store, corrupted } = loadLatencyStore(target);
  const nextModels = store.models.filter((entry) => entry.key !== modelKey);
  const saved = safeWriteStore(target, {
    version: LATENCY_STORAGE_VERSION,
    models: nextModels,
  });
  return { corrupted, saved };
}
