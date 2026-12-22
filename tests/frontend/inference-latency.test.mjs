import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output);

registerHooks({
  resolve(specifier, context, next) {
    if (specifier.startsWith('.') && context.parentURL?.startsWith(output)) {
      const candidate = new URL(`${specifier}.js`, context.parentURL);
      if (existsSync(candidate)) return next(candidate.href, context);
    }
    return next(specifier, context);
  },
});

const latencyModule = await import(new URL('lib/inferenceLatency.js', output));
const {
  LATENCY_STORAGE_KEY,
  MIN_BASELINE_SAMPLES,
  MAX_SAMPLES_PER_MODEL,
  MAX_MODELS,
  buildLatencyModelKey,
  evaluateLatencySample,
  loadLatencyStore,
  getModelLatencyHistory,
  recordLatencySample,
  resetModelLatencyBaseline,
} = latencyModule;

const {
  DEFAULT_TTFT_TIMEOUT_SEC,
  DEFAULT_IDLE_TIMEOUT_SEC,
  DEFAULT_TOTAL_TIMEOUT_SEC,
  clampTtftTimeoutSec,
  clampIdleTimeoutSec,
  clampTotalTimeoutSec,
  createRequestTimeoutGuard,
  runPlaygroundRequest,
} = await import(new URL('lib/playgroundRequest.js', output));

const { translations } = await import(new URL('i18n/translations.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { ModelChatPlayground, ModelChatPerfBar } = await import(
  new URL('components/mlx/ModelChatPlayground.js', output)
);

const playgroundSource = readFileSync(
  new URL('../../src/components/mlx/ModelChatPlayground.tsx', import.meta.url),
  'utf8',
);

function createMemoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem(key) {
      return map.has(key) ? map.get(key) : null;
    },
    setItem(key, value) {
      map.set(key, String(value));
    },
  };
}

function createFakeTimers() {
  let nowMs = 0;
  let nextId = 1;
  const active = new Map();

  return {
    setTimer(callback, delayMs) {
      const id = nextId++;
      active.set(id, { dueAt: nowMs + delayMs, callback });
      return id;
    },
    clearTimer(id) {
      active.delete(id);
    },
    advance(ms) {
      const target = nowMs + ms;
      while (true) {
        let earliestId = null;
        let earliest = null;
        for (const [id, entry] of active.entries()) {
          if (entry.dueAt <= target && (!earliest || entry.dueAt < earliest.dueAt)) {
            earliestId = id;
            earliest = entry;
          }
        }
        if (!earliest || earliestId === null) break;
        nowMs = earliest.dueAt;
        active.delete(earliestId);
        earliest.callback();
      }
      nowMs = target;
    },
    pendingCount() {
      return active.size;
    },
  };
}

function renderWithLang(element, language) {
  const dict = translations[language];
  const t = (key, params = {}) =>
    Object.entries(params).reduce(
      (text, [k, v]) => text.replaceAll(`{${k}}`, String(v)),
      dict[key] ?? key,
    );
  return renderToStaticMarkup(
    React.createElement(
      I18nContext.Provider,
      { value: { language, t, setLanguage() {} } },
      element,
    ),
  );
}

test('buildLatencyModelKey isolates runtime, base model, and LoRA adapter', () => {
  assert.equal(
    buildLatencyModelKey({ runtime: 'mlx-lm', modelPath: '/models/qwen', adapterPath: null }),
    'mlx-lm|/models/qwen|',
  );
  assert.equal(
    buildLatencyModelKey({
      runtime: 'mlx-lm',
      modelPath: '/models/qwen',
      adapterPath: '/adapters/lora-v1',
    }),
    'mlx-lm|/models/qwen|/adapters/lora-v1',
  );
  assert.equal(
    buildLatencyModelKey({ runtime: 'mlx-vlm', modelPath: '/models/qwen', adapterPath: undefined }),
    'mlx-vlm|/models/qwen|',
  );
  assert.equal(
    buildLatencyModelKey({ runtime: undefined, modelPath: '/models/qwen' }),
    'mlx-lm|/models/qwen|',
  );
});

