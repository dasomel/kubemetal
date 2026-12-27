//! D56: error detail, skip/resume/retry and kept-attempt adoption rules.
use super::*;
use crate::services::model_download::fetch::{
    check_disk_space, delay, describe_curl_failure, fetch_all, free_bytes, margin_for,
    parse_write_out, remaining_bytes, FetchError, RemoteFile, MAX_ATTEMPTS, MAX_STALLED_ATTEMPTS,
    MIN_MARGIN_BYTES,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A non-LFS tree file (size only).
fn remote(rel: &str, size: Option<u64>) -> RemoteFile {
    RemoteFile {
        rel: PathBuf::from(rel),
        url: format!("stub://{rel}"),
        expected_size: size,
        sha256: None,
    }
}

/// An LFS tree file whose final content must hash to `content`.
fn lfs(rel: &str, content: &[u8]) -> RemoteFile {
    RemoteFile {
        sha256: Some(sha(content)),
        ..remote(rel, Some(content.len() as u64))
    }
}

type Calls = Arc<Mutex<Vec<(String, u64)>>>;
type StubFuture = std::future::Ready<Result<(), FetchError>>;

/// Records `(url, bytes already on disk)` per call, then appends `chunk` bytes — the
/// same effect as a `curl -C -` run that transferred `chunk` more bytes.
fn appending_stub(
    calls: Calls,
    chunk: usize,
    fail: impl Fn(&str, usize) -> Option<String> + Clone,
) -> impl Fn(String, PathBuf) -> StubFuture {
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
            Some(error) => Err(error.into()),
            None => Ok(()),
        })
    }
}

fn offsets(calls: &Calls) -> Vec<u64> {
    calls.lock().unwrap().iter().map(|(_, b)| *b).collect()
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

#[test]
fn write_out_yields_status_and_retry_after_seconds() {
    assert_eq!(
        parse_write_out(b"429\n30"),
        ("429".to_string(), Some(Duration::from_secs(30)))
    );
    assert_eq!(parse_write_out(b"200\n"), ("200".to_string(), None));
    // HTTP-date form is not parsed: no invented delay.
    assert_eq!(
        parse_write_out(b"503\nWed, 21 Oct 2026 07:28:00 GMT").1,
        None
    );
}

#[test]
fn outer_backoff_is_exponential_capped_and_honours_retry_after() {
    let base = Duration::from_secs(2);
    assert_eq!(delay(base, 0, None), base, "after progress: base delay");
    assert_eq!(delay(base, 1, None), base);
    assert_eq!(delay(base, 2, None), Duration::from_secs(4));
    assert_eq!(delay(base, 4, None), Duration::from_secs(16));
    assert_eq!(delay(base, 7, None), Duration::from_secs(60), "capped");
    assert_eq!(
        delay(base, 40, None),
        Duration::from_secs(60),
        "no overflow"
    );
    let hint = Some(Duration::from_secs(120));
    assert_eq!(delay(base, 1, hint), Duration::from_secs(120));
    assert_eq!(
        delay(base, 1, Some(Duration::from_secs(9999))),
        Duration::from_secs(300),
        "Retry-After is bounded"
    );
}

#[tokio::test]
async fn complete_file_is_skipped_and_lfs_partial_is_resumed_then_hash_checked() {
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
            lfs("nested/part.bin", b"123xxx"),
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
        "complete file not fetched; LFS partial fetched from its 3 kept bytes"
    );
    assert_eq!(
        fs::read(payload.join("nested/part.bin")).unwrap(),
        b"123xxx"
    );
}

#[tokio::test]
async fn resumed_file_with_wrong_hash_is_discarded_and_restarted() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    // Stale bytes from somewhere else: size will match after the resume, hash won't.
    fs::write(payload.join("w.bin"), b"abc").unwrap();
    let calls: Calls = Arc::default();
    fetch_all(
        &payload,
        &[lfs("w.bin", b"xxxxxx")],
        appending_stub(calls.clone(), 3, |_, _| None),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap();
    assert_eq!(
        offsets(&calls),
        vec![3, 0, 3],
        "resume, mismatch -> restart from 0"
    );
    assert_eq!(fs::read(payload.join("w.bin")).unwrap(), b"xxxxxx");
}

