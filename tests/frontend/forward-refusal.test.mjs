// Run: make test-frontend (or pnpm test:frontend).
// D70: every refusal code the backend can send has a Korean and an English sentence that names
// what the user needs.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
const { errorText } = await import(`${output}lib/forwardRefusal.js`);
const { translations } = await import(`${output}i18n/translations.js`);

const source = readFileSync(
  new URL('../../src-tauri/src/commands/port_forward/target.rs', import.meta.url),
  'utf8',
);
const states = ['other_target', 'unknown', 'none', 'moved', 'moved_during_upload', 'runner_stale'];

const t = (language) => (key, params = {}) => {
  assert.ok(translations[language][key], `${language} ${key}`);
  return Object.entries(params).reduce(
    (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
    translations[language][key],
  );
};
const refusal = (state, sent = 0) =>
  `forward_refused:${JSON.stringify({ state, service: 'mlflow', target: 'old-ctx', saved: 'new-ctx/ns', sent })}`;

test('the states are the backend ones', () => {
  for (const state of states) assert.ok(source.includes(`"${state}"`), state);
});

for (const language of ['ko', 'en']) {
  test(`refusals are sentences in ${language}`, () => {
    for (const state of states) {
      const text = errorText(refusal(state), t(language));
      assert.ok(!text.includes('forward_refused') && !/\{\w+\}/.test(text), text);
      assert.ok(text.includes('mlflow') || state === 'runner_stale', text);
    }
    const other = errorText(refusal('other_target'), t(language));
    assert.ok(other.includes('old-ctx') && other.includes('new-ctx/ns'), other);
    assert.ok(errorText(refusal('moved', 2), t(language)).includes('2'));
  });
}

test('any other error is unchanged', () => {
  assert.equal(errorText('curl exit 7', t('en')), 'curl exit 7');
  assert.equal(errorText('forward_refused:{', t('en')), 'forward_refused:{');
});
