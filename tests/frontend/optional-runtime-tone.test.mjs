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
const { cumetalStatusView, cumetalRowTone, cumetalSmokeView, omlxProbeView, runtimeToneTextClass, cumetalSetupNoteKeys } =
  await import(new URL('lib/optionalRuntimeTone.js', output));
const src = path => readFileSync(new URL(`../../src/${path}`, import.meta.url), 'utf8');

// Shape of a CuMetal probe on a Mac with Command Line Tools only (owner report): xcrun cannot find metal,
// cumetal/cumetalc are not installed, so version/doctor never ran.
const cltOnly = () => ({
  state: 'unavailable',
  reason: 'xcrun --find metal failed: xcrun: error: unable to find utility "metal"',
  metal_toolchain: { metal: null, metallib: null, metal_error: 'xcrun --find metal failed', metallib_error: 'xcrun --find metallib failed' },
  cumetal_path: null, cumetal_error: 'cumetal not found', cumetalc_path: null, cumetalc_error: 'cumetalc not found',
  version: null, version_error: null, doctor: null, doctor_error: null,
});
const installed = () => ({
  ...cltOnly(),
  reason: null,
  state: 'available',
  metal_toolchain: { metal: '/x/metal', metallib: '/x/metallib', metal_error: null, metallib_error: null },
  cumetal_path: '/opt/homebrew/bin/cumetal', cumetal_error: null, cumetalc_path: '/opt/homebrew/bin/cumetalc', cumetalc_error: null,
  version: '0.4.0', doctor: { success: true, exit_code: 0, output_excerpt: 'ok', truncated: false },
});

test('neutral tone is a token, not danger, and differs from success', () => {
  assert.equal(runtimeToneTextClass.optional, 'text-inkMuted');
  assert.equal(runtimeToneTextClass.failed, 'text-danger');
  assert.equal(runtimeToneTextClass.ok, 'text-success');
});

test('CuMetal not installed / prerequisites missing is optional, never ok or danger', () => {
  const notInstalled = cumetalStatusView(cltOnly());
  assert.deepEqual(notInstalled, { tone: 'optional', labelKey: 'mlx.cumetal.state.notInstalled', optionalNote: true });
  // CLI installed but the Metal toolchain (full Xcode) is missing.
  const toolchainOnly = { ...installed(), state: 'unavailable', reason: 'xcrun --find metal failed',
    metal_toolchain: { metal: null, metallib: null, metal_error: 'x', metallib_error: 'y' },
    doctor: { success: false, exit_code: 1, output_excerpt: '', truncated: false } };
  assert.deepEqual(cumetalStatusView(toolchainOnly), { tone: 'optional', labelKey: 'mlx.cumetal.state.prereqsMissing', optionalNote: true });
});

test('CuMetal real failures stay danger and available stays ok', () => {
  assert.equal(cumetalStatusView(installed()).tone, 'ok');
  const doctorFailed = { ...installed(), state: 'unavailable', reason: 'cumetal doctor failed (exit code Some(1))',
    doctor: { success: false, exit_code: 1, output_excerpt: 'boom', truncated: false } };
  assert.deepEqual(cumetalStatusView(doctorFailed), { tone: 'failed', labelKey: 'mlx.cumetal.state.unavailable', optionalNote: false });
  const doctorTimedOut = { ...installed(), state: 'unavailable', reason: 'cumetal doctor timed out after 30s',
    doctor: null, doctor_error: 'cumetal doctor timed out after 30s' };
  assert.equal(cumetalStatusView(doctorTimedOut).tone, 'failed');
});

test('CuMetal evidence rows: absence is neutral, a probe that ran and errored is danger', () => {
  assert.equal(cumetalRowTone('prerequisite', 'xcrun --find metal failed'), 'optional');
  assert.equal(cumetalRowTone('probe', null), 'optional');
  assert.equal(cumetalRowTone('probe', 'cumetal version failed (exit code Some(2))'), 'failed');
});

test('CUDA smoke: unavailable is optional; a run that did not pass is danger', () => {
  assert.deepEqual(cumetalSmokeView({ state: 'unavailable', reason: 'cumetal not found', all_passed: false, manifest: null, workloads: [] }),
    { tone: 'optional', labelKey: 'mlx.cumetal.state.prereqsMissing', optionalNote: true });
  assert.equal(cumetalSmokeView({ state: 'ran', reason: null, all_passed: false, manifest: null, workloads: [] }).tone, 'failed');
  assert.equal(cumetalSmokeView({ state: 'ran', reason: null, all_passed: true, manifest: null, workloads: [] }).tone, 'ok');
});

