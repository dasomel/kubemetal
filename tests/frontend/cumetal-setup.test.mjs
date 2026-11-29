import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output);
registerHooks({ resolve(specifier, context, next) {
  if (specifier.startsWith('.') && context.parentURL?.startsWith(output)) {
    const candidate = new URL(`${specifier}.js`, context.parentURL);
    if (existsSync(candidate)) return next(candidate.href, context);
  }
  return next(specifier, context);
} });
const { translations } = await import(new URL('i18n/translations.js', output));
const { cumetalSetupStepView, cumetalSetupManualCommands, cumetalSetupToneClass, jobBelongsTo, isSetupJobRunning, CUMETAL_SETUP_STEP_ORDER } =
  await import(new URL('lib/cumetalSetup.js', output));
const src = path => readFileSync(new URL(`../../src/${path}`, import.meta.url), 'utf8');

const step = (id, state) => ({ step: id, state, detail: null });
const job = (stepId, state) => ({
  id: 1, step: stepId, state, lines: [], dropped_lines: 0, current_command: null, exit_code: 0, error: null,
  step_satisfied: state === 'verified', probe_detail: null, final_status: null, started_at_unix: 0, finished_at_unix: null,
});

test('probe-derived states pass through when no job touches the step', () => {
  for (const state of ['done', 'pending', 'blocked', 'manual', 'attention']) {
    assert.equal(cumetalSetupStepView(step('metal_toolchain', state), null), state);
    // A job for another step does not change this one.
    assert.equal(cumetalSetupStepView(step('metal_toolchain', state), job('cumetal_cli', 'not_verified')), state);
  }
});

test('a running job shows running; an unverified or cancelled job shows failed unless the probe says done', () => {
  assert.equal(cumetalSetupStepView(step('cumetal_cli', 'pending'), job('cumetal_cli', 'running')), 'running');
  assert.equal(cumetalSetupStepView(step('cumetal_cli', 'pending'), job('cumetal_cli', 'not_verified')), 'failed');
  assert.equal(cumetalSetupStepView(step('cumetal_cli', 'pending'), job('cumetal_cli', 'cancelled')), 'failed');
  // Success comes from the re-probe (step.state), never from the job alone.
  assert.equal(cumetalSetupStepView(step('cumetal_cli', 'pending'), job('cumetal_cli', 'verified')), 'pending');
  assert.equal(cumetalSetupStepView(step('cumetal_cli', 'done'), job('cumetal_cli', 'not_verified')), 'done');
  assert.equal(cumetalSetupStepView(step('cumetal_cli', 'done'), job('cumetal_cli', 'verified')), 'done');
});

test('job helpers and manual commands come straight from backend data', () => {
  assert.ok(isSetupJobRunning(job('metal_toolchain', 'running')));
  assert.ok(!isSetupJobRunning(null));
  assert.ok(jobBelongsTo('metal_toolchain', job('metal_toolchain', 'verified')));
  assert.ok(!jobBelongsTo('xcode', job('metal_toolchain', 'verified')));
  const status = { manual_commands: { metal_toolchain: ['xcodebuild -downloadComponent MetalToolchain'], cumetal_cli: ['brew tap lulzx/tap', 'brew install lulzx/tap/cumetal'], homebrew: [] } };
  assert.equal(cumetalSetupManualCommands(status, 'cumetal_cli'), 'brew tap lulzx/tap\nbrew install lulzx/tap/cumetal');
  assert.deepEqual(CUMETAL_SETUP_STEP_ORDER, ['xcode', 'metal_toolchain', 'cumetal_cli']);
  // Tokens only (DESIGN.md): no raw palette classes.
  for (const cls of Object.values(cumetalSetupToneClass)) assert.match(cls, /^text-(success|ink|inkFaint|inkMuted|warning|primary|danger)$/);
});

