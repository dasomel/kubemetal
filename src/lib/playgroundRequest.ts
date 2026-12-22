import {
  recordLatencySample,
  type LatencyEvaluation,
  type LatencyMetricKind,
  type StorageLike,
} from './inferenceLatency';

export const DEFAULT_TTFT_TIMEOUT_SEC = 60;
export const MIN_TTFT_TIMEOUT_SEC = 5;
export const MAX_TTFT_TIMEOUT_SEC = 600;

export const DEFAULT_IDLE_TIMEOUT_SEC = 30;
export const MIN_IDLE_TIMEOUT_SEC = 5;
export const MAX_IDLE_TIMEOUT_SEC = 300;

/** 비스트리밍 전용 총 응답 타임아웃 — 본문 전체가 도착할 때까지를 잰다. */
export const DEFAULT_TOTAL_TIMEOUT_SEC = 600;
export const MIN_TOTAL_TIMEOUT_SEC = 5;
export const MAX_TOTAL_TIMEOUT_SEC = 3600;

const ABORT_REASONS = ['timeout_ttft', 'timeout_idle', 'timeout_total', 'user'] as const;
export type PlaygroundAbortReason = (typeof ABORT_REASONS)[number];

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
  return clampTimeout(value, DEFAULT_TTFT_TIMEOUT_SEC, MIN_TTFT_TIMEOUT_SEC, MAX_TTFT_TIMEOUT_SEC);
}

export function clampIdleTimeoutSec(value: unknown): number {
  return clampTimeout(value, DEFAULT_IDLE_TIMEOUT_SEC, MIN_IDLE_TIMEOUT_SEC, MAX_IDLE_TIMEOUT_SEC);
}

export function clampTotalTimeoutSec(value: unknown): number {
  return clampTimeout(value, DEFAULT_TOTAL_TIMEOUT_SEC, MIN_TOTAL_TIMEOUT_SEC, MAX_TOTAL_TIMEOUT_SEC);
}

function isAbortReason(value: unknown): value is PlaygroundAbortReason {
  return (ABORT_REASONS as ReadonlyArray<unknown>).includes(value);
}

/**
 * WHATWG Fetch는 `controller.abort(reason)` 호출 시 `DOMException('AbortError')` 대신
 * `signal.reason` 자체로 reject한다. 두 엔진 동작 모두에서 중단 원인을 일관되게 판별한다.
 */
export function classifyPlaygroundAbort(
  signal: AbortSignal,
  err: unknown,
): PlaygroundAbortReason | null {
  if (signal.aborted && isAbortReason(signal.reason)) return signal.reason;
  if (isAbortReason(err)) return err;
  const errName =
    typeof err === 'object' && err !== null && 'name' in err
      ? (err as { name?: unknown }).name
      : undefined;
  return signal.aborted || errName === 'AbortError' ? 'user' : null;
}

