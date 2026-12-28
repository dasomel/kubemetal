// Run: make test-frontend (or pnpm test:frontend).
// #415: the relay card does not fall back to loopback for an external target that has no
// verified address: the cluster could not reach it there.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const stubs = {
  react: `let slots = [], at = 0, effects = [];
    export default {};
    export const useState = (initial) => {
      const i = at++;
      if (!(i in slots)) slots[i] = initial;
      return [slots[i], (next) => { slots[i] = typeof next === 'function' ? next(slots[i]) : next; }];
    };
    export const useCallback = (fn) => fn;
    export const useEffect = (effect) => { effects.push(effect); };
    globalThis.render = (card) => { at = 0; effects = []; return card({}); };
    globalThis.mount = (card) => { slots = []; globalThis.render(card); effects.forEach((e) => e()); };`,
  core: 'export const invoke = (...args) => globalThis.invoke(...args);',
  i18n: 'export const useTranslation = () => ({ t: (...args) => globalThis.t(...args) });',
  saved: 'export const onDeployTargetSaved = () => () => {};',
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  const card = parent.endsWith('/LocalInferenceBridgeCard.js');
  const stub = specifier === 'react' && card ? 'react'
    : specifier === '@tauri-apps/api/core' ? 'core'
    : specifier.endsWith('/i18nContext') ? 'i18n'
    : card && specifier.endsWith('/useDeployTarget') ? 'saved' : null;
  if (stub) return { url: `data:text/javascript,${encodeURIComponent(stubs[stub])}`, shortCircuit: true };
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { LocalInferenceBridgeCard } = await import(new URL('components/mlx/LocalInferenceBridgeCard.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));

const unverified = { kind: 'unverified', candidates: [], reason_code: 'not_probed', detail: null };

async function card(language, target) {
  globalThis.t = (key, params = {}) => Object.entries(params).reduce(
    (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
    translations[language][key] ?? assert.fail(`${language} ${key}`),
  );
  globalThis.invoke = async (command) => {
    if (command === 'get_deploy_target') return target;
    if (command === 'get_managed_colima_context') return 'managed';
    return { running: false };
  };
  globalThis.mount(LocalInferenceBridgeCard);
  await new Promise((resolve) => setImmediate(resolve));
  const html = renderToStaticMarkup(globalThis.render(LocalInferenceBridgeCard));
  const host = html.match(/<input[^>]*value="([^"]*)"/)[1];
  const start = html.match(/<button[^>]*>(?:(?!<\/button>).)*?<\/button>/gs).at(-1);
  const line = translations[language]['mlx.inference.bridge.noAddress']?.replace('{context}', target.context);
  return { host, startDisabled: / disabled=""/.test(start), said: Boolean(line) && html.includes(line.replaceAll('&', '&amp;')) };
}

for (const language of ['ko', 'en']) {
  test(`${language}: an external target without a verified address preselects nothing and says why`, async () => {
    for (const bridge of [unverified, { kind: 'keep_base' }]) {
      assert.deepEqual(await card(language, { context: 'ext', bridge }), { host: '', startDisabled: true, said: true });
    }
  });
}

test('a verified address is preselected, and the managed profile keeps loopback', async () => {
  assert.deepEqual(
    await card('en', { context: 'ext', bridge: { kind: 'verified', host: '10.0.0.1' } }),
    { host: '10.0.0.1', startDisabled: false, said: false },
  );
  assert.deepEqual(
    await card('en', { context: 'managed', bridge: { kind: 'keep_base' } }),
    { host: '127.0.0.1', startDisabled: false, said: false },
  );
});
