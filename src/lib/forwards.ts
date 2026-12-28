import type { ForwardStatus } from '../types/ipc';

/** #387: the URL to link, only when a forward to the saved target serves it. A default port
 * with no such forward behind it proves nothing. */
export const savedForwardUrl = (forwards: ForwardStatus[], service: string) => {
  const forward = forwards.find((f) => f.service === service && f.state === 'saved');
  return forward ? `http://127.0.0.1:${forward.port}` : '';
};

/** Stopping ends what this app started, and outside forwards of the saved target. */
export const canStopForwards = (forwards: ForwardStatus[]) =>
  forwards.some((f) => f.tracked || f.state === 'saved');