export interface RequestTimeoutGuardOptions {
  ttftTimeoutSec: unknown;
  idleTimeoutSec: unknown;
  totalTimeoutSec: unknown;
  isStreaming: boolean;
  setTimer?: (callback: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimer?: (id: ReturnType<typeof setTimeout>) => void;
}

export interface RequestTimeoutGuard {
  readonly signal: AbortSignal;
  markFirstToken(): void;
  markStreamActivity(): void;
  abortByUser(): void;
  dispose(): void;
}

/** 스트리밍은 TTFT → 유휴 타이머, 비스트리밍은 총 응답 타이머 하나만 건다. */
export function createRequestTimeoutGuard(
  options: RequestTimeoutGuardOptions,
): RequestTimeoutGuard {
  const idleTimeoutSec = clampIdleTimeoutSec(options.idleTimeoutSec);
  const controller = new AbortController();
  const setTimer = options.setTimer ?? ((cb, ms) => globalThis.setTimeout(cb, ms));
  const clearTimer = options.clearTimer ?? ((id) => globalThis.clearTimeout(id));

  let timer: ReturnType<typeof setTimeout> | null = null;
  let firstTokenSeen = false;
  let disposed = false;

  const clear = () => {
    if (timer !== null) {
      clearTimer(timer);
      timer = null;
    }
  };

  const arm = (seconds: number, reason: PlaygroundAbortReason) => {
    if (disposed || controller.signal.aborted) return;
    clear();
    timer = setTimer(() => {
      timer = null;
      if (!disposed && !controller.signal.aborted) controller.abort(reason);
    }, seconds * 1000);
  };

  if (options.isStreaming) {
    arm(clampTtftTimeoutSec(options.ttftTimeoutSec), 'timeout_ttft');
  } else {
    arm(clampTotalTimeoutSec(options.totalTimeoutSec), 'timeout_total');
  }

  return {
    signal: controller.signal,
    markFirstToken() {
      if (!options.isStreaming || firstTokenSeen) return;
      firstTokenSeen = true;
      arm(idleTimeoutSec, 'timeout_idle');
    },
    markStreamActivity() {
      if (firstTokenSeen) arm(idleTimeoutSec, 'timeout_idle');
    },
    abortByUser() {
      clear();
      if (!controller.signal.aborted) controller.abort('user' satisfies PlaygroundAbortReason);
    },
    dispose() {
      disposed = true;
      clear();
    },
  };
}

/**
 * 서빙 품질 계측. 스트리밍은 TTFT·처리량을, 비스트리밍은 총 응답 시간(totalMs)을 기록한다.
 * 측정되지 않은 항목은 생략해 0과 미측정을 혼동하지 않는다(D22).
 */
export interface MessagePerf {
  /** 스트리밍 전용: 요청 전송부터 첫 생성 delta까지(ms). */
  ttftMs?: number;
  /** 요청 전송부터 응답 완료까지 총 소요 시간(ms). */
  totalMs?: number;
  /** 첫 토큰 이후 생성 구간의 처리량 — TTFT를 포함하면 짧은 응답에서 값이 왜곡된다. */
  tokensPerSec?: number;
  tokens?: number;
  /**
   * 토큰 수의 정확한 출처는 서버의 `usage.completion_tokens`뿐이다. mlx_lm.server가 스트리밍에서
   * usage를 안 보내면 delta 청크 수로 근사하므로 플래그로 구분한다.
   */
  exactTokens?: boolean;
  /**
   * tok/s가 서버 보고값인가. mlx-vlm 서버는 매 청크 `timings.predicted_per_second`를
   * 보낸다(실측 0.6.7) — 서버가 직접 잰 값이라 클라이언트 근사보다 정확하므로 우선한다.
   */
  serverTps?: boolean;
  /** 로컬 모델 기준선 대비 지연 판정(Playground 요청 전용). */
  latency?: {
    modelKey: string;
    kind: LatencyMetricKind;
    metricMs: number;
    evaluation: LatencyEvaluation;
    /** 이번 요청까지 실제 저장된 같은 kind의 표본 수. */
    storedCount: number;
  };
}

export type PlaygroundOutcome =
  | {
      /** truncated: [DONE]·finish_reason 없이 스트림이 끝남 — 표본에 넣지 않는다. */
      status: 'completed' | 'truncated';
      content: string;
      perf?: MessagePerf;
      corrupted: boolean;
      saveFailed: boolean;
    }
  | { status: 'aborted'; reason: PlaygroundAbortReason }
  | { status: 'http_error'; httpStatus: number; body: string }
  | { status: 'no_stream' }
  | { status: 'failed'; error: unknown };

export interface PlaygroundRequestOptions {
  endpoint: string;
  /** `stream` 필드를 제외한 OpenAI 호환 요청 본문. */
  body: Record<string, unknown>;
  stream: boolean;
  guard: RequestTimeoutGuard;
  modelKey: string;
  onContent?: (accumulated: string) => void;
  storage?: StorageLike | null;
  fetchImpl?: typeof fetch;
  now?: () => number;
}

/** 정상 완료된 응답만 이 함수를 거쳐 기준선에 적재된다. */
function recordCompleted(
  options: PlaygroundRequestOptions,
  kind: LatencyMetricKind,
  metricMs: number,
) {
  const recorded = recordLatencySample(
    options.modelKey,
    { kind, ms: metricMs, timestamp: Date.now() },
    options.storage,
  );
  return {
    latency: {
      modelKey: options.modelKey,
      kind,
      metricMs,
      evaluation: recorded.evaluation,
      storedCount: recorded.samples.filter((sample) => sample.kind === kind).length,
    },
    corrupted: recorded.corrupted,
    saveFailed: !recorded.saved,
  };
}

export async function runPlaygroundRequest(
  options: PlaygroundRequestOptions,
): Promise<PlaygroundOutcome> {
  const { guard, stream } = options;
  const now = options.now ?? (() => performance.now());
  const fetchImpl = options.fetchImpl ?? fetch;

  try {
    const t0 = now();
    const response = await fetchImpl(options.endpoint, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ...options.body, stream }),
      signal: guard.signal,
    });

    if (!response.ok) {
      return { status: 'http_error', httpStatus: response.status, body: await response.text() };
    }

    if (!stream) {
      const data = await response.json();
      const totalMs = Math.round(now() - t0);
      const raw: unknown = data.choices?.[0]?.message?.content;
      const content = typeof raw === 'string' ? raw : '';
      if (!content) {
        return { status: 'completed', content, corrupted: false, saveFailed: false };
      }
      const usage: unknown = data.usage?.completion_tokens;
      const { latency, corrupted, saveFailed } = recordCompleted(options, 'total', totalMs);
      return {
        status: 'completed',
        content,
        corrupted,
        saveFailed,
        perf: {
          totalMs,
          tokens: typeof usage === 'number' ? usage : undefined,
          exactTokens: typeof usage === 'number' ? true : undefined,
          latency,
        },
      };
    }

    if (!response.body) return { status: 'no_stream' };

    let tFirstToken: number | null = null;
    let finished = false;
    let deltaChunks = 0;
    let usageTokens: number | null = null;
    let serverTps: number | null = null;
    let content = '';

    const handleLine = (line: string) => {
      const trimmed = line.trim();
      if (!trimmed.startsWith('data: ')) return;
      if (trimmed === 'data: [DONE]') {
        finished = true;
        return;
      }
      let parsed;
      try {
        parsed = JSON.parse(trimmed.slice(6));
      } catch {
        return; // 잘린 JSON 조각 — 완료 신호가 없으면 truncated로 판정된다.
      }
      // 서버가 usage를 실어 보내면 그게 토큰 수의 정확한 출처다.
      if (typeof parsed?.usage?.completion_tokens === 'number') {
        usageTokens = parsed.usage.completion_tokens;
      }
      // 마지막 청크의 값이 전체 생성 구간을 가장 잘 대표한다 — 계속 덮어쓴다.
      if (typeof parsed?.timings?.predicted_per_second === 'number') {
        serverTps = parsed.timings.predicted_per_second;
      }
      const choice = parsed?.choices?.[0];
      if (choice?.finish_reason) finished = true;
      const delta = choice?.delta;
      // 추론(reasoning)·도구 호출 delta도 생성 중이라는 증거다 — 본문만 세면 추론 모델이 중단된다.
      if (!delta?.content && !delta?.reasoning && !delta?.tool_calls?.length) return;
      if (tFirstToken === null) {
        tFirstToken = now();
        guard.markFirstToken();
      } else {
        guard.markStreamActivity();
      }
      deltaChunks += 1;
      if (delta.content) {
        content += delta.content;
        options.onContent?.(content);
      }
    };

    const reader = response.body.getReader();
    const decoder = new TextDecoder('utf-8');
    let buffer = '';
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split('\n');
      buffer = lines.pop() || '';
      lines.forEach(handleLine);
    }
    handleLine(buffer + decoder.decode());

    if (!finished) {
      const reason = classifyPlaygroundAbort(guard.signal, null);
      if (reason) return { status: 'aborted', reason };
      return { status: 'truncated', content, corrupted: false, saveFailed: false };
    }

    // 생성 delta가 하나도 없으면 계측할 게 없다 — 0 tok/s는 "느림"으로 읽힌다(D22).
    if (tFirstToken === null) {
      return { status: 'completed', content, corrupted: false, saveFailed: false };
    }

    const end = now();
    const ttftMs = Math.round(tFirstToken - t0);
    const genMs = end - tFirstToken;
    const tokens: number = usageTokens ?? deltaChunks;
    const { latency, corrupted, saveFailed } = recordCompleted(options, 'ttft', ttftMs);
    return {
      status: 'completed',
      content,
      corrupted,
      saveFailed,
      perf: {
        ttftMs,
        totalMs: Math.round(end - t0),
        tokens,
        // 서버 보고값이 있으면 그것이 정답이다. 없을 때만 클라이언트 근사 —
        // 첫 토큰은 생성 구간 밖이므로 tokens-1을 genMs로 나눈다.
        tokensPerSec:
          serverTps !== null
            ? Math.round(serverTps * 10) / 10
            : genMs > 0 && tokens > 1
              ? Math.round(((tokens - 1) / (genMs / 1000)) * 10) / 10
              : 0,
        exactTokens: usageTokens !== null,
        serverTps: serverTps !== null,
        latency,
      },
    };
  } catch (error: unknown) {
    const reason = classifyPlaygroundAbort(guard.signal, error);
    return reason ? { status: 'aborted', reason } : { status: 'failed', error };
  }
}
