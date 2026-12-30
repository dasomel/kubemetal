// Run: make test-frontend (or pnpm test:frontend).
// #412: what has not been read is "checking", not "stopped", in every view.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
const i18n = `export const useTranslation = () => ({ t: (key, params = {}) =>
  Object.entries(params).reduce((s, [k, v]) => s.replaceAll('{' + k + '}', v),
    globalThis.words[globalThis.language][key] ?? key) });`;

// Views rendered with stand-in hooks (a static render runs no effects).
const stubs = {
  useColima: `export const useColima = () => ({ ...globalThis.cluster, ...globalThis.hook });
    export const clusterChanged = () => {};`,
  usePrefect: `export const usePrefect = () => ({ status: null, failed: globalThis.prefectFailed,
    evalResults: [], evalError: null, ...globalThis.prefect });`,
  useDeployTarget: `export const useDeployTarget = () => {
    const target = globalThis.target !== undefined ? globalThis.target
      : globalThis.external
        ? { context: 'ext', namespace: 'ml',
            integration_level: globalThis.fullStack ? 'full-stack' : 'agent-only',
            bridge: { kind: 'verified', host: '1.2.3.4' } }
        : null;
    const managedContext = globalThis.managedContext !== undefined ? globalThis.managedContext : 'c';
    return { target, managedContext, isColima: target?.context === managedContext };
  }; export const useExternalTarget = () => false;
    export const useExternalFullStack = () => globalThis.fullStack === true;
    export const onDeployTargetSaved = () => () => {};`,
  useForwards: `export const useForwards = () => ({ forwards: globalThis.forwards ?? [],
    loaded: globalThis.forwardsLoaded !== false, failed: globalThis.forwardsFailed === true, refresh() {} });
    export const forwardsChanged = () => {};`,
  useServiceAccess: `export const useServiceAccess = () => ({ services: [], loaded: false,
    error: null, refresh: async () => {} });`,
  useMetrics: `export const useMetrics = () => ({ total_memory_gb: 32 });`,
  useHostPorts: `export const useHostPorts = () => ({ ports: {}, refresh: async () => {} });`,
  useModelHub: `export const useModelHub = () => ({ localModels: [], downloads: [] });`,
  useMlx: `export const useMlx = () => ({ mlxStatus: null, localModels: [] });`,
  useRegisteredModels: `export const useRegisteredModels = () => ({ models: [], refresh() {} });`,
  useProvisionError: `export const useProvisionError = () => ({ error: null, report() {} });`,
  kagentDiagnosticsStore: `export const useKagentDiagnosticsSnapshot = () => null;`,
  i18nContext: i18n,
};
const appOnly = Object.fromEntries(['Sidebar', 'Header', 'MetricsPanel', 'HealthSummaryPanel',
  'DeployTargetCard', 'StatusSummaryStrip', 'ModelHub', 'MlxStudio', 'PipelineView', 'DataView',
  'AccessConsole', 'KagentOpsView', 'AirgapManagerView']
  .map((name) => [name, `export const ${name} = () => null;`]));
appOnly.ErrorBoundary = `export const ErrorBoundary = ({ children }) => children;`;

registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    const name = specifier.split('/').pop();
    if (parent.endsWith('/App.js')) {
      if (appOnly[name]) return data(appOnly[name]);
      if (specifier === 'react') {
        // The dock is open: its lines are part of what the app says.
        return data(`export default {};
          export const useState = (v) => [v === false ? true : v, () => {}];
          export const useEffect = () => {};`);
      }
    }
    if (name === 'OrchestrationCard' && parent.endsWith('/PipelineView.js')) {
      return data(`export const OrchestrationCard = () => null;`);
    }
    if (stubs[name]) return data(stubs[name]);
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
const views = {
  app: await load('App.js', 'App'),
  control: await load('components/dashboard/ClusterControl.js', 'ClusterControl'),
  panel: await load('components/services/ProvisionPanel.js', 'ProvisionPanel'),
  pipeline: await load('components/pipeline/PipelineView.js', 'PipelineView'),
  orchestration: await load('components/pipeline/OrchestrationCard.js', 'OrchestrationCard'),
};
const up = { is_running: true, kubernetes_active: true, mlflow_ready: true, seaweedfs_ready: true,
  artifact_store_wired: true };
