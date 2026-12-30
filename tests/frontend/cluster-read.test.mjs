// Run: make test-frontend (or pnpm test:frontend).
// #412: one read of the cluster state for every view, and never two polls at once.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const data = (source) =>
  ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
// The real hooks run with a react whose effects and subscriptions the test ends by hand.
const hookReact = `export const useSyncExternalStore = (subscribe, get) => {
    globalThis.unmounts.push(subscribe(() => {})); return get(); };
  export const useEffect = (effect) => { if (globalThis.peek) return; const end = effect();
    if (end) globalThis.unmounts.push(end); };
  export const useCallback = (fn) => fn;
  export const useState = (v) => [typeof v === 'function' ? v() : v, () => {}];`;

const stubs = {
  core: 'export const invoke = (name, args) => globalThis.invoke(name, args);',
  useDeployTarget: `export const onDeployTargetSaved = (fn) => {
    globalThis.saved.add(fn); return () => globalThis.saved.delete(fn); };`,
  i18nContext: `export const useTranslation = () => ({ t: (key) => key });`,
  dialog: 'export const message = async (text) => { globalThis.said?.push(text); };',
  useForwards: 'export const forwardsChanged = () => {};',
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier === 'react') return data(hookReact);
    const name = specifier === '@tauri-apps/api/core' ? 'core' : specifier.split('/').pop();
    if (stubs[name]) return data(stubs[name]);
    if (specifier.startsWith('.')) {
      const candidate = new URL(`${specifier}.js`, parent);
      if (existsSync(candidate)) return next(candidate.href, context);
    }
  }
  return next(specifier, context);
} });

// The real hook: several views, one read.
const reads = [];
let visibility = 'visible';
const timers = new Map();
const listeners = new Set();
const realTimers = [globalThis.setInterval, globalThis.clearInterval];
globalThis.document = {
  get visibilityState() { return visibility; },
  addEventListener: (_, fn) => listeners.add(fn),
  removeEventListener: (_, fn) => listeners.delete(fn),
};
const flush = () => new Promise((resolve) => setImmediate(resolve));
const poll = async (times) => {
  for (let i = 0; i < times; i += 1) {
    for (const fn of [...timers.values()]) fn();
    await flush();
  }
};

test('one read and one poll for all views, changes drop a running read', async (t) => {
  let handle = 0;
  globalThis.setInterval = (fn) => { timers.set(++handle, fn); return handle; };
  globalThis.clearInterval = (id) => timers.delete(id);
  // The limit of a read is driven by hand too, and keeps nothing alive after the test.
  t.mock.timers.enable({ apis: ['setTimeout'] });
  t.mock.method(console, 'error', () => {});
  t.after(() => { [globalThis.setInterval, globalThis.clearInterval] = realTimers; });
  Object.assign(globalThis, { unmounts: [], saved: new Set() });
  let starts = 0;
  globalThis.invoke = (name) => {
    if (name !== 'get_cluster_status') { starts += 1; return Promise.resolve(''); }
    return new Promise((resolve, reject) => reads.push({ resolve, reject }));
  };
  const { useColima } = await import(new URL('hooks/useColima.js', output));
  const now = () => {
    const mark = globalThis.unmounts.length;
    const result = useColima();
    globalThis.unmounts.splice(mark).forEach((end) => end());
    return result;
  };
  const users = [useColima(), useColima(), useColima()];
  await flush();
  await poll(10);
  assert.equal(reads.length, 1, 'a hung read is not joined by another');

  // A change does not wait for the hung read, and drops its answer.
  const started = users[0].startCluster(2, 4);
  await flush();
  assert.equal(starts, 1);
  assert.equal(reads.length, 2);
  reads[0].resolve({ is_running: false });
  await flush();
  assert.equal(now().status, null, 'the dropped answer');
  reads[1].resolve({ is_running: true });
  await started;
  await flush();
  assert.equal(now().status.is_running, true);

  // A failed read keeps nothing.
  await poll(1);
  reads[2].reject('boom');
  await flush();
  assert.deepEqual([now().status, now().failed], [null, true]);

  // A saved target reads again and keeps what is known of the VM meanwhile. One
  // subscription, however many views are mounted.
  await poll(1);
  reads[3].resolve({ is_running: true });
  await flush();
  assert.equal(globalThis.saved.size, 1);
  [...globalThis.saved].forEach((fn) => fn());
  await flush();
  assert.equal(now().status.is_running, true);
  assert.equal(reads.length, 5);
  reads[4].resolve({ is_running: true });
  await flush();

  // Hidden: no reads; shown again: one at once.
  visibility = 'hidden';
  await poll(3);
  assert.equal(reads.length, 5);
  visibility = 'visible';
  [...listeners].forEach((fn) => fn());
  await flush();
  assert.equal(reads.length, 6);

  // Stopping drops a read that runs.
  await poll(1);
  assert.equal(reads.length, 6);
  const stopped = users[0].stopCluster();
  await flush();
  assert.equal(reads.length, 7);
  reads[6].resolve({ is_running: false });
  await stopped;
  await flush();

  // The last view takes the poll with it.
  globalThis.unmounts.splice(0).forEach((end) => end());
  assert.deepEqual([timers.size, listeners.size], [0, 0]);
});

