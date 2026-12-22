# 03. MVP 설계 — 폴더 구조 및 핵심 코드

**Phase 1 MVP 구축을 위한 Tauri v2 + Rust 백엔드 및 React(TypeScript) 프론트엔드 통합 프로젝트의 폴더 구조와 핵심 코드 설계**입니다. macOS `.app` 번들 실행 환경, `colima` CLI의 출력 특성, wry(WebView) 제약을 반영해 `arch.md` 초안의 결함을 수정했습니다.

---

## 1. 프로젝트 전체 디렉터리 구조

```text
kubemetal/
├── src/                              # Frontend (React + TypeScript + Tailwind)
│   ├── assets/
│   ├── components/
│   │   ├── dashboard/                # 시스템 자원(RAM/CPU) 및 Colima 상태 뷰
│   │   ├── services/                 # MLflow / SeaweedFS 원클릭 프로비저닝 UI
│   │   └── common/                   # 공통 UI 컴포넌트
│   ├── hooks/                        # Tauri IPC 커스텀 훅 (useColima, useMetrics)
│   ├── lib/                          # 순수 로직 (VM 리소스 추천 등)
│   ├── types/                        # Rust 백엔드와 맞춘 TypeScript 타입 정의
│   ├── App.tsx
│   └── main.tsx
├── src-tauri/                        # Backend (Rust Native Control Agent)
│   ├── src/
│   │   ├── main.rs                   # Tauri 실행 엔트리포인트
│   │   ├── lib.rs                    # 핸들러 및 모듈 등록
│   │   ├── commands/                 # Frontend에서 호출하는 tauri::command 모음
│   │   │   ├── mod.rs
│   │   │   ├── colima.rs             # Colima/K3s 클러스터 상태·시작·정지
│   │   │   ├── metrics.rs            # macOS 시스템 자원(RAM/CPU) 측정
│   │   │   └── provision.rs          # MLflow/SeaweedFS/GPU 브리지 매니페스트 적용
│   │   └── services/                 # CLI 래퍼 및 시스템 인터페이스
│   │       ├── process.rs            # CLI 절대경로 탐색 + tokio 비동기 실행기
│   │       └── sysinfo.rs            # sysinfo State 초기화 헬퍼
│   ├── capabilities/
│   │   └── default.json              # Tauri v2 권한 설정 (dialog 포함)
│   ├── tauri.conf.json               # Tauri v2 앱 설정
│   └── Cargo.toml                    # Rust 의존성 설정
├── scripts/                          # 로컬 인프라 스크립트 및 매니페스트
│   └── k8s/
│       ├── mlflow-deployment.yaml    # K8s 배포용 MLflow 서버
│       ├── seaweedfs-deployment.yaml # K8s 배포용 SeaweedFS 스토리지
│       └── mac-gpu-bridge.yaml       # 호스트 MLX 서빙으로의 ExternalName 별칭
├── package.json
└── tsconfig.json
```

---

## 2. 백엔드 핵심 파일 설계 (Rust / Tauri v2)

### `src-tauri/Cargo.toml`

```toml
[package]
name = "kubemetal"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["staticlib", "cdylib", "rlib"]

[build-dependencies]
tauri-build = { version = "2.0.0", features = [] }

[dependencies]
tauri = { version = "2.0.0", features = [] }
tauri-plugin-dialog = "2.0.0"       # alert() 대체용 (D8)
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
tokio = { version = "1", features = ["full"] }
sysinfo = "0.30"                     # macOS RAM/CPU 모니터링
```
> Tauri v2 표준 구조를 따라 `src/lib.rs`에 `run()`을 두고 `src/main.rs`는 `fn main() { kubemetal_lib::run(); }`만 호출하는 얇은 바이너리 엔트리포인트로 유지한다.

### `src-tauri/tauri.conf.json`

```json
{
  "$schema": "https://schema.tauri.app/config/2",
  "productName": "kubemetal",
  "identifier": "com.dasomel.kubemetal",
  "build": {
    "beforeDevCommand": "pnpm dev",
    "beforeBuildCommand": "pnpm build",
    "frontendDist": "../dist",
    "devUrl": "http://localhost:5173"
  },
  "app": {
    "windows": [{ "title": "KubeMetal", "width": 1200, "height": 800 }]
  },
  "bundle": {
    "active": true,
    "targets": ["app", "dmg"],
    "resources": ["scripts/k8s/*"]
  },
  "plugins": {}
}
```
> `bundle.resources`에 `scripts/k8s/*`를 등록해야 `provision_mlops_stack`의 `resource_dir()` 조회가 dev/번들 양쪽에서 매니페스트를 찾을 수 있다.

### `src-tauri/src/services/process.rs`

```rust
use std::path::PathBuf;

/// macOS .app 번들은 로그인 셸의 PATH를 상속하지 않는다.
/// Homebrew/시스템 설치 경로를 직접 탐색해 실행 파일의 절대경로를 찾는다. (D5)
const SEARCH_PATHS: [&str; 3] = [
    "/opt/homebrew/bin", // Apple Silicon Homebrew
    "/usr/local/bin",    // Intel Homebrew / 수동 설치
    "/usr/bin",
];

pub fn resolve_cli_path(bin: &str) -> Result<PathBuf, String> {
    for dir in SEARCH_PATHS {
        let candidate = PathBuf::from(dir).join(bin);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "'{bin}' 실행 파일을 찾을 수 없습니다. Homebrew로 설치되어 있는지 확인하세요."
    ))
}
```

### `src-tauri/src/commands/colima.rs`

```rust
use serde::{Deserialize, Serialize};
use crate::services::process::{colima_command, colima_context, resolve_cli_path};

/// colima 0.10.x `status --json` 실측 스키마: 기동 중일 때만 exit 0 + stdout에
/// 평면 JSON({"kubernetes":true,...})을 출력하고, 미기동이면 exit 1 + stdout 없음.
/// "status" 필드는 존재하지 않는다 — 기동 여부는 파싱 성공 자체로 판별한다.
#[derive(Debug, Deserialize)]
struct ColimaStatusRaw {
    #[serde(default)]
    kubernetes: bool,
}

#[derive(Debug, Serialize)]
pub struct ClusterStatus {
    pub is_running: bool,
    pub kubernetes_active: bool,
    pub mlflow_ready: bool,
    pub seaweedfs_ready: bool,
}

#[tauri::command]
pub async fn get_cluster_status() -> Result<ClusterStatus, String> {
    // colima는 logrus 로그를 stderr로, 상태 정보는 stdout에 JSON으로 출력한다.
    // 문자열 매칭 대신 --json + serde_json 파싱을 사용한다. (D6)
    let output = colima_command()?
        .args(["status", "--json"])
        .output()
        .await
        .map_err(|e| format!("colima 실행 실패: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    // 미기동이면 exit 1 + stdout 없음 → STOPPED로 조기 반환 (실측: colima 0.10.3)
    let raw: Option<ColimaStatusRaw> = if output.status.success() {
        serde_json::from_str(&stdout).ok()
    } else {
        None
    };

    let Some(raw) = raw else {
        return Ok(ClusterStatus {
            is_running: false,
            kubernetes_active: false,
            mlflow_ready: false,
            seaweedfs_ready: false,
        });
    };

    let is_running = true; // exit 0 + JSON 출력 = 기동 중
    let kubernetes_active = raw.kubernetes;

    // kubernetes_active일 때만 배포 상태를 조회한다 (D3 정합: get_cluster_status가
    // MLflow/SeaweedFS 파드 헬스체크까지 리턴). kubectl get deploy -n default -o json을
    // 파싱해 availableReplicas > 0 여부로 준비 상태를 판정하는 간단 스케치.
    let (mlflow_ready, seaweedfs_ready) = if kubernetes_active {
        let kubectl = resolve_cli_path("kubectl")?;
        let deploy_out = tokio::process::Command::new(&kubectl)
            .args(["--context", colima_context(), "get", "deploy", "-n", "default", "-o", "json"])
            .output()
            .await
            .map_err(|e| format!("kubectl get deploy 실패: {e}"))?;
        let json: serde_json::Value =
            serde_json::from_slice(&deploy_out.stdout).unwrap_or(serde_json::json!({"items": []}));
        let items = json["items"].as_array().cloned().unwrap_or_default();
        let is_ready = |name: &str| {
            items.iter().any(|d| {
                d["metadata"]["name"].as_str() == Some(name)
                    && d["status"]["availableReplicas"].as_u64().unwrap_or(0) > 0
            })
        };
        (is_ready("mlflow"), is_ready("seaweedfs"))
    } else {
        (false, false)
    };

    Ok(ClusterStatus { is_running, kubernetes_active, mlflow_ready, seaweedfs_ready })
}

#[tauri::command]
pub async fn start_cluster(cpu: u32, memory: u32) -> Result<String, String> {

    // 프론트 입력을 신뢰하지 않는다: 감지된 호스트 RAM 기준 D4 상한으로 memory를,
    // 호스트 코어 수 기준으로 cpu를 clamp한다 (조작된/오래된 프론트 값 방어).
    let mut sys = sysinfo::System::new_all();
    sys.refresh_memory();
    sys.refresh_cpu_usage();
    let host_ram_gb = sys.total_memory() / 1024 / 1024 / 1024;
    let host_cores = sys.cpus().len().max(1) as u32;
    let max_memory_gb: u64 = match host_ram_gb {
        0..=23 => 4,
        24..=55 => 8,
        _ => 12,
    };
    let memory = memory.min(max_memory_gb as u32).max(1);
    let cpu = cpu.clamp(1, host_cores);

    // colima start는 VM 최초 부팅 시 수 분이 걸릴 수 있어, 블로킹 std::process 대신
    // tokio::process를 사용해 Tokio 워커 스레드를 점유하지 않는다. (D7)
    let output = colima_command()?
        .args([
            "start",
            "--cpu", &cpu.to_string(),
            "--memory", &memory.to_string(),
            "--vm-type=vz",
            "--mount-type=virtiofs",
            "--kubernetes",
        ])
        .output()
        .await
        .map_err(|e| format!("colima start 실행 실패: {e}"))?;

    if output.status.success() {
        Ok("Colima K8s 클러스터가 시작되었습니다.".into())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}

#[tauri::command]
pub async fn stop_cluster() -> Result<String, String> {
    let output = colima_command()?
        .arg("stop")
        .output()
        .await
        .map_err(|e| format!("colima stop 실행 실패: {e}"))?;

    if output.status.success() {
        Ok("Colima 클러스터가 정지되었습니다.".into())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}
```

### 2.1 포트포워드 매니저 (`src-tauri/src/commands/port_forward.rs`)

FR-02.2의 MLflow(5001→5000)·SeaweedFS(8333/8888) 포트포워딩은 `kubectl port-forward`를 앱이 관리하는 자식 프로세스로 spawn하고, `Child` 핸들을 `tauri::State`로 추적해 `stop_cluster`나 앱 종료 시 반드시 정리한다.

```rust
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::process::Child;
use tauri::State;
use crate::services::process::{colima_command, colima_context, resolve_cli_path};

#[derive(Default)]
pub struct PortForwardState(pub Mutex<HashMap<&'static str, Child>>);

#[tauri::command]
pub async fn start_port_forward(state: State<'_, PortForwardState>) -> Result<String, String> {
    let kubectl = resolve_cli_path("kubectl")?;
    let jobs: [(&str, &str, &str); 3] = [
        ("mlflow", "svc/mlflow", "5001:5000"),
        ("seaweedfs-s3", "svc/seaweedfs", "8333:8333"),
        ("seaweedfs-filer", "svc/seaweedfs", "8888:8888"),
    ];
    let mut guard = state.0.lock().map_err(|e| e.to_string())?;
    for (key, svc, ports) in jobs {
        let child = tokio::process::Command::new(&kubectl)
            .args(["--context", colima_context(), "port-forward", "-n", "default", svc, ports])
            .spawn()
            .map_err(|e| format!("port-forward({key}) 실행 실패: {e}"))?;
        guard.insert(key, child);
    }
    Ok("포트포워딩이 시작되었습니다.".into())
}

#[tauri::command]
pub async fn stop_port_forward(state: State<'_, PortForwardState>) -> Result<String, String> {
    let mut guard = state.0.lock().map_err(|e| e.to_string())?;
    for (_, mut child) in guard.drain() {
        let _ = child.kill().await;
    }
    Ok("포트포워딩이 정지되었습니다.".into())
}
```

`stop_cluster`는 colima 정지 직전에 `stop_port_forward`와 동일한 정리 로직을 호출하도록 확장하고, `lib.rs`에서는 `tauri::Window`의 `on_window_event`(또는 `RunEvent::ExitRequested`)에서도 같은 정리를 수행해 앱 종료 시 고아 프로세스가 남지 않도록 한다.

### `src-tauri/src/commands/metrics.rs`

```rust
use std::sync::Mutex;
use serde::Serialize;
use sysinfo::System;
use tauri::State;

#[derive(Serialize)]
pub struct SystemMetrics {
    pub total_memory_gb: f64,
    pub used_memory_gb: f64,
    pub memory_usage_percentage: f32,
    pub cpu_usage_percentage: f32,
}

#[tauri::command]
pub fn get_system_metrics(state: State<'_, Mutex<System>>) -> Result<SystemMetrics, String> {
    // 매 호출마다 System::new_all()을 생성하면 초기 스냅샷 비용이 반복된다.
    // 앱 시작 시 1회 생성한 State를 재사용하고 refresh만 수행한다. (D9)
    let mut sys = state.lock().map_err(|e| e.to_string())?;
    sys.refresh_memory();
    sys.refresh_cpu_usage();

    let total = sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
    let used = sys.used_memory() as f64 / 1024.0 / 1024.0 / 1024.0;

    Ok(SystemMetrics {
        total_memory_gb: (total * 100.0).round() / 100.0,
        used_memory_gb: (used * 100.0).round() / 100.0,
        memory_usage_percentage: ((used / total * 100.0) as f32 * 10.0).round() / 10.0,
        // sysinfo 0.30 API 기준 전역 CPU 사용률 조회는 global_cpu_info().cpu_usage()를 사용한다.
        cpu_usage_percentage: (sys.global_cpu_info().cpu_usage() * 10.0).round() / 10.0,
    })
}
```
> Phase 1은 sysinfo 기반 RAM/CPU만 측정한다. Metal GPU 사용률(`powermetrics`)은 root 권한이 필요해 Phase 3의 선택 기능으로 분리하며, 본 문서의 구현 대상이 아니다. (D2)

### `src-tauri/src/commands/provision.rs`

```rust
use tauri::Manager;
use crate::services::process::{colima_command, colima_context, resolve_cli_path};

const MANIFESTS: [&str; 3] = [
    "scripts/k8s/mlflow-deployment.yaml",
    "scripts/k8s/seaweedfs-deployment.yaml",
    "scripts/k8s/mac-gpu-bridge.yaml",
];

#[tauri::command]
pub async fn provision_mlops_stack(app: tauri::AppHandle) -> Result<String, String> {
    let kubectl = resolve_cli_path("kubectl")?;
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;

    for manifest in MANIFESTS {
        let path = resource_dir.join(manifest);
        // 사용자가 다른 kubectl 컨텍스트를 기본으로 설정해 두었을 경우 매니페스트가
        // 엉뚱한 클러스터에 적용되는 것을 막기 위해 --context <derived-managed-context>를 항상 명시한다.
        let output = tokio::process::Command::new(&kubectl)
            .args(["--context", colima_context(), "apply", "-f"])
            .arg(&path)
            .output()
            .await
            .map_err(|e| format!("kubectl apply 실패({manifest}): {e}"))?;

        if !output.status.success() {
            return Err(format!(
                "{manifest} 적용 실패: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }

    Ok("MLflow / SeaweedFS / GPU 브리지 매니페스트가 적용되었습니다.".into())
}
```
> `run_mlx_finetune`, `kill_mlx_process`는 명령 이름과 시그니처만 예약하고, 상세 구현은 Phase 이후 범위로 둔다. (D3)

**`provision_mlops_stack` 실행 전제**
1. `tauri.conf.json`의 `bundle > resources`에 `scripts/k8s/`를 등록해야 한다 — dev(`tauri dev`)와 번들(`.app`) 양쪽에서 `resource_dir()`이 매니페스트 경로를 해석할 수 있어야 하기 때문이다 (§2 `tauri.conf.json` 스니펫 참조).
2. 모든 kubectl 호출에는 `--context <derived-managed-context>`를 명시한다 — 사용자의 기본 kubectl 컨텍스트가 다른 클러스터를 가리키고 있을 때 매니페스트가 잘못 적용되는 사고를 방지한다.
3. 매니페스트는 별도 네임스페이스를 생성하지 않고 `default` 네임스페이스를 사용한다.

### `src-tauri/src/lib.rs`

```rust
mod commands;
mod services;

use std::sync::Mutex;
use sysinfo::System;

use commands::colima::{get_cluster_status, start_cluster, stop_cluster};
use commands::metrics::get_system_metrics;
use commands::port_forward::{start_port_forward, stop_port_forward, PortForwardState};
use commands::provision::provision_mlops_stack;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Mutex::new(System::new_all()))
        .manage(PortForwardState::default())
        .invoke_handler(tauri::generate_handler![
            get_system_metrics,
            get_cluster_status,
            start_cluster,
            stop_cluster,
            provision_mlops_stack,
            start_port_forward,
            stop_port_forward,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
```

### `src-tauri/capabilities/default.json`

```json
{
  "$schema": "../gen/schemas/desktop-schema.json",
  "identifier": "default",
  "windows": ["main"],
  "permissions": [
    "core:default",
    "dialog:default"
  ]
}
```

### `scripts/k8s/mac-gpu-bridge.yaml`

```yaml
apiVersion: v1
kind: Service
metadata:
  name: mac-gpu-service
  namespace: default
spec:
  type: ExternalName
  externalName: host.lima.internal
  # ports 필드는 의도적으로 생략한다: ExternalName은 DNS CNAME 별칭일 뿐이며
  # 포트 프록시/포워딩을 수행하지 않는다. 클라이언트는 대상 포트(예: :8080)를
  # 직접 지정해 접근해야 한다. (D10)
  # Colima/vz는 Lima 기반이므로 Docker Desktop 전용 호스트 별칭이 아닌
  # host.lima.internal을 사용한다.
```

---

## 3. 프론트엔드 핵심 파일 설계 (React / TypeScript)

### `src/hooks/useColima.ts`

```typescript
import { useState, useEffect, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message } from '@tauri-apps/plugin-dialog';

export interface ClusterStatus {
  is_running: boolean;
  kubernetes_active: boolean;
  mlflow_ready: boolean;
  seaweedfs_ready: boolean;
}

export function useColima() {
  const [status, setStatus] = useState<ClusterStatus | null>(null);
  const [loading, setLoading] = useState(false);

  const fetchStatus = useCallback(async () => {
    try {
      setStatus(await invoke<ClusterStatus>('get_cluster_status'));
    } catch (err) {
      console.error('클러스터 상태 로드 오류:', err);
    }
  }, []);

  const startCluster = useCallback(async (cpu: number, memory: number) => {
    setLoading(true);
    try {
      await invoke('start_cluster', { cpu, memory });
      await fetchStatus();
    } catch (err) {
      // wry(WebView)는 브라우저 alert()을 지원하지 않으므로
      // Tauri dialog 플러그인의 message()로 대체한다. (D8)
      await message(`클러스터 구동 실패: ${err}`, { title: 'KubeMetal', kind: 'error' });
    } finally {
      setLoading(false);
    }
  }, [fetchStatus]);

  useEffect(() => {
    fetchStatus();
    // FR-01.3은 갱신 주기를 고정하지 않는다 — 클러스터 상태는 초 단위로 급변하지
    // 않으므로 5s 폴링을 채택한다 (메트릭은 useMetrics에서 별도로 1s 주기 사용).
    const interval = setInterval(fetchStatus, 5000);
    return () => clearInterval(interval);
  }, [fetchStatus]);

  return { status, loading, startCluster, refresh: fetchStatus };
}
```

### `src/hooks/useMetrics.ts`

```typescript
import { useState, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';

export interface SystemMetrics {
  total_memory_gb: number;
  used_memory_gb: number;
  memory_usage_percentage: number;
  cpu_usage_percentage: number;
}

export function useMetrics(intervalMs = 1000) { // NFR-02: UI 메트릭 갱신 주기 1000ms
  const [metrics, setMetrics] = useState<SystemMetrics | null>(null);

  useEffect(() => {
    let alive = true;
    const tick = async () => {
      try {
        const res = await invoke<SystemMetrics>('get_system_metrics');
        if (alive) setMetrics(res);
      } catch (err) {
        console.error('시스템 메트릭 로드 오류:', err);
      }
    };
    tick();
    const id = setInterval(tick, intervalMs);
    return () => { alive = false; clearInterval(id); };
  }, [intervalMs]);

  return metrics;
}
```

### `src/lib/recommendVmResources.ts`

```typescript
export interface VmResources {
  cpu: number;
  memoryGb: number;
}

// 감지된 전체 RAM(total_memory_gb) 기준 VM 기본 사양 자동 산정.
// 16GB→VM 4GB/2CPU, 32~48GB→8GB/4CPU, 64GB+→12GB/6CPU (D4)
export function recommendVmResources(totalMemoryGb: number): VmResources {
  if (totalMemoryGb >= 64) return { cpu: 6, memoryGb: 12 };
  if (totalMemoryGb >= 32) return { cpu: 4, memoryGb: 8 };
  return { cpu: 2, memoryGb: 4 }; // 16GB급 기본 구성
}
```

### `src/components/dashboard/ClusterControl.tsx`

```tsx
import React from 'react';
import { useColima } from '../../hooks/useColima';
import { useMetrics } from '../../hooks/useMetrics';
import { recommendVmResources } from '../../lib/recommendVmResources';

export const ClusterControl: React.FC = () => {
  const { status, loading, startCluster } = useColima();
  const metrics = useMetrics();
  const { cpu, memoryGb } = metrics
    ? recommendVmResources(metrics.total_memory_gb)
    : { cpu: 2, memoryGb: 4 };

  return (
    <div className="p-6 bg-slate-900 text-white rounded-xl shadow-md border border-slate-800">
      <h2 className="text-xl font-bold mb-4 flex items-center gap-2">
        <span>⚙️</span> Colima K8s Control
      </h2>

      <div className="mb-6 flex items-center gap-2">
        <span className="text-sm text-slate-400">클러스터 상태:</span>
        <span className={`px-2 py-1 text-xs rounded-full font-semibold ${
          status?.is_running ? 'bg-green-500/20 text-green-400' : 'bg-red-500/20 text-red-400'
        }`}>
          {status?.is_running ? 'RUNNING (vz)' : 'STOPPED'}
        </span>
      </div>

      <button
        onClick={() => startCluster(cpu, memoryGb)}
        disabled={loading || status?.is_running || !metrics}
        className="w-full py-2.5 bg-blue-600 hover:bg-blue-500 disabled:bg-slate-700 text-white font-medium rounded-lg transition-colors"
      >
        {loading
          ? '클러스터 구동 중...'
          : `Apple vz 기반 K8s 스타트 (${cpu} CPU / ${memoryGb}GB, 전체 ${metrics?.total_memory_gb ?? '-'}GB 기준 자동 산정)`}
      </button>
    </div>
  );
};
```

