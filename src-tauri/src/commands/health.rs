//! #17 축소 스코프: 이미 흩어져 있는 컴포넌트별 상태 조회(colima/guardrails/kagent)를
//! 하나의 IPC 호출로 모아 보여주며 snapshot ID와 관측 시각을 번들까지 보존한다.
//!
//! D22(모르면 지어내지 않는다) 준수: 하위 컴포넌트 하나의 조회가 실패해도 나머지 결과를
//! 가리지 않는다 — 실패한 필드는 `None` + 에러 메시지로 남기고, 전체 커맨드는 계속 성공을
//! 반환한다(`Err`로 통째로 실패시키지 않는다).

use std::future::Future;

use serde::Serialize;

use crate::commands::colima::{get_cluster_status, list_kubeconfig_contexts, ClusterStatus};
use crate::commands::deploy_target::load_deploy_target;
use crate::commands::guardrails::{get_guardrail_status, GuardrailStatus};
use crate::commands::kagent::{get_kagent_diagnostics, KagentDiagnosticReport};
use crate::services::deploy_target::IntegrationLevel;
use crate::services::health_classification::{
    classify_system_health, ComponentHealth, DeployTargetObservation, HealthComponents,
};

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct SystemHealthSummary {
    pub correlation_id: String,
    pub observed_at: String,
    pub colima: Option<ClusterStatus>,
    pub colima_error: Option<String>,
    pub guardrails: Option<GuardrailStatus>,
    pub guardrails_error: Option<String>,
    pub kagent: Option<KagentDiagnosticReport>,
    pub kagent_error: Option<String>,
    /// 저장된 배포 대상이 **외부** 클러스터일 때만 채워진다(colima 대상이면 `None`).
    /// 위의 `colima`/`kagent` 필드는 그대로 colima 컨텍스트를 본다 — 이 필드는 추가분이다.
    pub deploy_target: Option<DeployTargetHealth>,
    /// 저장된 배포 대상(`load_deploy_target`) 자체를 읽지 못했을 때의 에러. 이때는 무엇을
    /// 검사해야 할지 모르므로 `overall`은 최소 `degraded`다(D22).
    pub deploy_target_error: Option<String>,
    /// "healthy" | "degraded" | "unknown" — `derive_overall_status_with_target`가 매기는 최소 판정.
    pub overall: String,
    /// D63: 6-상태 전체 판정(`ready`/`pending`/`warning`/`failed`/`stopped`/`unknown`)과 대표 원인.
    pub overall_detail: ComponentHealth,
    /// D63: 컴포넌트별 구조화된 상태 및 안정 원인 코드(D31).
    pub components: HealthComponents,
}

/// 외부 배포 대상의 헬스(#17). D30: 외부 클러스터 기본은 L1 에이전트 온리이고, L2
/// 풀스택은 옵트인이다 — 그래서 판정 규칙이 `integration_level`에 따라 갈린다
/// (`external_target_unhealthy` 참고, 2026-12-08 오너 결정).
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct DeployTargetHealth {
    /// 저장된 대상의 kubeconfig 컨텍스트.
    pub context: String,
    /// `DeployTarget::effective_integration_level()` — `"agent-only"` | `"full-stack"`.
    pub integration_level: IntegrationLevel,
    /// 그 컨텍스트로 돌린 `get_kagent_diagnostics` 결과. 실패하면 `None` + `kagent_error`.
    pub kagent: Option<KagentDiagnosticReport>,
    pub kagent_error: Option<String>,
    /// 프로브가 실패했고, 읽어낸 kubeconfig 컨텍스트 목록에 `context`가 없었다(#379).
    /// 분류(D63 `target_context_missing`)에만 쓰므로 직렬화하지 않는다.
    #[serde(skip)]
    pub context_missing: bool,
}

/// 외부 대상 프로브. 실패했을 때만 컨텍스트 목록을 읽어 `context`가 없는지 확인한다.
/// 판정은 목록으로만 하고 에러 문구는 보지 않는다. 목록을 못 읽으면 "없다"고 하지
/// 않는다(D22). colima 대상(`None`)은 아무것도 호출하지 않는다.
async fn probe_external_target<T, P, L>(
    context: Option<String>,
    probe: impl FnOnce(String) -> P,
    list_contexts: impl FnOnce() -> L,
) -> Option<(Result<T, String>, bool)>
where
    P: Future<Output = Result<T, String>>,
    L: Future<Output = Result<Vec<String>, String>>,
{
    let context = context?;
    let result = probe(context.clone()).await;
    let context_missing = result.is_err()
        && list_contexts()
            .await
            .is_ok_and(|names| !names.contains(&context));
    Some((result, context_missing))
}

