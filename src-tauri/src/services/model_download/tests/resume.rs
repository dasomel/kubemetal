//! D56: error detail, skip/resume/retry and kept-attempt adoption rules.
use super::*;
use crate::services::model_download::fetch::{
    check_disk_space, describe_curl_failure, fetch_all, free_bytes, margin_for, remaining_bytes,
    RemoteFile, FILE_ATTEMPTS, MIN_MARGIN_BYTES,
};
use std::sync::Arc;
use std::time::Duration;

fn remote(rel: &str, size: Option<u64>) -> RemoteFile {
    RemoteFile {
        rel: PathBuf::from(rel),
        url: format!("stub://{rel}"),
        expected_size: size,
    }
}

type Calls = Arc<Mutex<Vec<(String, u64)>>>;

/// Records `(url, bytes already on disk)` per call, then appends `chunk` bytes — the
/// same effect as a `curl -C -` run that transferred `chunk` more bytes.
fn appending_stub(
    calls: Calls,
    chunk: usize,
    fail: impl Fn(&str, usize) -> Option<String> + Clone,
) -> impl Fn(String, PathBuf) -> std::future::Ready<Result<(), String>> {
    move |url, dest| {
        let before = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        let mut calls = calls.lock().unwrap();
        calls.push((url.clone(), before));
        let nth = calls.iter().filter(|(u, _)| *u == url).count();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&dest)
            .unwrap();
        file.write_all(&vec![b'x'; chunk]).unwrap();
        std::future::ready(match fail(&url, nth) {
            Some(error) => Err(error),
            None => Ok(()),
        })
    }
}

#[test]
fn curl_failure_reason_is_never_empty() {
    let silent = describe_curl_failure(Some(56), "", b"");
    assert_eq!(silent, "curl exit 56: curl printed no error text");
    let http = describe_curl_failure(
        Some(22),
        "403",
        b"curl: (22) The requested URL returned error: 403\n",
    );
    assert!(http.starts_with("curl exit 22, last HTTP status 403: curl: (22)"));
    let retried = describe_curl_failure(
        Some(56),
        "",
        b"curl: (56) error: 401\ncurl: (56) error: 401\ncurl: (56) error: 401\n",
    );
    assert_eq!(retried, "curl exit 56: curl: (56) error: 401");
    let signal = describe_curl_failure(None, "000", b"  ");
    assert!(signal.contains("without an exit code") && signal.contains("no error text"));
    assert!(!signal.contains("HTTP"), "000 is not a real HTTP status");
}

#[tokio::test]
async fn complete_file_is_skipped_by_size_and_partial_is_resumed() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir_all(payload.join("nested")).unwrap();
    fs::write(payload.join("done.bin"), b"12345").unwrap();
    fs::write(payload.join("nested/part.bin"), b"123").unwrap();
    let calls: Calls = Arc::default();
    let mut completed = 0;
    fetch_all(
        &payload,
        &[
            remote("done.bin", Some(5)),
            remote("nested/part.bin", Some(6)),
        ],
        appending_stub(calls.clone(), 3, |_, _| None),
        Duration::ZERO,
        || completed += 1,
    )
    .await
    .unwrap();
    assert_eq!(completed, 2, "skipped files still count as done");
    assert_eq!(
        *calls.lock().unwrap(),
        vec![("stub://nested/part.bin".to_string(), 3)],
        "complete file not fetched; partial fetched from its 3 kept bytes"
    );
    assert_eq!(
        fs::metadata(payload.join("nested/part.bin")).unwrap().len(),
        6
    );
}

#[tokio::test]
async fn mid_transfer_drop_retries_from_partial_until_complete() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    let calls: Calls = Arc::default();
    fetch_all(
        &payload,
        &[remote("w.bin", Some(9))],
        appending_stub(calls.clone(), 3, |_, nth| {
            (nth < 3).then(|| "curl exit 18: transfer closed".to_string())
        }),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap();
    let offsets: Vec<u64> = calls.lock().unwrap().iter().map(|(_, b)| *b).collect();
    assert_eq!(offsets, vec![0, 3, 6], "each retry resumes, none restarts");
}

