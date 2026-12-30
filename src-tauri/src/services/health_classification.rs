//! #17 / D63: Structured 6-state health classification (`ready`, `pending`, `warning`,
//! `failed`, `stopped`, `unknown`) with D31 stable `cause_code` and language-neutral
//! measured `cause_detail`.
//!
//! Pure classification only — performs zero CLI or filesystem I/O and derives every verdict
//! strictly from observations already gathered by `get_cluster_status`, `get_guardrail_status`,
//! and `get_kagent_diagnostics` (D22: never fabricate state).

use serde::{Deserialize, Serialize};

use crate::commands::colima::ClusterStatus;
use crate::commands::guardrails::GuardrailStatus;
use crate::commands::health::DeployTargetHealth;
use crate::commands::kagent::KagentDiagnosticReport;
use crate::services::deploy_target::IntegrationLevel;

/// D63: 6-state component and system health vocabulary.
/// Reason: collapsing stopped, starting, warning, and broken states into a single `"degraded"`
/// bucket masked actionable distinctions and left stopped/failing cards with green dots.
/// Cost: consumers reading fine-grained state must switch to `overall_detail`/`components`;
/// legacy `SystemHealthSummary.overall` remains intact for backward compatibility.
/// Escape hatch: fall back to `SystemHealthSummary.overall` (`healthy`/`degraded`/`unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Ready,
    Pending,
    Warning,
    Failed,
    Stopped,
    Unknown,
}

impl HealthState {
    /// Severity rank when at least one observation exists:
    /// `failed > warning > pending > stopped > ready` (`unknown` sits above `stopped` so an
    /// unprobed required component can never leak as `ready` or `stopped` — D22).
    const fn severity_rank(self) -> u8 {
        match self {
            Self::Ready => 0,
            Self::Stopped => 1,
            Self::Pending => 2,
            Self::Unknown => 3,
            Self::Warning => 4,
            Self::Failed => 5,
        }
    }
}

/// Per-component or overall structured verdict. `cause_code` maps to `health.cause.<code>` in
/// frontend i18n (D31); `cause_detail` carries raw technical measurements or probe errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ComponentHealth {
    pub status: HealthState,
    pub cause_code: Option<String>,
    pub cause_detail: Option<String>,
}

impl ComponentHealth {
    pub fn ready() -> Self {
        Self {
            status: HealthState::Ready,
            cause_code: None,
            cause_detail: None,
        }
    }

    pub fn unknown(cause_code: Option<&str>, cause_detail: Option<String>) -> Self {
        Self {
            status: HealthState::Unknown,
            cause_code: cause_code.map(str::to_string),
            cause_detail,
        }
    }

    pub fn with_cause(status: HealthState, code: &str, detail: Option<String>) -> Self {
        Self {
            status,
            cause_code: Some(code.to_string()),
            cause_detail: detail,
        }
    }

