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
const { BenchmarkHostEvidenceList } = await import(new URL('components/mlx/GpuBenchmarkCard.js', output));
const source = readFileSync(new URL('../../src/components/mlx/GpuBenchmarkCard.tsx', import.meta.url), 'utf8');

// Read from BENCHMARK_HOST_SOURCES in metrics.rs (same Rust-source pattern as wake-reverification.test.mjs),
// so the fixture cannot drift from the backend constant.
const rustSources = readFileSync(new URL('../../src-tauri/src/commands/metrics.rs', import.meta.url), 'utf8')
  .match(/const BENCHMARK_HOST_SOURCES: BenchmarkHostSources = BenchmarkHostSources \{([\s\S]*?)\n\};/)?.[1];
assert.ok(rustSources, 'BENCHMARK_HOST_SOURCES not found in metrics.rs');
const sources = Object.fromEntries([...rustSources.matchAll(/(\w+): ("(?:[^"\\]|\\.)*"),/g)].map(([, k, v]) => [k, JSON.parse(v)]));
assert.deepEqual(Object.keys(sources).sort(), ['chip', 'gpu_cores', 'mlx_device', 'mlx_version', 'os_version']);
// mlx_version/mlx_device as printed by a real gpu_benchmark.py run (mlx 0.32.5).
const known = () => ({
  chip: 'Apple M4 Max', gpu_cores: 40, os_version: '26.2', mlx_version: '0.32.5', mlx_device: 'Device(gpu, 0)',
  hardware_spec_error: null, chip_error: null, gpu_cores_error: null, os_version_error: null, mlx_version_error: null, sources,
});
const unknown = () => ({
  ...known(), chip: null, gpu_cores: null, os_version: null, mlx_version: null,
  hardware_spec_error: 'sysctl machdep.cpu.brand_string failed: boom',
  os_version_error: 'Could not read macOS product version: unsupported',
  mlx_version_error: 'gpu_benchmark.py found neither mlx.core.__version__ nor package metadata for mlx',
});

function render(host, language) {
  const dict = translations[language];
  const t = (key, params = {}) => Object.entries(params).reduce((text, [k, v]) => text.replaceAll(`{${k}}`, String(v)), dict[key] ?? key);
  return renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { language, t, setLanguage() {} } },
    React.createElement(BenchmarkHostEvidenceList, { host })));
}
const unescape = html => html.replaceAll('&quot;', '"').replaceAll('&amp;', '&');

test('every mlx.gpuBenchmark key used by the card exists in ko and en with matching placeholders', () => {
  const keys = new Set([...source.matchAll(/'(mlx\.gpuBenchmark\w+)'/g)].map(m => m[1]));
  assert.ok(keys.has('mlx.gpuBenchmarkHostUnavailable'));
  const params = text => [...text.matchAll(/\{(\w+)\}/g)].map(m => m[1]).sort();
  for (const key of keys) {
    for (const language of ['ko', 'en']) assert.ok(translations[language][key]?.trim(), `${language} lacks ${key}`);
    assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
  }
});

for (const language of ['ko', 'en']) {
  const dict = translations[language];
  test(`${language}: known host evidence renders every value and its source`, () => {
    const html = unescape(render(known(), language));
    for (const value of ['Apple M4 Max', '>40<', '26.2', '0.32.5', 'Device(gpu, 0)']) assert.ok(html.includes(value), `${value} missing`);
    for (const key of ['Chip', 'GpuCores', 'OsVersion', 'MlxVersion', 'MlxDevice']) {
      assert.ok(html.includes(dict[`mlx.gpuBenchmarkHost${key}`]), `${key} label missing`);
    }
    for (const src of Object.values(sources)) assert.ok(html.includes(src), `source ${src} missing`);
    assert.ok(!html.includes(dict['mlx.gpuBenchmarkHostUnavailable'].split('{')[0]), 'nothing is unavailable');
  });

  test(`${language}: unknown host facts render as unavailable with their reason, never a guess`, () => {
    const html = unescape(render(unknown(), language));
    const unavailable = reason => dict['mlx.gpuBenchmarkHostUnavailable'].replace('{reason}', reason);
    // chip and gpu_cores both fall back to the hardware_spec_error reason.
    assert.equal(html.split(unavailable('sysctl machdep.cpu.brand_string failed: boom')).length - 1, 2);
    assert.ok(html.includes(unavailable('Could not read macOS product version: unsupported')));
    assert.ok(html.includes(unavailable('gpu_benchmark.py found neither mlx.core.__version__ nor package metadata for mlx')));
    assert.ok(!html.includes('Apple M4 Max') && !html.includes('0.32.5'));
    assert.ok(html.includes('Device(gpu, 0)'));
    assert.ok(html.includes('text-warning') && !/#[0-9a-fA-F]{3,6}\b/.test(html), 'tokens only');
  });
}
