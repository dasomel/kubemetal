//! 배포 대상(DeployTarget) — "colima를 쓸지"가 아니라 "어느 클러스터에 배포할지"를
//! 1급 개념으로 만든다. colima k3s는 그중 한 경우일 뿐이다.
//!
//! 이 모듈이 존재하는 이유: 매니페스트와 kubectl 호출이 colima 한 곳을 하드코딩하고
//! 있었다(`--context colima` 6곳, ns=default, ExternalName=host.lima.internal).
//! 외부 클러스터에 배포하려면 이 값들이 대상마다 달라져야 한다.

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// colima 컨텍스트만 특별 취급한다 — 수명주기(start/stop)를 이 앱이 소유하는 유일한 대상이고,
/// D10 기본 프로필 실측은 전용 프로필 검증을 대신하지 않는다(D43).
pub use crate::services::process::colima_context;

/// 외부 클러스터의 기본 네임스페이스. `default`를 쓰지 않는다 — 공유 IDP 클러스터의
/// default는 남의 영역이고, prune/삭제 사고의 반경이 너무 넓다.
pub const DEFAULT_EXTERNAL_NAMESPACE: &str = "kubemetal";

/// `context` 값만으로 colima 여부를 판정하는 단일 규칙. `DeployTarget::is_colima`뿐 아니라
/// kagent 설치처럼 `DeployTarget`을 만들지 않고 컨텍스트 문자열만 들고 있는 호출부(#18 리뷰:
/// `describe_deploy_operation`의 InstallKagent 요약)도 이 규칙을 그대로 써야 한다 — 두 번째
/// 판정 규칙을 새로 만들면 축이 어긋난다(D33이 고친 것과 같은 종류의 결함).
pub fn context_is_colima(context: &str) -> bool {
    context == colima_context()
}

/// #413: a context and namespace from the screen or the saved file, checked before any `kubectl`
/// gets them. The namespace must be a DNS label (`kubectl get namespace` takes it as a positional
/// argument). The context is always the value of `--context`, which kubectl 1.38 reads as a
/// context name even when it starts with `-`; an empty one would mean the current context.
pub fn check_target(context: &str, namespace: &str) -> Result<(), String> {
    let label = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let valid = namespace.len() <= 63
        && namespace.starts_with(label)
        && namespace.ends_with(label)
        && namespace.chars().all(|c| label(c) || c == '-');
    let (field, value) = if context.trim().is_empty() {
        ("context", context)
    } else if !valid {
        ("namespace", namespace)
    } else {
        return Ok(());
    };
    let body = serde_json::json!({ "field": field, "value": value });
    Err(format!("invalid_target:{body}"))
}

/// #415: the image registry from the card or the saved file. It becomes part of an image
/// reference here and of YAML in `render.sh`, so only `host[:port][/path]` passes. `None`: no
/// registry. One trailing `/` is dropped, as `render.sh` does. A host has a dot or a port, or is
/// `localhost`: a single other word is read by the runtime as a Docker Hub name. IPv6 addresses are
/// not supported.
pub fn image_registry(value: Option<&str>) -> Result<Option<&str>, String> {
    let Some(typed) = value.filter(|typed| !typed.is_empty()) else {
        return Ok(None);
    };
    let registry = typed.strip_suffix('/').unwrap_or(typed);
    // Letters and digits at both ends, only those and `marks` between.
    let part = |part: &str, marks: &str| {
        let end = |c: char| c.is_ascii_alphanumeric();
        part.starts_with(end)
            && part.ends_with(end)
            && part.chars().all(|c| end(c) || marks.contains(c))
    };
    let mut parts = registry.split('/');
    let host = parts.next().unwrap_or_default();
    let (host, port) = match host.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host, None),
    };
    let number = |port: &str| {
        !port.starts_with('0')
            && port.chars().all(|c| c.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    };
    // As the image reference grammar has it: between letters and digits one `.`, `_`, `__` or
    // any number of dashes.
    let separated = |path: &str| {
        path.split(|c: char| c.is_ascii_alphanumeric())
            .all(|mark| matches!(mark, "." | "_" | "__") || mark.bytes().all(|b| b == b'-'))
    };
    let valid = registry.len() <= 200
        && (host.contains('.') || port.is_some() || host == "localhost")
        && host.split('.').all(|label| part(label, "-"))
        && port.is_none_or(number)
        && parts.all(|path| {
            part(path, "._-") && separated(path) && !path.contains(|c: char| c.is_ascii_uppercase())
        });
    if valid {
        return Ok(Some(registry));
    }
    let body = serde_json::json!({ "field": "image_registry", "value": typed });
    Err(format!("invalid_target:{body}"))
}

