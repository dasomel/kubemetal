use super::*;
use std::sync::Mutex as StdMutex;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kubemetal-pyenv-test-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn version(text: &str) -> PyVersion {
    parse_probe_output(text).unwrap()
}

/// Stands in for every process the module spawns. Interpreters are plain files whose
/// "version" is whatever this stub says — so a test can make a filename lie.
#[derive(Default)]
struct Stub {
    versions: HashMap<PathBuf, String>,
    fail_venv: bool,
    fail_pip: bool,
    fail_verify: bool,
    /// Fail only the `pip --version` run that happens after the swap.
    fail_post_swap: bool,
    calls: StdMutex<Vec<String>>,
}

fn ok(stdout: &str) -> Result<RunOutput, String> {
    Ok(RunOutput {
        success: true,
        stdout: stdout.into(),
        stderr: String::new(),
    })
}

fn fail(stderr: &str) -> Result<RunOutput, String> {
    Ok(RunOutput {
        success: false,
        stdout: String::new(),
        stderr: stderr.into(),
    })
}

impl CommandRunner for Stub {
    async fn run(
        &self,
        program: &Path,
        args: &[&str],
        _timeout: Duration,
    ) -> Result<RunOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{} {}", program.display(), args.join(" ")));
        match args {
            ["-I", "-c", snippet] if *snippet == VERSION_PROBE => {
                match self.versions.get(program) {
                    Some(v) => ok(v),
                    None => fail("no such interpreter"),
                }
            }
            ["-m", "venv", dir] => {
                if self.fail_venv {
                    return fail("Error: ensurepip is not available");
                }
                let dir = Path::new(dir);
                std::fs::create_dir_all(dir.join("bin")).unwrap();
                std::fs::write(dir.join("bin/python"), "").unwrap();
                std::fs::write(
                    dir.join("bin/pip"),
                    format!("#!{}/bin/python\nimport pip\n", dir.display()),
                )
                .unwrap();
                std::fs::write(
                    dir.join("pyvenv.cfg"),
                    format!("version = 3.15.2\ncommand = py -m venv {}\n", dir.display()),
                )
                .unwrap();
                ok("")
            }
            ["-m", "pip", "install", ..] => {
                if self.fail_pip {
                    fail("ERROR: No matching distribution found for mlx-lm")
                } else {
                    ok("")
                }
            }
            ["-c", snippet] if *snippet == VERIFY_SNIPPET => {
                if self.fail_verify {
                    fail("ModuleNotFoundError: No module named 'mlx_lm'")
                } else {
                    ok("mlx-lm=0.32.2\n")
                }
            }
            // A console script runs only if its shebang names an interpreter that exists —
            // which is what relocation has to guarantee.
            ["--version"] => {
                let script = std::fs::read_to_string(program).map_err(|e| e.to_string())?;
                let shebang = script.lines().next().unwrap_or_default();
                let interpreter = Path::new(shebang.trim_start_matches("#!"));
                if self.fail_post_swap || !interpreter.is_file() {
                    fail(&format!("bad interpreter: {}", interpreter.display()))
                } else {
                    ok("pip 26.0")
                }
            }
            other => Err(format!("unexpected command: {other:?}")),
        }
    }
}

fn interpreters(dir: &Path, entries: &[(&str, &str)]) -> (Stub, Discovery) {
    let mut stub = Stub::default();
    for (name, reported) in entries {
        let path = dir.join(name);
        std::fs::write(&path, name).unwrap();
        stub.versions.insert(path, (*reported).to_string());
    }
    let discovery = Discovery {
        override_path: None,
        dirs: vec![dir.to_path_buf()],
    };
    (stub, discovery)
}

