use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

use crate::commands::mlx::{
    home_dir, validate_home_subpath, venv_pip, venv_python, EnvSetupStatus,
};
use crate::commands::port_forward::target::{s3_upload, saved_credentials, Reading, S3Remote};
use crate::services::process::{augmented_path, external_command, resolve_bundled_resource};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct RetrieverHit {
    pub rank: u32,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct RetrievalProvenance {
    pub retrievers: Vec<String>,
    pub lexical: Option<RetrieverHit>,
    pub dense: Option<RetrieverHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct RagSearchResult {
    pub id: Option<String>,
    // D22: legacy rows may lack metadata in any mode; retain null rather than invent it.
    pub text: Option<String>,
    pub filename: Option<String>,
    pub source: Option<String>,
    pub chunk_index: u32,
    /// Dense mode is vector distance; lexical mode is SQLite bm25(); hybrid is RRF (higher is better); exact is a metadata match (1.0).
    pub score: f64,
    pub mode: String,
    pub provenance: Option<RetrievalProvenance>,
}

/// Routing is reported at the top level, not per hit, so a zero-hit search still shows
/// which mode/rule ran.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct RagQueryResponse {
    pub resolved_mode: String,
    pub rule: String,
    pub results: Vec<RagSearchResult>,
}

fn parse_query_response(res: serde_json::Value) -> Result<RagQueryResponse, String> {
    serde_json::from_value(res).map_err(|e| format!("Failed to convert to RagQueryResponse: {e}"))
}

fn validate_retrieval_mode(mode: Option<String>) -> Result<String, String> {
    match mode.as_deref().unwrap_or("dense") {
        "auto" => Ok("auto".into()),
        "dense" => Ok("dense".into()),
        "lexical" => Ok("lexical".into()),
        "hybrid" => Ok("hybrid".into()),
        "exact" => Ok("exact".into()),
        _ => {
            Err("Unsupported retrieval mode. Choose auto, dense, lexical, hybrid, or exact.".into())
        }
    }
}

fn retrieval_mode_args(mode: &str) -> [&str; 2] {
    ["--mode", mode]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedIndexFile {
    pub source: String,
    pub reason: String,
}

fn format_index_failure(stdout: &str, stderr: &str) -> String {
    let text = if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    #[derive(Deserialize)]
    struct IndexFailure {
        error: String,
        skipped_files: Vec<SkippedIndexFile>,
    }

    let Ok(failure) = serde_json::from_str::<IndexFailure>(text) else {
        return format!("Indexing failed: {text}");
    };
    // D22: Bound dialog detail to five files; omitted entries remain counted.
    // This costs a short summary; raw output remains the escape hatch for unknown payloads.
    const DETAIL_LIMIT: usize = 5;
    let mut message = format!(
        "Indexing failed: {}\nSkipped files: {}",
        failure.error,
        failure.skipped_files.len()
    );
    for file in failure.skipped_files.iter().take(DETAIL_LIMIT) {
        message.push_str(&format!("\n{}: {}", file.source, file.reason));
    }
    let remaining = failure.skipped_files.len().saturating_sub(DETAIL_LIMIT);
    if remaining > 0 {
        message.push_str(&format!("\nand {remaining} more"));
    }
    message
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexResult {
    pub status: String,
    pub collection: String,
    pub indexed_docs: u32,
    pub total_chunks: u32,
    pub db_path: String,
    pub partial: bool,
    pub skipped_files: Vec<SkippedIndexFile>,
    pub skipped_count: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagStatus {
    pub env_installed: bool,
    pub env_setup: EnvSetupStatus,
    pub indexed_collections: Vec<String>,
}

#[derive(Default)]
pub struct RagState {
    pub env_setup: Mutex<EnvSetupStatus>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct DvcVersionTag {
    pub tag: String,
    pub commit_hash: String,
    pub message: String,
    pub created_at: Option<String>,
    pub dataset_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct DvcStatus {
    pub initialized: bool,
    pub remote_url: Option<String>,
    pub current_tag: Option<String>,
    pub dataset_path: Option<String>,
    pub tags: Vec<DvcVersionTag>,
    pub last_error: Option<String>,
    /// 마지막으로 원격 내용 확인까지 끝난 백업의 대상.
    pub backup_source: Option<String>,
    pub backed_up_at: Option<String>,
    /// 그 대상이 데이터 저장소 전체인지(표 하나만인지).
    pub covers_dataset: bool,
    /// 옛 `.dvc` 설정이 있는데 저장소 전체의 검증된 백업이 없다.
    pub needs_new_backup: bool,
}

pub(crate) fn default_lancedb_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".kubemetal").join("lancedb"))
}

/// `scripts/rag/dvc_backup.py`가 원격 검증까지 끝난 백업에만 남기는 기록.
const DVC_BACKUP_MARKER: &str = ".kubemetal-backup.json";

#[derive(Deserialize)]
struct BackupMarker {
    source: PathBuf,
    remote_url: String,
    verified_at: String,
}

/// `data_dir` 안의 검증된 백업 기록에서 카드에 보일 상태를 만든다. 데이터 폴더의 `.dvc`
/// 존재는 백업의 증거가 아니다(D22). 읽을 수 없는 기록은 `last_error`로 드러낸다.
fn dvc_backup_status(backup_root: &Path, data_dir: &Path) -> DvcStatus {
    // 파이썬 쪽 `source`는 심볼릭 링크를 푼 경로다.
    let real = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let mut backups = Vec::new();
    let mut last_error = None;
    let repos = match std::fs::read_dir(backup_root) {
        Ok(repos) => repos.flatten().map(|entry| entry.path()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            last_error = Some(format!("Cannot read {}: {e}", backup_root.display()));
            Vec::new()
        }
    };
    for repo in repos {
        let record = repo.join(DVC_BACKUP_MARKER);
        if !record.is_file() {
            continue;
        }
        let parsed = std::fs::read_to_string(&record)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                serde_json::from_str::<BackupMarker>(&text).map_err(|e| e.to_string())
            });
        match parsed {
            Ok(marker) if marker.source.starts_with(&real) => backups.push(marker),
            Ok(_) => {}
            Err(e) => last_error = Some(format!("Cannot read {}: {e}", record.display())),
        }
    }
    let whole = backups.iter().any(|marker| marker.source == real);
    let latest = backups
        .into_iter()
        .max_by(|a, b| a.verified_at.cmp(&b.verified_at));
    DvcStatus {
        initialized: latest.is_some(),
        remote_url: latest.as_ref().map(|m| m.remote_url.clone()),
        current_tag: None,
        dataset_path: Some(data_dir.to_string_lossy().to_string()),
        tags: Vec::new(),
        last_error,
        covers_dataset: latest.as_ref().is_some_and(|m| m.source == real),
        backup_source: latest
            .as_ref()
            .map(|m| m.source.to_string_lossy().to_string()),
        backed_up_at: latest.map(|m| m.verified_at),
        needs_new_backup: !whole && data_dir.join(".dvc").is_dir(),
    }
}

/// `ingest_host.py`/`rag_host.py`의 `dvc init`은 항상 `--no-scm`(git 저장소 미생성)으로
/// 실행되므로, 실제 파이프라인에서는 git 태그가 존재하지 않는 것이 정상이다. `git` 실행
/// 실패·비-git 디렉터리 모두 빈 벡터로 수렴시켜 "조회 불가 = 정직하게 빈 값" 규칙을 따른다.
async fn fetch_git_tags(dir: &Path) -> Vec<DvcVersionTag> {
    let Ok(mut cmd) = external_command("git") else {
        return Vec::new();
    };
    let output = cmd
        .arg("-C")
        .arg(dir)
        .args([
            "for-each-ref",
            "refs/tags",
            "--sort=-creatordate",
            "--format=%(refname:short)%09%(objectname:short)%09%(subject)%09%(creatordate:iso-strict)",
        ])
        .output()
        .await;
    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t');
            let tag = parts.next()?.to_string();
            let commit_hash = parts.next()?.to_string();
            let message = parts.next().unwrap_or("").to_string();
            let created_at = parts.next().map(|s| s.to_string());
            Some(DvcVersionTag {
                tag,
                commit_hash,
                message,
                created_at,
                dataset_path: None,
            })
        })
        .collect()
}