test('a read that never answers is dropped, and the next one starts anew', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  t.mock.method(console, 'error', () => {});
  Object.assign(globalThis, { unmounts: [] });
  const { sharedRead } = await import(new URL('lib/sharedRead.js', output));
  const answers = [];
  const shared = sharedRead(() => new Promise((resolve) => answers.push(resolve)), 'empty');
  void shared.refresh();
  await flush();
  t.mock.timers.tick(179_999);
  await flush();
  assert.equal(shared.useRead().loading, true);
  t.mock.timers.tick(1);
  await flush();
  const { data, loading, error } = shared.useRead();
  assert.deepEqual([data, loading], ['empty', false]);
  assert.match(error, /no answer within 180 s/);
  shared.tick();
  await flush();
  assert.equal(answers.length, 2);
  answers[0]('late');
  await flush();
  assert.equal(shared.useRead().data, 'empty');
  answers[1]('new');
  await flush();
  assert.equal(shared.useRead().data, 'new');
});

test('the Prefect read: never joined by its poll, dropped by changes, read again while unread', async (t) => {
  let handle = 0;
  globalThis.setInterval = (fn) => { timers.set(++handle, fn); return handle; };
  globalThis.clearInterval = (id) => timers.delete(id);
  t.mock.timers.enable({ apis: ['setTimeout'] });
  t.mock.method(console, 'error', () => {});
  t.after(() => { [globalThis.setInterval, globalThis.clearInterval] = realTimers; });
  timers.clear();
  Object.assign(globalThis, { unmounts: [], saved: new Set(), peek: false });
  const prefect = [];
  globalThis.invoke = (name) => {
    if (name !== 'get_prefect_status') return Promise.resolve(name === 'get_eval_results' ? [] : '');
    return new Promise((resolve, reject) => prefect.push({ resolve, reject }));
  };
  const { usePrefect } = await import(new URL('hooks/usePrefect.js', output));
  assert.equal(globalThis.saved.size, 1, 'one subscription for the module');
  const peek = () => {
    const mark = globalThis.unmounts.length;
    globalThis.peek = true;
    const result = usePrefect();
    globalThis.peek = false;
    globalThis.unmounts.splice(mark).forEach((end) => end());
    return result;
  };
  const unmount = () => globalThis.unmounts.splice(0).forEach((end) => end());
  const up = { server_ready: true, server_probe_error: null, runner_running: true,
    env_installed: true, eval_env_installed: true, recent_runs: [] };
  usePrefect();
  await flush();
  prefect[0].resolve(up);
  await flush();
  unmount();

  const view = usePrefect(true);
  await flush();
  assert.equal(prefect.length, 2);
  await poll(5);
  prefect[1].resolve(up);
  await flush();
  assert.equal(prefect.length, 2, 'the poll queued nothing behind the running read');

  await poll(1);
  assert.equal(prefect.length, 3);
  await view.startRunner();
  await flush();
  assert.equal(prefect.length, 4, 'the runner change does not wait');
  prefect[2].resolve({ ...up, server_ready: false });
  await flush();
  assert.equal(peek().status.server_ready, true, 'the dropped answer');
  prefect[3].resolve(up);
  await flush();
  unmount();

  [...globalThis.saved].forEach((fn) => fn());
  assert.equal(peek().status, null, 'another target: forgotten');
  await flush();

  // Read again while the last read failed, or did not learn something.
  for (const answer of [(read) => read.reject('boom'),
    (read) => read.resolve({ ...up, runner_running: false, server_probe_error: 'x' }),
    (read) => read.resolve({ ...up, runner_running: false, env_installed: null }),
    (read) => read.resolve({ ...up, runner_running: false, eval_env_installed: null })]) {
    answer(prefect.at(-1));
    await flush();
    unmount();
    timers.clear();
    usePrefect();
    await flush();
    answer(prefect.at(-1));
    await flush();
    const before = prefect.length;
    await poll(1);
    assert.equal(prefect.length, before + 1, String(answer));
  }
  prefect.at(-1).resolve({ ...up, runner_running: false });
  await flush();
  unmount();
  timers.clear();
  usePrefect();
  await flush();
  prefect.at(-1).resolve({ ...up, runner_running: false });
  await flush();
  const settled = prefect.length;
  await poll(2);
  assert.equal(prefect.length, settled, 'an answered read is not polled on the dashboard');
  prefect.forEach((read) => read.resolve(up));
  unmount();
});

