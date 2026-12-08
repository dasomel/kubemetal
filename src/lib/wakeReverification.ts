// #13: one wake listener and one reverification poll for the whole window, however many
// components call useMlx(). The backend emits `mlx-lifecycle-wake` after a detected sleep and
// marks active slots unverified; only a get_mlx_status call runs the actual re-check, so this
// keeps calling it until (a) one call after the wake has succeeded and (b) neither flag is set.
// Results fan out to every subscriber. Kept free of Tauri imports so tests can drive it.

export interface ReverificationFlags {
  training_needs_reverification: boolean;
  serving_needs_reverification: boolean;
}

export interface WakeReverificationDeps<S extends ReverificationFlags> {
  /** Starts listening for the wake event; resolves to the unlisten function. */
  listenWake: (onWake: () => void) => Promise<() => void>;
  fetchStatus: () => Promise<S>;
  intervalMs: number;
  setInterval: (fn: () => void, ms: number) => unknown;
  clearInterval: (handle: unknown) => void;
  onError?: (error: unknown) => void;
}

export interface WakeReverificationController<S extends ReverificationFlags> {
  /** Ref-counted: the first subscriber starts the listener, the last one stops it and the poll. */
  subscribe: (listener: (status: S) => void) => () => void;
  /** Call before fetching elsewhere; pass the token to report(). */
  beginFetch: () => number;
  /** Feed a status fetched elsewhere, so flags seen by any caller start or stop the poll. A
   * result whose fetch began before the latest wake may raise the flags but never clear them. */
  report: (status: S, token: number) => void;
  /** Test/diagnostic view of the controller's own state. */
  inspect: () => { subscribers: number; listening: boolean; polling: boolean; wakePending: boolean };
}

export function createWakeReverificationController<S extends ReverificationFlags>(
  deps: WakeReverificationDeps<S>,
): WakeReverificationController<S> {
  const listeners = new Set<(status: S) => void>();
  let unlisten: (() => void) | undefined;
  let listening = false;
  // Bumped on every start/stop, so a listen() that resolves after the last unsubscribe is undone.
  let generation = 0;
  let timer: unknown;
  // A wake was seen and no get_mlx_status has succeeded since — retried on the poll cadence (D22:
  // a failed fetch must not look like "nothing to re-check").
  let wakePending = false;
  let flagsPending = false;
  let inFlight = false;
  // Counts wakes. A fetch records it at start; a result from before the latest wake may predate
  // the backend setting the flags, so it cannot clear anything (lost-wake race).
  let wakeSeq = 0;
  let recheck = false;

  const syncTimer = () => {
    const want = listeners.size > 0 && (wakePending || flagsPending);
    if (want && timer === undefined) {
      timer = deps.setInterval(() => { void check(); }, deps.intervalMs);
    } else if (!want && timer !== undefined) {
      deps.clearInterval(timer);
      timer = undefined;
    }
  };

  const apply = (status: S, startedSeq: number) => {
    const raised = status.training_needs_reverification || status.serving_needs_reverification;
    if (startedSeq === wakeSeq) flagsPending = raised;
    else if (raised) flagsPending = true;
  };

  async function check() {
    if (listeners.size === 0) return;
    if (inFlight) {
      recheck = true;
      return;
    }
    inFlight = true;
    const startedSeq = wakeSeq;
    try {
      const status = await deps.fetchStatus();
      if (startedSeq === wakeSeq) wakePending = false;
      apply(status, startedSeq);
      for (const listener of listeners) listener(status);
    } catch (error) {
      deps.onError?.(error);
    } finally {
      inFlight = false;
      syncTimer();
      if (recheck) {
        recheck = false;
        void check();
      }
    }
  }

  const start = () => {
    const mine = ++generation;
    listening = true;
    deps.listenWake(() => {
      if (generation !== mine) return;
      wakeSeq++;
      wakePending = true;
      syncTimer();
      void check();
    }).then((stop) => {
      if (generation !== mine) stop();
      else unlisten = stop;
    }).catch((error: unknown) => {
      if (generation === mine) listening = false;
      deps.onError?.(error);
    });
  };

  const stop = () => {
    generation++;
    listening = false;
    unlisten?.();
    unlisten = undefined;
    syncTimer();
  };

  return {
    subscribe(listener) {
      listeners.add(listener);
      if (listeners.size === 1) start();
      syncTimer();
      return () => {
        if (!listeners.delete(listener)) return;
        if (listeners.size === 0) stop();
      };
    },
    beginFetch: () => wakeSeq,
    report(status, token) {
      apply(status, token);
      syncTimer();
    },
    inspect: () => ({ subscribers: listeners.size, listening, polling: timer !== undefined, wakePending }),
  };
}
