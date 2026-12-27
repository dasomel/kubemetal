// Run: make test-frontend (or pnpm test:frontend). Issue #385.
// Checks the markup only: no layout engine runs here, so this does not prove that the header
// fits, wraps or is unchanged at any width. That was observed in WebKit captures.
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const stubs = {
  '../../hooks/useMetrics': 'export const useMetrics = () => globalThis.metrics;',
  '../../i18n/i18nContext':
    'export const useTranslation = () => ({ language: "ko", setLanguage() {}, t: (key) => globalThis.words[key] ?? key });',
};
registerHooks({ resolve(specifier, context, next) {
  if ((context.parentURL ?? '').startsWith(output) && specifier in stubs) {
    return { url: `data:text/javascript,${encodeURIComponent(stubs[specifier])}`, shortCircuit: true };
  }
  return next(specifier, context);
} });

globalThis.__APP_VERSION__ = '0.0.0';
const { translations } = await import(new URL('i18n/translations.js', output));
const { Header } = await import(new URL('components/common/Header.js', output));

for (const language of ['ko', 'en']) {
  test(`${language}: the header wraps by its own width and keeps every badge`, () => {
    globalThis.words = translations[language];
    globalThis.metrics = { used_memory_gb: 1, total_memory_gb: 2, memory_usage_percentage: 50, gpu_usage_percentage: 7 };
    const html = renderToStaticMarkup(React.createElement(Header));

    assert.match(html, /<header class="@container /, 'the header needs a query container');
    assert.equal(html.match(/@max-\[58rem\]:flex-wrap/g)?.length, 2, 'the bar and the badge group wrap');
    assert.ok(html.includes('@max-[58rem]:whitespace-nowrap'), 'badge text stays on one line');
    const classes = [...html.matchAll(/class="([^"]*)"/g)].flatMap((m) => m[1].split(/\s+/));
    // Viewport variants have no leading "@"; container variants (@max-[58rem]:) do.
    assert.deepEqual(classes.filter((c) => /^(max-|min-)?(sm|md|lg|xl|2xl|\[[^\]]*\]):|^(min|max)-\[/.test(c)), [],
      'no viewport breakpoint');
    assert.deepEqual(classes.filter((c) => /(^|:)(hidden|invisible|sr-only|truncate|line-clamp-.+|overflow(-[xy])?-(hidden|clip))$/.test(c)), [],
      'nothing hidden or cut');
    for (const text of ['1.0 / 2GB · 50%', 'GPU 7%', translations[language]['header.vmVirt'], '>KR<', '>EN<']) {
      assert.ok(html.includes(text), text);
    }
  });
}
