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
  export const useEffect = (effect) => { const end = effect();
    if (end) globalThis.unmounts.push(end); };
  export const useCallback = (fn) => fn;
  export const useState = (v) => [typeof v === 'function' ? v() : v, () => {}];`;

const stubs = {
  core: 'export const invoke = (name, args) => globalThis.invoke(name, args);',
  useDeployTarget: `export const onDeployTargetSaved = (fn) => {
    globalThis.saved.add(fn); return () => globalThis.saved.delete(fn); };`,
  i18nContext: `export const useTranslation = () => ({ t: (key) => key });`,
  dialog: 'export const message = async () => {};',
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
  await users[0].startCluster(2, 4);
  await flush();
  assert.equal(starts, 1);
  assert.equal(reads.length, 2);
  reads[0].resolve({ is_running: false });
  await flush();
  assert.equal(now().status, null, 'the dropped answer');
  reads[1].resolve({ is_running: true });
  await flush();
  assert.equal(now().status.is_running, true);

  // A failed read keeps nothing.
  await poll(1);
  reads[2].reject('boom');
  await flush();
  assert.deepEqual([now().status, now().failed], [null, true]);

  // A saved target forgets what was read for the previous one.
  await poll(1);
  reads[3].resolve({ is_running: true });
  await flush();
  [...globalThis.saved].forEach((fn) => fn());
  await flush();
  assert.equal(now().status, null);
  assert.equal(reads.length, 5, 'one read for all subscribers');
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

  // The last view takes the poll with it.
  globalThis.unmounts.splice(0).forEach((end) => end());
  assert.deepEqual([timers.size, listeners.size], [0, 0]);
});