#[test]
fn probe_output_and_pyvenv_cfg_parse() {
    assert_eq!(version("3.15.2 final").to_string(), "3.15.2");
    assert!(!version("3.15.2 final\n").prerelease);
    assert!(version("3.16.0 alpha").prerelease);
    for bad in [
        "",
        "3.15 final",
        "3.15.2",
        "Python 3.15.2",
        "3.15.2.1 final",
    ] {
        assert_eq!(parse_probe_output(bad), None, "{bad:?}");
    }

    let stdlib = "home = /opt/homebrew/opt/python@3.11/bin\ninclude-system-site-packages = false\nversion = 3.11.18\nexecutable = /x/python3.11\n";
    assert_eq!(
        parse_pyvenv_cfg_version(stdlib).unwrap().to_string(),
        "3.11.18"
    );
    let parsed = parse_pyvenv_cfg_version("home = /usr/bin\nversion_info = 3.9.6.final.0\n");
    let parsed = parsed.unwrap();
    assert_eq!(
        (parsed.to_string().as_str(), parsed.prerelease),
        ("3.9.6", false)
    );
    for prerelease in ["version = 3.16.0a1\n", "version_info = 3.16.0.alpha.1\n"] {
        assert!(parse_pyvenv_cfg_version(prerelease).unwrap().prerelease);
    }
    assert_eq!(parse_pyvenv_cfg_version("home = /usr/bin\n"), None);
    assert_eq!(parse_pyvenv_cfg_version("version = banana\n"), None);
}

