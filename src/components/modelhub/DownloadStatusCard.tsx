import React from 'react';
import { Loader2, DownloadCloud } from 'lucide-react';
import type { DownloadStatus } from '../../types/ipc';
import { useTranslation } from '../../i18n/i18nContext';
import { formatSize } from '../../lib/formatSize';

interface DownloadStatusCardProps {
  downloads: DownloadStatus[];
}

export const DownloadStatusCard: React.FC<DownloadStatusCardProps> = ({ downloads }) => {
  const { t } = useTranslation();
  if (downloads.length === 0) return null;

  return (
    <div className="rounded-xl bg-surface p-4 shadow-panel">
      <div className="mb-4">
        <div className="text-label uppercase text-inkFaint mb-1">Progress</div>
        <h2 className="text-heading text-ink flex items-center gap-2">
          <DownloadCloud className="w-4 h-4 text-primary" />
          <span>{t('modelhub.downloadsTitle')}</span>
        </h2>
      </div>

      <div className="space-y-3">
        {downloads.map((d) => {
          const percent = d.total_files > 0 ? Math.min((d.done_files / d.total_files) * 100, 100) : 0;
          return (
            <div key={d.repo_id} className="p-3 rounded-lg bg-surfaceRaised">
              <div className="flex items-center justify-between mb-2">
                <span className="text-bodyStrong text-ink truncate">{d.repo_id}</span>
                <span className="text-caption text-inkFaint tabular-nums shrink-0">
                  {d.done_files} / {d.total_files} {t('modelhub.dl.filesUnit')}
                  {d.total_bytes != null && <> · {t('modelhub.dl.totalSize', { size: formatSize(d.total_bytes) })}</>}
                </span>
              </div>
              <div
                className="w-full h-1.5 bg-base rounded-full overflow-hidden mb-2"
                role="progressbar"
                aria-valuenow={percent}
                aria-valuemin={0}
                aria-valuemax={100}
              >
                <div
                  className="h-full bg-primary transition-all duration-500 rounded-full"
                  style={{ width: `${percent}%` }}
                />
              </div>
              {d.state === 'downloading' && (
                <div className="flex items-center gap-1.5 text-caption text-inkMuted">
                  <Loader2 className="w-3.5 h-3.5 animate-spin text-primary" />
                  <span>{t(d.resumed ? 'modelhub.dl.resuming' : 'modelhub.dl.downloading')}</span>
                </div>
              )}
              {d.state === 'done' && (
                <div className="flex items-center gap-1.5 text-caption text-inkMuted">
                  <span className="w-2 h-2 rounded-full bg-success" />
                  <span>{t('modelhub.dl.completed')}</span>
                </div>
              )}
              {d.state === 'error' && (
                <div className="space-y-1">
                  {/* The full reason must stay readable: wrap long paths/curl text, never truncate. */}
                  <div className="flex items-start gap-1.5 text-caption text-danger">
                    <span className="w-2 h-2 mt-1 shrink-0 rounded-full bg-danger" />
                    <span className="min-w-0 break-all whitespace-pre-wrap">{t('modelhub.dl.error')}: {d.error?.trim() ? d.error : t('modelhub.dl.unknownError')}</span>
                  </div>
                  {d.resumable && (
                    <p className="text-caption text-inkMuted">{t('modelhub.dl.resumable')}</p>
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
};
