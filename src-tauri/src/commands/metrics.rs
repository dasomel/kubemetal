use std::path::PathBuf;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sysinfo::System;
use tauri::{Manager, State};

use crate::commands::guardrails::GuardrailState;
use crate::commands::mlx::{check_current_spawn_admission, MlxState};
use crate::services::gpu_benchmark::check_workloads;
#[cfg(test)]
use crate::services::gpu_observation::parse_ioreg_accelerator;
use crate::services::process::{augmented_path, external_command, resolve_bundled_resource};

/// 정적 하드웨어 스펙. `gpu_cores`만 `Option`인 이유 — sysctl은 어떤 Mac에서도 CPU/RAM을
/// 돌려주지만 GPU 코어 수는 `system_profiler` 출력 포맷에 의존해 파싱이 실패할 수 있다.
/// 실패 시 스펙을 **추정해 채우지 않는다**(다른 기기에서 허위 스펙이 표시된다).
#[derive(Clone, Serialize, Debug)]
#[cfg_attr(test, derive(specta::Type))]
pub struct HardwareSpec {
    pub brand_name: String,
    pub cpu_cores: u32,
    pub total_memory_gb: u32,
    pub gpu_cores: Option<u32>,
}

/// 정적 값이므로 프로세스 수명 동안 1회만 조회한다(`system_profiler`는 수 초가 걸린다).
static HARDWARE_SPEC_CACHE: Mutex<Option<HardwareSpec>> = Mutex::new(None);

async fn sysctl_value(key: &str) -> Result<String, String> {
    let out = external_command("sysctl")?
        .args(["-n", key])
        .output()
        .await
        .map_err(|e| format!("Failed to run sysctl {key}: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "sysctl {key} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// D2 규약: 하드웨어 조회도 sudo 없이 `external_command`(절대경로 + 보강 PATH)로만 스폰한다.
/// 블로킹 `std::process::Command`는 async 커맨드에서 런타임 스레드를 점유하므로 금지.
#[tauri::command]
pub async fn get_hardware_spec() -> Result<HardwareSpec, String> {
    if let Some(cached) = HARDWARE_SPEC_CACHE
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
    {
        return Ok(cached);
    }

    let brand_name = sysctl_value("machdep.cpu.brand_string").await?;
    let cpu_cores = sysctl_value("hw.ncpu")
        .await?
        .parse::<u32>()
        .map_err(|e| format!("Failed to parse hw.ncpu: {e}"))?;
    let total_memory_gb = (sysctl_value("hw.memsize")
        .await?
        .parse::<u64>()
        .map_err(|e| format!("Failed to parse hw.memsize: {e}"))?
        / 1024
        / 1024
        / 1024) as u32;

    // GPU 코어 수는 부가 정보 — 실패해도 나머지 스펙은 유효하므로 None으로 둔다.
    let gpu_cores = match external_command("system_profiler") {
        Ok(mut cmd) => cmd
            .arg("SPDisplaysDataType")
            .output()
            .await
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| parse_gpu_core_count(&String::from_utf8_lossy(&out.stdout))),
        Err(_) => None,
    };

    let spec = HardwareSpec {
        brand_name,
        cpu_cores,
        total_memory_gb,
        gpu_cores,
    };

    *HARDWARE_SPEC_CACHE.lock().map_err(|e| e.to_string())? = Some(spec.clone());
    Ok(spec)
}

/// GPU core count from `system_profiler SPDisplaysDataType` text output.
///
/// `None` unless exactly one `Total Number of Cores:` line carries a positive integer:
/// a missing or non-numeric value, `0`, or two reporting GPUs is "unknown", never a
/// fact (D22). Same 0/ambiguity rules as `scripts/cumetal/matrix/host_manifest.py`, with
/// one deliberate difference: that script requires exactly one display *device*, this
/// requires exactly one *core-count line*, so a second device that reports no cores
/// (e.g. a display adapter without the field) does not hide the one GPU that does.
fn parse_gpu_core_count(stdout: &str) -> Option<u32> {
    let mut counts = stdout.lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Total Number of Cores").then(|| value.trim())
    });
    let first = counts.next()?;
    if counts.next().is_some() {
        return None;
    }
    first.parse::<u32>().ok().filter(|&n| n > 0)
}

#[derive(Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct SystemMetrics {
    pub total_memory_gb: f64,
    pub used_memory_gb: f64,
    pub memory_usage_percentage: f32,
    pub cpu_usage_percentage: f32,
    /// ioreg를 못 읽거나 필드가 없으면 None(직렬화 시 생략) — 0.0은 "측정한 유휴"만 뜻한다(D22).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_usage_percentage: Option<f32>,
    /// 사용률과 독립적으로 판정한다. 못 읽으면 None(직렬화 시 생략).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_memory_used_gb: Option<f64>,
    /// `nominal` | `fair` | `serious` | `critical`. 값을 못 읽으면 None —
    /// "정상"으로 폴백하지 않는다(D22, 발열은 가드레일 판정에 쓰인다).
    pub thermal_state: Option<String>,
    /// GPU 지표를 낸 백엔드. 이 저장소는 Apple Silicon 전용이므로 현재는 항상
    /// `"apple_metal"` 고정값이다 — 원격 클러스터의 NVIDIA 텔레메트리가 붙을 때
    /// `"nvidia"` 등 다른 값을 구분할 자리를 미리 만들어 둔 것뿐, 지금은 지어내지 않는다.
    pub gpu_backend: String,
}

/// macOS의 발열 압력 단계.
///
/// CLI로는 읽을 수 없다 — 이 기기 실측(2026-07-27, M4 Pro / macOS 26):
/// `pmset -g therm`은 "No thermal warning level has been recorded"만 내고,
/// `sysctl -a`에 thermal 키가 없으며, `ioreg -c AppleSMC`에 온도 항목이 0개다.
/// 유일한 sudo-free 경로가 NSProcessInfo.thermalState라 objc 바인딩을 쓴다.
///
/// 발열이 왜 필요한가: 메모리 압력(D16)은 "RAM이 모자란가"를 말할 뿐, 장시간 파인튜닝에서
/// 실제로 스로틀링을 유발하는 신호는 발열이다. Nativ가 tok/s와 함께 이 값을 표면화하는
/// 이유이기도 하다.
pub fn read_thermal_state() -> Option<String> {
    use objc2_foundation::NSProcessInfo;

    thermal_state_name(NSProcessInfo::processInfo().thermalState())
}

/// `NSProcessInfoThermalState` 원시값 → 문자열 매핑을 순수 함수로 분리한 것. objc 호출과
/// 분리해 두면 애플이 정의하지 않은(또는 아직 이 바인딩이 모르는) raw 값이 들어왔을 때도
/// 실제 기기 호출 없이 테스트할 수 있다 — 이름을 지어내지 않고 None으로 남기는 동작(D22)이
/// 이 함수의 계약이다.
fn thermal_state_name(state: objc2_foundation::NSProcessInfoThermalState) -> Option<String> {
    use objc2_foundation::NSProcessInfoThermalState;

    Some(
        match state {
            NSProcessInfoThermalState::Nominal => "nominal",
            NSProcessInfoThermalState::Fair => "fair",
            NSProcessInfoThermalState::Serious => "serious",
            NSProcessInfoThermalState::Critical => "critical",
            // 애플이 단계를 추가하면 이름을 지어내지 않고 미상으로 둔다.
            _ => return None,
        }
        .to_string(),
    )
}

