//! D55: fine-tune dataset precheck and the fixed sample smoke dataset.
//!
//! One rule decides whether a data directory can be trained on; both the read-only
//! `inspect_training_dataset` IPC and `run_mlx_finetune` go through it, so the card's
//! inline status and the Start error can never disagree. Every function here takes the
//! home directory explicitly so tests run against temp dirs, never the real HOME.
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::services::home_path::expand_home_path;

/// Sample content lives in the repo once and is compiled in (single source of truth).
pub(crate) const SAMPLE_TRAIN_JSONL: &str =
    include_str!("../../../scripts/data/sample-smoke-dataset/train.jsonl");
pub(crate) const SAMPLE_VALID_JSONL: &str =
    include_str!("../../../scripts/data/sample-smoke-dataset/valid.jsonl");
pub(crate) const SAMPLE_README: &str =
    include_str!("../../../scripts/data/sample-smoke-dataset/README.txt");

/// The only place `create_sample_training_dataset` writes, relative to HOME. The UI's
/// default data path (`~/.kubemetal/datasets/smoke`) names the same directory.
pub(crate) const SAMPLE_DATASET_RELATIVE: &str = ".kubemetal/datasets/smoke";

const TRAIN_FILE: &str = "train.jsonl";
const VALID_FILE: &str = "valid.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(specta::Type))]
pub enum DatasetState {
    Ok,
    NotFound,
    NotDirectory,
    MissingFiles,
    NotAllowed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct TrainingDatasetInspection {
    pub state: DatasetState,
    /// Canonical path, only when it resolved under HOME.
    pub resolved_path: Option<String>,
    /// Required files absent from the directory (only for `missing_files`).
    pub missing_files: Vec<String>,
}

/// mlx_lm.lora `--data` needs train.jsonl and valid.jsonl; mlx_vlm.train `--data`
/// (mlx-vlm 0.8.1) needs train.jsonl only and uses valid.jsonl/validation.jsonl when present
/// (measured 2026-11-30, finetune_wrapper.py).
pub(crate) fn required_dataset_files(requires_valid: bool) -> &'static [&'static str] {
    if requires_valid {
        &[TRAIN_FILE, VALID_FILE]
    } else {
        &[TRAIN_FILE]
    }
}

fn canonical_home(home: &Path) -> Result<PathBuf, String> {
    home.canonicalize()
        .map_err(|e| format!("Failed to resolve HOME path: {e}"))
}

/// Canonical form of the deepest ancestor of `path` that exists. Used to judge HOME
/// containment for a path that does not exist yet, so a missing path outside HOME is
/// reported as not allowed instead of revealing whether it exists, and so nothing is
/// created outside HOME before the containment check runs.
fn existing_ancestor_canonical(path: &Path) -> Result<PathBuf, String> {
    for ancestor in path.ancestors() {
        let candidate = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match candidate.canonicalize() {
            Ok(p) => return Ok(p),
            Err(e) if is_missing(&e) => continue,
            Err(e) => return Err(format!("Could not resolve {}: {e}", candidate.display())),
        }
    }
    Err(format!(
        "Could not resolve any parent of {}",
        path.display()
    ))
}

fn is_missing(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR)
}

