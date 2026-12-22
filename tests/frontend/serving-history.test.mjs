// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
registerHooks({
  resolve(specifier, context, next) {
    if (specifier.startsWith('.') && context.parentURL?.startsWith(output)) {
      const candidate = new URL(`${specifier}.js`, context.parentURL);
      if (existsSync(candidate)) return next(candidate.href, context);
    }
    return next(specifier, context);
  },
});

const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));
const {
  confirmAndRevertEntry,
  findPreviousVerifiedEntry,
} = await import(new URL('hooks/useServingRollback.js', output));
const { MlxServingCard } = await import(new URL('components/mlx/MlxServingCard.js', output));
const { LocalInferenceRuntimeCard } = await import(
  new URL('components/mlx/LocalInferenceRuntimeCard.js', output)
);

const tick = () => new Promise((resolve) => setImmediate(resolve));
const deferred = () => {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
};

function makeTranslator(language) {
  return (key, params = {}) =>
    Object.entries(params).reduce(
      (value, [name, replacement]) => value.replace(`{${name}}`, String(replacement)),
      translations[language][key] ?? key,
    );
}

function renderWithI18n(element, language = 'en') {
  const t = makeTranslator(language);
  return renderToStaticMarkup(
    React.createElement(
      I18nContext.Provider,
      { value: { t, language, setLanguage() {} } },
      element,
    ),
  );
}

const mlxEntry = (id, model, port, healthVerified, fp = `fp-${id}`) => ({
  id,
  started_at: `2026-12-22T10:0${id}:00Z`,
  runtime_family: 'mlx',
  mlx: { port, model_path: model, adapter_path: null, runtime: 'mlx-lm' },
  omlx: null,
  health_verified: healthVerified,
  verified_at: healthVerified ? `2026-12-22T10:0${id}:05Z` : null,
  fingerprint: fp,
});

const omlxEntry = (id, port, modelDir, healthVerified, fp = `fp-omlx-${id}`) => ({
  id,
  started_at: `2026-12-22T11:0${id}:00Z`,
  runtime_family: 'omlx',
  mlx: null,
  omlx: {
    runtime: 'omlx',
    port,
    model_dir: modelDir,
    cache_enabled: true,
    paged_ssd_cache_dir: '~/.omlx/cache',
    paged_ssd_cache_max_size: '20GB',
    hot_cache_max_size: '4GB',
    max_concurrent_requests: 4,
    memory_guard_tier: 'balanced',
  },
  health_verified: healthVerified,
  verified_at: healthVerified ? `2026-12-22T11:0${id}:05Z` : null,
  fingerprint: fp,
});

test('serving history translation keys exist in ko and en', () => {
  const keys = [
    'mlx.serving.history.title',
    'mlx.serving.history.omlxTitle',
    'mlx.serving.history.empty',
    'mlx.serving.history.verified',
    'mlx.serving.history.unverified',
    'mlx.serving.history.current',
    'mlx.serving.history.revertPreviousBtn',
    'mlx.serving.history.revertEntryBtn',
    'mlx.serving.history.confirmMlxMsg',
    'mlx.serving.history.confirmOmlxMsg',
    'mlx.serving.history.unverifiedWarningTitle',
    'mlx.serving.history.unverifiedWarningMsg',
    'mlx.serving.history.loadFailed',
    'mlx.serving.history.noPreviousVerified',
  ];
  for (const lang of ['ko', 'en']) {
    for (const key of keys) {
      assert.ok(translations[lang][key], `missing ${lang}:${key}`);
    }
  }
});

const servingB = {
  pid: 99,
  port: 8080,
  model_path: '/models/b',
  adapter_path: null,
  runtime: 'mlx-lm',
};

test('main revert target is the newest verified entry, never a failed newest one', () => {
  const a = mlxEntry('1', '/models/a', 8080, true);
  const b = mlxEntry('2', '/models/b', 8080, true);
  const failed = mlxEntry('3', '/models/broken', 8080, false);
  const entries = [failed, b, a];

  assert.equal(findPreviousVerifiedEntry(entries, 'mlx', servingB)?.id, a.id);
  assert.equal(findPreviousVerifiedEntry(entries, 'mlx', null)?.id, b.id);
  assert.equal(findPreviousVerifiedEntry([failed, b], 'mlx', servingB), null);
});

