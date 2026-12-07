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

test('useMlx listens to the event name the backend emits and polls while a flag is set', () => {
  const wake = read('src-tauri/src/services/mlx_lifecycle/wake.rs');
  const emitted = [...wake.matchAll(/emit\("([\w-]+)"/g)].map(m => m[1]);
  assert.deepEqual(emitted, ['mlx-lifecycle-wake']);
  const hook = read('src/hooks/useMlx.ts');
  assert.ok(hook.includes(`listen('${emitted[0]}'`), 'useMlx does not listen to the wake event');
  assert.match(hook, /if \(!needsReverification\) return;\s*const interval = setInterval\(fetchStatus, \d+\);\s*return \(\) => clearInterval\(interval\);/);
  const rust = read('src-tauri/src/commands/mlx.rs');
  const ipc = read('src/types/ipc.ts');
  for (const field of ['training_needs_reverification', 'serving_needs_reverification']) {
    assert.ok(rust.includes(`pub ${field}: bool`), `Rust MlxStatus lacks ${field}`);
    assert.ok(ipc.includes(`${field}: boolean`), `ipc.ts MlxStatus lacks ${field}`);
  }
});