/// 1초 주기로 폴링되는 커맨드이므로 파싱/실행 실패를 매 틱 로그하면 스팸이 된다 — 최초
/// 1회만 stderr에 남긴다.
static GPU_METRICS_WARNED: Once = Once::new();

async fn get_metal_gpu_metrics() -> (Option<f32>, Option<f64>) {
    let sample = crate::services::gpu_observation::collect("metrics").await;
    if let Some(reason) = &sample.unavailable_reason {
        GPU_METRICS_WARNED.call_once(|| eprintln!("[metrics] {reason}"));
    }
    gpu_readings(sample.utilization_pct, sample.memory_bytes)
}

/// 파싱 결과(사용률 %, 메모리 바이트) → (사용률, 메모리 GB). 필드별로 독립이라 한쪽이
/// 없어도 다른 쪽을 0으로 채우지 않는다(D22).
fn gpu_readings(pct: Option<f32>, mem_bytes: Option<f64>) -> (Option<f32>, Option<f64>) {
    let mem_gb = mem_bytes.map(|b| (b / 1024.0 / 1024.0 / 1024.0 * 100.0).round() / 100.0);
    (pct, mem_gb)
}

/// GPU 텔레메트리 백엔드 공통 인터페이스 (이슈 #1 — GPU Telemetry Interoperability).
///
/// 현재 구현체는 [`AppleMetalBackend`] 하나뿐이다. NVIDIA(원격 클러스터의 GPU, Narwhal이
/// source-of-truth)는 **실기기가 없어 구현을 보류**한다 — 장비를 확보하면 이 trait을
/// 구현하는 `NvidiaBackend`(예: DCGM/nvidia-smi 어댑터)를 추가하면 된다. 없는 백엔드를
/// 지어내지 않는다(D22) — 그래서 지금은 인터페이스만 남기고 구현체를 만들지 않았다.
trait GpuTelemetryBackend {
    /// [`SystemMetrics::gpu_backend`]에 그대로 실리는 식별자.
    fn name(&self) -> &'static str;
    /// (GPU 사용률 %, 사용 중 GPU 메모리 GB). 읽지 못한 값은 None — 0과 구분된다(D22).
    async fn read(&self) -> (Option<f32>, Option<f64>);
}

struct AppleMetalBackend;

impl GpuTelemetryBackend for AppleMetalBackend {
    fn name(&self) -> &'static str {
        "apple_metal"
    }

    async fn read(&self) -> (Option<f32>, Option<f64>) {
        get_metal_gpu_metrics().await
    }
}

/// sysinfo 0.40의 `System` 생성자는 `Result`를 반환한다. 기동 시점 초기화 실패로 앱 전체가
/// 패닉하지 않게 결과를 보관하되, 저장된 값이 `Err`이면 다음 조회에서 `System::new_all()`을
/// 재시도해 성공 시 교체하고 여전히 실패하면 0으로 뭉개지 않고 에러로 표면화한다(D22).
/// `lib.rs`의 `.manage(...)`와 `State<'_, ...>`가 내부 제네릭을 각자 적으면 컴파일은 통과하고
/// 런타임 조회에서만 패닉이 나므로 단일 뉴타입으로 묶는다.
pub struct SystemMetricsState(Mutex<Result<System, sysinfo::Error>>);

impl Default for SystemMetricsState {
    fn default() -> Self {
        Self(Mutex::new(System::new_all()))
    }
}

impl SystemMetricsState {
    fn read_cpu_memory(&self) -> Result<(f64, f64, f32), String> {
        self.read_cpu_memory_with(System::new_all)
    }

    fn read_cpu_memory_with(
        &self,
        init: impl FnOnce() -> Result<System, sysinfo::Error>,
    ) -> Result<(f64, f64, f32), String> {
        let mut guard = self.0.lock().map_err(|e| e.to_string())?;
        if guard.is_err() {
            *guard = init();
        }
        let sys = guard
            .as_mut()
            .map_err(|e| format!("Failed to initialize system metrics: {e}"))?;
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        let total = sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
        let used = sys.used_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
        let cpu_usage_percentage = (sys.global_cpu_usage() * 10.0).round() / 10.0;
        Ok((total, used, cpu_usage_percentage))
    }
}

#[tauri::command]
pub async fn get_system_metrics(
    state: State<'_, SystemMetricsState>,
) -> Result<SystemMetrics, String> {
    let (total, used, cpu_usage_percentage) = state.read_cpu_memory()?;

    let gpu_backend = AppleMetalBackend;
    let gpu = gpu_backend.read().await;

    Ok(assemble_metrics(
        total,
        used,
        cpu_usage_percentage,
        gpu,
        read_thermal_state(),
        gpu_backend.name(),
    ))
}

/// 수집된 원시 값 → IPC 응답. GPU 값은 가공 없이 그대로 싣는다(None이 0이 되지 않게).
fn assemble_metrics(
    total: f64,
    used: f64,
    cpu_usage_percentage: f32,
    gpu: (Option<f32>, Option<f64>),
    thermal_state: Option<String>,
    gpu_backend: &str,
) -> SystemMetrics {
    SystemMetrics {
        total_memory_gb: (total * 100.0).round() / 100.0,
        used_memory_gb: (used * 100.0).round() / 100.0,
        memory_usage_percentage: ((used / total * 100.0) as f32 * 10.0).round() / 10.0,
        cpu_usage_percentage,
        gpu_usage_percentage: gpu.0,
        gpu_memory_used_gb: gpu.1,
        thermal_state,
        gpu_backend: gpu_backend.to_string(),
    }
}

/// 실측 MLX matmul 벤치마크 결과(이슈 #11 축소 스코프). `GpuTelemetryBackend`는 순간
/// 사용률/메모리를 폴링하는 인터페이스라 여기 맞지 않는다 — 이건 한 번 돌려 처리량을 재는
/// 별개 동작이라 억지로 그 trait을 구현하지 않는다.
#[derive(Clone, Serialize, Debug)]
#[cfg_attr(test, derive(specta::Type))]
pub struct GpuBenchmarkResult {
    pub gflops: f64,
    pub matrix_dim: u32,
    pub iterations: u32,
    /// 파이썬 프로세스 내부에서 `mx.eval()` 강제 동기화 이후 측정한 시간(초).
    pub python_elapsed_seconds: f64,
    /// Rust 쪽에서 스폰~종료까지 `Instant`로 별도 측정한 wall-clock 시간(초). 인터프리터
    /// 기동 비용 등 파이썬 자체 시간에 안 잡히는 오버헤드가 섞이므로, 어느 한쪽 시간만
    /// 믿지 않고 둘 다 기록해 대조 가능하게 한다.
    pub rust_elapsed_seconds: f64,
    /// 이 측정이 어느 호스트에서 나왔는지의 증거(이슈 #11 owner 결정, 단일 호스트 한정).
    pub host: BenchmarkHostEvidence,
}