#[tauri::command]
pub async fn get_system_health_summary(
    app: tauri::AppHandle,
) -> Result<SystemHealthSummary, String> {
    // 저장된 배포 대상을 먼저 읽는다 — 외부 대상일 때만 추가 프로브가 필요하므로 아래
    // join에 앞선다(로컬 파일 하나를 읽는 비용). 기존 커맨드를 그대로 써서 대상 해석이
    // 두 곳으로 갈라지지 않게 한다.
    // `get_deploy_target`가 아니라 부작용 없는 `load_deploy_target`을 쓴다 — 헬스 읽기가
    // 활성 대상 전역(`set_active`)을 덮어쓰면 동시 저장과 경쟁한다.
    let target_result = load_deploy_target(&app);
    let external = match &target_result {
        Ok(target) if !target.is_colima() => {
            Some((target.context.clone(), target.effective_integration_level()))
        }
        _ => None,
    };
    let external_context = external.as_ref().map(|(context, _)| context.clone());

    // 네 조회는 서로 무관하므로 동시에 실행한다(kagent.rs의 기존 tokio::join! 패턴과 동일).
    //
    // 지연 비용: 외부 kubectl 조회는 `kubectl_json`의 `--request-timeout=30s`를 따르고,
    // 그 플래그가 막지 못하는 대기(로그인 플러그인)는 45초에 끊는다(#403). 동시에 돌기
    // 때문에 합산되지는 않지만, 도달 불가능한 외부 클러스터는 요약 전체를 그만큼 늦춘다.
    // 헬스 요약 전용의 더 짧은 타임아웃 경로는 따로 만들지 않기로 했다 — 같은 클러스터를 두 타임아웃으로 다르게 판정하는 갈래가 생기고,
    // 느린 외부 API를 "실패"로 잘라 degraded를 지어내는 것보다 실제 결과를 기다리는
    // 편이 D22에 맞다.
    let (colima_result, guardrails_result, kagent_result, target_kagent_result) = tokio::join!(
        get_cluster_status(),
        get_guardrail_status(app.clone()),
        get_kagent_diagnostics(None),
        probe_external_target(
            external_context,
            |context| get_kagent_diagnostics(Some(context)),
            list_kubeconfig_contexts,
        ),
    );

    let (colima, colima_error) = split_result(colima_result);
    let (guardrails, guardrails_error) = split_result(guardrails_result);
    let (kagent, kagent_error) = split_result(kagent_result);

    let (deploy_target, deploy_target_error) = match (target_result, external, target_kagent_result)
    {
        (Err(e), _, _) => (None, Some(e)),
        (Ok(_), Some((context, integration_level)), Some((result, context_missing))) => {
            let (kagent, kagent_error) = split_result(result);
            (
                Some(DeployTargetHealth {
                    context,
                    integration_level,
                    kagent,
                    kagent_error,
                    context_missing,
                }),
                None,
            )
        }
        // colima 대상 — 추가 프로브 없음.
        (Ok(_), None, None) => (None, None),
        // 외부 대상인데 프로브 결과가 없거나(또는 그 반대) — 위 join 구성상 일어날 수 없다.
        // 커맨드에서 panic하지 않고, colima로 조용히 떨어뜨리지도 않는다: 무엇을 봤는지
        // 모르므로 로드 실패와 같게 취급해 degraded로 남긴다(D22).
        (Ok(_), _, _) => (
            None,
            Some("internal: deploy target probe result did not match the loaded target".into()),
        ),
    };

    let target_check = match (&deploy_target, &deploy_target_error) {
        (_, Some(_)) => TargetCheck::LoadFailed,
        (Some(target), None) => TargetCheck::External(target),
        (None, None) => TargetCheck::Colima,
    };
    let overall = derive_overall_status_with_target(
        colima.as_ref(),
        guardrails.as_ref(),
        kagent.as_ref(),
        target_check,
    );
    let target_obs = match (&deploy_target, deploy_target_error.as_deref()) {
        (_, Some(err)) => DeployTargetObservation::LoadFailed(err),
        (Some(target), None) => DeployTargetObservation::External(target),
        (None, None) => DeployTargetObservation::Colima,
    };
    let (overall_detail, components) = classify_system_health(
        colima.as_ref(),
        colima_error.as_deref(),
        guardrails.as_ref(),
        guardrails_error.as_deref(),
        kagent.as_ref(),
        kagent_error.as_deref(),
        target_obs,
    );

    let snapshot = crate::services::support_bundle::health_snapshot::HealthSnapshot::new()?;
    let summary = SystemHealthSummary {
        correlation_id: snapshot.correlation_id,
        observed_at: snapshot.observed_at,
        colima,
        colima_error,
        guardrails,
        guardrails_error,
        kagent,
        kagent_error,
        deploy_target,
        deploy_target_error,
        overall,
        overall_detail,
        components,
    };
    crate::services::support_bundle::health_snapshot::retain_summary(&summary)?;
    Ok(summary)
}

