// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { test } from 'node:test';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

// tsc preserves extensionless bundler imports; resolve only those emitted local files.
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

const {
  createHealthSummaryController,
  getHealthStateVisuals,
  initialHealthSummaryState,
} = await import(new URL('components/dashboard/healthSummaryState.js', output));
const { HealthSummaryView } = await import(new URL('components/dashboard/HealthSummaryPanel.js', output));
const { I18nContext } = await import(new URL('i18n/i18nContext.js', output));
const { translations } = await import(new URL('i18n/translations.js', output));

const tick = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
};

const readyHealth = () => ({ status: 'ready', cause_code: null, cause_detail: null });
const componentHealth = (status, cause_code = null, cause_detail = null) => ({
  status,
  cause_code,
  cause_detail,
});

const makeSummary = (patch = {}) => ({
  colima: {
    is_running: true,
    kubernetes_active: true,
    mlflow_ready: true,
    seaweedfs_ready: true,
    artifact_store_wired: true,
    mlflow_progressing: false,
    seaweedfs_progressing: false,
    stack_provisioned: true,
    stack_probe_error: null,
    status_probe_error: null,
  },
  colima_error: null,
  guardrails: {
    memory_pressure_level: 'normal',
    on_battery: false,
    battery_pause_enabled: true,
    training_paused: false,
    caffeinate_active: false,
    thermal_state: 'nominal',
    thermal_pause_enabled: true,
    resume_overrides: [],
    last_event: null,
  },
  guardrails_error: null,
  kagent: {
    target_context: 'colima',
    kagent_ready: true,
    kagent_installed: true,
    pod_issues_count: 0,
    kagent_pending_pods: 0,
    stack_pending_pods: 0,
    stack_starting: false,
    kagent_starting: false,
    recent_diagnosis: 'all ok',
    recommended_action: 'none',
    active_agents: ['k8s-agent'],
    available_agents: ['k8s-agent'],
  },
  kagent_error: null,
  deploy_target: null,
  deploy_target_error: null,
  overall: 'healthy',
  overall_detail: readyHealth(),
  ...patch,
  // Verdicts are Rust's (health_classification.rs); fixtures state them instead of re-deriving.
  components: {
    colima: readyHealth(),
    guardrails: readyHealth(),
    kagent: readyHealth(),
    deploy_target: null,
    ...patch.components,
  },
});

function render(state, language = 'en') {
  const t = (key, params = {}) =>
    Object.entries(params).reduce(
      (value, [name, replacement]) => value.replace(`{${name}}`, String(replacement)),
      translations[language][key] ?? key,
    );
  return renderToStaticMarkup(
    React.createElement(
      I18nContext.Provider,
      { value: { t, language } },
      React.createElement(HealthSummaryView, { state, onRefresh() {} }),
    ),
  );
}

function countOccurrences(haystack, needle) {
  let count = 0;
  let pos = 0;
  while ((pos = haystack.indexOf(needle, pos)) !== -1) {
    count++;
    pos += needle.length;
  }
  return count;
}

function extractCardHtml(html, componentId) {
  const marker = `data-health-component="${componentId}"`;
  const start = html.indexOf(marker);
  assert.notEqual(start, -1, `missing card ${componentId}`);
  const divStart = html.lastIndexOf('<div', start);
  const nextCard = html.indexOf('data-health-component="', start + marker.length);
  return nextCard === -1 ? html.slice(divStart) : html.slice(divStart, html.lastIndexOf('<div', nextCard));
}

test('initial fetch failure surfaces error, leaves summary empty, and avoids false healthy/stale notices', async () => {
  const states = [];
  const source = {
    fetchSummary: () => Promise.reject(new Error('connection refused')),
  };
  const controller = createHealthSummaryController(source, s => states.push(s));
  assert.equal(states.length, 0);

  const fetchPromise = controller.fetch();
  assert.equal(controller.getState().loading, true);
  await fetchPromise;
  await tick();

  const state = controller.getState();
  assert.equal(state.loading, false);
  assert.equal(state.summary, null);
  assert.equal(state.error, 'Error: connection refused');
  assert.equal(state.fetchedAt, null);
  assert.equal(state.stale, false);

  for (const lang of ['ko', 'en']) {
    const html = render(state, lang);
    assert.ok(html.includes('role="alert"'));
    assert.ok(html.includes('Error: connection refused'));
    assert.ok(!html.includes(translations[lang]['health.state.ready']));
    assert.ok(!html.includes(translations[lang]['health.previousSnapshot']));
    assert.ok(!html.includes('bg-success'));
  }

  controller.dispose();
});

