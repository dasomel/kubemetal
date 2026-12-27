//! 서빙 구성 이력 영속 저장·지문 판별·되돌리기 대상 선택(이슈 #58, D64) 및
//! last-known-good 서빙 구성 판정(이슈 #12)의 순수·파일 영속 로직.
//!
//! `~/.kubemetal/serving-config-history.json`(schema v1, 0600, temp+fsync+rename, 최대 20건)에
//! MLX와 oMLX 시작 이력을 함께 기록한다. 손상된 JSON·지원 불가 스키마·심볼릭 링크는
//! 조용히 덮어쓰지 않고 명시적 오류를 반환한다(D22/D49, fail-closed).

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::mlx::{MlxRuntime, ServingStatus};
use crate::services::local_inference::{loopback_http_post_within, RuntimeLaunchConfig};

pub const SERVING_HISTORY_SCHEMA_VERSION: u32 = 1;
pub const MAX_SERVING_HISTORY_ENTRIES: usize = 20;
const SERVING_HISTORY_FILE: &str = "serving-config-history.json";

static HISTORY_FILE_LOCK: Mutex<()> = Mutex::new(());
static ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(specta::Type))]
pub enum ServingRuntimeFamily {
    Mlx,
    Omlx,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(specta::Type))]
pub struct MlxServingConfigSnapshot {
    pub port: u16,
    pub model_path: String,
    pub adapter_path: Option<String>,
    pub runtime: MlxRuntime,
}

impl From<&ServingStatus> for MlxServingConfigSnapshot {
    fn from(status: &ServingStatus) -> Self {
        Self {
            port: status.port,
            model_path: status.model_path.clone(),
            adapter_path: status.adapter_path.clone(),
            runtime: status.runtime,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ServingConfigHistoryEntry {
    pub id: String,
    pub started_at: String,
    pub runtime_family: ServingRuntimeFamily,
    pub mlx: Option<MlxServingConfigSnapshot>,
    pub omlx: Option<RuntimeLaunchConfig>,
    pub health_verified: bool,
    pub verified_at: Option<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServingConfigHistoryFile {
    schema_version: u32,
    entries: Vec<ServingConfigHistoryEntry>,
}

/// pid가 여전히 현재 서빙과 일치할 때만 헬스체크 통과 구성을 last-known-good으로
/// 기록해야 한다. 기록 시점 사이에 프로세스가 죽거나 다른 서빙으로 교체됐으면 쓰지
/// 않는다 — 죽은 구성을 "마지막 성공"으로 남기면 되돌리기가 똑같이 죽는 구성으로
/// 돌아간다(D22).
pub(crate) fn should_record_as_last_known_good(
    current_serving_pid: Option<u32>,
    healthcheck_pid: u32,
) -> bool {
    current_serving_pid == Some(healthcheck_pid)
}

/// `revert_to_last_serving`이 되돌릴 대상을 고른다. 저장된 구성이 없으면 지어내지
/// 않고 명확한 에러를 반환한다(D22 — 없는 상태를 지어내지 않는다). 타입 매개변수라
/// `ServingStatus`(commands 계층 타입)를 이 모듈이 알 필요가 없다.
pub(crate) fn pick_revert_target<T>(last_known_good: Option<T>) -> Result<T, String> {
    last_known_good.ok_or_else(|| "되돌릴 이전 구성이 없습니다.".to_string())
}

pub(crate) fn serving_history_path(home: &Path) -> PathBuf {
    home.join(".kubemetal").join(SERVING_HISTORY_FILE)
}

/// Recomputed and compared on every load: adding a field to a snapshot changes all stored
/// fingerprints, so it needs a `SERVING_HISTORY_SCHEMA_VERSION` bump.
pub(crate) fn compute_mlx_fingerprint(snapshot: &MlxServingConfigSnapshot) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        runtime_family: ServingRuntimeFamily,
        snapshot: &'a MlxServingConfigSnapshot,
    }
    hash_canonical(&Canonical {
        runtime_family: ServingRuntimeFamily::Mlx,
        snapshot,
    })
}

pub(crate) fn compute_omlx_fingerprint(config: &RuntimeLaunchConfig) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        runtime_family: ServingRuntimeFamily,
        config: &'a RuntimeLaunchConfig,
    }
    hash_canonical(&Canonical {
        runtime_family: ServingRuntimeFamily::Omlx,
        config,
    })
}

