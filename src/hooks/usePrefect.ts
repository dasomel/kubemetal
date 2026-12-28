import { useState, useEffect, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message } from '../lib/dialog';
import type { PrefectStatus, EvalMetric } from '../types/ipc';
import { useTranslation } from '../i18n/i18nContext';
import { sharedRead } from '../lib/sharedRead';
import { onDeployTargetSaved } from './useDeployTarget';
import { errorText } from '../lib/forwardRefusal';

// #412: one read for every view. A failed read keeps nothing.
const shared = sharedRead<PrefectStatus | null>(
  () => invoke<PrefectStatus>('get_prefect_status'), null);
const prefectChanged = () => void shared.refresh('changed');
/** #412: how often an unread state is read again. A read imports prefect and lm_eval (torch),
 * and a server that stays unreachable would take that from MLX work for good. */
const UNREAD_POLL_MS = 30_000;
// What was read belongs to the previous target.
onDeployTargetSaved(() => void shared.refresh('forget'));

/**
 * Prefect 오케스트레이션 상태 훅.
 * 폴링 정책: 마운트(탭 진입) 시 1회 조회한다. 그 뒤에는 (1) 파이프라인 탭이 활성(`active`)
 * 이고 러너 실행 중 또는 환경 설치 진행 중이면 5초마다, (2) 마지막 조회가 실패했거나
 * 무언가를 알아내지 못했으면 30초마다 다시 읽는다(#412).
 */
export function usePrefect(active: boolean = false) {
  const { t } = useTranslation();
  const { data: status, loading, error } = shared.useRead();
  const [settingUpEnv, setSettingUpEnv] = useState(false);
  const [installingLocal, setInstallingLocal] = useState(false);
  const [startingRunner, setStartingRunner] = useState(false);
  const [stoppingRunner, setStoppingRunner] = useState(false);
  const [settingUpEvalEnv, setSettingUpEvalEnv] = useState(false);
  const [evalInstallingLocal, setEvalInstallingLocal] = useState(false);
  const [triggeringEvaluate, setTriggeringEvaluate] = useState(false);
  const [lastEvalRunId, setLastEvalRunId] = useState<string | null>(null);
  const [evalResults, setEvalResults] = useState<EvalMetric[]>([]);
  const [evalError, setEvalError] = useState<string | null>(null);
  const [loadingEvalResults, setLoadingEvalResults] = useState(false);

  const fetchStatus = useCallback(() => shared.refresh(), []);

  const setupEnv = useCallback(async () => {
    setSettingUpEnv(true);
    setInstallingLocal(true);
    try {
      const res = await invoke<string>('setup_prefect_env').finally(prefectChanged);
      await message(res || t('orch.toast.envSetupStarted'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      setInstallingLocal(false);
      await message(t('orch.toast.envSetupFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setSettingUpEnv(false);
    }
  }, [t]);

  const startRunner = useCallback(async () => {
    setStartingRunner(true);
    try {
      const res = await invoke<string>('start_prefect_runner').finally(prefectChanged);
      await message(res || t('orch.toast.runnerStarted'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await message(t('orch.toast.runnerStartFailed', { error: errorText(err, t) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setStartingRunner(false);
    }
  }, [t]);

  const stopRunner = useCallback(async () => {
    setStoppingRunner(true);
    try {
      const res = await invoke<string>('stop_prefect_runner').finally(prefectChanged);
      await message(res || t('orch.toast.runnerStopped'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await message(t('orch.toast.runnerStopFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setStoppingRunner(false);
    }
  }, [t]);

  const setupEvalEnv = useCallback(async () => {
    setSettingUpEvalEnv(true);
    setEvalInstallingLocal(true);
    try {
      const res = await invoke<string>('setup_eval_env').finally(prefectChanged);
      await message(res || t('orch.toast.evalEnvSetupStarted'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      setEvalInstallingLocal(false);
      await message(t('orch.toast.evalEnvSetupFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setSettingUpEvalEnv(false);
    }
  }, [t]);

  const loadEvalResults = useCallback(async () => {
    setLoadingEvalResults(true);
    try {
      const res = await invoke<EvalMetric[]>('get_eval_results');
      setEvalResults(res);
      setEvalError(null);
    } catch (err) {
      // Results read earlier may be another target's by now (D70).
      setEvalResults([]);
      setEvalError(String(err));
      console.error(t('orch.err.evalResultsLoad'), err);
    } finally {
      setLoadingEvalResults(false);
    }
  }, [t]);

  const triggerEvaluateFlow = useCallback(
    async (tasks: string, limit: number, servingPort: number) => {
      setTriggeringEvaluate(true);
      try {
        const runId = await invoke<string>('trigger_evaluate_flow', { tasks, limit, servingPort });
        setLastEvalRunId(runId);
        await message(t('orch.toast.evalFlowStarted', { runId }), { title: 'KubeMetal', kind: 'info' });
        await fetchStatus();
        await loadEvalResults();
      } catch (err) {
        await message(t('orch.toast.evalRunFailed', { error: errorText(err, t) }), { title: 'KubeMetal', kind: 'error' });
      } finally {
        setTriggeringEvaluate(false);
      }
    },
    [fetchStatus, loadEvalResults, t],
  );

  // 탭 진입(마운트) 시 최소 1회 상태 및 평가 결과 조회
  useEffect(() => {
    void fetchStatus();
    loadEvalResults();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 백엔드가 별도의 "설치 진행 중" 상태를 주지 않으므로, env_installed가 true가 되는
  // 시점을 관찰해 로컬 설치-진행 플래그를 해제한다.
  useEffect(() => {
    if (status?.env_installed && installingLocal) setInstallingLocal(false);
  }, [status?.env_installed, installingLocal]);

  useEffect(() => {
    if (status?.eval_env_installed && evalInstallingLocal) setEvalInstallingLocal(false);
  }, [status?.eval_env_installed, evalInstallingLocal]);

  const installing = settingUpEnv || installingLocal;
  const evalInstalling = settingUpEvalEnv || evalInstallingLocal;
  const evalRunRunning =
    !!lastEvalRunId && status?.recent_runs.some((run) => run.id === lastEvalRunId && run.state_type === 'RUNNING');
  const shouldPoll = active && (installing || evalInstalling || !!status?.runner_running || evalRunRunning);

  useEffect(() => {
    if (!shouldPoll) return;
    const interval = setInterval(shared.tick, 5000);
    return () => clearInterval(interval);
  }, [shouldPoll]);

  // #412: a failure must not stay on screen after what caused it is gone.
  const unread = error !== null || !!status?.server_probe_error
    || status?.env_installed === null || status?.eval_env_installed === null;
  useEffect(() => {
    if (!unread) return;
    const interval = setInterval(shared.tick, UNREAD_POLL_MS);
    return () => clearInterval(interval);
  }, [unread]);

  // 평가 run이 RUNNING 상태로 폴링되는 동안에는 평가 결과도 함께 갱신한다.
  useEffect(() => {
    if (!active || !evalRunRunning) return;
    const interval = setInterval(loadEvalResults, 5000);
    return () => clearInterval(interval);
  }, [active, evalRunRunning, loadEvalResults]);

  return {
    status,
    failed: error !== null,
    loading,
    installing,
    settingUpEnv,
    setupEnv,
    startingRunner,
    startRunner,
    stoppingRunner,
    stopRunner,
    evalInstalling,
    settingUpEvalEnv,
    setupEvalEnv,
    triggeringEvaluate,
    triggerEvaluateFlow,
    evalResults,
    evalError,
    loadingEvalResults,
    loadEvalResults,
    refresh: fetchStatus,
  };
}
