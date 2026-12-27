use super::*;

#[test]
fn legacy_name_collision_is_refused_byte_for_byte() {
    let home = TempHome::new();
    let dir = home.root().join("adapters/s2");
    fs::create_dir_all(&dir).unwrap();
    let bytes = b"legacy weights\x00\xff";
    fs::write(dir.join("adapters.safetensors"), bytes).unwrap();
    let before = fs::metadata(&dir).unwrap().modified().unwrap();
    assert!(matches!(
        adapter_staging::create_attempt(&home.root(), &spec()),
        Err(StagingError::NameTaken(_))
    ));
    assert_eq!(fs::read(dir.join("adapters.safetensors")).unwrap(), bytes);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert_eq!(fs::metadata(dir).unwrap().modified().unwrap(), before);
    assert!(!home.root().join("adapter-staging").exists());
}

#[test]
fn promotion_waits_for_delete_admission_mutex() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let state = Arc::new(state);
    let final_path = attempt.final_path();
    let outcome = done(&attempt, 0);
    let held = state.adapter_admission.lock().unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let worker_state = state.clone();
    let worker = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        finalize(
            &worker_state,
            &mut attempt,
            &active_stop(&worker_state),
            outcome,
        )
        .unwrap();
        done_tx.send(()).unwrap();
    });
    started_rx
        .recv_timeout(crate::test_wait::HANG_LIMIT)
        .unwrap();
    let blocked = done_rx.recv_timeout(Duration::from_millis(150)).is_err();
    // Lock order: admission first. The waiter must not already hold the training
    // slot (async commands lock it), so M6-style inversion fails here.
    let slot_free = state.training.try_lock().is_ok();
    let absent = !final_path.exists();
    drop(held);
    worker.join().unwrap();
    assert!(
        blocked && absent && slot_free,
        "promotion must wait for the delete IPC's admission lock without holding the training slot"
    );
    assert_eq!(
        state.training.lock().unwrap().as_ref().unwrap().status,
        "done"
    );
    assert_eq!(
        state
            .training
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .adapter_path
            .as_deref(),
        final_path.to_str()
    );
    assert!(
        crate::services::artifact_manifest::verify_manifest(&final_path)
            .unwrap()
            .is_valid()
    );
    crate::commands::mlx::remove_adapter_checkpoint(
        final_path.to_str().unwrap(),
        Ok(home.0.clone()),
        &state,
    )
    .unwrap();
    assert!(!final_path.exists());
}

#[test]
fn staging_is_protected_and_outside_delete_ipc_root() {
    let home = TempHome::new();
    let (state, attempt) = ready(&home);
    assert!(adapter_staging::staging_path_is_protected(
        &home.root(),
        &attempt.out_dir()
    ));
    assert!(crate::commands::mlx::remove_adapter_checkpoint(
        attempt.out_dir().to_str().unwrap(),
        Ok(home.0.clone()),
        &state
    )
    .is_err());
    assert!(attempt.out_dir().join("adapters.safetensors").is_file());
}

#[tokio::test]
async fn spawn_failure_removes_only_new_empty_attempt() {
    let home = TempHome::new();
    let older = adapter_staging::create_attempt(
        &home.root(),
        &AttemptSpec {
            adapter_name: "older".into(),
            ..spec()
        },
    )
    .unwrap();
    fs::write(older.out_dir().join("keep"), b"old").unwrap();
    let attempt = adapter_staging::create_attempt(&home.root(), &spec()).unwrap();
    let missing_binary = home.0.join("missing-python");
    assert!(spawn(&mut tokio::process::Command::new(&missing_binary), &attempt).is_err());
    assert!(!attempt.dir().exists());
    assert_eq!(fs::read(older.out_dir().join("keep")).unwrap(), b"old");
    assert!(older.dir().join("attempt.json").is_file());
    assert!(home.root().join("adapter-staging").is_dir());
    // rmdir, rather than recursive deletion, must preserve unexpected content.
    let attempt = adapter_staging::create_attempt(&home.root(), &spec()).unwrap();
    fs::write(attempt.out_dir().join("unexpected"), b"keep").unwrap();
    assert!(spawn(&mut tokio::process::Command::new(&missing_binary), &attempt).is_err());
    assert_eq!(
        fs::read(attempt.out_dir().join("unexpected")).unwrap(),
        b"keep"
    );
    assert!(attempt.dir().join("attempt.json").is_file());
}

#[tokio::test]
async fn spawn_failure_preserves_resume_snapshot_and_ownership_record() {
    let home = TempHome::new();
    let attempt = adapter_staging::create_attempt(&home.root(), &spec()).unwrap();
    fs::create_dir(attempt.dir().join("resume")).unwrap();
    fs::write(attempt.dir().join("resume/weights"), b"recovery evidence").unwrap();
    let missing_binary = home.0.join("missing-python");
    assert!(spawn(&mut tokio::process::Command::new(&missing_binary), &attempt).is_err());
    assert_eq!(persisted(&attempt), AttemptState::Failed);
    assert_eq!(
        fs::read(attempt.dir().join("resume/weights")).unwrap(),
        b"recovery evidence"
    );
    assert!(attempt.out_dir().is_dir());
}

