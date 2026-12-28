use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

use crate::commands::port_forward::target::{Endpoint, Reading, Refusal};
use crate::services::model_download;
use crate::services::model_download::fetch::{self, RemoteFile};
use crate::services::model_download::{AttemptIdentity, DownloadFailure};
use crate::services::process::external_command;

/// Hugging Face `/api/models?search=...` 실측 스키마(2026-07-21, `Qwen/Qwen3-*` 대상 확인)
/// 응답에는 `_id`, `tags`, `library_name` 등 다른 필드도 있으나 여기서 쓰는 필드만 매핑한다.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct HfModel {
    pub id: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub likes: u64,
    pub pipeline_tag: Option<String>,
    /// safetensors 가중치 용량(바이트) 추정치 — `safetensors.parameters`의 dtype별 텐서 원소 수 ×
    /// dtype 바이트폭 합(아래 `estimate_size_bytes`). **다운로드 크기가 아니다(D57)**: 다중 구성
    /// 리포지토리는 훨씬 클 수 있다. safetensors가 아니거나(GGUF 전용 등) 메타데이터가 없거나,
    /// 모르는 dtype이 있거나 합이 0이면 `None`.
    pub size_bytes: Option<u64>,
}

/// `expand[]=safetensors` 실측(2026-07-21, `mlx-community/Qwen2.5-7B-Instruct-4bit` 대상):
/// `parameters`는 dtype -> 텐서 원소 수 맵이다. 실제 `model.safetensors` 파일 크기(블롭 API로
/// 대조 확인, 약 4.30GB)와 이 필드로 계산한 바이트 합계가 거의 일치했다(F16 2바이트 +
/// U32 4바이트 가중합 ≈ 4.284GB) — MLX 4bit 양자화 텐서가 U32에 패킹되어 있어도 바이트
/// 단위 합산은 실제 파일 크기를 정확히 반영한다.
#[derive(Debug, Deserialize)]
struct HfSafetensorsInfo {
    #[serde(default)]
    parameters: HashMap<String, u64>,
}

#[derive(Debug, Deserialize)]
struct HfModelRaw {
    id: String,
    #[serde(default)]
    downloads: u64,
    #[serde(default)]
    likes: u64,
    pipeline_tag: Option<String>,
    safetensors: Option<HfSafetensorsInfo>,
}

/// safetensors dtype 태그의 바이트 폭. 알려지지 않은 태그는 0 — `estimate_size_bytes`는
/// 그런 태그가 하나라도 있으면 과소평가 대신 `None`(알 수 없음)을 돌려준다(D57).
fn dtype_byte_width(dtype: &str) -> u64 {
    match dtype {
        "F64" | "I64" | "U64" => 8,
        "F32" | "I32" | "U32" => 4,
        "F16" | "BF16" | "I16" | "U16" => 2,
        "I8" | "U8" | "BOOL" | "F8_E4M3" | "F8_E5M2" => 1,
        _ => 0,
    }
}

/// D57: this is HF's `safetensors.parameters` index (tensor counts × dtype width),
/// **not** the repository's download size — multi-component repos (diffusers
/// subfolders, several model variants) can be many times larger
/// (`MiniMaxAI/MiniMax-H3`: 61.7GB estimate vs 498.5GB tree). An unknown dtype or a
/// zero sum is `None` ("unknown") instead of an undercount or "0MB".
fn estimate_size_bytes(info: &HfSafetensorsInfo) -> Option<u64> {
    if info.parameters.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for (dtype, count) in &info.parameters {
        let width = dtype_byte_width(dtype);
        if width == 0 {
            return None;
        }
        total = total.checked_add(count.checked_mul(width)?)?;
    }
    (total > 0).then_some(total)
}

impl From<HfModelRaw> for HfModel {
    fn from(raw: HfModelRaw) -> Self {
        let size_bytes = raw.safetensors.as_ref().and_then(estimate_size_bytes);
        HfModel {
            id: raw.id,
            downloads: raw.downloads,
            likes: raw.likes,
            pipeline_tag: raw.pipeline_tag,
            size_bytes,
        }
    }
}

/// `/api/models/{repo_id}/tree/{rev}?recursive=true` 실측 스키마 중 필요한 필드만 매핑.
/// `type`은 "file" | "directory"이며, 디렉터리 항목은 다운로드 대상에서 제외한다.
/// `size`/`lfs.size`는 D56의 "이미 완전한 파일은 건너뛰기" 판정에 쓴다(LFS면 `lfs.size` 우선).
#[derive(Debug, Deserialize)]
struct HfTreeEntry {
    #[serde(rename = "type")]
    entry_type: String,
    path: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    lfs: Option<HfLfsInfo>,
}

#[derive(Debug, Deserialize)]
struct HfLfsInfo {
    size: u64,
    /// sha256 of the content for LFS files (D56 resume verification).
    #[serde(default)]
    oid: Option<String>,
}

