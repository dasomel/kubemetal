import type { ForwardStatus } from '../types/ipc';

/** Must match the backend's JOBS (port_forward.rs); a Rust test compares them. */
export const PORT_FORWARD_TOTAL = 5;
/** The JOBS keys, to name what is missing; a frontend test compares them. */
export const PORT_FORWARD_SERVICES = [
  'mlflow', 'seaweedfs-s3', 'seaweedfs-filer', 'prefect', 'kagent-ui',
] as const;

/** #394: how much of the forwarding goes to the saved target. `known` is false until a read
 * has succeeded: that is not the same as no forwarding. */
export const forwardSummary = (forwards: ForwardStatus[], known: boolean) => {
  const saved = forwards.filter((f) => f.state === 'saved').length;
  const kind = !known
    ? 'unknown'
    : saved === PORT_FORWARD_TOTAL
      ? 'active'
      : saved > 0
        ? 'partial'
        : forwards.some((f) => f.state === 'unknown')
          ? 'unknown'
          : forwards.length > 0
            ? 'elsewhere'
            : 'none';
  const missing = PORT_FORWARD_SERVICES
    .filter((key) => !forwards.some((f) => f.service === key && f.state === 'saved'))
    .join(', ');
  return { kind, saved, missing } as const;
};

/** The footer's words, also said by the start button's name. */
export const forwardStateText = (
  t: (key: string, params?: Record<string, string | number>) => string,
  { kind, saved, missing }: ReturnType<typeof forwardSummary>,
) => t({
  active: 'dock.forwardingOn',
  partial: 'dock.forwardingPartial',
  elsewhere: 'dock.forwardingElsewhere',
  none: 'dock.forwardingNone',
  unknown: 'dock.forwardingOff',
}[kind], { active: saved, total: PORT_FORWARD_TOTAL, missing });

/** #387: the URL to link, only when a forward to the saved target serves it. A default port
 * with no such forward behind it proves nothing. */
export const savedForwardUrl = (forwards: ForwardStatus[], service: string) => {
  const forward = forwards.find((f) => f.service === service && f.state === 'saved');
  return forward ? `http://127.0.0.1:${forward.port}` : '';
};

/** Stopping ends what this app started, and outside forwards of the saved target. */
export const canStopForwards = (forwards: ForwardStatus[]) =>
  forwards.some((f) => f.tracked || f.state === 'saved');