test('an entry that differs from the running config only by port is not a previous config', () => {
  const bMoved = mlxEntry('2', '/models/b', 8081, true);
  const a = mlxEntry('1', '/models/a', 8080, true);
  assert.equal(findPreviousVerifiedEntry([bMoved, a], 'mlx', servingB)?.id, a.id);

  const omlxA = omlxEntry('1', 8000, '~/a', true);
  const omlxB = omlxEntry('2', 8001, '~/b', true);
  const running = { ...omlxB.omlx, port: 8005 };
  assert.equal(findPreviousVerifiedEntry([omlxB, omlxA], 'omlx', running)?.id, omlxA.id);
});

test('unreadable history keeps the in-memory rollback and says how to recover', () => {
  const render = (lastKnownGoodServing, lang) =>
    renderWithI18n(
      React.createElement(MlxServingCard, {
        serving: servingB,
        lastKnownGoodServing,
        localModels: [],
        starting: false,
        stopping: false,
        onStart() {},
        onStop() {},
        vlmAvailable: false,
        historyError: 'Corrupt serving config history',
        onRevert() {},
        onRevertHistoryEntry: async () => true,
      }),
      lang,
    );
  const revertDisabled = (html, lang) => {
    const label = html.indexOf(translations[lang]['mlx.serving.history.revertPreviousBtn']);
    const button = html.slice(html.lastIndexOf('<button', label), label);
    return button.includes('disabled=""');
  };
  for (const lang of ['ko', 'en']) {
    const html = render({ ...servingB, model_path: '/models/a' }, lang);
    assert.equal(revertDisabled(html, lang), false);
    assert.ok(html.includes('~/.kubemetal/serving-config-history.json'));
    assert.equal(revertDisabled(render({ ...servingB, port: 8081 }, lang), lang), true);
  }
});

test('MlxServingCard renders verified/unverified badges, active indicator, and error alert', () => {
  const verified = mlxEntry('1', '/models/alpha', 8080, true, 'fp-alpha');
  const unverified = mlxEntry('2', '/models/beta', 8081, false, 'fp-beta');
  for (const lang of ['en', 'ko']) {
    const html = renderWithI18n(
      React.createElement(MlxServingCard, {
        serving: {
          pid: 123,
          port: 8080,
          model_path: '/models/alpha',
          adapter_path: null,
          runtime: 'mlx-lm',
        },
        localModels: [],
        starting: false,
        stopping: false,
        onStart() {},
        onStop() {},
        vlmAvailable: false,
        servingHistory: [unverified, verified],
        onRevertHistoryEntry: async () => {},
      }),
      lang,
    );
    assert.ok(html.includes('/models/alpha'));
    assert.ok(html.includes('/models/beta'));
    assert.ok(html.includes('bg-success/10 text-success'));
    assert.ok(html.includes('bg-warning/10 text-warning'));
    assert.ok(html.includes(translations[lang]['mlx.serving.history.verified']));
    assert.ok(html.includes(translations[lang]['mlx.serving.history.unverified']));
    assert.ok(html.includes(translations[lang]['mlx.serving.history.current']));
    assert.ok(html.includes(translations[lang]['mlx.serving.history.revertPreviousBtn']));
    assert.ok(!html.includes('mlx.serving.history.'));

    const errHtml = renderWithI18n(
      React.createElement(MlxServingCard, {
        localModels: [],
        starting: false,
        stopping: false,
        onStart() {},
        onStop() {},
        vlmAvailable: false,
        historyError: 'Corrupt serving config history',
        onRevertHistoryEntry: async () => {},
      }),
      lang,
    );
    assert.ok(errHtml.includes('role="alert"'));
    assert.ok(errHtml.includes('Corrupt serving config history'));
  }
});

test('LocalInferenceRuntimeCard renders oMLX history entries with verified/unverified distinction', () => {
  const verified = omlxEntry('1', 8000, '~/.kubemetal/models', true, 'fp-1');
  const unverified = omlxEntry('2', 8002, '~/.kubemetal/models-v2', false, 'fp-2');
  for (const lang of ['en', 'ko']) {
    const html = renderWithI18n(
      React.createElement(LocalInferenceRuntimeCard, {
        servingHistory: [unverified, verified],
        onRevertHistoryEntry: async () => {},
      }),
      lang,
    );
    assert.ok(html.includes(translations[lang]['mlx.serving.history.omlxTitle']));
    assert.ok(html.includes(':8002'));
    assert.ok(html.includes(':8000'));
    assert.ok(html.includes('bg-success/10 text-success'));
    assert.ok(html.includes('bg-warning/10 text-warning'));
    assert.ok(html.includes(translations[lang]['mlx.serving.history.revertPreviousBtn']));
  }
});

