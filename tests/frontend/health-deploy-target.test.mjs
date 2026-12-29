// Run: make test-frontend (or pnpm test:frontend). Issue #379.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { createRequire, registerHooks } from 'node:module';
import { afterEach, beforeEach, test } from 'node:test';
import { pathToFileURL } from 'node:url';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

// The real panel and the real save: only IPC, the dialog, and the two panel hooks a static
// render cannot drive are stood in. useEffect is recorded so a test can mount and unmount,
// and useState reports what the panel publishes.
const reactUrl = pathToFileURL(createRequire(import.meta.url).resolve('react')).href;
const stubs = {
  core: 'export const invoke = (...args) => globalThis.invoke(...args);',
  dialog: 'export const message = async () => {};',
  react: `import React from '${reactUrl}';
    export default React;
    export const useCallback = React.useCallback;
    // The panel's one ref, kept from render to render as React would keep it.
    export const useRef = (initial) => (globalThis.ref ??= { current: initial });
    export const useEffect = (effect) => { globalThis.effects.push(effect); };
    export const useState = (initial) => {
      const [value, set] = React.useState(initial);
      return [value, (next) => { globalThis.published.push(next); set(next); }];
    };`,
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  const stub = specifier === '@tauri-apps/api/core' ? 'core'
    : specifier === '../lib/dialog' ? 'dialog'
    : specifier === 'react' && parent.endsWith('/HealthSummaryPanel.js') ? 'react' : null;
  if (stub) return { url: `data:text/javascript,${encodeURIComponent(stubs[stub])}`, shortCircuit: true };
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { HealthSummaryPanel, HealthSummaryView } =
  await import(new URL('components/dashboard/HealthSummaryPanel.js', output));
const { useColima } = await import(new URL('hooks/useColima.js', output));
const { useDeployTarget } = await import(new URL('hooks/useDeployTarget.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));

const tick = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};

const health = (status, cause_code = null, cause_detail = null) => ({ status, cause_code, cause_detail });
const summary = (id, patch = {}) => ({
  correlation_id: id,
  colima: null, colima_error: null, guardrails: null, guardrails_error: null,
  kagent: null, kagent_error: null, deploy_target: null, deploy_target_error: null,
  overall: 'healthy', overall_detail: health('ready'),
  ...patch,
  components: {
    colima: health('ready'), guardrails: health('ready'), kagent: health('ready'),
    deploy_target: null, ...patch.components,
  },
});

let requests;
let saveFails;
beforeEach(() => {
  requests = [];
  saveFails = false;
  globalThis.effects = [];
  globalThis.published = [];
  globalThis.ref = null;
  globalThis.invoke = async (command, args) => {
    if (command === 'get_system_health_summary') {
      const request = deferred();
      requests.push(request);
      return request.promise;
    }
    // #419: a saved target reads the cluster again, for every view.
    if (command === 'get_cluster_status') return { is_running: false };
    assert.equal(command, 'save_deploy_target');
    if (saveFails) throw new Error('write failed');
    return args.target;
  };
});

const wrap = (element, language = 'en') => {
  const t = key => translations[language][key] ?? key;
  return renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { t, language } }, element));
};
const view = (state, language) =>
  wrap(React.createElement(HealthSummaryView, { state, onRefresh() {} }), language);

// A test that fails half way must not leave its panel listening during the next one.
let mounted = [];
afterEach(() => mounted.splice(0).forEach(unmount => unmount()));

function mountPanel() {
  wrap(React.createElement(HealthSummaryPanel));
  const cleanups = globalThis.effects.map(effect => effect());
  const unmount = () => cleanups.forEach(cleanup => cleanup?.());
  mounted.push(unmount);
  return unmount;
}

async function saveTarget() {
  let save;
  wrap(React.createElement(() => {
    const deploy = useDeployTarget();
    if (!deploy.target) deploy.selectContext('external');
    else save = deploy.save;
    return null;
  }));
  await save();
}

const latest = () => globalThis.published.at(-1);

