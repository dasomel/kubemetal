// Run: make test-frontend (or pnpm test:frontend).
// #403: a cut kubectl run has a sentence in both languages; after a write it claims neither
// success nor failure.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
const { errorText, isKubectlTimeout } = await import(`${output}lib/forwardRefusal.js`);
const { translations } = await import(`${output}i18n/translations.js`);

const source = readFileSync(
  new URL('../../src-tauri/src/services/bounded.rs', import.meta.url),
  'utf8',
);
const ops = source
  .match(/pub\(crate\) enum Op \{([^}]*)\}/)[1]
  .split('\n')
  .map((line) => line.trim())
  .filter((line) => /^[A-Z]\w*,$/.test(line))
  .map((line) => line.slice(0, -1).replace(/(?<=[a-z])[A-Z]/g, '_$&').toLowerCase());

const t = (language) => (key, params = {}) => {
  assert.ok(translations[language][key], `${language} ${key}`);
  return Object.entries(params).reduce(
    (text, [name, value]) => text.replaceAll(`{${name}}`, String(value)),
    translations[language][key],
  );
};
const cut = (op, reported = '') =>
  `kubectl_timeout:${JSON.stringify({ op, target: 'ctx/ns', seconds: 600, check: 'kubectl get x', reported,
    ...(['helm', 'airgap_install'].includes(op) ? { uninstall: "helm uninstall r -n kagent --kube-context 'a b'",
      rollback: "helm rollback r -n kagent --kube-context 'a b'", stack: 'kubectl --context c get deploy -A' } : {}) })}`;
const unknownOutcome = { ko: '알 수 없습니다', en: 'unknown' };
const stillRunning = { ko: '중단하지 않았', en: 'was not stopped' };
const retrySafe = { ko: '다시 실행해도 안전', en: 'Running it again is safe' };

test('the operations are the backend ones', () => {
  assert.deepEqual(ops, ['read', 'contexts', 'apply', 'delete', 'probe', 'colima_status',
    'colima_start', 'colima_stop', 'helm', 'airgap_download', 'airgap_install']);
});

for (const language of ['ko', 'en']) {
  test(`a cut run is a sentence in ${language}`, () => {
    for (const op of ops) {
      const text = errorText(cut(op), t(language));
      assert.ok(!text.includes('kubectl_timeout') && !/\{\w+\}/.test(text), text);
      assert.ok(text.includes('600'), text);
      // The download changes no cluster.
      assert.ok(op === 'contexts' || op === 'airgap_download' || text.includes('ctx/ns'), text);
      // #412: a VM change without an answer was not stopped, and says so.
      const running = op === 'colima_start' || op === 'colima_stop';
      assert.equal(text.includes(stillRunning[language]), running, text);
      // What was cut while changing something claims neither success nor failure.
      if (op === 'helm' || op === 'airgap_install') {
        assert.ok(text.includes(unknownOutcome[language]) && text.includes('kubectl get x'), text);
      }
      const write = op === 'apply' || op === 'delete';
      assert.equal(text.includes(retrySafe[language]), write, text);
      if (write) {
        assert.ok(text.includes(unknownOutcome[language]) && text.includes('kubectl get x'), text);
        assert.ok(errorText(cut(op, 'a configured'), t(language)).endsWith('a configured'));
      }
    }
  });
}

test('only a cut run is taken for one', () => {
  assert.ok(isKubectlTimeout(cut('read')));
  assert.ok(!isKubectlTimeout('kubectl apply failed: x'));
  assert.equal(errorText('kubectl_timeout:not json', t('en')), 'kubectl_timeout:not json');
});

// Every screen that can receive one shows the sentence, not the code.
test('the screens translate it', () => {
  const read = (path) => readFileSync(new URL(`../../src/${path}`, import.meta.url), 'utf8');
  const shown = {
    'components/services/DeployTargetCard.tsx': ['contextsError', 'preflightError', 'bridge.detail'],
    'components/services/ProvisionPanel.tsx': ['shownStackError ?? prefectError'],
    'components/pipeline/OrchestrationCard.tsx': ['serverError'],
    'components/dashboard/HealthSummaryPanel.tsx': ['error', 'detailText', 'overallDetail.cause_detail'],
    'components/kagent/KagentOpsView.tsx': ['error', 'e'],
    'components/kagent/KagentModelStatusCard.tsx': ['error'],
    'hooks/useColima.ts': ['err'],
  };
  for (const [path, values] of Object.entries(shown)) {
    const text = read(path);
    for (const value of values) assert.ok(text.includes(`errorText(${value}, t)`), `${path} ${value}`);
  }
});