#[test]
fn only_exact_interpreter_names_are_discovered() {
    let dir = temp_dir("names");
    for name in [
        "python3",
        "python3.13",
        "python3.9",
        "python3.13-config",
        "python3.13t",
        "python3-config",
        "python",
        "python3.",
        "pip3.13",
    ] {
        std::fs::write(dir.join(name), name).unwrap();
    }
    std::fs::create_dir(dir.join("python3.12")).unwrap(); // a directory is not an interpreter
    let found: Vec<String> = discover_in(&[dir.join("missing"), dir.clone()])
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(found, ["python3.13", "python3.9", "python3"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn two_names_for_one_binary_are_probed_once() {
    let dir = temp_dir("dedupe");
    std::fs::write(dir.join("python3.15"), "").unwrap();
    std::os::unix::fs::symlink(dir.join("python3.15"), dir.join("python3")).unwrap();
    assert_eq!(
        discover_in(std::slice::from_ref(&dir)),
        [dir.join("python3.15")],
        "the versioned name is the one kept"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn picks_highest_stable_by_measured_version_not_filename() {
    let dir = temp_dir("pick");
    // The filenames lie on purpose: `python3.9` is really 3.13.1.
    let (stub, discovery) = interpreters(
        &dir,
        &[
            ("python3", "3.9.6 final"),
            ("python3.10", "3.10.14 final"),
            ("python3.13", "3.11.2 final"),
            ("python3.9", "3.13.1 final"),
            ("python3.99", "3.12.7 final"),
        ],
    );
    let selected = select_with(&stub, &discovery).await.unwrap();
    assert_eq!(selected.path, dir.join("python3.9"));
    assert_eq!(selected.version.to_string(), "3.13.1");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn prerelease_is_not_preferred_and_never_auto_selected() {
    let dir = temp_dir("pre");
    let (stub, discovery) = interpreters(
        &dir,
        &[
            ("python3.16", "3.16.0 alpha"),
            ("python3.13", "3.13.1 final"),
        ],
    );
    assert_eq!(
        select_with(&stub, &discovery).await.unwrap().path,
        dir.join("python3.13")
    );

    let only = temp_dir("pre-only");
    let (stub, discovery) = interpreters(&only, &[("python3.16", "3.16.0 alpha")]);
    let error = select_with(&stub, &discovery).await.unwrap_err();
    assert!(
        error.contains("Python 3.16.0 (pre-release, not used)"),
        "{error}"
    );
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(only).unwrap();
}

#[tokio::test]
async fn error_names_what_was_found_when_nothing_meets_the_minimum() {
    let dir = temp_dir("none");
    let (stub, discovery) = interpreters(
        &dir,
        &[("python3", "3.9.6 final"), ("python3.10", "3.10.14 final")],
    );
    std::fs::write(dir.join("python3.7"), "broken").unwrap(); // present, cannot be probed
    let error = select_with(&stub, &discovery).await.unwrap_err();
    for expected in [
        format!("Python 3.9.6 at {}", dir.join("python3").display()),
        format!("Python 3.10.14 at {}", dir.join("python3.10").display()),
        format!("{} (version unknown", dir.join("python3.7").display()),
        "MLX needs Python 3.11 or newer".to_string(),
        "brew install python@".to_string(),
    ] {
        assert!(error.contains(&expected), "missing {expected:?} in {error}");
    }

    let empty = Discovery {
        override_path: None,
        dirs: vec![dir.join("nowhere")],
    };
    let error = select_with(&stub, &empty).await.unwrap_err();
    assert!(
        error.starts_with("no python3 interpreter found in"),
        "{error}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn override_is_probed_enforces_the_minimum_and_never_falls_back() {
    let dir = temp_dir("override");
    let (stub, mut discovery) = interpreters(
        &dir,
        &[
            ("python3.13", "3.13.1 final"),
            ("python3.16", "3.16.0 alpha"),
            ("python3", "3.9.6 final"),
        ],
    );
    // A pre-release is allowed when asked for by name.
    discovery.override_path = Some(dir.join("python3.16"));
    assert_eq!(
        select_with(&stub, &discovery).await.unwrap().path,
        dir.join("python3.16")
    );
    // Too old: an error, not a silent fall back to the 3.13 the scan would find.
    discovery.override_path = Some(dir.join("python3"));
    let error = select_with(&stub, &discovery).await.unwrap_err();
    assert!(
        error.contains("KUBEMETAL_PYTHON") && error.contains("3.9.6"),
        "{error}"
    );
    for bad in [dir.join("missing"), PathBuf::from("python3.13")] {
        discovery.override_path = Some(bad);
        assert!(select_with(&stub, &discovery).await.is_err());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn python_state_covers_too_old_newer_available_current_and_unknown() {
    let v = |text: &str| version(&format!("{text} final"));
    let state = |venv: Option<&str>, selected: Option<&str>| {
        python_state(venv.map(v).as_ref(), selected.map(v).as_ref())
    };
    assert_eq!(state(Some("3.9.6"), Some("3.15.2")), PythonState::TooOld);
    assert_eq!(state(Some("3.10.14"), None), PythonState::TooOld);
    assert_eq!(
        state(Some("3.11.18"), Some("3.15.2")),
        PythonState::NewerAvailable
    );
    assert_eq!(
        state(Some("3.15.1"), Some("3.15.2")),
        PythonState::NewerAvailable
    );
    assert_eq!(state(Some("3.15.2"), Some("3.15.2")), PythonState::Current);
    // The venv is newer than anything the scan found, or the scan found nothing usable.
    assert_eq!(state(Some("3.15.2"), Some("3.13.1")), PythonState::Current);
    assert_eq!(state(Some("3.13.1"), None), PythonState::Current);
    assert_eq!(state(None, Some("3.15.2")), PythonState::Unknown);
    assert_eq!(state(None, None), PythonState::Unknown);
}

#[tokio::test]
async fn venv_version_prefers_the_interpreter_and_reports_a_disagreeing_cfg() {
    let venv = temp_dir("venvver");
    std::fs::create_dir_all(venv.join("bin")).unwrap();
    std::fs::write(venv.join("bin/python"), "").unwrap();
    std::fs::write(venv.join("pyvenv.cfg"), "version = 3.15.1\n").unwrap();
    let mut stub = Stub::default();
    stub.versions
        .insert(venv.join("bin/python"), "3.15.2 final".into());

    let found = venv_python(&stub, &venv).await;
    let (effective, source) = found.effective().unwrap();
    assert_eq!(
        (effective.to_string().as_str(), source),
        ("3.15.2", VersionSource::Interpreter)
    );
    assert_eq!(found.disagreeing_cfg().unwrap().to_string(), "3.15.1");

    // Interpreter cannot run: pyvenv.cfg is the fallback, and says so.
    let found = venv_python(&Stub::default(), &venv).await;
    let (effective, source) = found.effective().unwrap();
    assert_eq!(
        (effective.to_string().as_str(), source),
        ("3.15.1", VersionSource::PyvenvCfg)
    );
    assert_eq!(found.disagreeing_cfg(), None);

    std::fs::remove_file(venv.join("pyvenv.cfg")).unwrap();
    assert_eq!(venv_python(&Stub::default(), &venv).await.effective(), None);
    std::fs::remove_dir_all(venv).unwrap();
}

/// An "old" venv with a marker file, so a test can tell which tree ended up where.
fn old_venv(root: &Path, marker: &str) -> EnvPaths {
    let paths = EnvPaths::for_venv(root.join("venv"));
    std::fs::create_dir_all(paths.venv.join("bin")).unwrap();
    std::fs::write(paths.venv.join("bin/python"), "").unwrap();
    std::fs::write(paths.venv.join("marker"), marker).unwrap();
    paths
}

fn marker(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("marker")).ok()
}

#[test]
fn rebuild_paths_are_siblings_of_the_venv() {
    let paths = EnvPaths::for_venv(PathBuf::from("/h/.kubemetal/venv"));
    assert_eq!(
        paths.staging,
        PathBuf::from("/h/.kubemetal/venv.rebuild-tmp")
    );
    assert_eq!(paths.backup, PathBuf::from("/h/.kubemetal/venv.previous"));
}

#[tokio::test]
async fn rebuild_swaps_in_the_new_venv_and_keeps_one_backup() {
    let root = temp_dir("swap");
    let paths = old_venv(&root, "old");
    std::fs::create_dir_all(&paths.backup).unwrap();
    std::fs::write(paths.backup.join("marker"), "older").unwrap();
    std::fs::create_dir_all(&paths.staging).unwrap(); // leftover of an interrupted build
    std::fs::write(paths.staging.join("stale"), "x").unwrap();
    let (mut stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);
    stub.versions
        .insert(paths.venv.join("bin/python"), "3.9.6 final".into());

    let report = setup_env(&stub, &paths, &discovery, true)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.mlx_lm_version, "0.32.2");
    assert_eq!(report.backup.as_deref(), Some(paths.backup.as_path()));
    assert_eq!(
        report.python.path,
        root.join("python3.15"),
        "the report names the interpreter the build selected"
    );
    assert_eq!(
        marker(&paths.backup).as_deref(),
        Some("old"),
        "the previous backup is replaced by the venv that was just retired"
    );
    assert_eq!(marker(&paths.venv), None, "the new venv is in place");
    assert!(!paths.venv.join("stale").exists() && !paths.staging.exists());
    let pip = std::fs::read_to_string(paths.venv.join("bin/pip")).unwrap();
    assert!(
        pip.starts_with(&format!("#!{}/bin/python\n", paths.venv.display())),
        "{pip}"
    );
    let cfg = std::fs::read_to_string(paths.venv.join("pyvenv.cfg")).unwrap();
    assert!(!cfg.contains("rebuild-tmp"), "{cfg}");
    let calls = stub.calls.lock().unwrap().join("\n");
    assert!(
        calls.contains(&format!("{} -m venv", root.join("python3.15").display())),
        "the venv must be created by the selected interpreter: {calls}"
    );
    assert!(
        calls.contains("-m pip install -U mlx-lm mlx-vlm[train]>=0.8.1"),
        "{calls}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn any_failure_before_the_swap_leaves_the_old_venv_and_backup_untouched() {
    for (case, expected) in [
        ("venv", "ensurepip is not available"),
        ("pip", "No matching distribution found for mlx-lm"),
        ("verify", "No module named 'mlx_lm'"),
    ] {
        let root = temp_dir(case);
        let paths = old_venv(&root, "old");
        std::fs::create_dir_all(&paths.backup).unwrap();
        std::fs::write(paths.backup.join("marker"), "older").unwrap();
        let (mut stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);
        stub.fail_venv = case == "venv";
        stub.fail_pip = case == "pip";
        stub.fail_verify = case == "verify";

        let error = setup_env(&stub, &paths, &discovery, true)
            .await
            .unwrap_err();

        assert!(
            error.contains(expected),
            "{case}: the real error must surface: {error}"
        );
        assert_eq!(marker(&paths.venv).as_deref(), Some("old"), "{case}");
        assert_eq!(marker(&paths.backup).as_deref(), Some("older"), "{case}");
        assert!(!paths.staging.exists(), "{case}: staging is cleaned up");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn a_failure_after_the_swap_moves_the_old_venv_back() {
    let root = temp_dir("postswap");
    let paths = old_venv(&root, "old");
    let (mut stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);
    stub.fail_post_swap = true;

    let error = setup_env(&stub, &paths, &discovery, true)
        .await
        .unwrap_err();

    assert!(
        error.contains("bad interpreter") && error.contains("restored"),
        "{error}"
    );
    assert_eq!(marker(&paths.venv).as_deref(), Some("old"));
    assert!(!paths.staging.exists() && !paths.backup.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn setup_without_a_qualifying_interpreter_creates_nothing() {
    let root = temp_dir("noqual");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let paths = EnvPaths::for_venv(home.join("venv"));
    let (stub, discovery) = interpreters(&root, &[("python3", "3.9.6 final")]);

    let error = setup_env(&stub, &paths, &discovery, false)
        .await
        .unwrap_err();

    assert!(
        error.contains("found Python 3.9.6 at") && error.contains("3.11 or newer"),
        "{error}"
    );
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
    let calls = stub.calls.lock().unwrap();
    assert!(!calls.iter().any(|c| c.contains("-m venv")), "{calls:?}");
    drop(calls);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn first_setup_builds_with_the_selected_interpreter_and_makes_no_backup() {
    let root = temp_dir("first");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let paths = EnvPaths::for_venv(home.join("venv"));
    let (stub, discovery) = interpreters(
        &root,
        &[("python3", "3.9.6 final"), ("python3.13", "3.13.1 final")],
    );

    let report = setup_env(&stub, &paths, &discovery, false)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.backup, None);
    assert!(paths.venv.join("bin/python").is_file() && !paths.backup.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn plain_setup_tops_up_a_supported_venv_but_refuses_one_on_an_old_python() {
    let root = temp_dir("inplace");
    let paths = old_venv(&root, "old");
    let venv_py = paths.venv.join("bin/python");
    let (mut stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);
    stub.versions.insert(venv_py.clone(), "3.13.1 final".into());
    assert_eq!(
        setup_env(&stub, &paths, &discovery, false).await.unwrap(),
        None
    );
    assert_eq!(
        marker(&paths.venv).as_deref(),
        Some("old"),
        "installed in place"
    );
    let install = format!("{} -m pip install", venv_py.display());
    assert!(stub
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.starts_with(&install)));

    stub.versions.insert(venv_py, "3.9.6 final".into());
    stub.calls.lock().unwrap().clear();
    let error = setup_env(&stub, &paths, &discovery, false)
        .await
        .unwrap_err();
    assert!(
        error.contains("Python 3.9.6") && error.contains("Rebuild environment"),
        "{error}"
    );
    assert!(!stub.calls.lock().unwrap().iter().any(|c| c.contains("pip")));
    std::fs::remove_dir_all(root).unwrap();
}

/// Opt-in, real processes, offline: a venv created by a real interpreter in one directory
/// still runs `bin/pip` after relocation to another. pip is the only package (ensurepip),
/// so nothing is downloaded. Uses a temp dir, never `~/.kubemetal`.
#[tokio::test]
#[ignore = "creates a real venv with the host python3 (a few seconds)"]
async fn real_venv_still_runs_pip_after_relocation() {
    let root = temp_dir("realvenv");
    let paths = EnvPaths::for_venv(root.join("venv"));
    let python = crate::services::process::resolve_cli_path("python3").unwrap();
    let staging = paths.staging.to_string_lossy().into_owned();
    let out = SystemRunner
        .run(&python, &["-m", "venv", &staging], VENV_TIMEOUT)
        .await
        .unwrap();
    assert!(out.success, "{}", out.stderr);
    let staged_pip = paths.staging.join("bin/pip");
    let before = std::fs::read_to_string(&staged_pip).unwrap();
    assert!(before.contains("rebuild-tmp"), "{before}");

    let changed = relocate_text_paths(&paths.staging, &paths.staging, &paths.venv).unwrap();
    assert!(
        changed >= 2,
        "pip scripts and pyvenv.cfg embed the path: {changed}"
    );
    assert_eq!(swap_into_place(&paths).unwrap(), None);

    let out = SystemRunner
        .run(&paths.venv.join("bin/pip"), &["--version"], VERIFY_TIMEOUT)
        .await
        .unwrap();
    assert!(out.success, "{}", out.stderr);
    assert!(!out.stdout.contains("rebuild-tmp"), "{}", out.stdout);
    println!("{}", out.stdout.trim());
    std::fs::remove_dir_all(root).unwrap();
}

/// Opt-in, read-only: what this Mac's real interpreters measure as. Prints, and asserts
/// only that the pick (if any) meets the minimum and is stable.
#[tokio::test]
#[ignore = "probes the host's real interpreters (read-only)"]
async fn host_interpreter_probe() {
    let discovery = Discovery::system();
    for candidate in probe_all(&SystemRunner, discover_in(&discovery.dirs), None).await {
        println!("{} -> {:?}", candidate.path.display(), candidate.outcome);
    }
    match select_interpreter().await {
        Ok(selected) => {
            println!(
                "selected {} = {}",
                selected.path.display(),
                selected.version
            );
            assert!(selected.version.meets_minimum() && !selected.version.prerelease);
        }
        Err(reason) => println!("no interpreter: {reason}"),
    }
}

/// Opt-in, real and slow: the whole `setup_env` rebuild (real interpreter scan, real
/// `pip install` of mlx-lm / mlx-vlm, relocation, swap, post-swap verification) in the
/// directory named by `KUBEMETAL_TEST_VENV_ROOT`. Downloads packages unless pip's cache is
/// warm. Refuses to run without the variable, so it can never touch `~/.kubemetal`.
#[tokio::test]
#[ignore = "real pip install into $KUBEMETAL_TEST_VENV_ROOT (minutes, network)"]
async fn real_rebuild_in_a_scratch_directory() {
    let root = PathBuf::from(
        std::env::var_os("KUBEMETAL_TEST_VENV_ROOT").expect("set KUBEMETAL_TEST_VENV_ROOT"),
    );
    assert!(!root.to_string_lossy().contains(".kubemetal"));
    let paths = old_venv(&root, "old");
    let report = setup_env(&SystemRunner, &paths, &Discovery::system(), true)
        .await
        .unwrap()
        .unwrap();
    println!("{report:?}");
    assert_eq!(marker(&paths.backup).as_deref(), Some("old"));
    let found = venv_python(&SystemRunner, &paths.venv).await;
    println!("{found:?}");
    assert!(found.effective().unwrap().0.meets_minimum());
    assert_eq!(found.disagreeing_cfg(), None);
}

/// The state an app kill between the swap's two renames leaves: no `venv`, a usable
/// `venv.previous`, and the staging dir of the cut build.
fn interrupted(root: &Path) -> EnvPaths {
    let paths = old_venv(root, "previous");
    std::fs::rename(&paths.venv, &paths.backup).unwrap();
    std::fs::create_dir_all(paths.staging.join("bin")).unwrap();
    std::fs::write(paths.staging.join("bin/python"), "").unwrap();
    paths
}

#[test]
fn interrupted_swap_needs_a_missing_venv_and_a_usable_real_backup() {
    let root = temp_dir("interrupted-detect");
    let paths = interrupted(&root);
    assert!(interrupted_swap(&paths));

    std::fs::create_dir_all(&paths.venv).unwrap();
    assert!(
        !interrupted_swap(&paths),
        "a venv dir exists (even a broken one)"
    );
    std::fs::remove_dir(&paths.venv).unwrap();

    std::fs::remove_file(paths.backup.join("bin/python")).unwrap();
    assert!(
        !interrupted_swap(&paths),
        "a backup that cannot run is nothing to restore"
    );

    let elsewhere = old_venv(&root.join("elsewhere"), "x");
    std::fs::remove_dir_all(&paths.backup).unwrap();
    std::os::unix::fs::symlink(&elsewhere.venv, &paths.backup).unwrap();
    assert!(!interrupted_swap(&paths), "a symlinked backup is not ours");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn setup_after_an_interrupted_swap_restores_the_backup_and_tops_it_up() {
    let root = temp_dir("interrupted-setup");
    let paths = interrupted(&root);
    let (mut stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);
    stub.versions
        .insert(paths.venv.join("bin/python"), "3.13.1 final".into());

    assert_eq!(
        setup_env(&stub, &paths, &discovery, false).await.unwrap(),
        None,
        "topped up in place, not rebuilt"
    );
    assert_eq!(marker(&paths.venv).as_deref(), Some("previous"));
    assert!(!paths.backup.exists() && !paths.staging.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rebuild_after_an_interrupted_swap_keeps_the_restored_venv_as_the_backup() {
    let root = temp_dir("interrupted-rebuild");
    let paths = interrupted(&root);
    let (stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);

    let report = setup_env(&stub, &paths, &discovery, true)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.backup.as_deref(), Some(paths.backup.as_path()));
    assert_eq!(marker(&paths.backup).as_deref(), Some("previous"));
    assert_eq!(marker(&paths.venv), None, "the new venv is in place");
    assert_eq!(report.python.path, root.join("python3.15"));
    assert_eq!(report.python.version.to_string(), "3.15.2");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_venv_dir_that_cannot_run_never_replaces_a_usable_backup() {
    let root = temp_dir("broken-venv");
    let paths = old_venv(&root, "broken");
    std::fs::remove_file(paths.venv.join("bin/python")).unwrap();
    std::fs::create_dir_all(paths.backup.join("bin")).unwrap();
    std::fs::write(paths.backup.join("bin/python"), "").unwrap();
    std::fs::write(paths.backup.join("marker"), "good").unwrap();
    let (stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);

    let report = setup_env(&stub, &paths, &discovery, true)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.backup, None, "nothing usable was retired");
    assert_eq!(marker(&paths.backup).as_deref(), Some("good"));
    assert!(is_usable_venv(&paths.venv) && marker(&paths.venv).is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_failed_swap_over_a_broken_venv_leaves_the_backup_recoverable() {
    let root = temp_dir("broken-venv-undo");
    let paths = old_venv(&root, "broken");
    std::fs::remove_file(paths.venv.join("bin/python")).unwrap();
    std::fs::create_dir_all(paths.backup.join("bin")).unwrap();
    std::fs::write(paths.backup.join("bin/python"), "").unwrap();
    std::fs::write(paths.backup.join("marker"), "good").unwrap();
    let (mut stub, discovery) = interpreters(&root, &[("python3.15", "3.15.2 final")]);
    stub.fail_post_swap = true;

    let error = setup_env(&stub, &paths, &discovery, true)
        .await
        .unwrap_err();

    assert!(
        error.contains("failed verification after the swap"),
        "{error}"
    );
    assert_eq!(marker(&paths.backup).as_deref(), Some("good"));
    assert!(interrupted_swap(&paths), "the next setup can restore it");
    std::fs::remove_dir_all(root).unwrap();
}
