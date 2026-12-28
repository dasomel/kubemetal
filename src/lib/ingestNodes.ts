import type { BackendDagNodeState } from '../types/ipc';

/** The backend node id to show once a run has ended: a backup that failed or was refused does
 * not fail the run, so nothing else would point at it. */
export const nodeToOpen = (nodes: BackendDagNodeState[]) =>
  nodes.find((node) => node.node_id === 'dvc_backup' && node.status === 'failed')?.node_id;
