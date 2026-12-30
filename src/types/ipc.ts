/**
 * Tauri Rust 백엔드와 주고받는 IPC 타입 정의 (docs/02 §4.1 표 / docs/03 §3 기준)
 * Rust struct 필드명과 정확히 snake_case 일치해야 합니다.
 */

export interface SystemMetrics {
  total_memory_gb: number;
  used_memory_gb: number;
  memory_usage_percentage: number;
  cpu_usage_percentage: number;
  gpu_usage_percentage?: number;
  gpu_memory_used_gb?: number;
  /** null이면 조회 실패 — "정상"으로 폴백하지 않는다(D22). */
  thermal_state: 'nominal' | 'fair' | 'serious' | 'critical' | null;
  /** GPU 지표를 낸 백엔드. 현재는 Apple Silicon 전용이라 항상 "apple_metal"이다 —
   * 원격 클러스터의 NVIDIA 텔레메트리가 붙을 때 다른 값을 구분할 자리다. */
  gpu_backend: string;
}

/** `run_gpu_benchmark`가 돌려주는 실측 MLX matmul 결과. Rust 필드와 1:1 대응한다. */
export interface GpuBenchmarkResult {
  gflops: number;
  matrix_dim: number;
  iterations: number;
  python_elapsed_seconds: number;
  rust_elapsed_seconds: number;
  host: BenchmarkHostEvidence;
}

/** 벤치마크를 낸 단일 호스트의 증거(이슈 #11). 모르는 값은 null이고 `*_error`가 이유다 —
 * 추정값을 채우지 않는다(D22). 필드명은 다음 슬라이스의 MLflow params 이름과 같다. */
export interface BenchmarkHostEvidence {
  chip: string | null;
  gpu_cores: number | null;
  os_version: string | null;
  mlx_version: string | null;
  mlx_device: string;
  hardware_spec_error: string | null;
  chip_error: string | null;
  gpu_cores_error: string | null;
  os_version_error: string | null;
  mlx_version_error: string | null;
  sources: {
    chip: string;
    gpu_cores: string;
    os_version: string;
    mlx_version: string;
    mlx_device: string;
  };
}

export interface HardwareSpec {
  brand_name: string;
  cpu_cores: number;
  total_memory_gb: number;
  /** system_profiler 파싱 실패 시 null — 값을 추정해 채우지 않는다. */
  gpu_cores: number | null;
}

export interface ClusterStatus {
  is_running: boolean;
  kubernetes_active: boolean;
  mlflow_ready: boolean;
  seaweedfs_ready: boolean;
  artifact_store_wired: boolean;
  mlflow_progressing: boolean;
  seaweedfs_progressing: boolean;
  stack_provisioned: boolean;
  /** D63: 스택 조회 실패 — 값이 있으면 위 스택 필드는 관측값이 아니다. */
  stack_probe_error: string | null;
  /** D63: `colima status` 조회 실패 — 값이 있으면 `is_running`을 포함한 위 필드는 관측값이 아니다.
   * 응답이 없었으면(#412) `kubectl_timeout:` 코드라 `errorText`로 번역한다. */
  status_probe_error: string | null;
  /** #412: 기다리기를 그만둔 뒤 실패한 `colima start`/`stop`. 다음 start/stop, 또는(#419) 목표 상태
   * (start는 VM 실행 중이고 K3s 활성, stop은 중지)가 관측되면 지운다. */
  vm_change_error: string | null;
  /** #412: 아직 실행 중인 `colima` 변경(`start_cluster`/`stop_cluster`). 이전 앱 실행 것도 포함한다. */
  vm_change_running: string | null;
  /** #412: 기다리는 시간이 지난 그 명령의 pid. 앱은 끝내지 않는다. */
  vm_change_overdue_pid: number | null;
  /** #419: 그 pid의 실행 시간(초). 벽시계 기준이라 잠자기 시간을 포함한다. */
  vm_change_running_seconds: number | null;
}

export interface KagentDiagnosticReport {
  target_context: string;
  /** 스택 파드를 조회한 네임스페이스(#376). */
  stack_namespace: string;
  kagent_ready: boolean;
  /** kagent ns에 파드 존재 여부(D33 plan). false면 설치 전 — 진단/에이전트 기능 전제가 없다. */
  kagent_installed: boolean;
  pod_issues_count: number;
  kagent_pending_pods: number;
  stack_pending_pods: number;
  kagent_starting: boolean;
  stack_starting: boolean;
  recent_diagnosis: string;
  recommended_action: string;
  active_agents: string[];
  available_agents: string[];
}