test('lifecycle: success -> failure -> retrying -> resuccess with timestamp retention and honest states', async () => {
  const states = [];
  let d = deferred();
  let currentTime = new Date('2026-11-12T10:00:00');
  const source = {
    fetchSummary: () => d.promise,
    now: () => currentTime,
  };
  const controller = createHealthSummaryController(source, s => states.push(s));

  // 1. Initial success
  void controller.fetch();
  assert.equal(controller.getState().loading, true);
  d.resolve(makeSummary());
  await tick();

  let state = controller.getState();
  assert.equal(state.loading, false);
  assert.equal(state.error, null);
  assert.equal(state.stale, false);
  assert.ok(state.summary !== null);
  const firstFetchedAt = state.fetchedAt;
  assert.ok(firstFetchedAt !== null);

  for (const lang of ['ko', 'en']) {
    const html = render(state, lang);
    assert.ok(html.includes(translations[lang]['health.state.ready']));
    assert.ok(html.includes('bg-success'));
    assert.ok(html.includes('text-success'));
    assert.ok(!html.includes(translations[lang]['health.previousSnapshot']));
    assert.ok(!html.includes(translations[lang]['health.currentUnavailable']));
  }

  // 2. Refresh failure -> stale state
  d = deferred();
  currentTime = new Date('2026-11-12T10:01:00');
  void controller.fetch();
  assert.equal(controller.getState().loading, true);
  d.reject(new Error('apiserver timeout'));
  await tick();

  state = controller.getState();
  assert.equal(state.loading, false);
  assert.equal(state.error, 'Error: apiserver timeout');
  assert.equal(state.stale, true);
  assert.ok(state.summary !== null);
  // Preserves last successful fetchedAt time
  assert.equal(state.fetchedAt, firstFetchedAt);

  for (const lang of ['ko', 'en']) {
    const html = render(state, lang);
    assert.ok(html.includes('role="alert"'));
    assert.ok(html.includes('Error: apiserver timeout'));
    assert.ok(html.includes(translations[lang]['health.currentUnavailable']));
    // Preserved fetchedAt is rendered, written in the app's language (#419).
    const written = new Date(firstFetchedAt).toLocaleTimeString(lang === 'en' ? 'en-US' : 'ko-KR');
    assert.ok(html.includes(written), written);
    // D22: stale notice rendered exactly ONCE in both languages
    const snapshotText = translations[lang]['health.previousSnapshot'];
    assert.equal(countOccurrences(html, snapshotText), 1);
    // Absolute absence of success/healthy colors and verdicts
    assert.ok(!html.includes('bg-success'));
    assert.ok(!html.includes('text-success'));
    assert.ok(html.includes(`<span class="text-bodyStrong text-ink">${translations[lang]['health.currentUnavailable']}</span>`));
    assert.ok(!html.includes(`<span class="text-bodyStrong text-ink">${translations[lang]['health.state.ready']}</span>`));
  }

  // 3. Retry in progress while stale (must not flash green or clear error prematurely)
  d = deferred();
  currentTime = new Date('2026-11-12T10:02:00');
  void controller.fetch();
  state = controller.getState();
  assert.equal(state.loading, true);
  assert.equal(state.stale, true);
  assert.equal(state.error, 'Error: apiserver timeout');
  assert.equal(state.fetchedAt, firstFetchedAt);

  for (const lang of ['ko', 'en']) {
    const html = render(state, lang);
    assert.ok(!html.includes('bg-success'));
    assert.ok(!html.includes('text-success'));
    assert.ok(html.includes(`<span class="text-bodyStrong text-ink">${translations[lang]['health.currentUnavailable']}</span>`));
    assert.ok(!html.includes(`<span class="text-bodyStrong text-ink">${translations[lang]['health.state.ready']}</span>`));
    assert.equal(countOccurrences(html, translations[lang]['health.previousSnapshot']), 1);
  }

  // 4. Resuccess restores healthy verdicts and updates timestamp
  currentTime = new Date('2026-11-12T10:02:30');
  d.resolve(makeSummary({ overall: 'healthy' }));
  await tick();

  state = controller.getState();
  assert.equal(state.loading, false);
  assert.equal(state.error, null);
  assert.equal(state.stale, false);
  const secondFetchedAt = state.fetchedAt;
  assert.ok(secondFetchedAt !== null);

  for (const lang of ['ko', 'en']) {
    const html = render(state, lang);
    assert.ok(!html.includes('role="alert"'));
    assert.ok(html.includes(translations[lang]['health.state.ready']));
    assert.ok(html.includes('bg-success'));
    assert.ok(html.includes('text-success'));
    assert.ok(!html.includes(translations[lang]['health.previousSnapshot']));
    assert.ok(!html.includes(translations[lang]['health.currentUnavailable']));
  }

  controller.dispose();
});