#[tokio::test]
async fn non_lfs_partial_restarts_because_it_cannot_be_hash_checked() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    fs::write(payload.join("config.json"), b"12").unwrap();
    let calls: Calls = Arc::default();
    fetch_all(
        &payload,
        &[remote("config.json", Some(4))],
        appending_stub(calls.clone(), 4, |_, _| None),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap();
    assert_eq!(offsets(&calls), vec![0]);
    assert_eq!(fs::read(payload.join("config.json")).unwrap(), b"xxxx");
}

#[tokio::test]
async fn mid_transfer_drop_retries_from_partial_until_complete() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    let calls: Calls = Arc::default();
    fetch_all(
        &payload,
        &[lfs("w.bin", b"xxxxxxxxx")],
        appending_stub(calls.clone(), 3, |_, nth| {
            (nth < 3).then(|| "curl exit 18: transfer closed".to_string())
        }),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap();
    assert_eq!(
        offsets(&calls),
        vec![0, 3, 6],
        "each retry resumes, none restarts"
    );
}

#[tokio::test]
async fn attempts_without_progress_fail_with_counts_and_last_reason() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    let calls: Calls = Arc::default();
    let error = fetch_all(
        &payload,
        &[lfs("a/b.safetensors", &[b'x'; 100])],
        appending_stub(calls.clone(), 0, |_, nth| {
            Some(format!("curl exit 56: reset #{nth}"))
        }),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap_err();
    let n = MAX_STALLED_ATTEMPTS;
    assert_eq!(calls.lock().unwrap().len(), n as usize);
    assert_eq!(
        error,
        format!(
            "a/b.safetensors download failed after {n} attempts ({n} in a row without \
             progress): curl exit 56: reset #{n}"
        )
    );
    // An empty reason from the transfer is replaced, never shown as "failed: ".
    let error = fetch_all(
        &payload,
        &[remote("c.bin", Some(100))],
        appending_stub(Arc::default(), 0, |_, _| Some(String::new())),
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
async fn progress_resets_the_stall_count_up_to_the_hard_cap() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    let calls: Calls = Arc::default();
    let error = fetch_all(
        &payload,
        &[lfs("big.bin", &[b'x'; 1000])],
        appending_stub(calls.clone(), 1, |_, _| Some("curl exit 18: drop".into())),
        Duration::ZERO,
        || {},
    )
    .await
    .unwrap_err();
    assert_eq!(
        calls.lock().unwrap().len(),
        MAX_ATTEMPTS as usize,
        "every attempt added a byte, so only the hard cap stops it"
    );
    assert!(
        error.contains(&format!("after {MAX_ATTEMPTS} attempts (0 in a row")),
        "{error}"
    );
    assert_eq!(
        fs::metadata(payload.join("big.bin")).unwrap().len(),
        64,
        "bytes kept"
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
        &[lfs("big.bin", b"xxxx"), remote("nosize.bin", None)],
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
    fs::write(payload.join("part.bin"), b"123").unwrap(); // LFS: 3 of 10 resumed
    fs::write(payload.join("small.json"), b"12").unwrap(); // non-LFS partial: restarts
    fs::write(payload.join("over.bin"), b"123456").unwrap(); // oversized: restarts
    let files = [
        remote("done.bin", Some(5)),
        lfs("part.bin", &[b'x'; 10]),
        remote("small.json", Some(6)),
        remote("over.bin", Some(4)),
        remote("missing.bin", Some(100 * GIB)),
    ];
    let remaining = 7 + 6 + 4 + 100 * GIB;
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

#[test]
fn disk_precheck_fails_closed_when_any_size_is_unknown() {
    let root = Root::new();
    let payload = root.0.join("payload");
    fs::create_dir(&payload).unwrap();
    let files = [
        remote("a.bin", Some(1)),
        remote("b.bin", None),
        remote("c", None),
    ];
    let error = check_disk_space(&payload, &files, |_| Ok(u64::MAX)).unwrap_err();
    assert!(
        error.contains("no size for 2 of 3 files; cannot check free disk space"),
        "{error}"
    );
}

#[tokio::test]
async fn attempt_locked_by_another_holder_is_never_adopted_or_moved() {
    let root = Root::new();
    fail_after_partial(&root, fixture()).await;
    let kept = root.attempts().remove(0);
    // Models a second app instance: a separate open file description holds the lock.
    let other = DirLock::acquire(&kept, false)
        .unwrap()
        .expect("unlocked after failure");
    let error = download(
        root.models(),
        "owner__model".into(),
        fixture(),
        |_, resumed| async move {
            assert!(!resumed, "a locked attempt is in use elsewhere");
            Err("stop".into())
        },
    )
    .await
    .unwrap_err();
    assert!(!error.resumable);
    assert!(kept.join("payload/b.bin").exists(), "not renamed away");
    assert_eq!(read_marker(&kept).unwrap().state, STATE_INTERRUPTED);
    drop(other);
    download(
        root.models(),
        "owner__model".into(),
        fixture(),
        |_, resumed| async move {
            assert!(resumed, "adoptable once the holder is gone");
            Ok(())
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn reviewer_interleaving_live_adopter_keeps_its_attempt() {
    // Instance A adopted and is transferring; B then sees A's dir with a (stale)
    // `interrupted` marker and no registration in B's process. A's lock stops B.
    let root = Root::new();
    fail_after_partial(&root, fixture()).await;
    let (ready, waiting) = tokio::sync::oneshot::channel();
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let models = root.models();
    let a = tokio::spawn(download(
        models,
        "owner__model".into(),
        fixture(),
        |dir, resumed| async move {
            assert!(resumed);
            ready.send(dir.parent().unwrap().to_path_buf()).unwrap();
            finished.await.unwrap();
            Ok(())
        },
    ));
    let a_dir = waiting.await.unwrap();
    write_marker(&a_dir, &fixture(), STATE_INTERRUPTED).unwrap();
    ACTIVE_ATTEMPTS.lock().unwrap().remove(&a_dir);
    let models = root.models();
    let b =
        tokio::task::spawn_blocking(move || Attempt::prepare(&models, "owner__model", &fixture()))
            .await
            .unwrap()
            .unwrap();
    assert!(!b.1, "B must not adopt A's live attempt");
    assert!(
        a_dir.join("payload/b.bin").exists(),
        "A's attempt stays where A writes"
    );
    drop(b);
    finish.send(()).unwrap();
    a.await.unwrap().unwrap();
    assert_eq!(root.catalog(), vec!["owner/model"]);
}

/// CI run 46420775476: a child that another thread was spawning at the moment the
/// failed attempt dropped its lock still held a copy of the lock's open file
/// description, so the immediate rerun saw the attempt "locked elsewhere" and started
/// from zero. A second descriptor on the same description (what that child holds)
/// models it without timing: before `DirLock` unlocked explicitly, this failed every run.
#[test]
fn lingering_copy_of_a_released_lock_does_not_block_adoption() {
    let root = Root::new();
    let attempt = Attempt::begin(&root.models(), "owner__model", &fixture()).unwrap();
    fs::write(attempt.payload.join("a.bin"), b"complete").unwrap();
    let inherited = attempt._lock.0.try_clone().unwrap();
    let failure = attempt
        .finish(
            Err("curl exit 56: connection reset".into()),
            |_, _| unreachable!("a failed transfer is never promoted"),
            |_| unreachable!("a non-empty failed attempt is kept"),
        )
        .unwrap_err();
    assert!(failure.resumable);
    let (adopted, resumed) = Attempt::prepare(&root.models(), "owner__model", &fixture()).unwrap();
    assert!(
        resumed,
        "a released lock must not stay held through another reference to its description"
    );
    assert!(adopted.payload.join("a.bin").exists());
    drop(inherited);
}

#[test]
fn adoption_waits_for_the_staging_root_lock() {
    let root = Root::new();
    let attempt = Attempt::begin(&root.models(), "owner__model", &fixture()).unwrap();
    let staging_root = attempt.staging.parent().unwrap().to_path_buf();
    drop(attempt);
    let held = DirLock::acquire(&staging_root, false).unwrap().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let models = root.models();
    let worker = std::thread::spawn(move || {
        let prepared = Attempt::prepare(&models, "owner__model", &fixture()).map(|(_, a)| a);
        tx.send(prepared).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "prepare proceeded while another holder had the staging-root lock"
    );
    drop(held);
    assert_eq!(
        rx.recv_timeout(crate::test_wait::HANG_LIMIT).unwrap(),
        Ok(false)
    );
    worker.join().unwrap();
}