export interface KagentServingSummary {
  port: number;
  /** serving.model_path 전체 경로 — basename이 아니다(D32 c). */
  model_id: string;
}

export interface KagentModelConfigSummary {
  base_url: string | null;
  model: string | null;
}

/** 저장된 DeployTarget(D26) 기준 kagent 모델 연계 상태(D32). KagentOpsView의 로컬
 * kubeconfig 선택기와는 무관한 별도 대상이다. */
export interface KagentModelStatus {
  target_context: string;
  target_namespace: string;
  gate_ok: boolean;
  gate_reason: string | null;
  serving: KagentServingSummary | null;
  model_config: KagentModelConfigSummary | null;
  /** `kagent.modelStatus.stale.${code}`로 매핑되는 안정 코드(D31). 완전 일치 시 null. */
  stale_code: string | null;
}

export interface AirgapAssetItem {
  category: string;
  name: string;
  version: string;
  file_name: string;
  exists: boolean;
  size_mb: number;
  /** 정확한 바이트 크기 — 손상 파일은 MB 반올림 시 0으로 뭉개진다. */
  size_bytes: number;
  /** 파일은 있으나 크기 하한(1KiB) 미만 — 부분 수신/에러 응답이 저장된 상태. */
  corrupt: boolean;
}

export interface AirgapStatusReport {
  airgap_dir: string;
  total_assets_count: number;
  downloaded_count: number;
  total_size_mb: number;
  assets: AirgapAssetItem[];
}

export interface AirgapLatestVersionReport {
  name: string;
  current_version: string;
  latest_version: string;
  has_update: boolean;
}

export interface FineTuneConfig {
  save_every?: number;
  resume_attempt_id?: string;
  model_path: string;
  data_path: string;
  iters: number;
  batch_size: number;
  learning_rate: number;
  adapter_name: string;
  /** 미지정이면 mlx-lm(D29). mlx-vlm 학습 데이터는 question/answer(+image) jsonl 디렉터리. */
  runtime?: MlxRuntime;
  /** mlx-vlm 전용, 비양자화(bf16) 모델 필요 — 4bit는 QuantizedMatmul::vjp로 실패(실측 2026-07-28). */
  train_vision?: boolean;
}

/** D55 `inspect_training_dataset` states (Rust snake_case serde). */
export type TrainingDatasetState = 'ok' | 'not_found' | 'not_directory' | 'missing_files' | 'not_allowed';

/** D55: read-only precheck of a fine-tune data directory. */
export interface TrainingDatasetInspection {
  state: TrainingDatasetState;
  /** Canonical path, only when it resolved under HOME. */
  resolved_path: string | null;
  /** Required files absent from the directory (train.jsonl; valid.jsonl for mlx-lm). */
  missing_files: string[];
}

export interface MlxEnvStatus {
  /** D60: an interpreter at or above `min_python` is installed on this Mac (measured). */
  python_ok: boolean;
  /** Minimum Python for the MLX venv, e.g. "3.11" (backend constant). */
  min_python: string;
  /** The venv's Python, from running it (`pyvenv.cfg` only as a fallback); null = unknown. */
  python_version: string | null;
  python_version_source: 'interpreter' | 'pyvenv.cfg' | null;
  /** The `pyvenv.cfg` version, only when it disagrees with the running interpreter. */
  pyvenv_cfg_version: string | null;
  /** null without a venv. */
  python_state: 'too_old' | 'newer_available' | 'current' | 'unknown' | null;
  python_too_old: boolean;
  /** The interpreter `setup_mlx_env` would build with now… */
  build_python: string | null;
  build_python_version: string | null;
  /** …or why there is none: what was found, plus the install hint. */
  build_python_unavailable: string | null;
  venv_exists: boolean;
  mlx_lm_installed: boolean;
  mlx_lm_version: string | null;
  /** VLM 런타임(D29). mlx-vlm은 mlx-lm과 같은 venv에 공존한다. */
  mlx_vlm_installed: boolean;
  mlx_vlm_version: string | null;
  /** D60 crash safety: no venv, but a usable venv.previous (a swap was cut off). Setup restores it. */
  venv_backup_recoverable: boolean;
}