#[test]
fn promotion_collision_records_failed_and_preserves_both_outputs() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let outcome = done(&attempt, 0);
    fs::create_dir(attempt.final_path()).unwrap();
    fs::write(attempt.final_path().join("sentinel"), b"legacy").unwrap();
    finalize(&state, &mut attempt, &active_stop(&state), outcome).unwrap();
    assert_eq!(
        state.training.lock().unwrap().as_ref().unwrap().status,
        "error"
    );
    assert!(state
        .training
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .adapter_path
        .is_none());
    assert_eq!(persisted(&attempt), AttemptState::Failed);
    assert_eq!(
        fs::read(attempt.final_path().join("sentinel")).unwrap(),
        b"legacy"
    );
    assert_eq!(fs::read_dir(attempt.final_path()).unwrap().count(), 1);
    assert!(
        crate::services::artifact_manifest::verify_manifest(&attempt.out_dir())
            .unwrap()
            .is_valid()
    );
}

#[test]
fn promotion_permission_failure_records_failed() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let outcome = done(&attempt, 0);
    let adapters = home.root().join("adapters");
    fs::set_permissions(&adapters, fs::Permissions::from_mode(0o500)).unwrap();
    finalize(&state, &mut attempt, &active_stop(&state), outcome).unwrap();
    fs::set_permissions(&adapters, fs::Permissions::from_mode(0o700)).unwrap();
    assert_failed(&state, &attempt, AttemptState::Failed);
    assert!(
        crate::services::artifact_manifest::verify_manifest(&attempt.out_dir())
            .unwrap()
            .is_valid()
    );
}

#[test]
fn hashing_runs_with_admission_held_and_training_slot_free() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let outcome = done(&attempt, 0);
    let stopped = active_stop(&state);
    let observed = std::cell::Cell::new(None);
    finalize_with(&state, &mut attempt, &stopped, outcome, &|| {
        // D45 lock order: admission is held across verify+promote, the training
        // slot (read by async commands) is not.
        observed.set(Some((
            state.adapter_admission.try_lock().is_err(),
            state.training.try_lock().is_ok(),
        )));
    })
    .unwrap();
    assert_eq!(observed.get(), Some((true, true)));
    assert_eq!(
        state.training.lock().unwrap().as_ref().unwrap().status,
        "done"
    );
}

#[test]
fn late_stop_after_child_exit_publishes_the_committed_promotion() {
    // The child already exited 0 with done; stop landed while hashing and was a no-op.
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let outcome = done(&attempt, 0);
    let stopped = active_stop(&state);
    finalize_with(&state, &mut attempt, &stopped, outcome, &|| {
        assert_eq!(request_stop(&state, 42, || true), Ok(None));
    })
    .unwrap();
    let slot = state.training.lock().unwrap();
    let status = slot.as_ref().unwrap();
    assert_eq!(status.status, "done");
    assert_eq!(
        status.adapter_path.as_deref(),
        attempt.final_path().to_str()
    );
    assert_eq!(persisted(&attempt), AttemptState::Promoted);
    assert!(attempt.final_path().exists());
}

fn late_stop_failure(break_it: &dyn Fn(&std::path::Path, &std::path::Path)) {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let outcome = done(&attempt, 0);
    let stopped = active_stop(&state);
    let (out, final_path) = (attempt.out_dir(), attempt.final_path());
    finalize_with(&state, &mut attempt, &stopped, outcome, &|| {
        break_it(&out, &final_path);
        assert_eq!(request_stop(&state, 42, || true), Ok(None));
    })
    .unwrap();
    assert_eq!(persisted(&attempt), AttemptState::Failed);
    let slot = state.training.lock().unwrap();
    let status = slot.as_ref().unwrap();
    assert_eq!(status.status, "error");
    assert!(status.adapter_path.is_none());
}

#[test]
fn late_stop_with_name_taken_records_failed_not_illegal_killed() {
    late_stop_failure(&|_, f| fs::create_dir_all(f).unwrap());
}

#[test]
fn late_stop_with_verify_failure_records_failed_not_illegal_killed() {
    late_stop_failure(&|o, _| fs::remove_file(o.join("adapters.safetensors")).unwrap());
}

#[test]
fn finalize_takes_admission_before_training() {
    // D45 lock order. While another thread holds the training slot, finalize must already
    // hold admission (blocked on training). An inverted order would leave admission free.
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let outcome = done(&attempt, 0);
    let stopped = active_stop(&state);
    let slot = state.training.lock().unwrap();
    let mut admission_held = false;
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| finalize(&state, &mut attempt, &stopped, outcome));
        let deadline = std::time::Instant::now() + crate::test_wait::HANG_LIMIT;
        while std::time::Instant::now() < deadline {
            if state.adapter_admission.try_lock().is_err() {
                admission_held = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(slot);
        worker.join().unwrap().unwrap();
    });
    assert!(
        admission_held,
        "finalize did not hold admission while waiting for training"
    );
}
