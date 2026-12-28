import type { ClusterStatus } from '../types/ipc';

/** #412: what the app's Colima VM is known to be. Not read yet, not readable and stopped are
 * three things (D63); only the last one is a reason to suggest starting it. */
export type ClusterView = 'checking' | 'unread' | 'stopped' | 'running';

export function clusterView(status: ClusterStatus | null, failed?: boolean): ClusterView {
  if (!status) return failed ? 'unread' : 'checking';
  if (status.status_probe_error) return 'unread';
  return status.is_running ? 'running' : 'stopped';
}
