import { invoke } from '@tauri-apps/api/core';
import type { CumetalSetupJob, CumetalSetupStatus, CumetalSetupStep, CumetalSmokeReport, CumetalStatus } from '../types/ipc';

// D50: read-only CuMetal detection. Never installs, compiles or runs a CUDA workload.
export function getCumetalStatus(): Promise<CumetalStatus> {
  return invoke<CumetalStatus>('get_cumetal_status');
}

// D51: compiles and runs the bundled CUDA smoke workloads (clang registration/JIT path).
export function runCumetalSmoke(): Promise<CumetalSmokeReport> {
  return invoke<CumetalSmokeReport>('run_cumetal_smoke');
}

// D58: guided setup. Status is read-only; a step runs only from an explicit, confirmed button press.
export function getCumetalSetupStatus(): Promise<CumetalSetupStatus> {
  return invoke<CumetalSetupStatus>('get_cumetal_setup_status');
}

export function openXcodeStorePage(): Promise<void> {
  return invoke<void>('open_xcode_store_page');
}

export function openHomebrewPage(): Promise<void> {
  return invoke<void>('open_homebrew_page');
}

export function openXcodeApp(): Promise<void> {
  return invoke<void>('open_xcode_app');
}

export function startCumetalSetupStep(step: CumetalSetupStep): Promise<CumetalSetupJob> {
  return invoke<CumetalSetupJob>('start_cumetal_setup_step', { step });
}

export function getCumetalSetupJob(): Promise<CumetalSetupJob | null> {
  return invoke<CumetalSetupJob | null>('get_cumetal_setup_job');
}

export function cancelCumetalSetupJob(): Promise<boolean> {
  return invoke<boolean>('cancel_cumetal_setup_job');
}