test('mlx.cumetalSetup. keys: ko/en parity, placeholders, referenced keys exist, none unused', () => {
  const prefix = 'mlx.cumetalSetup.';
  const keysOf = language => Object.keys(translations[language]).filter(key => key.startsWith(prefix));
  const ko = keysOf('ko'), en = keysOf('en');
  assert.ok(ko.length > 0);
  assert.deepEqual([...ko].sort(), [...en].sort());
  const params = text => [...text.matchAll(/\{(\w+)\}/g)].map(m => m[1]).sort();
  for (const key of ko) {
    assert.deepEqual(params(translations.ko[key]), params(translations.en[key]), key);
    for (const language of ['ko', 'en']) assert.ok(translations[language][key].trim(), `${language} ${key} is empty`);
  }
  const source = [src('components/mlx/CumetalSetupPanel.tsx'), src('lib/cumetalSetup.ts')].join('\n');
  const referenced = new Set([...source.matchAll(/'(mlx\.cumetalSetup\.[\w.]+)'/g)].map(m => m[1]));
  for (const key of referenced) for (const language of ['ko', 'en']) assert.ok(translations[language][key], `${language} lacks ${key}`);
  const dynamic = [...source.matchAll(/`(mlx\.cumetalSetup\.[\w.]+)\.\$\{/g)].map(m => `${m[1]}.`);
  assert.ok(dynamic.length > 0);
  assert.deepEqual(en.filter(key => !referenced.has(key) && !dynamic.some(d => key.startsWith(d))), [], 'unused keys');
  // Every value a dynamic key can take has a translation.
  for (const id of ['xcode', 'metal_toolchain', 'cumetal_cli']) assert.ok(translations.en[`${prefix}step.${id}`]);
  for (const v of ['done', 'pending', 'blocked', 'manual', 'attention', 'running', 'failed']) assert.ok(translations.ko[`${prefix}state.${v}`], v);
  for (const v of ['verified', 'not_verified', 'cancelled']) assert.ok(translations.ko[`${prefix}job.${v}`], v);
  for (const s of ['metal_toolchain', 'cumetal_cli']) {
    for (const group of ['consent', 'install', 'note']) assert.ok(translations.ko[`${prefix}${group}.${s}`], `${group}.${s}`);
  }
});

test('consent copy says what, from where, size/time, the trust scope and that nothing ran before the click', () => {
  for (const language of ['ko', 'en']) {
    const tc = translations[language]['mlx.cumetalSetup.consent.metal_toolchain'];
    const cli = translations[language]['mlx.cumetalSetup.consent.cumetal_cli'];
    for (const text of [tc, cli]) {
      assert.ok(text.includes('{command}'));
      assert.ok(text.includes('sudo'));
      assert.match(text, /GB/);
    }
    assert.ok(tc.includes('Apple'));
    assert.ok(cli.includes('lulzx/tap') && cli.includes('brew trust --formula') && cli.includes('Lulzx/cuda-metal'));
  }
  assert.ok(translations.ko['mlx.cumetalSetup.consent.cumetal_cli'].includes('서드파티'));
  assert.ok(translations.en['mlx.cumetalSetup.consent.cumetal_cli'].includes('third-party'));
  assert.ok(translations.ko['mlx.cumetalSetup.consent.metal_toolchain'].includes('아무것도 실행되지 않았습니다'));
  assert.ok(translations.en['mlx.cumetalSetup.consent.metal_toolchain'].includes('Nothing has run before this click'));
});

test('card copy stays truthful: detection read-only, installs only on a button press', () => {
  const ko = translations.ko['mlx.cumetal.noTelemetry'];
  const en = translations.en['mlx.cumetal.noTelemetry'];
  assert.ok(ko.includes('읽기 전용') && ko.includes('버튼'));
  assert.ok(en.includes('read-only') && en.includes('button'));
  assert.ok(!en.includes('does not install, compile or run anything.'), 'old absolute claim must be gone');
  // The panel confirms through the dialog plugin, never alert().
  const panel = src('components/mlx/CumetalSetupPanel.tsx');
  assert.ok(panel.includes("from '@tauri-apps/plugin-dialog'") && panel.includes('await ask('));
  assert.ok(!/\balert\(/.test(panel));
});