    /// Opt-in kagent absence on Colima or L2 full-stack is `stopped(kagent_not_installed)` at
    /// the component level without degrading overall health (D30/D33/D63).
    fn is_opt_in_uninstalled(&self) -> bool {
        self.status == HealthState::Stopped
            && self.cause_code.as_deref() == Some("kagent_not_installed")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct HealthComponents {
    pub colima: ComponentHealth,
    pub guardrails: ComponentHealth,
    pub kagent: ComponentHealth,
    pub deploy_target: Option<ComponentHealth>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KagentScope {
    Colima,
    External(IntegrationLevel),
}

#[derive(Debug, Clone, Copy)]
pub enum DeployTargetObservation<'a> {
    Colima,
    LoadFailed(&'a str),
    External(&'a DeployTargetHealth),
}

pub fn classify_colima(
    colima: Option<&ClusterStatus>,
    colima_error: Option<&str>,
    colima_kagent: Option<&KagentDiagnosticReport>,
    colima_kagent_error: Option<&str>,
) -> ComponentHealth {
    let Some(c) = colima else {
        return match colima_error {
            Some(err) => {
                ComponentHealth::with_cause(HealthState::Failed, "probe_failed", Some(err.into()))
            }
            None => ComponentHealth::unknown(None, None),
        };
    };

    if let Some(err) = &c.status_probe_error {
        return ComponentHealth::with_cause(HealthState::Failed, "probe_failed", Some(err.clone()));
    }

    if !c.is_running {
        return ComponentHealth::with_cause(HealthState::Stopped, "colima_stopped", None);
    }

    if !c.kubernetes_active {
        // `colima status` only says Kubernetes is off — nothing observes that it is starting,
        // so this is never reported as `pending` (D22).
        return ComponentHealth::with_cause(
            HealthState::Failed,
            "kubernetes_inactive",
            colima_kagent_error.map(str::to_string),
        );
    }

    if let Some(err) = &c.stack_probe_error {
        return ComponentHealth::with_cause(HealthState::Failed, "probe_failed", Some(err.clone()));
    }

    if !c.stack_provisioned {
        return ComponentHealth::with_cause(HealthState::Stopped, "stack_not_provisioned", None);
    }

    if c.mlflow_ready && c.seaweedfs_ready {
        return if !c.artifact_store_wired {
            ComponentHealth::with_cause(HealthState::Warning, "artifact_store_unwired", None)
        } else {
            ComponentHealth::ready()
        };
    }

    let every_unready_progressing =
        (c.mlflow_ready || c.mlflow_progressing) && (c.seaweedfs_ready || c.seaweedfs_progressing);

    // "Starting" also needs an observed pod list with no issues; an unobserved one is not zero.
    let readiness = format!(
        "mlflow_ready={}, seaweedfs_ready={}",
        c.mlflow_ready, c.seaweedfs_ready
    );
    // A restarted stack keeps `NewReplicaSetAvailable`, so starting pods are evidence too.
    match colima_kagent {
        Some(k) if (every_unready_progressing || k.stack_starting) && k.pod_issues_count == 0 => {
            ComponentHealth::with_cause(
                HealthState::Pending,
                "stack_starting",
                Some(format!(
                    "{readiness}, pending_pods={}",
                    k.stack_pending_pods
                )),
            )
        }
        Some(k) => ComponentHealth::with_cause(
            HealthState::Failed,
            "stack_not_ready",
            Some(format!("{readiness}, pod_issues={}", k.pod_issues_count)),
        ),
        None => {
            ComponentHealth::with_cause(HealthState::Failed, "stack_not_ready", Some(readiness))
        }
    }
}

pub fn classify_guardrails(
    guardrails: Option<&GuardrailStatus>,
    guardrails_error: Option<&str>,
) -> ComponentHealth {
    let Some(g) = guardrails else {
        return match guardrails_error {
            Some(err) => {
                ComponentHealth::with_cause(HealthState::Failed, "probe_failed", Some(err.into()))
            }
            None => ComponentHealth::unknown(None, None),
        };
    };

    if g.memory_pressure_level == "critical" {
        return ComponentHealth::with_cause(
            HealthState::Failed,
            "memory_pressure_critical",
            g.thermal_state
                .as_deref()
                .map(|t| format!("memory_pressure=critical, thermal_state={t}")),
        );
    }

    if g.memory_pressure_level == "warn" {
        let detail = match g.thermal_state.as_deref() {
            Some("nominal" | "fair") => None,
            Some(other) => Some(format!("memory_pressure=warn, thermal_state={other}")),
            None => Some("memory_pressure=warn, thermal_state=unavailable".to_string()),
        };
        return ComponentHealth::with_cause(HealthState::Warning, "memory_pressure_warn", detail);
    }

    if g.memory_pressure_level != "normal" {
        let detail = (g.memory_pressure_level != "unknown")
            .then(|| format!("memory_pressure={}", g.memory_pressure_level));
        return ComponentHealth::with_cause(
            HealthState::Warning,
            "memory_pressure_unknown",
            detail,
        );
    }

    // D28: `nominal` and `fair` are normal operating states under load; `serious`/`critical`
    // and unmeasured (`None` or unrecognized value, D22) surface as `warning`.
    match g.thermal_state.as_deref() {
        Some("nominal" | "fair") => ComponentHealth::ready(),
        Some("critical") => {
            ComponentHealth::with_cause(HealthState::Warning, "thermal_critical", None)
        }
        Some("serious") => {
            ComponentHealth::with_cause(HealthState::Warning, "thermal_serious", None)
        }
        None => ComponentHealth::with_cause(HealthState::Warning, "thermal_unavailable", None),
        Some(other) => ComponentHealth::with_cause(
            HealthState::Warning,
            "thermal_unavailable",
            Some(format!("thermal_state={other}")),
        ),
    }
}

pub fn classify_kagent(
    kagent: Option<&KagentDiagnosticReport>,
    kagent_error: Option<&str>,
    scope: KagentScope,
) -> ComponentHealth {
    let Some(k) = kagent else {
        return match kagent_error {
            Some(err) => {
                ComponentHealth::with_cause(HealthState::Failed, "probe_failed", Some(err.into()))
            }
            None => ComponentHealth::unknown(None, None),
        };
    };

    // D30 (2026-12-08 owner decision): L1 agent-only expects no MLOps stack in the external
    // cluster, so stack `pod_issues_count` applies only to Colima and External L2 full-stack.
    let checks_stack_pods = !matches!(scope, KagentScope::External(IntegrationLevel::AgentOnly));
    if checks_stack_pods && k.pod_issues_count > 0 {
        return ComponentHealth::with_cause(
            HealthState::Failed,
            "pod_issues",
            Some(k.recent_diagnosis.clone()),
        );
    }

    if !k.kagent_installed {
        return match scope {
            KagentScope::External(IntegrationLevel::AgentOnly) => ComponentHealth::with_cause(
                HealthState::Failed,
                "kagent_not_installed_l1",
                Some(format!("context={}", k.target_context)),
            ),
            KagentScope::External(IntegrationLevel::FullStack) if k.stack_pending_pods > 0 => {
                stack_pending(k)
            }
            KagentScope::Colima | KagentScope::External(IntegrationLevel::FullStack) => {
                ComponentHealth::with_cause(HealthState::Stopped, "kagent_not_installed", None)
            }
        };
    }

    if !k.kagent_ready {
        return if k.kagent_starting {
            ComponentHealth::with_cause(
                HealthState::Pending,
                "kagent_starting",
                Some(format!("pending_pods={}", k.kagent_pending_pods)),
            )
        } else {
            ComponentHealth::with_cause(
                HealthState::Failed,
                "kagent_not_ready",
                Some(format!("context={}", k.target_context)),
            )
        };
    }

    if scope == KagentScope::External(IntegrationLevel::FullStack) && k.stack_pending_pods > 0 {
        return stack_pending(k);
    }

    ComponentHealth::ready()
}

/// An L2 target with stack pods still pending is not ready, whatever kagent says (D63).
fn stack_pending(k: &KagentDiagnosticReport) -> ComponentHealth {
    ComponentHealth::with_cause(
        HealthState::Pending,
        "stack_starting",
        Some(format!("pending_pods={}", k.stack_pending_pods)),
    )
}

pub fn classify_deploy_target(target: DeployTargetObservation<'_>) -> Option<ComponentHealth> {
    match target {
        DeployTargetObservation::Colima => None,
        DeployTargetObservation::LoadFailed(err) => Some(ComponentHealth::with_cause(
            HealthState::Failed,
            "probe_failed",
            Some(err.to_string()),
        )),
        DeployTargetObservation::External(dt) if dt.context_missing => {
            Some(ComponentHealth::with_cause(
                HealthState::Failed,
                "target_context_missing",
                dt.kagent_error.clone(),
            ))
        }
        DeployTargetObservation::External(dt) => Some(classify_kagent(
            dt.kagent.as_ref(),
            dt.kagent_error.as_deref(),
            KagentScope::External(dt.integration_level),
        )),
    }
}

pub fn classify_system_health(
    colima: Option<&ClusterStatus>,
    colima_error: Option<&str>,
    guardrails: Option<&GuardrailStatus>,
    guardrails_error: Option<&str>,
    kagent: Option<&KagentDiagnosticReport>,
    kagent_error: Option<&str>,
    target: DeployTargetObservation<'_>,
) -> (ComponentHealth, HealthComponents) {
    let colima_health = classify_colima(colima, colima_error, kagent, kagent_error);
    let guardrails_health = classify_guardrails(guardrails, guardrails_error);
    let kagent_health = match (colima, kagent, kagent_error) {
        // An observed-stopped VM is why the in-cluster probe failed; without this every stopped
        // cluster would read `failed`, never `stopped`.
        (Some(c), None, Some(err)) if !c.is_running && c.status_probe_error.is_none() => {
            ComponentHealth::with_cause(
                HealthState::Stopped,
                "colima_stopped",
                Some(err.to_string()),
            )
        }
        _ => classify_kagent(kagent, kagent_error, KagentScope::Colima),
    };
    let deploy_target_health = classify_deploy_target(target);

    let target_observed = matches!(
        target,
        DeployTargetObservation::External(dt) if dt.kagent.is_some()
    );
    let any_observed =
        colima.is_some() || guardrails.is_some() || kagent.is_some() || target_observed;

    let overall_detail = if !any_observed {
        let any_error = colima_error.is_some()
            || guardrails_error.is_some()
            || kagent_error.is_some()
            || match target {
                DeployTargetObservation::Colima => false,
                DeployTargetObservation::LoadFailed(_) => true,
                DeployTargetObservation::External(dt) => dt.kagent_error.is_some(),
            };
        ComponentHealth::unknown(any_error.then_some("all_probes_failed"), None)
    } else {
        let ready_baseline = ComponentHealth::ready();
        let mut candidates = vec![&colima_health, &guardrails_health, &kagent_health];
        if let Some(dt) = deploy_target_health.as_ref() {
            candidates.push(dt);
        }

        let mut worst = &ready_baseline;
        // An uninstalled opt-in kagent counts as ready for the system verdict (D30/D63).
        for candidate in candidates
            .into_iter()
            .filter(|c| !c.is_opt_in_uninstalled())
        {
            if candidate.status.severity_rank() > worst.status.severity_rank() {
                worst = candidate;
            }
        }
        worst.clone()
    };

    let components = HealthComponents {
        colima: colima_health,
        guardrails: guardrails_health,
        kagent: kagent_health,
        deploy_target: deploy_target_health,
    };

    (overall_detail, components)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_CAUSE_CODES: &[&str] = &[
        "probe_failed",
        "target_context_missing",
        "all_probes_failed",
        "colima_stopped",
        "kubernetes_inactive",
        "stack_not_provisioned",
        "artifact_store_unwired",
        "stack_starting",
        "stack_not_ready",
        "memory_pressure_critical",
        "memory_pressure_warn",
        "memory_pressure_unknown",
        "thermal_serious",
        "thermal_critical",
        "thermal_unavailable",
        "pod_issues",
        "kagent_not_installed",
        "kagent_not_installed_l1",
        "kagent_starting",
        "kagent_not_ready",
    ];

    fn ready_colima() -> ClusterStatus {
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

    fn ready_guardrails() -> GuardrailStatus {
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

    fn ready_kagent() -> KagentDiagnosticReport {
        KagentDiagnosticReport {
            target_context: "colima-kubemetal".to_string(),
            stack_namespace: "default".to_string(),
            kagent_ready: true,
            kagent_installed: true,
            pod_issues_count: 0,
            kagent_pending_pods: 0,
            stack_pending_pods: 0,
            kagent_starting: false,
            stack_starting: false,
            recent_diagnosis: "kubectl measured: no issues".to_string(),
            recommended_action: "none".to_string(),
            active_agents: vec!["k8s-agent".to_string()],
            available_agents: vec!["k8s-agent".to_string()],
        }
    }

    #[test]
    fn colima_covers_all_six_states_and_every_branch() {
        // 1. unknown (no observation, no error)
        let h = classify_colima(None, None, None, None);
        assert_eq!(h.status, HealthState::Unknown);
        assert_eq!(h.cause_code, None);

        // 2. failed(probe_failed)
        let h = classify_colima(None, Some("colima failed"), None, None);
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("probe_failed"));
        assert_eq!(h.cause_detail.as_deref(), Some("colima failed"));

        // 3. stopped(colima_stopped)
        let mut c = ready_colima();
        c.is_running = false;
        let h = classify_colima(Some(&c), None, None, None);
        assert_eq!(h.status, HealthState::Stopped);
        assert_eq!(h.cause_code.as_deref(), Some("colima_stopped"));

        // 4a. k8s inactive is never claimed to be starting
        let mut c = ready_colima();
        c.kubernetes_active = false;
        let h = classify_colima(Some(&c), None, None, None);
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("kubernetes_inactive"));

        // 4b. failed(kubernetes_inactive) when k8s inactive and kubectl failed
        let h = classify_colima(Some(&c), None, None, Some("context missing"));
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("kubernetes_inactive"));
        assert_eq!(h.cause_detail.as_deref(), Some("context missing"));

        // 4c. a failed deploy query is a probe failure, not an unprovisioned stack
        let mut c = ready_colima();
        c.stack_provisioned = false;
        c.mlflow_ready = false;
        c.seaweedfs_ready = false;
        c.stack_probe_error = Some("connection refused".into());
        let h = classify_colima(Some(&c), None, None, None);
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("probe_failed"));

        // 5. stopped(stack_not_provisioned)
        let mut c = ready_colima();
        c.stack_provisioned = false;
        c.mlflow_ready = false;
        c.seaweedfs_ready = false;
        let h = classify_colima(Some(&c), None, None, None);
        assert_eq!(h.status, HealthState::Stopped);
        assert_eq!(h.cause_code.as_deref(), Some("stack_not_provisioned"));

        // 6. warning(artifact_store_unwired)
        let mut c = ready_colima();
        c.artifact_store_wired = false;
        let h = classify_colima(Some(&c), None, None, None);
        assert_eq!(h.status, HealthState::Warning);
        assert_eq!(h.cause_code.as_deref(), Some("artifact_store_unwired"));

        // 7. ready
        let c = ready_colima();
        let h = classify_colima(Some(&c), None, Some(&ready_kagent()), None);
        assert_eq!(h.status, HealthState::Ready);
        assert_eq!(h.cause_code, None);

        // 8. pending(stack_starting) when unready deployments are progressing and pod_issues == 0
        let mut c = ready_colima();
        c.mlflow_ready = false;
        c.mlflow_progressing = true;
        let mut k = ready_kagent();
        k.stack_pending_pods = 1;
        let h = classify_colima(Some(&c), None, Some(&k), None);
        assert_eq!(h.status, HealthState::Pending);
        assert_eq!(h.cause_code.as_deref(), Some("stack_starting"));
        assert!(h
            .cause_detail
            .as_deref()
            .unwrap()
            .contains("pending_pods=1"));

        // 9a. failed(stack_not_ready) when progressing but pod_issues_count > 0
        k.pod_issues_count = 1;
        let h = classify_colima(Some(&c), None, Some(&k), None);
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("stack_not_ready"));
        assert!(h.cause_detail.as_deref().unwrap().contains("pod_issues=1"));

        // 9a'. an unobserved pod list cannot back a "starting" claim
        let h = classify_colima(Some(&c), None, None, Some("kubectl timeout"));
        assert_eq!(h.status, HealthState::Failed);

        // 9b. failed(stack_not_ready) when one unready deployment is not progressing
        let mut c = ready_colima();
        c.mlflow_ready = false;
        c.mlflow_progressing = false;
        c.seaweedfs_ready = false;
        c.seaweedfs_progressing = true;
        let h = classify_colima(Some(&c), None, Some(&ready_kagent()), None);
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("stack_not_ready"));
    }

