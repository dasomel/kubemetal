//! D60: which Python builds the MLX venv, and how an existing venv is replaced.
//!
//! The app used to ask for `python3` by name. On a Mac whose Homebrew only links versioned
//! interpreters that resolved to the Command Line Tools Python 3.9.6, and pip on 3.9 silently
//! caps mlx-lm at 0.29.1 (measured 2026-11-29). So the interpreter is now chosen by its
//! *measured* version: every `python3` / `python3.<N>` in the CLI search paths is run, and the
//! highest stable release at or above [`MIN_PYTHON`] wins. A filename is never trusted.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use crate::services::process::{external_command_at, search_paths};

/// Minimum Python for the MLX venv. Reason: mlx-lm declares `requires_python >=3.11`
/// (measured on 0.32.2, 2026-11-29); below it pip resolves to an old mlx-lm without error.
pub const MIN_PYTHON: (u32, u32) = (3, 11);

/// Escape hatch (D60): absolute path of the interpreter to use instead of the scan. It is
/// still probed and still has to meet [`MIN_PYTHON`]; a bad value is an error, never a fallback.
pub const PYTHON_OVERRIDE_ENV: &str = "KUBEMETAL_PYTHON";

/// Same list `setup_mlx_env` has always installed (D15/D29). mlx-vlm has a lower bound:
/// VLM fine-tuning calls `mlx_vlm.train --progress-file`, measured on 0.8.1 (D29 amendment
/// 2026-11-30); older releases ship only `mlx_vlm.lora`, so pip must not settle on one.
pub const PACKAGES: [&str; 2] = ["mlx-lm", "mlx-vlm[train]>=0.8.1"];

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const VENV_TIMEOUT: Duration = Duration::from_secs(180);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(180);
/// pip downloads several GB on a cold cache; this only bounds a hung install.
const PIP_TIMEOUT: Duration = Duration::from_secs(60 * 60);

const VERSION_PROBE: &str =
    "import sys; v = sys.version_info; print('%d.%d.%d %s' % (v[0], v[1], v[2], v[3]))";
const VERIFY_SNIPPET: &str =
    "import mlx_lm\nimport importlib.metadata as m\nprint('mlx-lm=' + m.version('mlx-lm'))";

pub fn min_python_label() -> String {
    format!("{}.{}", MIN_PYTHON.0, MIN_PYTHON.1)
}

fn install_hint() -> String {
    format!(
        "MLX needs Python {} or newer — install one, e.g. `brew install python@3.13`",
        min_python_label()
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// `sys.version_info.releaselevel != "final"` (alpha/beta/candidate).
    pub prerelease: bool,
}

impl PyVersion {
    pub fn meets_minimum(&self) -> bool {
        (self.major, self.minor) >= MIN_PYTHON
    }

    fn key(&self) -> (u32, u32, u32) {
        (self.major, self.minor, self.patch)
    }
}

impl std::fmt::Display for PyVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parses the [`VERSION_PROBE`] output, e.g. `3.15.2 final`.
pub fn parse_probe_output(stdout: &str) -> Option<PyVersion> {
    let mut words = stdout.split_whitespace();
    let mut numbers = words.next()?.split('.');
    let level = words.next()?;
    let version = PyVersion {
        major: numbers.next()?.parse().ok()?,
        minor: numbers.next()?.parse().ok()?,
        patch: numbers.next()?.parse().ok()?,
        prerelease: level != "final",
    };
    (numbers.next().is_none() && words.next().is_none()).then_some(version)
}

/// `pyvenv.cfg` records the creating interpreter as `version = 3.11.18` (stdlib venv) or
/// `version_info = 3.9.6.final.0` (virtualenv). Only a fallback: the venv's own interpreter
/// is the authority, because a Homebrew patch upgrade changes it without touching this file.
pub fn parse_pyvenv_cfg_version(text: &str) -> Option<PyVersion> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        matches!(key.trim(), "version" | "version_info")
            .then(|| parse_loose_version(value.trim()))
            .flatten()
    })
}

