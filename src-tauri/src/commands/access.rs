use serde::Serialize;
use std::future::Future;
use tauri::State;

pub(crate) mod secret;

use crate::commands::mlx::MlxState;
use crate::commands::port_forward::status::{get_forwards, ForwardStatus};
use crate::commands::port_forward::PortForwardState;
use crate::services::ports;
use crate::services::process::external_command;
use secret::SecretError;

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct CredentialItem {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ServiceAccess {
    pub service: String,
    pub url: String,
    pub health: String, // "ok" | "unreachable" | "other_target" | "unknown_target"
    pub credential_hint: Option<String>,
    pub credentials: Vec<CredentialItem>,
}

/// `curl -w %{http_code}`로 헬스를 판정한다 — **HTTP 200일 때만** ok다.
/// 예전에는 "연결만 되면 ok"였는데, 그러면 포워드가 죽은 뒤 그 포트를 선점한 무관한
/// 프로세스의 404가 정상으로 보고된다. `check_serving_health`가 같은 이유로 이미 200을
/// 요구하고 있었고, 그 기준을 나머지 서비스에도 맞춘다(D22).
async fn check_health(url: &str) -> String {
    let mut cmd = match external_command("curl") {
        Ok(c) => c,
        Err(_) => return "unreachable".into(),
    };
    let output = cmd
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-m",
            "2",
            "-w",
            "%{http_code}",
            url,
        ])
        .output()
        .await;
    let code = match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout).to_string(),
        Err(_) => return "unreachable".into(),
    };
    // 200만 ok로 친다. "무엇이든 HTTP로 답하면 ok"였을 때는 포워드가 죽고 그 포트를
    // 선점한 남의 프로세스가 404를 돌려줘도 정상으로 보고했다 — 실측 2026-08-06:
    // Docker 컨테이너 `narwhal-airgap-registry`가 5001을 잡고 있고 MLflow 경로에
    // 404를 답한다. 포트가 아니라 서비스가 살아 있는지를 봐야 한다(D22).
    // 정상 상태의 세 서비스는 모두 200을 반환함을 실측 확인했다.
    if code == "200" {
        "ok".into()
    } else {
        "unreachable".into()
    }
}

/// 모델 서빙 전용 헬스: 8080은 무관한 로컬 프로세스가 선점할 수 있어(실측: Tomcat 404)
/// "TCP 응답 = ok" 판정이 오탐을 낸다. OpenAI 호환 `/v1/models`가 HTTP 200일 때만 ok.
///
/// `mlx.rs`의 슬립 해제 후 재확인도 같은 기준으로 같은 엔드포인트를
/// 두드려야 해서 재사용한다 — 별도 사본을 두면 판정 기준이 갈라질 때 한쪽만 고쳐지는
/// 사고가 난다(AGENTS.md "같은 사실 두 곳 금지"; 2026-09-23 리뷰로 통합).
pub(crate) async fn check_serving_health(base_url: &str) -> String {
    probe_serving_health(base_url)
        .await
        .unwrap_or_else(|_| "unreachable".into())
}

/// `check_serving_health`와 같은 판정이지만, curl 자체를 실행하지 못한 경우는 `Err`로
/// 구분한다 — 서빙 워치독(D62)이 이를 서버 실패로 세지 않기 위함(D22).
pub(crate) async fn probe_serving_health(base_url: &str) -> Result<String, String> {
    let mut cmd =
        external_command("curl").map_err(|e| format!("curl executable not found: {e}"))?;
    let url = format!("{base_url}/models");
    let output = cmd
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-m",
            "2",
            "-w",
            "%{http_code}",
            &url,
        ])
        .output()
        .await;
    match output {
        Ok(out) if String::from_utf8_lossy(&out.stdout) == "200" => Ok("ok".into()),
        Ok(_) => Ok("unreachable".into()),
        Err(e) => Err(format!("curl execution failed: {e}")),
    }
}

/// #387: what is shown for a forwarded service. `answers` is whether its port gave a healthy
/// response; without a forward to the saved target behind it that proves nothing, and the
/// saved target's credentials are not shown beside it.
fn forwarded(
    name: &str,
    forward: Option<&ForwardStatus>,
    answers: bool,
    hint: Option<String>,
    credentials: Vec<CredentialItem>,
) -> ServiceAccess {
    let saved = forward.is_some_and(|f| f.state == "saved");
    let health = match forward.map(|f| f.state.as_str()) {
        Some("saved") if answers => "ok",
        Some("saved") => "unreachable",
        Some("other_target") => "other_target",
        Some(_) => "unknown_target",
        None if answers => "unknown_target",
        None => "unreachable",
    };
    ServiceAccess {
        service: name.into(),
        url: forward.map(|f| local(f.port)).unwrap_or_default(),
        health: health.into(),
        credential_hint: hint.filter(|_| saved),
        credentials: if saved { credentials } else { Vec::new() },
    }
}

