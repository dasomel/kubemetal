// Run: make test-frontend (or pnpm test:frontend). Issue #394.
// The real forward and service-access hooks with a stand-in backend. A static render runs no
// effects, so a render here is what a view shows the moment it is mounted again.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const nothing = (name) => `export const ${name} = () => null;`;
const stubs = {
  useColima: `export const useColima = () => ({ status: { is_running: globalThis.clusterRunning,
    kubernetes_active: globalThis.clusterRunning }, loading: false, refresh: async () => {},
    startPortForward: async () => {}, stopPortForward: async () => {} });`,
  useDeployTarget: `export const useDeployTarget = () => ({ target: null, managedContext: 'c',
    isColima: true }); export const useExternalTarget = () => false;
    export const onDeployTargetSaved = (fn) => { globalThis.saved.add(fn); return () => {}; };`,
  useHostPorts: `export const useHostPorts = () => ({ ports: {}, refresh: async () => {} });`,
  usePrefect: `export const usePrefect = () => ({ status: null });`,
  useMlx: `export const useMlx = () => ({ mlxStatus: null });`,
  useMetrics: `export const useMetrics = () => ({ total_memory_gb: 128, used_memory_gb: 128,
    memory_usage_percentage: 100, cpu_usage_percentage: 100 });`,
  kagentDiagnosticsStore: `export const useKagentDiagnosticsSnapshot = () => null;`,
  Sidebar: `export const Sidebar = ({ badges }) => JSON.stringify(badges);`,
  Header: nothing('Header'),
  ErrorBoundary: `export const ErrorBoundary = ({ children }) => children;`,
  i18nContext: `export const useTranslation = () => ({ t: (key, params = {}) =>
    Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', v),
      globalThis.words[globalThis.language][key] ?? key) });`,
};
const appOnly = Object.fromEntries(['MetricsPanel', 'ClusterControl', 'HealthSummaryPanel',
  'DeployTargetCard', 'StatusSummaryStrip', 'ModelHub', 'MlxStudio', 'PipelineView', 'DataView',
  'AccessConsole', 'KagentOpsView', 'AirgapManagerView'].map((name) => [name, nothing(name)]));
const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier === 'react' && parent.endsWith('/App.js')) {
      return data(`export default {};
        export const useState = (v) => [v === false ? true : v, () => {}];
        export const useEffect = (effect, deps) => { globalThis.effects.push([effect, deps]); };`);
    }
    // The shared reads run for real; only what React would do with them is stood in for.
    if (specifier === 'react' && /\/(hooks\/use(Forwards|ServiceAccess)|lib\/sharedRead)\.js$/.test(parent)) {
      return data(`export const useSyncExternalStore = (subscribe, get) => get();
        export const useCallback = (fn) => fn;
        export const useEffect = (effect) => { globalThis.effects.push([effect]); };`);
    }
    if (specifier === '@tauri-apps/api/core') {
      return data('export const invoke = (name) => globalThis.backend(name);');
    }
    const name = specifier.split('/').pop();
    if (parent.endsWith('/App.js') && appOnly[name]) return data(appOnly[name]);
    if (stubs[name]) return data(stubs[name]);
    if (specifier.startsWith('.')) {
      const candidate = new URL(`${specifier}.js`, parent);
      if (existsSync(candidate)) return next(candidate.href, context);
    }
  }
  return next(specifier, context);
} });

const load = async (path) => import(new URL(path, output));
const { translations } = await load('i18n/translations.js');
globalThis.words = translations;
globalThis.saved = new Set();
const { ProvisionPanel } = await load('components/services/ProvisionPanel.js');
const { MetricsPanel } = await load('components/dashboard/MetricsPanel.js');
const { App } = await load('App.js');
const hooks = await load('hooks/useForwards.js');
const accessHooks = await load('hooks/useServiceAccess.js');