test('last successful fetchedAt is retained across multiple consecutive failures', async () => {
  let d = deferred();
  const time = new Date('2026-11-12T09:15:00');
  const source = { fetchSummary: () => d.promise, now: () => time };
  const controller = createHealthSummaryController(source, () => {});

  void controller.fetch();
  d.resolve(makeSummary());
  await tick();
  const baselineFetchedAt = controller.getState().fetchedAt;
  assert.ok(baselineFetchedAt !== null);

  // Failure 1
  d = deferred();
  void controller.fetch();
  d.reject(new Error('failure 1'));
  await tick();
  assert.equal(controller.getState().fetchedAt, baselineFetchedAt);

  // Failure 2
  d = deferred();
  void controller.fetch();
  d.reject(new Error('failure 2'));
  await tick();
  assert.equal(controller.getState().fetchedAt, baselineFetchedAt);

  controller.dispose();
});

test('superseded slow response cannot overwrite a newer refresh result', async () => {
  const req1 = deferred();
  const req2 = deferred();
  let calls = 0;
  const source = {
    fetchSummary: () => {
      calls++;
      return calls === 1 ? req1.promise : req2.promise;
    },
  };
  const controller = createHealthSummaryController(source, () => {});

  void controller.fetch();
  void controller.fetch();

  req2.resolve(makeSummary({ overall: 'healthy' }));
  await tick();
  assert.equal(controller.getState().loading, false);
  assert.equal(controller.getState().error, null);

  req1.reject(new Error('slow failure'));
  await tick();
  assert.equal(controller.getState().error, null);
  assert.equal(controller.getState().summary?.overall, 'healthy');

  controller.dispose();
});

test('disposal fences late resolution or rejection after unmount', async () => {
  const req = deferred();
  const updates = [];
  const source = { fetchSummary: () => req.promise };
  const controller = createHealthSummaryController(source, s => updates.push(s));

  void controller.fetch();
  const updatesBefore = updates.length;
  controller.dispose();

  req.resolve(makeSummary());
  await tick();
  assert.equal(updates.length, updatesBefore);

  const reqFail = deferred();
  const controller2 = createHealthSummaryController({ fetchSummary: () => reqFail.promise }, s => updates.push(s));
  void controller2.fetch();
  const updatesBefore2 = updates.length;
  controller2.dispose();

  reqFail.reject(new Error('unmount rejection'));
  await tick();
  assert.equal(updates.length, updatesBefore2);
});

test('component-level error in summary renders probe_failed and failed badge correctly', () => {
  const summaryWithComponentErrors = makeSummary({
    colima: null,
    colima_error: 'colima daemon not running',
    kagent: null,
    kagent_error: 'kagent pods crashing',
    overall_detail: componentHealth('failed', 'probe_failed'),
    components: {
      colima: componentHealth('failed', 'probe_failed'),
      kagent: componentHealth('failed', 'probe_failed'),
    },
    overall: 'degraded',
  });

  const state = {
    ...initialHealthSummaryState,
    summary: summaryWithComponentErrors,
  };

  for (const lang of ['ko', 'en']) {
    const html = render(state, lang);
    assert.ok(html.includes(translations[lang]['health.cause.probe_failed']));
    assert.ok(html.includes('colima daemon not running'));
    assert.ok(html.includes('kagent pods crashing'));
    assert.ok(html.includes(translations[lang]['health.state.failed']));
    assert.ok(html.includes('bg-danger'));
  }
});

