import { useSyncExternalStore } from 'react';

interface ReadState<T> {
  data: T;
  loaded: boolean;
  loading: boolean;
  error: string | null;
}

/** #394: one answer of a backend read for every view that shows it, kept while none is mounted.
 * Reads asked for in the same tick run once, and only the newest one is published. */
export function sharedRead<T>(read: () => Promise<T>, empty: T) {
  let state: ReadState<T> = { data: empty, loaded: false, loading: false, error: null };
  let latest = 0;
  let queued: Promise<void> | null = null;
  const listeners = new Set<() => void>();
  const publish = (next: Partial<ReadState<T>>) => {
    state = { ...state, ...next };
    listeners.forEach((listener) => listener());
  };
  const run = async (mine: number) => {
    queued = null;
    try {
      const data = await read();
      if (mine === latest) publish({ data, loaded: true, loading: false, error: null });
    } catch (err) {
      console.error(err);
      if (mine === latest) publish({ loaded: true, loading: false, error: String(err) });
    }
  };
  /** `forget`: what was read no longer applies, so nothing is known until the answer. */
  const refresh = (forget = false) => {
    if (forget) publish({ data: empty, loaded: false, error: null });
    if (!queued) {
      const mine = ++latest;
      publish({ loading: true });
      queued = Promise.resolve().then(() => run(mine));
    }
    return queued;
  };
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
  const snapshot = () => state;
  const useRead = () => useSyncExternalStore(subscribe, snapshot, snapshot);
  return { refresh, useRead };
}