/** 서빙 런타임(D29). 값은 Rust enum의 kebab-case 직렬화와 1:1이다. */
export type MlxRuntime = 'mlx-lm' | 'mlx-vlm';

export interface MlxEnvSetupState {
  state: string;
  error: string | null;
  /** After a build that created a venv: the interpreter it actually used (selected at build time). */
  python?: string;
  python_version?: string;
}

export interface MlxTrainingState {
  pid: number;
  status: string;
  current_iter: number;
  total_iters: number;
  last_loss: number | null;
  adapter_path: string | null;
  error: string | null;
  /** 스폰 시점부터 항상 채워진다 — adapter_path와 달리 학습이 "done"에 이를 때까지
   * 기다리지 않는다 (src-tauri/src/commands/mlx.rs::TrainingStatus.adapter_name). */
  adapter_name: string;
  /** wrapper가 start_run 직후 보고하는 실제 MLflow run id (GitHub #13). */
  mlflow_run_id: string | null;
  /** D68: 마지막 중지 시도가 실패한 이유. 학습은 끝나지 않았다. */
  stop_error: string | null;
}

export interface DeleteAdapterCheckpointArgs {
  adapter_path: string;
}

export interface OrphanedProcessInfo {
  pid: number;
  kind: string;
  cmdline: string;
  /** false면 cmdline이 확인 불가 자리표시자다 — 종료 요청은 백엔드 재검증에서 항상 거부된다. */
  verified: boolean;
  /** 마커에 기록된 Unix 시작 시각. 레거시(PID만 있는) 마커면 null. */
  start_time: number | null;
}

export interface UnreadableMarker {
  path: string;
  error: string;
}

export interface OrphanScan {
  orphans: OrphanedProcessInfo[];
  unreadable: UnreadableMarker[];
}

/**
 * 서빙 프로세스 상태 및 헬스체크 통과 시 기록되는 last-known-good 구성 (GitHub #12).
 * Rust `commands::mlx::ServingStatus`와 1:1 대응한다.
 */
export interface ServingStatus {
  pid: number;
  port: number;
  model_path: string;
  adapter_path: string | null;
  runtime: MlxRuntime;
}

export interface RevertServingTarget {
  expectedModelPath: string;
  expectedAdapterPath: string | null;
  expectedRuntime: MlxRuntime;
}

export type ServingRuntimeFamily = 'mlx' | 'omlx';

export type LocalInferenceRuntimeKind = 'omlx' | 'mlx-lm';

export interface MlxServingConfigSnapshot {
  port: number;
  model_path: string;
  adapter_path: string | null;
  runtime: MlxRuntime;
}

export interface RuntimeLaunchConfig {
  runtime: LocalInferenceRuntimeKind;
  port: number;
  model_dir: string | null;
  cache_enabled: boolean;
  paged_ssd_cache_dir: string | null;
  paged_ssd_cache_max_size: string | null;
  hot_cache_max_size: string | null;
  max_concurrent_requests: number | null;
  memory_guard_tier: string | null;
}

export interface ServingConfigHistoryEntry {
  id: string;
  started_at: string;
  runtime_family: ServingRuntimeFamily;
  mlx: MlxServingConfigSnapshot | null;
  omlx: RuntimeLaunchConfig | null;
  health_verified: boolean;
  verified_at: string | null;
  fingerprint: string;
}

export type MlxServingState = ServingStatus;

export interface MlxStatus {
  env: MlxEnvStatus;
  env_setup: MlxEnvSetupState;
  training: MlxTrainingState | null;
  serving: MlxServingState | null;
  last_serving_error: string | null;
  /** Sleep/wake detected while training existed; the process identity check has not passed yet. */
  training_needs_reverification: boolean;
  /** Sleep/wake detected while serving existed; pid + `/v1/models` 200 has not been confirmed yet. */
  serving_needs_reverification: boolean;
}

/** D62: Post-ready serving stall watchdog status (`services::mlx_lifecycle::serving_watchdog`). */
export interface ServingWatchdogStatus {
  state: 'idle' | 'starting' | 'healthy' | 'unresponsive';
  pid: number | null;
  port: number | null;
  consecutive_failures: number;
  last_checked_at: string | null;
  last_ok_at: string | null;
  last_error: string | null;
}

