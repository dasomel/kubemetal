import type { MlxRuntime, TrainingDatasetInspection } from '../types/ipc';

/**
 * D55: the fine-tune default data path. `create_sample_training_dataset` writes only to
 * this directory (Rust `SAMPLE_DATASET_RELATIVE`; a Rust test pins the two together).
 */
export const DEFAULT_DATASET_PATH = '~/.kubemetal/datasets/smoke';

/** Card-side view of the precheck. `error` means the check itself failed — never "ok". */
export type DatasetCheck =
  | { kind: 'empty' }
  | { kind: 'checking' }
  | { kind: 'result'; inspection: TrainingDatasetInspection }
  | { kind: 'error'; error: string };

export type DatasetTone = 'success' | 'warning' | 'danger' | 'muted';

export interface DatasetStatusLine {
  tone: DatasetTone;
  key: string;
  params?: Record<string, string>;
}

export function describeDatasetCheck(check: DatasetCheck): DatasetStatusLine {
  switch (check.kind) {
    case 'empty':
      return { tone: 'warning', key: 'mlx.dataset.empty' };
    case 'checking':
      return { tone: 'muted', key: 'mlx.dataset.checking' };
    case 'error':
      return { tone: 'danger', key: 'mlx.dataset.checkFailed', params: { error: check.error } };
    case 'result': {
      const { inspection } = check;
      switch (inspection.state) {
        case 'ok':
          return { tone: 'success', key: 'mlx.dataset.ok', params: { path: inspection.resolved_path ?? '' } };
        case 'not_found':
          return { tone: 'warning', key: 'mlx.dataset.notFound' };
        case 'not_directory':
          return { tone: 'danger', key: 'mlx.dataset.notDirectory' };
        case 'missing_files':
          return { tone: 'warning', key: 'mlx.dataset.missingFiles', params: { files: inspection.missing_files.join(', ') } };
        case 'not_allowed':
          return { tone: 'danger', key: 'mlx.dataset.notAllowed' };
        default:
          // An unknown state from a newer backend is not proof the dataset is usable.
          return { tone: 'danger', key: 'mlx.dataset.checkFailed', params: { error: String(inspection.state) } };
      }
    }
  }
}

/** Start is allowed only on a confirmed `ok`, never while checking or after a failed check. */
export function datasetReady(check: DatasetCheck): boolean {
  return check.kind === 'result' && check.inspection.state === 'ok';
}

/**
 * The sample button targets one fixed directory, so it is offered only for that path.
 * It is also mlx-lm only: the sample rows are `{"text": ...}` with no images. mlx_vlm.lora
 * (mlx-vlm <= 0.6) rejected such rows; mlx_vlm.train (0.8.1) trains on them (measured
 * 2026-11-30), but a text-only sample exercises nothing vision-specific, so it stays off.
 */
export function shouldOfferSampleDataset(check: DatasetCheck, dataPath: string, runtime: MlxRuntime): boolean {
  return (
    runtime === 'mlx-lm' &&
    check.kind === 'result' &&
    check.inspection.state === 'not_found' &&
    dataPath.trim() === DEFAULT_DATASET_PATH
  );
}
