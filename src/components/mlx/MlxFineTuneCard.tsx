import React, { useCallback, useEffect, useRef, useState } from 'react';
import { isTrainingActive } from '../../lib/trainingStatus';
import { Sliders, Loader2, Play, Square, Trash2, FolderPlus } from 'lucide-react';
import type { LocalModel, MlxTrainingState, FineTuneConfig, MlxRuntime } from '../../types/ipc';
import { useTrainingCheckpoints } from '../../hooks/useTrainingCheckpoints';
import { useTranslation } from '../../i18n/i18nContext';
import { createSampleTrainingDataset, inspectTrainingDataset } from '../../hooks/useMlx';
import {
  DEFAULT_DATASET_PATH,
  datasetReady,
  describeDatasetCheck,
  shouldOfferSampleDataset,
  type DatasetCheck,
  type DatasetTone,
} from '../../lib/trainingDataset';

interface MlxFineTuneCardProps {
  localModels: LocalModel[];
  training?: MlxTrainingState | null;
  starting: boolean;
  killingPid: number | null;
  onStart: (config: FineTuneConfig) => void;
  onKill: (pid: number) => void;
  onDeleteAdapter: (path: string) => void;
}

const inputClass =
  'w-full px-3.5 py-2.5 rounded-md bg-surfaceRaised text-ink text-body placeholder:text-inkFaint border border-hairline/8 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary';
const labelClass = 'text-label uppercase text-inkFaint mb-1.5 block';
const toneClass: Record<DatasetTone, string> = {
  success: 'text-success',
  warning: 'text-warning',
  danger: 'text-danger',
  muted: 'text-inkMuted',
};
const DATASET_CHECK_DEBOUNCE_MS = 400;

