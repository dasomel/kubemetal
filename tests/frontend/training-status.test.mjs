import assert from 'node:assert/strict';
import test from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
const { ACTIVE_TRAINING_STATUSES, isTrainingActive } = await import(new URL('lib/trainingStatus.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));

test('a run being stopped is still active (D68)', () => {
  assert.ok(ACTIVE_TRAINING_STATUSES.includes('stopping'));
  assert.ok(isTrainingActive('stopping'));
});

test('stop states have text in both languages', () => {
  for (const key of ['mlx.finetune.stopping', 'mlx.finetune.stopFailed', 'pipeline.trainStopping', 'mlx.toast.trainingAlreadyFinished']) {
    for (const language of ['ko', 'en']) {
      assert.ok(translations[language]?.[key], `${language} ${key}`);
    }
  }
});