// IPC 타입은 프로젝트 규약대로 snake_case를 유지한다(`src/types/ipc.ts` 상단 주석).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(specta::Type))]
pub enum BridgeState {
    /// base 매니페스트의 `host.lima.internal`을 그대로 쓴다. colima 전용 —
    /// 2026-07-20 CoreDNS 실측(→192.168.5.2)으로 확인된 값이다(D10).
    KeepBase,
    /// 클러스터 **내부에서** 실제로 도달을 확인한 주소만 여기 들어온다.
    Verified { host: String },
    /// 후보는 뽑았지만 검증에 실패했거나 아직 검증하지 않았다. 이 상태로는 배포하지 않는다 —
    /// 추측 주소를 실으면 파드가 조용히 죽는다(D22–D25).
    ///
    /// `reason_code`는 프런트가 i18n 테이블로 매핑하는 안정 코드다(D31) — 언어별 문장은
    /// 여기서 만들지 않는다. IP·개수 등 가변 값은 `detail`에 언어중립으로 담는다.
    /// 알려진 코드: `not_probed`(아직 탐지 전), `detect_failed`(탐지 자체가 오류), `no_interface_candidates`
    /// (노드 서브넷과 겹치는 호스트 인터페이스 없음), #413: `unreachable_from_cluster`(파드의 접속
    /// 시험이 돌았고 연결에 실패), `other_answered`(후보 주소에서 다른 것이 응답), `namespace_missing`/
    /// `namespace_terminating`/`namespace_create_failed`/`namespace_create_unknown`, `probe_forbidden`/
    /// `probe_denied`/`probe_image_pull`/`probe_not_run`(시험이 돌지 않아 모름), `probe_timeout`(제한
    /// 시간 안에 끝나지 않아 알 수 없음 — detail은 `kubectl_timeout:{json}`).
    Unverified {
        candidates: Vec<String>,
        reason_code: String,
        detail: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(test, derive(specta::Type))]
pub enum IntegrationLevel {
    AgentOnly,
    FullStack,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(test, derive(specta::Type))]
pub struct DeployTarget {
    pub context: String,
    pub namespace: String,
    /// None이면 대상 클러스터의 기본 StorageClass를 따른다(colima=local-path,
    /// narwhal=nfs-csi 모두 default 지정됨 — 2026-07-26 실측).
    pub storage_class: Option<String>,
    /// 사내 레지스트리/미러. docker.io 이미지만 여기로 재지정된다.
    pub image_registry: Option<String>,
    pub bridge: BridgeState,
    /// None=미지정 → 파생 기본값. 기존 deploy-target.json(필드 없음)은 None으로 역직렬화된다.
    #[serde(default)]
    pub integration_level: Option<IntegrationLevel>,
}

impl DeployTarget {
    pub fn for_context(context: &str) -> Self {
        if context == colima_context() {
            Self {
                context: context.to_string(),
                namespace: "default".into(),
                storage_class: None,
                image_registry: None,
                bridge: BridgeState::KeepBase,
                integration_level: None,
            }
        } else {
            Self {
                context: context.to_string(),
                namespace: DEFAULT_EXTERNAL_NAMESPACE.into(),
                storage_class: None,
                image_registry: None,
                bridge: BridgeState::Unverified {
                    candidates: Vec::new(),
                    reason_code: "not_probed".into(),
                    detail: None,
                },
                integration_level: None,
            }
        }
    }

    pub fn is_colima(&self) -> bool {
        context_is_colima(&self.context)
    }

    /// D30: 자체 k3s가 스택의 정식 거처, 외부 기본은 에이전트 온리.
    pub fn effective_integration_level(&self) -> IntegrationLevel {
        match self.integration_level {
            Some(level) => level,
            None => {
                if self.is_colima() {
                    IntegrationLevel::FullStack
                } else {
                    IntegrationLevel::AgentOnly
                }
            }
        }
    }

