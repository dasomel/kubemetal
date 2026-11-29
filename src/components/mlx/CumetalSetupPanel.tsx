import React, { useCallback, useEffect, useRef, useState } from 'react';
import { ask } from '@tauri-apps/plugin-dialog';
import { AlertTriangle, CheckCircle2, Circle, Clipboard, ExternalLink, Loader2, Lock, Play, RefreshCw, Square } from 'lucide-react';
import {
  cancelCumetalSetupJob,
  getCumetalSetupJob,
  getCumetalSetupStatus,
  openHomebrewPage,
  openXcodeApp,
  openXcodeStorePage,
  startCumetalSetupStep,
} from '../../hooks/useCumetal';
import { useTranslation } from '../../i18n/i18nContext';
import type { CumetalSetupJob, CumetalSetupStatus, CumetalSetupStep, CumetalSetupStepStatus, CumetalStatus } from '../../types/ipc';
import {
  CUMETAL_SETUP_STEP_ORDER,
  cumetalSetupManualCommands,
  cumetalSetupStepView,
  cumetalSetupToneClass,
  isSetupJobRunning,
  jobBelongsTo,
  type CumetalSetupStepView,
} from '../../lib/cumetalSetup';

// D58: guided setup. Detection stays read-only; a step runs only after an explicit button press and a
// dialog-plugin confirmation, and "installed" is shown only when the backend's re-probe says so (D22).
const POLL_MS = 1000;
const buttonClass =
  'px-3 py-1.5 rounded-md hover:brightness-95 disabled:opacity-50 disabled:cursor-not-allowed text-caption flex items-center gap-1 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary';
const primaryButton = `${buttonClass} bg-primary text-inverse`;
const secondaryButton = `${buttonClass} bg-surface text-ink`;

const StepIcon: React.FC<{ view: CumetalSetupStepView }> = ({ view }) => {
  const cls = `w-4 h-4 shrink-0 ${cumetalSetupToneClass[view]}`;
  if (view === 'done') return <CheckCircle2 className={cls} />;
  if (view === 'running') return <Loader2 className={`${cls} animate-spin`} />;
  if (view === 'failed' || view === 'attention' || view === 'manual') return <AlertTriangle className={cls} />;
  if (view === 'blocked') return <Lock className={cls} />;
  return <Circle className={cls} />;
};

const CopyBlock: React.FC<{ text: string }> = ({ text }) => {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch {
      setCopied(false);
    }
  };
  return (
    <div className="space-y-1">
      <pre className="rounded-md bg-surface p-2 text-caption text-inkMuted whitespace-pre-wrap break-all">{text}</pre>
      <button type="button" className={secondaryButton} onClick={() => void copy()}>
        <Clipboard className="w-3.5 h-3.5" />
        <span>{copied ? t('mlx.cumetalSetup.copied') : t('mlx.cumetalSetup.copy')}</span>
      </button>
    </div>
  );
};

const JobResult: React.FC<{ job: CumetalSetupJob; onCancel: () => void; cancelling: boolean }> = ({ job, onCancel, cancelling }) => {
  const { t } = useTranslation();
  const running = job.state === 'running';
  return (
    <div className="space-y-1">
      {running ? (
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-caption text-primary">
            {t('mlx.cumetalSetup.job.running')}
            {job.current_command && <code className="ml-1 break-all">{job.current_command}</code>}
          </span>
          <button type="button" className={secondaryButton} onClick={onCancel} disabled={cancelling}>
            <Square className="w-3.5 h-3.5" />
            <span>{t('mlx.cumetalSetup.cancel')}</span>
          </button>
        </div>
      ) : (
        <p className={`text-caption ${job.state === 'verified' ? 'text-success' : 'text-danger'}`}>
          {t(`mlx.cumetalSetup.job.${job.state}`)}
        </p>
      )}
      {!running && job.probe_detail && (
        <p className="break-all text-caption text-inkMuted">
          {t('mlx.cumetalSetup.job.probeDetail')}: {job.probe_detail}
        </p>
      )}
      {!running && job.exit_code !== null && (
        <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.job.exitCode', { code: job.exit_code })}</p>
      )}
      {!running && job.signal !== null && (
        <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.job.signal', { signal: job.signal })}</p>
      )}
      {job.error && <p className="break-all text-caption text-danger">{job.error}</p>}
      {job.lines.length > 0 && (
        <div className="space-y-1">
          <div className="text-caption text-inkFaint">
            {t('mlx.cumetalSetup.job.output', { count: job.lines.length })}
            {job.dropped_lines > 0 && ` · ${t('mlx.cumetalSetup.job.dropped', { count: job.dropped_lines })}`}
          </div>
          <pre className="max-h-48 overflow-y-auto rounded-md bg-surface p-2 text-caption text-inkMuted whitespace-pre-wrap break-all">
            {job.lines.join('\n')}
          </pre>
        </div>
      )}
    </div>
  );
};