/// 조회 실패를 전체 실패로 전파하지 않기 위한 변환 — 성공/실패를 `(값, 에러메시지)`로 나눈다.
fn split_result<T>(result: Result<T, String>) -> (Option<T>, Option<String>) {
    match result {
        Ok(value) => (Some(value), None),
        Err(e) => (None, Some(e)),
    }
}

/// colima 측 파생 판정(배포 대상은 `derive_overall_status_with_target`이 합친다) —
/// 새 정책을 만들지 않고 각 하위 구조체가 이미 갖고 있는 필드만 본다.
/// - 셋 다 조회 자체가 실패하면 아무것도 판정할 수 없으므로 "unknown".
/// - 하나라도 조회 실패했거나, 조회에 성공했지만 이상 신호가 있으면 "degraded":
///   - colima: **클러스터가 떠 있을 때만** `kubernetes_active`/`mlflow_ready`/
///     `seaweedfs_ready`를 함께 요구한다 — `is_running`만 보면 "떠는 있지만 스택이
///     하나도 안 올라온" 상태가 healthy로 새는 결함이 있었다. 꺼져 있는 클러스터는
///     그 자체로 이미 `is_running=false`로 잡힌다.
///   - guardrails: `memory_pressure_level == "critical"`뿐 아니라 `"unknown"`도
///     포함한다(sysctl 실패, `measure_memory_pressure_level`이 에러 대신 `"unknown"`
///     문자열로 성공 반환한다) — 측정 못 한 값이 "healthy"로 새면 D22 위반이다.
///     같은 이유로 `thermal_state.is_none()`(NSProcessInfo 읽기 실패)도 포함한다.
///     "unknown 측정치"와 "실측된 위험 신호"를 이 필드 하나로는 구분하지 않기로
///     했다 — 구분이 필요하면 호출자가 `guardrails`/`guardrails_error`를 직접
///     본다(`overall`은 최소 판정일 뿐이다). `on_battery`는 pmset 실패 시 `false`로
///     채워지는 미검증 값이라(guardrails.rs, 다른 레인 소유— 여기서 고치지 않는다)
///     "healthy"의 근거로 쓰지 않는다(원래도 안 썼다 — 앞으로도 추가하지 않는다는
///     것을 명시).
///   - kagent: 스택의 `pod_issues_count > 0` 또는 설치된 kagent의 준비 실패를 본다.
///     **`kagent_installed == false`는
///     이상 신호가 아니다** — kagent는 옵트인 설치이므로(D30/D33) 미설치가 기본
///     상태다. 설치 안 됨을 degraded로 잡으면 kagent를 안 쓰는 대다수 설치에서
///     이 커맨드가 항상 degraded를 반환하게 된다.
/// - 셋 다 조회 성공하고 이상 신호가 하나도 없으면 "healthy".
fn derive_overall_status(
    colima: Option<&ClusterStatus>,
    guardrails: Option<&GuardrailStatus>,
    kagent: Option<&KagentDiagnosticReport>,
) -> String {
    if colima.is_none() && guardrails.is_none() && kagent.is_none() {
        return "unknown".to_string();
    }

    let any_lookup_failed = colima.is_none() || guardrails.is_none() || kagent.is_none();

    let colima_unhealthy = colima.is_some_and(|c| {
        !(c.is_running && c.kubernetes_active && c.mlflow_ready && c.seaweedfs_ready)
    });
    let guardrails_unhealthy = guardrails.is_some_and(|g| {
        g.memory_pressure_level == "critical"
            || g.memory_pressure_level == "unknown"
            || g.thermal_state.is_none()
    });
    // D22: pod_issues_count는 스택만 보므로 kagent 준비 실패도 반영한다.
    // 기존 필드만 사용하며, 미설치 예외는 유지한다. 세부 구분이 필요하면 원본 report를 본다.
    let kagent_unhealthy =
        kagent.is_some_and(|k| k.pod_issues_count > 0 || (k.kagent_installed && !k.kagent_ready));

    if any_lookup_failed || colima_unhealthy || guardrails_unhealthy || kagent_unhealthy {
        "degraded".to_string()
    } else {
        "healthy".to_string()
    }
}

