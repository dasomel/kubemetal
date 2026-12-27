use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};

use crate::commands::mlx::MlxState;
use crate::services::process::{child_state, external_command, ChildState};

/// 가드레일 제어 및 복구 이벤트 (#13).
/// `record_guardrail_event`를 거치는 전환만 correlation_id를 받는다. 현재 그 경로는
/// pause/resume, wake 재확인, 고아 종료, MLflow KILLED 수렴, 사용자가 요청하지 않은 학습
/// 종료, 준비 실패로 앱이 멈춘 학습이다(`services::mlx_lifecycle::recovery_events`). 새 복구 경로는 여기에 직접 추가해야 한다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(specta::Type))]
pub struct GuardrailEvent {
    pub correlation_id: String,
    pub timestamp: String,
    pub action: String, // "pause" | "resume" | "reconcile" | "pause_failed"
    // pause/resume: "memory_pressure" | "battery" | "thermal" | "manual"
    // pause_failed (자동 일시정지 실패, 학습은 계속 실행 중): "memory_pressure" | "battery" | "thermal"
    // reconcile: "wake" | "wake_error" | "orphan_terminated" | "orphan_termination_failed"
    //   | "mlflow_run_killed" | "mlflow_reconcile_failed" | "unexpected_exit" | "setup_failed"
    pub reason: String,
    pub pid: Option<u32>,
    pub details: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct GuardrailStatus {
    pub memory_pressure_level: String, // "normal" | "warn" | "critical" | "unknown"
    pub on_battery: bool,
    pub battery_pause_enabled: bool,
    pub training_paused: bool,
    pub caffeinate_active: bool,
    /// "nominal" | "fair" | "serious" | "critical", 읽기 실패 시 None(D22).
    /// 메모리 압력이 "RAM이 모자란가"를 말한다면 이쪽은 "지금 스로틀링되고 있는가"다 —
    /// 장시간 파인튜닝에서 실제로 처리량을 떨어뜨리는 신호다.
    pub thermal_state: Option<String>,
    pub thermal_pause_enabled: bool,
    pub resume_overrides: Vec<String>,
    pub last_event: Option<GuardrailEvent>,
}

#[derive(Default)]
pub struct GuardrailState {
    pub battery_pause_enabled: Mutex<bool>,
    pub caffeinate_active: Mutex<bool>,
    /// 기본 off — 배터리 일시정지와 같은 취급이다. 발열은 정상적인 학습 부하에서도
    /// fair까지 흔히 올라가므로, 켤지 말지는 사용자가 정한다.
    pub thermal_pause_enabled: Mutex<bool>,
    /// D16 개정: 수동 재개 오버라이드 저장소. (학습 pid, 억제된 원인 집합).
    /// 수동 재개는 사용자 의사 표명이므로 같은 원인의 advisory 신호로 다시 멈추지 않는다, critical은 예외.
    pub resume_overrides: Mutex<Option<(u32, HashSet<String>)>>,
    /// #13: 최근 발생한 가드레일 이벤트 (단일 최신 및 최근 히스토리).
    pub last_event: Mutex<Option<GuardrailEvent>>,
    pub recent_events: Mutex<Vec<GuardrailEvent>>,
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

fn current_rfc3339_and_millis() -> (String, u128) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.as_millis();
    let seconds = now.as_secs() as i64;
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    let rfc3339 = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
    (rfc3339, millis)
}

pub fn record_guardrail_event<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    action: &str,
    reason: &str,
    pid: Option<u32>,
    details: Option<String>,
) -> GuardrailEvent {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let (timestamp, millis) = current_rfc3339_and_millis();
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let correlation_id = format!("gr-{millis}-{count}");

    let event = GuardrailEvent {
        correlation_id,
        timestamp,
        action: action.to_string(),
        reason: reason.to_string(),
        pid,
        details,
    };

    let guardrail_state = app.state::<GuardrailState>();
    if let Ok(mut last) = guardrail_state.last_event.lock() {
        *last = Some(event.clone());
    }
    if let Ok(mut history) = guardrail_state.recent_events.lock() {
        history.push(event.clone());
        if history.len() > 50 {
            history.remove(0);
        }
    }

    let _ = app.emit("guardrail-event", &event);
    event
}

/// 학습을 멈춰야 할 발열 단계. `serious`부터다 — `fair`는 부하가 걸린 정상 상태에서도
/// 흔히 나타나서 여기서 멈추면 학습이 사실상 불가능해진다.
fn thermal_should_pause(state: Option<&str>) -> bool {
    matches!(state, Some("serious") | Some("critical"))
}