const KEYS = ['mlflow', 'seaweedfs-s3', 'seaweedfs-filer', 'prefect', 'kagent-ui'];
const forwards = (count, state = 'saved', tracked = true) => KEYS.slice(0, count).map((service) =>
  ({ service, state, tracked, target: state === 'other_target' ? 'old' : null, port: 7000 }));
const NAMES = ['MLflow', 'SeaweedFS S3 API', 'SeaweedFS Filer UI', 'Model Serving'];
const services = (health) => NAMES.map((service) =>
  ({ service, health, url: '', credential_hint: null, credentials: [] }));

const settle = () => new Promise((resolve) => setImmediate(resolve));
/** A backend that answers at once. An Error stands for a failed command. */
function answer(found, health = 'ok') {
  globalThis.calls = [];
  globalThis.backend = async (name) => {
    globalThis.calls.push(name);
    const value = name === 'get_forwards' ? found : services(health);
    if (value instanceof Error) throw value;
    return value;
  };
}
async function changed(found, health) {
  answer(found, health);
  hooks.forwardsChanged();
  await settle();
}
function render(Component, language = 'en', clusterRunning = true) {
  Object.assign(globalThis, { language, clusterRunning, effects: [] });
  return renderToStaticMarkup(React.createElement(Component));
}
const escape = (s) => renderToStaticMarkup(React.createElement('i', null, s)).slice(3, -4);
/** The text of the button that starts forwarding, and of the footer. */
const button = (html) => html.match(/<button[^>]*>(?:(?!<\/button>).)*?lucide-radio(?:(?!<\/button>).)*?<span>([^<]*)<\/span><\/button>/)[1];
const footer = (html) => html.match(/<div class="text-label text-inkFaint">([^<]*)<\/div>/)[1];
const badge = (html) => JSON.parse(html.match(/\{[^<]*\}|\{\}/)[0].replaceAll('&quot;', '"')).access?.value;
const stopDisabled = (html, language) => {
  const end = html.indexOf(escape(translations[language]['provision.stopForwardingBtn']));
  return html.slice(html.lastIndexOf('<button', end), end).includes('disabled=""');
};

const TABLE = [
  // [name, what get_forwards says, button, footer] in [ko, en]
  ['none', [], ['포트포워딩 시작', 'Start Port Forwarding'],
    ['포트포워딩 없음', 'No port-forwarding']],
  ['all to the saved target', forwards(5), ['포워딩 활성 (5/5)', 'Forwarding Active (5/5)'],
    ['포트포워딩 활성', 'Port-forwarding active']],
  ['all untracked, saved target', forwards(5, 'saved', false),
    ['포워딩 활성 (5/5)', 'Forwarding Active (5/5)'],
    ['포트포워딩 활성', 'Port-forwarding active']],
  ['some', [...forwards(3), ...forwards(5, 'other_target').slice(3)],
    ['포워딩 일부 활성 (3/5)', 'Forwarding Partial (3/5)'],
    ['포트포워딩 일부 활성 (3/5)', 'Port-forwarding partial (3/5)']],
  ['another target', forwards(5, 'other_target'), ['포트포워딩 시작', 'Start Port Forwarding'],
    ['저장된 대상으로 가는 포트포워딩 없음', 'No port-forwarding to the saved target']],
  ['unknown target', forwards(5, 'unknown', false), ['포트포워딩 시작', 'Start Port Forwarding'],
    ['포트포워딩 미확인', 'Port-forwarding unconfirmed']],
  ['read failed', new Error('ps failed'),
    ['포트포워딩 시작 (상태 확인 불가)', 'Start Port Forwarding (state unknown)'],
    ['포트포워딩 미확인', 'Port-forwarding unconfirmed']],
];

test('the button and the footer say what the backend says, in a view mounted again', async () => {
  for (const [name, found, buttons, footers] of TABLE) {
    await changed(found);
    for (const [index, language] of ['ko', 'en'].entries()) {
      assert.equal(button(render(ProvisionPanel, language)), escape(buttons[index]), name);
      assert.equal(footer(render(App, language)), escape(footers[index]), name);
    }
  }
});