impl HfTreeEntry {
    fn lfs_sha256(&self) -> Option<String> {
        self.lfs
            .as_ref()
            .and_then(|lfs| lfs.oid.as_deref())
            .filter(|oid| {
                oid.len() == 64
                    && oid
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .map(str::to_string)
    }

    fn expected_size(&self) -> Option<u64> {
        self.lfs.as_ref().map(|lfs| lfs.size).or(self.size)
    }
}

/// `/api/models/{repo_id}` 응답 중 현재 커밋 sha만 쓴다(D56 리비전 고정).
#[derive(Debug, Deserialize)]
struct HfModelInfo {
    sha: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct DownloadStatus {
    pub repo_id: String,
    pub total_files: u32,
    pub done_files: u32,
    pub state: String, // "downloading" | "done" | "error"
    pub error: Option<String>,
    /// D56: this run adopted a kept partial attempt for the same repo + commit.
    pub resumed: bool,
    /// D56: on error, the partial payload was kept and marked for resume.
    pub resumable: bool,
    /// D57: sum of the pinned tree's file sizes (`lfs.size`, else `size`); `None`
    /// until the tree is listed, or when any file has no listed size.
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct LocalModel {
    pub repo_id: String,
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct RegisteredModel {
    pub name: String,
    pub latest_version: Option<String>,
    pub last_updated_ms: Option<i64>,
}

/// `/api/2.0/mlflow/registered-models/search` 실측 스키마(2026-07-21, MLflow 3.x,
/// `localhost:5001` 포트포워딩 경유 확인). 모델이 없으면 `registered_models` 필드 자체가
/// 응답 JSON에서 생략되므로(`{}`) `#[serde(default)]`로 빈 벡터 취급한다.
#[derive(Debug, Deserialize)]
struct MlflowSearchResponse {
    #[serde(default)]
    registered_models: Vec<MlflowRegisteredModel>,
}

#[derive(Debug, Deserialize)]
struct MlflowRegisteredModel {
    name: String,
    #[serde(default)]
    last_updated_timestamp: Option<i64>,
    #[serde(default)]
    latest_versions: Vec<MlflowModelVersion>,
}

#[derive(Debug, Deserialize)]
struct MlflowModelVersion {
    version: String,
}

#[derive(Default)]
pub struct ModelHubState(pub Mutex<HashMap<String, DownloadStatus>>);

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// `owner/name` 형태의 repo_id를 로컬 저장 경로 / 오브젝트 스토리지 키에 쓸 슬러그로 변환한다.
fn slug(repo_id: &str) -> String {
    repo_id.replace('/', "__")
}

/// repo_id는 `owner/name` 정확히 두 세그먼트여야 하고 각 세그먼트는 `[A-Za-z0-9._-]+`만 허용한다
/// (`^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$`와 동치). 원격에서 온 값이 아니라 사용자가 UI에서
/// 선택한 검색 결과의 `id`이지만, 이후 로컬 경로/URL/스토리지 키 조립에 그대로 쓰이므로
/// 슬러그 변환 이전에 형식을 고정해 경로 탈출 소스를 원천 차단한다.
fn validate_repo_id(repo_id: &str) -> Result<(), String> {
    let is_valid_segment = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
            // "." / ".." 같은 점(dot)만으로 구성된 세그먼트는 문자 클래스상 정규식을 통과하지만
            // traversal 성분(CurDir/ParentDir)과 동일한 의미를 가지므로 별도로 거부한다.
            && s.chars().any(|c| c != '.')
    };
    let parts: Vec<&str> = repo_id.split('/').collect();
    if parts.len() == 2 && is_valid_segment(parts[0]) && is_valid_segment(parts[1]) {
        Ok(())
    } else {
        Err(format!("Invalid repo_id format: {repo_id}"))
    }
}

/// HF tree API의 `file.path`나 로컬 스캔 결과처럼 신뢰할 수 없는 상대 경로 문자열(`p`)을
/// 검증한다. 절대경로는 거부하고, 각 `Component`가 `Normal`이 아니면(ParentDir/CurDir/
/// RootDir/Prefix) 즉시 Err. 호출부는 반환된 `PathBuf`를 `base.join(&rel)`한 뒤 반드시
/// `starts_with(base)`로 재확인해야 한다(이중 방어 — 이 함수 자체도 방어선이지만 호출부의
/// 명시적 재검증이 마지막 방어선이다).
fn safe_rel(p: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(p);
    if candidate.is_absolute() {
        return Err(format!("Absolute paths are not allowed: {p}"));
    }
    let mut rel = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => rel.push(part),
            _ => return Err(format!("Disallowed path component: {p}")),
        }
    }
    if rel.as_os_str().is_empty() {
        return Err(format!("Empty path is not allowed: {p}"));
    }
    Ok(rel)
}

/// `safe_rel`로 검증된 상대 경로의 각 세그먼트를 percent-encode해 URL 경로로 조립한다.
fn rel_to_url_path(rel: &Path) -> String {
    rel.iter()
        .map(|part| percent_encode(&part.to_string_lossy()))
        .collect::<Vec<_>>()
        .join("/")
}

fn models_root() -> Result<PathBuf, String> {
    let home = std::env::var("HOME")
        .map_err(|_| "Could not find HOME environment variable.".to_string())?;
    Ok(PathBuf::from(home).join(".kubemetal").join("models"))
}

fn dir_size(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            total += dir_size(&entry.path())?;
        } else {
            total += entry.metadata()?.len();
        }
    }
    Ok(total)
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(base, &path, out)?;
        } else {
            out.push(path.strip_prefix(base).unwrap().to_path_buf());
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn search_hf_models(
    query: String,
    limit: u32,
    author: Option<String>,
) -> Result<Vec<HfModel>, String> {
    // expand[] 파라미터를 하나라도 지정하면 HF API가 기본 필드 세트를 내려주지 않고
    // 지정한 필드로 완전히 대체한다(2026-07-21 실측) — 그래서 원래 기본 응답에 있던
    // downloads/likes/pipeline_tag까지 전부 명시해야 하고, 여기에 용량 계산용
    // safetensors도 함께 추가한다.
    let mut url = format!(
        "https://huggingface.co/api/models?search={}&limit={}&sort=downloads\
         &expand%5B%5D=downloads&expand%5B%5D=likes&expand%5B%5D=pipeline_tag\
         &expand%5B%5D=safetensors",
        percent_encode(&query),
        limit
    );
    // 빈 query("")도 HF API가 그대로 받아들이며(2026-07-21 실측), author만으로 필터링된
    // 인기 모델 목록을 반환한다 — "인기 MLX 모델" 자동 로드에 사용.
    if let Some(author) = author.filter(|a| !a.is_empty()) {
        url.push_str(&format!("&author={}", percent_encode(&author)));
    }
    let output = external_command("curl")?
        .args(["-sL", &url])
        .output()
        .await
        .map_err(|e| format!("curl execution failed: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "Hugging Face search failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let raw: Vec<HfModelRaw> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Failed to parse Hugging Face response: {e}"))?;
    Ok(raw.into_iter().map(HfModel::from).collect())
}

fn update_status(app: &tauri::AppHandle, repo_id: &str, f: impl FnOnce(&mut DownloadStatus)) {
    let state = app.state::<ModelHubState>();
    let mut guard = match state.0.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if let Some(status) = guard.get_mut(repo_id) {
        f(status);
    }
}

fn parse_tree_page(tree: &[u8]) -> Result<Vec<HfTreeEntry>, String> {
    serde_json::from_slice(tree).map_err(|e| format!("Failed to parse file list: {e}"))
}

fn select_files(entries: Vec<HfTreeEntry>) -> Result<Vec<HfTreeEntry>, String> {
    let files: Vec<HfTreeEntry> = entries
        .into_iter()
        .filter(|e| e.entry_type == "file")
        .collect();

    // D22: reject missing payload before creating an attempt. Cost: empty repos
    // cannot download; retry once the repository contains files.
    if files.is_empty() {
        return Err("Hugging Face file tree contains no downloadable files".into());
    }
    Ok(files)
}

#[cfg(test)]
fn download_files(tree: &[u8]) -> Result<Vec<HfTreeEntry>, String> {
    select_files(parse_tree_page(tree)?)
}

/// D56: the tree API pages (~1000 entries) with an RFC 8288 `Link: <…>; rel="next"`.
/// The next URL must stay on this repo's tree at the pinned commit, or the listing
/// fails — a foreign or unparseable link never becomes a silently short file list.
fn next_page(link: &str, base: &str) -> Result<Option<String>, String> {
    for part in link.split(',') {
        let mut fields = part.split(';').map(str::trim);
        let Some(target) = fields.next() else {
            continue;
        };
        if !fields
            .any(|f| f.eq_ignore_ascii_case("rel=\"next\"") || f.eq_ignore_ascii_case("rel=next"))
        {
            continue;
        }
        let url = target
            .strip_prefix('<')
            .and_then(|t| t.strip_suffix('>'))
            .ok_or_else(|| format!("Unparseable file-list page link: {part:?}"))?;
        if !url.starts_with(&format!("{base}?")) {
            return Err(format!(
                "File-list page link left the pinned tree ({url}); refusing a partial list"
            ));
        }
        return Ok(Some(url.to_string()));
    }
    Ok(None)
}

/// Upper bound on followed pages (~1000 entries each), so a looping cursor fails.
const MAX_TREE_PAGES: usize = 500;

async fn list_tree(
    repo_id: &str,
    revision: &str,
    page_limit: Option<u32>,
) -> Result<Vec<HfTreeEntry>, String> {
    let base = format!("https://huggingface.co/api/models/{repo_id}/tree/{revision}");
    let mut url = format!("{base}?recursive=true");
    if let Some(limit) = page_limit {
        url.push_str(&format!("&limit={limit}"));
    }
    let mut entries = Vec::new();
    for page in 1..=MAX_TREE_PAGES {
        let (body, link) =
            curl_metadata(&url, &format!("Fetching file list page {page}"), true).await?;
        entries.extend(parse_tree_page(&body)?);
        match next_page(&link, &base)? {
            Some(next) => url = next,
            None => return Ok(entries),
        }
    }
    Err(format!(
        "File list still had more pages after {MAX_TREE_PAGES}; refusing a partial list"
    ))
}

fn parse_revision(info: &[u8]) -> Result<String, String> {
    let info: HfModelInfo = serde_json::from_slice(info)
        .map_err(|e| format!("Failed to parse Hugging Face model info: {e}"))?;
    match info.sha {
        Some(sha) if model_download::is_commit_sha(&sha) => Ok(sha),
        Some(sha) => Err(format!(
            "Hugging Face returned an unrecognized commit id: {sha:?}"
        )),
        None => Err("Hugging Face model info has no commit sha".into()),
    }
}

/// D56: every file URL uses the pinned commit, so resumed files cannot mix revisions.
fn plan_files(
    repo_id: &str,
    revision: &str,
    entries: Vec<HfTreeEntry>,
) -> Result<Vec<RemoteFile>, String> {
    select_files(entries)?
        .into_iter()
        .map(|file| {
            let rel = safe_rel(&file.path)?;
            Ok(RemoteFile {
                url: format!(
                    "https://huggingface.co/{repo_id}/resolve/{revision}/{}",
                    rel_to_url_path(&rel)
                ),
                expected_size: file.expected_size(),
                sha256: file.lfs_sha256(),
                rel,
            })
        })
        .collect()
}

/// Metadata GET: `-f` makes an HTTP error page a failure instead of "JSON" to parse.
/// With `with_link`, also returns the final response's `Link` header (tree paging);
/// it is appended after the body on a last line of its own, which a header can't span.
async fn curl_metadata(
    url: &str,
    what: &str,
    with_link: bool,
) -> Result<(Vec<u8>, String), String> {
    let mut command = external_command("curl")?;
    command
        .kill_on_drop(true)
        .args(fetch::CURL_BASE_ARGS)
        .args(fetch::CURL_METADATA_RETRY)
        .args(["--max-time", "120"]);
    if with_link {
        command.args(["-w", "\n%header{link}"]);
    }
    let output = command
        .arg(url)
        .output()
        .await
        .map_err(|e| format!("curl execution failed: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{what} failed: {}",
            fetch::describe_curl_failure(output.status.code(), "", &output.stderr)
        ));
    }
    if !with_link {
        return Ok((output.stdout, String::new()));
    }
    let split = output
        .stdout
        .iter()
        .rposition(|&b| b == b'\n')
        .ok_or_else(|| format!("{what} failed: curl output had no header trailer"))?;
    let link = String::from_utf8_lossy(&output.stdout[split + 1..])
        .trim()
        .to_string();
    let mut body = output.stdout;
    body.truncate(split);
    Ok((body, link))
}

pub(crate) struct HfPlan {
    identity: AttemptIdentity,
    files: Vec<RemoteFile>,
}

/// Resolves the repo's current commit once, then lists the tree at that commit.
pub(crate) async fn resolve_plan(repo_id: &str) -> Result<HfPlan, String> {
    resolve_plan_paged(repo_id, None).await
}

/// `page_limit` forces small pages (live paging test); production uses the API default.
async fn resolve_plan_paged(repo_id: &str, page_limit: Option<u32>) -> Result<HfPlan, String> {
    validate_repo_id(repo_id)?;
    let (info, _) = curl_metadata(
        &format!("https://huggingface.co/api/models/{repo_id}"),
        "Fetching model revision",
        false,
    )
    .await?;
    let revision = parse_revision(&info)?;
    let entries = list_tree(repo_id, &revision, page_limit).await?;
    let files = plan_files(repo_id, &revision, entries)?;
    Ok(HfPlan {
        identity: AttemptIdentity {
            repo_id: repo_id.to_string(),
            revision,
        },
        files,
    })
}

/// Known once the attempt is ready: file count, tree total (D57) and adoption (D56).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DownloadStart {
    pub total_files: u32,
    pub total_bytes: Option<u64>,
    pub resumed: bool,
}

/// Download core without Tauri state: `on_start` once the attempt is ready and the
/// D57 disk precheck passed, `on_file()` per complete (downloaded or present) file.
pub(crate) async fn download_plan<F, Fut>(
    models: PathBuf,
    plan: HfPlan,
    fetch: F,
    retry_delay: std::time::Duration,
    free_bytes: fn(&Path) -> Result<u64, String>,
    on_start: impl FnOnce(DownloadStart),
    on_file: impl FnMut(),
) -> Result<(), DownloadFailure>
where
    F: Fn(String, PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), fetch::FetchError>>,
{
    let HfPlan { identity, files } = plan;
    let name = slug(&identity.repo_id);
    let files = std::sync::Arc::new(files);
    model_download::download(models, name, identity, move |payload, resumed| async move {
        let total_bytes = fetch::total_bytes(&files);
        // D57: refuse before transferring anything if the volume cannot hold the rest.
        let (check_payload, check_files) = (payload.clone(), files.clone());
        tokio::task::spawn_blocking(move || {
            fetch::check_disk_space(&check_payload, &check_files, free_bytes)
        })
        .await
        .map_err(|e| format!("Disk space check task failed: {e}"))??;
        on_start(DownloadStart {
            total_files: files.len() as u32,
            total_bytes,
            resumed,
        });
        fetch::fetch_all(&payload, &files, fetch, retry_delay, on_file).await
    })
    .await
}

async fn run_download_inner(app: &tauri::AppHandle, repo_id: &str) -> Result<(), DownloadFailure> {
    let plan = resolve_plan(repo_id)
        .await
        .map_err(DownloadFailure::plain)?;
    update_status(app, repo_id, |s| {
        s.total_files = plan.files.len() as u32;
        s.total_bytes = fetch::total_bytes(&plan.files);
    });
    download_plan(
        models_root().map_err(DownloadFailure::plain)?,
        plan,
        fetch::curl_fetch,
        fetch::RETRY_DELAY,
        fetch::free_bytes,
        |start| {
            update_status(app, repo_id, |s| {
                s.total_files = start.total_files;
                s.total_bytes = start.total_bytes;
                s.resumed = start.resumed;
            })
        },
        || update_status(app, repo_id, |s| s.done_files += 1),
    )
    .await?;

    update_status(app, repo_id, |s| {
        s.state = "done".into();
    });
    Ok(())
}

async fn run_download(app: tauri::AppHandle, repo_id: String) {
    if let Err(e) = run_download_inner(&app, &repo_id).await {
        update_status(&app, &repo_id, |s| {
            s.state = "error".into();
            s.error = Some(e.message);
            s.resumable = e.resumable;
        });
    }
}

#[tauri::command]
pub async fn download_hf_model(
    app: tauri::AppHandle,
    state: State<'_, ModelHubState>,
    repo_id: String,
) -> Result<String, String> {
    validate_repo_id(&repo_id)?;
    {
        let mut guard = state.0.lock().map_err(|e| e.to_string())?;
        if let Some(existing) = guard.get(&repo_id) {
            if existing.state == "downloading" {
                return Err(format!("{repo_id} download is already in progress."));
            }
        }
        guard.insert(
            repo_id.clone(),
            DownloadStatus {
                repo_id: repo_id.clone(),
                total_files: 0,
                done_files: 0,
                state: "downloading".into(),
                error: None,
                resumed: false,
                resumable: false,
                total_bytes: None,
            },
        );
    }

    tokio::spawn(run_download(app, repo_id.clone()));

    Ok(format!("Started download for {repo_id}."))
}

#[tauri::command]
pub async fn get_model_downloads(
    state: State<'_, ModelHubState>,
) -> Result<Vec<DownloadStatus>, String> {
    let guard = state.0.lock().map_err(|e| e.to_string())?;
    Ok(guard.values().cloned().collect())
}

#[tauri::command]
pub async fn list_model_download_staging(
) -> Result<model_download::inventory::StagingInventory, String> {
    model_download::inventory::list(models_root()?).await
}

/// D61 (#221): removes ONE staging attempt by its inventory id. Accepts no path; refuses
/// with an explicit reason (`invalid_id`, `not_found`, `not_a_directory`, `active`,
/// `in_use`, `identity_changed`, `partially_removed`, `io_error`) instead of guessing.
/// A `removing-*` id resumes an earlier removal.
#[tauri::command]
pub async fn remove_model_download_staging(
    id: String,
) -> Result<model_download::removal::RemovedStagingAttempt, String> {
    model_download::removal::remove_attempt(models_root()?, id).await
}

#[tauri::command]
pub fn list_local_models() -> Result<Vec<LocalModel>, String> {
    list_local_models_at(&models_root()?)
}

pub(crate) fn list_local_models_at(root: &Path) -> Result<Vec<LocalModel>, String> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    let entries =
        std::fs::read_dir(root).map_err(|e| format!("Failed to read model directory: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        // `entry.file_type()`은 심볼릭 링크를 따라가지 않는다 — HF 캐시의 모델을 수 GB
        // 복사하는 대신 링크해 둔 디렉터리가 목록에서 조용히 빠졌다(2026-07-27 실측,
        // Qwen2-VL 링크가 서빙 카드에 안 보임). `path().is_dir()`는 링크를 따라간다.
        if entry.path().is_dir() {
            let dir_name = entry.file_name().to_string_lossy().to_string();
            let size_bytes = dir_size(&entry.path()).unwrap_or(0);
            result.push(LocalModel {
                repo_id: dir_name.replace("__", "/"),
                path: entry.path().to_string_lossy().to_string(),
                size_bytes,
            });
        }
    }
    Ok(result)
}

#[tauri::command]
pub async fn upload_model_to_storage(
    app: tauri::AppHandle,
    repo_id: String,
) -> Result<String, String> {
    validate_repo_id(&repo_id)?;
    let dir = models_root()?.join(slug(&repo_id));
    if !dir.is_dir() {
        return Err(format!(
            "Local model directory not found for {repo_id}: {}",
            dir.display()
        ));
    }
    upload_dir(&dir, &repo_id, || Reading::take(&app)).await
}

/// The endpoint every request of one operation goes to. `read` is asked again before each
/// further request: if the forward now leads elsewhere, the operation stops.
async fn still_at<F: Future<Output = Result<Reading, String>>>(
    read: &impl Fn() -> F,
    service: &'static str,
    first: &Endpoint,
    sent: usize,
) -> Result<(), String> {
    let reading = read().await?;
    let refusal = match reading.endpoint(service) {
        Ok(now) if now == *first => return Ok(()),
        Ok(_) => reading.refusal("moved", service),
        Err(refusal) => refusal,
    };
    Err(Refusal { sent, ..refusal }.into())
}

/// D70: nothing is sent unless the forward leads to the saved target.
async fn upload_dir<F: Future<Output = Result<Reading, String>>>(
    dir: &Path,
    repo_id: &str,
    read: impl Fn() -> F,
) -> Result<String, String> {
    let repo_slug = slug(repo_id);
    let s3 = read().await?.endpoint("seaweedfs-s3")?;

    let create_bucket = external_command("curl")?
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-X",
            "PUT",
            &format!("{}/models", s3.url),
        ])
        .output()
        .await
        .map_err(|e| {
            format!(
                "Failed to connect to SeaweedFS (8333) — check that port forwarding is active: {e}"
            )
        })?;
    let bucket_code = String::from_utf8_lossy(&create_bucket.stdout).to_string();
    if !(bucket_code.starts_with('2') || bucket_code == "409") {
        return Err(format!(
            "Failed to create SeaweedFS bucket (HTTP {bucket_code}) — check that port forwarding (8333) is active."
        ));
    }

    let files = list_repo_files(dir).map_err(|e| format!("Failed to list local files: {e}"))?;
    if files.is_empty() {
        return Err(format!("{repo_id}: no local files to upload."));
    }

    for (sent, rel) in files.iter().enumerate() {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        // 로컬 디렉터리 스캔이라 위험도는 낮지만, S3 키로 쓰기 전 동일한 safe_rel 규칙으로
        // 정규화/재검증한다(이중 방어 원칙을 업로드 경로에도 동일 적용).
        let safe_rel_path = safe_rel(&rel_str)?;
        let abs = dir.join(&safe_rel_path);
        if !abs.starts_with(dir) {
            return Err(format!("Path traversal detected: {rel_str}"));
        }
        let url = format!(
            "{}/models/{repo_slug}/{}",
            s3.url,
            rel_to_url_path(&safe_rel_path)
        );
        // The bucket request was accepted, and so were the files before this one.
        still_at(&read, "seaweedfs-s3", &s3, sent + 1).await?;
        let out = external_command("curl")?
            .args(UPLOAD_CURL_ARGS)
            .arg(&abs)
            .arg(&url)
            .output()
            .await
            .map_err(|e| format!("curl execution failed ({rel_str}): {e}"))?;
        if let Some(reason) = upload_failure(out.status.code(), &out.stdout, &out.stderr) {
            return Err(format!("{rel_str} upload failed ({reason})"));
        }
    }

    Ok(format!(
        "{repo_id} ({} files) uploaded to SeaweedFS models bucket.",
        files.len()
    ))
}