test('health correlation ID is short, copyable and missing identity is not linked in both languages', () => {
  for (const lang of ['ko', 'en']) {
    const id = 'aabbccddeeff00112233445566778899';
    const html = render({ ...initialHealthSummaryState,
      summary: makeSummary({ correlation_id: id, observed_at: '2026-11-16T01:02:03Z' }) }, lang);
    assert.ok(html.includes('aabbccddeeff'));
    assert.ok(html.includes(`title="${id}"`));
    assert.ok(html.includes(translations[lang]['health.correlation.copy']));
    const missing = render({ ...initialHealthSummaryState, summary: makeSummary() }, lang);
    assert.ok(missing.includes(translations[lang]['health.correlation.notLinked']));
  }
});

test('bundle correlation states show linked identity, absence and mismatch in both languages', async () => {
  const { HealthCorrelation } = await import(new URL('components/dashboard/HealthCorrelation.js', output));
  for (const lang of ['ko', 'en']) {
    for (const status of ['linked', 'not_linked', 'mismatch', 'invalid_link']) {
      const snapshot = { correlation_id: 'aabbccddeeff00112233445566778899', observed_at: '2026-11-16T01:02:03Z' };
      const t = key => translations[lang][key] ?? key;
      const html = renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { t, language: lang } },
        React.createElement(HealthCorrelation, { snapshot, status })));
      assert.ok(html.includes(status === 'invalid_link' ? translations[lang]['health.correlation.invalidLink'] : status === 'not_linked'
        ? translations[lang]['health.correlation.notLinked'] : 'aabbccddeeff'));
      if (status === 'mismatch') assert.ok(html.includes(translations[lang]['health.correlation.mismatch']));
    }
    const html = renderToStaticMarkup(React.createElement(I18nContext.Provider,
      { value: { t: key => translations[lang][key], language: lang } },
      React.createElement(HealthCorrelation, { status: 'mismatch' })));
    assert.ok(html.includes(translations[lang]['health.correlation.mismatch']));
  }
});

test('refresh hides prior bundle result until a current snapshot is available', () => {
  for (const lang of ['ko', 'en']) {
    const t = key => translations[lang][key] ?? key;
    const html = renderToStaticMarkup(React.createElement(I18nContext.Provider, { value: { t, language: lang } },
      React.createElement(HealthSummaryView, { state: { ...initialHealthSummaryState, summary: makeSummary(), loading: true }, onRefresh() {} },
        React.createElement('p', null, 'prior-bundle-result'))));
    assert.ok(!html.includes('prior-bundle-result'));
  }
});