// #412: the note inside a long failure is written by the backend; the screen says it in the
// user's language.
test('the note about left out characters is translated', () => {
  const format = source.match(/format!\("\{head\}\\n(.*?)\\n\{tail\}"\)/)[1];
  const raw = `helm upgrade kagent failed: a\n${format.replace('{left_out}', '1234')}\nb`;
  for (const [language, note] of [['ko', '1234자 생략'], ['en', '1234 characters left out']]) {
    const text = errorText(raw, t(language));
    assert.ok(text.startsWith('helm upgrade kagent failed: a\n') && text.endsWith('\nb'), text);
    assert.ok(text.includes(note), text);
  }
  assert.ok(!errorText(raw, t('ko')).includes('characters left out'));
});

// #412: the guard refuses a second change while the first runs; nothing failed.
test('a busy Colima is said as such', () => {
  for (const [language, word] of [['ko', '실행 중'], ['en', 'still running']]) {
    for (const [op, verb] of [['start_cluster', 'colima start'], ['stop_cluster', 'colima stop']]) {
      const text = errorText(`colima_busy:${op}`, t(language));
      assert.ok(text.includes(word) && text.includes(verb), text);
    }
  }
});

test('a cut air-gap run claims no more than is known', () => {
  for (const [language, maybe] of [['ko', '완전하지 않을 수'], ['en', 'may be incomplete']]) {
    assert.ok(errorText(cut('airgap_download'), t(language)).includes(maybe), language);
    // The releases are one half of the install; the applied stack is the other.
    assert.ok(errorText(cut('airgap_install'), t(language))
      .includes('kubectl --context c get deploy -A'), language);
  }
});

// #412, measured with helm 4.3.3: the same install recovers a `failed` release, not a `pending`
// one, which has to be uninstalled (first install) or rolled back (upgrade) first.
test('a cut helm run says what each release state needs', () => {
  for (const language of ['ko', 'en']) {
    for (const op of ['helm', 'airgap_install']) {
      const text = errorText(cut(op), t(language));
      for (const word of ['pending-install', 'uninstall', 'pending-upgrade', 'rollback']) {
        assert.ok(text.includes(word), `${language} ${op} ${word}: ${text}`);
      }
    }
    assert.ok(errorText(cut('helm'), t(language)).includes('failed'));
  }
});

// #412 D1: a record of the running change that cannot be read refuses, and says the way out.
test('an unreadable lifecycle record names the file to delete', () => {
  for (const [language, word] of [['ko', '삭제'], ['en', 'delete']]) {
    const text = errorText('colima_record:/h/.kubemetal/run/colima-x.json', t(language));
    assert.ok(text.includes('/h/.kubemetal/run/colima-x.json') && text.includes(word), text);
  }
});

// #412 M2: a command without its namespace and context would act on whatever is current.
test('every helm command in a cut run names its namespace and context', () => {
  for (const [language, removes, restores] of [['ko', 'CRD', '이전 설정'],
    ['en', 'CRDs', 'previous settings']]) {
    for (const op of ['helm', 'airgap_install']) {
      const text = errorText(cut(op), t(language));
      for (const verb of ['uninstall', 'rollback']) {
        assert.ok(text.includes(`helm ${verb} r -n kagent --kube-context 'a b'`), text);
      }
      assert.ok(!/`helm (uninstall|rollback)`/.test(text), text);
      // Swapped, the advice would remove a release that works.
      assert.match(text, /pending-install[^`]*`helm uninstall [^`]*`[^`]*pending-upgrade[^`]*`helm rollback /);
      assert.ok(text.includes(removes) && text.includes('Agent') && text.includes(restores), text);
    }
  }
});

// L9, L10: no raw OS error, and no key for an operation this build does not know.
test('an unwritable record and an unknown operation are sentences', () => {
  for (const language of ['ko', 'en']) {
    const unwritable = errorText('colima_record_write:/p: denied', t(language));
    assert.ok(unwritable.includes('/p: denied') && !unwritable.includes('colima_record'), unwritable);
    assert.ok(errorText('colima_busy:other', t(language)).includes('colima'), language);
  }
});