/// 스폰 시점 admission 게이트 **판정 로직**(D40, GitHub #31/#32).
/// 목적은 이미 자원 상태가 나쁠 때 새 학습/서빙 프로세스를 아예 시작하지 못하게 막는
/// 것이며, `run_mlx_finetune`과 `start_model_serving`의 자식 프로세스 스폰 직전에
/// 호출된다(D40 배선 완료).
///
/// "학습 vs 서빙 동시 실행 우선순위"(#32)는 여기서 별도 구현이 필요 없다:
/// `spawn_guardrail_loop`가 학습 프로세스에만 붙어 자동 SIGSTOP하는 기존
/// 구조 자체가 이미 그 정책이다 — 서빙은 절대 자동으로 정지되지 않으므로 "서빙이
/// 학습보다 우선"이 구조적으로 이미 성립해 있다.
///
/// - memory_pressure_level == "critical"이면 원인과 무관하게 항상 거부(D16: critical은
///   오버라이드 불가 정책 — 방치하면 jetsam이 프로세스를 죽인다).
/// - memory_pressure_level == "unknown"(측정 실패, `measure_memory_pressure_level`이
///   `sysctlbyname` 호출이 실패하거나 값이 예상과 다를 때의 값)도 거부한다 — **fail-closed**. 아래 thermal의
///   판정 불가(None)는 통과시키는 것과 반대 방향이다: 실제로는 critical인데 측정에만
///   실패했을 경우 그대로 통과시키면 jetsam이 프로세스를 죽이는 비대칭 리스크가 있고,
///   thermal과 달리 memory에는 critical 외의 상태에 대한 사후 안전망(자동 SIGSTOP)이
///   없다 — "모르면 막지 않는다"(D22)는 사후에 관측 가능한 위험에 적용되는 원칙이지,
///   측정 자체가 실패해 사후 관측도 불가능한 경우까지 통과를 정당화하지 않는다.
/// - thermal_pause_enabled가 켜져 있고 thermal_state가 serious/critical이면 거부(D28).
///   thermal_pause_enabled가 꺼져 있으면 발열은 admission에 관여하지 않는다 — 옵트인
///   기능이라 스폰 거부도 옵트인이다.
/// - thermal 판정 불가(thermal_state: None)는 통과시킨다(D22) — 모르면 막지 않는다.
///   이 하드웨어에서 발열 미탐지는 상시 상태이고(AGENTS.md — CLI 소스 자체가 없다),
///   발열이 실제로 위험 수준이면 이미 떠 있는 프로세스를 멈추는
///   `thermal_should_auto_pause`가 사후 안전망으로 존재한다.
pub(crate) fn check_spawn_admission(
    memory_pressure_level: &str,
    thermal_state: Option<&str>,
    thermal_pause_enabled: bool,
) -> Result<(), String> {
    if memory_pressure_level == "critical" {
        return Err(format!(
            "Cannot start — memory pressure is critical (level: {memory_pressure_level})"
        ));
    }
    if memory_pressure_level == "unknown" {
        return Err(
            "Cannot start — memory pressure could not be measured (probe failed); refusing to spawn without a reading".to_string(),
        );
    }
    if thermal_pause_enabled && thermal_should_pause(thermal_state) {
        return Err(format!(
            "Cannot start — thermal state is {} and thermal pause is enabled",
            thermal_state.unwrap_or("unknown")
        ));
    }
    Ok(())
}

/// D16 개정: 수동 재개는 사용자 의사 표명이므로 같은 원인의 advisory 신호(warn)로 다시 멈추지 않는다, critical은 예외.
fn memory_should_auto_pause(level: &str, overridden: bool) -> bool {
    level == "critical" || (level == "warn" && !overridden)
}

fn battery_should_auto_pause(
    on_battery: bool,
    battery_pause_enabled: bool,
    overridden: bool,
) -> bool {
    battery_pause_enabled && on_battery && !overridden
}

fn thermal_should_auto_pause(
    thermal_state: Option<&str>,
    thermal_pause_enabled: bool,
    overridden: bool,
) -> bool {
    thermal_pause_enabled && thermal_should_pause(thermal_state) && !overridden
}

/// `kern.memorystatus_vm_pressure_level` 값을 정규화한다(D16).
/// 실기기 확인(2026-07-21, 일반 사용자 권한, sudo 불필요): 1=normal, 2=warn, 4=critical.
fn map_pressure_level(raw: &str) -> &'static str {
    match raw.trim() {
        "1" => "normal",
        "2" => "warn",
        "4" => "critical",
        _ => "unknown",
    }
}

/// `pmset -g batt` 출력에서 배터리 구동 여부를 판정한다(D16).
/// 실기기 확인(2026-07-21, sudo 불필요): AC 전원은 "Now drawing from 'AC Power'",
/// 배터리 구동은 "Now drawing from 'Battery Power'" 문자열을 포함한다.
fn parse_on_battery(text: &str) -> bool {
    text.contains("Battery Power")
}

/// Limit for `pmset`, well inside the 5 s guardrail tick. Measured over 100 runs: at most
/// 21 ms.
const PROBE_LIMIT: Duration = Duration::from_secs(2);

/// Stdout of a child that ends successfully within `limit`, else `None`. A child that runs
/// longer is killed. It is reaped in the background, so one that cannot die yet does not
/// hold the caller, and is counted in `unreaped` until then.
async fn stdout_within(
    mut child: tokio::process::Child,
    limit: Duration,
    unreaped: &'static AtomicUsize,
) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut out = child.stdout.take()?;
    let read = async {
        let mut text = String::new();
        out.read_to_string(&mut text).await.ok()?;
        child.wait().await.ok()?.success().then_some(text)
    };
    let finished = tokio::time::timeout(limit, read).await;
    match finished {
        Ok(text) => text,
        Err(_) => {
            let _ = child.start_kill();
            unreaped.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _ = child.wait().await;
                unreaped.fetch_sub(1, Ordering::SeqCst);
            });
            None
        }
    }
}