#[tokio::test]
async fn exhausted_retries_report_file_attempts_and_last_reason() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    let calls: Calls = Arc::default();
    let error = fetch_all(
        &payload,
        &[remote("a/b.safetensors", Some(100))],
        appending_stub(calls.clone(), 1, |_, nth| {
            Some(format!("curl exit 56: reset #{nth}"))
        }),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap_err();
    assert_eq!(calls.lock().unwrap().len(), FILE_ATTEMPTS as usize);
    assert_eq!(
        error,
        format!("a/b.safetensors download failed after {FILE_ATTEMPTS} attempts: curl exit 56: reset #{FILE_ATTEMPTS}")
    );
    // An empty reason from the transfer is replaced, never shown as "failed: ".
    let error = fetch_all(
        &payload,
        &[remote("c.bin", Some(100))],
        appending_stub(Arc::default(), 1, |_, _| Some(String::new())),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap_err();
    assert!(
        error.ends_with("transfer failed without any error detail"),
        "{error}"
    );
}

#[tokio::test]
async fn short_success_oversized_and_unverifiable_files_are_handled() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    // Oversized leftovers are not this revision's bytes: discarded, fetched from 0.
    fs::write(payload.join("big.bin"), b"0123456789").unwrap();
    // Unknown expected size: an existing file cannot be trusted, so it restarts.
    fs::write(payload.join("nosize.bin"), b"stale").unwrap();
    let calls: Calls = Arc::default();
    fetch_all(
        &payload,
        &[remote("big.bin", Some(4)), remote("nosize.bin", None)],
        appending_stub(calls.clone(), 2, |_, _| None),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            ("stub://big.bin".to_string(), 0),
            ("stub://big.bin".to_string(), 2),
            ("stub://nosize.bin".to_string(), 0),
        ],
        "curl 'success' short of the tree size is retried (resumed)"
    );
    assert_eq!(fs::read(payload.join("nosize.bin")).unwrap(), b"xx");
}

#[tokio::test]
async fn symlink_in_payload_is_refused() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    symlink(root.0.join("elsewhere"), payload.join("w.bin")).unwrap();
    let error = fetch_all(
        &payload,
        &[remote("w.bin", Some(1))],
        |_, _| async { panic!("never write through a link") },
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap_err();
    assert!(error.contains("non-regular file"));
}

async fn fail_after_partial(root: &Root, identity: AttemptIdentity) -> DownloadFailure {
    download(
        root.models(),
        "owner__model".into(),
        identity,
        |dir, _| async move {
            fs::write(dir.join("a.bin"), b"complete").unwrap();
            fs::write(dir.join("b.bin"), b"par").unwrap();
            Err("curl exit 56: connection reset".into())
        },
    )
    .await
    .unwrap_err()
}