/// curl argv for one S3 PUT; the file path and the URL follow. `-T` streams the file from
/// disk. `--data-binary @file` reads the whole file into memory first: on a 5.35 GB
/// safetensors shard curl died with "option --data-binary: out of memory" before sending
/// anything, and with `-s` alone that left an empty HTTP code (measured 2026-11-29).
/// `-sS` keeps curl's own error text.
const UPLOAD_CURL_ARGS: [&str; 6] = ["-sS", "-o", "/dev/null", "-w", "%{http_code}", "-T"];

/// `None` when the PUT succeeded (curl exit 0 and a 2xx status). Otherwise a reason that
/// is never empty: the HTTP status when there is one, curl's exit code and its stderr.
fn upload_failure(exit_code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let code = String::from_utf8_lossy(stdout).trim().to_string();
    if exit_code == Some(0) && code.starts_with('2') {
        return None;
    }
    let mut parts = Vec::new();
    if !code.is_empty() && code != "000" {
        parts.push(format!("HTTP {code}"));
    }
    match exit_code {
        Some(0) => {}
        Some(n) => parts.push(format!("curl exit {n}")),
        None => parts.push("curl terminated by a signal".to_string()),
    }
    let detail = String::from_utf8_lossy(stderr);
    let detail = detail.trim();
    if !detail.is_empty() {
        parts.push(detail.chars().take(300).collect());
    }
    if parts.is_empty() {
        parts.push("no HTTP status and no curl error output".to_string());
    }
    Some(parts.join("; "))
}

