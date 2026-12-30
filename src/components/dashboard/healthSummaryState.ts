import { invoke } from '@tauri-apps/api/core';
import type { HealthState, SystemHealthSummary } from '../../types/ipc';

export interface HealthStateVisuals {
  dotClass: string;
  badgeClass: string;
  causeClass: string;
}

// D63: maps each of the 6 structured states exclusively to DESIGN.md color tokens.
// Stale snapshots after a failed refresh always collapse to muted `unknown` tokens (D22).
const HEALTH_STATE_VISUALS: Record<HealthState, HealthStateVisuals> = {
  ready: {
    dotClass: 'bg-success',
    badgeClass: 'bg-success/10 text-success',
    causeClass: 'text-inkMuted',
  },
  pending: {
    dotClass: 'bg-primary',
    badgeClass: 'bg-primary/10 text-primary',
    causeClass: 'text-primary',
  },
  warning: {
    dotClass: 'bg-warning',
    badgeClass: 'bg-warning/10 text-warning',
    causeClass: 'text-warning',
  },
  failed: {
    dotClass: 'bg-danger',
    badgeClass: 'bg-danger/10 text-danger',
    causeClass: 'text-danger',
  },
  stopped: {
    dotClass: 'bg-inkFaint',
    badgeClass: 'bg-inkFaint/10 text-inkMuted',
    causeClass: 'text-inkMuted',
  },
  unknown: {
    dotClass: 'bg-inkFaint',
    badgeClass: 'bg-inkFaint/10 text-inkFaint',
    causeClass: 'text-inkFaint',
  },
};

export function getHealthStateVisuals(status: HealthState, stale = false): HealthStateVisuals {
  return stale ? HEALTH_STATE_VISUALS.unknown : HEALTH_STATE_VISUALS[status];
}

export interface HealthSummaryState {
  summary: SystemHealthSummary | null;
  error: string | null;
  fetchedAt: string | null;
  loading: boolean;
  stale: boolean;
  /** The deploy target was saved after this summary was requested (#379). */
  outdated: boolean;
}

export interface HealthSummarySource {
  fetchSummary: () => Promise<SystemHealthSummary>;
  now?: () => Date;
}

export const initialHealthSummaryState: HealthSummaryState = {
  summary: null,
  error: null,
  fetchedAt: null,
  loading: false,
  stale: false,
  outdated: false,
};

export const defaultHealthSummarySource: HealthSummarySource = {
  fetchSummary: () => invoke<SystemHealthSummary>('get_system_health_summary'),
};

// D22 (#17): retain previous summary snapshot and fetchedAt timestamp on refresh failure.
// A saved deploy target makes the snapshot stale at once (#379): it judged the old target.
// Only a successful response restores current verdicts and success colors, never a retry itself.
// Requests are serialized/fenced by requestId, and disposal fences late responses or unmounts.
export function createHealthSummaryController(
  source: HealthSummarySource,
  publish: (state: HealthSummaryState) => void,
  initialState: Partial<HealthSummaryState> = {},
) {
  let requestId = 0;
  let disposed = false;
  let state: HealthSummaryState = {
    ...initialHealthSummaryState,
    ...initialState,
  };

  const update = (patch: Partial<HealthSummaryState>) => {
    if (disposed) return;
    const nextError = patch.error !== undefined ? patch.error : state.error;
    const nextSummary = patch.summary !== undefined ? patch.summary : state.summary;
    const nextOutdated = patch.outdated ?? state.outdated;
    state = {
      ...state,
      ...patch,
      stale: (nextError !== null || nextOutdated) && nextSummary !== null,
    };
    publish(state);
  };

  // #419: whether a read runs, and whether the cluster changed since it was asked.
  let reading = false;
  let behind = false;

  const fetch = async (): Promise<void> => {
    const currentId = ++requestId;
    reading = true;
    behind = false;
    update({ loading: true });
    try {
      const response = await source.fetchSummary();
      if (disposed || currentId !== requestId) return;
      const time = (source.now ? source.now() : new Date()).toISOString();
      reading = false;
      // A change during the read: the answer is shown, as old, and one more read follows.
      const again = behind;
      update({
        summary: response,
        error: null,
        fetchedAt: time,
        loading: false,
        outdated: again,
      });
      if (again) await fetch();
    } catch (err) {
      if (disposed || currentId !== requestId) return;
      reading = false;
      const again = behind;
      update({
        error: String(err),
        loading: false,
      });
      if (again) await fetch();
    }
  };

  const targetSaved = () => {
    update({ outdated: true });
    return fetch();
  };

  // #419: the cluster as the other screens read it. A summary taken before a change of it, or
  // during one, is read again. `null`: not known; 'changing': a start or stop runs.
  let seen: string | null = null;
  const observe = (cluster: string | null) => {
    if (cluster === null) return undefined;
    const before = seen;
    seen = cluster;
    if (cluster === 'changing' || before === null || before === cluster) return undefined;
    update({ outdated: true });
    // One read at a time and at most one behind it: states can change faster than it answers.
    if (reading) {
      behind = true;
      return undefined;
    }
    return fetch();
  };

  const dispose = () => {
    disposed = true;
    requestId += 1;
  };

  return {
    fetch,
    targetSaved,
    observe,
    dispose,
    getState: () => state,
  };
}
