import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output);
registerHooks({ resolve(specifier, context, next) {
  if (specifier.startsWith('.') && context.parentURL?.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, context.parentURL);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });
const { translations } = await import(new URL('i18n/translations.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { MlxWakeReverificationNotice } = await import(new URL('components/mlx/MlxWakeReverificationNotice.js', output));
const read = path => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');
const KEYS = { training: 'mlx.wake.trainingUnverified', serving: 'mlx.wake.servingUnverified' };

function render(props, language) {
  const dict = translations[language];
  const t = key => dict[key] ?? key;
  return renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { language, t, setLanguage() {} } },
    React.createElement(MlxWakeReverificationNotice, props)));
}

test('wake notice keys exist in ko and en and say unverified, never resumed', () => {
  for (const key of Object.values(KEYS)) {
    assert.ok(translations.ko[key]?.includes('확인되지 않았습니다'), `ko ${key}`);
    assert.ok(translations.en[key]?.includes('not yet confirmed'), `en ${key}`);
    assert.doesNotMatch(translations.en[key], /resumed|is fine|healthy/i, key);
  }
});

for (const slot of ['training', 'serving']) {
  test(`${slot} wake notice renders only while its flag is set`, () => {
    for (const language of ['ko', 'en']) {
      const html = render({ slot, pending: true }, language);
      assert.ok(html.includes(translations[language][KEYS[slot]]), `${slot} (${language}) missing text`);
      assert.ok(html.includes(`data-wake-reverification="${slot}"`));
      assert.ok(html.includes('text-warning'), 'warning tone comes from the token class');
      assert.ok(!html.includes('mlx.wake.'), 'raw key leaked');
      assert.equal(render({ slot, pending: false }, language), '');
    }
  });
}

test('MlxStudio feeds each notice from its own backend flag', () => {
  const studio = read('src/components/mlx/MlxStudio.tsx');
  assert.match(studio, /slot="training" pending=\{!!mlxStatus\?\.training_needs_reverification\}/);
  assert.match(studio, /slot="serving" pending=\{!!mlxStatus\?\.serving_needs_reverification\}/);
});

const { createWakeReverificationController } = await import(new URL('lib/wakeReverification.js', output));
const flags = (training, serving) => ({ training_needs_reverification: training, serving_needs_reverification: serving });
const tick = () => new Promise(resolve => setImmediate(resolve));

// Fake event source, fetcher and timers — the controller never touches Tauri or real time.
function harness(responses) {
  const h = { wake: undefined, listens: 0, unlistens: 0, fetches: 0, timers: new Map(), nextTimer: 1, errors: [] };
  h.controller = createWakeReverificationController({
    listenWake: async onWake => { h.listens++; h.wake = onWake; return () => { h.unlistens++; h.wake = undefined; }; },
    fetchStatus: async () => {
      h.fetches++;
      const next = responses.shift();
      if (next instanceof Error) throw next;
      if (typeof next === 'function') return next();
      return next;
    },
    intervalMs: 10000,
    setInterval: fn => { const id = h.nextTimer++; h.timers.set(id, fn); return id; },
    clearInterval: id => { h.timers.delete(id); },
    onError: error => h.errors.push(error),
  });
  h.fire = async () => { for (const fn of [...h.timers.values()]) fn(); await tick(); };
  return h;
}

test('many subscribers share one listener; the last unsubscribe removes it', async () => {
  const h = harness([]);
  const offs = [1, 2, 3, 4, 5].map(() => h.controller.subscribe(() => {}));
  await tick();
  assert.equal(h.listens, 1);
  offs.slice(0, 4).forEach(off => off());
  assert.equal(h.unlistens, 0);
  offs[4]();
  assert.equal(h.unlistens, 1);
  assert.deepEqual(h.controller.inspect(), { subscribers: 0, listening: false, polling: false, wakePending: false });
});

test('a wake fetches once, fans out, polls while a flag is set, and stops when both clear', async () => {
  const h = harness([flags(true, false), flags(true, true), flags(false, false)]);
  const seen = [[], []];
  seen.forEach(list => h.controller.subscribe(status => list.push(status)));
  await tick();
  h.wake();
  await tick();
  assert.equal(h.fetches, 1);
  assert.deepEqual(seen[0], [flags(true, false)]);
  assert.deepEqual(seen[1], seen[0], 'every subscriber gets the result');
  assert.equal(h.timers.size, 1, 'one shared poll while a flag is set');
  await h.fire();
  assert.equal(h.fetches, 2);
  assert.equal(h.timers.size, 1);
  await h.fire();
  assert.equal(h.fetches, 3);
  assert.equal(h.timers.size, 0, 'poll stops once both flags are false');
});