test('external deploy target section renders L1/L2 details and its errors in both languages', () => {
  const externalKagent = {
    target_context: 'narwhal',
    kagent_ready: false,
    kagent_installed: true,
    pod_issues_count: 4,
    kagent_pending_pods: 2,
    stack_pending_pods: 0,
    stack_starting: false,
    kagent_starting: true,
    recent_diagnosis: 'pending',
    recommended_action: 'wait',
    active_agents: [],
    available_agents: [],
  };
  const podIssues = count => lang => translations[lang]['health.kagent.podIssues'].replace('{count}', String(count));
  const pendingPods = count => lang => translations[lang]['health.kagent.pendingPods'].replace('{count}', String(count));
  for (const lang of ['ko', 'en']) {
    const tr = translations[lang];
    const section = tr['health.component.deployTarget'];
    assert.ok(section, `missing health.component.deployTarget for ${lang}`);

    // colima target: no external section at all.
    const colimaOnly = render({ ...initialHealthSummaryState,
      summary: makeSummary({ deploy_target: null, deploy_target_error: null }) }, lang);
    assert.ok(!colimaOnly.includes(section));

    // L1: context, level label, installed/ready, pending pods, no pod-issue count (stack absence is normal).
    const l1 = render({ ...initialHealthSummaryState, summary: makeSummary({
      deploy_target: { context: 'narwhal', integration_level: 'agent-only', kagent: externalKagent, kagent_error: null },
      deploy_target_error: null,
      components: { deploy_target: componentHealth('pending', 'kagent_starting') },
      overall: 'degraded',
    }) }, lang);
    assert.ok(l1.includes(section));
    assert.ok(l1.includes('narwhal'));
    assert.ok(l1.includes(tr['health.deployTarget.level.agent-only']));
    assert.ok(l1.includes(tr['health.deployTarget.agentOnlyNote']));
    assert.ok(l1.includes(pendingPods(2)(lang)));
    assert.ok(l1.includes(tr['health.cause.kagent_starting']));
    assert.ok(!l1.includes(podIssues(4)(lang)));

    // L2: pod issues are shown and classify as failed(pod_issues).
    const l2 = render({ ...initialHealthSummaryState, summary: makeSummary({
      deploy_target: { context: 'narwhal', integration_level: 'full-stack', kagent: externalKagent, kagent_error: null },
      deploy_target_error: null,
      components: { deploy_target: componentHealth('failed', 'pod_issues') },
    }) }, lang);
    assert.ok(l2.includes(tr['health.deployTarget.level.full-stack']));
    assert.ok(l2.includes(podIssues(4)(lang)));
    assert.ok(l2.includes(tr['health.cause.pod_issues']));
    assert.ok(!l2.includes(tr['health.deployTarget.agentOnlyNote']));

    // External kagent lookup failure surfaces the real error, not a fabricated status.
    const failed = render({ ...initialHealthSummaryState, summary: makeSummary({
      deploy_target: { context: 'narwhal', integration_level: 'agent-only', kagent: null, kagent_error: 'narwhal api unreachable' },
      deploy_target_error: null,
      overall: 'degraded',
    }) }, lang);
    assert.ok(failed.includes(section));
    assert.ok(failed.includes('narwhal api unreachable'));
    assert.ok(failed.includes(tr['health.probeFailed']));

    // Saved target could not be loaded.
    const loadFailed = render({ ...initialHealthSummaryState, summary: makeSummary({
      deploy_target: null,
      deploy_target_error: 'failed to parse deploy-target.json',
      overall: 'degraded',
      components: { deploy_target: componentHealth('failed', 'probe_failed') },
    }) }, lang);
    assert.ok(!loadFailed.includes(section));
    assert.ok(loadFailed.includes(tr['health.component.deployTargetUnknown']));
    assert.ok(loadFailed.includes('failed to parse deploy-target.json'));
    assert.ok(loadFailed.includes(tr['health.probeFailed']));
  }
});

test('all 6 structured HealthStates render DESIGN.md tokens and ko/en labels', () => {
  const expectedDots = {
    ready: 'bg-success',
    pending: 'bg-primary',
    warning: 'bg-warning',
    failed: 'bg-danger',
    stopped: 'bg-inkFaint',
    unknown: 'bg-inkFaint',
  };

  for (const [status, expectedDot] of Object.entries(expectedDots)) {
    assert.equal(getHealthStateVisuals(status, false).dotClass, expectedDot);
    assert.equal(getHealthStateVisuals(status, true).dotClass, 'bg-inkFaint');

    const causeCode = status === 'ready' || status === 'unknown' ? null : 'stack_starting';
    const summary = makeSummary({
      overall: status === 'ready' ? 'healthy' : status === 'unknown' ? 'unknown' : 'degraded',
      overall_detail: componentHealth(status, causeCode, causeCode ? 'mlflow_ready=false' : null),
      components: {
        colima: componentHealth(status, causeCode, causeCode ? 'mlflow_ready=false' : null),
        guardrails: componentHealth(status),
        kagent: componentHealth(status),
        deploy_target: null,
      },
    });

    for (const lang of ['ko', 'en']) {
      const tr = translations[lang];
      const html = render({ ...initialHealthSummaryState, summary }, lang);
      assert.ok(html.includes(`data-health-overall="${status}"`), `${lang}/${status}`);
      assert.ok(html.includes(`data-health-status="${status}"`), `${lang}/${status}`);
      assert.ok(html.includes(expectedDot), `missing ${expectedDot} for ${lang}/${status}`);
      assert.ok(html.includes(tr[`health.state.${status}`]), `missing label for ${lang}/${status}`);
      if (status !== 'ready') {
        assert.ok(!html.includes('bg-success'), `unexpected bg-success for ${lang}/${status}`);
        assert.ok(!html.includes('text-success'), `unexpected text-success for ${lang}/${status}`);
      }
    }
  }
});

