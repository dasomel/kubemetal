use crate::services::ports;
use crate::services::process::external_command;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::State;
use tokio::process::Child;

mod external;
mod owner;
mod proof;
pub mod status;
pub(crate) mod target;

/// A `kubectl port-forward` with what it was started for (#387). The saved deploy target can
/// change while the process runs, so it is never a substitute for these fields.
pub struct Forward {
    context: String,
    namespace: String,
    port: u16,
    child: Child,
    /// The child has said it listens on `port`. Until then it is tracked only to be ended.
    proven: bool,
}

impl Forward {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[derive(Default)]
pub struct PortForwardState {
    /// Held while a port is chosen and its forward started, and while forwards are stopped:
    /// two starts at once would choose one port, or replace a child without ending it.
    launch: tokio::sync::Mutex<()>,
    /// 대시보드가 켜고 끄는 스택 포워드. 대상은 저장된 배포 대상(D26) 하나다.
    pub jobs: Mutex<HashMap<&'static str, Forward>>,
    /// kagent 패널이 보고 있는 컨텍스트별 kagent UI 포워드(컨텍스트 → 포워드).
    ///
    /// 대시보드 수명주기와 분리한 이유: kagent 패널은 클러스터를 옮겨 다니며 보는 화면이라
    /// "지금 보고 있는 클러스터의 UI"가 필요한데, 대시보드의 시작/정지 버튼이 다른 탭의
    /// 일시적 선택값에 의존하면 보이지 않는 결합이 생긴다. `jobs`의 포워드가 같은 컨텍스트로
    /// 시작된 것이면 여기에 새로 만들지 않고 그것을 재사용한다.
    pub kagent_ui: Mutex<HashMap<String, Forward>>,
    /// Set by `end_all`: nothing is started after it.
    exiting: AtomicBool,
}

impl PortForwardState {
    /// The forwards belong to the app: a normal exit ends them. Synchronous, for the exit event.
    pub fn end_all(&self) {
        // Before the maps are locked: `start_tracked` reads it under their lock.
        self.exiting.store(true, Ordering::SeqCst);
        if let Ok(mut jobs) = self.jobs.lock() {
            for forward in jobs.values_mut() {
                let _ = forward.child.start_kill();
            }
        }
        if let Ok(mut temporary) = self.kagent_ui.lock() {
            for forward in temporary.values_mut() {
                let _ = forward.child.start_kill();
            }
        }
    }

