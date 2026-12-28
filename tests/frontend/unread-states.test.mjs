// Run: make test-frontend (or pnpm test:frontend).
// #403: what was not read is shown as unknown, by every reader, and an older answer does not
// replace a newer one.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const output = process.env.FRONTEND_TEST_OUTPUT;
assert.ok(output, 'Run via make test-frontend or pnpm test:frontend');
const read = (path) => readFileSync(new URL(`../../src/${path}`, import.meta.url), 'utf8');

test('an older answer does not replace a newer one, and a slow one is still shown', async () => {
  const { latestOnly } = await import(`${output}lib/latestOnly.js`);
  const start = latestOnly();
  const [first, second, third] = [start(), start(), start()];
  assert.equal(second(), true, 'applied although a later read is under way');
  assert.equal(first(), false);
  assert.equal(third(), true);
  assert.equal(second(), false);
  for (const hook of ['hooks/useColima.ts', 'hooks/usePrefect.ts']) {
    assert.match(read(hook), /latestOnly\(\)/, hook);
  }
});

test('every reader of the stack or VM state looks at why it was not read', () => {
  for (const path of [
    'App.tsx',
    'components/pipeline/PipelineView.tsx',
    'components/services/ProvisionPanel.tsx',
    'components/dashboard/ClusterControl.tsx',
    'components/dashboard/HealthSummaryPanel.tsx',
  ]) {
    const text = read(path);
    assert.ok(text.includes('status_probe_error'), `${path} status_probe_error`);
    if (path !== 'components/dashboard/ClusterControl.tsx') {
      assert.ok(text.includes('stack_probe_error'), `${path} stack_probe_error`);
    }
  }
  assert.ok(read('components/pipeline/PipelineView.tsx').includes('pipeline.infraUnknown'));
});

test('the Prefect state is read again when the cluster changes, the panel is refreshed or a stack read recovers', () => {
  const panel = read('components/services/ProvisionPanel.tsx');
  assert.ok(panel.includes('void refreshPrefect();'));
  // `forwards` is a new list on every read of them (focus, tab, journey step, start and stop),
  // which is when a target outside this Mac may have come back.
  assert.match(panel, /\[[^\]]*is_running[^\]]*kubernetes_active[^\]]*stackUnread, forwards,[^\]]*\]/);
});

test('a cut apply reads the status again', () => {
  assert.match(read('hooks/useColima.ts'), /isKubectlTimeout\(err\)\) void fetchStatus\(\)/);
});

test('a value is put into a sentence as it is', () => {
  assert.ok(read('i18n/i18nContext.tsx').includes('() => String(val)'));
});

test('a failed write is shown whole: line breaks kept, long text scrolls', () => {
  const wraps = /whitespace-pre-wrap[^"]*max-h-64[^"]*overflow-y-auto/;
  for (const path of [
    'components/services/ProvisionPanel.tsx',
    'components/kagent/KagentOpsView.tsx',
    'components/services/DeployTargetCard.tsx',
  ]) {
    assert.match(read(path), wraps, path);
  }
  for (const path of ['components/services/DeployTargetCard.tsx', 'components/kagent/KagentOpsView.tsx']) {
    assert.match(read(path), /tabIndex=\{0\}[^>]*aria-label=|aria-label=[^>]*tabIndex=\{0\}/, path);
  }
});
