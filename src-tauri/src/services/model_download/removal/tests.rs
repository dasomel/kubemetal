//! D61: guarded removal of one staging attempt.
use super::*;
use crate::services::model_download::inventory::scan;
use crate::services::model_download::tests::{fixture, Root};
use crate::services::model_download::{read_marker, write_marker, Attempt, STATE_INTERRUPTED};
use std::collections::HashMap;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::Duration;

/// A failed transfer with a non-empty payload: kept and marked `interrupted` (D56).
fn interrupted(root: &Root) -> PathBuf {
    let attempt = Attempt::begin(&root.models(), "owner__model", &fixture()).unwrap();
    fs::write(attempt.payload.join("a.bin"), b"complete").unwrap();
    let staging = attempt.staging.clone();
    let failure = attempt
        .finish(
            Err("curl exit 56: connection reset".into()),
            |_, _| unreachable!("a failed transfer is never promoted"),
            |_| unreachable!("a non-empty failed attempt is kept"),
        )
        .unwrap_err();
    assert!(failure.resumable);
    staging
}

fn id_of(path: &Path) -> String {
    entry_id(path.file_name().unwrap())
}

fn staging_names(root: &Root) -> Vec<String> {
    root.attempts().iter().map(|p| id_of(p)).collect()
}

#[test]
fn interrupted_attempt_is_removed_and_catalog_is_unaffected() {
    let root = Root::new();
    fs::create_dir_all(root.models().join("other__model")).unwrap();
    fs::write(root.models().join("other__model/w.bin"), b"weights").unwrap();
    let kept = interrupted(&root);
    let marker_len = fs::metadata(kept.join(MARKER_FILE)).unwrap().len();
    let removed = remove(&root.models(), &id_of(&kept)).unwrap();
    assert_eq!(
        removed,
        RemovedStagingAttempt {
            id: id_of(&kept),
            observed_bytes: Some(8 + marker_len),
        }
    );
    assert!(root.attempts().is_empty(), "no tombstone left behind");
    assert_eq!(root.catalog(), vec!["other/model"]);
    assert!(root.models().join("other__model/w.bin").exists());
}

#[test]
fn attempt_registered_in_this_process_is_refused_and_kept() {
    let root = Root::new();
    let attempt = Attempt::begin(&root.models(), "owner__model", &fixture()).unwrap();
    fs::write(attempt.payload.join("a.bin"), b"partial").unwrap();
    let error = remove(&root.models(), &id_of(&attempt.staging)).unwrap_err();
    assert!(error.starts_with("active:"), "{error}");
    assert!(attempt.payload.join("a.bin").exists());
    assert!(attempt.staging.join(MARKER_FILE).exists());
}

#[test]
fn attempt_locked_by_another_holder_is_refused_until_released() {
    let root = Root::new();
    let kept = interrupted(&root);
    // Models a second app instance: a separate open file description holds the lock.
    let other = DirLock::acquire(&kept, false).unwrap().unwrap();
    let error = remove(&root.models(), &id_of(&kept)).unwrap_err();
    assert!(error.starts_with("in_use:"), "{error}");
    assert!(kept.join("payload/a.bin").exists(), "not moved or touched");
    assert_eq!(read_marker(&kept).unwrap().state, STATE_INTERRUPTED);
    drop(other);
    remove(&root.models(), &id_of(&kept)).unwrap();
    assert!(root.attempts().is_empty());
}

#[test]
fn removal_waits_for_the_staging_root_lock() {
    let root = Root::new();
    let kept = interrupted(&root);
    let held = DirLock::acquire(kept.parent().unwrap(), false)
        .unwrap()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let models = root.models();
    let id = id_of(&kept);
    let worker = std::thread::spawn(move || tx.send(remove(&models, &id)).unwrap());
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "removal proceeded while another holder had the staging-root lock"
    );
    assert!(kept.join("payload/a.bin").exists());
    drop(held);
    assert!(rx
        .recv_timeout(crate::test_wait::HANG_LIMIT)
        .unwrap()
        .is_ok());
    worker.join().unwrap();
    assert!(root.attempts().is_empty());
}

#[test]
fn malformed_and_non_canonical_ids_are_refused() {
    let root = Root::new();
    let kept = interrupted(&root);
    // `A` exists: `%41` decodes to it, but is not the id the inventory reports.
    fs::create_dir(kept.parent().unwrap().join("A")).unwrap();
    let long = "a".repeat(MAX_ID_BYTES + 1);
    for id in [
        "",
        ".",
        "..",
        "a/b",
        "%2F",
        "%2f",
        "%2E%2E",
        "%41",
        "%00",
        "%",
        "%4",
        "%G1",
        "a b",
        "../models",
        &long,
    ] {
        let error = remove(&root.models(), id).unwrap_err();
        assert!(error.starts_with("invalid_id:"), "{id:?}: {error}");
    }
    assert!(kept.join("payload/a.bin").exists());
    remove(&root.models(), "A").unwrap();
    assert_eq!(staging_names(&root), vec![id_of(&kept)]);
}

#[test]
fn escaped_name_round_trips_through_its_id() {
    let root = Root::new();
    let _ = interrupted(&root);
    let staging = root.0.join("model-downloads");
    let name = OsString::from_vec(b"legacy +1".to_vec());
    fs::create_dir(staging.join(&name)).unwrap();
    assert_eq!(entry_id(&name), "legacy%20%2B1");
    remove(&root.models(), "legacy%20%2B1").unwrap();
    assert!(!staging.join(&name).exists());
}

