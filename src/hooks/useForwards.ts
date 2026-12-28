import { useCallback, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { ForwardStatus } from '../types/ipc';
import { sharedRead } from '../lib/sharedRead';
import { onDeployTargetSaved } from './useDeployTarget';
import { refreshServiceAccess } from './useServiceAccess';

const NONE: ForwardStatus[] = [];
const shared = sharedRead(() => invoke<ForwardStatus[]>('get_forwards'), NONE);

/** Call after starting or stopping forwards: every view shows what is read here. */
export const forwardsChanged = () => {
  void shared.refresh();
  void refreshServiceAccess();
};

/** Where each forwarded service leads (#387), one copy for all views (#394). */
export function useForwards() {
  const { data, loaded, error } = shared.useRead();
  const refresh = useCallback(() => shared.refresh(), []);

  useEffect(() => {
    void shared.refresh();
    // Forwards judged against the previous target say nothing about the saved one.
    return onDeployTargetSaved(() => void shared.refresh(true));
  }, []);

  const failed = error !== null;
  // Nothing is known after a failed read, and no link is offered on a stale answer.
  return { forwards: failed ? NONE : data, loaded, failed, refresh };
}