test('oMLX: not detected is optional, unanswered probe is not claimed either way', () => {
  assert.deepEqual(omlxProbeView(true, { installed: false }),
    { tone: 'optional', labelKey: 'mlx.inference.readiness.omlx.notInstalled', optionalNote: true });
  assert.equal(omlxProbeView(true, undefined).tone, 'optional');
  assert.equal(omlxProbeView(true, { installed: true }).tone, 'ok');
  const pending = omlxProbeView(false, undefined);
  assert.equal(pending.tone, 'pending');
  assert.notEqual(pending.labelKey, 'mlx.inference.readiness.omlx.notInstalled');
});

test('optional wording says so in both languages', () => {
  for (const key of ['mlx.cumetal.state.notInstalled', 'mlx.cumetal.state.prereqsMissing', 'mlx.inference.readiness.omlx.notInstalled']) {
    assert.ok(translations.ko[key].startsWith('선택 기능 · '), key);
    assert.ok(translations.en[key].startsWith('Optional · '), key);
  }
});

const cumetalCards = ['components/mlx/CumetalCard.tsx', 'components/mlx/CumetalSmokeCard.tsx', 'lib/optionalRuntimeTone.ts'];
for (const prefix of ['mlx.cumetal.', 'mlx.cumetalSmoke.']) {
  test(`${prefix} keys: ko/en parity, placeholders, all referenced exist, none unused`, () => {
    const keysOf = language => Object.keys(translations[language]).filter(key => key.startsWith(prefix));
    const ko = keysOf('ko'), en = keysOf('en');
    assert.deepEqual([...ko].sort(), [...en].sort());
    const params = text => [...text.matchAll(/\{(\w+)\}/g)].map(m => m[1]).sort();
    for (const key of ko) assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
    const source = cumetalCards.map(src).join('\n');
    // Template keys built from backend enums: mlx.cumetalSmoke.{step,verdict,parity,provenance}.<value>.
    const dynamic = [...source.matchAll(/`(mlx\.cumetal(?:Smoke)?\.[\w.]+)\.\$\{/g)].map(m => `${m[1]}.`);
    const referenced = new Set([...source.matchAll(/'(mlx\.cumetal(?:Smoke)?\.[\w.]+)'/g)].map(m => m[1]));
    for (const key of referenced) for (const language of ['ko', 'en']) assert.ok(translations[language][key], `${language} lacks ${key}`);
    assert.deepEqual(en.filter(key => !referenced.has(key) && !dynamic.some(d => key.startsWith(d))), [], `${prefix} keys unused`);
  });
}

function render(Card, language) {
  const dict = translations[language];
  const t = (key, params = {}) => Object.entries(params).reduce((text, [k, v]) => text.replaceAll(`{${k}}`, String(v)), dict[key] ?? key);
  return renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { language, t, setLanguage() {} } }, React.createElement(Card)));
}
for (const [name, eyebrowKey] of [['CumetalCard', 'mlx.cumetal.eyebrow'], ['CumetalSmokeCard', 'mlx.cumetal.eyebrow'], ['MlxOrphanedProcessesCard', 'mlx.orphans.eyebrow']]) {
  test(`${name} renders its localized eyebrow and no raw keys`, async () => {
    const Card = (await import(new URL(`components/mlx/${name}.js`, output)))[name];
    for (const language of ['ko', 'en']) {
      const html = render(Card, language);
      assert.ok(!/mlx\.(cumetal|cumetalSmoke|orphans)\./.test(html), `${name} (${language}) leaked a raw key`);
      assert.ok(html.includes(`>${translations[language][eyebrowKey]}<`), `${name} (${language}) is missing its eyebrow`);
    }
  });
}

test('CuMetal setup guidance follows what is installed (JIT note only when the CLI exists)', async () => {
  const { translations } = await import(new URL('i18n/translations.js', output));
  const toolchain = { metal: '/x/metal', metallib: '/x/metallib', metal_error: null, metallib_error: null };
  const noToolchain = { metal: null, metallib: null, metal_error: 'x', metallib_error: 'y' };
  // Owner's Mac: no CLI, no toolchain -> full order only; the JIT note would be a false promise.
  assert.deepEqual(cumetalSetupNoteKeys(cltOnly()), ['mlx.cumetal.setupOrder']);
  // CLI present, toolchain missing -> the JIT note is true here.
  assert.deepEqual(cumetalSetupNoteKeys({ ...installed(), state: 'unavailable', metal_toolchain: noToolchain }),
    ['mlx.cumetal.aotNote', 'mlx.cumetal.toolchainHint']);
  // Toolchain present, CLI missing -> only the brew install step remains.
  assert.deepEqual(cumetalSetupNoteKeys({ ...cltOnly(), metal_toolchain: toolchain }), ['mlx.cumetal.cliHint']);
  assert.deepEqual(cumetalSetupNoteKeys(installed()), []);
  for (const lang of ['ko', 'en']) {
    for (const key of ['mlx.cumetal.setupOrder', 'mlx.cumetal.aotNote', 'mlx.cumetal.toolchainHint', 'mlx.cumetal.cliHint']) {
      assert.ok(translations[lang][key], `${lang} ${key}`);
    }
  }
});
