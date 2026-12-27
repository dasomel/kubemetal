// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');

// The real panel with stand-in hooks: a static render runs no effects, so no IPC happens.
const stubs = {
  '../../hooks/useColima': `export const useColima = () => ({ status: { is_running: true,
    kubernetes_active: true, mlflow_ready: true, seaweedfs_ready: true, artifact_store_wired: true },
    loading: false, portForwardStatus: null });`,
  // isColima is derived as the real hook derives it.
  '../../hooks/useDeployTarget': `export const useDeployTarget = () => {
    const { target, managedContext } = globalThis.deploy;
    return { target, managedContext, isColima: target?.context === managedContext }; };`,
  '../../hooks/usePrefect': `export const usePrefect = () => ({ status: null });`,
  '../../hooks/useServiceAccess': `export const useServiceAccess = () => ({ services: [], refresh() {} });`,
  '../../i18n/i18nContext': `export const useTranslation = () => ({
    t: (key) => globalThis.words[globalThis.language][key] ?? key });`,
};
registerHooks({ resolve(specifier, context, next) {
  const parent = context.parentURL ?? '';
  if (parent.endsWith('/ProvisionPanel.js') && stubs[specifier]) {
    return { url: `data:text/javascript,${encodeURIComponent(stubs[specifier])}`, shortCircuit: true };
  }
  if (specifier.startsWith('.') && parent.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, parent);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });

const { translations } = await import(new URL('i18n/translations.js', output));
globalThis.words = translations;
const { ProvisionPanel } = await import(new URL('components/services/ProvisionPanel.js', output));

const captions = {
  en: 'MLflow and SeaweedFS states are those of the app&#x27;s own Colima cluster, not of the selected target.',
  ko: 'MLflow와 SeaweedFS 상태는 선택한 대상이 아니라 앱 자체 Colima 클러스터의 상태입니다.',
};
const target = (context) => ({ context, namespace: 'n', bridge: { kind: 'keep-base' } });

function render(deploy, language) {
  Object.assign(globalThis, { deploy, language });
  return renderToStaticMarkup(React.createElement(ProvisionPanel));
}

for (const [language, caption] of Object.entries(captions)) {
  test(`${language}: an external target says whose states the cards show`, () => {
    const html = render({ target: target('external'), managedContext: 'colima-kubemetal' }, language);
    assert.equal(html.split(caption).length - 1, 1);
  });

  test(`${language}: no such caption for Colima or before the target is known`, () => {
    for (const deploy of [
      { target: target('colima-kubemetal'), managedContext: 'colima-kubemetal' },
      { target: null, managedContext: null },
      { target: null, managedContext: 'colima-kubemetal' },
      { target: target('colima-kubemetal'), managedContext: null },
    ]) {
      assert.ok(!render(deploy, language).includes(caption), JSON.stringify(deploy));
    }
  });
}