export interface HfModel {
  id: string;
  downloads: number;
  likes: number;
  pipeline_tag: string | null;
  /** safetensors 인덱스(텐서 수 × dtype 폭)로 추정한 가중치 용량(바이트). **다운로드 크기가 아니다**(D57) —
   * 다중 구성 리포지토리는 훨씬 클 수 있다. 메타데이터 없음·모르는 dtype·합 0이면 null. */
  size_bytes: number | null;
}

export interface DownloadStatus {
  repo_id: string;
  total_files: number;
  done_files: number;
  state: 'downloading' | 'done' | 'error';
  error: string | null;
  /** D56: this run adopted a kept partial attempt (same repo + pinned commit). */
  resumed: boolean;
  /** D56: on error, the partial files were kept and the next download will try to resume them. */
  resumable: boolean;
  /** D57: sum of the pinned tree's file sizes; null until listed or when any file is unsized. */
  total_bytes: number | null;
}

export interface LocalModel {
  repo_id: string;
  path: string;
  size_bytes: number;
}

export interface RegisteredModel {
  name: string;
  latest_version: string | null;
  last_updated_ms: number | null;
}

export interface CredentialItem {
  key: string;
  value: string;
}

/** Where a forwarded service leads, compared with the saved deploy target (#387). */
export interface ForwardStatus {
  service: string;
  state: 'saved' | 'other_target' | 'unknown';
  port: number;
  target: string | null;
  /** Started by this app session, so stopping forwarding ends it. */
  tracked: boolean;
}

export interface ServiceAccess {
  service: string;
  url: string;
  health: 'ok' | 'unreachable' | 'other_target' | 'unknown_target';
  credential_hint: string | null;
  credentials: CredentialItem[];
}

export interface GuardrailEvent {
  correlation_id: string;
  timestamp: string;
  action: 'pause' | 'resume' | 'reconcile' | 'pause_failed';
  reason: string;
  pid: number | null;
  details: string | null;
}

export interface GuardrailStatus {
  memory_pressure_level: 'normal' | 'warn' | 'critical' | 'unknown';
  on_battery: boolean;
  battery_pause_enabled: boolean;
  training_paused: boolean;
  caffeinate_active: boolean;
  thermal_state: 'nominal' | 'fair' | 'serious' | 'critical' | null;
  thermal_pause_enabled: boolean;
  /** D16 개정 — 수동 재개로 억제된 자동 일시정지 원인들. critical 메모리 압력은 억제 불가 */
  resume_overrides: string[];
  /** #13: 최근 발생한 가드레일 이벤트 (correlation ID 및 전환 증적) */
  last_event: GuardrailEvent | null;
}

export type HealthState = 'ready' | 'pending' | 'warning' | 'failed' | 'stopped' | 'unknown';

export interface ComponentHealth {
  status: HealthState;
  cause_code: string | null;
  cause_detail: string | null;
}

export interface HealthComponents {
  colima: ComponentHealth;
  guardrails: ComponentHealth;
  kagent: ComponentHealth;
  deploy_target: ComponentHealth | null;
}

/** `get_system_health_summary`의 하위 조회 결과. 실패한 조회는 값 대신 해당 `*_error`에
 * 실제 오류를 남기므로, 다른 컴포넌트의 성공 결과를 지우면 안 된다(D22). */
export interface SystemHealthSummary {
  correlation_id: string;
  observed_at: string;
  colima: ClusterStatus | null;
  colima_error: string | null;
  guardrails: GuardrailStatus | null;
  guardrails_error: string | null;
  kagent: KagentDiagnosticReport | null;
  kagent_error: string | null;
  /** 저장된 배포 대상이 외부 클러스터일 때만 채워진다(colima면 null). 위 `kagent`는 계속 colima를 본다. */
  deploy_target: DeployTargetHealth | null;
  /** 저장된 배포 대상 자체를 읽지 못한 에러 — 이때 overall은 healthy가 될 수 없다(D22). */
  deploy_target_error: string | null;
  overall: 'healthy' | 'degraded' | 'unknown';
  overall_detail: ComponentHealth;
  components: HealthComponents;
}