    fn tracked_pids(&self) -> Result<Vec<u32>, String> {
        let jobs = self.jobs.lock().map_err(|e| e.to_string())?;
        let temporary = self.kagent_ui.lock().map_err(|e| e.to_string())?;
        Ok(jobs
            .values()
            .chain(temporary.values())
            .filter_map(|f| f.child.id())
            .collect())
    }
}

/// Marks the forward proven if its child is still running.
fn confirm<K: std::hash::Hash + Eq + std::borrow::Borrow<Q>, Q: std::hash::Hash + Eq + ?Sized>(
    forwards: &Mutex<HashMap<K, Forward>>,
    key: &Q,
) -> Result<bool, String> {
    let mut guard = forwards.lock().map_err(|e| e.to_string())?;
    Ok(guard.get_mut(key).is_some_and(|forward| {
        forward.proven = forward.alive();
        forward.proven
    }))
}

/// Starts a child and tracks it in one step under the map's lock, so that an exit of the app
/// either finds it or keeps it from being started.
fn start_tracked<K: std::hash::Hash + Eq>(
    state: &PortForwardState,
    forwards: &Mutex<HashMap<K, Forward>>,
    key: K,
    (context, namespace, port): (&str, &str, u16),
    spawn: impl FnOnce() -> Result<Child, String>,
) -> Result<proof::Proof, String> {
    // Held from before the child exists until it is in the map.
    let mut forwards = forwards.lock().map_err(|e| e.to_string())?;
    if state.exiting.load(Ordering::SeqCst) {
        return Err("Port forwarding was not started: the app is closing".to_string());
    }
    let mut child = spawn()?;
    let proof = proof::watch(&mut child, port);
    let forward = Forward {
        context: context.to_string(),
        namespace: namespace.to_string(),
        port,
        child,
        proven: false,
    };
    forwards.insert(key, forward);
    Ok(proof)
}

/// (레지스트리 키, k8s 대상, 네임스페이스, 클러스터 쪽 포트).
///
/// **호스트 포트는 여기 없다** — 기동 시점에 `services::ports`가 비어 있는 것을 골라
/// 배정한다(D1 개정: 표의 숫자는 우선 시도값이지 보장이 아니다). 키는 `ports::SPECS`에
/// 있어야 하며 `jobs_keys_are_registered` 테스트가 그 일치를 고정한다.
///
/// 네임스페이스가 `None`이면 배포 대상의 네임스페이스(D26: colima=`default`,
/// 외부=`kubemetal`)를 쓰고, `Some`이면 그 값을 쓴다. kagent은 대상과 무관하게 자기
/// 네임스페이스에 설치되므로 고정이다 — 예전에는 모든 잡에 대상 네임스페이스를 넘겨
/// `-n default svc/kagent-ui`가 되었고, 그 서비스는 거기 없어서 이 잡은 **항상 실패했다**
/// (실측 2026-08-06: `kagent-ui(:8090) not responding`). Makefile은 처음부터 `-n kagent`였다.
const JOBS: [(&str, &str, Option<&str>, u16); 5] = [
    ("mlflow", "svc/mlflow", None, 5000),
    ("seaweedfs-s3", "svc/seaweedfs", None, 8333),
    ("seaweedfs-filer", "svc/seaweedfs", None, 8888),
    ("prefect", "svc/prefect", None, 4200),
    ("kagent-ui", "svc/kagent-ui", Some("kagent"), 8080),
];

/// `curl -m 2`로 로컬 포트가 응답하는지 확인. HTTP 상태코드와 무관하게 000(연결 실패)만
/// 아니면 포워드가 살아있다고 판단한다(SeaweedFS S3 API는 403/400을 정상 응답).
async fn check_port_alive(host_port: &str) -> bool {
    let url = format!("http://127.0.0.1:{host_port}");
    let Ok(mut cmd) = external_command("curl") else {
        return false;
    };
    match cmd
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-m",
            "2",
            &url,
        ])
        .output()
        .await
    {
        Ok(out) => {
            let code = String::from_utf8_lossy(&out.stdout);
            let code = code.trim();
            !code.is_empty() && code != "000"
        }
        Err(_) => false,
    }
}

/// MLflow's forward was started and passed the probe.
fn mlflow_answers(chosen: &[(&str, u16)], failed: &[(&str, u16)]) -> bool {
    let is_mlflow = |(key, _): &(&str, u16)| *key == "mlflow";
    chosen.iter().any(is_mlflow) && !failed.iter().any(is_mlflow)
}

fn spawn_kubectl(
    context: &str,
    namespace: &str,
    service: &str,
    port: u16,
    cluster_port: u16,
) -> Result<Child, String> {
    external_command("kubectl")?
        .args([
            "--context",
            context,
            "port-forward",
            "-n",
            namespace,
            service,
        ])
        .arg(format!("{port}:{cluster_port}"))
        // `proof::watch` reads both for as long as the forward runs: the readiness line on
        // stdout, and on stderr the reason a bind failed (D22).
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("port-forward to {service} on [{context}] failed to start: {e}"))
}

