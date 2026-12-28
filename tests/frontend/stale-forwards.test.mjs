// Run: make test-frontend (or pnpm test:frontend).
// #387: forwards that do not lead to the saved target are named as such, and no link or
// indicator stands without a forward to the saved target behind it.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

// The real components with stand-in hooks: a static render runs no effects, so no IPC happens.
const nothing = (name) => `export const ${name} = () => null;`;
const stubs = {
  useColima: `export const useColima = () => ({ status: { is_running: globalThis.clusterRunning,
    kubernetes_active: globalThis.clusterRunning }, loading: false,
    startPortForward: async () => {}, stopPortForward: async () => {} });`,
  useDeployTarget: `export const useDeployTarget = () => ({ target: null, managedContext: 'c',
    isColima: true }); export const useExternalTarget = () => false;
    export const onDeployTargetSaved = (fn) => { globalThis.saved.push(fn); return () => {}; };`,
  useForwards: `export const useForwards = () => ({ forwards: globalThis.forwards, loaded: true,
    failed: false, refresh() {} });
    export const forwardsChanged = () => { globalThis.changed += 1; };`,
  useServiceAccess: `export const useServiceAccess = () => ({ services: globalThis.services,
    loaded: true, loading: false, error: null, refresh: async () => {} });`,
  usePrefect: `export const usePrefect = () => ({ status: { server_ready: true, recent_runs: [],
    recent_runs_refusal: globalThis.refused },
    evalResults: globalThis.refused ? [] : [{ task: 't', metric: 'm', value: 1 }],
    evalError: globalThis.refused });`,
  useHostPorts: `export const useHostPorts = () => ({ ports: { mlflow: 5001, prefect: 4200,
    'kagent-ui': 8090 }, urlFor: (k) => 'http://' + k, refresh: async () => {} });`,
  useModelHub: `export const useModelHub = () => ({ localModels: [], downloads: [] });`,
  useMlx: `export const useMlx = () => ({ mlxStatus: null, localModels: [] });`,
  useRegisteredModels: `export const useRegisteredModels = () => ({ models: [], loading: false,
    error: null, refresh() {} });`,
  kagentDiagnosticsStore: `export const useKagentDiagnosticsSnapshot = () => null;`,
  Sidebar: `export const Sidebar = ({ badges }) => JSON.stringify(badges);`,
  Header: nothing('Header'),
  ErrorBoundary: `export const ErrorBoundary = ({ children }) => children;`,
  i18nContext: `export const useTranslation = () => ({ t: (key, params = {}) =>
    Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', v),
      globalThis.words[globalThis.language][key] ?? key) });`,
};
const appOnly = {
  ProvisionPanel: `export const ProvisionPanel = () => 'PANEL';`,
  ...Object.fromEntries(['MetricsPanel', 'ClusterControl', 'HealthSummaryPanel', 'DeployTargetCard',
    'StatusSummaryStrip', 'ModelHub', 'MlxStudio', 'PipelineView', 'DataView', 'AccessConsole',
    'KagentOpsView', 'AirgapManagerView'].map((name) => [name, nothing(name)])),
};
const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    // The hooks under test get a react whose effects the test runs by hand; App gets one that
    // renders with the log dock open.
    if (specifier === 'react' && /\/(hooks\/use(Forwards|ServiceAccess)|lib\/sharedRead)\.js$/.test(parent)) {
      return data(`export const useSyncExternalStore = (subscribe, get) => get();
        export const useCallback = (fn) => fn;
        export const useEffect = (effect) => { globalThis.effects.push(effect); };`);
    }
    if (specifier === 'react' && parent.endsWith('/App.js')) {
      return data(`export default {}; export const useState = (v) => [v === false ? true : v, () => {}];
        export const useEffect = () => {};`);
    }
    if (specifier === '@tauri-apps/api/core') {
      return data('export const invoke = async (name) => { globalThis.calls.push(name); return []; };');
    }
    const name = specifier.split('/').pop();
    if (parent.endsWith('/App.js') && appOnly[name]) return data(appOnly[name]);
    if (name === 'OrchestrationCard' && parent.endsWith('/PipelineView.js')) {
      return data(nothing(name));
    }
    // The forwards hook also re-reads the access state: that one runs for real.
    if (stubs[name] && !parent.endsWith('/hooks/useForwards.js')) return data(stubs[name]);
    if (name === 'useDeployTarget') return data(stubs[name]);
    if (specifier.startsWith('.')) {
      const candidate = new URL(`${specifier}.js`, parent);
      if (existsSync(candidate)) return next(candidate.href, context);
    }
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
globalThis.words = translations;
const load = async (path, name) => (await import(new URL(path, output)))[name];
const ProvisionPanel = await load('components/services/ProvisionPanel.js', 'ProvisionPanel');
const AccessConsole = await load('components/access/AccessConsole.js', 'AccessConsole');
const PipelineView = await load('components/pipeline/PipelineView.js', 'PipelineView');
const OrchestrationCard =
  await load('components/pipeline/OrchestrationCard.js', 'OrchestrationCard');