/// 벤치마크 결과에 붙는 단일 호스트 메타데이터(이슈 #11). 다음 슬라이스가 이 필드명
/// (`chip`, `gpu_cores`, `os_version`, `mlx_version`, `mlx_device`)을 그대로 MLflow
/// params로 기록하므로 이름을 바꾸지 않는다.
///
/// D22: 모르는 값은 `None`과 그 이유(`*_error`)다 — 추정값으로 채우지 않는다. 호스트 사실
/// 수집 실패는 벤치마크를 실패시키지 않는다; 측정된 GFLOPS는 그대로 반환된다.
#[derive(Clone, Serialize, Debug, PartialEq)]
#[cfg_attr(test, derive(specta::Type))]
pub struct BenchmarkHostEvidence {
    /// [`get_hardware_spec`]의 `brand_name`(`sysctl -n machdep.cpu.brand_string`).
    pub chip: Option<String>,
    /// [`get_hardware_spec`]의 `gpu_cores`(`system_profiler SPDisplaysDataType`).
    pub gpu_cores: Option<u32>,
    /// macOS 제품 버전(sysinfo `System::os_version`, 즉 sysctl `kern.osproductversion`).
    pub os_version: Option<String>,
    /// 측정을 수행한 파이썬 프로세스가 보고한 MLX 버전(`mx.__version__` →
    /// `importlib.metadata.version("mlx")`).
    pub mlx_version: Option<String>,
    /// 측정을 수행한 파이썬 프로세스의 `str(mx.default_device())`(예: `Device(gpu, 0)`).
    pub mlx_device: String,
    /// [`get_hardware_spec`] 자체가 실패한 경우의 오류 — 이때 `chip`/`gpu_cores`는 `None`.
    pub hardware_spec_error: Option<String>,
    /// 스펙은 조회됐지만 칩 이름이 비어 있는 경우의 이유.
    pub chip_error: Option<String>,
    /// 스펙은 조회됐지만 GPU 코어 수만 모르는 경우의 이유.
    pub gpu_cores_error: Option<String>,
    pub os_version_error: Option<String>,
    pub mlx_version_error: Option<String>,
    /// 각 값의 출처. 정적 문자열 — 출처가 바뀌면 여기와 위 필드 문서를 함께 고친다.
    pub sources: BenchmarkHostSources,
}

#[derive(Clone, Serialize, Debug, PartialEq)]
#[cfg_attr(test, derive(specta::Type))]
pub struct BenchmarkHostSources {
    pub chip: &'static str,
    pub gpu_cores: &'static str,
    pub os_version: &'static str,
    pub mlx_version: &'static str,
    pub mlx_device: &'static str,
}

const BENCHMARK_HOST_SOURCES: BenchmarkHostSources = BenchmarkHostSources {
    chip: "sysctl -n machdep.cpu.brand_string",
    gpu_cores: "system_profiler SPDisplaysDataType",
    os_version: "sysctl kern.osproductversion (sysinfo System::os_version)",
    mlx_version: "gpu_benchmark.py: mlx.core.__version__, else importlib.metadata.version(\"mlx\")",
    mlx_device: "gpu_benchmark.py: str(mlx.core.default_device())",
};

/// `gpu_benchmark.py`가 stdout에 내는 JSON 한 줄의 스키마. Rust 쪽 결과 구조체와 필드가
/// 겹치지만 분리해 둔다 — 파이썬 출력 형식이 바뀌어도 이 구조체만 갱신하면 되고, 파싱
/// 실패가 어떤 필드 때문인지 컴파일러가 알려준다.
#[derive(Deserialize, Debug)]
struct GpuBenchmarkPythonOutput {
    gflops: f64,
    elapsed_seconds: f64,
    matrix_dim: u32,
    iterations: u32,
    /// 스크립트가 버전을 알아내지 못하면 JSON `null`. 키 자체가 없으면(구버전 스크립트)
    /// 파싱 오류다 — 조용히 "모름"으로 취급하지 않는다.
    mlx_version: Option<String>,
    device: String,
}

/// 스폰·파싱까지 끝난 측정값. 호스트 증거는 아직 붙지 않았다 — [`assemble_benchmark_result`].
#[derive(Debug)]
struct GpuBenchmarkMeasurement {
    python: GpuBenchmarkPythonOutput,
    rust_elapsed_seconds: f64,
}

/// 측정값과 호스트 사실을 결과로 합친다. 순수 함수 — 실패한 호스트 사실은 `None` +
/// 이유가 될 뿐 결과는 항상 만들어진다(측정 자체는 이미 성공했다).
fn assemble_benchmark_result(
    measurement: GpuBenchmarkMeasurement,
    hardware: Result<HardwareSpec, String>,
    os_version: Result<String, String>,
) -> GpuBenchmarkResult {
    let (brand_name, gpu_cores, hardware_spec_error) = match hardware {
        Ok(spec) => (Some(spec.brand_name), spec.gpu_cores, None),
        Err(e) => (None, None, Some(e)),
    };
    let (chip, chip_error) = match brand_name {
        Some(b) if !b.trim().is_empty() => (Some(b.trim().to_string()), None),
        Some(_) => (
            None,
            Some("sysctl machdep.cpu.brand_string returned an empty value".to_string()),
        ),
        None => (None, None),
    };
    // get_hardware_spec가 None으로 뭉뚱그리는 원인(미해석·스폰 실패·비정상 종료·파싱)을
    // 구분할 수 없으므로 원인을 단정하지 않는다.
    let gpu_cores_error = (hardware_spec_error.is_none() && gpu_cores.is_none()).then(|| {
        "GPU core count unavailable from system_profiler SPDisplaysDataType \
         (not run, failed, or not exactly one positive count)"
            .to_string()
    });
    let (os_version, os_version_error) = match os_version {
        Ok(v) if !v.trim().is_empty() => (Some(v.trim().to_string()), None),
        Ok(_) => (None, Some("macOS product version was empty".to_string())),
        Err(e) => (None, Some(e)),
    };
    let python = measurement.python;
    let mlx_version_error = python.mlx_version.is_none().then(|| {
        "gpu_benchmark.py found neither mlx.core.__version__ nor package metadata for mlx"
            .to_string()
    });
    GpuBenchmarkResult {
        gflops: python.gflops,
        matrix_dim: python.matrix_dim,
        iterations: python.iterations,
        python_elapsed_seconds: python.elapsed_seconds,
        rust_elapsed_seconds: measurement.rust_elapsed_seconds,
        host: BenchmarkHostEvidence {
            chip,
            gpu_cores,
            os_version,
            mlx_version: python.mlx_version,
            mlx_device: python.device,
            hardware_spec_error,
            chip_error,
            gpu_cores_error,
            os_version_error,
            mlx_version_error,
            sources: BENCHMARK_HOST_SOURCES,
        },
    }
}

/// macOS 제품 버전. sysinfo(이미 의존성)가 `kern.osproductversion` sysctl을 프로세스 안에서
/// 직접 읽는다 — `sw_vers` 스폰이나 PATH 해석이 없고, 실패하면 sysinfo의 오류가 그대로
/// 이유가 된다. 단일 sysctl 호출이라 async 런타임을 막을 만큼 블로킹하지 않는다.
fn macos_product_version() -> Result<String, String> {
    System::os_version().map_err(|e| format!("Could not read macOS product version: {e}"))
}

const GPU_BENCHMARK_TIMEOUT: Duration = Duration::from_secs(30);

