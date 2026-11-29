import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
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
const { DownloadStatusCard } = await import(new URL('components/modelhub/DownloadStatusCard.js', output));
const { ModelDownloadStagingCard } = await import(new URL('components/modelhub/ModelDownloadStagingCard.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));
const t = language => (key, params = {}) => Object.entries(params).reduce((text, [k, v]) => text.replace(`{${k}}`, String(v)), translations[language][key]);
const wrap = (language, element) => renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { language, t: t(language), setLanguage() {} } }, element));
const base = { repo_id: 'MiniMaxAI/MiniMax-H3', total_files: 280, done_files: 272, resumed: false, resumable: false };
const reason = 'transformer_ref/diffusion_pytorch_model-00013-of-00014.safetensors download failed after 4 attempts: curl exit 56, last HTTP status 200: curl: (56) Recv failure: Connection reset by peer';

for (const language of ['ko', 'en']) {
  const dict = translations[language];
  test(`download error shows the full reason and the resume note (${language})`, () => {
    const html = wrap(language, React.createElement(DownloadStatusCard, { downloads: [{ ...base, state: 'error', error: reason, resumable: true }] }));
    assert.ok(html.includes(reason), 'full reason rendered verbatim');
    const before = html.slice(0, html.indexOf(reason));
    const reasonTag = before.slice(before.lastIndexOf('<span'));
    assert.ok(reasonTag.includes('break-all') && !reasonTag.includes('truncate'), `reason element wraps instead of clipping: ${reasonTag}`);
    assert.ok(html.includes(dict['modelhub.dl.resumable']));
    const kept = wrap(language, React.createElement(DownloadStatusCard, { downloads: [{ ...base, state: 'error', error: '  ', resumable: false }] }));
    assert.ok(kept.includes(dict['modelhub.dl.unknownError']), 'blank reason is labelled, not shown empty');
    assert.ok(!kept.includes(dict['modelhub.dl.resumable']), 'no resume promise without a kept attempt');
  });
  test(`resumed download says so (${language})`, () => {
    const html = wrap(language, React.createElement(DownloadStatusCard, { downloads: [{ ...base, state: 'downloading', resumed: true }] }));
    assert.ok(html.includes(dict['modelhub.dl.resuming']));
  });
  test(`staging marker is reported as a record, not as liveness (${language})`, () => {
    const entry = { id: 'a', state: 'unknown', reason: 'no_durable_liveness_evidence', size_bytes: 3, errors: [], marker: { repo_id: 'owner/model', revision: 'a'.repeat(40), state: 'interrupted' } };
    const inventory = { state: 'observed', observed_at_unix_ms: 1000, errors: [], truncated: false, entries: [
      entry,
      { ...entry, id: 'b', marker: { ...entry.marker, state: 'in_progress' } },
      { ...entry, id: 'c', state: 'active', reason: 'registered_attempt' },
    ] };
    const html = wrap(language, React.createElement(ModelDownloadStagingCard, { inventory, error: null, onRefresh() {} }));
    const interrupted = t(language)('modelhub.staging.markerInterrupted', { repo: 'owner/model', revision: 'a'.repeat(12) });
    const inProgress = t(language)('modelhub.staging.markerInProgress', { repo: 'owner/model', revision: 'a'.repeat(12) });
    assert.equal(html.split(interrupted).length - 1, 1, 'only the non-active interrupted entry promises resume');
    assert.equal(html.split(inProgress).length - 1, 2);
    assert.ok(!/delete|삭제하기|orphan/i.test(html));
  });
}