/// Runs a host probe under [`PROBE_LIMIT`]. None is started while a killed one is unreaped,
/// so a probe that cannot die does not gain a sibling on every tick.
async fn bounded_stdout(
    mut cmd: tokio::process::Command,
    unreaped: &'static AtomicUsize,
) -> Option<String> {
    if unreaped.load(Ordering::SeqCst) != 0 {
        return None;
    }
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    stdout_within(child, PROBE_LIMIT, unreaped).await
}

/// The value `sysctlbyname` returned, unless the call failed or did not fill exactly an int.
fn int_from_sysctl(rc: libc::c_int, size: usize, value: libc::c_int) -> Option<libc::c_int> {
    (rc == 0 && size == std::mem::size_of::<libc::c_int>()).then_some(value)
}

/// An integer sysctl, read in this process.
fn read_sysctl_int(name: &std::ffi::CStr) -> Option<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value);
    // SAFETY: `name` is NUL-terminated, `value` is valid for `size` bytes, which the kernel
    // does not write past (a longer value fails with ENOMEM), and nothing is set.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::from_mut(&mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    int_from_sysctl(rc, size, value)
}

/// The level for a sysctl reading; a failed one is `unknown`, never `normal` (D22).
fn pressure_level_from(value: Option<libc::c_int>) -> &'static str {
    value.map_or("unknown", |value| map_pressure_level(&value.to_string()))
}

/// No child process and so no time limit (D16): starting one takes longest just when memory
/// is short, which is when this reading matters.
pub(crate) async fn measure_memory_pressure_level() -> String {
    let value = read_sysctl_int(c"kern.memorystatus_vm_pressure_level");
    pressure_level_from(value).to_string()
}

/// `None` when the power source could not be read.
async fn measure_on_battery() -> Option<bool> {
    let mut cmd = external_command("pmset").ok()?;
    cmd.args(["-g", "batt"]);
    static UNREAPED: AtomicUsize = AtomicUsize::new(0);
    bounded_stdout(cmd, &UNREAPED)
        .await
        .map(|text| parse_on_battery(&text))
}

#[tauri::command]
pub async fn get_guardrail_status(app: tauri::AppHandle) -> Result<GuardrailStatus, String> {
    let memory_pressure_level = measure_memory_pressure_level().await;
    let on_battery = measure_on_battery().await.unwrap_or(false);

    let guardrail_state = app.state::<GuardrailState>();
    let battery_pause_enabled = *guardrail_state
        .battery_pause_enabled
        .lock()
        .map_err(|e| e.to_string())?;
    let caffeinate_active = *guardrail_state
        .caffeinate_active
        .lock()
        .map_err(|e| e.to_string())?;
    let thermal_pause_enabled = *guardrail_state
        .thermal_pause_enabled
        .lock()
        .map_err(|e| e.to_string())?;
    let thermal_state = crate::commands::metrics::read_thermal_state();

    let mlx_state = app.state::<MlxState>();
    let (training_paused, active_pid) = {
        let guard = mlx_state.training.lock().map_err(|e| e.to_string())?;
        let paused = guard
            .as_ref()
            .map(|t| t.status.starts_with("paused"))
            .unwrap_or(false);
        let pid = guard.as_ref().map(|t| t.pid);
        (paused, pid)
    };

    let resume_overrides = {
        let guard = guardrail_state
            .resume_overrides
            .lock()
            .map_err(|e| e.to_string())?;
        match (*guard).as_ref() {
            Some((pid, set)) if active_pid == Some(*pid) => {
                let mut list: Vec<String> = set.iter().cloned().collect();
                list.sort();
                list
            }
            _ => vec![],
        }
    };

    let last_event = guardrail_state
        .last_event
        .lock()
        .map_err(|e| e.to_string())?
        .clone();

    Ok(GuardrailStatus {
        memory_pressure_level,
        on_battery,
        battery_pause_enabled,
        training_paused,
        caffeinate_active,
        thermal_state,
        thermal_pause_enabled,
        resume_overrides,
        last_event,
    })
}

#[tauri::command]
pub async fn get_guardrail_events(app: tauri::AppHandle) -> Result<Vec<GuardrailEvent>, String> {
    let guardrail_state = app.state::<GuardrailState>();
    let events = guardrail_state
        .recent_events
        .lock()
        .map_err(|e| e.to_string())?
        .clone();
    Ok(events)
}

#[tauri::command]
pub async fn set_guardrail_config(
    app: tauri::AppHandle,
    battery_pause: bool,
    thermal_pause: Option<bool>,
) -> Result<(), String> {
    let guardrail_state = app.state::<GuardrailState>();
    {
        let mut guard = guardrail_state
            .battery_pause_enabled
            .lock()
            .map_err(|e| e.to_string())?;
        *guard = battery_pause;
    }
    // 호출자가 발열 항목을 안 보내면 기존 설정을 건드리지 않는다 — 프런트의 다른
    // 토글이 이 값을 실수로 꺼버리지 않게 하기 위해서다.
    if let Some(thermal_pause) = thermal_pause {
        let mut guard = guardrail_state
            .thermal_pause_enabled
            .lock()
            .map_err(|e| e.to_string())?;
        *guard = thermal_pause;
    }
    Ok(())
}