/// 스폰·실행·파싱을 전담하는 AppHandle-비의존 내부 함수 — `check_mlx_env_inner`와 같은
/// 분리 이유다: 유닛 테스트가 `tauri::AppHandle` 없이 실제 venv/스크립트로 이 경로를
/// 직접 검증할 수 있게 한다. 프로덕션 타임아웃은 [`GPU_BENCHMARK_TIMEOUT`] 고정값이고,
/// 이 함수는 그 값을 그대로 전달할 뿐이다 — 타임아웃 자체를 조절해 죽이기를 테스트하려면
/// [`run_gpu_benchmark_inner_with_timeout`]을 쓴다.
async fn run_gpu_benchmark_inner(
    venv_py: &std::path::Path,
    script: &std::path::Path,
) -> Result<GpuBenchmarkMeasurement, String> {
    run_gpu_benchmark_inner_with_timeout(venv_py, script, GPU_BENCHMARK_TIMEOUT).await
}

async fn run_gpu_benchmark_inner_with_timeout(
    venv_py: &std::path::Path,
    script: &std::path::Path,
    timeout: Duration,
) -> Result<GpuBenchmarkMeasurement, String> {
    if !venv_py.is_file() {
        return Err("MLX venv does not exist. Run setup_mlx_env first.".into());
    }
    if !script.is_file() {
        return Err(format!(
            "Could not find the GPU benchmark script: {}",
            script.display()
        ));
    }

    let mut cmd = tokio::process::Command::new(venv_py);
    // `cmd.output()`이 소유한 `Child`는 기본적으로 drop해도 프로세스를 죽이지 않는다 —
    // 아래 `tokio::time::timeout`이 타임아웃으로 이 future를 드롭하면 `kill_on_drop`
    // 없이는 python(및 그 안의 MLX matmul)이 좀비로 남는다.
    cmd.arg(script)
        .env("PATH", augmented_path())
        .kill_on_drop(true);

    let rust_start = Instant::now();
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| {
            format!(
                "GPU benchmark timed out after {}s — the environment may be broken (no fake result returned)",
                timeout.as_secs_f64()
            )
        })?
        .map_err(|e| format!("Failed to launch GPU benchmark script: {e}"))?;
    let rust_elapsed_seconds = rust_start.elapsed().as_secs_f64();

    if !output.status.success() {
        return Err(format!(
            "GPU benchmark script exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .next_back()
        .ok_or_else(|| "GPU benchmark script produced no output".to_string())?;
    let python = parse_gpu_benchmark_output(line)?;

    Ok(GpuBenchmarkMeasurement {
        python,
        rust_elapsed_seconds,
    })
}

fn parse_gpu_benchmark_output(line: &str) -> Result<GpuBenchmarkPythonOutput, String> {
    serde_json::from_str(line)
        .map_err(|e| format!("Failed to parse GPU benchmark output ({line}): {e}"))
}

fn gpu_benchmark_script_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    Ok(resolve_bundled_resource(
        &resource_dir,
        "scripts/mlx/gpu_benchmark.py",
    ))
}

async fn check_gpu_benchmark_admission<'a>(
    state: &'a MlxState,
    guardrails: &GuardrailState,
) -> Result<crate::commands::mlx::BenchmarkReservationGuard<'a>, String> {
    // GitHub #11: claim the benchmark reservation BEFORE the workload snapshot check
    // so there is no window between check and claim; a second concurrent benchmark is refused too.
    let guard = state.claim_benchmark_reservation()?;
    state.check_not_rebuilding("run the GPU benchmark")?; // D60: after the claim, so a rebuild sees it
    state.check_serving_not_changing()?; // same order: a revert claims first, then checks the benchmark

    let training = state
        .training
        .lock()
        .map_err(|e| format!("Cannot check GPU benchmark training slot: {e}"))?
        .as_ref()
        .map(|t| (t.status.clone(), t.pid));
    let serving = state
        .serving
        .lock()
        .map_err(|e| format!("Cannot check GPU benchmark serving slot: {e}"))?
        .as_ref()
        .map(|s| (s.pid, s.port));
    check_workloads(
        training
            .as_ref()
            .map(|(status, pid)| (status.as_str(), *pid)),
        serving,
    )?;

    // D40: reuse the spawn gate after the workload check, with no slot lock across await.
    // The benchmark reservation held in `guard` covers the benchmark lifetime and
    // prevents concurrent training/serving starts.
    check_current_spawn_admission(guardrails).await?;

    Ok(guard)
}

/// 실측 GPU matmul 벤치마크(이슈 #11 축소 스코프). 실행 실패·타임아웃·파싱 불가 시 반드시
/// `Err`를 반환한다 — GFLOPS 0이나 가짜 구조체로 폴백하지 않는다(D22, mistakes-log의
/// 조작된 메트릭 사례들과 같은 실수를 반복하지 않기 위함).
#[tauri::command]
pub async fn run_gpu_benchmark(
    app: tauri::AppHandle,
    state: State<'_, MlxState>,
) -> Result<GpuBenchmarkResult, String> {
    let measurement = {
        let _guard = check_gpu_benchmark_admission(&state, &app.state::<GuardrailState>()).await?;
        let venv_py = crate::commands::mlx::venv_python()?;
        let script = gpu_benchmark_script_path(&app)?;
        run_gpu_benchmark_inner(&venv_py, &script).await?
    };
    // 호스트 사실은 reservation을 놓은 뒤 수집한다: 칩/OS는 측정 중에 바뀌지 않는 정적
    // 사실이라 순서가 증거 가치에 영향이 없고, 캐시가 비어 있으면 `system_profiler`가 수 초
    // 걸려 학습/서빙 시작을 막는 구간을 괜히 늘린다. 측정과 동시에 돌리지도 않는다 —
    // system_profiler의 CPU 사용이 측정값을 오염시킬 수 있다. MLX 버전/디바이스는 측정한
    // 그 프로세스가 직접 보고하므로 이미 `measurement` 안에 있다.
    Ok(assemble_benchmark_result(
        measurement,
        get_hardware_spec().await,
        macos_product_version(),
    ))
}