const down = { is_running: false, kubernetes_active: false };
const states = {
  checking: { status: null, failed: false },
  failedRead: { status: null, failed: true, error: 'invoke failed' },
  unread: { status: { ...down, status_probe_error: 'colima did not answer' }, failed: false },
  stopped: { status: down, failed: false },
  running: { status: up, failed: false },
};
const render = (view, state, language, props) => {
  Object.assign(globalThis, { cluster: states[state], language, prefectFailed: false });
  const html = renderToStaticMarkup(
    React.createElement(views[view === 'kagent' ? 'pipeline' : view], props));
  if (view === 'kagent') return html.split('<h3').at(-1);
  // Other stages of the pipeline wait for their own reasons: look at the infrastructure card.
  return view === 'pipeline' && state !== 'running'
    ? html.split('<h3')[1] : html;
};

for (const language of ['ko', 'en']) {
  const w = (key) => translations[language][key].replaceAll("'", '&#x27;');
  const stoppedWords = [w('cluster.stopped'), w('dashboard.lockedBootstrap'),
    w('dashboard.bannerBootstrap'), w('pipeline.infraWaiting'), w('pipeline.infraHintDashboard'),
    w('pipeline.kagentClusterStopped'), w('stack.notReady'),
    w('provision.prefectNotReady'), w('dock.clusterStopped'), w('orch.serverNotice')];

  test(`${language}: before the first answer every view says it is checking`, () => {
    for (const view of ['app', 'control', 'panel', 'pipeline', 'orchestration']) {
      const html = render(view, 'checking', language);
      assert.ok(html.includes(w('cluster.checking')), view);
      for (const word of stoppedWords) assert.ok(!html.includes(word), `${view}: ${word}`);
      // The training card of the pipeline has its own "waiting".
      if (view === 'orchestration') assert.ok(!html.includes(w('orch.waiting')), view);
    }
    // Nothing to start until it is known that nothing runs.
    assert.match(render('control', 'checking', language), /<button[^>]*disabled=""/);
  });

  test(`${language}: a state that was not read is neither checking nor stopped`, () => {
    for (const state of ['failedRead', 'unread']) {
      for (const view of ['app', 'control', 'panel', 'pipeline']) {
        const html = render(view, state, language);
        // The Prefect card has its own read; its stand-in has not answered.
        const own = view === 'app' || view === 'panel' ? 1 : 0;
        assert.ok(html.split(w('cluster.checking')).length - 1 <= own, `${state} ${view}`);
        for (const word of stoppedWords.slice(0, 7)) {
          assert.ok(!html.includes(word), `${state} ${view}: ${word}`);
        }
      }
      assert.ok(render('control', state, language).includes(w('cluster.unknown')));
    }
  });

  test(`${language}: stopped and running are shown as before`, () => {
    assert.ok(render('control', 'stopped', language).includes(w('cluster.stopped')));
    assert.ok(render('app', 'stopped', language).includes(w('dashboard.lockedBootstrap')));
    assert.ok(render('pipeline', 'stopped', language).includes(w('pipeline.infraHintDashboard')));
    assert.ok(render('control', 'running', language).includes(w('cluster.running')));
    assert.ok(render('panel', 'running', language).includes(w('stack.ready')));
    for (const state of ['checking', 'unread', 'failedRead', 'running']) {
      assert.ok(!render('app', state, language).includes(w('dashboard.lockedBootstrap')), state);
    }
  });

  test(`${language}: a Prefect read that failed is unknown, not waiting`, () => {
    Object.assign(globalThis, { cluster: states.running, language, prefectFailed: true });
    for (const view of ['panel', 'orchestration']) {
      const html = renderToStaticMarkup(React.createElement(views[view]));
      assert.ok(!html.includes(w('cluster.checking')), view);
      assert.ok(!html.includes(w('orch.serverNotice')), view);
    }
  });
}