#[tokio::test]
async fn different_commit_is_not_adopted_and_old_attempt_is_left() {
    let root = Root::new();
    assert!(fail_after_partial(&root, fixture()).await.resumable);
    let kept = root.attempts();
    assert_eq!(kept.len(), 1);
    download(
        root.models(),
        "owner__model".into(),
        ident("owner/model", REV_B),
        |dir, resumed| async move {
            assert!(!resumed, "commit mismatch must start a new attempt");
            assert!(!dir.join("a.bin").exists());
            fs::write(dir.join("a.bin"), b"rev b").unwrap();
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(root.models().join("owner__model/a.bin")).unwrap(),
        b"rev b"
    );
    assert_eq!(root.attempts(), kept, "old-commit attempt untouched");
    let marker = read_marker(&kept[0]).unwrap();
    assert_eq!(
        (marker.state.as_str(), marker.revision.as_str()),
        (STATE_INTERRUPTED, REV_A)
    );
    assert_eq!(fs::read(kept[0].join("payload/b.bin")).unwrap(), b"par");
}

#[tokio::test]
async fn other_repo_is_not_adopted() {
    let root = Root::new();
    fail_after_partial(&root, fixture()).await;
    let kept = root.attempts();
    let error = download(
        root.models(),
        "other__model".into(),
        ident("other/model", REV_A),
        |dir, resumed| async move {
            assert!(!resumed);
            assert!(!dir.join("a.bin").exists());
            Err("stop".into())
        },
    )
    .await
    .unwrap_err();
    assert!(!error.resumable, "empty payload is not kept");
    assert_eq!(root.attempts(), kept);
}

#[tokio::test]
async fn attempt_registered_in_this_process_is_never_adopted() {
    let root = Root::new();
    let live = Attempt::begin(&root.models(), "owner__model", &fixture()).unwrap();
    fs::write(live.payload.join("a.bin"), b"in flight").unwrap();
    // Even a (forged) interrupted marker cannot override the registration.
    write_marker(&live.staging, &fixture(), STATE_INTERRUPTED).unwrap();
    let error = download(
        root.models(),
        "owner__model".into(),
        fixture(),
        |dir, resumed| async move {
            assert!(!resumed);
            assert!(!dir.join("a.bin").exists());
            Err("stop".into())
        },
    )
    .await
    .unwrap_err();
    assert!(!error.resumable);
    assert_eq!(fs::read(live.payload.join("a.bin")).unwrap(), b"in flight");
}

#[tokio::test]
async fn adoption_claims_by_rename_and_success_publishes_atomically() {
    let root = Root::new();
    fail_after_partial(&root, fixture()).await;
    let kept = root.attempts().remove(0);
    let catalog = &root;
    let kept_ref = &kept;
    download(
        root.models(),
        "owner__model".into(),
        fixture(),
        |dir, resumed| async move {
            assert!(resumed);
            assert!(!kept_ref.exists(), "claimed under a new name");
            let claimed = dir.parent().unwrap().to_path_buf();
            assert_ne!(&claimed, kept_ref);
            assert_eq!(read_marker(&claimed).unwrap().state, STATE_IN_PROGRESS);
            assert_eq!(fs::read(dir.join("b.bin")).unwrap(), b"par");
            fs::write(dir.join("b.bin"), b"partial->complete").unwrap();
            assert!(catalog.catalog().is_empty(), "nothing published mid-resume");
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(root.catalog(), vec!["owner/model"]);
    let published = root.models().join("owner__model");
    assert_eq!(fs::read(published.join("a.bin")).unwrap(), b"complete");
    assert_eq!(
        fs::read(published.join("b.bin")).unwrap(),
        b"partial->complete"
    );
    assert!(
        root.attempts().is_empty(),
        "attempt shell removed after publish"
    );
}

#[tokio::test]
async fn unreadable_or_foreign_markers_are_never_adopted() {
    let root = Root::new();
    let staging_root = root.0.join("model-downloads");
    fs::create_dir_all(staging_root.join("legacy/payload")).unwrap();
    fs::create_dir_all(staging_root.join("garbage/payload")).unwrap();
    fs::write(staging_root.join("garbage").join(MARKER_FILE), b"{not json").unwrap();
    fs::create_dir_all(staging_root.join("shortsha/payload")).unwrap();
    fs::write(
        staging_root.join("shortsha").join(MARKER_FILE),
        br#"{"schema":1,"repo_id":"owner/model","revision":"main","state":"interrupted"}"#,
    )
    .unwrap();
    let before = root.attempts();
    let error = download(
        root.models(),
        "owner__model".into(),
        fixture(),
        |_, resumed| async move {
            assert!(!resumed);
            Err("stop".into())
        },
    )
    .await
    .unwrap_err();
    assert!(!error.resumable);
    assert_eq!(root.attempts(), before);
}

const GIB: u64 = 1024 * 1024 * 1024;

#[test]
fn disk_precheck_counts_present_bytes_and_applies_the_margin() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    fs::write(payload.join("done.bin"), b"12345").unwrap(); // complete: 0 left
    fs::write(payload.join("part.bin"), b"123").unwrap(); // 3 of 10 present
    fs::write(payload.join("over.bin"), b"123456").unwrap(); // oversized: restarts
    let files = [
        remote("done.bin", Some(5)),
        remote("part.bin", Some(10)),
        remote("over.bin", Some(4)),
        remote("missing.bin", Some(100 * GIB)),
    ];
    let remaining = 7 + 4 + 100 * GIB;
    assert_eq!(remaining_bytes(&payload, &files), remaining);
    assert_eq!(
        margin_for(1),
        MIN_MARGIN_BYTES,
        "small downloads keep 2 GiB free"
    );
    assert_eq!(margin_for(100 * GIB), 5 * GIB, "large ones keep 5%");
    let required = remaining + 5 * GIB;
    check_disk_space(&payload, &files, |_| Ok(required)).unwrap();
    let error = check_disk_space(&payload, &files, |_| Ok(required - 1)).unwrap_err();
    assert!(error.contains(&format!("({required} bytes)")), "{error}");
    assert!(
        error.contains(&format!("({} bytes) is free", required - 1)),
        "{error}"
    );
    let probe = check_disk_space(&payload, &files, |_| Err("statvfs failed".into()));
    assert_eq!(
        probe.unwrap_err(),
        "statvfs failed",
        "probe failure is an error, not a pass"
    );
    assert!(
        free_bytes(&payload).unwrap() > 0,
        "real statvfs on the temp volume"
    );
}

#[tokio::test]
async fn adopted_attempt_failing_the_disk_check_stays_resumable() {
    let root = Root::new();
    fail_after_partial(&root, fixture()).await;
    let kept = root.attempts();
    let error = download(
        root.models(),
        "owner__model".into(),
        fixture(),
        |dir, resumed| async move {
            assert!(resumed);
            check_disk_space(&dir, &[remote("b.bin", Some(10 * GIB))], |_| Ok(GIB))
        },
    )
    .await
    .unwrap_err();
    assert!(error.message.starts_with("Not enough disk space"));
    assert!(
        error.resumable,
        "kept files are not deleted by a disk refusal"
    );
    assert_eq!(root.attempts().len(), kept.len());
}
