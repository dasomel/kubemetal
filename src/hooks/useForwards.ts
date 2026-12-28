import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { ForwardStatus } from '../types/ipc';
import { onDeployTargetSaved } from './useDeployTarget';

const listeners = new Set<() => void>();
/** Call after starting or stopping forwards: each view holds its own copy. */
export const forwardsChanged = () => listeners.forEach((listener) => listener());

/** Where each forwarded service leads (#387). Read again on a saved target and on changes. */
export function useForwards() {
  const [forwards, setForwards] = useState<ForwardStatus[]>([]);

  const refresh = useCallback(async () => {
    try {
      setForwards(await invoke<ForwardStatus[]>('get_forwards'));
    } catch (err) {
      // Nothing is known then, and no link is offered on a stale answer.
      console.error(err);
      setForwards([]);
    }
  }, []);

  useEffect(() => {
    const read = () => void refresh();
    read();
    listeners.add(read);
    const unsubscribe = onDeployTargetSaved(read);
    return () => {
      listeners.delete(read);
      unsubscribe();
    };
  }, [refresh]);

  return { forwards, refresh };
}
