import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { StaleForward } from '../types/ipc';
import { onDeployTargetSaved } from './useDeployTarget';

/** Forwards still going elsewhere than the saved deploy target (#387). Read again on save. */
export function useStaleForwards() {
  const [stale, setStale] = useState<StaleForward[]>([]);

  const refresh = useCallback(async () => {
    try {
      setStale(await invoke<StaleForward[]>('get_stale_forwards'));
    } catch (err) {
      // Keeps the last answer: an empty list would claim that nothing is stale.
      console.error(err);
    }
  }, []);

  useEffect(() => {
    void refresh();
    return onDeployTargetSaved(() => void refresh());
  }, [refresh]);

  return { stale, refresh };
}
