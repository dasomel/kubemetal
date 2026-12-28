// Run: make test-frontend (or pnpm test:frontend).
// #413: the deploy target hooks, driven through a small stand-in for React's state.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const stubs = {
  react: `let slots = [], at = 0, effects = [];
    export const useState = (initial) => {
      const i = at++;
      if (!(i in slots)) slots[i] = typeof initial === 'function' ? initial() : initial;
      return [slots[i], (next) => { slots[i] = typeof next === 'function' ? next(slots[i]) : next; }];
    };
    export const useCallback = (fn) => fn;
    export const useSyncExternalStore = (_, get) => get();
    export const useEffect = (effect) => { effects.push(effect); };
    export const useRef = (initial) => {
      const i = at++;
      if (!(i in slots)) slots[i] = { current: initial };
      return slots[i];
    };
    globalThis.render = (hook) => { at = 0; effects = []; return hook(); };
    globalThis.mount = (hook) => { slots = []; globalThis.render(hook); effects.forEach((e) => e()); };`,
  core: 'export const invoke = (...args) => globalThis.invoke(...args);',
  dialog: 'export const ask = async (m, o) => globalThis.ask(m, o); export const message = async (m) => globalThis.said.push(m);',
  i18n: 'export const useTranslation = () => ({ t: (...args) => globalThis.t(...args) });',
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  const stub = specifier === 'react' && /\/(hooks\/|lib\/sharedRead)/.test(parent) ? 'react'
    : specifier === '@tauri-apps/api/core' ? 'core'
    : specifier.endsWith('/dialog') ? 'dialog'
    : specifier.endsWith('/i18nContext') ? 'i18n' : null;
  if (stub) return { url: `data:text/javascript,${encodeURIComponent(stubs[stub])}`, shortCircuit: true };
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { useDeployTarget } = await import(new URL('hooks/useDeployTarget.js', output));
const { useColima } = await import(new URL('hooks/useColima.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));

globalThis.said = [];
globalThis.ask = async () => true;
globalThis.t = (key, params = {}) => Object.entries(params).reduce(
  (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
  translations.en[key] ?? key,
);
const tick = () => new Promise((resolve) => setImmediate(resolve));
const saved = {
  context: 'ext', namespace: 'kubemetal', storage_class: null, image_registry: null,
  integration_level: 'full-stack',
  bridge: { kind: 'unverified', candidates: ['10.0.0.1'], reason_code: 'namespace_missing', detail: 'kubemetal' },
};

/** The hook with the saved target loaded; `answers` are the other commands. */
async function deployHook(answers) {
  globalThis.invoke = async (command, args) => {
    if (command === 'get_deploy_target') return structuredClone(saved);
    if (command === 'get_managed_colima_context') return 'managed';
    if (command === 'list_kubeconfig_contexts') return ['ext', 'other'];
    return answers[command](args);
  };
  globalThis.mount(useDeployTarget);
  await tick();
  return () => globalThis.render(useDeployTarget);
}

test('a detection result is not put on a target picked meanwhile', async () => {
  let answer;
  const hook = await deployHook({ detect_host_bridge: () => new Promise((resolve) => { answer = resolve; }) });
  const detecting = hook().detectBridge();
  hook().selectContext('other');
  answer({ kind: 'verified', host: '10.0.0.1' });
  await detecting;
  assert.equal(hook().target.context, 'other');
  assert.equal(hook().target.bridge.kind, 'unverified');
});

test('a detection that failed says so, without telling to press Detect', async () => {
  const hook = await deployHook({ detect_host_bridge: () => Promise.reject('kubectl get nodes failed: x') });
  await hook().detectBridge();
  const { bridge } = hook().target;
  assert.deepEqual([bridge.reason_code, bridge.detail], ['detect_failed', 'kubectl get nodes failed: x']);
});

const summary = { context: 'ext', namespace: 'kubemetal', operation_id: 'op', risk_class: 'external' };
for (const [name, error, reason] of [
  ['failed', 'kubectl apply failed: x', 'namespace_create_failed'],
  ['cut', 'kubectl_timeout:{"op":"apply"}', 'namespace_create_unknown'],
]) {
  test(`a ${name} creation has its own state and keeps the candidates`, async () => {
    const hook = await deployHook({
      describe_deploy_operation: async () => summary,
      create_target_namespace: () => Promise.reject(error),
    });
    await hook().createNamespace();
    const { bridge } = hook().target;
    assert.deepEqual([bridge.reason_code, bridge.detail, bridge.candidates], [reason, error, ['10.0.0.1']]);
  });
}

test('a refused namespace at provisioning is a sentence', async () => {
  globalThis.invoke = () => Promise.reject('invalid_target:{"field":"namespace","value":"-A"}');
  const reported = [];
  const hook = () => useColima((error) => reported.push(error));
  globalThis.render(hook).provisionStack(summary);
  await tick();
  const shown = reported.at(-1);
  assert.ok(shown.includes("'-A'") && !shown.includes('invalid_target'), shown);
  assert.ok(!globalThis.said.at(-1).includes('invalid_target'));
});

// #415: a result, verified or not, belongs to the namespace and registry it was found for.
for (const [name, patch] of [['namespace', { namespace: 'team' }], ['registry', { image_registry: 'mirror.local' }]]) {
  test(`changing the ${name} drops the bridge and preflight results`, async () => {
    const hook = await deployHook({
      detect_host_bridge: async () => ({ kind: 'verified', host: '10.0.0.1' }),
      preflight_deploy_target: async () => ({ blockers: [] }),
      save_deploy_target: async ({ target }) => target,
    });
    await hook().detectBridge();
    await hook().runPreflight();
    assert.equal(hook().target.bridge.kind, 'verified');
    assert.ok(hook().preflight);
    // Another field says nothing about the address.
    hook().patchTarget({ storage_class: 'nfs' });
    assert.equal(hook().target.bridge.kind, 'verified');
    hook().patchTarget(patch);
    assert.deepEqual([hook().target.bridge.kind, hook().target.bridge.reason_code], ['unverified', 'not_probed']);
    assert.equal(hook().preflight, null);
    let stored;
    const invoke = globalThis.invoke;
    globalThis.invoke = (command, args) => {
      if (command === 'save_deploy_target') stored = args.target;
      return invoke(command, args);
    };
    await hook().save();
    assert.equal(stored.bridge.kind, 'unverified');
  });
}

test('results asked before a change are not shown after it', async () => {
  const answers = {};
  const later = (name) => (args) => new Promise((resolve) => { answers[name] = { resolve, args }; });
  const hook = await deployHook({ detect_host_bridge: later('bridge'), preflight_deploy_target: later('preflight') });
  hook().patchTarget({ image_registry: 'mirror.local' });
  const detecting = hook().detectBridge();
  const checking = hook().runPreflight();
  assert.equal(answers.bridge.args.imageRegistry, 'mirror.local');
  hook().patchTarget({ image_registry: 'other.local' });
  answers.bridge.resolve({ kind: 'verified', host: '10.0.0.1' });
  answers.preflight.resolve({ blockers: [] });
  await Promise.all([detecting, checking]);
  assert.equal(hook().target.bridge.kind, 'unverified');
  assert.equal(hook().preflight, null);
});

test('nothing says it is creating before the user agrees', async () => {
  let agree, hook, finish;
  const asked = [];
  globalThis.ask = (text, options) => {
    asked.push(options);
    return new Promise((resolve) => { agree = resolve; });
  };
  hook = await deployHook({
    describe_deploy_operation: async () => summary,
    create_target_namespace: () => new Promise((resolve) => { finish = resolve; }),
    detect_host_bridge: async () => ({ kind: 'verified', host: '10.0.0.1' }),
  });
  const creating = hook().createNamespace();
  await tick();
  assert.equal(hook().busy, 'confirm');
  assert.deepEqual([asked[0].okLabel, asked[0].cancelLabel], ['Proceed', 'Cancel']);
  agree(true);
  await tick();
  assert.equal(hook().busy, 'namespace');
  finish();
  await creating;
  assert.equal(hook().busy, null);
  globalThis.ask = async () => true;
});

// #415: a result is compared with what it was found for, so a typo taken back costs nothing.
for (const [name, field, typed, was] of [
  ['namespace', 'namespace', 'kubemeta', 'kubemetal'],
  ['registry', 'image_registry', 'm', null],
]) {
  test(`a ${name} typed and taken back keeps the results`, async () => {
    const hook = await deployHook({
      detect_host_bridge: async () => ({ kind: 'verified', host: '10.0.0.1' }),
      preflight_deploy_target: async () => ({ blockers: [] }),
    });
    await hook().detectBridge();
    await hook().runPreflight();
    hook().patchTarget({ [field]: typed });
    assert.equal(hook().target.bridge.kind, 'unverified');
    assert.equal(hook().preflight, null);
    hook().patchTarget({ [field]: `${typed}x` });
    hook().patchTarget({ [field]: was });
    assert.deepEqual(hook().target.bridge, { kind: 'verified', host: '10.0.0.1' });
    assert.ok(hook().preflight);
    // Another context starts with nothing, also when picked back.
    hook().selectContext('other');
    hook().selectContext('ext');
    hook().patchTarget({ namespace: 'team' });
    hook().patchTarget({ namespace: 'kubemetal' });
    assert.equal(hook().target.bridge.kind, 'unverified');
    assert.equal(hook().preflight, null);
  });
}

// #415: the newest result asked for some values is theirs, also when the card had moved on.
const verified = { kind: 'verified', host: '10.0.0.1' };
const unreachable = { kind: 'unverified', candidates: ['10.0.0.1'], reason_code: 'unreachable_from_cluster', detail: 'x' };

/** The hook whose detections answer when the test says, in the order they were asked. */
async function detecting() {
  const answers = [];
  let stored;
  const hook = await deployHook({
    detect_host_bridge: () => new Promise((resolve) => answers.push(resolve)),
    save_deploy_target: async ({ target }) => (stored = target),
  });
  const saved = async () => {
    await hook().save();
    return stored.bridge;
  };
  return { hook, answers, saved };
}

test('a result that lands while the card shows other values replaces the older one', async () => {
  const { hook, answers, saved } = await detecting();
  const first = hook().detectBridge();
  answers[0](verified);
  await first;
  const again = hook().detectBridge();
  hook().patchTarget({ namespace: 'team' });
  answers[1](unreachable);
  await again;
  assert.equal(hook().target.bridge.reason_code, 'not_probed');
  hook().patchTarget({ namespace: 'kubemetal' });
  assert.deepEqual(hook().target.bridge, unreachable);
  assert.deepEqual(await saved(), unreachable);
});

test('a result asked before a context switch is not kept', async () => {
  const { hook, answers, saved } = await detecting();
  const asked = hook().detectBridge();
  hook().selectContext('other');
  hook().selectContext('ext');
  answers[0](verified);
  await asked;
  assert.equal(hook().target.bridge.reason_code, 'not_probed');
  hook().patchTarget({ namespace: 'team' });
  hook().patchTarget({ namespace: 'kubemetal' });
  assert.equal((await saved()).reason_code, 'not_probed');
});

for (const away of [false, true]) {
  test(`two detections out of order leave the newer result${away ? ', also off the card' : ''}`, async () => {
    const { hook, answers, saved } = await detecting();
    const older = hook().detectBridge();
    const newer = hook().detectBridge();
    if (away) hook().patchTarget({ namespace: 'team' });
    answers[1](unreachable);
    await newer;
    answers[0](verified);
    await older;
    if (away) hook().patchTarget({ namespace: 'kubemetal' });
    assert.deepEqual(await saved(), unreachable);
  });
}

test('a preflight asked before a context switch is not shown after it', async () => {
  let answer;
  const hook = await deployHook({ preflight_deploy_target: () => new Promise((resolve) => { answer = resolve; }) });
  const checking = hook().runPreflight();
  hook().selectContext('other');
  hook().selectContext('ext');
  hook().patchTarget({ namespace: 'kubemetal' });
  answer({ blockers: [] });
  await checking;
  assert.equal(hook().preflight, null);
});