test('colima stopped regression: stopped cluster never renders bg-success on colima card or overall', () => {
  const stoppedColima = {
    is_running: false,
    kubernetes_active: false,
    mlflow_ready: false,
    seaweedfs_ready: false,
    artifact_store_wired: false,
    mlflow_progressing: false,
    seaweedfs_progressing: false,
    stack_provisioned: false,
    stack_probe_error: null,
    status_probe_error: null,
  };
  const optInKagent = {
    target_context: 'colima',
    kagent_ready: false,
    kagent_installed: false,
    pod_issues_count: 0,
    kagent_pending_pods: 0,
    stack_pending_pods: 0,
    stack_starting: false,
    recent_diagnosis: 'not installed',
    recommended_action: 'none',
    active_agents: [],
    available_agents: ['k8s-agent'],
  };

  // Case 1: Colima stopped while host guardrails are ready -> overall is stopped(colima_stopped),
  // Colima card and Kagent card have zero bg-success/text-success.
  const summaryWithReadyHost = makeSummary({
    colima: stoppedColima,
    kagent: optInKagent,
    overall: 'degraded',
    overall_detail: componentHealth('stopped', 'colima_stopped'),
    components: {
      colima: componentHealth('stopped', 'colima_stopped'),
      kagent: componentHealth('stopped', 'kagent_not_installed'),
    },
  });
  for (const lang of ['ko', 'en']) {
    const tr = translations[lang];
    const html = render({ ...initialHealthSummaryState, summary: summaryWithReadyHost }, lang);
    assert.ok(html.includes('data-health-overall="stopped"'));
    assert.ok(html.includes(tr['health.state.stopped']));
    assert.ok(html.includes(tr['health.cause.colima_stopped']));
    assert.ok(html.includes(tr['health.cause.kagent_not_installed']));

    const colimaCard = extractCardHtml(html, 'cluster');
    assert.ok(colimaCard.includes('data-health-status="stopped"'));
    assert.ok(colimaCard.includes('bg-inkFaint'));
    assert.ok(!colimaCard.includes('bg-success'));
    assert.ok(!colimaCard.includes('text-success'));

    const kagentCard = extractCardHtml(html, 'kagent');
    assert.ok(kagentCard.includes('data-health-status="stopped"'));
    assert.ok(!kagentCard.includes('bg-success'));
  }

  // Case 2: Colima stopped and guardrails in warning -> entire panel has zero bg-success.
  const summaryNoReady = makeSummary({
    colima: stoppedColima,
    guardrails: {
      memory_pressure_level: 'warn',
      on_battery: false,
      battery_pause_enabled: true,
      training_paused: false,
      caffeinate_active: false,
      thermal_state: 'serious',
      thermal_pause_enabled: true,
      resume_overrides: [],
      last_event: null,
    },
    kagent: optInKagent,
    overall: 'degraded',
    overall_detail: componentHealth('warning', 'memory_pressure_warn'),
    components: {
      colima: componentHealth('stopped', 'colima_stopped'),
      guardrails: componentHealth('warning', 'memory_pressure_warn'),
      kagent: componentHealth('stopped', 'kagent_not_installed'),
    },
  });
  for (const lang of ['ko', 'en']) {
    const html = render({ ...initialHealthSummaryState, summary: summaryNoReady }, lang);
    assert.ok(!html.includes('bg-success'));
    assert.ok(!html.includes('text-success'));
  }
});

test('every D63 cause_code translates cleanly in ko and en and renders cause_detail without raw key leak', () => {
  // Rust (`every_health_state_and_cause_code_is_translated_in_ko_and_en`) owns the emitted list.
  const allCauseCodes = Object.keys(translations.en)
    .filter(key => key.startsWith('health.cause.'))
    .map(key => key.slice('health.cause.'.length));
  assert.ok(allCauseCodes.length > 0);

  for (const code of allCauseCodes) {
    const summary = makeSummary({
      overall: 'degraded',
      overall_detail: componentHealth('warning', code, `measured=${code}`),
      components: {
        colima: componentHealth('warning', code, `detail-${code}`),
        guardrails: readyHealth(),
        kagent: readyHealth(),
        deploy_target: null,
      },
    });
    for (const lang of ['ko', 'en']) {
      const tr = translations[lang];
      const expected = tr[`health.cause.${code}`];
      assert.ok(expected && expected !== `health.cause.${code}`, `missing ${lang} translation for ${code}`);
      const html = render({ ...initialHealthSummaryState, summary }, lang);
      assert.ok(html.includes(expected), `rendered HTML missing ${expected} for ${lang}/${code}`);
      assert.ok(html.includes(`detail-${code}`));
      assert.ok(!html.includes(`health.cause.${code}`), `raw i18n key leaked for ${lang}/${code}`);
    }
  }
});

