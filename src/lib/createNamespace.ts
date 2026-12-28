import type { OperationSummary } from '../types/ipc';

export interface CreateNamespaceSteps {
  /** Shows context and namespace; null when the user did not agree. */
  confirm: (context: string, namespace: string) => Promise<OperationSummary | null>;
  create: (args: {
    context: string;
    namespace: string;
    expectedTarget: OperationSummary;
  }) => Promise<unknown>;
  detect: () => Promise<unknown>;
}

/** #413: nothing changes the cluster without the confirmation. Returns why creating failed. */
export async function createNamespaceThenDetect(
  { context, namespace }: { context: string; namespace: string },
  { confirm, create, detect }: CreateNamespaceSteps,
): Promise<string | null> {
  const expectedTarget = await confirm(context, namespace);
  if (!expectedTarget) return null;
  try {
    await create({ context, namespace, expectedTarget });
  } catch (error) {
    return String(error);
  }
  await detect();
  return null;
}