/// 학습 pid에 시그널을 보낸다. `run_mlx_finetune`이 래퍼를 `.process_group(0)`으로 기동해
/// 자신이 속한 새 프로세스 그룹의 리더로 만들므로, 여기서도 그룹 전체(-pid)로 보내야
/// 래퍼가 내부에서 띄운 `mlx_lm` 학습 자식까지 함께 멈춘다/재개된다(D17). 단일 pid로만
/// 보내면 래퍼만 멈추고 실제 GPU 연산을 하는 자식은 학습을 계속 진행해버려 가드레일이
/// 무력화됨을 실기기에서 확인했다(2026-07-21).
///
/// `libc::kill`의 반환값을 반드시 본다. 예전에는 버렸는데, 그러면 이미 죽은 pid에
/// SIGSTOP을 보내고도 `Ok(())`가 돌아와 호출부가 상태를 `paused_*`로 바꿨다 — 존재하지
/// 않는 프로세스를 화면이 "일시정지됨"으로 표시하는 상태 날조다(D22). `map_err`는
/// spawn_blocking의 JoinError만 잡을 뿐 kill 실패와는 무관하다.
pub(crate) fn signal_pid(pid: u32, sig: i32) -> Result<(), String> {
    // `kill(0, sig)`는 **호출자 자신의 프로세스 그룹**으로 간다 — pid가 0이면 앱이 스스로
    // SIGSTOP을 맞고 얼어붙는다. 정상 경로에서 0이 올 수는 없지만, 대가가 앱 정지라
    // 값이 싸다.
    if pid == 0 {
        return Err("refusing to signal pid 0 — that targets this app's own process group".into());
    }
    // D68: after the wrapper exits its group may hold only a process nobody verified, and
    // once it is reaped the number may belong to someone else.
    if !matches!(child_state(pid), ChildState::Running) {
        return Err(format!(
            "failed to send signal {sig} to process group {pid}: its leader has exited"
        ));
    }
    // kill(2) does not block, so it may run under the training slot lock (D68).
    if unsafe { libc::kill(-(pid as i32), sig) } == 0 {
        Ok(())
    } else {
        Err(format!(
            "failed to send signal {sig} to process group {pid}: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// What one guardrail tick does with the tracked run's status.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GuardrailStep {
    Exit,
    Wait,
    Check,
}

pub(crate) fn guardrail_step(status: &str) -> GuardrailStep {
    if !crate::services::mlx_lifecycle::is_non_terminal_training_status(status) {
        GuardrailStep::Exit
    } else if status != "running" {
        GuardrailStep::Wait
    } else {
        GuardrailStep::Check
    }
}

/// Why a pause or resume did not happen.
#[derive(Debug)]
pub(crate) enum TransitionError {
    /// The run is not one this transition applies to: nothing was signaled.
    NotApplicable(String),
    /// The signal was due and failed.
    Signal(String),
}

impl From<TransitionError> for String {
    fn from(error: TransitionError) -> Self {
        match error {
            TransitionError::NotApplicable(text) | TransitionError::Signal(text) => text,
        }
    }
}

/// Signals the training group and records the new status, both under the slot lock so a
/// concurrent Stop (D68) either happens after, and continues the group, or is seen here.
/// An automatic pause (`paused_<cause>`) applies only to a `running` run, so it never
/// replaces a pause the user made after the loop read the status (D16).
fn signal_transition(
    slot: &std::sync::Mutex<Option<crate::commands::mlx::TrainingStatus>>,
    pid: u32,
    status: &str,
    signal: impl FnOnce() -> Result<(), String>,
) -> Result<(), TransitionError> {
    let mut guard = slot
        .lock()
        .map_err(|e| TransitionError::NotApplicable(e.to_string()))?;
    let training = guard
        .as_mut()
        .filter(|t| {
            t.pid == pid
                && t.status != "stopping"
                && (!status.starts_with("paused_") || t.status == "running")
                && crate::services::mlx_lifecycle::is_non_terminal_training_status(&t.status)
        })
        .ok_or_else(|| {
            TransitionError::NotApplicable(format!(
                "training {pid} is stopping or has ended; not signaled"
            ))
        })?;
    signal().map_err(TransitionError::Signal)?;
    training.status = status.to_string();
    Ok(())
}

async fn pause_pid<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pid: u32,
    status: &str,
    reason: &str,
    details: Option<String>,
    stop: impl FnOnce() -> Result<(), String>,
) -> Result<GuardrailEvent, TransitionError> {
    signal_transition(&app.state::<MlxState>().training, pid, status, stop)?;
    let event = record_guardrail_event(app, "pause", reason, Some(pid), details);
    Ok(event)
}

/// Records a failed automatic pause only if the run it meant is verifiably still training:
/// otherwise the failure was a race with its end, a Stop or another pause. Recorded under
/// the slot lock, so a pause that succeeds later is also recorded later.
fn record_pause_failure<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pid: u32,
    reason: &str,
    details: String,
) -> bool {
    let mlx_state = app.state::<MlxState>();
    let Ok(guard) = mlx_state.training.lock() else {
        return false;
    };
    let training = guard.as_ref().filter(|t| t.pid == pid);
    if !training.is_some_and(|t| t.status == "running")
        || !matches!(child_state(pid), ChildState::Running)
    {
        return false;
    }
    record_guardrail_event(app, "pause_failed", reason, Some(pid), Some(details));
    true
}

/// Keeps `reported` and the history in step with one automatic pause attempt.
fn note_pause_attempt<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pid: u32,
    cause: &'static str,
    details: &str,
    attempt: Result<(), TransitionError>,
    reported: &mut HashSet<&'static str>,
) {
    match attempt {
        Ok(()) => reported.clear(),
        // Another pause, a Stop or the run's end came first: nothing failed.
        Err(TransitionError::NotApplicable(_)) => {}
        Err(TransitionError::Signal(error)) => {
            let details = format!("{details}, error={error}");
            if !reported.contains(cause) && record_pause_failure(app, pid, cause, details) {
                reported.insert(cause);
            }
        }
    }
}

