import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output);
const { translations } = await import(new URL('i18n/translations.js', output));
const { mlxPythonState, mlxEnvUsable, mlxEnvShowsReadyBadge, mlxEnvVersionParts, oldPythonExplainsError, mlxCanRebuild } =
  await import(new URL('lib/mlxEnv.js', output));
const src = path => readFileSync(new URL(`../../src/${path}`, import.meta.url), 'utf8');
const sources = ['components/mlx/MlxEnvCard.tsx', 'components/mlx/MlxStudio.tsx', 'hooks/useMlx.ts'].map(src).join('\n');

// The owner's Mac before the fix: venv on Command Line Tools 3.9.6, pip capped mlx-lm at 0.29.1.
const env = (extra = {}) => ({
  python_ok: true, min_python: '3.11', venv_exists: true,
  python_version: '3.15.2', python_version_source: 'interpreter', pyvenv_cfg_version: null,
  python_state: 'current', python_too_old: false,
  build_python: '/opt/homebrew/bin/python3.15', build_python_version: '3.15.2', build_python_unavailable: null,
  mlx_lm_installed: true, mlx_lm_version: '0.32.2', mlx_vlm_installed: true, mlx_vlm_version: '0.8.1',
  ...extra,
});
const tooOld = env({ python_version: '3.9.6', python_state: 'too_old', python_too_old: true, mlx_lm_version: '0.29.1' });
const newer = env({ python_version: '3.11.18', python_state: 'newer_available' });
const unknown = env({ python_version: null, python_version_source: null, python_state: 'unknown' });

test('three Python states plus unknown and no-venv come from the backend probe result', () => {
  assert.equal(mlxPythonState(env()), 'current');
  assert.equal(mlxPythonState(tooOld), 'too_old');
  assert.equal(mlxPythonState(newer), 'newer_available');
  assert.equal(mlxPythonState(unknown), 'unknown');
  assert.equal(mlxPythonState(env({ venv_exists: false, python_state: null, python_version: null })), 'no_venv');
  assert.equal(mlxPythonState(null), 'no_venv');
  // Never ok without a measured version, or for a state this frontend does not know.
  assert.equal(mlxPythonState(env({ python_version: null })), 'unknown');
  assert.equal(mlxPythonState(env({ python_state: 'something_new' })), 'unknown');
  assert.equal(mlxPythonState(env({ python_state: null })), 'unknown');
});

test('an old or unmeasured Python is usable but never shown as the ready badge', () => {
  for (const status of [tooOld, unknown]) {
    assert.equal(mlxEnvUsable(status), true, 'older models still run: nothing is hard-blocked');
    assert.equal(mlxEnvShowsReadyBadge(status), false);
  }
  assert.equal(mlxEnvShowsReadyBadge(env()), true);
  assert.equal(mlxEnvShowsReadyBadge(newer), true, 'a newer interpreter is information, not a warning');
  assert.equal(mlxEnvShowsReadyBadge(env({ mlx_lm_installed: false })), false);
});

test('the badge lists only measured versions', () => {
  assert.deepEqual(mlxEnvVersionParts(env()), ['Python 3.15.2', 'mlx-lm v0.32.2']);
  assert.deepEqual(mlxEnvVersionParts(unknown), ['mlx-lm v0.32.2']);
  assert.deepEqual(mlxEnvVersionParts(null), []);
  assert.equal(
    [translations.ko['mlx.envReadyCompact'], ...mlxEnvVersionParts(env())].join(' · '),
    'MLX 환경 준비됨 (.venv + mlx-lm) · Python 3.15.2 · mlx-lm v0.32.2',
  );
});

test('the rebuild hint is added only for the unsupported-model error on an old-Python venv', () => {
  const error = 'ValueError: Model type qwen3_5 not supported.';
  assert.equal(oldPythonExplainsError(error, tooOld), true);
  assert.equal(oldPythonExplainsError(error, env()), false, 'a current env has another cause');
  assert.equal(oldPythonExplainsError(error, unknown), false, 'no claim without a measured version');
  assert.equal(oldPythonExplainsError('OSError: [Errno 48] Address already in use', tooOld), false);
  assert.equal(oldPythonExplainsError(undefined, tooOld), false);
});

