import { useCallback, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { ServiceAccess } from '../types/ipc';
import { sharedRead, type Change } from '../lib/sharedRead';
import { onDeployTargetSaved } from './useDeployTarget';

const NONE: ServiceAccess[] = [];
const shared = sharedRead(() => invoke<ServiceAccess[]>('get_service_access'), NONE);

export const refreshServiceAccess = (change?: Change) => shared.refresh(change);

export function useServiceAccess() {
  const { data: services, loading, error, loaded } = shared.useRead();
  const refresh = useCallback(() => shared.refresh(), []);

  // What was read belongs to the previous target, its credentials included (#387, #394).
  useEffect(() => onDeployTargetSaved(() => void shared.refresh('forget')), []);

  return { services, loading, error, loaded, refresh };
}