/// Same home-subpath rule as `validate_home_subpath` (tilde expansion, canonicalize,
/// must stay under HOME), but absence is a state, not an error. `Err` means the check
/// itself could not be made (HOME unresolvable, permission denied, ...).
pub(crate) fn inspect_dataset_in(
    home: &Path,
    data_path: &str,
    requires_valid: bool,
) -> Result<TrainingDatasetInspection, String> {
    let home = canonical_home(home)?;
    let state_only = |state| TrainingDatasetInspection {
        state,
        resolved_path: None,
        missing_files: Vec::new(),
    };
    let expanded = expand_home_path(Path::new(data_path.trim()), &home);
    let canonical = match expanded.canonicalize() {
        Ok(p) => p,
        Err(e) if is_missing(&e) => {
            let ancestor = existing_ancestor_canonical(&expanded)?;
            let state = if ancestor.starts_with(&home) {
                DatasetState::NotFound
            } else {
                DatasetState::NotAllowed
            };
            return Ok(state_only(state));
        }
        Err(e) => return Err(format!("Could not inspect {data_path}: {e}")),
    };
    if !canonical.starts_with(&home) {
        return Ok(state_only(DatasetState::NotAllowed));
    }
    let resolved_path = Some(canonical.to_string_lossy().into_owned());
    let metadata =
        std::fs::metadata(&canonical).map_err(|e| format!("Could not inspect {data_path}: {e}"))?;
    if !metadata.is_dir() {
        return Ok(TrainingDatasetInspection {
            state: DatasetState::NotDirectory,
            resolved_path,
            missing_files: Vec::new(),
        });
    }
    let mut missing_files = Vec::new();
    for name in required_dataset_files(requires_valid) {
        match std::fs::metadata(canonical.join(name)) {
            Ok(m) if m.is_file() => {}
            Ok(_) => missing_files.push((*name).to_string()),
            Err(e) if is_missing(&e) => missing_files.push((*name).to_string()),
            Err(e) => return Err(format!("Could not inspect {data_path}/{name}: {e}")),
        }
    }
    let state = if missing_files.is_empty() {
        DatasetState::Ok
    } else {
        DatasetState::MissingFiles
    };
    Ok(TrainingDatasetInspection {
        state,
        resolved_path,
        missing_files,
    })
}

/// The gate `run_mlx_finetune` uses: canonical path on `ok`, otherwise the same
/// guidance the card shows (instead of a raw `os error 2`).
pub(crate) fn require_dataset_in(
    home: &Path,
    data_path: &str,
    requires_valid: bool,
) -> Result<PathBuf, String> {
    let inspection = inspect_dataset_in(home, data_path, requires_valid)?;
    let needed = required_dataset_files(requires_valid).join(" and ");
    match inspection.state {
        DatasetState::Ok => inspection
            .resolved_path
            .map(PathBuf::from)
            .ok_or_else(|| format!("Could not resolve training dataset path: {data_path}")),
        DatasetState::NotFound => Err(format!(
            "Training dataset not found: {data_path}. Create a directory containing {needed}, \
             or use \"Create sample dataset\" in MLX Studio for ~/{SAMPLE_DATASET_RELATIVE}."
        )),
        DatasetState::NotDirectory => Err(format!(
            "Training dataset path is not a directory: {data_path}. It must be a directory containing {needed}."
        )),
        DatasetState::MissingFiles => Err(format!(
            "Training dataset {data_path} is missing required file(s): {}.",
            inspection.missing_files.join(", ")
        )),
        DatasetState::NotAllowed => Err(format!(
            "Path not allowed (only paths under the home directory are allowed): {data_path}"
        )),
    }
}