/** 외부 배포 대상의 헬스(#17). D30: L1(agent-only)은 kagent 설치+준비만 요구하고 스택 파드 문제는
 * 보지 않는다. L2(full-stack)는 colima와 같은 규칙(파드 문제·설치됐는데 미준비 → degraded). */
export interface DeployTargetHealth {
  context: string;
  integration_level: 'agent-only' | 'full-stack';
  kagent: KagentDiagnosticReport | null;
  kagent_error: string | null;
}

export interface FlowRunInfo {
  id: string;
  name: string;
  state_type: string;
  state_name: string;
}

export interface PrefectStatus {
  server_ready: boolean;
  /** Why the server was not observed. When set, `server_ready: false` is no observation. */
  server_probe_error: string | null;
  /** `null`: the import check did not answer, so the environment may be there. */
  env_installed: boolean | null;
  eval_env_installed: boolean | null;
  runner_running: boolean;
  runner_pid: number | null;
  recent_runs: FlowRunInfo[];
  recent_runs_refusal: string | null;
}

export interface EvalMetric {
  run_id: string;
  task: string;
  metric: string;
  value: number;
  timestamp_ms: number;
}

export type RetrievalMode = 'auto' | 'dense' | 'lexical' | 'hybrid' | 'exact';

export interface RetrieverHit {
  rank: number;
  score: number;
}

export interface RetrievalProvenance {
  retrievers: RetrievalMode[];
  lexical: RetrieverHit | null;
  dense: RetrieverHit | null;
}

export interface RagSearchResult {
  id: string | null;
  text: string | null;
  /** Dense: vector distance. Lexical: SQLite bm25(). Hybrid: RRF (higher is better). Exact: metadata match (1.0). */
  score: number;
  source: string | null;
  filename: string | null;
  chunk_index: number;
  mode: RetrievalMode;
  provenance: RetrievalProvenance | null;
}

export interface RagQueryResponse {
  resolved_mode: RetrievalMode;
  rule: string;
  results: RagSearchResult[];
}

export interface RagIndexStatus {
  document_count: number;
  total_chunks: number;
  last_indexed_at?: string;
  index_path?: string;
  status: 'idle' | 'indexing' | 'ready' | 'error';
  error?: string;
}

export interface DvcVersionTag {
  tag: string;
  commit_hash: string;
  message: string;
  created_at: string | null;
  dataset_path: string | null;
}

export interface DvcStatus {
  initialized: boolean;
  remote_url: string | null;
  current_tag: string | null;
  dataset_path: string | null;
  tags: DvcVersionTag[];
  last_error: string | null;
  backup_source: string | null;
  backed_up_at: string | null;
  covers_dataset: boolean;
  needs_new_backup: boolean;
}

export type DataIngestSourceType = 'web' | 'file' | 'huggingface';

export interface DataIngestConfig {
  source_type: DataIngestSourceType;
  source_target: string;
  chunk_size: number;
  chunk_overlap: number;
  collection_name: string;
  auto_dvc_backup: boolean;
}

export type DagNodeId = 'ingest' | 'clean_chunk' | 'lancedb_store' | 'dvc_backup';

export type DagNodeStatus = 'idle' | 'running' | 'success' | 'error';

export interface DagNodeMetric {
  id: DagNodeId;
  name: string;
  status: DagNodeStatus;
  items_processed: number;
  duration_ms: number;
  logs: string[];
  error_message?: string;
  details?: Record<string, string | number | boolean>;
}

export interface DataIngestPipelineRun {
  run_id: string;
  config: DataIngestConfig;
  overall_status: DagNodeStatus;
  current_node?: DagNodeId;
  start_time?: string;
  end_time?: string;
  nodes: Record<DagNodeId, DagNodeMetric>;
}

/**
 * run_data_ingest / get_ingest_status 원본 응답 (src-tauri/src/commands/data_ingest.rs 1:1).
 * 프론트 표시용 DagNodeMetric/DataIngestPipelineRun과는 별개 — useDataIngest에서 매핑한다.
 */
export interface BackendDagNodeState {
  node_id: string;
  name: string;
  status: string;
  duration_sec: number;
  items_processed: number;
  details: string;
}

