/**
 * #376: the cluster, stack and integration states on screen come from the app's own Colima
 * cluster. True only when both the saved target and the managed context are known and differ.
 */
export const isExternalTarget = (target: { context: string } | null, managedContext: string | null) =>
  target !== null && managedContext !== null && target.context !== managedContext;
