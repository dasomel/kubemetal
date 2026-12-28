//! D70: the backup's address and credentials are read when the backup starts.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use crate::commands::port_forward::target::tests::{assert_refused, reading};

fn ingested() -> IngestFlowResult {
    let node = |node_id: &str, status: &str| {
        serde_json::json!({
            "node_id": node_id, "name": node_id, "status": status,
            "duration_sec": 1.0, "items_processed": 0, "details": "as ingested"
        })
    };
    serde_json::from_value(serde_json::json!({
        "status": "ok", "dataset_name": "d", "source_type": "local", "source_path": "p",
        "total_duration_sec": 2.0, "total_items_extracted": 1, "total_chunks_created": 7,
        "lancedb_collection": "d", "db_path": "p", "dvc_backed_up": false,
        "dag_nodes": [node("lancedb_store", "completed"), node("dvc_backup", "skipped")]
    }))
    .unwrap()
}

/// Runs an ingest during which the forward becomes `after`, and during the upload `later`.
/// Returns the result, the Secret reads and the pushes.
async fn run(after: &str, later: &str) -> (IngestFlowResult, Vec<String>, Vec<String>) {
    let indexed = AtomicBool::new(false);
    let uploaded = AtomicBool::new(false);
    let reads = std::sync::Mutex::new(Vec::new());
    let pushes = std::sync::Mutex::new(Vec::new());
    let result = ingest_then_back_up(
        async {
            indexed.store(true, Ordering::SeqCst);
            Ok(ingested())
        },
        true,
        || async {
            let state = match (
                indexed.load(Ordering::SeqCst),
                uploaded.load(Ordering::SeqCst),
            ) {
                (false, _) => "saved",
                (true, false) => after,
                (true, true) => later,
            };
            Ok(reading(&[("seaweedfs-s3", state, 8399)]))
        },
        |context, namespace| {
            reads.lock().unwrap().push(format!("{context}/{namespace}"));
            async { Ok(Vec::new()) }
        },
        |remote| {
            pushes.lock().unwrap().push(remote.url);
            uploaded.store(true, Ordering::SeqCst);
            async { Ok("verified".to_string()) }
        },
    )
    .await
    .unwrap();
    (
        result,
        reads.into_inner().unwrap(),
        pushes.into_inner().unwrap(),
    )
}

#[tokio::test]
async fn a_forward_that_moved_while_indexing_gets_no_backup_and_keeps_the_ingest() {
    for state in ["other_target", "unknown"] {
        let (result, reads, pushes) = run(state, state).await;
        assert_eq!((reads.len(), pushes.len()), (0, 0), "{state}");
        assert_eq!(result.status, "ok");
        assert_eq!(result.total_chunks_created, 7);
        assert!(!result.dvc_backed_up);
        assert_eq!(result.dag_nodes[0].details, "as ingested");
        assert_eq!(result.dag_nodes[1].status, "failed");
        assert_refused(&result.dag_nodes[1].details, state);
    }
}

#[tokio::test]
async fn a_backup_to_the_saved_target_is_recorded_and_a_move_during_it_is_not_success() {
    let (result, reads, pushes) = run("saved", "saved").await;
    assert_eq!(reads, ["saved/ns"]);
    assert_eq!(pushes, ["http://127.0.0.1:8399"]);
    assert!(result.dvc_backed_up);
    assert_eq!(result.dag_nodes[1].status, "completed");
    assert_eq!(result.dag_nodes[1].details, "verified");
    assert_eq!(result.dag_nodes[1].items_processed, 1);

    let (result, _, pushes) = run("saved", "other_target").await;
    assert_eq!(pushes.len(), 1);
    assert!(!result.dvc_backed_up);
    assert_eq!(result.dag_nodes[1].status, "failed");
    assert_refused(&result.dag_nodes[1].details, "moved_during_upload");
}

#[tokio::test]
async fn a_failed_backup_keeps_the_ingest_and_none_is_tried_unless_asked() {
    let pushes = AtomicUsize::new(0);
    for backup in [true, false] {
        let result = ingest_then_back_up(
            async { Ok(ingested()) },
            backup,
            || async { Ok(reading(&[("seaweedfs-s3", "saved", 8399)])) },
            |_, _| async { Ok(Vec::new()) },
            |_| {
                pushes.fetch_add(1, Ordering::SeqCst);
                async { Err("push failed".to_string()) }
            },
        )
        .await
        .unwrap();
        assert_eq!(result.total_chunks_created, 7);
        let node = &result.dag_nodes[1];
        if backup {
            assert_eq!(
                (node.status.as_str(), node.details.as_str()),
                ("failed", "push failed")
            );
        } else {
            assert_eq!(node.status, "skipped");
        }
    }
    assert_eq!(pushes.load(Ordering::SeqCst), 1);
}