export interface BackendIngestFlowResult {
  status: string;
  dataset_name: string;
  source_type: string;
  source_path: string;
  total_duration_sec: number;
  total_items_extracted: number;
  total_chunks_created: number;
  lancedb_collection: string;
  db_path: string;
  dvc_backed_up: boolean;
  dag_nodes: BackendDagNodeState[];
  error: string | null;
  dataset_version: string | null;
  manifest_path: string | null;
}

export interface IngestedDatasetInfo {
  collection_name: string;
  total_chunks: number;
  db_path: string;
  is_lance_table: boolean;
  dataset_version: string | null;
  manifest_path: string | null;
}

export interface IngestStatusResponse {
  env_installed: boolean;
  default_db_path: string;
  active_collections: IngestedDatasetInfo[];
  last_result: BackendIngestFlowResult | null;
}



/**
 * 배포 대상(D26). `kind`로 구분되는 브리지 상태는 Rust의 tagged enum과 1:1 대응한다.
 * - keep_base: colima 전용. base 매니페스트의 host.lima.internal을 그대로 쓴다(D10 실측값).
 * - verified: 클러스터 **내부에서** 도달을 확인한 주소. 이 상태여야만 배포할 수 있다.
 * - unverified: 후보는 있으나 검증 실패/미실행. 배포가 거부되는 상태다. `reason_code`는
 *   프런트 i18n 테이블(deployTarget.bridgeReason.*)로 매핑하는 안정 코드(D31)이고,
 *   `detail`은 언어중립 진단 값이다.
 *   `probe_timeout`: 프로브가 끝나지 않아 알 수 없음(detail은 `kubectl_timeout:` 코드, #403). #413:
 *   `unreachable_from_cluster`는 파드의 접속 시험이 실제로 실패한 경우만이고, 시험이 돌지 않았으면
 *   `namespace_missing`/`namespace_terminating`/`probe_forbidden`/`probe_denied`/`probe_image_pull`/
 *   `probe_not_run`. `other_answered`는 다른 것이 응답, `namespace_create_failed`/`_unknown`은 생성의
 *   실패/결과 모름, `detect_failed`는 탐지 오류.
 */
export type BridgeState =
  | { kind: 'keep_base' }
  | { kind: 'verified'; host: string }
  | { kind: 'unverified'; candidates: string[]; reason_code: string; detail: string | null };

export interface DeployTarget {
  context: string;
  namespace: string;
  /** null이면 대상 클러스터의 기본 StorageClass를 따른다. */
  storage_class: string | null;
  /** 사내 레지스트리/미러. docker.io 이미지만 재지정된다. */
  image_registry: string | null;
  bridge: BridgeState;
  /** None=파생 기본(외부 클러스터는 agent-only) — D30 */
  integration_level: 'agent-only' | 'full-stack' | null;
}

export interface PreflightReport {
  context: string;
  reachable: boolean;
  node_count: number;
  node_ips: string[];
  default_storage_class: string | null;
  storage_classes: string[];
  argocd_present: boolean;
  /** 대상 ns를 destination으로 삼는 Application. 비어 있지 않으면 직접 apply가 selfHeal에 되돌려진다. */
  argocd_owners: string[];
  enforcing_policies: string[];
  bridge_candidates: string[];
  /** 차단 사유. 비어 있으면 배포 가능. code는 i18n 테이블(deployTarget.blockerCode.*)로 매핑(D31). */
  blockers: { code: string; detail: string | null }[];
}

/** 배포 작업 위험 등급 — 로컬(colima) 작업과 외부 클러스터 작업을 구분한다. */
export type DeployRiskClass = 'local' | 'external';

/**
 * `describe_deploy_operation`(이슈 #18 축소 스코프)이 돌려주는, 파괴적 액션 실행 직전
 * 확인 요약. `start_cluster`/`stop_cluster`는 저장된 배포 대상과 무관하게 항상 colima를
 * 가리킨다(D26). Rust `OperationSummary`의 serde snake_case 필드와 일치해야 한다.
 */
export interface OperationSummary {
  context: string;
  namespace: string;
  action: string;
  target_description: string;
  risk_class: DeployRiskClass;
  operation_id: string;
}

