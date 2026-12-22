import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message } from '../lib/dialog';
import type {
  ServingConfigHistoryEntry,
  ServingRuntimeFamily,
  ServingStatus,
} from '../types/ipc';
import { useTranslation } from '../i18n/i18nContext';

export function filterHistoryByFamily(
  entries: ServingConfigHistoryEntry[],
  family: ServingRuntimeFamily,
): ServingConfigHistoryEntry[] {
  return entries.filter((entry) => entry.runtime_family === family);
}

/** Same configuration apart from the port, which moves on its own when it is taken (D1). */
export function sameConfigIgnoringPort(config: object, running: object): boolean {
  const other = running as Record<string, unknown>;
  return Object.entries(config).every(
    ([key, value]) => key === 'port' || key === 'pid' || (value ?? null) === (other[key] ?? null),
  );
}

export function matchesMlxServing(
  entry: ServingConfigHistoryEntry,
  serving: ServingStatus | null | undefined,
): boolean {
  return (
    !!serving &&
    !!entry.mlx &&
    entry.mlx.port === serving.port &&
    sameConfigIgnoringPort(entry.mlx, serving)
  );
}

/**
 * Target of the main "Revert to Previous" button: the newest entry that passed its health check
 * and differs from the running configuration. Unverified entries are reachable only through
 * their own row, so a failed start never becomes the default target (#12).
 */
export function findPreviousVerifiedEntry(
  entries: ServingConfigHistoryEntry[],
  family: ServingRuntimeFamily,
  running: object | null | undefined,
): ServingConfigHistoryEntry | null {
  return (
    entries.find((entry) => {
      const config = entry[family];
      return (
        !!config && entry.health_verified && !(running && sameConfigIgnoringPort(config, running))
      );
    }) ?? null
  );
}

/** Resolves to whether the revert succeeded; failures are already reported to the user. */
export type RevertHistoryEntry = (
  entry: ServingConfigHistoryEntry,
  acknowledgeUnverified: boolean,
) => Promise<boolean>;

export interface ConfirmRevertOptions {
  entry: ServingConfigHistoryEntry;
  inFlightRef: { current: boolean };
  confirmFn: (
    text: string,
    options?: { title?: string; kind?: 'info' | 'warning' | 'error' },
  ) => Promise<boolean>;
  confirmTitle: string;
  confirmMessage: string;
  unverifiedWarningTitle: string;
  unverifiedWarningMessage: string;
  onProceed: RevertHistoryEntry;
}

/**
 * Coordinates the native confirmation dialog(s) and synchronous double-click guard
 * before invoking `revert_serving_config`. Owner policy (2026-12-22): unverified
 * (`health_verified === false`) entries are allowed only after an additional explicit
 * warning confirmation, which is what `acknowledgeUnverified` carries to the backend.
 * Resolves to true only if the revert itself succeeded.
 */
export async function confirmAndRevertEntry({
  entry,
  inFlightRef,
  confirmFn,
  confirmTitle,
  confirmMessage,
  unverifiedWarningTitle,
  unverifiedWarningMessage,
  onProceed,
}: ConfirmRevertOptions): Promise<boolean> {
  if (inFlightRef.current) return false;
  inFlightRef.current = true;
  try {
    const confirmed = await confirmFn(confirmMessage, {
      title: confirmTitle,
      kind: 'warning',
    });
    if (!confirmed) return false;

    if (!entry.health_verified) {
      const confirmedUnverified = await confirmFn(unverifiedWarningMessage, {
        title: unverifiedWarningTitle,
        kind: 'warning',
      });
      if (!confirmedUnverified) return false;
    }

    return await onProceed(entry, !entry.health_verified);
  } finally {
    inFlightRef.current = false;
  }
}