fn list_repo_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    collect_files(dir, dir, &mut out)?;
    Ok(out)
}

#[tauri::command]
pub async fn register_model_mlflow(
    app: tauri::AppHandle,
    repo_id: String,
) -> Result<String, String> {
    validate_repo_id(&repo_id)?;
    register_at(&repo_id, || Reading::take(&app)).await
}

async fn register_at<F: Future<Output = Result<Reading, String>>>(
    repo_id: &str,
    read: impl Fn() -> F,
) -> Result<String, String> {
    let repo_slug = slug(repo_id);
    let mlflow = read().await?.endpoint("mlflow")?;

    let create_body = serde_json::json!({ "name": repo_slug }).to_string();
    let create_out = external_command("curl")?
        .args([
            "-s",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-d",
            &create_body,
            &format!("{}/api/2.0/mlflow/registered-models/create", mlflow.url),
        ])
        .output()
        .await
        .map_err(|e| {
            format!(
                "Failed to connect to MLflow (5001) — check that port forwarding is active: {e}"
            )
        })?;

    let create_json: serde_json::Value =
        serde_json::from_slice(&create_out.stdout).unwrap_or(serde_json::json!({}));
    if let Some(code) = create_json.get("error_code").and_then(|v| v.as_str()) {
        if code != "RESOURCE_ALREADY_EXISTS" {
            return Err(format!(
                "Failed to register MLflow model: {}",
                create_json
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or(code)
            ));
        }
    }

    let source = format!("s3://models/{repo_slug}");
    let version_body = serde_json::json!({ "name": repo_slug, "source": source }).to_string();
    still_at(&read, "mlflow", &mlflow, 1).await?;
    let version_out = external_command("curl")?
        .args([
            "-s",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-d",
            &version_body,
            &format!("{}/api/2.0/mlflow/model-versions/create", mlflow.url),
        ])
        .output()
        .await
        .map_err(|e| format!("Failed to connect to MLflow (5001): {e}"))?;

    let version_json: serde_json::Value = serde_json::from_slice(&version_out.stdout)
        .map_err(|e| format!("Failed to parse MLflow response: {e}"))?;

    if let Some(code) = version_json.get("error_code").and_then(|v| v.as_str()) {
        return Err(format!(
            "Failed to register MLflow model version: {}",
            version_json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or(code)
        ));
    }

    let version = version_json["model_version"]["version"]
        .as_str()
        .ok_or_else(|| "MLflow response is missing the version field.".to_string())?;

    Ok(format!(
        "{repo_id} registered in MLflow Model Registry as {repo_slug} v{version}."
    ))
}