/**
 * 확인 다이얼로그에서 승인한 실행 대상의 최소 식별자. `provision_mlops_stack`/`install_kagent`의
 * `expectedTarget` 인자는 이 형태를 **필수**로 받는다(#18 승인 리뷰, 2026-09-28) — Rust 쪽이
 * `Option`이던 시절에는 이 키가 빠진 호출도 `None`으로 역직렬화되어 확인 가드를 조용히
 * 우회할 수 있었다.
 */
export interface ConfirmedOperationTarget {
  context: string;
  namespace: string;
  operation_id?: string;
}

/** Serialized result of the existing create_support_bundle command (#17). */
export interface SupportBundleRedactionInfo {
  mode: string;
  review_before_sharing: boolean;
  rules_version: number;
}

export interface SupportBundleResult {
  bundle_dir: string;
  manifest_path: string;
  files_count: number;
  omitted_count: number;
  manifest: {
    health_snapshot?: { correlation_id: string; observed_at: string };
    schema_version: number;
    redaction: SupportBundleRedactionInfo;
    created_at: string;
    files: { path: string; sha256: string; bytes: number }[];
    omitted?: { path: string; omitted: string }[];
  };
  redaction: SupportBundleRedactionInfo;
}

export interface VerificationProblem {
  category: string;
  message: string;
}

export interface SupportBundleVerificationReport {
  health_link_status: 'linked' | 'not_linked' | 'mismatch' | 'invalid_link';
  health_snapshot: { correlation_id: string; observed_at: string } | null;
  verified: boolean;
  status: 'PASS' | 'FAIL';
  bundle_dir: string;
  manifest_sha256: string;
  files_checked: number;
  omitted_count: number;
  problems: VerificationProblem[];
  notes: string[];
}

export interface CapabilityMatrixInfo {
  hardware: {
    brand_name: string;
    cpu_cores: number;
    total_memory_gb: number;
    gpu_cores: number | null;
    apple_silicon: boolean;
  } | null;
  deploy_target: {
    context: string;
    namespace: string;
    is_colima: boolean;
    tier: string;
    storage_class: string | null;
    bridge: string;
  } | null;
  mlx_runtime_supported: boolean;
  generated_at: string;
}

/** D49: recorded recovery candidates; selected source is re-verified before start. */
export interface AdapterResumeSource {
  attempt_id: string;
  adapter_name: string;
  base_model: string;
  checkpoint: { iter: number; manifest_sha256: string };
  /** The run ended without a recorded result (the app quit or crashed). */
  interrupted: boolean;
}

export interface TrainingCheckpointEvent {
  attempt_id: string;
  pid: number;
  checkpoint: { iter: number; manifest_sha256: string };
}

/** D50: CuMetal detection (snake_case, same as the Rust serde output). Read-only. */
export interface CumetalStatus {
  state: 'available' | 'unavailable';
  reason: string | null;
  metal_toolchain: {
    metal: string | null;
    metallib: string | null;
    metal_error: string | null;
    metallib_error: string | null;
  };
  cumetal_path: string | null;
  cumetal_error: string | null;
  cumetalc_path: string | null;
  cumetalc_error: string | null;
  version: string | null;
  version_error: string | null;
  doctor: {
    success: boolean;
    exit_code: number | null;
    output_excerpt: string;
    truncated: boolean;
  } | null;
  doctor_error: string | null;
  /** D58: DEVELOPER_DIR handed to the probe children; null = inherited (selected developer dir). */
  developer_dir: string | null;
}

/** D58: guided CuMetal setup. Snake_case, same as the Rust serde output. */
export type CumetalSetupStep = 'metal_toolchain' | 'cumetal_cli';
export type CumetalSetupStepId = 'xcode' | CumetalSetupStep;
export type CumetalSetupStepState = 'done' | 'pending' | 'blocked' | 'manual' | 'attention';

export interface CumetalSetupStepStatus {
  step: CumetalSetupStepId;
  state: CumetalSetupStepState;
  detail: string | null;
}

