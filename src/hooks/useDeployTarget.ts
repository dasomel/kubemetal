import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message } from '../lib/dialog';
import type { BridgeState, DeployTarget, PreflightReport } from '../types/ipc';
import { useTranslation } from '../i18n/i18nContext';
import { confirmDeployOperation } from '../lib/confirmDeployOperation';
import { createNamespaceThenDetect } from '../lib/createNamespace';
import { errorText, isKubectlTimeout } from '../lib/forwardRefusal';
import { isExternalTarget } from '../lib/deployTargetScope';

export function useManagedColimaContext() {
  const [context, setContext] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    void invoke<string>('get_managed_colima_context').then(setContext).catch((err) => setError(String(err)));
  }, []);
  return { context, error };
}

const NOT_PROBED: BridgeState = { kind: 'unverified', candidates: [], reason_code: 'not_probed', detail: null };

/** #415: the values a bridge or preflight result was found for. */
const sameValues = (a: DeployTarget, b: DeployTarget) =>
  a.context === b.context && a.namespace === b.namespace && a.image_registry === b.image_registry;

// 이 훅은 컴포넌트마다 독립 인스턴스다(DeployTargetCard와 ProvisionPanel이 각자 호출).
// 한 인스턴스에서 저장해도 다른 인스턴스는 마운트 시점 복사본을 계속 렌더하므로 —
// 쓰기와 렌더가 다른 복사본에 사는 07-27 결함 클래스 — 저장 성공을 모듈 수준으로
// 브로드캐스트해 모든 인스턴스가 저장된 대상을 다시 읽게 한다.
const saveListeners = new Set<() => void>();
const notifyTargetSaved = () => saveListeners.forEach((fn) => fn());
/** 저장 성공 알림을 구독한다. 반환값을 호출하면 해지한다. */
export function onDeployTargetSaved(listener: () => void) {
  saveListeners.add(listener);
  return () => {
    saveListeners.delete(listener);
  };
}

/** 저장된 배포 대상. 어느 인스턴스에서 저장하든 다시 읽는다. */
function useSavedDeployTarget() {
  const { t } = useTranslation();
  const [target, setTarget] = useState<DeployTarget | null>(null);

  const reload = useCallback(async () => {
    try {
      setTarget(await invoke<DeployTarget>('get_deploy_target'));
    } catch (err) {
      console.error(t('deployTarget.err.load'), err);
    }
  }, [t]);

  useEffect(() => {
    void reload();
    return onDeployTargetSaved(() => void reload());
  }, [reload]);

  return { target, setTarget, reload };
}

/** 저장된 대상이 앱의 Colima가 아닌가(#376). 컨텍스트 목록은 조회하지 않는다. */
export function useExternalTarget() {
  const { context } = useManagedColimaContext();
  const { target } = useSavedDeployTarget();
  return isExternalTarget(target, context);
}

/** #412: the panel of an external full-stack target does not wait for Colima (D26). */
export function useExternalFullStack() {
  const { context } = useManagedColimaContext();
  const { target } = useSavedDeployTarget();
  return isExternalTarget(target, context) && target?.integration_level === 'full-stack';
}

/**
 * 배포 대상(D26) 선택·사전점검·브리지 탐지.
 *
 * 이 훅은 실패를 성공으로 바꾸지 않는다 — 조회가 실패하면 에러 문자열을 그대로 노출하고,
 * 사전점검 결과나 브리지 상태를 낙관적 기본값으로 채우지 않는다(D22–D25).
 */
