// Run: make test-frontend (or pnpm test:frontend). #403: a failed write stays readable where it
// happened, and no longer than it is about the current attempt and target.
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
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
  export const useRef = (initial) => useState(() => ({ current: initial }))[0];
  export const useSyncExternalStore = (_, get) => get();
  export default { useState, useEffect, useCallback, useRef };`;
const nothing = (...names) => names.map((n) => `export const ${n} = () => null;`).join('');
const child = (name) => nothing(name);
const stubs = {
  'i18n': `export const useTranslation = () => ({ t: (key, params = {}) => {
    globalThis.told?.push([key, params]);
    return Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', () => v), key);
  } });`,
  '../lib/dialog': 'export const message = async (...said) => globalThis.dialogs?.push(said);',
  '../../lib/dialog': 'export const message = async (...said) => globalThis.dialogs?.push(said);',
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
    if (specifier === 'react' && /(hooks\/use(Colima|ProvisionError)|lib\/sharedRead|KagentOpsView|ProvisionPanel|AirgapManagerView|useKagentModel)\.js$/.test(parent)) {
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

const { translations } = await load('i18n/translations.js');
/** The parameters a key was translated with, last first. */
const toldWith = (key) => globalThis.told.findLast(([k]) => k === key)?.[1];

// #412: the failure can arrive after another target was saved, so it names its own.
test('failed changes name the context and namespace they ran against', async () => {
  for (const language of ['ko', 'en']) {
    for (const key of ['cluster.toast.provisionFailed', 'kagent.install.failed',
      'kagent.actionFailed']) {
      const text = translations[language][key];
      assert.ok(text.includes('{context}') && text.includes('{namespace}'), `${language} ${key}`);
    }
  }
  const { useColima } = await load('hooks/useColima.js');
  globalThis.told = [];
  globalThis.invoke = async () => { throw new Error('denied'); };
  await run(store(), () => useColima(() => {}), false)
    .provisionStack({ context: 'prod', namespace: 'kubemetal' });
  const said = toldWith('cluster.toast.provisionFailed');
  assert.deepEqual([said.context, said.namespace], ['prod', 'kubemetal']);
  delete globalThis.told;
});

/** The kagent view with diagnostics that are answered by hand. */
async function kagentView() {
  const { KagentOpsView } = await load('components/kagent/KagentOpsView.js');
  const reads = [];
  const report = (context) => ({ target_context: context, kagent_installed: false,
    active_agents: [], available_agents: ['a1'], pod_issues_count: 0, stack_namespace: 'ns',
    recent_diagnosis: `diagnosis of ${context}`, recommended_action: 'x', kagent_ready: false });
  const state = store();
  let tree;
  const render = () => run(state, () => (tree = KagentOpsView({})));
  const settle = async () => { for (let i = 0; i < 4; i += 1) { render(); await tick(); } };
  const select = async (value) => {
    find(tree, (n) => n.type === 'select').props.onChange({ target: { value } });
    await settle();
  };
  const answer = async (context, fail) => {
    for (const read of reads.filter((r) => r.context === context)) {
      if (fail) read.reject(fail);
      else read.resolve(report(context));
    }
    await settle();
  };
  const text = () => JSON.stringify(tree);
  const busy = () => find(tree, (n) => n.type === 'button'
    && JSON.stringify(n.props.children ?? '').includes('kagent.refresh')).props.disabled;
  return { reads, state, settle, select, answer, text, busy, tree: () => tree };
}

// #412: diagnostics answer late; by then another context may be selected.
test('diagnostics of a context no longer selected are dropped', async () => {
  const view = await kagentView();
  globalThis.invoke = (command, args) => (command === 'get_kagent_diagnostics'
    ? new Promise((resolve, reject) => view.reads.push({ context: args.context, resolve, reject }))
    : Promise.resolve([]));
  await view.settle();
  await view.answer('colima-kubemetal');
  assert.match(view.text(), /diagnosis of colima-kubemetal/);

  await view.select('other');
  assert.ok(!view.text().includes('diagnosis of'), 'the report of the context left');
  await view.select('third');
  await view.answer('other');
  assert.ok(!view.text().includes('diagnosis of other'), 'a late answer');
  assert.ok(view.busy(), 'the read of the selected context still runs');
  await view.answer('third');
  await view.select('fourth');
  await view.select('third');
  await view.answer('third');
  await view.answer('fourth', 'late failure');
  assert.match(view.text(), /diagnosis of third/);
  assert.ok(!view.text().includes('late failure'));
  await view.select('failing');
  await view.answer('failing', 'no route');
  assert.match(view.text(), /no route/);
  await view.select('pending');
  assert.ok(!view.text().includes('no route'), 'the error of the context left');

  // The button under a failure goes back to the app's own context and reads it at once.
  await view.select('broken');
  await view.answer('broken', 'no route');
  view.reads.length = 0;
  find(view.tree(), (n) => n.type === 'button'
    && JSON.stringify(n.props.children ?? '').includes('로컬 colima')).props.onClick();
  assert.deepEqual(view.reads.map((r) => r.context), ['colima-kubemetal']);
  await view.settle();
  await view.answer('colima-kubemetal');
  assert.match(view.text(), /diagnosis of colima-kubemetal/);
});

test('a failed install or switch names where it ran', async () => {
  const view = await kagentView();
  globalThis.confirmed = { context: 'colima-kubemetal', namespace: 'kagent' };
  let release;
  globalThis.invoke = (command, args) => {
    if (command === 'get_kagent_diagnostics') {
      return new Promise((resolve) => view.reads.push({ context: args.context, resolve }));
    }
    if (command === 'list_kubeconfig_contexts') return Promise.resolve([]);
    return new Promise((_, reject) => { release = () => reject(new Error('said no')); });
  };
  globalThis.told = [];
  await view.settle();
  await view.answer('colima-kubemetal');
  find(view.tree(), (n) => n.type === 'button' && n.props.onClick?.name === 'handleInstallKagent')
    .props.onClick();
  await view.settle();
  await view.select('other');
  release();
  await view.settle();
  let said = toldWith('kagent.install.failed');
  assert.deepEqual([said.context, said.namespace], ['colima-kubemetal', 'kagent']);

  find(view.tree(), (n) => n.type === 'button' && n.key === 'agents').props.onClick();
  await view.settle();
  find(view.tree(), (n) => n.props.onToggle).props.onToggle('a1');
  await view.settle();
  await view.select('third');
  release();
  await view.settle();
  said = toldWith('kagent.actionFailed');
  assert.deepEqual([said.context, said.namespace, said.agent], ['other', 'kagent', 'a1']);
  delete globalThis.told;

  const backend = readFileSync(
    new URL('../../src-tauri/src/commands/kagent.rs', import.meta.url), 'utf8');
  assert.equal(said.namespace, backend.match(/const KAGENT_NAMESPACE: &str = "(.*)";/)[1]);
});

const cut = (op) => `kubectl_timeout:${JSON.stringify(
  { op, target: 'colima/x', seconds: 900, check: 'colima status', reported: '' })}`;

// #412: a start or stop without an answer has not failed.
test('a VM change without an answer is a warning, not a failure', async () => {
  const { useColima } = await load('hooks/useColima.js');
  globalThis.invoke = async (command) => {
    if (command === 'start_cluster') throw cut('colima_start');
    if (command === 'stop_cluster') throw cut('colima_stop');
    return {};
  };
  for (const [action, op] of [['startCluster', 'colima_start'], ['stopCluster', 'colima_stop']]) {
    globalThis.dialogs = [];
    await run(store(), () => useColima(), false)[action](2, 4);
    const [[text, options]] = globalThis.dialogs;
    assert.deepEqual([text, options.kind], [`kubectl.timeout.${op}`, 'warning']);
  }
  delete globalThis.dialogs;
});

test('a start refused because one still runs is a warning', async () => {
  const { useColima } = await load('hooks/useColima.js');
  globalThis.invoke = async (command) => {
    if (command === 'start_cluster') throw 'colima_busy:start_cluster';
    return {};
  };
  globalThis.dialogs = [];
  await run(store(), () => useColima(), false).startCluster(2, 4);
  const [[text, options]] = globalThis.dialogs;
  assert.deepEqual([text, options.kind], ['colima.busy.start_cluster', 'warning']);
  delete globalThis.dialogs;
});

test('a cut air-gap run is shown in the user\'s words, as unknown', async () => {
  const { AirgapManagerView } = await load('components/airgap/AirgapManagerView.js');
  globalThis.invoke = async (command) => {
    if (command === 'trigger_airgap_install') throw cut('airgap_install');
    if (command === 'trigger_airgap_download') throw cut('airgap_download');
    throw new Error('no status');
  };
  for (const [name, op] of [['handleInstallAirgap', 'airgap_install'],
    ['handleDownloadBundle', 'airgap_download']]) {
    const state = store();
    let tree;
    const render = () => run(state, () => (tree = AirgapManagerView({})), false);
    render();
    find(tree, (n) => n.props.onClick?.name === name).props.onClick();
    await tick();
    render();
    const shown = JSON.stringify(tree);
    assert.ok(shown.includes(`kubectl.timeout.${op}`), shown);
    // D4: unknown is a warning, as for the cluster and kagent cuts.
    const report = find(tree, (n) => n.type === 'div'
      && n.props.children === `kubectl.timeout.${op}`);
    assert.match(report.props.className, /text-warning/);
    assert.ok(!report.props.className.includes('text-danger'));
    assert.ok(!shown.includes('kubectl_timeout:') && !shown.includes(`airgap.${op.split('_')[1]}Failed`));
  }
});

// The re-reads that follow a switch of an agent are timed; the context can change before them.
test('a timed re-read of a context no longer selected is not made', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const view = await kagentView();
  globalThis.invoke = (command, args) => (command === 'get_kagent_diagnostics'
    ? new Promise((resolve) => view.reads.push({ context: args.context, resolve }))
    : Promise.resolve(command === 'toggle_kagent_agent' ? 'applied' : []));
  await view.settle();
  await view.answer('colima-kubemetal');
  find(view.tree(), (n) => n.type === 'button' && n.key === 'agents').props.onClick();
  await view.settle();
  find(view.tree(), (n) => n.props.onToggle).props.onToggle('a1');
  await view.settle();
  await view.select('other');
  await view.answer('other');
  find(view.tree(), (n) => n.type === 'button' && n.key === 'diagnostics').props.onClick();
  view.reads.length = 0;
  t.mock.timers.tick(6000);
  await view.settle();
  assert.deepEqual(view.reads, []);
  assert.equal(view.busy(), false);
});

/** A long failure as the backend cuts it: the note is translated only through `errorText`. */
const LONG = 'helm upgrade kagent failed: a\n… [12 characters left out] …\nb';
const translatedNote = () => globalThis.told.some(([key]) => key === 'error.leftOut');

// #412: the model link runs `helm` too, so it can be cut.
test('a cut model link is a warning with a sentence, a failed one an error', async () => {
  const { useKagentModel } = await load('hooks/useKagentModel.js');
  for (const [thrown, text, kind] of [[cut('helm'), 'kubectl.timeout.helm', 'warning'],
    [LONG, 'kagent.modelStatus.connectFailed', 'error']]) {
    Object.assign(globalThis, { dialogs: [], told: [] });
    globalThis.invoke = async (command) => {
      if (command === 'configure_kagent_model') throw thrown;
      return {};
    };
    await run(store(), () => useKagentModel(), false).connect();
    const [[said, options]] = globalThis.dialogs;
    assert.deepEqual([said, options.kind], [text, kind]);
    assert.equal(translatedNote(), thrown === LONG);
  }
  delete globalThis.dialogs;
  delete globalThis.told;
});

test('a failed switch, install of agents and download go through the translation', async () => {
  const view = await kagentView();
  globalThis.invoke = (command, args) => {
    if (command === 'get_kagent_diagnostics') {
      return new Promise((resolve) => view.reads.push({ context: args.context, resolve }));
    }
    if (command === 'toggle_kagent_agent') return Promise.reject(LONG);
    return Promise.resolve([]);
  };
  globalThis.told = [];
  await view.settle();
  await view.answer('colima-kubemetal');
  find(view.tree(), (n) => n.type === 'button' && n.key === 'agents').props.onClick();
  await view.settle();
  find(view.tree(), (n) => n.props.onToggle).props.onToggle('a1');
  await view.settle();
  assert.ok(translatedNote(), 'switch');

  const { AirgapManagerView } = await load('components/airgap/AirgapManagerView.js');
  for (const name of ['handleDownloadBundle', 'handleInstallAirgap']) {
    globalThis.told = [];
    globalThis.invoke = async () => { throw LONG; };
    const state = store();
    let tree;
    run(state, () => (tree = AirgapManagerView({})), false);
    find(tree, (n) => n.props.onClick?.name === name).props.onClick();
    await tick();
    assert.ok(translatedNote(), name);
  }
  delete globalThis.told;
});

// #412: only a change without an answer is "still running"; a failed one failed.
test('a VM change that failed is an error', async () => {
  const { useColima } = await load('hooks/useColima.js');
  globalThis.invoke = async (command) => {
    if (command === 'start_cluster' || command === 'stop_cluster') throw 'level=fatal no disk';
    return {};
  };
  for (const [action, key] of [['startCluster', 'cluster.toast.startFailed'],
    ['stopCluster', 'cluster.toast.stopFailed']]) {
    globalThis.dialogs = [];
    await run(store(), () => useColima(), false)[action](2, 4);
    const [[text, options]] = globalThis.dialogs;
    assert.deepEqual([text, options.kind], [key, 'error']);
  }
  delete globalThis.dialogs;
});

test('a failed air-gap run is an error', async () => {
  const { AirgapManagerView } = await load('components/airgap/AirgapManagerView.js');
  globalThis.invoke = async () => { throw 'broken'; };
  for (const name of ['handleInstallAirgap', 'handleDownloadBundle']) {
    const state = store();
    let tree;
    const render = () => run(state, () => (tree = AirgapManagerView({})), false);
    render();
    find(tree, (n) => n.props.onClick?.name === name).props.onClick();
    await tick();
    render();
    const report = find(tree, (n) => n.type === 'div' && /^airgap\./.test(n.props.children));
    assert.match(report.props.className, /text-danger/);
  }
});
