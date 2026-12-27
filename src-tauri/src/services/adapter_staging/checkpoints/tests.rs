use super::*;
use crate::services::process::{child_state, ChildState};
use crate::test_wait::{wait_for, ChildGuard, GroupKill};
use std::os::unix::process::CommandExt;
use std::process::Command;

fn attempt(root: &Path, name: &str) -> Attempt {
    create_attempt(
        root,
        &AttemptSpec {
            adapter_name: name.into(),
            runtime: "mlx-lm".into(),
            base_model: "same-model".into(),
            iters: 10,
            mlflow_run_id: None,
        },
    )
    .unwrap()
}

fn saved(a: &Attempt) {
    fs::write(
        a.out_dir().join("0000002_adapters.safetensors"),
        b"fixture weights",
    )
    .unwrap();
    fs::write(a.out_dir().join("adapter_config.json"), b"{}").unwrap();
}

/// A checkpointed record left `Running`, as a vanished app leaves it, owned by `pid`.
fn left_running(root: &Path, name: &str, pid: u32, start_time: Option<u64>) -> Attempt {
    let mut a = attempt(root, name);
    mark_running(&mut a, pid, start_time).unwrap();
    saved(&a);
    record_checkpoint(&mut a, 2).unwrap();
    a
}

fn start_of(pid: u32) -> Option<u64> {
    Some(wait_for("child start time", || {
        crate::services::process::process_start_time(pid)
    }))
}