export const MlxFineTuneCard: React.FC<MlxFineTuneCardProps> = ({
  localModels,
  training,
  starting,
  killingPid,
  onStart,
  onKill,
  onDeleteAdapter,
}) => {
  const { t } = useTranslation();
  const [modelPath, setModelPath] = useState('');
  const [dataPath, setDataPath] = useState(DEFAULT_DATASET_PATH);
  const [iters, setIters] = useState(100);
  const [batchSize, setBatchSize] = useState(1);
  const [learningRate, setLearningRate] = useState(1e-5);
  const [adapterName, setAdapterName] = useState('my-adapter');
  const [runtime, setRuntime] = useState<MlxRuntime>('mlx-lm');
  const [trainVision, setTrainVision] = useState(false);
  const [saveEvery, setSaveEvery] = useState(100);
  const [resumeId, setResumeId] = useState('');
  const { sources, sourceError, lastCheckpoint } = useTrainingCheckpoints(training?.status);
  const [datasetCheck, setDatasetCheck] = useState<DatasetCheck>({ kind: 'checking' });
  const [datasetNotice, setDatasetNotice] = useState<{ tone: DatasetTone; text: string } | null>(null);
  const [creatingSample, setCreatingSample] = useState(false);
  const [prechecking, setPrechecking] = useState(false);
  // Only the latest request may write the status line — a slow stale reply must not
  // overwrite the result for the path now in the field.
  const checkSeq = useRef(0);

  // D55: the same rule run_mlx_finetune enforces, checked before Start rather than at it.
  const checkDataset = useCallback(async (path: string, rt: typeof runtime): Promise<DatasetCheck> => {
    const seq = ++checkSeq.current;
    let next: DatasetCheck;
    if (!path.trim()) {
      next = { kind: 'empty' };
    } else {
      setDatasetCheck({ kind: 'checking' });
      try {
        next = { kind: 'result', inspection: await inspectTrainingDataset(path, rt) };
      } catch (err) {
        next = { kind: 'error', error: String(err) };
      }
    }
    if (seq === checkSeq.current) setDatasetCheck(next);
    return next;
  }, []);

  useEffect(() => {
    const timer = setTimeout(() => { void checkDataset(dataPath, runtime); }, DATASET_CHECK_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [dataPath, runtime, checkDataset]);

  // 백엔드가 새 학습을 막는 모르는 상태에서도 중지 버튼을 유지한다.
  const isTraining = !!training && isTrainingActive(training.status);
  // D68: being ended, but a process of the run may still be alive.
  const isStopping = training?.status === 'stopping';
  // With an error the backend keeps checking on its own, and the user may try again.
  const stopPending = isStopping && !training?.stop_error;
  const percent =
    training && training.total_iters > 0 ? Math.min((training.current_iter / training.total_iters) * 100, 100) : 0;

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!modelPath || prechecking) return;
    setDatasetNotice(null);
    setPrechecking(true);
    let check: DatasetCheck;
    try {
      check = await checkDataset(dataPath, runtime);
    } finally {
      setPrechecking(false);
    }
    if (!datasetReady(check)) {
      setDatasetNotice({ tone: 'danger', text: t('mlx.dataset.startBlocked') });
      return;
    }
    onStart({
      runtime,
      save_every: runtime === 'mlx-lm' ? saveEvery : undefined,
      resume_attempt_id: runtime === 'mlx-lm' && resumeId ? resumeId : undefined,
      train_vision: runtime === 'mlx-vlm' && trainVision,
      model_path: modelPath,
      data_path: dataPath,
      iters,
      batch_size: batchSize,
      learning_rate: learningRate,
      adapter_name: adapterName,
    });
  };

  const handleCreateSample = async () => {
    setCreatingSample(true);
    setDatasetNotice(null);
    try {
      const created = await createSampleTrainingDataset();
      setDatasetNotice({ tone: 'success', text: t('mlx.dataset.sampleCreated', { path: created }) });
    } catch (err) {
      setDatasetNotice({ tone: 'danger', text: t('mlx.dataset.sampleCreateFailed', { error: String(err) }) });
    } finally {
      setCreatingSample(false);
    }
    // Re-inspect either way: the status line must reflect the disk, not the reply.
    await checkDataset(dataPath, runtime);
  };

  const datasetLine = describeDatasetCheck(datasetCheck);

  return (
    <div className="rounded-xl bg-surface p-4 shadow-panel">
      <div className="mb-4">
        <div className="text-label uppercase text-inkFaint mb-1">MLX</div>
        <h2 className="text-heading text-ink flex items-center gap-2">
          <Sliders className="w-4 h-4 text-primary" />
          <span>{t('mlx.finetuneTitle')}</span>
        </h2>
      </div>

      {lastCheckpoint && lastCheckpoint.pid === training?.pid && (
        <p className="text-caption text-inkMuted mb-3">
          {t('mlx.verifiedCheckpoint', { iter: lastCheckpoint.checkpoint.iter })}
        </p>
      )}
      {localModels.length === 0 ? (
        <div className="py-6 text-center text-inkMuted text-body mb-4">
          {t('orch.noLocalModelsNotice')}
        </div>
      ) : (
        <form onSubmit={handleSubmit} className="space-y-4 mb-4">
          <div>
            <label className={labelClass}>{t('mlx.selectBaseModel')}</label>
            <select
              value={modelPath}
              onChange={(e) => { setModelPath(e.target.value); setResumeId(''); }}
              disabled={isTraining}
              className={inputClass}
            >
              <option value="">{t('mlx.selectModelPlaceholder')}</option>
              {localModels.map((m) => (
                <option key={m.repo_id} value={m.path}>
                  {m.repo_id}
                </option>
              ))}
            </select>
          </div>

          <div>
            <label className={labelClass}>{t('mlx.runtimeLabel')}</label>
            <div className="flex gap-2" role="radiogroup" aria-label={t('mlx.runtimeLabel')}>
              {(['mlx-lm', 'mlx-vlm'] as const).map((rt) => (
                <button
                  key={rt}
                  type="button"
                  role="radio"
                  aria-checked={runtime === rt}
                  disabled={isTraining}
                  onClick={() => setRuntime(rt)}
                  className={`px-3 py-1.5 rounded-md text-caption transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary ${
                    runtime === rt
                      ? 'bg-primaryStrong text-inverse'
                      : 'bg-surfaceRaised text-inkMuted hover:brightness-95'
                  }`}
                >
                  {rt === 'mlx-lm' ? t('mlx.runtimeText') : t('mlx.runtimeVision')}
                </button>
              ))}
            </div>
            {runtime === 'mlx-lm' && (
              <div className="space-y-2 mt-2">
                <label className={labelClass}>{t('mlx.saveEvery')}</label>
                <input type="number" min={1} value={saveEvery} disabled={isTraining}
                  onChange={(e) => setSaveEvery(Number(e.target.value))} className={inputClass} />
                <label className={labelClass}>{t('mlx.resumeSource')}</label>
                <select value={resumeId} disabled={isTraining} className={inputClass}
                  onChange={(e) => setResumeId(e.target.value)}>
                  <option value="">{t('mlx.newAttempt')}</option>
                  {/* D49: model paths in the picker may be symlinks; Rust checks canonical equality. */}
                  {sources.map((s) => (
                    <option key={s.attempt_id} value={s.attempt_id}>
                      {s.adapter_name} · {s.checkpoint.iter}{s.interrupted ? ` · ${t('mlx.resumeInterrupted')}` : ''} · {s.attempt_id} · {s.base_model}
                    </option>
                  ))}
                </select>
                <p className="text-caption text-inkFaint">{t('mlx.warmResumeHint')}</p>
                {sourceError && <p className="text-caption text-inkMuted">{sourceError}</p>}
              </div>
            )}
            {runtime === 'mlx-vlm' && (
              <>
                <p className="text-caption text-inkFaint mt-1.5">{t('mlx.vlmDatasetHint')}</p>
                <p className="text-caption text-inkFaint">{t('mlx.vlmResumeUnavailable')}</p>
                <div className="mt-2.5 flex flex-col gap-1">
                  <label className="flex items-center gap-2 cursor-pointer text-body text-ink">
                    <input
                      type="checkbox"
                      checked={trainVision}
                      onChange={(e) => setTrainVision(e.target.checked)}
                      disabled={isTraining}
                      className="w-4 h-4 rounded border-hairline accent-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50"
                    />
                    <span className="text-body text-ink">{t('mlx.trainVisionLabel')}</span>
                  </label>
                  <p className="text-caption text-inkFaint pl-6">{t('mlx.trainVisionHint')}</p>
                </div>
              </>
            )}
          </div>

          <div>
            <label className={labelClass}>{t('mlx.datasetPathLabel')}</label>
            <input
              type="text"
              value={dataPath}
              onChange={(e) => { setDataPath(e.target.value); setDatasetNotice(null); }}
              // Locked while the sample is being created so the re-check that follows
              // describes the path that is still in the field.
              disabled={isTraining || creatingSample}
              className={inputClass}
              aria-describedby="mlx-dataset-status"
            />
            <p id="mlx-dataset-status" role="status" className={`text-caption mt-1.5 break-all ${toneClass[datasetLine.tone]}`}>
              {t(datasetLine.key, datasetLine.params)}
            </p>
            {shouldOfferSampleDataset(datasetCheck, dataPath, runtime) && (
              <div className="mt-2 flex flex-col gap-1">
                <button
                  type="button"
                  onClick={() => { void handleCreateSample(); }}
                  disabled={creatingSample || isTraining}
                  className="self-start inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md bg-surfaceRaised text-ink text-caption hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                >
                  {creatingSample ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <FolderPlus className="w-3.5 h-3.5" />}
                  <span>{t('mlx.dataset.createSample')}</span>
                </button>
                <p className="text-caption text-inkFaint">{t('mlx.dataset.sampleHint', { path: DEFAULT_DATASET_PATH })}</p>
              </div>
            )}
            {datasetNotice && (
              <p className={`text-caption mt-1.5 break-all ${toneClass[datasetNotice.tone]}`}>{datasetNotice.text}</p>
            )}
          </div>

          <div className="grid grid-cols-2 md:grid-cols-4 gap-3">
            <div>
              <label className={labelClass}>{t('mlx.itersLabel')}</label>
              <input
                type="number"
                min={1}
                value={iters}
                onChange={(e) => setIters(Number(e.target.value))}
                disabled={isTraining}
                className={inputClass}
              />
            </div>
            <div>
              <label className={labelClass}>{t('mlx.batchSizeLabel')}</label>
              <input
                type="number"
                min={1}
                value={batchSize}
                onChange={(e) => setBatchSize(Number(e.target.value))}
                disabled={isTraining}
                className={inputClass}
              />
            </div>
            <div>
              <label className={labelClass}>{t('mlx.learningRateLabel')}</label>
              <input
                type="number"
                step="0.00001"
                min={0}
                value={learningRate}
                onChange={(e) => setLearningRate(Number(e.target.value))}
                disabled={isTraining}
                className={inputClass}
              />
            </div>
            <div>
              <label className={labelClass}>{t('mlx.adapterNameLabel')}</label>
              <input
                type="text"
                value={adapterName}
                onChange={(e) => setAdapterName(e.target.value)}
                disabled={isTraining}
                className={inputClass}
              />
            </div>
          </div>

          {isTraining ? (
            <button
              type="button"
              onClick={() => onKill(training.pid)}
              disabled={killingPid === training.pid || stopPending}
              className="py-2.5 px-4 bg-dangerStrong hover:brightness-110 disabled:opacity-50 disabled:cursor-not-allowed text-inverse text-bodyStrong rounded-md transition-all flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
            >
              {killingPid === training.pid || stopPending ? (
                <Loader2 className="w-4 h-4 animate-spin" />
              ) : (
                <Square className="w-4 h-4" />
              )}
              <span>{t('mlx.stopFinetuneBtn')}</span>
            </button>
          ) : (
            <button
              type="submit"
              disabled={starting || prechecking || !modelPath}
              className="py-2.5 px-4 bg-primaryStrong hover:brightness-110 disabled:opacity-50 disabled:cursor-not-allowed text-inverse text-bodyStrong rounded-md transition-all flex items-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface"
            >
              {starting || prechecking ? <Loader2 className="w-4 h-4 animate-spin" /> : <Play className="w-4 h-4" />}
              <span>{t('mlx.startFinetuneBtn')}</span>
            </button>
          )}
        </form>
      )}

      {training && (
        <div className="pt-4 border-t border-hairline/8">
          <div className="p-3 rounded-lg bg-surfaceRaised">
            <div className="flex items-center justify-between mb-2">
              <span className="text-bodyStrong text-ink">{t('mlx.trainingProgressTitle')}</span>
              <span className="text-caption text-inkFaint tabular-nums">
                {training.current_iter} / {training.total_iters} iter
                {training.last_loss != null ? ` · loss ${training.last_loss.toFixed(4)}` : ''}
              </span>
            </div>
            <div
              className="w-full h-1.5 bg-base rounded-full overflow-hidden mb-2"
              role="progressbar"
              aria-valuenow={percent}
              aria-valuemin={0}
              aria-valuemax={100}
            >
              <div
                className="h-full bg-primary transition-all duration-500 rounded-full"
                style={{ width: `${percent}%` }}
              />
            </div>
            {isTraining && (
              <div className="flex items-center gap-1.5 text-caption text-inkMuted">
                <Loader2 className="w-3.5 h-3.5 animate-spin text-primary" />
                <span>{t(isStopping ? 'mlx.finetune.stopping' : 'mlx.finetune.trainingInProgress', { pid: training.pid })}</span>
              </div>
            )}
            {isTraining && training.stop_error && (
              <div className="flex items-center gap-1.5 text-caption text-danger" role="alert">
                <span className="w-2 h-2 rounded-full bg-danger shrink-0" />
                <span>{t('mlx.finetune.stopFailed', { error: training.stop_error })}</span>
              </div>
            )}
            {training.status === 'done' && (
              <div className="flex items-center justify-between gap-2 text-caption text-inkMuted">
                <div className="flex items-center gap-1.5">
                <span className="w-2 h-2 rounded-full bg-success" />
                <span>{t('pipeline.trainDone')}{training.adapter_path ? ` · ${training.adapter_path}` : ''}</span>
                </div>
                {training.adapter_path && <button type="button" onClick={() => onDeleteAdapter(training.adapter_path!)} className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-danger hover:bg-danger/10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary">
                  <Trash2 className="h-3.5 w-3.5" />{t('mlx.adapter.deleteAction')}
                </button>}
              </div>
            )}
            {training.status === 'killed' && (
              <div className="flex items-center gap-1.5 text-caption text-inkMuted">
                <span className="w-2 h-2 rounded-full bg-inkFaint" />
                <span>{t('mlx.finetune.trainingKilled')}</span>
              </div>
            )}
            {training.status === 'error' && (
              <div className="flex items-center gap-1.5 text-caption text-danger">
                <span className="w-2 h-2 rounded-full bg-danger" />
                <span>{t('dataIngest.statusError')}: {training.error ?? t('modelhub.dl.unknownError')}</span>
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
};