test('timeout clamping enforces 5-600s for TTFT and 5-300s for stream idle', () => {
  assert.equal(DEFAULT_TTFT_TIMEOUT_SEC, 60);
  assert.equal(DEFAULT_IDLE_TIMEOUT_SEC, 30);

  assert.equal(clampTtftTimeoutSec(60), 60);
  assert.equal(clampTtftTimeoutSec(4), 5);
  assert.equal(clampTtftTimeoutSec(0), 5);
  assert.equal(clampTtftTimeoutSec(-15), 5);
  assert.equal(clampTtftTimeoutSec(5), 5);
  assert.equal(clampTtftTimeoutSec(600), 600);
  assert.equal(clampTtftTimeoutSec(601), 600);
  assert.equal(clampTtftTimeoutSec('120'), 120);
  assert.equal(clampTtftTimeoutSec(''), 60);
  assert.equal(clampTtftTimeoutSec('   '), 60);
  assert.equal(clampTtftTimeoutSec('not-a-number'), 60);
  assert.equal(clampTtftTimeoutSec(Number.NaN), 60);
  assert.equal(clampTtftTimeoutSec(Number.POSITIVE_INFINITY), 600);
  assert.equal(clampTtftTimeoutSec(Number.NEGATIVE_INFINITY), 5);

  assert.equal(clampIdleTimeoutSec(30), 30);
  assert.equal(clampIdleTimeoutSec(4), 5);
  assert.equal(clampIdleTimeoutSec(0), 5);
  assert.equal(clampIdleTimeoutSec(-1), 5);
  assert.equal(clampIdleTimeoutSec(5), 5);
  assert.equal(clampIdleTimeoutSec(300), 300);
  assert.equal(clampIdleTimeoutSec(301), 300);
  assert.equal(clampIdleTimeoutSec('45'), 45);
  assert.equal(clampIdleTimeoutSec(''), 30);
  assert.equal(clampIdleTimeoutSec(undefined), 30);
  assert.equal(clampIdleTimeoutSec(null), 30);
});

test('evaluateLatencySample stays in collecting state while n < 5 without false positives', () => {
  const empty = evaluateLatencySample([], { kind: 'ttft', ms: 9000 });
  assert.deepEqual(empty, {
    status: 'collecting',
    medianMs: null,
    p95Ms: null,
    ratio: null,
    sampleCount: 0,
  });

  for (let n = 1; n < MIN_BASELINE_SAMPLES; n++) {
    const history = Array.from({ length: n }, () => ({ kind: 'ttft', ms: 200 }));
    const res = evaluateLatencySample(history, { kind: 'ttft', ms: 50000 });
    assert.equal(res.status, 'collecting', `n=${n} must not flag slow`);
    assert.equal(res.sampleCount, n);
  }
});

