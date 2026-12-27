import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { AdapterResumeSource, TrainingCheckpointEvent } from '../types/ipc';
import { isTrainingActive } from '../lib/trainingStatus';

export function useTrainingCheckpoints(trainingStatus?: string) {
  const [sources, setSources] = useState<AdapterResumeSource[]>([]);
  const [sourceError, setSourceError] = useState('');
  const [lastCheckpoint, setLastCheckpoint] = useState<TrainingCheckpointEvent | null>(null);
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    listen<TrainingCheckpointEvent>('mlx-training-checkpoint', ({ payload }) => {
      if (!disposed) setLastCheckpoint(payload);
    }).then((stop) => { if (disposed) stop(); else unlisten = stop; })
      .catch((error: unknown) => { if (!disposed) setSourceError(String(error)); });
    return () => { disposed = true; unlisten?.(); };
  }, []);
  useEffect(() => {
    let active = true;
    const fetchSources = () => {
      invoke<AdapterResumeSource[]>('list_adapter_resume_sources').then((rows) => {
        if (!active) return;
        // An unchanged list keeps its identity, so an idle poll re-renders nothing.
        setSources((previous) => JSON.stringify(previous) === JSON.stringify(rows) ? previous : rows);
        setSourceError('');
      }).catch((error: unknown) => { if (active) setSourceError(String(error)); });
    };
    fetchSources();
    // D49: a source can appear without any status change here (a stopped run's record settles
    // late; a leftover trainer of an earlier app session ends), and the card stays mounted
    // while its tab is hidden. Cost: every 3 s while nothing trains, the backend reads each attempt
    // record and probes the pids of Running ones; it hashes no adapter.
    const timer = isTrainingActive(trainingStatus)
      ? undefined
      : window.setInterval(fetchSources, 3000);
    return () => { active = false; window.clearInterval(timer); };
  }, [trainingStatus]);
  return { sources, sourceError, lastCheckpoint };
}
