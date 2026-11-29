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
const cards = ['LocalInferenceRuntimeCard', 'LocalInferenceBridgeCard', 'LocalInferenceOpsCard', 'LocalInferenceBenchmarkCard', 'LocalInferenceReadinessCard'];
const sources = cards.map(name => [name, readFileSync(new URL(`../../src/components/mlx/${name}.tsx`, import.meta.url), 'utf8')]);
// The readiness card takes its oMLX status keys from this helper (omlxProbeView).
const toneHelper = readFileSync(new URL('../../src/lib/optionalRuntimeTone.ts', import.meta.url), 'utf8');
const PREFIX = 'mlx.inference.';
const keysOf = language => Object.keys(translations[language]).filter(key => key.startsWith(PREFIX));

test('every mlx.inference key exists in ko and en with non-empty values', () => {
  const ko = keysOf('ko'), en = keysOf('en');
  assert.ok(ko.length > 0);
  assert.deepEqual([...ko].sort(), [...en].sort());
  for (const language of ['ko', 'en']) {
    for (const key of ko) assert.ok(translations[language][key]?.trim(), `${language} ${key} is empty`);
  }
  // Placeholders must match so interpolation works in both languages.
  const params = text => [...text.matchAll(/\{(\w+)\}/g)].map(m => m[1]).sort();
  for (const key of ko) assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
});

test('every mlx.inference key referenced by the runtime-tab cards is defined in both languages', () => {
  const referenced = new Set();
  for (const [name, source] of sources) {
    // t('key') calls plus the key literals kept in label tables (capabilityLabels, severityLabelKeys).
    const keys = new Set([...source.matchAll(/'(mlx\.inference\.[\w.]+)'/g)].map(m => m[1]));
    assert.ok(keys.size > 0, `${name} references no mlx.inference keys`);
    assert.ok(source.includes("useTranslation"), `${name} does not use i18n`);
    for (const key of keys) {
      for (const language of ['ko', 'en']) assert.ok(translations[language][key], `${name}: ${language} lacks ${key}`);
    }
    for (const key of keys) referenced.add(key);
  }
  for (const [, key] of toneHelper.matchAll(/'(mlx\.inference\.[\w.]+)'/g)) {
    for (const language of ['ko', 'en']) assert.ok(translations[language][key], `optionalRuntimeTone: ${language} lacks ${key}`);
    referenced.add(key);
  }
  assert.deepEqual(keysOf('en').filter(key => !referenced.has(key)), [], 'mlx.inference keys unused by the cards');
});

// Initial render only: effects (and so Tauri invoke) never run under renderToStaticMarkup.
function render(Card, language) {
  const dict = translations[language];
  const t = (key, params = {}) => Object.entries(params).reduce((text, [k, v]) => text.replaceAll(`{${k}}`, String(v)), dict[key] ?? key);
  return renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { language, t, setLanguage() {} } }, React.createElement(Card)));
}
for (const name of cards) {
  test(`${name} renders localized static text and no raw keys`, async () => {
    const Card = (await import(new URL(`components/mlx/${name}.js`, output)))[name];
    for (const language of ['ko', 'en']) {
      const html = render(Card, language);
      assert.ok(!html.includes(PREFIX), `${name} (${language}) leaked a raw key`);
      const eyebrowKey = `${PREFIX}${name.replace(/^LocalInference|Card$/g, '').toLowerCase()}.eyebrow`;
      assert.ok(html.includes(translations[language][eyebrowKey]), `${name} (${language}) is missing its eyebrow`);
      if (language === 'ko') assert.ok(!html.includes(translations.en[eyebrowKey]), `${name} (ko) still renders English`);
    }
  });
}