#[tauri::command]
pub async fn get_dvc_status() -> Result<DvcStatus, String> {
    let db_dir = default_lancedb_dir()?;
    let backup_root = home_dir()?.join(".kubemetal").join("dvc-backup");
    let mut status = dvc_backup_status(&backup_root, &db_dir);
    if status.initialized {
        status.tags = fetch_git_tags(&db_dir).await;
        status.current_tag = status.tags.first().map(|t| t.tag.clone());
    }
    Ok(status)
}

async fn check_rag_env_installed() -> bool {
    let Ok(venv_py) = venv_python() else {
        return false;
    };
    if !venv_py.is_file() {
        return false;
    }
    let output = tokio::process::Command::new(&venv_py)
        .args(["-c", "import lancedb; import sentence_transformers"])
        .env("PATH", augmented_path())
        .output()
        .await;
    matches!(output, Ok(out) if out.status.success())
}

fn list_lancedb_collections() -> Vec<String> {
    let Ok(db_dir) = default_lancedb_dir() else {
        return Vec::new();
    };
    if !db_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&db_dir) else {
        return Vec::new();
    };

    let mut collections = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(ext) = path.extension() {
                if ext == "lance" {
                    if let Some(name) = path.file_stem() {
                        collections.push(name.to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    collections
}

#[tauri::command]
pub async fn get_rag_status(state: State<'_, RagState>) -> Result<RagStatus, String> {
    let env_installed = check_rag_env_installed().await;
    let env_setup = state.env_setup.lock().map_err(|e| e.to_string())?.clone();
    let indexed_collections = list_lancedb_collections();

    Ok(RagStatus {
        env_installed,
        env_setup,
        indexed_collections,
    })
}

async fn run_rag_env_setup_inner() -> Result<(), String> {
    let venv_py = venv_python()?;
    if !venv_py.is_file() {
        return Err("MLX venv not found. Run setup_mlx_env first.".into());
    }

    let pip = venv_pip()?;
    let out = tokio::process::Command::new(&pip)
        .args([
            "install",
            "-U",
            "lancedb",
            "sentence-transformers",
            "dvc[s3]",
        ])
        .env("PATH", augmented_path())
        .output()
        .await
        .map_err(|e| format!("pip install execution failed: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "RAG package installation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

async fn run_rag_env_setup(app: tauri::AppHandle) {
    let result = run_rag_env_setup_inner().await;
    let state = app.state::<RagState>();
    let mut guard = match state.env_setup.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    match result {
        Ok(()) => {
            guard.state = "done".into();
            guard.error = None;
        }
        Err(e) => {
            guard.state = "error".into();
            guard.error = Some(e);
        }
    }
}

#[tauri::command]
pub async fn setup_rag_env(
    app: tauri::AppHandle,
    state: State<'_, RagState>,
) -> Result<String, String> {
    // D60: the venv is being swapped out — do not install into or run from it.
    crate::commands::mlx::refuse_during_env_rebuild(&app, "install the RAG packages")?;
    {
        let mut guard = state.env_setup.lock().map_err(|e| e.to_string())?;
        if guard.state == "installing" {
            return Err("RAG environment setup is already in progress.".into());
        }
        guard.state = "installing".into();
        guard.error = None;
    }

    tokio::spawn(run_rag_env_setup(app));
    Ok("Started RAG environment (LanceDB, sentence-transformers, DVC) setup.".into())
}

#[tauri::command]
pub async fn index_documents(
    app: tauri::AppHandle,
    docs_path: String,
    collection_name: Option<String>,
    embedding_model: Option<String>,
) -> Result<IndexResult, String> {
    let validated_docs = validate_home_subpath(&docs_path)?;
    let venv_py = venv_python()?;
    if !venv_py.is_file() {
        return Err("MLX venv not found. Run setup_mlx_env and setup_rag_env.".into());
    }

    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let rag_script = resolve_bundled_resource(&resource_dir, "scripts/rag/rag_host.py");
    if !rag_script.is_file() {
        return Err(format!("RAG script not found: {}", rag_script.display()));
    }

    let collection = collection_name.unwrap_or_else(|| "default".to_string());
    let model =
        embedding_model.unwrap_or_else(|| "sentence-transformers/all-MiniLM-L6-v2".to_string());
    let db_dir = default_lancedb_dir()?;

    let output = tokio::process::Command::new(&venv_py)
        .arg(&rag_script)
        .arg("index")
        .arg("--docs-dir")
        .arg(&validated_docs)
        .arg("--db-path")
        .arg(&db_dir)
        .arg("--collection")
        .arg(&collection)
        .arg("--model")
        .arg(&model)
        .env("PATH", augmented_path())
        .output()
        .await
        .map_err(|e| format!("Failed to run RAG indexing process: {e}"))?;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format_index_failure(
            &stdout_str,
            &String::from_utf8_lossy(&output.stderr),
        ));
    }

    let res: serde_json::Value = serde_json::from_str(&stdout_str)
        .map_err(|e| format!("JSON parse failed ({e}): {stdout_str}"))?;

    if res.get("status").and_then(|v| v.as_str()) != Some("ok") {
        let err_msg = res
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("An unknown error occurred.");
        return Err(format!("Indexing error: {err_msg}"));
    }

    let result: IndexResult = serde_json::from_value(res)
        .map_err(|e| format!("Failed to convert to IndexResult struct: {e}"))?;

    Ok(result)
}

#[tauri::command]
pub async fn query_rag(
    app: tauri::AppHandle,
    query: String,
    collection_name: Option<String>,
    top_k: Option<u32>,
    embedding_model: Option<String>,
    mode: Option<String>,
) -> Result<RagQueryResponse, String> {
    if query.trim().is_empty() {
        return Err("Query text cannot be empty.".into());
    }
    let mode = validate_retrieval_mode(mode)?;

    let venv_py = venv_python()?;
    if !venv_py.is_file() {
        return Err("MLX venv not found.".into());
    }

    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let rag_script = resolve_bundled_resource(&resource_dir, "scripts/rag/rag_host.py");
    if !rag_script.is_file() {
        return Err(format!("RAG script not found: {}", rag_script.display()));
    }

    let collection = collection_name.unwrap_or_else(|| "default".to_string());
    let model =
        embedding_model.unwrap_or_else(|| "sentence-transformers/all-MiniLM-L6-v2".to_string());
    let k = top_k.unwrap_or(3);
    let db_dir = default_lancedb_dir()?;

    let output = tokio::process::Command::new(&venv_py)
        .arg(&rag_script)
        .arg("query")
        .arg("--query")
        .arg(&query)
        .arg("--db-path")
        .arg(&db_dir)
        .arg("--collection")
        .arg(&collection)
        .arg("--top-k")
        .arg(k.to_string())
        .arg("--model")
        .arg(&model)
        .args(retrieval_mode_args(&mode))
        .env("PATH", augmented_path())
        .output()
        .await
        .map_err(|e| format!("Failed to run RAG query process: {e}"))?;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "Query failed: {}",
            if stdout_str.trim().is_empty() {
                String::from_utf8_lossy(&output.stderr).to_string()
            } else {
                stdout_str.to_string()
            }
        ));
    }

    let res: serde_json::Value = serde_json::from_str(&stdout_str)
        .map_err(|e| format!("JSON parse failed ({e}): {stdout_str}"))?;

    if res.get("status").and_then(|v| v.as_str()) != Some("ok") {
        let err_msg = res
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("An unknown error occurred.");
        return Err(format!("Query error: {err_msg}"));
    }

    parse_query_response(res)
}

#[cfg(test)]
mod retrieval_mode_tests {
    use super::{format_index_failure, IndexResult};
    use super::{parse_query_response, retrieval_mode_args, validate_retrieval_mode};

    #[test]
    fn index_failure_reports_all_failed_files_with_bounded_details() {
        let payload = serde_json::json!({
            "status": "error",
            "error": "No valid text chunks extracted from documents.",
            "partial": true,
            "skipped_count": 7,
            "skipped_files": (1..=7).map(|i| serde_json::json!({
                "source": format!("file{i}.txt"),
                "reason": "Permission denied"
            })).collect::<Vec<_>>()
        });
        assert_eq!(
            format_index_failure(&payload.to_string(), "ignored stderr"),
            "Indexing failed: No valid text chunks extracted from documents.\nSkipped files: 7\nfile1.txt: Permission denied\nfile2.txt: Permission denied\nfile3.txt: Permission denied\nfile4.txt: Permission denied\nfile5.txt: Permission denied\nand 2 more"
        );
    }

    #[test]
    fn index_failure_preserves_unparsable_output() {
        let raw = "Traceback: index failed\nnot JSON";
        assert_eq!(
            format_index_failure(raw, "ignored"),
            format!("Indexing failed: {raw}")
        );
        assert_eq!(
            format_index_failure(" \n", raw),
            format!("Indexing failed: {raw}")
        );
    }

    #[test]
    fn index_result_preserves_skipped_files() {
        for partial in [false, true] {
            let skipped = if partial {
                serde_json::json!([{"source": "/docs/bad.py", "reason": "PermissionError: denied"}])
            } else {
                serde_json::json!([])
            };
            let value = serde_json::json!({
                "status": "ok", "collection": "docs", "indexed_docs": 1,
                "total_chunks": 1, "db_path": "/db", "partial": partial,
                "skipped_count": if partial { 1 } else { 0 }, "skipped_files": skipped
            });
            let result: IndexResult = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(result).unwrap(), value);
        }
    }

    #[test]
    fn query_response_preserves_null_metadata_in_all_modes() {
        for mode in ["exact", "lexical", "dense", "hybrid"] {
            for metadata in [
                serde_json::json!({"source": null, "filename": null, "text": null}),
                serde_json::json!({}),
            ] {
                let mut row = serde_json::json!({
                    "id": null, "chunk_index": 0, "score": 1.0, "mode": mode
                });
                row.as_object_mut()
                    .unwrap()
                    .extend(metadata.as_object().unwrap().clone());
                let response = parse_query_response(serde_json::json!({
                    "resolved_mode": mode, "rule": "explicit", "results": [row]
                }))
                .unwrap();
                let serialized = serde_json::to_value(response).unwrap();
                for field in ["source", "filename", "text"] {
                    assert_eq!(serialized["results"][0][field], serde_json::Value::Null);
                }
            }
        }
    }

    #[test]
    fn retrieval_mode_allowlist_and_default() {
        assert_eq!(validate_retrieval_mode(None).unwrap(), "dense");
        assert_eq!(
            validate_retrieval_mode(Some("auto".into())).unwrap(),
            "auto"
        );
        assert_eq!(
            validate_retrieval_mode(Some("dense".into())).unwrap(),
            "dense"
        );
        assert_eq!(
            validate_retrieval_mode(Some("lexical".into())).unwrap(),
            "lexical"
        );
        assert_eq!(
            validate_retrieval_mode(Some("hybrid".into())).unwrap(),
            "hybrid"
        );
        assert_eq!(
            validate_retrieval_mode(Some("exact".into())).unwrap(),
            "exact"
        );
        assert_eq!(retrieval_mode_args("exact"), ["--mode", "exact"]);
        assert_eq!(retrieval_mode_args("auto"), ["--mode", "auto"]);
        assert_eq!(retrieval_mode_args("dense"), ["--mode", "dense"]);
        assert_eq!(retrieval_mode_args("hybrid"), ["--mode", "hybrid"]);
        assert_eq!(retrieval_mode_args("lexical"), ["--mode", "lexical"]);
        assert!(validate_retrieval_mode(Some("dense;rm -rf /".into())).is_err());
        assert!(validate_retrieval_mode(Some("invalid".into())).is_err());
    }

    #[test]
    fn query_response_carries_routing_at_top_level_even_with_zero_hits() {
        let empty = parse_query_response(serde_json::json!({
            "status": "ok", "query": "x", "resolved_mode": "lexical",
            "rule": "symbol_or_casing", "results": []
        }))
        .unwrap();
        assert_eq!(empty.resolved_mode, "lexical");
        assert_eq!(empty.rule, "symbol_or_casing");
        assert!(empty.results.is_empty());

        let exact = parse_query_response(serde_json::json!({
            "resolved_mode": "exact", "rule": "explicit", "results": []
        }))
        .unwrap();
        assert_eq!(exact.resolved_mode, "exact");
        assert!(exact.results.is_empty());

        let exact_hit = parse_query_response(serde_json::json!({
            "resolved_mode": "exact", "rule": "explicit",
            "results": [{
                "id": "item_1",
                "text": "content",
                "filename": "README.md",
                "source": "/docs/README.md",
                "chunk_index": 0,
                "score": 1.0,
                "mode": "exact"
            }]
        }))
        .unwrap();
        assert_eq!(exact_hit.resolved_mode, "exact");
        assert_eq!(exact_hit.results.len(), 1);
        assert_eq!(exact_hit.results[0].mode, "exact");
        assert_eq!(exact_hit.results[0].score, 1.0);
        assert_eq!(exact_hit.results[0].filename.as_deref(), Some("README.md"));

        // Per-hit routing fields emitted by rag_host.py are tolerated but not part of the shape.
        let hit = parse_query_response(serde_json::json!({
            "resolved_mode": "hybrid", "rule": "natural_language",
            "results": [{"id": null, "text": "t", "filename": "f", "source": "s",
                "chunk_index": 0, "score": 0.5, "mode": "hybrid",
                "resolved_mode": "hybrid", "rule": "natural_language"}]
        }))
        .unwrap();
        let out = serde_json::to_value(&hit).unwrap();
        assert_eq!(out["resolved_mode"], "hybrid");
        assert_eq!(out["rule"], "natural_language");
        assert!(out["results"][0].get("rule").is_none());

        assert!(parse_query_response(serde_json::json!({"results": []})).is_err());
    }
}