test('evaluateLatencySample enforces exact boundaries for 2.5x p50, 1.5x p95, and p50 + 500ms floor', () => {
  // 1) 2.5 * p50 boundary when p50=1000, p95=1000 (threshold > 2500 AND >= 1500)
  const ms = (...values) => values.map((value) => ({ ms: value }));
  const evaluate = (history, value) => evaluateLatencySample(history, { ms: value });
  const steady1000 = ms(1000, 1000, 1000, 1000, 1000);
  assert.equal(evaluate(steady1000, 2500).status, 'normal');
  assert.equal(evaluate(steady1000, 2501).status, 'slow');

  // 2) 1.5 * p95 boundary when p50=1000 (2.5x = 2500), p95=2000 (1.5x = 3000 dominates)
  const wideTail = ms(...Array.from({ length: 19 }, () => 1000), 2000, 2000);
  const at2800 = evaluate(wideTail, 2800);
  assert.equal(at2800.medianMs, 1000);
  assert.equal(at2800.p95Ms, 2000);
  assert.equal(at2800.status, 'normal', '2800 > 2.5*p50 but <= 1.5*p95');
  assert.equal(evaluate(wideTail, 3000).status, 'normal', 'exact 1.5*p95 is not >');
  assert.equal(evaluate(wideTail, 3001).status, 'slow', '3001 > 1.5*p95');

  // 3) p50 + 500ms floor boundary when p50=100, p95=100 (max(250, 150)=250, floor=600 dominates)
  const fast100 = ms(100, 100, 100, 100, 100);
  assert.equal(evaluate(fast100, 599).status, 'normal', 'below p50 + 500 floor');
  assert.equal(evaluate(fast100, 600).status, 'slow', 'meets >= p50 + 500 floor');

  // 4) Streaming (ttft) and non-streaming (total) samples in same model history do not cross-pollinate
  const mixedHistory = [
    ...Array.from({ length: 5 }, (_, i) => ({ kind: 'ttft', ms: 200, timestamp: i })),
    { kind: 'total', ms: 4000, timestamp: 10 },
    { kind: 'total', ms: 4200, timestamp: 11 },
  ];
  assert.equal(
    evaluateLatencySample(mixedHistory, { kind: 'total', ms: 4500 }).status,
    'collecting',
    'non-streaming must not compare against 200ms TTFT baseline',
  );
  assert.equal(
    evaluateLatencySample(mixedHistory, { kind: 'ttft', ms: 250 }).status,
    'normal',
  );

  // 5) Ratio & count formatting for slow badge (4200ms vs median 1100ms, n=12 -> 3.8x)
  const twelve1100 = ms(1000, 1000, 1050, 1050, 1100, 1100, 1100, 1100, 1150, 1150, 1200, 1200);
  const slowEval = evaluate(twelve1100, 4200);
  assert.deepEqual(slowEval, {
    status: 'slow',
    medianMs: 1100,
    p95Ms: 1200,
    ratio: 3.8,
    sampleCount: 12,
  });
});

test('localStorage ring buffer caps at 50 samples per model and 20 models, and resets a single model', () => {
  const storage = createMemoryStorage();
  const keyA = buildLatencyModelKey({ runtime: 'mlx-lm', modelPath: '/models/a' });

  for (let i = 1; i <= 55; i++) {
    recordLatencySample(keyA, { kind: 'ttft', ms: 100 + i, timestamp: i }, storage);
  }
  const historyA = getModelLatencyHistory(keyA, storage);
  assert.equal(historyA.corrupted, false);
  assert.equal(historyA.samples.length, MAX_SAMPLES_PER_MODEL);
  assert.equal(historyA.samples[0].ms, 106, 'oldest 5 samples evicted');
  assert.equal(historyA.samples[49].ms, 155, 'latest sample retained');

  // Populate 24 additional models (total 25) and verify 20-model ring buffer cap
  for (let m = 1; m <= 24; m++) {
    const modelKey = buildLatencyModelKey({ runtime: 'mlx-lm', modelPath: `/models/m-${m}` });
    recordLatencySample(modelKey, { kind: 'ttft', ms: 300, timestamp: 1000 + m }, storage);
  }
  const loaded = loadLatencyStore(storage);
  assert.equal(loaded.corrupted, false);
  assert.equal(loaded.store.models.length, MAX_MODELS);
  assert.equal(
    loaded.store.models.some((entry) => entry.key === keyA),
    false,
    'oldest model evicted past 20 models',
  );
  const keptFirst = buildLatencyModelKey({ runtime: 'mlx-lm', modelPath: '/models/m-5' });
  const keptLast = buildLatencyModelKey({ runtime: 'mlx-lm', modelPath: '/models/m-24' });
  assert.equal(loaded.store.models[0].key, keptFirst);
  assert.equal(loaded.store.models[19].key, keptLast);

  // Resetting one model clears only that model
  resetModelLatencyBaseline(keptLast, storage);
  assert.equal(getModelLatencyHistory(keptLast, storage).samples.length, 0);
  assert.equal(getModelLatencyHistory(keptFirst, storage).samples.length, 1);
});