    pub fn full_stack_gate(&self) -> Result<(), String> {
        if !self.is_colima() && self.effective_integration_level() == IntegrationLevel::AgentOnly {
            Err(
                "External clusters default to agent-only integration (D30) — select L2 full-stack \
                 explicitly on the deploy target card and save before provisioning the full stack"
                    .into(),
            )
        } else {
            Ok(())
        }
    }

    /// `render.sh`에 넘길 인자. 브리지가 미검증이면 인자를 만들지 않고 거부한다 —
    /// 렌더 단계에서 막아야 추측값이 클러스터까지 가지 않는다.
    pub fn render_args(&self) -> Result<Vec<String>, String> {
        check_target(&self.context, &self.namespace)?;
        let mut args = vec!["--namespace".to_string(), self.namespace.clone()];

        match &self.bridge {
            BridgeState::KeepBase if self.is_colima() => args.push("--keep-bridge".into()),
            BridgeState::KeepBase => {
                return Err("Deploy refused: base bridge is managed-profile-only (D43)".into())
            }
            BridgeState::Verified { host } => {
                args.push("--bridge-host".into());
                args.push(host.clone());
            }
            // The card shows the stored detail; the screen translates the code (D31).
            BridgeState::Unverified {
                candidates,
                reason_code,
                ..
            } => {
                let body = serde_json::json!({
                    "message": "Deploy refused: host bridge address is not verified",
                    "reason_code": reason_code,
                    "candidates": candidates,
                });
                return Err(format!("bridge_unverified:{body}"));
            }
        }

        if let Some(sc) = &self.storage_class {
            args.push("--storage-class".into());
            args.push(sc.clone());
        }
        if let Some(reg) = image_registry(self.image_registry.as_deref())? {
            args.push("--image-registry".into());
            args.push(reg.to_string());
        }
        Ok(args)
    }
}

/// 활성 대상의 (context, namespace) 캐시.
///
/// 상태 조회·포트포워드·크리덴셜 조회는 AppHandle 없이 호출되는 경로가 섞여 있어,
/// 매 호출마다 설정 파일을 읽는 대신 선택 시점에 여기 반영한다. 초기값은 colima —
/// 대상을 고른 적 없는 기존 사용자의 동작이 그대로 유지된다.
static ACTIVE: std::sync::RwLock<Option<(String, String)>> = std::sync::RwLock::new(None);

/// 활성 대상의 브리지 상태 캐시. 로컬 추론 릴레이(K3s→host TCP relay)가 임의의
/// private/link-local 주소가 아니라, D10 탐지로 **실제 검증된** 주소에만 바인딩하도록
/// `active_verified_bridge_host()`가 여기서 읽는다.
static ACTIVE_BRIDGE: std::sync::RwLock<Option<BridgeState>> = std::sync::RwLock::new(None);

pub fn set_active(target: &DeployTarget) {
    if let Ok(mut guard) = ACTIVE.write() {
        *guard = Some((target.context.clone(), target.namespace.clone()));
    }
    if let Ok(mut guard) = ACTIVE_BRIDGE.write() {
        *guard = Some(target.bridge.clone());
    }
}

/// 활성 대상의 (컨텍스트, 네임스페이스). kubectl 인자로 바로 쓴다.
pub fn active_context() -> (String, String) {
    ACTIVE
        .read()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| (colima_context().to_string(), "default".to_string()))
}

/// 활성 대상의 **실측 검증된** 브리지 호스트.
///
/// `BridgeState::Verified { host }`(D26 외부 클러스터)만 값을 낸다. `KeepBase`(colima)는
/// DNS 이름(`host.lima.internal`) 기반이라 이 코드베이스에 숫자 주소가 저장된 적이 없고,
/// `Unverified`는 정의상 검증되지 않았다 — 둘 다 추측 주소를 릴레이 바인드에 실어 보내지
/// 않기 위해 `None`을 낸다(D22–D25, 로컬 추론 릴레이 바인드 가드).
pub fn active_verified_bridge_host() -> Option<String> {
    ACTIVE_BRIDGE
        .read()
        .ok()
        .and_then(|g| g.clone())
        .and_then(|bridge| match bridge {
            BridgeState::Verified { host } => Some(host),
            BridgeState::KeepBase | BridgeState::Unverified { .. } => None,
        })
}

