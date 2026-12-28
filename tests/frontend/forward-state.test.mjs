// Run: make test-frontend (or pnpm test:frontend). Issue #394.
// The real forward and service-access hooks with a stand-in backend. A static render runs no
// effects, so a render here is what a view shows the moment it is mounted again.
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const nothing = (name) => `export const ${name} = () => null;`;
const stubs = {
  useColima: `export const useColima = () => ({ status: { is_running: globalThis.clusterRunning,
    kubernetes_active: globalThis.clusterRunning, mlflow_ready: globalThis.ready,
    seaweedfs_ready: globalThis.ready, artifact_store_wired: globalThis.ready },
    loading: false, refresh: async () => {},
    startPortForward: async () => {}, stopPortForward: async () => {} });`,
  useHostPorts: `export const useHostPorts = () => ({ ports: {}, refresh: async () => {} });`,
  usePrefect: `export const usePrefect = () => ({ status: null });`,
  useMlx: `export const useMlx = () => ({ mlxStatus: null });`,
  useMetrics: `export const useMetrics = () => ({ total_memory_gb: 128, used_memory_gb: 128,
    memory_usage_percentage: 100, cpu_usage_percentage: 100 });`,
  useDeployTarget: `export const useDeployTarget = () => ({ target: null, managedContext: 'c',
    isColima: true }); export const useExternalTarget = () => false; export const useExternalFullStack = () => false;
    export const useManagedColimaContext = () => ({ context: 'c', error: null });
    export const onDeployTargetSaved = (fn) => { globalThis.saved.add(fn); return () => {}; };`,
  kagentDiagnosticsStore: `export const useKagentDiagnosticsSnapshot = () => null;
    export const publishKagentDiagnostics = () => {};`,
  dialog: `export const message = () => globalThis.message();
    export const confirm = async () => false;`,
  confirmDeployOperation: `export const confirmDeployOperation = async () => null;`,
  'plugin-opener': `export const openUrl = () => new Promise(() => {});`,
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
appOnly.StatusSummaryStrip =
  `export const StatusSummaryStrip = ({ forwarding }) => 'strip:' + forwarding;`;
const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier === 'react' && parent.endsWith('/useColima.js')) {
      return data(`export const useState = (v) => [v, () => {}];
        export const useCallback = (fn) => fn; export const useEffect = () => {};`);
    }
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
    // The real useColima is loaded by the test itself; views get the stand-in.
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
const { AccessConsole } = await load('components/access/AccessConsole.js');
const { KagentOpsView } = await load('components/kagent/KagentOpsView.js');
const { useColima } = await load('hooks/useColima.js');
const { LockedPreview } = await load('components/dashboard/LockedPreview.js');
const { sharedRead } = await load('lib/sharedRead.js');
const { PORT_FORWARD_SERVICES, PORT_FORWARD_TOTAL } = await load('lib/forwards.js');

const KEYS = ['mlflow', 'seaweedfs-s3', 'seaweedfs-filer', 'prefect', 'kagent-ui'];
const forwards = (count, state = 'saved', tracked = true) => KEYS.slice(0, count).map((service) =>
  ({ service, state, tracked, target: state === 'other_target' ? 'old' : null, port: 7000 }));
const NAMES = ['MLflow', 'SeaweedFS S3 API', 'SeaweedFS Filer UI', 'Model Serving'];
const services = (health) => NAMES.map((service) =>
  ({ service, health, url: '', credential_hint: null, credentials: [] }));

const settle = () => new Promise((resolve) => setImmediate(resolve));
// Reads left hanging on purpose carry a limit (#412): it must not keep the test process alive.
const timeout = globalThis.setTimeout;
globalThis.setTimeout = (...args) => timeout(...args).unref();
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
    ['포워딩 일부 활성 (3/5, prefect, kagent-ui 없음)',
      'Forwarding Partial (3/5, missing prefect, kagent-ui)'],
    ['포트포워딩 일부 활성 (3/5, prefect, kagent-ui 없음)',
      'Port-forwarding partial (3/5, missing prefect, kagent-ui)']],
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
  // Lets the held reads go: a change does not wait for them.
  await changed([]);
});

test('entering a tab reads only the forwards again', async () => {
  answer(forwards(5));
  const effects = mountApp().filter(([, deps]) => deps?.includes('dashboard'));
  assert.ok(effects.length > 0, 'an effect that runs on a tab change');
  effects.forEach(([effect]) => effect());
  await settle();
  assert.deepEqual(globalThis.calls, ['get_forwards']);
});

test('reads asked for together run once', async () => {
  await changed([]);
  answer(forwards(5));
  hooks.forwardsChanged();
  hooks.forwardsChanged();
  await settle();
  assert.deepEqual(globalThis.calls.sort(), ['get_forwards', 'get_service_access']);
});

// --- What is not known is not shown as anything else.