/// 저장된 배포 대상이 판정에 무엇을 보태는가.
#[derive(Debug, Clone, Copy)]
enum TargetCheck<'a> {
    /// colima가 대상 — colima 측 판정이 곧 전체 판정이다(기존 동작 그대로).
    Colima,
    /// 대상 자체를 읽지 못했다 — 무엇을 검사할지 모르므로 healthy일 수 없다(D22).
    LoadFailed,
    /// 외부 대상 — `external_target_unhealthy`의 L1/L2 규칙을 따른다.
    External(&'a DeployTargetHealth),
}

/// 외부 대상의 이상 신호(D30, 2026-12-08 오너 결정).
/// - 어느 수준이든 kagent 조회 실패 → 이상(판정 근거가 없다).
/// - L1 에이전트 온리: 에이전트가 곧 통합이므로 kagent가 **설치되고 준비돼야** 정상이다.
///   스택이 없는 게 정상인 수준이라 `pod_issues_count`는 보지 않는다(MLflow/SeaweedFS
///   부재는 degraded가 아니다).
/// - L2 풀스택: colima와 같은 규칙 — `pod_issues_count > 0` 또는 설치됐는데 미준비면
///   이상, kagent 미설치는 옵트인이라 정상.
fn external_target_unhealthy(target: &DeployTargetHealth) -> bool {
    let Some(k) = target.kagent.as_ref() else {
        return true;
    };
    match target.integration_level {
        IntegrationLevel::AgentOnly => !(k.kagent_installed && k.kagent_ready),
        IntegrationLevel::FullStack => {
            k.pod_issues_count > 0 || (k.kagent_installed && !k.kagent_ready)
        }
    }
}

