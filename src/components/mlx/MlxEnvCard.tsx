import React from 'react';
import { AlertTriangle, Cpu, Loader2, RefreshCw } from 'lucide-react';
import type { MlxEnvStatus, MlxEnvSetupState } from '../../types/ipc';
import { useTranslation } from '../../i18n/i18nContext';
import { mlxCanRebuild, mlxEnvShowsReadyBadge, mlxEnvUsable, mlxEnvVersionParts, mlxPythonState } from '../../lib/mlxEnv';

interface MlxEnvCardProps {
  envStatus: MlxEnvStatus | null;
  envSetup?: MlxEnvSetupState;
  checkingEnv: boolean;
  settingUp: boolean;
  onSetup: () => void;
  /** D60: rebuild the venv on the given interpreter (path, measured version). */
  onRebuild: (python: string, version: string) => void;
  /** 환경이 이미 준비되어 파인튜닝/서빙에 자리를 내줄 때 한 줄 배지로 접는다. */
  compact?: boolean;
}

type Tone = 'ok' | 'warning' | 'neutral';
const DOT: Record<Tone, string> = { ok: 'bg-success', warning: 'bg-warning', neutral: 'bg-inkFaint' };

const StatusRow: React.FC<{ checking: boolean; tone: Tone; label: string }> = ({ checking, tone, label }) => {
  const { t } = useTranslation();
  if (checking) {
    return (
      <div className="flex items-center gap-1.5 text-caption text-inkFaint">
        <Loader2 className="w-3 h-3 animate-spin" />
        <span>{t('mlx.env.checking')}</span>
      </div>
    );
  }
  return (
    <div className="flex items-center gap-1.5 text-caption text-inkMuted">
      <span className={`w-2 h-2 rounded-full shrink-0 ${DOT[tone]}`} />
      <span className="break-all">{label}</span>
    </div>
  );
};

const BUTTON_FOCUS = 'focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 focus-visible:ring-offset-surface';