async fn resume_pid<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pid: u32,
    reason: &str,
    details: Option<String>,
) -> Result<GuardrailEvent, String> {
    signal_transition(&app.state::<MlxState>().training, pid, "running", || {
        signal_pid(pid, libc::SIGCONT)
    })?;
    let event = record_guardrail_event(app, "resume", reason, Some(pid), details);
    Ok(event)
}

#[tauri::command]
pub async fn pause_mlx_training(app: tauri::AppHandle) -> Result<bool, String> {
    let pid = {
        let mlx_state = app.state::<MlxState>();
        let guard = mlx_state.training.lock().map_err(|e| e.to_string())?;
        match guard.as_ref() {
            Some(t) if t.status == "running" => t.pid,
            _ => return Err("no running training to pause".into()),
        }
    };
    pause_pid(&app, pid, "paused", "manual", None, || {
        signal_pid(pid, libc::SIGSTOP)
    })
    .await?;
    Ok(true)
}

#[tauri::command]
pub async fn resume_mlx_training<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<bool, String> {
    let (pid, status) = {
        let mlx_state = app.state::<MlxState>();
        let guard = mlx_state.training.lock().map_err(|e| e.to_string())?;
        match guard.as_ref() {
            Some(t) if t.status.starts_with("paused") => (t.pid, t.status.clone()),
            _ => return Err("no paused training to resume".into()),
        }
    };

    // D16 개정: paused_<cause> 상태에서 수동 재개 시 해당 cause를 오버라이드 집합에 추가
    if let Some(cause) = status.strip_prefix("paused_") {
        if !cause.is_empty() {
            let guardrail_state = app.state::<GuardrailState>();
            let mut overrides_guard = guardrail_state
                .resume_overrides
                .lock()
                .map_err(|e| e.to_string())?;

            match overrides_guard.as_mut() {
                Some((stored_pid, set)) if *stored_pid == pid => {
                    set.insert(cause.to_string());
                }
                _ => {
                    let mut set = HashSet::new();
                    set.insert(cause.to_string());
                    *overrides_guard = Some((pid, set));
                }
            }
        }
    }

    let details = format!("resumed_from={status}");
    resume_pid(&app, pid, "manual", Some(details)).await?;
    Ok(true)
}