/// colima 측 판정(`derive_overall_status`, 변경 없음)에 배포 대상을 합친다.
/// - `unknown`은 "아무것도 관측하지 못함"일 때만 유지한다: colima 측 세 조회가 모두
///   실패했고 외부 kagent 조회도 결과가 없을 때(대상 로드 실패 포함). 외부 kagent만
///   성공했다면 관측은 있지만 나머지가 실패한 것이므로 `degraded`다 — 외부 조회 하나의
///   실패/성공이 `healthy`로 새는 경로는 없다.
/// - 그 외에는 colima 측이 degraded이거나 대상이 이상이면 `degraded`.
fn derive_overall_status_with_target(
    colima: Option<&ClusterStatus>,
    guardrails: Option<&GuardrailStatus>,
    kagent: Option<&KagentDiagnosticReport>,
    target: TargetCheck<'_>,
) -> String {
    let base = derive_overall_status(colima, guardrails, kagent);
    let (target_observed, target_unhealthy) = match target {
        TargetCheck::Colima => (false, false),
        TargetCheck::LoadFailed => (false, true),
        TargetCheck::External(t) => (t.kagent.is_some(), external_target_unhealthy(t)),
    };
    if base == "unknown" {
        return if target_observed {
            "degraded"
        } else {
            "unknown"
        }
        .to_string();
    }
    if base == "degraded" || target_unhealthy {
        "degraded".to_string()
    } else {
        "healthy".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy_colima() -> ClusterStatus {
        ClusterStatus {
            is_running: true,
            kubernetes_active: true,
            mlflow_ready: true,
            seaweedfs_ready: true,
            artifact_store_wired: true,
            mlflow_progressing: false,
            seaweedfs_progressing: false,
            stack_provisioned: true,
            stack_probe_error: None,
            status_probe_error: None,
            vm_change_error: None,
            vm_change_running: None,
            vm_change_overdue_pid: None,
            vm_change_running_seconds: None,
        }
    }

    fn healthy_guardrails() -> GuardrailStatus {
        GuardrailStatus {
            memory_pressure_level: "normal".to_string(),
            on_battery: false,
            battery_pause_enabled: false,
            training_paused: false,
            caffeinate_active: false,
            thermal_state: Some("nominal".to_string()),
            thermal_pause_enabled: false,
            resume_overrides: vec![],
            last_event: None,
        }
    }

    fn healthy_kagent() -> KagentDiagnosticReport {
        KagentDiagnosticReport {
            target_context: crate::services::process::colima_context().to_string(),
            stack_namespace: "default".to_string(),
            kagent_ready: true,
            kagent_installed: true,
            pod_issues_count: 0,
            kagent_pending_pods: 0,
            stack_pending_pods: 0,
            kagent_starting: false,
            stack_starting: false,
            recent_diagnosis: "ok".to_string(),
            recommended_action: "none".to_string(),
            active_agents: vec![],
            available_agents: vec![],
        }
    }

    #[test]
    fn all_healthy_yields_healthy() {
        let colima = healthy_colima();
        let guardrails = healthy_guardrails();
        let kagent = healthy_kagent();
        assert_eq!(
            derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
            "healthy"
        );
    }

    #[test]
    fn one_unhealthy_component_yields_degraded() {
        let colima = healthy_colima();
        let mut guardrails = healthy_guardrails();
        guardrails.memory_pressure_level = "critical".to_string();
        let kagent = healthy_kagent();
        assert_eq!(
            derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
            "degraded"
        );
    }

    #[test]
    fn one_failed_lookup_yields_degraded() {
        let colima = healthy_colima();
        let guardrails = healthy_guardrails();
        let kagent = healthy_kagent();
        for (colima, guardrails, kagent) in [
            (None, Some(&guardrails), Some(&kagent)),
            (Some(&colima), None, Some(&kagent)),
            (Some(&colima), Some(&guardrails), None),
        ] {
            assert_eq!(
                derive_overall_status(colima, guardrails, kagent),
                "degraded"
            );
        }
    }

    #[test]
    fn all_lookups_failed_yields_unknown() {
        assert_eq!(derive_overall_status(None, None, None), "unknown");
    }

    /// sysctl 실패 시 `measure_memory_pressure_level`은 Err가 아니라 `"unknown"`
    /// 문자열로 성공 반환한다(guardrails.rs) — 그 값이 healthy로 새면 안 된다(D22).
    #[test]
    fn unknown_memory_pressure_level_is_not_healthy() {
        let colima = healthy_colima();
        let mut guardrails = healthy_guardrails();
        guardrails.memory_pressure_level = "unknown".to_string();
        let kagent = healthy_kagent();
        assert_eq!(
            derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
            "degraded"
        );
    }

    /// NSProcessInfo.thermalState를 못 읽으면 `thermal_state`가 None이다 — 측정
    /// 실패를 "정상"으로 폴백하지 않는다(D22).
    #[test]
    fn missing_thermal_state_is_not_healthy() {
        let colima = healthy_colima();
        let mut guardrails = healthy_guardrails();
        guardrails.thermal_state = None;
        let kagent = healthy_kagent();
        assert_eq!(
            derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
            "degraded"
        );
    }

    /// 클러스터는 떠 있지만(`is_running=true`) 스택 컴포넌트가 하나도 준비되지
    /// 않은 상태 — `is_running`만 보면 이게 healthy로 샜다.
    #[test]
    fn cluster_running_but_stack_not_ready_is_not_healthy() {
        let mut colima = healthy_colima();
        colima.kubernetes_active = false;
        colima.mlflow_ready = false;
        colima.seaweedfs_ready = false;
        let guardrails = healthy_guardrails();
        let kagent = healthy_kagent();
        assert_eq!(
            derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
            "degraded"
        );
    }

    /// kagent는 옵트인 설치다(D30/D33) — 미설치는 이상 신호가 아니라 기본 상태이므로
    /// `pod_issues_count == 0`이면 여전히 healthy여야 한다.
    #[test]
    fn kagent_not_installed_with_no_pod_issues_is_still_healthy() {
        let colima = healthy_colima();
        let guardrails = healthy_guardrails();
        let mut kagent = healthy_kagent();
        kagent.kagent_installed = false;
        kagent.kagent_ready = false;
        kagent.pod_issues_count = 0;
        assert_eq!(
            derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
            "healthy"
        );
    }

    #[test]
    fn kagent_readiness_and_pod_issues_matrix() {
        let colima = healthy_colima();
        let guardrails = healthy_guardrails();
        for (installed, ready, issues, expected) in [
            (false, false, 0, "healthy"),
            (false, true, 0, "healthy"),
            (true, false, 0, "degraded"),
            (true, true, 0, "healthy"),
            (false, false, 1, "degraded"),
            (false, true, 1, "degraded"),
            (true, false, 1, "degraded"),
            (true, true, 1, "degraded"),
        ] {
            let mut kagent = healthy_kagent();
            kagent.kagent_installed = installed;
            kagent.kagent_ready = ready;
            kagent.pod_issues_count = issues;
            assert_eq!(
                derive_overall_status(Some(&colima), Some(&guardrails), Some(&kagent)),
                expected,
                "installed={installed}, ready={ready}, issues={issues}"
            );
        }
    }

    fn external(
        level: IntegrationLevel,
        kagent: Option<KagentDiagnosticReport>,
    ) -> DeployTargetHealth {
        let kagent_error = kagent.is_none().then(|| "kubectl timed out".to_string());
        DeployTargetHealth {
            context: "narwhal".to_string(),
            integration_level: level,
            kagent: kagent.map(|mut k| {
                k.target_context = "narwhal".to_string();
                k
            }),
            kagent_error,
            context_missing: false,
        }
    }

    fn kagent_state(installed: bool, ready: bool, issues: usize) -> KagentDiagnosticReport {
        let mut k = healthy_kagent();
        k.kagent_installed = installed;
        k.kagent_ready = ready;
        k.pod_issues_count = issues;
        k
    }

    fn verdict_with(target: TargetCheck<'_>) -> String {
        let colima = healthy_colima();
        let guardrails = healthy_guardrails();
        let kagent = healthy_kagent();
        derive_overall_status_with_target(Some(&colima), Some(&guardrails), Some(&kagent), target)
    }

    /// colima 대상이면 추가 판정이 없다 — 기존 `derive_overall_status`와 같은 값.
    #[test]
    fn colima_target_matches_colima_side_verdict() {
        let colima = healthy_colima();
        let guardrails = healthy_guardrails();
        let mut bad_kagent = healthy_kagent();
        bad_kagent.pod_issues_count = 2;
        for (c, g, k) in [
            (Some(&colima), Some(&guardrails), Some(&bad_kagent)),
            (Some(&colima), Some(&guardrails), None),
            (None, None, None),
        ] {
            assert_eq!(
                derive_overall_status_with_target(c, g, k, TargetCheck::Colima),
                derive_overall_status(c, g, k)
            );
        }
        assert_eq!(verdict_with(TargetCheck::Colima), "healthy");
    }

    /// 대상을 못 읽으면 무엇을 검사할지 모른다 — healthy로 새면 D22 위반.
    #[test]
    fn target_load_failure_is_degraded() {
        assert_eq!(verdict_with(TargetCheck::LoadFailed), "degraded");
    }

    #[test]
    fn l1_agent_only_requires_installed_and_ready_kagent() {
        for (installed, ready, issues, expected) in [
            (true, true, 0, "healthy"),
            // 스택 파드 문제는 L1에서 보지 않는다(스택이 없는 게 정상인 수준).
            (true, true, 3, "healthy"),
            (false, false, 0, "degraded"),
            (true, false, 0, "degraded"),
        ] {
            let target = external(
                IntegrationLevel::AgentOnly,
                Some(kagent_state(installed, ready, issues)),
            );
            assert_eq!(
                verdict_with(TargetCheck::External(&target)),
                expected,
                "L1 installed={installed}, ready={ready}, issues={issues}"
            );
        }
    }

    #[test]
    fn l1_kagent_lookup_failure_is_degraded() {
        let target = external(IntegrationLevel::AgentOnly, None);
        assert_eq!(verdict_with(TargetCheck::External(&target)), "degraded");
    }

    #[test]
    fn l2_full_stack_follows_colima_rules() {
        for (installed, ready, issues, expected) in [
            (true, true, 0, "healthy"),
            // 옵트인 kagent 미설치는 L2에서도 정상.
            (false, false, 0, "healthy"),
            (true, false, 0, "degraded"),
            (true, true, 1, "degraded"),
            (false, false, 1, "degraded"),
        ] {
            let target = external(
                IntegrationLevel::FullStack,
                Some(kagent_state(installed, ready, issues)),
            );
            assert_eq!(
                verdict_with(TargetCheck::External(&target)),
                expected,
                "L2 installed={installed}, ready={ready}, issues={issues}"
            );
        }
    }

    #[test]
    fn l2_kagent_lookup_failure_is_degraded() {
        let target = external(IntegrationLevel::FullStack, None);
        assert_eq!(verdict_with(TargetCheck::External(&target)), "degraded");
    }

    /// 건강한 외부 대상이 colima 측 이상을 가리지 않는다.
    #[test]
    fn healthy_external_target_does_not_mask_colima_side_degradation() {
        let mut colima = healthy_colima();
        colima.mlflow_ready = false;
        let guardrails = healthy_guardrails();
        let kagent = healthy_kagent();
        let target = external(
            IntegrationLevel::AgentOnly,
            Some(kagent_state(true, true, 0)),
        );
        assert_eq!(
            derive_overall_status_with_target(
                Some(&colima),
                Some(&guardrails),
                Some(&kagent),
                TargetCheck::External(&target),
            ),
            "degraded"
        );
    }

    /// `unknown`은 아무것도 관측하지 못했을 때만이다. 외부 kagent만 관측됐다면 degraded.
    #[test]
    fn unknown_only_when_nothing_was_observed() {
        let failed = external(IntegrationLevel::AgentOnly, None);
        let observed = external(
            IntegrationLevel::AgentOnly,
            Some(kagent_state(true, true, 0)),
        );
        for (target, expected) in [
            (TargetCheck::Colima, "unknown"),
            (TargetCheck::LoadFailed, "unknown"),
            (TargetCheck::External(&failed), "unknown"),
            (TargetCheck::External(&observed), "degraded"),
        ] {
            assert_eq!(
                derive_overall_status_with_target(None, None, None, target),
                expected,
                "{target:?}"
            );
        }
    }

    /// IPC 직렬화 형태 — 프런트(`src/types/ipc.ts`)가 kebab-case 문자열을 기대한다.
    #[test]
    fn deploy_target_health_serializes_integration_level_kebab_case() {
        let json = serde_json::to_value(external(IntegrationLevel::AgentOnly, None)).unwrap();
        assert_eq!(json["integration_level"], "agent-only");
        assert_eq!(json["context"], "narwhal");
        assert!(json["kagent"].is_null());
        assert_eq!(json["kagent_error"], "kubectl timed out");
        let json = serde_json::to_value(external(IntegrationLevel::FullStack, None)).unwrap();
        assert_eq!(json["integration_level"], "full-stack");
    }

    #[test]
    fn expanded_health_summary_preserves_support_bundle_snapshot_and_verifiers() {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut colima = healthy_colima();
        colima.is_running = false;
        colima.kubernetes_active = false;
        colima.mlflow_ready = false;
        colima.seaweedfs_ready = false;
        colima.stack_provisioned = false;
        let guardrails = healthy_guardrails();
        let mut kagent = healthy_kagent();
        kagent.kagent_installed = false;
        kagent.kagent_ready = false;

        let (overall_detail, components) = classify_system_health(
            Some(&colima),
            None,
            Some(&guardrails),
            None,
            Some(&kagent),
            None,
            DeployTargetObservation::Colima,
        );
        let snapshot =
            crate::services::support_bundle::health_snapshot::HealthSnapshot::new().unwrap();
        let summary = SystemHealthSummary {
            correlation_id: snapshot.correlation_id.clone(),
            observed_at: snapshot.observed_at.clone(),
            overall: derive_overall_status_with_target(
                Some(&colima),
                Some(&guardrails),
                Some(&kagent),
                TargetCheck::Colima,
            ),
            colima: Some(colima),
            colima_error: None,
            guardrails: Some(guardrails),
            guardrails_error: None,
            kagent: Some(kagent),
            kagent_error: None,
            deploy_target: None,
            deploy_target_error: None,
            overall_detail,
            components,
        };

        assert_eq!(summary.overall, "degraded");
        assert_eq!(
            summary.overall_detail.status,
            crate::services::health_classification::HealthState::Stopped
        );
        assert_eq!(
            summary.overall_detail.cause_code.as_deref(),
            Some("colima_stopped")
        );

        crate::services::support_bundle::health_snapshot::retain_summary(&summary).unwrap();
        let retained_json =
            crate::services::support_bundle::health_snapshot::retained(&summary.correlation_id)
                .unwrap();
        assert_eq!(
            crate::services::support_bundle::health_snapshot::from_json(retained_json.as_bytes()),
            Some(snapshot)
        );

        let dir = std::env::temp_dir().join(format!(
            "kubemetal-health-e3-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = crate::services::support_bundle::generate_support_bundle(
            &dir,
            None,
            Some(retained_json),
            crate::services::support_bundle::collect_app_os_version_info(None),
            vec![],
        )
        .unwrap();
        let rust_report = crate::services::support_bundle::verify_support_bundle_dir(
            std::path::Path::new(&bundle.bundle_dir),
            None,
        )
        .unwrap();
        assert!(rust_report.verified);
        assert_eq!(
            rust_report.health_link_status,
            crate::services::support_bundle::HealthLinkStatus::Linked
        );

        let verifier = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root")
            .join("scripts/support/verify_support_bundle.py");
        let python = crate::services::process::resolve_cli_path("python3").unwrap();
        let out = std::process::Command::new(python)
            .arg(&verifier)
            .arg(&bundle.bundle_dir)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "verify_support_bundle.py failed: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("RESULT: OK"));
        assert!(stdout.contains("health snapshot: linked"));
    }

    /// 프로브 결과와 목록 결과를 주고, 목록 호출 횟수와 "컨텍스트 없음" 판정을 돌려받는다.
    async fn probe_with(
        probe: Result<(), &str>,
        list: Result<&[&str], &str>,
    ) -> (bool, usize, Option<String>) {
        let listed = std::cell::Cell::new(0);
        let (result, missing) = probe_external_target(
            Some("narwhal".to_string()),
            |context| async move {
                assert_eq!(context, "narwhal");
                probe.map_err(str::to_string)
            },
            || {
                listed.set(listed.get() + 1);
                async move {
                    list.map(|names| names.iter().map(ToString::to_string).collect())
                        .map_err(str::to_string)
                }
            },
        )
        .await
        .expect("an external target is probed");
        (missing, listed.get(), result.err())
    }

    #[tokio::test]
    async fn a_failed_probe_of_a_context_not_in_the_list_is_context_missing() {
        for list in [&["colima-kubemetal", "narwhal-2"][..], &[]] {
            assert_eq!(
                probe_with(Err("boom"), Ok(list)).await,
                (true, 1, Some("boom".to_string()))
            );
        }
    }

    /// 인증·연결 거부·시간 초과, 그리고 "context 없음"처럼 읽히는 문구까지 — 목록에
    /// 컨텍스트가 있으면 문구와 무관하게 조회 실패다.
    #[tokio::test]
    async fn a_failed_probe_of_a_listed_context_stays_a_probe_failure() {
        for error in [
            "error: You must be logged in to the server",
            "The connection to the server 127.0.0.1:6443 was refused",
            "Unable to connect to the server: context deadline exceeded",
            "error: context \"narwhal\" does not exist",
        ] {
            assert_eq!(
                probe_with(Err(error), Ok(&["narwhal"])).await,
                (false, 1, Some(error.to_string()))
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_context_list_does_not_claim_the_context_is_gone() {
        assert_eq!(
            probe_with(Err("boom"), Err("kubectl config get-contexts failed")).await,
            (false, 1, Some("boom".to_string()))
        );
    }

    #[tokio::test]
    async fn a_successful_probe_does_not_list_contexts() {
        assert_eq!(probe_with(Ok(()), Ok(&[])).await, (false, 0, None));
    }

    #[tokio::test]
    async fn a_colima_target_neither_probes_nor_lists() {
        let calls = std::cell::Cell::new(0);
        let outcome = probe_external_target(
            None,
            |_| {
                calls.set(calls.get() + 1);
                async { Err::<(), _>("probed".to_string()) }
            },
            || {
                calls.set(calls.get() + 1);
                async { Ok(Vec::new()) }
            },
        )
        .await;
        assert!(outcome.is_none());
        assert_eq!(calls.get(), 0);
    }
}