export function useServingRollback(
  serving: ServingStatus | null | undefined,
  onRefreshStatus?: () => Promise<void>,
) {
  const { t } = useTranslation();
  const [lastKnownGoodServing, setLastKnownGoodServing] = useState<ServingStatus | null>(null);
  const [servingHistory, setServingHistory] = useState<ServingConfigHistoryEntry[]>([]);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [revertingServing, setRevertingServing] = useState(false);
  const [revertingEntryId, setRevertingEntryId] = useState<string | null>(null);
  // This fetch runs on every status poll; alert once per failure streak, not once per tick.
  const loadErrorShownRef = useRef(false);

  const fetchLastKnownGoodServing = useCallback(async () => {
    try {
      const res = await invoke<ServingStatus | null>('get_last_known_good_serving');
      setLastKnownGoodServing(res);
      loadErrorShownRef.current = false;
    } catch (err) {
      console.error(t('mlx.err.lastKnownGoodLoad'), err);
      setLastKnownGoodServing(null);
      if (!loadErrorShownRef.current) {
        loadErrorShownRef.current = true;
        await message(t('mlx.err.lastKnownGoodLoad'), { title: 'KubeMetal', kind: 'error' });
      }
    }
  }, [t]);

  const fetchServingHistory = useCallback(async () => {
    try {
      const res = await invoke<ServingConfigHistoryEntry[]>('list_serving_config_history');
      setServingHistory(res);
      setHistoryError(null);
    } catch (err) {
      console.error('Failed to load serving config history', err);
      setServingHistory([]);
      setHistoryError(String(err));
    }
  }, []);

  const revertServing = useCallback(async () => {
    setRevertingServing(true);
    try {
      if (!lastKnownGoodServing) return;
      const res = await invoke<string>('revert_to_last_serving', {
        expectedModelPath: lastKnownGoodServing.model_path,
        expectedAdapterPath: lastKnownGoodServing.adapter_path ?? null,
        expectedRuntime: lastKnownGoodServing.runtime,
      });
      await message(res || t('mlx.toast.servingReverted'), { title: 'KubeMetal', kind: 'info' });
      if (onRefreshStatus) {
        await onRefreshStatus();
      }
      await Promise.all([fetchLastKnownGoodServing(), fetchServingHistory()]);
    } catch (err) {
      await message(t('mlx.toast.servingRevertFailed', { error: String(err) }), {
        title: 'KubeMetal',
        kind: 'error',
      });
      if (onRefreshStatus) {
        await onRefreshStatus();
      }
      // A mismatch refusal means the saved config moved; show the current one right away.
      await Promise.all([fetchLastKnownGoodServing(), fetchServingHistory()]);
    } finally {
      setRevertingServing(false);
    }
  }, [
    onRefreshStatus,
    fetchLastKnownGoodServing,
    fetchServingHistory,
    lastKnownGoodServing,
    t,
  ]);

  const revertHistoryEntry = useCallback(
    async (entry: ServingConfigHistoryEntry, acknowledgeUnverified: boolean) => {
      let reverted = false;
      setRevertingServing(true);
      setRevertingEntryId(entry.id);
      try {
        const res = await invoke<string>('revert_serving_config', {
          entryId: entry.id,
          expectedFingerprint: entry.fingerprint,
          acknowledgeUnverified,
        });
        reverted = true;
        await message(res || t('mlx.toast.servingReverted'), {
          title: 'KubeMetal',
          kind: 'info',
        });
        if (onRefreshStatus) {
          await onRefreshStatus();
        }
        await Promise.all([fetchLastKnownGoodServing(), fetchServingHistory()]);
      } catch (err) {
        await message(t('mlx.toast.servingRevertFailed', { error: String(err) }), {
          title: 'KubeMetal',
          kind: 'error',
        });
        if (onRefreshStatus) {
          await onRefreshStatus();
        }
        await Promise.all([fetchLastKnownGoodServing(), fetchServingHistory()]);
      } finally {
        setRevertingServing(false);
        setRevertingEntryId(null);
      }
      return reverted;
    },
    [fetchLastKnownGoodServing, fetchServingHistory, onRefreshStatus, t],
  );

  useEffect(() => {
    void serving;
    fetchLastKnownGoodServing();
    fetchServingHistory();
  }, [serving, fetchLastKnownGoodServing, fetchServingHistory]);

  return {
    lastKnownGoodServing,
    fetchLastKnownGoodServing,
    servingHistory,
    historyError,
    fetchServingHistory,
    revertingServing,
    revertingEntryId,
    revertServing,
    revertHistoryEntry,
  };
}