test('the badge follows start and stop without a saved target', async () => {
  await changed([], 'unreachable');
  assert.equal(badge(render(App)), 4);
  await changed(forwards(5), 'ok');
  assert.equal(badge(render(App)), undefined);
  await changed([], 'unreachable');
  assert.equal(badge(render(App)), 4);
});

test('a failed read is not counted from the answer before it', async () => {
  await changed([], 'unreachable');
  await changed(new Error('ps failed'), 'unreachable');
  globalThis.backend = async () => { throw new Error('ps failed'); };
  hooks.forwardsChanged();
  await settle();
  assert.equal(badge(render(App)), undefined);
});

test('Stop stays offered when the forwards could not be read', async () => {
  await changed([]);
  assert.equal(stopDisabled(render(ProvisionPanel, 'en', false), 'en'), true);
  await changed(new Error('ps failed'));
  assert.equal(stopDisabled(render(ProvisionPanel, 'en', false), 'en'), false);
  assert.ok(!render(App, 'en', false).includes('pointer-events-none'));
});

/** Replies are held until the test gives them. */
function held() {
  const waiting = [];
  globalThis.backend = (name) => new Promise((resolve) => waiting.push({ name, resolve }));
  return waiting;
}
const reply = (read) =>
  read.resolve(read.name === 'get_forwards' ? forwards(5) : services('ok'));

test('a slow read that ends after a newer one changes nothing', async () => {
  await changed([], 'unreachable');
  const slow = held();
  hooks.forwardsChanged();
  await settle();
  await changed([], 'unreachable');
  slow.forEach(reply);
  await settle();
  assert.equal(button(render(ProvisionPanel)), 'Start Port Forwarding');
  assert.equal(badge(render(App)), 4);
});

/** What a mounted App subscribes and reads, run by hand. */
function mountApp() {
  globalThis.saved.clear();
  render(App);
  return globalThis.effects;
}

test('a saved target withdraws what was said of the previous one until it is read', async () => {
  await changed(forwards(5));
  // Only the hooks' effects: they have no dependency list.
  mountApp().filter(([, deps]) => !deps).forEach(([effect]) => effect());
  await settle();
  assert.equal(footer(render(App)), 'Port-forwarding active');
  held();
  globalThis.saved.forEach((fn) => fn());
  await settle();
  assert.equal(footer(render(App)), 'Port-forwarding unconfirmed');
});

test('entering a tab reads the forwards and the access state again, once', async () => {
  answer(forwards(5));
  const effects = mountApp().filter(([, deps]) => deps?.includes('dashboard'));
  assert.ok(effects.length > 0, 'an effect that runs on a tab change');
  effects.forEach(([effect]) => effect());
  await settle();
  assert.deepEqual(globalThis.calls.sort(), ['get_forwards', 'get_service_access']);
});

test('reads asked for together run once', async () => {
  await changed([]);
  answer(forwards(5));
  hooks.forwardsChanged();
  hooks.forwardsChanged();
  await settle();
  assert.deepEqual(globalThis.calls.sort(), ['get_forwards', 'get_service_access']);
  assert.equal(typeof accessHooks.useServiceAccess, 'function');
});

// Markup only: no layout engine runs here.
test('the metric cards follow their own width and the memory total can wrap whole', () => {
  for (const language of ['ko', 'en']) {
    const html = render(MetricsPanel, language);
    assert.ok(html.includes('class="@container"'), 'the cards need a query container');
    assert.doesNotMatch(html, /[\s"]md:/, 'no viewport breakpoint');
    assert.match(html, /class="flex flex-wrap items-baseline[^"]*">(?:(?!<\/div>).)*128/);
    assert.match(html, /class="text-caption text-inkFaint whitespace-nowrap">\/ 128 GB · 100%</);
  }
});