fn parse_loose_version(value: &str) -> Option<PyVersion> {
    let mut parts = value.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch_text = parts.next().unwrap_or("0");
    let digits = patch_text
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count()
        .max(usize::from(patch_text.is_empty()));
    let patch = patch_text.get(..digits)?.parse().ok()?;
    let level = parts.next();
    Some(PyVersion {
        major,
        minor,
        patch,
        prerelease: digits < patch_text.len() || level.is_some_and(|l| l != "final"),
    })
}

/// Exactly `python3` or `python3.<digits>` — not `python3.13-config`, not `python3.13t`.
fn is_python_name(name: &str) -> bool {
    name == "python3"
        || name
            .strip_prefix("python3.")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Interpreter files in `dirs`, in directory order. Two names resolving to the same file
/// (Homebrew links `python3` and `python3.15` to one binary) are probed once.
pub fn discover_in(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_python_name(name))
            .collect();
        // Versioned names first: when `python3` and `python3.15` are one binary, the venv is
        // created through the name that cannot later be relinked to another minor.
        names.sort_by_key(|name| (name == "python3", name.clone()));
        for name in names {
            let path = dir.join(name);
            if !path.is_file() {
                continue;
            }
            let identity = path.canonicalize().unwrap_or_else(|_| path.clone());
            if seen.insert(identity) {
                found.push(path);
            }
        }
    }
    found
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    /// Measured version, or why it could not be measured.
    pub outcome: Result<PyVersion, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub path: PathBuf,
    pub version: PyVersion,
}

/// Highest **stable** version at or above the minimum; the first candidate wins a tie.
///
/// A pre-release (e.g. 3.16.0a1) is never picked automatically: MLX publishes wheels per
/// CPython ABI and an alpha usually has none, so pip would fail or try a source build.
/// [`PYTHON_OVERRIDE_ENV`] is the way to use one deliberately.
pub fn select(candidates: &[Candidate]) -> Result<Selected, String> {
    let mut best: Option<Selected> = None;
    for candidate in candidates {
        let Ok(version) = &candidate.outcome else {
            continue;
        };
        if !version.meets_minimum() || version.prerelease {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|b| version.key() > b.version.key())
        {
            best = Some(Selected {
                path: candidate.path.clone(),
                version: version.clone(),
            });
        }
    }
    best.ok_or_else(|| describe_no_interpreter(candidates))
}

fn describe_no_interpreter(candidates: &[Candidate]) -> String {
    if candidates.is_empty() {
        return format!(
            "no python3 interpreter found in {}; {}",
            search_paths().join(", "),
            install_hint()
        );
    }
    let found: Vec<String> = candidates
        .iter()
        .map(|c| match &c.outcome {
            Ok(v) if v.prerelease && v.meets_minimum() => {
                format!("Python {v} (pre-release, not used) at {}", c.path.display())
            }
            Ok(v) => format!("Python {v} at {}", c.path.display()),
            Err(reason) => format!("{} (version unknown: {reason})", c.path.display()),
        })
        .collect();
    format!("found {}; {}", found.join(", "), install_hint())
}

pub struct RunOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Process boundary, so the selection and the rebuild are testable with a stub and temp dirs.
pub trait CommandRunner: Sync {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> impl Future<Output = Result<RunOutput, String>> + Send;
}