const App = await load('App.js', 'App');

const escape = (s) => renderToStaticMarkup(React.createElement('i', null, s)).slice(3, -4);
const count = (html, text) => html.split(escape(text)).length - 1;
const word = (language, key, params = {}) => Object.entries(params)
  .reduce((s, [k, v]) => s.replace(`{${k}}`, v), translations[language][key]);

const texts = {
  en: {
    stale: 'Port forwarding still goes to another target (old-ctx), not the saved deploy target. '
      + 'To end it, stop forwarding on the Dashboard; you can start it again once the saved '
      + 'target runs the service.',
    external: 'A port-forward this session does not track goes to make-ctx, not the saved '
      + 'deploy target. To end it, save that target again and stop forwarding on the Dashboard, '
      + 'or end it where it was started.',
    unknown: 'A port-forward is running whose cluster cannot be determined. End it where it was '
      + 'started before relying on its address.',
    other: 'other target', unknownTarget: 'unknown target',
    otherStatus: 'Forwarded to another target', unknownStatus: 'Target unknown',
    hidden: 'S3 credentials are shown only beside a forward to the saved target.',
  },
  ko: {
    stale: '포트포워딩이 저장된 배포 대상이 아니라 다른 대상(old-ctx)에 연결되어 있습니다. '
      + '끝내려면 대시보드에서 포워딩을 정지하세요. 저장된 대상에서 서비스가 실행 중이면 다시 시작할 수 있습니다.',
    external: '이번 실행에서 추적하지 않는 port-forward가 저장된 배포 대상이 아니라 make-ctx에 연결되어 '
      + '있습니다. 끝내려면 그 대상을 다시 선택해 저장하고 대시보드에서 포워딩을 정지하거나, 시작한 곳에서 '
      + '종료하세요.',
    unknown: '어느 클러스터로 연결되는지 확인할 수 없는 port-forward가 실행 중입니다. 이 주소를 사용하기 '
      + '전에 시작한 곳에서 종료하세요.',
    other: '다른 대상', unknownTarget: '대상 확인 불가',
    otherStatus: '다른 대상으로 연결됨', unknownStatus: '연결 대상 확인 불가',
    hidden: 'S3 자격 증명은 저장된 대상으로 가는 포워드 옆에서만 표시합니다.',
  },
};

const forward = (service, state, tracked = true, target = null) =>
  ({ service, state, tracked, target, port: 7000 });
const KEYS = ['mlflow', 'seaweedfs-s3', 'prefect', 'kagent-ui'];
const SAVED = KEYS.map((k) => forward(k, 'saved'));
const STALE = KEYS.map((k) => forward(k, 'other_target', true, 'old-ctx'));
const EXTERNAL = [forward('mlflow', 'other_target', false, 'make-ctx')];
const UNKNOWN = [forward('mlflow', 'unknown', false)];
const service = (name, health, url = 'http://x') =>
  ({ service: name, health, url, credential_hint: null, credentials: [] });