// #412 L5, L7 and M1.
test('the reason is shown with an unread state', () => {
  assert.ok(render('app', 'unread', 'en').includes('colima did not answer'));
  assert.ok(render('app', 'failedRead', 'en').includes('invoke failed'));
});

test('a stopped Colima does not lock the panel of an external full-stack target (D26)', () => {
  const locked = translations.en['dashboard.lockedBootstrap'];
  globalThis.fullStack = true;
  assert.ok(!render('app', 'stopped', 'en').includes(locked));
  globalThis.fullStack = false;
  assert.ok(render('app', 'stopped', 'en').includes(locked));
});

test('an environment check that did not answer offers no install', () => {
  const w = (key) => translations.en[key];
  const card = (installed) => {
    Object.assign(globalThis, { language: 'en', prefect: { status: { server_ready: true,
      recent_runs: [], env_installed: installed, eval_env_installed: installed } } });
    const html = renderToStaticMarkup(React.createElement(views.orchestration));
    delete globalThis.prefect;
    return html;
  };
  const offers = ['orch.notInstalled', 'orch.installEnv', 'orch.installEvalEnvBtn'].map(w);
  for (const word of offers) {
    assert.ok(!card(null).includes(word), word);
    assert.ok(card(false).includes(word), word);
  }
  assert.ok(card(null).includes(w('orch.serverUnknown')));
});

// #412 D2 (seen in the app): with Colima hanging, the dashboard said "Not Ready" of a Prefect
// server that the pipeline, from the same read, called ready.
test('a Prefect server that was read as ready is never Not Ready for want of a forward', () => {
  const forward = [{ service: 'prefect', state: 'saved', port: 4200 }];
  for (const language of ['ko', 'en']) {
    const w = (key) => translations[language][key];
    const card = (ready, extra = {}) => {
      Object.assign(globalThis, { cluster: states.unread, language, ...extra,
        prefect: { status: { server_ready: ready, recent_runs: [] } } });
      const html = renderToStaticMarkup(React.createElement(views.panel));
      for (const key of ['prefect', 'forwards', 'forwardsFailed', 'forwardsLoaded']) {
        delete globalThis[key];
      }
      return html.split(w('provision.prefectOrchestration'))[1].split(w('provision.deployBtn'))[0];
    };
    const bare = card(true);
    assert.ok(bare.includes(`<span>${w('provision.prefectNotForwarded')}</span>`), language);
    assert.ok(!bare.includes(w('provision.prefectNotReady')) && !bare.includes('bg-success'));
    // Whether there is a forward was not read either: nothing is said about it.
    const unknown = card(true, { forwardsFailed: true });
    assert.ok(unknown.includes(`<span>${w('provision.prefectReady')}</span>`), language);
    assert.ok(!unknown.includes('bg-success'));
    // Nor before the list was read at all.
    const unloaded = card(true, { forwardsLoaded: false });
    assert.ok(unloaded.includes(`<span>${w('provision.prefectReady')}</span>`), language);
    assert.ok(!unloaded.includes('bg-success'));
    // A forward to another target says so, and is no green light.
    const elsewhere = card(true, { forwards: [{ ...forward[0], state: 'other_target' }] });
    assert.ok(elsewhere.includes(w('forward.otherTarget')) && elsewhere.includes('bg-warning'));
    assert.ok(!elsewhere.includes('bg-success'), language);
    const forwarded = card(true, { forwards: forward });
    assert.ok(forwarded.includes(`<span>${w('provision.prefectReady')}</span>`));
    assert.ok(forwarded.includes('bg-success'));
    // Read as not ready: that is what was read.
    assert.ok(card(false).includes(`<span>${w('provision.prefectNotReady')}</span>`), language);
  }
});

