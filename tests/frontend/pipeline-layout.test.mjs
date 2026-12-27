// Run: make test-frontend (or pnpm test:frontend). Issue #382.
// Checks the markup only: no layout engine runs here, so this does not prove that anything
// fits, wraps or switches at a given width. That was observed in WebKit captures.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const stubs = {
  '../../hooks/useColima': 'export const useColima = () => ({ status: { is_running: true, artifact_store_wired: true } });',
  '../../hooks/useDeployTarget': 'export const useExternalTarget = () => true;',
  '../../hooks/useHostPorts': 'export const useHostPorts = () => ({ urlFor: () => "http://127.0.0.1:1" });',
  '../../hooks/useModelHub': 'export const useModelHub = () => ({ localModels: [], downloads: [] });',
  '../../hooks/useMlx':
    'export const useMlx = () => ({ mlxStatus: { serving: { pid: 1, port: 8080, model_path: "/m" } } });',
  '../../hooks/useRegisteredModels':
    'export const useRegisteredModels = () => ({ models: [], refresh() {} });',
  '../../hooks/usePrefect': 'export const usePrefect = () => ({ evalResults: [] });',
  '../../i18n/i18nContext':
    'export const useTranslation = () => ({ t: (key) => globalThis.words[key] ?? key });',
  '../../lib/openEndpoint': 'export const openEndpoint = () => {};',
  './OrchestrationCard': 'export const OrchestrationCard = () => null;',
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.startsWith(output)) {
    if (specifier in stubs) {
      return { url: `data:text/javascript,${encodeURIComponent(stubs[specifier])}`, shortCircuit: true };
    }
    const candidate = new URL(`${specifier}.js`, parent);
    if (specifier.startsWith('.') && existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
const { PipelineView } = await import(new URL('components/pipeline/PipelineView.js', output));
const STAGES = ['infra', 'modelPrep', 'train', 'register', 'serving', 'eval', 'kagent'];

for (const language of ['ko', 'en']) {
  test(`${language}: the pipeline follows its own width and cuts no stage text`, () => {
    globalThis.words = translations[language];
    const html = renderToStaticMarkup(React.createElement(PipelineView));

    const titles = [...html.matchAll(/<h3[^>]*>([^<]*)<\/h3>/g)].map((m) => m[1]);
    assert.deepEqual(titles, STAGES.map((s) => translations[language][`pipeline.${s}Title`]));
    assert.ok(html.includes('class="@container"'), 'the stages need a query container');
    assert.doesNotMatch(html, /[\s"]md:/, 'no viewport breakpoint');
    assert.match(html, /"flex flex-col @4xl:flex-row [^"]*"/, 'a list that becomes one row');
    assert.doesNotMatch(html, /[\s":](truncate|line-clamp-)/, 'no ellipsis at any width');
    assert.doesNotMatch(html, /flex-row-reverse|flex-col-reverse|[\s:"]order-/, 'reading order is visual order');
  });
}