function set(language, changed = {}) {
  Object.assign(globalThis, { language, clusterRunning: true, forwards: [], services: [],
    changed: 0, saved: [], effects: [], calls: [], refused: null }, changed);
}
function render(Component, language, changed) {
  set(language, changed);
  return renderToStaticMarkup(React.createElement(Component));
}

for (const [language, text] of Object.entries(texts)) {
  for (const [name, Component] of Object.entries({ ProvisionPanel, AccessConsole, PipelineView })) {
    test(`${language}: ${name} says where each kind of forward leads`, () => {
      for (const [forwards, expected] of
        [[STALE, 'stale'], [EXTERNAL, 'external'], [UNKNOWN, 'unknown'], [SAVED, null], [[], null]]) {
        const html = render(Component, language, { forwards });
        for (const kind of ['stale', 'external', 'unknown']) {
          assert.equal(count(html, text[kind]), kind === expected ? 1 : 0, `${kind} of ${expected}`);
        }
      }
    });
  }

  test(`${language}: the provisioning card labels links and Prefect`, () => {
    const services = [service('MLflow', 'other_target'),
      service('SeaweedFS Filer UI', 'unknown_target', '')];
    const html = render(ProvisionPanel, language, { forwards: STALE, services });
    // The MLflow link and the Prefect state.
    assert.equal(html.split(`${text.other}</span>`).length - 1, 2);
    assert.ok(html.includes(`SeaweedFS Filer UI — ${escape(text.unknownTarget)}`));
    const unknown = render(ProvisionPanel, language,
      { forwards: [forward('prefect', 'unknown', false)] });
    assert.equal(unknown.split(`${text.unknownTarget}</span>`).length - 1, 1);
    // A ready probe on a port with no forward behind it is not the target's Prefect.
    const bare = render(ProvisionPanel, language);
    // The MLflow and SeaweedFS cards are not ready here either, with the same words.
    const state = (html, key) => html.split(`<span>${word(language, key)}</span>`).length - 1;
    assert.equal(state(bare, 'provision.prefectNotReady'), 3);
    const own = render(ProvisionPanel, language, { forwards: SAVED });
    assert.equal(state(own, 'provision.prefectNotReady'), 2);
  });

  test(`${language}: the access console reports neither as reachable and hides credentials`, () => {
    const services = [service('MLflow', 'other_target'),
      service('SeaweedFS S3 API', 'unknown_target')];
    const html = render(AccessConsole, language, { services });
    assert.equal(count(html, text.otherStatus), 1);
    assert.equal(count(html, text.unknownStatus), 1);
    assert.equal(count(html, text.hidden), 1);
    assert.ok(!html.includes(escape(word(language, 'access.startForwardingNotice'))));
    assert.equal(count(render(AccessConsole, language,
      { services: [service('SeaweedFS S3 API', 'ok')] }), text.hidden), 0);
  });

  test(`${language}: the app shows another target in neutral words and does not count it`, () => {
    const services = [service('MLflow', 'other_target'),
      service('SeaweedFS S3 API', 'unknown_target'), service('SeaweedFS Filer UI', 'unreachable', '')];
    const html = render(App, language, { services });
    for (const [name, label] of [['MLflow', text.other], ['SeaweedFS S3 API', text.unknownTarget]]) {
      const line = `<div class="text-inkFaint">${name} — http://x (${escape(label)})</div>`;
      assert.ok(html.includes(line), line);
    }
    assert.ok(html.includes('<div class="text-danger">SeaweedFS Filer UI (unreachable)</div>'));
    assert.ok(!html.includes('other_target') && !html.includes('unknown_target'));
    assert.ok(html.includes(escape(JSON.stringify(word(language, 'tabs.unreachableCount', { count: 1 })))));
  });
}

test('the pipeline links only what a forward to the saved target serves', () => {
  const links = (forwards) => {
    const html = render(PipelineView, 'en', { forwards });
    return ['MLflow UI', 'kagent UI'].filter((label) => html.includes(label));
  };
  assert.deepEqual(links(SAVED), ['MLflow UI', 'kagent UI']);
  // Default ports exist for all of these; no forward to the saved target does.
  for (const forwards of [[], STALE, UNKNOWN]) assert.deepEqual(links(forwards), []);
});

