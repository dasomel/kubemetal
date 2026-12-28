import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { confirm, message } from '../lib/dialog';
import type { HfModel, DownloadStatus, LocalModel, ModelDownloadStaging, RemovedStagingAttempt } from '../types/ipc';
import { createStagingReader } from '../lib/modelDownloadStaging';
import type { StagingSnapshot } from '../lib/modelDownloadStaging';
import { useTranslation } from '../i18n/i18nContext';
import { errorText } from '../lib/forwardRefusal';

export function useModelHub() {
  const { t } = useTranslation();
  const [searchResults, setSearchResults] = useState<HfModel[]>([]);
  const [searching, setSearching] = useState(false);
  const [popularModels, setPopularModels] = useState<HfModel[]>([]);
  const [loadingPopular, setLoadingPopular] = useState(false);
  const [downloads, setDownloads] = useState<DownloadStatus[]>([]);
  const [downloadingIds, setDownloadingIds] = useState<Set<string>>(new Set());
  const [localModels, setLocalModels] = useState<LocalModel[]>([]);
  const [uploadingIds, setUploadingIds] = useState<Set<string>>(new Set());
  const [uploadedIds, setUploadedIds] = useState<Set<string>>(new Set());
  const [registeringIds, setRegisteringIds] = useState<Set<string>>(new Set());
  const [registeredIds, setRegisteredIds] = useState<Set<string>>(new Set());

  const [stagingSnapshot, setStagingSnapshot] = useState<StagingSnapshot>({ inventory: null, error: null });
  const stagingReader = useRef<ReturnType<typeof createStagingReader> | null>(null);
  const refreshStaging = useCallback(() => { void stagingReader.current?.refresh(); }, []);
  useEffect(() => {
    const reader = createStagingReader(
      () => invoke<ModelDownloadStaging>('list_model_download_staging'), setStagingSnapshot,
    );
    stagingReader.current = reader;
    void reader.refresh();
    const timer = setInterval(() => { void reader.refresh(); }, 3000);
    return () => { clearInterval(timer); reader.dispose(); stagingReader.current = null; };
  }, []);

  // D61: one attempt at a time per id; the backend re-checks every guard after confirmation.
  const [removingStagingIds, setRemovingStagingIds] = useState<Set<string>>(new Set());
  const stagingEntries = stagingSnapshot.inventory?.entries;
  const removeStagingAttempt = useCallback(async (id: string) => {
    const entry = stagingEntries?.find((e) => e.id === id);
    const size = entry?.size_bytes == null
      ? t('modelhub.staging.sizeUnknown')
      : t('modelhub.staging.bytes', { size: entry.size_bytes });
    const repo = entry?.marker?.repo_id ?? t('modelhub.staging.repoUnknown');
    // Only an `interrupted` marker says every curl child was awaited; anything else
    // (no marker, `in_progress`, a leftover removal) has no proof that nothing writes to it.
    const unproven = entry?.marker?.state !== 'interrupted';
    const text = t('modelhub.staging.removeConfirm', { id, size, repo })
      + (unproven ? `

${t('modelhub.staging.removeConfirmUnproven')}` : '');
    const approved = await confirm(text, {
      title: t('modelhub.staging.removeTitle'), kind: 'warning', okLabel: t('modelhub.staging.remove'), cancelLabel: t('common.cancel'),
    });
    if (!approved) return;
    setRemovingStagingIds((prev) => new Set(prev).add(id));
    try {
      const removed = await invoke<RemovedStagingAttempt>('remove_model_download_staging', { id });
      const observed = removed.observed_bytes === null
        ? t('modelhub.staging.sizeUnknown')
        : t('modelhub.staging.bytes', { size: removed.observed_bytes });
      await message(t('modelhub.staging.removed', { id: removed.id, size: observed }), { title: 'KubeMetal', kind: 'info' });
    } catch (err) {
      await message(String(err), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setRemovingStagingIds((prev) => {
        const next = new Set(prev);
        next.delete(id);
        return next;
      });
      refreshStaging();
    }
  }, [stagingEntries, refreshStaging, t]);

  const prevDownloadsRef = useRef<DownloadStatus[]>([]);

  const fetchLocalModels = useCallback(async () => {
    try {
      const res = await invoke<LocalModel[]>('list_local_models');
      setLocalModels(res);
    } catch (err) {
      console.error(t('modelhub.err.localModelsLoad'), err);
    }
  }, [t]);

  const fetchDownloads = useCallback(async () => {
    try {
      const res = await invoke<DownloadStatus[]>('get_model_downloads');
      setDownloads(res);
    } catch (err) {
      console.error(t('modelhub.err.downloadsLoad'), err);
    }
  }, [t]);

  const search = useCallback(async (query: string, limit = 20, author?: string) => {
    if (!query.trim()) return;
    setSearching(true);
    try {
      const res = await invoke<HfModel[]>('search_hf_models', { query, limit, author });
      setSearchResults(res);
    } catch (err) {
      await message(t('modelhub.toast.searchFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setSearching(false);
    }
  }, [t]);

  // 모델 허브 탭 진입 시 검색 없이도 mlx-community의 인기 모델을 보여준다.
  const loadPopularModels = useCallback(async () => {
    setLoadingPopular(true);
    try {
      const res = await invoke<HfModel[]>('search_hf_models', {
        query: '',
        limit: 8,
        author: 'mlx-community',
      });
      setPopularModels(res);
    } catch (err) {
      console.error(t('modelhub.err.popularLoad'), err);
    } finally {
      setLoadingPopular(false);
    }
  }, [t]);

  const startDownload = useCallback(async (repoId: string) => {
    setDownloadingIds((prev) => new Set(prev).add(repoId));
    try {
      const res = await invoke<string>('download_hf_model', { repoId });
      await message(res || t('modelhub.toast.downloadStarted', { repoId }), { title: 'KubeMetal', kind: 'info' });
      await fetchDownloads();
    } catch (err) {
      await message(t('modelhub.toast.downloadStartFailed', { error: String(err) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setDownloadingIds((prev) => {
        const next = new Set(prev);
        next.delete(repoId);
        return next;
      });
    }
  }, [fetchDownloads, t]);

  const uploadToStorage = useCallback(async (repoId: string) => {
    setUploadingIds((prev) => new Set(prev).add(repoId));
    try {
      const res = await invoke<string>('upload_model_to_storage', { repoId });
      await message(res || t('modelhub.toast.uploadDone', { repoId }), { title: 'KubeMetal', kind: 'info' });
      setUploadedIds((prev) => new Set(prev).add(repoId));
    } catch (err) {
      await message(t('modelhub.toast.uploadFailed', { error: errorText(err, t) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setUploadingIds((prev) => {
        const next = new Set(prev);
        next.delete(repoId);
        return next;
      });
    }
  }, [t]);

  const registerModel = useCallback(async (repoId: string) => {
    setRegisteringIds((prev) => new Set(prev).add(repoId));
    try {
      const res = await invoke<string>('register_model_mlflow', { repoId });
      await message(res || t('modelhub.toast.registerDone', { repoId }), { title: 'KubeMetal', kind: 'info' });
      setRegisteredIds((prev) => new Set(prev).add(repoId));
    } catch (err) {
      await message(t('modelhub.toast.registerFailed', { error: errorText(err, t) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setRegisteringIds((prev) => {
        const next = new Set(prev);
        next.delete(repoId);
        return next;
      });
    }
  }, [t]);

  useEffect(() => {
    fetchLocalModels();
    fetchDownloads();
    loadPopularModels();
  }, [fetchLocalModels, fetchDownloads, loadPopularModels]);

  const hasActiveDownload = downloads.some((d) => d.state === 'downloading');

  // 다운로드가 진행 중일 때만 3초 간격으로 상태를 폴링한다.
  useEffect(() => {
    if (!hasActiveDownload) return;
    const interval = setInterval(fetchDownloads, 3000);
    return () => clearInterval(interval);
  }, [hasActiveDownload, fetchDownloads]);

  // 다운로드가 새로 완료되면 로컬 모델 목록을 갱신한다.
  useEffect(() => {
    const prev = prevDownloadsRef.current;
    const justFinished = downloads.some(
      (d) => d.state === 'done' && !prev.some((p) => p.repo_id === d.repo_id && p.state === 'done'),
    );
    if (justFinished) {
      fetchLocalModels();
    }
    prevDownloadsRef.current = downloads;
  }, [downloads, fetchLocalModels]);

  return {
    staging: stagingSnapshot.inventory,
    stagingError: stagingSnapshot.error,
    refreshStaging,
    removeStagingAttempt,
    removingStagingIds,
    searchResults,
    searching,
    search,
    popularModels,
    loadingPopular,
    downloads,
    downloadingIds,
    startDownload,
    localModels,
    refreshLocalModels: fetchLocalModels,
    uploadToStorage,
    uploadingIds,
    uploadedIds,
    registerModel,
    registeringIds,
    registeredIds,
  };
}