fn local(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

#[tauri::command]
pub async fn get_service_access(
    app: tauri::AppHandle,
    state: State<'_, MlxState>,
    forwards: State<'_, PortForwardState>,
) -> Result<Vec<ServiceAccess>, String> {
    // The forwards and the credentials are judged against one reading of the saved target.
    let target = crate::commands::deploy_target::load_deploy_target(&app)?;
    let forwards = get_forwards(app, forwards).await?;
    // Model Serving 포트는 고정값이 아니라 실제 기동된 서빙 프로세스의 포트를 따른다
    // (사용자가 서빙 시작 시 임의의 빈 포트를 지정할 수 있으므로).
    let serving_port = {
        let guard = state.serving.lock().map_err(|e| e.to_string())?;
        guard.as_ref().map(|s| s.port)
    };
    let secret = secret::read(target.context, target.namespace);
    Ok(service_access(&forwards, serving_port, secret).await)
}

/// The health checks and the Secret read run side by side. `secret` is awaited only when the
/// S3 forward leads to the saved target: otherwise its values are not shown (#387), so an
/// unreachable cluster is not waited for (#400).
async fn service_access(
    forwards: &[ForwardStatus],
    serving_port: Option<u16>,
    secret: impl Future<Output = Result<Vec<CredentialItem>, SecretError>>,
) -> Vec<ServiceAccess> {
    let find = |key: &str| forwards.iter().find(|f| f.service == key);
    // 포워드가 있으면 그것이 실제로 잡은 포트를, 없으면 D1 우선 포트를 확인한다.
    let probed = |key: &str| {
        find(key)
            .map(|f| local(f.port))
            .unwrap_or_else(|| ports::local_url(key))
    };
    let mlflow_url = probed("mlflow");
    let s3_url = probed("seaweedfs-s3");
    let filer_url = probed("seaweedfs-filer");
    let s3_saved = find("seaweedfs-s3").is_some_and(|f| f.state == "saved");

    let serving = async {
        match serving_port {
            Some(port) => {
                let base_url = format!("http://127.0.0.1:{port}/v1");
                let health = check_serving_health(&base_url).await;
                (
                    base_url,
                    health,
                    Some("OpenAI-compatible API — no API key required.".to_string()),
                )
            }
            None => (
                String::new(),
                "unreachable".to_string(),
                Some("Serving is not running — start serving from the MLX Studio tab.".to_string()),
            ),
        }
    };
    let s3_secret = async {
        if !s3_saved {
            return (Vec::new(), None);
        }
        match secret.await {
            Ok(credentials) => (credentials, None),
            Err(e) => (Vec::new(), Some(String::from(e))),
        }
    };

    let (mlflow_health, s3_health, filer_health, (s3_credentials, s3_hint), serving) = tokio::join!(
        check_health(&mlflow_url),
        check_health(&s3_url),
        check_health(&filer_url),
        s3_secret,
        serving,
    );
    let (serving_url, serving_health, serving_hint) = serving;

    let open = Some("No authentication required.".to_string());
    vec![
        forwarded(
            "MLflow",
            find("mlflow"),
            mlflow_health == "ok",
            open.clone(),
            Vec::new(),
        ),
        forwarded(
            "SeaweedFS S3 API",
            find("seaweedfs-s3"),
            s3_health == "ok",
            s3_hint,
            s3_credentials,
        ),
        forwarded(
            "SeaweedFS Filer UI",
            find("seaweedfs-filer"),
            filer_health == "ok",
            open,
            Vec::new(),
        ),
        ServiceAccess {
            service: "Model Serving".into(),
            url: serving_url,
            health: serving_health,
            credential_hint: serving_hint,
            credentials: Vec::new(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::port_forward::target::tests::{reading, Stub};
    use crate::test_wait::HANG_LIMIT;

    #[test]
    fn only_a_forward_to_the_saved_target_is_ok_and_carries_its_credentials() {
        let creds = || {
            vec![CredentialItem {
                key: "access-key-id".into(),
                value: "v".into(),
            }]
        };
        let forward = |state: &str| ForwardStatus {
            service: "seaweedfs-s3".into(),
            state: state.into(),
            port: 8334,
            target: None,
            tracked: false,
            to: None,
        };
        let shown = |state: Option<&str>, answers| {
            let forward = state.map(forward);
            let got = forwarded("S3", forward.as_ref(), answers, Some("h".into()), creds());
            let paired = !got.credentials.is_empty() && got.credential_hint.is_some();
            let none = got.credentials.is_empty() && got.credential_hint.is_none();
            assert!(paired || none);
            (got.health, got.url, paired)
        };
        let url = "http://127.0.0.1:8334".to_string();
        let expect = |health: &str, url: &str, paired| (health.to_string(), url.into(), paired);

        assert_eq!(shown(Some("saved"), true), expect("ok", &url, true));
        assert_eq!(
            shown(Some("saved"), false),
            expect("unreachable", &url, true)
        );
        assert_eq!(
            shown(Some("other_target"), true),
            expect("other_target", &url, false)
        );
        assert_eq!(
            shown(Some("unknown"), true),
            expect("unknown_target", &url, false)
        );
        // Something answers on the default port and no forward is known to be it.
        assert_eq!(shown(None, true), expect("unknown_target", "", false));
        assert_eq!(shown(None, false), expect("unreachable", "", false));
    }

    async fn access(
        state: &str,
        secret: impl Future<Output = Result<Vec<CredentialItem>, SecretError>>,
    ) -> Vec<ServiceAccess> {
        let stubs: Vec<_> = (0..3).map(|_| Stub::start()).collect();
        let forwards: Vec<_> = ["mlflow", "seaweedfs-s3", "seaweedfs-filer"]
            .iter()
            .zip(&stubs)
            .map(|(service, stub)| (*service, state, stub.port))
            .collect();
        let reading = reading(&forwards);
        let work = service_access(&reading.forwards, None, secret);
        tokio::time::timeout(HANG_LIMIT, work)
            .await
            .expect("service access never returned")
    }

    /// #400: a Secret read that hangs ends at its limit and the health results still arrive.
    #[tokio::test]
    async fn health_is_reported_when_the_secret_cannot_be_read() {
        let kubectl = secret::tests::Kubectl::new("exec sleep 300");
        let secret = kubectl.read(std::time::Duration::from_millis(200));
        let got = access("saved", secret).await;
        let health: Vec<_> = got.iter().take(3).map(|s| s.health.as_str()).collect();
        assert_eq!(health, ["ok", "ok", "ok"]);
        assert!(got[1].credentials.is_empty());
        let hint = got[1].credential_hint.as_deref().unwrap();
        assert!(hint.starts_with("secret_unread:"), "{hint}");
        assert!(hint.contains(r#""code":"timeout""#), "{hint}");
        assert!(hint.contains(r#""backup":false"#), "{hint}");
    }

    /// Nothing of the Secret is shown beside another target's forward, so it is not read.
    #[tokio::test]
    async fn the_secret_is_not_read_without_a_forward_to_the_saved_target() {
        for state in ["other_target", "unknown"] {
            let got = access(state, async { panic!("the Secret was read") }).await;
            assert!(got[1].credential_hint.is_none());
        }
    }

    /// SeaweedFS S3 플레이스홀더 자격증명은 **네 곳**에 같은 값으로 존재한다:
    /// 매니페스트(`seaweedfs-s3-credentials.yaml`), Rust 폴백(`port_forward::target::s3_remote`),
    /// 그리고 파이썬 두 곳(`ingest_host.py`·`rag_host.py`의 env 기본값).
    ///
    /// 파생시킬 수가 없다 — 파이썬은 앱 없이 단독 실행될 수 있어야 하고, 매니페스트는
    /// 클러스터가 읽는다. 그래서 CLAUDE.md 규칙대로 "어긋나면 실패하는 테스트"를 둔다.
    /// D21(2026-07-24)이 기록한 desync가 바로 이 계열이고, `render.sh`의 출력 헤더도
    /// 이 값들이 서로 같아야 한다고 명시한다.
    #[test]
    fn s3_placeholder_credentials_match_across_all_four_sources() {
        const MANIFEST: &str = include_str!("../../../scripts/k8s/seaweedfs-s3-credentials.yaml");
        const INGEST: &str = include_str!("../../../scripts/data/ingest_host.py");
        const RAG: &str = include_str!("../../../scripts/rag/rag_host.py");

        // Rust 폴백이 기준값이다(`port_forward::target::s3_remote`와 같은 리터럴).
        let (access, secret) = ("kubemetal", "kubemetal-local");

        assert!(
            MANIFEST.contains(&format!("access-key-id: {access}"))
                && MANIFEST.contains(&format!("secret-access-key: {secret}")),
            "seaweedfs-s3-credentials.yaml drifted from the Rust fallback"
        );
        for (name, src) in [("ingest_host.py", INGEST), ("rag_host.py", RAG)] {
            assert!(
                src.contains(&format!("\"KUBEMETAL_S3_ACCESS_KEY\", \"{access}\""))
                    && src.contains(&format!("\"KUBEMETAL_S3_SECRET_KEY\", \"{secret}\"")),
                "{name} drifted from the Rust fallback"
            );
        }
    }
}