/// Real processes: augmented PATH (D5), bounded by `timeout`, killed when it elapses.
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    async fn run(
        &self,
        program: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> Result<RunOutput, String> {
        let mut command = external_command_at(program, None);
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(timeout, command.output()).await {
            Err(_) => Err(format!(
                "{} timed out after {}s",
                program.display(),
                timeout.as_secs()
            )),
            Ok(Err(e)) => Err(format!("failed to run {}: {e}", program.display())),
            Ok(Ok(out)) => Ok(RunOutput {
                success: out.status.success(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }),
        }
    }
}

fn tail(text: &str) -> String {
    let trimmed = text.trim();
    let start = trimmed
        .char_indices()
        .rev()
        .nth(3999)
        .map_or(0, |(index, _)| index);
    trimmed[start..].to_string()
}

async fn probe_one<R: CommandRunner>(runner: &R, path: &Path) -> Result<PyVersion, String> {
    // -I: ignore PYTHON* variables and the user site, so the probe measures the interpreter.
    let out = runner
        .run(path, &["-I", "-c", VERSION_PROBE], PROBE_TIMEOUT)
        .await?;
    if !out.success {
        return Err(format!("probe failed: {}", tail(&out.stderr)));
    }
    parse_probe_output(&out.stdout)
        .ok_or_else(|| format!("unexpected version output {:?}", out.stdout.trim()))
}

/// `/usr/bin/python3` is a shim; without developer tools, running it opens the macOS
/// "install Command Line Tools" dialog. `check_mlx_env` runs on every status poll, so the
/// shim is only probed when a toolchain that backs it exists. Not verified on a Mac without
/// the tools (the measuring machine has them).
fn inactive_developer_shim(path: &Path) -> bool {
    path.starts_with("/usr/bin")
        && ![
            "/Library/Developer/CommandLineTools/usr/bin/python3",
            "/Applications/Xcode.app/Contents/Developer/usr/bin/python3",
        ]
        .iter()
        .any(|backing| Path::new(backing).is_file())
}

type ProbeCache = Mutex<HashMap<(PathBuf, Option<SystemTime>), PyVersion>>;

/// Successful probes, keyed by the resolved binary and its mtime. An interpreter's version
/// cannot change without that file changing (a Homebrew upgrade moves the Cellar path), so
/// this is not a TTL guess. Failures are never cached.
static PROBE_CACHE: LazyLock<ProbeCache> = LazyLock::new(Default::default);

fn cache_key(path: &Path) -> (PathBuf, Option<SystemTime>) {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let modified = std::fs::metadata(&resolved).and_then(|m| m.modified()).ok();
    (resolved, modified)
}

async fn probe_all<R: CommandRunner>(
    runner: &R,
    paths: Vec<PathBuf>,
    cache: Option<&ProbeCache>,
) -> Vec<Candidate> {
    let mut candidates = Vec::with_capacity(paths.len());
    for path in paths {
        let key = cache.map(|_| cache_key(&path));
        let cached = cache
            .zip(key.as_ref())
            .and_then(|(cache, key)| cache.lock().ok()?.get(key).cloned());
        let outcome = match cached {
            Some(version) => Ok(version),
            None => {
                let outcome = probe_one(runner, &path).await;
                if let (Some(cache), Some(key), Ok(version)) = (cache, key, &outcome) {
                    if let Ok(mut guard) = cache.lock() {
                        guard.insert(key, version.clone());
                    }
                }
                outcome
            }
        };
        candidates.push(Candidate { path, outcome });
    }
    candidates
}

/// Where interpreters come from. `system()` is the app's real configuration.
pub struct Discovery {
    pub override_path: Option<PathBuf>,
    pub dirs: Vec<PathBuf>,
}

impl Discovery {
    pub fn system() -> Self {
        Self {
            override_path: std::env::var_os(PYTHON_OVERRIDE_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            dirs: search_paths().iter().map(PathBuf::from).collect(),
        }
    }
}

async fn select_inner<R: CommandRunner>(
    runner: &R,
    discovery: &Discovery,
    cache: Option<&ProbeCache>,
    skip_shims: bool,
) -> Result<Selected, String> {
    if let Some(path) = &discovery.override_path {
        if !path.is_absolute() || !path.is_file() {
            return Err(format!(
                "{PYTHON_OVERRIDE_ENV}={} is not an absolute path to an interpreter",
                path.display()
            ));
        }
        let version = probe_one(runner, path)
            .await
            .map_err(|e| format!("{PYTHON_OVERRIDE_ENV}={}: {e}", path.display()))?;
        if !version.meets_minimum() {
            return Err(format!(
                "{PYTHON_OVERRIDE_ENV}={} is Python {version}; {}",
                path.display(),
                install_hint()
            ));
        }
        return Ok(Selected {
            path: path.clone(),
            version,
        });
    }

    let dirs = discovery.dirs.clone();
    let paths = tokio::task::spawn_blocking(move || discover_in(&dirs))
        .await
        .map_err(|e| format!("interpreter discovery failed: {e}"))?;
    let (shims, runnable): (Vec<_>, Vec<_>) = paths
        .into_iter()
        .partition(|path| skip_shims && inactive_developer_shim(path));
    let mut candidates = probe_all(runner, runnable, cache).await;
    candidates.extend(shims.into_iter().map(|path| Candidate {
        path,
        outcome: Err(
            "not run — macOS developer-tools shim with no Command Line Tools installed".into(),
        ),
    }));
    select(&candidates)
}

/// Uncached, shims included — the form the tests drive with a stub.
#[cfg(test)]
pub async fn select_with<R: CommandRunner>(
    runner: &R,
    discovery: &Discovery,
) -> Result<Selected, String> {
    select_inner(runner, discovery, None, false).await
}

/// The interpreter `setup_mlx_env` would build with right now, or why there is none.
pub async fn select_interpreter() -> Result<Selected, String> {
    select_inner(
        &SystemRunner,
        &Discovery::system(),
        Some(&PROBE_CACHE),
        true,
    )
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSource {
    Interpreter,
    PyvenvCfg,
}

impl VersionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            VersionSource::Interpreter => "interpreter",
            VersionSource::PyvenvCfg => "pyvenv.cfg",
        }
    }
}