export function useDeployTarget() {
  const { t } = useTranslation();
  const { context: managedContext, error: managedContextError } = useManagedColimaContext();
  const { target, setTarget, reload } = useSavedDeployTarget();
  const [contexts, setContexts] = useState<string[]>([]);
  const [contextsError, setContextsError] = useState<string | null>(null);
  const [checked, setChecked] = useState<{
    of: DeployTarget;
    report: PreflightReport | null;
    error: string | null;
  } | null>(null);
  const [busy, setBusy] = useState<null | 'preflight' | 'bridge' | 'confirm' | 'namespace' | 'save'>(null);
  // #415: the last bridge result edited away from; it comes back with its values.
  const kept = useRef<DeployTarget | null>(null);
  // #415: the newest bridge question for each set of values. A context switch replaces the map,
  // which drops whatever was asked before it.
  const latest = useRef(new Map<string, symbol>());
  const shown = checked && target && sameValues(checked.of, target) ? checked : null;
  const preflight = shown?.report ?? null;
  const preflightError = shown?.error ?? null;

  const loadContexts = useCallback(async () => {
    try {
      setContexts(await invoke<string[]>('list_kubeconfig_contexts'));
      setContextsError(null);
    } catch (err) {
      // 컨텍스트 목록을 지어내지 않는다 — 조회 실패는 실패로 보여준다(D22).
      setContexts([]);
      setContextsError(String(err));
    }
  }, []);

  useEffect(() => {
    void loadContexts();
  }, [loadContexts]);

  /** 컨텍스트를 바꾸면 이전 대상의 사전점검·브리지 검증 결과는 무효다. */
  const selectContext = useCallback((context: string) => {
    setChecked(null);
    kept.current = null;
    latest.current = new Map();
    setTarget({
      context,
      namespace: context === managedContext ? 'default' : 'kubemetal',
      storage_class: null,
      image_registry: null,
      bridge: context === managedContext ? { kind: 'keep_base' } : NOT_PROBED,
      integration_level: null,
    });
  }, [managedContext, setTarget]);

  /** #415: a bridge result, verified or not, is shown only with the values it was found for. */
  const patchTarget = useCallback((patch: Partial<DeployTarget>) => {
    setTarget((prev) => {
      if (!prev) return prev;
      const next = { ...prev, ...patch };
      if (sameValues(prev, next) || next.bridge.kind === 'keep_base') return next;
      if (prev.bridge.kind !== 'unverified' || prev.bridge.reason_code !== 'not_probed') kept.current = prev;
      const found = kept.current;
      return { ...next, bridge: found && sameValues(found, next) ? found.bridge : NOT_PROBED };
    });
  }, [setTarget]);

  const runPreflight = useCallback(async () => {
    if (!target) return;
    setBusy('preflight');
    setChecked((prev) => prev && { ...prev, error: null });
    const since = latest.current;
    try {
      const report = await invoke<PreflightReport>('preflight_deploy_target', {
        context: target.context,
        namespace: target.namespace,
      });
      if (since === latest.current) setChecked({ of: target, report, error: null });
    } catch (err) {
      if (since === latest.current) setChecked({ of: target, report: null, error: String(err) });
    } finally {
      setBusy(null);
    }
  }, [target]);

  /** #415: where the answer to a question about these values goes: onto the card if it still
   * shows them, else kept for them. Only the answer to the newest question counts. */
  const answerFor = useCallback((asked: DeployTarget) => {
    const values = JSON.stringify([asked.context, asked.namespace, asked.image_registry]);
    const question = Symbol();
    const questions = latest.current;
    questions.set(values, question);
    return (bridge: BridgeState) => {
      if (questions !== latest.current || questions.get(values) !== question) return;
      setTarget((prev) => {
        if (!prev) return prev;
        if (sameValues(prev, asked)) return { ...prev, bridge };
        kept.current = { ...asked, bridge };
        return prev;
      });
    };
  }, [setTarget]);

  const detectBridge = useCallback(async () => {
    if (!target) return;
    setBusy('bridge');
    const answer = answerFor(target);
    try {
      const bridge = await invoke<BridgeState>('detect_host_bridge', {
        context: target.context,
        namespace: target.namespace,
        imageRegistry: target.image_registry,
      });
      answer(bridge);
    } catch (err) {
      // 탐지 자체가 실패한 경우도 미검증으로 남긴다 — 임의 주소를 채우지 않는다.
      // 실패 상세는 언어중립 detail로 전달한다(D31) — IPC 오류 문자열은 영문 기술 상세다.
      answer({ kind: 'unverified', candidates: [], reason_code: 'detect_failed', detail: String(err) });
    } finally {
      setBusy(null);
    }
  }, [target, answerFor]);

  /** #413: the bridge probe needs the namespace. It is created only after a confirmation. */
  const createNamespace = useCallback(async () => {
    if (!target) return;
    // #415: nothing is being made until the user agrees.
    setBusy('confirm');
    const answer = answerFor(target);
    try {
      const error = await createNamespaceThenDetect(target, {
        confirm: async (context, namespace) => {
          const agreed = await confirmDeployOperation(t, 'create_namespace', context, namespace);
          if (agreed) setBusy('namespace');
          return agreed;
        },
        create: (args) => invoke<void>('create_target_namespace', args),
        detect: detectBridge,
      });
      if (error !== null) {
        answer({
          kind: 'unverified',
          candidates: target.bridge.kind === 'unverified' ? target.bridge.candidates : [],
          // A cut write is neither done nor failed (D72).
          reason_code: isKubectlTimeout(error) ? 'namespace_create_unknown' : 'namespace_create_failed',
          detail: error,
        });
      }
    } finally {
      setBusy(null);
    }
  }, [target, t, detectBridge, answerFor]);

  const save = useCallback(async () => {
    if (!target) return;
    setBusy('save');
    try {
      setTarget(await invoke<DeployTarget>('save_deploy_target', { target }));
      notifyTargetSaved();
      await message(t('deployTarget.toast.saved', { context: target.context, namespace: target.namespace }), {
        title: 'KubeMetal',
        kind: 'info',
      });
    } catch (err) {
      await message(t('deployTarget.toast.saveFailed', { error: errorText(err, t) }), { title: 'KubeMetal', kind: 'error' });
    } finally {
      setBusy(null);
    }
  }, [target, setTarget, t]);

  /** 배포 가능 여부와 그 사유. 버튼 비활성화와 안내 문구가 같은 판단을 쓰도록 한곳에서 계산한다. */
  const blockers: string[] = [];
  if (target?.bridge.kind === 'unverified') {
    blockers.push(
      t('deployTarget.blockerBridgeUnverified', {
        reason: t(`deployTarget.bridgeReason.${target.bridge.reason_code}`),
      }),
    );
  }
  if (preflight) {
    blockers.push(
      ...preflight.blockers.map((b) =>
        b.detail ? `${t(`deployTarget.blockerCode.${b.code}`)} — ${b.detail}` : t(`deployTarget.blockerCode.${b.code}`),
      ),
    );
  }

  return {
    target,
    managedContext,
    contexts,
    contextsError: contextsError || managedContextError,
    preflight,
    preflightError,
    busy,
    blockers,
    isColima: target?.context === managedContext,
    selectContext,
    patchTarget,
    runPreflight,
    detectBridge,
    createNamespace,
    save,
    reload,
  };
}