// #412: why `colima status` did not answer, in the user's language, wherever "unknown" is.
test('a colima status without an answer is said in both languages', () => {
  const code = `kubectl_timeout:${JSON.stringify({ op: 'colima_status', target: 'colima/km',
    seconds: 20, check: 'colima status --profile km', reported: '' })}`;
  states.silent = { status: { ...down, status_probe_error: code }, failed: false };
  for (const language of ['ko', 'en']) {
    const sentence = translations[language]['kubectl.timeout.colima_status']
      .replace('{target}', 'colima/km').replace('{seconds}', 20)
      .replace('{check}', 'colima status --profile km');
    for (const view of ['app', 'pipeline']) {
      const html = render(view, 'silent', language);
      assert.ok(html.includes(sentence.replaceAll("'", '&#x27;')), `${language} ${view}: ${html}`);
      assert.ok(!html.includes('kubectl_timeout'), view);
    }
  }
  assert.ok(render('pipeline', 'failedRead', 'en').includes('invoke failed'));
});

// #412: one line says that neither MLflow nor its storage was read.
test('the MLflow card says unknown once', () => {
  for (const language of ['ko', 'en']) {
    const w = (key) => translations[language][key];
    const card = render('panel', 'unread', language)
      .split(w('provision.mlflowTracking'))[1].split(w('provision.seaweedfsStorage'))[0];
    assert.equal(card.split(w('provision.stackUnknown')).length - 1, 1, card);
  }
});

// #412: the screen had said "still running"; what became of it follows with the status.
test('a start that failed after the wait is shown on the dashboard', () => {
  states.late = { status: { ...down, vm_change_error: 'colima start: no space left' }, failed: false };
  for (const language of ['ko', 'en']) {
    const html = render('app', 'late', language);
    assert.ok(html.includes('colima start: no space left'), language);
    const said = translations[language]['cluster.lateFailure'].split('{error}')[0];
    assert.ok(said.length > 0 && html.includes(said.replaceAll("'", '&#x27;')), html);
    assert.ok(!render('app', 'stopped', language).includes('cluster.lateFailure'));
  }
});

// #412 D2 (seen in the app): the card said "stopped" and offered Start while a start ran.
test('a start or stop that still runs is shown as such and offers no other', () => {
  for (const [op, status] of [['start_cluster', down], ['stop_cluster', up]]) {
    states.changing = { status: { ...status, vm_change_running: op }, failed: false };
    for (const language of ['ko', 'en']) {
      const w = (key) => translations[language][key];
      for (const props of [undefined, { compact: true }]) {
        const html = render('control', 'changing', language, props);
        assert.ok(html.includes(w(`cluster.changing.${op}`)), `${language} ${op}: ${html}`);
        assert.ok(!html.includes(`<span>${w('cluster.stopped')}</span>`));
        // The compact card of a stopped VM has no button.
        const buttons = html.match(/<button[^>]*>/g) ?? [];
        assert.ok(buttons.every((button) => button.includes('disabled=""')), html);
      }
    }
  }
});

// #412 M3: a colima that never ends would leave both buttons disabled with no way out shown.
test('a change past its wait shows the pid and how to end it', () => {
  for (const [op, status] of [['start_cluster', down], ['stop_cluster', up], ['other', down]]) {
    for (const language of ['ko', 'en']) {
      for (const props of [undefined, { compact: true }]) {
        states.overdue = { status: { ...status, vm_change_running: op,
          vm_change_overdue_pid: 4321, vm_change_running_seconds: 5430 }, failed: false };
        const html = render('control', 'overdue', language, props);
        assert.ok(html.includes('ps -p 4321'), `${language} ${op}`);
        // #419: how long it has been running, not that a wait is over.
        assert.ok(html.includes(language === 'ko' ? '90분째' : 'for 90 min'), html);
        // colima leads its own group: ending only its pid would leave what it started, and the
        // guard would allow a second start beside that.
        assert.ok(html.includes('kill -- -4321') && html.includes('pgrep -g 4321'), html);
        assert.ok(html.includes(language === 'ko' ? '반쯤' : 'half'), html);
        assert.ok(!html.includes('cluster.changing'), html);
        states.overdue.status.vm_change_overdue_pid = null;
        assert.ok(!render('control', 'overdue', language, props).includes('kill '));
      }
    }
  }
});

