import type { MlxEnvStatus } from '../types/ipc';

/**
 * D60: how the MLX venv's Python relates to the minimum and to what is installed on this Mac.
 * The backend derives `python_state` from real probes; this only maps it to what the card shows.
 * A state the frontend does not know is `unknown`, never `current` — an unmeasured version is
 * not shown as ok.
 */
export type MlxPythonState = 'no_venv' | 'too_old' | 'newer_available' | 'current' | 'unknown';

export function mlxPythonState(env: MlxEnvStatus | null | undefined): MlxPythonState {
  if (!env?.venv_exists) return 'no_venv';
  switch (env.python_state) {
    case 'too_old':
    case 'newer_available':
    case 'current':
      return env.python_version ? env.python_state : 'unknown';
    default:
      return 'unknown';
  }
}

/** Training/serving unlock on the packages alone — an old Python still runs older models. */
export function mlxEnvUsable(env: MlxEnvStatus | null | undefined): boolean {
  return !!(env?.venv_exists && env.mlx_lm_installed);
}

/**
 * The one-line "ready" badge. Only for a venv that is usable *and* on a supported, measured
 * Python: too old needs the warning and the rebuild action, unknown has to say so.
 */
export function mlxEnvShowsReadyBadge(env: MlxEnvStatus | null | undefined): boolean {
  const state = mlxPythonState(env);
  return mlxEnvUsable(env) && (state === 'current' || state === 'newer_available');
}

/**
 * A rebuild can run: the backend found an interpreter at or above the minimum to build with.
 * Without one the Rebuild button is disabled, so no hint may suggest rebuilding.
 */
export function mlxCanRebuild(env: MlxEnvStatus | null | undefined): boolean {
  return !!(env?.build_python && env.build_python_version);
}

/** "Python 3.15.2", "mlx-lm v0.32.2" — only what was measured. */
export function mlxEnvVersionParts(env: MlxEnvStatus | null | undefined): string[] {
  const parts: string[] = [];
  if (env?.venv_exists && env.python_version) parts.push(`Python ${env.python_version}`);
  if (env?.mlx_lm_version) parts.push(`mlx-lm v${env.mlx_lm_version}`);
  return parts;
}

/** mlx-lm's message when asked to load an architecture newer than itself. */
const UNSUPPORTED_MODEL_TYPE = /Model type \S+ not supported/;

/**
 * Whether a serving/training error is the failure an old-Python venv causes: pip on Python
 * below the minimum installs an mlx-lm that predates the model. The raw error is shown as is;
 * this only decides whether to add the likely-cause hint under it. Measured for one model type
 * (qwen3_5), so the hint says what a rebuild installs, not that it fixes this model.
 */
export function oldPythonExplainsError(error: string | null | undefined, env: MlxEnvStatus | null | undefined): boolean {
  return !!error && mlxPythonState(env) === 'too_old' && UNSUPPORTED_MODEL_TYPE.test(error);
}