test('confirmAndRevertEntry enforces single confirm for verified, two confirms for unverified, and blocks double-clicks', async () => {
  // 1. Verified entry: 1 confirmation dialog, proceeds when confirmed.
  const callsVerified = [];
  let reverted = 0;
  const ok = await confirmAndRevertEntry({
    entry: mlxEntry('1', '/m/a', 8080, true),
    inFlightRef: { current: false },
    confirmFn: async (text) => {
      callsVerified.push(text);
      return true;
    },
    confirmTitle: 'Confirm',
    confirmMessage: 'Revert to A?',
    unverifiedWarningTitle: 'Warning',
    unverifiedWarningMessage: 'Unverified warning',
    onProceed: async () => {
      reverted += 1;
      return true;
    },
  });
  assert.equal(ok, true);
  assert.equal(callsVerified.length, 1);
  assert.equal(reverted, 1);

  // 2. Unverified entry: requires explicit second warning confirmation.
  const callsUnverifiedDeclined = [];
  let revertedUnverified = 0;
  const declinedSecond = await confirmAndRevertEntry({
    entry: mlxEntry('2', '/m/b', 8080, false),
    inFlightRef: { current: false },
    confirmFn: async (text) => {
      callsUnverifiedDeclined.push(text);
      return callsUnverifiedDeclined.length === 1; // accept 1st, decline 2nd
    },
    confirmTitle: 'Confirm',
    confirmMessage: 'Revert to B?',
    unverifiedWarningTitle: 'Warning',
    unverifiedWarningMessage: 'Unverified warning',
    onProceed: async (_entry, acknowledged) => {
      assert.equal(acknowledged, true);
      revertedUnverified += 1;
      return true;
    },
  });
  assert.equal(declinedSecond, false);
  assert.equal(callsUnverifiedDeclined.length, 2);
  assert.equal(revertedUnverified, 0);

  const acceptedBoth = await confirmAndRevertEntry({
    entry: mlxEntry('2', '/m/b', 8080, false),
    inFlightRef: { current: false },
    confirmFn: async () => true,
    confirmTitle: 'Confirm',
    confirmMessage: 'Revert to B?',
    unverifiedWarningTitle: 'Warning',
    unverifiedWarningMessage: 'Unverified warning',
    onProceed: async (_entry, acknowledged) => {
      assert.equal(acknowledged, true);
      revertedUnverified += 1;
      return true;
    },
  });
  assert.equal(acceptedBoth, true);
  assert.equal(revertedUnverified, 1);

  const failedRevert = await confirmAndRevertEntry({
    entry: mlxEntry('1', '/m/a', 8080, true),
    inFlightRef: { current: false },
    confirmFn: async () => true,
    onProceed: async (_entry, acknowledged) => {
      assert.equal(acknowledged, false);
      return false;
    },
  });
  assert.equal(failedRevert, false, 'a failed revert must not be reported as reverted');

  // 3. Double-click prevention while confirm dialog is open.
  const gate = deferred();
  const inFlightRef = { current: false };
  let confirmCalls = 0;
  let proceedCalls = 0;
  const first = confirmAndRevertEntry({
    entry: mlxEntry('3', '/m/c', 8080, true),
    inFlightRef,
    confirmFn: async () => {
      confirmCalls += 1;
      return gate.promise;
    },
    confirmTitle: 'Confirm',
    confirmMessage: 'Revert to C?',
    unverifiedWarningTitle: 'Warning',
    unverifiedWarningMessage: 'Unverified warning',
    onProceed: async () => {
      proceedCalls += 1;
      return true;
    },
  });
  const second = confirmAndRevertEntry({
    entry: mlxEntry('3', '/m/c', 8080, true),
    inFlightRef,
    confirmFn: async () => {
      confirmCalls += 1;
      return true;
    },
    confirmTitle: 'Confirm',
    confirmMessage: 'Revert to C?',
    unverifiedWarningTitle: 'Warning',
    unverifiedWarningMessage: 'Unverified warning',
    onProceed: async () => {
      proceedCalls += 1;
      return true;
    },
  });
  await tick();
  assert.equal(confirmCalls, 1, 'second click while dialog is open must be blocked');
  assert.equal(await second, false);
  gate.resolve(true);
  assert.equal(await first, true);
  assert.equal(proceedCalls, 1);
  assert.equal(inFlightRef.current, false);
});