// #419: every screen tells the same state of the cluster and the stack.
const { HealthSummaryView } = await import(new URL('components/dashboard/HealthSummaryPanel.js', output));
const stack = (patch) => ({ is_running: true, kubernetes_active: true, mlflow_ready: false,
  seaweedfs_ready: false, artifact_store_wired: false, mlflow_progressing: false,
  seaweedfs_progressing: false, stack_provisioned: true, ...patch });
const both = { mlflow_ready: true, seaweedfs_ready: true };
// [state, what the hook says, pipeline words, dashboard card word, banner]
const matrix = {
  notDeployed: [{ status: stack({ stack_provisioned: false }) },
    'pipeline.infraNotDeployed', 'stack.notDeployed', 'dashboard.bannerProvision'],
  rollingOut: [{ status: stack({ artifact_store_wired: true, mlflow_progressing: true,
    seaweedfs_progressing: true }) },
    'pipeline.infraRollingOut', 'stack.rollingOut', 'dashboard.bannerRollingOut'],
  mlflowRolling: [{ status: stack({ artifact_store_wired: true, seaweedfs_ready: true,
    mlflow_progressing: true }) }, 'pipeline.infraRollingOut',
    ['stack.rollingOut', 'stack.ready'], 'dashboard.bannerRollingOut'],
  seaweedRolling: [{ status: stack({ artifact_store_wired: true, mlflow_ready: true,
    seaweedfs_progressing: true }) }, 'pipeline.infraRollingOut',
    ['stack.ready', 'stack.rollingOut'], 'dashboard.bannerRollingOut'],
  // One on its way and the other down is no rollout.
  rollingAndDown: [{ status: stack({ artifact_store_wired: true, mlflow_progressing: true }) },
    'pipeline.infraRunningPending', ['stack.rollingOut', 'stack.notReady'],
    'dashboard.bannerProvision'],
  withoutMlflow: [{ status: stack({ artifact_store_wired: true, seaweedfs_ready: true }) },
    'pipeline.infraRunningPending', ['stack.notReady', 'stack.ready'], 'dashboard.bannerProvision'],
  withoutSeaweed: [{ status: stack({ artifact_store_wired: true, mlflow_ready: true }) },
    'pipeline.infraRunningPending', ['stack.ready', 'stack.notReady'], 'dashboard.bannerProvision'],
  // A new rollout beside available replicas: it serves.
  readyAndProgressing: [{ status: stack({ ...both, artifact_store_wired: true,
    mlflow_progressing: true }) }, 'pipeline.infraReady', 'stack.ready', 'dashboard.bannerReady'],
  // What a read observed counts before what was asked for.
  observedStop: [{ status: { ...down, vm_change_running: 'stop_cluster' },
    requested: 'start_cluster' }, 'cluster.changing.stop_cluster',
    'cluster.changing.stop_cluster', 'dashboard.banner.stopping'],
  wiredNotReady: [{ status: stack({ artifact_store_wired: true }) },
    'pipeline.infraRunningPending', 'stack.notReady', 'dashboard.bannerProvision'],
  stackReady: [{ status: stack({ ...both, artifact_store_wired: true }) },
    'pipeline.infraReady', 'stack.ready', 'dashboard.bannerReady'],
  // Without K3s nothing was asked about the deployments.
  noK3s: [{ status: stack({ kubernetes_active: false, stack_provisioned: false }) },
    'pipeline.infraNoK3s', 'stack.noK3s', 'stack.noK3sAdvice'],
  stackUnread: [{ status: stack({ stack_probe_error: 'refused' }) },
    'pipeline.infraUnknown', 'provision.stackUnknown', 'dashboard.bannerStackUnknown'],
  notRead: [{ status: null }, 'cluster.checking', 'cluster.checking', 'dashboard.bannerChecking'],
  vmStopped: [{ status: down }, 'pipeline.infraWaiting', 'cluster.stopped', 'dashboard.bannerBootstrap'],
  // The click, before any read has seen it.
  clickedStart: [{ status: down, requested: 'start_cluster' },
    'cluster.changing.start_cluster', 'cluster.changing.start_cluster', 'dashboard.banner.starting'],
  clickedStop: [{ status: stack({ ...both, artifact_store_wired: true }), requested: 'stop_cluster' },
    'cluster.changing.stop_cluster', 'cluster.changing.stop_cluster', 'dashboard.banner.stopping'],
  // Seen by a read, also while `colima status` answers nothing.
  starting: [{ status: { ...down, status_probe_error: 'no answer', vm_change_running: 'start_cluster' } },
    'cluster.changing.start_cluster', 'cluster.changing.start_cluster', 'dashboard.banner.starting'],
  stopping: [{ status: { ...down, vm_change_running: 'stop_cluster' } },
    'cluster.changing.stop_cluster', 'cluster.changing.stop_cluster', 'dashboard.banner.stopping'],
  // Another target was saved: the stack that was read is the previous namespace's.
  savedTarget: [{ status: stack({}), stackOutdated: true },
    'cluster.checking', 'cluster.checking', 'dashboard.bannerStackChecking'],
};
for (const [name, [hook]] of Object.entries(matrix)) states[name] = { failed: false, ...hook };