const SECRET = 'old-target-secret';
const withSecret = (health = 'ok') => services(health).map((s) => s.service === 'SeaweedFS S3 API'
  ? { ...s, url: 'http://old', credentials: [{ key: 'access-key', value: SECRET }] } : s);
const dock = (html) => html.slice(html.indexOf('max-h-48'));

/** A backend whose access read is `access` and whose forwards answer at once. */
function accessBackend(access) {
  globalThis.backend = async (name) => (name === 'get_forwards' ? forwards(5) : access());
}
async function shownThenSaved(access) {
  accessBackend(async () => withSecret());
  hooks.forwardsChanged();
  await settle();
  assert.ok(render(AccessConsole).includes(SECRET));
  globalThis.saved.clear();
  render(App);
  globalThis.effects.filter(([, deps]) => !deps).forEach(([effect]) => effect());
  await settle();
  accessBackend(access);
  globalThis.saved.forEach((fn) => fn());
  await settle();
}

for (const [name, access, line] of [
  ['hanging', () => new Promise(() => {}), 'dock.accessLoading'],
  ['failing', async () => { throw new Error('no cluster'); }, 'access.fetchError'],
]) {
  test(`a saved target with a ${name} access read shows nothing of the previous one`, async () => {
    await shownThenSaved(access);
    const console = render(AccessConsole);
    assert.ok(!console.includes(SECRET) && !console.includes('http://old'), 'old credentials');
    assert.ok(console.includes(escape(translations.en[name === 'hanging' ? 'access.loading'
      : 'access.fetchError'].replace('{error}', 'Error: no cluster'))));
    const app = render(App);
    assert.equal(badge(app), undefined);
    assert.ok(!dock(app).includes('(ok)') && !app.includes('http://old'));
    assert.ok(dock(app).includes(escape(translations.en[line].replace('{error}', 'Error: no cluster'))));
    const panel = render(ProvisionPanel);
    assert.ok(!panel.includes('http://old'));
    // Lets the hanging read go: a change supersedes it.
    await changed([]);
  });
}

test('the strip and the links go dark when the access read fails', async () => {
  globalThis.ready = true;
  await changed(forwards(5));
  assert.ok(render(App).includes('strip:true'));
  accessBackend(async () => { throw new Error('gone'); });
  await accessHooks.refreshServiceAccess();
  assert.ok(render(App).includes('strip:false'));
  assert.ok(render(ProvisionPanel).includes('Failed to fetch service access details: Error: gone'));
  globalThis.ready = false;
});

test('after a start or stop the access state read before it is not shown', async () => {
  await changed(forwards(5));
  accessBackend(() => new Promise(() => {}));
  hooks.forwardsChanged();
  await settle();
  const app = render(App);
  assert.ok(dock(app).includes(escape(translations.en['dock.accessLoading'])) && !dock(app).includes('(ok)'));
  assert.equal(badge(app), undefined);
  await changed([]);
});

// --- Start, stop and the kagent UI read again as soon as the command settles.

for (const action of ['startPortForward', 'stopPortForward']) {
  for (const outcome of ['succeeds', 'fails']) {
    test(`${action} ${outcome}: read again before the dialog is closed, even if it rejects`, async () => {
      for (const dialog of [() => new Promise(() => {}), () => Promise.reject(new Error('dialog'))]) {
        const calls = [];
        globalThis.message = dialog;
        globalThis.backend = async (name) => {
          calls.push(name);
          if (name.endsWith('_port_forward') && outcome === 'fails') throw new Error('x');
          return [];
        };
        useColima()[action]().catch(() => {});
        await settle();
        assert.ok(calls.includes('get_forwards') && calls.includes('get_service_access'), `${calls}`);
      }
    });
  }
}

/** The first element in the tree that renders as a button holding `text`. */
function find(node, text) {
  if (Array.isArray(node)) return node.map((n) => find(n, text)).find(Boolean);
  if (!node?.props) return undefined;
  if (node.type === 'button' && renderToStaticMarkup(node).includes(text)) return node;
  return find(node.props.children, text);
}

test('opening the kagent UI reads the forwards again', async () => {
  answer(forwards(5));
  Object.assign(globalThis, { language: 'en', clusterRunning: true, effects: [] });
  let tree;
  renderToStaticMarkup(React.createElement(() => (tree = KagentOpsView({}))));
  find(tree, translations.en['kagent.openUI']).props.onClick();
  await settle();
  assert.ok(globalThis.calls.includes('get_forwards'), `${globalThis.calls}`);
});

