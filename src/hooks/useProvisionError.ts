import { useEffect, useState } from 'react';
import { onDeployTargetSaved } from './useDeployTarget';

/** #403: why the last deploy failed. Held by `App`, so that it outlives the provision panel,
 * which is remounted between the journey stages. A newly saved target drops it. */
export function useProvisionError() {
  const [error, report] = useState<string | null>(null);
  useEffect(() => onDeployTargetSaved(() => report(null)), []);
  return { error, report };
}