test('corrupted localStorage JSON resets cleanly and returns corrupted=true warning flag (D22)', () => {
  const corruptedPayloads = [
    '{not-valid-json',
    '',
    'null',
    '[]',
    JSON.stringify({ version: 2, models: [] }),
    JSON.stringify({ version: 1, models: 'invalid' }),
    JSON.stringify({
      version: 1,
      models: [{ key: 'mlx-lm|/m|', updatedAt: 1, samples: [{ kind: 'ttft', ms: -5, timestamp: 1 }] }],
    }),
    JSON.stringify({
      version: 1,
      models: [{ key: '', updatedAt: 1, samples: [] }],
    }),
  ];

  for (const bad of corruptedPayloads) {
    const storage = createMemoryStorage({ [LATENCY_STORAGE_KEY]: bad });
    const result = loadLatencyStore(storage);
    assert.equal(result.corrupted, true, `payload should trigger corrupted flag: ${bad}`);
    assert.deepEqual(result.store, { version: 1, models: [] });
    assert.deepEqual(JSON.parse(storage.getItem(LATENCY_STORAGE_KEY)), {
      version: 1,
      models: [],
    });
    // Subsequent load sees clean reset store
    assert.equal(loadLatencyStore(storage).corrupted, false);
  }

  // Absent key on fresh start is NOT corruption
  const freshStorage = createMemoryStorage();
  assert.equal(loadLatencyStore(freshStorage).corrupted, false);
});

const tick = () => new Promise((resolve) => setImmediate(resolve));
const sse = (delta, finish = null) =>
  `data: ${JSON.stringify({ choices: [{ delta, finish_reason: finish }] })}\n\n`;

/** Starts a request against a mocked fetch whose body/JSON the test drives by hand. */
function startRequest({ stream = true, storage = createMemoryStorage(), status = 200 } = {}) {
  const timers = createFakeTimers();
  const guard = createRequestTimeoutGuard({
    ttftTimeoutSec: 10,
    idleTimeoutSec: 6,
    totalTimeoutSec: 100,
    isStreaming: stream,
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
  });
  let body;
  let resolveJson;
  const shown = [];
  const fetchImpl = async (_url, init) => {
    assert.equal(JSON.parse(init.body).stream, stream);
    const readable = new ReadableStream({
      start(controller) {
        body = controller;
      },
    });
    const json = new Promise((resolve, reject) => {
      resolveJson = resolve;
      init.signal.addEventListener('abort', () => reject(init.signal.reason));
    });
    json.catch(() => {});
    init.signal.addEventListener('abort', () => body.error(init.signal.reason));
    return { ok: status === 200, status, body: readable, json: () => json, text: async () => 'boom' };
  };
  const result = runPlaygroundRequest({
    endpoint: 'http://127.0.0.1:8080/v1/chat/completions',
    body: { model: 'm' },
    stream,
    guard,
    modelKey: 'k',
    storage,
    fetchImpl,
    onContent: (content) => shown.push(content),
  });
  return {
    result,
    guard,
    timers,
    shown,
    storage,
    async send(text) {
      body.enqueue(new TextEncoder().encode(text));
      await tick();
    },
    end: () => body.close(),
    respond: (data) => resolveJson(data),
    stored: () => getModelLatencyHistory('k', storage).samples,
  };
}

