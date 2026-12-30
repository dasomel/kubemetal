import type { ClusterStatus } from '../types/ipc';

/** #412: what the app's Colima VM is known to be. Not read yet, not readable and stopped are
 * three things (D63); only the last one is a reason to suggest starting it. #419: while a
 * start or stop runs, that is what the VM is doing, whatever `colima status` answers. */
export type ClusterView =
  'checking' | 'unread' | 'stopped' | 'running' | 'starting' | 'stopping' | 'changing';

/** `requested` is the start or stop this app has asked for and no read has seen end. */
export function clusterView(
  status: ClusterStatus | null, failed?: boolean, requested?: string | null,
): ClusterView {
  const change = status?.vm_change_running ?? requested;
  if (change) {
    return change === 'start_cluster' ? 'starting'
      : change === 'stop_cluster' ? 'stopping' : 'changing';
  }
  if (!status) return failed ? 'unread' : 'checking';
  if (status.status_probe_error) return 'unread';
  return status.is_running ? 'running' : 'stopped';
}

const CHANGE_KEYS: Partial<Record<ClusterView, string>> = {
  starting: 'cluster.changing.start_cluster',
  stopping: 'cluster.changing.stop_cluster',
  changing: 'cluster.changing.other',
};
/** The word for a start or stop under way; `null` when there is none. */
export const changeKey = (view: ClusterView) => CHANGE_KEYS[view] ?? null;

/** #419: the stack of the app's own Colima, for every screen. */
export type StackView =
  Exclude<ClusterView, 'running'> | 'noK3s' | 'notDeployed' | 'rollingOut' | 'notReady' | 'ready';

/** `outdated`: what was read is of the target saved before (D26). */
export function stackView(
  view: ClusterView, status: ClusterStatus | null, outdated?: boolean,
): StackView {
  if (view !== 'running') return view;
  if (!status || outdated) return 'checking';
  if (status.stack_probe_error) return 'unread';
  // Without K3s the deployments were not queried: that says nothing about what is deployed.
  if (!status.kubernetes_active) return 'noK3s';
  if (status.mlflow_ready && status.seaweedfs_ready && status.artifact_store_wired) return 'ready';
  // As `health_classification.rs`: a service that is down and not progressing makes it no
  // rollout, whatever the other one does.
  const progressing = status.mlflow_progressing || status.seaweedfs_progressing;
  const unready = (status.mlflow_ready || status.mlflow_progressing)
    && (status.seaweedfs_ready || status.seaweedfs_progressing);
  if (progressing && unready) return 'rollingOut';
  return status.stack_provisioned ? 'notReady' : 'notDeployed';
}

/** The word for MLflow or SeaweedFS, the same on the dashboard and in the pipeline. */
export function serviceKey(stack: StackView, ready?: boolean, progressing?: boolean): string {
  if (stack === 'checking') return 'cluster.checking';
  if (stack === 'unread') return 'provision.stackUnknown';
  if (stack === 'stopped') return 'cluster.stopped';
  if (stack === 'noK3s') return 'stack.noK3s';
  if (stack === 'starting' || stack === 'stopping' || stack === 'changing') {
    return CHANGE_KEYS[stack]!;
  }
  if (ready) return 'stack.ready';
  if (progressing) return 'stack.rollingOut';
  return stack === 'notDeployed' ? 'stack.notDeployed' : 'stack.notReady';
}

/** Whether the VM and the stack as a whole were read, so that a part can be called ready. */
export const stackKnown = (stack: StackView) =>
  stack === 'notDeployed' || stack === 'rollingOut' || stack === 'notReady' || stack === 'ready';