/// What is known about a venv's Python. `interpreter` is what running it reported;
/// `pyvenv_cfg` is what the config file records. They can differ after an in-place upgrade
/// of the base interpreter — the running interpreter is the truth.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VenvPython {
    pub interpreter: Option<PyVersion>,
    pub pyvenv_cfg: Option<PyVersion>,
}

impl VenvPython {
    pub fn effective(&self) -> Option<(&PyVersion, VersionSource)> {
        self.interpreter
            .as_ref()
            .map(|v| (v, VersionSource::Interpreter))
            .or_else(|| {
                self.pyvenv_cfg
                    .as_ref()
                    .map(|v| (v, VersionSource::PyvenvCfg))
            })
    }

    /// The pyvenv.cfg version, only when both are known and they disagree.
    pub fn disagreeing_cfg(&self) -> Option<&PyVersion> {
        match (&self.interpreter, &self.pyvenv_cfg) {
            (Some(run), Some(cfg)) if run.key() != cfg.key() => Some(cfg),
            _ => None,
        }
    }
}

pub async fn read_pyvenv_cfg_version(venv: &Path) -> Option<PyVersion> {
    let text = tokio::fs::read_to_string(venv.join("pyvenv.cfg"))
        .await
        .ok()?;
    parse_pyvenv_cfg_version(&text)
}

pub async fn venv_python<R: CommandRunner>(runner: &R, venv: &Path) -> VenvPython {
    VenvPython {
        interpreter: probe_one(runner, &venv.join("bin").join("python"))
            .await
            .ok(),
        pyvenv_cfg: read_pyvenv_cfg_version(venv).await,
    }
}

/// How the venv's Python relates to the minimum and to what is installed on this Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PythonState {
    /// Below [`MIN_PYTHON`]: newer models fail on the old mlx-lm pip resolves there.
    TooOld,
    /// Supported, and a newer supported interpreter is installed — a rebuild is optional.
    NewerAvailable,
    Current,
    /// The venv exists but its version could not be measured or read. Never shown as ok.
    Unknown,
}

impl PythonState {
    pub fn as_str(self) -> &'static str {
        match self {
            PythonState::TooOld => "too_old",
            PythonState::NewerAvailable => "newer_available",
            PythonState::Current => "current",
            PythonState::Unknown => "unknown",
        }
    }
}

pub fn python_state(venv: Option<&PyVersion>, selected: Option<&PyVersion>) -> PythonState {
    match (venv, selected) {
        (None, _) => PythonState::Unknown,
        (Some(v), _) if !v.meets_minimum() => PythonState::TooOld,
        (Some(v), Some(s)) if s.key() > v.key() => PythonState::NewerAvailable,
        (Some(_), _) => PythonState::Current,
    }
}

