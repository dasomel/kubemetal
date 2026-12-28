// Run: make test-frontend (or pnpm test:frontend).
// #413: every reason the bridge probe can give has a sentence with a next step in both
// languages, and the namespace is created only after the user confirms it.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
const { translations } = await import(`${output}i18n/translations.js`);
const { errorText } = await import(`${output}lib/forwardRefusal.js`);
const { createNamespaceThenDetect } = await import(`${output}lib/createNamespace.js`);

const backend = readFileSync(
  new URL('../../src-tauri/src/commands/deploy_target.rs', import.meta.url),
  'utf8',
).split('#[cfg(test)]\nmod ')[0];
const reasons = [
  'not_probed',
  'no_interface_candidates',
  'unreachable_from_cluster',
  'probe_timeout',
  'namespace_missing',
  'probe_forbidden',
  'probe_denied',
  'probe_quota',
  'probe_image_pull',
  'probe_not_run',
  'namespace_terminating',
  'other_answered',
  'namespace_create_failed',
  'namespace_create_unknown',
  'detect_failed',
];

test('every reason the backend gives has a sentence in both languages', () => {
  const given = new Set(
    backend.match(/"(no_interface_candidates|unreachable_from_cluster|namespace_missing|namespace_terminating|other_answered|probe_[a-z_]+)"/g)
      .map((quoted) => quoted.slice(1, -1)),
  );
  for (const reason of given) assert.ok(reasons.includes(reason), reason);
  for (const language of ['ko', 'en']) {
    for (const reason of reasons) {
      const text = translations[language][`deployTarget.bridgeReason.${reason}`];
      assert.ok(text, `${language} ${reason}`);
      assert.ok(!text.includes(reason) && !/\{\w+\}/.test(text), text);
    }
    for (const key of [
      'deployTarget.createNamespace',
      'deployTarget.createNamespaceBusy',
      'deployOp.describe.create_namespace',
      'deployOp.question.create_namespace',
    ]) {
      assert.ok(translations[language][key], `${language} ${key}`);
    }
  }
});

const target = { context: 'ext', namespace: 'kubemetal' };
const summary = { context: 'ext', namespace: 'kubemetal', operation_id: 'op-1' };
function deps(confirmed, failure) {
  const calls = [];
  return {
    calls,
    confirm: async (context, namespace) => {
      calls.push(['confirm', context, namespace]);
      return confirmed;
    },
    create: async (args) => {
      calls.push(['create', args]);
      if (failure) throw failure;
    },
    detect: async () => calls.push(['detect']),
  };
}

test('nothing is created without the confirmation', async () => {
  const d = deps(null);
  assert.equal(await createNamespaceThenDetect(target, d), null);
  assert.deepEqual(d.calls, [['confirm', 'ext', 'kubemetal']]);
});

test('the confirmed namespace is created and detection runs again', async () => {
  const d = deps(summary);
  assert.equal(await createNamespaceThenDetect(target, d), null);
  assert.deepEqual(d.calls.slice(1), [
    ['create', { context: 'ext', namespace: 'kubemetal', expectedTarget: summary }],
    ['detect'],
  ]);
});

test('a failed creation is returned and nothing is detected', async () => {
  const d = deps(summary, 'kubectl apply failed: x');
  assert.equal(await createNamespaceThenDetect(target, d), 'kubectl apply failed: x');
  assert.equal(d.calls.at(-1)[0], 'create');
});

test('a refused context or namespace is a sentence, not a code', () => {
  for (const language of ['ko', 'en']) {
    const t = (key, params = {}) =>
      Object.entries(params).reduce(
        (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
        translations[language][key] ?? assert.fail(`${language} ${key}`),
      );
    for (const [field, value] of [['namespace', '-A'], ['context', ''], ['image_registry', 'https://x']]) {
      const text = errorText(`invalid_target:${JSON.stringify({ field, value })}`, t);
      assert.ok(!text.includes('invalid_target') && !/\{\w+\}/.test(text), text);
      assert.ok(text.includes(value), text);
    }
  }
});

test('a refused provisioning shows the reason, not its code', () => {
  for (const language of ['ko', 'en']) {
    const t = (key, params = {}) =>
      Object.entries(params).reduce(
        (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
        translations[language][key] ?? assert.fail(`${language} ${key}`),
      );
    const text = errorText('bridge_unverified:{"reason_code":"namespace_missing","candidates":[]}', t);
    assert.ok(!text.includes('bridge_unverified') && !text.includes('namespace_missing'), text);
    // #415: the dialog is not the card: nothing in it is "below".
    assert.equal(text, translations[language]['deployTarget.bridgeRefused']);
    assert.ok(!/below|아래/i.test(text), text);
  }
});
