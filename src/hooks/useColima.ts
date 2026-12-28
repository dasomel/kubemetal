import { useState, useEffect, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message } from '../lib/dialog';
import type { ClusterStatus, OperationSummary } from '../types/ipc';
import { useTranslation } from '../i18n/i18nContext';
import { latestOnly } from '../lib/latestOnly';
import { forwardsChanged } from './useForwards';
import { errorText, isKubectlTimeout } from '../lib/forwardRefusal';

/** `report` is told why a deploy failed, and `null` when one starts or succeeds (#403). */
export function useColima(report?: (error: string | null) => void) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<ClusterStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [startRead] = useState(() => latestOnly());
  const [actionMessage, setActionMessage] = useState<string | null>(null);

  const fetchStatus = useCallback(async () => {
    const isLatest = startRead();
    try {
      const res = await invoke<ClusterStatus>('get_cluster_status');
      if (isLatest()) setStatus(res);
    } catch (err) {
      console.error(t('cluster.err.statusLoad'), err);
    }
  }, [startRead, t]);

  const startCluster = useCallback(async (cpu: number, memory: number) => {
    setLoading(true);
    setActionMessage(t('cluster.toast.starting'));
    try {
      const res = await invoke<string>('start_cluster', { cpu, memory });
      await message(res || t('cluster.toast.started'), { title: 'KubeMetal', kind: 'info' });
      await fetchStatus();
    } catch (err) {
      await message(t('cluster.toast.startFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setLoading(false);
      setActionMessage(null);
    }
  }, [fetchStatus, t]);

  const stopCluster = useCallback(async () => {
    setLoading(true);
    setActionMessage(t('cluster.toast.stopping'));
    try {
      const res = await invoke<string>('stop_cluster');
      await message(res || t('cluster.toast.stopped'), { title: 'KubeMetal', kind: 'info' });
      await fetchStatus();
    } catch (err) {
      await message(t('cluster.toast.stopFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setLoading(false);
      setActionMessage(null);
    }
  }, [fetchStatus, t]);

  const provisionStack = useCallback(async (confirmed: OperationSummary) => {
    setLoading(true);
    setActionMessage(t('cluster.toast.provisioning'));
    report?.(null);
    try {
      const res = await invoke<string>('provision_mlops_stack', {
        expectedTarget: {
          context: confirmed.context,
          namespace: confirmed.namespace,
          operation_id: confirmed.operation_id,
        },
      });
      report?.(null);
      await message(res || t('cluster.toast.provisioned'), { title: 'KubeMetal', kind: 'info' });
      await fetchStatus();
    } catch (err) {
      // #403: a cut apply is neither success nor failure; show what is there now.
      if (isKubectlTimeout(err)) void fetchStatus();
      const cut = isKubectlTimeout(err);
      const text = cut ? errorText(err, t) : t('cluster.toast.provisionFailed', { error: errorText(err, t) });
      // The dialog is cut to a few lines; the panel keeps all of it.
      report?.(text);
      await message(text, { title: 'KubeMetal', kind: cut ? 'warning' : 'error' });
    } finally {
      setLoading(false);
      setActionMessage(null);
    }
  }, [fetchStatus, report, t]);

  const startPortForward = useCallback(async () => {
    try {
      // #394: read again as soon as the command settles, whatever happens to the dialog.
      const res = await invoke<string>('start_port_forward').finally(forwardsChanged);
      await message(res || t('cluster.toast.forwardStarted'), { title: 'KubeMetal', kind: 'info' });
      await fetchStatus();
    } catch (err) {
      await message(t('cluster.toast.forwardStartFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    }
  }, [fetchStatus, t]);

  const stopPortForward = useCallback(async () => {
    try {
      // #394: read again as soon as the command settles, whatever happens to the dialog.
      const res = await invoke<string>('stop_port_forward').finally(forwardsChanged);
      await message(res || t('cluster.toast.forwardStopped'), { title: 'KubeMetal', kind: 'info' });
      await fetchStatus();
    } catch (err) {
      await message(t('cluster.toast.forwardStopFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    }
  }, [fetchStatus, t]);

  useEffect(() => {
    fetchStatus();
    const interval = setInterval(fetchStatus, 5000);
    return () => clearInterval(interval);
  }, [fetchStatus]);

  return {
    status,
    loading,
    actionMessage,
    startCluster,
    stopCluster,
    provisionStack,
    startPortForward,
    stopPortForward,
    refresh: fetchStatus,
  };
}