fn hash_canonical<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).expect("canonical serving snapshot serialization");
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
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

fn validate_entry(entry: &ServingConfigHistoryEntry) -> Result<(), String> {
    if entry.id.trim().is_empty() {
        return Err("Serving config history entry has an empty id.".into());
    }
    if entry.started_at.trim().is_empty() {
        return Err(format!(
            "Serving config history entry {} has an empty started_at.",
            entry.id
        ));
    }
    let expected = match (entry.runtime_family, &entry.mlx, &entry.omlx) {
        (ServingRuntimeFamily::Mlx, Some(snapshot), None) => compute_mlx_fingerprint(snapshot),
        (ServingRuntimeFamily::Omlx, None, Some(config)) => compute_omlx_fingerprint(config),
        _ => {
            return Err(format!(
                "Serving config history entry {} has a payload that does not match its runtime_family.",
                entry.id
            ));
        }
    };
    if entry.fingerprint != expected {
        return Err(format!(
            "Serving config history entry {} does not match its fingerprint.",
            entry.id
        ));
    }
    Ok(())
}

fn load_history_unlocked(path: &Path) -> Result<Vec<ServingConfigHistoryEntry>, String> {
    if let Some(parent) = path.parent() {
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "Serving history parent {} is not a real directory.",
                    parent.display()
                ));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(format!(
                    "Failed to inspect serving history parent {}: {e}",
                    parent.display()
                ));
            }
        }
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(format!(
                    "Serving config history {} is not a regular file.",
                    path.display()
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "Failed to inspect serving config history {}: {e}",
                path.display()
            ));
        }
    }

    let bytes = fs::read(path).map_err(|e| {
        format!(
            "Failed to read serving config history {}: {e}",
            path.display()
        )
    })?;
    let parsed: ServingConfigHistoryFile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Corrupt serving config history {}: {e}", path.display()))?;
    if parsed.schema_version != SERVING_HISTORY_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported serving config history schema version {} in {} (expected {}).",
            parsed.schema_version,
            path.display(),
            SERVING_HISTORY_SCHEMA_VERSION
        ));
    }
    for entry in &parsed.entries {
        validate_entry(entry)?;
    }
    Ok(parsed.entries)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn write_history_unlocked(
    path: &Path,
    entries: &[ServingConfigHistoryEntry],
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Invalid serving config history path: {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| {
        format!(
            "Failed to create serving history directory {}: {e}",
            parent.display()
        )
    })?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|e| {
        format!(
            "Failed to inspect serving history directory {}: {e}",
            parent.display()
        )
    })?;
    if !parent_meta.is_dir() {
        return Err(format!(
            "Serving history parent {} is not a real directory.",
            parent.display()
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(format!(
                "Refusing to overwrite non-regular serving config history {}.",
                path.display()
            ));
        }
    }

    let payload = ServingConfigHistoryFile {
        schema_version: SERVING_HISTORY_SCHEMA_VERSION,
        entries: entries.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| format!("Failed to serialize serving config history: {e}"))?;

    let tmp = parent.join(format!(
        ".{SERVING_HISTORY_FILE}.tmp-{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        sync_dir(parent)
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "Failed to write serving config history {}: {e}",
            path.display()
        ));
    }
    Ok(())
}

pub(crate) fn load_serving_history(path: &Path) -> Result<Vec<ServingConfigHistoryEntry>, String> {
    let _lock = HISTORY_FILE_LOCK
        .lock()
        .map_err(|_| "Serving config history lock poisoned.".to_string())?;
    load_history_unlocked(path)
}

fn append_entry(
    path: &Path,
    entry: ServingConfigHistoryEntry,
) -> Result<ServingConfigHistoryEntry, String> {
    let _lock = HISTORY_FILE_LOCK
        .lock()
        .map_err(|_| "Serving config history lock poisoned.".to_string())?;
    let mut entries = load_history_unlocked(path)?;
    entries.insert(0, entry.clone());
    entries.truncate(MAX_SERVING_HISTORY_ENTRIES);
    write_history_unlocked(path, &entries)?;
    Ok(entry)
}