// #412 N1: each Prefect read imports prefect and lm_eval (torch), so a server that stays
// unreachable must not be asked every few seconds.
test('an unread Prefect state is read again every 30 s, however many views show it', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout', 'setInterval'] });
  t.mock.method(console, 'error', () => {});
  Object.assign(globalThis, { unmounts: [], saved: new Set(), peek: false });
  let reads = 0;
  globalThis.invoke = async (name) => {
    if (name !== 'get_prefect_status') return [];
    reads += 1;
    throw new Error('unreachable');
  };
  const { usePrefect } = await import(new URL('hooks/usePrefect.js', output));
  const views = () => { usePrefect(); usePrefect(true); };
  views();
  await flush();
  globalThis.unmounts.splice(0).forEach((end) => end());
  // Rendered again with the failure known, as React would.
  views();
  await flush();
  const before = reads;
  for (let second = 0; second < 60; second += 1) {
    t.mock.timers.tick(1000);
    await flush();
  }
  assert.equal(reads - before, 2);
  globalThis.unmounts.splice(0).forEach((end) => end());
});

// #412: a runner or an install that is under way is followed closely, not at the unread rate.
test('a running runner is read every 5 s', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout', 'setInterval'] });
  Object.assign(globalThis, { unmounts: [], saved: new Set(), peek: false });
  let reads = 0;
  const up = { server_ready: true, server_probe_error: null, runner_running: true,
    env_installed: true, eval_env_installed: true, recent_runs: [] };
  globalThis.invoke = async (name) => {
    if (name !== 'get_prefect_status') return [];
    reads += 1;
    return up;
  };
  const { usePrefect } = await import(new URL('hooks/usePrefect.js', output));
  usePrefect(true);
  await flush();
  globalThis.unmounts.splice(0).forEach((end) => end());
  // Rendered again with the runner known, as React would.
  usePrefect(true);
  await flush();
  const before = reads;
  for (let second = 0; second < 30; second += 1) {
    t.mock.timers.tick(1000);
    await flush();
  }
  assert.equal(reads - before, 6);
  globalThis.unmounts.splice(0).forEach((end) => end());
});

// #419: a start under way belongs to all views, and lasts until a read has seen its end.
test('the requested start or stop is shared and held until a fresh read', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout', 'setInterval'] });
  t.mock.method(console, 'error', () => {});
  Object.assign(globalThis, { unmounts: [], saved: new Set(), peek: false });
  const { useColima } = await import(new URL('hooks/useColima.js?requested', output));
  const reads = [];
  let finish;
  globalThis.invoke = (name) => {
    if (name === 'get_cluster_status') return new Promise((resolve) => reads.push(resolve));
    return new Promise((resolve) => { finish = resolve; });
  };
  const peek = () => {
    const mark = globalThis.unmounts.length;
    const result = useColima();
    globalThis.unmounts.splice(mark).forEach((end) => end());
    return result;
  };
  const card = useColima();
  await flush();
  reads[0]({ is_running: false });
  await flush();
  const running = card.startCluster(2, 4);
  // Another view, mounted after the click: the same start.
  assert.equal(peek().requested, 'start_cluster');
  assert.equal(peek().actionMessage, 'cluster.toast.starting');
  globalThis.said = [];
  finish();
  await flush();
  assert.deepEqual(globalThis.said, [], 'the screens still say starting');
  assert.equal(peek().requested, 'start_cluster', 'the state read before the start ended');
  // Another change overtakes the read: its answer is still awaited.
  const stale = reads.length;
  [...globalThis.saved].forEach((fn) => fn());
  await flush();
  assert.equal(reads.length, stale + 1);
  reads[stale - 1]({ is_running: false });
  await flush();
  assert.equal(peek().requested, 'start_cluster', 'a dropped read ends nothing');
  assert.equal(peek().stackOutdated, true, 'the stack of the target saved before');
  reads[stale]({ is_running: true });
  await running;
  await flush();
  assert.deepEqual(globalThis.said, ['cluster.toast.started']);
  assert.deepEqual([peek().requested, peek().stackOutdated], [null, false]);

  // A stop is a stop, and a deploy beside it neither ends it nor outlives itself.
  const commands = {};
  globalThis.invoke = (name) => {
    if (name === 'get_cluster_status') return new Promise((resolve) => reads.push(resolve));
    return new Promise((resolve) => { commands[name] = resolve; });
  };
  const stopping = card.stopCluster();
  const confirmed = { context: 'c', namespace: 'n', operation_id: 'o' };
  const deploying = card.provisionStack(confirmed, true);
  assert.deepEqual([peek().requested, peek().actionMessage, peek().deploying,
    peek().deployingColima], ['stop_cluster', 'cluster.toast.stopping', true, true]);
  commands.provision_mlops_stack('');
  await deploying;
  assert.deepEqual([peek().requested, peek().deploying, peek().deployingColima],
    ['stop_cluster', false, false]);
  // No read answers: the dialog comes all the same, and the screens go on saying stopping.
  globalThis.said = [];
  commands.stop_cluster();
  await flush();
  t.mock.timers.tick(9_999);
  await flush();
  assert.deepEqual(globalThis.said, []);
  t.mock.timers.tick(1);
  await stopping;
  assert.deepEqual(globalThis.said, ['cluster.toast.stopped']);
  assert.equal(peek().requested, 'stop_cluster');
  reads.at(-1)({ is_running: false });
  await flush();
  assert.equal(peek().requested, null);
  delete globalThis.said;
  globalThis.unmounts.splice(0).forEach((end) => end());
});
