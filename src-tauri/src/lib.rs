mod commands;
mod services;
mod update_menu;

#[cfg(test)]
mod ipc_types_drift;
#[cfg(test)]
mod test_wait;

use commands::access::get_service_access;
use commands::colima::{
    check_latest_airgap_versions, get_airgap_status, get_cluster_status, list_kubeconfig_contexts,
    start_cluster, stop_cluster, trigger_airgap_download, trigger_airgap_install,
};
use commands::cumetal::{
    cancel_cumetal_setup_job, get_cumetal_setup_job, get_cumetal_setup_status, get_cumetal_status,
    open_homebrew_page, open_xcode_app, open_xcode_store_page, run_cumetal_smoke,
    start_cumetal_setup_step,
};
use commands::data_ingest::{
    get_ingest_status, list_ingested_datasets, run_data_ingest, DataIngestState,
};
use commands::deploy_target::{
    create_target_namespace, describe_deploy_operation, detect_host_bridge, get_deploy_target,
    get_managed_colima_context, preflight_deploy_target, save_deploy_target,
};
use commands::guardrails::{
    get_guardrail_events, get_guardrail_status, pause_mlx_training, resume_mlx_training,
    set_guardrail_config, GuardrailState,
};
use commands::health::get_system_health_summary;
use commands::kagent::{
    configure_kagent_model, get_kagent_diagnostics, get_kagent_model_status, install_kagent,
    toggle_kagent_agent,
};
use commands::local_inference::{
    get_local_inference_status, load_omlx_model, probe_local_inference_live,
    probe_local_inference_runtime, start_local_inference_runtime, stop_local_inference_runtime,
    unload_omlx_model, LocalInferenceState,
};
use commands::local_inference_bridge::{
    get_local_inference_bridge_status, start_local_inference_bridge, stop_local_inference_bridge,
    LocalInferenceBridgeState,
};
use commands::local_inference_cache::{
    cleanup_local_inference_cache, inspect_local_inference_cache,
};
use commands::local_inference_cache_identity::evaluate_local_inference_cache_compatibility;
use commands::local_inference_ops::{
    get_local_inference_connection_profile, get_local_inference_diagnostics,
    list_local_inference_adapters, preflight_local_inference_model_load,
    probe_local_inference_api_capabilities,
};
use commands::metrics::{
    get_hardware_spec, get_system_metrics, run_gpu_benchmark, SystemMetricsState,
};
use commands::mlx::{
    check_for_orphaned_mlx_processes, check_mlx_env, create_sample_training_dataset,
    delete_adapter_checkpoint, get_last_known_good_serving, get_mlx_status,
    inspect_training_dataset, kill_mlx_process, list_adapter_resume_sources, list_adapter_staging,
    list_serving_config_history, revert_serving_config, revert_to_last_serving, run_mlx_finetune,
    setup_mlx_env, start_model_serving, stop_model_serving, suggest_serving_port,
    terminate_orphaned_mlx_process, MlxState,
};
use commands::modelhub::{
    download_hf_model, get_model_downloads, list_local_models, list_model_download_staging,
    list_registered_models, register_model_mlflow, remove_model_download_staging, search_hf_models,
    upload_model_to_storage, ModelHubState,
};
use commands::omlx_settings::set_omlx_model_settings_sparse;
use commands::port_forward::status::get_forwards;
use commands::port_forward::{
    open_kagent_ui, start_port_forward, stop_port_forward, PortForwardState,
};
use commands::prefect::{
    get_eval_results, get_prefect_status, setup_eval_env, setup_prefect_env, start_prefect_runner,
    stop_prefect_runner, trigger_evaluate_flow, PrefectState,
};
use commands::provision::provision_mlops_stack;
use commands::rag::{
    dvc_commit_dataset, get_dvc_status, get_rag_status, index_documents, query_rag, setup_rag_env,
    RagState,
};
use commands::support_bundle::{create_support_bundle, verify_support_bundle};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(SystemMetricsState::default())
        .manage(PortForwardState::default())
        .manage(ModelHubState::default())
        .manage(MlxState::default())
        .manage(services::mlx_lifecycle::serving_watchdog::ServingWatchdogState::default())
        .manage(LocalInferenceState::default())
        .manage(LocalInferenceBridgeState::default())
        .manage(GuardrailState::default())
        .manage(PrefectState::default())
        .manage(RagState::default())
        .manage(DataIngestState::default())
        .manage(services::cumetal::setup::CumetalSetupState::default())
        .setup(|app| {
            crate::services::mlx_lifecycle::wake::spawn_heartbeat(app.handle().clone());
            crate::services::mlx_lifecycle::scan_report::spawn_startup_scan(app.handle().clone());
            crate::services::mlx_lifecycle::serving_watchdog::spawn_watchdog(app.handle().clone());
            crate::services::mlx_lifecycle::mlflow_convergence::spawn(app.handle().clone());
            update_menu::setup(app);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_system_metrics,
            get_hardware_spec,
            run_gpu_benchmark,
            get_cluster_status,
            start_cluster,
            stop_cluster,
            list_kubeconfig_contexts,
            get_managed_colima_context,
            get_deploy_target,
            save_deploy_target,
            preflight_deploy_target,
            detect_host_bridge,
            create_target_namespace,
            describe_deploy_operation,
            get_kagent_diagnostics,
            toggle_kagent_agent,
            install_kagent,
            get_kagent_model_status,
            configure_kagent_model,
            get_airgap_status,
            trigger_airgap_download,
            trigger_airgap_install,
            check_latest_airgap_versions,
            provision_mlops_stack,
            start_port_forward,
            stop_port_forward,
            open_kagent_ui,
            get_forwards,
            search_hf_models,
            download_hf_model,
            get_model_downloads,
            list_model_download_staging,
            remove_model_download_staging,
            list_local_models,
            upload_model_to_storage,
            register_model_mlflow,
            list_registered_models,
            check_mlx_env,
            setup_mlx_env,
            run_mlx_finetune,
            get_mlx_status,
            kill_mlx_process,
            start_model_serving,
            stop_model_serving,
            revert_to_last_serving,
            get_last_known_good_serving,
            crate::services::mlx_lifecycle::serving_watchdog::get_serving_watchdog_status,
            list_serving_config_history,
            revert_serving_config,
            suggest_serving_port,
            check_for_orphaned_mlx_processes,
            delete_adapter_checkpoint,
            list_adapter_staging,
            list_adapter_resume_sources,
            inspect_training_dataset,
            create_sample_training_dataset,
            get_cumetal_status,
            run_cumetal_smoke,
            get_cumetal_setup_status,
            open_xcode_store_page,
            open_xcode_app,
            open_homebrew_page,
            start_cumetal_setup_step,
            get_cumetal_setup_job,
            cancel_cumetal_setup_job,
            terminate_orphaned_mlx_process,
            get_local_inference_status,
            probe_local_inference_runtime,
            probe_local_inference_live,
            list_local_inference_adapters,
            probe_local_inference_api_capabilities,
            get_local_inference_connection_profile,
            get_local_inference_diagnostics,
            preflight_local_inference_model_load,
            evaluate_local_inference_cache_compatibility,
            start_local_inference_runtime,
            stop_local_inference_runtime,
            load_omlx_model,
            unload_omlx_model,
            set_omlx_model_settings_sparse,
            get_local_inference_bridge_status,
            start_local_inference_bridge,
            stop_local_inference_bridge,
            inspect_local_inference_cache,
            cleanup_local_inference_cache,
            crate::services::ports::get_host_ports,
            get_service_access,
            get_guardrail_status,
            get_guardrail_events,
            set_guardrail_config,
            get_system_health_summary,
            pause_mlx_training,
            resume_mlx_training,
            get_prefect_status,
            setup_prefect_env,
            start_prefect_runner,
            stop_prefect_runner,
            setup_eval_env,
            trigger_evaluate_flow,
            get_eval_results,
            get_rag_status,
            setup_rag_env,
            index_documents,
            query_rag,
            dvc_commit_dataset,
            get_dvc_status,
            run_data_ingest,
            get_ingest_status,
            list_ingested_datasets,
            create_support_bundle,
            verify_support_bundle,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // D58: a running CuMetal setup job (brew/xcodebuild and their children) must not
            // outlive the app; kill_on_drop alone only reaches the group leader.
            if let tauri::RunEvent::Exit = event {
                use tauri::Manager;
                // #387: port-forwards are the app's own; left running they pass after a
                // restart as the next target's.
                app.state::<PortForwardState>().end_all();
                // #412: the limit of a kubectl the app waits for dies with the app.
                services::bounded::end_all();
                app.state::<services::cumetal::setup::CumetalSetupState>()
                    .kill_active_group();
            }
        });
}
