// Run: make test-frontend (or pnpm test:frontend). #403: the pipeline's infrastructure stage,
// rendered, for a stack or VM that was not read.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

const stubs = {
  '../../hooks/useColima': 'export const useColima = () => ({ status: globalThis.cluster });',
  '../../hooks/useDeployTarget': 'export const useExternalTarget = () => false; export const useExternalFullStack = () => false;',
  '../../hooks/useForwards': 'export const useForwards = () => ({ forwards: [] });',
  '../common/ForwardNotice': 'export const ForwardNotice = () => null;',
  '../../hooks/useModelHub': 'export const useModelHub = () => ({ localModels: [], downloads: [] });',
  '../../hooks/useMlx': 'export const useMlx = () => ({ mlxStatus: null });',
  '../../hooks/useRegisteredModels':
    'export const useRegisteredModels = () => ({ models: [], refresh() {} });',
  '../../hooks/usePrefect': 'export const usePrefect = () => ({ evalResults: [] });',
  '../../i18n/i18nContext': `export const useTranslation = () => ({ t: (key, params = {}) =>
    Object.entries(params).reduce((s, [k, v]) => s.replace('{' + k + '}', () => v),
      globalThis.words[key] ?? key) });`,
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

const running = {
  is_running: true,
  kubernetes_active: true,
  mlflow_ready: false,
  seaweedfs_ready: false,
  artifact_store_wired: false,
  stack_provisioned: true,
  stack_probe_error: null,
  status_probe_error: null,
};
const render = (language, patch) => {
  globalThis.words = translations[language];
  globalThis.cluster = { ...running, ...patch };
  const html = renderToStaticMarkup(React.createElement(PipelineView));
  // The first stage card is the infrastructure one.
  return html.split('<h3')[1];
};

for (const language of ['ko', 'en']) {
  const word = (key) => translations[language][key];
  test(`${language}: an unread stack is unknown, not "not ready"`, () => {
    const read = render(language, {});
    assert.ok(read.includes(word('stack.notReady')) && !read.includes(word('pipeline.infraUnknown')), read);
    for (const patch of [
      { stack_probe_error: 'kubectl get deploy failed: refused' },
      { is_running: false, status_probe_error: 'colima status failed' },
    ]) {
      const html = render(language, patch);
      assert.ok(html.includes(word('pipeline.infraUnknown')), html);
      assert.ok(!html.includes(word('stack.notReady')) && !html.includes(word('pipeline.infraHintProvision')), html);
      if (patch.stack_probe_error) assert.ok(html.includes('refused'), html);
    }
  });
}