test('reasoning-only and tool_calls deltas keep a stream alive past both timeouts', async () => {
  const req = startRequest();
  await tick();
  req.timers.advance(9000);
  await req.send(sse({ reasoning: 'thinking' }));
  for (const delta of [{ reasoning: 'more' }, { tool_calls: [{ index: 0 }] }, { reasoning: 'end' }]) {
    req.timers.advance(5000);
    await req.send(sse(delta));
  }
  assert.equal(req.guard.signal.aborted, false);
  req.timers.advance(5000);
  await req.send(sse({ content: 'answer' }, 'stop'));
  req.end();
  const outcome = await req.result;
  assert.equal(outcome.status, 'completed');
  assert.equal(outcome.content, 'answer');
  assert.equal(outcome.perf.tokens, 5);
  assert.equal(outcome.perf.latency.storedCount, 1, 'badge counts the sample just stored');
  assert.deepEqual(req.shown, ['answer']);
  assert.equal(req.stored().length, 1);
});

test('a final [DONE] line without trailing newline completes the stream', async () => {
  const req = startRequest();
  await tick();
  await req.send(`${sse({ content: 'a' })}data: [DONE]`);
  req.end();
  assert.equal((await req.result).status, 'completed');
});

test('timeouts and user cancel are distinguished and record nothing', async () => {
  const ttft = startRequest();
  await tick();
  ttft.timers.advance(10000);
  assert.deepEqual(await ttft.result, { status: 'aborted', reason: 'timeout_ttft' });

  const idle = startRequest();
  await tick();
  await idle.send(sse({ content: 'a' }));
  idle.timers.advance(6000);
  assert.deepEqual(await idle.result, { status: 'aborted', reason: 'timeout_idle' });

  const user = startRequest();
  await tick();
  await user.send(sse({ content: 'a' }));
  user.guard.abortByUser();
  assert.deepEqual(await user.result, { status: 'aborted', reason: 'user' });
  assert.equal(user.timers.pendingCount(), 0);

  for (const req of [ttft, idle, user]) assert.equal(req.stored().length, 0);
});

test('non-streaming is bounded only by its own total timeout', async () => {
  assert.equal(DEFAULT_TOTAL_TIMEOUT_SEC, 600);
  assert.equal(clampTotalTimeoutSec(''), 600);
  assert.equal(clampTotalTimeoutSec(1), 5);
  assert.equal(clampTotalTimeoutSec(99999), 3600);

  const long = startRequest({ stream: false });
  await tick();
  long.timers.advance(99999); // well past the 10s TTFT and 6s idle limits
  assert.equal(long.guard.signal.aborted, false);
  long.respond({ choices: [{ message: { content: 'done' } }] });
  assert.equal((await long.result).status, 'completed');
  assert.equal(long.stored()[0].kind, 'total');

  const hung = startRequest({ stream: false });
  await tick();
  hung.timers.advance(100000);
  assert.deepEqual(await hung.result, { status: 'aborted', reason: 'timeout_total' });
  assert.equal(hung.stored().length, 0);
});

test('truncated streams and HTTP or network errors record nothing', async () => {
  const cut = startRequest();
  await tick();
  await cut.send(sse({ content: 'partial' }));
  cut.end();
  const truncated = await cut.result;
  assert.equal(truncated.status, 'truncated');
  assert.equal(truncated.content, 'partial');
  assert.equal(cut.stored().length, 0);

  const http = startRequest({ status: 500 });
  assert.deepEqual(await http.result, { status: 'http_error', httpStatus: 500, body: 'boom' });
  assert.equal(http.stored().length, 0);

  const storage = createMemoryStorage();
  const guard = createRequestTimeoutGuard({ isStreaming: true });
  const failed = await runPlaygroundRequest({
    endpoint: 'x',
    body: {},
    stream: true,
    guard,
    modelKey: 'k',
    storage,
    fetchImpl: async () => {
      throw new TypeError('network down');
    },
  });
  guard.dispose();
  assert.equal(failed.status, 'failed');
  assert.equal(getModelLatencyHistory('k', storage).samples.length, 0);
  assert.equal(DEFAULT_TTFT_TIMEOUT_SEC, 60);
  assert.equal(DEFAULT_IDLE_TIMEOUT_SEC, 30);
});