const health = { correlation_id: 'x', colima: up, colima_error: null, guardrails: null,
  guardrails_error: null, kagent: null, kagent_error: null, deploy_target: null,
  deploy_target_error: null, overall: 'healthy',
  overall_detail: { status: 'ready', cause_code: null, cause_detail: null },
  components: Object.fromEntries(['colima', 'guardrails', 'kagent'].map((k) =>
    [k, { status: 'ready', cause_code: null, cause_detail: null }])) };

for (const language of ['ko', 'en']) {
  const w = (key) => translations[language][key].replaceAll("'", '&#x27;');
  test(`${language}: dashboard and pipeline tell the same state`, () => {
    for (const [name, [, pipeline, card, banner]] of Object.entries(matrix)) {
      for (const key of [pipeline, ...[card].flat(), banner]) assert.ok(translations[language][key], key);
      const infra = render('pipeline', name, language);
      assert.ok(infra.includes(`>${w(pipeline)}<`), `${name} pipeline: ${infra}`);
      const panel = render('panel', name, language);
      const words = [card].flat();
      for (const [index, [from, to]] of [['provision.mlflowTracking', 'provision.seaweedfsStorage'],
        ['provision.seaweedfsStorage', 'provision.macGpuBridge']].entries()) {
        const part = panel.split(w(from))[1].split(w(to))[0];
        const word = words[index] ?? words[0];
        assert.ok(part.includes(`<span>${w(word)}</span>`), `${name} ${from}: ${part}`);
        // A green dot exactly where the card says ready.
        assert.equal(part.includes(`bg-success"></span><span>${w(word)}</span>`),
          word === 'stack.ready', `${name} ${from}: ${part}`);
      }
      // The wiring line only for a stack whose deployments were read.
      const readStack = card !== 'stack.noK3s' && words[0].startsWith('stack.');
      assert.equal(panel.includes(w('provision.seaweedWired'))
        || panel.includes(w('provision.seaweedPending')), readStack, `${name}: wiring line`);
      assert.equal(infra.includes(w('pipeline.infraHintProvision').replaceAll('&', '&amp;')),
        ['pipeline.infraRunningPending', 'pipeline.infraNotDeployed'].includes(pipeline), name);
      assert.ok(render('app', name, language).includes(w(banner)), `${name} banner`);
    }
  });

  // #419: the card alone said "starting"; the order against "unknown" and the dot colour too.
  test(`${language}: the card shows a change before the unread state, as a warning`, () => {
    for (const name of ['starting', 'stopping', 'clickedStart', 'clickedStop']) {
      for (const props of [undefined, { compact: true }]) {
        const html = render('control', name, language, props);
        const word = w(matrix[name][2]);
        assert.ok(html.includes(`bg-warning"></span><span>${word}</span>`), `${name}: ${html}`);
        assert.ok(!html.includes(w('cluster.unknown')), name);
        const buttons = html.match(/<button[^>]*>/g) ?? [];
        assert.ok(buttons.every((button) => button.includes('disabled=""')), `${name}: ${html}`);
      }
    }
    assert.ok(render('control', 'stopped', language).includes('bg-danger"></span>'));
    assert.ok(render('control', 'running', language).includes('bg-success"></span>'));
    assert.ok(render('control', 'unread', language).includes('bg-inkFaint"></span>'));
  });

  test(`${language}: the health summary shows no verdict while Colima changes`, () => {
    globalThis.language = language;
    const state = { summary: health, error: null, fetchedAt: null, loading: false, stale: false,
      outdated: false };
    const html = renderToStaticMarkup(React.createElement(HealthSummaryView,
      { state, onRefresh() {}, changing: 'start_cluster' }));
    assert.ok(html.includes(w('cluster.changing.start_cluster')), html);
    assert.ok(!html.includes(w('health.state.ready')) && !html.includes('bg-success'), html);
  });

  test(`${language}: a VM without K3s says what to do on every screen`, () => {
    for (const view of ['app', 'pipeline', 'panel']) {
      assert.ok(render(view, 'noK3s', language).includes(w('stack.noK3sAdvice')), view);
    }
    const kagent = render('kagent', 'noK3s', language);
    assert.ok(kagent.includes(w('stack.noK3s')) && !kagent.includes(w('pipeline.kagentCheckTab')));
    globalThis.language = language;
    const state = { summary: { ...health, colima: states.noK3s.status }, error: null,
      fetchedAt: null, loading: false, stale: false, outdated: false };
    const summary = renderToStaticMarkup(React.createElement(HealthSummaryView,
      { state, onRefresh() {} }));
    for (const key of ['health.colima.mlflow', 'health.colima.artifactStore']) {
      assert.ok(!summary.includes(w(key)), key);
    }
  });

  test(`${language}: the kagent stage and the dock follow a change`, () => {
    assert.ok(render('kagent', 'stopping', language).includes('bg-warning'));
    assert.ok(render('kagent', 'running', language).includes('bg-inkFaint'));
    const app = render('app', 'clickedStop', language);
    assert.equal(app.split(w('dashboard.banner.stopping')).length - 1, 2, 'banner and dock');
    // A stop keeps the layout of a running cluster: the small card.
    assert.ok(!app.includes(w('cluster.vmSpecLabel')));
    assert.ok(render('app', 'stopped', language).includes(w('cluster.vmSpecLabel')));
  });

  test(`${language}: the card keeps the stop button during a stop, and the K3s dot is honest`, () => {
    for (const props of [undefined, { compact: true }]) {
      const html = render('control', 'stopping', language, props);
      assert.ok(html.includes(w(props ? 'cluster.stop' : 'cluster.stopBtn')), html);
      assert.ok(!html.includes(w('cluster.startBtn')), html);
      assert.ok(html.includes('w-1.5 h-1.5 rounded-full bg-inkFaint'), html);
      assert.ok(render('control', 'running', language, props)
        .includes('w-1.5 h-1.5 rounded-full bg-success'));
    }
    // A deploy into this Colima: not to be stopped under it.
    globalThis.hook = { deployingColima: true };
    const blocked = render('control', 'running', language);
    delete globalThis.hook;
    assert.match(blocked, /<button[^>]*disabled=""/);
    assert.doesNotMatch(render('control', 'running', language), /<button[^>]*disabled=""/);
  });

  // D26, #387: an external target is deployed to and forwarded from whatever Colima does.
  test(`${language}: the panel blocks only what a command conflicts with`, () => {
    const renderPanel = (state, extra) => {
      Object.assign(globalThis, extra);
      const html = render('panel', state, language);
      for (const key of Object.keys(extra)) delete globalThis[key];
      return html;
    };
    const enabled = (html, label) => {
      const tag = [...html.matchAll(/<button\b[^>]*>[\s\S]*?<\/button>/g)]
        .find((m) => m[0].includes(label));
      assert.ok(tag, `button "${label}" missing in ${html}`);
      return !/<button[^>]*\bdisabled=/.test(tag[0].slice(0, tag[0].indexOf('>') + 1));
    };
    const buttons = (html) => [
      enabled(html, w('provision.deployBtn')),
      enabled(html, w('provision.restartForwardingAction')),
      enabled(html, w('provision.stopForwardingBtn')),
    ];
    const check = (state, extra) => buttons(renderPanel(state, extra));
    const forwards = [{ service: 'mlflow', state: 'saved', port: 5001 }];
    // [deploy, start forwarding, stop forwarding] enabled
    assert.deepEqual(check('starting', { external: true, fullStack: true, forwards }),
      [true, true, true]);
    assert.deepEqual(check('starting', { external: true, fullStack: false, forwards }),
      [false, true, true]);
    // While target or managedContext is unloaded/failed, fail safe to Colima with no false L1 notice.
    const unloadedHtml = renderPanel('starting', { target: null, managedContext: null, forwards });
    assert.ok(!unloadedHtml.includes(w('deployTarget.l1ProvisionBlocked')));
    assert.deepEqual(buttons(unloadedHtml), [false, false, true]);
    assert.deepEqual(check('starting', { forwards }), [false, false, true]);
    assert.deepEqual(check('running', { forwards }), [true, true, true]);
    assert.deepEqual(check('running', { forwards, hook: { deploying: true } }),
      [false, false, false]);
  });

  test(`${language}: the Prefect card follows Colima only for the Colima target`, () => {
    const prefect = { status: { server_ready: true, recent_runs: [] } };
    const forwards = [{ service: 'prefect', state: 'saved', port: 4200 }];
    const card = (state, external) => {
      Object.assign(globalThis, { prefect, forwards, external });
      const html = render('panel', state, language);
      for (const key of ['prefect', 'forwards', 'external']) delete globalThis[key];
      return html.split(w('provision.prefectOrchestration'))[1].split(w('provision.deployBtn'))[0];
    };
    for (const [state, word] of [['stopping', 'cluster.changing.stop_cluster'],
      ['noK3s', 'stack.noK3s']]) {
      const own = card(state, false);
      assert.ok(own.includes(`<span>${w(word)}</span>`) && !own.includes('bg-success'), own);
      const other = card(state, true);
      assert.ok(other.includes(`<span>${w('provision.prefectReady')}</span>`), other);
      assert.ok(other.includes('bg-success'), other);
    }
  });

  test(`${language}: an error of the target saved before is not shown`, () => {
    states.otherError = { failed: false, stackOutdated: true,
      status: stack({ stack_probe_error: 'old namespace refused' }) };
    assert.ok(!render('panel', 'otherError', language).includes('old namespace refused'));
    states.otherError.stackOutdated = false;
    assert.ok(render('panel', 'otherError', language).includes('old namespace refused'));
  });

  test(`${language}: state words are in the app's language`, () => {
    if (language !== 'ko') return;
    for (const key of ['stack.ready', 'stack.notReady', 'cluster.running', 'cluster.stopped',
      'provision.prefectReady', 'provision.prefectNotReady', 'cluster.k3sEnabled',
      'cluster.k3sDisabled', 'cluster.k3sInactive']) {
      assert.match(translations.ko[key], /[가-힣]/, key);
    }
  });
}