export const CumetalSetupPanel: React.FC<{ onProbe: (status: CumetalStatus) => void }> = ({ onProbe }) => {
  const { t } = useTranslation();
  const [status, setStatus] = useState<CumetalSetupStatus | null>(null);
  const [job, setJob] = useState<CumetalSetupJob | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const mountedRef = useRef(true);
  const lastFinishedRef = useRef<number | null>(null);

  const applyStatus = useCallback(
    (next: CumetalSetupStatus) => {
      if (!mountedRef.current) return;
      setStatus(next);
      onProbe(next.probe);
    },
    [onProbe],
  );

  const refresh = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const [next, current] = await Promise.all([getCumetalSetupStatus(), getCumetalSetupJob()]);
      if (!mountedRef.current) return;
      applyStatus(next);
      setJob(current);
      if (current && current.state !== 'running') lastFinishedRef.current = current.id;
    } catch (err) {
      if (mountedRef.current) setError(String(err));
    } finally {
      if (mountedRef.current) setLoading(false);
    }
  }, [applyStatus]);

  useEffect(() => {
    mountedRef.current = true;
    void refresh();
    return () => {
      mountedRef.current = false;
    };
  }, [refresh]);

  // Poll only while a job runs; on completion take the backend's re-probe, never the exit code.
  const running = isSetupJobRunning(job);
  useEffect(() => {
    if (!running) return;
    const timer = window.setInterval(async () => {
      try {
        const current = await getCumetalSetupJob();
        if (!mountedRef.current) return;
        setJob(current);
        if (current && current.state !== 'running' && lastFinishedRef.current !== current.id) {
          lastFinishedRef.current = current.id;
          setCancelling(false);
          if (current.final_status) applyStatus(current.final_status);
        }
      } catch (err) {
        if (mountedRef.current) setError(String(err));
      }
    }, POLL_MS);
    return () => window.clearInterval(timer);
  }, [running, applyStatus]);

  const start = async (step: CumetalSetupStep) => {
    if (!status) return;
    const confirmed = await ask(
      t(`mlx.cumetalSetup.consent.${step}`, { command: cumetalSetupManualCommands(status, step) }),
      { title: t('mlx.cumetalSetup.consent.title'), kind: 'warning' },
    );
    if (!confirmed || !mountedRef.current) return;
    setError(null);
    try {
      setJob(await startCumetalSetupStep(step));
    } catch (err) {
      if (mountedRef.current) setError(String(err));
    }
  };

  const cancel = async () => {
    setCancelling(true);
    try {
      await cancelCumetalSetupJob();
    } catch (err) {
      if (mountedRef.current) {
        setError(String(err));
        setCancelling(false);
      }
    }
  };

  const open = async (fn: () => Promise<void>) => {
    setError(null);
    try {
      await fn();
    } catch (err) {
      if (mountedRef.current) setError(String(err));
    }
  };

  const renderActions = (step: CumetalSetupStepStatus, view: CumetalSetupStepView) => {
    if (!status || view === 'done' || view === 'blocked' || view === 'running') return null;
    if (step.step === 'xcode') {
      if (view === 'pending') {
        return (
          <>
            <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.xcode.storeNote')}</p>
            <button type="button" className={primaryButton} onClick={() => void open(openXcodeStorePage)}>
              <ExternalLink className="w-3.5 h-3.5" />
              <span>{t('mlx.cumetalSetup.xcode.openStore')}</span>
            </button>
          </>
        );
      }
      return (
        <>
          <p className="text-caption text-inkMuted">
            {status.first_launch.state === 'unknown'
              ? t('mlx.cumetalSetup.xcode.firstLaunchUnknown')
              : t('mlx.cumetalSetup.xcode.attentionNote')}
          </p>
          <button type="button" className={primaryButton} onClick={() => void open(openXcodeApp)}>
            <ExternalLink className="w-3.5 h-3.5" />
            <span>{t('mlx.cumetalSetup.xcode.openApp')}</span>
          </button>
        </>
      );
    }
    if (step.step === 'cumetal_cli' && view === 'attention') {
      // Homebrew strips DEVELOPER_DIR, so the brew step needs the system selection switched.
      // The app never runs sudo; the user copies and runs the command, then re-checks.
      return (
        <>
          <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.cli.selectionNote')}</p>
          <CopyBlock text={status.manual_commands.xcode_select.join('\n')} />
        </>
      );
    }
    if (step.step === 'cumetal_cli' && view === 'manual') {
      return (
        <>
          <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.cli.brewMissing')}</p>
          <button type="button" className={secondaryButton} onClick={() => void open(openHomebrewPage)}>
            <ExternalLink className="w-3.5 h-3.5" />
            <span>{t('mlx.cumetalSetup.cli.openBrew')}</span>
          </button>
          <CopyBlock text={status.manual_commands.homebrew.join('\n')} />
        </>
      );
    }
    const installable = step.step as CumetalSetupStep;
    return (
      <>
        <p className="text-caption text-inkMuted">{t(`mlx.cumetalSetup.note.${installable}`)}</p>
        <button type="button" className={primaryButton} onClick={() => void start(installable)} disabled={running}>
          <Play className="w-3.5 h-3.5" />
          <span>{t(`mlx.cumetalSetup.install.${installable}`)}</span>
        </button>
        {view === 'failed' && (
          <div className="space-y-1">
            <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.manualCommand')}</p>
            <CopyBlock text={cumetalSetupManualCommands(status, installable)} />
          </div>
        )}
      </>
    );
  };

  return (
    <div className="rounded-lg bg-surfaceRaised p-3 space-y-3 min-w-0">
      <div className="flex items-start justify-between gap-3">
        <div>
          <div className="text-bodyStrong text-ink">{t('mlx.cumetalSetup.title')}</div>
          <p className="text-caption text-inkMuted">{t('mlx.cumetalSetup.intro')}</p>
        </div>
        <button type="button" className={secondaryButton} onClick={() => void refresh()} disabled={loading || running}>
          <RefreshCw className={`w-3.5 h-3.5 ${loading ? 'animate-spin' : ''}`} />
          <span>{t('mlx.cumetalSetup.refresh')}</span>
        </button>
      </div>

      {error && (
        <div role="alert" className="flex items-start gap-1.5 text-caption text-danger">
          <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
          <span className="break-all">{error}</span>
        </div>
      )}

      {loading && status === null && (
        <div className="flex items-center gap-2 text-caption text-inkMuted">
          <Loader2 className="w-4 h-4 animate-spin text-primary" />
          <span>{t('mlx.cumetalSetup.loading')}</span>
        </div>
      )}

      {status?.xcode.developer_dir_override && (
        <p className="break-all text-caption text-inkMuted">
          {t('mlx.cumetalSetup.xcode.developerDir', { dir: status.xcode.developer_dir_override })}
        </p>
      )}

      {status && (
        <ol className="space-y-2">
          {CUMETAL_SETUP_STEP_ORDER.map((id, index) => {
            const step = status.steps.find((s) => s.step === id);
            if (!step) return null;
            const view = cumetalSetupStepView(step, job);
            return (
              <li key={id} className="rounded-md bg-surface p-3 space-y-2 min-w-0">
                <div className="flex flex-wrap items-center gap-2">
                  <StepIcon view={view} />
                  <span className="text-body text-ink">
                    {index + 1}. {t(`mlx.cumetalSetup.step.${id}`)}
                  </span>
                  <span className={`text-caption ${cumetalSetupToneClass[view]}`}>{t(`mlx.cumetalSetup.state.${view}`)}</span>
                </div>
                {step.detail && view !== 'blocked' && (
                  <code className="block break-all text-caption text-inkMuted">{step.detail}</code>
                )}
                {view === 'blocked' && <p className="text-caption text-inkFaint">{t('mlx.cumetalSetup.blockedNote')}</p>}
                {renderActions(step, view)}
                {jobBelongsTo(id, job) && <JobResult job={job} onCancel={() => void cancel()} cancelling={cancelling} />}
              </li>
            );
          })}
        </ol>
      )}
    </div>
  );
};
