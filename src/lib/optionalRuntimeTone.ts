import type { CumetalSmokeReport, CumetalStatus } from '../types/ipc';

/**
 * Display tone for optional host runtimes (CuMetal, oMLX). MLX training and serving need neither,
 * so a runtime that is simply absent reads as `optional` (neutral ink, no danger), never as `ok`.
 * `failed` stays reserved for evidence of a real failure: something installed that ran and failed.
 * Presentation only — the backend's detected state is not reinterpreted beyond this mapping (D22).
 */
export type RuntimeTone = 'ok' | 'optional' | 'failed' | 'pending';

export interface RuntimeStatusView {
  tone: RuntimeTone;
  /** i18n key for the status label. */
  labelKey: string;
  /** Show the "MLX training and serving don't need it" line. */
  optionalNote: boolean;
}

/** DESIGN.md has no info token (status is success/warning/danger only), so neutral is ink. */
export const runtimeToneTextClass: Record<RuntimeTone, string> = {
  ok: 'text-success',
  optional: 'text-inkMuted',
  failed: 'text-danger',
  pending: 'text-inkFaint',
};

/**
 * D50 status → view. Missing CLI (cumetal/cumetalc) is "not installed"; CLI present but the Metal
 * toolchain absent is "prerequisites missing"; everything present yet unavailable (doctor failed,
 * did not finish) is a real failure.
 */
export function cumetalStatusView(status: CumetalStatus): RuntimeStatusView {
  if (status.state === 'available') return { tone: 'ok', labelKey: 'mlx.cumetal.state.available', optionalNote: false };
  if (status.cumetal_path === null || status.cumetalc_path === null) {
    return { tone: 'optional', labelKey: 'mlx.cumetal.state.notInstalled', optionalNote: true };
  }
  if (status.metal_toolchain.metal === null || status.metal_toolchain.metallib === null) {
    return { tone: 'optional', labelKey: 'mlx.cumetal.state.prereqsMissing', optionalNote: true };
  }
  return { tone: 'failed', labelKey: 'mlx.cumetal.state.unavailable', optionalNote: false };
}

/**
 * Which setup guidance the CuMetal card shows, from what is actually installed.
 * The Homebrew cumetal formula refuses to build without Apple's `metal`/`metallib`, so when both
 * the CLI and the toolchain are missing the only honest guidance is the full order (Xcode → Metal
 * Toolchain → cumetal), and the smoke test cannot run yet. The "JIT path can still be verified"
 * note is true only when the cumetal CLI is present and just the Metal toolchain is missing.
 */
export function cumetalSetupNoteKeys(status: CumetalStatus): string[] {
  if (status.state === 'available') return [];
  const cliMissing = status.cumetal_path === null || status.cumetalc_path === null;
  const toolchainMissing = status.metal_toolchain.metal === null || status.metal_toolchain.metallib === null;
  if (cliMissing && toolchainMissing) return ['mlx.cumetal.setupOrder'];
  if (toolchainMissing) return ['mlx.cumetal.aotNote', 'mlx.cumetal.toolchainHint'];
  if (cliMissing) return ['mlx.cumetal.cliHint'];
  return [];
}

/**
 * One evidence row of the CuMetal card. A prerequisite row (metal, metallib, cumetal, cumetalc)
 * without a value is an absence, not a failure. A probe row (version, doctor) with an error means
 * the installed CLI was run and failed; without an error it simply was not run.
 */
export function cumetalRowTone(kind: 'prerequisite' | 'probe', error: string | null): RuntimeTone {
  return kind === 'probe' && error !== null ? 'failed' : 'optional';
}

/**
 * D51 smoke report → view. `unavailable` means the harness could not start (CLI, clang or xcrun
 * absent), so nothing ran and nothing failed. A run that did not pass every workload is a failure.
 */
export function cumetalSmokeView(report: CumetalSmokeReport): RuntimeStatusView {
  if (report.state === 'unavailable') {
    return { tone: 'optional', labelKey: 'mlx.cumetal.state.prereqsMissing', optionalNote: true };
  }
  return report.all_passed
    ? { tone: 'ok', labelKey: 'mlx.cumetalSmoke.allPassed', optionalNote: false }
    : { tone: 'failed', labelKey: 'mlx.cumetalSmoke.notAllPassed', optionalNote: false };
}

/**
 * oMLX probe → view. `loaded` is false until `get_local_inference_status` has answered; before that
 * (or after it failed) nothing was detected either way, so the label is "not checked", not "not installed".
 * An installed probe without a version gets the generic "installed" label.
 */
export function omlxProbeView(loaded: boolean, probe: { installed: boolean } | undefined): RuntimeStatusView {
  if (!loaded) return { tone: 'pending', labelKey: 'mlx.inference.readiness.omlx.notChecked', optionalNote: false };
  if (probe?.installed) return { tone: 'ok', labelKey: 'mlx.inference.readiness.omlx.installed', optionalNote: false };
  return { tone: 'optional', labelKey: 'mlx.inference.readiness.omlx.notInstalled', optionalNote: true };
}
