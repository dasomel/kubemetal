KubeMetal 프로젝트의 **[Part 1] 오픈소스 생태계(OSS) 리서치 보고서** 및 **[Part 2] 기술 기능 명세서(Technical Specification)**입니다.

> 본 문서는 `spec.md` 초안에 대한 검토 결과를 반영하여 재작성되었습니다. 포트 충돌, 하드웨어 접근 방식의 사실관계, IPC 커맨드명 불일치, K8s 매니페스트 오류 등을 수정했습니다.

---

# [Part 1] OSS 생태계 분석 및 리서치 보고서

현재 MLOps 및 로컬 AI 생태계는 크게 5개의 그룹으로 나뉘어 있으며, 각 그룹의 명확한 한계점이 **KubeMetal**의 핵심 기회가 됩니다.

### 1. 카테고리별 오픈소스 솔루션 리서치

```
┌────────────────────────────────────────────────────────────────────────┐
│                        Local AI & MLOps OSS Landscape                  │
├──────────────────┬──────────────────┬─────────────────┬────────────────┤
│ 1. Local AI Apps │ 2. Heavy MLOps   │ 3. Mac K8s/VM   │ 4. MLX Engines │
│ (LM Studio, Jan) │ (Kubeflow, Flyte)│ (Colima, Lima)  │ (Apple MLX)    │
└─────────┬────────┴─────────┬────────┴────────┬────────┴────────┬────────┘
          │                  │                 │                 │
          └──────────────────┴────────┬────────┴─────────────────┘
                                      ▼
                        ┌──────────────────────────┐
                        │   Market Gap: KubeMetal  │
                        │ (Native Mac Hybrid MLOps)│
                        └──────────────────────────┘

```

| 카테고리 | 대표 OSS / 솔루션 | 주요 장점 | 한계점 (KubeMetal의 차별화 포인트) |
| --- | --- | --- | --- |
| **1. Local AI Exec Apps** | LM Studio, Jan.ai, Ollama, AnythingLLM | UX가 매우 뛰어남 · GGUF/Metal 추론 지원 | 단발성 추론/채팅에만 집중 · 파인튜닝/파이프라인 자동화 불가 · 실험 추적(Experiment Tracking) 및 버전 관리 부재 |
| **2. Enterprise MLOps** | Kubeflow, Flyte, ClearML, MLflow | 엔터프라이즈 파이프라인 표준 · DAG 및 모델 레지스트리 완비 | Linux/NVIDIA CUDA 중심 설계 · macOS VM 내부 K8s Pod로 Metal GPU 패스스루 불가 · Kubeflow 풀스택은 RAM 16~32GB 이상 상시 점유 |
| **3. Mac K8s / VM Engines** | Colima, Lima, OrbStack, Docker Desktop | macOS `vz` 엔진으로 RAM 오버헤드 최소화 · K3s/Docker 원클릭 실행 | 순수 인프라 런타임 레이어만 제공 · MLOps 전용 대시보드 및 도구 스택 미내장 · 호스트 GPU와의 네트워크 브릿지 수동 설정 필요 |
| **4. Apple Compute Engines** | Apple MLX, `llama-server`, `vllm-mlx` | 애플 실리콘 유니파이드 메모리 100% 활용 · PyTorch 대비 20~80% 빠른 토큰 속도 | CLI/Python 라이브러리 형태 · UI가 없고 K8s 클러스터 제어 기능 부재 |
| **5. Local GUI Fine-Tuning** | **Transformer Lab** | GUI 기반 MLX 파인튜닝 지원 · 실험 관리(experiment tracking) 내장 · KubeMetal과 가장 근접한 직접 경쟁자 | K8s 기반 표준 파이프라인 미지원 · 호스트-컨테이너 하이브리드 브릿지 부재 · MLflow/SeaweedFS 등 표준 MLOps 스택과 통합되어 있지 않음 |

### 2. KubeMetal의 포지셔닝 (Competitive Advantage)

KubeMetal은 "카테고리 1의 유저 친화적 UX" + "카테고리 2의 표준 MLOps 파이프라인" + "카테고리 3의 경량 맥 Virtualization" + "카테고리 4의 MLX 성능"을 통합하는 macOS 전용 하이브리드 MLOps 솔루션을 지향합니다. 가장 근접한 경쟁자는 GUI 기반 MLX 파인튜닝을 제공하는 **Transformer Lab**이며, KubeMetal의 차별점은 (1) K8s 표준 파이프라인(Helm/kubectl 기반 MLflow·SeaweedFS 배포), (2) 호스트-컨테이너 하이브리드 브릿지, (3) MLOps 스택 전체 통합에 있습니다.

---

# [Part 2] KubeMetal 기술 기능 명세서 (Technical Specification)

* **문서 버전**: v0.3 — 사용자 피드백("설치가 아니라 유기적 연동") 반영, FR-06~FR-09 신설 (Phase 2)
* **대상 시스템**: macOS 14.0 (Sonoma) 이상 (Apple Silicon M1/M2/M3/M4)
* **개발 프레임워크**: Tauri v2 (Rust Daemon) + React / TypeScript (Frontend)

---

## 1. 시스템 요구사항 (System Requirements)

### 1.1 하드웨어 스펙 기준

| 구분 | Minimum (최소) | Recommended (권장) | Enterprise Target |
| --- | --- | --- | --- |
| **Target Device** | MacBook Air / Mac mini | MacBook Pro / Mac Studio | Mac Studio / Mac Pro |
| **SoC** | Apple M1 이상 | M2 Pro / M3 Pro 이상 | M2 Max/Ultra, M3/M4 Max |
| **Unified RAM** | **16 GB** | **32 GB ~ 48 GB** | **64 GB ~ 192 GB** |
| **Disk Storage** | 여유 공간 50 GB (SSD) | 여유 공간 100 GB (SSD) | 여유 공간 500 GB (NVMe) |

### 1.2 K8s VM 자원 프로파일 (호스트 RAM 기반 자동 산정)

FR-01.2의 동적 자원 조절 시 아래 매핑을 기본 프로파일로 사용한다. CPU 코어 할당량은 사용자가 UI에서 조정 가능한 기본값으로 별도 산정한다.

| 호스트 Unified RAM | K8s VM 할당 RAM | 지원 가능 모델 규모 |
| --- | --- | --- |
| 16 GB | 4 GB | 1B ~ 4B 파라미터 |
| 32 GB ~ 48 GB | 8 GB | 7B ~ 14B 파라미터 |
| 64 GB 이상 | 12 GB | 32B ~ 70B 파라미터 |

---

## 2. 기능 요구사항 명세 (Functional Requirements)

### FR-01: 로컬 K8s 클러스터 라이프사이클 제어 (Control Plane)

