// Run: make test-frontend (or pnpm test:frontend).
// #387: after the deploy target changes, forwards still going elsewhere are named as such.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

// The real components with stand-in hooks: a static render runs no effects, so no IPC happens.
const stubs = {
  useColima: `export const useColima = () => ({ status: { is_running: globalThis.clusterRunning,
    kubernetes_active: globalThis.clusterRunning }, loading: false, portForwardStatus: null });`,
  useDeployTarget: `export const useDeployTarget = () => ({ target: null, managedContext: 'c',
    isColima: true }); export const useExternalTarget = () => false;
    export const onDeployTargetSaved = (fn) => { globalThis.saved.push(fn); return () => {}; };`,
  useStaleForwards: `export const useStaleForwards = () => ({ stale: globalThis.stale, refresh() {} });`,
  useServiceAccess: `export const useServiceAccess = () => ({ services: globalThis.services,
    loaded: true, loading: false, error: null, refresh() {} });`,
  usePrefect: `export const usePrefect = () => ({ status: { server_ready: true }, evalResults: [] });`,
  useHostPorts: `export const useHostPorts = () => ({ ports: {}, urlFor: (k) => 'http://' + k,
    refresh() {} });`,
  useModelHub: `export const useModelHub = () => ({ localModels: [], downloads: [] });`,
  useMlx: `export const useMlx = () => ({ mlxStatus: null });`,
  useRegisteredModels: `export const useRegisteredModels = () => ({ models: [], loading: false,
    error: null, refresh() {} });`,
  OrchestrationCard: `export const OrchestrationCard = () => null;`,
  i18nContext: `export const useTranslation = () => ({ t: (key, params = {}) =>
    Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', v),
      globalThis.words[globalThis.language][key] ?? key) });`,
};
const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  // The two hooks under test get a react whose effects the test runs by hand.
  if (/\/hooks\/use(StaleForwards|ServiceAccess)\.js$/.test(parent)) {
    if (specifier === 'react') return data(`export const useState = (v) => [v, () => {}];
      export const useCallback = (fn) => fn;
      export const useEffect = (effect) => { globalThis.effects.push(effect); };`);
    if (specifier === '@tauri-apps/api/core') {
      return data('export const invoke = async (name) => { globalThis.calls.push(name); return []; };');
    }
  }
  const stub = stubs[specifier.split('/').pop()];
  if (stub && parent.startsWith(output)) {
    return data(stub);
  }
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
globalThis.words = translations;
const load = async (path, name) => (await import(new URL(path, output)))[name];
const ProvisionPanel = await load('components/services/ProvisionPanel.js', 'ProvisionPanel');
const AccessConsole = await load('components/access/AccessConsole.js', 'AccessConsole');
const PipelineView = await load('components/pipeline/PipelineView.js', 'PipelineView');

const texts = {
  en: {
    notice: 'Port forwarding still goes to the previous target (old-ctx), not the saved deploy target. '
      + 'To switch, stop forwarding on the Dashboard, then start it again.',
    label: 'previous target',
    status: 'Forwarded to the previous target',
    hidden: 'S3 credentials are not shown: the saved target&#x27;s do not belong to this forward.',
    startHint: 'Start port forwarding from Dashboard',
  },
  ko: {
    notice: '포트포워딩이 저장된 배포 대상이 아니라 이전 대상(old-ctx)에 연결되어 있습니다. '
      + '바꾸려면 대시보드에서 포워딩을 정지한 뒤 다시 시작하세요.',
    label: '이전 대상',
    status: '이전 대상으로 연결됨',
    hidden: 'S3 자격 증명을 표시하지 않습니다. 저장된 대상의 값은 이 포워드의 것이 아닙니다.',
    startHint: '대시보드에서 포트포워딩 시작',
  },
};
const stale = ['mlflow', 'seaweedfs-s3', 'prefect', 'kagent-ui']
  .map((service) => ({ service, target: 'old-ctx' }));
const access = (service, health) => ({ service, health, url: `http://${service}`,
  credential_hint: null, credentials: [] });
const count = (html, text) => html.split(text).length - 1;

function render(Component, language, changed) {
  Object.assign(globalThis, {
    language,
    clusterRunning: true,
    stale: changed ? stale : [],
    services: ['MLflow', 'SeaweedFS S3 API'].map((s) => access(s, changed ? 'other_target' : 'ok')),
  });
  return renderToStaticMarkup(React.createElement(Component));
}

for (const [language, text] of Object.entries(texts)) {
  test(`${language}: the provisioning card names the previous target, its link and Prefect`, () => {
    const html = render(ProvisionPanel, language, true);
    assert.equal(count(html, text.notice), 1);
    // The MLflow link and the Prefect state.
    assert.equal(count(html, `>${text.label}<`), 2);
    assert.ok(!render(ProvisionPanel, language, false).includes(text.label));
  });

  test(`${language}: the access console does not report them as reachable`, () => {
    const html = render(AccessConsole, language, true);
    assert.equal(count(html, text.notice), 1);
    assert.equal(count(html, text.status), 2);
    assert.equal(count(html, text.hidden), 1);
    assert.ok(!html.includes(text.startHint));
    const same = render(AccessConsole, language, false);
    for (const gone of [text.notice, text.status, text.hidden]) assert.ok(!same.includes(gone));
  });

  test(`${language}: the pipeline drops the kagent UI link of the previous target`, () => {
    const html = render(PipelineView, language, true);
    assert.equal(count(html, text.notice), 1);
    assert.ok(!html.includes('kagent UI'));
    const same = render(PipelineView, language, false);
    assert.ok(same.includes('kagent UI') && !same.includes(text.notice));
  });
}

test('forwarding can be stopped while the newly saved cluster is not running', () => {
  const stopButton = (changed) => {
    render(ProvisionPanel, 'en', changed);
    globalThis.clusterRunning = false;
    const html = renderToStaticMarkup(React.createElement(ProvisionPanel));
    const end = html.indexOf(translations.en['provision.stopForwardingBtn']);
    return html.slice(html.lastIndexOf('<button', end), end);
  };
  assert.ok(stopButton(false).includes('disabled=""'));
  assert.ok(!stopButton(true).includes('disabled=""'));
});

test('saving a deploy target reads the forwards and the service links again', async () => {
  for (const [name, command] of [['useStaleForwards', 'get_stale_forwards'],
    ['useServiceAccess', 'get_service_access']]) {
    Object.assign(globalThis, { calls: [], effects: [], saved: [] });
    (await load(`hooks/${name}.js`, name))();
    globalThis.effects.forEach((effect) => effect());
    globalThis.calls.length = 0;
    assert.equal(globalThis.saved.length, 1, name);
    globalThis.saved[0]();
    assert.deepEqual(globalThis.calls, [command]);
  }
});
