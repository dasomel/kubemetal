// Run: make test-frontend (or pnpm test:frontend). Issue #376.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

// The real dashboard, strip, pipeline, provision panel and hooks. A static render runs no
// effects and keeps no state, so the two hooks under test get a react whose state lives here
// and whose effects the test runs by hand.
const hookReact = `
  export const useState = (initial) => {
    const h = globalThis.hooks, i = h.next++;
    if (!(i in h.state)) h.state[i] = initial;
    return [h.state[i], (v) => { h.state[i] = typeof v === 'function' ? v(h.state[i]) : v; }];
  };
  export const useEffect = (effect) => { globalThis.hooks.effects.push(effect); };
  export const useCallback = (fn) => fn;
  export const useRef = (initial) => {
    const h = globalThis.hooks, i = h.next++;
    if (!(i in h.state)) h.state[i] = { current: initial };
    return h.state[i];
  };`;
const nothing = (...names) => names.map((n) => `export const ${n} = () => null;`).join('');
const stubs = {
  '../lib/dialog': 'export const message = async () => {};',
  '@tauri-apps/api/core': 'export const invoke = (...args) => globalThis.invoke(...args);',
  '../../lib/openEndpoint': 'export const openEndpoint = () => {};',
  '../../lib/confirmDeployOperation': 'export const confirmDeployOperation = async () => null;',
  '../i18n/i18nContext': null,
  '../../i18n/i18nContext': null,
  './i18n/i18nContext': null,
  './components/layout/Sidebar': nothing('Sidebar'),
  './components/common/Header': nothing('Header'),
  './components/common/ErrorBoundary': 'export const ErrorBoundary = ({ children }) => children;',
  './components/dashboard/MetricsPanel': nothing('MetricsPanel'),
  './components/dashboard/ClusterControl': nothing('ClusterControl'),
  './components/dashboard/LockedPreview': nothing('LockedPreview'),
  './components/dashboard/HealthSummaryPanel': nothing('HealthSummaryPanel'),
  './components/services/ProvisionPanel': nothing('ProvisionPanel'),
  './components/services/DeployTargetCard': nothing('DeployTargetCard'),
  './components/modelhub/ModelHub': nothing('ModelHub'),
  './components/mlx/MlxStudio': nothing('MlxStudio'),
  './components/pipeline/PipelineView': nothing('PipelineView'),
  './components/data/DataView': nothing('DataView'),
  './components/access/AccessConsole': nothing('AccessConsole'),
  './components/kagent/KagentOpsView': nothing('KagentOpsView'),
  './components/airgap/AirgapManagerView': nothing('AirgapManagerView'),
  './OrchestrationCard': nothing('OrchestrationCard'),
  './KagentAgentToggleList': nothing('KagentAgentToggleList'),
  './KagentE2ELoopCard': nothing('KagentE2ELoopCard'),
  './KagentModelArchitectureCards': nothing('KagentModelArchitectureCards'),
  './KagentModelStatusCard': nothing('KagentModelStatusCard'),
  '../../state/kagentDiagnosticsStore': 'export const publishKagentDiagnostics = () => {};',
  '@tauri-apps/plugin-opener': 'export const openUrl = async () => {};',
  './state/kagentDiagnosticsStore': 'export const useKagentDiagnosticsSnapshot = () => null;',
  './hooks/useColima': 'export const useColima = () => globalThis.colima;',
  '../../hooks/useColima': 'export const useColima = () => globalThis.colima;',
  './hooks/useMlx': 'export const useMlx = () => ({ mlxStatus: null });',
  '../../hooks/useMlx': 'export const useMlx = () => ({ mlxStatus: null });',
  './hooks/useServiceAccess':
    'export const useServiceAccess = () => ({ services: [], loaded: false, refresh() {} });',
  '../../hooks/useServiceAccess':
    'export const useServiceAccess = () => ({ services: [], refresh: async () => {} });',
  '../../hooks/useModelHub': 'export const useModelHub = () => ({ localModels: [], downloads: [] });',
  '../../hooks/useRegisteredModels':
    'export const useRegisteredModels = () => ({ models: [], refresh() {} });',
  '../../hooks/usePrefect': 'export const usePrefect = () => ({ status: null, evalResults: [] });',
};
const i18n = `export const useTranslation = () => ({ t: (key, params = {}) =>
  Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', v),
    globalThis.words[globalThis.language][key] ?? key) });`;
