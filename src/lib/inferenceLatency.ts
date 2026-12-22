import type { MlxRuntime } from '../types/ipc';

export const LATENCY_STORAGE_KEY = 'kubemetal.inferenceLatency.v1';
export const LATENCY_STORAGE_VERSION = 1 as const;

export const MIN_BASELINE_SAMPLES = 5;
export const MAX_SAMPLES_PER_MODEL = 50;
export const MAX_MODELS = 20;

export const DEFAULT_TTFT_TIMEOUT_SEC = 60;
export const MIN_TTFT_TIMEOUT_SEC = 5;
export const MAX_TTFT_TIMEOUT_SEC = 600;

export const DEFAULT_IDLE_TIMEOUT_SEC = 30;
export const MIN_IDLE_TIMEOUT_SEC = 5;
export const MAX_IDLE_TIMEOUT_SEC = 300;

export type PlaygroundAbortReason = 'timeout_ttft' | 'timeout_idle' | 'user';

export type LatencyMetricKind = 'ttft' | 'total';

export interface LatencySample {
  kind: LatencyMetricKind;
  ms: number;
  timestamp: number;
}

export type LatencySampleInput =
  | number
  | {
      kind?: LatencyMetricKind;
      ms: number;
      timestamp?: number;
    };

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
  removeItem(key: string): void;
}

export interface StoredModelLatencyEntry {
  key: string;
  updatedAt: number;
  samples: LatencySample[];
}

export interface StoredLatencyStoreV1 {
  version: typeof LATENCY_STORAGE_VERSION;
  models: StoredModelLatencyEntry[];
}

export interface LatencyStoreLoadResult {
  store: StoredLatencyStoreV1;
  /** D22: 손상된 JSON을 감지해 빈 저장소로 초기화했을 때 true. */
  corrupted: boolean;
}

function clampTimeout(raw: unknown, fallback: number, min: number, max: number): number {
  if (raw === null || raw === undefined || typeof raw === 'boolean') return fallback;
  if (typeof raw === 'string' && raw.trim() === '') return fallback;
  const num = typeof raw === 'number' ? raw : Number(raw);
  if (Number.isNaN(num)) return fallback;
  if (num === Number.POSITIVE_INFINITY) return max;
  if (num === Number.NEGATIVE_INFINITY) return min;
  return Math.min(max, Math.max(min, Math.round(num)));
}

export function clampTtftTimeoutSec(value: unknown): number {
  return clampTimeout(
    value,
    DEFAULT_TTFT_TIMEOUT_SEC,
    MIN_TTFT_TIMEOUT_SEC,
    MAX_TTFT_TIMEOUT_SEC,
  );
}

