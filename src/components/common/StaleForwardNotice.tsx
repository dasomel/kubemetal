import React from 'react';
import { useTranslation } from '../../i18n/i18nContext';
import type { StaleForward } from '../../types/ipc';

export const StaleForwardNotice: React.FC<{ stale: StaleForward[] }> = ({ stale }) => {
  const { t } = useTranslation();
  if (stale.length === 0) return null;
  const target = [...new Set(stale.map((forward) => forward.target))].join(', ');
  return (
    <p role="status" className="p-3 rounded-lg bg-surfaceRaised text-caption text-warning">
      {t('forward.staleNotice', { target })}
    </p>
  );
};