/// A process leading its own group, as the training wrapper does.
fn leader(script: &str) -> ChildGuard {
    ChildGuard(
        Command::new("/bin/sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap(),
    )
}

/// The pid and start time of an owner that has exited and been reaped.
fn dead_owner() -> (u32, Option<u64>) {
    let mut child = leader("exec sleep 300");
    let identity = (child.id(), start_of(child.id()));
    child.kill().unwrap();
    child.wait().unwrap();
    identity
}

fn listed(root: &Path) -> Vec<String> {
    let rows = list_resume_sources(root).unwrap();
    rows.into_iter().map(|row| row.attempt_id).collect()
}

/// The list and `prepare_resume` have to give the same answer for one source.
fn assert_offered(root: &Path, source: &Attempt, offered: bool) {
    let id = &source.record.attempt_id;
    assert_eq!(listed(root).contains(id), offered, "list");
    let mut next = attempt(root, "next");
    let resumed = prepare_resume(&mut next, id);
    assert_eq!(resumed.is_ok(), offered, "prepare_resume: {resumed:?}");
    if offered {
        assert_eq!(fs::read(resumed.unwrap()).unwrap(), b"fixture weights");
        assert!(verify_manifest(&next.dir().join("resume"))
            .unwrap()
            .is_valid());
    }
}

#[test]
fn interrupted_run_with_a_dead_owner_is_resumable_and_its_record_is_not_written() {
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    let source = left_running(&root.0, "interrupted", pid, start);
    let before = fs::read(source.dir().join(RECORD_FILE)).unwrap();
    assert!(list_resume_sources(&root.0).unwrap()[0].interrupted);
    assert_offered(&root.0, &source, true);
    assert_eq!(fs::read(source.dir().join(RECORD_FILE)).unwrap(), before);
}

#[test]
fn run_with_a_live_owner_is_refused() {
    // Another instance's run is this case too: the record names a process that still lives.
    let root = TempRoot::new();
    let owner = leader("exec sleep 300");
    let source = left_running(&root.0, "live", owner.id(), start_of(owner.id()));
    assert_offered(&root.0, &source, false);
    let unknown_start = left_running(&root.0, "live-unknown-start", owner.id(), None);
    assert_offered(&root.0, &unknown_start, false);
}

#[test]
fn owner_that_exited_but_is_not_reaped_is_refused() {
    // D68: a running instance keeps the wrapper unreaped until it has recorded the outcome.
    let root = TempRoot::new();
    let owner = leader("exec sleep 300");
    let start = start_of(owner.id());
    assert_eq!(unsafe { libc::kill(owner.id() as i32, libc::SIGKILL) }, 0);
    wait_for("owner exit", || {
        matches!(child_state(owner.id()), ChildState::Exited(_)).then_some(())
    });
    let source = left_running(&root.0, "unreaped", owner.id(), start);
    assert_offered(&root.0, &source, false);
}

#[test]
fn reused_pid_with_a_different_start_time_is_resumable() {
    let root = TempRoot::new();
    let other = leader("exec sleep 300");
    let start = start_of(other.id()).map(|s| s - 1);
    let source = left_running(&root.0, "reused", other.id(), start);
    assert_offered(&root.0, &source, true);
}

#[test]
fn trainer_that_outlived_the_wrapper_keeps_the_run_refused() {
    let root = TempRoot::new();
    let mut wrapper = leader("sleep 300 & wait");
    let pid = wrapper.id();
    let group = GroupKill(pid);
    let start = start_of(pid);
    wait_for("trainer in the group", || {
        let members = crate::services::process::process_group_members(pid).unwrap();
        (!members.is_empty()).then_some(())
    });
    wrapper.kill().unwrap();
    wrapper.wait().unwrap();
    let source = left_running(&root.0, "survivor", pid, start);
    assert_offered(&root.0, &source, false);
    assert_eq!(unsafe { libc::kill(-(pid as i32), libc::SIGKILL) }, 0);
    wait_for("group end", || {
        crate::services::process::process_group_is_empty(pid).then_some(())
    });
    assert_offered(&root.0, &source, true);
    group.disarm_if_gone();
}

#[test]
fn running_record_without_a_pid_is_refused() {
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    let mut source = left_running(&root.0, "no-pid", pid, start);
    persist(&mut source, |r| r.pid = None).unwrap();
    assert_offered(&root.0, &source, false);
}

#[test]
fn interrupted_run_without_a_checkpoint_is_refused() {
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    let mut source = attempt(&root.0, "unsaved");
    mark_running(&mut source, pid, start).unwrap();
    assert_offered(&root.0, &source, false);
}

#[test]
fn interrupted_run_keeps_the_snapshot_and_base_model_checks() {
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    let source = left_running(&root.0, "interrupted", pid, start);
    let id = source.record.attempt_id.clone();
    let mut next = attempt(&root.0, "next");
    next.record.base_model = "other-model".into();
    assert!(prepare_resume(&mut next, &id).is_err());
    next.record.base_model = "same-model".into();
    fs::write(
        snapshot(&source, 2).join("adapters.safetensors"),
        b"tampered",
    )
    .unwrap();
    let refused = prepare_resume(&mut next, &id).unwrap_err().to_string();
    assert!(refused.contains("integrity"), "{refused}");
}

#[test]
fn verified_and_promoted_records_stay_refused() {
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    for state in [AttemptState::Verified, AttemptState::Promoted] {
        let mut source = left_running(&root.0, "done", pid, start);
        persist(&mut source, |r| r.state = state).unwrap();
        assert_offered(&root.0, &source, false);
    }
}

#[test]
fn live_owner_whose_start_time_reads_as_zero_is_refused() {
    // sysinfo answers 0 for a root process this user cannot read; pid 1 is one.
    assert_eq!(crate::services::process::process_start_time(1), Some(0));
    let root = TempRoot::new();
    let source = left_running(&root.0, "root-reuse", 1, Some(1_700_000_000));
    assert_offered(&root.0, &source, false);
}

#[test]
fn pid_outside_the_process_range_is_refused() {
    let root = TempRoot::new();
    for pid in [0, i32::MAX as u32 + 1, u32::MAX] {
        let source = left_running(&root.0, "corrupt-pid", pid, Some(1));
        assert_offered(&root.0, &source, false);
    }
}

#[test]
fn attempt_removed_after_the_scan_does_not_fail_the_list() {
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    let kept = left_running(&root.0, "kept", pid, start);
    let removed = left_running(&root.0, "removed", pid, start);
    let rows = list_attempts(&root.0);
    fs::remove_dir_all(removed.dir()).unwrap();
    let sources = resume_sources_from(&root.0, rows).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].attempt_id, kept.record.attempt_id);
}

#[test]
fn record_that_cannot_be_read_after_the_scan_still_fails_the_list() {
    // D22: only a vanished attempt is skipped.
    let root = TempRoot::new();
    let (pid, start) = dead_owner();
    let source = left_running(&root.0, "broken", pid, start);
    let rows = list_attempts(&root.0);
    fs::write(source.dir().join(RECORD_FILE), b"{").unwrap();
    assert!(resume_sources_from(&root.0, rows.clone()).is_err());
    fs::remove_file(source.dir().join(RECORD_FILE)).unwrap();
    assert!(resume_sources_from(&root.0, rows).is_err());
}

