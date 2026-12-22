import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { AlertTriangle, Square } from 'lucide-react';
import { confirm } from '../../lib/dialog';
import { useTranslation } from '../../i18n/i18nContext';
import type { ServingWatchdogStatus } from '../../types/ipc';

export interface ServingWatchdogSource {
  load: () => Promise<ServingWatchdogStatus>;
  subscribe: (receive: (status: ServingWatchdogStatus) => void) => Promise<() => void>;
}

// D62 / D22: subscribe before snapshot so transitions cannot be missed between load and listen;
// a live event received while the initial snapshot is still in flight wins over the older load.
export function observeServingWatchdog(
  source: ServingWatchdogSource,
  publish: (status: ServingWatchdogStatus | null) => void,
  onError?: (error: unknown) => void,
): () => void {
  let disposed = false;
  let unlisten: (() => void) | undefined;
  let receivedLive = false;

  void (async () => {
    try {
      const stop = await source.subscribe((status) => {
        if (disposed) return;
        receivedLive = true;
        publish(status);
      });
      if (disposed) {
        stop();
        return;
      }
      unlisten = stop;
    } catch (error) {
      if (!disposed) onError?.(error);
    }

    if (disposed) return;
    try {
      const snapshot = await source.load();
      if (!disposed && !receivedLive) {
        publish(snapshot);
      }
    } catch (error) {
      if (!disposed) onError?.(error);
    }
  })();

  return () => {
    disposed = true;
    unlisten?.();
  };
}

const tauriWatchdogSource: ServingWatchdogSource = {
  load: () => invoke<ServingWatchdogStatus>('get_serving_watchdog_status'),
  subscribe: (receive) =>
    listen<ServingWatchdogStatus>('mlx-serving-watchdog', (event) => receive(event.payload)),
};

export interface MlxServingWatchdogNoticeViewProps {
  status: ServingWatchdogStatus | null;
  servingPid?: number | null;
  stopping?: boolean;
  onStopServing?: () => Promise<void> | void;
}

export const MlxServingWatchdogNoticeView: React.FC<MlxServingWatchdogNoticeViewProps> = ({
  status,
  servingPid,
  stopping = false,
  onStopServing,
}) => {
  const { t } = useTranslation();
  const stopInFlightRef = useRef(false);

  if (!status || status.state !== 'unresponsive' || status.pid === null) {
    return null;
  }
  if (servingPid === null || (servingPid !== undefined && status.pid !== servingPid)) {
    return null;
  }

  const pid = status.pid;
  const portLabel = status.port !== null ? String(status.port) : '-';

  const handleStopClick = async () => {
    if (!onStopServing || stopping || stopInFlightRef.current) return;
    stopInFlightRef.current = true;
    try {
      const approved = await confirm(
        t('mlx.watchdog.confirmStopMsg', {
          pid,
          port: portLabel,
          count: status.consecutive_failures,
        }),
        {
          title: t('mlx.watchdog.confirmStopTitle'),
          kind: 'warning',
          okLabel: t('mlx.watchdog.stopBtn'),
          cancelLabel: t('common.cancel'),
        },
      );
      if (!approved) return;
      await onStopServing();
    } catch (err) {
      console.error(err);
    } finally {
      stopInFlightRef.current = false;
    }
  };

  return (
    <div
      role="alert"
      data-serving-watchdog="unresponsive"
      className="animate-card-in rounded-xl bg-surface p-4 shadow-panel space-y-2"
    >
      <div className="flex items-start gap-2 text-bodyStrong text-warning">
        <AlertTriangle className="w-4 h-4 mt-0.5 shrink-0" />
        <span>
          {t('mlx.watchdog.unresponsiveHeadline', {
            pid: status.pid,
            port: portLabel,
            count: status.consecutive_failures,
          })}
        </span>
      </div>
      <p className="text-caption text-ink">
        {t('mlx.watchdog.unresponsiveDetail')}
      </p>
      <p className="text-caption text-inkMuted">
        {t('mlx.watchdog.recoveryGuide')}
      </p>
      {(status.last_checked_at || status.last_ok_at) && (
        <div className="flex flex-wrap gap-x-4 gap-y-1 text-caption text-inkMuted font-mono">
          {status.last_checked_at && (
            <span>{t('mlx.watchdog.lastChecked', { time: status.last_checked_at })}</span>
          )}
          {status.last_ok_at && (
            <span>{t('mlx.watchdog.lastOk', { time: status.last_ok_at })}</span>
          )}
        </div>
      )}
      {onStopServing && (
        <div className="pt-1">
          <button
            type="button"
            disabled={stopping}
            onClick={handleStopClick}
            className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md bg-dangerStrong text-inverse text-caption font-semibold hover:brightness-95 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
          >
            <Square className="w-3.5 h-3.5" />
            <span>{stopping ? t('mlx.watchdog.stoppingBtn') : t('mlx.watchdog.stopBtn')}</span>
          </button>
        </div>
      )}
    </div>
  );
};

export interface MlxServingWatchdogNoticeProps {
  servingPid?: number | null;
  stopping: boolean;
  onStopServing: () => Promise<void> | void;
}

export const MlxServingWatchdogNotice: React.FC<MlxServingWatchdogNoticeProps> = ({
  servingPid,
  stopping,
  onStopServing,
}) => {
  const [status, setStatus] = useState<ServingWatchdogStatus | null>(null);

  useEffect(() => {
    return observeServingWatchdog(tauriWatchdogSource, setStatus, (error) => {
      console.error('mlx serving watchdog status', error);
    });
  }, [servingPid]);

  return (
    <MlxServingWatchdogNoticeView
      status={status}
      servingPid={servingPid}
      stopping={stopping}
      onStopServing={onStopServing}
    />
  );
};
