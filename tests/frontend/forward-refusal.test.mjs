// Run: make test-frontend (or pnpm test:frontend).
// D70: every refusal code the backend can send has a Korean and an English sentence that names
// what the user needs and never claims less was sent than was.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
const { errorText } = await import(`${output}lib/forwardRefusal.js`);
const { translations } = await import(`${output}i18n/translations.js`);
const { nodeToOpen } = await import(`${output}lib/ingestNodes.js`);

const source = readFileSync(
  new URL('../../src-tauri/src/commands/port_forward/target.rs', import.meta.url),
  'utf8',
);
const uploadStates = [
  'moved_during_upload',
  'target_changed_during_upload',
  'unconfirmed_after_upload',
];
const states = ['other_target', 'unknown', 'none', 'port_taken', 'moved', 'runner_stale', ...uploadStates];
const nothingDone = { ko: '작업하지 않았습니다', en: 'Nothing was done' };

const secretSource = readFileSync(
  new URL('../../src-tauri/src/commands/access/secret.rs', import.meta.url),
  'utf8',
);
const secretCodes = [
  'not_found', 'timeout', 'unreachable', 'forbidden', 'unauthorized', 'unreadable', 'failed',
];

const t = (language) => (key, params = {}) => {
  assert.ok(translations[language][key], `${language} ${key}`);
  return Object.entries(params).reduce(
    (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
    translations[language][key],
  );
};
const refusal = (state, sent = 0, push_error = null) =>
  `forward_refused:${JSON.stringify({ state, service: 'mlflow', target: 'old-ctx', saved: 'new-ctx/ns', sent, push_error, port: 5001 })}`;

test('the states are the backend ones', () => {
  for (const state of states) assert.ok(source.includes(`"${state}"`), state);
});

for (const language of ['ko', 'en']) {
  test(`refusals are sentences in ${language}`, () => {
    for (const state of states) {
      for (const sent of [0, 2]) {
        const text = errorText(refusal(state, sent), t(language));
        assert.ok(!text.includes('forward_refused') && !/\{\w+\}/.test(text), text);
        const unnamed = ['runner_stale', 'target_changed_during_upload'].includes(state);
        assert.ok(unnamed || text.includes('mlflow'), text);
        assert.ok(text.includes('new-ctx/ns'), text);
        // Nothing done is said only when nothing was, and never about an upload that ran.
        const expected = sent === 0 && !uploadStates.includes(state);
        assert.equal(text.includes(nothingDone[language]), expected, text);
        if (sent) assert.ok(text.includes('2'), text);
      }
    }
    for (const state of ['other_target', 'target_changed_during_upload']) {
      assert.ok(errorText(refusal(state, 2), t(language)).includes('old-ctx'), state);
    }
    assert.ok(errorText(refusal('port_taken'), t(language)).includes('5001'));
    for (const state of uploadStates) {
      const done = errorText(refusal(state), t(language));
      const failed = errorText(refusal(state, 0, 'push broke'), t(language));
      assert.ok(done.includes(translations[language]['forward.refused.uploadReportedDone']), done);
      assert.ok(failed.includes('push broke') && !/\{\w+\}/.test(failed), failed);
    }
  });
}

test('any other error is unchanged', () => {
  assert.equal(errorText('curl exit 7', t('en')), 'curl exit 7');
  assert.equal(errorText('forward_refused:{', t('en')), 'forward_refused:{');
});

test('a failed backup node is opened, whatever failed it', () => {
  const node = (node_id, status, details) => ({ node_id, status, details });
  const done = node('lancedb_index', 'completed', '');
  for (const details of ['DVC backup failed at dvc add: boom', refusal('none')]) {
    assert.equal(nodeToOpen([done, node('dvc_backup', 'failed', details)]), 'dvc_backup');
  }
  assert.equal(nodeToOpen([done, node('dvc_backup', 'completed', 'ok')]), undefined);
});

// #400: why the S3 credential Secret was not read, on the access card and for a backup.
for (const language of ['ko', 'en']) {
  test(`an unread Secret is a sentence in ${language}`, () => {
    const seen = new Set();
    for (const code of secretCodes) {
      assert.ok(secretSource.includes(`"${code}"`), code);
      for (const backup of [false, true]) {
        const payload = { code, saved: 'ctx/ns', detail: 'kubectl said', backup };
        const text = errorText(`secret_unread:${JSON.stringify(payload)}`, t(language));
        assert.ok(!text.includes('secret_unread') && !/\{\w+\}/.test(text), text);
        assert.ok(text.includes('ctx/ns'), text);
        assert.equal(text.includes('kubectl said'), code !== 'not_found', text);
        assert.equal(text.startsWith(nothingDone[language]), backup, text);
        seen.add(text);
      }
    }
    assert.equal(seen.size, secretCodes.length * 2);
  });
}