#[tauri::command]
pub async fn dvc_commit_dataset(
    app: tauri::AppHandle,
    data_path: Option<String>,
    bucket_name: Option<String>,
    commit_message: Option<String>,
) -> Result<String, String> {
    let venv_py = venv_python()?;
    if !venv_py.is_file() {
        return Err("MLX venv not found.".into());
    }

    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let rag_script = resolve_bundled_resource(&resource_dir, "scripts/rag/rag_host.py");
    if !rag_script.is_file() {
        return Err(format!("RAG script not found: {}", rag_script.display()));
    }

    let target_dir = match data_path {
        Some(ref p) if !p.trim().is_empty() => validate_home_subpath(p)?,
        _ => default_lancedb_dir()?,
    };

    let bucket = bucket_name.unwrap_or_else(|| "dvc-repo".to_string());
    let message = commit_message.unwrap_or_else(|| "Dataset update".to_string());
    s3_upload(
        || Reading::take(&app),
        saved_credentials,
        |remote| {
            run_dvc_commit(
                &venv_py,
                &rag_script,
                &target_dir,
                remote,
                &bucket,
                &message,
            )
        },
    )
    .await
}

/// `rag_host.py dvc-commit`: the one DVC backup step, shared with data ingest.
pub(crate) async fn run_dvc_commit(
    python: &Path,
    rag_script: &Path,
    data_dir: &Path,
    remote: S3Remote,
    bucket: &str,
    message: &str,
) -> Result<String, String> {
    // D13/D21: 크리덴셜은 CLI 인자(ps로 노출됨)가 아니라 env var로 자식 프로세스에 주입한다.
    let output = tokio::process::Command::new(python)
        .arg(rag_script)
        .arg("dvc-commit")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--remote-url")
        .arg(&remote.url)
        .arg("--bucket")
        .arg(bucket)
        .arg("--message")
        .arg(message)
        .env("PATH", augmented_path())
        .env("KUBEMETAL_S3_ACCESS_KEY", &remote.access_key)
        .env("KUBEMETAL_S3_SECRET_KEY", &remote.secret_key)
        .output()
        .await
        .map_err(|e| format!("Failed to run DVC commit process: {e}"))?;

    dvc_commit_result(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// 성공은 스크립트가 `ok`와 검증 결과 메시지를 함께 낸 경우뿐이다.
fn dvc_commit_result(exited_ok: bool, stdout: &str, stderr: &str) -> Result<String, String> {
    let res: serde_json::Value = serde_json::from_str(stdout).map_err(|e| {
        let detail = if stdout.trim().is_empty() {
            stderr
        } else {
            stdout
        };
        format!("DVC backup failed without a result ({e}): {detail}")
    })?;
    let ok = exited_ok && res.get("status").and_then(|v| v.as_str()) == Some("ok");
    match res.get("message").and_then(|v| v.as_str()) {
        Some(message) if ok => Ok(message.to_string()),
        _ => Err(res
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("DVC backup failed: the script reported no result.")
            .to_string()),
    }
}

#[cfg(test)]
mod dvc_backup_tests {
    use super::*;

    fn write_marker(root: &Path, repo: &str, source: &Path, url: &str, at: &str) {
        let dir = root.join(repo);
        std::fs::create_dir_all(&dir).unwrap();
        let marker =
            serde_json::json!({"source": source, "remote_url": url, "verified_at": at, "files": 1});
        std::fs::write(dir.join(DVC_BACKUP_MARKER), marker.to_string()).unwrap();
    }

    #[test]
    fn dvc_status_counts_only_verified_backups_of_the_data_dir() {
        let tmp = std::env::temp_dir().join(format!("km-dvc-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let data = tmp.join("lance db");
        let root = tmp.join("dvc-backup");
        std::fs::create_dir_all(&data).unwrap();
        let fresh = dvc_backup_status(&root, &data);
        assert!(!fresh.initialized && !fresh.needs_new_backup && fresh.last_error.is_none());

        // An old-style repository inside the data directory proves nothing.
        std::fs::create_dir_all(data.join(".dvc")).unwrap();
        let old = dvc_backup_status(&root, &data);
        assert!(!old.initialized && old.needs_new_backup);

        let data_real = std::fs::canonicalize(&data).unwrap();
        write_marker(
            &root,
            "other",
            &tmp.join("elsewhere"),
            "http://x",
            "2026-03",
        );
        assert!(!dvc_backup_status(&root, &data).initialized);

        // One table is not the whole store: the notice stays.
        write_marker(
            &root,
            "one",
            &data_real.join("a.lance"),
            "http://one",
            "2026-02",
        );
        let partial = dvc_backup_status(&root, &data);
        assert!(partial.initialized && !partial.covers_dataset && partial.needs_new_backup);
        assert_eq!(partial.backed_up_at.as_deref(), Some("2026-02"));
        assert_eq!(
            partial.backup_source.as_deref(),
            data_real.join("a.lance").to_str()
        );

        write_marker(&root, "all", &data_real, "http://all", "2026-01");
        let both = dvc_backup_status(&root, &data);
        assert_eq!(both.remote_url.as_deref(), Some("http://one"));
        assert!(!both.covers_dataset && !both.needs_new_backup);

        write_marker(&root, "all", &data_real, "http://all", "2026-04");
        assert!(dvc_backup_status(&root, &data).covers_dataset);

        std::fs::write(root.join("one").join(DVC_BACKUP_MARKER), "{").unwrap();
        let broken = dvc_backup_status(&root, &data);
        assert!(broken.last_error.unwrap().contains("one"));
        assert!(broken.initialized);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn dvc_backup_marker_name_matches_the_script() {
        let script = include_str!("../../../scripts/rag/dvc_backup.py");
        assert!(script.contains(&format!("MARKER = \"{DVC_BACKUP_MARKER}\"")));
    }

    #[test]
    fn dvc_commit_result_needs_ok_and_a_message() {
        let ok = r#"{"status":"ok","message":"verified"}"#;
        assert_eq!(dvc_commit_result(true, ok, "").unwrap(), "verified");
        assert!(dvc_commit_result(false, ok, "").is_err());
        let odd = r#"{"status":"error","message":"verified"}"#;
        assert!(dvc_commit_result(true, odd, "").is_err());
        assert!(dvc_commit_result(true, r#"{"status":"ok"}"#, "").is_err());
        let failed = r#"{"status":"error","error":"DVC backup failed at dvc add: boom"}"#;
        assert_eq!(
            dvc_commit_result(false, failed, "").unwrap_err(),
            "DVC backup failed at dvc add: boom"
        );
        assert!(dvc_commit_result(false, "", "Traceback")
            .unwrap_err()
            .contains("Traceback"));
    }
}
