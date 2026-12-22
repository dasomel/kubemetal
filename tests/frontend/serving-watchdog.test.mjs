// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
registerHooks({ resolve(specifier, context, next) {
  if (specifier.startsWith('.') && context.parentURL?.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, context.parentURL);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const {
  MlxServingWatchdogNoticeView,
  observeServingWatchdog,
} = await import(new URL('components/mlx/MlxServingWatchdogNotice.js', output));
const { GuardrailEventHistoryView } = await import(new URL('components/mlx/GuardrailEventHistory.js', output));
const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');
const tick = () => new Promise((resolve) => setImmediate(resolve));

function makeT(language) {
  return (key, params = {}) => Object.entries(params).reduce(
    (value, [name, replacement]) => value.replace(`{${name}}`, String(replacement)),
    translations[language][key] ?? key,
  );
}

function renderNotice(props, language) {
  return renderToStaticMarkup(
    React.createElement(
      I18nContext.Provider,
      { value: { language, t: makeT(language), setLanguage() {} } },
      React.createElement(MlxServingWatchdogNoticeView, props),
    ),
  );
}

function renderHistory(events, language) {
  const state = { events, loading: false, loadError: null, subscriptionError: null };
  return renderToStaticMarkup(
    React.createElement(
      I18nContext.Provider,
      { value: { language, t: makeT(language), setLanguage() {} } },
      React.createElement(GuardrailEventHistoryView, { state, onRefresh() {} }),
    ),
  );
}

const stalledStatus = {
  state: 'unresponsive',
  pid: 4321,
  port: 8080,
  consecutive_failures: 3,
  last_checked_at: '2026-12-22T01:02:03Z',
  last_ok_at: '2026-12-22T01:01:00Z',
  last_error: 'unreachable',
};

test('unresponsive watchdog banner renders in ko and en with D22 external-traffic caveat and stop action', () => {
  for (const language of ['ko', 'en']) {
    const html = renderNotice(
      { status: stalledStatus, servingPid: 4321, stopping: false, onStopServing() {} },
      language,
    );
    assert.ok(html.includes('data-serving-watchdog="unresponsive"'), `${language} marker`);
    assert.ok(html.includes('role="alert"'), `${language} role`);
    assert.ok(html.includes('4321'), `${language} pid`);
    assert.ok(html.includes('8080'), `${language} port`);
    assert.ok(html.includes('3'), `${language} consecutive failures`);
    assert.ok(html.includes('2026-12-22T01:02:03Z'), `${language} last_checked_at`);
    assert.ok(html.includes('2026-12-22T01:01:00Z'), `${language} last_ok_at`);
    assert.ok(html.includes('text-warning'), `${language} warning token`);
    assert.ok(html.includes('bg-dangerStrong'), `${language} danger button token`);
    assert.ok(!html.includes('mlx.watchdog.'), `${language} raw key leaked`);
    if (language === 'ko') {
      assert.ok(html.includes('외부·파드 트래픽은 앱에서 관측할 수 없습니다'), 'ko unobserved traffic caveat');
      assert.ok(html.includes('자동으로 중지하거나 재시작하지 않습니다'), 'ko notify-only guarantee');
      assert.ok(html.includes('서빙 중지'), 'ko stop button');
    } else {
      assert.ok(html.includes('external/pod traffic is not observed by the app'), 'en unobserved traffic caveat');
      assert.ok(html.includes('does not stop or restart it automatically'), 'en notify-only guarantee');
      assert.ok(html.includes('Stop Serving'), 'en stop button');
    }
  }
});

test('non-unresponsive states and mismatched or stopped servingPid render nothing', () => {
  for (const state of ['idle', 'starting', 'healthy']) {
    const html = renderNotice(
      { status: { ...stalledStatus, state }, servingPid: 4321, onStopServing() {} },
      'en',
    );
    assert.equal(html, '', `state=${state} should not render`);
  }
  assert.equal(renderNotice({ status: null, servingPid: 4321 }, 'en'), '');
  assert.equal(renderNotice({ status: stalledStatus, servingPid: null }, 'en'), '');
  assert.equal(renderNotice({ status: stalledStatus, servingPid: 9999 }, 'en'), '');
});

test('observeServingWatchdog subscribes before load, prefers live events over stale snapshot, and fences disposal', async () => {
  let resolveSub;
  let resolveLoad;
  const subPromise = new Promise((r) => { resolveSub = r; });
  const loadPromise = new Promise((r) => { resolveLoad = r; });
  let receive;
  let unsubscribed = 0;
  let loads = 0;
  const published = [];

  const dispose = observeServingWatchdog(
    {
      subscribe: (cb) => { receive = cb; return subPromise; },
      load: () => { loads++; return loadPromise; },
    },
    (s) => published.push(s),
  );

  assert.equal(loads, 0, 'load must wait until subscribe settles');
  resolveSub(() => { unsubscribed++; });
  await tick();
  assert.equal(loads, 1);

  // Live event arrives while snapshot is still in flight; stale snapshot must not overwrite it.
  receive(stalledStatus);
  resolveLoad({ ...stalledStatus, state: 'healthy', consecutive_failures: 0 });
  await tick();
  assert.deepEqual(published, [stalledStatus]);

  dispose();
  assert.equal(unsubscribed, 1);
  receive({ ...stalledStatus, state: 'idle' });
  assert.equal(published.length, 1, 'disposed observer ignores late events');
});

test('observeServingWatchdog publishes snapshot when no live event arrived and surfaces errors', async () => {
  const published = [];
  const errors = [];
  const dispose = observeServingWatchdog(
    {
      subscribe: async () => () => {},
      load: async () => stalledStatus,
    },
    (s) => published.push(s),
    (e) => errors.push(e),
  );
  await tick();
  await tick();
  assert.deepEqual(published, [stalledStatus]);
  assert.equal(errors.length, 0);
  dispose();

  const failingErrors = [];
  const disposeFail = observeServingWatchdog(
    {
      subscribe: async () => { throw new Error('listen failed'); },
      load: async () => { throw new Error('load failed'); },
    },
    () => {},
    (e) => failingErrors.push(String(e)),
  );
  await tick();
  await tick();
  assert.equal(failingErrors.length, 2);
  disposeFail();
});

test('mlx.watchdog keys match between ko and en with identical placeholders', () => {
  const koKeys = Object.keys(translations.ko).filter((k) => k.startsWith('mlx.watchdog.')).sort();
  const enKeys = Object.keys(translations.en).filter((k) => k.startsWith('mlx.watchdog.')).sort();
  assert.deepEqual(koKeys, enKeys);
  assert.ok(koKeys.length > 0);
  const placeholders = (str) => [...str.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();
  for (const key of koKeys) {
    assert.deepEqual(placeholders(translations.ko[key]), placeholders(translations.en[key]), key);
  }
  const notice = read('src/components/mlx/MlxServingWatchdogNotice.tsx');
  for (const match of notice.matchAll(/'(mlx\.watchdog\.[\w.]+)'/g)) {
    assert.ok(translations.ko[match[1]], `missing ko ${match[1]}`);
    assert.ok(translations.en[match[1]], `missing en ${match[1]}`);
  }
});

test('GuardrailEventHistory renders translated labels for serving_unresponsive and serving_recovered', () => {
  const reasons = {
    serving_unresponsive: 'servingUnresponsive',
    serving_recovered: 'servingRecovered',
  };
  for (const language of ['ko', 'en']) {
    const labels = new Set();
    for (const [reason, key] of Object.entries(reasons)) {
      const label = translations[language][`mlx.guardrail.history.${key}`];
      assert.ok(label, `${language} label for ${reason}`);
      labels.add(label);
      const html = renderHistory(
        [{
          correlation_id: `gr-2000-${reason}`,
          timestamp: '2026-12-22T01:02:03Z',
          action: 'reconcile',
          reason,
          pid: 4321,
          details: 'port=8080, consecutive_failures=3, probe_result=unreachable',
        }],
        language,
      );
      assert.ok(html.includes(label), `${language} rendered label for ${reason}`);
      assert.ok(!html.includes(`>${reason}<`) && !html.includes(`: ${reason}<`), `${language} raw reason ${reason} leaked`);
      assert.ok(html.includes('port=8080, consecutive_failures=3, probe_result=unreachable'));
    }
    assert.equal(labels.size, 2, 'unresponsive and recovered labels must differ');
  }
});

test('MlxStudio mounts MlxServingWatchdogNotice and wires the backend event and IPC names', () => {
  const studio = read('src/components/mlx/MlxStudio.tsx');
  assert.ok(studio.includes('<MlxServingWatchdogNotice'), 'MlxStudio must mount MlxServingWatchdogNotice');
  const rust = read('src-tauri/src/services/mlx_lifecycle/serving_watchdog.rs');
  const notice = read('src/components/mlx/MlxServingWatchdogNotice.tsx');
  assert.ok(rust.includes('pub const SERVING_WATCHDOG_EVENT: &str = "mlx-serving-watchdog";'));
  assert.ok(notice.includes("listen<ServingWatchdogStatus>('mlx-serving-watchdog'"));
  assert.ok(rust.includes('pub async fn get_serving_watchdog_status('));
  assert.ok(notice.includes("invoke<ServingWatchdogStatus>('get_serving_watchdog_status')"));
});