#[tauri::command]
pub async fn list_registered_models(app: tauri::AppHandle) -> Result<Vec<RegisteredModel>, String> {
    list_at(&Reading::take(&app).await?).await
}

/// Another cluster's registry is not shown as the saved target's (D70).
async fn list_at(reading: &Reading) -> Result<Vec<RegisteredModel>, String> {
    let mlflow = reading.endpoint("mlflow")?;
    let output = external_command("curl")?
        .args([
            "-s",
            &format!("{}/api/2.0/mlflow/registered-models/search", mlflow.url),
        ])
        .output()
        .await
        .map_err(|e| {
            format!(
                "Failed to connect to MLflow (5001) — check that port forwarding is active: {e}"
            )
        })?;

    if !output.status.success() {
        return Err(format!(
            "Failed to fetch MLflow registered models: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let parsed: MlflowSearchResponse = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Failed to parse MLflow response: {e}"))?;

    Ok(parsed
        .registered_models
        .into_iter()
        .map(|m| RegisteredModel {
            name: m.name,
            latest_version: m.latest_versions.first().map(|v| v.version.clone()),
            last_updated_ms: m.last_updated_timestamp,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    /// SeaweedFS is a Go process: without GOMEMLIMIT below the container limit, the GC lets
    /// the heap pass the limit during a large upload and the pod is OOMKilled (measured
    /// 2026-11-29). The two numbers live in one manifest; fail if they drift apart.
    #[test]
    fn seaweedfs_gomemlimit_stays_below_its_memory_limit() {
        const MANIFEST: &str = include_str!("../../../scripts/k8s/seaweedfs-deployment.yaml");
        let mib = |marker: &str, suffix: &str| -> u64 {
            let line = MANIFEST
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with(marker) && l.ends_with(suffix))
                .unwrap_or_else(|| {
                    panic!("no `{marker} …{suffix}` line in seaweedfs-deployment.yaml")
                });
            line[marker.len()..line.len() - suffix.len()]
                .trim()
                .parse()
                .unwrap()
        };
        let gomemlimit = mib("value:", "MiB");
        let limits = MANIFEST.split("limits:").nth(1).expect("limits block");
        let limit: u64 = limits
            .lines()
            .map(str::trim)
            .find_map(|l| {
                l.strip_prefix("memory:")?
                    .trim()
                    .strip_suffix("Mi")?
                    .parse()
                    .ok()
            })
            .expect("memory limit in Mi");
        assert!(MANIFEST.contains("- name: GOMEMLIMIT"));
        assert!(
            gomemlimit < limit,
            "GOMEMLIMIT {gomemlimit}MiB must be below the {limit}Mi limit"
        );
        assert!(
            gomemlimit * 10 >= limit * 6,
            "GOMEMLIMIT {gomemlimit}MiB is needlessly far below {limit}Mi"
        );
    }

    #[test]
    fn upload_streams_the_file_instead_of_loading_it_into_memory() {
        assert!(super::UPLOAD_CURL_ARGS.contains(&"-T"));
        assert_eq!(
            super::UPLOAD_CURL_ARGS.last(),
            Some(&"-T"),
            "the file path must follow -T"
        );
        assert!(!super::UPLOAD_CURL_ARGS
            .iter()
            .any(|a| a.starts_with("--data")));
        assert!(super::UPLOAD_CURL_ARGS.contains(&"-sS"));
    }

    #[test]
    fn upload_failure_reason_is_never_empty() {
        use super::upload_failure;
        assert_eq!(upload_failure(Some(0), b"200", b""), None);
        assert_eq!(upload_failure(Some(0), b"201", b""), None);
        // The owner's failure: curl ran out of memory before sending, so no HTTP code at all.
        let oom =
            upload_failure(Some(2), b"", b"curl: option --data-binary: out of memory").unwrap();
        assert!(
            oom.contains("curl exit 2") && oom.contains("out of memory"),
            "{oom}"
        );
        let reset = upload_failure(
            Some(56),
            b"100",
            b"curl: (56) Recv failure: Connection reset by peer",
        )
        .unwrap();
        assert!(
            reset.contains("HTTP 100") && reset.contains("curl exit 56"),
            "{reset}"
        );
        assert_eq!(
            upload_failure(Some(0), b"403", b"").as_deref(),
            Some("HTTP 403")
        );
        assert!(!upload_failure(None, b"", b"").unwrap().is_empty());
        assert!(!upload_failure(Some(0), b"", b"").unwrap().is_empty());
        assert!(!upload_failure(Some(7), b"000", b"")
            .unwrap()
            .contains("HTTP 000"));
    }

    use super::*;

    #[test]
    fn empty_download_tree_is_rejected() {
        for tree in [r#"[]"#, r#"[{"type":"directory","path":"nested"}]"#] {
            let error = download_files(tree.as_bytes()).unwrap_err();
            assert!(error.contains("no downloadable files"), "{error}");
        }
        let files = download_files(br#"[{"type":"directory","path":"nested"},{"type":"file","path":"nested/config.json"}]"#).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "nested/config.json");
    }

    #[test]
    fn dtype_byte_width_covers_known_safetensors_dtypes() {
        assert_eq!(dtype_byte_width("F16"), 2);
        assert_eq!(dtype_byte_width("BF16"), 2);
        assert_eq!(dtype_byte_width("F32"), 4);
        assert_eq!(dtype_byte_width("U32"), 4);
        assert_eq!(dtype_byte_width("U8"), 1);
        assert_eq!(dtype_byte_width("UNKNOWN_DTYPE"), 0);
    }

    #[test]
    fn estimate_size_bytes_matches_real_file_size_within_tolerance() {
        // 실측(2026-07-21): mlx-community/Qwen2.5-7B-Instruct-4bit의 safetensors 원소 수
        // (F16 238310912 + U32 951910400) — 실제 model.safetensors 파일 크기(blobs=true로
        // 대조 확인)는 4,284,346,255바이트였다. 가중합이 그 값과 거의 일치해야 한다.
        let mut parameters = HashMap::new();
        parameters.insert("F16".to_string(), 238_310_912u64);
        parameters.insert("U32".to_string(), 951_910_400u64);
        let info = HfSafetensorsInfo { parameters };

        let estimated =
            estimate_size_bytes(&info).expect("should be Some because safetensors info is present");
        let actual_file_size = 4_284_346_255u64;
        let diff = actual_file_size.abs_diff(estimated);
        // 0.1% 이내 오차만 허용 — 텐서 원소 수 x dtype 바이트폭 가중합이 실제 파일 크기의
        // 근사치임을 보장한다.
        assert!(
            diff * 1000 < actual_file_size,
            "estimate {estimated} differs too much from actual size {actual_file_size} (diff={diff})"
        );
    }

    #[test]
    fn estimate_size_bytes_returns_none_for_empty_parameters() {
        let info = HfSafetensorsInfo {
            parameters: HashMap::new(),
        };
        assert!(estimate_size_bytes(&info).is_none());
    }

    #[test]
    fn safe_rel_rejects_parent_dir_traversal() {
        assert!(safe_rel("../evil").is_err());
    }

    #[test]
    fn safe_rel_rejects_absolute_path() {
        assert!(safe_rel("/abs").is_err());
    }

    #[test]
    fn safe_rel_rejects_mixed_traversal() {
        assert!(safe_rel("a/../../b").is_err());
    }

    #[test]
    fn safe_rel_accepts_normal_relative_path() {
        let rel = safe_rel("normal/file.txt").unwrap();
        assert_eq!(rel, PathBuf::from("normal").join("file.txt"));

        let base = Path::new("/tmp/kubemetal-test/base");
        let joined = base.join(&rel);
        assert!(joined.starts_with(base));
    }

    #[test]
    fn safe_rel_join_never_escapes_base_for_malicious_inputs() {
        let base = Path::new("/tmp/kubemetal-test/base");
        for malicious in ["../evil", "/abs", "a/../../b", "../../etc/passwd"] {
            // safe_rel 자체가 거부하지 못하더라도(이론상), 호출부의 starts_with 재검증이
            // base 밖 쓰기를 반드시 막아야 한다는 이중 방어 계약을 재확인한다.
            match safe_rel(malicious) {
                Err(_) => {} // 기대 경로: 1차 방어에서 거부
                Ok(rel) => assert!(base.join(&rel).starts_with(base)),
            }
        }
    }

    #[test]
    fn validate_repo_id_accepts_owner_slash_name() {
        assert!(validate_repo_id("Qwen/Qwen3-0.6B").is_ok());
    }

    #[test]
    fn validate_repo_id_rejects_traversal_and_malformed() {
        assert!(validate_repo_id("../evil").is_err());
        assert!(validate_repo_id("/abs/path").is_err());
        assert!(validate_repo_id("owner/name/extra").is_err());
        assert!(validate_repo_id("owner").is_err());
        assert!(validate_repo_id("owner/..").is_err());
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn revision_must_be_a_commit_sha() {
        let info = format!(r#"{{"id":"o/m","sha":"{SHA}","siblings":[]}}"#);
        assert_eq!(parse_revision(info.as_bytes()).unwrap(), SHA);
        assert!(parse_revision(br#"{"id":"o/m"}"#)
            .unwrap_err()
            .contains("no commit sha"));
        assert!(parse_revision(br#"{"sha":"main"}"#)
            .unwrap_err()
            .contains("unrecognized"));
        // An HTML error page is a parse error, never a revision.
        assert!(parse_revision(b"<html>502</html>").is_err());
    }

    #[test]
    fn plan_pins_revision_and_prefers_lfs_size() {
        let tree = br#"[
            {"type":"file","path":"config.json","size":12},
            {"type":"file","path":"w/model 1.safetensors","size":134,"lfs":{"oid":"x","size":4500000000,"pointerSize":134}},
            {"type":"file","path":"nosize.txt"},
            {"type":"directory","path":"w"}
        ]"#;
        let files = plan_files("owner/model", SHA, parse_tree_page(tree).unwrap()).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(
            files[0].url,
            format!("https://huggingface.co/owner/model/resolve/{SHA}/config.json")
        );
        assert_eq!(files[0].expected_size, Some(12));
        assert_eq!(
            files[1].url,
            format!("https://huggingface.co/owner/model/resolve/{SHA}/w/model%201.safetensors")
        );
        assert_eq!(files[1].expected_size, Some(4_500_000_000));
        assert_eq!(files[2].expected_size, None);
        assert_eq!(
            files[1].sha256, None,
            "a non-sha256 oid is not a hash to verify"
        );
        let bad = parse_tree_page(br#"[{"type":"file","path":"../x"}]"#).unwrap();
        assert!(plan_files("owner/model", SHA, bad).is_err());
        let oid = "ab".repeat(32);
        let tree =
            format!(r#"[{{"type":"file","path":"w","size":1,"lfs":{{"oid":"{oid}","size":9}}}}]"#);
        let files = plan_files(
            "owner/model",
            SHA,
            parse_tree_page(tree.as_bytes()).unwrap(),
        )
        .unwrap();
        assert_eq!(files[0].sha256.as_deref(), Some(oid.as_str()));
    }

    fn plan(revision: &str, sizes: &[(&str, u64)]) -> HfPlan {
        HfPlan {
            identity: AttemptIdentity {
                repo_id: "owner/model".into(),
                revision: revision.into(),
            },
            files: sizes
                .iter()
                .map(|(rel, size)| RemoteFile {
                    rel: PathBuf::from(rel),
                    url: format!("stub://{rel}"),
                    expected_size: Some(*size),
                    sha256: None,
                })
                .collect(),
        }
    }

    /// Stub transfer: writes `size` bytes, except `fail` files which get 3 bytes then fail.
    fn stub(
        log: std::sync::Arc<Mutex<Vec<String>>>,
        sizes: &'static [(&'static str, u64)],
        fail: Option<&'static str>,
    ) -> impl Fn(String, PathBuf) -> std::future::Ready<Result<(), fetch::FetchError>> {
        move |url, dest| {
            log.lock().unwrap().push(url.clone());
            let rel = url.trim_start_matches("stub://");
            if Some(rel) == fail {
                std::fs::write(&dest, b"abc").unwrap();
                return std::future::ready(Err("curl exit 56: Recv failure".to_string().into()));
            }
            let size = sizes.iter().find(|(r, _)| *r == rel).unwrap().1;
            std::fs::write(&dest, vec![b'x'; size as usize]).unwrap();
            std::future::ready(Ok(()))
        }
    }

    fn plenty(_: &Path) -> Result<u64, String> {
        Ok(u64::MAX)
    }

    #[test]
    fn search_estimate_is_unknown_rather_than_undercounted_or_zero() {
        let info = |pairs: &[(&str, u64)]| HfSafetensorsInfo {
            parameters: pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        };
        assert_eq!(
            estimate_size_bytes(&info(&[("BF16", 10), ("F32", 1)])),
            Some(24)
        );
        assert_eq!(
            estimate_size_bytes(&info(&[("BF16", 10), ("NEW_DTYPE", 5)])),
            None
        );
        assert_eq!(
            estimate_size_bytes(&info(&[("BF16", 0)])),
            None,
            "never 0MB"
        );
        assert_eq!(
            estimate_size_bytes(&info(&[("F64", u64::MAX)])),
            None,
            "no overflow"
        );
    }

    #[test]
    fn tree_total_prefers_lfs_size_and_is_unknown_with_an_unsized_file() {
        let tree = br#"[
            {"type":"file","path":"a.safetensors","size":134,"lfs":{"size":1000}},
            {"type":"file","path":"config.json","size":24}
        ]"#;
        let files = plan_files("owner/model", SHA, parse_tree_page(tree).unwrap()).unwrap();
        assert_eq!(fetch::total_bytes(&files), Some(1024));
        let tree = br#"[{"type":"file","path":"a","size":1},{"type":"file","path":"b"}]"#;
        let files = plan_files("owner/model", SHA, parse_tree_page(tree).unwrap()).unwrap();
        assert_eq!(fetch::total_bytes(&files), None);
    }

    #[tokio::test]
    async fn insufficient_disk_space_refuses_before_any_transfer() {
        use crate::services::model_download::tests::Root;
        static FILES: [(&str, u64); 1] = [("w.bin", 10)];
        let root = Root::new();
        fn tiny(_: &Path) -> Result<u64, String> {
            Ok(1024)
        }
        let failure = download_plan(
            root.models(),
            plan(SHA, &FILES),
            |_: String, _: PathBuf| async { panic!("no transfer when the disk is too small") },
            std::time::Duration::ZERO,
            tiny,
            |_| panic!("on_start only after the precheck passes"),
            || {},
        )
        .await
        .unwrap_err();
        assert!(
            failure.message.starts_with("Not enough disk space"),
            "{}",
            failure.message
        );
        assert!(failure.message.contains("(1024 bytes) is free"));
        assert!(!failure.resumable, "a fresh, empty attempt is removed");
        assert!(root.attempts().is_empty() && root.catalog().is_empty());
    }

    #[tokio::test]
    async fn failed_plan_keeps_attempt_and_same_commit_rerun_skips_complete_files() {
        use crate::services::model_download::tests::Root;
        static FILES: [(&str, u64); 3] = [("a.json", 4), ("big/b.safetensors", 10), ("c.bin", 5)];
        let root = Root::new();
        let log = std::sync::Arc::new(Mutex::new(Vec::new()));
        let started = Mutex::new(None);
        let done = std::sync::atomic::AtomicU32::new(0);
        let failure = download_plan(
            root.models(),
            plan(SHA, &FILES),
            stub(log.clone(), &FILES, Some("big/b.safetensors")),
            std::time::Duration::ZERO,
            plenty,
            |start| *started.lock().unwrap() = Some((start.total_files, start.resumed)),
            || {
                done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
        )
        .await
        .unwrap_err();
        assert_eq!(*started.lock().unwrap(), Some((3, false)));
        assert_eq!(done.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(failure.resumable);
        assert!(failure.message.starts_with(
            "big/b.safetensors download failed after 9 attempts (8 in a row without progress): \
             curl exit 56: Recv failure"
        ));
        assert!(root.catalog().is_empty());
        log.lock().unwrap().clear();
        done.store(0, std::sync::atomic::Ordering::Relaxed);
        download_plan(
            root.models(),
            plan(SHA, &FILES),
            stub(log.clone(), &FILES, None),
            std::time::Duration::ZERO,
            plenty,
            |start| *started.lock().unwrap() = Some((start.total_files, start.resumed)),
            || {
                done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
        )
        .await
        .unwrap();
        assert_eq!(*started.lock().unwrap(), Some((3, true)));
        assert_eq!(done.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["stub://big/b.safetensors", "stub://c.bin"],
            "a.json was complete by size and not fetched again"
        );
        assert_eq!(root.catalog(), vec!["owner/model"]);
        assert!(root.attempts().is_empty());
    }

    #[test]
    fn tree_paging_follows_next_and_refuses_foreign_or_garbled_links() {
        let base = format!("https://huggingface.co/api/models/o/m/tree/{SHA}");
        assert_eq!(next_page("", &base).unwrap(), None);
        let next = format!("{base}?expand=false&recursive=true&cursor=abc");
        assert_eq!(
            next_page(&format!(r#"<{next}>; rel="next""#), &base).unwrap(),
            Some(next.clone())
        );
        assert_eq!(
            next_page(
                &format!(r#"<{base}?cursor=p>; rel="prev", <{next}>; rel="next""#),
                &base
            )
            .unwrap(),
            Some(next),
            "only rel=next is followed"
        );
        assert_eq!(
            next_page(&format!(r#"<{base}?cursor=p>; rel="prev""#), &base).unwrap(),
            None
        );
        let foreign = r#"<https://evil.example/api/models/o/m/tree/x?cursor=1>; rel="next""#;
        assert!(next_page(foreign, &base)
            .unwrap_err()
            .contains("left the pinned tree"));
        let other_rev =
            r#"<https://huggingface.co/api/models/o/m/tree/main?cursor=1>; rel="next""#.to_string();
        assert!(
            next_page(&other_rev, &base).is_err(),
            "paging may not drift off the pinned sha"
        );
        assert!(next_page(r#"no-brackets; rel="next""#, &base).is_err());
    }

    /// Live paging (network, metadata only): forcing 3-entry pages must yield the same
    /// file list as the default single page.
    #[tokio::test]
    #[ignore]
    async fn live_tree_paging_matches_unpaged_listing() {
        let repo = "hf-internal-testing/tiny-random-gpt2";
        let whole = resolve_plan(repo).await.unwrap();
        let paged = resolve_plan_paged(repo, Some(3)).await.unwrap();
        let names = |p: &HfPlan| p.files.iter().map(|f| f.rel.clone()).collect::<Vec<_>>();
        assert!(whole.files.len() > 3, "must span several pages");
        assert_eq!(names(&whole), names(&paged));
        assert_eq!(
            fetch::total_bytes(&whole.files),
            fetch::total_bytes(&paged.files)
        );
        println!(
            "LIVE paging: {} files over {} pages of 3, {:?} bytes",
            paged.files.len(),
            paged.files.len().div_ceil(3),
            fetch::total_bytes(&paged.files)
        );
    }

    /// Live LFS resume (network, ~450 KB): a kept half file resumes with `curl -C -`
    /// and must pass the LFS sha256 check.
    #[tokio::test]
    #[ignore]
    async fn live_lfs_resume_is_hash_verified() {
        use crate::services::model_download::tests::Root;
        let root = Root::new();
        let fresh = || async {
            let mut plan = resolve_plan("hf-internal-testing/tiny-random-gpt2")
                .await
                .unwrap();
            plan.files
                .retain(|f| f.rel == Path::new("model.safetensors"));
            assert!(plan.files[0].sha256.is_some(), "LFS oid present");
            plan
        };
        let plan = fresh().await;
        let full = plan.files[0].expected_size.unwrap();
        let failure = download_plan(
            root.models(),
            plan,
            |url: String, dest: PathBuf| async move {
                fetch::curl_fetch(url, dest.clone()).await?;
                let file = std::fs::OpenOptions::new().write(true).open(&dest).unwrap();
                file.set_len(full / 2).unwrap();
                Err("simulated drop".to_string().into())
            },
            std::time::Duration::ZERO,
            fetch::free_bytes,
            |_| {},
            || {},
        )
        .await
        .unwrap_err();
        assert!(failure.resumable, "{}", failure.message);
        let resumed = std::sync::atomic::AtomicBool::new(false);
        download_plan(
            root.models(),
            fresh().await,
            fetch::curl_fetch,
            fetch::RETRY_DELAY,
            fetch::free_bytes,
            |start| resumed.store(start.resumed, std::sync::atomic::Ordering::Relaxed),
            || {},
        )
        .await
        .unwrap();
        assert!(resumed.load(std::sync::atomic::Ordering::Relaxed));
        let published = list_local_models_at(&root.models()).unwrap();
        assert_eq!(published[0].size_bytes, full);
        println!(
            "LIVE LFS resume: model.safetensors resumed from {} of {full} bytes, sha256 verified",
            full / 2
        );
    }

    /// Live metadata only (network, no file download): the D57 tree total for the
    /// repo whose search estimate was 61.7GB.
    #[tokio::test]
    #[ignore]
    async fn live_tree_total_for_multi_component_repo() {
        let plan = resolve_plan("MiniMaxAI/MiniMax-H3").await.unwrap();
        let total = fetch::total_bytes(&plan.files).unwrap();
        println!(
            "LIVE MiniMax-H3: {} files, {total} bytes ({:.1} GB) at {}",
            plan.files.len(),
            total as f64 / 1e9,
            plan.identity.revision
        );
        assert!(
            total > 400_000_000_000,
            "tree total far exceeds the 61.7GB search estimate"
        );
    }

    /// Live smoke (network): `cargo test --lib -- --ignored live_hf_download_smoke`.
    /// Downloads a ~2 KB public repo into a temp models root through real curl.
    #[tokio::test]
    #[ignore]
    async fn live_hf_download_smoke() {
        use crate::services::model_download::tests::Root;
        let root = Root::new();
        let plan = resolve_plan("hf-internal-testing/config-no-model")
            .await
            .unwrap();
        let revision = plan.identity.revision.clone();
        let total = plan.files.len();
        download_plan(
            root.models(),
            plan,
            fetch::curl_fetch,
            fetch::RETRY_DELAY,
            fetch::free_bytes,
            |start| assert!(!start.resumed),
            || {},
        )
        .await
        .unwrap();
        let models = list_local_models_at(&root.models()).unwrap();
        assert_eq!(models.len(), 1);
        println!(
            "LIVE: {} files at {revision}, {} bytes -> {}",
            total, models[0].size_bytes, models[0].path
        );
        // Kept attempt adoption over the network. These are non-LFS files, so the
        // truncated one restarts (no sha256 to verify a resume); LFS resume is
        // covered by `live_lfs_resume_is_hash_verified`.
        let resumed_root = Root::new();
        let plan = resolve_plan("hf-internal-testing/config-no-model")
            .await
            .unwrap();
        // Truncate the last file, so the first one is complete and the attempt is kept.
        let last = plan.files.len() - 1;
        let first = plan.files[last].rel.clone();
        let full = plan.files[last].expected_size.unwrap();
        let failure = download_plan(
            resumed_root.models(),
            plan,
            |url: String, dest: PathBuf| {
                let truncate = dest.ends_with(&first);
                async move {
                    fetch::curl_fetch(url, dest.clone()).await?;
                    if truncate {
                        let file = std::fs::OpenOptions::new().write(true).open(&dest).unwrap();
                        file.set_len(full / 2).unwrap();
                        return Err("simulated drop".to_string().into());
                    }
                    Ok(())
                }
            },
            std::time::Duration::ZERO,
            fetch::free_bytes,
            |_| {},
            || {},
        )
        .await;
        // The fixture truncates after every fetch of that file, so all attempts fail.
        let failure = failure.unwrap_err();
        assert!(failure.resumable, "{}", failure.message);
        let plan = resolve_plan("hf-internal-testing/config-no-model")
            .await
            .unwrap();
        let resumed = std::sync::atomic::AtomicBool::new(false);
        download_plan(
            resumed_root.models(),
            plan,
            fetch::curl_fetch,
            fetch::RETRY_DELAY,
            fetch::free_bytes,
            |start| resumed.store(start.resumed, std::sync::atomic::Ordering::Relaxed),
            || {},
        )
        .await
        .unwrap();
        assert!(resumed.load(std::sync::atomic::Ordering::Relaxed));
        let published = list_local_models_at(&resumed_root.models()).unwrap();
        assert_eq!(published[0].size_bytes, models[0].size_bytes);
        assert_eq!(
            std::fs::read(Path::new(&published[0].path).join(&first)).unwrap(),
            std::fs::read(Path::new(&models[0].path).join(&first)).unwrap(),
            "resumed bytes equal a clean download"
        );
        println!(
            "LIVE adopt: kept attempt adopted; non-LFS {} ({full} bytes) restarted and matched",
            first.display()
        );
        let missing = resolve_plan("hf-internal-testing/definitely-not-a-real-repo-kubemetal")
            .await
            .err()
            .unwrap();
        println!("LIVE missing repo: {missing}");
        assert!(
            missing.contains("curl exit") && missing.contains("401"),
            "{missing}"
        );
    }
}

#[cfg(test)]
mod target_tests;
