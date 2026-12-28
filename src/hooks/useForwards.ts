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
  void shared.refresh('forget');
  void refreshServiceAccess('forget');
};

/** Where each forwarded service leads (#387), one copy for all views (#394). */
export function useForwards() {
  const { data, loaded, error } = shared.useRead();
  const refresh = useCallback(() => shared.refresh(), []);

  useEffect(() => {
    void shared.refresh();
    // Forwards judged against the previous target say nothing about the saved one.
    return onDeployTargetSaved(() => void shared.refresh('forget'));
  }, []);

  return { forwards: data, loaded, failed: error !== null, refresh };
}
