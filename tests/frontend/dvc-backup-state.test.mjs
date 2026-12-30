// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

// tsc preserves extensionless bundler imports; resolve only those emitted local files.
const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
registerHooks({ resolve(specifier, context, next) {
  if (specifier.startsWith('.') && context.parentURL?.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, context.parentURL);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });
const { DvcBackupState } = await import(new URL('components/pipeline/DvcCard.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));

const status = (patch) => ({
  initialized: false, remote_url: null, current_tag: null, dataset_path: '/h/lancedb', tags: [],
  last_error: null, backup_source: null, backed_up_at: null, covers_dataset: false,
  needs_new_backup: false, ...patch,
});
const render = (language, patch) => {
  const t = (key, params = {}) => Object.entries(params).reduce(
    (text, [name, value]) => text.replace(`{${name}}`, String(value)), translations[language][key]);
  return renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { language, t } },
    React.createElement(DvcBackupState, { status: status(patch) })));
};
const table = { initialized: true, backup_source: '/h/lancedb/kb.lance',
  backed_up_at: '2026-12-28T10:00:00+09:00' };

for (const language of ['ko', 'en']) {
  const text = (key) => translations[language][key].split('{')[0];

  test(`${language}: a backup of one table says what and when, and that it is not the whole store`, () => {
    const html = render(language, table);
    assert.ok(html.includes('/h/lancedb/kb.lance'));
    assert.ok(html.includes(new Date(table.backed_up_at).toLocaleString(language === 'en' ? 'en-US' : 'ko-KR')));
    assert.ok(html.includes(text('dvc.partialBackup')));
    assert.ok(!render(language, { ...table, covers_dataset: true }).includes(text('dvc.partialBackup')));
  });

  test(`${language}: an old .dvc folder and a status error are shown`, () => {
    const html = render(language, { needs_new_backup: true, last_error: 'Cannot read record' });
    assert.ok(html.includes(translations[language]['dvc.needsNewBackup']));
    assert.ok(html.includes('Cannot read record'));
    const clean = render(language, {});
    assert.ok(!clean.includes(text('dvc.needsNewBackup')) && !clean.includes(text('dvc.lastError')));
    assert.ok(!clean.includes(text('dvc.lastBackup')));
  });
}
