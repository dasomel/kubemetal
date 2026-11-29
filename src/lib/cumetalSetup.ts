import type {
  CumetalSetupJob,
  CumetalSetupStatus,
  CumetalSetupStep,
  CumetalSetupStepId,
  CumetalSetupStepStatus,
} from '../types/ipc';

/**
 * D58 guided-setup step as the panel shows it. `done/pending/blocked/manual/attention` come from the
 * backend's probe-derived state; `running` and `failed` overlay the current/last job for that step.
 * `failed` means the job ended and the re-probe still does not show the step satisfied — the job's
 * exit code alone never turns a step into `done` (D22).
 */
export type CumetalSetupStepView = 'done' | 'pending' | 'blocked' | 'manual' | 'attention' | 'running' | 'failed';

export const CUMETAL_SETUP_STEP_ORDER: CumetalSetupStepId[] = ['xcode', 'metal_toolchain', 'cumetal_cli'];

export function cumetalSetupStepView(step: CumetalSetupStepStatus, job: CumetalSetupJob | null): CumetalSetupStepView {
  if (job && job.step === step.step) {
    if (job.state === 'running') return 'running';
    if (step.state !== 'done' && (job.state === 'not_verified' || job.state === 'cancelled')) return 'failed';
  }
  return step.state;
}

/** True when the job for this step is the one whose output/result should be shown under it. */
export function jobBelongsTo(step: CumetalSetupStepId, job: CumetalSetupJob | null): job is CumetalSetupJob {
  return job !== null && job.step === step;
}

export function isSetupJobRunning(job: CumetalSetupJob | null): boolean {
  return job?.state === 'running';
}

/** Copyable command lines for a step, straight from the backend (never rebuilt here). */
export function cumetalSetupManualCommands(status: CumetalSetupStatus, step: CumetalSetupStep): string {
  return status.manual_commands[step].join('\n');
}

/** Text tone per view, DESIGN.md status tokens only. */
export const cumetalSetupToneClass: Record<CumetalSetupStepView, string> = {
  done: 'text-success',
  pending: 'text-ink',
  blocked: 'text-inkFaint',
  manual: 'text-warning',
  attention: 'text-warning',
  running: 'text-primary',
  failed: 'text-danger',
};