test('a failed fetch after wake keeps retrying on the poll until one succeeds', async () => {
  const h = harness([new Error('ipc down'), new Error('still down'), flags(false, false)]);
  h.controller.subscribe(() => {});
  await tick();
  h.wake();
  await tick();
  assert.equal(h.errors.length, 1);
  assert.equal(h.controller.inspect().wakePending, true);
  assert.equal(h.timers.size, 1, 'a failure must not look like nothing to re-check');
  await h.fire();
  assert.equal(h.timers.size, 1);
  await h.fire();
  assert.equal(h.fetches, 3);
  assert.equal(h.controller.inspect().wakePending, false);
  assert.equal(h.timers.size, 0);
});

test('a flag reported by any caller starts the poll; unmounting everything stops it', async () => {
  const h = harness([]);
  const off = h.controller.subscribe(() => {});
  await tick();
  h.controller.report(flags(false, true), h.controller.beginFetch());
  assert.equal(h.timers.size, 1);
  off();
  assert.equal(h.timers.size, 0);
});

function deferred() {
  let resolve;
  const promise = new Promise(r => { resolve = r; });
  return { promise, resolve, fn: () => promise };
}

test('a wake during an in-flight fetch is not cleared by that older result', async () => {
  const older = deferred();
  const newer = deferred();
  const h = harness([flags(true, false), older.fn, newer.fn]);
  h.controller.subscribe(() => {});
  await tick();
  h.wake();
  await tick();
  assert.equal(h.fetches, 1);
  for (const fn of [...h.timers.values()]) fn(); // poll fetch starts, before the next wake
  await tick();
  assert.equal(h.fetches, 2);
  h.wake(); // arrives while the older fetch is still running
  await tick();
  older.resolve(flags(false, false)); // the older fetch's stale "nothing pending"
  await tick();
  await tick();
  assert.equal(h.controller.inspect().wakePending, true, 'stale result must not clear the newer wake');
  assert.equal(h.fetches, 3, 'the newer wake gets its own check');
  assert.equal(h.timers.size, 1, 'the poll keeps running');
  newer.resolve(flags(true, false)); // the post-wake check sees the backend's flag
  await tick();
  await tick();
  assert.equal(h.controller.inspect().wakePending, false, 'a fetch begun after the wake settles it');
  assert.equal(h.timers.size, 1, 'and the raised flag keeps the poll running');
});

test('a reported result from a fetch begun before the latest wake cannot clear the flags', async () => {
  const h = harness([flags(true, false)]);
  h.controller.subscribe(() => {});
  await tick();
  const token = h.controller.beginFetch(); // e.g. the 3s training poll, started pre-wake
  h.wake();
  await tick();
  assert.equal(h.timers.size, 1);
  h.controller.report(flags(false, false), token);
  assert.equal(h.timers.size, 1, 'stale report must not stop the poll');
  h.controller.report(flags(false, false), h.controller.beginFetch());
  assert.equal(h.timers.size, 0, 'a fresh report can');
});

test('useMlx wires the shared controller to the event name the backend emits', () => {
  const wake = read('src-tauri/src/services/mlx_lifecycle/wake.rs');
  const emitted = [...wake.matchAll(/emit\("([\w-]+)"/g)].map(m => m[1]);
  assert.deepEqual(emitted, ['mlx-lifecycle-wake']);
  const hook = read('src/hooks/useMlx.ts');
  assert.ok(hook.includes(`listen('${emitted[0]}'`), 'useMlx does not listen to the wake event');
  const rust = read('src-tauri/src/commands/mlx.rs');
  const ipc = read('src/types/ipc.ts');
  for (const field of ['training_needs_reverification', 'serving_needs_reverification']) {
    assert.ok(rust.includes(`pub ${field}: bool`), `Rust MlxStatus lacks ${field}`);
    assert.ok(ipc.includes(`${field}: boolean`), `ipc.ts MlxStatus lacks ${field}`);
  }
});