test('a failed stack query shows the probe error and no stack readiness claims', () => {
  const base = makeSummary();
  const summary = makeSummary({
    colima: { ...base.colima, mlflow_ready: false, stack_provisioned: false, stack_probe_error: 'connection refused' },
    components: { colima: componentHealth('failed', 'probe_failed', 'connection refused') },
  });
  for (const lang of ['ko', 'en']) {
    const card = extractCardHtml(render({ ...initialHealthSummaryState, summary }, lang), 'cluster');
    assert.ok(card.includes('connection refused'));
    assert.ok(!card.includes(translations[lang]['health.colima.stackProvisioned']));
    assert.ok(!card.includes(translations[lang]['health.colima.mlflow']));
    assert.ok(!card.includes('bg-success'));
  }
});

test('the overall headline names the component that caused it', () => {
  const summary = makeSummary({
    overall: 'degraded',
    overall_detail: componentHealth('failed', 'probe_failed', 'kubectl timeout'),
    components: { kagent: componentHealth('failed', 'probe_failed', 'kubectl timeout') },
  });
  for (const lang of ['ko', 'en']) {
    const html = render({ ...initialHealthSummaryState, summary }, lang);
    const expected = translations[lang]['health.source']?.replace('{component}', translations[lang]['health.component.kagent']);
    assert.ok(expected && html.includes(expected), `missing source component for ${lang}`);
  }
});

test('a failed colima status query shows the error and no running or stack claims', () => {
  const base = makeSummary();
  const summary = makeSummary({
    colima: { ...base.colima, is_running: false, kubernetes_active: false, status_probe_error: 'colima status exited 1' },
    components: { colima: componentHealth('failed', 'probe_failed', 'colima status exited 1') },
  });
  for (const lang of ['ko', 'en']) {
    const card = extractCardHtml(render({ ...initialHealthSummaryState, summary }, lang), 'cluster');
    assert.ok(card.includes('colima status exited 1'));
    assert.ok(!card.includes(translations[lang]['health.colima.running']));
    assert.ok(!card.includes(translations[lang]['health.colima.kubernetes']));
  }
});

// #419: a summary older than a change of the cluster is read again, and shown as old meanwhile.
test('a change of the cluster reads the summary again, not the first state', async () => {
  const published = [];
  let reads = 0;
  const controller = createHealthSummaryController(
    { fetchSummary: async () => { reads += 1; return { correlation_id: String(reads) }; } },
    (state) => published.push(state));
  await controller.fetch();
  await controller.observe(null);
  await controller.observe('running:notDeployed');
  await controller.observe('running:notDeployed');
  assert.equal(reads, 1, 'nothing changed');
  const again = controller.observe('running:rollingOut');
  assert.equal(published.at(-1).stale, true);
  await again;
  assert.deepEqual([reads, controller.getState().stale], [2, false]);
  // A summary taken during a change is read again when the change has ended.
  await controller.observe('changing');
  assert.equal(reads, 2);
  await controller.observe('running:rollingOut');
  assert.equal(reads, 3);
});

// #419: states can change faster than the backend answers.
test('changes during a read queue one read, and the answer in between is shown as old', async () => {
  const answers = [];
  const published = [];
  const controller = createHealthSummaryController(
    { fetchSummary: () => new Promise((resolve) => answers.push(resolve)) },
    (state) => published.push(state));
  const first = controller.fetch();
  void controller.observe('a');
  for (let i = 0; i < 20; i += 1) void controller.observe(i % 2 ? 'a' : 'b');
  assert.equal(answers.length, 1, 'one read at a time');
  answers[0]({ correlation_id: 'one' });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(answers.length, 2, 'one more behind it');
  const shown = controller.getState();
  assert.deepEqual([shown.summary.correlation_id, shown.stale], ['one', true]);
  answers[1]({ correlation_id: 'two' });
  await first;
  const last = controller.getState();
  assert.deepEqual([last.summary.correlation_id, last.stale, answers.length], ['two', false, 2]);
});