/// `ACTIVE`/`ACTIVE_BRIDGE`는 프로세스 전역이라, 이걸 건드리는 테스트는 러스트 기본
/// 병렬 테스트 실행 하에서 **다른 모듈의** 그런 테스트와도 레이스한다(`commands::
/// local_inference_bridge::tests`가 `active_verified_bridge_host()`로 이 상태를 읽는다).
/// 이 락을 잡고 있는 동안만 `set_active`를 호출·검증·원복하도록 크레이트 전역에서
/// 공유해 상호 배제한다.
#[cfg(test)]
pub(crate) static ACTIVE_TARGET_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 저장된 대상을 고른 적 없는 상태로 되돌린다. `ACTIVE_TARGET_TEST_LOCK`을 잡고 쓴다.
#[cfg(test)]
pub(crate) fn clear_active() {
    *ACTIVE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 임의 컨텍스트의 MLOps 스택 네임스페이스.
///
/// 화면의 kubeconfig 선택기(드롭다운)가 축인 호출부를 위한 것이다 — `active_context()`는
/// **저장된** 대상을 돌려주므로, 사용자가 드롭다운에서 다른 클러스터를 고른 상태에서
/// 그것을 쓰면 엉뚱한 클러스터의 네임스페이스가 섞인다(D33이 `install_kagent`에서 겪은
/// 것과 같은 축 혼동).
///
/// 저장된 대상과 컨텍스트가 같으면 그쪽 네임스페이스를 쓴다 — 사용자가 커스텀
/// 네임스페이스를 설정했을 수 있고, 그 경우 기본값으로 되돌리면 안 된다.
pub fn namespace_for_context(context: &str) -> String {
    let (active_ctx, active_ns) = active_context();
    if active_ctx == context {
        active_ns
    } else {
        DeployTarget::for_context(context).namespace
    }
}

/// 호스트의 IPv4 인터페이스 하나.
#[derive(Debug, Clone, PartialEq)]
pub struct HostIface {
    pub name: String,
    pub addr: Ipv4Addr,
    pub mask: Ipv4Addr,
}

/// `ifconfig -a` 출력에서 IPv4 인터페이스를 뽑는다.
///
/// 순수 함수로 둔 이유: 이 파싱이 D10 브리지 후보의 유일한 근거라 픽스처로 검증할 수 있어야
/// 한다. `route -n get <nodeIP>`는 쓰지 않는다 — 실측 2026-07-26, host-only 인터페이스가
/// 내려가 있을 때 기본 경로로 조용히 폴백해 **LAN 공유기 주소(192.168.75.1)를 호스트 주소로
/// 반환했다**. 게이트웨이는 호스트 자신이 아니다.
pub fn parse_ifconfig(text: &str) -> Vec<HostIface> {
    let mut out = Vec::new();
    let mut current = String::new();

    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            if let Some((name, _)) = line.split_once(':') {
                current = name.to_string();
            }
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() != Some(&"inet") {
            continue;
        }
        let (Some(addr), Some(mask)) = (fields.get(1), netmask_field(&fields)) else {
            continue;
        };
        let (Ok(addr), Some(mask)) = (addr.parse::<Ipv4Addr>(), parse_mask(mask)) else {
            continue;
        };
        out.push(HostIface {
            name: current.clone(),
            addr,
            mask,
        });
    }
    out
}

fn netmask_field<'a>(fields: &[&'a str]) -> Option<&'a str> {
    let idx = fields.iter().position(|f| *f == "netmask")?;
    fields.get(idx + 1).copied()
}

/// macOS는 넷마스크를 `0xffffff00` 형태로 낸다. 점표기도 받아둔다.
fn parse_mask(raw: &str) -> Option<Ipv4Addr> {
    if let Some(hex) = raw.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok().map(Ipv4Addr::from);
    }
    raw.parse::<Ipv4Addr>().ok()
}

fn same_subnet(iface: &HostIface, node: Ipv4Addr) -> bool {
    let mask = u32::from(iface.mask);
    (u32::from(iface.addr) & mask) == (u32::from(node) & mask)
}

