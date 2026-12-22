import React, { useState } from 'react';
import { AlertTriangle } from 'lucide-react';
import { useMlx } from '../../hooks/useMlx';
import { useServingRollback } from '../../hooks/useServingRollback';
import { useTranslation } from '../../i18n/i18nContext';
import { MlxEnvCard } from './MlxEnvCard';
import { mlxCanRebuild, mlxEnvUsable, mlxPythonState, oldPythonExplainsError } from '../../lib/mlxEnv';
import { MlxFineTuneCard } from './MlxFineTuneCard';
import { MlxGuardrailCard } from './MlxGuardrailCard';
import { GpuBenchmarkCard } from './GpuBenchmarkCard';
import { MlxServingCard } from './MlxServingCard';
import { MlxOrphanedProcessesCard } from './MlxOrphanedProcessesCard';
import { AdapterStagingCard } from './AdapterStagingCard';
import { MlxWakeReverificationNotice } from './MlxWakeReverificationNotice';
import { MlxServingWatchdogNotice } from './MlxServingWatchdogNotice';
import { CumetalCard } from './CumetalCard';
import { CumetalSmokeCard } from './CumetalSmokeCard';
import { LocalInferenceRuntimeCard } from './LocalInferenceRuntimeCard';
import { LocalInferenceBridgeCard } from './LocalInferenceBridgeCard';
import { LocalInferenceOpsCard } from './LocalInferenceOpsCard';
import { LocalInferenceBenchmarkCard } from './LocalInferenceBenchmarkCard';
import { LocalInferenceReadinessCard } from './LocalInferenceReadinessCard';
import { LockedPreview } from '../dashboard/LockedPreview';
import { MlxStudioTabs, getStoredMlxSubTab, setStoredMlxSubTab, type MlxSubTab } from './MlxStudioTabs';

