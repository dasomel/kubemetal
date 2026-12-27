// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const timers = new Map();
let timerId = 0;
globalThis.window = {
  setInterval: (fn, ms) => { timers.set(++timerId, { fn, ms }); return timerId; },
  clearInterval: (id) => { timers.delete(id); },
};
const backend = { rows: [], calls: 0 };
globalThis.backend = backend;

// The real hook and card run against a small hook runtime (no DOM here, so react-dom would
// never run their effects) and recording IPC stand-ins.
const stubs = {
  react: `const h = (name) => (...args) => globalThis.runtime[name](...args);
    export const useState = h('useState'), useEffect = h('useEffect'), useRef = h('useRef'),
      useCallback = h('useCallback');
    export default {};`,
  '@tauri-apps/api/core': `export const invoke = async (name) => {
    if (name !== 'list_adapter_resume_sources') return null;
    globalThis.backend.calls += 1;
    return structuredClone(globalThis.backend.rows); };`,
  '@tauri-apps/api/event': `export const listen = async () => () => {};`,
  '../../i18n/i18nContext': `export const useTranslation = () => ({ language: globalThis.language,
    t: (key) => globalThis.words[globalThis.language][key] ?? key });`,
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  const underTest = /\/(useTrainingCheckpoints|MlxFineTuneCard)\.js$/.test(parent);
  if (underTest && stubs[specifier]) {
    return { url: `data:text/javascript,${encodeURIComponent(stubs[specifier])}`, shortCircuit: true };
  }
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
globalThis.words = translations;
globalThis.language = 'en';
const { ACTIVE_TRAINING_STATUSES } = await import(new URL('lib/trainingStatus.js', output));
const { useTrainingCheckpoints } = await import(new URL('hooks/useTrainingCheckpoints.js', output));
const { MlxFineTuneCard } = await import(new URL('components/mlx/MlxFineTuneCard.js', output));

const settle = () => new Promise((resolve) => setImmediate(resolve));
const changed = (a, b) => !a || !b || b.some((value, i) => !Object.is(value, a[i]));

/** Renders `component` as a function, keeping state and effects between renders. */
function mount(component, props) {
  const slots = [];
  let cursor = 0;
  let effects = [];
  const view = { updates: 0 };
  const runtime = {
    useState(initial) {
      const slot = (slots[cursor++] ??= { value: initial });
      return [slot.value, (next) => {
        const value = typeof next === 'function' ? next(slot.value) : next;
        if (!Object.is(value, slot.value)) { slot.value = value; view.updates += 1; }
      }];
    },
    useRef: (initial) => (slots[cursor++] ??= { current: initial }),
    useCallback(callback, deps) {
      const i = cursor++;
      if (changed(slots[i]?.deps, deps)) slots[i] = { callback, deps };
      return slots[i].callback;
    },
    useEffect(effect, deps) {
      const i = cursor++;
      if (changed(slots[i]?.deps, deps)) effects.push([i, effect, deps]);
    },
  };
  view.render = (nextProps = props) => {
    props = nextProps;
    let before;
    do { // as React does, render again when an effect changed state
      before = view.updates;
      cursor = 0;
      globalThis.runtime = runtime;
      view.result = component(props);
      for (const [i, effect, deps] of effects.splice(0)) {
        slots[i]?.cleanup?.();
        slots[i] = { deps, cleanup: effect() };
      }
    } while (view.updates !== before);
    return view;
  };
  view.poll = async () => {
    for (const { fn } of [...timers.values()]) fn();
    await settle();
    view.render();
  };
  view.unmount = () => slots.forEach((slot) => slot?.cleanup?.());
  return view.render();
}

function find(node, match, found = []) {
  if (Array.isArray(node)) node.forEach((child) => find(child, match, found));
  else if (node?.props) {
    if (match(node)) found.push(node);
    find(node.props.children, match, found);
  }
  return found;
}
const text = (node) => [node.props.children].flat().join('');
const option = (view, id) => find(view.result, (n) => n.type === 'option' && n.props.value === id)[0];
const picker = (view) => find(view.result, (n) => n.type === 'select'
  && find(n, (o) => o.type === 'option' && text(o) === translations[globalThis.language]['mlx.newAttempt']).length)[0];

const source = (attempt_id, interrupted = false) => ({ attempt_id, interrupted, adapter_name: 'a',
  base_model: '/m', checkpoint: { iter: 2, manifest_sha256: 'x' } });
const hook = (status) => mount((props) => useTrainingCheckpoints(props.status), { status });
const card = () => mount(MlxFineTuneCard, { localModels: [{ repo_id: 'r', path: '/m' }], starting: false,
  killingPid: null, onStart() {}, onKill() {}, onDeleteAdapter() {} });
async function loaded(view) { await settle(); return view.render(); }

test('the resume list is loaded on a fresh start, before any training status exists', async () => {
  Object.assign(backend, { rows: [source('one')], calls: 0 });
  const view = await loaded(hook(undefined));
  assert.equal(backend.calls, 1);
  assert.deepEqual(view.result.sources, backend.rows);
  view.unmount();
});

test('with no training status a later fetch picks up a run missing from the first', async () => {
  backend.rows = [];
  const view = await loaded(card());
  assert.equal(option(view, 'late'), undefined);
  backend.rows = [source('late', true)];
  await view.poll();
  assert.ok(option(view, 'late'));
  view.unmount();
});

test('the list is polled whenever no training is active, and only then', async () => {
  backend.rows = [];
  for (const status of [undefined, 'done', 'killed', 'error']) {
    const view = await loaded(hook(status));
    assert.deepEqual([...timers.values()].map((timer) => timer.ms), [3000], `${status}`);
    view.unmount();
    assert.equal(timers.size, 0, `${status} after unmount`);
  }
  for (const status of [...ACTIVE_TRAINING_STATUSES, 'unheard_of']) {
    const view = await loaded(hook(undefined));
    view.render({ status });
    assert.equal(timers.size, 0, status);
    view.render({ status: 'done' });
    assert.equal(timers.size, 1, `after ${status}`);
    view.unmount();
  }
});

test('a refresh keeps the picked source, and an unchanged one updates nothing', async () => {
  backend.rows = [source('picked', true)];
  const view = await loaded(card());
  picker(view).props.onChange({ target: { value: 'picked' } });
  view.render();
  const { updates } = view;
  await view.poll();
  assert.equal(timers.size, 1);
  assert.equal(view.updates, updates, 'same rows');
  backend.rows = [source('newer'), source('picked', true)];
  await view.poll();
  assert.ok(option(view, 'newer'));
  assert.equal(picker(view).props.value, 'picked');
  view.unmount();
});

test('nothing is polled or written after unmount', async () => {
  backend.rows = [source('one')];
  const view = hook(undefined);
  view.unmount();
  await settle();
  assert.equal(timers.size, 0);
  assert.equal(view.updates, 0);
});

test('an interrupted source says so in both languages, and a recorded one does not', async () => {
  backend.rows = [source('cut-off', true), source('stopped', false)];
  for (const language of ['ko', 'en']) {
    globalThis.language = language;
    const words = translations[language]['mlx.resumeInterrupted'];
    assert.ok(words, `${language} mlx.resumeInterrupted`);
    const view = await loaded(card());
    assert.ok(text(option(view, 'cut-off')).includes(words), text(option(view, 'cut-off')));
    assert.ok(!text(option(view, 'stopped')).includes(words), text(option(view, 'stopped')));
    view.unmount();
  }
  globalThis.language = 'en';
});