const data = (source) => ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier === 'react' && /\/(hooks\/use(DeployTarget|HostPorts)|kagent\/KagentOpsView)\.js$/.test(parent)) {
      return data(hookReact);
    }
    if (specifier in stubs) return data(stubs[specifier] ?? i18n);
    const candidate = new URL(`${specifier}.js`, parent);
    if (specifier.startsWith('.') && existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const load = (path) => import(new URL(path, output));
globalThis.words = (await load('i18n/translations.js')).translations;
const { App } = await load('App.js');
const { PipelineView } = await load('components/pipeline/PipelineView.js');
const { ProvisionPanel } = await load('components/services/ProvisionPanel.js');
const { useDeployTarget } = await load('hooks/useDeployTarget.js');
const { KagentOpsView } = await load('components/kagent/KagentOpsView.js');

const MANAGED = 'colima-kubemetal';
const tick = () => new Promise((resolve) => setImmediate(resolve));
const slots = () => ({ next: 0, state: [], effects: [] });
const escape = (s) => renderToStaticMarkup(React.createElement('i', null, s)).slice(3, -4);
const says = (html, language, key) =>
  key in globalThis.words[language] && html.includes(escape(globalThis.words[language][key]));
const ready = { is_running: true, kubernetes_active: true, mlflow_ready: true,
  seaweedfs_ready: true, artifact_store_wired: true };

let saved, managed, ports, calls;
globalThis.invoke = async (command, args) => {
  calls.push(command);
  if (command === 'get_managed_colima_context') {
    if (!managed) throw new Error('unknown');
    return managed;
  }
  if (command === 'get_deploy_target') {
    if (!saved) throw new Error('unknown');
    return saved;
  }
  if (command === 'save_deploy_target') return (saved = args.target);
  if (command === 'get_forwards') return [];
  if (command === 'get_host_ports') {
    if (!ports) throw new Error('unknown');
    return ports;
  }
  if (command === 'list_kubeconfig_contexts') return [];
  if (command === 'get_kagent_diagnostics') {
    return { target_context: args.context, stack_namespace: 'team-ns', recent_diagnosis: '',
      recommended_action: '', active_agents: [], available_agents: [], kagent_ready: true };
  }
  throw new Error(`unexpected ${command}`);
};

/** Mounts one component with its own hook state; `render()` reads the current state. */
function mount(component, language, status = ready) {
  const store = slots();
  let mounted = false;
  const render = () => {
    Object.assign(globalThis, { hooks: store, language, colima: { status, loading: false,
      startPortForward: async () => {}, stopPortForward: async () => {} } });
    store.next = 0;
    store.effects = [];
    const html = renderToStaticMarkup(React.createElement(component));
    if (!mounted) { mounted = true; store.effects.forEach((effect) => effect()); }
    return html;
  };
  render();
  return render;
}

function reset(target, context = MANAGED) {
  calls = [];
  saved = target;
  managed = context;
  ports = null;
}

const target = (context, integration_level = null) =>
  ({ context, namespace: 'n', integration_level, bridge: { kind: 'keep_base' } });

const SCOPED = ['dashboard.bannerReadyColima', 'strip.allReadyColima', 'strip.localForwarding'];
const PLAIN = ['dashboard.bannerReady', 'strip.allReady', 'strip.forwarding'];

const external = [['agent-only', target('external', 'agent-only')], ['full-stack', target('external', 'full-stack')]];
const unchanged = [
  ['Colima', target(MANAGED), MANAGED],
  ['an unknown target', null, MANAGED],
  ['an unknown managed context', target('external'), null],
];

for (const language of ['ko', 'en']) {
  for (const [name, deployTarget] of external) {
    test(`${language}: banner and strip name Colima for an external ${name} target`, async () => {
      reset(deployTarget);
      const app = mount(App, language);
      await tick();
      const html = app();
      for (const key of SCOPED) assert.ok(says(html, language, key), key);
      for (const key of ['dashboard.bannerReady', 'strip.allReady']) assert.ok(!says(html, language, key), key);
    });

    test(`${language}: the provision banner names Colima for an external ${name} target`, async () => {
      reset(deployTarget);
      const app = mount(App, language, { ...ready, artifact_store_wired: false });
      await tick();
      const html = app();
      assert.ok(says(html, language, 'dashboard.bannerProvisionColima'));
      assert.ok(!says(html, language, 'dashboard.bannerProvision'));
    });

    for (const [state, status] of [
      ['ready', ready],
      ['pending', { ...ready, artifact_store_wired: false }],
      ['stopped', { is_running: false }],
    ]) {
      test(`${language}: the ${state} pipeline stage names Colima for an external ${name} target`, async () => {
        reset(deployTarget);
        const view = mount(PipelineView, language, status);
        await tick();
        assert.ok(says(view(), language, 'pipeline.infraColimaScope'));
      });
    }
  }

  for (const [name, deployTarget, context] of unchanged) {
    test(`${language}: no text changes for ${name}`, async () => {
      reset(deployTarget, context);
      const app = mount(App, language);
      const view = mount(PipelineView, language);
      await tick();
      const html = app();
      for (const key of PLAIN) assert.ok(says(html, language, key), key);
      for (const key of SCOPED) assert.ok(!says(html, language, key), key);
      assert.ok(!says(view(), language, 'pipeline.infraColimaScope'));

      const pending = mount(App, language, { ...ready, artifact_store_wired: false });
      await tick();
      assert.ok(says(pending(), language, 'dashboard.bannerProvision'));
    });
  }
}

test('the labels follow a saved target without remounting, and list no contexts', async () => {
  reset(target(MANAGED));
  const app = mount(App, 'en');
  const view = mount(PipelineView, 'en');
  await tick();
  assert.ok(!calls.includes('list_kubeconfig_contexts'));

  let save;
  const saver = mount(() => {
    const deploy = useDeployTarget();
    if (deploy.target && deploy.target.context !== 'external') deploy.selectContext('external');
    save = deploy.save;
    return null;
  }, 'en');
  await tick();
  saver();
  saver();
  await save();
  await tick();

  assert.ok(says(app(), 'en', 'strip.allReadyColima'));
  assert.ok(says(view(), 'en', 'pipeline.infraColimaScope'));
});

/** The panel's element tree, so a test can press its buttons. */
function panel(language) {
  let tree;
  const render = mount(() => (tree = ProvisionPanel({})), language);
  return { render, press(key) {
    render();
    const label = globalThis.words[language][key];
    const find = (node) => {
      if (Array.isArray(node)) return node.map(find).find(Boolean);
      if (!node?.props) return undefined;
      if (node.type === 'button' && renderToStaticMarkup(node).includes(escape(label))) return node;
      return find(node.props.children);
    };
    find(tree).props.onClick();
  } };
}

const assigned = (mlflow, s3, filer, prefect) =>
  ({ mlflow, 'seaweedfs-s3': s3, 'seaweedfs-filer': filer, prefect });

for (const language of ['ko', 'en']) {
  test(`${language}: the cards show assigned ports and read them again after forwarding`, async () => {
    reset(target(MANAGED));
    ports = assigned(5002, 8334, 8889, 4201);
    const { render, press } = panel(language);
    await tick();
    for (const text of ['Port 5002', 'Port 8334/8889', 'Port 4201']) assert.ok(render().includes(text), text);

    for (const [button, port] of [['provision.startForwardingBtn', 5003], ['provision.stopForwardingBtn', 5004]]) {
      ports = assigned(port, 8335, 8890, 4202);
      press(button);
      await tick();
      assert.ok(render().includes(`Port ${port}`), button);
      assert.ok(render().includes('Port 8335/8890'), button);
    }
  });

  test(`${language}: unknown ports show no number`, async () => {
    reset(target(MANAGED));
    const { render } = panel(language);
    await tick();
    const html = render();
    assert.ok(!/Port \d|\b(5001|8333|8888|4200)\b/.test(html));
    assert.equal(html.split(escape(globalThis.words[language]['provision.portUnknown'])).length - 1, 3);
  });
}

for (const language of ['ko', 'en']) {
  test(`${language}: the kagent target label names the queried namespace`, async () => {
    reset(target(MANAGED));
    const store = slots();
    let html = '';
    for (let pass = 0; pass < 4; pass += 1) {
      Object.assign(globalThis, { hooks: store, language, colima: { status: ready } });
      store.next = 0;
      store.effects = [];
      html = renderToStaticMarkup(React.createElement(KagentOpsView));
      store.effects.forEach((effect) => effect());
      await tick();
    }
    assert.ok(html.includes('(ns: team-ns / kagent)'));
  });
}

// #419: the kagent view judges the VM as every screen does.
test('the kagent UI is not offered while Colima stops', () => {
  reset(target(MANAGED));
  const shown = (colima) => {
    Object.assign(globalThis, { hooks: slots(), language: 'en', colima });
    return says(renderToStaticMarkup(React.createElement(KagentOpsView)), 'en', 'kagent.openUI');
  };
  assert.equal(shown({ status: ready }), true);
  assert.equal(shown({ status: ready, requested: 'stop_cluster' }), false);
});