export function clampIdleTimeoutSec(value: unknown): number {
  return clampTimeout(
    value,
    DEFAULT_IDLE_TIMEOUT_SEC,
    MIN_IDLE_TIMEOUT_SEC,
    MAX_IDLE_TIMEOUT_SEC,
  );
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

function extractSampleMetric(input: LatencySampleInput): {
  kind?: LatencyMetricKind;
  ms: number;
} {
  if (typeof input === 'number') {
    return { ms: input };
  }
  return { kind: input.kind, ms: input.ms };
}

/**
 * 과거 완료 표본(history) 대비 현재 표본(sample)의 지연 이상치를 순수 판정한다.
 * - n < 5: 'collecting' (성급한 오탐 방지)
 * - n >= 5: metricMs > max(p50 * 2.5, p95 * 1.5) && metricMs >= p50 + 500 일 때만 'slow'
 * - 스트리밍(ttft)과 비스트리밍(total) 표본이 함께 있을 때는 같은 kind끼리만 비교해 오염을 막는다.
 */
export function evaluateLatencySample(
  history: ReadonlyArray<LatencySampleInput>,
  sample: LatencySampleInput,
): LatencyEvaluation {
  const target = extractSampleMetric(sample);
  const values: number[] = [];
  for (const item of history) {
    const parsed = extractSampleMetric(item);
    if (!Number.isFinite(parsed.ms) || parsed.ms < 0) continue;
    if (target.kind && parsed.kind && parsed.kind !== target.kind) continue;
    values.push(parsed.ms);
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

  if (!Number.isFinite(target.ms) || target.ms < 0) {
    return {
      status: 'collecting',
      medianMs,
      p95Ms,
      ratio: null,
      sampleCount,
    };
  }

  const ratio = p50 > 0 ? Math.round((target.ms / p50) * 10) / 10 : null;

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
    target.ms > Math.max(p50 * 2.5, p95 * 1.5) &&
    target.ms >= p50 + 500;

  return {
    status: isSlow ? 'slow' : 'normal',
    medianMs,
    p95Ms,
    ratio,
    sampleCount,
  };
}

export function getDefaultStorage(): StorageLike | null {
  try {
    const candidate = globalThis.localStorage;
    if (
      candidate &&
      typeof candidate.getItem === 'function' &&
      typeof candidate.setItem === 'function' &&
      typeof candidate.removeItem === 'function'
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

function safeWriteStore(storage: StorageLike | null, store: StoredLatencyStoreV1): void {
  if (!storage) return;
  try {
    storage.setItem(LATENCY_STORAGE_KEY, JSON.stringify(store));
  } catch {
    // 저장소 할당량 초과·접근 제한 시 앱 흐름을 깨지 않는다.
  }
}

export function loadLatencyStore(storage?: StorageLike | null): LatencyStoreLoadResult {
  const target = resolveStorage(storage);
  if (!target) {
    return { store: emptyLatencyStore(), corrupted: false };
  }
  let raw: string | null;
  try {
    raw = target.getItem(LATENCY_STORAGE_KEY);
  } catch {
    return { store: emptyLatencyStore(), corrupted: false };
  }
  if (raw === null) {
    return { store: emptyLatencyStore(), corrupted: false };
  }
  const parsed = parseStoredLatencyStore(raw);
  if (!parsed) {
    const fresh = emptyLatencyStore();
    safeWriteStore(target, fresh);
    return { store: fresh, corrupted: true };
  }
  return { store: parsed, corrupted: false };
}

export function getModelLatencyHistory(
  modelKey: string,
  storage?: StorageLike | null,
): { samples: LatencySample[]; corrupted: boolean } {
  const { store, corrupted } = loadLatencyStore(storage);
  const found = store.models.find((entry) => entry.key === modelKey);
  return {
    samples: found ? [...found.samples] : [],
    corrupted,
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
} {
  const target = resolveStorage(storage);
  const { store, corrupted } = loadLatencyStore(target);
  const existing = store.models.find((entry) => entry.key === modelKey);
  const priorSamples = existing ? existing.samples : [];
  const evaluation = evaluateLatencySample(priorSamples, sample);

  if (!modelKey || !isValidLatencySample(sample)) {
    return { evaluation, samples: [...priorSamples], corrupted };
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

  safeWriteStore(target, {
    version: LATENCY_STORAGE_VERSION,
    models: nextModels,
  });

  return {
    evaluation,
    samples: nextSamples,
    corrupted,
  };
}

export function resetModelLatencyBaseline(
  modelKey: string,
  storage?: StorageLike | null,
): { corrupted: boolean } {
  const target = resolveStorage(storage);
  const { store, corrupted } = loadLatencyStore(target);
  const nextModels = store.models.filter((entry) => entry.key !== modelKey);
  safeWriteStore(target, {
    version: LATENCY_STORAGE_VERSION,
    models: nextModels,
  });
  return { corrupted };
}

export function isPlaygroundAbortReason(value: unknown): value is PlaygroundAbortReason {
  return value === 'timeout_ttft' || value === 'timeout_idle' || value === 'user';
}

/**
 * WHATWG Fetch는 `controller.abort(reason)` 호출 시 `DOMException('AbortError')` 대신
 * `signal.reason` 자체로 reject한다. 두 엔진 동작 모두에서 중단 원인을 일관되게 판별한다.
 */
export function classifyPlaygroundAbort(
  signal: AbortSignal,
  err: unknown,
): PlaygroundAbortReason | null {
  if (signal.aborted && isPlaygroundAbortReason(signal.reason)) {
    return signal.reason;
  }
  if (isPlaygroundAbortReason(err)) {
    return err;
  }
  const errName =
    typeof err === 'object' && err !== null && 'name' in err
      ? (err as { name?: unknown }).name
      : undefined;
  if (signal.aborted || errName === 'AbortError') {
    return 'user';
  }
  return null;
}

export interface RequestTimeoutGuardOptions {
  ttftTimeoutSec: unknown;
  idleTimeoutSec: unknown;
  isStreaming: boolean;
  abortController?: AbortController;
  setTimer?: (callback: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimer?: (id: ReturnType<typeof setTimeout>) => void;
}

export interface RequestTimeoutGuard {
  readonly controller: AbortController;
  readonly signal: AbortSignal;
  readonly ttftTimeoutSec: number;
  readonly idleTimeoutSec: number;
  markFirstToken(): void;
  markStreamActivity(): void;
  abortByUser(): void;
  dispose(): void;
}

export function createRequestTimeoutGuard(
  options: RequestTimeoutGuardOptions,
): RequestTimeoutGuard {
  const ttftTimeoutSec = clampTtftTimeoutSec(options.ttftTimeoutSec);
  const idleTimeoutSec = clampIdleTimeoutSec(options.idleTimeoutSec);
  const controller = options.abortController ?? new AbortController();
  const setTimer = options.setTimer ?? ((cb, ms) => globalThis.setTimeout(cb, ms));
  const clearTimer = options.clearTimer ?? ((id) => globalThis.clearTimeout(id));

  let ttftTimer: ReturnType<typeof setTimeout> | null = null;
  let idleTimer: ReturnType<typeof setTimeout> | null = null;
  let firstTokenSeen = false;
  let disposed = false;

  const clearTimers = () => {
    if (ttftTimer !== null) {
      clearTimer(ttftTimer);
      ttftTimer = null;
    }
    if (idleTimer !== null) {
      clearTimer(idleTimer);
      idleTimer = null;
    }
  };

  const armIdleTimer = () => {
    if (disposed || controller.signal.aborted || !options.isStreaming) return;
    if (idleTimer !== null) {
      clearTimer(idleTimer);
    }
    idleTimer = setTimer(() => {
      idleTimer = null;
      if (!disposed && !controller.signal.aborted) {
        clearTimers();
        controller.abort('timeout_idle' satisfies PlaygroundAbortReason);
      }
    }, idleTimeoutSec * 1000);
  };

  ttftTimer = setTimer(() => {
    ttftTimer = null;
    if (!disposed && !controller.signal.aborted) {
      clearTimers();
      controller.abort('timeout_ttft' satisfies PlaygroundAbortReason);
    }
  }, ttftTimeoutSec * 1000);

  return {
    controller,
    signal: controller.signal,
    ttftTimeoutSec,
    idleTimeoutSec,
    markFirstToken() {
      if (disposed || controller.signal.aborted || firstTokenSeen) return;
      firstTokenSeen = true;
      if (ttftTimer !== null) {
        clearTimer(ttftTimer);
        ttftTimer = null;
      }
      armIdleTimer();
    },
    markStreamActivity() {
      if (disposed || controller.signal.aborted || !firstTokenSeen) return;
      armIdleTimer();
    },
    abortByUser() {
      clearTimers();
      if (!controller.signal.aborted) {
        controller.abort('user' satisfies PlaygroundAbortReason);
      }
    },
    dispose() {
      disposed = true;
      clearTimers();
    },
  };
}