/// What `launch_dashboard` started: each service's host port, and those that did not prove
/// themselves, with the reason.
struct Launched {
    chosen: Vec<(&'static str, u16)>,
    failed: Vec<(&'static str, u16, String)>,
}

/// Replaces the dashboard forwards with ones to `context`. `prepare` runs once the old ones
/// are gone.
#[allow(clippy::too_many_arguments)]
async fn launch_dashboard<F: std::future::Future<Output = bool>>(
    state: &PortForwardState,
    context: &str,
    namespace: &str,
    prepare: impl std::future::Future<Output = Result<(), String>>,
    assign: impl Fn(&str) -> Result<u16, String>,
    spawn: impl Fn(&str, &str, &str, u16, u16) -> Result<Child, String>,
    answers: impl Fn(u16) -> F,
    limit: Duration,
) -> Result<Launched, String> {
    let _launch = state.launch.lock().await;

    // 1. 이전 세션에서 남은 우리 자식이 있으면 먼저 정리(재시작 케이스).
    end_jobs(state).await?;
    prepare.await?;

    // 3. 호스트 포트 배정 후 신규 spawn.
    //    배정은 반드시 위의 reap 이후다 — 우리 자신의 잔여 포워드를 정리하기 전에 검사하면
    //    스스로를 충돌로 오인해 매번 대체 포트로 밀려난다.
    let mut started = Vec::new();
    for (key, svc, job_ns, target_port) in JOBS {
        let ns = job_ns.unwrap_or(namespace);
        let launched = assign(key).and_then(|port| {
            let spawn = || spawn(context, ns, svc, port, target_port);
            let proof = start_tracked(state, &state.jobs, key, (context, ns, port), spawn)?;
            Ok((key, port, proof))
        });
        match launched {
            Ok(launched) => started.push(launched),
            Err(e) => {
                end_jobs(state).await?;
                return Err(e);
            }
        }
    }

    // 4. 성공 검증: 각 자식이 스스로 "Forwarding from"을 말한 뒤에만 포트를 확인한다.
    let deadline = tokio::time::Instant::now() + limit;
    let mut chosen = Vec::new();
    let mut failed = Vec::new();
    for (key, port, proof) in started {
        chosen.push((key, port));
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let reason = match proof.wait(left).await {
            Err(reason) => Some(reason),
            Ok(()) if !answers(port).await => Some("the port does not answer".to_string()),
            Ok(()) if !confirm(&state.jobs, key)? => Some("the process ended".to_string()),
            Ok(()) => None,
        };
        if let Some(reason) = reason {
            failed.push((key, port, reason));
        }
    }

    let mut dead: Vec<Child> = Vec::new();
    {
        let mut guard = state.jobs.lock().map_err(|e| e.to_string())?;
        for (key, _, _) in &failed {
            if let Some(forward) = guard.remove(key) {
                dead.push(forward.child);
            }
        }
    }
    for mut child in dead {
        let _ = child.kill().await;
    }
    Ok(Launched { chosen, failed })
}

async fn end_jobs(state: &PortForwardState) -> Result<usize, String> {
    let children: Vec<Child> = {
        let mut guard = state.jobs.lock().map_err(|e| e.to_string())?;
        guard.drain().map(|(_, f)| f.child).collect()
    };
    let count = children.len();
    for mut child in children {
        let _ = child.kill().await;
    }
    Ok(count)
}

/// 외부(셸 nohup, `make forward`, 앱 crash)에서 남은 포워드 중 앱이 대신해도 되는 것만
/// 끝낸다 — 기준은 `external::candidates`와 `owner::end_owned`.
async fn reap_external_port_forwards(
    state: &PortForwardState,
    context: &str,
    namespace: &str,
) -> Result<usize, String> {
    let processes = external::processes().await?;
    let candidates = external::candidates(&processes, context, namespace, &state.tracked_pids()?);
    Ok(owner::end_owned(&candidates, &owner::Me::this()).await)
}

/// The end of a Start or Stop message when it ended forwards the app did not track, such as
/// `make forward`.
fn ended_note(untracked: usize) -> String {
    match untracked {
        0 => String::new(),
        n => format!(" ({n} port-forward(s) this app did not track were ended)"),
    }
}

/// What Start did, in words, and whether MLflow's forward passed. `prepare` returns how many
/// forwards this app did not track it ended: every outcome after that says so.
#[allow(clippy::too_many_arguments)]
async fn start_dashboard<F: std::future::Future<Output = bool>>(
    state: &PortForwardState,
    context: &str,
    namespace: &str,
    prepare: impl std::future::Future<Output = Result<usize, String>>,
    assign: impl Fn(&str) -> Result<u16, String>,
    spawn: impl Fn(&str, &str, &str, u16, u16) -> Result<Child, String>,
    answers: impl Fn(u16) -> F,
    limit: Duration,
) -> (Result<String, String>, bool) {
    let ended = AtomicUsize::new(0);
    let prepare = async {
        ended.store(prepare.await?, Ordering::Relaxed);
        Ok(())
    };
    let launched = launch_dashboard(
        state, context, namespace, prepare, assign, spawn, answers, limit,
    )
    .await;

    let mut mlflow = false;
    let outcome = launched.and_then(|Launched { chosen, failed }| {
        let failed_ports: Vec<(&str, u16)> = failed.iter().map(|(k, p, _)| (*k, *p)).collect();
        mlflow = mlflow_answers(&chosen, &failed_ports);

        if !failed.is_empty() {
            let detail = failed
                .iter()
                .map(|(key, port, reason)| format!("{key}(:{port}) not responding ({reason})"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Port forwarding partially failed: {detail} (remaining ports started normally)"
            ));
        }

        // 대체 포트가 선택됐으면 조용히 넘어가지 않는다 — 사용자의 북마크나 레포에 박힌
        // `.dvc/config`는 D1 포트를 가정하고 있을 수 있다.
        let moved: Vec<String> = chosen
            .iter()
            .filter(|(key, port)| *port != ports::preferred_for(key))
            .map(|(key, port)| format!("{key}: {} → {port}", ports::preferred_for(key)))
            .collect();

        let mut msg = "Port forwarding started.".to_string();
        if !moved.is_empty() {
            msg.push_str(&format!(
                " Host port(s) in use, moved: {}.",
                moved.join(", ")
            ));
        }
        Ok(msg)
    });
    let note = ended_note(ended.load(Ordering::Relaxed));
    let outcome = outcome
        .map(|msg| msg + &note)
        .map_err(|error| error + &note);
    (outcome, mlflow)
}

#[tauri::command]
pub async fn start_port_forward(
    app: tauri::AppHandle,
    state: State<'_, PortForwardState>,
) -> Result<String, String> {
    let target = crate::commands::deploy_target::load_deploy_target(&app)?;
    let prepare = async {
        // 2. 잔여 외부 포워드를 인수 — 이 배포 대상의 것만.
        let reaped =
            reap_external_port_forwards(&state, &target.context, &target.namespace).await?;
        if reaped > 0 {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
        // 2-a. 방금 정리한 포워드가 D1 포트를 아직 놓지 않았을 수 있다. 그 상태로 배정하면
        //      "우리가 쓰던 포트"를 남의 것으로 오인해 재시작마다 포트가 한 칸씩 밀린다
        //      (포트 크리프). 우선 포트가 전부 풀릴 때까지 짧게 기다린 뒤 배정한다 —
        //      진짜로 남이 점유한 경우에는 이 대기가 끝나고 그대로 대체 포트로 간다.
        for _ in 0..10 {
            if JOBS
                .iter()
                .all(|(key, _, _, _)| ports::is_port_free(ports::preferred_for(key)))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(reaped)
    };
    let (outcome, mlflow) = start_dashboard(
        &state,
        &target.context,
        &target.namespace,
        prepare,
        ports::assign,
        spawn_kubectl,
        |port| async move { check_port_alive(&port.to_string()).await },
        proof::READY_LIMIT,
    )
    .await;

    // D69: also when another service failed.
    if mlflow {
        crate::services::mlx_lifecycle::mlflow_convergence::spawn(app);
    }
    outcome
}

/// kagent 패널이 보고 있는 컨텍스트의 kagent UI로 포워딩하고 그 URL을 돌려준다.
///
/// 이 커맨드가 따로 있는 이유는 D33과 같은 결함을 막기 위해서다 — 패널의 kubeconfig
/// 선택기가 진단·에이전트 토글·설치에는 반영되는데 "UI 열기"만 저장된 배포 대상을 보면,
/// 한 화면에 "어느 클러스터인가"가 두 개 생긴다(실측 2026-08-07: 카카오를 보면서 열었는데
/// colima UI가 떴다). 대시보드의 포워딩 수명주기는 배포 대상 기준으로 그대로 두고,
/// 여기서만 컨텍스트별 임시 포워드를 관리한다.
#[tauri::command]
pub async fn open_kagent_ui(
    state: State<'_, PortForwardState>,
    context: String,
) -> Result<String, String> {
    let spec = ports::SPECS
        .iter()
        .find(|s| s.key == "kagent-ui")
        .ok_or("kagent-ui spec missing")?;
    kagent_ui_url(
        &state,
        context,
        (spec.preferred, spec.range_end),
        proof::READY_LIMIT,
        |port| async move { check_port_alive(&port.to_string()).await },
        |context, port| spawn_kubectl(context, "kagent", "svc/kagent-ui", port, 8080),
    )
    .await
}

/// The port of the forward under `key` if it was started for `context` and is still running.
fn running<K: std::hash::Hash + Eq + std::borrow::Borrow<str>>(
    forwards: &Mutex<HashMap<K, Forward>>,
    key: &str,
    context: &str,
) -> Result<Option<u16>, String> {
    Ok(forwards
        .lock()
        .map_err(|e| e.to_string())?
        .get_mut(key)
        .filter(|f| f.context == context)
        .and_then(|f| f.alive().then_some(f.port)))
}

async fn kagent_ui_url<F: std::future::Future<Output = bool>>(
    state: &PortForwardState,
    context: String,
    range: (u16, u16),
    limit: Duration,
    answers: impl Fn(u16) -> F,
    spawn: impl FnOnce(&str, u16) -> Result<Child, String>,
) -> Result<String, String> {
    let url_of = |port: u16| format!("http://127.0.0.1:{port}");
    let _launch = state.launch.lock().await;

    // 1. 이 컨텍스트로 시작된 대시보드 포워드가 살아 있고 응답하면 재사용한다. 저장된 배포
    //    대상은 보지 않는다 — 대상을 바꿔 저장해도 포워드는 시작할 때의 클러스터로 향한다(#387).
    //    응답하지 않아도 사용자가 켠 것이므로 끊지 않고 따로 띄운다.
    if let Some(port) = running(&state.jobs, "kagent-ui", &context)? {
        if answers(port).await && running(&state.jobs, "kagent-ui", &context)?.is_some() {
            return Ok(url_of(port));
        }
    }

    // 2. 이 컨텍스트로 이미 띄워둔 임시 포워드가 살아 있고 응답하면 재사용, 아니면 끝낸다.
    if let Some(port) = running(&state.kagent_ui, &context, &context)? {
        if answers(port).await && running(&state.kagent_ui, &context, &context)?.is_some() {
            return Ok(url_of(port));
        }
    }
    end_temporary(state, &context).await?;

    // 3. 새 포워드. 대시보드 포워드가 쓰는 포트는 `find_free_port`가 자연히 건너뛴다.
    let (preferred, range_end) = range;
    let port = ports::find_free_port(preferred, range_end)?;

    let proof = start_tracked(
        state,
        &state.kagent_ui,
        context.clone(),
        (&context, "kagent", port),
        || spawn(&context, port),
    )?;

    // 기동 확인 — 그 자식이 직접 말하고, 응답하고, 살아 있어야 한다(D22).
    let reason = match proof.wait(limit).await {
        Err(reason) => Some(reason),
        Ok(()) if !answers(port).await => Some("the port does not answer".to_string()),
        Ok(()) if !confirm(&state.kagent_ui, context.as_str())? => {
            Some("the process ended".to_string())
        }
        Ok(()) => None,
    };
    if let Some(reason) = reason {
        end_temporary(state, &context).await?;
        return Err(format!(
            "kagent UI on context [{context}] is not responding at :{port} ({reason}). \
             Verify kagent is installed there (kubectl --context {context} get svc kagent-ui -n kagent)."
        ));
    }

    Ok(url_of(port))
}

/// Dropping the child would leave kubectl running with nothing that can stop it.
async fn end_temporary(state: &PortForwardState, context: &str) -> Result<(), String> {
    let forward = state
        .kagent_ui
        .lock()
        .map_err(|e| e.to_string())?
        .remove(context);
    if let Some(mut forward) = forward {
        let _ = forward.child.kill().await;
    }
    Ok(())
}

/// Kills every forward this app tracks, whatever context it was started for, then runs
/// `untracked`, which ends others. Returns both counts. Waits for a start in progress, so that
/// nothing it starts is left behind.
async fn stop_forwards(
    state: &PortForwardState,
    untracked: impl std::future::Future<Output = Result<usize, String>>,
) -> Result<(usize, usize), String> {
    let _launch = state.launch.lock().await;
    let jobs = end_jobs(state).await?;
    // kagent 패널이 다른 컨텍스트로 띄운 임시 포워드도 함께 정리한다 — 수명주기는 분리돼
    // 있어도 "정지"는 앱이 띄운 것을 남기지 않는다는 뜻이어야 한다. 남겨두면 세션 사이로
    // 새어 나가고, 그건 원격 클러스터로 향한 프로세스라 더 나쁘다.
    let ad_hoc: Vec<Child> = {
        let mut guard = state.kagent_ui.lock().map_err(|e| e.to_string())?;
        guard.drain().map(|(_, f)| f.child).collect()
    };
    let count = jobs + ad_hoc.len();
    for mut child in ad_hoc {
        let _ = child.kill().await;
    }
    Ok((count, untracked.await?))
}

fn stopped_message(tracked: usize, untracked: usize) -> String {
    let total = tracked + untracked;
    let note = ended_note(untracked);
    format!("Port forwarding stopped. ({total} process(es) cleaned up){note}")
}

#[tauri::command]
pub async fn stop_port_forward(
    app: tauri::AppHandle,
    state: State<'_, PortForwardState>,
) -> Result<String, String> {
    // "정지는 항상 통한다" — 우리가 추적하지 못한 외부 매칭 포워드도 함께 정리하되,
    // 배포 대상 컨텍스트로 한정한다(kagent 패널이 다른 클러스터로 띄운 UI 포워드는 별도 관리).
    let untracked = async {
        let target = crate::commands::deploy_target::load_deploy_target(&app)?;
        reap_external_port_forwards(&state, &target.context, &target.namespace).await
    };
    let (tracked, untracked) = stop_forwards(&state, untracked).await?;
    Ok(stopped_message(tracked, untracked))
}

#[cfg(test)]
mod context_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mlflow_answers_only_when_its_own_forward_passed() {
        let chosen = [("mlflow", 1), ("prefect", 2)];
        assert!(mlflow_answers(&chosen, &[]));
        assert!(mlflow_answers(&chosen, &[("prefect", 2)]));
        assert!(!mlflow_answers(&chosen, &[("mlflow", 1)]));
        assert!(!mlflow_answers(&[("prefect", 2)], &[]));
    }

    /// 호스트 포트의 단일 출처는 `services::ports`다. JOBS에 레지스트리에 없는 키가 생기면
    /// `assign`이 런타임에 실패하므로, 컴파일 타임 대신 여기서 잡는다.
    #[test]
    fn jobs_keys_are_registered() {
        for (key, _svc, _ns, _target) in JOBS {
            assert!(
                ports::SPECS.iter().any(|s| s.key == key),
                "JOBS key [{key}] is missing from services::ports::SPECS"
            );
        }
    }

    /// 프런트의 `PORT_FORWARD_TOTAL`(lib/forwards.ts)이 이 배열 길이와 어긋나면 진행률이
    /// 거짓말을 한다 — 예전에 실제로 어긋났다.
    #[test]
    fn jobs_count_matches_frontend_total() {
        let ts = include_str!("../../../src/lib/forwards.ts");
        let declared = ts
            .lines()
            .find_map(|l| l.split("PORT_FORWARD_TOTAL = ").nth(1))
            .and_then(|rest| {
                rest.trim_start()
                    .split(|c: char| !c.is_ascii_digit())
                    .find(|s| !s.is_empty())
                    .and_then(|n| n.parse::<usize>().ok())
            })
            .expect("PORT_FORWARD_TOTAL not found in lib/forwards.ts");
        assert_eq!(
            declared,
            JOBS.len(),
            "PORT_FORWARD_TOTAL must match JOBS length"
        );
    }
}
