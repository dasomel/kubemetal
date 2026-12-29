import { useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message } from '../lib/dialog';
import type { ClusterStatus, OperationSummary } from '../types/ipc';
import { useTranslation } from '../i18n/i18nContext';
import { sharedRead, sharedValue } from '../lib/sharedRead';
import { onDeployTargetSaved } from './useDeployTarget';
import { forwardsChanged } from './useForwards';
import { errorText, isColimaBusy, isKubectlTimeout } from '../lib/forwardRefusal';

// #412: one read and one poll for every view. A failed read keeps nothing.
const shared = sharedRead<ClusterStatus | null>(
  () => invoke<ClusterStatus>('get_cluster_status'), null, 5000);
/** Call when a command that changes the cluster settles: a read that runs is dropped. Resolves
 * once a read begun since then has answered. */
const clusterChanged = () => shared.refresh('changed');

// #419: the command under way, for every view and across tab changes.
type Command = 'start_cluster' | 'stop_cluster' | 'provision_mlops_stack';
const command = sharedValue<Command | null>(null);
const COMMAND_TEXT: Record<Command, string> = {
  start_cluster: 'cluster.toast.starting',
  stop_cluster: 'cluster.toast.stopping',
  provision_mlops_stack: 'cluster.toast.provisioning',
};
// The namespace read in Colima can come from the saved target; the VM state does not. #419:
// until the new read, the stack that is shown is the previous target's.
const stackOutdated = sharedValue(0);
onDeployTargetSaved(() => {
  stackOutdated.set(stackOutdated.get() + 1);
  void clusterChanged().finally(() => stackOutdated.set(stackOutdated.get() - 1));
});
// #419: a start or stop is over when a read begun after it has answered; until then the state
// read before it would be shown.
const vmCommandSettled = () => void clusterChanged().finally(() => command.set(null));

/** `report` is told why a deploy failed, and `null` when one starts or succeeds (#403). */
export function useColima(report?: (error: string | null) => void) {
  const { t } = useTranslation();
  const { data: status, error } = shared.useRead();
  const pending = command.useValue();
  const requested = pending === 'start_cluster' || pending === 'stop_cluster' ? pending : null;
  const refresh = useCallback(() => shared.refresh(), []);

  // #412: a start or stop without an answer is still running, which is no failure.
  const reportVmChange = useCallback((err: unknown, failedKey: string) => {
    const running = isKubectlTimeout(err) || isColimaBusy(err);
    const text = errorText(err, t);
    return message(running ? text : t(failedKey, { error: text }),
      { title: 'KubeMetal', kind: running ? 'warning' : 'error' });
  }, [t]);

  const startCluster = useCallback(async (cpu: number, memory: number) => {
    command.set('start_cluster');
    try {
      await invoke<void>('start_cluster', { cpu, memory }).finally(vmCommandSettled);
      await message(t('cluster.toast.started'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await reportVmChange(err, 'cluster.toast.startFailed');
    }
  }, [reportVmChange, t]);

  const stopCluster = useCallback(async () => {
    command.set('stop_cluster');
    try {
      await invoke<void>('stop_cluster').finally(vmCommandSettled);
      await message(t('cluster.toast.stopped'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await reportVmChange(err, 'cluster.toast.stopFailed');
    }
  }, [reportVmChange, t]);

  const provisionStack = useCallback(async (confirmed: OperationSummary) => {
    command.set('provision_mlops_stack');
    report?.(null);
    try {
      const res = await invoke<string>('provision_mlops_stack', {
        expectedTarget: {
          context: confirmed.context,
          namespace: confirmed.namespace,
          operation_id: confirmed.operation_id,
        },
      // #403: after a cut apply too, what is there now is what gets shown.
      }).finally(clusterChanged);
      report?.(null);
      await message(res || t('cluster.toast.provisioned'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      // #403: a cut apply is neither success nor failure.
      const cut = isKubectlTimeout(err);
      // #412: by now another target may be selected, so the one this ran against is named.
      const { context, namespace } = confirmed;
      const text = cut ? errorText(err, t)
        : t('cluster.toast.provisionFailed', { context, namespace, error: errorText(err, t) });
      // The dialog is cut to a few lines; the panel keeps all of it.
      report?.(text);
      await message(text, { title: 'KubeMetal', kind: cut ? 'warning' : 'error' });
    } finally {
      command.set(null);
    }
  }, [report, t]);

  const startPortForward = useCallback(async () => {
    try {
      // #394: read again as soon as the command settles, whatever happens to the dialog.
      const res = await invoke<string>('start_port_forward').finally(forwardsChanged).finally(clusterChanged);
      await message(res || t('cluster.toast.forwardStarted'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await message(t('cluster.toast.forwardStartFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    }
  }, [t]);

  const stopPortForward = useCallback(async () => {
    try {
      // #394: read again as soon as the command settles, whatever happens to the dialog.
      const res = await invoke<string>('stop_port_forward').finally(forwardsChanged).finally(clusterChanged);
      await message(res || t('cluster.toast.forwardStopped'), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await message(t('cluster.toast.forwardStopFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    }
  }, [t]);

  return {
    status,
    failed: error !== null,
    error,
    loading: pending !== null,
    actionMessage: pending && t(COMMAND_TEXT[pending]),
    requested,
    stackOutdated: stackOutdated.useValue() > 0,
    startCluster,
    stopCluster,
    provisionStack,
    startPortForward,
    stopPortForward,
    refresh,
  };
}