/// 클러스터 노드 IP와 같은 서브넷에 있는 **호스트 인터페이스의 자기 주소**를 후보로 낸다.
/// 루프백은 제외한다 — 클러스터에서 도달할 수 없다.
///
/// 후보가 비어 있으면 그게 정답이다: 호스트와 노드를 잇는 인터페이스가 없다는 뜻이므로
/// 폴백으로 아무 주소나 만들어내지 않는다.
pub fn bridge_candidates(ifaces: &[HostIface], node_ips: &[Ipv4Addr]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for iface in ifaces {
        if iface.addr.is_loopback() {
            continue;
        }
        if node_ips.iter().any(|node| same_subnet(iface, *node)) {
            let candidate = iface.addr.to_string();
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-07-26 이 개발기에서 narwhal 클러스터가 떠 있을 때의 실제 `ifconfig -a` 발췌.
    const IFCONFIG_CLUSTER_UP: &str = "\
lo0: flags=8049<UP,LOOPBACK>
\tinet 127.0.0.1 netmask 0xff000000
en0: flags=8863<UP,BROADCAST>
\tinet 192.168.75.57 netmask 0xffffff00 broadcast 192.168.75.255
bridge102: flags=8863<UP,BROADCAST>
\tinet 192.168.56.1 netmask 0xffffff00 broadcast 192.168.56.255
";

    /// 같은 개발기에서 클러스터가 내려가 있을 때 — host-only 인터페이스 자체가 없다.
    const IFCONFIG_CLUSTER_DOWN: &str = "\
lo0: flags=8049<UP,LOOPBACK>
\tinet 127.0.0.1 netmask 0xff000000
en0: flags=8863<UP,BROADCAST>
\tinet 192.168.75.57 netmask 0xffffff00 broadcast 192.168.75.255
";

    fn narwhal_nodes() -> Vec<Ipv4Addr> {
        // 실측: masters .10-.12, workers .21-.23
        vec![
            "192.168.56.10".parse().unwrap(),
            "192.168.56.21".parse().unwrap(),
        ]
    }

    #[test]
    fn saved_default_profile_is_external_and_never_promoted_or_rewritten() {
        let json = r#"{"context":"colima","namespace":"default","storage_class":null,
            "image_registry":null,"bridge":{"kind":"keep_base"}}"#;
        let target: DeployTarget = serde_json::from_str(json).unwrap();
        assert_eq!(target.context, "colima");
        assert_eq!(target.namespace, "default"); // persisted explicit choice is not migrated
        assert!(!target.is_colima());
        assert_eq!(
            target.effective_integration_level(),
            IntegrationLevel::AgentOnly
        );
        assert!(target.full_stack_gate().is_err());
        assert!(target.render_args().is_err()); // legacy KeepBase cannot bypass bridge isolation
        let external = DeployTarget::for_context(&target.context);
        assert_eq!(external.namespace, DEFAULT_EXTERNAL_NAMESPACE);
        assert_eq!(
            external.effective_integration_level(),
            IntegrationLevel::AgentOnly
        );
    }

    #[test]
    fn parses_macos_hex_netmask() {
        let ifaces = parse_ifconfig(IFCONFIG_CLUSTER_UP);
        let bridge = ifaces
            .iter()
            .find(|i| i.name == "bridge102")
            .expect("bridge102");
        assert_eq!(bridge.addr, "192.168.56.1".parse::<Ipv4Addr>().unwrap());
        assert_eq!(bridge.mask, "255.255.255.0".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn finds_host_address_on_node_subnet() {
        let ifaces = parse_ifconfig(IFCONFIG_CLUSTER_UP);
        assert_eq!(
            bridge_candidates(&ifaces, &narwhal_nodes()),
            vec!["192.168.56.1".to_string()],
            "must pick the host interface address on the same subnet as the node"
        );
    }

    /// 이 테스트가 회귀 방지의 핵심이다. 인터페이스가 없으면 후보도 없어야 한다 —
    /// `route -n get`을 쓰던 초안은 여기서 LAN 공유기 주소를 뱉었고, 그 값이 그대로
    /// ExternalName에 실릴 뻔했다.
    #[test]
    fn no_candidate_when_no_interface_on_node_subnet() {
        let ifaces = parse_ifconfig(IFCONFIG_CLUSTER_DOWN);
        assert!(
            bridge_candidates(&ifaces, &narwhal_nodes()).is_empty(),
            "must not invent a candidate when there is no connecting interface"
        );
    }

    #[test]
    fn loopback_is_never_a_candidate() {
        let ifaces = parse_ifconfig(IFCONFIG_CLUSTER_UP);
        let nodes = vec!["127.0.0.5".parse().unwrap()];
        assert!(bridge_candidates(&ifaces, &nodes).is_empty());
    }

    #[test]
    fn colima_target_keeps_base_d10_bridge_pending_profile_verification() {
        let t = DeployTarget::for_context(colima_context());
        assert_eq!(t.namespace, "default");
        assert_eq!(t.bridge, BridgeState::KeepBase);
        assert_eq!(
            t.render_args().unwrap(),
            vec!["--namespace", "default", "--keep-bridge"]
        );
    }

    #[test]
    fn external_target_defaults_to_own_namespace_and_refuses_render() {
        let t = DeployTarget::for_context("narwhal");
        assert_eq!(t.namespace, DEFAULT_EXTERNAL_NAMESPACE);
        let err = t
            .render_args()
            .expect_err("an unverified bridge must refuse render");
        assert!(
            err.contains("not verified") && err.contains("not_probed"),
            "reason code must surface: {err}"
        );
    }

    /// 진단이 조회할 네임스페이스는 화면 드롭다운의 컨텍스트에서 나와야 한다.
    /// "default" 고정이었을 때는 외부 클러스터의 스택 파드를 한 건도 못 보고
    /// "0 pod(s)"를 정상처럼 보고했다(D26/D30 L2).
    #[test]
    fn namespace_for_context_follows_the_requested_context() {
        // 전역 ACTIVE/ACTIVE_BRIDGE를 건드리는 테스트라 크레이트 전역 락으로 다른 모듈의
        // 같은 계열 테스트(`commands::local_inference_bridge::tests`)와 상호 배제한다.
        let _guard = ACTIVE_TARGET_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 저장된 대상과 무관한 컨텍스트는 그 컨텍스트의 기본 네임스페이스를 쓴다.
        assert_eq!(namespace_for_context(colima_context()), "default");
        assert_eq!(
            namespace_for_context("some-external"),
            DEFAULT_EXTERNAL_NAMESPACE
        );

        // 저장된 대상과 컨텍스트가 같으면 저장된 네임스페이스를 존중한다 —
        // 사용자가 커스텀 네임스페이스를 골랐을 수 있다.
        let mut custom = DeployTarget::for_context("some-external");
        custom.namespace = "team-ml".into();
        set_active(&custom);
        assert_eq!(namespace_for_context("some-external"), "team-ml");
        // 다른 컨텍스트에는 그 값이 새지 않아야 한다.
        assert_eq!(
            namespace_for_context("other-cluster"),
            DEFAULT_EXTERNAL_NAMESPACE
        );

        // 전역 상태를 원복해 다른 테스트에 영향을 주지 않는다.
        set_active(&DeployTarget::for_context(colima_context()));
    }

    #[test]
    fn verified_bridge_renders_with_host() {
        let mut t = DeployTarget::for_context("narwhal");
        t.bridge = BridgeState::Verified {
            host: "192.168.56.1".into(),
        };
        t.storage_class = Some("nfs-csi".into());
        let args = t.render_args().unwrap();
        assert_eq!(
            args,
            vec![
                "--namespace",
                "kubemetal",
                "--bridge-host",
                "192.168.56.1",
                "--storage-class",
                "nfs-csi"
            ]
        );
    }

    #[test]
    fn full_stack_gate_passes_for_colima_default() {
        let t = DeployTarget::for_context(colima_context());
        assert_eq!(t.effective_integration_level(), IntegrationLevel::FullStack);
        assert!(t.full_stack_gate().is_ok());
    }

    #[test]
    fn full_stack_gate_rejects_external_none() {
        let t = DeployTarget::for_context("narwhal");
        assert_eq!(t.effective_integration_level(), IntegrationLevel::AgentOnly);
        let err = t
            .full_stack_gate()
            .expect_err("external + None must be blocked");
        assert!(err.contains("D30"), "D30 message must be included: {err}");
    }

    #[test]
    fn full_stack_gate_passes_external_full_stack() {
        let mut t = DeployTarget::for_context("narwhal");
        t.integration_level = Some(IntegrationLevel::FullStack);
        assert_eq!(t.effective_integration_level(), IntegrationLevel::FullStack);
        assert!(t.full_stack_gate().is_ok());
    }

    #[test]
    fn deserializes_legacy_json_without_integration_level_to_none() {
        let json = r#"{
            "context": "narwhal",
            "namespace": "kubemetal",
            "storage_class": null,
            "image_registry": null,
            "bridge": {
                "kind": "unverified",
                "candidates": [],
                "reason_code": "not_probed",
                "detail": null
            }
        }"#;
        let t: DeployTarget = serde_json::from_str(json).expect("deserialization should succeed");
        assert_eq!(t.integration_level, None);
        assert_eq!(t.effective_integration_level(), IntegrationLevel::AgentOnly);
    }

    /// #415: the value becomes part of an image reference and of YAML.
    #[test]
    fn only_a_registry_is_taken_as_one() {
        for (typed, registry) in [
            ("mirror.local", "mirror.local"),
            ("registry:5000", "registry:5000"),
            ("localhost", "localhost"),
            ("localhost/proxy", "localhost/proxy"),
            (
                "mirror.local:80/a__b/c--d/e.f_g",
                "mirror.local:80/a__b/c--d/e.f_g",
            ),
            (
                "harbor.local:5000/proxy/docker-hub_1",
                "harbor.local:5000/proxy/docker-hub_1",
            ),
            ("10.0.0.5/", "10.0.0.5"),
            ("Harbor.Example.com/a", "Harbor.Example.com/a"),
        ] {
            assert_eq!(image_registry(Some(typed)), Ok(Some(registry)), "{typed}");
        }
        assert_eq!(image_registry(None), Ok(None));
        assert_eq!(image_registry(Some("")), Ok(None));
        for typed in [
            " ",
            "/",
            "https://mirror.local",
            "mirror.local//",
            "mirror.local//a",
            "mirror.local:port",
            "mirror.local:70000",
            "mirror.local:+50",
            "mirror.local:",
            "-mirror.local",
            "mirror.local/Upper",
            "mirror.local/a b",
            "mirror.local ",
            "mirror.local\n  - name: x",
            "mirror.local/a:1",
            "mirror.local/a@sha256",
            "mirror_local",
            "mirror.local/..",
            "mirror..local",
            "mirror.local/a..b",
            "mirror.local/a.-b",
            "mirror.local/a___b",
            "mirror.a.-b",
            "mirror.local:00080",
            "[::1]:5000",
            "mirror.local:0",
            "mirror.-a",
            // One word is read as a Docker Hub name, not as a host.
            "mirror",
            "mirror/proxy",
            &"a".repeat(201),
        ] {
            let why = image_registry(Some(typed)).expect_err(typed);
            let body = why.strip_prefix("invalid_target:").expect(&why);
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["field"], "image_registry", "{typed}");
            let mut target = DeployTarget::for_context(colima_context());
            target.image_registry = Some(typed.into());
            assert_eq!(target.render_args(), Err(why), "{typed}");
        }
        let mut target = DeployTarget::for_context(colima_context());
        target.image_registry = Some("mirror.local/".into());
        assert_eq!(
            target.render_args().unwrap().last().unwrap(),
            "mirror.local"
        );
        // Saved without the field at all.
        let saved: DeployTarget = serde_json::from_str(
            r#"{"context":"ext","namespace":"kubemetal","bridge":{"kind":"keep_base"}}"#,
        )
        .unwrap();
        assert_eq!((saved.image_registry, saved.storage_class), (None, None));
    }

    /// #403: a refusal is built from the stored detail; a cut run's code is not prose.
    #[test]
    fn a_stored_timeout_code_is_not_put_into_the_refusal() {
        let cut = "kubectl_timeout:{\"op\":\"probe\"}";
        let mut target = DeployTarget::for_context("ext");
        target.bridge = BridgeState::Unverified {
            candidates: vec!["10.0.0.1".into()],
            reason_code: "probe_timeout".into(),
            detail: Some(cut.into()),
        };
        let why = target.render_args().unwrap_err();
        assert!(!why.contains("kubectl_timeout"), "{why}");
        assert!(
            why.contains("probe_timeout") && why.contains("10.0.0.1"),
            "{why}"
        );
    }

    /// #413: the refusal reaches the screen, so it carries the reason as a code to translate
    /// (D31), not inside a sentence.
    #[test]
    fn an_unverified_bridge_refusal_is_a_code_to_translate() {
        let why = DeployTarget::for_context("ext").render_args().unwrap_err();
        let body = why.strip_prefix("bridge_unverified:").expect(&why);
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["reason_code"], "not_probed");
    }
}
