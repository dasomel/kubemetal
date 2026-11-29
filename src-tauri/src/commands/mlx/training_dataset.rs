//! D55 IPC: read-only dataset precheck and the fixed-path sample dataset writer.
//! The rule itself lives in `services::training_dataset`; these are thin wrappers that
//! resolve HOME and move the filesystem work onto the blocking pool.
use super::{home_dir, MlxRuntime};
use crate::services::training_dataset::{
    create_sample_dataset_in, inspect_dataset_in, TrainingDatasetInspection,
};

/// mlx-vlm reads `--dataset <dir>` with train.jsonl only; mlx-lm needs valid.jsonl too.
pub(super) fn requires_valid_file(runtime: MlxRuntime) -> bool {
    runtime != MlxRuntime::MlxVlm
}

#[tauri::command]
pub async fn inspect_training_dataset(
    data_path: String,
    runtime: Option<MlxRuntime>,
) -> Result<TrainingDatasetInspection, String> {
    let requires_valid = requires_valid_file(runtime.unwrap_or(MlxRuntime::MlxLm));
    tokio::task::spawn_blocking(move || {
        inspect_dataset_in(&home_dir()?, &data_path, requires_valid)
    })
    .await
    .map_err(|e| format!("Dataset inspection task failed: {e}"))?
}

/// No path argument: the only write target is `~/.kubemetal/datasets/smoke`.
#[tauri::command]
pub async fn create_sample_training_dataset() -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        create_sample_dataset_in(&home_dir()?).map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("Sample dataset task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_vision_runtime_skips_valid_jsonl() {
        assert!(requires_valid_file(MlxRuntime::MlxLm));
        assert!(!requires_valid_file(MlxRuntime::MlxVlm));
    }
}