/// `venv` plus the two sibling names a rebuild uses. Siblings, so every move is a rename on
/// one filesystem.
#[derive(Debug, Clone)]
pub struct EnvPaths {
    pub venv: PathBuf,
    pub staging: PathBuf,
    pub backup: PathBuf,
}

impl EnvPaths {
    pub fn for_venv(venv: PathBuf) -> Self {
        let sibling = |suffix: &str| {
            let mut name = venv.file_name().unwrap_or_default().to_os_string();
            name.push(suffix);
            venv.with_file_name(name)
        };
        Self {
            staging: sibling(".rebuild-tmp"),
            backup: sibling(".previous"),
            venv,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildReport {
    pub mlx_lm_version: String,
    /// Where the replaced venv went, when there was one.
    pub backup: Option<PathBuf>,
    /// The interpreter this build selected and ran `-m venv` with. Selection runs again at
    /// build time, so it can differ from the one a status check showed before.
    pub python: Selected,
}

/// A directory whose `bin/python` resolves to a file — the least a venv must have to run.
/// A real directory only: the paths here are app-owned, a symlink is not one of ours.
pub fn is_usable_venv(dir: &Path) -> bool {
    dir.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        && dir.join("bin").join("python").is_file()
}

/// D60 crash safety: a swap is two renames (`venv` → `venv.previous`, staging → `venv`).
/// An app killed between them leaves no `venv` and a usable `venv.previous`. Callers must
/// not ask while a setup/rebuild runs — mid-swap, this state is expected for an instant.
pub fn interrupted_swap(paths: &EnvPaths) -> bool {
    matches!(paths.venv.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        && is_usable_venv(&paths.backup)
}

/// Undoes an interrupted swap by moving `venv.previous` back to `venv` (one rename).
/// Returns whether it did. The staging dir of the cut build is removed afterwards (it may be
/// complete, but nothing proves it; `build_fresh` removes leftovers the same way).
pub fn restore_interrupted_swap(paths: &EnvPaths) -> Result<bool, String> {
    if !interrupted_swap(paths) {
        return Ok(false);
    }
    std::fs::rename(&paths.backup, &paths.venv).map_err(|e| {
        format!(
            "The MLX environment is missing and its backup could not be restored ({} -> {}): {e}",
            paths.backup.display(),
            paths.venv.display()
        )
    })?;
    remove_tree(&paths.staging)?;
    Ok(true)
}

fn remove_tree(path: &Path) -> Result<(), String> {
    let result = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    result.map_err(|e| format!("failed to remove {}: {e}", path.display()))
}

/// A venv is not relocatable: `bin/` scripts carry `#!<venv>/bin/python` and the activate
/// scripts and `pyvenv.cfg` name the directory. Measured on a real mlx-vlm 0.8.1 venv: every
/// text file embedding the venv path is in `bin/` (64 files) or is `pyvenv.cfg`. Rewrites
/// those from `from` to `to`; returns how many files changed.
pub fn relocate_text_paths(root: &Path, from: &Path, to: &Path) -> Result<usize, String> {
    let mut needles = vec![from.to_string_lossy().into_owned()];
    if let Ok(resolved) = from.canonicalize() {
        let resolved = resolved.to_string_lossy().into_owned();
        if !needles.contains(&resolved) {
            needles.push(resolved);
        }
    }
    let to = to.to_string_lossy();
    let mut files = vec![root.join("pyvenv.cfg")];
    let bin = root.join("bin");
    let entries =
        std::fs::read_dir(&bin).map_err(|e| format!("failed to read {}: {e}", bin.display()))?;
    files.extend(entries.flatten().map(|entry| entry.path()));

    let mut changed = 0;
    for file in files {
        let Ok(meta) = file.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue; // interpreter symlinks stay as they are
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue; // not UTF-8 text
        };
        let mut rewritten = text.clone();
        for needle in &needles {
            rewritten = rewritten.replace(needle.as_str(), &to);
        }
        if rewritten != text {
            // Writing in place keeps the mode bits (console scripts stay executable).
            std::fs::write(&file, rewritten)
                .map_err(|e| format!("failed to rewrite {}: {e}", file.display()))?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Moves the old venv to the single backup name (replacing an earlier backup), then the
/// staged one into place. If the second move fails the old venv is moved back.
///
/// An existing `venv` that cannot run (`bin/python` missing) never replaces a usable
/// backup: it is removed instead, and the backup stays what a later undo restores.
fn swap_into_place(paths: &EnvPaths) -> Result<Option<PathBuf>, String> {
    let exists = paths.venv.symlink_metadata().is_ok();
    let keep_backup = exists && !is_usable_venv(&paths.venv) && is_usable_venv(&paths.backup);
    if keep_backup {
        remove_tree(&paths.venv)?;
    }
    let had_old = exists && !keep_backup;
    if had_old {
        remove_tree(&paths.backup)?;
        std::fs::rename(&paths.venv, &paths.backup).map_err(|e| {
            format!(
                "failed to move {} to {}: {e}",
                paths.venv.display(),
                paths.backup.display()
            )
        })?;
    }
    if let Err(e) = std::fs::rename(&paths.staging, &paths.venv) {
        let restore = if had_old {
            match std::fs::rename(&paths.backup, &paths.venv) {
                Ok(()) => " The previous environment was restored.".to_string(),
                Err(r) => format!(
                    " Restoring the previous environment also failed ({r}); it is at {}.",
                    paths.backup.display()
                ),
            }
        } else {
            String::new()
        };
        return Err(format!(
            "failed to move the new environment into place: {e}.{restore}"
        ));
    }
    Ok(had_old.then(|| paths.backup.clone()))
}

fn undo_swap(paths: &EnvPaths, had_old: bool) -> Result<(), String> {
    std::fs::rename(&paths.venv, &paths.staging).map_err(|e| e.to_string())?;
    if had_old {
        std::fs::rename(&paths.backup, &paths.venv).map_err(|e| e.to_string())?;
    }
    remove_tree(&paths.staging)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("filesystem task failed: {e}"))?
}

fn pip_install_args() -> Vec<&'static str> {
    let mut args = vec!["-m", "pip", "install", "-U"];
    args.extend(PACKAGES);
    args
}

async fn pip_install<R: CommandRunner>(runner: &R, python: &Path) -> Result<(), String> {
    // `python -m pip`, not `bin/pip`: it does not depend on the script's shebang.
    let out = runner
        .run(python, &pip_install_args(), PIP_TIMEOUT)
        .await
        .map_err(|e| format!("Failed to run pip install: {e}"))?;
    if !out.success {
        return Err(format!(
            "Failed to install mlx-lm/mlx-vlm: {}",
            tail(&out.stderr)
        ));
    }
    Ok(())
}

async fn verify_mlx_lm<R: CommandRunner>(runner: &R, python: &Path) -> Result<String, String> {
    let out = runner
        .run(python, &["-c", VERIFY_SNIPPET], VERIFY_TIMEOUT)
        .await
        .map_err(|e| format!("Failed to verify mlx-lm: {e}"))?;
    if !out.success {
        return Err(format!("`import mlx_lm` failed: {}", tail(&out.stderr)));
    }
    out.stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("mlx-lm="))
        .map(str::to_string)
        .ok_or_else(|| "mlx-lm verification printed no version".to_string())
}

async fn stage<R: CommandRunner>(
    runner: &R,
    paths: &EnvPaths,
    interpreter: &Path,
) -> Result<String, String> {
    let staging = paths.staging.to_string_lossy().into_owned();
    let out = runner
        .run(interpreter, &["-m", "venv", &staging], VENV_TIMEOUT)
        .await
        .map_err(|e| format!("Failed to run venv creation: {e}"))?;
    if !out.success {
        return Err(format!("venv creation failed: {}", tail(&out.stderr)));
    }
    let python = paths.staging.join("bin").join("python");
    pip_install(runner, &python).await?;
    let version = verify_mlx_lm(runner, &python).await?;
    let (root, from, to) = (
        paths.staging.clone(),
        paths.staging.clone(),
        paths.venv.clone(),
    );
    blocking(move || relocate_text_paths(&root, &from, &to)).await?;
    Ok(version)
}

/// Builds a complete venv next to the real one and only then swaps it in.
///
/// Order: create in `staging` → pip install → `import mlx_lm` → rewrite embedded paths →
/// move old venv to `backup` → move staging to `venv` → run the swapped venv's `pip` and
/// `import mlx_lm` once more. Any failure before the swap leaves the old venv untouched; a
/// failure after it moves the old venv back. The real error is returned either way.
pub async fn build_fresh<R: CommandRunner>(
    runner: &R,
    paths: &EnvPaths,
    selected: &Selected,
) -> Result<BuildReport, String> {
    let interpreter = selected.path.as_path();
    let staging = paths.staging.clone();
    blocking(move || remove_tree(&staging)).await?; // leftover of an interrupted build

    if let Err(error) = stage(runner, paths, interpreter).await {
        let staging = paths.staging.clone();
        let _ = blocking(move || remove_tree(&staging)).await;
        return Err(error);
    }

    let swap_paths = paths.clone();
    let backup = match blocking(move || swap_into_place(&swap_paths)).await {
        Ok(backup) => backup,
        Err(error) => {
            let staging = paths.staging.clone();
            let _ = blocking(move || remove_tree(&staging)).await;
            return Err(error);
        }
    };

    let python = paths.venv.join("bin").join("python");
    let pip = paths.venv.join("bin").join("pip");
    let verified = async {
        let out = runner.run(&pip, &["--version"], VERIFY_TIMEOUT).await?;
        if !out.success {
            return Err(format!("pip does not run: {}", tail(&out.stderr)));
        }
        verify_mlx_lm(runner, &python).await
    }
    .await;
    match verified {
        Ok(mlx_lm_version) => Ok(BuildReport {
            mlx_lm_version,
            backup,
            python: selected.clone(),
        }),
        Err(error) => {
            let undo_paths = paths.clone();
            let had_old = backup.is_some();
            let restored = match blocking(move || undo_swap(&undo_paths, had_old)).await {
                Ok(()) if had_old => "the previous environment was restored".to_string(),
                Ok(()) => "the broken environment was removed".to_string(),
                Err(e) => format!(
                    "restoring failed ({e}); the previous environment is at {}",
                    paths.backup.display()
                ),
            };
            Err(format!(
                "the new environment failed verification after the swap: {error} — {restored}"
            ))
        }
    }
}

/// `setup_mlx_env`. Without `rebuild`, an existing venv is topped up in place, unless its
/// Python is below the minimum — pip there would quietly install an old mlx-lm, which is the
/// defect D60 exists for. With `rebuild`, or with no venv yet, a fresh one is built.
pub async fn setup_env<R: CommandRunner>(
    runner: &R,
    paths: &EnvPaths,
    discovery: &Discovery,
    rebuild: bool,
) -> Result<Option<BuildReport>, String> {
    // An earlier swap was cut between its two renames: put the backup back first, so a
    // top-up works on it and a rebuild keeps it as the backup again (never discards it).
    let repair = paths.clone();
    blocking(move || restore_interrupted_swap(&repair)).await?;
    let python = paths.venv.join("bin").join("python");
    if !rebuild && python.is_file() {
        let found = venv_python(runner, &paths.venv).await;
        if let Some((version, _)) = found.effective() {
            if !version.meets_minimum() {
                return Err(format!(
                    "The existing MLX environment runs on Python {version}; MLX needs Python {} \
                     or newer. Use \"Rebuild environment\" to replace it.",
                    min_python_label()
                ));
            }
        }
        pip_install(runner, &python).await?;
        return Ok(None);
    }
    // Measured again, uncached: a cached probe is fine for a status card, not for the
    // decision that creates a venv.
    let selected = select_inner(runner, discovery, None, true).await?;
    build_fresh(runner, paths, &selected).await.map(Some)
}

#[cfg(test)]
mod tests;
