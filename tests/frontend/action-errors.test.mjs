// Run: make test-frontend (or pnpm test:frontend). #403: a failed write stays readable where it
// happened, and no longer than it is about the current attempt and target.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

// A static render keeps no state and runs no effects: the code under test gets a react whose
// state lives here and whose effects the test runs by hand.
const hookReact = `
  export const useState = (initial) => {
    const h = globalThis.hooks, i = h.next++;
    if (!(i in h.state)) h.state[i] = typeof initial === 'function' ? initial() : initial;
    return [h.state[i], (v) => { h.state[i] = typeof v === 'function' ? v(h.state[i]) : v; }];
  };
  export const useEffect = (effect, deps) => {
    const h = globalThis.hooks, i = h.effectNext++;
    const before = h.deps[i];
    h.deps[i] = deps;
    if (!before || !deps || deps.some((d, n) => d !== before[n])) h.effects.push(effect);
  };
  export const useCallback = (fn) => fn;
  export const useSyncExternalStore = (_, get) => get();
  export default { useState, useEffect, useCallback };`;
const nothing = (...names) => names.map((n) => `export const ${n} = () => null;`).join('');
const child = (name) => nothing(name);
const stubs = {
  'i18n': `export const useTranslation = () => ({ t: (key, params = {}) =>
    Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', () => v), key) });`,
  '../lib/dialog': 'export const message = async () => {};',
  '../../lib/dialog': 'export const message = async () => {};',
  '../../lib/confirmDeployOperation': 'export const confirmDeployOperation = async () => globalThis.confirmed;',
  '@tauri-apps/api/core': 'export const invoke = (...args) => globalThis.invoke(...args);',
  '@tauri-apps/plugin-opener': 'export const openUrl = async () => {};',
  './useForwards': 'export const forwardsChanged = () => {};',
  './useDeployTarget': 'export const onDeployTargetSaved = (f) => { globalThis.saved = f; return () => {}; };',
  '../../hooks/useColima': 'export const useColima = (report) => ({ ...globalThis.colima, report });',
  './hooks/useColima': 'export const useColima = () => globalThis.colima;',
  './hooks/useProvisionError':
    'export const useProvisionError = () => ({ error: "why", report: globalThis.report });',
  './components/services/ProvisionPanel':
    'export const ProvisionPanel = (props) => { globalThis.panels.push(props); return null; };',
  '../../hooks/useDeployTarget': `
    export const useManagedColimaContext = () => ({ context: 'colima-kubemetal', error: null });
    export const useDeployTarget = () => ({ target: null, managedContext: null, isColima: true });`,
  '../../hooks/useForwards': 'export const forwardsChanged = () => {}; export const useForwards = () => ({ forwards: [], loaded: true, failed: false, refresh() {} });',
  './hooks/useForwards': 'export const useForwards = () => ({ forwards: [], loaded: true, failed: false, refresh() {} });',
  '../../hooks/usePrefect': 'export const usePrefect = () => ({ status: null, refresh() {} });',
  '../../hooks/useHostPorts': 'export const useHostPorts = () => ({ ports: {}, refresh() {} });',
  '../../hooks/useServiceAccess': 'export const useServiceAccess = () => ({ services: [], refresh() {} });',
  './hooks/useServiceAccess': 'export const useServiceAccess = () => ({ services: [], loaded: false, refresh() {} });',
  './hooks/useMlx': 'export const useMlx = () => ({ mlxStatus: null });',
  './hooks/useDeployTarget': 'export const useExternalTarget = () => false; export const useExternalFullStack = () => false;',
  './state/kagentDiagnosticsStore': 'export const useKagentDiagnosticsSnapshot = () => null;',
  '../../state/kagentDiagnosticsStore': 'export const publishKagentDiagnostics = () => {};',
  '../common/ForwardNotice': child('ForwardNotice'),
  './KagentAgentToggleList':
    'export const KagentAgentToggleList = () => null;',
  './KagentE2ELoopCard': child('KagentE2ELoopCard'),
  './KagentModelArchitectureCards': child('KagentModelArchitectureCards'),
  './KagentModelStatusCard': child('KagentModelStatusCard'),
  './components/layout/Sidebar': child('Sidebar'),
  './components/common/Header': child('Header'),
  './components/common/ErrorBoundary': 'export const ErrorBoundary = ({ children }) => children;',
  './components/dashboard/MetricsPanel': child('MetricsPanel'),
  './components/dashboard/ClusterControl': child('ClusterControl'),
  './components/dashboard/LockedPreview': 'export const LockedPreview = ({ children }) => children;',
  './components/dashboard/StatusSummaryStrip': child('StatusSummaryStrip'),
  './components/dashboard/HealthSummaryPanel': child('HealthSummaryPanel'),
  './components/services/DeployTargetCard': child('DeployTargetCard'),
  './components/modelhub/ModelHub': child('ModelHub'),
  './components/mlx/MlxStudio': child('MlxStudio'),
  './components/pipeline/PipelineView': child('PipelineView'),
  './components/data/DataView': child('DataView'),
  './components/access/AccessConsole': child('AccessConsole'),
  './components/kagent/KagentOpsView': child('KagentOpsView'),
  './components/airgap/AirgapManagerView': child('AirgapManagerView'),
};
const data = (source) => ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier === 'react' && /(hooks\/use(Colima|ProvisionError)|lib\/sharedRead|KagentOpsView|ProvisionPanel)\.js$/.test(parent)) {
      return data(hookReact);
    }
    if (specifier.endsWith('i18n/i18nContext')) return data(stubs.i18n);
    if (specifier in stubs) return data(stubs[specifier]);
    const candidate = new URL(`${specifier}.js`, parent);
    if (specifier.startsWith('.') && existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const load = (path) => import(new URL(path, output));
const tick = () => new Promise((resolve) => setImmediate(resolve));
const store = () => ({ next: 0, effectNext: 0, state: [], deps: [], effects: [] });
/** Renders a hook or component function once with its state, then runs the due effects. */
const run = (state, body, effects = true) => {
  Object.assign(state, { next: 0, effectNext: 0, effects: [] });
  globalThis.hooks = state;
  const result = body();
  if (effects) state.effects.forEach((effect) => effect());
  return result;
};
const find = (node, match) => {
  if (Array.isArray(node)) return node.map((n) => find(n, match)).find(Boolean);
  if (!node?.props) return undefined;
  return match(node) ? node : find(node.props.children, match);
};

test('a provision reports its start, why it failed, and that it succeeded', async () => {
  const { useColima } = await load('hooks/useColima.js');
  const said = [];
  globalThis.invoke = async (command) => {
    if (command === 'provision_mlops_stack' && globalThis.fail) throw new Error('denied');
    return '';
  };
  const state = store();
  for (const [fail, expected] of [[true, [null, 'string']], [false, [null, null]]]) {
    globalThis.fail = fail;
    said.length = 0;
    // Without effects: the status poll would keep the test process alive.
    await run(state, () => useColima((text) => said.push(text)), false).provisionStack({});
    assert.deepEqual(said.map((v) => (v === null ? null : typeof v)), expected);
  }
});

test('the deploy error is dropped when a target is saved', async () => {
  const { useProvisionError } = await load('hooks/useProvisionError.js');
  const state = store();
  run(state, useProvisionError).report('why');
  assert.equal(run(state, useProvisionError).error, 'why');
  globalThis.saved();
  assert.equal(run(state, useProvisionError).error, null);
});

test('every place the dashboard shows the panel hands it the same error', async () => {
  globalThis.words = {};
  const { App } = await load('App.js');
  globalThis.report = () => {};
  const ready = { is_running: true, kubernetes_active: true, mlflow_ready: true,
    seaweedfs_ready: true, artifact_store_wired: true };
  // The ready, provision and start stages: each has its own place for the panel.
  for (const status of [ready, { ...ready, artifact_store_wired: false }, { is_running: false }]) {
    globalThis.panels = [];
    globalThis.colima = { status };
    renderToStaticMarkup(React.createElement(App));
    assert.ok(globalThis.panels.length > 0, JSON.stringify(status));
    for (const props of globalThis.panels) {
      assert.deepEqual(props, { deployError: 'why', onDeployError: globalThis.report });
    }
  }
});

test('the panel shows the error in an area the keyboard can scroll', async () => {
  const { ProvisionPanel } = await load('components/services/ProvisionPanel.js');
  globalThis.colima = { status: null, loading: false };
  globalThis.hooks = store();
  const html = renderToStaticMarkup(React.createElement(ProvisionPanel, { deployError: 'line one\nline two' }));
  assert.match(html, /<div role="alert" tabindex="0" aria-label="provision\.deployErrorLabel"[^>]*>line one\nline two/);
});

test('a failed install is shown as an error until the next attempt or another context', async () => {
  const { KagentOpsView } = await load('components/kagent/KagentOpsView.js');
  globalThis.confirmed = { context: 'colima-kubemetal', namespace: 'kagent' };
  globalThis.invoke = async (command, args) => {
    if (command === 'install_kagent') {
      if (globalThis.fail) throw new Error('helm said no');
      return 'installed';
    }
    if (command === 'get_kagent_diagnostics') {
      return { target_context: args.context, kagent_installed: false, active_agents: [],
        available_agents: [], pod_issues_count: 0 };
    }
    return [];
  };
  const state = store();
  let tree;
  const render = () => run(state, () => (tree = KagentOpsView({})));
  const settle = async () => { for (let i = 0; i < 4; i += 1) { render(); await tick(); } };
  const shown = () => find(tree, (n) => n.props['aria-label'] === 'kagent.messageLabel');
  const install = async (fail) => {
    globalThis.fail = fail;
    find(tree, (n) => n.type === 'button' && n.props.onClick?.name === 'handleInstallKagent').props.onClick();
    await settle();
  };
  await settle();

  await install(true);
  assert.equal(shown().props.role, 'alert');
  assert.equal(shown().props.tabIndex, 0);
  assert.match(shown().props.className, /text-danger/);
  assert.match(String(shown().props.children), /kagent\.install\.failed/);

  await install(false);
  assert.equal(shown(), undefined, 'gone after a successful retry');

  await install(true);
  find(tree, (n) => n.type === 'select').props.onChange({ target: { value: 'other' } });
  await settle();
  assert.equal(shown(), undefined, 'gone on another context');
});

test('the refresh button shows that it reads, until the reads answer', async () => {
  const { ProvisionPanel } = await load('components/services/ProvisionPanel.js');
  let answer;
  globalThis.colima = { status: null, loading: false,
    refresh: () => new Promise((resolve) => { answer = resolve; }) };
  const state = store();
  const button = () => find(run(state, () => ProvisionPanel({})),
    (n) => n.props.title === 'provision.refreshTooltip');
  assert.equal(button().props['aria-busy'], false);
  button().props.onClick();
  assert.equal(button().props['aria-busy'], true);
  assert.match(renderToStaticMarkup(button()), /animate-spin/);
  answer();
  await tick();
  assert.equal(button().props['aria-busy'], false);
});
