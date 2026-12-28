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
    export const useRef = (initial) => {
      const i = at++;
      if (!(i in slots)) slots[i] = { current: initial };
      return slots[i];
    };
    export const useEffect = (effect) => { effects.push(effect); };
    globalThis.render = (card) => { at = 0; effects = []; return card({}); };
    globalThis.mount = (card) => { slots = []; globalThis.render(card); effects.forEach((e) => e()); };`,
  core: 'export const invoke = (...args) => globalThis.invoke(...args);',
  i18n: 'export const useTranslation = () => ({ t: (...args) => globalThis.t(...args) });',
  saved: 'export const onDeployTargetSaved = (listener) => { globalThis.saved = listener; return () => {}; };',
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

const settle = () => new Promise((resolve) => setImmediate(resolve));

/** The card after its first read. `world` is what the commands answer, and may change. */
async function mounted(language, target, running = false) {
  const world = { target };
  globalThis.t = (key, params = {}) => Object.entries(params).reduce(
    (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
    translations[language][key] ?? assert.fail(`${language} ${key}`),
  );
  globalThis.invoke = async (command) => {
    if (command === 'get_deploy_target') {
      if (world.target instanceof Error) throw world.target;
      return world.target;
    }
    if (command === 'get_managed_colima_context') return 'managed';
    return { running };
  };
  globalThis.mount(LocalInferenceBridgeCard);
  await settle();
  const seen = () => {
    const tree = globalThis.render(LocalInferenceBridgeCard);
    const html = renderToStaticMarkup(tree);
    const host = html.match(/<input[^>]*value="([^"]*)"/)[1];
    const start = html.match(/<button[^>]*>(?:(?!<\/button>).)*?<\/button>/gs).at(-1);
    const shows = (key, params) => {
      const line = translations[language][key];
      const filled = Object.entries(params).reduce((text, [name, value]) => text.replace(`{${name}}`, value), line ?? '');
      return Boolean(line) && html.includes(filled.replaceAll('&', '&amp;'));
    };
    const said = shows('mlx.inference.bridge.noAddress', { context: world.target?.context });
    const unread = shows('mlx.inference.bridge.unread', { error: 'Error: broken file' });
    return { host, startDisabled: / disabled=""/.test(start), said, unread, tree };
  };
  const card = () => {
    const { tree, ...rest } = seen();
    return rest;
  };
  /** Types into the address field. */
  const type = (value) => {
    const find = (node) => {
      if (!node || typeof node !== 'object') return null;
      if (Array.isArray(node)) return node.map(find).find(Boolean) ?? null;
      return node.type === 'input' ? node : find(node.props?.children);
    };
    find(seen().tree).props.onChange({ target: { value } });
  };
  const saveAs = async (next) => {
    world.target = next;
    globalThis.saved();
    await settle();
  };
  return { card, type, saveAs };
}

const shown = (patch) => ({ host: '', startDisabled: false, said: false, unread: false, ...patch });
const external = { context: 'ext', bridge: unverified };
const reached = (host) => ({ context: 'ext', bridge: { kind: 'verified', host } });

for (const language of ['ko', 'en']) {
  test(`${language}: an external target without a verified address preselects nothing and says why`, async () => {
    for (const bridge of [unverified, { kind: 'keep_base' }]) {
      const { card } = await mounted(language, { context: 'ext', bridge });
      assert.deepEqual(card(), shown({ startDisabled: true, said: true }));
    }
  });
  test(`${language}: an unreadable saved target leaves the address empty and says so`, async () => {
    const { card } = await mounted(language, new Error('broken file'));
    assert.deepEqual(card(), shown({ startDisabled: true, unread: true }));
  });
}

test('a verified address is preselected, and the managed profile keeps loopback', async () => {
  const external = await mounted('en', reached('10.0.0.1'));
  assert.deepEqual(external.card(), shown({ host: '10.0.0.1' }));
  const managed = await mounted('en', { context: 'managed', bridge: { kind: 'keep_base' } });
  assert.deepEqual(managed.card(), shown({ host: '127.0.0.1' }));
});

test('the target is read again after a save, and only a prefilled address is replaced', async () => {
  const { card, type, saveAs } = await mounted('en', external);
  await saveAs(reached('10.0.0.1'));
  assert.deepEqual(card(), shown({ host: '10.0.0.1' }));
  await saveAs(external);
  assert.deepEqual(card(), shown({ startDisabled: true, said: true }));
  type('192.168.9.9');
  await saveAs(reached('10.0.0.2'));
  assert.deepEqual(card(), shown({ host: '192.168.9.9' }));
  // Emptied again: there is nothing of the user's left to keep.
  type('');
  await saveAs(reached('10.0.0.3'));
  assert.deepEqual(card(), shown({ host: '10.0.0.3' }));
});

test('a running relay is not warned about', async () => {
  const { card } = await mounted('en', external, true);
  assert.equal(card().said, false);
});