/// Writes the sample into `<home>/.kubemetal/datasets/smoke` and returns that path.
/// Refuses (never overwrites or merges) when the target exists as anything other than
/// an empty directory. Files are staged in a sibling temp dir and moved in with one
/// `rename`, so a failure leaves no half-written dataset at the target.
pub(crate) fn create_sample_dataset_in(home: &Path) -> Result<PathBuf, String> {
    let home = canonical_home(home)?;
    let target = home.join(SAMPLE_DATASET_RELATIVE);
    let shown = target.display().to_string();
    let refuse = |why: &str| format!("Refusing to create the sample dataset: {shown} {why}");
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() => return Err(refuse("already exists as a symlink.")),
        Ok(m) if !m.is_dir() => {
            return Err(refuse("already exists and is not a directory."));
        }
        Ok(_) => {
            let mut entries = std::fs::read_dir(&target)
                .map_err(|e| format!("Could not read existing {shown}: {e}"))?;
            if entries.next().is_some() {
                return Err(refuse(
                    "already exists and is not empty. Nothing was overwritten.",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Could not inspect {shown}: {e}")),
    }

    let parent = target
        .parent()
        .ok_or_else(|| format!("Invalid sample dataset path: {shown}"))?;
    // Check containment on what already exists before creating anything, so a
    // ~/.kubemetal symlink pointing outside HOME never gets an empty datasets/ there.
    if !existing_ancestor_canonical(parent)?.starts_with(&home) {
        return Err(format!(
            "Refusing to create the sample dataset: {} resolves outside the home directory.",
            parent.display()
        ));
    }
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    let canonical_parent = parent
        .canonicalize()
        .map_err(|e| format!("Failed to resolve {}: {e}", parent.display()))?;
    if !canonical_parent.starts_with(&home) {
        return Err(format!(
            "Refusing to create the sample dataset: {} resolves outside the home directory.",
            parent.display()
        ));
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging = canonical_parent.join(format!(".smoke-staging-{}-{nanos}", std::process::id()));
    std::fs::create_dir(&staging)
        .map_err(|e| format!("Failed to create staging dir {}: {e}", staging.display()))?;
    let result = write_sample_files(&staging).and_then(|()| {
        // rename(2) replaces only an empty directory; a target that gained content
        // since the check fails with ENOTEMPTY instead of being overwritten.
        std::fs::rename(&staging, canonical_parent.join("smoke"))
            .map_err(|e| format!("Failed to move the sample dataset into {shown}: {e}"))
    });
    if let Err(e) = result {
        let cleanup = std::fs::remove_dir_all(&staging)
            .err()
            .map(|c| format!(" (staging dir {} was not removed: {c})", staging.display()))
            .unwrap_or_default();
        return Err(format!("{e}{cleanup}"));
    }
    Ok(canonical_parent.join("smoke"))
}

fn write_sample_files(dir: &Path) -> Result<(), String> {
    for (name, content) in [
        (TRAIN_FILE, SAMPLE_TRAIN_JSONL),
        (VALID_FILE, SAMPLE_VALID_JSONL),
        ("README.txt", SAMPLE_README),
    ] {
        let path = dir.join(name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("Failed to create {}: {e}", path.display()))?;
        file.write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempHome(PathBuf);
    impl TempHome {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "kubemetal-dataset-test-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dataset(home: &TempHome, files: &[&str]) -> PathBuf {
        let dir = home.path().join("data");
        std::fs::create_dir_all(&dir).unwrap();
        for f in files {
            std::fs::write(dir.join(f), "{\"text\": \"x\"}\n").unwrap();
        }
        dir
    }

    #[test]
    fn missing_directory_is_not_found() {
        let home = TempHome::new("nf");
        let r = inspect_dataset_in(home.path(), "~/.kubemetal/datasets/smoke", true).unwrap();
        assert_eq!(r.state, DatasetState::NotFound);
        assert_eq!(r.resolved_path, None);
        let err = require_dataset_in(home.path(), "~/.kubemetal/datasets/smoke", true).unwrap_err();
        assert!(err.contains("Training dataset not found"), "{err}");
        assert!(err.contains("train.jsonl and valid.jsonl"), "{err}");
        assert!(!err.contains("os error"), "{err}");
    }

    #[test]
    fn file_path_is_not_directory() {
        let home = TempHome::new("nd");
        std::fs::write(home.path().join("file.jsonl"), "").unwrap();
        let r = inspect_dataset_in(home.path(), "~/file.jsonl", true).unwrap();
        assert_eq!(r.state, DatasetState::NotDirectory);
        // A path below a regular file (ENOTDIR) is absent, not a probe failure.
        let r = inspect_dataset_in(home.path(), "~/file.jsonl/sub", true).unwrap();
        assert_eq!(r.state, DatasetState::NotFound);
    }

    #[test]
    fn missing_train_and_valid_are_listed() {
        let home = TempHome::new("mf");
        dataset(&home, &[]);
        let r = inspect_dataset_in(home.path(), "~/data", true).unwrap();
        assert_eq!(r.state, DatasetState::MissingFiles);
        assert_eq!(r.missing_files, vec!["train.jsonl", "valid.jsonl"]);
        let err = require_dataset_in(home.path(), "~/data", true).unwrap_err();
        assert!(
            err.contains("missing required file(s): train.jsonl, valid.jsonl"),
            "{err}"
        );
    }

    #[test]
    fn text_runtime_needs_valid_too() {
        let home = TempHome::new("mv");
        dataset(&home, &["train.jsonl"]);
        let r = inspect_dataset_in(home.path(), "~/data", true).unwrap();
        assert_eq!(r.state, DatasetState::MissingFiles);
        assert_eq!(r.missing_files, vec!["valid.jsonl"]);
    }

    #[test]
    fn vision_runtime_needs_only_train() {
        let home = TempHome::new("vl");
        dataset(&home, &["train.jsonl"]);
        let r = inspect_dataset_in(home.path(), "~/data", false).unwrap();
        assert_eq!(r.state, DatasetState::Ok);
        dataset(&home, &[]);
        std::fs::remove_file(home.path().join("data/train.jsonl")).unwrap();
        let r = inspect_dataset_in(home.path(), "~/data", false).unwrap();
        assert_eq!(r.missing_files, vec!["train.jsonl"]);
    }

    #[test]
    fn complete_directory_is_ok_with_canonical_path() {
        let home = TempHome::new("ok");
        let dir = dataset(&home, &["train.jsonl", "valid.jsonl"]);
        let r = inspect_dataset_in(home.path(), "~/data", true).unwrap();
        assert_eq!(r.state, DatasetState::Ok);
        let canonical = dir.canonicalize().unwrap();
        assert_eq!(r.resolved_path.as_deref(), canonical.to_str());
        assert_eq!(
            require_dataset_in(home.path(), "~/data", true).unwrap(),
            canonical
        );
        // An absolute path inside HOME is accepted the same way.
        let abs = dir.to_string_lossy().into_owned();
        assert_eq!(
            inspect_dataset_in(home.path(), &abs, true).unwrap().state,
            DatasetState::Ok
        );
    }

    #[test]
    fn directory_named_like_a_required_file_does_not_count() {
        let home = TempHome::new("dirfile");
        let dir = dataset(&home, &["valid.jsonl"]);
        std::fs::create_dir(dir.join("train.jsonl")).unwrap();
        let r = inspect_dataset_in(home.path(), "~/data", true).unwrap();
        assert_eq!(r.missing_files, vec!["train.jsonl"]);
    }

    #[test]
    fn outside_home_is_not_allowed() {
        let home = TempHome::new("na");
        let outside = TempHome::new("na-outside");
        std::fs::write(outside.path().join("train.jsonl"), "").unwrap();
        std::fs::write(outside.path().join("valid.jsonl"), "").unwrap();
        let p = outside.path().to_string_lossy().into_owned();
        let r = inspect_dataset_in(home.path(), &p, true).unwrap();
        assert_eq!(r.state, DatasetState::NotAllowed);
        assert_eq!(r.resolved_path, None);
        // `..` escaping HOME is normalized before the check.
        let r = inspect_dataset_in(home.path(), "~/..", true).unwrap();
        assert_eq!(r.state, DatasetState::NotAllowed);
        // A symlink under HOME pointing outside is judged by its target.
        std::os::unix::fs::symlink(outside.path(), home.path().join("link")).unwrap();
        let r = inspect_dataset_in(home.path(), "~/link", true).unwrap();
        assert_eq!(r.state, DatasetState::NotAllowed);
        let err = require_dataset_in(home.path(), &p, true).unwrap_err();
        assert!(err.starts_with("Path not allowed"), "{err}");
    }

    #[test]
    fn missing_path_outside_home_is_not_allowed_rather_than_not_found() {
        let home = TempHome::new("na-missing");
        let outside = TempHome::new("na-missing-outside");
        let absent = outside.path().join("absent").to_string_lossy().into_owned();
        let r = inspect_dataset_in(home.path(), &absent, true).unwrap();
        assert_eq!(r.state, DatasetState::NotAllowed);
        let r = inspect_dataset_in(home.path(), "~/../definitely-absent", true).unwrap();
        assert_eq!(r.state, DatasetState::NotAllowed);
        // Through a symlink that leaves HOME, a missing child is still outside.
        std::os::unix::fs::symlink(outside.path(), home.path().join("out")).unwrap();
        let r = inspect_dataset_in(home.path(), "~/out/absent", true).unwrap();
        assert_eq!(r.state, DatasetState::NotAllowed);
        // A missing path inside HOME stays not_found.
        let r = inspect_dataset_in(home.path(), "~/absent/deeper", true).unwrap();
        assert_eq!(r.state, DatasetState::NotFound);
    }

    #[test]
    fn create_refuses_a_kubemetal_symlink_outside_home_without_creating_anything_there() {
        let home = TempHome::new("create-out");
        let outside = TempHome::new("create-out-target");
        std::os::unix::fs::symlink(outside.path(), home.path().join(".kubemetal")).unwrap();
        let err = create_sample_dataset_in(home.path()).unwrap_err();
        assert!(err.contains("outside the home directory"), "{err}");
        assert!(
            !outside.path().join("datasets").exists(),
            "datasets/ was created outside HOME before the refusal"
        );
    }

    #[test]
    fn create_writes_sample_files_that_pass_inspection() {
        let home = TempHome::new("create");
        let created = create_sample_dataset_in(home.path()).unwrap();
        let expected = home
            .path()
            .canonicalize()
            .unwrap()
            .join(SAMPLE_DATASET_RELATIVE);
        assert_eq!(created, expected);
        assert_eq!(
            std::fs::read_to_string(created.join("train.jsonl")).unwrap(),
            SAMPLE_TRAIN_JSONL
        );
        assert_eq!(
            std::fs::read_to_string(created.join("valid.jsonl")).unwrap(),
            SAMPLE_VALID_JSONL
        );
        assert!(std::fs::read_to_string(created.join("README.txt"))
            .unwrap()
            .contains("not real training data"));
        let r = inspect_dataset_in(home.path(), "~/.kubemetal/datasets/smoke", true).unwrap();
        assert_eq!(r.state, DatasetState::Ok);
        // No staging leftovers next to the dataset.
        let siblings: Vec<_> = std::fs::read_dir(created.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(siblings, vec![std::ffi::OsString::from("smoke")]);
    }

    #[test]
    fn create_fills_an_existing_empty_directory() {
        let home = TempHome::new("empty");
        std::fs::create_dir_all(home.path().join(SAMPLE_DATASET_RELATIVE)).unwrap();
        let created = create_sample_dataset_in(home.path()).unwrap();
        assert!(created.join("train.jsonl").is_file());
    }

    #[test]
    fn create_refuses_non_empty_directory_without_touching_it() {
        let home = TempHome::new("nonempty");
        let target = home.path().join(SAMPLE_DATASET_RELATIVE);
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("train.jsonl"), "mine\n").unwrap();
        let err = create_sample_dataset_in(home.path()).unwrap_err();
        assert!(err.contains("already exists and is not empty"), "{err}");
        assert!(err.contains(".kubemetal/datasets/smoke"), "{err}");
        assert_eq!(
            std::fs::read_to_string(target.join("train.jsonl")).unwrap(),
            "mine\n"
        );
        assert!(!target.join("valid.jsonl").exists());
    }

    #[test]
    fn create_refuses_file_or_symlink_at_target() {
        let home = TempHome::new("filetarget");
        let target = home.path().join(SAMPLE_DATASET_RELATIVE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "").unwrap();
        assert!(create_sample_dataset_in(home.path())
            .unwrap_err()
            .contains("not a directory"));
        std::fs::remove_file(&target).unwrap();
        let elsewhere = TempHome::new("filetarget-out");
        std::os::unix::fs::symlink(elsewhere.path(), &target).unwrap();
        assert!(create_sample_dataset_in(home.path())
            .unwrap_err()
            .contains("symlink"));
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[test]
    fn sample_lines_are_json_with_non_empty_text() {
        for (name, content, min) in [
            ("train", SAMPLE_TRAIN_JSONL, 4),
            ("valid", SAMPLE_VALID_JSONL, 1),
        ] {
            let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
            assert!(lines.len() >= min, "{name} has {} lines", lines.len());
            for (i, line) in lines.iter().enumerate() {
                let v: serde_json::Value = serde_json::from_str(line)
                    .unwrap_or_else(|e| panic!("{name}:{} is not JSON: {e}", i + 1));
                let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                assert!(!text.trim().is_empty(), "{name}:{} has no text", i + 1);
            }
        }
    }

    #[test]
    fn ui_default_path_names_the_sample_directory() {
        // The frontend default and the only write target must stay one directory:
        // the TS constant is the single frontend copy, and the cards import it.
        let lib = include_str!("../../../src/lib/trainingDataset.ts");
        assert!(lib.contains(&format!("'~/{SAMPLE_DATASET_RELATIVE}'")));
        for card in [
            include_str!("../../../src/components/mlx/MlxFineTuneCard.tsx"),
            include_str!("../../../src/components/pipeline/OrchestrationCard.tsx"),
        ] {
            assert!(
                !card.contains(SAMPLE_DATASET_RELATIVE),
                "card re-declares the default path"
            );
            assert!(card.contains("DEFAULT_DATASET_PATH"));
        }
    }
}