test('storage write failures are reported, not presented as success', async () => {
  const storage = createMemoryStorage();
  storage.setItem = () => {
    throw new Error('quota');
  };
  const req = startRequest({ storage });
  await tick();
  await req.send(sse({ content: 'a' }, 'stop'));
  req.end();
  const outcome = await req.result;
  assert.equal(outcome.saveFailed, true);
  assert.equal(outcome.perf.latency.storedCount, 0);
  assert.equal(resetModelLatencyBaseline('k', storage).saved, false);
});

test('every chat.* translation key exists in ko and en with matching placeholders and no leaked spec IDs', () => {
  const keysOf = (lang) =>
    Object.keys(translations[lang])
      .filter((k) => k.startsWith('chat.'))
      .sort();
  const koKeys = keysOf('ko');
  const enKeys = keysOf('en');
  assert.ok(koKeys.length > 0);
  assert.deepEqual(koKeys, enKeys);

  const params = (text) => [...text.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();
  for (const key of koKeys) {
    for (const lang of ['ko', 'en']) {
      const val = translations[lang][key];
      assert.ok(val?.trim(), `${lang} ${key} is empty`);
      assert.doesNotMatch(val, /\bD\d{1,2}\b/, `${lang} ${key} leaks internal decision ID`);
    }
    assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
  }

  const referenced = new Set(
    [...playgroundSource.matchAll(/'(chat\.[\w.]+)'/g)].map((m) => m[1]),
  );
  assert.ok(referenced.size > 0);
  for (const key of referenced) {
    assert.ok(translations.ko[key], `ko missing ${key}`);
    assert.ok(translations.en[key], `en missing ${key}`);
  }
  // DESIGN.md rule: no raw hex colors in component source
  assert.doesNotMatch(playgroundSource, /#[0-9a-fA-F]{3,8}\b/);
});

test('ModelChatPerfBar and ModelChatPlayground render slow, collecting, and non-streaming states in ko and en', () => {
  // 1) Slow streaming badge: TTFT 4,200ms · 3.8× median 1,100ms, n=12 + reset button + Playground-only tooltip
  const slowStreamingPerf = {
    ttftMs: 4200,
    totalMs: 6100,
    tokens: 96,
    tokensPerSec: 50.5,
    exactTokens: true,
    serverTps: true,
    latency: {
      modelKey: 'mlx-lm|/models/qwen|',
      kind: 'ttft',
      metricMs: 4200,
      evaluation: {
        status: 'slow',
        medianMs: 1100,
        p95Ms: 1300,
        ratio: 3.8,
        sampleCount: 12,
      },
    },
  };

  const enSlowHtml = renderWithLang(
    React.createElement(ModelChatPerfBar, {
      perf: slowStreamingPerf,
      onResetBaseline() {},
    }),
    'en',
  );
  assert.ok(enSlowHtml.includes('data-latency-status="slow"'));
  assert.ok(enSlowHtml.includes('TTFT 4,200ms · 3.8× median 1,100ms, n=12'));
  assert.ok(enSlowHtml.includes('Reset baseline'));
  assert.ok(enSlowHtml.includes('Measures Playground requests only'));
  assert.ok(enSlowHtml.includes('text-warning'), 'uses DESIGN.md warning token');
  assert.ok(!enSlowHtml.includes('chat.'));

  const koSlowHtml = renderWithLang(
    React.createElement(ModelChatPerfBar, {
      perf: slowStreamingPerf,
      onResetBaseline() {},
    }),
    'ko',
  );
  assert.ok(koSlowHtml.includes('data-latency-status="slow"'));
  assert.ok(koSlowHtml.includes('TTFT 4,200ms'));
  assert.ok(koSlowHtml.includes('1,100ms'));
  assert.ok(koSlowHtml.includes('3.8×'));
  assert.ok(koSlowHtml.includes('n=12'));
  assert.ok(koSlowHtml.includes('기준선 초기화'));
  assert.ok(koSlowHtml.includes('Playground 요청만 측정(외부/파드 트래픽 제외)'));
  assert.ok(!koSlowHtml.includes('chat.'));

  // 2) Collecting state (n < 5) does not render slow badge
  const collectingPerf = {
    ttftMs: 5200,
    tokens: 10,
    tokensPerSec: 12,
    exactTokens: false,
    serverTps: false,
    latency: {
      modelKey: 'mlx-lm|/models/qwen|',
      kind: 'ttft',
      metricMs: 5200,
      storedCount: 4,
      evaluation: {
        status: 'collecting',
        medianMs: 900,
        p95Ms: 950,
        ratio: 5.8,
        sampleCount: 3,
      },
    },
  };
  for (const lang of ['ko', 'en']) {
    const html = renderWithLang(
      React.createElement(ModelChatPerfBar, { perf: collectingPerf }),
      lang,
    );
    assert.ok(html.includes('data-latency-status="collecting"'));
    assert.ok(!html.includes('data-latency-status="slow"'));
    assert.ok(html.includes('4/5'), 'shows the stored count, not the prior count');
  }

  // 3) Non-streaming totalMs renders without fabricating TTFT or 0 tok/s
  const nonStreamingPerf = {
    totalMs: 1850,
    tokens: 64,
    exactTokens: true,
    latency: {
      modelKey: 'mlx-lm|/models/qwen|',
      kind: 'total',
      metricMs: 1850,
      evaluation: {
        status: 'normal',
        medianMs: 1700,
        p95Ms: 1950,
        ratio: 1.1,
        sampleCount: 7,
      },
    },
  };
  const koNonStreamHtml = renderWithLang(
    React.createElement(ModelChatPerfBar, { perf: nonStreamingPerf }),
    'ko',
  );
  assert.ok(koNonStreamHtml.includes('응답 1,850ms'));
  assert.ok(!koNonStreamHtml.includes('TTFT'), 'non-streaming must not fabricate TTFT');
  assert.ok(!koNonStreamHtml.includes('tok/s'), 'non-streaming must not fabricate 0 tok/s');
  assert.ok(koNonStreamHtml.includes('data-latency-status="normal"'));

  // 4) Full ModelChatPlayground SSR render (default + open settings drawer) works in ko and en
  for (const lang of ['ko', 'en']) {
    const html = renderWithLang(
      React.createElement(ModelChatPlayground, {
        port: 8080,
        modelPath: '/models/qwen',
        adapterPath: null,
        runtime: 'mlx-lm',
      }),
      lang,
    );
    assert.ok(html.includes(translations[lang]['chat.emptyTitle']));
    assert.ok(!html.includes('chat.'));

    const settingsHtml = renderWithLang(
      React.createElement(ModelChatPlayground, {
        port: 8080,
        modelPath: '/models/qwen',
        adapterPath: null,
        runtime: 'mlx-lm',
        initialShowSettings: true,
      }),
      lang,
    );
    assert.ok(settingsHtml.includes(translations[lang]['chat.timeout.ttftLabel']));
    assert.ok(settingsHtml.includes(translations[lang]['chat.timeout.idleLabel']));
    assert.ok(settingsHtml.includes(translations[lang]['chat.timeout.totalLabel']));
    assert.ok(settingsHtml.includes('min="5"'));
    assert.ok(settingsHtml.includes('max="600"'));
    assert.ok(settingsHtml.includes('max="300"'));
    assert.ok(settingsHtml.includes('value="60"'));
    assert.ok(settingsHtml.includes('value="30"'));
    assert.ok(!settingsHtml.includes('chat.'));
  }
});
