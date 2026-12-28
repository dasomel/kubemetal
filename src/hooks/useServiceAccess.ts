import { useCallback, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { ServiceAccess } from '../types/ipc';
import { sharedRead } from '../lib/sharedRead';
import { onDeployTargetSaved } from './useDeployTarget';

const NONE: ServiceAccess[] = [];
const shared = sharedRead(() => invoke<ServiceAccess[]>('get_service_access'), NONE);

export const refreshServiceAccess = () => shared.refresh();

export function useServiceAccess() {
  const { data: services, loading, error, loaded } = shared.useRead();
  const refresh = useCallback(() => shared.refresh(), []);

  // A saved target can turn a forward into one of the previous target (#387).
  useEffect(() => onDeployTargetSaved(() => void shared.refresh()), []);

  return { services, loading, error, loaded, refresh };
}