    #[test]
    fn guardrails_covers_ready_warning_failed_unknown_and_tampered_inputs() {
        // unknown
        assert_eq!(classify_guardrails(None, None).status, HealthState::Unknown);

        // failed(probe_failed)
        let h = classify_guardrails(None, Some("sysctl failed"));
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("probe_failed"));

        // failed(memory_pressure_critical)
        let mut g = ready_guardrails();
        g.memory_pressure_level = "critical".to_string();
        let h = classify_guardrails(Some(&g), None);
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("memory_pressure_critical"));

        // warning(memory_pressure_warn) + compound thermal detail
        g.memory_pressure_level = "warn".to_string();
        g.thermal_state = Some("serious".to_string());
        let h = classify_guardrails(Some(&g), None);
        assert_eq!(h.status, HealthState::Warning);
        assert_eq!(h.cause_code.as_deref(), Some("memory_pressure_warn"));
        assert_eq!(
            h.cause_detail.as_deref(),
            Some("memory_pressure=warn, thermal_state=serious")
        );

        // warning(memory_pressure_unknown) for "unknown" and tampered strings
        for (raw, expected_detail) in [
            ("unknown", None),
            ("corrupted", Some("memory_pressure=corrupted")),
        ] {
            let mut g = ready_guardrails();
            g.memory_pressure_level = raw.to_string();
            let h = classify_guardrails(Some(&g), None);
            assert_eq!(h.status, HealthState::Warning);
            assert_eq!(h.cause_code.as_deref(), Some("memory_pressure_unknown"));
            assert_eq!(h.cause_detail.as_deref(), expected_detail);
        }

        // ready for normal + nominal or fair (D28)
        for thermal in ["nominal", "fair"] {
            let mut g = ready_guardrails();
            g.thermal_state = Some(thermal.to_string());
            let h = classify_guardrails(Some(&g), None);
            assert_eq!(h.status, HealthState::Ready, "thermal={thermal}");
            assert_eq!(h.cause_code, None);
        }

        // warning for thermal serious, critical, None, and tampered value
        for (thermal, code, detail) in [
            (Some("serious"), "thermal_serious", None),
            (Some("critical"), "thermal_critical", None),
            (None, "thermal_unavailable", None),
            (
                Some("bogus"),
                "thermal_unavailable",
                Some("thermal_state=bogus"),
            ),
        ] {
            let mut g = ready_guardrails();
            g.thermal_state = thermal.map(str::to_string);
            let h = classify_guardrails(Some(&g), None);
            assert_eq!(h.status, HealthState::Warning);
            assert_eq!(h.cause_code.as_deref(), Some(code));
            assert_eq!(h.cause_detail.as_deref(), detail);
        }
    }

    #[test]
    fn kagent_and_deploy_target_cover_colima_l1_and_l2_rules() {
        for scope in [
            KagentScope::Colima,
            KagentScope::External(IntegrationLevel::FullStack),
            KagentScope::External(IntegrationLevel::AgentOnly),
        ] {
            assert_eq!(
                classify_kagent(None, None, scope).status,
                HealthState::Unknown
            );
            let h = classify_kagent(None, Some("kubectl timeout"), scope);
            assert_eq!(h.status, HealthState::Failed);
            assert_eq!(h.cause_code.as_deref(), Some("probe_failed"));
        }

        // Colima & L2: pod_issues_count > 0 fails even when kagent is uninstalled;
        // uninstalled without pod issues is stopped(kagent_not_installed).
        for scope in [
            KagentScope::Colima,
            KagentScope::External(IntegrationLevel::FullStack),
        ] {
            let mut k = ready_kagent();
            k.kagent_installed = false;
            k.kagent_ready = false;
            k.pod_issues_count = 2;
            k.recent_diagnosis = "Pod [mlflow] CrashLoopBackOff".to_string();
            let h = classify_kagent(Some(&k), None, scope);
            assert_eq!(h.status, HealthState::Failed);
            assert_eq!(h.cause_code.as_deref(), Some("pod_issues"));
            assert_eq!(
                h.cause_detail.as_deref(),
                Some("Pod [mlflow] CrashLoopBackOff")
            );

            k.pod_issues_count = 0;
            let h = classify_kagent(Some(&k), None, scope);
            assert_eq!(h.status, HealthState::Stopped);
            assert_eq!(h.cause_code.as_deref(), Some("kagent_not_installed"));
        }

        // L1 (D30): uninstalled is failed(kagent_not_installed_l1); stack pod_issues_count is ignored.
        let mut k = ready_kagent();
        k.target_context = "narwhal".to_string();
        k.kagent_installed = false;
        k.kagent_ready = false;
        let h = classify_kagent(
            Some(&k),
            None,
            KagentScope::External(IntegrationLevel::AgentOnly),
        );
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("kagent_not_installed_l1"));

        let mut k_l1_ready = ready_kagent();
        k_l1_ready.pod_issues_count = 4;
        let h = classify_kagent(
            Some(&k_l1_ready),
            None,
            KagentScope::External(IntegrationLevel::AgentOnly),
        );
        assert_eq!(h.status, HealthState::Ready);

        // Installed but not ready: kagent_starting -> pending, else failed(kagent_not_ready),
        // even when some pods are pending next to a failing one.
        for scope in [
            KagentScope::Colima,
            KagentScope::External(IntegrationLevel::AgentOnly),
            KagentScope::External(IntegrationLevel::FullStack),
        ] {
            let mut k = ready_kagent();
            k.kagent_ready = false;
            k.kagent_pending_pods = 2;
            k.kagent_starting = true;
            let h = classify_kagent(Some(&k), None, scope);
            assert_eq!(h.status, HealthState::Pending);
            assert_eq!(h.cause_code.as_deref(), Some("kagent_starting"));

            k.kagent_starting = false;
            let h = classify_kagent(Some(&k), None, scope);
            assert_eq!(h.status, HealthState::Failed);
            assert_eq!(h.cause_code.as_deref(), Some("kagent_not_ready"));
        }

        assert_eq!(
            classify_deploy_target(DeployTargetObservation::Colima),
            None
        );
        let load_failed =
            classify_deploy_target(DeployTargetObservation::LoadFailed("corrupt json")).unwrap();
        assert_eq!(load_failed.status, HealthState::Failed);
        assert_eq!(load_failed.cause_code.as_deref(), Some("probe_failed"));
    }

    #[test]
    fn a_target_whose_context_is_gone_has_its_own_cause_and_keeps_the_error() {
        let mut target = DeployTargetHealth {
            context: "gone".to_string(),
            integration_level: IntegrationLevel::AgentOnly,
            kagent: None,
            kagent_error: Some("raw kubectl error".to_string()),
            context_missing: true,
        };
        let h = classify_deploy_target(DeployTargetObservation::External(&target)).unwrap();
        assert_eq!(h.status, HealthState::Failed);
        assert_eq!(h.cause_code.as_deref(), Some("target_context_missing"));
        assert_eq!(h.cause_detail.as_deref(), Some("raw kubectl error"));

        target.context_missing = false;
        let h = classify_deploy_target(DeployTargetObservation::External(&target)).unwrap();
        assert_eq!(h.cause_code.as_deref(), Some("probe_failed"));
        assert_eq!(h.cause_detail.as_deref(), Some("raw kubectl error"));
    }

    #[test]
    fn overall_priority_matrix_opt_in_kagent_and_unobserved_unknown() {
        // Nothing observed -> overall_detail is Unknown (with all_probes_failed when errors exist).
        let (overall, comps) = classify_system_health(
            None,
            None,
            None,
            None,
            None,
            None,
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Unknown);
        assert_eq!(overall.cause_code, None);
        assert_eq!(comps.deploy_target, None);

        let (overall, comps) = classify_system_health(
            None,
            Some("e1"),
            None,
            Some("e2"),
            None,
            Some("e3"),
            DeployTargetObservation::LoadFailed("e4"),
        );
        assert_eq!(overall.status, HealthState::Unknown);
        assert_eq!(overall.cause_code.as_deref(), Some("all_probes_failed"));
        assert_eq!(comps.colima.status, HealthState::Failed);
        assert_eq!(comps.guardrails.status, HealthState::Failed);
        assert_eq!(comps.kagent.status, HealthState::Failed);
        assert_eq!(comps.deploy_target.unwrap().status, HealthState::Failed);

        // Opt-in kagent uninstalled on Colima and L2 does NOT lower overall from Ready to Stopped.
        let colima = ready_colima();
        let guardrails = ready_guardrails();
        let mut opt_in_kagent = ready_kagent();
        opt_in_kagent.kagent_installed = false;
        opt_in_kagent.kagent_ready = false;
        let mut external_kagent = ready_kagent();
        external_kagent.kagent_installed = false;
        external_kagent.kagent_ready = false;
        let l2_target = DeployTargetHealth {
            context: "narwhal".to_string(),
            integration_level: IntegrationLevel::FullStack,
            kagent: Some(external_kagent),
            kagent_error: None,
            context_missing: false,
        };
        let (overall, comps) = classify_system_health(
            Some(&colima),
            None,
            Some(&guardrails),
            None,
            Some(&opt_in_kagent),
            None,
            DeployTargetObservation::External(&l2_target),
        );
        assert_eq!(comps.kagent.status, HealthState::Stopped);
        assert_eq!(comps.deploy_target.unwrap().status, HealthState::Stopped);
        assert_eq!(overall.status, HealthState::Ready);

        // Colima stopped -> overall is Stopped(colima_stopped) (D63).
        let mut stopped_colima = ready_colima();
        stopped_colima.is_running = false;
        let (overall, _) = classify_system_health(
            Some(&stopped_colima),
            None,
            Some(&guardrails),
            None,
            Some(&opt_in_kagent),
            None,
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Stopped);
        assert_eq!(overall.cause_code.as_deref(), Some("colima_stopped"));

        // The real stopped-VM shape: the colima kagent probe errors, overall is still stopped.
        let (overall, comps) = classify_system_health(
            Some(&stopped_colima),
            None,
            Some(&guardrails),
            None,
            None,
            Some("connection refused"),
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Stopped);
        assert_eq!(comps.kagent.status, HealthState::Stopped);
        assert_eq!(
            comps.kagent.cause_detail.as_deref(),
            Some("connection refused")
        );

        // Priority matrix across observed states: failed > warning > pending > stopped > ready.
        let mut pending_colima = ready_colima();
        pending_colima.mlflow_ready = false;
        pending_colima.mlflow_progressing = true;

        let mut warn_guardrails = ready_guardrails();
        warn_guardrails.memory_pressure_level = "warn".to_string();

        let mut fail_kagent = ready_kagent();
        fail_kagent.pod_issues_count = 1;

        // pending > stopped (pending kagent + stopped colima)
        let mut pending_kagent = ready_kagent();
        pending_kagent.kagent_ready = false;
        pending_kagent.kagent_pending_pods = 1;
        pending_kagent.kagent_starting = true;
        let (overall, _) = classify_system_health(
            Some(&stopped_colima),
            None,
            Some(&guardrails),
            None,
            Some(&pending_kagent),
            None,
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Pending);
        assert_eq!(overall.cause_code.as_deref(), Some("kagent_starting"));

        // warning > pending
        let (overall, _) = classify_system_health(
            Some(&pending_colima),
            None,
            Some(&warn_guardrails),
            None,
            Some(&opt_in_kagent),
            None,
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Warning);
        assert_eq!(overall.cause_code.as_deref(), Some("memory_pressure_warn"));

        // failed > warning
        let (overall, _) = classify_system_health(
            Some(&pending_colima),
            None,
            Some(&warn_guardrails),
            None,
            Some(&fail_kagent),
            None,
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Failed);
        assert_eq!(overall.cause_code.as_deref(), Some("stack_not_ready"));

        // Unobserved required component (Unknown) never leaks as Ready when another component is Ready.
        let (overall, _) = classify_system_health(
            None,
            None,
            Some(&guardrails),
            None,
            Some(&opt_in_kagent),
            None,
            DeployTargetObservation::Colima,
        );
        assert_eq!(overall.status, HealthState::Unknown);
    }

    /// Every `HealthState` variant and every `cause_code` emitted here must have matching
    /// `health.state.*` and `health.cause.*` keys in both `ko` and `en` in `translations.ts`.
    #[test]
    fn every_health_state_and_cause_code_is_translated_in_ko_and_en() {
        const TRANSLATIONS: &str = include_str!("../../../src/i18n/translations.ts");
        let (ko_section, en_section) = TRANSLATIONS
            .split_once("  en: {")
            .expect("translations.ts must contain ko and en sections");

        for state in [
            "ready", "pending", "warning", "failed", "stopped", "unknown",
        ] {
            let needle = format!("'health.state.{state}':");
            assert!(
                ko_section.contains(&needle),
                "missing Korean key {needle} in translations.ts"
            );
            assert!(
                en_section.contains(&needle),
                "missing English key {needle} in translations.ts"
            );
        }

        for code in ALL_CAUSE_CODES {
            let needle = format!("'health.cause.{code}':");
            assert!(
                ko_section.contains(&needle),
                "missing Korean key {needle} in translations.ts"
            );
            assert!(
                en_section.contains(&needle),
                "missing English key {needle} in translations.ts"
            );
        }
    }

    #[test]
    fn a_colima_stopped_by_evidence_takes_its_kagent_error_with_it_but_a_probe_error_does_not() {
        let mut c = ready_colima();
        c.is_running = false;
        c.kubernetes_active = false;
        c.status_probe_error = Some("colima status exited 1: boom".into());
        let (overall, components) = classify_system_health(
            Some(&c),
            None,
            None,
            None,
            None,
            Some("kubectl timeout"),
            DeployTargetObservation::Colima,
        );
        assert_eq!(components.colima.status, HealthState::Failed);
        assert_eq!(
            components.colima.cause_code.as_deref(),
            Some("probe_failed")
        );
        assert_eq!(components.kagent.status, HealthState::Failed);
        assert_eq!(
            components.kagent.cause_code.as_deref(),
            Some("probe_failed")
        );
        assert_eq!(overall.status, HealthState::Failed);
    }

    #[test]
    fn restarted_stack_with_completed_rollout_is_pending_while_pods_start() {
        let mut c = ready_colima();
        c.mlflow_ready = false;
        c.seaweedfs_ready = false;
        let mut k = ready_kagent();
        k.stack_pending_pods = 2;
        k.stack_starting = true;
        let h = classify_colima(Some(&c), None, Some(&k), None);
        assert_eq!(h.status, HealthState::Pending);
        assert_eq!(h.cause_code.as_deref(), Some("stack_starting"));

        k.pod_issues_count = 1;
        let h = classify_colima(Some(&c), None, Some(&k), None);
        assert_eq!(h.status, HealthState::Failed);
    }

    #[test]
    fn full_stack_target_with_pending_stack_pods_is_never_ready() {
        let full = KagentScope::External(IntegrationLevel::FullStack);
        for installed in [true, false] {
            let mut k = ready_kagent();
            k.kagent_installed = installed;
            k.kagent_ready = installed;
            k.stack_pending_pods = 1;
            let h = classify_kagent(Some(&k), None, full);
            assert_eq!(h.status, HealthState::Pending, "installed={installed}");
            assert_eq!(h.cause_code.as_deref(), Some("stack_starting"));
        }
        let mut k = ready_kagent();
        k.stack_pending_pods = 1;
        let l1 = KagentScope::External(IntegrationLevel::AgentOnly);
        assert_eq!(
            classify_kagent(Some(&k), None, l1).status,
            HealthState::Ready
        );
    }
}
