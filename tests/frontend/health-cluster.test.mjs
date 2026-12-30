// Run: make test-frontend (or pnpm test:frontend).
// #419: what the health summary panel makes of the shared cluster read.
import assert from 'node:assert/strict';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
// The panel's state is the test's, its effects are run by hand and its ref is kept.
const reactUrl = import.meta.resolve('react');
const panelReact = `export { default } from '${reactUrl}';
  export const useState = (initial) =>
    [typeof initial === 'object' ? globalThis.state : initial, () => {}];
  export const useRef = (initial) => (globalThis.ref ??= { current: initial });
  export const useCallback = (fn) => fn;
  export const useEffect = (effect) => { globalThis.effects.push(effect); };`;
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier === 'react' && parent.endsWith('/HealthSummaryPanel.js')) return data(panelReact);
    if (specifier.endsWith('/useColima')) {
      return data('export const useColima = () => globalThis.cluster;');
    }
    if (specifier === '@tauri-apps/api/core') {
      return data('export const invoke = (...args) => globalThis.invoke(...args);');
    }
    if (specifier.startsWith('.')) {
      const candidate = new URL(`${specifier}.js`, parent);
      if (existsSync(candidate)) return next(candidate.href, context);
    }
  }
  return next(specifier, context);
} });

const { HealthSummaryPanel } =
  await import(new URL('components/dashboard/HealthSummaryPanel.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));
const { errorText } = await import(new URL('lib/forwardRefusal.js', output));

const word = (key) => translations.en[key];
const render = (cluster) => {
  Object.assign(globalThis, { cluster, effects: [] });
  const t = (key, params = {}) => Object.entries(params)
    .reduce((s, [k, v]) => s.replace(`{${k}}`, v), translations.en[key] ?? key);
  return renderToStaticMarkup(React.createElement(I18nContext.Provider,
    { value: { t, language: 'en' } }, React.createElement(HealthSummaryPanel)));
};
const up = { is_running: true, kubernetes_active: true, mlflow_ready: false,
  seaweedfs_ready: false, artifact_store_wired: true, stack_provisioned: true };
const health = { status: 'ready', cause_code: null, cause_detail: null };
const summary = { correlation_id: 'x', colima: null, colima_error: null, guardrails: null,
  guardrails_error: null, kagent: null, kagent_error: null, deploy_target: null,
  deploy_target_error: null, overall: 'healthy', overall_detail: health,
  components: { colima: health, guardrails: health, kagent: health } };

test('the panel names a change that was observed, or only asked for', () => {
  globalThis.ref = null;
  globalThis.state = { summary, error: null, fetchedAt: null, loading: false, stale: false,
    outdated: false };
  const starting = word('cluster.changing.start_cluster');
  assert.ok(!render({ status: up }).includes(starting));
  assert.ok(render({ status: { ...up, vm_change_running: 'start_cluster' } }).includes(starting));
  assert.ok(render({ status: up, requested: 'start_cluster' }).includes(starting));
});

test('the panel reads again for what changed, and only for that', async () => {
  globalThis.ref = null;
  globalThis.state = { summary: null, error: null, fetchedAt: null, loading: false,
    stale: false, outdated: false };
  let reads = 0;
  globalThis.invoke = async () => { reads += 1; return summary; };
  const flush = () => new Promise((resolve) => setImmediate(resolve));
  render({ status: up });
  const cleanups = globalThis.effects.map((effect) => effect());
  await flush();
  const after = async (cluster) => {
    render(cluster);
    globalThis.effects[1]();
    await flush();
    return reads;
  };
  assert.equal(reads, 1);
  // Not read: nothing is known to have changed.
  assert.equal(await after({ status: null }), 1);
  assert.equal(await after({ status: up, stackOutdated: true }), 1);
  assert.equal(await after({ status: up }), 1);
  // Readiness that leaves the stack's state as it was.
  assert.equal(await after({ status: { ...up, mlflow_ready: true } }), 2);
  // A change under way, and its end where it began.
  assert.equal(await after({ status: { ...up, mlflow_ready: true }, requested: 'stop_cluster' }), 2);
  assert.equal(await after({ status: { ...up, mlflow_ready: true } }), 3);
  cleanups.forEach((cleanup) => cleanup?.());
});

test('a held record lock is said in both languages', () => {
  for (const language of ['ko', 'en']) {
    const t = (key, params) => translations[language][key].replace('{path}', params.path);
    const text = errorText('colima_record_busy:/x/colima.json', t);
    assert.ok(text.includes('/x/colima.json') && !text.includes('colima_record_busy'), text);
  }
});

// #419: times follow the app's language, not the system's.
test('no date is written in the system language', () => {
  const src = new URL('../../src/', import.meta.url);
  for (const path of readdirSync(src, { recursive: true }).filter((p) => /\.tsx?$/.test(p))) {
    const text = readFileSync(new URL(path, src), 'utf8');
    assert.doesNotMatch(text, /\.toLocale(?:Date|Time)String\(\s*\)/, path);
    assert.doesNotMatch(text, /new Date\([^;]*\.toLocaleString\(\s*\)/, path);
  }
});