test('coming back to the window reads only the forwards', async () => {
  const listeners = {};
  const target = (prefix) => ({
    addEventListener: (type, fn) => { listeners[prefix + type] = fn; },
    removeEventListener: (type) => { delete listeners[prefix + type]; },
  });
  globalThis.window = target('window:');
  globalThis.document = { ...target('document:'), visibilityState: 'visible' };
  try {
    answer(forwards(5));
    const cleanups = mountApp().map(([effect]) => effect()).filter((c) => typeof c === 'function');
    await settle();
    for (const event of ['window:focus', 'document:visibilitychange']) {
      globalThis.calls.length = 0;
      listeners[event]();
      await settle();
      assert.deepEqual(globalThis.calls, ['get_forwards'], event);
    }
    globalThis.document.visibilityState = 'hidden';
    globalThis.calls.length = 0;
    listeners['document:visibilitychange']();
    await settle();
    assert.deepEqual(globalThis.calls, []);
    cleanups.forEach((cleanup) => cleanup());
    assert.deepEqual(Object.keys(listeners), []);
  } finally {
    delete globalThis.window;
    delete globalThis.document;
  }
});

// --- The shared read itself.

function controlled() {
  const reads = [];
  const store = sharedRead(() => new Promise((resolve, reject) => reads.push({ resolve, reject })), 'empty');
  return { reads, store, now: () => store.useRead() };
}

test('requests during a read queue one more and still publish it', async () => {
  const { reads, store, now } = controlled();
  store.refresh();
  await settle();
  for (let i = 0; i < 3; i += 1) store.refresh();
  await settle();
  assert.equal(reads.length, 1);
  reads[0].resolve('first');
  await settle();
  assert.equal(now().data, 'first');
  assert.equal(reads.length, 2);
  reads[1].resolve('second');
  await settle();
  assert.deepEqual([now().data, now().loading, reads.length], ['second', false, 2]);
});

test('a read begun before a change is never published, and the change does not wait', async () => {
  for (const change of ['changed', 'forget']) {
    for (const late of ['resolve', 'reject']) {
      const { reads, store, now } = controlled();
      store.refresh();
      await settle();
      store.refresh(change);
      await settle();
      assert.equal(reads.length, 2);
      reads[0][late]('before');
      await settle();
      assert.deepEqual([now().data, now().loaded, now().error], ['empty', false, null]);
      reads[1].resolve('after');
      await settle();
      assert.equal(now().data, 'after');
    }
  }
});

test('an older failed read does not override a newer answer', async () => {
  const { reads, store, now } = controlled();
  store.refresh();
  await settle();
  store.refresh('changed');
  await settle();
  reads[1].resolve('new');
  await settle();
  reads[0].reject(new Error('old'));
  await settle();
  assert.deepEqual([now().data, now().error], ['new', null]);
});

test('a failed read keeps nothing of the one before it', async () => {
  const { reads, store, now } = controlled();
  store.refresh();
  await settle();
  reads[0].resolve('old');
  await settle();
  store.refresh();
  await settle();
  reads[1].reject(new Error('x'));
  await settle();
  assert.equal(now().data, 'empty');
});

// --- Button, names and the locked preview.

test('the services named as missing are the backend JOBS', () => {
  const rust = readFileSync(new URL('../../src-tauri/src/commands/port_forward.rs', import.meta.url), 'utf8');
  const jobs = rust.slice(rust.indexOf('const JOBS'), rust.indexOf('];', rust.indexOf('const JOBS')));
  assert.deepEqual([...PORT_FORWARD_SERVICES], [...jobs.matchAll(/\("([^"]+)", "svc/g)].map((m) => m[1]));
  assert.equal(PORT_FORWARD_SERVICES.length, PORT_FORWARD_TOTAL);
});

test('the forward button is named by its state and what a click does', async () => {
  const name = (html) => html.match(/<button[^>]*aria-label="([^"]*)"[^>]*>(?:(?!<\/button>).)*?lucide-radio/)[1];
  for (const [found, expected] of [
    [[], 'Start Port Forwarding — No port-forwarding'],
    [forwards(5), 'Forwarding Active (5/5) — Restart Port Forwarding'],
    [forwards(5, 'other_target'),
      'Start Port Forwarding — Restart Port Forwarding — No port-forwarding to the saved target'],
    [new Error('x'), 'Start Port Forwarding (state unknown)'],
  ]) {
    await changed(found);
    assert.equal(name(render(ProvisionPanel)), escape(expected));
  }
});

/** The element types down to the first element of type `type`. */
function path(node, type, above = []) {
  if (Array.isArray(node)) return node.map((n) => path(n, type, above)).find(Boolean);
  if (!node?.props) return undefined;
  if (node.type === type) return above;
  return path(node.props.children, type, [...above, node.type]);
}

test('the panel stays mounted when the preview locks or unlocks', async () => {
  const tree = () => {
    let element;
    Object.assign(globalThis, { language: 'en', clusterRunning: false, effects: [] });
    renderToStaticMarkup(React.createElement(() => { element = App({}); return null; }));
    return path(element, ProvisionPanel);
  };
  await changed([]);
  const locked = tree();
  await changed(forwards(5));
  assert.deepEqual(tree(), locked);
  const child = () => null;
  const inside = (isLocked) => path(LockedPreview({ caption: 'c', locked: isLocked,
    children: React.createElement(child) }), child);
  assert.deepEqual(inside(false), inside(true));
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