---

## 4. 설계 결정 및 주의사항

| ID | 결정 |
|----|------|
| D1 | (2026-07-25 개정) 포트: MLflow 5001(호스트 포워딩, AirPlay가 5000 점유), SeaweedFS Filer UI 8888, S3 API 8333, 서빙 8080(`suggest_serving_port`가 8080~8099를 순회), Prefect 서버 4200(D19), **kagent UI 8090**. kagent UI를 8080으로 포워딩하면 모델 서빙과 정면 충돌한다 — `make forward`는 `8090:8080`으로 매핑하고 UI 링크(`KagentOpsView`, 파이프라인 스테이지)도 `http://127.0.0.1:8090`을 쓴다(서빙 URL과 마찬가지로 `localhost` 금지, mistakes-log 2026-07-21).  **(2026-08-06 개정 — 이 표는 "우리가 쓰기로 한 포트"이지 "비어 있는 포트"가 아니다.)** 실측: 무관한 로컬 Docker 컨테이너 둘이 이 표의 포트를 점유하고 있었다 — `narwhal-airgap-registry`가 5001(MLflow), `egov-compat-checker`가 8080(서빙). 둘 다 IPv6 와일드카드(`*:포트`)에 바인딩하는데, 이는 더 구체적인 리스너가 없을 때 IPv4 루프백 연결까지 받아간다. 즉 **포트가 열려 있다고 해서 우리 서비스가 아니다** — `kubectl port-forward`가 127.0.0.1에 더 구체적으로 바인딩하면 우리 것이 이기지만, 포워드가 죽는 순간 남의 컨테이너가 같은 주소를 조용히 이어받는다. 그래서 헬스 판정은 "응답이 오는가"가 아니라 "기대한 서비스가 200으로 답하는가"여야 한다(`check_health`가 200을 요구하도록 수정, `check_serving_health`가 이미 쓰던 기준과 통일). 같은 이유로 모든 로컬 URL은 `127.0.0.1`이며 `localhost`를 쓰지 않는다 — macOS에서 `localhost`는 `::1`로 먼저 풀리고, 그 주소 대역이 바로 저 컨테이너들이 잡고 있는 곳이다. **(2026-08-06 개정 2 — 표의 숫자는 우선 시도값이지 배정 결과가 아니다.)** 위 사실의 귀결로, 고정 포트를 전제하면 남이 그 포트를 쥔 환경에서 앱이 통째로 어긋난다. 이제 `services/ports.rs`가 (키 → 우선 포트, 대체 범위) 표와 **실제 배정 결과**를 함께 소유하고, 포워딩·서빙 모두 기동 직전에 비어 있는지 검사해 막혀 있으면 범위 안의 다음 포트를 잡는다. 탐지는 `0.0.0.0`과 `127.0.0.1` **양쪽** 바인딩을 요구한다 — 루프백만 보면 와일드카드로 잡은 프로세스를 "비어 있음"으로 오판한다(`is_port_free_detects_wildcard_holder` 테스트가 이 회귀를 고정한다). 소비자는 상수를 버리고 `ports::local_url(key)`에서 파생하며(`access.rs`·`prefect.rs`·`modelhub.rs`·`rag.rs`·`data_ingest.rs`), 프런트는 `get_service_access`의 `url`과 새 `get_host_ports`로 링크를 만든다 — 컴포넌트에 숫자를 박아두면 대체 포트가 잡혔을 때 링크만 조용히 옛 곳을 가리킨다. 자식 파이썬 프로세스는 Rust가 이미 `--remote-url`/`PREFECT_API_URL`을 명시로 넘기므로 자동으로 따라온다. 포워딩 배정은 반드시 **기존 포워드 정리(reap) 이후**에 하고, 우선 포트가 풀릴 때까지 최대 2초 기다린다 — 우리가 방금 죽인 포워드를 남의 점유로 오인하면 재시작마다 포트가 한 칸씩 밀린다(포트 크리프). 대체 포트가 선택되면 반환 문자열에 명시한다(조용히 바꾸지 않는다 — 사용자의 `.dvc/config`나 북마크가 D1 포트를 가정하고 있을 수 있다). **(2026-11-08 개정 4 — k3s API 포트 36443 고정, owner-approved.)** 실측(colima 0.10.3): `kubernetes.port: 0`은 매 시작마다 무작위가 아니라 **VM 최초 생성 시에만**(또는 저장값 변경 시) 무작위 포트를 골라 VM 안 `/etc/colima/colima.json`의 `k3s_listen_port`에 영속화하고, 기존 VM에서는 `--k3s-listen-port` 플래그와 `colima.yaml`보다 그 저장값을 우선 재사용한다(kube-apiserver는 listen+1에 바인딩). 한편 k3s는 `/var/lib/rancher/k3s/server/cred/{admin,api-server,cloud-controller,controller,scheduler,supervisor}.kubeconfig`를 부트스트랩 때 **한 번만** 쓰고 재생성하지 않는다(지우면 `stat .../supervisor.kubeconfig: no such file`로 fatal). 따라서 부트스트랩 이후 저장된 listen 포트가 바뀌면 controller-manager가 옛 포트로 접속해 `unable to load configmap based request-header-client-ca-file ... 127.0.0.1:53017 connection refused`로 k3s가 크래시 루프에 빠진다(NRestarts=246 실측). 이제 `scripts/colima-k3s-port.txt`(36443, apiserver 36444 — 호스트에서 둘 다 비어 있음 확인)가 단일 출처이고 Makefile `cluster-up`과 `start_cluster`가 `--k3s-listen-port`로 넘긴다(`makefile_and_start_cluster_share_the_k3s_port_source`가 드리프트를 고정). 비용: 36443이 점유돼 있으면 `colima start`가 시끄럽게 실패한다(조용한 대체 없음). 기존 VM은 플래그만으로 36443으로 이관되지 않으므로 `/etc/colima/colima.json`의 `k3s_listen_port`를 36443으로 1회 수정 후 재시작하고 cred를 재작성해야 한다(2026-11-08 on-device 적용·확인; 새 VM은 플래그가 적용된다 — 미검증). 탈출구: txt 파일(+기존 VM이면 위 `colima.json` 편집·재시작)을 고친 뒤 `make cluster-repair`(`scripts/k8s/repair-k3s-cred-port.sh` — `colima.json` 저장 포트 불일치 시 수동 이관 절차를 WARN으로 알리고, 실행 중 apiserver의 `--secure-port`를 측정해 cred kubeconfig를 백업·재작성한 뒤 k3s가 30초간 active·NRestarts 무증가이며 노드가 Ready일 때만 OK 출력). 이미 어긋난 기존 VM도 같은 타깃으로 복구한다. |
| D2 | (2026-07-24 개정) Phase 1 메트릭 범위는 sysinfo 기반 RAM/CPU. `powermetrics`(root 필요) 기반 GPU 측정은 계속 금지한다 — 대신 GPU 사용률/메모리는 sudo-free `ioreg -l -d 1 -r -c IOAccelerator`(D16과 동일 원칙, 일반 유저 권한으로 조회 가능) 출력 파싱으로 Phase 4에서 `get_system_metrics`에 `gpu_usage_percentage`/`gpu_memory_used_gb` 필드로 추가했다. `metrics.rs::get_metal_gpu_metrics`는 `external_command("ioreg")`(D5 확장, `/usr/sbin` 탐색)로 스폰한다 — bare `Command::new("ioreg")`는 GUI 번들 앱의 빈 PATH에서 항상 실패해 GPU 값이 0으로 고정되는 회귀가 있었다(2026-07-24 실기기 확인: `env -i PATH=/usr/bin:/bin /usr/sbin/ioreg ...`는 절대경로로는 정상 동작, PATH 탐색 의존 호출만 실패). **(2026-07-27 개정 — 발열 추가)** 발열 압력(`thermal_state`)을 `get_system_metrics`와 `get_guardrail_status`에 추가한다. CLI 경로가 전부 비어 있음을 이 기기에서 실측했다: `pmset -g therm`은 "No thermal warning level has been recorded"만 내고, `sysctl -a`에 thermal 키가 없으며, `ioreg -c AppleSMC`의 온도 항목이 0개다. 유일한 sudo-free 경로가 `NSProcessInfo.thermalState`라 `objc2-foundation`(이미 tauri 경유로 의존 트리에 있어 빌드 비용 증가 없음) 바인딩을 쓴다. 값은 `nominal`/`fair`/`serious`/`critical`이고 읽기 실패 시 `None` — "정상"으로 폴백하지 않는다(D22). 값이 실제로 읽히는지는 `thermal_state_is_actually_readable` 테스트가 고정한다. 왜 필요한가: 메모리 압력(D16)은 "RAM이 모자란가"를 말할 뿐, 장시간 파인튜닝에서 처리량을 실제로 떨어뜨리는 신호는 발열이다. |
| D28 | (2026-07-27) **발열 기반 학습 일시정지는 옵트인이며 임계선은 `serious`다.** `GuardrailState.thermal_pause_enabled`가 기본 off이고, 켜져 있어도 `fair`에서는 멈추지 않는다 — `fair`는 부하가 걸린 정상 상태에서 흔히 나타나 거기서 멈추면 학습이 사실상 불가능해진다. 값을 읽지 못했을 때(None)도 멈추지 않는다: 알 수 없음을 위험으로 단정해 학습을 세우지 않는다. `set_guardrail_config`의 `thermal_pause`는 `Option<bool>`이라 호출자가 생략하면 기존 설정을 보존한다 — 배터리 토글이 발열 설정을 실수로 꺼버리지 않게 하기 위해서다. 판정 임계선은 `thermal_pauses_only_from_serious_up` 테스트로 고정했다. 서빙 품질 계측(TTFT, tok/s)도 함께 도입했다: 토큰 수의 정확한 출처는 서버가 보내는 `usage.completion_tokens`뿐이고, 없을 때는 스트림 청크 수로 근사하되 UI에 `tok/s≈`와 "청크"로 구분 표기한다 — 근사값을 정확값처럼 보이게 하지 않는다. |
| D29 | (2026-07-27) **MLX 런타임 이원화 — mlx-lm(텍스트) + mlx-vlm(비전+텍스트), 기본은 mlx-lm.** 서빙·학습·채팅 전 경로가 `MlxRuntime` 하나로 분기하고, 미지정 호출은 mlx-lm이라 기존 동작이 바뀌지 않는다. 전부 이 기기 실측(mlx-vlm 0.6.7 / Qwen2-VL-2B-4bit)으로 확정한 계약: **(서빙)** `mlx_vlm.server`는 OpenAI 호환이지만 기본 host가 **0.0.0.0**이라 두 런타임 모두 `--host 127.0.0.1`을 명시한다(미지정 시 서빙이 LAN에 노출). 스트리밍 `usage`는 null이고 대신 매 청크 `timings.predicted_per_second`(서버 측 tok/s)가 오므로 채팅 계측이 이 값을 우선한다. **(이미지 입력)** base64 `image_url` data URL이 서버 경로에서 동작(OCR 실증). 채팅의 파일선택·클립보드 붙여넣기·드래그앤드롭이 단일 수집기를 지나며, DnD는 `tauri.conf.json`의 `dragDropEnabled: false`가 전제다 — Tauri v2 기본값(true)은 네이티브 핸들러가 드롭을 가로채 JS drop 이벤트가 발생하지 않는다. 과거 턴의 이미지는 재전송하지 않는다(이미지 토큰이 텍스트의 수십 배 — 히스토리 상한과 같은 원칙). **(학습)** `mlx_vlm.lora`는 mlx_lm과 인자 의미가 다르다: `--adapter-path`가 출력이 아니라 **resume 입력**이고(빈 디렉터리를 주면 adapter_config.json을 찾다 죽음 — 실측), 출력은 `--output-path`다. 데이터는 HF load_dataset 경로이며 question/answer 컬럼의 train.jsonl 로컬 디렉터리가 빌더 추론으로 동작함을 실측. 진행 라인은 mlx_lm과 같은 포맷이지만 loss가 ANSI 색코드로 감싸져 래퍼가 매칭 전에 ANSI를 벗긴다. 학습 산출 adapter_config.json에 `model` 키가 **없어** 서빙 시 베이스 모델 자동 해석이 불가 — 명시 지정 필수. mlx_vlm.lora는 자식 프로세스를 스폰하므로(실측 2 pid) D17의 프로세스 그룹 시그널이 학습 경로에 그대로 적용된다. 검증(2026-07-27): 패키징 앱에서 VLM 서빙+붙여넣기/DnD 이미지 OCR 정답(TTFT 767/442ms, 서버 보고 196-198 tok/s), 앱 venv 래퍼 스모크 학습 3 iter(loss 4.14→3.75) 어댑터 저장 + MLflow FINISHED run(runtime 파라미터 포함) 확인. **개정(2026-07-28, train-vision)**: 이미지 컬럼(로컬 절대경로 문자열) 포함 train.jsonl이 학습에 실제 소비됨을 실측(이미지 토큰 포함 iter당 99 학습 토큰). `--train-vision`(비전 스택 unfreeze)은 래퍼·`FineTuneConfig.train_vision`(serde default false)·UI 체크박스(mlx-vlm 선택 시에만 노출)로 패스스루되며, **양자화(4bit) 모델에서는 `QuantizedMatmul::vjp` 에러로 불가** — bf16에서만 동작(Qwen2-VL-2B-bf16 실측: 학습 파라미터 674.5M/30.5%, 피크 8.7GB). 래퍼는 mlx-lm 런타임과의 조합을 스폰 전에 거부한다(exit 2). 래퍼 경유 3 iter 학습(loss 13.62→12.53) + MLflow FINISHED run(train_vision 파라미터 포함) 확인. **패키징 앱 UI 클릭스루 검증(2026-07-28)**: bf16 모델 선택(HF 캐시 심볼릭 링크가 드롭다운에 노출) → mlx-vlm 런타임 → 비전 스택 체크박스 → 시작 → 4/4 iter 진행률 → "완료 · 어댑터 경로" 표시, adapters.safetensors 1.37GB 저장. 도중 메모리 압력 warn에서 가드레일 자동 일시정지(D16) 배너·재개 버튼이 실기로 동작함도 함께 관찰 — 단, 압력이 warn에 머무는 동안은 수동 재개도 5초 루프가 다시 멈춰 학습 진행이 불가능했다 — D16 개정(2026-07-29, 수동 재개 오버라이드)으로 해소. **개정(2026-11-30, mlx-vlm 0.8.1 — 위 학습 계약 중 `mlx_vlm.lora` 부분을 대체)**: `mlx_vlm.lora`가 없어졌고(`No module named mlx_vlm.lora`) 학습기는 `mlx_vlm.train`이다. 래퍼는 `python -m mlx_vlm.train --model --data <dir> --iters --batch-size --learning-rate --output-path <out> --steps-per-report 1 --steps-per-save <iters+1> --progress-file <tmp> [--train-vision]`를 실행한다. (인자) `--dataset`은 이제 HF dataset id 전용이라 로컬 디렉터리는 `--data`로 넘긴다. `--adapter-path`는 여전히 resume 입력(`--resume-adapter-file`의 별칭), 출력은 `--output-path` → `<out>/adapters.safetensors` + `adapter_config.json`(여전히 `model` 키 없음 — 서빙 시 베이스 모델 명시). `--steps-per-save`(기본 100)는 `000NNNN_adapters.safetensors` 사본을 남기므로 VLM resume이 없는(D49) 이 경로에서는 iters+1로 꺼서 산출물 크기를 늘리지 않는다. (진행) stdout에 `Iter N: Train loss` 라인이 없고(tqdm + 여러 줄 리포트) 대신 `--progress-file`에 JSON 라인 `{"event": "start"|"train"|"validation"|"end", "iteration", "train_loss"|"val_loss", ...}`을 쓴다. 래퍼는 tqdm을 파싱하지 않고 이 파일을 0.5초 간격으로 꼬리 읽기해 기존과 같은 `progress` 이벤트·MLflow `train_loss`(+`val_loss`) 메트릭으로 옮긴다. progress 파일과 자식 로그는 래퍼 전용 임시 디렉터리에 두고 끝나면 지운다(SIGTERM/SIGINT 중지 시에도 — D17 개정 2026-12-03)(staging `out/`에는 어댑터 파일만 — D45). 자식 stdout/stderr는 파이프가 아니라 파일로 받는다(tqdm 재그리기로 미독 파이프가 차면 학습이 멈춘다). exit 0인데 `end` 레코드가 없으면 warning을 낸다. (데이터) `--data <dir>`은 `<split>.jsonl` 폴더: `train.jsonl` 필수, `valid.jsonl`/`validation.jsonl`은 있으면 검증 loss. 행은 `messages`/`conversations`(role/content) 또는 question/answer·prompt/completion·instruction/output 쌍 또는 `text`, 이미지는 `images`/`image`(문자열 경로 — 데이터 폴더 기준 상대경로 또는 절대경로, 없는 파일은 `Media file does not exist`). D55 샘플(`{"text"}` 행)도 이제 학습은 되지만(실측) 이미지가 없어 비전 경로를 검증하지 못하므로 mlx-vlm에서 샘플 버튼을 숨기는 규칙은 유지한다. **지원 범위**: `mlx_vlm.train`(`--progress-file` 포함)만 지원하고 `mlx_vlm.lora` 경로는 남기지 않는다 — D60 재구축과 `pip install -U`가 최신을 받으므로 두 계약을 병행할 이유가 없다. 없는 옛 mlx-vlm은 MLflow run을 열기 전에 "0.8 이상 필요, MLX 환경 업그레이드/재구축" 오류(exit 2)로 거부하고, `setup_mlx_env`는 `mlx-vlm[train]>=0.8.1`을 설치해 pip가 옛 릴리스로 물러나지 못하게 한다. 검증(2026-11-30, 앱 venv: Python 3.15.2 / mlx-vlm 0.8.1, SmolVLM-256M-Instruct-bf16, 생성 PNG 4장 데이터셋, MLflow 미기동 → warning 후 계속): 래퍼 경유 4 iter exit 0, progress 4개(loss 22.87→17.04)+done, 산출 adapters.safetensors 9.8MB(LoRA 420키)+adapter_config.json; `--train-vision` 4 iter exit 0(loss 22.87→12.73), 196.9MB(비전 키 197개 포함). 두 어댑터 모두 `mlx_vlm.generate --adapter-path`로 로드 exit 0, 비전-off 어댑터는 `mlx_vlm.server --host 127.0.0.1 --adapter-path`(scratch 포트)에서 이미지 data URL 요청에 200. 4bit 모델 + `--train-vision`은 여전히 `[QuantizedMatmul::vjp] no gradient wrt the quantized weights`(exit 1). 프로세스는 래퍼, `mlx_vlm.train` 자식, 그 자식이 띄운 multiprocessing `resource_tracker`의 3개로 모두 래퍼의 프로세스 그룹에 있다(D17 그룹 시그널 대상; 2026-12-03 SmolVLM 실행 중 `ps -g` 실측 — 처음 기록한 "래퍼 + 자식 1개"는 tracker를 빠뜨렸다). 미검증: 패키징 앱 UI 클릭스루, MLflow 실기록, 일시정지/중지 시그널, 대형 모델. |
| D30 | (2026-07-29) **외부 클러스터의 기본 통합 수준은 "에이전트 온리"다 — MLOps 스택의 정식 거처는 자체 k3s(colima)뿐이다.** 풀스택(MLflow/SeaweedFS/Prefect)을 남의 클러스터에 넣는 비용은 클러스터 수에 비례해 반복됨이 narwhal 편입에서 실측됐다: Kyverno 라벨/레지스트리 정책, Istio ambient 지뢰, Docker Hub rate limit(미러 필요), 브리지 주소 검증(D10 개정 2건), ArgoCD selfHeal 배타(D27), 패키징 앱의 LAN 접근 차단(TCC + ad-hoc 서명). 에이전트(kagent CRD)만 넣으면 이 정책 표면이 거의 0이고, 필요한 코드는 이미 있다(`toggle_kagent_agent`/`get_kagent_diagnostics`의 컨텍스트별 동작). 통합 수준은 두 단계로 정의한다: **L1 에이전트 온리**(기본 — kagent CRD만 설치, 브리지를 깔지 않는다)와 **L2 풀스택**(옵트인 — D26 스택 배포 + D10 브리지 포함). L1에서는 클러스터 안 무엇도 Mac의 로컬 스택에 의존해서는 안 된다 — 잠자는 노트북이 서버가 되고, 브리지 없는 클러스터에서 조용히 죽는다. 파드→호스트 브리지(D10)는 L2의 구성요소로만 존재하며, L1의 유일한 연결 방향은 앱→클러스터 kubectl 읽기다. **D26의 풀스택 외부 배포는 삭제하지 않고 옵트인으로 격하한다**: render.sh/DeployTarget/GitOps export(D27)는 검증된 그대로 두되, 전제조건(터미널 경로 또는 Developer ID 서명, 미러 레지스트리, ArgoCD 경계·preflight 통과)을 아는 사용자가 명시적으로 켜는 고급 경로다. DeployTarget 추상화는 에이전트 설치 대상 지정에 그대로 쓰이므로 유지. **구현·검증(2026-07-29)**: `DeployTarget.integration_level`(serde `Option`, 미지정 시 파생 기본 colima=full-stack/외부=agent-only — 기존 deploy-target.json은 필드 없이 역직렬화돼 동작 불변)과 `full_stack_gate()`가 `provision_mlops_stack`을 렌더 전에 차단한다(브리지 미검증 거부와 같은 fail-early 계열, 유닛테스트 4종). 패키징 앱 실측: 외부 컨텍스트 선택 즉시 L1 기본 + `make kagent-up CONTEXT=<ctx>` 안내가 뜨고 풀스택 컨트롤(StorageClass/레지스트리/브리지/사전점검)이 숨으며, L2 전환 시 기존 폼 복귀, L1 저장 시 프로비저닝 버튼이 D30 사유 캡션과 함께 잠긴다. 이때 배포대상 카드와 프로비저닝 패널이 각자 `useDeployTarget()` 인스턴스를 쓰므로(07-27 훅 이중 인스턴스 결함 클래스) 저장 성공을 모듈 수준 구독으로 브로드캐스트해 모든 인스턴스가 재조회한다 — 리마운트 없이 잠금이 반영됨을 실측. **(2026-08-06 개정 — L1 아래에 L0을 추가한다.)** L1조차 외부 클러스터에 워크로드(kagent 컨트롤러·도구 서버·postgres 등 8파드)를 요구하는데, narwhal 실측에서 그 전제가 두 번 깨졌다: 노드가 `cr.kagent.dev`에 도달하지 못하고(ghcr.io로 바꿔도 동일 실패), 워커 3대의 여유 CPU가 총 480m뿐이라 기본 요청량(~700m)이 들어가지 않는다. 즉 **"에이전트만이라도 그 클러스터에 넣는다"가 항상 가능한 가정이 아니다.** **L0 원격 읽기**(D34): 외부 클러스터에는 읽기 전용 ServiceAccount 하나만 두고 워크로드는 0개, 진단 주체는 전부 로컬 colima에서 돈다. L1/L2와 배타가 아니라 하위 계층이며, L1이 불가능한 클러스터에서도 성립한다. |
| D31 | (2026-07-30) **사용자 노출 문자열의 소유자는 프런트 i18n 계층 하나다.** EN 모드에서 백엔드(Rust) 생성 한국어가 그대로 노출되는 결함(브리지 상태·배포 차단 사유 — 영문 README용 EN 스크린샷 캡처에서 발견)의 구조적 수정. 계약 3항: **(1) UI에 일상 렌더되는 구조화 상태는 안정 코드로 전달한다** — `BridgeState::Unverified`는 `reason` 문장 대신 `reason_code`(`not_probed`/`no_interface_candidates`/`unreachable_from_cluster`) + 언어중립 `detail`, `PreflightReport.blockers`는 `string[]` 대신 `{code, detail}[]`(`no_default_storage_class`/`namespace_owned_by_argocd`/`no_bridge_candidates`)이고, 프런트가 `deployTarget.bridgeReason.*`/`deployTarget.blockerCode.*` 키로 번역한다. **(2) 우발적 오류 상세(Err 문자열)는 간결한 기술 영어로 통일한다** — 노출 빈도가 낮아 코드화 비용이 정당화되지 않고, KR 모드의 영문 기술 상세는 통상 관행이다(`render_args`/`full_stack_gate`의 배포 거부 사유도 defense-in-depth 경로라 이 계열). **(3) 프런트 하드코딩 문장은 금지** — 전부 `translations.ts`의 ko/en 키 경유(이관 202키, 기존 `language === 'en' ? :` 삼항 이중 시스템도 t()로 통합, 데이터 모듈은 `labelKey` 방식). 백엔드 문자열을 매칭하던 프런트 리터럴은 재배선: useColima 포트포워딩 실패 카운트는 `not responding` 매칭, 수집 로그 마커는 한/영 이중 매칭 유지(과거 저장 로그 호환). 한국어 **주석**은 계약 밖이다 — 코드 주석 언어는 노출 표면이 아니다. 검증(2026-07-30): cargo test 50/50 + clippy 0 + tsc + build 그린, 백엔드 한국어 리터럴 grep 0, 패키징 앱 실측 — EN 모드에서 미검증 브리지("Not yet detected or verified.")·차단 사유·MLX 가드레일 카드 영문 렌더, KR 모드 전환 시 동일 코드가 한국어로 렌더됨을 클릭스루로 확인. |
| D32 | (2026-08-05) **kagent LLM 백엔드(ModelConfig)는 helm 소유이고, 대상은 저장된 DeployTarget만이다.** `docs/08-kagent-feasibility.md` C항의 수동 성공(`providers.openAI.config.baseUrl` → D10 브리지)을 제품화한다. **(a) 대상 분리**: `get_kagent_model_status`/`configure_kagent_model`은 저장된 DeployTarget(D26)만 쓰고, `KagentOpsView`의 로컬 kubeconfig 선택기와는 무관 — 화면에 "대상: {context}(ns: {namespace})"를 명시한다. 브리지 DNS ns는 `DeployTarget.namespace`에서 파생(colima=`default`, 외부=`kubemetal`) — `render.sh`가 전 리소스를 재기입하므로 하드코딩 불가. **(b) 게이트**: colima는 통과, 외부는 `target.full_stack_gate()` 재사용 — L1 거부(모델 연계는 정확히 D30이 L1에서 금지하는 "클러스터의 Mac 의존"). **(c) 소유권 정정** — 최초 계획은 `kubectl apply`로 Secret+ModelConfig를 직접 만드는 안이었으나, 실측된 성공 사례(2026-07-23)의 helm values 구조(`providers.default: openAI`, `providers.openAI.{apiKey, apiKeySecretKey: OPENAI_API_KEY, apiKeySecretRef: kagent-openai, config.baseUrl, model, provider: OpenAI}`)를 그대로 따라 `install_kagent`와 같은 `helm upgrade kagent … --reuse-values -f {임시 values 파일}` 경로로 정정했다 — Secret(`kagent-openai`)은 차트가 apiKey 값으로 생성하므로 앱이 만들지 않는다. `--set`은 baseUrl의 `:`/`/`와 경로 특수문자가 이스케이프 지뢰라 값 파일(`std::env::temp_dir()`, 처리 후 삭제)을 쓴다. **(d) 모델 id**: `serving.model_path` 전체 경로 그대로 — basename 금지(mistakes-log 2026-07-24: 서버가 `/v1/models`에 보고하는 정확한 id와 달라지면 phone-home 사고와 같은 계열). **(e) stale 코드**(D31 안정 코드 계약): `not_configured`(ModelConfig 없음 또는 baseUrl이 브리지 패턴이 아님 — 차트 기본값 포함) → `port_mismatch`(패턴은 맞고 포트만 다름) → `model_mismatch`(포트는 맞고 모델 id만 다름) → `bridge_port_not_proxied`(외부 IP 브리지에서 `kubectl get svc mac-gpu-service -o json`이 서빙 포트를 `spec.ports[]`에 선언하지 않음 — 재연결로 해결 불가, ExternalName은 포트 미선언이 정상이라 해당 없음) 순으로 판정, 전부 일치하면 None. 서빙이 없으면 비교 불가로 None(프런트가 "서빙 없음"으로 별도 안내). ModelConfig 조회는 `kubectl -n kagent get modelconfig default-model-config -o json`(NotFound→None, 그 외 실패→Err). **실기 검증(2026-08-05, 패키징 앱)**: colima에서 미설치 감지→인앱 설치(B)→MLX 서빙(Qwen2.5-0.5B-4bit, 8080) 기동→모델 상태 카드가 `not_configured`(차트 기본 gpt-4.1-mini) 정확 판정→"현재 서빙 모델로 연결" 클릭→helm REVISION 2, ModelConfig가 `model=/Users/…/mlx-community__Qwen2.5-0.5B-Instruct-4bit`(전체 경로)·`baseUrl=http://mac-gpu-service.default.svc.cluster.local:8080/v1`로 갱신, Secret `kagent-openai` managed-by=Helm 확인. kagent UI(8090)에서 k8s-agent 실응답 수신(Usage 3,970 토큰) — apiKey가 더미이므로 응답 자체가 로컬 MLX 추론의 증거(docs/08 재현). 외부 클러스터 L2 경로는 이번에 미검증(실 클러스터에 Mac 의존을 심는 것은 사용자 판단 필요). 부수 실측: 구 빌드 잔재인 비-helm Secret이 있으면 helm이 "invalid ownership metadata"로 인수를 거부한다 — 오류 다이얼로그가 helm stderr을 그대로 인용해 원인이 즉시 드러났고(D22의 효용 실증), 고아 Secret 삭제 후 정상 동작. ModelConfig 파싱 경로(`spec.openAI.baseUrl`/`spec.model`)는 실물 CRD YAML과 대조 확인됨. |
| D33 | (2026-08-05) **kagent Helm 차트 버전의 단일 출처는 `scripts/helm/kagent-version.txt`다.** kagent 설치가 Makefile(`kagent-up`)과 앱(`install_kagent`) 두 경로가 되면서 버전 리터럴이 두 곳에 생길 위기였다 — Makefile은 `$(shell cat …)`, Rust는 `include_str!`로 같은 파일에서 파생한다(파생 가능하므로 "어긋나면 실패하는 테스트"보다 파생을 택함; `kagent_version_is_trimmed_and_non_empty` 테스트가 파일 형식만 고정). 에어갭 자산 목록(`STATIC_AIRGAP_TARGETS`, images-helm.txt)의 kagent 버전은 별개 도메인(오프라인 번들 추적)이라 이 결정의 범위 밖 — 두 도메인 간 드리프트는 `make verify-airgap`이 실측으로 잡는다. 함께 도입: `install_kagent`(앱 내 설치 버튼, D30 L1 호환이라 게이트 없음 — kagent CRD 설치는 클러스터→Mac 의존을 만들지 않는다), `KagentDiagnosticReport.kagent_installed`, kagent 코드의 `commands/kagent.rs` 분리(colima.rs 875→595줄), 진단 배지(탭 미방문 시 미표시·조회 시각 명시 — D22 계열, 폴링 신설 없이 기존 조회의 push 브로드캐스트만). 검증(2026-08-05): 패키징 앱에서 미설치 감지→설치 클릭→helm 릴리스 생성·8파드 기동 실측, 번들 내 scripts/helm 리소스 존재 확인. **(2026-08-05 개정 — 설치 대상은 저장된 DeployTarget이 아니라 화면의 kubeconfig 선택기다.)** 최초 구현은 `install_kagent`가 저장된 DeployTarget(D26)을 대상으로 삼았는데, 설치 버튼이 사는 진단 패널은 통째로 드롭다운(`selectedContext`) 축이고 형제 동작인 `toggle_kagent_agent`도 드롭다운을 쓴다 — 한 화면에서 진단·에이전트는 narwhal로 가고 설치만 colima로 가, 사용자는 helm이 성공 출력을 냈는데도 재조회에서 영원히 "미설치"를 봤다(실측 2026-08-05: `helm ... [colima] returned: STATUS deployed REVISION 5`, 화면은 `context [narwhal] ... 0 pod(s)`). 개정: `install_kagent`가 `context: Option<String>`을 받아 드롭다운 값을 쓰고, 생략 시에만 DeployTarget으로 폴백한다(하위 호환). 교훈은 "설치 대상"이라는 사실이 프런트 선택기와 백엔드 설정 두 곳에 있었다는 것 — 같은 사실 두 곳 금지의 UI판이다. **(2026-08-05 개정 2 — CRD 차트가 선행 단계다.)** kagent는 `kagent-crds` + 본 차트 2개로 설치된다(`docs/08` §9·§38이 처음부터 그렇게 적어뒀다). 그런데 `Makefile kagent-up`과 `install_kagent` 둘 다 본 차트만 설치했고, colima는 2026-07-23 수동 설치분 CRD 9종이 남아 있어 이 누락이 1년 가까이 가려져 있었다. CRD 없는 클러스터(narwhal 실측)에서는 helm이 렌더 단계에서 `no matches for kind "Agent" in version "kagent.dev/v1alpha2" ensure CRDs are installed first`로 죽는다 — 즉 **최초 설치만 실패하고 재설치는 성공하는** 형태라 기존 클러스터에서는 절대 재현되지 않는다. 개정: **세 경로 모두** `kagent-crds`를 먼저 `helm upgrade --install`한다 — `Makefile kagent-up`(`KAGENT_VERSION` 변수로 두 호출이 같은 파일을 읽는다), `install_kagent`(`helm_upgrade_kagent(context, chart, values, install)` 한 헬퍼가 두 차트를 다 조립), 그리고 폐쇄망 경로(`download_airgap_bundle.sh`가 CRD 차트를 받고 `install_from_airgap.sh`가 먼저 설치, `STATIC_AIRGAP_TARGETS`에 자산 행 추가 — 번들에 빠져 있으면 상태 화면이 "완비"라고 거짓말한다). 함께 잡은 드리프트: `images-helm.txt`가 `postgres:16-alpine`을 수집했으나 차트 0.9.12의 values는 `database.postgres.bundled.image.tag: "18.3-alpine"`이라(차트 values + colima/narwhal 러닝 파드 3중 실측) 폐쇄망 번들이 **아무도 쓰지 않는 postgres를 받아오고 정작 필요한 것은 빠져 있었다** — `static_airgap_targets_match_images_helm_txt`는 두 목록의 일치만 보므로 둘이 함께 틀린 이 경우를 잡지 못한다(태그의 출처는 차트다). 실측(2026-08-05, narwhal): 개정 전 렌더 실패 → 개정 후 `kagent-crds`(rev 1) + `kagent`(rev 1) 배포 성공, CRD 9종 생성 확인. |
| D34 | (2026-08-06) **로컬 kagent가 외부 클러스터를 진단한다 — 외부에는 읽기 전용 ServiceAccount 하나만 둔다(D30 L0).** 발단은 "narwhal을 kagent로 진단"이었고, 그 클러스터에 kagent을 설치하는 길이 두 겹으로 막혀 있었다: 노드가 `cr.kagent.dev`에 `network is unreachable`이고 레지스트리를 `ghcr.io`(공개·multi-arch·arm64 확인)로 바꿔도 controller/tools/kmcp가 전부 ImagePullBackOff이며, 워커 3대의 여유 CPU가 총 480m(89~94% 소진)이라 차트 기본 요청량 ~700m이 들어가지 않는다. **"에이전트만 외부, 본체는 로컬"은 kagent 구조상 불가능하다** — `Agent`는 CR일 뿐이고 이를 파드로 만드는 건 같은 클러스터의 컨트롤러다(로컬 컨트롤러는 로컬 API 서버만 감시한다). 대신 **도구 서버를 로컬에 하나 더 띄우고 원격 자격증명을 준다**: `RemoteMCPServer`는 URL을 가리키는 범용 CR이고(`protocol: STREAMABLE_HTTP`, 도구는 status에 자동 discovery), `kagent-tools`는 `/tool-server --port 8084` 단일 바이너리이며 호출 시점에 kubectl을 실행하므로 `KUBECONFIG` 하나로 대상 클러스터가 바뀐다. 구성: 원격에 `kagent-remote-reader` SA + 내장 `view`(secrets 미포함) + 클러스터 범위 읽기 ClusterRole(nodes/namespaces/PV/StorageClass/CRD), 만료 없는 `kubernetes.io/service-account-token` Secret. 로컬 `default` ns에 그 kubeconfig를 마운트한 도구 서버 Deployment/Service, `kagent` ns에 `RemoteMCPServer` + `Agent` CR 2개. **워크로드가 `kagent` ns가 아니라 `default`에 있는 이유**는 helm 소유권이다 — mistakes-log 2026-08-05의 `kagent-openai` 사고와 같은 계열을 피한다. 대상은 상수가 아니라 `REMOTE_CONTEXT` 인자다(D26 계승). 호스트 포트를 쓰지 않으므로 D1 변경 없음. 실측(2026-08-06, narwhal): 로컬 파드에서 `k8s_get_resources(nodes)`가 narwhal 노드 6대(192.168.56.10~23, Ubuntu 26.04)를 반환, RemoteMCPServer가 도구 124종 discovery + `Accepted=True`, `auth can-i`로 읽기 허용·secrets/create/delete 거부 확인. 되돌리기는 `make remote-reader-down`이 양쪽에서 제거한다.  **(2026-08-06 후속 실측 — L1이 왜 이 클러스터에서 안 되는지 끝까지 확인했다.)** 이미지 실패의 원인은 노드의 인터넷 부재가 아니라 **레지스트리 미러**였다: 같은 Mac이 띄운 Docker 컨테이너 `narwhal-airgap-registry`가 출처 호스트별 경로(`ghcr.io/…`, `quay.io/…`)로 101개 저장소를 미러링하고 있고, 미러에 없는 이미지는 `not found`, 미러 항목 자체가 없는 호스트(`cr.kagent.dev`)는 `network is unreachable`로 나온다 — 두 메시지 모두 원인을 다른 곳으로 가리킨다. 필요한 이미지 6종(kagent controller/app/ui/tools + kmcp + postgres:18.3-alpine)을 미러에 push하자 **ImagePullBackOff 없이 kagent 코어 5파드가 전부 Ready**가 됐다(실측). 그럼에도 L1은 성립하지 않았다: 코어가 남아 있던 480m을 그대로 소진해 워커가 99~100%가 되고, 에이전트(각 50m)는 한 개도 스케줄되지 않으며, 에이전트 기동에 필요한 `kagent-openai` 시크릿은 모델 백엔드 지정을 요구하는데 외부 클러스터가 Mac의 MLX를 보게 하는 것은 L1 정의 위반(L2 영역)이다. 결론: **이 클러스터에서 L1은 이미지가 아니라 용량 때문에 불가능하다.** 철수 후 워커는 92~94%로 복귀했고 L0는 그대로 동작한다. 미러에 올린 이미지는 남겨두므로 여유가 생기면 재설치는 즉시 가능하다. push는 Docker Desktop 데몬이 Mac의 `127.0.0.1:5001`에 닿지 못해 무한 대기하므로 레지스트리와 같은 브리지 네트워크의 `crane` 컨테이너로 해야 한다. **(2026-08-07 확장 — 터널 방식 API 주소 지원.)** 카카오 클라우드처럼 bastion/SSH 터널을 거치는 클러스터는 kubeconfig의 server가 `https://127.0.0.1:6443`이다. 그 주소는 Mac 호스트에서만 의미가 있어 도구 서버 파드에서는 자기 루프백이 되고 연결이 실패한다(실측: HTTP=000). 파드는 D10 브리지로 Mac 호스트에 닿으므로(`host.lima.internal:6443` 실측 HTTP=200) `setup-remote-reader.sh`가 **루프백 API를 감지해 파드용 주소를 브리지 이름으로 바꾼다**. 인증서 SAN에는 그 이름이 없으므로 `tls-server-name`으로 SAN에 실제로 들어 있는 이름(`kubernetes` 등)을 지정해 **검증을 유지한다** — 자격증명 경로에 `insecure-skip-tls-verify`는 쓰지 않는다(D21). SAN에서 쓸 이름을 못 찾으면 검증을 포기하는 대신 그 자리에서 멈춘다. 실측(2026-08-07, 카카오): 도구 호출이 카카오 노드 6대(172.17.0.x, Ubuntu 24.04)를 반환하고, colima의 `remote-cluster-agent`가 로컬 MLX로 한글 진단을 회신했다. **제약: 원격 대상은 한 번에 하나다** — Secret/Deployment/CR이 단수라 다른 컨텍스트로 다시 실행하면 이전 연결을 대체한다.|
| D35 | (2026-09-05) **oMLX가 선호 로컬 추론 런타임이고, `mlx_lm.server`는 계속 폴백이다.** `services/runtime_adapter.rs`의 어댑터 계층(`OmlxAdapter`/`MlxLmAdapter`)이 발견·능력(멀티모델/파닝/TTL/티어드 KV 캐시 등)을 선언하고, `get_local_inference_status`는 oMLX가 설치돼 있으면 그것을 우선하고 아니면 mlx-lm으로 떨어진다 — mlx-lm을 강제 의존으로 만들지 않는다(docs/11). **관리형 oMLX는 항상 loopback 바인드 + KubeMetal 소유 PID 추적이다**: `build_omlx_command`는 `--host 127.0.0.1`을 항상 명시하고(`services/local_inference.rs`), `start_local_inference_runtime`은 이미 리스닝 중인 포트를 발견하면 소유권을 가져가지 않으며(`probe_live_runtime`으로 선점 확인), `LocalInferenceState.managed`가 KubeMetal이 스폰한 PID만 추적해 `stop_local_inference_runtime`이 그 PID에만 SIGTERM을 보낸다(D22 계열 — 남의 프로세스를 건드리지 않는다). **K3s→host 릴레이(`local_inference_bridge.rs`)는 KubeMetal 소유 TCP 릴레이이고, 타깃은 항상 `127.0.0.1:<runtime-port>`다**(`target_addr`가 포트와 무관하게 `Ipv4Addr::LOCALHOST`로 고정). 릴레이의 바인드 주소는 임의의 private/link-local이 아니라 **D10 배포 대상이 실측 검증한 브리지 주소와 정확히 일치해야 한다** — `allowed_private_bind_host`가 loopback이거나 `services::deploy_target::active_verified_bridge_host()`(`BridgeState::Verified{host}`)와 일치하는 주소만 허용한다(2026-09-05 보안 리뷰로 강화 — 이전에는 사설/link-local 대역이면 전부 허용해, 인증 없는 릴레이가 colima vz 브리지가 아니라 사용자의 실제 LAN 인터페이스에 뜰 수 있었다). colima의 기본 브리지(`BridgeState::KeepBase`)는 DNS 이름(`host.lima.internal`) 기반이라 이 코드베이스에 검증된 숫자 주소가 저장된 적이 없어, 현재는 릴레이의 non-loopback 바인드가 colima 기본 경로에서는 성립하지 않는다. 다만 colima에서는 릴레이 자체가 불필요하다 — vz 게이트웨이(`host.lima.internal` → 192.168.5.2)는 호스트 loopback에 바인드된 서비스에 닿는다는 것이 D32에서 실측됐으므로(127.0.0.1:8080 서빙을 kagent 파드가 호출), oMLX도 같은 경로로 도달한다. 릴레이는 외부 클러스터 L2(D30)의 IP 브리지 전용이다. **(2026-09-06 추가, 실측)** `RuntimeLaunchConfig.memory_guard_tier`는 `Option<String>`으로 `{off,safe,balanced,aggressive}`만 허용한다 — `omlx serve --memory-guard`는 값 없이 부르면 argparse에서 죽고(설치된 0.6.4에서 실측), 파닝은 launch 플래그가 아니라 기동 후 `set_omlx_model_settings_sparse`의 admin API 호출이다(`--pin` 플래그 자체가 없음). `/admin/api/*`는 `/v1/*`의 bearer 토큰이 아니라 `omlx_admin_session()`이 `/admin/api/login`으로 교환하는 세션 쿠키로 인증한다(같은 유효 키를 bearer로 `/admin/api/models`에 보내면 401 실측). **(2026-09-06 실기기 검증 완료, §5 항목 6)** M4 Pro/64GB/macOS 26/oMLX 0.6.4/colima(vz)에서 docs/11 런북이 통과했다 — MLX Studio에서 관리형 기동(PID 53467, `--host 127.0.0.1`), 모델 6종 발견·Load/Pin(0.5B, 실측 457.8MB), K3s→host 프라이빗 브리지(127.0.0.1:18000→127.0.0.1:8000, 콜리마 VM 내부에서 `host.lima.internal:18000`/`:8000` 양쪽 health 200), 동시성 1/2/4/8 스트리밍 벤치마크(32건 무오류), 2모델 전환 하니스(성공, 7B 콜드 로드 2675ms), SIGTERM 단일 PID 종료까지 확인했다(증거: `evidence/local-inference/20260906-ondevice/`, docs/12 §12). **미검증으로 남은 것**: 실제 외부망 차단 재실행, warm/ssd-restore 캐시 라벨, 외부 클러스터 L2 브리지, 이 UI를 통한 mlx-lm 폴백 경로. |
| D37 | (2026-09-08) **MLX 파인튜닝 산출물 무결성 매니페스트.** MLX 파인튜닝이 성공 종료한 뒤 어댑터 출력 디렉터리에 `manifest.json`을 기록한다. 매니페스트는 스키마 버전·UTC 생성 시각·런타임·학습 실행이 알고 있던 베이스 모델과 일반 파일의 경로/바이트/SHA-256을 담으며, `manifest.json` 자신·심볼릭 링크·하위 디렉터리는 제외한다. 기록 실패는 가중치 결과를 실패로 바꾸지 않고 학습 경고 로그로 남긴다. |
| D38 | (2026-09-10) **Kubernetes 보안 베이스라인(OpenForge 프로필 `standard`), k3s 노드 범위.** MLflow/SeaweedFS/Prefect(+ init 컨테이너)에 비루트 고정 UID/GID/fsGroup 65532, `seccompProfile: RuntimeDefault`, `allowPrivilegeEscalation: false`, `capabilities: drop: [ALL]`, `readOnlyRootFilesystem: true`(각 컨테이너가 실제로 필요로 하는 쓰기 경로만 emptyDir로 예외)를 적용한다. 앱별 기본 차단 NetworkPolicy(`scripts/k8s/network-policies.yaml`) — 네임스페이스 전체가 아니라 `app` 라벨 범위인 이유는 `default` 네임스페이스가 이 kustomization이 의도적으로 제외한 다른 워크로드와 공존하기 때문(D26). k3s 임베디드 kube-router netpol이 실제로 강제됨을 실측했고(allow/deny 쌍), `kubectl port-forward`와 kubelet readinessProbe 둘 다 이 강제 경로를 우회함도 실측했다 — 그래서 "내부/외부 노출 분리"는 이 토폴로지에서 NetworkPolicy로 의미 있게 그을 경계가 아니라고 정직하게 기록했고(파드 간 lateral movement 통제가 실제 의미 있는 것), PyPI egress는 k3s netpol의 L3/L4 한계상 IP 대역(파드/서비스 CIDR 제외)까지만 좁혔다. 네이티브 LSM(AppArmor)은 애너테이션 없이 이미 강제되고 있음을 실측(`docker-default` 프로파일)하고 손대지 않았다. 기존 PVC(prefect-data)에 fsGroup을 소급 적용하려다 kubelet이 이미 마운트된 볼륨의 소유권을 재조정하지 않는 것과 부딪혀 Deployment를 `Recreate` 전략으로 바꾸고 노드에서 1회성 `chown`을 수행했다. 근거와 판정표 전체는 ADR-0003(`docs/adr/0003-k8s-security-baseline.md`). |
| D39 | (2026-09-10) **데이터 수집 재현성 및 불변 데이터셋 매니페스트.** 데이터 수집 파이프라인(`ingest_host.py`) 완료 시 수집 산출물 디렉터리에 `dataset-manifest.json`을 기록한다. 매니페스트는 스키마 버전·불변 데이터셋 버전(`dataset_version`, 정규화된 입력 소스 URI·문서별 콘텐츠 해시·청크 크기·오버랩·임베딩 모델 ID·인덱스 스키마 버전의 SHA-256)·추출 시각(UTC)·청킹 파라미터·임베딩 모델 및 런타임/디바이스·LanceDB 컬렉션 메타데이터(컬렉션명·인덱스 스키마 버전·벡터 차원수)를 포함한다. 런타임에 실측할 수 없는 값은 지어내지 않고 알 수 없음으로 표기한다(D22). 기존 컬렉션 재수집 시 동일 데이터셋 버전은 멱등하게 수렴하며, 서로 다른 버전의 기존 컬렉션 덮어쓰기는 기본적으로 차단하고 명시적인 `--overwrite-existing` 옵트인 플래그를 요구한다. LanceDB 인덱스 레코드에도 `dataset_version`을 기록해 인덱스와 매니페스트 간 정합성을 유지한다. |
| D40 | (2026-09-23, 2026-09-24 배선 완료) **학습·서빙 스폰 전 자원 admission 게이트 — 배선됨.** D16/D28은 이미 떠 있는 프로세스를 사후에 SIGSTOP하는 반응형 가드레일뿐이라, 이미 memory critical이거나 thermal serious인 상태에서 새 학습/서빙을 **시작하는 것 자체**는 막지 못한다는 문제(D16/D28 확장, GitHub #31/#32; 2026-08-23 stray `git reset --hard`로 유실됐던 8234a3f의 재랜드)에 대해, 순수 함수 `guardrails::check_spawn_admission(memory_pressure_level, thermal_state, thermal_pause_enabled)`를 도입했다 — critical 메모리와 측정 실패(unknown) 메모리는 무조건 거부(D16과 동일하게 오버라이드 불가, unknown은 이 함수가 D22 원칙의 예외로 fail-closed 처리한다 — 근거는 함수 자체의 doc comment), thermal_pause가 켜져 있고 serious/critical이면 거부(D28과 동일 임계선), thermal 판정 불가(None)는 통과시킨다(D22). **이 함수는 `commands/mlx.rs`의 `run_mlx_finetune`과 `start_model_serving`에서 슬롯 선점 및 동기 준비(경로 검증·config 읽기·포트 탐색) 전에 1회 호출된다(GitHub #32 배선 완료).** 슬롯 선점 전에 검사하므로 거부 시 상태 원복이 필요 없다. 단, 슬롯 선점·준비 전 1회 검사이므로 검사~스폰 사이의 상태 변화는 막지 못하며, 학습은 스폰 후 `spawn_guardrail_loop`가 사후 방어하지만 서빙은 사후 가드가 없다는 한계가 있다. **"서빙이 학습보다 우선"이라는 정책은 별도 구현이 필요 없다** — `spawn_guardrail_loop`가 애초에 학습 프로세스에만 붙어 서빙은 자동 SIGSTOP 대상이 아니기 때문이다(구조 자체가 그 정책이었다는 사실을 이번에 처음 명시했다). **개정(2026-09-24, GitHub #101)**: admission 게이트 통과 후 슬롯 선점 시점의 `run_mlx_finetune` 진입 가드는 `status == "running"`만이 아니라 `running`/`paused`/`paused_memory_pressure`/`paused_battery`/`paused_thermal` 등 비종료 상태 전체에 대해 새 학습 요청을 거부한다 — 가드레일이 SIGSTOP한 paused 학습의 슬롯을 새 요청이 덮어써 추적을 잃던 결함을 막는다. |
| D41 | (2026-09-23) **GPU 텔레메트리 백엔드 공통 인터페이스(이슈 #1), f079775 re-land.** `SystemMetrics.gpu_backend`(현재 항상 `"apple_metal"` 고정값 — 원격 클러스터 NVIDIA 텔레메트리가 붙을 자리를 미리 만들어 둔 것뿐, 없는 값을 지어내지 않는다, D22)와 `metrics.rs`의 `GpuTelemetryBackend` trait(`name`/`read`) + `AppleMetalBackend` 구현체를 추가한다. NVIDIA 백엔드는 실기기가 없어 인터페이스만 남기고 구현을 보류한다. 원래 `rescue/dropped-2026-08-23-26`에서는 이 결정이 D36으로 등록됐으나, main이 그새 D35–D39를 다른 결정에 배정해 번호가 충돌해 D41로 재등록한다. |
| D42 | (2026-09-29, issue #98 owner decision) **Air-gap bundle SBOM은 필수 증거이며 생성·설치 통과 게이트다.** `download_airgap_bundle.sh`는 `syft`가 없거나 digest lock의 이미지 어느 하나라도 완전하고 파싱 가능한 SPDX JSON SBOM에 결속되지 않으면 실패하고, 번들 성공 무결성 manifest를 쓰지 않는다. `install_from_airgap.sh`와 `verify_sbom.sh`는 SBOM 누락·변조·lock digest 불일치를 설치/검증 실패로 처리한다. 생성은 기존 `docker-archive:` 바인딩을 유지하고 설치/오프라인 검증은 Python 표준 라이브러리만 쓴다. 비용: 생성 환경에 syft가 필요하다. SBOM 게이트에는 우회 경로가 없다(`AIRGAP_ALLOW_UNLOCKED`는 제거됨); 기존 번들은 재다운로드하거나 `make airgap-sbom`으로 증거를 생성해야 한다. **SBOM 내용은 manifest.sha256을 통해 매니페스트에 checksum-bound될 뿐 이미지에 암호학적으로 결속되지는 않으며, manifest.sha256 자체도 의도적으로 서명하지 않는다(D44)** — Syft SPDX 출력의 root-package checksum은 OCI manifest digest였고 lock의 image config ID와 안정적으로 일치하지 않았다(2026-09-30, 오프라인 OCI fixture + syft 1.52.0 실측). 서명하지 않기로 한 결정은 D44에 있다. **`AIRGAP_ALLOW_UNVERIFIED=1`(`install_from_airgap.sh`)은 `manifest.sha256`이 *없을 때*의 파일 해시 검증만 건너뛴다(이슈 #8). 번들 손상·변조를 탐지할 수 없게 되는 위험을 감수하는 의도적 옵트아웃이며, manifest가 있고 해시가 불일치하면 이 값과 무관하게 중단한다. digests.lock 존재 확인과 `verify_sbom.sh`(SBOM 게이트)는 항상 실행되어 이 변수로 우회되지 않는다.** |
| D43 | (2026-10-04, owner decision) **Dedicated Colima profile**: `scripts/colima-profile.txt` owns `kubemetal`; VM/context derive as `colima-<profile>` (`colima-kubemetal`). Rust embeds the file, the command helper always supplies `--profile`, Makefile/scripts read it, and UI receives the derived context through read-only IPC. Reason: distinguish KubeMetal from the user's other VMs. Cost: existing `default` VM is orphaned, untouched and never migrated/copied; remove manually with `colima delete`, which destroys all its data. Both running VMs consume additive RAM; D4 caps only the managed VM and D36 lifecycle serialization stays unchanged. Escape hatch: `KUBEMETAL_COLIMA_PROFILE` environment override, trimmed and validated against `^[a-z0-9][a-z0-9-]*$`; empty values, `default`, `colima` and `colima-*` fail explicitly, never fall back. Docker operations explicitly use the derived managed context. Saved `colima` context is external, never rewritten or silently promoted: implicit integration is L1; new external targets default to namespace `kubemetal`, saved explicit settings remain intact, including namespace `default`. Read paths using `active_context()` (`access.rs`, `port_forward.rs`, `prefect.rs`) address that **other cluster**, not `colima-kubemetal`, until the owner re-selects the target. This is intended because `colima` is now a different cluster; only saved legacy targets deviate from AGENTS.md’s “default stays colima-only” rule. D10 `host.lima.internal` is a Lima built-in, but the non-default profile bridge is **unverified** and requires on-device evidence. |
| D44 | (2026-10-06, owner decision; refs #22, #98) **KubeMetal does not sign artifacts.** The integrity contract is the sha256 manifests only: `artifact_manifest` `manifest.json` for fine-tuning outputs, and the air-gap bundle's `manifest.sha256` + `digests.lock` + the D42 SBOM binding. These prove **consistency** (the bytes match what was recorded, so corruption and accidental drift are caught), not **authenticity** (who produced them). No cosign/Sigstore/minisign/GPG signature, trust root, or signature-based promotion gate is built or planned; the #22 scope stays at the sha256 manifest. Promotion that is gated on verifying that manifest (e.g. moving a verified fine-tune output from staging to its final directory) is not affected by this decision. Reason: single maintainer, and issue #16 closed with 'no Keychain', so there is no place to hold a signing key. Cost: no authenticity guarantee against anyone who can rewrite both an artifact and its manifest (e.g. whoever controls the transfer medium or the bundle directory); a manifest match must never be reported as 'verified origin'. Escape hatch: revisit by opening a new, narrower issue when a real trigger exists — more maintainers, distribution to third parties, or an external audit. Not affected: macOS code signing of the `.app` for TCC (README, `make app`) is a separate local concern and is unchanged. |
| D45 | (2026-10-06, issue #33 S2 owner decision) **Fine-tune completion means verified exclusive promotion.** `run_mlx_finetune` keeps D40/non-terminal admission first, then creates `~/.kubemetal/adapter-staging/<attempt_id>/out/` and passes it as the wrapper's required `--output-dir`. The wrapper accepts only an existing empty real directory: mlx-lm uses `--adapter-path` as output; mlx-vlm uses `--output-path` (its `--adapter-path` is resume input). Rust records PID + the marker's sysinfo start-time identity; exit 0, a done event for exactly that out directory, sha256 manifest write/verification and exclusive promotion under the deletion IPC's same `adapter_admission` mutex must all succeed before status done / the final `~/.kubemetal/adapters/<name>` are published. Any existing final name is refused, never overwritten or suffixed; legacy directories without a manifest stay untouched. Failed/killed staging remains with durable state; no TTL or automatic deletion. Spawn failure removes only the just-created empty attempt using rmdir, never recursive deletion. Reason: child self-report and file existence cannot prove completion, and reused final names mixed old/new output. Cost: hashing/fsync and retained failed output consume time/disk; callers must choose an unused name. Escape hatch: explicitly choose another name or manually review retained artifacts; no verification bypass. D44 remains sha256 integrity only, no signing. **Warm-start resume, startup reconcile, the list IPC and checkpoint events are NOT part of this slice.** **Scope: only the direct Rust `run_mlx_finetune` path is staged/verified/promoted.** (Superseded in part by D47: the Prefect fine-tune flow and the wrapper's `--legacy-direct-output` were removed, so `--output-dir` is required again and no Prefect path writes into `~/.kubemetal/adapters/<name>`; the S2b deferral is closed. Historical: the first S2 cut broke the Prefect caller, which the legacy flag then patched.) |
| D46 | (2026-10-07, issue #33 S3 owner decision) **Adapter staging inventory is strictly read-only.** `list_adapter_staging` (`services::adapter_staging::list_attempts`) reports each attempt as running / interrupted / would_converge_promoted / unchanged{state} / unknown{reason} / scan_failed{reason}. It never writes a record, moves or deletes anything and never calls `reconcile`, which is NOT read-only (its Verified branch persists `promoted`); the same situation is only reported as `would_converge_promoted`, sharing one precondition function with `reconcile` so the two cannot drift. `unknown` (corrupt record, escaped name, legacy dir without manifest, inconsistent filesystem) is protected and shown, not repaired. Enumeration failure is one `scan_failed` row, never an empty list (D22); a missing staging dir is empty. It does not take the adapter_admission lock, so a listing during promotion/delete may transiently show would_converge_promoted/unknown (acceptable for a read-only view). No resume, events, delete/TTL, startup auto-scan or UI panel in this slice. Reason: the owner contract for the inventory is read-only, and a repairing startup scan would mutate state before any consumer exists. Cost: a crash-window `verified` record stays `verified` until a writer (`reconcile`, a later slice) runs. Escape hatch: remove the IPC command; the service function and D45 behaviour are unaffected. |
| D47 | (2026-10-07, issue #22 / #33 S2b owner decision; amends D19, closes D45's S2b deferral) **Fine-tune is no longer a Prefect flow.** `finetune_flow` and its `finetune` deployment are removed from `scripts/prefect/host_runner.py` (evaluate/ingest stay), the `trigger_finetune_flow` IPC is removed, and `finetune_wrapper.py` drops `--legacy-direct-output` so `--output-dir` is required. The Orchestration card's fine-tune button starts the same `run_mlx_finetune` path as the MLX card (staging, sha256 verification, exclusive promotion, D45). Reason: the Prefect runner is a long-lived process Rust holds no handle on, so Rust cannot own completion for a flow run, and D45 forbids Python-side promotion; leaving the flow served would keep an unverified direct write into `~/.kubemetal/adapters/<name>` reachable from the Prefect UI. UX change: a fine-tune no longer appears as a Prefect flow run (the card's recent-runs list shows evaluate/ingest only), and the toast no longer reports a Prefect run id. Cost: no Prefect-side run history for training. Escape hatch: a future Rust-side flow-run watcher (Rust creates the run, polls its state and performs staging/verification/promotion itself) could re-introduce a Prefect fine-tune flow. A `finetune` deployment registered in an existing Prefect server DB by earlier runs is not touched; with the runner no longer serving it, new runs against it would stay Late. |
| D48 | (2026-10-07, issue #22 AC8 owner decision; extends D44/D45 from promotion time to use time) **A promoted adapter's manifest is verified before it is served.** `start_model_serving` (and `revert_to_last_serving`, which re-enters it) calls `adapter_serving_gate` on the adapter directory it is about to pass as `--adapter-path`, before any process is spawned. Manifest present and valid: serve. Manifest present but any missing/changed/extra entry, or unparseable/unsupported schema: refuse with an error naming the problem and at most 5 files (then `and N more`); the serving slot placeholder is cleared by the existing error arm. Manifest absent (legacy adapter, trained outside the app or before #22): serve as before, D45 never touches legacy directories and it is never reported as verified. No adapter: no check. Hashing runs in `spawn_blocking` with no lock held; `verify_manifest` is reused, no second hasher. Reason: integrity was checked only at promotion, so an adapter modified or corrupted afterwards was served silently. Cost: the adapter is re-hashed on every serve start (proportional to adapter size). Escape hatch: remove the `gate_serving_adapter` call; there is no setting. **Known limitation: legacy adapters without a manifest are served unverified, and the UI does not surface verified vs. unverified (no `ServingStatus` field in this slice).** **Scope is corruption/integrity, not tamper protection:** a `manifest.json` that is deleted (or replaced by a directory) makes the adapter count as legacy/unverified and it is served. **TOCTOU:** the check cannot close the window between verification and MLX reading the files; a modification in that window is served. Finder metadata (`.DS_Store`, AppleDouble `._*`, top-level names only) is never hashed into a new manifest and never counts as an `extra` file on verify (a manifest that already lists such a file still verifies it). `revert_to_last_serving` runs the gate **before** stopping the healthy server, so a refused last-known-good adapter leaves the current server running; `start_model_serving` keeps its own gate for the spawn path. Digest-referenced deployment and quarantine of corrupt adapters are not part of this decision. |
| D49 | (2026-10-08, issue #33 S4; Opus 5.5 approval PASS 2026-10-15) **mlx-lm-only verified checkpoint warm-start.** The wrapper passes `--save-every` (default 100, positive) to mlx-lm 0.31.3 and emits `checkpoint{iter}` only after its save-completed stdout line and observed nonempty numbered weights file. Rust derives every path from the attempt, copies numbered weights plus adapter config into an exclusively created `checkpoints/<iter>/` snapshot, writes/verifies the D44 manifest, fsyncs and durably records `last_checkpoint{iter,manifest_sha256}` before emitting `mlx-training-checkpoint{attempt_id,pid,checkpoint}`. An incomplete snapshot remains retained but unreferenced; rejection is logged and never advertised as verified. `list_adapter_resume_sources` is a read-only inventory of recorded checkpoints from Failed/Killed mlx-lm attempts. The visible UI refreshes this inventory every three seconds in killed/error states because stop intent precedes durable exit classification. It shows every source with its base model because picker paths may be symlinks; the backend rejects a different canonical model before allocating an attempt. `run_mlx_finetune` accepts optional `save_every` and `resume_attempt_id`; it requires the same base-model path and re-verifies the source's pinned manifest, then copies/re-verifies into the new attempt's `resume/` before passing `--resume-adapter-file`. Out remains empty on launch; resume never writes into the source. Final output still requires D45 exit/done/verify/exclusive promotion. **Warm-start restores weights only: optimizer, sampler and iteration counters restart; `iters` is the new run's iteration budget.** Interrupted/VerifiedUnpromoted sources and mlx-vlm resume are refused. mlx-vlm 0.6.7 has no intermediate-save flag and the UI explicitly reports resume unavailable. No GC/TTL/delete change. Reason: preserve recovery utility without calling partial mutable output a checkpoint. Cost: retained snapshot copies consume disk, hashing delays checkpoint events. Escape hatch: use a save interval greater than the iteration budget and start fresh. Integrity is SHA256, not signatures or validation of tensor semantics; the completed-save event is the runtime evidence. Same-user mutation after verification and changes to the base model at the same path remain outside this contract. Existing records deserialize absent recovery fields as None, and new records omit None fields for older readers. Real MLX/service evidence and native Tauri/UI evidence are reported separately. |
| D50 | (2026-11-02, issue #84 Phase 1 detection slice; owner chose "detection slice first") **CuMetal detection is a read-only, optional-dependency probe.** `get_cumetal_status` (`services::cumetal::probe_cumetal`) runs `xcrun --find metal`, `xcrun --find metallib`, `resolve_cli_path` for `cumetal`/`cumetalc`, then `cumetal version` and `cumetal doctor` — every spawn through `external_command` with a timeout (10s; doctor 30s; a timeout is reported as the reason). `available` only if metal, metallib, cumetal and cumetalc are all found AND doctor succeeded; otherwise `unavailable` with the first failing reason (order: metal, metallib, cumetal, cumetalc, doctor) while every probe result actually collected is still returned. A failed probe is `None` + error, never a default (D22); the version is the parsed `cumetal X.Y.Z` token or the raw first line if unparsable; doctor output is not parsed, only success/exit code/≤4 KiB excerpt. CuMetal is an external CLI, not a `LocalInferenceRuntimeAdapter` (docs/20 §3): no feature flag, runtime-harmless when absent. It provides no NVIDIA telemetry. No install, compile/run harness or evidence schema in this slice. Reason: the official Homebrew formula odies without Metal tools and this host has only Command Line Tools, so `unavailable` is the honest, testable Phase 1 result. Cost: the code ships in every build; the doctor output format is unverified, hence the raw excerpt. Escape hatch: remove the IPC command and `services/cumetal.rs`; no other path depends on them. **D58 amendment (2026-11-29):** when an `/Applications/Xcode.app` (or `Xcode-beta.app`) exists but `xcode-select -p` points at Command Line Tools, every probe child gets `DEVELOPER_DIR=<Xcode.app>/Contents/Developer` (the selection itself is never changed), and `CumetalStatus.developer_dir` reports the value used (`null` = inherited). The `available` rule, the probe order and the read-only guarantee are unchanged; `run_cumetal_smoke` uses the same override. |
| D51 | (2026-11-06, issue #84 Phase 1 smoke harness; owner chose the JIT path) **CuMetal CUDA smoke runs through the clang registration/JIT path, not `cumetalc` AOT.** `run_cumetal_smoke` (`services::cumetal::harness`) derives the CuMetal prefix by canonicalizing the resolved `cumetal` (`bin/..`) and requires `include/cuda_runtime.h`, `lib/libcumetal.dylib` and `libexec/cumetal/cuda_toolchain`, else returns `unavailable` + reason (never guessed). Per embedded workload (`scripts/cumetal/smoke/{vector_add,saxpy,reduction}.cu`, `include_str!`, sha256 recorded) in a fresh temp dir (removed afterwards): compile (`/opt/homebrew/opt/llvm/bin/clang++ -x cuda --cuda-gpu-arch=sm_80 -nocudainc -nocudalib`, PATH prefixed with `cuda_toolchain`, 120s) -> link (`xcrun clang++ -lcumetal -rpath`, 60s) -> run (`CUMETAL_TRACE_GPU=1`, 60s), each with its own status (ok/failed/timeout/skipped). Exit 0 = parity pass (needs the program's own metric line), 1 = mismatch, other = run failure. Provenance is parsed from `CUMETAL_PROVENANCE event=kernel_launch` lines; a workload `passed` only if compile/link/run/parity pass AND every launch has `device=apple_gpu` and `launch_success=true`; no line = `unverified`, never a GPU-execution claim (D22). Manifest: cumetal version, clang++ first line, `sw_vers`, arch, Metal toolchain present (D50 `xcrun --find`), prefix, timestamp; failed lookups go to `errors`, not defaults. Admission reuses the GPU-benchmark reservation (`claim_benchmark_reservation` + `check_workloads_for`): refused while training/serving holds the GPU, during a benchmark, or during another smoke run. D50 `state` is unchanged (still doctor-based); the card adds a note that AOT is unavailable without the Metal toolchain while the JIT path can still be verified. Reason: measured 2026-11-06 - JIT works without Xcode while `cumetalc` and `cumetal doctor` fail. Cost: first-launch JIT time; the Apple-GPU claim is CuMetal's self-report (no independent ioreg cross-check yet); assumes the keg-only Homebrew llvm path. Escape hatch: remove `run_cumetal_smoke`, `services/cumetal/harness.rs` and `scripts/cumetal/smoke/`; D50 is unaffected. AOT (`cumetalc`) stays blocked on the Metal toolchain. |
| D52 | (2026-11-08, owner-approved) **Scheduling-only simulated NVIDIA GPU on the app's own k3s node.** `scripts/k8s/simulated-gpu.sh {advertise [N]|retract|status|verify}` (`make sim-gpu-up|down|status|verify`) adds `nvidia.com/gpu`=N (1..8, default 1, non-integers rejected) to the node's `status.capacity` through the node status subresource JSON patch (the documented "Advertise Extended Resources for a Node" method), labels the node `kubemetal.io/simulated-gpu=true` and annotates why. Success is printed only after a read-back shows capacity AND allocatable equal N (D22). Refuses any context other than `colima-<KUBEMETAL_COLIMA_PROFILE>` (D43); external clusters (D26/D30) are out of scope. `verify` (namespace `default`, D38 securityContext, image already on the node with `imagePullPolicy: Never`, traps cleanup and fails if cleanup fails) asserts a pod limiting `nvidia.com/gpu: 1` reaches Running, a pod limiting N+1 stays Pending with `FailedScheduling ... Insufficient nvidia.com/gpu`, and the running pod's spec has no volumes/devices/privileged. Pods get NO device; the hard invariant (K8s never runs compute, real GPU work is host CuMetal/MLX) is unchanged. Reason: test NVIDIA-targeted manifests (resource limits, nodeSelectors) on Apple Silicon without NVIDIA hardware. Cost: a pod that is scheduled has no GPU, so a manifest that really uses CUDA will fail at runtime, not at scheduling; kubelet may reset a manually advertised extended resource on node re-registration or k3s restart (UNVERIFIED - no restart was performed; re-run `make sim-gpu-up`; `status` shows what the node actually reports). Escape hatch: `make sim-gpu-down`; to remove the feature delete `scripts/k8s/simulated-gpu.sh`, its test and the four Makefile targets - nothing else depends on them. |
| D53 | (2026-11-13, #221 A1; IPC owner approval required before merge) **Model-download staging inventory is a separate read-only IPC.** `list_model_download_staging()` accepts no path; derives the same app-owned `model-downloads` sibling as transfer preparation. A blocking worker canonicalizes the server-owned parent, then opens each directory component with no-follow handles and traverses with `openat`/`fdopendir`, without following staging symlinks or reopening descendant paths. Snapshot returns observation time, opaque entry ID, optional byte size, state/reason and scan/entry errors. Only directory identities (device/inode) matching attempts registered in this app process at the snapshot are `active`; every other entry is `unknown`, including IDs naming a live/reused PID or old timestamps. No durable lease or child-liveness evidence exists. Snapshot state is `observed` / `not_created` / `unknown`: only absence under an opened, linked app-owned parent is `not_created`; a missing parent, root disappearing between observation and open, or other open failure is `unknown` with errors, never empty success. A successfully opened/enumerated root is `observed`; unreadable roots, iterator failures, disappearing entries and symlinks surface errors, and incomplete sizes are `null`. Early enumeration termination, including iterator errors and caps, sets `truncated`; both card languages warn that the list may be incomplete. Reason: interrupted private downloads must be visible without entering the model catalog or implying deletion safety (D22). Cost: 3-second read-only polling; at most 128 attempts, 4,096 total entries and 32 directory levels per scan; live sizes are observations, not atomic disk usage. Limits report truncation, never a complete total. Escape hatch: remove this IPC/card and registry; existing `get_model_downloads: Vec<DownloadStatus>` and catalog remain unchanged. No deletion/cleanup, evaluation scratch or legacy partial-model reconciliation; #221 cleanup AC remains UNMET. **(2026-12-07, D61 amendment)** The inventory itself stays read-only; one attempt can now be removed through the separate guarded `remove_model_download_staging` IPC (D61), which addresses the #221 cleanup AC once the owner approves it. **(2026-11-29, D56 amendment)** Entries also report the attempt's own `marker` (`repo_id`/`revision`/`state`, or `null`); it is a record of what the attempt belongs to, never liveness — a failed transfer is no longer cleaned up but kept `interrupted` for exact-match resume. |
| D54 | (2026-11-27, owner request: "clusterdeck처럼 업데이트 기능") **Update discovery is check-and-open, never install.** At launch the app makes one unauthenticated GET to `https://api.github.com/repos/dasomel/kubemetal/releases/latest` (system curl via `external_command`, `--max-time 8`, 10s hard timeout, 256 KiB cap); the app menu gets **Check for Updates…** (after About), which repeats the check on click. A newer **stable numeric** tag (`vX.Y.Z`; drafts/pre-releases/malformed tags never offered) relabels the item `Update Available (vX.Y.Z)…`; a click shows a dialog-plugin prompt and opens only the exact `https://github.com/dasomel/kubemetal/releases/tag/vX.Y.Z` page (re-validated at the sink) in the browser — the user downloads and replaces the app by hand. The launch check is silent on every outcome so offline/air-gapped starts (D25) show nothing; only a menu click reports up-to-date or a fixed failure message (server/proxy output is never reflected). No new IPC command and no capability change — it is Rust-side menu/dialog/opener only. Ported from ClusterDeck ADR-0013 with osascript replaced by the dialog plugin. Cost: no in-app install or signature-verified self-update (Tauri updater would need an update-signing key and `latest.json` per release); one request to GitHub per launch reveals the app version in the User-Agent. Escape hatch: remove the launch-time `run_check` spawn in `update_menu.rs` for manual-only. **Release-signing prerequisite (same date):** `bundle.macOS.signingIdentity: "-"` so CI bundles are ad-hoc signed as a whole (v0.2.0 was linker-signed only and Gatekeeper reported it "damaged"); `release.yml` fails the release if `codesign --verify --deep --strict` fails. `make app`'s `APPLE_SIGNING_IDENTITY` still overrides it locally. |
| D55 | (2026-11-28, user-reported: fresh machine Start failed with `Path not found: ~/.kubemetal/datasets/smoke (… os error 2)`) **Fine-tune data is prechecked by one rule, and the default path gets an explicit, fixed-target sample.** `services::training_dataset` owns the dataset rule: same home-subpath resolution as `validate_home_subpath` (tilde → canonicalize → under HOME), required `train.jsonl` always and `valid.jsonl` only for mlx-lm (mlx-vlm's `--data` folder needs only `train.jsonl` and uses a validation split when present — D29 amendment 2026-11-30; keyed on runtime, not `train_vision`). Two consumers share it: new read-only IPC `inspect_training_dataset(data_path, runtime?)` → `{ state: ok/not_found/not_directory/missing_files/not_allowed, resolved_path, missing_files }`, and `run_mlx_finetune`, which now rejects with the same guidance instead of a raw ENOENT (OrchestrationCard's fixed-path flow benefits too). MlxFineTuneCard inspects 400 ms after the path/runtime changes and again right before Start, never calls `run_mlx_finetune` unless the fresh result is `ok`, and shows "could not check" (not ok) when the inspect call itself errors (D22). New write IPC `create_sample_training_dataset()` takes **no path**: it writes only `~/.kubemetal/datasets/smoke` (`train.jsonl` 12 / `valid.jsonl` 4 / `README.txt` stating it is a pipeline smoke sample, not training data), content `include_str!`-ed from `scripts/data/sample-smoke-dataset/` (single source; a test parses every line), staged in a sibling dir and moved in by one `rename`; a non-empty dir, file or symlink at the target is refused by name — never overwritten or merged. The button shows only when the default path is `not_found` **and the runtime is mlx-lm**: the sample rows are `{"text": …}` with no images, so under mlx-vlm they would not exercise the vision path (which rows mlx-vlm accepts is D29's contract), and it is never offered there. A missing path outside HOME is reported `not_allowed`, not `not_found` (containment is judged on the deepest existing ancestor), and sample creation checks containment before creating any parent directory. Frontend default path lives once in `src/lib/trainingDataset.ts`; a Rust test pins it to the write target. Cost: one extra read-only IPC round trip per edit/Start; the sample trains a meaningless adapter (by design — it exercises the mlx-lm path only, nothing else; the precheck does not prove a dataset's format suits mlx-vlm); a dataset with malformed JSONL still passes the precheck (contents are not parsed). Escape hatch: drop the two IPC registrations and the card block; `run_mlx_finetune` keeps the shared check, which is strictly the old existence check plus a file check. |
| D56 | (2026-11-29, user-reported: `MiniMaxAI/MiniMax-H3` 280 files/61.7GB failed at 272/280 with `…safetensors download failed:` and an empty reason; the file re-queried as 302→200 (4.5GB, not gated), so the failure was transient — then ~60GB of staging was deleted on error, so nothing could be resumed. Amends D22 and D53; fix-on-defect, owner review before merge) **Model downloads report curl failures explicitly, retry and resume per file, pin one commit, and keep a failed attempt for exact-match resume.** (1) *Error detail*: every Hugging Face curl uses `-sS -f -L --connect-timeout 30`; metadata GETs add `--retry 3 --retry-all-errors` with **no** fixed `--retry-delay` (curl's exponential backoff and `Retry-After` apply), body transfers use `--retry 0` (see 3); a failure message always carries the curl exit code (or says there was none — signal), the last HTTP status when curl reported one (`-w '%{http_code}'`, per-file only), and curl's stderr (de-duplicated across retries, capped at 2,000 chars) or the explicit text `curl printed no error text` — never an empty reason. The metadata calls (`/api/models/{repo}` for the commit, the tree listing) use `-f` too, so an HTTP error page fails instead of being parsed as JSON. The tree listing follows the API's `Link: <…>; rel="next"` pages (cursor, ~1000 entries each) until there is none, at most 500 pages; a next link off `api/models/{repo}/tree/{sha}?`, an unparseable link, a failed page or the page cap fails the download instead of publishing a short file list. (2) *Revision pin*: `download_hf_model` resolves `sha` once (40-hex only, else Err) and uses it for `tree/{sha}` and every `resolve/{sha}/…` URL, so resumed bytes cannot mix revisions. (3) *Per-file*: a file whose on-disk size equals the tree's `lfs.size` (else `size`) is skipped; a smaller **LFS** file resumes (`curl -C -`, stall guard `--speed-limit 1024 --speed-time 60`) and, once its size matches, must match the tree's `lfs.oid` sha256 or it is discarded and restarted; a smaller non-LFS file (no sha256 in the tree; small by HF's LFS rule) restarts from zero, as does a larger file or any existing file without a tree size; curl exit 33 (server refused the range) discards the partial. curl does no internal retry on bodies (curl truncates its output back to the run's start before each internal retry, discarding that run's bytes); instead the outer loop retries, each attempt resuming from disk, with exponential backoff 2 s → 60 s cap by consecutive no-progress attempts and at least the server's integer `Retry-After` (read via `-w %header{retry-after}`, capped at 300 s). A file fails after 8 consecutive attempts that add no bytes beyond the file's largest size so far, or 64 attempts in total; curl "success" short of the tree size counts as a failed attempt. Files complete by size on arrival (or skipped) are **not** hashed — only resumed ones. A symlink/non-regular file at a payload path is refused. (4) *Attempt layout*: `model-downloads/<pid>-<stamp>-<n>/{attempt.json, payload/}`; only `payload/` is promoted with the unchanged exclusive rename (D22), then the attempt shell is removed (a leftover shell is logged, not a failed download). `attempt.json` = `{schema:1, repo_id, revision, state}` written atomically (temp + rename, 0600, no-follow); `state` is `in_progress` from creation/adoption and becomes `interrupted` only after the transfer future returned an error, i.e. after every curl child was awaited. (5) *Keep on failure*: a transfer error keeps the attempt and marks it `interrupted` (`DownloadStatus.resumable=true`) unless its payload is provably empty (then removed as before). Promotion failures (EXDEV, destination appeared) and empty-success still remove the attempt, as before. If the marker cannot be rewritten the files stay but `resumable=false` and the error says so. (6) *Adoption* (next `download_hf_model` for the same repo): candidate = real directory (not symlink) with a readable schema-1 marker whose `state=interrupted`, `repo_id` and `revision` equal the newly resolved ones, a real `payload/`, and whose device/inode is **not** registered in this process (D53). Adoption runs under an exclusive `flock` on the staging root (held across list → candidate lock → rename → re-check → marker write), and every attempt holds a `flock` on its own directory for its whole life (close-on-exec, so curl does not inherit it); a candidate whose lock is held — e.g. a second app instance, `make dev` beside the installed app — is skipped untouched. It is claimed by `renamex_np(RENAME_EXCL)` to a fresh attempt name; the moved directory's device/inode must equal the locked descriptor's, else the name is put back, then it is registered and the marker rewritten `in_progress` (`DownloadStatus.resumed=true`). Any doubt skips the candidate untouched and starts a new attempt. A commit mismatch never adopts: the old attempt is left for the user/inventory. `in_progress` attempts — abort, app quit/crash mid-transfer, or another process still writing — are **never** adopted, because no durable liveness evidence exists (D53). (7) *Inventory*: `list_model_download_staging` entries gain `marker: {repo_id, revision, state} | null`, read no-follow relative to the open attempt descriptor (missing = `null`, unreadable/invalid = entry error). It is the app's record, not liveness or deletion safety; `state`/`reason` stay D53's. The card shows "will resume at the same revision" only for a non-active `interrupted` marker. Reason: a transient CDN drop at file 272 must not cost the 271 completed files, and the user must see why it failed. Cost: preserved partial downloads consume disk (up to the full model size, e.g. ~60GB) until they are resumed or removed by hand — there is still no deletion IPC/UI; attempts stopped by abort/quit stay `in_progress` and are never resumed automatically (start over, remove by hand); a different upstream commit starts from zero and leaves the old attempt; a 4xx on a body is retried up to the 8 no-progress attempts with backoff (~4 min) before failing; one extra metadata request per download plus one per extra tree page; hashing resumed LFS files reads each one once more (≈ disk read speed, e.g. ~2 s per 4.5 GB file at 2 GB/s); a resumed non-LFS partial is re-downloaded; flock locks are advisory and only bind KubeMetal processes. Escape hatch: restore delete-on-error in `Attempt::finish` and skip `Attempt::adopt` — the marker and `payload/` layout are harmless without them; `resumed`/`resumable`/`marker` can be dropped together with their UI lines. **(2026-12-03, fix-on-defect)** Every `flock` is released with an explicit `LOCK_UN` before its descriptor closes. Close alone frees the lock only when the last reference to the open file description goes, and a child that any thread is spawning at that instant briefly holds a copy of every descriptor (close-on-exec takes effect only at its exec) — measured: 221/40,000 (posix_spawn) and 1,727/40,000 (fork) close-only releases were still held at the next non-blocking `flock`, 0 with `LOCK_UN`. The adopter's skip-if-locked rule is unchanged; it no longer sees a lock nobody owns. **(2026-12-07, D61 amendment)** Kept attempts no longer need removing by hand: the Model Hub staging card removes one through `remove_model_download_staging` (D61). Adoption skips `removing-*` entries, and `prepare` holds the staging-root lock across adoption and creation. |
| D57 | (2026-11-29, user-reported follow-up to D56: Model Hub showed **61.7GB** for `MiniMaxAI/MiniMax-H3`, whose pinned tree sums to **498.5 GB** (280 files, measured via `lfs.size`/`size`, live check 498,474,749,563 bytes at `12253298…`); the disk had ~285 GB free and nothing checked it; many results also showed "0MB". Amends D56; owner review before merge) **The hub never presents a size it cannot vouch for, and a download refuses to start without room for it.** (1) *Search size*: `HfModel.size_bytes` stays HF's `safetensors.parameters` index estimate (tensor counts × dtype width), which is **not** the repository download size — multi-component repos (diffusers subfolders, variants, text encoders) can be many times larger. The card labels it `weights ≈{size}` / `가중치 추정 ≈{size}` with a tooltip saying so, and the estimate is `null` (nothing shown) when metadata is missing, any dtype is unknown, or the sum is 0 — previously unknown dtypes counted as 0 bytes and produced undercounts and "0MB". No per-result tree calls (one search page would cost N extra requests). (2) *Real total*: once `download_hf_model` lists the tree at the pinned commit (D56), `DownloadStatus.total_bytes` = sum of `lfs.size` (else `size`) over files, or `null` if any file is unsized; the status card shows it. (3) *Disk precheck*: inside the attempt and before any transfer, a blocking worker computes remaining = Σ expected − bytes already present (a regular file no larger than expected counts as present; oversized/unsized files restart and count 0), reads `statvfs` (`f_bavail × f_frsize`) on the payload directory's volume, and refuses when free < remaining + max(5% of remaining, 2 GiB). The error names needed, margin, required and free in decimal GB **and** bytes; the status ends `error` with that reason. A refused fresh attempt is removed (empty payload); a refused adopted attempt stays `interrupted` and resumable (D56). A `statvfs` failure is an error, never a pass. **Fail-closed on unknown sizes**: if any tree file has no listed size the download is refused with `Hugging Face listed no size for N of M files; cannot check free disk space` (the HF tree lists `size` for every file in practice, so this does not block normal repos). Remaining bytes count an existing file as present only when it is complete or an LFS partial that will be resumed. UI sizes use decimal units (1 GB = 10^9 B) like Hugging Face and the error text, choosing the unit by the rounded value (999.6 MB reads `1.0 GB`, never `1000 MB`). Reason: a 498.5 GB download into 285 GB free would have filled the disk hours in, from a size the UI made up. Cost: the search figure stays an estimate (labelled), the real total appears only after starting a download; the margin can refuse downloads that would barely fit; a repo with any unsized file cannot be downloaded until HF lists the size; free space is a point-in-time check — other writers can still fill the disk mid-transfer (curl then fails and D56 keeps the partial). Escape hatch: drop the `check_disk_space` call in `download_plan` and the `total_bytes` field/UI line; the estimate label is UI-only. |
| D58 | (2026-11-29, owner request: guided, button-driven CuMetal setup; IPC owner approval required before merge) **CuMetal setup is user-initiated only, from a fixed allowlist, without sudo; success is the re-probe, never an exit code.** `services::cumetal::setup` derives three steps from probes, never assumptions: (1) *Xcode* — `xcode-select -p` (read-only) and `/Applications/Xcode.app`, `/Applications/Xcode-beta.app` (the selected developer dir wins when it is an Xcode; an inherited `DEVELOPER_DIR` pointing at an Xcode is honored). Missing → `open_xcode_store_page` opens the fixed `macappstore://apps.apple.com/app/id497799835` (https fallback `https://apps.apple.com/app/xcode/id497799835`); the user installs Xcode (~10+ GB, Apple ID). Present → read-only `xcodebuild -checkFirstLaunchStatus`; nonzero = `attention` with `open_xcode_app` (the user accepts the license in the GUI; `xcodebuild -license accept` needs sudo and is never run); spawn failure = state unknown, said so. (2) *Metal Toolchain* — `pending` when Xcode exists, its first-launch check did not report pending tasks (`needs_attention` → `blocked`; an `unknown` check does not block) and `xcrun --find metal/metallib` fails; runs `xcodebuild -downloadComponent MetalToolchain`. (3) *CuMetal CLI* — `pending` when the toolchain is present, `cumetal`/`cumetalc` are missing **and the system `xcode-select` selection is the Xcode the probes use** (`homebrew_selection_mismatch` false; the selection is read with `DEVELOPER_DIR` removed); runs `brew tap lulzx/tap`, `brew trust --formula lulzx/tap/cumetal`, `brew install lulzx/tap/cumetal` (trust scope = that one formula of a third-party tap); under a `DEVELOPER_DIR` override it is `attention` instead, with a copyable `sudo xcode-select -s <Xcode.app>/Contents/Developer` that the user runs (never the app) — Homebrew does not pass `DEVELOPER_DIR` through (Homebrew 7.0.17: `bin/brew` re-execs with `env -i` and an allowlist, `extend/ENV/shared.rb` lists it in SANITIZED_VARS, the `shims/mac/super/bin/xcrun` shim unsets it), so the formula's `xcrun --find metal` would see CLT and odie only after installing llvm; after the switch the override disappears and the step becomes `pending`; no `brew` → `manual` with `open_homebrew_page` (fixed `https://brew.sh`) and the copyable official install command, never run by the app. A step already satisfied by any means is `done`; a step whose predecessor is not done is `blocked`. **Rules:** the frontend passes only a `SetupStep` enum (`metal_toolchain` \| `cumetal_cli`) — no command, path or URL; the backend re-probes and refuses (`Err`) unless the step is `pending`. Every argv is a compile-time constant (`plan()`), spawned through `external_command`. The app never runs sudo or `xcode-select -s`: when Xcode exists but CLT is selected, the **xcrun/xcodebuild children** — D50 probe, D51 smoke, the Metal Toolchain step (a direct `xcodebuild` child, never run under brew) — get `DEVELOPER_DIR=<Xcode.app>/Contents/Developer` (both honor it, measured 2026-11-29: `DEVELOPER_DIR=/nonexistent/Dev xcrun --find clang` and `… xcodebuild -version` → `missing DEVELOPER_DIR path`); brew children get none. An inherited `DEVELOPER_DIR` pointing at an Xcode is set explicitly; one that is not an Xcode is removed for children (or replaced by the override), so the panel reports exactly what children see. Before steps 2–3 the panel shows a dialog-plugin `ask()` stating the commands, source (Apple; the third-party `lulzx/tap` and its single-formula trust), approximate size/time (labelled unmeasured) that the tap stays added and the per-formula trust persists in `~/.homebrew/trust.json` (`$XDG_CONFIG_HOME/homebrew/trust.json` when set; undo with `brew untap` / `brew untrust --formula`), and that nothing has been installed yet (read-only probes did run). One job at a time (`ALREADY_RUNNING` otherwise); the child runs in its own process group with `kill_on_drop`, cancel/timeout SIGTERM the group, then SIGKILL the group after ≤5s even if the leader already exited; the group is also SIGKILLed after a normal leader exit, when the run future is dropped, and on app exit (`RunEvent::Exit`); a cancel during the pre-start re-probe makes `start` return an error and nothing runs; pump tasks are aborted 2s after the child ends; `\n` and `\r` both end a line (a `\r` line is replaced by the next, so progress shows live), each line capped at 1000 bytes while reading; a signal death is reported as the signal; timeouts 60 min (toolchain) / 120 min (cumetal); output is the last 200 lines (≤1000 bytes each) with a dropped-line count, verbatim. When the job ends (any way) the backend re-probes; `verified` only if that probe shows the step `done`, else `not_verified` (exit code and error shown) or `cancelled`. Copyable commands come from the same `plan()`; only the Metal Toolchain line carries the `DEVELOPER_DIR=` prefix (a prefix on brew would be a false promise). Detection stays read-only (D50); the card copy says installs happen only on a confirmed button press. Reason: the honest CLT-only result (D50) left the user with a three-tool manual sequence, and a successful Xcode install would still have read as missing while CLT stayed selected. Cost: the app now spawns installers that use the network and write gigabytes to disk; the consent dialog is a frontend gate (the backend gate is the allowlist plus the `pending` precondition); Xcode itself and Homebrew stay manual, and a Mac that got CLT before Xcode needs one user-run `sudo xcode-select -s` before the brew step; whether `-downloadComponent` needs privileges and what `-checkFirstLaunchStatus` returns for an unaccepted license are unverified on the CLT-only development Mac. Escape hatch: remove the setup commands (`get_cumetal_setup_status`, `open_xcode_store_page`, `open_xcode_app`, `open_homebrew_page`, `start_cumetal_setup_step`, `get_cumetal_setup_job`, `cancel_cumetal_setup_job`), `services/cumetal/setup.rs` and `CumetalSetupPanel`; D50/D51 keep working (keep or drop the `DEVELOPER_DIR` override independently). |
| D59 | (2026-11-29, owner decision after the Model Hub upload failure) **SeaweedFS data lives on a PVC, not an emptyDir.** `seaweedfs-data` (RWO, 50Gi request, no `storageClassName` — default StorageClass, `render.sh --storage-class` patches every PVC by kind) is mounted at `/data`; the Deployment uses `strategy: Recreate` (`rollingUpdate: null` so an existing RollingUpdate Deployment accepts the apply). Reason, measured on colima 2026-11-29: the emptyDir sat on the node root disk (19G, 17G free) while local-path PVCs sit on the data disk (`/var/lib/rancher`, 98G, 80G free), so one 16GB model could push the node into disk pressure, and any pod recreation (including every manifest change) wiped all buckets — MLflow artifacts and uploaded models. Container memory stays 512Mi with `GOMEMLIMIT=384MiB` (same date; without it large uploads OOMKill the Go process). Cost: the first apply recreates the pod and the old emptyDir contents are lost (no migration — the data was already non-durable); local-path does not enforce the 50Gi request, so the real bound on colima is free space on the data disk; on external clusters (L2) a real 50Gi volume is provisioned; uploads have no free-space precheck. Escape hatch: change the request before first provision (PVC size is immutable on local-path), or delete the PVC to reclaim the space. |
| D60 | (2026-11-29, owner report: serving failed with `ValueError: Model type qwen3_5 not supported`; filesystem/process behavior change) **The MLX venv is built by the newest stable Python at or above 3.11, chosen by measured version, and an existing venv on an older Python is reported and can be rebuilt.** Cause, measured on the owner's Mac: `setup_mlx_env` ran `python3 -m venv`; Homebrew linked only versioned interpreters, so `python3` resolved to the Command Line Tools 3.9.6, and pip on 3.9 resolves mlx-lm to 0.29.1 without any error (mlx-lm 0.32.2 has `requires_python >=3.11`). **Selection** (`services::python_env`): every file named exactly `python3` or `python3.<digits>` in the D5 search paths is run (`-I -c`, 5 s bound) and the highest `sys.version_info` with `releaselevel == final` and `>= MIN_PYTHON (3, 11)` wins — the constant is the single place the minimum lives, a filename is never trusted, two names for one binary are probed once (the versioned name is kept). A pre-release is never auto-selected (no wheels for an unreleased ABI). No qualifying interpreter → setup fails naming what was found plus an install hint, and creates nothing. **Status**: `check_mlx_env` reports the venv's version from the venv interpreter itself (`pyvenv.cfg` only as fallback, source reported, disagreement reported) and `python_state` `too_old`/`newer_available`/`current`/`unknown`; a too-old or unmeasured venv is never shown as ready, though nothing is hard-blocked (older models still run) — the training/serving tabs show a note, and a `Model type … not supported` serving error gets a rebuild hint under the unmodified raw error. **Rebuild** (`setup_mlx_env {rebuild: true}`, confirmed in the UI): refused while training, serving, the GPU benchmark, a serving revert, the Prefect runner or another feature's pip install uses the venv; built in sibling `venv.rebuild-tmp`, installed, `import mlx_lm` verified, embedded paths rewritten to the final location (a venv is not relocatable — measured: only `bin/*` scripts and `pyvenv.cfg` embed the path), then the old venv moves to `venv.previous` (one backup, the earlier one is deleted) and the new one into place, then `bin/pip` and `import mlx_lm` run once more; any failure leaves or restores the old venv and reports the real error. While it runs, training/serving/benchmark/Prefect/RAG-install starts are refused. No sudo, no brew — installing a Python stays the user's action. Cost: the status poll now also lists the search directories (probes are cached per resolved binary + mtime, so interpreters are re-run only when they change); a rebuild re-downloads several GB and the backup doubles the venv's disk use until deleted; packages other features installed (RAG, Prefect, lm-eval) are gone after a rebuild and their cards, which probe by `import`, show not-installed until set up again; "highest stable" can be a Python for which a dependency has no wheel yet — then pip fails, the old venv stays, and the override is the way out; short-lived untracked venv children (RAG query/index, ingest) are not part of the busy check, and the check against the Prefect/RAG installers is not under one lock (a start in the same instant can slip through); `/usr/bin/python3` is not probed when no developer tools back the shim (running it would open the macOS install dialog — not verified on a Mac without the tools). Finding recorded with this decision: mlx-vlm 0.8.1 (what any new venv gets) no longer ships `mlx_vlm.lora` (replaced by `mlx_vlm.train`, tqdm progress), so VLM fine-tuning (D29) does not run there — the wrapper now says so up front (since ported to `mlx_vlm.train`: D29 amendment 2026-11-30); `mlx_vlm.server` and all mlx-lm flags the app passes are unchanged. Escape hatch: `KUBEMETAL_PYTHON=<absolute interpreter path>` replaces the scan (still probed, still must be >= 3.11, pre-release allowed, a bad value is an error not a fallback); delete `~/.kubemetal/venv.previous` to reclaim space, or move it back by hand to undo a rebuild. **(2026-12-03, PR #296 review follow-ups)** *Interpreter shown vs used*: the confirm dialog names the interpreter from the last status check and says so; the build selects again (uncached) and `env_setup` now reports the one it actually used (`python`, `python_version`), which the card shows after a build. *Hints*: the too-old note, the start note and the `Model type … not supported` hint no longer say a rebuild fixes it (measured only for `qwen3_5`); they say a rebuild installs the current mlx-lm, which supports newer model types, and that sentence is omitted when no interpreter qualifies (Rebuild disabled). *Crash safety*: an app killed between the swap's two renames leaves no `venv` and a usable `venv.previous` (usable = real directory whose `bin/python` resolves to a file). Status reports that as `venv_backup_recoverable` (never while a setup runs — mid-swap it is expected); setup and rebuild first rename `venv.previous` back to `venv` and remove the cut build's staging dir (it may be complete, but nothing proves it). An existing `venv` that cannot run never replaces a usable `venv.previous`: it is removed instead, and a failed post-swap verification then leaves the backup recoverable. *`KUBEMETAL_PYTHON` launch scope* (measured with a scratch .app on this Mac): the variable is read from the app process's environment when status or setup runs. A shell export reaches `make dev` and an `open` from that shell, but **not** a Finder launch; for a Finder-launched .app use `launchctl setenv KUBEMETAL_PYTHON /abs/python3.x` and then (re)launch the app — it reaches apps launched afterwards, not a running one, and does not survive logout/reboot (`launchctl unsetenv` removes it). |
| D61 | (2026-12-07, #221 cleanup AC; amends D53 and D56; IPC/filesystem-deletion design change — **owner approval required before merge**) **One model-download staging attempt can be removed by the user, behind guards that refuse rather than guess.** `remove_model_download_staging(id)` accepts only an inventory id (no path): `[A-Za-z0-9._%-]`, ≤255 bytes, `%XX`-decoded, and accepted only if re-encoding the decoded name gives the same id (one name, one id; `%41`, `%2f` refused) and the name is a single component (no `.`, `..`, `/`, NUL). It runs in a blocking worker (`services::model_download::removal`): the staging root must be a real directory (missing → `not_found`, symlink/file → `not_a_directory`, never an empty success); it takes the **staging-root `flock`** (the same lock as adoption); the entry must be a real directory; an attempt registered in this process with matching device/inode is refused `active`; a non-blocking `flock` on the attempt must succeed (`in_use` otherwise — a live KubeMetal download in any instance holds it) and the locked descriptor's device/inode must equal the observed one (`identity_changed`). Its size is measured with the inventory's bounded no-follow walk and returned as `observed_bytes` (`null` if incomplete) — an observation, not bytes freed. The attempt is renamed exclusively to `removing-<pid>-<stamp>-<n>` in the same root and the moved directory's identity re-checked (else the name is put back and the call refused); `attempt.json` is unlinked first, relative to the locked descriptor, so a half-removed attempt can never be adopted; then `std::fs::remove_dir_all` (openat/no-follow on macOS: symlinks in the payload are unlinked, never followed). Every refusal starts with a reason code: `invalid_id`, `not_found`, `not_a_directory` (including a symlink/non-directory swapped in before the lock — ELOOP/ENOTDIR), `active`, `in_use`, `identity_changed`, `io_error` (any other OS failure), `partially_removed`. Success is returned only once the tombstone is observably gone; otherwise `partially_removed` in one of two forms: `partially_removed: <tombstone id>; attempt marker could not be removed (<os error>); this build will not resume it`, or `partially_removed: <tombstone id>; marker removed, will not resume: <detail>`. Inventory reports `removing-*` entries as `unknown` with reason `removal_incomplete` — a removal still running (the inventory takes no root lock) or one that stopped part-way; adoption skips the prefix explicitly; removing that id again skips the rename and continues under both locks. **Gap closed in the same change**: `Attempt::prepare` now holds the staging-root lock across adoption *and* creation (`adopt` takes the caller's guard), because `create` did mkdir → register → marker → lock without it, so a fresh attempt was briefly unregistered and unlocked — a removal could have taken it. UI: a Remove button per non-active entry, a native `confirm` naming id/size/repo, and — when the attempt has no marker or its marker is not `interrupted` — an explicit statement that nothing proves it is unused (an older KubeMetal build or a still-exiting curl). Reason: interrupted attempts can be ~60GB (D56) and could only be removed by hand. Cost: `in_progress`/legacy/no-marker attempts are protected only by locks that older builds never took, so their safety rests on the user's confirmation; disk space returns only after any process holding an open file exits; if the marker unlink itself fails, "never adopted" holds for this build onward only — an older KubeMetal build does not skip the `removing-` prefix and could still adopt that tombstone; a download waits on the root lock while a removal deletes (blocking worker, not the UI thread), and a staging root that cannot be locked now fails the download instead of creating an unguarded attempt; `flock` binds KubeMetal processes only. Escape hatch: unregister the IPC and drop the button — inventory and adoption are unchanged apart from the `removing-` skip and the root lock in `prepare`, both harmless without removal. |
| D62 | (2026-12-22, #17/#13 E1; owner-approved 2026-12-22) **Post-ready serving stall detection is notify-only, gated on initial readiness, and never signals or restarts processes automatically.** An independent background task (`services::mlx_lifecycle::serving_watchdog`, spawned alongside `wake::spawn_heartbeat` without modifying `commands/mlx.rs`) monitors `MlxState.serving` only after `MlxState.last_known_good_serving.pid == serving.pid` (initial ~60s startup healthcheck completed; placeholder `pid == 0` and unready PIDs stay `starting`). Every 15s it calls `commands::access::check_serving_health` (`/v1/models`, 2s timeout) and verifies `pid_is_alive(pid)` both before and after the probe, skipping while a previous probe is still in flight. While `serving_needs_reverification` is set (post-wake) it skips for a grace period of 3 ticks (~45s) and then probes anyway, because only a successful health check clears that flag and a server stuck after wake would otherwise never be reported. On wake the failure streak is reset to 0; an already `unresponsive` PID keeps its state and count (no duplicate event) until an HTTP 200. A probe that could not be run (curl missing or failing to launch) is not counted as a server failure and is recorded in `last_error` only. **Blind spot:** a model whose startup healthcheck exceeds ~60s never gets `last_known_good_serving`, so it stays `starting` and is never monitored (the UI notice shows nothing for `starting`). Only **3 consecutive failures (~45s) while the PID stays alive** transition state to `unresponsive` (1–2 transient failures stay `healthy`; a dead PID resets to `idle` and is left to `run_serving_reader`; PID changes or stop reset counters and discard stale probes). A subsequent HTTP 200 returns to `healthy`. On `unresponsive` / `recovered` transitions it records a `GuardrailEvent` (`action: "reconcile"`, `reason: "serving_unresponsive"` / `"serving_recovered"`, details `port=<port>, consecutive_failures=<N>, probe_result=<result>`) via `recovery_events.rs` and emits `"mlx-serving-watchdog"`; read-only IPC `get_serving_watchdog_status()` exposes the synced `ServingWatchdogStatus`. The UI (`MlxServingWatchdogNotice` in `MlxStudio` Serving tab) states honestly (D22) that the process may be stalled **or** busy with a large request from an external client or cluster pod — **external/pod traffic is unobserved by the app** — and offers only a user-confirmed Stop button calling existing `stop_model_serving` with manual restart guidance. No HTTP proxy, no chat in-flight IPC, no oMLX daemon, and no automatic SIGTERM/restart. Reason: a hung serving process whose PID stays alive never triggers `run_serving_reader`, while killing an unresponsive server automatically could abort legitimate long-running external/pod inference. Cost: up to ~45s detection latency; one local `/v1/models` curl every 15s while serving is ready; false positives during >45s single-threaded inference saturation from unobserved external/pod traffic (mitigated by notify-only UX). Escape hatch: remove `spawn_watchdog`, `get_serving_watchdog_status`, `ServingWatchdogState`, and `MlxServingWatchdogNotice`; `start_model_serving`, `stop_model_serving`, and wake reverification are untouched. |
| D63 | (2026-12-22, #17; 오너 승인: 추가 필드와 이 결정) **시스템 헬스를 6-상태(`ready`/`pending`/`warning`/`failed`/`stopped`/`unknown`)와 안정 원인 코드(D31)로 분류한다.** `services/health_classification.rs`가 이미 받아 온 관측값만으로 판정하며 새 CLI 호출·IPC 커맨드는 없다. 기존 `overall`(`healthy`/`degraded`/`unknown`) 필드와 값은 그대로이고 `overall_detail`·`components`가 병행 추가된다. 우선순위 `failed > warning > unknown > pending > stopped > ready`, 아무것도 관측 못 하면 `unknown`. Colima 중지는 `colima status`가 "is not running"이라고 확인한 경우에만 `stopped(colima_stopped)`이고, 그 밖의 종료 실패나 읽을 수 없는 출력은 `status_probe_error` → `failed(probe_failed)`다. 확인된 중지일 때 그 때문에 실패한 colima kagent 조회도 같은 상태로 본다(에러 원문은 `cause_detail`). `pending`은 기동 증거가 있을 때만 쓴다: 스택은 파드 목록이 관측됐고 장애 0이며, 미준비 Deployment 전부가 롤아웃 중이거나 미준비 스택 파드 전부가 기동 대기(`stack_starting`, stop/start 뒤에는 Deployment 조건이 `NewReplicaSetAvailable`로 남는다)일 때다. 장애 집계는 init 컨테이너도 본다. L2 외부 대상은 `stack_pending_pods > 0`이면 `ready`가 아니라 `pending(stack_starting)`. 화면 헤드라인은 원인 컴포넌트를 함께 표시한다. kagent는 미준비 파드 전부가 기동 대기(`kagent_starting`). `kubernetes: false`는 기동 중이라는 증거가 아니므로 `failed(kubernetes_inactive)`. `kubectl get deploy` 실패는 `stack_probe_error`로 남겨 `failed(probe_failed)`이며 '미배포'로 읽지 않는다(D22). L1의 kagent 미설치는 `failed`, colima·L2의 미설치는 옵트인이라 컴포넌트만 `stopped`이고 전체 판정을 낮추지 않는다(D30/D33). 비용: 소비자가 두 판정 필드를 보게 된다. 탈출구: `overall`만 읽으면 이전 동작과 같다. |
| D64 | (2026-12-22, issue #58; owner-approved IPC & policy; extends D12/D35/D48) **Durable serving configuration history & revert-to-previous for MLX and oMLX.** `services::mlx_serving_recovery` persists start history to `~/.kubemetal/serving-config-history.json` (schema v1, `0600`, atomic temp+fsync+rename, capped at 20 newest-first entries) across app restarts. Entries carry `{ id, started_at, runtime_family: "mlx" \| "omlx", mlx: Option<MlxServingConfigSnapshot>, omlx: Option<RuntimeLaunchConfig>, health_verified, verified_at, fingerprint }` (SHA-256 over canonical fields) and never store secrets (`api_key` is absent from `RuntimeLaunchConfig` and rejected by `deny_unknown_fields`). Corrupt JSON, unsupported `schema_version`, mismatched payloads, a fingerprint that does not match the recomputed one, or symlinks fail closed with an explicit error and never overwrite the file (D22/D49). Missing file returns an empty list. An unreadable history does not disable the in-memory `last_known_good_serving` rollback, and the UI says how to recover (rename or delete the file). Both `start_model_serving` (MLX) and `start_local_inference_runtime` (oMLX) record an entry with `health_verified: false` on spawn (on the blocking pool) and update `health_verified = true` + `verified_at` only while the same PID still owns the active slot and only after the background check passes: for MLX a one-token completion with the exact `--model` value, within 180 s (mlx-lm 0.31.3 answers `/v1/models` and `/health` with 200 even when the model failed to load); for oMLX `/health` 200, which confirms the server but no particular model. **Limit:** mlx-lm 0.31.3 resolves its default model without `--adapter-path`, so for an mlx-lm entry with an adapter `health_verified` confirms the base model only. `MlxState.last_known_good_serving` and the `revert_to_last_serving` signature are unchanged. The main "Revert to Previous" button targets the newest **verified** entry whose configuration differs from the running one ignoring the port, falling back to `last_known_good_serving`; unverified entries are reachable only from their own row. The running oMLX configuration comes from the backend (`managed_process.config`/`config_fingerprint`), never from the editable form. New IPCs: read-only `list_serving_config_history()` and `revert_serving_config(entry_id, expected_fingerprint, acknowledge_unverified)`. Before stopping any running server, `revert_serving_config` acquires the lifecycle reservation and validates gates: `mlx` runs `claim_serving_lifecycle` (one reservation shared by start, stop and revert) → `check_serving_admission`, refusing a current server that is still starting → `check_current_spawn_admission` → `check_revert_configs` (D48 `gate_serving_adapter` and runtime module for the target **and** for the running config, which must be restorable; then the port); `omlx` claims the lifecycle reservation it shares with start and stop, then runs `build_omlx_command` path/option validation on the target and the running config, and the port check. `replace_running_config` owns the order: if the target is known not to have started (the process exited, the server answered the test completion with an error, or mlx-lm's stderr shows its generation thread died), a target still alive is stopped, the captured previous configuration is started again and the error states which state resulted. The oMLX stop waits up to 90 s (oMLX 0.8.7: 5 s drain, engine unload, up to 60 s worker teardown); past that the error says it is still shutting down and nothing is started. This happens only inside the user's revert call; there is no background restart. A target neither confirmed nor failed within the window (180 s MLX, 15 s oMLX) is reported as unconfirmed, and a later crash is not rolled back. User start/stop and the GPU benchmark are refused while a revert runs. **Owner policy (2026-12-22):** reverting to an entry with `health_verified=false` IS allowed, gated by an additional explicit warning confirmation dialog in the UI (`confirmAndRevertEntry` with synchronous double-click guard) and enforced by the backend, which refuses without `acknowledge_unverified` before stopping anything; this supersedes any verified-only wording. Out of scope: manual history edit/delete UI, remote `ModelConfig` re-sync (covered by D32), and per-model oMLX admin API settings (pin/TTL) snapshots. |
| D65 | (2026-12-23, #344; extends D29/D48; process-launch change) **Serving an adapter on mlx-lm starts `scripts/mlx/serve_mlx_lm.py`, not `python -m mlx_lm server`.** Reason: upstream `ModelProvider.load` files the CLI `--adapter-path` under `"default_model"` only, so the base model answered silently: 0.31.3 for every request, 0.32.2 for requests naming the `--model` path (the form the playground and load probe send). The launcher wraps `load` and passes the CLI adapter when the request named no `adapters` and resolves to `--model` (the same path or the same file on disk); explicit `adapters` and other models keep upstream behaviour (including 0.32.2 replacing `adapters` when `model` is omitted). It does not write `_adapter_map`, which would override explicit values. **Fail closed:** it exits nonzero if the upstream shape it relies on is absent, and raises if, after a load that should carry the adapter, mlx-lm's `model_key` does not name it — that is mlx-lm's own record, not an inspection of the weights (reported through the generation-thread traceback on 0.31.3 and the load probe's error response on 0.32.2); a missing script is a start error, never a plain `-m mlx_lm` fallback. Serving without an adapter and mlx-vlm keep their argv. The launcher is classified as MLX only as an absolute interpreter script ending `scripts/mlx/serve_mlx_lm.py`, like the finetune wrapper. **Cost:** the app depends on upstream internals, so an mlx-lm refactor can make adapter serving refuse to start until the launcher is updated; on 0.32.2 the probe shows only "generation thread died" and the cause stays in stderr. **Escape hatch:** remove the launcher once upstream applies the adapter to path requests. |
| D66 | (2026-12-23, #345; amends D20; changes evaluation behaviour) **The Prefect `evaluate` flow evaluates exactly what the app serves, or fails.** `trigger_evaluate_flow` takes model, adapter and pid from the backend's own `MlxState.serving` (never the frontend or `/v1/models`) and refuses when nothing is served, it is still starting, the requested port differs, or the runtime is mlx-vlm (no `/v1/completions`). `host_runner.py` requires, before and after `lm_eval`, that the pid's command line is that server for exactly that port, model and adapter (or none) and that it listens on the port; otherwise the run fails and nothing is written to MLflow. The observed command line is never raised, logged or recorded (`serving_pid` can be set from the Prefect UI, so it may be another process's argv with secrets); errors name the pid, the expected values and the failed check. MLflow params add `adapter_path` ("none" when absent), `serving_pid`, `serving_started`. `--model_args` is JSON so paths with `,`, `=` or spaces are not split. The deployment is `evaluate/served-model`, so a runner started before the upgrade is reported as needing a restart. Reason: mlx-lm loads whatever `model` a request names and lists HF cache repos before the served path, so the first `/v1/models` entry (or a URL fallback) evaluated another model and recorded it (D22). Cost: **a server the app did not start (by hand, or left from an earlier app session) can no longer be evaluated**, and neither can oMLX; the check depends on macOS `ps`/`lsof` and on the `serving_args` command shape (pinned by a test). Escape hatch: restart serving from MLX Studio; `lm_eval` can still be run by hand against any server. |
| D36 | (2026-09-08) **Colima lifecycle mutation은 프로세스 전체에서 하나만 실행한다.** `services/lifecycle_guard.rs`의 atomic RAII 토큰이 `start_cluster`와 `stop_cluster`을 즉시 try-acquire하며, 이미 실행 중이면 대기열을 만들지 않고 `colima lifecycle busy: <operation> in progress` 오류를 반환한다. 토큰은 모든 Result 조기 반환과 panic unwind에서 Drop으로 해제된다. `get_cluster_status` 같은 읽기 전용 조회와 Colima lifecycle CLI를 실행하지 않는 air-gap 설치는 대상이 아니다. 새 `colima start`/`stop`/`delete` 경로를 추가할 때는 `Operation`에 등록하고 같은 가드를 획득해야 한다. |
| D3 | IPC 커맨드명 통일: `get_system_metrics`, `get_cluster_status`, `start_cluster{cpu,memory}`, `stop_cluster`, `provision_mlops_stack`, `start_port_forward`, `stop_port_forward`, `run_mlx_finetune`, `kill_mlx_process`(뒤 2개는 이름만 예약). |
| D4 | UI의 CPU/메모리 하드코딩("6 CPU / 12GB") 제거 → `get_system_metrics`로 감지한 전체 RAM 기반 자동 산정(16GB→VM 4GB/2CPU, 32~48GB→8GB/4CPU, 64GB+→12GB/6CPU). |
| D5 | (2026-07-25 보강) macOS `.app`은 로그인 셸 PATH를 상속하지 않아 `Command::new("colima")`가 실패한다 → `resolve_cli_path`가 절대경로를 탐색해 실행한다. 탐색 경로는 `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`이며 **`augmented_path()`가 자식에게 물려주는 `STANDARD_SYSTEM_PATHS`를 반드시 포함해야 한다** — 둘이 어긋나면 자식은 찾는 바이너리를 우리는 못 찾는다. 실제로 `/bin`이 빠져 있어 `external_command("bash")`가 실패했다(macOS의 bash/sh는 `/bin`에만 있다). 이 포함 관계는 `search_paths_cover_standard_system_paths` 테스트로 고정했다. |
| D6 | colima 상태 출력(logrus)은 stderr로 나가 stdout 문자열 매칭은 항상 실패한다 → `colima status --json`을 serde로 파싱, `vm_type` 하드코딩 제거. |
| D7 | async `tauri::command` 내부의 `std::process::Command::output()` 블로킹 호출 금지(특히 수 분 걸리는 `colima start`) → `tokio::process::Command` 사용. |
| D8 | wry(WebView)는 JS `alert()`를 지원하지 않는다 → 프론트 훅에서 `@tauri-apps/plugin-dialog`의 `message`/`ask` 사용. |
| D9 | 매 호출 `System::new_all()` 생성 대신 `tauri::State<Mutex<System>>`로 앱 시작 시 1회 생성 후 `refresh_*`만 수행. |
| D10 | `mac-gpu-bridge.yaml`은 `type: ExternalName`이며 `ports` 필드를 선언하지 않는다 — ExternalName은 CNAME 별칭일 뿐 포트 프록시를 수행하지 않으므로, 클라이언트가 대상 포트를 직접 지정해야 한다. **(2026-07-26 개정 — 대상이 IP면 이 형태를 쓸 수 없다)** ExternalName은 **DNS 이름만** 허용한다. colima는 `host.lima.internal`이라는 이름이 있어 성립했지만, 호스트를 IP로만 가리킬 수 있는 클러스터(예: VirtualBox/VMware host-only 네트워크의 `192.168.56.1`)에서는 CoreDNS가 `192.168.56.1.`로 CNAME을 만들고 그것은 유효한 호스트명이 아니라 조회가 **NXDOMAIN으로 끝난다**. narwhal 실측(2026-07-26): 파드 3종은 전부 Running이었는데 브리지만 조용히 죽어 있었고, `ExternalName` 필드 값만 IP로 치환한 렌더는 admission도 rollout도 통과했다 — 즉 **모든 게이트가 초록인 채로 기능만 죽는다**. 개정: 브리지 대상이 IP일 때는 `render.sh`가 매니페스트를 **셀렉터 없는 `ClusterIP` Service + `EndpointSlice`**로 갈아끼운다. 이 형태는 Endpoints가 포트를 요구하므로 D10 본래의 "포트 무관" 성질을 포기하며, 기본 노출 포트는 `--bridge-ports`(기본 `8080,8081` — 8080은 D1의 모델 서빙 포트, 8081은 docs/08에서 kagent가 실제 소비한 포트)로 지정한다. DNS 이름을 쓸 수 있는 대상(colima)은 기존 ExternalName 그대로다. 실측 확인(2026-07-26, narwhal): 파드에서 `http://mac-gpu-service.kubemetal.svc.cluster.local:8080/`로 Mac 호스트의 응답 수신. **(D30 참조)** 외부 클러스터에서 이 브리지는 L2 풀스택 옵트인 경로의 구성요소다 — L1 에이전트 온리는 브리지를 깔지 않는다. |
| D26 | (2026-07-26) **배포 대상(DeployTarget)을 1급 개념으로 분리한다** — "colima를 쓸지"가 아니라 "어느 클러스터에 배포할지"가 설정이다. `services/deploy_target.rs`가 `{context, namespace, storage_class, image_registry, bridge}`를 들고 앱 설정 디렉터리(`deploy-target.json`)에 영속화하며, 저장된 선택이 없으면 D43 관리 컨텍스트가 기본값이다. 기존 `colima` 저장값은 외부 대상으로 남는다. 제거한 하드코딩: `provision.rs`·`port_forward.rs`·`access.rs`·`prefect.rs`·`colima.rs`의 `--context colima`/`-n default`와 Makefile의 `KUBECTL_CTX`/`--kube-context colima`. **colima 수명주기(`get_cluster_status`/`start_cluster`/`stop_cluster`)만 D43 관리 프로필 고정으로 남긴다** — 외부 클러스터는 이 앱이 수명주기를 소유하지 않는다. **기본 네임스페이스는 D43 관리 컨텍스트=`default`, 그 외=`kubemetal`**: 공유 IDP 클러스터의 `default`는 남의 영역이고 prune 반경이 너무 넓다. 매니페스트 목록의 단일 출처는 `scripts/k8s/kustomization.yaml`이고(예전에는 `provision.rs::MANIFESTS`와 Makefile `PROVISION_MANIFESTS`에 이중으로 있었다), 렌더링(ns/브리지/StorageClass/레지스트리 치환)은 `scripts/k8s/render.sh`가 단독 소유해 Rust·Makefile·GitOps export가 모두 이것을 거친다. **브리지 미검증이면 렌더가 거부한다**(`render_args()` → Err, `render.sh` → exit 1): `--bridge-host` 또는 `--keep-bridge` 중 하나를 반드시 명시해야 하며, 지정하지 않으면 외부 클러스터에 `host.lima.internal`이 그대로 실려 나가 파드가 조용히 죽는다. 외부 클러스터 실측으로 확인한 제약 2건(narwhal, 2026-07-26): Kyverno `require-labels`가 파드에 `app.kubernetes.io/name`을 요구하므로 **selector가 아닌 파드 템플릿 라벨에만** 추가했고(`selector.matchLabels`는 불변 필드라 건드리면 기존 배포의 apply가 거부된다 — 그래서 kustomize `commonLabels`는 사용 금지), `restrict-image-registries`가 `docker.io/*` 같은 정규화된 접두사만 승인하므로 짧은 이미지 이름 3종에 `docker.io/`를 붙였다. **(D30 개정)** 외부 클러스터 풀스택 배포는 기본 경로에서 내려가 옵트인 고급 경로가 됐다 — 스택의 정식 거처는 자체 k3s이며, 외부 클러스터 기본 통합은 에이전트 온리다. |
| D27 | (2026-07-26) **외부 클러스터 GitOps 편입은 export까지만 하고 push는 하지 않는다.** `make export-gitops NARWHAL_DIR=...`이 narwhal 레포에 `gitops/resources/kubemetal.yaml`(렌더 결과)과 `gitops/charts/narwhal-apps/templates/kubemetal.yaml`(Application, `.Values.kubemetal.enabled` 게이트로 **기본 비활성**)을 내려놓고 끝난다 — Gitea 반영은 사용자가 narwhal의 `scripts/gitops/push-to-gitea.sh`로 수행한다. 이 경계 덕분에 kubemetal이 Gitea 자격증명·포트포워딩·narwhal 레포 구조에 의존하지 않는다. **Direct와 GitOps는 배타적이다**: ArgoCD가 대상 네임스페이스를 소유하면 직접 `kubectl apply`는 selfHeal이 되돌리므로, `preflight_deploy_target`이 대상 ns를 destination으로 삼는 Application을 찾아 blocker로 올린다(narwhal 실측 2026-07-26: 34개 Application 중 `default`/`kubemetal`을 대상으로 하는 것은 없어 Direct 모드가 즉시 성립했다). **kubemetal 네임스페이스에 `istio.io/dataplane-mode: ambient` 라벨을 붙이지 않는다** — ambient는 ns opt-in이고(narwhal 실측: `dev`/`storage`에만 붙어 있고 `default`엔 없다), 편입되면 ztunnel HBONE이 mlflow/prefect의 plain-HTTP kubelet 프로브를 깬다. narwhal 레포 동반 변경: `values.yaml`의 `kubemetal.enabled`, `scripts/airgap/images.txt`의 이미지 4종. **(D30 참조)** GitOps 편입을 포함한 풀스택 외부 배포 전체가 옵트인 경로다. |
| D11 | OOM 가드(FR-05.2)는 "가용 RAM 비율" 기준이 아니라 macOS memory pressure 레벨(warn/critical) 기반으로 트리거한다(파일 캐시로 RAM은 상시 높게 점유). Phase 3 범위. |
| D12 | 서빙 도구 표기는 mlx_lm.server(mlx-lm 패키지) 또는 llama-server — "mlx-serve"라는 도구는 존재하지 않는다. **(2026-07-27 개정)** `mlx_vlm.server`(mlx-vlm 패키지)가 세 번째 유효 서빙 도구로 추가됐다(D29) — OpenAI 호환이라 소비자 관점 계약은 동일하다. |
| D13 | MLflow 아티팩트 스토어는 SeaweedFS S3(endpoint http://seaweedfs:8333, 버킷 mlflow, 더미 크리덴셜 환경변수)로 자동 구성한다 — "설치"가 아니라 "연동"이 목표(FR-06). |
| D14 | 모델 허브는 CLI 래퍼 패턴(curl)로 HF API를 호출하고 로컬 저장 경로는 ~/.kubemetal/models/{repo_id 슬러그}이다. 업로드 대상은 SeaweedFS S3 버킷 models. |
| D15 | MLX 학습은 앱 전용 venv(~/.kubemetal/venv)의 mlx-lm으로 실행하고, 번들 파이썬 래퍼가 stdout JSON 라인(진행)과 MLflow REST(메트릭)를 담당한다. **(2026-07-27 개정)** 같은 venv가 `mlx-vlm[train]`도 담는다 — mlx-vlm 0.6.7이 mlx-lm 0.31.3을 의존성으로 포함함을 실측, 별도 venv를 만들지 않는다(D29). 래퍼는 `--runtime`으로 분기하며 JSON 이벤트·MLflow 계약은 두 런타임에서 동일하다. **(2026-11-29 개정, D60)** venv를 만드는 인터프리터는 `python3`라는 이름이 아니라 측정한 버전으로 고른다(3.11 이상 안정판 중 최고). 3.11 미만 venv는 경고와 함께 재구축을 제안한다. |
| D16 | 가드레일(FR-05.2/05.3) 판정 소스는 실기기 실측(2026-07-21, uid 501, sudo 불필요)으로 확정: memory pressure는 `sysctl -n kern.memorystatus_vm_pressure_level` 출력이 `1`/`2`/`4`(각각 normal/warn/critical)이며, 전원 상태는 `pmset -g batt` 출력에 `'Battery Power'`(배터리 구동) 또는 `'AC Power'`(AC 전원) 문자열이 포함되는지로 판별한다. 두 CLI 모두 `/usr/sbin`, `/usr/bin`에 위치해 `resolve_cli_path`(D5) 탐색 경로에 `/usr/sbin`을 추가했다. **개정(2026-07-29, 수동 재개 오버라이드)**: 압력이 warn(2)에 머무는 동안 5초 루프가 수동 재개된 학습을 다시 SIGSTOP해 학습이 원천 불가능해짐을 실측(재개→~4.5초 실행→재정지, 2026-07-28; warn은 브라우저/IDE 부하만으로도 상시 유지될 수 있다). 수동 재개는 사용자 의사 표명이므로, 재개 시 그 일시정지 원인(`memory_pressure`/`battery`/`thermal`)을 학습 pid 단위 오버라이드로 기록하고 같은 원인의 advisory 신호로는 다시 멈추지 않는다 — **단 memory critical(4)은 오버라이드 불가**(시스템 보호가 사용자 의사에 우선 — 방치하면 jetsam이 프로세스를 죽인다). 발열은 critical까지 오버라이드 가능한 비대칭이 의도다: 발열 가드레일 자체가 옵트인이고, macOS가 하드웨어 스로틀링으로 자체 보호하므로 신호를 무시해도 기기가 학습을 죽이지 않는다. 오버라이드는 학습 종료/교체 시 소멸하며 `GuardrailStatus.resume_overrides`로 UI에 노출된다(가드레일 카드가 억제 중 원인과 critical 예외를 캡션으로 표시). 판정은 순수 함수(`*_should_auto_pause`)로 추출해 유닛테스트로 고정. 실측 검증(2026-07-29, 패키징 앱 + 비압축성 랜덤 밸러스트로 warn 유도 — 제로 페이지 밸러스트는 페이지 압축이 흡수해 level 1에 머문다는 것도 부산물로 실측): warn 도달 ~3초 내 자동 일시정지 → 수동 재개 → warn 지속 30초(6틱) 동안 재정지 없음 → 오버라이드 캡션 표시 → 2000 iter 완주. critical 경로는 시스템을 실제 critical로 밀지 않기 위해 유닛테스트로만 검증. |
| D17 | `run_mlx_finetune`이 기동하는 파인튜닝 래퍼(`finetune_wrapper.py`)는 내부에서 `subprocess.Popen`으로 실제 학습을 수행하는 `mlx_lm` 자식 프로세스를 띄운다. 실기기 실측(2026-07-21)으로 확인: 래퍼 단일 pid에만 SIGSTOP을 보내면 래퍼만 멈추고 `mlx_lm` 자식은 GPU 연산을 계속해 학습을 끝까지 완주해버려 가드레일이 완전히 무력화된다(SIGKILL/SIGTERM도 동일하게 래퍼만 죽이고 자식은 orphan으로 남아 계속 실행됨). 해결: 래퍼를 `tokio::process::Command::process_group(0)`으로 기동해 자신이 리더인 새 프로세스 그룹을 만들고(자식은 그룹을 상속), 가드레일 SIGSTOP/SIGCONT 및 `kill_mlx_process`의 SIGTERM/SIGKILL을 그룹 전체(`-pid`)로 전송한다. 그룹 대상 실측: 그룹 SIGSTOP 후 래퍼·자식 모두 `T` 상태로 멈추고 CPU 시간이 정지, SIGCONT 후 자식이 재개되어 정상적으로 61개 프로그레스 라인 전부와 `done` 이벤트를 방출하며 완료됨을 확인했다. 서빙 프로세스(`start_model_serving`)는 자식이 없는 단일 프로세스라 새 그룹 없이 기존 단일 pid 시그널을 유지한다. **개정(2026-10-03, #124)**: 고아 종료는 marker 시작 시각을 SIGTERM/SIGKILL 직전에 재확인한다. 리더가 SIGTERM에 먼저 종료되면, SIGTERM 전에 기록한 같은 그룹 자식의 PID·시작 시각·현재 PGID·native argv로 확인한 MLX 신원이 유지되는 경우에만 남은 그룹을 SIGKILL한다. 증거가 없거나 바뀌면 거부하며, PGID 생존 자체는 종료 권한의 근거가 아니다. **개정(2026-12-03, VLM 래퍼 임시 디렉터리)**: VLM 래퍼(`run_vlm_training`)는 학습 중에만 SIGTERM/SIGINT 핸들러를 두어 자식에게 같은 시그널을 전달(최대 0.5초 대기)하고 `$TMPDIR/kubemetal-vlm-train-*`를 지운 뒤 기본 동작으로 같은 시그널을 다시 받아 죽는다 — 부모가 보는 wait status(SIGTERM/SIGINT로 종료)는 핸들러가 없던 때와 같고, 앱의 중지 판정은 원래 exit status가 아니라 시그널 전에 기록한 중지 의도(`request_stop`)로 `killed`를 정한다. 대가: **처리되는(handled) SIGTERM은 SIGSTOP 상태에서 보류된다** — 실측(macOS): 기본 동작이면 정지된 프로세스도 즉시 종료(-15)되지만 핸들러가 있으면 SIGCONT 전까지 `T`로 남는다. 그래서 `terminate_pid`는 학습 그룹에 SIGTERM 직후 SIGCONT를 보낸다(실행 중이면 무해). 이것이 없으면 가드레일로 일시정지된 학습의 중지가 1초 창을 넘겨 SIGKILL 재검증으로 떨어지고, 테스트 대역(일반 python 리더)에서는 "could not re-verify MLX argv identity"로 거부되어 그룹이 정지 상태로 남았다. 실측(SmolVLM-256M bf16, 앱 venv): 그룹 SIGTERM(+SIGCONT) → 래퍼 -15, 임시 디렉터리 제거, 그룹 소멸(이전 래퍼는 -15이지만 디렉터리 잔존); 일시정지 중 중지도 같음; SIGSTOP/SIGCONT 일시정지·재개 후 학습 완료(exit 0, 어댑터 저장). mlx-lm 경로는 임시 디렉터리가 없어 핸들러를 두지 않는다. 미검증: 패키징 앱 UI에서의 중지 클릭스루. **개정(2026-12-03, 학습 자식 argv 인식)**: 위 #124 증인 경로는 그룹 자식의 native argv가 MLX로 분류될 때만 SIGKILL을 허가하는데, `classify_mlx_argv`는 인터프리터 바로 뒤 인자만 보았다. 래퍼가 띄우는 학습 자식은 `python -u -m mlx_lm lora` / `python -u -m mlx_vlm.train`(실측 argv)이라 항상 NotMlx였고, SIGTERM에 래퍼만 죽고 학습 자식이 남으면 중지가 거부됐다. 이제 값을 받지 않고 실행 대상을 바꾸지 않는 인터프리터 플래그(`-u -B -E -I -s -S -O -OO`)만 건너뛰고 `-m <mlx_lm|mlx_vlm[.…]>` 또는 절대경로 래퍼를 본다. `-c`, 값을 받는 `-X`/`-W`, 결합 플래그(`-uB`)는 거기서 인식을 끝낸다(fail-closed). 같은 그룹의 `multiprocessing.resource_tracker`(`python -c …`)는 MLX가 아니다. 리더(래퍼·서버)를 보는 고아 스캔·재검증은 원래 인식됐으므로 바뀌지 않는다. **(2026-12-08, fix-on-defect)** SIGTERM 뒤 대기는 고정 1초 sleep이 아니라 20ms 간격 폴링 + 상한 `SIGTERM_GRACE` 3초다. 대상이 바로 끝나면 바로 반환하고(이전보다 빠름), 처리기가 있는 SIGTERM(VLM 래퍼 정리)은 부하가 걸린 호스트에서도 3초까지 기다린다. 3-vCPU CI 러너에서 일시정지 그룹의 SIGTERM 처리기가 1초 안에 끝나지 못해 테스트가 SIGKILL 재검증 거부로 실패한 것이 계기(main CI 1회, 재실행 통과). 좀비 리더(미수거)도 macOS에서 `kill(-pgid,0)`=EPERM이라 생존으로 보이므로 늦은 수거도 같은 실패를 낸다 — 폴링이 둘 다 덮는다. 비용: SIGTERM을 무시·지연하는 대상(및 reader 생성 전 setup 오류 경로의 리더)의 중지가 최대 2초 더 걸린다. |
| D19 | 파이프라인 오케스트레이션은 Prefect 3을 채택한다(docs/05-mlops-research.md Q1). 서버는 K3s 파드 1개(`prefecthq/prefect:3.7.8-python3.12` — 2026-07-23 Docker Hub API 실존 확인, 설치된 venv `prefect` 3.7.8과 동일 버전)로 `prefect server start --host 0.0.0.0`를 실행하며 SQLite 백엔드(`PREFECT_HOME=/data`)를 1Gi PVC(k3s 기본 `local-path` StorageClass)에 영속화하고 requests 256Mi/limits 1Gi로 D4 VM 예산 안에 든다. 워크풀은 사용하지 않는다 — GPU 연산은 K8s에서 실행할 수 없다는 아키텍처 불변식(제어면=K8s, 연산=macOS 호스트)에 따라, `evaluate`/`ingest` flow(D47: `finetune` flow는 제거됨)를 호스트 venv python(`scripts/prefect/host_runner.py`)이 `flow.to_deployment()` + `serve()`로 직접 폴링·실행하는 "Process Worker" 패턴을 쓴다(실기기 확인, 2026-07-23: `prefect==3.7.8`의 `serve(*deployments)`/`Flow.to_deployment(name, ...) -> RunnerDeployment` 시그니처를 venv에서 `inspect.signature`로 직접 확인). REST 경로(`POST /flow_runs/filter`, `GET /deployments/name/{flow}/{deployment}`, `POST /deployments/{id}/create_flow_run`, `GET /api/health`)와 flow run 상태 스키마(최상위 `state_type`/`state_name` 필드)는 실기기에 배포한 서버에 직접 curl로 확인했으며, 5-iter 스모크 파인튜닝을 이 경로로 트리거해 flow run이 COMPLETED로 완주함을 확인했다. `host_runner.py`는 Rust가 `process_group(0)`으로 기동(D17과 동일 원칙)하므로, 내부에서 띄우는 서브프로세스까지 프로세스 그룹을 상속받아 정지 시그널이 트리 전체에 전파된다. |
| D18 | `resource_dir()`가 가리키는 `.app` 번들의 `Contents/Resources`에는 `tauri.conf.json`의 `../scripts/...` 리소스가 `_up_/scripts/...`로 평탄화되어 담긴다(실측, §5 전제 #3). `services/process.rs::resolve_bundled_resource()`가 `_up_/<relative>`를 우선 시도하고 없으면 평탄화 없는 경로로 폴백하며, `provision.rs`/`mlx.rs`가 이를 통해 매니페스트·파인튜닝 래퍼 경로를 해석한다. 같은 실측 과정에서 `provision.rs`의 `MANIFESTS`에 `scripts/k8s/seaweedfs-s3-credentials.yaml` Secret이 누락돼 있던 것도 발견해 추가했다. |
| D21 | (2026-07-24, 감사 수정) 수집 파이프라인(Phase 5a, `run_data_ingest`/`ingest_host.py`)과 RAG DVC 커밋(Phase 4c, `dvc_commit_dataset`/`rag_host.py`)에 두 가지 하드닝을 적용한다. **(1) SSRF 가드**: `source_type`이 web/rss일 때 대상 URL은 scheme allowlist(http/https만)와 사설/루프백 호스트 거부(loopback 127.0.0.0/8, RFC1918 10.0.0.0/8·172.16.0.0/12·192.168.0.0/16, link-local 169.254.0.0/16, `localhost`/`*.internal`/`*.local`, 대응 IPv6 범위)를 통과해야 한다. Rust(`data_ingest.rs::validate_ingest_url`)와 Python(`ingest_host.py::_validate_url`) 양쪽에 동일 규칙을 이중 구현했다 — 스크립트가 Rust 스폰 없이 단독 실행되는 경로(수동 검증, 향후 CLI 진입점)도 방어선 밖에 남지 않도록 함이다. 실기기 확인(2026-07-24): `file:///etc/passwd`(스킴 거부), `http://127.0.0.1:4200`(루프백 거부) 모두 `status: "error"`로 즉시 거부됨을 `ingest_host.py` 단독 실행으로 확인했다. **(2) 크리덴셜 env 주입**: SeaweedFS S3 자격증명(`access-key-id`/`secret-access-key`)을 CLI 인자로 넘기던 기존 방식(`ps`로 프로세스 인자가 노출됨, 게다가 `seaweedfsadmin`이라는 `seaweedfs-s3-credentials.yaml`(D13)의 실제 더미값(`kubemetal`/`kubemetal-local`)과도 불일치하는 하드코딩값이었다)을 제거했다. `access.rs::resolve_s3_credentials()`가 실제 K8s Secret을 조회하고(실패 시 Secret 매니페스트와 동일한 기본값으로 폴백) `KUBEMETAL_S3_ACCESS_KEY`/`KUBEMETAL_S3_SECRET_KEY` 환경변수로 자식 프로세스에 주입하며, 파이썬 스크립트는 `os.environ`에서 읽는다. 실기기 확인(2026-07-24): 로컬 소스 4-노드(extract/clean_chunk/lancedb_index/dvc_backup) 전체가 이 경로로 `completed` 상태에 도달했고(SeaweedFS 볼륨 용량 부족은 이 태스크와 무관한 기존 클러스터 상태였으며 버킷 생성 후 자격증명 자체는 정상 인증됨을 `NoSuchBucket`→(버킷 생성 후) `PutObject` 단계까지 도달로 확인), `subprocess` 모듈 미임포트로 DVC 백업 노드가 NameError로 항상 실패하던 회귀도 함께 수정했다(`import subprocess` 누락, except 절이 NameError 문자열을 그대로 삼켜 원인 파악이 어려웠음). `fetch_url_bytes`의 미검증 SSL 폴백(`ssl._create_unverified_context()`)도 제거해 TLS 검증이 항상 강제되도록 했다. |
| D20 | 평가 스택은 lm-evaluation-harness(`local-completions` 모델 타입, `pip install "lm-eval[api]"` — `api` extra 없이는 `tenacity`/`tiktoken` 미설치로 즉시 실패, 실기기 실측 2026-07-23) + MLflow experiment `kubemetal-eval`을 채택한다(docs/05-mlops-research.md Q2). `mlx_lm.server`는 `/v1/completions`·`/v1/chat/completions`를 모두 지원하므로(서버 소스 `do_POST` 라우팅 실측) `base_url={serving_url}/completions`로 무수정 연결한다. 평가 대상은 앱이 서빙 중인 모델·어댑터로 한정한다(D66; `--model_args`는 JSON). `host_runner.py::evaluate_flow`가 venv `python -m lm_eval run --model local-completions --model_args '{"base_url": ..., "model": <서빙 중인 --model 경로>, "num_concurrent": 1, "tokenized_requests": false}' --tasks ... --limit ... --output_path <tmpdir>`를 서브프로세스로 실행하고 `output_path`에 쓰인 `results_*.json`(`results[task]`에 `"metric,filter"` 키 → float, `alias`/`name`/`sample_len`은 메트릭이 아닌 메타데이터 — 실측)을 파싱, `"task/metric/filter"`(MLflow 메트릭 키는 콤마를 허용하지 않아 슬래시로 치환)로 평탄화해 MLflow REST(`runs/create`+`log-batch`+`runs/update`)로 기록한다. MLflow REST 클라이언트는 `finetune_wrapper.py`와 공유하는 `scripts/mlx/mlflow_reporter.py::MlflowReporter`로 통합했다(experiment 이름·경고 콜백만 호출자별로 주입). 실기기 E2E(2026-07-23): 8081에 mlx_lm.server(Qwen2.5-0.5B-Instruct-4bit) 기동 → Prefect REST로 evaluate deployment 트리거(tasks=gsm8k, limit=4) → flow run COMPLETED → MLflow `kubemetal-eval` run에 `gsm8k/exact_match/strict-match=0.25` 등 4개 메트릭과 `serving_url`/`model`/`tasks`/`limit` 파라미터가 기록됨을 `runs/search` 원문으로 확인. LLM-as-a-judge 스코어러(MLflow 3.x GenAI evaluate)는 후속 범위로 미룬다. |
| D22 | (2026-07-25, 감사 수정) **"모르면 비운다" 규약 — 조회 실패를 그럴듯한 값으로 채우지 않는다.** Phase 5b 인수 검토에서 조작된 값이 다수 발견돼 다음을 불변식으로 승격한다. (1) `get_kagent_diagnostics`는 kubectl 실측에서만 파생한다 — `kagent_ready`는 kagent ns 파드가 1개 이상이면서 전부 Ready condition=True일 때만 true이고(phase만 보면 CrashLoopBackOff 파드도 Running으로 통과했다), `active_agents`는 Ready 파드의 라벨에서만 수집하며(비어 있을 때 `["k8s-agent","helm-agent"]`를 주입하던 코드 제거), 원인 문자열은 클러스터가 준 `waiting.reason`/`message`만 인용한다(모든 waiting 사유를 "이미지 태그를 찾을 수 없음"으로 단정하던 코드 제거). 조회 실패는 Err이며 프론트도 "정상"으로 폴백하지 않는다. (2) `list_kubeconfig_contexts`는 실패 시 Err — 하드코딩 컨텍스트(`colima`/`narwhal-idp`)를 지어내지 않는다. (3) `toggle_kagent_agent`는 kubectl stdout만 인용하고 "파드가 1/1 Running" 같은 미확인 상태를 주장하지 않으며, delete 실패를 Ok로 삼키지 않는다. (4) `get_hardware_spec`은 `external_command`(D5, 비블로킹 — 기존 구현은 async 커맨드 안에서 블로킹 `std::process::Command`를 4회 호출해 D7 위반이자 GUI 번들의 빈 PATH에서 실패하는 D2 회귀 패턴이었다)로 sysctl을 조회하고, 실패 시 `Apple M4 Pro`/14/20/64GB를 채우는 대신 Err 또는 `gpu_cores: None`을 돌려준다(다른 기기에서 허위 스펙이 표시됐다). (5) UI 레이어에도 동일 규약 적용 — App 하단 Dock의 고정 로그 3줄, 사이드바 하드웨어 폴백, `SpecializedModelGuideCard`(kagent Ops 탭과 중복 구현이라 삭제)의 허위 폴백 리포트를 모두 제거했다. **(2026-11-29, D56 보강)** 모델 다운로드(#221 staging)에 이 규약을 적용한 결과: curl 실패 사유는 항상 exit code와 stderr(없으면 "없음"을 명시)를 담고 빈 사유를 내보내지 않는다. 전송 실패 시 시도를 지우지 않고 `interrupted`로 보존하며, 같은 repo·같은 고정 커밋의 다음 다운로드만 이를 채택한다. 승격은 여전히 `payload/`의 exclusive rename만이 성공이다. |
| D23 | (2026-07-25) Air-Gap 오프라인 번들은 `~/.kubemetal/airgap`(binaries/charts/images/manifests)에 `.tar.gz`로 보관하고, 수집·설치 스크립트는 `scripts/airgap/`에 두며 `tauri.conf.json`의 `bundle.resources`에 `../scripts/airgap/*`를 등록해 `resolve_bundled_resource`(D18)로 해석한다 — 상대경로 `scripts/airgap/...`는 `.app` 실행 시 CWD가 프로젝트 루트가 아니라 항상 실패한다. 스크립트는 실패를 `\|\| true`로 삼키지 않는다: 부분 수신 파일은 `.part`로 받아 성공 시에만 최종 이름으로 옮기고(0바이트/HTML 에러 페이지가 남으면 `get_airgap_status`가 그것을 "보유 완료"로 보고한다), 실패 항목을 모아 마지막에 출력하며 0이 아닌 코드로 종료한다. 업스트림 버전 비교는 접두 `v`와 빌드 메타데이터(`+k3s1`)를 제거한 뒤 수행하고, 조회 실패는 "최신"이 아니라 "조회 실패"로 표시한다. **파일 존재 ≠ 보유**: `get_airgap_status`는 `MIN_VALID_ASSET_BYTES`(1KiB — 바이너리·`.tgz`·`.tar.gz` 어느 쪽으로도 유효할 수 없는 하한) 미만인 파일을 `corrupt`로 분류해 보유 수와 총 용량에서 제외하고, UI는 정확한 바이트(`size_bytes`, MB 반올림 시 0으로 뭉개짐)와 함께 "손상 — 재다운로드"로 표시한다. 다운로더도 같은 하한으로 "이미 보유"를 판정해 손상 파일을 건너뛰지 않고 폐기 후 재수집한다. 실기기 확인(2026-07-25): 구버전 다운로더가 남긴 9바이트 `Not Found` 본문이 `binaries/kubescape`에 있었고 UI가 "보유 (0 MB)"·13/13(100%)로 보고하던 것을, 수정 후 "손상 (9B)"·12/13(92%)로 정정함을 실행 중인 앱에서 확인했다. **무결성 검증 2단**: (1) 업스트림이 체크섬을 게시하는 자산(k3s `sha256sum-arm64.txt`, kubescape `<asset>.sha256`)은 받은 즉시 대조하고 불일치 시 폐기한다 — 기대 해시 조회에 실패하면 "검증 없이 저장"하지 않고 실패로 처리한다. (2) `docker save \| gzip` 산출물은 바이트 재현성이 없어 업스트림 해시가 존재하지 않으므로, 수집 시점 해시를 `manifest.sha256`에 기록하고 `install_from_airgap.sh`가 로드 **전에** 대조해 이송 중 손상·변조를 잡는다(불일치 시 아무것도 로드하지 않고 중단). **아키텍처**: K3s는 Colima(vz)의 arm64 리눅스 VM에서 돌므로 자산은 `k3s-arm64`다 — 자산 `k3s`(amd64)를 받고 있어 실행 불가능한 바이너리가 번들에 들어 있었다. **`scripts/k8s/`는 default 네임스페이스에 그대로 apply 가능한 매니페스트만 담는다**: Helm values(`kagent-values.yaml`)는 `scripts/helm/`로 분리했고, `make provision`은 디렉터리 globbing 대신 `provision.rs::MANIFESTS`와 동일한 5개 목록을 쓴다(글로빙은 ns kagent 매니페스트·E2E 산출물까지 밀어넣어 `-n default`와 충돌했다). 번들의 매니페스트 디렉터리는 매 수집마다 비우고 채운다(추가만 하면 소스에서 옮겨진 파일이 번들에 남아 되살아난다). **수집 대상 이미지의 단일 출처는 `scripts/k8s/*.yaml`의 `image:` 라인이다** — 다운로더와 `get_airgap_status` 양쪽이 이 목록을 파싱해서 파생하고, Helm 차트가 배포하는 이미지(kagent 5종 + postgres)와 도구(trivy)만 명시 목록으로 관리한다. 목록을 손으로 적어두면 매니페스트가 올라갈 때 조용히 어긋난다(실측: mlflow v2.10.0→v3.14.0·seaweedfs 3.60→4.40 버전 고착, prefect·curl 누락 — 폐쇄망에서 세 파드가 ImagePullBackOff로 죽는 상태였다). 파일명 규칙(`tr '/:' '_'`)·파싱·태그 필수는 `colima.rs` 단위 테스트로 고정했다. **런타임 정합 확인(2026-07-25 실기기)**: `kubectl get nodes -o jsonpath='{...containerRuntimeVersion}'` → `docker://29.5.2`, 즉 이 콜리마 프로필의 K3s는 Docker를 CRI로 사용하므로 `docker load`가 K3s가 실제로 조회하는 이미지 저장소에 적재된다(`k3s crictl images`에서 매니페스트 5종 전부 확인). 매니페스트는 `imagePullPolicy`를 명시하지 않고 태그도 `latest`가 아니므로 기본값 `IfNotPresent`가 적용돼 레지스트리 조회 없이 기동한다. 폐쇄망 기동 가능성 검증 방법은 D25. **개정(2026-12-23, #352)**: 번들의 `manifests/`에는 `scripts/k8s/*.yaml` 복사본이 아니라 `render.sh --namespace default --keep-bridge`(관리 colima 대상에 `make provision`·앱이 쓰는 인자) 결과 한 파일 `kubemetal-stack.yaml`만 담고, 설치는 그 파일만 이름으로 적용한다. 그 파일이 없는 이전 번들은 이미지 로드·helm보다 먼저 거부한다(다시 수집). 비용: 수집 환경에 `kubectl`(kustomize 내장)이 필요하고, 대상별 StorageClass·이미지 레지스트리 치환은 번들에 반영되지 않는다. **보완(#352 리뷰)**: `kubectl`은 다운로드 전에 확인하고, 렌더에 성공한 뒤에만 이전 매니페스트를 비운다 — 렌더 실패나 중단은 이전 스택 파일을 남긴다. 다른 단계가 실패한 재수집은 새 스택과 옛 `manifest.sha256`을 함께 남길 수 있고, 그때 설치는 거부되며 재수집이 성공하면 풀린다. 설치는 스택 파일이 심볼릭 링크이거나 `manifest.sha256`에 없으면 거부한다(`shasum -c`는 목록에 없는 파일을 보지 않는다). `get_airgap_status`는 스택 파일을 필수 자산으로 세고, 없으면 앱에 동봉된 매니페스트로 이미지 목록을 만들어 설치할 수 없는 번들을 완비로 표시하지 않는다(D22). |
| D25 | (2026-07-25) **폐쇄망 기동 검증은 호스트 네트워크를 끊지 않는다** — 개발 세션 자체가 네트워크에 의존하므로 실용적이지 않다. 대신 `make verify-airgap`(`scripts/airgap/verify_offline_images.sh`)이 각 이미지로 `imagePullPolicy: Never` 프로브 파드를 띄운다. 이 정책은 kubelet에 "레지스트리를 절대 조회하지 말라"를 강제하므로, 이미지가 런타임 저장소에 없으면 `ErrImageNeverPull`로 즉시 실패하고 있으면 기동을 시도한다 — 레지스트리 접근 0 조건을 네트워크를 건드리지 않고 재현하는 것이다. 컨테이너의 이후 종료 코드는 판정 대상이 아니다(관심사는 "이미지를 가져올 필요가 있었는가"뿐). 검증 대상은 수집과 **같은 두 출처**에서 파생한다: 매니페스트의 `image:` + `scripts/airgap/images-helm.txt`(매니페스트가 선언하지 않는 이미지의 단일 출처, 수집·검증 스크립트가 공유해서 읽는다). 전용 네임스페이스에서 돌리고 `trap`으로 정리하므로 기존 워크로드에 영향이 없다. 실기기 결과(2026-07-25): 12개(매니페스트 5 + 비매니페스트 7) 전부 PASS. **음성 대조 필수** — 로컬에 없는 태그로 같은 프로브를 돌려 `ErrImageNeverPull`이 검출되는지 확인해야 한다(확인함). 무조건 통과하는 검증은 증거가 아니다. **digest lock (2026-09-08 개정)**: `docker save/load`는 registry `RepoDigests`를 보존하지 않는다. 수집은 `digests.lock`에 `<image:tag> <RepoDigest|unverified> <image ID>`를 기록한다. 둘째 필드는 pull 시점 provenance이고 locally-built 이미지는 `unverified`를 정직하게 남긴다. 셋째 필드는 `docker image inspect .Id`의 content-addressed config digest라 save/load 뒤에도 남으며, 설치는 load 전 daemon cache와 load 직후 tag의 ID를 이 값과 대조한다. lock 누락·빈 줄 외 형식 오류·ID 불일치는 Helm/apply 전에 중단하되, `unverified` provenance 자체는 일치한 ID를 막지 않는다. digest lock과 image ID 검증을 건너뛰는 예외는 없다(D42). 캐시 재사용은 이전 세 필드 lock 항목을 그대로 계승한다. **한계**: kubelet의 이미지 조회는 완전히 배제하지만, 파드가 기동한 뒤 외부로 나가는 트래픽(라이선스 확인·텔레메트리 등)은 이 프로브로 잡히지 않는다. |
| D24 | (2026-07-25) `scripts/e2e/` 검증 스위트는 **하지 않은 일을 성공으로 보고하지 않는다**. 이전 구현은 서빙 미가동 시 목 응답으로 학습 데이터를 채우고(01), 더미 LoRA 가중치와 조작된 메트릭(`train_loss=0.241`)을 출력했으며(02), kagent 진단 문장을 코드에 적어 두고 출력했고(03), 러너는 파이썬이 실패해도 항상 `🎉 SUCCESS`를 찍었다. 개정 규약: 01은 서빙 엔드포인트 실패 시 종료 코드 1(모의 데이터 생성 금지), 02는 학습을 흉내 내지 않고 MLflow(:5001)·SeaweedFS(:8333) 도달성만 검증하며 범위를 명시(실제 학습은 MLX 스튜디오), 03은 kubectl이 보고한 `reason`/`message`만 출력, 04는 client/server dry-run 후 실제 적용하고 Ready까지 확인한다(GitOps PR 시뮬레이션 제거). 러너는 첫 실패에서 멈추고 실패 단계를 명시하며 종료 코드를 전파한다. |

**원본(`arch.md`) 대비 변경 요약**: `commands/provision.rs` 신설(D3), `lib.rs`의 `System` State 등록·`tauri-plugin-dialog` 플러그인 등록·들여쓰기 정정, `services/process.rs`에 `resolve_cli_path` 추가, `colima.rs`를 `get_cluster_status`/`start_cluster`/`stop_cluster`로 개명하며 JSON 파싱과 `tokio::process`로 전환, `metrics.rs`에 `State<Mutex<System>>` 도입, 프론트에 `useMetrics`·`recommendVmResources` 신설 및 `useColima`의 `alert()`를 dialog 플러그인으로 교체, `capabilities/default.json`에 `dialog:default` 권한 추가, `scripts/k8s/mac-gpu-bridge.yaml` 신설, `commands/port_forward.rs` 신설(D3) 및 `stop_cluster`/앱 종료 시 정리 로직 추가, `start_cluster`의 백엔드 clamp 도입, `get_cluster_status`에 `mlflow_ready`/`seaweedfs_ready` 확장.


---

## 5. 미검증 전제 (실기기 검증 필요)

본 설계는 다음 항목들을 전제로 하며, 실제 Colima/vz 환경에서의 검증이 완료되지 않았다.

1. ~~`host.lima.internal` DNS 해석~~ **(2026-07-20 실측 검증 완료)**: 파드 내부에서 CoreDNS(10.43.0.10)가 `host.lima.internal` → `192.168.5.2`(Lima 호스트 게이트웨이)로 정상 해석하며, `mac-gpu-service.default.svc.cluster.local`의 ExternalName CNAME 체인도 동일 주소로 해석됨을 busybox 파드 nslookup으로 확인했다.
2. ~~`colima status --json`의 필드 스키마~~ **(2026-07-20 실측 검증 완료, colima 0.10.3)**: 초안 가정(`status: "Running"` 문자열 + `kubernetes.enabled` 중첩)은 틀렸다. 실제 출력은 기동 중일 때만 exit 0 + stdout에 평면 JSON(`{"kubernetes":true,"cpu":6,"memory":...,...}`)이며 `status` 필드는 없고, 미기동이면 exit 1 + stdout 없음(stderr에 logrus fatal). `ColimaStatusRaw`는 `kubernetes: bool` 평면 매핑으로 수정됐고, 기동 여부는 "exit 0 + JSON 파싱 성공" 자체로 판별한다. 버전별 스키마 변동 가능성은 여전히 있으므로 colima 업그레이드 시 재확인.
3. ~~`resource_dir()`의 dev/번들 경로 차이~~ **(2026-07-21 실측 검증 완료, tauri 2.11.5)**: `pnpm tauri build`로 생성한 `.app` 번들을 `find`로 실측한 결과, `resource_dir()`은 항상 `Contents/Resources`를 가리키지만 `tauri.conf.json`의 `bundle.resources`에 등록한 `../scripts/k8s/*`, `../scripts/mlx/*`처럼 `src-tauri/` 상위를 참조하는 리소스는 번들 내부에 `Contents/Resources/_up_/scripts/k8s/...`, `Contents/Resources/_up_/scripts/mlx/...`로 `../` 세그먼트가 `_up_/`로 평탄화되어 담긴다. 기존 `provision.rs`/`mlx.rs`는 `resource_dir.join("scripts/k8s/...")`처럼 `_up_` 없이 경로를 조합하고 있어 번들 실행 시 매니페스트/래퍼 스크립트를 찾지 못하는 버그였다. `services/process.rs`에 `resolve_bundled_resource()`를 추가해 `_up_/<relative>` 경로를 우선 시도하고 없으면(예: `tauri dev`) 평탄화 없는 경로로 폴백하도록 수정했고, 재빌드한 번들에서 매니페스트 4종(Secret 포함) + `finetune_wrapper.py` 5개 파일 모두 `_up_/scripts/...` 경로로 정상 해석됨을 확인했다. 또한 `provision.rs`의 `MANIFESTS`에 `scripts/k8s/seaweedfs-s3-credentials.yaml` Secret이 누락되어 있던 것도 함께 발견해 추가했다(D13 SeaweedFS S3 크리덴셜 와이어링에 필수 — mlflow-deployment.yaml이 이 Secret을 `secretKeyRef`로 참조한다).
4. **포트포워드 프로세스의 생존성**: `kubectl port-forward` 자식 프로세스가 macOS 슬립/네트워크 단절 후에도 자동 재연결되는지, 혹은 좀비 상태로 남아 `stop_port_forward`가 무의미해지는지 검증이 필요하다.
5. ~~`chrislusf/seaweedfs:3.73` 이미지 태그 실존 및 S3 게이트웨이 동작~~ **(2026-07-20 실측 검증 완료)**: 태그 풀·기동 정상(파드 1/1 Ready), 포트포워딩 후 S3 API(8333)가 `ListAllMyBucketsResult` XML을, Filer UI(8888)와 MLflow(5001)가 HTTP 200을 반환함을 curl로 확인했다.
6. ~~oMLX 로컬 추론 런타임의 실기기 검증(D35)~~ **(2026-09-06 실기기 검증 완료)**: M4 Pro/64GB/macOS 26/oMLX 0.6.4/colima(vz)에서 오MLX 실행 파일 발견, `--host 127.0.0.1` 관리형 기동/종료(PID 53467), 모델 로드/파닝(0.5B, 457.8MB), K3s→host TCP 릴레이(127.0.0.1:18000→127.0.0.1:8000, 콜리마 VM에서 `host.lima.internal` 경유 health 200 확인)를 실제 기기 + 설치된 oMLX 바이너리로 관통 검증했다(docs/11-local-inference-runtime.md 런북, docs/12-local-inference-acceptance.md §12, `evidence/local-inference/20260906-ondevice/`). **남은 갭**: 실제 외부망 차단 재실행, warm/ssd-restore 캐시 라벨, 외부 클러스터 L2 브리지, 이 UI를 통한 mlx-lm 폴백 경로는 이 실행에서 검증하지 않았다.