export const MlxEnvCard: React.FC<MlxEnvCardProps> = ({
  envStatus,
  envSetup,
  checkingEnv,
  settingUp,
  onSetup,
  onRebuild,
  compact = false,
}) => {
  const { t } = useTranslation();
  const installing = settingUp || envSetup?.state === 'installing';
  const usable = mlxEnvUsable(envStatus);
  const pythonState = mlxPythonState(envStatus);
  // 최초 확인 전/중에는 envStatus가 아직 없거나 checkingEnv가 true다 — 이때는 "확인 필요"
  // 대신 "확인 중…"을 노출해 미확인 상태를 오확인 상태처럼 보이지 않게 한다.
  const checking = checkingEnv || !envStatus;
  const min = envStatus?.min_python ?? '';
  const buildPython = envStatus?.build_python ?? null;
  const buildVersion = envStatus?.build_python_version ?? null;
  const canRebuild = mlxCanRebuild(envStatus);
  const rebuild = () => {
    if (buildPython && buildVersion) onRebuild(buildPython, buildVersion);
  };
  const setupError = envSetup?.state === 'error' && envSetup.error ? envSetup.error : null;
  // D60: selection runs again at build time; this is the interpreter the build really used.
  const builtWith = envSetup?.state === 'done' && envSetup.python && envSetup.python_version
    ? { path: envSetup.python, version: envSetup.python_version }
    : null;

  if (compact && mlxEnvShowsReadyBadge(envStatus) && !installing && !setupError) {
    return (
      <div className="animate-card-in rounded-xl bg-surface p-4 shadow-panel flex flex-wrap items-center gap-2">
        <Cpu className="w-4 h-4 text-primary shrink-0" />
        <span className="text-bodyStrong text-ink">{t('mlx.envTitle')}</span>
        <span className="flex items-center gap-1.5 text-caption text-inkMuted">
          <span className="w-2 h-2 rounded-full bg-success" />
          <span>{[t('mlx.envReadyCompact'), ...mlxEnvVersionParts(envStatus)].join(' · ')}</span>
        </span>
        {pythonState === 'newer_available' && canRebuild && (
          <span className="flex items-center gap-2 text-caption text-inkMuted">
            <span>{t('mlx.env.newerPython', { version: buildVersion ?? '' })}</span>
            <button
              type="button"
              onClick={rebuild}
              disabled={checkingEnv}
              className={`text-primary hover:underline disabled:opacity-50 rounded-md ${BUTTON_FOCUS}`}
            >
              {t('mlx.env.rebuildBtn')}
            </button>
          </span>
        )}
      </div>
    );
  }

  // Python row: the venv's measured version when there is a venv; otherwise the interpreter
  // a setup would build with. Never "ok" for a version that was not measured.
  let pythonTone: Tone = 'neutral';
  let pythonLabel = t('mlx.env.pythonNone', { min });
  if (pythonState === 'no_venv') {
    if (buildPython && buildVersion) {
      pythonTone = 'ok';
      pythonLabel = t('mlx.env.pythonWillUse', { version: buildVersion, path: buildPython });
    }
  } else if (pythonState === 'unknown') {
    pythonTone = 'warning';
    pythonLabel = t('mlx.env.pythonUnknown');
  } else {
    pythonTone = pythonState === 'too_old' ? 'warning' : 'ok';
    pythonLabel = envStatus?.python_version_source === 'pyvenv.cfg'
      ? t('mlx.env.pythonFromCfg', { version: envStatus?.python_version ?? '' })
      : `Python ${envStatus?.python_version ?? ''}`;
  }

  return (
    <div className="animate-card-in rounded-xl bg-surface p-4 shadow-panel">
      <div className="mb-4">
        <div className="text-label uppercase text-inkFaint mb-1">Environment</div>
        <h2 className="text-heading text-ink flex items-center gap-2">
          <Cpu className="w-4 h-4 text-primary" />
          <span>{t('mlx.envTitle')}</span>
        </h2>
      </div>

      <div className="grid grid-cols-1 md:grid-cols-3 gap-2 mb-4">
        <div className="p-3 rounded-lg bg-surfaceRaised">
          <div className="text-bodyStrong text-ink mb-2">Python 3</div>
          <StatusRow checking={checking} tone={pythonTone} label={pythonLabel} />
        </div>

        <div className="p-3 rounded-lg bg-surfaceRaised">
          <div className="text-bodyStrong text-ink mb-2">{t('mlx.venvExists')}</div>
          <StatusRow
            checking={checking}
            tone={envStatus?.venv_exists ? 'ok' : 'neutral'}
            label={envStatus?.venv_exists ? t('mlx.env.venvCreated') : t('mlx.env.venvNotCreated')}
          />
        </div>

        <div className="p-3 rounded-lg bg-surfaceRaised">
          <div className="text-bodyStrong text-ink mb-2">{t('mlx.mlxLmInstalled')}</div>
          <StatusRow
            checking={checking}
            tone={envStatus?.mlx_lm_installed ? 'ok' : 'neutral'}
            label={envStatus?.mlx_lm_installed
              ? `${t('mlx.installed')}${envStatus.mlx_lm_version ? ` · v${envStatus.mlx_lm_version}` : ''}`
              : t('mlx.notInstalled')}
          />
        </div>
      </div>

      {!checking && envStatus?.pyvenv_cfg_version && (
        <p className="mb-4 text-caption text-inkMuted">
          {t('mlx.env.pythonCfgDiffers', { version: envStatus.python_version ?? '', cfg: envStatus.pyvenv_cfg_version })}
        </p>
      )}

      {!checking && pythonState === 'too_old' && (
        <div className="mb-4 flex items-start gap-1.5 text-caption text-warning">
          <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
          <span>
            {t('mlx.env.pythonTooOld', { version: envStatus?.python_version ?? '', min })}
            {canRebuild && <> {t('mlx.env.rebuildInstallsCurrent')}</>}
          </span>
        </div>
      )}

      {!checking && envStatus?.venv_backup_recoverable && !installing && (
        <div className="mb-4 flex items-start gap-1.5 text-caption text-warning">
          <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
          <span>{t('mlx.env.venvBackupRecoverable')}</span>
        </div>
      )}

      {!checking && pythonState === 'newer_available' && buildVersion && (
        <p className="mb-4 text-caption text-inkMuted">{t('mlx.env.newerPython', { version: buildVersion })}</p>
      )}

      {/* What a (re)build would use — or what was found instead and how to fix it (D60). */}
      {!checking && envStatus && pythonState !== 'current' && pythonState !== 'no_venv' && buildPython && buildVersion && (
        <p className="mb-4 text-caption text-inkMuted break-all">
          {t('mlx.env.rebuildWillUse', { version: buildVersion, path: buildPython })}
        </p>
      )}
      {!checking && envStatus?.build_python_unavailable && pythonState !== 'current' && (
        <p className="mb-4 text-caption text-inkMuted break-words">
          {t('mlx.env.noBuildPython')}{envStatus.build_python_unavailable}
        </p>
      )}

      {builtWith && !installing && (
        <p className="mb-4 text-caption text-inkMuted break-all">
          {t('mlx.env.builtWith', { version: builtWith.version, path: builtWith.path })}
        </p>
      )}

      {setupError && (
        <div className="mb-4 flex items-start gap-1.5 text-caption text-danger">
          <span className="w-2 h-2 mt-1 rounded-full bg-danger shrink-0" />
          <span className="break-words">{t('mlx.env.installError')}{setupError}</span>
        </div>
      )}

      <div className="flex flex-wrap items-center gap-2">
        {!usable && pythonState !== 'too_old' && (
          <button
            type="button"
            onClick={onSetup}
            disabled={installing || checkingEnv}
            className={`py-2.5 px-4 bg-primaryStrong hover:brightness-110 disabled:opacity-50 disabled:cursor-not-allowed text-inverse text-bodyStrong rounded-md transition-all flex items-center gap-1.5 ${BUTTON_FOCUS}`}
          >
            {installing ? <Loader2 className="w-4 h-4 animate-spin" /> : <Cpu className="w-4 h-4" />}
            <span>{installing ? t('mlx.installingEnvBtn') : t('mlx.installEnvBtn')}</span>
          </button>
        )}
        {(pythonState === 'too_old' || pythonState === 'newer_available' || pythonState === 'unknown') && (
          <button
            type="button"
            onClick={rebuild}
            disabled={installing || checkingEnv || !canRebuild}
            className={`py-2.5 px-4 bg-surfaceRaised hover:brightness-110 disabled:opacity-50 disabled:cursor-not-allowed text-ink text-bodyStrong rounded-md transition-all flex items-center gap-1.5 ${BUTTON_FOCUS}`}
          >
            {installing ? <Loader2 className="w-4 h-4 animate-spin" /> : <RefreshCw className="w-4 h-4" />}
            <span>{installing ? t('mlx.env.rebuildingBtn') : t('mlx.env.rebuildBtn')}</span>
          </button>
        )}
      </div>
    </div>
  );
};