#[test]
fn resume_listing_does_not_hash_the_final_adapter_of_a_verified_record() {
    // A promotion whose record was not updated: verified, out/ gone, final adapter in place.
    let root = TempRoot::new();
    let mut a = attempt(&root.0, "promoted-unrecorded");
    mark_running(&mut a, 1, Some(1)).unwrap();
    fs::write(a.out_dir().join("adapters.safetensors"), b"weights").unwrap();
    fs::write(a.out_dir().join("adapter_config.json"), b"{}").unwrap();
    transition(&mut a, AttemptState::ExitedOk).unwrap();
    verify_out(&mut a).unwrap();
    promote(&mut a, &()).unwrap();
    persist(&mut a, |r| r.state = AttemptState::Verified).unwrap();

    let checks = || FINAL_ADAPTER_CHECKS.with(std::cell::Cell::get);
    let before = checks();
    assert!(listed(&root.0).is_empty());
    assert_eq!(checks(), before, "resume listing read the final adapter");
    assert_eq!(
        list_attempts(&root.0)[0].status,
        AttemptStatus::WouldConvergePromoted
    );
    assert_eq!(checks(), before + 1);
}

#[test]
fn empty_recovery_fields_are_omitted_for_older_readers() {
    let root = TempRoot::new();
    let attempt = attempt(&root.0, "fresh");
    let record = serde_json::to_value(&attempt.record).unwrap();
    assert!(record.get("last_checkpoint").is_none());
    assert!(record.get("resume_source").is_none());
}

#[test]
fn resume_inventory_only_lists_stopped_text_checkpoints() {
    let root = TempRoot::new();
    let mut failed = attempt(&root.0, "failed");
    mark_running(&mut failed, std::process::id(), None).unwrap();
    saved(&failed);
    let checkpoint = record_checkpoint(&mut failed, 2).unwrap();
    transition(&mut failed, AttemptState::Failed).unwrap();

    let mut running = attempt(&root.0, "running");
    mark_running(&mut running, std::process::id(), None).unwrap();
    saved(&running);
    record_checkpoint(&mut running, 2).unwrap();

    let mut interrupted = attempt(&root.0, "interrupted");
    let (pid, start) = dead_owner();
    mark_running(&mut interrupted, pid, start).unwrap();
    saved(&interrupted);
    record_checkpoint(&mut interrupted, 2).unwrap();

    let mut no_checkpoint = attempt(&root.0, "empty");
    transition(&mut no_checkpoint, AttemptState::Failed).unwrap();

    let mut vision = create_attempt(
        &root.0,
        &AttemptSpec {
            adapter_name: "vision".into(),
            runtime: "mlx-vlm".into(),
            base_model: "same-model".into(),
            iters: 10,
            mlflow_run_id: None,
        },
    )
    .unwrap();
    persist(&mut vision, |r| {
        r.state = AttemptState::Failed;
        r.last_checkpoint = Some(checkpoint.clone());
    })
    .unwrap();

    let mut unpromoted = attempt(&root.0, "unpromoted");
    persist(&mut unpromoted, |r| {
        r.state = AttemptState::VerifiedUnpromoted;
        r.last_checkpoint = Some(checkpoint.clone());
    })
    .unwrap();

    let sources = list_resume_sources(&root.0).unwrap();
    assert_eq!(sources.len(), 2);
    for (source, expected) in sources.iter().zip([&failed, &interrupted]) {
        assert_eq!(source.attempt_id, expected.record.attempt_id);
        assert_eq!(
            Some(&source.checkpoint),
            expected.record.last_checkpoint.as_ref()
        );
    }
    assert!(!sources[0].interrupted && sources[1].interrupted);
}

#[test]
fn resume_inventory_reports_scan_failure() {
    let root = TempRoot::new();
    fs::write(staging_root(&root.0), b"not a directory").unwrap();
    assert!(list_resume_sources(&root.0).is_err());
}

#[test]
fn checkpoint_survives_partial_output_and_resume_is_isolated() {
    let root = TempRoot::new();
    let mut source = attempt(&root.0, "source");
    mark_running(&mut source, 1, Some(1)).unwrap();
    saved(&source);
    let checkpoint = record_checkpoint(&mut source, 2).unwrap();
    fs::write(
        source.out_dir().join("adapters.safetensors"),
        b"partial next save",
    )
    .unwrap();
    transition(&mut source, AttemptState::Killed).unwrap();
    let mut next = attempt(&root.0, "next");
    let path = prepare_resume(&mut next, &source.record.attempt_id).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"fixture weights");
    fs::write(&path, b"changed destination").unwrap();
    assert!(verified_snapshot(&source, &checkpoint).is_ok());
    assert_eq!(source.record.state, AttemptState::Killed);
    assert!(!source.final_path().exists());
}