export const MlxStudio: React.FC = () => {
  const [activeTab, setActiveTabState] = useState<MlxSubTab>(getStoredMlxSubTab);

  const handleTabChange = (tab: MlxSubTab) => {
    setActiveTabState(tab);
    setStoredMlxSubTab(tab);
  };

  const {
    envStatus,
    checkingEnv,
    settingUpEnv,
    setupEnv,
    rebuildEnv,
    mlxStatus,
    fetchStatus,
    localModels,
    startingTraining,
    runFinetune,
    deleteAdapterCheckpoint,
    killingPid,
    killProcess,
    startingServing,
    startServing,
    stoppingServing,
    stopServing,
    guardrailStatus,
    settingBatteryPause,
    setBatteryPause,
    setThermalPause,
    resumingTraining,
    resumeTraining,
  } = useMlx();
  const {
    lastKnownGoodServing,
    servingHistory,
    historyError,
    fetchServingHistory,
    revertingServing,
    revertingEntryId,
    revertServing,
    revertHistoryEntry,
  } = useServingRollback(mlxStatus?.serving, fetchStatus);
  const { t } = useTranslation();

  const envReady = mlxEnvUsable(envStatus);
  // Only point at a rebuild when one can run (the Rebuild button is disabled otherwise).
  const rebuildHint = mlxCanRebuild(envStatus) ? ` ${t('mlx.env.oldPythonRebuildHint')}` : '';
  // D60: an old-Python venv still runs older models, so nothing is blocked — it is said, before Start.
  const oldPythonNote = mlxPythonState(envStatus) === 'too_old' ? (
    <div className="animate-card-in rounded-xl bg-surface p-4 shadow-panel flex items-start gap-2 text-caption text-warning">
      <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
      <span>{t('mlx.env.oldPythonStartNote', { version: envStatus?.python_version ?? '', min: envStatus?.min_python ?? '' })}{rebuildHint}</span>
    </div>
  ) : null;

  const fineTune = (
    <MlxFineTuneCard
      localModels={localModels}
      training={mlxStatus?.training}
      starting={startingTraining}
      killingPid={killingPid}
      onStart={runFinetune}
      onKill={killProcess}
      onDeleteAdapter={deleteAdapterCheckpoint}
    />
  );

  const guardrail = (
    <MlxGuardrailCard
      guardrailStatus={guardrailStatus}
      training={mlxStatus?.training}
      settingBatteryPause={settingBatteryPause}
      onSetBatteryPause={setBatteryPause}
      onSetThermalPause={setThermalPause}
      resumingTraining={resumingTraining}
      onResume={resumeTraining}
    />
  );

  const serving = (
    <MlxServingCard
      serving={mlxStatus?.serving}
      lastServingError={mlxStatus?.last_serving_error}
      lastServingErrorHint={
        oldPythonExplainsError(mlxStatus?.last_serving_error, envStatus)
          ? t('mlx.env.oldPythonErrorHint', { version: envStatus?.python_version ?? '', min: envStatus?.min_python ?? '' }) + rebuildHint
          : undefined
      }
      localModels={localModels}
      adapterPathHint={mlxStatus?.training?.adapter_path}
      starting={startingServing}
      stopping={stoppingServing}
      onStart={startServing}
      onStop={stopServing}
      vlmAvailable={!!envStatus?.mlx_vlm_installed}
      lastKnownGoodServing={lastKnownGoodServing}
      servingHistory={servingHistory}
      historyError={historyError}
      reverting={revertingServing}
      revertingEntryId={revertingEntryId}
      onRevert={revertServing}
      onRevertHistoryEntry={revertHistoryEntry}
    />
  );

  return (
    <div className="space-y-4">
      <MlxStudioTabs activeTab={activeTab} onTabChange={handleTabChange} />

      {/* 환경·진단 / Environment */}
      <div
        role="tabpanel"
        id="mlx-panel-env"
        aria-labelledby="mlx-tab-env"
        hidden={activeTab !== 'env'}
        className={activeTab === 'env' ? 'space-y-4 focus-visible:outline-none' : 'hidden'}
        tabIndex={0}
      >
        <MlxEnvCard
          envStatus={envStatus}
          envSetup={mlxStatus?.env_setup}
          checkingEnv={checkingEnv}
          settingUp={settingUpEnv}
          onSetup={setupEnv}
          onRebuild={rebuildEnv}
          compact={envReady}
        />
        <GpuBenchmarkCard />
        <LocalInferenceReadinessCard />
        <MlxOrphanedProcessesCard />
        <CumetalCard />
        <CumetalSmokeCard />
      </div>

      {/* 추론 런타임 / Runtime */}
      <div
        role="tabpanel"
        id="mlx-panel-runtime"
        aria-labelledby="mlx-tab-runtime"
        hidden={activeTab !== 'runtime'}
        className={activeTab === 'runtime' ? 'space-y-4 focus-visible:outline-none' : 'hidden'}
        tabIndex={0}
      >
        <LocalInferenceRuntimeCard
          servingHistory={servingHistory}
          historyError={historyError}
          reverting={revertingServing}
          revertingEntryId={revertingEntryId}
          onRevertHistoryEntry={revertHistoryEntry}
          onRefreshHistory={fetchServingHistory}
        />
        <LocalInferenceBridgeCard />
        <LocalInferenceOpsCard />
        <LocalInferenceBenchmarkCard />
      </div>

      {/* 학습 / Training */}
      <div
        role="tabpanel"
        id="mlx-panel-training"
        aria-labelledby="mlx-tab-training"
        hidden={activeTab !== 'training'}
        className={activeTab === 'training' ? 'space-y-4 focus-visible:outline-none' : 'hidden'}
        tabIndex={0}
      >
        <MlxWakeReverificationNotice slot="training" pending={!!mlxStatus?.training_needs_reverification} />
        {envReady ? (
          <>
            {oldPythonNote}
            {fineTune}
            {guardrail}
          </>
        ) : (
          <>
            <LockedPreview caption={t('mlx.lockedFinetune')}>{fineTune}</LockedPreview>
            <LockedPreview caption={t('mlx.lockedGuardrail')}>{guardrail}</LockedPreview>
          </>
        )}
        <AdapterStagingCard />
      </div>

      {/* 서빙·채팅 / Serving & Chat */}
      <div
        role="tabpanel"
        id="mlx-panel-serving"
        aria-labelledby="mlx-tab-serving"
        hidden={activeTab !== 'serving'}
        className={activeTab === 'serving' ? 'space-y-4 focus-visible:outline-none' : 'hidden'}
        tabIndex={0}
      >
        <MlxWakeReverificationNotice slot="serving" pending={!!mlxStatus?.serving_needs_reverification} />
        <MlxServingWatchdogNotice
          servingPid={mlxStatus ? (mlxStatus.serving?.pid ?? null) : undefined}
          stopping={stoppingServing}
          onStopServing={stopServing}
        />
        {envReady ? (
          <>
            {oldPythonNote}
            {serving}
          </>
        ) : (
          <LockedPreview caption={t('mlx.lockedServing')}>{serving}</LockedPreview>
        )}
      </div>
    </div>
  );
};
