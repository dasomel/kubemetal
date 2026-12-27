// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
globalThis.window = { setInterval, clearInterval };

const stub = (source) => ({ url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true });
// The real hook runs against recording stand-ins (no DOM here, so effects would never run).
const hookStubs = {
  react: `export const useState = (value) => { const s = globalThis.hook.states; const i = s.push(value) - 1;
    return [value, (next) => { s[i] = next; }]; };
    export const useEffect = (effect) => { globalThis.hook.effects.push(effect); };`,
  '@tauri-apps/api/core': `export const invoke = async (name) => {
    globalThis.hook.calls.push(name); return globalThis.hook.rows; };`,
  '@tauri-apps/api/event': `export const listen = async () => () => {};`,
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.endsWith('/hooks/useTrainingCheckpoints.js') && hookStubs[specifier]) return stub(hookStubs[specifier]);
  if (parent.endsWith('/MlxFineTuneCard.js') && specifier.endsWith('/useTrainingCheckpoints')) {
    return stub(`export const useTrainingCheckpoints = () => (
      { sources: globalThis.cardSources, sourceError: '', lastCheckpoint: null });`);
  }
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { useTrainingCheckpoints } = await import(new URL('hooks/useTrainingCheckpoints.js', output));
const { MlxFineTuneCard } = await import(new URL('components/mlx/MlxFineTuneCard.js', output));

const source = (attempt_id, interrupted) => ({ attempt_id, interrupted, adapter_name: 'a',
  base_model: '/m', checkpoint: { iter: 2, manifest_sha256: 'x' } });

test('the resume list is loaded on a fresh start, before any training status exists', async () => {
  globalThis.hook = { states: [], effects: [], calls: [], rows: [source('one', true)] };
  useTrainingCheckpoints(undefined);
  const cleanups = globalThis.hook.effects.map((effect) => effect());
  await new Promise((resolve) => setImmediate(resolve));
  cleanups.forEach((cleanup) => cleanup?.());
  assert.deepEqual(globalThis.hook.calls, ['list_adapter_resume_sources']);
  assert.deepEqual(globalThis.hook.states[0], globalThis.hook.rows);
});

test('an interrupted source says so in both languages, and a recorded one does not', () => {
  globalThis.cardSources = [source('cut-off', true), source('stopped', false)];
  for (const language of ['ko', 'en']) {
    const words = translations[language]['mlx.resumeInterrupted'];
    assert.ok(words, `${language} mlx.resumeInterrupted`);
    const t = (key) => translations[language][key] ?? key;
    const html = renderToStaticMarkup(React.createElement(I18nContext.Provider,
      { value: { language, t, setLanguage() {} } },
      React.createElement(MlxFineTuneCard, { localModels: [{ repo_id: 'r', path: '/m' }], starting: false,
        killingPid: null, onStart() {}, onKill() {}, onDeleteAdapter() {} })));
    const option = (id) => html.match(new RegExp(`<option value="${id}">(.*?)</option>`))[1];
    assert.ok(option('cut-off').includes(words), option('cut-off'));
    assert.ok(!option('stopped').includes(words), option('stopped'));
  }
});