#[test]
fn tampered_missing_running_and_wrong_model_sources_are_refused() {
    let root = TempRoot::new();
    let mut source = attempt(&root.0, "source");
    let owner = std::process::id();
    mark_running(&mut source, owner, start_of(owner)).unwrap();
    assert!(record_checkpoint(&mut source, 2).is_err());
    // Failed snapshots are retained and cannot be published as verified.
    assert!(source.record.last_checkpoint.is_none());
    saved(&source);
    record_checkpoint(&mut source, 3).unwrap_err();
    fs::write(
        source.out_dir().join("0000004_adapters.safetensors"),
        b"weights",
    )
    .unwrap();
    record_checkpoint(&mut source, 4).unwrap();
    let mut next = attempt(&root.0, "next");
    assert!(prepare_resume(&mut next, &source.record.attempt_id).is_err());
    transition(&mut source, AttemptState::Failed).unwrap();
    next.record.base_model = "other-model".into();
    assert!(prepare_resume(&mut next, &source.record.attempt_id).is_err());
    next.record.base_model = "same-model".into();
    fs::write(
        snapshot(&source, 4).join("adapters.safetensors"),
        b"tampered",
    )
    .unwrap();
    assert!(prepare_resume(&mut next, &source.record.attempt_id).is_err());
    assert!(prepare_resume(&mut next, "../escape").is_err());
}

struct TempRoot(PathBuf);
impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(new_attempt_id());
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "Runs real MLX training on Apple Silicon; opt in with --ignored"]
fn ondevice_kill_and_warm_resume() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let root = repo.join("evidence/mlx-checkpoints/ondevice");
    fs::create_dir_all(&root).unwrap();
    let model = home.join(".kubemetal/models/mlx-community__Qwen2.5-0.5B-Instruct-4bit");
    let python = home.join(".kubemetal/venv/bin/python");
    let data = home.join(".kubemetal/datasets/smoke");
    let spec = |name: String, iters| AttemptSpec {
        adapter_name: name,
        runtime: "mlx-lm".into(),
        base_model: model.to_string_lossy().into_owned(),
        iters,
        mlflow_run_id: None,
    };
    let mut source =
        create_attempt(&root, &spec(format!("source-{}", new_attempt_id()), 20)).unwrap();
    let command = |a: &Attempt| {
        let mut cmd = Command::new(&python);
        cmd.arg(repo.join("scripts/mlx/finetune_wrapper.py"))
            .args(["--model"])
            .arg(&model)
            .arg("--data")
            .arg(&data)
            .arg("--iters")
            .arg(a.record.iters.to_string())
            .args([
                "--batch-size",
                "1",
                "--learning-rate",
                "0.00001",
                "--save-every",
                "1",
                "--adapter-name",
            ])
            .arg(&a.record.adapter_name)
            .arg("--output-dir")
            .arg(a.out_dir())
            .args(["--mlflow-uri", "http://127.0.0.1:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .process_group(0);
        cmd
    };
    let mut child = command(&source).spawn().unwrap();
    let pid = child.id();
    mark_running(
        &mut source,
        pid,
        crate::services::process::process_start_time(pid),
    )
    .unwrap();
    let mut checkpoint_seen = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("source: {line}");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value["type"] == "checkpoint" {
            record_checkpoint(&mut source, value["iter"].as_u64().unwrap() as u32).unwrap();
            checkpoint_seen = true;
            // Test owns this freshly spawned process group; no existing app PID is touched.
            assert_eq!(unsafe { libc::kill(-(pid as i32), libc::SIGTERM) }, 0);
            break;
        }
    }
    let exit = child.wait().unwrap();
    assert!(
        checkpoint_seen && !exit.success(),
        "must observe save then kill before completion"
    );
    transition(&mut source, AttemptState::Killed).unwrap();
    let mut next = create_attempt(&root, &spec(format!("resume-{}", new_attempt_id()), 2)).unwrap();
    let resume = prepare_resume(&mut next, &source.record.attempt_id).unwrap();
    let mut cmd = command(&next);
    cmd.arg("--resume-adapter-file").arg(&resume);
    let mut child = cmd.spawn().unwrap();
    mark_running(
        &mut next,
        child.id(),
        crate::services::process::process_start_time(child.id()),
    )
    .unwrap();
    let mut done = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("resume: {line}");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value["type"] == "checkpoint" {
            record_checkpoint(&mut next, value["iter"].as_u64().unwrap() as u32).unwrap();
        }
        done |=
            value["type"] == "done" && value["adapter_path"].as_str() == next.out_dir().to_str();
    }
    assert!(child.wait().unwrap().success() && done);
    transition(&mut next, AttemptState::ExitedOk).unwrap();
    verify_out(&mut next).unwrap();
    let admission = std::sync::Mutex::new(());
    promote(&mut next, &admission.lock().unwrap()).unwrap();
    assert_eq!(
        read_record(&source.dir()).unwrap().state,
        AttemptState::Killed
    );
    assert!(!source.final_path().exists());
    println!(
        "PASS: killed source {} retained; resumed {} verified and promoted",
        source.record.attempt_id, next.record.attempt_id
    );
}
