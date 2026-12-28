import React from 'react';
import { useTranslation } from '../../i18n/i18nContext';
import type { ForwardStatus } from '../../types/ipc';

/** #387: says where forwards lead that do not lead to the saved target, and what ends them. */
export const ForwardNotice: React.FC<{ forwards: ForwardStatus[] }> = ({ forwards }) => {
  const { t } = useTranslation();
  const targets = (tracked: boolean) =>
    [...new Set(forwards
      .filter((f) => f.state === 'other_target' && f.tracked === tracked)
      .map((f) => f.target))].join(', ');
  const own = targets(true);
  const outside = targets(false);
  const lines = [
    own && t('forward.staleNotice', { target: own }),
    outside && t('forward.externalNotice', { target: outside }),
    forwards.some((f) => f.state === 'unknown') && t('forward.unknownNotice'),
  ].filter((line): line is string => Boolean(line));
  if (lines.length === 0) return null;
  return (
    <div role="status" className="p-3 rounded-lg bg-surfaceRaised text-caption text-warning space-y-1">
      {lines.map((line) => (
        <p key={line}>{line}</p>
      ))}
    </div>
  );
};