test('saving a target fetches the summary again and the old verdict is not current meanwhile', async () => {
  mountPanel();
  requests[0].resolve(summary('before'));
  await tick();

  await saveTarget();
  assert.equal(requests.length, 2);
  assert.equal(latest().loading, true);
  assert.equal(latest().stale, true);
  assert.equal(latest().error, null);
  for (const lang of ['ko', 'en']) {
    const html = view(latest(), lang);
    assert.ok(html.includes(translations[lang]['health.currentUnavailable']));
    assert.ok(!html.includes(translations[lang]['health.state.ready']));
    assert.ok(!html.includes('bg-success'));
    assert.ok(!html.includes('role="alert"'), 'nothing failed');
  }

  requests[1].resolve(summary('after'));
  await tick();
  assert.equal(latest().stale, false);
  assert.equal(latest().summary.correlation_id, 'after');
});

test('a reply to a request sent before the save does not win', async () => {
  mountPanel();
  await saveTarget();
  assert.equal(requests.length, 2);
  requests[1].resolve(summary('after'));
  await tick();
  requests[0].resolve(summary('before'));
  await tick();
  assert.equal(latest().summary.correlation_id, 'after');
  assert.equal(latest().stale, false);
});

test('the old verdict stays outdated when the fetch after a save fails', async () => {
  mountPanel();
  requests[0].resolve(summary('before'));
  await tick();
  await saveTarget();
  requests[1].reject(new Error('probe failed'));
  await tick();
  assert.equal(latest().stale, true);
  assert.equal(latest().error, 'Error: probe failed');
});

test('an old failed card drops its cause and danger colour while the new target is fetched', async () => {
  mountPanel();
  const failed = health('failed', 'probe_failed');
  requests[0].resolve(summary('before', {
    deploy_target: { context: 'gone', integration_level: 'agent-only', kagent: null, kagent_error: 'old error' },
    overall_detail: failed,
    components: { deploy_target: failed },
  }));
  await tick();
  await saveTarget();
  for (const lang of ['ko', 'en']) {
    const html = view(latest(), lang);
    assert.ok(!html.includes(translations[lang]['health.cause.probe_failed']));
    assert.ok(!html.includes('text-danger'));
    assert.ok(html.includes('old error'), 'the labelled previous snapshot keeps its raw error');
  }
});

// #419: after a deploy the summary still said "not deployed" until it was refreshed by hand.
test('a stack that changed since the summary was taken is read again', async () => {
  let cluster;
  const answer = globalThis.invoke;
  globalThis.invoke = async (command, args) =>
    (command === 'get_cluster_status' ? cluster : answer(command, args));
  let refresh;
  wrap(React.createElement(() => { ({ refresh } = useColima()); return null; }));
  const read = async (patch) => {
    cluster = { is_running: true, kubernetes_active: true, stack_provisioned: false, ...patch };
    await refresh();
  };
  await read({});
  mountPanel();
  requests[0].resolve(summary('before'));
  await tick();
  await read({ stack_provisioned: true });
  globalThis.effects = [];
  wrap(React.createElement(HealthSummaryPanel));
  globalThis.effects[1]();
  assert.equal(requests.length, 2);
  assert.equal(latest().stale, true);
});

test('a failed save fetches nothing', async () => {
  mountPanel();
  saveFails = true;
  await saveTarget();
  assert.equal(requests.length, 1);
});

test('an unmounted panel no longer listens for saves', async () => {
  mountPanel()();
  await saveTarget();
  assert.equal(requests.length, 1);
});

test('a missing context names the action in both languages', () => {
  const failed = health('failed', 'target_context_missing', 'raw kubectl error');
  const state = {
    summary: summary('s', {
      deploy_target: { context: 'gone', integration_level: 'agent-only', kagent: null, kagent_error: 'raw kubectl error' },
      overall_detail: failed,
      components: { deploy_target: failed },
    }),
    error: null, fetchedAt: null, loading: false, stale: false,
  };
  for (const [lang, action] of [['ko', '배포 대상 카드에서 대상을 다시 선택'], ['en', 'choose the target again in the deploy target card']]) {
    const html = view(state, lang);
    assert.ok(html.includes(action), lang);
    assert.ok(html.includes('raw kubectl error'));
  }
});
