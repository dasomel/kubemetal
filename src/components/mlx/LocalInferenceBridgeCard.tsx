import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Cable, Loader2, Play, RefreshCw, Square } from 'lucide-react';
import type { DeployTarget } from '../../types/ipc';
import { useTranslation } from '../../i18n/i18nContext';
import { isExternalTarget } from '../../lib/deployTargetScope';
import { onDeployTargetSaved } from '../../hooks/useDeployTarget';

interface BridgeStatus {
  running: boolean;
  bind_address?: string;
  target_address?: string;
}

const inputClass =
  'w-full px-3 py-2 rounded-md bg-surfaceRaised text-ink text-caption border border-hairline/8 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary';
const buttonClass =
  'inline-flex items-center justify-center gap-1.5 px-3 py-2 rounded-md text-caption font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50 disabled:cursor-not-allowed';

export const LocalInferenceBridgeCard: React.FC<{ defaultTargetPort?: number }> = ({ defaultTargetPort = 8000 }) => {
  const { t } = useTranslation();
  const [status, setStatus] = useState<BridgeStatus>();
  const [bindHost, setBindHost] = useState('');
  // #415: the external target that has no verified address, if the saved one is such.
  const [noAddress, setNoAddress] = useState<string | null>(null);
  const [unread, setUnread] = useState<string | null>(null);
  // An address the user typed is theirs: a later read of the target does not replace it.
  const typed = useRef(false);
  const [bindPort, setBindPort] = useState(18000);
  const [targetPort, setTargetPort] = useState(defaultTargetPort);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();

  const refresh = useCallback(async () => {
    try {
      setStatus(await invoke<BridgeStatus>('get_local_inference_bridge_status'));
    } catch (e) {
      setError(String(e));
    }
  }, []);

  // Prefill from the saved deploy target: its D10-verified bridge address when it has one. The
  // app's own Colima has no numeric address (mac-gpu-service -> host.lima.internal), and a
  // loopback bind is reachable from its pods through that name. An external cluster without a
  // verified address cannot reach loopback, so nothing is chosen for it (#415).
  const readTarget = useCallback(async () => {
    const prefill = (host: string) => {
      if (!typed.current) setBindHost(host);
    };
    try {
      const [target, managed] = await Promise.all([
        invoke<DeployTarget>('get_deploy_target'),
        invoke<string>('get_managed_colima_context'),
      ]);
      const verified = target.bridge.kind === 'verified' ? target.bridge.host : null;
      const missing = !verified && isExternalTarget(target, managed);
      setUnread(null);
      setNoAddress(missing ? target.context : null);
      prefill(verified ?? (missing ? '' : '127.0.0.1'));
    } catch (e) {
      // Whether loopback would be reachable is not known, so nothing is chosen (D22).
      setUnread(String(e));
      setNoAddress(null);
      prefill('');
    }
  }, []);

  useEffect(() => {
    refresh();
    void readTarget();
    return onDeployTargetSaved(() => void readTarget());
  }, [refresh, readTarget]);

  const run = async (action: () => Promise<unknown>) => {
    setBusy(true);
    setError(undefined);
    try {
      await action();
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="rounded-xl bg-surface p-4 shadow-panel space-y-3">
      <div className="flex items-start justify-between gap-3">
        <div>
          <div className="text-label uppercase text-inkFaint mb-1">{t('mlx.inference.bridge.eyebrow')}</div>
          <h3 className="text-body font-medium text-ink flex items-center gap-2">
            <Cable className="w-4 h-4 text-primary" /> {t('mlx.inference.bridge.title')}
          </h3>
          <p className="text-caption text-inkMuted mt-1">
            {t('mlx.inference.bridge.description')}
          </p>
        </div>
        <button className={`${buttonClass} bg-surfaceRaised text-ink`} onClick={refresh} disabled={busy}>
          <RefreshCw className="w-3.5 h-3.5" /> {t('mlx.inference.bridge.refresh')}
        </button>
      </div>

      {error && <div className="rounded-md bg-danger/10 px-3 py-2 text-caption text-danger break-all">{error}</div>}

      {unread !== null && (
        <div className="rounded-md bg-surfaceRaised px-3 py-2 text-caption text-warning break-all">
          {t('mlx.inference.bridge.unread', { error: unread })}
        </div>
      )}
      {noAddress !== null && !status?.running && (
        <div className="rounded-md bg-surfaceRaised px-3 py-2 text-caption text-warning">
          {t('mlx.inference.bridge.noAddress', { context: noAddress })}
        </div>
      )}

      <div className="grid grid-cols-1 md:grid-cols-3 gap-2">
        <label className="text-caption text-inkMuted">
          {t('mlx.inference.bridge.privateHostIp')}
          <input className={`${inputClass} mt-1`} value={bindHost} onChange={(e) => {
            typed.current = e.target.value !== '';
            setBindHost(e.target.value);
          }} disabled={status?.running} />
        </label>
        <label className="text-caption text-inkMuted">
          {t('mlx.inference.bridge.bridgePort')}
          <input className={`${inputClass} mt-1`} type="number" min={1} max={65535} value={bindPort} onChange={(e) => setBindPort(Number(e.target.value))} disabled={status?.running} />
        </label>
        <label className="text-caption text-inkMuted">
          {t('mlx.inference.bridge.targetPort')}
          <input className={`${inputClass} mt-1`} type="number" min={1} max={65535} value={targetPort} onChange={(e) => setTargetPort(Number(e.target.value))} disabled={status?.running} />
        </label>
      </div>

      <div className="flex flex-wrap items-center gap-3">
        {status?.running ? (
          <button className={`${buttonClass} bg-danger text-inverse`} disabled={busy} onClick={() => run(() => invoke('stop_local_inference_bridge'))}>
            {busy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Square className="w-3.5 h-3.5" />} {t('mlx.inference.bridge.stop')}
          </button>
        ) : (
          <button
            className={`${buttonClass} bg-primaryStrong text-inverse`}
            disabled={busy || !bindHost}
            onClick={() =>
              run(() =>
                invoke('start_local_inference_bridge', {
                  config: {
                    bind_host: bindHost,
                    bind_port: bindPort,
                    target_port: targetPort,
                  },
                }),
              )
            }
          >
            {busy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Play className="w-3.5 h-3.5" />} {t('mlx.inference.bridge.start')}
          </button>
        )}
        <span className="text-caption text-inkFaint">
          {status?.running ? `${status.bind_address} → ${status.target_address}` : t('mlx.inference.bridge.bindRejectHint')}
        </span>
      </div>
    </div>
  );
};