#[cfg(test)]
mod admission_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-built from the shape of `system_profiler SPDisplaysDataType` on an Apple
    // Silicon Mac (indentation and key spelling as printed); values are illustrative.
    const SP_ONE_GPU: &str = "Graphics/Displays:\n\n    Apple M4 Pro:\n\n      Chipset Model: Apple M4 Pro\n      Type: GPU\n      Bus: Built-In\n      Total Number of Cores: 20\n      Vendor: Apple (0x106b)\n      Metal Support: Metal 3\n";

    #[test]
    fn gpu_core_count_parses_single_gpu() {
        assert_eq!(parse_gpu_core_count(SP_ONE_GPU), Some(20));
    }

    #[test]
    fn gpu_core_count_unknown_is_none_never_a_guess() {
        // Missing line, non-numeric, zero, and empty output are unknown (D22).
        assert_eq!(
            parse_gpu_core_count("Graphics/Displays:\n      Type: GPU\n"),
            None
        );
        assert_eq!(
            parse_gpu_core_count(&SP_ONE_GPU.replace(": 20", ": N/A")),
            None
        );
        assert_eq!(
            parse_gpu_core_count(&SP_ONE_GPU.replace(": 20", ": 0")),
            None
        );
        assert_eq!(parse_gpu_core_count(""), None);
    }

    #[test]
    fn gpu_core_count_ignores_a_second_device_without_a_core_line() {
        let other = format!("{SP_ONE_GPU}\n    Display Adapter:\n      Type: Display\n");
        assert_eq!(parse_gpu_core_count(&other), Some(20));
    }

    #[test]
    fn gpu_core_count_ambiguous_with_two_gpus() {
        let two = format!("{SP_ONE_GPU}\n    Other GPU:\n      Total Number of Cores: 8\n");
        assert_eq!(parse_gpu_core_count(&two), None);
    }

    /// 테스트 cwd는 `src-tauri/` — 저장소 루트는 그 상위다(colima.rs의 `repo_k8s_dir`과
    /// 같은 관례).
    fn repo_gpu_benchmark_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root")
            .join("scripts/mlx/gpu_benchmark.py")
    }

    /// 실제 venv의 실제 파이썬으로 실제 MLX matmul을 돌려 실측 GFLOPS를 얻는다. CI 러너에는
    /// `~/.kubemetal/venv`가 없으므로(이 저장소 관례상 CI가 venv를 갖췄다고 가정하지 않는다)
    /// `#[ignore]`로 표시한다 — 로컬에서 `cargo test -- --ignored`로 실행해 실제 하드웨어
    /// 값을 확인한다.
    #[tokio::test]
    #[ignore = "실제 MLX venv(~/.kubemetal/venv)가 있는 Apple Silicon 기기에서만 실행 가능 — CI 러너엔 venv가 없다"]
    async fn run_gpu_benchmark_inner_produces_real_measurement() {
        let venv_py = crate::commands::mlx::venv_python().expect("HOME must resolve");
        let script = repo_gpu_benchmark_script();

        let measurement = run_gpu_benchmark_inner(&venv_py, &script)
            .await
            .expect("benchmark should succeed on a machine with a working MLX venv");
        let result = assemble_benchmark_result(
            measurement,
            get_hardware_spec().await,
            macos_product_version(),
        );

        // 실측(2026-12-09, M-series + mlx 0.32.5): device는 "Device(gpu, 0)"로 찍힌다.
        assert!(
            result.host.mlx_device.contains("gpu"),
            "matmul must run on the GPU device, got {}",
            result.host.mlx_device
        );
        assert!(result.host.mlx_version.is_some(), "{:?}", result.host);
        assert!(result.host.os_version.is_some(), "{:?}", result.host);
        assert!(result.host.chip.is_some(), "{:?}", result.host);
        assert_eq!(result.matrix_dim, 2048);
        assert_eq!(result.iterations, 20);
        assert!(
            result.gflops > 0.0,
            "GFLOPS must be a real positive measurement"
        );
        assert!(result.python_elapsed_seconds > 0.0);
        assert!(result.rust_elapsed_seconds >= result.python_elapsed_seconds);
    }

    const PY_LINE: &str = r#"{"gflops": 1840.6, "elapsed_seconds": 0.18, "matrix_dim": 2048, "iterations": 20, "mlx_version": "0.32.5", "device": "Device(gpu, 0)"}"#;

    fn measurement(line: &str) -> GpuBenchmarkMeasurement {
        GpuBenchmarkMeasurement {
            python: parse_gpu_benchmark_output(line).expect("valid benchmark line"),
            rust_elapsed_seconds: 0.5,
        }
    }

    fn spec(gpu_cores: Option<u32>) -> HardwareSpec {
        HardwareSpec {
            brand_name: "Apple M4 Max".into(),
            cpu_cores: 16,
            total_memory_gb: 64,
            gpu_cores,
        }
    }

    #[test]
    fn parses_python_output_with_mlx_version() {
        let parsed = parse_gpu_benchmark_output(PY_LINE).unwrap();
        assert_eq!(parsed.mlx_version.as_deref(), Some("0.32.5"));
        assert_eq!(parsed.device, "Device(gpu, 0)");
        assert_eq!(parsed.matrix_dim, 2048);
    }

    #[test]
    fn parses_python_output_with_null_mlx_version() {
        let line = PY_LINE.replace(r#""0.32.5""#, "null");
        let parsed = parse_gpu_benchmark_output(&line).unwrap();
        assert_eq!(parsed.mlx_version, None);
        assert_eq!(parsed.device, "Device(gpu, 0)");
    }

    /// 구버전 스크립트(device 키 없음)는 파싱 오류다 — 빈 디바이스를 지어내지 않는다.
    #[test]
    fn python_output_without_device_is_a_parse_error() {
        let old =
            r#"{"gflops": 1.0, "elapsed_seconds": 0.1, "matrix_dim": 2048, "iterations": 20}"#;
        let err = parse_gpu_benchmark_output(old).unwrap_err();
        assert!(
            err.contains("Failed to parse GPU benchmark output"),
            "{err}"
        );
    }

    #[test]
    fn assembles_full_host_evidence() {
        let result =
            assemble_benchmark_result(measurement(PY_LINE), Ok(spec(Some(40))), Ok("26.2".into()));
        assert_eq!(result.gflops, 1840.6);
        assert_eq!(result.rust_elapsed_seconds, 0.5);
        let host = result.host;
        assert_eq!(host.chip.as_deref(), Some("Apple M4 Max"));
        assert_eq!(host.gpu_cores, Some(40));
        assert_eq!(host.os_version.as_deref(), Some("26.2"));
        assert_eq!(host.mlx_version.as_deref(), Some("0.32.5"));
        assert_eq!(host.mlx_device, "Device(gpu, 0)");
        assert_eq!(host.hardware_spec_error, None);
        assert_eq!(host.chip_error, None);
        assert_eq!(host.gpu_cores_error, None);
        assert_eq!(host.os_version_error, None);
        assert_eq!(host.mlx_version_error, None);
        assert_eq!(host.sources, BENCHMARK_HOST_SOURCES);
    }

    /// get_hardware_spec 실패는 chip/gpu_cores = null + 이유이고, 측정값은 그대로 남는다.
    #[test]
    fn failed_hardware_spec_is_null_with_reason_and_keeps_measurement() {
        let line = PY_LINE.replace(r#""0.32.5""#, "null");
        let result = assemble_benchmark_result(
            measurement(&line),
            Err("sysctl machdep.cpu.brand_string failed: boom".into()),
            Err("Could not read macOS product version: unsupported".into()),
        );
        assert_eq!(result.gflops, 1840.6);
        assert_eq!(result.iterations, 20);
        let host = result.host;
        assert_eq!(host.chip, None);
        assert_eq!(host.gpu_cores, None);
        assert_eq!(
            host.hardware_spec_error.as_deref(),
            Some("sysctl machdep.cpu.brand_string failed: boom")
        );
        // 스펙 전체가 실패했으면 그 이유 하나로 충분하다 — gpu_cores 이유를 따로 꾸미지 않는다.
        assert_eq!(host.gpu_cores_error, None);
        assert_eq!(host.os_version, None);
        assert!(host.os_version_error.unwrap().contains("unsupported"));
        assert_eq!(host.mlx_version, None);
        assert!(host.mlx_version_error.is_some());
        assert_eq!(host.mlx_device, "Device(gpu, 0)");
    }

    #[test]
    fn unknown_gpu_cores_with_valid_spec_carries_its_own_reason() {
        let result =
            assemble_benchmark_result(measurement(PY_LINE), Ok(spec(None)), Ok(" ".into()));
        let host = result.host;
        assert_eq!(host.chip.as_deref(), Some("Apple M4 Max"));
        assert_eq!(host.gpu_cores, None);
        assert!(host.gpu_cores_error.unwrap().contains("system_profiler"));
        assert_eq!(host.chip_error, None);
        assert_eq!(host.hardware_spec_error, None);
        assert_eq!(host.os_version, None);
        assert!(host.os_version_error.is_some());
    }

    #[test]
    fn blank_chip_is_null_with_reason() {
        let mut blank = spec(Some(40));
        blank.brand_name = "  ".into();
        let host =
            assemble_benchmark_result(measurement(PY_LINE), Ok(blank), Ok("26.2".into())).host;
        assert_eq!(host.chip, None);
        assert!(host.chip_error.unwrap().contains("empty"));
        assert_eq!(host.hardware_spec_error, None);
        assert_eq!(host.gpu_cores, Some(40));
    }

    /// 다음 슬라이스(MLflow params)가 기대는 직렬화 키를 고정한다.
    #[test]
    fn host_evidence_serializes_with_stable_snake_case_keys() {
        let result =
            assemble_benchmark_result(measurement(PY_LINE), Ok(spec(Some(40))), Ok("26.2".into()));
        let json = serde_json::to_value(&result).unwrap();
        let host = json["host"].as_object().unwrap();
        for key in [
            "chip",
            "gpu_cores",
            "os_version",
            "mlx_version",
            "mlx_device",
            "sources",
        ] {
            assert!(host.contains_key(key), "missing host.{key}");
        }
        assert_eq!(json["host"]["gpu_cores"], 40);
        assert!(json["host"]["hardware_spec_error"].is_null());
    }

    /// 존재하지 않는 스크립트 경로는 스폰조차 시도하지 않고 즉시 Err여야 한다 — 가짜
    /// 결과로 폴백하면 안 된다(D22).
    ///
    /// `venv_py`는 반드시 실존하는 파일이어야 한다 — venv 존재 검사가 스크립트 검사보다
    /// 먼저라, `crate::commands::mlx::venv_python()`을 그대로 쓰면 venv가 없는 CI
    /// 러너에서는 "venv 없음" 분기로 통과해버려 이 테스트가 검증하려는 "스크립트 없음"
    /// 분기를 실제로는 한 번도 거치지 않는다(틀린 이유로 통과). 임시 파일로 venv_py
    /// 검사만 통과시키고 스크립트 경로만 없앤다.
    #[tokio::test]
    async fn run_gpu_benchmark_inner_errors_on_missing_script() {
        let fake_venv_py =
            std::env::temp_dir().join(format!("kubemetal-fake-venv-py-{}", std::process::id()));
        std::fs::write(&fake_venv_py, "").expect("write fake venv_py marker file");
        let missing = PathBuf::from("/nonexistent/gpu_benchmark.py");

        let result = run_gpu_benchmark_inner(&fake_venv_py, &missing).await;
        let err = result.expect_err("missing script must error, not fabricate a result");
        assert!(
            err.contains("Could not find the GPU benchmark script"),
            "expected the script-missing error, got: {err}"
        );

        let _ = std::fs::remove_file(&fake_venv_py);
    }

    /// `tokio::time::timeout`이 타임아웃으로 `cmd.output()` future를 드롭해도, 스폰된
    /// 자식 프로세스가 좀비로 남으면 안 된다 — `kill_on_drop(true)`가 실제로 죽이는지
    /// 확인한다. `/bin/sh`로 짧은 셸 스크립트를 돌리며(파이썬/venv 불필요, CI에서도
    /// 그대로 동작), 스크립트가 자기 PID를 마커 파일에 적은 뒤 `exec sleep`으로
    /// 이어받아(같은 PID) 오래 잠들게 한다. 아주 짧은 타임아웃으로 강제 종료시킨 다음,
    /// 그 PID가 실제로 죽었는지 `kill -0`으로 확인한다.
    #[tokio::test]
    async fn hung_benchmark_process_is_killed_on_timeout() {
        use crate::test_wait::HANG_LIMIT;
        let tmp_dir = std::env::temp_dir().join(format!(
            "kubemetal-gpu-benchmark-timeout-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
        let marker_path = tmp_dir.join("pid");
        let script_path = tmp_dir.join("sleepy.sh");
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 300\n",
                marker_path.display()
            ),
        )
        .expect("write sleepy.sh");

        let venv_py = PathBuf::from("/bin/sh");
        // 타임아웃은 sh가 pid를 기록한 뒤에 가상 시계로 만료시킨다(#359). 루프가 계속
        // yield하는 동안에는 시계가 저절로 넘어가지 않는다.
        let timeout = Duration::from_secs(3600);
        tokio::time::pause();
        let mut run = std::pin::pin!(run_gpu_benchmark_inner_with_timeout(
            &venv_py,
            &script_path,
            timeout
        ));
        let started = std::time::Instant::now();
        let pid: u32 = loop {
            tokio::select! {
                biased;
                result = &mut run => panic!("ended before the timeout: {:?}", result.err()),
                () = tokio::task::yield_now() => {}
            }
            let written = std::fs::read_to_string(&marker_path).unwrap_or_default();
            if let Some(pid) = written.strip_suffix('\n') {
                break pid.parse().expect("marker file must contain a pid");
            }
            assert!(
                started.elapsed() < HANG_LIMIT,
                "sleepy.sh never wrote its pid"
            );
        };
        tokio::time::advance(timeout).await;
        tokio::time::resume();
        let result = tokio::time::timeout(HANG_LIMIT, run)
            .await
            .expect("the timeout did not end the run");
        let err = result.expect_err("a timeout on a sleeping process must error");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        // 킬 직후엔 좀비로 남아 kill -0이 성공할 수 있으므로 죽을 때까지 재확인한다. sleep 300보다
        // 훨씬 짧게 기다리므로 자연 종료가 킬로 오인되지 않는다.
        crate::test_wait::eventually("benchmark process killed (kill_on_drop)", || {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("kill -0 should run")
                .success();
            (!alive).then_some(())
        })
        .await;

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    /// 이 테스트는 발열 값이 **실제로 읽히는지**를 확인한다. CLI 경로가 전부 비어 있는
    /// 것을 실측으로 확인하고 objc로 넘어온 것이므로, 여기서 None이 나오면 그 전제가
    /// 깨졌다는 뜻이고 UI에 "미상"만 뜨게 된다.
    #[test]
    fn thermal_state_is_actually_readable() {
        let state = read_thermal_state();
        assert!(
            state.is_some(),
            "Failed to read NSProcessInfo.thermalState — there is no CLI fallback, so \
             thermal display breaks entirely"
        );
        assert!(
            ["nominal", "fair", "serious", "critical"].contains(&state.as_deref().unwrap()),
            "Unexpected thermal state: {state:?}"
        );
    }

    /// 실측 출력 픽스처. 이 파서는 형태를 잘못 가정해 메모리를 영원히 0으로 보고했고,
    /// 사용률이 정상이라 경고조차 뜨지 않았다 — 실기기에서만 드러나는 종류였다.
    /// 픽스처는 그 형태(한 줄 딕셔너리 + 같은 줄의 `(driver)` 키)를 고정한다.
    const FIXTURE: &str = include_str!("../../tests/fixtures/ioreg-ioaccelerator.txt");

    #[test]
    fn parses_real_ioreg_output() {
        let (pct, mem) = parse_ioreg_accelerator(FIXTURE);
        assert_eq!(pct, Some(30.0), "Device Utilization %를 읽지 못했다");
        assert_eq!(mem, Some(939048960.0), "In use system memory를 읽지 못했다");
    }

    /// 회귀 방지의 핵심. `(driver)` 변종이 실제 값과 **같은 줄**에 있어도 실제 값을 읽어야
    /// 하고, 0인 `(driver)` 값을 집어오면 안 된다.
    #[test]
    fn driver_variant_on_same_line_does_not_shadow_real_memory() {
        let line = r#"  "PerformanceStatistics" = {"In use system memory (driver)"=0,"Device Utilization %"=7,"In use system memory"=1302069248}"#;
        let (pct, mem) = parse_ioreg_accelerator(line);
        assert_eq!(pct, Some(7.0));
        assert_eq!(
            mem,
            Some(1302069248.0),
            "`(driver)`=0을 실제 값으로 착각했거나 메모리 분기가 통째로 막혔다"
        );
    }

    /// 키 이름이 값 없이 등장하는 자리(IOReportLegend의 채널 목록)에 낚이면 안 된다.
    #[test]
    fn key_without_value_is_not_matched() {
        let legend = r#"  "IOReportLegend" = ({"IOReportChannels"=((2,6442450945,"In use system memory"))})"#;
        assert_eq!(parse_ioreg_accelerator(legend), (None, None));
    }

    /// 실제 `ioreg`를 다시 읽는다. 픽스처는 "이 형태를 이렇게 읽는다"만 보장하고, 이 기기의
    /// 실제 출력이 여전히 그 형태인지는 별개 사실이다 — 틀어지면 화면이 0을 조용히 띄운다.
    ///
    /// 단정하는 것은 **"출력에 있는 필드는 반드시 읽힌다"** 이지 "두 필드가 다 있다"가 아니다.
    /// 후자로 적었다가 CI가 9커밋 동안 빨갛게 죽어 있었다(2026-08-20~21): GitHub macOS
    /// 러너의 가상화 가속기는 `In use system memory`(약 47MB)는 노출하지만 `Device
    /// Utilization %`는 내보내지 않는다. 하드웨어가 무엇을 노출하는지는 이 파서가 보장할 수
    /// 있는 사실이 아니고, 노출된 것을 놓치지 않는 것이 보장할 수 있는 사실이다.
    #[test]
    fn live_ioreg_output_is_still_parseable() {
        let out = std::process::Command::new("/usr/sbin/ioreg")
            .args(["-l", "-d", "1", "-r", "-c", "IOAccelerator"])
            .output();
        let Ok(out) = out else {
            return; // ioreg가 없는 환경이면 이 테스트가 말할 수 있는 것이 없다
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let (pct, mem) = parse_ioreg_accelerator(&text);

        for (key, parsed) in [
            ("Device Utilization %", pct.is_some()),
            ("In use system memory", mem.is_some()),
        ] {
            if text.contains(&format!("{key}\"=")) {
                assert!(
                    parsed,
                    "ioreg 출력에 `{key}\"=`가 있는데 파서가 읽지 못했다 — 형식이 바뀌었다면 \
                     픽스처와 파서를 함께 갱신해야 한다"
                );
            }
        }

        // 두 필드가 모두 없으면 IOAccelerator를 통째로 못 본 것이다 — 그건 파싱 실패와
        // 구분되어야 하므로 여기서 잡는다(가상화 러너도 메모리 한 필드는 내보낸다).
        assert!(
            pct.is_some() || mem.is_some(),
            "ioreg에서 GPU 필드를 하나도 찾지 못했다 (출력 {}바이트) — IOAccelerator 자체가 \
             안 보이는 환경이거나 형식이 바뀌었다",
            out.stdout.len()
        );
    }

    /// 파서가 아니라 **수집 경로 전체**를 본다 — `external_command("ioreg")` 해석,
    /// 실행, 종료코드, 파싱까지. `live_ioreg_output_is_still_parseable`은 절대경로로
    /// ioreg를 직접 부르므로 이 층을 건너뛴다. GUI 번들 앱이 로그인 셸 PATH를 상속하지
    /// 않아 ioreg를 못 찾고 (0.0, 0.0)을 돌려주던 전례가 있다(D5/mistakes-log 2026-07-20).
    ///
    /// 단정은 **두 경로의 일치**다 — 하드웨어가 얼마를 보고하는지가 아니라. 절대값을 걸면
    /// 기기마다 다른 값에 테스트가 매이고(러너의 가상 가속기는 약 47MB, 이 M4 Pro는 약 1GB),
    /// 정작 검사하려는 것(경로 해석이 되는가)과 무관해진다.
    #[tokio::test]
    async fn metal_gpu_metrics_read_through_external_command() {
        // 제품의 1초 타임아웃은 부하가 걸린 호스트에서 정상적으로 "측정 불가"가 된다(#359).
        // 여기서 보는 것은 수집 경로이므로, 끝나지 않는 blocking 작업으로 가상 시계의 자동
        // 진행을 막아 둔다. HANG_LIMIT이 지나면 풀려 타임아웃이 걸린다.
        tokio::time::pause();
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv_timeout(crate::test_wait::HANG_LIMIT));
        let (pct, mem_gb) = get_metal_gpu_metrics().await;
        drop(release);

        // 같은 순간을 두 번 읽을 수는 없으므로(사용률은 매 순간 변한다) 필드의 존재 여부만
        // 맞춘다 — external_command 경로가 깨지면 값이 아니라 **필드가 통째로** 사라진다.
        let direct = std::process::Command::new("/usr/sbin/ioreg")
            .args(["-l", "-d", "1", "-r", "-c", "IOAccelerator"])
            .output();
        let Ok(direct) = direct else { return };
        let text = String::from_utf8_lossy(&direct.stdout);
        let (direct_pct, direct_mem) = parse_ioreg_accelerator(&text);

        if direct_mem.is_some() {
            assert!(
                mem_gb.is_some_and(|g| g > 0.0),
                "절대경로 ioreg는 메모리를 읽는데 external_command 경로는 {mem_gb:?}를 돌려줬다 — \
                 경로 해석이나 스폰이 깨졌다(D5/mistakes-log 2026-07-20의 증상)"
            );
        }
        if direct_pct.is_none() {
            // 이 환경은 사용률을 아예 노출하지 않는다(가상화 러너). 수집 경로도 같아야 한다.
            assert_eq!(
                pct, None,
                "이 환경의 ioreg는 사용률을 내보내지 않는데 수집 경로가 값을 만들어냈다"
            );
        }
    }

    /// 읽지 못한 값은 0이 아니라 None이다 — 0으로 뭉개면 "GPU 유휴"와 구분되지 않는다(D22).
    #[test]
    fn missing_or_malformed_fields_are_none_not_zero() {
        assert_eq!(parse_ioreg_accelerator(""), (None, None));
        assert_eq!(parse_ioreg_accelerator("전혀 관계없는 출력"), (None, None));
        // 값 자리가 비어 있거나 숫자가 아닌 경우
        assert_eq!(
            parse_ioreg_accelerator(r#""Device Utilization %"=,"In use system memory"=abc"#),
            (None, None)
        );
        // 한쪽만 있는 경우 — 나머지는 None으로 남아 호출부가 경고를 낼 수 있어야 한다
        let (pct, mem) = parse_ioreg_accelerator(r#""Device Utilization %"=42"#);
        assert_eq!((pct, mem), (Some(42.0), None));
    }

    /// 손으로 구성한 픽스처(`ioreg-ioaccelerator-util-only-hand-built.txt`) — 실측 캡처가
    /// 아니다. 2026-08-20~21에 실제로 관측된 CI 러너 패턴은 정반대였다: `In use system
    /// memory`는 노출하지만 `Device Utilization %`는 없었다(mistakes-log 2026-08-22). 이
    /// 테스트는 그 역방향 — 사용률은 있고 메모리가 없는 가상 환경에서도 파서가 있는 필드만
    /// 정확히 읽고 없는 필드는 None으로 남기는지 확인한다(D22, 지어낸 값 금지).
    #[test]
    fn hand_built_ci_pattern_reversed_utilization_present_memory_absent() {
        const FIXTURE: &str =
            include_str!("../../tests/fixtures/ioreg-ioaccelerator-util-only-hand-built.txt");
        let (pct, mem) = parse_ioreg_accelerator(FIXTURE);
        assert_eq!(
            pct,
            Some(12.0),
            "존재하는 Device Utilization %를 읽지 못했다"
        );
        assert_eq!(
            mem, None,
            "In use system memory가 없는데 값을 만들어냈다 — 0으로 뭉개면 안 된다(D22)"
        );
    }

    /// 손으로 구성한 raw 값 — 실제 기기에서 관측된 값이 아니다. 애플이 아직 정의하지 않았거나
    /// 이 objc2 바인딩이 모르는 `NSProcessInfoThermalState` raw 값이 들어와도 이름을 지어내지
    /// 않고 None으로 남아야 한다(D22). `NSProcessInfoThermalState`는 `pub NSInteger` 튜플이라
    /// objc 호출 없이 임의 값을 직접 구성해 테스트할 수 있다.
    #[test]
    fn thermal_state_name_returns_none_for_unmapped_raw_value() {
        let unmapped = objc2_foundation::NSProcessInfoThermalState(99);
        assert_eq!(
            thermal_state_name(unmapped),
            None,
            "정의되지 않은 thermal raw 값에 이름을 지어냈다"
        );
    }

    /// 손으로 구성한 값 — 두 필드가 모두 존재하고 값이 0인 경우. "필드가 없음"과 "필드 값이
    /// 0"을 구분하는 기존 로직(D22)이 값 0에서도 여전히 Some(0.0)을 내는지 확인한다 —
    /// missing_or_malformed_fields_are_none_not_zero가 "없으면 None"을 보장한다면, 이
    /// 테스트는 그 반대쪽 "있으면 0이어도 Some"을 보장한다.
    #[test]
    fn hand_built_both_present_but_zero_are_not_confused_with_missing() {
        let line = r#""Device Utilization %"=0,"In use system memory"=0"#;
        let (pct, mem) = parse_ioreg_accelerator(line);
        assert_eq!(
            (pct, mem),
            (Some(0.0), Some(0.0)),
            "값이 0인 필드를 필드 부재(None)와 혼동했다"
        );
    }

    /// 읽기 실패한 백엔드(None)가 0으로 뭉개져 "GPU 유휴"처럼 보이면 안 된다(D22).
    struct FailingBackend;
    impl GpuTelemetryBackend for FailingBackend {
        fn name(&self) -> &'static str {
            "failing"
        }
        async fn read(&self) -> (Option<f32>, Option<f64>) {
            (None, None)
        }
    }

    #[tokio::test]
    async fn failed_backend_read_yields_none_not_zero() {
        let backend = FailingBackend;
        let m = assemble_metrics(16.0, 8.0, 1.0, backend.read().await, None, backend.name());
        assert_eq!(m.gpu_usage_percentage, None);
        assert_eq!(m.gpu_memory_used_gb, None);
    }

    #[test]
    fn zero_utilization_text_parses_as_some_zero() {
        let (pct, mem) = parse_ioreg_accelerator(r#""Device Utilization %"=0"#);
        assert_eq!(pct, Some(0.0));
        assert_eq!(mem, None);
    }

    #[test]
    fn partial_parse_reports_each_field_independently() {
        assert_eq!(gpu_readings(Some(42.0), None), (Some(42.0), None));
        assert_eq!(gpu_readings(None, Some(2147483648.0)), (None, Some(2.0)));
        assert_eq!(gpu_readings(Some(0.0), Some(0.0)), (Some(0.0), Some(0.0)));
    }

    #[test]
    fn gpu_fields_are_omitted_from_json_when_none_and_kept_when_zero() {
        let none = assemble_metrics(16.0, 8.0, 1.0, (None, None), None, "apple_metal");
        let v = serde_json::to_value(&none).unwrap();
        assert!(v.get("gpu_usage_percentage").is_none());
        assert!(v.get("gpu_memory_used_gb").is_none());

        let zero = assemble_metrics(16.0, 8.0, 1.0, (Some(0.0), Some(0.0)), None, "apple_metal");
        let v = serde_json::to_value(&zero).unwrap();
        assert_eq!(v["gpu_usage_percentage"], 0.0);
        assert_eq!(v["gpu_memory_used_gb"], 0.0);
    }

    #[test]
    fn system_metrics_state_surfaces_init_failure_without_zero_fallback() {
        let state = SystemMetricsState(Mutex::new(Err(sysinfo::Error::Unsupported)));
        let err = state
            .read_cpu_memory_with(|| Err(sysinfo::Error::Unsupported))
            .expect_err("sysinfo init failure must propagate rather than fabricate zeros (D22)");
        assert!(
            err.contains("unsupported"),
            "expected underlying sysinfo error in message, got: {err}"
        );
    }

    #[test]
    fn system_metrics_state_retries_after_init_failure_and_replaces_stored_state() {
        let state = SystemMetricsState(Mutex::new(Err(sysinfo::Error::Unsupported)));
        let retry_calls = std::cell::Cell::new(0usize);

        let err = state
            .read_cpu_memory_with(|| {
                retry_calls.set(retry_calls.get() + 1);
                Err(sysinfo::Error::Unsupported)
            })
            .expect_err("failed retry must still surface error (D22)");
        assert_eq!(retry_calls.get(), 1);
        assert!(err.contains("unsupported"), "unexpected error: {err}");

        let (total, used, cpu) = state
            .read_cpu_memory_with(|| {
                retry_calls.set(retry_calls.get() + 1);
                System::new_all()
            })
            .expect("retry with working constructor must recover from initial Err");
        assert_eq!(retry_calls.get(), 2);
        assert!(total > 0.0);
        assert!(used >= 0.0 && used <= total * 2.0);
        assert!(cpu >= 0.0);

        let (total_again, _, _) = state
            .read_cpu_memory_with(|| {
                retry_calls.set(retry_calls.get() + 1);
                panic!("stored Ok(System) must be reused without re-initializing");
            })
            .expect("subsequent reads must reuse stored System");
        assert_eq!(retry_calls.get(), 2);
        assert!(total_again > 0.0);
    }

    #[test]
    fn system_metrics_state_reads_live_host_cpu_and_memory() {
        let state = SystemMetricsState::default();
        let (total, used, cpu) = state
            .read_cpu_memory()
            .expect("macOS host sysinfo System::new_all must succeed");
        assert!(
            total > 0.0,
            "expected positive total_memory_gb, got {total}"
        );
        assert!(used >= 0.0 && used <= total * 2.0);
        assert!(cpu >= 0.0);
    }
}
