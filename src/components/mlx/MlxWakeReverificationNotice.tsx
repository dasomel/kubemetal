import React from 'react';
import { AlertTriangle } from 'lucide-react';
import { useTranslation } from '../../i18n/i18nContext';

export type WakeReverificationSlot = 'training' | 'serving';

const messageKeys: Record<WakeReverificationSlot, string> = {
  training: 'mlx.wake.trainingUnverified',
  serving: 'mlx.wake.servingUnverified',
};

// #13 / D22: after sleep/wake the backend marks an occupied slot unverified until
// get_mlx_status confirms the process. Until then the slot's status is shown but not
// vouched for — this says so, and never claims the job survived or resumed.
export const MlxWakeReverificationNotice: React.FC<{ slot: WakeReverificationSlot; pending: boolean }> = ({ slot, pending }) => {
  const { t } = useTranslation();
  if (!pending) return null;
  return (
    <div
      role="status"
      data-wake-reverification={slot}
      className="animate-card-in rounded-xl bg-surface p-4 shadow-panel flex items-start gap-2 text-caption text-warning"
    >
      <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
      <span>{t(messageKeys[slot])}</span>
    </div>
  );
};
