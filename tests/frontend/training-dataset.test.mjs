import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output);
const { translations } = await import(new URL('i18n/translations.js', output));
const lib = await import(new URL('lib/trainingDataset.js', output));
const { DEFAULT_DATASET_PATH, describeDatasetCheck, datasetReady, shouldOfferSampleDataset } = lib;
const card = readFileSync(new URL('../../src/components/mlx/MlxFineTuneCard.tsx', import.meta.url), 'utf8');
const libSource = readFileSync(new URL('../../src/lib/trainingDataset.ts', import.meta.url), 'utf8');
const PREFIX = 'mlx.dataset.';
const keysOf = language => Object.keys(translations[language]).filter(key => key.startsWith(PREFIX));
const result = (state, extra = {}) => ({ kind: 'result', inspection: { state, resolved_path: null, missing_files: [], ...extra } });

test('mlx.dataset keys match between ko and en, with matching placeholders', () => {
  const ko = keysOf('ko'), en = keysOf('en');
  assert.ok(ko.length > 0);
  assert.deepEqual([...ko].sort(), [...en].sort());
  const params = text => [...text.matchAll(/\{(\w+)\}/g)].map(m => m[1]).sort();
  for (const key of ko) {
    for (const language of ['ko', 'en']) assert.ok(translations[language][key]?.trim(), `${language} ${key} is empty`);
    assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
  }
});

test('every mlx.dataset key referenced by the card or helper exists, and none is unused', () => {
  const referenced = new Set([...(card + libSource).matchAll(/'(mlx\.dataset\.[\w.]+)'/g)].map(m => m[1]));
  for (const key of referenced) for (const language of ['ko', 'en']) assert.ok(translations[language][key], `${language} lacks ${key}`);
  assert.deepEqual(keysOf('en').filter(key => !referenced.has(key)), []);
});

test('every inspection state maps to a defined status line', () => {
  const cases = [
    [{ kind: 'empty' }, 'mlx.dataset.empty', 'warning'],
    [{ kind: 'checking' }, 'mlx.dataset.checking', 'muted'],
    [{ kind: 'error', error: 'boom' }, 'mlx.dataset.checkFailed', 'danger'],
    [result('ok', { resolved_path: '/Users/x/d' }), 'mlx.dataset.ok', 'success'],
    [result('not_found'), 'mlx.dataset.notFound', 'warning'],
    [result('not_directory'), 'mlx.dataset.notDirectory', 'danger'],
    [result('missing_files', { missing_files: ['train.jsonl', 'valid.jsonl'] }), 'mlx.dataset.missingFiles', 'warning'],
    [result('not_allowed'), 'mlx.dataset.notAllowed', 'danger'],
  ];
  for (const [check, key, tone] of cases) {
    const line = describeDatasetCheck(check);
    assert.equal(line.key, key);
    assert.equal(line.tone, tone);
    assert.ok(translations.ko[line.key] && translations.en[line.key]);
  }
  assert.deepEqual(describeDatasetCheck(result('missing_files', { missing_files: ['train.jsonl', 'valid.jsonl'] })).params, { files: 'train.jsonl, valid.jsonl' });
  assert.deepEqual(describeDatasetCheck({ kind: 'error', error: 'boom' }).params, { error: 'boom' });
  // An unknown future state is never reported as usable.
  assert.equal(describeDatasetCheck(result('weird')).key, 'mlx.dataset.checkFailed');
});

test('Start is allowed only on a confirmed ok — never after a failed or pending check', () => {
  assert.equal(datasetReady(result('ok')), true);
  for (const check of [{ kind: 'empty' }, { kind: 'checking' }, { kind: 'error', error: 'x' },
    result('not_found'), result('not_directory'), result('missing_files'), result('not_allowed'), result('weird')]) {
    assert.equal(datasetReady(check), false, JSON.stringify(check));
  }
});

test('the sample button is offered only for a missing default path', () => {
  assert.equal(DEFAULT_DATASET_PATH, '~/.kubemetal/datasets/smoke');
  assert.equal(shouldOfferSampleDataset(result('not_found'), DEFAULT_DATASET_PATH, 'mlx-lm'), true);
  assert.equal(shouldOfferSampleDataset(result('not_found'), ` ${DEFAULT_DATASET_PATH} `, 'mlx-lm'), true);
  assert.equal(shouldOfferSampleDataset(result('not_found'), '~/my-data', 'mlx-lm'), false);
  assert.equal(shouldOfferSampleDataset(result('missing_files'), DEFAULT_DATASET_PATH, 'mlx-lm'), false);
  assert.equal(shouldOfferSampleDataset(result('ok'), DEFAULT_DATASET_PATH, 'mlx-lm'), false);
  assert.equal(shouldOfferSampleDataset({ kind: 'error', error: 'x' }, DEFAULT_DATASET_PATH, 'mlx-lm'), false);
  // The sample is text-only; mlx_vlm.lora needs messages/images columns, so never offer it there.
  assert.equal(shouldOfferSampleDataset(result('not_found'), DEFAULT_DATASET_PATH, 'mlx-vlm'), false);
});

test('the card prechecks before Start and never uses alert()', () => {
  assert.ok(card.includes('inspectTrainingDataset'));
  assert.ok(card.includes('datasetReady(check)'));
  assert.ok(!/\balert\(/.test(card));
});