* **FR-01.1**: Rust 백엔드가 CLI 프로세스로 `colima` 명령을 호출하여 macOS `Virtualization.framework` (`vz`) 및 `virtiofs` 기반 K3s 클러스터를 생성/구동/중지해야 한다.
* **FR-01.2**: 사용자의 RAM 스펙에 맞춰 [1.2 K8s VM 자원 프로파일](#12-k8s-vm-자원-프로파일-호스트-ram-기반-자동-산정)에 따라 K8s 가상머신 자원(CPU, RAM)을 동적으로 조절할 수 있어야 한다.
* **FR-01.3**: K8s 클러스터 상태(Running/Stopped/Creating) 및 Kubeconfig 엔드포인트를 실시간 감지하여 UI에 표출해야 한다. 상태 판별은 `colima --profile <profile> status --json` 출력을 파싱하는 방식으로 구현하며, 로그 문자열 매칭에 의존해서는 안 된다.
* **FR-01.4 (CLI 경로 탐색)**: D43에 따라 `scripts/colima-profile.txt`를 단일 프로필 출처로 사용하고 모든 Colima 호출에 `--profile <profile>`을 명시한다. 기본 VM/context는 `colima-kubemetal`이며 `KUBEMETAL_COLIMA_PROFILE` 환경 오버라이드에서 함께 파생한다. macOS GUI 앱은 로그인 셸의 `PATH`를 상속받지 않으므로, Rust 백엔드는 `colima`, `kubectl`, `helm` 등 필수 CLI 바이너리를 `/opt/homebrew/bin`, `/usr/local/bin`, `$HOME/.colima` 등 알려진 표준 경로에서 우선 탐색하고, 탐색 실패 시 사용자에게 경로를 직접 지정하도록 요청해야 한다.

### FR-02: MLOps 인프라 서비스 자동 프로비저닝

* **FR-02.1**: K8s 클러스터 정상 구동 시, Helm/Kubectl을 통해 **MLflow Tracking Server**와 **SeaweedFS Object Storage**를 파드로 자동 배포해야 한다. 스택의 정식 배포 대상은 자체 k3s(colima)다 — 외부 클러스터의 기본 통합 수준은 에이전트 온리이며, 풀스택 외부 배포는 전제조건을 갖춘 옵트인 경로다(D26/D30).
* **FR-02.3** (D34, L0 원격 읽기): 외부 클러스터에 kagent을 설치할 수 없거나 설치하고 싶지 않을 때, **그 클러스터에는 읽기 전용 ServiceAccount만 두고 로컬 kagent으로 진단**할 수 있어야 한다. 워크로드는 외부에 하나도 두지 않는다.
  * 연결: `make remote-reader-up REMOTE_CONTEXT=<ctx>` — 원격에 SA/롤/토큰을 적용하고 권한 상한(읽기 허용·secrets/쓰기/삭제 거부)을 실측한 뒤, 로컬 `default` ns에 그 kubeconfig를 마운트한 도구 서버를, `kagent` ns에 `RemoteMCPServer`+`Agent` CR을 적용한다. 도구 서버 이미지가 로컬 차트의 `kagent-tools`와 다르면 시작 전에 실패한다.
  * 해제: `make remote-reader-down REMOTE_CONTEXT=<ctx>` — 양쪽에서 제거한다. 원격 네임스페이스는 지우지 않는다(그 클러스터에 kagent이 따로 있을 수 있다).
  * 확인: `kubectl --context <local> get remotemcpserver remote-reader-tool-server -n kagent -o jsonpath='{.status.discoveredTools[*].name}'`가 비어 있으면 도구 서버에 닿지 못한 것이다. 적용 성공은 연결 성공이 아니다(D22).
  * 전제: 로컬 클러스터 파드에서 원격 API 서버로 TCP 도달이 가능해야 한다. 그리고 에이전트의 답변에는 D32 모델 백엔드(MLX 서빙)가 살아 있어야 한다 — 도구 경로와 LLM 경로는 별개로 실패한다.
* **FR-02.2**: K8s 내 배포된 MLflow UI 및 SeaweedFS Filer UI/S3 API로 아래 포트를 호스트에 자동 포트포워딩 구성하고, 프론트엔드 Webview로 내장/웹 브라우저 오픈 기능을 제공해야 한다. 포트포워딩은 앱이 관리하는 `kubectl port-forward` 자식 프로세스로 구현하며(`start_port_forward`/`stop_port_forward`), 클러스터 중지 또는 앱 종료 시 해당 프로세스를 정리해야 한다.
  * MLflow UI: 호스트 **5001번 포트** (macOS AirPlay Receiver가 기본 5000번 포트를 점유하므로 5000 사용 금지)
  * SeaweedFS Filer UI: 호스트 **8888번 포트**
  * SeaweedFS S3 API: 호스트 **8333번 포트**

### FR-03: 호스트 Compute Engine (MLX) 파인튜닝 & 서빙 제어

* **FR-03.1**: macOS 호스트 환경의 Python VirtualEnv 또는 독립 바이너리를 이용해 **MLX LoRA Fine-Tuning** 스크립트를 백그라운드 프로세스로 실행할 수 있어야 한다.
* **FR-03.2**: MLX 학습 실행 시, K8s MLflow Server URI (`http://localhost:5001` 또는 내부 DNS)로 학습 파라미터, 손실(Loss) 메트릭, `.safetensors` 무게 파일을 자동 전송하도록 래핑해야 한다.
* **FR-03.3**: 학습이 완료되거나 로컬 모델 선택 시 `mlx_lm.server`(텍스트) 또는 `mlx_vlm.server`(비전+텍스트, D29) 프로세스를 띄워 OpenAI 호환 REST API 엔드포인트(기본값 `http://127.0.0.1:8080/v1`)를 제공해야 한다. 두 서버 모두 `--host 127.0.0.1`을 명시한다 — mlx_vlm.server의 기본 host는 0.0.0.0이다(실측). 런타임 선택은 `MlxRuntime`으로 전달되며 미지정 시 mlx-lm이다.

### FR-04: K8s ↔ macOS Host 하이브리드 브릿지 통신

* **FR-04.1**: K8s 내부 파드가 macOS 호스트의 MLX/Inference API에 접근할 수 있도록 `ExternalName` 서비스(`host.lima.internal`, Colima/vz는 Lima 기반이므로 Docker Desktop 전용 호스트 별칭이 아닌 이 이름을 사용한다)를 자동 셋업해야 한다. `ExternalName` 서비스는 CNAME 별칭만 제공하며 포트를 프록시하지 않으므로, 파드는 `host.lima.internal:8080`처럼 대상 포트를 직접 지정해 접근해야 한다 (상세 매니페스트는 [4.2](#42-k8s-external-service-manifest-spec-mac-gpu-bridgeyaml) 참조).
* **FR-04.2**: Prefect Host Worker 데몬을 호스트에 상주시켜 K8s Prefect Server로부터 전달받은 `gpu:mlx` 스케줄링 태스크를 수신 및 실행해야 한다.

### FR-05: 하드웨어 모니터링 및 안전 가드레일 (Hardware Guardrails)

* **FR-05.1 (Phase 1 · MVP)**: `sysinfo` 크레이트를 사용해 RAM 사용량과 CPU 사용률을 1초 주기로 측정하여 스트리밍해야 한다.
* **FR-05.4 (Phase 4 · 구현됨, 2026-07-24 개정)**: Metal GPU 점유율/메모리는 sudo 없이 접근 가능한 `ioreg -l -d 1 -r -c IOAccelerator`(D16과 동일한 sudo-free 원칙) 출력을 파싱하여 `get_system_metrics`의 `gpu_usage_percentage`/`gpu_memory_used_gb` 필드로 제공한다. `ioreg`를 읽지 못하거나 필드가 출력에 없으면 해당 필드는 응답에서 생략되며(0으로 채우지 않는다, D22), 두 필드는 서로 독립이다. root 권한이 필요한 `powermetrics` CLI 기반 측정 및 별도 privileged helper는 채택하지 않으며(D2), 앞으로도 사용하지 않는다.
* **FR-05.2 (OOM Protection · Phase 3)**: macOS의 **memory pressure 레벨**(`warn` 또는 `critical`)이 감지되면 진행 중인 MLX 학습 프로세스를 일시정지(Pause)하고 사용자에게 대화상자 경고를 출력해야 한다. macOS는 파일 캐시로 인해 가용 RAM 비율만으로는 상시 오탐이 발생하므로, 단순 "가용 RAM 10% 이하"와 같은 비율 임계값을 트리거 기준으로 사용해서는 안 된다. 단, 사용자가 일시정지를 수동 재개하면 그 학습에서는 `warn`으로 다시 멈추지 않는다 — `critical`은 항상 멈춘다(D16 개정 2026-07-29).
* **FR-05.3 (Power/Thermal Guard · Phase 3)**: 배터리 구동 감지 시 학습 일시정지 옵션을 제공하며, 학습 중 슬립 모드 진입을 방지하기 위해 `caffeinate` 어서션을 실행해야 한다.

### FR-06: 서비스 연동 자동 구성 (Phase 2a)

> 배경: OSS를 개별 설치하는 것만으로는 사용자 편의성이 없다. 설치된 서비스 간 연동까지 앱이 자동으로 구성해야 "유기적 연동"이 성립한다.

* **FR-06.1**: `provision_mlops_stack` 실행 시, MLflow Tracking Server의 artifact store를 SeaweedFS S3 API로 자동 와이어링해야 한다. Endpoint는 `http://seaweedfs:8333`(K8s 서비스 DNS 기준), 버킷명은 `mlflow`로 고정하며, 더미 액세스 키/시크릿 키는 K8s 매니페스트의 환경변수(`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` 또는 SeaweedFS 대응 변수)로 주입한다.
* **FR-06.2**: SeaweedFS `mlflow` 버킷이 존재하지 않으면 프로비저닝 과정에서 자동 생성해야 한다.
* **FR-06.3**: `get_cluster_status`는 MLflow↔SeaweedFS 연동 상태(예: `artifact_store_linked: bool`)를 추가로 리턴해, UI가 "배포됨"과 "연동됨"을 구분해 표시할 수 있어야 한다.

### FR-07: 모델 허브 (Phase 2b)

* **FR-07.1**: Hugging Face Hub API를 통해 모델을 검색하고 목록(이름, 크기, 태그)을 UI에 표출해야 한다.
* **FR-07.2**: 선택한 모델을 호스트 파일시스템으로 다운로드해야 한다.
* **FR-07.3**: 다운로드된 모델 아티팩트를 SeaweedFS S3 API(8333)로 업로드해야 한다.
* **FR-07.4**: 업로드된 모델을 MLflow Model Registry에 등록해야 한다(FR-06 연동 전제).
* **FR-07.5**: 등록된 모델의 목록/상세(버전, 스토리지 경로, 등록 상태)를 조회하는 UI를 제공해야 한다.

### FR-08: 파이프라인 가시화 (Phase 2c)

* **FR-08.1**: 전처리 → 학습(Host MLX) → 등록(K8s MLflow) → 서빙(Host) 단계별 상태를 카드 또는 그래프 형태로 시각화해야 한다.
* **FR-08.2**: Prefect 미도입 구간(Phase 2c)에서는 앱 내부에서 관리하는 오케스트레이션 상태(각 단계의 진행/완료/실패)만 표시하며, Prefect 기반 DAG 시각화는 Prefect 도입 이후로 범위를 명시적으로 분리한다.

### FR-09: 통합 접근 (Phase 2d)

> 배경: 로컬 단일 사용자 맥락에서는 Keycloak 같은 IdP 도입이 과도할 수 있다. "SSO"의 의도(서비스별 로그인 없이 한 번에 접근)를 로컬 환경에 맞게 재정의한다.

* **FR-09.1**: 로컬 단일 사용자 컨텍스트에서 "SSO"는 **서비스 크리덴셜 자동 프로비저닝 + 앱에서 원클릭 인증 접근**(임베디드 웹뷰 또는 브라우저 오픈, 크리덴셜 자동 주입)으로 정의한다.
* **FR-09.2**: 각 서비스(MLflow UI, SeaweedFS Filer UI 등) 접근에 필요한 크리덴셜은 프로비저닝 시 앱이 자동 발급/저장하며, 사용자가 별도로 로그인 절차를 수행하지 않아야 한다.
* **FR-09.3**: Keycloak 등 정식 IdP 기반 SSO는 멀티유저 지원 또는 원격/클러스터 확장 시나리오에서 별도 검토 항목으로 명시하며, 본 Phase 2d 범위에는 포함하지 않는다.

---

## 3. 비기능 요구사항 명세 (Non-Functional Requirements)

* **NFR-01 (자원 효율성, 목표치)**: KubeMetal 데스크톱 앱(Tauri v2) 자체의 유휴(Idle) 상태 RAM 점유율은 **50MB 이하**를 목표로 한다. 이는 설계 목표치이며, 플랫폼/의존성 버전에 따라 실측치는 별도 벤치마크로 검증한다.
* **NFR-02 (응답 속도)**: Tauri Rust IPC 통신의 지연 시간은 **10ms 이내**여야 하며, UI 메트릭 갱신 주기는 1000ms(1초)를 유지한다.
* **NFR-03 (재현성 & Portability)**: 앱 삭제 시 K8s 가상머신 및 볼륨을 깨끗이 정리하는 `Clean Uninstall` 로직을 지원해야 한다.

---

## 4. API 및 데이터 인터페이스 명세 (Interface Spec)

### 4.1 Tauri Rust Commands (Frontend ↔ Backend IPC)

| Command 이름 | Input Parameters | Output Return | 설명 |
| --- | --- | --- | --- |
| `get_system_metrics` | None | `SystemMetricsJSON` | RAM/CPU 실시간 사용량 + Metal GPU 사용률/메모리(`ioreg` 기반, Phase 4, FR-05.4) + 발열 압력(`thermal_state`, `NSProcessInfo` 기반 — CLI 경로가 전부 비어 있음을 실측, D2 개정) 리턴. 발열은 읽기 실패 시 null이며 "정상"으로 폴백하지 않는다. `gpu_usage_percentage`/`gpu_memory_used_gb`는 `ioreg`를 읽지 못하면 응답에서 생략된다 |
| `get_cluster_status` | None | `ClusterStatusJSON` | colima 상태 + MLflow/SeaweedFS 배포 준비 여부(`mlflow_ready`/`seaweedfs_ready`) 리턴 |
| `start_cluster` | `{ cpu: u32, memory: u32 }` | `Result<String, String>` | Colima `vz` K8s 클러스터 구동 |
| `stop_cluster` | None | `Result<String, String>` | Colima K8s 클러스터 중지 |
| `provision_mlops_stack` | `{ expectedTarget: { context: String, namespace: String, operation_id?: String } }` | `Result<String, String>` | 활성 배포 대상(D26)에 MLOps 스택 적용. `expectedTarget`은 **필수**(#18 승인 리뷰, 2026-09-28) — 실제로 다시 읽은 대상의 context/namespace와 렌더·적용 전에 비교해 다르면 재확인을 요구한다. 예전에는 `Option`이라 키를 빠뜨린 호출도 `None`으로 역직렬화되어 가드를 조용히 우회할 수 있었다 — 모든 UI 호출자가 이미 값을 넘기고 있었으므로, 키가 빠지면 Tauri 역직렬화 단계에서 즉시 실패하도록 바꿨다. 실행 전 `acquire_deploy_guard`를 획득하여 동일 대상(context, namespace)에 대한 동시 배포를 차단하고, `operation_id`가 최근 5분 내 완료된 동일 action/context/namespace/렌더 인자 작업인 경우에만 캐시된 결과를 반환한다(#18). 다른 요청의 ID 재사용과 실행 중 ID 재사용은 거부하며, 실패·취소는 성공으로 캐시하지 않는다. 캐시는 프로세스 내에만 존재하고 클러스터의 이후 변경을 추적하지 않는다. 매니페스트는 `scripts/k8s/render.sh`가 대상에 맞춰 렌더링하고(ns/브리지/StorageClass/레지스트리) 결과를 stdin으로 `kubectl apply`에 흘린다. 외부 대상이 L1 에이전트 온리면(`full_stack_gate`, D30) 렌더보다 먼저 Err, 브리지가 미검증이어도 렌더 전에 Err (FR-02.1) |
| `get_managed_colima_context` (D43) | None | `String` | 프로필 파일 또는 `KUBEMETAL_COLIMA_PROFILE` 환경에서 파생된 관리 컨텍스트. UI는 자체 컨텍스트 상수를 두지 않는다. 읽기 전용, CLI 호출 없음 |
| `get_deploy_target` (D26) | None | `Result<DeployTarget, String>` | 저장된 배포 대상을 읽는다. 없으면 D43 관리 컨텍스트 기본값. 기존 저장값 `colima`는 외부 L1 대상으로 남으며 자동 재작성하지 않는다. 읽는 즉시 활성 (context, namespace) 캐시에 반영해 포트포워드·크리덴셜 조회 경로가 따라간다 |
| `save_deploy_target` (D26) | `{ target: DeployTarget }` | `Result<DeployTarget, String>` | 대상을 앱 설정 디렉터리(`deploy-target.json`)에 저장하고 활성 캐시를 갱신. `integration_level`(`agent-only`/`full-stack`, 미지정 시 파생 기본: colima=full-stack, 외부=agent-only — D30)을 포함 |
| `preflight_deploy_target` (D26) | `{ context: String, namespace: String }` | `Result<PreflightReport, String>` | 대상 클러스터 사전점검을 **전부 실측**으로 수행: 노드/InternalIP, StorageClass와 기본값 유무, ArgoCD CRD 및 대상 ns를 소유한 Application, Kyverno Enforce 정책 목록, 브리지 후보. 배포를 막아야 할 사유는 `blockers`로 올린다(기본 SC 없음 / ArgoCD 소유 / 브리지 후보 없음) |
| `detect_host_bridge` (D26, D10 개정) | `{ context: String, namespace: String }` | `Result<BridgeState, String>` | 2단계 탐지. (1) `ifconfig -a`를 파싱해 노드 서브넷과 같은 대역의 **호스트 인터페이스 자기 주소**를 후보로 낸다 — `route -n get`은 쓰지 않는다(인터페이스가 내려가 있으면 기본 경로로 폴백해 LAN 공유기 주소를 호스트로 반환한다, 실측). (2) 후보 주소에만 임시 리스너를 바인드하고 클러스터 안에 프로브 파드를 띄워 도달을 확인한다 — 검증 주체는 호스트가 아니라 **클러스터**여야 한다. 성공한 후보만 `Verified`, 전부 실패하면 사유와 함께 `Unverified`(배포 거부 상태). D43 관리 프로필은 `KeepBase`로 반환하되 비기본 프로필 D10 브리지는 실기기 검증이 필요하다 |
| `describe_deploy_operation` (이슈 #18 축소 스코프, 2026-09-24; `context` 인자 추가로 리뷰 수정) | `{ action: String, context: Option<String> }` | `Result<OperationSummary, String>` | 파괴적 액션(`provision_mlops_stack`/`install_kagent`/`start_cluster`/`stop_cluster`) 실행 직전 프런트가 호출해 `{ context, namespace, action, target_description, risk_class, operation_id }` 확인 요약을 받는다. 읽기 전용 — kubectl/helm/colima 변경 명령을 실행하지 않는다. `operation_id`는 고유 작업 식별자로 확인 및 실행 멱등성 추적에 쓰인다(#18). `context`는 **InstallKagent에만** 쓰인다 — `install_kagent`(KagentOpsView kubeconfig 선택기)과 정확히 같은 규칙(`resolve_kagent_install_context`)으로 해석해, 명시값이 있으면 그것을, 없으면 저장된 `DeployTarget`(D26)의 컨텍스트로 폴백한다. namespace는 저장된 대상과 무관하게 항상 `KAGENT_NAMESPACE`("kagent") 고정 — kagent는 항상 이 네임스페이스에 설치되기 때문이다. `start_cluster`/`stop_cluster`는 이 인자를 무시하고 저장된 배포 대상과 무관하게 항상 colima를 가리킨다(colima 수명주기는 이 앱이 소유하는 유일한 대상, D26). `provision_mlops_stack`도 이 인자를 무시하고 기존 `get_deploy_target`(D26) 해석 결과를 그대로 반영하며, `provision_mlops_stack` 커맨드가 실행 전 거는 D30 풀스택 게이트(`full_stack_gate`)를 요약도 동일하게 적용한다 — 단 브리지 미검증 거부(`render_args`)는 요약 단계에서 검사하지 않으므로, 요약이 나와도 실행이 그 단계에서 거부될 수 있다 — 대상 해석 실패 시 추측하지 않고 Err(D22). `risk_class`는 대상이 colima면 `local`, 외부 클러스터면 `external`. 알려지지 않은 `action`은 Err — 요약을 지어내지 않는다(D22–D25). 확인 다이얼로그 UI 자체는 이 커맨드의 스코프 밖(별도 결정 필요) |
| `start_port_forward` | None | `Result<String, String>` | MLflow(5001) · SeaweedFS(8333/8888) `kubectl port-forward` 자식 프로세스 기동 (FR-02.2) **(D1 개정 2, 2026-08-06)** 각 잡의 호스트 포트는 고정값이 아니라 기동 시점에 `services::ports`가 배정한다 — 우선 포트(D1)가 비어 있지 않으면 대체 범위의 다음 포트를 잡는다. 배정은 기존 포워드 정리(reap) 이후에 하고, 우선 포트가 풀릴 때까지 최대 2초 기다린다(포트 크리프 방지). 대체 포트가 선택되면 반환 문자열에 `key: 5001 → 5002` 형태로 명시한다. kubectl stderr을 파이프로 잡아 실패 사유를 보존한다 |
| `stop_port_forward` | None | `Result<String, String>` | 추적 중인 포트포워드 자식 프로세스 종료 (FR-02.2) |
| `open_kagent_ui` (2026-08-07) | `{ context: String }` | `Result<String /*url*/, String>` | kagent 패널의 kubeconfig 선택기가 가리키는 컨텍스트의 `svc/kagent-ui`로 포워딩하고 실제 URL을 돌려준다. 배포 대상과 같은 컨텍스트면 대시보드 포워드를 재사용하고, 아니면 컨텍스트별 임시 포워드를 띄운다(호스트 포트는 `services::ports`가 비어 있는 것을 고른다). 2초 후 응답하지 않으면 자식을 정리하고 Err — 적용 성공을 연결 성공으로 보고하지 않는다(D22). 대시보드의 `stop_port_forward`가 이 임시 포워드도 함께 정리한다 |
| `search_hf_models` (Phase 2b) | `{ query: String, limit: u32 }` | `Result<Vec<HfModel>, String>` | Hugging Face Hub API로 모델 검색 (FR-07.1) |
| `download_hf_model` (Phase 2b, D56) | `{ repo_id: String }` | `Result<String, String>` | 모델을 `~/.kubemetal/models/`로 비동기 다운로드 시작 (FR-07.2). 커밋 sha를 한 번 고정해 트리(`Link rel=next` 페이지를 끝까지, 최대 500페이지)·파일 URL에 쓰고, 파일별 외부 재시도(무진전 8회/총 64회, 지수 백오프·Retry-After)·LFS 이어받기(이어받은 파일은 `lfs.oid` sha256 검증)·크기 일치 파일 건너뛰기. 전송 실패 시도는 `interrupted`로 보존되며 같은 repo·같은 커밋의 다음 호출이 staging root `flock` 아래에서 채택해 이어받는다(커밋 불일치·`in_progress`·현재 프로세스 등록·다른 프로세스가 잠근 시도는 채택 안 함). D57: 전송 전 남은 바이트(트리 합 − 이미 받은 바이트) + 여유분 max(5%, 2 GiB)보다 볼륨 여유 공간(`statvfs`)이 작으면 필요/가용 용량을 밝힌 오류로 거부. 크기 없는 파일이 하나라도 있으면 여유 공간을 확인할 수 없다는 오류로 거부(fail-closed) |
| `get_model_downloads` (Phase 2b, D56) | None | `Result<Vec<DownloadStatus>, String>` | 진행 중/완료된 다운로드 상태 조회. `DownloadStatus { repo_id, total_files, done_files, state: downloading/done/error, error?, resumed: bool, resumable: bool, total_bytes: u64 \| null }` — `error`는 항상 curl exit code와 stderr(없으면 명시)를 포함, `resumed`는 보존 시도 채택, `resumable`은 실패 시 보존·`interrupted` 기록 성공, `total_bytes`는 고정 커밋 트리의 `lfs.size`(없으면 `size`) 합(크기 없는 파일이 있으면 null, D57) |
| `list_model_download_staging` (#221, D53) | None (caller paths forbidden) | `Result<StagingInventory, String>` | Read-only app-owned `model-downloads` snapshot: `{ state: observed/not_created/unknown, observed_at_unix_ms, entries: [{ id, size_bytes: u64/null, state: active/unknown, reason: registered_attempt/no_durable_liveness_evidence, marker: { repo_id, revision, state: in_progress/interrupted } or null (D56; the attempt's own record, not liveness), errors: string[] }], errors: string[], truncated }`. Blocking worker, canonical parent + no-follow descriptor traversal; 128 attempts / 4,096 total entries / 32 levels. Only a missing root under an opened, linked app-owned parent is `not_created`; missing parent, root disappearing between observation and open, and other open failures return `unknown` with errors. A successfully opened/enumerated root is `observed`; early enumeration termination (errors or caps) sets `truncated` and the card warns that the list may be incomplete; scan/read failures are explicit; incomplete size is null. Only current process registrations with matching directory device/inode are active; PID/age never proves orphan/deletion safety. Catalog and existing download statuses remain separate. No cleanup IPC; owner approval before merge. |
| `list_local_models` (Phase 2b) | None | `Result<Vec<LocalModel>, String>` | 로컬에 다운로드된 모델 목록 조회 |
| `upload_model_to_storage` (Phase 2b) | `{ repo_id: String }` | `Result<String, String>` | 로컬 모델을 SeaweedFS S3(8333) `models` 버킷으로 업로드 (FR-07.3) |
| `register_model_mlflow` (Phase 2b) | `{ repo_id: String }` | `Result<String, String>` | 업로드된 모델을 MLflow Model Registry(5001)에 등록 (FR-07.4) |
| `check_mlx_env` (Phase 2c) | None | `MlxEnvStatus {python_ok, venv_exists, mlx_lm_installed, mlx_lm_version}` | `~/.kubemetal/venv`의 python3/mlx-lm 설치 여부·버전 조회 |
| `setup_mlx_env` (Phase 2c) | None | `Result<String, String>` | 백그라운드로 `python3 -m venv` + `pip install -U mlx-lm` 실행, 진행 상태를 `MlxState.env_setup`에 기록 |
| `run_mlx_finetune` (Phase 2c) | `FineTuneConfig {model_path, data_path, iters: u32, batch_size: u32, learning_rate: f64, adapter_name, runtime?: MlxRuntime, save_every?: u32, resume_attempt_id?: String}` | `Result<u32, String>` | venv python으로 래퍼 실행, PID 리턴. model_path/data_path는 홈 디렉터리 하위 실존 경로만 허용. 기존 최종 adapter_name은 형태·manifest 유무와 무관하게 거부한다(D45). 출력은 `~/.kubemetal/adapter-staging/<attempt_id>/out/`; exit 0 + 기대 경로의 done 이벤트 + sha256 manifest 작성·검증 + admission-직렬화된 배타적 승격이 모두 성공해야 status가 done이 되고 adapter_path에 최종 `~/.kubemetal/adapters/<name>`을 반환한다. 실패·중지 잔여물은 보존하며 자동 삭제하지 않는다. **(D55)** data_path는 `inspect_training_dataset`과 같은 함수로 검사해 디렉터리·`train.jsonl`·(mlx-lm) `valid.jsonl`이 없으면 원시 `os error 2` 대신 안내 메시지로 거부한다 |
| `inspect_training_dataset` (D55) | `{ data_path: String, runtime: Option<MlxRuntime> }` | `Result<TrainingDatasetInspection, String>` | **읽기 전용** 학습 데이터 사전 점검. `{ state: ok \| not_found \| not_directory \| missing_files \| not_allowed, resolved_path: String \| null, missing_files: string[] }`. `validate_home_subpath`와 같은 규칙(`~` 확장 → canonicalize → HOME 하위)이며, 없음은 Err가 아니라 `not_found`(ENOTDIR 포함). 필수 파일: `train.jsonl` 항상, `valid.jsonl`은 mlx-lm만(mlx-vlm `--dataset`은 train만 읽음; 미지정 런타임 = mlx-lm). HOME 밖은 `not_allowed`이며 경로를 돌려주지 않는다. 점검 자체 실패(권한 등)는 `Err` — 카드는 이를 "확인 불가"로 표시하고 ok로 간주하지 않는다. `run_mlx_finetune`이 같은 함수로 시작을 막는다. blocking pool에서 수행 |
| `create_sample_training_dataset` (D55) | `()` (경로 인자 없음) | `Result<String, String>` | 고정 경로 `~/.kubemetal/datasets/smoke`에만 `train.jsonl`(12줄)·`valid.jsonl`(4줄)·`README.txt`(파이프라인 스모크 샘플, 실제 학습 데이터 아님)를 쓰고 — `{"text"}` 행이라 **mlx-lm 전용**(mlx-vlm은 `messages`/`images` 열 필요, 프런트는 mlx-lm일 때만 버튼 노출) — 생성된 canonical 경로를 반환. 내용은 `scripts/data/sample-smoke-dataset/`를 `include_str!`한 단일 출처. 대상이 비어 있지 않은 디렉터리·파일·심볼릭 링크면 경로를 명시해 거부(덮어쓰기·병합 없음). 형제 staging 디렉터리에 쓴 뒤 `rename` 한 번으로 이동하므로 실패 시 대상에 반쯤 쓴 데이터셋이 남지 않고, 실패는 Err로 보고한다. blocking pool에서 수행 |
| `delete_adapter_checkpoint` (GitHub #33) | `{ adapter_path: String }` | `Result<(), String>` | `~/.kubemetal/adapters`의 strict descendant 디렉터리만 허용. traversal, symlink, 외부 경로 및 serving/last-known-good/학습 중 어댑터 삭제를 거부하고, 보호 상태를 삭제 직전에 재검사한다. 파일시스템 삭제는 blocking pool에서 수행한다 |
| `list_adapter_staging` (GitHub #33 S3, D46) | `()` | `Result<Vec<AttemptSummary>, String>` | `~/.kubemetal/adapter-staging`의 **읽기 전용** 인벤토리. 항목은 `{ attempt_id, adapter_name (항상 존재, null 가능), status: { kind: running \| interrupted \| would_converge_promoted \| unchanged{state} \| unknown{reason} \| scan_failed{reason} } }`. 기록·이동·삭제·`reconcile` 호출 없음; `unknown`은 복구하지 않고 보여주기만 하며, staging 열거 실패는 빈 목록이 아닌 `scan_failed` 1건이다(`attempt_id`는 빈 문자열이므로 목록 key로 쓰지 않는다)(디렉터리 없음만 빈 목록). 응답에 절대 경로 없음(root는 `<root>`로 치환). blocking pool에서 수행 |
| `list_adapter_resume_sources` (GitHub #33 S4, D49) | `()` | `Result<Vec<ResumeSource>, String>` | 읽기 전용 Failed/Killed mlx-lm 복구 후보 `{attempt_id, adapter_name, base_model, checkpoint:{iter, manifest_sha256}}`. 선택 시 `run_mlx_finetune`이 pinned manifest와 복사본을 다시 검증한다. `resume_attempt_id`는 같은 base model의 attempt ID만 허용하며 arbitrary path는 받지 않는다. warm-start는 가중치만 복원하고 optimizer·데이터 위치·반복 카운터는 초기화한다. mlx-vlm은 resume 불가. blocking pool에서 수행 |
| `get_cumetal_status` (GitHub #84 Phase 1, D50) | `()` | `Result<CumetalStatus, String>` | CuMetal **읽기 전용** 탐지. `{ state: available \| unavailable, reason, metal_toolchain: { metal, metallib, metal_error, metallib_error }, cumetal_path, cumetal_error, cumetalc_path, cumetalc_error, version, version_error, doctor: { success, exit_code, output_excerpt (≤4 KiB), truncated } \| null, doctor_error }`. `xcrun --find metal/metallib` → `cumetal`/`cumetalc` 경로 → `cumetal version`/`doctor` 순; 모두 발견 + doctor 성공일 때만 `available`, 아니면 첫 실패 사유와 함께 `unavailable`(수집한 프로브 결과는 모두 반환). 실패한 프로브는 기본값이 아닌 `null` + 에러(D22). 모든 스폰은 `external_command` + 타임아웃(10s, doctor 30s). 설치·컴파일·실행 없음, NVIDIA 텔레메트리 아님. 미설치는 `Err`가 아니라 `unavailable` |
| `run_cumetal_smoke` (GitHub #84 Phase 1, D51) | `()` | `Result<SmokeReport, String>` | clang CUDA 등록/JIT 경로 smoke(vectorAdd/SAXPY/reduction, 소스는 `include_str!`). `{ state: ran \| unavailable, reason, all_passed, manifest: { cumetal_version, clang_version, macos_version, arch, metal_toolchain_present, prefix, timestamp_unix, errors } \| null, workloads: [{ name, source_sha256, compile/link/run: { status: ok\|failed\|timeout\|skipped, exit_code, excerpt }, parity: { status: pass\|fail\|unknown, metric_line }, provenance: { status: verified\|failed\|unverified, launches: [{ kernel, source, semantic_quality, device, device_name, launch_success, unsupported_reason }] }, verdict: passed\|notpassed, verdict_reason }] }`. `passed`는 compile/link/run/parity 통과 **그리고** 모든 launch가 `device=apple_gpu`·`launch_success=true`일 때만(provenance 줄이 없으면 `unverified`). prefix/clang 조각이 없으면 `Err`가 아니라 `unavailable`+사유. 학습/서빙 점유 중·벤치마크 중·다른 smoke 실행 중에는 `Err`로 거부. 스폰은 `external_command_at` + 단계별 타임아웃(120/60/60s). NVIDIA 텔레메트리 아님 |

| `get_mlx_status` (Phase 2c) | None | `MlxStatus {env, env_setup_state, env_setup_error, training: Option<TrainingStatus>, serving: Option<ServingStatus>, last_serving_error: Option<String>, training_needs_reverification: bool, serving_needs_reverification: bool}` | 환경/학습/서빙 상태 통합 조회. `last_serving_error`는 서빙 프로세스가 사용자 요청 없이 예기치 않게 종료됐을 때 exit code/stderr 요약을 담는다. Mac sleep/wake 감지 후 존재하던 각 슬롯은 re-verification 상태가 되고 `mlx-lifecycle-wake` 이벤트를 보낸다. 후속 상태 조회는 학습 프로세스의 MLX 명령줄 또는 서빙 프로세스의 `/v1/models` HTTP 200을 실제 확인한 경우에만 해당 플래그를 지운다. |
| `kill_mlx_process` (Phase 2c) | `{ pid: u32 }` | `Result<bool, String>` | 실행 중인 MLX 학습/서빙 프로세스에 SIGTERM→(1s)→SIGKILL 전송, State 정리 |
| `start_model_serving` (Phase 2c) | `{ model_path: String, adapter_path: Option<String>, port: u16, runtime: Option<MlxRuntime> }` | `Result<String, String>` | 실기기 실측(2026-07-21): 진입 시 `TcpListener::bind(("127.0.0.1", port))`로 포트 선점 여부를 먼저 확인해 실패하면 spawn 없이 Err(다른 프로세스가 사용 중인 포트 안내, 예: 8080이 Tomcat 등에 선점된 경우). `model_path`가 `adapter_config.json`을 가진 어댑터 디렉터리로 판정되면 그 파일의 `model` 필드에서 베이스 모델 경로를 읽어 자동 승격(베이스를 `--model`, 해당 디렉터리를 `--adapter-path`)하고, 필드가 없으면 Err("베이스 모델을 함께 지정하세요"). 그렇지 않으면 `model_path`를 `--model`로, `adapter_path`가 있으면 `--adapter-path`로 넘겨 venv `python -m mlx_lm server` 기동. 이미 서빙 중이면 Err. 기동한 자식 프로세스는 백그라운드 태스크(`run_serving_reader`)가 `wait()`하며, `stop_model_serving`/`kill_mlx_process`로 의도적으로 멈춘 경우가 아니면 종료 시 `last_serving_error`에 원인을 기록 **(D1 개정 2, 2026-08-06)** 지정 포트가 사용 중이면 실패시키지 않고 8080~8099에서 비어 있는 포트로 자동 대체하며, 요청 포트와 다르면 반환 문자열에 명시한다. 실제 포트는 `ServingStatus.port`에 기록되고 모든 소비자가 그것을 따른다 **(D48)** 어댑터를 쓰면 spawn 전에 `adapter_serving_gate`가 manifest를 검증한다(`spawn_blocking`): manifest가 있고 유효하면 서빙, 있는데 missing/changed/extra 또는 파싱·스키마 실패면 파일 목록(최대 5개 + `and N more`)과 함께 거부, manifest가 없는 레거시 어댑터는 기존대로 서빙하되 검증됨으로 보고하지 않는다. `revert_to_last_serving`도 이 함수로 재진입하므로 같은 게이트를 지난다 |
| `stop_model_serving` (Phase 2c) | None | `Result<String, String>` | 진행 중인 모델 서빙 프로세스 종료 |
| `revert_to_last_serving` (GitHub #12) | `{ expected_model_path: String, expected_adapter_path: Option<String>, expected_runtime: MlxRuntime }` | `Result<String, String>` | 확인 다이얼로그에 표시한 구성과 현재 저장된 last-known-good의 모델/어댑터/런타임이 다르면 admission 또는 중지 전에 Err. 일치하면 admission 후 서빙을 롤백하며 저장 구성이 없으면 Err(D22). |
| `get_last_known_good_serving` (GitHub #12) | None | `Result<Option<ServingStatus>, String>` | 헬스체크를 통과해 기록된 마지막 정상 서빙 구성 조회. 없으면 `None`(D22). |
| `suggest_serving_port` (Phase 2c) | None | `Result<u16, String>` | 8080~8099 범위를 순회하며 `TcpListener::bind(("127.0.0.1", p))`가 성공하는 첫 포트를 리턴(즉시 drop, 제안값일 뿐 예약은 아님). 모두 실패하면 Err. 모델 서빙 카드가 마운트 시 1회 호출해 포트 입력 초기값으로 사용(실패 시 8080 유지, 사용자가 직접 수정하면 그 값을 존중) 탐지는 `0.0.0.0`·`127.0.0.1` 양쪽 바인딩을 요구한다 — 루프백만 보면 와일드카드 점유를 "비어 있음"으로 오판한다 |
| `check_for_orphaned_mlx_processes` (GitHub #13) | None | `Result<OrphanScan {orphans: Vec<OrphanedProcessInfo {pid, kind, cmdline, verified, start_time}>, unreadable: Vec<UnreadableMarker>}, String>` | `~/.kubemetal/mlx-markers/<kind>-<pid>.pid` marker를 읽어 고아 MLX 프로세스를 탐지. 신규 marker는 앱 소유 PID와 프로세스 시작 시각도 기록한다. 다른 살아있는 앱 인스턴스가 소유한 marker는 스캔에서 제외한다. PID 생존 확인 후 sysinfo native argv 경계로 MLX 모듈 인자/절대경로 finetune wrapper를 검증한다(공백 경로를 지원하고 다른 스크립트의 입력 인자는 거부한다). argv가 비어 있거나 읽을 수 없으면 확인 불가로 보고한다. marker의 start time과 현재 PID가 다르면 종료된 프로세스의 PID 재사용으로 간주해 unreadable에 사유를 남기고 신호 대상에서 제외한다. 숫자 PID만 가진 레거시 marker는 이전 스캔 동작을 유지한다. 현재 세션 PID는 제외하고, 자동 kill은 하지 않는다(D22). |
| `terminate_orphaned_mlx_process` (GitHub #13) | `{ pid: u32 }` | `Result<OrphanScan {orphans: Vec<OrphanedProcessInfo>, unreadable: Vec<UnreadableMarker>}, String>` | UI가 넘긴 이전 스캔 결과를 신뢰하지 않고 서버에서 고아 스캔을 다시 실행한다. 신규 marker의 기록된 start time이 현재 프로세스와 일치할 때만 SIGTERM 직전과 SIGKILL 직전에 각각 재확인한다. 리더가 SIGTERM 후 먼저 종료되면 SIGTERM 전에 기록한 자식의 PID·시작 시각·PGID·MLX 명령줄을 재검증해 같은 그룹임을 증명할 때만 그룹 SIGKILL을 허용한다(D17). 증명이 없거나 바뀌면 거부한다. PID-only 레거시 marker는 start time 확인이 불가능하므로 종료를 거부한다. 학습 프로세스 그룹이 없으면 PID로 종료를 시도한다. 실제 종료를 확인한 뒤에만 marker를 제거하고 새 스캔을 반환한다. |
| `get_host_ports` (D1 개정 2) | None | `Result<HashMap<String, u16>, String>` | 현재 배정된 호스트 포트 전체(`mlflow`/`seaweedfs-s3`/`seaweedfs-filer`/`prefect`/`kagent-ui`/`serving`). 배정 전이면 D1 우선값을 돌려준다. 프런트가 링크 URL을 만들 때 쓴다 — 컴포넌트에 포트를 박아두면 대체 포트가 선택됐을 때 링크만 옛 곳을 가리킨다 |
| `list_registered_models` (Phase 2c) | None | `Result<Vec<RegisteredModel>, String>` | MLflow Model Registry(5001)의 `registered-models/search` 결과를 `{name, latest_version, last_updated_ms}`로 매핑해 파이프라인 뷰의 "등록" 단계에 노출 (FR-08) |
| `get_service_access` (Phase 2d) | `State<MlxState>`(암묵) | `Result<Vec<ServiceAccess>, String>` | MLflow(`localhost:5001`)·SeaweedFS S3(`localhost:8333`)·SeaweedFS Filer(`localhost:8888`) 3종은 `curl -w %{http_code}`(000이면 unreachable)로 헬스를 판정한다. 실기기 실측(2026-07-21): mlx_lm server는 IPv4(127.0.0.1)에만 bind하는데 `localhost`는 이 머신에서 `::1`(IPv6)로 먼저 풀리고 Tomcat 등 무관한 프로세스가 IPv6 8080을 선점할 수 있어, TCP 응답만으로 "ok" 판정하면 정상 서버를 unreachable로 오판하거나(포트 미점유 시) 반대로 무관한 프로세스의 404 응답을 서빙 헬시로 오판한다(포트 점유 시). Model Serving은 하드코딩 포트 대신 `MlxState.serving`에서 실제 기동 포트를 조회해 `http://127.0.0.1:{port}/v1`을 구성하고 `127.0.0.1` 고정 + `/v1/models` HTTP 200일 때만 ok로 판정(`check_serving_health`); 서빙이 기동돼 있지 않으면 health `unreachable` + `credential_hint`로 "서빙이 실행 중이 아닙니다 — MLX 스튜디오 탭에서 서빙을 시작하세요."를 안내하고 `url`은 빈 문자열(프런트가 원클릭 접근 버튼을 숨김). SeaweedFS S3 크리덴셜(`kubectl get secret seaweedfs-s3-credentials -o json` base64 디코드)도 함께 조회해 접근 콘솔에 노출 (FR-09) |
| `get_guardrail_status` (Phase 3) | None | `GuardrailStatus {memory_pressure_level, on_battery, battery_pause_enabled, training_paused, caffeinate_active, thermal_state, thermal_pause_enabled, resume_overrides}` | `sysctl -n kern.memorystatus_vm_pressure_level`(D16)과 `pmset -g batt` 실측 기반 하드웨어 가드레일 상태 조회 (FR-05.2/05.3). `resume_overrides`는 수동 재개로 억제된 자동 일시정지 원인 목록(D16 개정 2026-07-29) |
| `set_guardrail_config` (Phase 3) | `{ battery_pause: bool }` | `Result<(), String>` | 배터리 구동 시 학습 자동 일시정지 여부를 `GuardrailState`에 저장 (FR-05.3) |
| `get_system_health_summary` (이슈 #17 축소 스코프) | None | `Result<SystemHealthSummary {correlation_id, observed_at, colima, colima_error, guardrails, guardrails_error, kagent, kagent_error, overall}, String>` | `get_cluster_status`/`get_guardrail_status`/`get_kagent_diagnostics`를 `tokio::join!`으로 동시 조회해 하나로 모은다. 하위 조회 하나가 실패해도 나머지를 가리지 않는다(D22) — 실패한 필드는 `None` + `*_error` 메시지로 남고 전체 커맨드는 계속 `Ok`를 반환한다. `overall`(`healthy`/`degraded`/`unknown`)은 각 구조체가 이미 가진 필드만으로 판정하며 새 정책을 만들지 않는다: 셋 다 조회 실패면 `unknown`. 조회 실패가 하나라도 있거나 이상 신호가 있으면 `degraded` — colima는 **떠 있을 때만** `kubernetes_active`/`mlflow_ready`/`seaweedfs_ready`도 함께 요구(떠 있지 않으면 그 자체로 이미 불건강), guardrails는 `memory_pressure_level == "critical"` **또는 `"unknown"`**(sysctl 실패, D22 — 측정 못 한 값을 healthy로 흘리지 않는다) 또는 `thermal_state.is_none()`, kagent는 `pod_issues_count > 0`만 본다 — **`kagent_installed == false`는 이상 신호가 아니다**(D30/D33 옵트인 설치, 미설치가 기본 상태). `on_battery`(pmset 실패 시 `false`로 채워지는 미검증 값, guardrails.rs)는 healthy의 근거로 쓰지 않는다. 그 외 `healthy`. snapshot마다 macOS OS RNG의 opaque 128-bit `correlation_id`와 관측 완료 UTC `observed_at`을 한 번 생성한다. 최근 8개 snapshot 원문을 ID별로 메모리에 보관하며 UI는 같은 ID로 번들을 요청한다. dependency graph, K3s/kagent/Prometheus evidence correlation, #13 MLX evidence linkage, offline replay는 미구현이다 |
| `create_support_bundle` (이슈 #17 서포트 번들) | `{health_snapshot_id?: string}` (`AppHandle` 암묵) | `Result<SupportBundleResult {bundle_dir, manifest_path, files_count, omitted_count, manifest: SupportBundleManifest {schema_version, created_at, health_snapshot?: {correlation_id, observed_at}, files, omitted, redaction: {mode: "best-effort", review_before_sharing: true, rules_version}}, redaction}, String>` | 시스템 헬스 요약(ID 지정 시 보관된 동일 원문 사용; 퇴출/재시작으로 보관되지 않은 ID는 `Err`, 새 snapshot으로 대체하지 않는다. 미지정 시 `get_system_health_summary`로 새 관측; 실패는 에러 기록), 앱/OS/버전 정보, 최근 로그(`~/.kubemetal/logs/`)를 수집해 앱 데이터 디렉터리 하위 `support-bundles/support-bundle-<timestamp>`에 저장. 시크릿(토큰, kubeconfig client-key/certificate 데이터, Authorization 헤더, API 키, 사용자 홈 경로 `~` 치환)을 자동 redaction하며, 바이너리/비-UTF-8 등 검사 불가 파일은 fail-closed로 제외하고 `manifest.json`에 `omitted: <reason>`으로 기록. 파일별 sha256 해시를 검증 가능한 매니페스트로 보존. redaction은 denylist 방식이라 완전하지 않으므로 `redaction.mode=best-effort`, `review_before_sharing=true`를 manifest와 반환값에 함께 담아 UI가 공유 전 검토를 안내할 수 있게 한다. **연결 검증**: manifest의 선택적 `health_snapshot`을 해시 검증한 `health_summary.json`의 ID·관측 시각과 대조한다. 기존 `verify_support_bundle` 반환값은 `health_link_status: linked / not_linked / mismatch / invalid_link`, `health_snapshot`을 포함한다. 불일치는 검증 실패이며, 연결 주장이 없는 구형 번들은 `not_linked`이고 무결성 손상으로 취급하지 않는다. 연결을 주장하지만 health 증거가 누락·읽기 실패·해시/크기 오류·ID/시각 무효이면 `invalid_link`로 실패한다. Rust/Python 검증기 모두 이 계약을 사용한다. 연결은 출처 인증이나 offline replay를 뜻하지 않는다. **오프라인 재검증**: `make verify-support-bundle BUNDLE=<번들 디렉터리>` (`scripts/support/verify_support_bundle.py`, python3 표준 라이브러리만)가 manifest를 Rust 스키마 그대로 엄격 검증하고 파일별 sha256·bytes를 재계산해 변조/누락/추가 파일, 경로 탈출·심볼릭 링크, 사유 없는 `omitted`, 누락된 redaction 메타데이터를 non-zero로 보고한다. **한계(D22)**: 서비스는 `manifest.json` 자신의 해시를 쓰지 않고 `files`에도 포함하지 않으므로 manifest 자체는 인증되지 않는다 — manifest와 파일을 함께 바꾸면 통과한다. 검증기는 매 실행마다 이를 출력하며, 별도 경로로 기록해 둔 digest가 있으면 `MANIFEST_SHA256=<hex>`로 대조한다 |
| `pause_mlx_training` (Phase 3) | None | `Result<bool, String>` | 진행 중인 MLX 학습 pid에 SIGSTOP 전송, `TrainingStatus.status`를 `paused`로 갱신 |
| `resume_mlx_training` (Phase 3) | None | `Result<bool, String>` | 일시정지된 MLX 학습 pid에 SIGCONT 전송, `TrainingStatus.status`를 `running`으로 갱신. `paused_<cause>` 상태에서의 재개는 그 cause를 학습 pid 단위 오버라이드로 기록해 같은 원인의 advisory 신호로 다시 멈추지 않는다 — memory critical은 예외(D16 개정) |
| `get_prefect_status` (Phase 4a/4b) | None | `PrefectStatus {server_ready, env_installed, eval_env_installed, runner_running, runner_pid, recent_runs: Vec<FlowRunInfo{id,name,state_type,state_name}>}` | `kubectl get deploy prefect -o json`의 `status.availableReplicas>0`(colima.rs 패턴)로 `server_ready`, venv `python -c "import prefect"`로 `env_installed`, venv `python -c "import lm_eval"`로 `eval_env_installed`(Phase 4b, D20) 판정. `server_ready`일 때만 Prefect REST `POST /flow_runs/filter`(`{"limit":5,"sort":"START_TIME_DESC"}`)로 `recent_runs` 최신 5건 조회, 실패 시 빈 배열 |
| `setup_prefect_env` (Phase 4a) | None | `Result<String, String>` | 기존 MLX venv(~/.kubemetal/venv, D15)에 백그라운드로 `pip install -U prefect` 실행, 진행 상태를 `PrefectState.env_setup`에 기록(`setup_mlx_env`와 동일 패턴). venv 자체가 없으면(=`setup_mlx_env` 미실행) 즉시 Err |
| `start_prefect_runner` (Phase 4a) | None | `Result<String, String>` | venv python으로 번들 리소스 `scripts/prefect/host_runner.py`를 `process_group(0)`으로 스폰(D17과 동일 원칙 — 내부에서 띄우는 lm_eval/ingest 자식까지 그룹 상속), `PREFECT_API_URL=http://127.0.0.1:4200/api` 주입, PID를 `PrefectState.runner_pid`에 기록. reaper 태스크가 예기치 않은 종료 시 `PrefectState.last_runner_error`에 원인 기록 |
| `stop_prefect_runner` (Phase 4a) | None | `Result<String, String>` | `runner_pid`가 이끄는 프로세스 그룹 전체에 SIGTERM→(1s)→SIGKILL 전송(D17), State 정리 |
| `setup_eval_env` (Phase 4b) | None | `Result<String, String>` | 기존 MLX venv에 백그라운드로 `pip install -U "lm-eval[api]"` 실행(`api` extra 필수 — 실기기 실측 2026-07-23, 없으면 `local-completions` 모델 타입이 `tenacity` 미설치로 즉시 실패), 진행 상태를 `PrefectState.eval_env_setup`에 기록(`setup_prefect_env`와 동일 패턴, venv 자체가 없으면 즉시 Err). D20 |
| `trigger_evaluate_flow` (Phase 4b) | `{ tasks: String, limit: u32, serving_port: u16 }` | `Result<String, String>` | `serving_url = http://127.0.0.1:{serving_port}/v1` 구성(mlx_lm.server는 IPv4 전용이라 `127.0.0.1` 고정) 후 Prefect REST `GET /deployments/name/evaluate/evaluate`로 deployment id 조회 → `POST /deployments/{id}/create_flow_run`(body `{"parameters": {"serving_url", "tasks", "limit"}}`)로 flow run 생성, flow run id 리턴. 실기기 실측(2026-07-23): tasks=gsm8k, limit=4로 트리거해 flow run이 COMPLETED로 완주함을 확인. D20 |
| `get_eval_results` (Phase 4b) | None | `Result<Vec<EvalMetric>, String>` | MLflow REST `experiments/get-by-name`(`kubemetal-eval`) → `runs/search`(`max_results:10`, `order_by:["attribute.start_time DESC"]`)로 최근 10 run을 조회해 `EvalMetric {run_id, task, metric, value, timestamp_ms}`로 평탄화(`host_runner.py`가 남기는 `"task/metric/filter"` 메트릭 키의 첫 `/`를 기준으로 task/metric 분리). experiment 미생성·MLflow 연결 실패 시 빈 배열. D20 |
| `get_rag_status` (Phase 4c) | `State<RagState>`(암묵) | `Result<RagStatus {env_installed, env_setup: EnvSetupStatus, indexed_collections: Vec<String>}, String>` | venv `python -c "import lancedb; import sentence_transformers"` 성공 여부로 `env_installed`, `RagState.env_setup`으로 `setup_rag_env` 진행 상태를, LanceDB 디렉터리의 `*.lance` 서브디렉터리를 스캔해 `indexed_collections`를 조회 |
| `setup_rag_env` (Phase 4c) | None | `Result<String, String>` | 기존 MLX venv(D15)에 백그라운드로 `pip install -U lancedb sentence-transformers "dvc[s3]"` 실행, 진행 상태를 `RagState.env_setup`에 기록(`setup_mlx_env`와 동일 패턴). venv 자체가 없으면 즉시 Err |
| `index_documents` (Phase 4c) | `{ docsPath: String, collectionName: Option<String>, embeddingModel: Option<String> }` | `Result<IndexResult {status, collection, indexed_docs, total_chunks, db_path}, String>` | venv python으로 번들 리소스 `scripts/rag/rag_host.py index` 실행 — `docs_path` 하위 문서를 청킹 후 sentence-transformers로 임베딩해 LanceDB 컬렉션에 저장 |
| `query_rag` (Phase 4c) | `{ query: String, collectionName: Option<String>, topK: Option<u32>, embeddingModel: Option<String>, mode: Option<'auto'|'dense'|'lexical'|'hybrid'> }` | `Result<RagQueryResponse {resolved_mode, rule, results: Vec<RagSearchResult {text, filename, source, chunk_index, score, mode}>}, String>` | venv python으로 `rag_host.py query --mode` 실행 — 기본 dense는 기존 LanceDB 벡터 검색, lexical은 같은 청크 레코드를 SQLite FTS5 BM25로 검색하며 사용한 mode를 결과에 포함. auto는 규칙 분류기가 lexical/hybrid를 고르고(선두 영어 의문사와 후미 한국어 의문 꼬리 `뭐야`/`뭔가요`/`왜` 등은 식별자 토큰이 있어도 hybrid) 적용된 `resolved_mode`/`rule`을 응답 최상위에 담는다(0건이어도 표시) |
| `dvc_commit_dataset` (Phase 4c) | `{ dataPath: Option<String>, bucketName: Option<String>, commitMessage: Option<String> }` | `Result<String, String>` | venv python으로 `rag_host.py dvc-commit` 실행 — 대상 디렉터리를 DVC `init --no-scm` + `add` + SeaweedFS S3 리모트로 `push`. S3 크리덴셜은 CLI 인자가 아니라 `KUBEMETAL_S3_ACCESS_KEY`/`KUBEMETAL_S3_SECRET_KEY` 환경변수로 자식 프로세스에 주입한다(D21, ps 노출 방지) |
| `get_dvc_status` (Phase 4c) | None | `Result<DvcStatus {initialized, remote_url: Option<String>, current_tag: Option<String>, dataset_path: Option<String>, tags: Vec<DvcVersionTag>, last_error: Option<String>}, String>` | LanceDB 디렉터리의 `.dvc` 존재 여부로 `initialized`, `.dvc/config`의 `endpointurl` 값을 파싱해 `remote_url`, `git for-each-ref refs/tags`로 `tags`/`current_tag`를 실측 조회한다. 파이프라인의 `dvc init`은 항상 `--no-scm`(git 미생성)이므로 실제 운용에서 `tags`는 통상 빈 배열이 정상이며, 조회 불가 항목은 하드코딩 대신 정직하게 `None`/빈 값을 리턴한다 |
| `run_data_ingest` (Phase 5a) | `{ config: IngestConfig }` — `IngestConfig`는 camelCase 필드(`sourceType, sourcePath, collectionName?, embeddingModel?, chunkSize?, chunkOverlap?, enableDvcBackup?, dvcRemoteUrl?, dvcBucket?, overwriteExisting?`) | `Result<IngestFlowResult, String>` | 번들 리소스 `scripts/data/ingest_host.py`를 venv python으로 실행 — extract → clean_chunk → lancedb_index → dvc_backup 4-노드 DAG를 순차 실행해 노드별 상태(`DagNodeState {node_id, name, status, duration_sec, items_processed, details}`) 및 데이터셋 버전/매니페스트 경로(`dataset_version?, manifest_path?`)를 포함한 `IngestFlowResult`를 리턴. `source_type`이 web/rss면 Rust(`validate_ingest_url`)와 Python(`ingest_host.py::_validate_url`) 양쪽에서 scheme allowlist(http/https만)+사설/루프백 호스트 거부(D21) 이중 검증을 수행한다. DVC 백업 크리덴셜은 `dvc_commit_dataset`과 동일하게 env var로 주입 |
| `get_ingest_status` (Phase 5a) | `State<DataIngestState>`(암묵) | `Result<IngestStatusResponse {env_installed, default_db_path, active_collections: Vec<IngestedDatasetInfo>, last_result: Option<IngestFlowResult>}, String>` | venv 존재 여부로 `env_installed`, LanceDB 디렉터리 스캔으로 `active_collections`, 가장 최근 `run_data_ingest` 결과를 `DataIngestState.last_result`에서 조회 |
| `list_ingested_datasets` (Phase 5a) | None | `Result<Vec<IngestedDatasetInfo {collection_name, total_chunks, db_path, is_lance_table, dataset_version?, manifest_path?}>, String>` | LanceDB 디렉터리를 스캔해 `.lance` 서브디렉터리(테이블) 및 `_fallback.json`(lancedb 패키지 미설치 시 폴백) 파일을 데이터셋으로 나열하며, 동반된 매니페스트(`dataset-manifest.json` 또는 `*.manifest.json`)에서 `dataset_version`과 `manifest_path`를 함께 조회 |
| `get_hardware_spec` (Phase 5b) | None | `Result<HardwareSpec {brand_name, cpu_cores, total_memory_gb, gpu_cores: Option<u32>}, String>` | `external_command("sysctl")`(D5, 비블로킹)로 `machdep.cpu.brand_string`/`hw.ncpu`/`hw.memsize`를 조회하고 `system_profiler SPDisplaysDataType`에서 GPU 코어 수를 파싱한다. 프로세스 수명 동안 1회만 조회 후 캐시(`system_profiler`가 수 초 소요). sysctl 조회 실패는 Err, GPU 파싱 실패만 `None` — 특정 기종 스펙을 폴백으로 채우지 않는다(D22) |
| `run_gpu_benchmark` (이슈 #11 축소 스코프) | None | `Result<GpuBenchmarkResult {gflops, matrix_dim, iterations, python_elapsed_seconds, rust_elapsed_seconds}, String>` | 앱 venv 파이썬으로 `scripts/mlx/gpu_benchmark.py`(고정 크기 2048×2048 float32 `mx.matmul`, 20회 반복, 매 반복 `mx.eval()` 강제 동기화)를 실행해 실측 GFLOPS를 얻는다. 30초 타임아웃, venv/스크립트 부재·비정상 종료·파싱 실패는 전부 Err — GFLOPS 0이나 가짜 결과로 폴백하지 않는다(D22). 시작 시 비종료 학습(running/paused* 등, 상태·pid 보고) 또는 점유된 서빙 슬롯(pid·port 보고)을 먼저 거부한 뒤 D40 admission(메모리 critical/unknown 또는 thermal pause 활성 상태의 serious/critical)을 적용하며, 상태/설정 잠금 poison도 Err로 거부한다. |
| `list_kubeconfig_contexts` (Phase 5b) | None | `Result<Vec<String>, String>` | `kubectl config get-contexts -o name` 결과를 그대로 반환. 실패 시 Err — 존재하지 않는 컨텍스트를 폴백으로 생성하지 않는다(D22) |
| `get_kagent_diagnostics` (Phase 5b) | `{ context: Option<String> }`(기본 D43 파생 컨텍스트) | `Result<KagentDiagnosticReport {target_context, kagent_ready, kagent_installed, pod_issues_count, recent_diagnosis, recommended_action, active_agents, available_agents}, String>` | `kubectl get pods -n kagent`/`-n default -o json` 2회 실측. `kagent_installed`는 kagent ns에 파드가 1개 이상 존재하는지(Ready 여부와 무관 — 설치 버튼 프롬프트 표시 조건). `kagent_ready`는 `kagent_installed`이면서 **전부 Ready condition=True**일 때만 true(phase만 보면 CrashLoopBackOff도 Running으로 보인다). `active_agents`는 Ready 파드의 `app.kubernetes.io/name` 라벨에서만 수집하고, `recent_diagnosis`는 클러스터가 준 `waiting.reason`/`message`만 인용한다. `available_agents`는 `toggle_kagent_agent`가 실제로 설치 가능한 4종(`services/kagent_agents.rs::TOGGLEABLE_AGENTS`가 단일 출처). 조회 실패는 Err(정상으로 폴백하지 않는다) — D22 |
| `toggle_kagent_agent` (Phase 5b) | `{ agentName: String, enable: bool, context: Option<String> }` | `Result<String, String>` | `enable`이면 내장 Agent CRD 매니페스트(security/promql/observability/rca, `services/kagent_agents.rs`)를 임시 파일로 써 `kubectl apply`, 아니면 `kubectl delete agent.kagent.dev`. 지원 목록 밖의 이름은 Err. 반환 문자열은 kubectl stdout 인용이며 파드 기동 상태를 주장하지 않는다 — 실제 상태는 `get_kagent_diagnostics` 재조회로 확인(D22). rca-agent(#2/#26/#27 승인된 축소 MVP)는 k8s_get_events/k8s_get_resources/k8s_describe_resource로 Warning 이벤트·재시작 파드를 근거로 한 줄짜리 가설만 낸다 — 근거가 없으면 "insufficient evidence"만 출력하고 지어내지 않는다. resources 블록은 두지 않는다(실측 2026-08-26 colima: 256Mi 한도에서 exit 137 OOMKilled — promql/observability-agent와 같은 패턴으로 맞춤) |
| `install_kagent` (Phase 5b, D33) | `AppHandle`(암묵) + `{ context: Option<String>, expectedTarget: { context: String, namespace: String, operation_id?: String } }` | `Result<String, String>` | 지정한 컨텍스트에 kagent를 Helm 설치한다. `context`는 `get_kagent_diagnostics`/`toggle_kagent_agent`와 같은 축(KagentOpsView의 kubeconfig 선택기)이며, 생략하면 저장된 배포 대상(D26)으로 폴백한다. `expectedTarget`은 **필수**(#18 승인 리뷰, 2026-09-28) — 해석된 context와 고정 `kagent` namespace를 Helm·namespace 생성 전에 비교해 변경 시 재확인을 요구한다. `provision_mlops_stack`과 같은 이유로 `Option`에서 필수로 바꿨다 — 모든 UI 호출자가 이미 값을 넘기고 있었고, 키 누락을 `None`(가드 생략)으로 조용히 받아들이는 대신 역직렬화 실패로 드러나게 한다. 실행 전 `acquire_deploy_guard`를 획득하여 동일 대상(context, namespace)에 대한 동시 배포를 차단하고, `operation_id`가 최근 완료된 동일 작업인 경우 캐시된 결과를 즉시 반환하여 멱등성을 보장한다(#18) — **D33 개정(2026-08-05)**: 설치만 DeployTarget을 보던 탓에 진단이 narwhal을 보는 화면에서 설치가 colima로 가고 재조회는 계속 "미설치"로 남았다. `kubectl create namespace kagent --dry-run=client -o yaml \| apply`로 먼저 ns를 만들고(`Makefile kagent-up`과 동일 방식 — `helm --create-namespace`는 쓰지 않는다), **`helm upgrade --install kagent-crds oci://ghcr.io/kagent-dev/kagent/helm/kagent-crds --version {kagent-version.txt} -n kagent`를 선행**한 뒤(본 차트 템플릿의 `Agent`/`ModelConfig`/`RemoteMCPServer`는 CRD 없이는 렌더 단계에서 실패한다 — D33 개정 2), `helm upgrade --install kagent oci://ghcr.io/kagent-dev/kagent/helm/kagent --version {kagent-version.txt} -n kagent -f {번들 kagent-values.yaml} --kube-context {ctx} --reuse-values`를 `external_command`(D5)로 실행. 버전은 `scripts/helm/kagent-version.txt`가 단일 출처(D33) — `Makefile`도 같은 파일을 읽는다. Agent CRD와 달리 클러스터에 Mac 의존을 만들지 않아 D30 L1/L2 게이트를 걸지 않는다. 반환은 helm stdout 인용이며 파드 기동을 단정하지 않는다(D22) — 실제 상태는 `get_kagent_diagnostics` 재조회로 확인 **(2026-08-07)** 번들 values는 `providers.openAI.apiKey`(더미)를 반드시 포함한다 — 차트의 `modelconfig-secret.yaml`이 `apiKey`가 있을 때만 `kagent-openai` 시크릿을 만들고, 없으면 ModelConfig가 참조하는 시크릿이 존재하지 않아 **에이전트 파드만** `CreateContainerConfigError`로 죽는다(코어는 Ready라 설치는 성공으로 보인다). 실제 baseUrl/model 연결은 `configure_kagent_model`이 덮어쓴다 |
| `get_kagent_model_status` (Phase 5b, D32) | `AppHandle` + `State<MlxState>`(암묵) | `Result<KagentModelStatus {target_context, target_namespace, gate_ok, gate_reason, serving: Option<{port, model_id}>, model_config: Option<{base_url, model}>, stale_code}, String>` | 저장된 배포 대상(D26, KagentOpsView의 로컬 kubeconfig 선택기와 무관)의 `target.full_stack_gate()`(외부 L1이면 `gate_ok=false`+영문 사유)와 `State<MlxState>.serving`(단일 출처), `kubectl -n kagent get modelconfig default-model-config -o json`(NotFound→`model_config=None`, 그 외 실패→Err)을 종합한다. `stale_code`는 `spec.openAI.baseUrl`이 `http://mac-gpu-service.{namespace}.svc.cluster.local:{port}/v1` 패턴과 얼마나 어긋나는지에 따라 `not_configured`(패턴 자체가 아님·차트 기본값 포함) → `port_mismatch`(포트만 다름) → `model_mismatch`(포트는 맞고 `spec.model`이 `serving.model_id`와 다름) 순으로 판정하고, 전부 일치하면 외부 IP 브리지(D26 `rewrite_bridge_to_endpoints`)의 `kubectl get svc mac-gpu-service -o json`을 best-effort 조회해 `spec.ports[].port`에 서빙 포트가 없으면 `bridge_port_not_proxied`(ExternalName이면 해당 없음 — 포트 미선언이 정상). 전부 일치하면 `stale_code=None`. serving이 없으면 비교 불가로 `stale_code=None`(프런트가 별도 안내) |
| `configure_kagent_model` (Phase 5b, D32) | `AppHandle` + `State<MlxState>`(암묵) | `Result<String, String>` | `target.full_stack_gate()?` → 서빙 없으면 Err("MLX serving is not running — start serving first") → `providers.openAI`(apiKey 더미값·apiKeySecretKey=`OPENAI_API_KEY`·apiKeySecretRef=`kagent-openai`·`config.baseUrl`=D10 브리지 패턴·`model`=`serving.model_path` 전체 경로, basename 금지 — mistakes-log 2026-07-24)를 임시 values 파일(`std::env::temp_dir()`, 처리 후 삭제)로 써 `helm upgrade kagent oci://ghcr.io/kagent-dev/kagent/helm/kagent --version {kagent-version.txt} -n kagent --kube-context {ctx} --reuse-values -f {values}`(`install_kagent`와 소유자 일치 — ModelConfig/Secret 둘 다 helm 소유, `kubectl apply` 금지). `--set` 대신 값 파일을 쓰는 이유는 baseUrl의 `:`/`/`, 경로의 특수문자가 셸 이스케이프 지뢰이기 때문. 반환은 helm stdout 인용 — "연결됨"을 단정하지 않는다(D22), 실제 반영은 `get_kagent_model_status` 재조회로 확인 |
| `get_airgap_status` (Phase 5b) | None | `Result<AirgapStatusReport {airgap_dir, total_assets_count, downloaded_count, total_size_mb, assets: Vec<AirgapAssetItem {.., exists, size_mb, size_bytes, corrupt}>}, String>` | `~/.kubemetal/airgap` 하위의 바이너리/차트/이미지 파일 크기를 실측 조회(`.tar.gz` 우선, 없으면 `.tar` 폴백). 존재만으로 보유로 세지 않는다 — 1KiB 미만은 `corrupt`로 분류해 `downloaded_count`/`total_size_mb`에서 제외하고 `size_bytes`로 실제 크기를 노출한다(다운로드 실패 응답이 저장된 경우). D23 |
| `trigger_airgap_download` (Phase 5b) | `AppHandle`(암묵) | `Result<String, String>` | 번들 리소스 `scripts/airgap/download_airgap_bundle.sh`를 `resolve_bundled_resource`(D18)로 해석해 실행. **상대경로 금지** — `.app`의 CWD는 프로젝트 루트가 아니다. 스크립트가 부분 실패하면 Err, 성공 시 스크립트 마지막 출력 줄을 그대로 반환(D23) |
| `trigger_airgap_install` (Phase 5b) | `AppHandle`(암묵) | `Result<String, String>` | 같은 규약으로 `scripts/airgap/install_from_airgap.sh` 실행(D18/D23) |
| `check_latest_airgap_versions` (Phase 5b) | None | `Result<Vec<AirgapLatestVersionReport {name, current_version, latest_version, has_update}>, String>` | GitHub Releases API(kagent/k3s/kubescape)를 curl로 조회. 태그는 접두 `v`와 빌드 메타데이터(`+k3s1`)를 제거해 보유 버전과 같은 축으로 비교한다(정규화 없이는 k3s가 상시 "업데이트 있음"이 된다). 조회 실패 시 `latest_version="조회 실패"` + `has_update=false` — 실패를 "최신"으로 표시하지 않는다(D23) |
| `get_local_inference_status` (Local Inference Runtime, D35) | `State<LocalInferenceState>`(암묵) | `Result<LocalInferenceStatus {preferred_runtime, runtimes: Vec<RuntimeProbe>, managed_process: Option<ManagedRuntimeProcess>, last_exit: Option<RuntimeExitEvidence>}, String>` | oMLX/mlx-lm 두 런타임을 모두 프로브해 설치·능력·버전을 담은 목록과, oMLX가 설치돼 있으면 그것을 우선하고 아니면 mlx-lm으로 떨어지는 `preferred_runtime`을 계산한다. `managed_process`는 KubeMetal이 스폰해 PID를 소유한 프로세스만 노출(다른 프로세스가 이미 같은 포트를 쓰고 있어도 그것을 관리형으로 보고하지 않는다), `last_exit`는 그 프로세스가 예기치 않게 종료됐을 때의 exit code/detail |
| `probe_local_inference_runtime` (Local Inference Runtime) | `{ runtime: LocalInferenceRuntimeKind }` | `Result<RuntimeProbe, String>` | 지정한 런타임(oMLX 또는 mlx-lm) 하나만 발견·버전·능력 프로브 |
| `probe_local_inference_live` (Local Inference Runtime) | `{ runtime, endpoint: String, api_key: Option<String> }` | `Result<RuntimeLiveStatus, String>` | 루프백 엔드포인트에 실제 HTTP 헬스/모델 목록 조회 수행 — `loopback_http_request`가 `127.0.0.1`/`localhost` 이외의 호스트는 거부한다. oMLX 모델 목록은 `/admin/api/models`(세션 쿠키 필요)를 먼저 시도하고, 키 없음/로그인 실패/비-2xx 응답은 모두 `/v1/models`(bearer)로 폴백한다 — 조회는 최선노력이라 실패해도 프로브 자체를 실패시키지 않는다 |
| `list_local_inference_adapters` (Local Inference Runtime) | None | `Result<Vec<RuntimeAdapterDescriptor>, String>` | oMLX/mlx-lm 각 런타임의 표시 이름·기본 포트·능력 선언·설치 안내(brew tap 등)를 정적으로 나열 — 실행 중인 프로세스와 무관 |
| `probe_local_inference_api_capabilities` (Local Inference Runtime) | `{ runtime, endpoint, api_key: Option<String> }` | `Result<ApiCapabilityProbeResult, String>` | OpenAI chat/Anthropic messages/embeddings/rerank 4개 라우트에 최소 페이로드로 실제 요청을 보내 404/405가 아니면 라우트가 존재한다고 판정(`route_present`), 어댑터가 선언한 능력과 대조해 `supported`를 매긴다 |
| `get_local_inference_connection_profile` (Local Inference Runtime) | `{ runtime, endpoint, bridge_endpoint: Option<String>, api_key_configured: bool }` | `Result<ConnectionProfile, String>` | 에이전트/애플리케이션이 붙일 OpenAI/Anthropic base URL과 환경변수 라인을 구성. 엔드포인트는 loopback(`127.0.0.1`/`localhost`)만 허용하고, 실제 API 키 값은 절대 담지 않고 `<set-at-runtime>` 플레이스홀더만 넣는다 |
| `get_local_inference_diagnostics` (Local Inference Runtime) | None | `Result<LocalInferenceDiagnostics, String>` | `~/.kubemetal/logs/omlx.log` 꼬리(최대 512KiB)에서 Metal OOM/prefill 가드/캐시 재사용/eviction 시그니처를 역순으로 찾아 코드화된 finding으로 리턴, `iogpu.wired_limit_mb`/`hw.memsize`도 함께 조회 |
| `preflight_local_inference_model_load` (Local Inference Runtime) | `AppHandle`(암묵) + `{ model_id: String, estimated_memory_bytes: Option<u64> }` | `Result<ModelLoadPreflight, String>` | 메모리 압력(`critical`→Deny, `warn`/조회불가→Warn)·발열(`critical`/`serious`→Deny, `fair`→Warn)·MLX 파인튜닝 진행 여부·추정 메모리가 Metal wired limit의 90%를 넘는지를 종합해 `Allow`/`Warn`/`Deny`를 판정. `load_omlx_model`이 이 판정을 먼저 거친 뒤 실제 로드를 수행한다 |
| `evaluate_local_inference_cache_compatibility` (Local Inference Runtime) | `{ previous: Option<CacheIdentity>, current: CacheIdentity }` | `Result<CacheCompatibilityResult, String>` | runtime/model id/revision/digest/quantization/cache format version 7개 필드를 비교해 캐시 재사용 가능 여부를 판정 — 하나라도 다르거나 이전 값이 없으면 `compatible=false`/`None`이고 "cold로 취급, 재사용을 주장하지 않는다"는 액션을 리턴한다(캐시 hit 자체를 이 커맨드가 확인하지는 않는다) |
| `start_local_inference_runtime` (Local Inference Runtime, D35) | `AppHandle`(암묵) + `RuntimeLaunchConfig {runtime, port, model_dir, cache_enabled, paged_ssd_cache_dir, paged_ssd_cache_max_size, hot_cache_max_size, max_concurrent_requests, memory_guard_tier}` + `State<LocalInferenceState>`(암묵) | `Result<ManagedRuntimeProcess, String>` | 현재 oMLX만 지원(mlx-lm은 기존 MLX 스튜디오 서빙 경로가 소유). 이미 관리 중인 프로세스가 있으면 Err, 요청 포트에 이미 응답하는 서버가 있으면 소유권을 가져가지 않고 Err. `model_dir`/`paged_ssd_cache_dir`는 홈 디렉터리 하위로 제한하고, canonicalize 검증은 `spawn_blocking`으로 async 런타임 밖에서 수행한다(2026-09-05). 항상 `--host 127.0.0.1`로 기동하고 로그는 `~/.kubemetal/logs/omlx.log`에 append. 자식 프로세스는 백그라운드 태스크가 `wait()`하며 예기치 않게 종료하면 `LocalInferenceState.last_exit`에 근거를 남긴다. `memory_guard_tier`는 `Option<String>`으로 `{off,safe,balanced,aggressive}` 중 하나만 허용한다 — `omlx serve --memory-guard`는 값 없이 호출하면 argparse에서 실패한다(실측 2026-09-06). `pinned_models`는 존재하지 않는다: `omlx serve`에 `--pin` 플래그가 없고, 파닝은 기동 후 `set_omlx_model_settings_sparse`가 admin API로 수행한다 |
| `stop_local_inference_runtime` (Local Inference Runtime) | `State<LocalInferenceState>`(암묵) | `Result<RuntimeActionResult, String>` | KubeMetal이 소유한 관리형 프로세스에만 SIGTERM을 보내고 5초(100ms×50) 폴링으로 종료를 확인, 못 끝내면 소유권을 유지한 채 Err |
| `load_omlx_model` (Local Inference Runtime) | `{ endpoint, model_id, api_key: Option<String>, estimated_memory_bytes: Option<u64> }` | `Result<RuntimeActionResult, String>` | 살아있는 런타임의 모델 목록에서 실측 크기를 우선 조회하고 없으면 요청값으로 폴백, `preflight_local_inference_model_load`를 거쳐 Deny면 실제 로드를 호출하지 않고 거부 사유를 리턴, Warn이면 경고를 detail에 덧붙여 로드는 진행한다. `/admin/api/models/{id}/load`는 세션 쿠키 인증이라(bearer 아님, 실측 2026-09-06) `omlx_admin_session`으로 로그인해 쿠키를 얻은 뒤 호출 — 키가 비어 있으면 오MLX를 호출하지 않고 즉시 안내 오류를 리턴한다 |
| `unload_omlx_model` (Local Inference Runtime) | `{ endpoint, model_id, api_key: Option<String>, estimated_memory_bytes: Option<u64> }` | `Result<RuntimeActionResult, String>` | oMLX admin API로 모델 언로드 요청만 중계 — 프리플라이트 없음. `load_omlx_model`과 동일하게 세션 쿠키로 인증한다 |
| `set_omlx_model_settings_sparse` (Local Inference Runtime) | `{ endpoint, model_id, patch: {model_alias, ttl_seconds, is_pinned, is_default}(모두 Option), api_key: Option<String> }` | `Result<RuntimeActionResult, String>` | 파닝/TTL/기본모델/별칭을 sparse 업데이트 — 생략된 필드는 JSON에 아예 넣지 않아(`null`로 직렬화하지 않음) 다른 설정을 초기화하지 않는다. 최소 1개 필드가 있어야 하고 model_id/alias는 형식 검증을 거친다. `PUT /admin/api/models/{id}/settings` 역시 세션 쿠키 인증이라 호출 전에 `omlx_admin_session`으로 로그인한다 |
| `get_local_inference_bridge_status` (Local Inference Runtime, D35) | `State<LocalInferenceBridgeState>`(암묵) | `Result<LocalInferenceBridgeStatus {running, bind_address, target_address}, String>` | 현재 KubeMetal이 띄운 K3s→host TCP 릴레이의 실행 여부와 바인드/타깃 주소 조회 |
| `start_local_inference_bridge` (Local Inference Runtime, D35) | `{ bind_host: String, bind_port: u16, target_port: u16 }` + `State<LocalInferenceBridgeState>`(암묵) | `Result<LocalInferenceBridgeStatus, String>` | `bind_host`는 loopback이거나 배포 대상(D26/D10)이 실측 검증한 브리지 주소(`BridgeState::Verified{host}`)와 정확히 일치해야 하며(2026-09-05 강화 — 이전에는 임의의 사설/link-local 주소를 허용해 인증 없는 릴레이가 사용자의 실제 LAN 인터페이스에 뜰 수 있었다), 그 외는 거부한다. 타깃은 요청 포트와 무관하게 항상 `127.0.0.1:<target_port>`로 고정. 바이트 그대로 중계하는 바이다이렉셔널 TCP 릴레이라 SSE/스트리밍도 그대로 통과한다. 이미 실행 중이면 Err |
| `stop_local_inference_bridge` (Local Inference Runtime) | `State<LocalInferenceBridgeState>`(암묵) | `Result<LocalInferenceBridgeStatus, String>` | 실행 중인 릴레이 태스크를 abort. 실행 중이 아니면 Err |
| `inspect_local_inference_cache` (Local Inference Runtime) | `{ path: String }` | `Result<CacheInspection {path, exists, bytes, files, directories, partial, errors}, String>` | 경로는 홈 디렉터리 하위로 canonicalize 검증(2026-09-05: 검증과 재귀 스캔 모두 `spawn_blocking`으로 async 런타임 밖에서 수행) 후 심볼릭 링크를 따라가지 않고 재귀 스캔해 파일/디렉터리 수와 총 바이트를 집계. 개별 항목 조회 실패는 `partial=true`+`errors`에 누적하고 전체를 중단하지 않는다 |
| `cleanup_local_inference_cache` (Local Inference Runtime) | `{ path: String, max_age_hours: u64, dry_run: bool(기본 true) }` | `Result<CacheCleanupResult, String>` | `max_age_hours`는 1 이상이어야 하고, 경로는 홈 하위이면서 경로 성분에 `cache`/`kv-cache`/`kv_cache`가 포함된 디렉터리로만 제한(HOME 자체 정리 거부). `dry_run=true`(기본)면 삭제 대상만 집계, `false`면 mtime이 cutoff보다 오래된 파일과 빈 디렉터리를 실제로 제거. 검증과 정리 모두 `spawn_blocking`으로 수행(2026-09-05) |

### 4.2 K8s External Service Manifest Spec (`mac-gpu-bridge.yaml`)

```yaml
apiVersion: v1
kind: Service
metadata:
  name: mac-gpu-service
  namespace: default
spec:
  type: ExternalName
  externalName: host.lima.internal

```

> **비고**: `ExternalName` 서비스는 DNS CNAME 별칭만 제공하며 포트를 프록시하지 않으므로 `ports` 필드를 정의하지 않는다. 파드는 `host.lima.internal:8080`과 같이 목적지 포트를 직접 지정해 접근한다. `host.lima.internal` 이름 해석은 K3s CoreDNS가 해당 이름을 노드의 `resolv.conf`로 포워딩하는 것을 전제로 하며, 이는 실제 Colima/Lima 환경에서의 실기기 검증이 필요한 항목이다. 마찬가지로 `colima --profile <profile> status --json`의 출력 스키마(중첩 필드 구성)도 실기기 검증이 필요하다.

---

### D49 checkpoint event

`mlx-training-checkpoint` payload: `{ attempt_id: string, pid: number, checkpoint: { iter: u32, manifest_sha256: string } }`.
Rust가 immutable snapshot을 manifest로 검증하고 attempt record를 영속화한 뒤 emit한다. wrapper의 stdout checkpoint 메시지는 검증 전 증거이며 프론트엔드 이벤트가 아니다. 이벤트 전달은 best-effort이며 재시작·종료 후 복구 후보는 read-only 목록 IPC로 조회한다.