export interface CumetalSetupStatus {
  xcode: {
    app_path: string | null;
    developer_dir: string | null;
    selected_developer_dir: string | null;
    selected_error: string | null;
    developer_dir_override: string | null;
    inherited_developer_dir: string | null;
    clear_inherited_developer_dir: boolean;
    /** Homebrew strips DEVELOPER_DIR: true means the brew step is held until `xcode-select -s`. */
    homebrew_selection_mismatch: boolean;
  };
  first_launch: {
    state: 'ok' | 'needs_attention' | 'unknown' | 'not_applicable';
    exit_code: number | null;
    detail: string | null;
  };
  brew_path: string | null;
  brew_error: string | null;
  probe: CumetalStatus;
  steps: CumetalSetupStepStatus[];
  /** Copyable equivalents of the allowlisted commands (backend-derived, same DEVELOPER_DIR). */
  manual_commands: { metal_toolchain: string[]; cumetal_cli: string[]; homebrew: string[]; xcode_select: string[] };
}

export type CumetalSetupJobState = 'running' | 'verified' | 'not_verified' | 'cancelled';

export interface CumetalSetupJob {
  id: number;
  step: CumetalSetupStep;
  state: CumetalSetupJobState;
  lines: string[];
  dropped_lines: number;
  current_command: string | null;
  exit_code: number | null;
  signal: number | null;
  error: string | null;
  step_satisfied: boolean | null;
  probe_detail: string | null;
  final_status: CumetalSetupStatus | null;
  started_at_unix: number;
  finished_at_unix: number | null;
}

/** D51: CUDA smoke harness (clang registration/JIT path). Snake_case, same as the Rust serde output. */
export type CumetalStepStatus = 'ok' | 'failed' | 'timeout' | 'skipped';

export interface CumetalStepResult {
  status: CumetalStepStatus;
  exit_code: number | null;
  excerpt: string;
}

export interface CumetalLaunchProvenance {
  kernel: string | null;
  source: string | null;
  semantic_quality: string | null;
  device: string | null;
  device_name: string | null;
  launch_success: boolean | null;
  unsupported_reason: string | null;
}

export interface CumetalWorkloadResult {
  name: string;
  source_sha256: string;
  compile: CumetalStepResult;
  link: CumetalStepResult;
  run: CumetalStepResult;
  parity: { status: 'pass' | 'fail' | 'unknown'; metric_line: string | null };
  provenance: { status: 'verified' | 'failed' | 'unverified'; launches: CumetalLaunchProvenance[] };
  gpu_observation: {
    status: 'activity_increase' | 'inconclusive';
    reason: string;
    samples: {
      phase: string;
      timestamp_unix_ms: number | null;
      elapsed_ms: number;
      utilization_pct: number | null;
      memory_bytes: number | null;
      raw_excerpt: string;
      unavailable_reason: string | null;
    }[];
  } | null;
  verdict: 'passed' | 'notpassed';
  verdict_reason: string | null;
}

export interface CumetalSmokeReport {
  state: 'ran' | 'unavailable';
  reason: string | null;
  all_passed: boolean;
  manifest: {
    cumetal_version: string | null;
    clang_version: string | null;
    macos_version: string | null;
    arch: string;
    metal_toolchain_present: boolean;
    prefix: string;
    timestamp_unix: number;
    errors: string[];
  } | null;
  workloads: CumetalWorkloadResult[];
}

// D53: observed staging metadata is separate from repo download progress/catalog.
export interface ModelDownloadStaging {
  state: 'observed' | 'not_created' | 'unknown';
  observed_at_unix_ms: number;
  entries: {
    id: string;
    size_bytes: number | null;
    state: 'active' | 'unknown';
    /** D61: `removal_incomplete` = a removal in progress or stopped part-way; never resumed, can be removed again. */
    reason: 'registered_attempt' | 'no_durable_liveness_evidence' | 'removal_incomplete';
    /** D56: the attempt's own record (repo/commit/state) — not liveness or deletion-safety evidence. */
    marker: { repo_id: string; revision: string; state: 'in_progress' | 'interrupted' } | null;
    errors: string[];
  }[];
  errors: string[];
  truncated: boolean;
}

// D61: `remove_model_download_staging` result. `observed_bytes` is the size measured just
// before removal (null when the bounded walk was incomplete) — not a "bytes freed" claim.
export interface RemovedStagingAttempt {
  id: string;
  observed_bytes: number | null;
}

export interface RagIndexResult {
  status: string;
  collection: string;
  indexed_docs: number;
  total_chunks: number;
  db_path: string;
  partial: boolean;
  skipped_files: { source: string; reason: string }[];
  skipped_count: number;
}