pub(crate) fn record_mlx_serving_start(
    path: &Path,
    snapshot: MlxServingConfigSnapshot,
) -> Result<ServingConfigHistoryEntry, String> {
    let (started_at, millis) = current_rfc3339_and_millis();
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let fingerprint = compute_mlx_fingerprint(&snapshot);
    let entry = ServingConfigHistoryEntry {
        id: format!("srv-{millis}-{seq}"),
        started_at,
        runtime_family: ServingRuntimeFamily::Mlx,
        mlx: Some(snapshot),
        omlx: None,
        health_verified: false,
        verified_at: None,
        fingerprint,
    };
    append_entry(path, entry)
}

pub(crate) fn record_omlx_serving_start(
    path: &Path,
    config: RuntimeLaunchConfig,
) -> Result<ServingConfigHistoryEntry, String> {
    let (started_at, millis) = current_rfc3339_and_millis();
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let fingerprint = compute_omlx_fingerprint(&config);
    let entry = ServingConfigHistoryEntry {
        id: format!("srv-{millis}-{seq}"),
        started_at,
        runtime_family: ServingRuntimeFamily::Omlx,
        mlx: None,
        omlx: Some(config),
        health_verified: false,
        verified_at: None,
        fingerprint,
    };
    append_entry(path, entry)
}

pub(crate) fn mark_serving_history_verified(path: &Path, entry_id: &str) -> Result<bool, String> {
    let _lock = HISTORY_FILE_LOCK
        .lock()
        .map_err(|_| "Serving config history lock poisoned.".to_string())?;
    let mut entries = load_history_unlocked(path)?;
    let Some(target) = entries.iter_mut().find(|entry| entry.id == entry_id) else {
        return Ok(false);
    };
    let (verified_at, _) = current_rfc3339_and_millis();
    target.health_verified = true;
    target.verified_at = Some(verified_at);
    write_history_unlocked(path, &entries)?;
    Ok(true)
}

pub(crate) fn pick_history_entry_for_revert(
    entries: &[ServingConfigHistoryEntry],
    entry_id: &str,
    expected_fingerprint: &str,
    acknowledge_unverified: bool,
) -> Result<ServingConfigHistoryEntry, String> {
    let entry = entries
        .iter()
        .find(|entry| entry.id == entry_id)
        .ok_or_else(|| {
            format!("Serving configuration history entry '{entry_id}' was not found.")
        })?;
    if entry.fingerprint != expected_fingerprint {
        return Err(
            "The selected serving configuration history entry changed. Refresh the history and try again."
                .to_string(),
        );
    }
    if !entry.health_verified && !acknowledge_unverified {
        return Err(
            "This configuration was not confirmed healthy within the health-check window. Acknowledge the unverified warning to revert to it."
                .to_string(),
        );
    }
    Ok(entry.clone())
}

/// Replaces the running server's config: `preflight` → `stop` → `start(target)`. A refused
/// preflight leaves the running server untouched. A failed `stop` may already have signalled it,
/// so that error never claims the server still runs. If the target does not start, the captured
/// `current` config is started again. `start` must leave nothing running when it returns `Err`.
pub(crate) async fn replace_running_config<C, Fut>(
    current: Option<C>,
    target: C,
    preflight: impl Future<Output = Result<(), String>>,
    stop: impl Future<Output = Result<(), String>>,
    start: impl Fn(C) -> Fut,
) -> Result<String, String>
where
    Fut: Future<Output = Result<String, String>>,
{
    preflight.await?;
    if current.is_some() {
        stop.await
            .map_err(|error| format!("{error}\nThe selected configuration was not started."))?;
    }
    let error = match start(target).await {
        Ok(started) => return Ok(started),
        Err(error) => error,
    };
    let Some(previous) = current else {
        return Err(format!(
            "The selected configuration did not start: {error}\nNo server was running before, and none is confirmed running now."
        ));
    };
    Err(match start(previous).await {
        Ok(restored) => format!(
            "The selected configuration did not start: {error}\nThe previous configuration was started again: {restored}"
        ),
        Err(restore_error) => format!(
            "The selected configuration did not start: {error}\nThe previous configuration could not be started again either: {restore_error}\nNo server is confirmed running now."
        ),
    })
}