#[test]
fn symlinks_are_never_followed() {
    let root = Root::new();
    let kept = interrupted(&root);
    let outside = root.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"user data").unwrap();
    // A symlink entry in the staging root is refused outright.
    let link = kept.parent().unwrap().join("link");
    symlink(&outside, &link).unwrap();
    let error = remove(&root.models(), "link").unwrap_err();
    assert!(error.starts_with("not_a_directory:"), "{error}");
    assert!(fs::symlink_metadata(&link).is_ok());
    // A symlink inside a payload is unlinked, its target left alone.
    symlink(&outside, kept.join("payload/escape")).unwrap();
    symlink(outside.join("keep.txt"), kept.join("payload/file-escape")).unwrap();
    remove(&root.models(), &id_of(&kept)).unwrap();
    assert!(!kept.exists());
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"user data");
}

#[test]
fn legacy_attempt_without_marker_is_removable() {
    let root = Root::new();
    let _ = interrupted(&root);
    let legacy = root.0.join("model-downloads/123-456-0");
    fs::create_dir_all(legacy.join("nested")).unwrap();
    fs::write(legacy.join("nested/w.bin"), b"pre-D56 bytes").unwrap();
    let removed = remove(&root.models(), "123-456-0").unwrap();
    assert_eq!(removed.observed_bytes, Some(13));
    assert!(!legacy.exists());
}

#[test]
fn partial_failure_is_reported_never_adopted_and_retry_completes() {
    let root = Root::new();
    let kept = interrupted(&root);
    let locked_dir = kept.join("payload/sub");
    fs::create_dir(&locked_dir).unwrap();
    fs::write(locked_dir.join("w.bin"), b"x").unwrap();
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o0)).unwrap();
    let error = remove(&root.models(), &id_of(&kept)).unwrap_err();
    let tombstone_id = error
        .strip_prefix("partially_removed: ")
        .and_then(|rest| rest.split(';').next())
        .unwrap_or_else(|| panic!("{error}"))
        .to_string();
    assert!(tombstone_id.starts_with(REMOVING_PREFIX), "{error}");
    assert!(error.contains("marker removed, will not resume"), "{error}");
    let tombstone = root.0.join("model-downloads").join(&tombstone_id);
    assert!(!tombstone.join(MARKER_FILE).exists(), "marker goes first");
    let report = scan(&root.models(), &HashMap::new()).unwrap();
    let entry = report
        .entries
        .iter()
        .find(|e| e.id == tombstone_id)
        .unwrap();
    assert_eq!(
        (entry.state, entry.reason),
        ("unknown", "removal_incomplete")
    );
    // Even a valid `interrupted` marker does not make a tombstone adoptable.
    fs::set_permissions(
        tombstone.join("payload/sub"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    write_marker(&tombstone, &fixture(), STATE_INTERRUPTED).unwrap();
    let (fresh, resumed) = Attempt::prepare(&root.models(), "owner__model", &fixture()).unwrap();
    assert!(!resumed, "a half-removed attempt must never be adopted");
    assert!(tombstone.join("payload/sub/w.bin").exists());
    drop(fresh);
    // Retry by the tombstone's own id: no second rename, removal completes.
    let removed = remove(&root.models(), &tombstone_id).unwrap();
    assert_eq!(removed.id, tombstone_id);
    assert!(!tombstone.exists());
    assert!(!staging_names(&root)
        .iter()
        .any(|n| n.starts_with(REMOVING_PREFIX)));
}

#[test]
fn removal_reports_failure_when_the_directory_survives() {
    let root = Root::new();
    let kept = interrupted(&root);
    // D22: a remover that "succeeds" without removing anything is not success.
    let error = remove_with(&root.models(), &id_of(&kept), |_| Ok(())).unwrap_err();
    assert!(error.starts_with("partially_removed: removing-"), "{error}");
    assert!(error.contains("still present"), "{error}");
}

#[test]
fn missing_entry_and_missing_or_fake_root_are_errors() {
    let root = Root::new();
    let error = remove(&root.models(), "123-456-0").unwrap_err();
    assert!(error.starts_with("not_found:"), "{error}");
    fs::write(root.0.join("model-downloads"), b"not a directory").unwrap();
    let error = remove(&root.models(), "123-456-0").unwrap_err();
    assert!(error.starts_with("not_a_directory:"), "{error}");
    fs::remove_file(root.0.join("model-downloads")).unwrap();
    let elsewhere = root.0.join("elsewhere");
    fs::create_dir_all(elsewhere.join("123-456-0")).unwrap();
    symlink(&elsewhere, root.0.join("model-downloads")).unwrap();
    let error = remove(&root.models(), "123-456-0").unwrap_err();
    assert!(error.starts_with("not_a_directory:"), "{error}");
    assert!(elsewhere.join("123-456-0").exists());
    fs::remove_file(root.0.join("model-downloads")).unwrap();
    fs::create_dir(root.0.join("model-downloads")).unwrap();
    let error = remove(&root.models(), "123-456-0").unwrap_err();
    assert!(error.starts_with("not_found:"), "{error}");
}