test('the Prefect UI button needs a forward to the saved target', () => {
  assert.ok(render(OrchestrationCard, 'en', { forwards: SAVED }).includes('Prefect UI'));
  for (const forwards of [[], STALE]) {
    assert.ok(!render(OrchestrationCard, 'en', { forwards }).includes('Prefect UI'));
  }
});

test('a saved forward is linked at its own port', async () => {
  const url = await load('lib/forwards.js', 'savedForwardUrl');
  assert.equal(url(SAVED, 'mlflow'), 'http://127.0.0.1:7000');
  for (const forwards of [[], STALE, UNKNOWN]) assert.equal(url(forwards, 'mlflow'), '');
});

test('the Stop button is offered whenever there is something it can end', () => {
  const disabled = (forwards) => {
    const html = render(ProvisionPanel, 'en', { forwards, clusterRunning: false });
    const end = html.indexOf(word('en', 'provision.stopForwardingBtn'));
    return html.slice(html.lastIndexOf('<button', end), end).includes('disabled=""');
  };
  assert.deepEqual([[], EXTERNAL, UNKNOWN].map(disabled), [true, true, true]);
  assert.deepEqual([STALE, [forward('mlflow', 'saved', false)]].map(disabled), [false, false]);
});

test('a stopped Colima does not lock the panel while there are forwards', () => {
  const locked = (forwards) => {
    const html = render(App, 'en', { forwards, clusterRunning: false });
    assert.ok(html.includes('PANEL'));
    return html.includes('pointer-events-none');
  };
  assert.equal(locked([]), true);
  assert.equal(locked(STALE), false);
});

test('starting and stopping tell every view to read the forwards again', async () => {
  set('en', { forwards: STALE });
  let tree;
  renderToStaticMarkup(React.createElement(() => (tree = ProvisionPanel({}))));
  const find = (node, label) => {
    if (Array.isArray(node)) return node.map((n) => find(n, label)).find(Boolean);
    if (!node?.props) return undefined;
    if (node.type === 'button' && renderToStaticMarkup(node).includes(label)) return node;
    return find(node.props.children, label);
  };
  for (const key of ['provision.startForwardingBtn', 'provision.stopForwardingBtn']) {
    globalThis.changed = 0;
    find(tree, word('en', key)).props.onClick();
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(globalThis.changed, 1, key);
  }
});

test('the hooks read again when a target is saved or the forwards change', async () => {
  set('en');
  const hooks = await import(new URL('hooks/useForwards.js', output));
  hooks.useForwards();
  (await load('hooks/useServiceAccess.js', 'useServiceAccess'))();
  globalThis.effects.forEach((effect) => effect());

  globalThis.calls.length = 0;
  globalThis.saved.forEach((fn) => fn());
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(globalThis.calls.sort(), ['get_forwards', 'get_service_access']);

  globalThis.calls.length = 0;
  hooks.forwardsChanged();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(globalThis.calls.sort(), ['get_forwards', 'get_service_access']);
});

// D70: under a refusal "none" would read as an answer.
test('refused runs and evaluation history are shown as unavailable, not as none', () => {
  const refused = 'forward_refused:' + JSON.stringify({ state: 'none', service: 'mlflow',
    saved: 'c/ns', target: null, sent: 0 });
  for (const language of ['ko', 'en']) {
    const reason = escape(word(language, 'forward.refused.none', { service: 'mlflow', saved: 'c/ns' }));
    const pipeline = render(PipelineView, language, { refused });
    assert.ok(pipeline.includes(escape(word(language, 'pipeline.evalUnavailable'))), pipeline);
    assert.ok(pipeline.includes(reason), pipeline);
    assert.equal(count(pipeline, word(language, 'pipeline.evalNoHistory')), 0);
    const card = render(OrchestrationCard, language, { refused });
    assert.ok(card.includes(reason), card);
    assert.equal(count(card, word(language, 'orch.noRecentRuns')), 0);
  }
});