/// How long an MLX server may take to load its model before the result stays unconfirmed.
pub(crate) const MODEL_LOAD_WINDOW: Duration = Duration::from_secs(180);
const MODEL_LOAD_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ModelLoad {
    Loaded,
    Failed(String),
    Unconfirmed,
}

/// Asks the server for one token. `/v1/models` and `/health` prove nothing about the model:
/// mlx-lm 0.31.3 loads it in a thread and answers both with 200 even after that load failed.
/// `model` must be the exact `--model` value; another id would make the server load that instead.
/// Only an error answered by the server is a failure. Silence (a slow load, or mlx-lm's dead
/// generation thread, see `GenerationThreadWatch`) stays unconfirmed.
pub(crate) async fn probe_model_load(
    endpoint: &str,
    runtime: MlxRuntime,
    model: &str,
    window: Duration,
    still_current: impl Fn() -> bool,
) -> ModelLoad {
    // mlx-lm: the raw-text route, so a base model without a chat template is not failed for it.
    // mlx-vlm 0.6.7 only has the chat route.
    let (path, body) = match runtime {
        MlxRuntime::MlxLm => (
            "/v1/completions",
            serde_json::json!({"model": model, "prompt": "Hi", "max_tokens": 1}),
        ),
        MlxRuntime::MlxVlm => (
            "/v1/chat/completions",
            serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "Hi"}],
                "max_tokens": 1,
            }),
        ),
    };
    let body = body.to_string();
    let deadline = tokio::time::Instant::now() + window;
    while still_current() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Ok(response) = loopback_http_post_within(endpoint, path, &body, remaining).await {
            return classify_completion(response.status, &response.body);
        }
        // Not listening yet, or the connection dropped.
        tokio::time::sleep(MODEL_LOAD_RETRY_INTERVAL.min(remaining)).await;
    }
    ModelLoad::Unconfirmed
}

fn classify_completion(status: u16, body: &str) -> ModelLoad {
    let json: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    if status == 200 {
        let answered = json["choices"].as_array().is_some_and(|c| !c.is_empty());
        return if answered {
            ModelLoad::Loaded
        } else {
            ModelLoad::Unconfirmed
        };
    }
    // mlx-lm answers {"error": …}, mlx-vlm (FastAPI) {"detail": …}. Anything else is not theirs.
    match json.get("error").or_else(|| json.get("detail")) {
        Some(reason) => ModelLoad::Failed(format!(
            "The server answered HTTP {status} to a one-token test completion: {reason}"
        )),
        None => ModelLoad::Unconfirmed,
    }
}

/// Finds, in mlx-lm's stderr, the traceback of its generation thread. When the model does not
/// load, that thread dies while the process keeps running and every completion then hangs.
#[derive(Default)]
pub(crate) struct GenerationThreadWatch {
    in_traceback: bool,
}

impl GenerationThreadWatch {
    /// Returns the exception line once the thread is known to be dead.
    pub(crate) fn observe(&mut self, line: &str) -> Option<String> {
        if line.starts_with("Exception in thread") && line.contains("(_generate)") {
            self.in_traceback = true;
            return None;
        }
        let is_exception = self.in_traceback
            && !line.trim().is_empty()
            && !line.starts_with(char::is_whitespace)
            && !line.starts_with("Traceback");
        if !is_exception {
            return None;
        }
        self.in_traceback = false;
        Some(format!("The model server cannot generate: {line}"))
    }
}

const REVERT_SETTLE_INTERVAL: Duration = Duration::from_secs(1);