test('new env strings exist in ko and en with matching placeholders, and are all referenced', () => {
  const added = /^mlx\.(env\.(python(WillUse|None|Unknown|FromCfg|CfgDiffers|TooOld)|newerPython|rebuild\w+|noBuildPython|oldPython\w+|builtWith|venvBackupRecoverable)|toast\.envRebuild\w+)$/;
  const keysOf = language => Object.keys(translations[language]).filter(key => added.test(key)).sort();
  assert.equal(keysOf('ko').length, 21);
  assert.deepEqual(keysOf('ko'), keysOf('en'));
  const params = text => [...text.matchAll(/\{(\w+)\}/g)].map(m => m[1]).sort();
  for (const key of keysOf('ko')) {
    for (const language of ['ko', 'en']) assert.ok(translations[language][key]?.trim(), `${language} ${key} is empty`);
    assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
    assert.ok(sources.includes(`'${key}'`), `${key} is unused`);
  }
  for (const key of new Set([...sources.matchAll(/'(mlx\.(?:env|toast)\.[\w.]+)'/g)].map(m => m[1]))) {
    for (const language of ['ko', 'en']) assert.ok(translations[language][key], `${language} lacks ${key}`);
  }
});

test('the rebuild is confirmed through the dialog plugin and sent as setup_mlx_env { rebuild: true }', () => {
  const hook = src('hooks/useMlx.ts');
  const body = hook.slice(hook.indexOf('const rebuildEnv'), hook.indexOf('const runFinetune'));
  assert.ok(body.indexOf("confirm(t('mlx.env.rebuildConfirm'") < body.indexOf("invoke<string>('setup_mlx_env', { rebuild: true })"));
  assert.match(body, /if \(!approved\) return;/);
  for (const language of ['ko', 'en']) {
    const text = translations[language]['mlx.env.rebuildConfirm'];
    for (const mention of ['RAG', 'Prefect', 'lm-eval', 'venv.previous']) assert.ok(text.includes(mention), `${language}: ${mention}`);
  }
});

test('the confirm names the last-checked interpreter as such and makes no VLM claim', () => {
  for (const language of ['ko', 'en']) {
    const text = translations[language]['mlx.env.rebuildConfirm'];
    // The backend selects again at build time (D60); the dialog may not present the earlier
    // check as the interpreter that will be used, and the card shows the one actually used.
    assert.ok(text.includes(language === 'ko' ? '다시 고르며' : 'selects again'), language);
    // VLM fine-tuning runs on the rebuilt venv since the mlx_vlm.train port (D29, 2026-11-30).
    // (`mlx-vlm` the package is named; the runtime `VLM` and vision features are not.)
    assert.doesNotMatch(text, /VLM|[Vv]ision|비전/, language);
  }
  const card = src('components/mlx/MlxEnvCard.tsx');
  assert.match(card, /envSetup\?\.state === 'done' && envSetup\.python && envSetup\.python_version/);
});

test('rebuild hints say what a rebuild installs, and only appear when a rebuild can run', () => {
  for (const language of ['ko', 'en']) {
    for (const key of ['mlx.env.pythonTooOld', 'mlx.env.oldPythonStartNote', 'mlx.env.oldPythonErrorHint',
      'mlx.env.rebuildInstallsCurrent', 'mlx.env.oldPythonRebuildHint']) {
      // Measured for one model type (qwen3_5): never promise that a rebuild fixes the model.
      assert.doesNotMatch(translations[language][key], /fixes it|해결됩니다/, `${language} ${key}`);
    }
    for (const key of ['mlx.env.rebuildInstallsCurrent', 'mlx.env.oldPythonRebuildHint']) {
      assert.ok(translations[language][key].includes('mlx-lm'), `${language} ${key}`);
    }
  }
  assert.equal(mlxCanRebuild(tooOld), true);
  assert.equal(mlxCanRebuild({ ...tooOld, build_python: null, build_python_version: null,
    build_python_unavailable: 'found python3 3.9.6 (needs 3.11)' }), false);
  assert.equal(mlxCanRebuild(null), false);
  const card = src('components/mlx/MlxEnvCard.tsx');
  assert.match(card, /\{canRebuild && <> \{t\('mlx\.env\.rebuildInstallsCurrent'\)\}<\/>\}/);
  const studio = src('components/mlx/MlxStudio.tsx');
  assert.match(studio, /mlxCanRebuild\(envStatus\) \? ` \$\{t\('mlx\.env\.oldPythonRebuildHint'\)\}` : ''/);
  assert.equal((studio.match(/\{rebuildHint\}|\+ rebuildHint/g) ?? []).length, 2, 'start note and error hint');
});

test('a recoverable backup is reported by the backend flag and not shown mid-install', () => {
  const card = src('components/mlx/MlxEnvCard.tsx');
  assert.match(card, /envStatus\?\.venv_backup_recoverable && !installing/);
});