#[test]
fn a_table_that_links_out_of_the_store_is_not_backed_up() {
    let dir = std::env::temp_dir().join(format!("km392-source-{}", std::process::id()));
    let db = dir.join("db");
    std::fs::create_dir_all(db.join("own.lance")).unwrap();
    std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(dir.join("elsewhere"), db.join("linked.lance")).unwrap();

    assert_eq!(backup_source(&db, "own").unwrap(), db.join("own.lance"));
    assert_eq!(backup_source(&db, "json-only").unwrap(), db);
    assert!(backup_source(&db, "linked").is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

/// The `dvc-commit` arguments of `rag_host.py`, seen by a stand-in script.
#[tokio::test]
async fn the_collections_table_is_what_dvc_commit_is_given() {
    let dir = std::env::temp_dir().join(format!("km392-argv-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("lance db/own.lance")).unwrap();
    let script = dir.join("rag_host.sh");
    std::fs::write(
        &script,
        "printf '{\"status\":\"ok\",\"message\":\"%s\"}' \"$*|$KUBEMETAL_S3_ACCESS_KEY\"\n",
    )
    .unwrap();
    let remote = S3Remote {
        url: "http://127.0.0.1:8399".into(),
        access_key: "key".into(),
        secret_key: "secret".into(),
    };
    let source = backup_source(&dir.join("lance db"), "own").unwrap();

    let sh = Path::new("/bin/sh");
    let message = run_dvc_commit(sh, &script, &source, remote, "dvc-repo", "Ingest own").await;

    assert_eq!(
        message.unwrap(),
        format!(
            "dvc-commit --data-dir {} --remote-url http://127.0.0.1:8399 --bucket dvc-repo \
             --message Ingest own|key",
            source.display()
        )
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// The result is on stdout long before the process ends; the backup waits for the end.
#[tokio::test]
async fn the_backup_starts_after_the_ingest_process_has_exited() {
    let dir = std::env::temp_dir().join(format!("km392-exit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let written = dir.join("written");
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args([
        "-c",
        "printf '%s' \"$1\"; exec >&- 2>&-; sleep 1; : > \"$0\"",
    ])
    .arg(&written)
    .arg(serde_json::to_string(&ingested()).unwrap());
    let state = DataIngestState::default();

    let result = ingest_then_back_up(
        run_pipeline(cmd, &state),
        true,
        || async { Ok(reading(&[("seaweedfs-s3", "saved", 8399)])) },
        |_, _| async { Ok(Vec::new()) },
        |_| async {
            assert!(written.is_file(), "the ingest was still running");
            Ok("verified".to_string())
        },
    )
    .await
    .unwrap();

    assert!(result.dvc_backed_up);
    std::fs::remove_dir_all(dir).unwrap();
}

/// #400: a Secret that cannot be read stops the backup, not the ingest.
#[tokio::test]
async fn an_unreadable_secret_fails_the_backup_and_keeps_the_ingest() {
    let pushes = AtomicUsize::new(0);
    let result = ingest_then_back_up(
        async { Ok(ingested()) },
        true,
        || async { Ok(reading(&[("seaweedfs-s3", "saved", 8399)])) },
        |_, _| async {
            Err(SecretError {
                code: "forbidden",
                saved: "saved/ns".into(),
                detail: "no".into(),
                backup: false,
            })
        },
        |_| {
            pushes.fetch_add(1, Ordering::SeqCst);
            async { Ok("verified".to_string()) }
        },
    )
    .await
    .unwrap();
    assert_eq!(pushes.load(Ordering::SeqCst), 0);
    assert_eq!(result.total_chunks_created, 7);
    assert!(!result.dvc_backed_up);
    let node = &result.dag_nodes[1];
    assert_eq!(node.status, "failed");
    assert!(
        node.details.starts_with("secret_unread:"),
        "{}",
        node.details
    );
    assert!(
        node.details.contains(r#""backup":true"#),
        "{}",
        node.details
    );
}