/// A successful spawn is not a started server: a missing module or an unsupported model breaks it
/// seconds later. `probe` returns `Err` once the start is known to have failed and `Ok(healthy)`
/// otherwise. A server not confirmed within `window` is reported as unconfirmed.
pub(crate) async fn settle_after_start<Fut>(
    started: String,
    window: Duration,
    probe: impl Fn() -> Fut,
) -> Result<String, String>
where
    Fut: Future<Output = Result<bool, String>>,
{
    for _ in 0..window.as_secs() {
        if probe().await? {
            return Ok(format!("{started} It passed its health check."));
        }
        tokio::time::sleep(REVERT_SETTLE_INTERVAL).await;
    }
    Ok(format!(
        "{started} It has not passed its health check yet, so this start is unconfirmed."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use crate::services::local_inference::LocalInferenceRuntimeKind;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kubemetal-serving-history-{name}-{}-{}",
            std::process::id(),
            TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mlx_snap(model: &str, port: u16) -> MlxServingConfigSnapshot {
        MlxServingConfigSnapshot {
            port,
            model_path: model.to_string(),
            adapter_path: None,
            runtime: MlxRuntime::MlxLm,
        }
    }

    fn omlx_cfg(port: u16, dir: &str) -> RuntimeLaunchConfig {
        RuntimeLaunchConfig {
            runtime: LocalInferenceRuntimeKind::Omlx,
            port,
            model_dir: Some(dir.to_string()),
            cache_enabled: true,
            paged_ssd_cache_dir: Some("~/.omlx/cache".to_string()),
            paged_ssd_cache_max_size: Some("20GB".to_string()),
            hot_cache_max_size: Some("4GB".to_string()),
            max_concurrent_requests: Some(4),
            memory_guard_tier: Some("balanced".to_string()),
        }
    }

    #[test]
    fn should_record_as_last_known_good_when_pid_still_current() {
        assert!(should_record_as_last_known_good(Some(123), 123));
    }

    #[test]
    fn should_not_record_as_last_known_good_when_pid_no_longer_current() {
        assert!(!should_record_as_last_known_good(Some(999), 123));
        assert!(!should_record_as_last_known_good(None, 123));
    }

    #[test]
    fn pick_revert_target_errors_when_nothing_saved() {
        let err = pick_revert_target::<u32>(None).expect_err("되돌릴 이전 구성이 없습니다");
        assert!(err.contains("되돌릴 이전 구성이 없습니다"));
    }

    #[test]
    fn pick_revert_target_returns_saved_value() {
        assert_eq!(pick_revert_target(Some(42)), Ok(42));
    }

    #[test]
    fn load_returns_empty_when_file_missing() {
        let home = temp_home("missing");
        let path = serving_history_path(&home);
        assert_eq!(load_serving_history(&path).unwrap(), Vec::new());
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn atomic_save_sets_0600_mode_and_roundtrips_without_api_key() {
        let home = temp_home("save-load");
        let path = serving_history_path(&home);

        let e1 = record_mlx_serving_start(&path, mlx_snap("/models/a", 8080)).unwrap();
        let e2 = record_omlx_serving_start(&path, omlx_cfg(8000, "~/.kubemetal/models")).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "history file must be 0600");

        let raw = fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("api_key"),
            "secrets/api_key must never be persisted"
        );

        let loaded = load_serving_history(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, e2.id);
        assert_eq!(loaded[1].id, e1.id);
        assert!(!loaded[0].health_verified);
        assert!(!loaded[1].health_verified);

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn ring_buffer_truncates_to_20_most_recent_entries() {
        let home = temp_home("ring-buffer");
        let path = serving_history_path(&home);

        let mut recorded_ids = Vec::new();
        for i in 0..25u16 {
            let entry = record_mlx_serving_start(
                &path,
                mlx_snap(&format!("/models/m-{i}"), 8080 + (i % 5)),
            )
            .unwrap();
            recorded_ids.push(entry.id);
        }

        let loaded = load_serving_history(&path).unwrap();
        assert_eq!(loaded.len(), MAX_SERVING_HISTORY_ENTRIES);
        assert_eq!(loaded[0].id, recorded_ids[24]);
        assert_eq!(loaded[19].id, recorded_ids[5]);
        assert!(loaded.iter().all(|e| e.id != recorded_ids[0]));

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn corrupt_json_and_unsupported_schema_fail_closed_without_overwriting() {
        let home = temp_home("corrupt");
        let path = serving_history_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        let corrupt_payload = "{ not valid json";
        fs::write(&path, corrupt_payload).unwrap();
        let err = load_serving_history(&path).expect_err("corrupt JSON must fail");
        assert!(err.contains("Corrupt"));
        let write_err = record_mlx_serving_start(&path, mlx_snap("/models/a", 8080))
            .expect_err("write must fail-closed rather than overwrite corrupt history");
        assert!(write_err.contains("Corrupt"));
        assert_eq!(fs::read_to_string(&path).unwrap(), corrupt_payload);

        let bad_schema = r#"{"schema_version": 99, "entries": []}"#;
        fs::write(&path, bad_schema).unwrap();
        let schema_err = load_serving_history(&path).expect_err("schema v99 must fail");
        assert!(schema_err.contains("Unsupported serving config history schema version 99"));
        assert_eq!(fs::read_to_string(&path).unwrap(), bad_schema);

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn symlink_history_file_fails_closed() {
        let home = temp_home("symlink");
        let path = serving_history_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let target = home.join("real.json");
        fs::write(&target, r#"{"schema_version":1,"entries":[]}"#).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        assert!(load_serving_history(&path).is_err());
        assert!(record_mlx_serving_start(&path, mlx_snap("/models/a", 8080)).is_err());

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn mark_serving_history_verified_updates_matching_entry_only() {
        let home = temp_home("mark-verified");
        let path = serving_history_path(&home);

        let a = record_mlx_serving_start(&path, mlx_snap("/models/a", 8080)).unwrap();
        let b = record_omlx_serving_start(&path, omlx_cfg(8000, "~/.kubemetal/models")).unwrap();

        assert!(mark_serving_history_verified(&path, &a.id).unwrap());
        assert!(!mark_serving_history_verified(&path, "missing-id").unwrap());

        let loaded = load_serving_history(&path).unwrap();
        let got_a = loaded.iter().find(|e| e.id == a.id).unwrap();
        let got_b = loaded.iter().find(|e| e.id == b.id).unwrap();
        assert!(got_a.health_verified);
        assert!(got_a.verified_at.is_some());
        assert!(!got_b.health_verified);
        assert!(got_b.verified_at.is_none());

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn pick_history_entry_for_revert_rejects_missing_and_fingerprint_mismatch() {
        let home = temp_home("pick-revert");
        let path = serving_history_path(&home);
        let a = record_mlx_serving_start(&path, mlx_snap("/models/a", 8080)).unwrap();
        let loaded = load_serving_history(&path).unwrap();

        let pick = |id: &str, fp: &str| pick_history_entry_for_revert(&loaded, id, fp, true);
        assert!(pick("nonexistent", &a.fingerprint).is_err());
        assert!(pick(&a.id, "wrong-fp").is_err());
        assert_eq!(pick(&a.id, &a.fingerprint).unwrap().id, a.id);

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn unverified_entry_needs_acknowledgement_and_verified_does_not() {
        let home = temp_home("ack");
        let path = serving_history_path(&home);
        let a = record_mlx_serving_start(&path, mlx_snap("/models/a", 8080)).unwrap();
        let pick = |ack| {
            let loaded = load_serving_history(&path).unwrap();
            pick_history_entry_for_revert(&loaded, &a.id, &a.fingerprint, ack)
        };

        assert!(pick(false).unwrap_err().contains("not confirmed healthy"));
        assert!(pick(true).is_ok());
        mark_serving_history_verified(&path, &a.id).unwrap();
        assert!(pick(false).is_ok());

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn edited_config_with_a_stale_fingerprint_is_rejected_on_load() {
        let home = temp_home("tampered");
        let path = serving_history_path(&home);
        record_mlx_serving_start(&path, mlx_snap("/models/a", 8080)).unwrap();
        record_omlx_serving_start(&path, omlx_cfg(8000, "~/m")).unwrap();
        let raw = fs::read_to_string(&path).unwrap();

        for (from, to) in [("/models/a", "/models/evil"), ("~/m", "~/evil")] {
            fs::write(&path, raw.replace(from, to)).unwrap();
            let err = load_serving_history(&path).expect_err("tampered entry must fail");
            assert!(err.contains("does not match its fingerprint"), "{err}");
        }

        fs::remove_dir_all(&home).ok();
    }

    /// Fake server slot: `start` fails for the names in `broken`, otherwise fills the slot.
    async fn replace(
        slot: &Mutex<Option<&'static str>>,
        target: &'static str,
        preflight: Result<(), String>,
        stop: Result<(), String>,
        broken: &[&str],
    ) -> Result<String, String> {
        let current = *slot.lock().unwrap();
        replace_running_config(
            current,
            target,
            async { preflight },
            async {
                stop?;
                *slot.lock().unwrap() = None;
                Ok(())
            },
            |config| async move {
                assert!(slot.lock().unwrap().is_none(), "started over a live server");
                if broken.contains(&config) {
                    return Err(format!("{config} crashed"));
                }
                *slot.lock().unwrap() = Some(config);
                Ok(format!("{config} started"))
            },
        )
        .await
    }

    #[tokio::test]
    async fn refused_target_leaves_the_running_server_up_and_failed_stop_starts_nothing() {
        let slot = Mutex::new(Some("b"));
        let err = replace(&slot, "a", Err("port busy".into()), Ok(()), &[]).await;
        assert_eq!(err, Err("port busy".into()));
        assert_eq!(*slot.lock().unwrap(), Some("b"));

        let err = replace(&slot, "a", Ok(()), Err("stop failed".into()), &[]).await;
        let err = err.unwrap_err();
        assert!(err.contains("stop failed") && err.contains("was not started"));
        assert_eq!(*slot.lock().unwrap(), Some("b"));
    }

    #[tokio::test]
    async fn accepted_target_replaces_the_running_server() {
        let slot = Mutex::new(Some("b"));
        let res = replace(&slot, "a", Ok(()), Ok(()), &[]).await;
        assert_eq!(res, Ok("a started".into()));
        assert_eq!(*slot.lock().unwrap(), Some("a"));
    }

    #[tokio::test]
    async fn failed_target_restores_the_previous_config_and_reports_the_result() {
        let slot = Mutex::new(Some("b"));
        let err = replace(&slot, "a", Ok(()), Ok(()), &["a"])
            .await
            .unwrap_err();
        assert_eq!(*slot.lock().unwrap(), Some("b"));
        assert!(err.contains("a crashed") && err.contains("started again: b started"));

        let err = replace(&slot, "a", Ok(()), Ok(()), &["a", "b"])
            .await
            .unwrap_err();
        assert_eq!(*slot.lock().unwrap(), None);
        assert!(err.contains("b crashed") && err.contains("No server is confirmed running now"));

        let err = replace(&slot, "a", Ok(()), Ok(()), &["a"])
            .await
            .unwrap_err();
        assert!(err.contains("No server was running before"));
    }

    #[tokio::test]
    async fn exit_right_after_spawn_counts_as_a_failed_start() {
        let exited =
            settle_after_start("up.".into(), ONE_SECOND, || async { Err("exited".into()) }).await;
        assert_eq!(exited, Err("exited".into()));
        let healthy = settle_after_start("up.".into(), ONE_SECOND, || async { Ok(true) }).await;
        assert!(healthy.unwrap().contains("It passed its health check"));
        let silent = settle_after_start("up.".into(), ONE_SECOND, || async { Ok(false) }).await;
        assert!(silent.unwrap().contains("unconfirmed"));
    }

    use crate::test_wait::HANG_LIMIT;

    const ONE_SECOND: Duration = Duration::from_secs(1);

    /// Fake model server: 200 on GET (as mlx-lm does even after a failed load) and `completion`
    /// on POST, or no answer at all when it is `None`. Returns its endpoint and the POSTs it got.
    async fn fake_server(
        completion: Option<(u16, &'static str)>,
    ) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let posts = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = posts.clone();
        tokio::spawn(async move {
            let mut silent = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                loop {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    request.extend_from_slice(&buf[..n]);
                    if n == 0 || request.ends_with(b"}") || request.starts_with(b"GET") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).to_string();
                let answer = if request.starts_with("POST") {
                    seen.lock().unwrap().push(request);
                    completion
                } else {
                    Some((200, r#"{"object":"list","data":[]}"#))
                };
                match answer {
                    Some((status, body)) => {
                        let reply = format!("HTTP/1.0 {status} X\r\n\r\n{body}");
                        stream.write_all(reply.as_bytes()).await.ok();
                    }
                    None => silent.push(stream),
                }
            }
        });
        (endpoint, posts)
    }

    /// For a server that answers: the window only bounds a hang (#359).
    async fn probe(endpoint: &str, runtime: MlxRuntime) -> ModelLoad {
        probe_model_load(endpoint, runtime, "/m/a", HANG_LIMIT, || true).await
    }

    #[tokio::test]
    async fn a_server_that_only_lists_models_is_never_confirmed() {
        let (dead_thread, _) = fake_server(None).await;
        assert_eq!(
            probe_model_load(&dead_thread, MlxRuntime::MlxLm, "/m/a", ONE_SECOND, || {
                true
            })
            .await,
            ModelLoad::Unconfirmed
        );

        let (broken, _) = fake_server(Some((404, r#"{"error":"bad weights"}"#))).await;
        let ModelLoad::Failed(reason) = probe(&broken, MlxRuntime::MlxLm).await else {
            panic!("an error answer is a failure");
        };
        assert!(reason.contains("404") && reason.contains("bad weights"));

        let (stranger, _) = fake_server(Some((404, "404 page not found"))).await;
        assert_eq!(
            probe(&stranger, MlxRuntime::MlxLm).await,
            ModelLoad::Unconfirmed
        );
    }

    #[tokio::test]
    async fn one_token_from_the_exact_model_confirms_the_load_on_both_runtimes() {
        for (runtime, route) in [
            (MlxRuntime::MlxLm, "POST /v1/completions "),
            (MlxRuntime::MlxVlm, "POST /v1/chat/completions "),
        ] {
            let (endpoint, posts) = fake_server(Some((200, r#"{"choices":[{}]}"#))).await;
            assert_eq!(probe(&endpoint, runtime).await, ModelLoad::Loaded);
            let posts = posts.lock().unwrap();
            assert_eq!(posts.len(), 1);
            assert!(posts[0].starts_with(route), "{}", posts[0]);
            assert!(posts[0].contains(r#""model":"/m/a""#));
            assert!(posts[0].contains(r#""max_tokens":1"#));
        }
    }

    /// Lines as printed by mlx_lm 0.31.3 on Python 3.14 when `load_default` raises.
    #[test]
    fn a_dead_generation_thread_is_reported_with_its_exception() {
        let mut watch = GenerationThreadWatch::default();
        let mut feed = |lines: &[&str]| lines.iter().find_map(|line| watch.observe(line));
        assert_eq!(
            feed(&["Starting httpd at 127.0.0.1", "ValueError: unrelated"]),
            None
        );
        let reason = feed(&[
            "Exception in thread Thread-1 (_generate):",
            "Traceback (most recent call last):",
            "  File \"server.py\", line 695, in _generate",
            "    self.model_provider.load_default()",
            "FileNotFoundError: config.json missing",
        ]);
        assert!(reason.unwrap().contains("config.json missing"));
    }

    /// D65: how the launcher's refusal reaches the app, as measured on real servers with the
    /// adapter deliberately dropped. 0.31.3 loses its thread; 0.32.2 catches that and answers.
    #[test]
    fn a_refused_adapter_load_is_reported_on_both_mlx_lm_shapes() {
        let mut watch = GenerationThreadWatch::default();
        let reason = [
            "Exception in thread Thread-1 (_generate):",
            "Traceback (most recent call last):",
            "    raise RuntimeError(",
            "    ...<2 lines>...",
            "    )",
            "RuntimeError: KubeMetal: mlx-lm loaded the model without the adapter /a/mine",
        ]
        .iter()
        .find_map(|line| watch.observe(line));
        assert!(reason.unwrap().contains("without the adapter /a/mine"));
        assert!(matches!(
            classify_completion(404, r#"{"error": "generation thread died"}"#),
            ModelLoad::Failed(_)
        ));
    }
}
