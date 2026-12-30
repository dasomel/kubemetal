import { useSyncExternalStore } from 'react';

interface ReadState<T> {
  data: T;
  loaded: boolean;
  loading: boolean;
  error: string | null;
}

/** What was read no longer holds (`changed`), or must not even be shown until the next answer
 * (`forget`). */
export type Change = 'changed' | 'forget';

/** A read without an answer for this long has failed (#412): it would hold every later poll
 * and request back. Above what the backend limits of one command add up to; about 90 s for
 * the longest, the Prefect status. */
const READ_LIMIT_MS = 180_000;

function within<T>(read: () => Promise<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`no answer within ${READ_LIMIT_MS / 1000} s`)), READ_LIMIT_MS);
    void read().then(resolve, reject).finally(() => clearTimeout(timer));
  });
}

/** #419: a value set by one view and followed by all of them. */
export function sharedValue<T>(initial: T) {
  let value = initial;
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => { listeners.delete(listener); };
  };
  const get = () => value;
  const set = (next: T) => {
    value = next;
    listeners.forEach((listener) => listener());
  };
  const useValue = () => useSyncExternalStore(subscribe, get, get);
  return { get, set, useValue };
}

/** #394: one answer of a backend read for every view that shows it, kept while none is mounted.
 * A failed read keeps nothing: an old answer can hold another target's credentials. Requests
 * during a read queue one more after it; a change does not wait, and drops the running one.
 * With `pollMs` it is also read while a view is mounted and the window is visible, and a poll
 * never joins a read that is still running (#412). */
export function sharedRead<T>(read: () => Promise<T>, empty: T, pollMs?: number) {
  let state: ReadState<T> = { data: empty, loaded: false, loading: false, error: null };
  let job: { started: boolean; again: boolean; done: Promise<void> } | null = null;
  const listeners = new Set<() => void>();
  const publish = (next: Partial<ReadState<T>>) => {
    state = { ...state, ...next };
    listeners.forEach((listener) => listener());
  };
  const begin = () => {
    const mine = { started: false, again: false, done: Promise.resolve() };
    job = mine;
    publish({ loading: true });
    // Requests of the same tick share this read.
    mine.done = Promise.resolve().then(async () => {
      mine.started = true;
      let answer: Pick<ReadState<T>, 'data' | 'error'>;
      try {
        answer = { data: await within(read), error: null };
      } catch (err) {
        console.error(err);
        answer = { data: empty, error: String(err) };
      }
      // #419: who waits for a dropped read gets the one that dropped it.
      if (job !== mine) return job?.done;
      job = null;
      publish({ ...answer, loaded: true, loading: false });
      if (mine.again) await begin();
    });
    return mine.done;
  };
  const refresh = (change?: Change) => {
    if (change === 'forget') publish({ data: empty, loaded: false, error: null });
    if (job && !job.started) return job.done;
    if (job && !change) {
      job.again = true;
      return job.done;
    }
    return begin();
  };
  const tick = () => {
    if (!job && globalThis.document?.visibilityState !== 'hidden') void begin();
  };
  let timer: ReturnType<typeof setInterval> | null = null;
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    if (pollMs && timer === null) {
      timer = setInterval(tick, pollMs);
      globalThis.document?.addEventListener('visibilitychange', tick);
      tick();
    }
    return () => {
      listeners.delete(listener);
      if (listeners.size === 0 && timer !== null) {
        clearInterval(timer);
        timer = null;
        globalThis.document?.removeEventListener('visibilitychange', tick);
      }
    };
  };
  const snapshot = () => state;
  const useRead = () => useSyncExternalStore(subscribe, snapshot, snapshot);
  return { refresh, tick, useRead };
}