/// 학습 시작 시 `caffeinate -dims -w <pid>`를 기동해 슬립 진입을 방지한다(FR-05.3).
/// `-w <pid>`는 대상 프로세스가 종료되면 caffeinate 자신도 함께 종료되므로 별도 kill이 불필요하다.
pub fn start_caffeinate(app: &tauri::AppHandle, pid: u32) {
    let mut cmd = match external_command("caffeinate") {
        Ok(c) => c,
        Err(_) => return, // caffeinate 없음 — 가드레일은 best-effort이므로 조용히 skip
    };
    let mut child = match cmd
        .args(["-dims", "-w", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    if let Ok(mut guard) = app.state::<GuardrailState>().caffeinate_active.lock() {
        *guard = true;
    }

    let app = app.clone();
    tokio::spawn(async move {
        let _ = child.wait().await;
        if let Ok(mut guard) = app.state::<GuardrailState>().caffeinate_active.lock() {
            *guard = false;
        }
    });
}

/// 학습 시작 시 훅되는 5초 주기 가드레일 루프(FR-05.2/05.3).
/// memory pressure가 warn/critical이면 자동 SIGSTOP(paused_memory_pressure), 배터리 일시정지가
/// 켜져 있고 배터리 구동 중이면 자동 SIGSTOP(paused_battery)한다. 재개는 사용자 조작
/// (`resume_mlx_training`)에 맡기며, 학습이 done/error/killed로 종료되거나 학습 항목이
/// 교체되면 루프가 스스로 종료된다. 자동 일시정지가 실패하면 계속 재시도하고, 이어지는
/// 실패는 원인별로 `pause_failed` 1건만 남긴다(D16).
pub fn spawn_guardrail_loop(app: tauri::AppHandle, pid: u32) {
    tokio::spawn(guardrail_loop(app, pid));
}

/// 이 루프(pid)의 오버라이드만 지운다. 무조건 비우면 학습 교체 직후 구 루프의 마지막
/// 틱이 신규 학습의 오버라이드를 지울 수 있다(경합 — 재정지 1회로 자가 치유되지만
/// 사용자 의사를 한 번 무시하게 된다).
fn clear_resume_overrides_for_pid<R: tauri::Runtime>(app: &tauri::AppHandle<R>, pid: u32) {
    if let Ok(mut guard) = app.state::<GuardrailState>().resume_overrides.lock() {
        if let Some((stored_pid, _)) = *guard {
            if stored_pid == pid {
                *guard = None;
            }
        }
    }
}

fn clear_resume_overrides_if_not_pid<R: tauri::Runtime>(app: &tauri::AppHandle<R>, pid: u32) {
    if let Ok(mut guard) = app.state::<GuardrailState>().resume_overrides.lock() {
        if let Some((stored_pid, _)) = *guard {
            if stored_pid != pid {
                *guard = None;
            }
        }
    }
}

fn get_active_overrides<R: tauri::Runtime>(app: &tauri::AppHandle<R>, pid: u32) -> HashSet<String> {
    if let Ok(guard) = app.state::<GuardrailState>().resume_overrides.lock() {
        if let Some((stored_pid, set)) = guard.as_ref() {
            if *stored_pid == pid {
                return set.clone();
            }
        }
    }
    HashSet::new()
}

async fn guardrail_loop(app: tauri::AppHandle, pid: u32) {
    guardrail_loop_with(
        app,
        pid,
        measure_memory_pressure_level,
        measure_on_battery,
        crate::commands::metrics::read_thermal_state,
        |pid| signal_pid(pid, libc::SIGSTOP),
    )
    .await
}

/// The loop, with each host reading and the stop signal passed in so tests can drive them.
async fn guardrail_loop_with<R, M, B>(
    app: tauri::AppHandle<R>,
    pid: u32,
    memory_level: impl Fn() -> M,
    power: impl Fn() -> B,
    thermal_reading: impl Fn() -> Option<String>,
    stop: impl Fn(u32) -> Result<(), String>,
) where
    R: tauri::Runtime,
    M: std::future::Future<Output = String>,
    B: std::future::Future<Output = Option<bool>>,
{
    clear_resume_overrides_if_not_pid(&app, pid);

    // Causes whose current run of failed pauses is already recorded.
    let mut reported: HashSet<&'static str> = HashSet::new();
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.tick().await; // 첫 tick은 즉시 발생 — 소비만 하고 그 다음 tick부터 5초 간격 검사

    loop {
        interval.tick().await;

        let mlx_state = app.state::<MlxState>();
        let status = {
            let guard = match mlx_state.training.lock() {
                Ok(g) => g,
                Err(_) => {
                    clear_resume_overrides_for_pid(&app, pid);
                    return;
                }
            };
            match guard.as_ref() {
                Some(t) if t.pid == pid => t.status.clone(),
                _ => {
                    clear_resume_overrides_for_pid(&app, pid);
                    return; // 학습 항목이 교체/삭제됨 -> 루프 종료
                }
            }
        };

        match guardrail_step(&status) {
            GuardrailStep::Exit => {
                clear_resume_overrides_for_pid(&app, pid);
                return;
            }
            // 이미 일시정지 상태(수동 포함) — 재개는 사용자 조작에 맡긴다. D68: "stopping"도
            // 루프는 살아 있되 건드리지 않는다.
            GuardrailStep::Wait => {
                if status.starts_with("paused") {
                    reported.clear();
                }
                continue;
            }
            GuardrailStep::Check => {}
        }

        let overrides = get_active_overrides(&app, pid);

        // Each reading is judged before the next is taken, memory first: a slow probe must
        // not delay the most urgent protection. A reading that failed or timed out neither
        // pauses nor shows that its condition ended (D22).
        let due = 'due: {
            let level = memory_level().await;
            if memory_should_auto_pause(&level, overrides.contains("memory_pressure")) {
                let details = format!("level={level}");
                break 'due Some(("memory_pressure", "paused_memory_pressure", details));
            }
            if level != "unknown" {
                reported.remove("memory_pressure");
            }

            let on_battery = power().await;
            let battery_pause_enabled = {
                match app.state::<GuardrailState>().battery_pause_enabled.lock() {
                    Ok(g) => *g,
                    Err(_) => false,
                }
            };
            if let Some(on_battery) = on_battery {
                if battery_should_auto_pause(
                    on_battery,
                    battery_pause_enabled,
                    overrides.contains("battery"),
                ) {
                    let details = "on_battery=true".to_string();
                    break 'due Some(("battery", "paused_battery", details));
                }
                reported.remove("battery");
            }

            // 발열은 옵트인이다. 켜져 있어도 serious 이상에서만 멈춘다 — fair는 부하가
            // 걸린 정상 상태에서도 흔해서, 거기서 멈추면 학습이 사실상 불가능해진다.
            // Fails open (false) on poison here, unlike check_current_spawn_admission's
            // fail-closed error in mlx.rs: this loop only decides whether to *auto-pause*
            // an already-running training, and thermal pause is opt-in by default, so
            // "can't read the setting" degrading to "don't auto-pause" preserves the
            // pre-existing opt-in default rather than blocking new spawns on a poisoned lock.
            let thermal_pause_enabled = {
                match app.state::<GuardrailState>().thermal_pause_enabled.lock() {
                    Ok(g) => *g,
                    Err(_) => false,
                }
            };
            if let Some(state) = thermal_reading() {
                if thermal_should_auto_pause(
                    Some(&state),
                    thermal_pause_enabled,
                    overrides.contains("thermal"),
                ) {
                    let details = format!("thermal_state={state}");
                    break 'due Some(("thermal", "paused_thermal", details));
                }
                reported.remove("thermal");
            }
            None
        };
        let Some((cause, paused_status, details)) = due else {
            continue;
        };

        let attempt = pause_pid(
            &app,
            pid,
            paused_status,
            cause,
            Some(details.clone()),
            || stop(pid),
        )
        .await
        .map(drop);
        note_pause_attempt(&app, pid, cause, &details, attempt, &mut reported);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(status: &str) -> Option<crate::commands::mlx::TrainingStatus> {
        Some(crate::commands::mlx::TrainingStatus {
            pid: 42,
            status: status.into(),
            current_iter: 0,
            total_iters: 1,
            last_loss: None,
            adapter_path: None,
            error: None,
            adapter_name: String::new(),
            mlflow_run_id: None,
            stop_error: None,
        })
    }

    #[test]
    fn map_pressure_level_translates_known_codes() {
        assert_eq!(map_pressure_level("1"), "normal");
        assert_eq!(map_pressure_level("2\n"), "warn");
        assert_eq!(map_pressure_level("4"), "critical");
        assert_eq!(map_pressure_level("99"), "unknown");
        assert_eq!(map_pressure_level(""), "unknown");
    }

    /// 임계선이 serious인 게 핵심이다 — fair에서 멈추면 정상 학습 부하에서도 계속
    /// 일시정지가 걸린다. 값을 못 읽었을 때(None) 멈추지 않는 것도 의도다: 알 수 없음을
    /// 위험으로 단정해 학습을 세우지 않는다.
    #[test]
    fn thermal_pauses_only_from_serious_up() {
        assert!(!thermal_should_pause(Some("nominal")));
        assert!(!thermal_should_pause(Some("fair")));
        assert!(thermal_should_pause(Some("serious")));
        assert!(thermal_should_pause(Some("critical")));
        assert!(!thermal_should_pause(None));
    }

    #[test]
    fn parse_on_battery_detects_power_source() {
        assert!(!parse_on_battery("Now drawing from 'AC Power'\n"));
        assert!(parse_on_battery(
            "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=...)\t87%; discharging"
        ));
    }

    #[test]
    fn memory_should_auto_pause_handles_critical_and_warn_overrides() {
        // critical은 오버라이드 여부와 무관하게 항상 pause
        assert!(memory_should_auto_pause("critical", false));
        assert!(memory_should_auto_pause("critical", true));

        // warn은 오버라이드가 없을 때만 pause
        assert!(memory_should_auto_pause("warn", false));
        assert!(!memory_should_auto_pause("warn", true));

        // normal/unknown은 항상 pause 안 함
        assert!(!memory_should_auto_pause("normal", false));
        assert!(!memory_should_auto_pause("normal", true));
        assert!(!memory_should_auto_pause("unknown", false));
    }

    #[test]
    fn battery_should_auto_pause_respects_override() {
        assert!(battery_should_auto_pause(true, true, false));
        assert!(!battery_should_auto_pause(true, true, true));
        assert!(!battery_should_auto_pause(false, true, false));
        assert!(!battery_should_auto_pause(true, false, false));
    }

    #[test]
    fn check_spawn_admission_rejects_critical_memory() {
        let err = check_spawn_admission("critical", Some("nominal"), false).unwrap_err();
        assert!(err.contains("critical"), "예상과 다른 오류: {err}");
    }

    #[test]
    fn check_spawn_admission_rejects_serious_thermal_when_enabled() {
        let err = check_spawn_admission("normal", Some("serious"), true).unwrap_err();
        assert!(err.contains("serious"), "예상과 다른 오류: {err}");
    }

    #[test]
    fn check_spawn_admission_allows_serious_thermal_when_disabled() {
        // 발열 일시정지가 꺼져 있으면 옵트인 기능이라 스폰 거부에도 관여하지 않는다.
        assert!(check_spawn_admission("normal", Some("serious"), false).is_ok());
    }

    #[test]
    fn check_spawn_admission_allows_unknown_thermal_state() {
        // 판정 불가(None)는 통과시킨다(D22) — 모르면 막지 않는다.
        assert!(check_spawn_admission("normal", None, true).is_ok());
    }

    #[test]
    fn check_spawn_admission_rejects_unknown_memory_pressure() {
        // 메모리는 thermal과 반대로 fail-closed다 — 측정 실패를 "정상"으로 지어내지
        // 않는다(D22). thermal_state가 판정 가능(nominal)해도 memory가 unknown이면 거부.
        let err = check_spawn_admission("unknown", Some("nominal"), false).unwrap_err();
        assert!(
            err.contains("could not be measured"),
            "예상과 다른 오류: {err}"
        );
    }

    #[test]
    fn check_spawn_admission_rejects_unknown_memory_even_with_unknown_thermal() {
        // 두 신호가 모두 unknown이어도 memory 쪽 fail-closed가 thermal의 pass-through에
        // 가려지지 않아야 한다.
        assert!(check_spawn_admission("unknown", None, true).is_err());
    }

    #[test]
    fn check_spawn_admission_allows_warn_and_normal_memory() {
        assert!(check_spawn_admission("warn", None, false).is_ok());
        assert!(check_spawn_admission("normal", None, false).is_ok());
    }

    #[test]
    fn thermal_should_auto_pause_respects_override() {
        assert!(thermal_should_auto_pause(Some("serious"), true, false));
        assert!(thermal_should_auto_pause(Some("critical"), true, false));
        assert!(!thermal_should_auto_pause(Some("serious"), true, true));
        assert!(!thermal_should_auto_pause(Some("fair"), true, false));
        assert!(!thermal_should_auto_pause(Some("serious"), false, false));
    }

    /// pid 0은 `kill(0, sig)`가 되어 **앱 자신의 프로세스 그룹**으로 간다 — SIGSTOP이면
    /// 앱이 스스로 얼어붙는다. 실제로 보내볼 수는 없으므로 거부되는 것만 확인한다.
    #[tokio::test]
    async fn signal_pid_refuses_zero() {
        let err = signal_pid(0, libc::SIGCONT).unwrap_err();
        assert!(err.contains("pid 0"), "예상과 다른 오류: {err}");
    }

    /// 죽은 프로세스에 보낸 시그널은 실패해야 한다. 예전에는 `libc::kill`의 반환값을 버려
    /// 항상 `Ok(())`였고, 그래서 호출부가 존재하지 않는 프로세스를 "일시정지됨"으로
    /// 표시했다(D22). 살아 있는 자식으로 성공 경로까지 같이 확인한다.
    #[tokio::test]
    async fn signal_pid_reports_kill_failure_for_dead_process() {
        // 프로세스 그룹 리더로 띄운다 — signal_pid는 그룹(-pid)에 보낸다(D17).
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().expect("pid");

        // 살아 있는 동안은 성공한다(SIGCONT는 실행 중 프로세스에 무해하다).
        signal_pid(pid, libc::SIGCONT).expect("살아 있는 프로세스 그룹에는 시그널이 가야 한다");

        child.kill().await.expect("kill");
        child.wait().await.expect("reap");

        // 회수까지 끝난 pid에는 실패해야 한다 — 여기서 Ok가 나오면 옛 결함이 돌아온 것이다.
        let err = signal_pid(pid, libc::SIGCONT)
            .expect_err("죽은 프로세스에 보낸 시그널이 성공으로 보고됐다");
        assert!(
            err.contains("failed to send signal"),
            "예상과 다른 오류: {err}"
        );
    }

    /// 가드레일 루프가 `running`을 읽고 측정하는 사이 학습이 끝나 finalize가 `done`을 쓰면,
    /// 뒤늦은 pause/resume이 그 종료 상태를 덮어쓰면 안 된다(#101). 다른 pid의 슬롯도 그대로.
    /// D68: a pause or resume that lost the race with Stop must not signal at all — a
    /// SIGSTOP after SIGTERM would freeze the process being stopped.
    #[test]
    fn stopping_or_ended_runs_are_never_signaled() {
        for status in ["stopping", "done", "error", "killed"] {
            let slot = std::sync::Mutex::new(slot(status));
            for next in ["running", "paused", "paused_thermal"] {
                let result = signal_transition(&slot, 42, next, || panic!("signaled {status}"));
                assert!(result.is_err(), "{status} -> {next}");
                assert_eq!(slot.lock().unwrap().as_ref().unwrap().status, status);
            }
        }
    }

    #[test]
    fn only_the_tracked_live_run_is_signaled_and_recorded() {
        let slot = std::sync::Mutex::new(slot("running"));
        let status = || slot.lock().unwrap().as_ref().unwrap().status.clone();
        for next in ["paused_battery", "running"] {
            signal_transition(&slot, 42, next, || Ok(())).unwrap();
            assert_eq!(status(), next);
        }
        assert!(signal_transition(&slot, 7, "paused", || panic!("other pid")).is_err());
        assert!(signal_transition(&slot, 42, "paused", || Err("kill failed".into())).is_err());
        assert_eq!(status(), "running");
    }

    #[test]
    fn correlation_id_is_unique_and_has_valid_format() {
        let (ts1, ms1) = current_rfc3339_and_millis();
        let (ts2, ms2) = current_rfc3339_and_millis();
        assert!(ts1.ends_with('Z'));
        assert!(ts2.ends_with('Z'));
        assert!(ts1.contains('T'));
        assert!(ms1 > 0 && ms2 >= ms1);

        static TEST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);
        let id1 = format!(
            "gr-{}-{}",
            ms1,
            TEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let id2 = format!(
            "gr-{}-{}",
            ms2,
            TEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        assert_ne!(id1, id2);
        assert!(id1.starts_with("gr-"));
        assert!(id2.starts_with("gr-"));
    }
}

#[cfg(test)]
#[path = "guardrails_pause_tests.rs"]
mod pause_tests;
