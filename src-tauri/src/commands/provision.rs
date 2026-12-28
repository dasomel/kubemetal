use std::time::Duration;
use tauri::Manager;

use crate::commands::deploy_target::get_deploy_target;
use crate::services::bounded::{
    check_command, full_error, run_error, Kubectl, Op, READ_LIMIT, WRITE_LIMIT,
};
use crate::services::deploy_operation::{
    acquire_deploy_guard, ensure_confirmed_target, ConfirmedOperationTarget, DeployAction,
    DeployGuardOutcome,
};
use crate::services::process::{external_command, resolve_bundled_resource};

/// 매니페스트 목록은 여기 없다 — `scripts/k8s/kustomization.yaml`이 단일 출처이고
/// 렌더링 규칙은 `scripts/k8s/render.sh`가 소유한다. 예전에는 같은 목록이 이 파일과
/// Makefile에 각각 있어 한쪽만 바뀌면 조용히 어긋났다.
const RENDER_SCRIPT: &str = "scripts/k8s/render.sh";

#[tauri::command]
pub async fn provision_mlops_stack(
    app: tauri::AppHandle,
    expected_target: ConfirmedOperationTarget,
) -> Result<String, String> {
    let target = get_deploy_target(app.clone()).await?;
    ensure_confirmed_target(&expected_target, &target.context, &target.namespace)?;
    // 외부 클러스터의 기본 통합은 에이전트 온리다 — 풀스택 프로비저닝을 차단한다(D30).
    target.full_stack_gate()?;

    let render_args = target.render_args()?;

    let guard = match acquire_deploy_guard(
        DeployAction::ProvisionMlopsStack,
        &render_args,
        &target.context,
        &target.namespace,
        expected_target.operation_id.as_deref(),
    )? {
        DeployGuardOutcome::AlreadyCompleted(cached) => return Ok(cached),
        DeployGuardOutcome::Acquired(guard) => guard,
    };

    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let script = resolve_bundled_resource(&resource_dir, RENDER_SCRIPT);

    // 외부 클러스터는 전용 네임스페이스를 쓴다 — 없으면 만든다. 공유 클러스터의
    // default를 건드리지 않기 위한 D26 결정.
    if !target.is_colima() {
        ensure_namespace(&Kubectl::find()?, &target.context, &target.namespace).await?;
    }

    let rendered = external_command("bash")?
        .arg(&script)
        .args(&render_args)
        .output()
        .await
        .map_err(|e| format!("failed to run render.sh: {e}"))?;

    let manifests = rendered_manifests(rendered)?;

    let applied = apply_stack(
        &Kubectl::find()?,
        WRITE_LIMIT,
        &target.context,
        &target.namespace,
        &manifests,
    )
    .await?;

    let res = format!(
        "[{}] applied MLOps stack to namespace {}.\n{}",
        target.context,
        target.namespace,
        applied.trim()
    );
    guard.complete(res.clone());
    Ok(res)
}

/// `kagent.rs::install_kagent`도 같은 ns-생성 규약(Makefile `kagent-up`과 동일하게
/// `--dry-run=client -o yaml` 렌더 후 apply)을 쓰므로 `pub(crate)`로 공유한다 — 네임스페이스
/// 생성 로직을 두 곳에 따로 두지 않는다.
pub(crate) async fn ensure_namespace(
    kubectl: &Kubectl,
    context: &str,
    namespace: &str,
) -> Result<(), String> {
    ensure_namespace_within(kubectl, READ_LIMIT, WRITE_LIMIT, context, namespace).await
}

async fn ensure_namespace_within(
    kubectl: &Kubectl,
    read_limit: Duration,
    write_limit: Duration,
    context: &str,
    namespace: &str,
) -> Result<(), String> {
    let check = check_command(&["--context", context, "get", "namespace", namespace]);
    let args = [
        "--context",
        context,
        "create",
        "namespace",
        namespace,
        "--dry-run=client",
        "-o",
        "yaml",
    ];
    let manifest = kubectl.run(args, None, read_limit).await.map_err(|e| {
        run_error(
            e,
            "failed to generate namespace manifest",
            Op::Read,
            context,
            &check,
        )
    })?;

    if !manifest.status.success() {
        return Err(format!(
            "failed to generate namespace manifest: {}",
            full_error(&String::from_utf8_lossy(&manifest.stderr))
        ));
    }
    // ambient 메시 라벨은 붙이지 않는다 — Istio ambient에 편입되면 ztunnel HBONE이
    // plain-HTTP kubelet 프로브를 깬다(narwhal 실측: ambient는 ns opt-in이다).
    apply_stdin(
        kubectl,
        write_limit,
        context,
        &manifest.stdout,
        context,
        &check,
    )
    .await
    .map(|_| ())
}

async fn apply_stack(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    namespace: &str,
    manifest: &[u8],
) -> Result<String, String> {
    let target = format!("{context}/{namespace}");
    let check = check_command(&[
        "--context",
        context,
        "get",
        "deploy,svc,pvc",
        "-n",
        namespace,
    ]);
    apply_stdin(kubectl, limit, context, manifest, &target, &check).await
}

/// 렌더 결과를 파일로 떨구지 않고 stdin으로 흘린다 — 임시 파일이 남지 않고,
/// 적용된 내용이 렌더된 내용과 어긋날 여지도 없다.
async fn apply_stdin(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    manifest: &[u8],
    target: &str,
    check: &str,
) -> Result<String, String> {
    let args = [
        "--context",
        context,
        "--request-timeout=120s",
        "apply",
        "-f",
        "-",
    ];
    let output = kubectl
        .run(args, Some(manifest), limit)
        .await
        .map_err(|e| run_error(e, "failed to run kubectl apply", Op::Apply, target, check))?;

    if !output.status.success() {
        return Err(format!(
            "kubectl apply failed: {}",
            full_error(&String::from_utf8_lossy(&output.stderr))
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// What `render.sh` wrote, else why it did not.
fn rendered_manifests(rendered: std::process::Output) -> Result<Vec<u8>, String> {
    if !rendered.status.success() {
        return Err(format!(
            "manifest render failed: {}",
            full_error(&String::from_utf8_lossy(&rendered.stderr))
        ));
    }
    Ok(rendered.stdout)
}

#[cfg(test)]
mod tests {
    fn repo_root() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root")
            .to_path_buf()
    }

    fn kustomization_resources() -> Vec<String> {
        let text = std::fs::read_to_string(repo_root().join("scripts/k8s/kustomization.yaml"))
            .expect("read kustomization.yaml");
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("- ").map(str::to_string))
            .collect()
    }

    /// D13: Secret이 먼저 적용돼야 mlflow의 secretKeyRef가 기동 시점에 즉시 해석된다.
    /// kustomization.yaml이 단일 출처(D23/D26)이므로 전체 목록을 중복 하드코딩하지 않고,
    /// D13 요구사항(Secret이 맨 앞에 위치)만 검증한다.
    #[test]
    fn kustomization_keeps_d13_secret_first_order() {
        let res = kustomization_resources();
        assert!(!res.is_empty(), "kustomization resources must not be empty");
        assert_eq!(
            res.first().map(|s| s.as_str()),
            Some("seaweedfs-s3-credentials.yaml"),
            "D13 order broken — Secret must come first for mlflow's secretKeyRef to resolve"
        );
    }

    /// 디렉터리 통째 apply 금지의 근거를 테스트로 고정한다. `scripts/k8s/`에는 ns가
    /// default가 아닌 매니페스트(security-agent, ns=kagent)와 E2E 산출물이 함께 있어
    /// 전부 넣으면 엉뚱한 리소스가 배포된다.
    #[test]
    fn kustomization_excludes_non_stack_manifests() {
        let resources = kustomization_resources();
        for excluded in ["security-agent.yaml", "e2e-remediated-nginx.yaml"] {
            assert!(
                !resources.contains(&excluded.to_string()),
                "{excluded} is not part of the MLOps stack — must not be in kustomization"
            );
        }
    }

    /// render.sh가 없으면 프로비저닝 경로 전체가 죽는다. 번들 리소스 목록에서
    /// 빠지는 사고를 막기 위해 존재와 실행 권한을 함께 확인한다.
    #[test]
    fn render_script_exists_and_is_executable() {
        let path = repo_root().join(super::RENDER_SCRIPT);
        assert!(path.is_file(), "{} is missing", path.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert!(mode & 0o111 != 0, "render.sh is not executable");
        }
    }

    /// D10: Pod→호스트 브리지는 ExternalName Service다. ExternalName에 `ports`를 선언하면
    /// 안 된다(과거 결함, mistakes log) — 포트는 CNAME에 의미가 없고 선언 시 혼선을 낳는다.
    /// YAML 크레이트 없이 구조적 텍스트 검사: `type: ExternalName`인 문서에 `ports:` 키 금지.
    #[test]
    fn bridge_externalname_service_declares_no_ports() {
        let text = std::fs::read_to_string(repo_root().join("scripts/k8s/mac-gpu-bridge.yaml"))
            .expect("read mac-gpu-bridge.yaml");
        let mut checked = 0;
        for doc in text.split("\n---") {
            let has = |key: &str| doc.lines().any(|l| l.trim_start().starts_with(key));
            // `ports :` / `"ports":` are the same YAML key — compare the key token, not a prefix.
            let has_ports = doc.lines().any(|l| {
                let key = l.trim_start().split(':').next().unwrap_or("");
                key.trim().trim_matches(|c| c == '"' || c == '\'') == "ports" && l.contains(':')
            });
            if has("type: ExternalName") {
                checked += 1;
                assert!(
                    !has_ports,
                    "D10 broken — ExternalName bridge Service must not declare `ports`"
                );
            }
        }
        assert!(
            checked > 0,
            "expected an ExternalName Service in mac-gpu-bridge.yaml"
        );
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;
    use crate::services::bounded::tests::{
        cut_body, fails_saying, StandIn, DENIED, HANG, INVALID, REFUSED, RETRY, THREE_FORBIDDEN,
    };
    use crate::test_wait::HANG_LIMIT;

    #[tokio::test]
    async fn an_apply_cut_halfway_says_the_outcome_is_unknown() {
        let stand = StandIn::new(&format!(
            "head -c 10 >/dev/null\necho 'deployment.apps/mlflow configured'\n{HANG}"
        ));
        let applied = stand
            .cut(|limit| {
                let kubectl = stand.kubectl();
                async move { apply_stack(&kubectl, limit, "c", "ns", &[b'x'; 100]).await }
            })
            .await;
        let body = cut_body(&applied.unwrap_err());
        assert_eq!(
            (&body["op"], &body["target"], &body["reported"]),
            (
                &"apply".into(),
                &"c/ns".into(),
                &"deployment.apps/mlflow configured".into()
            )
        );
        let slow = StandIn::new("sleep 0.3\ncat");
        let applied = apply_stack(&slow.kubectl(), HANG_LIMIT, "c", "ns", b"all of it").await;
        assert_eq!(applied, Ok("all of it".into()));
    }

    /// The namespace step: a local render, then the write.
    #[tokio::test]
    async fn each_half_of_the_namespace_step_is_cut() {
        for (script, op) in [
            (HANG.to_string(), "read"),
            (
                format!("case \"$*\" in *create*) echo 'kind: Namespace';; *) {HANG};; esac"),
                "apply",
            ),
        ] {
            let stand = StandIn::new(&script);
            let made = stand
                .cut(|limit| {
                    let kubectl = stand.kubectl();
                    async move {
                        // Only the half under test gets the short limit.
                        let (read, write) = match op {
                            "read" => (limit, HANG_LIMIT),
                            _ => (HANG_LIMIT, limit),
                        };
                        ensure_namespace_within(&kubectl, read, write, "c", "ns").await
                    }
                })
                .await;
            assert_eq!(cut_body(&made.unwrap_err())["op"], op);
        }
    }

    /// Why a deploy failed is often several lines; all of them are shown.
    #[tokio::test]
    async fn a_failed_apply_shows_everything_it_said() {
        let blank_runs = format!("{INVALID}\n\n\n\nmore");
        let collapsed = format!("{INVALID}\n\nmore");
        let refused = format!("{RETRY}\n{RETRY}\n{REFUSED}");
        for (stderr, shown) in [
            (DENIED, DENIED),
            (THREE_FORBIDDEN, THREE_FORBIDDEN),
            (INVALID, INVALID),
            (&refused, REFUSED),
            (&blank_runs, &collapsed),
            // Nothing but retry lines: they are all there is to show.
            (RETRY, RETRY),
        ] {
            let stand = StandIn::new(&fails_saying(stderr));
            let why = apply_stack(&stand.kubectl(), HANG_LIMIT, "c", "ns", b"x")
                .await
                .unwrap_err();
            assert_eq!(why, format!("kubectl apply failed: {shown}"));
        }
        let secret = format!("{DENIED}\n  token=Zq1\n  proxy http://alice:Zq2@proxy:3128\nlast");
        let stand = StandIn::new(&fails_saying(&secret));
        let why = apply_stack(&stand.kubectl(), HANG_LIMIT, "c", "ns", b"x")
            .await
            .unwrap_err();
        assert!(!why.contains("Zq") && why.ends_with("\nlast"), "{why}");
    }

    /// Too long: the start and the end stay, and what was left out is said.
    #[tokio::test]
    async fn a_very_long_apply_error_keeps_its_start_and_end() {
        let stderr = format!("first {}\n{} last", "가".repeat(1500), "é".repeat(1500));
        let stand = StandIn::new(&fails_saying(&stderr));
        let why = apply_stack(&stand.kubectl(), HANG_LIMIT, "c", "ns", b"x")
            .await
            .unwrap_err();
        assert!(why.starts_with("kubectl apply failed: first 가"), "{why}");
        assert!(why.ends_with("é last"), "{why}");
        assert!(why.contains("characters left out"), "{why}");
        assert!(why.chars().count() <= 2000 + "kubectl apply failed: ".len());
    }

    /// A cut falls at a line end when one is near: no object's line is shown half.
    #[tokio::test]
    async fn a_cut_apply_error_shows_whole_lines() {
        let lines: Vec<String> = (0..60)
            .map(|n| {
                format!(
                    "Error from server (Forbidden): object {n:02} {}",
                    "x".repeat(60)
                )
            })
            .collect();
        let stand = StandIn::new(&fails_saying(&lines.join("\n")));
        let why = apply_stack(&stand.kubectl(), HANG_LIMIT, "c", "ns", b"x")
            .await
            .unwrap_err();
        let shown = why.strip_prefix("kubectl apply failed: ").unwrap();
        let (notes, whole): (Vec<&str>, Vec<&str>) = shown
            .lines()
            .partition(|line| line.contains("characters left out"));
        assert_eq!(notes.len(), 1, "{shown}");
        assert!(
            whole.iter().all(|line| lines.iter().any(|l| l == line)),
            "{shown}"
        );
        assert_eq!(
            (whole[0], *whole.last().unwrap()),
            (&*lines[0], &*lines[59])
        );
    }

    #[test]
    fn a_failed_render_is_said_without_secrets() {
        use std::os::unix::process::ExitStatusExt;
        let output = |code, stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout: b"kind: X".to_vec(),
            stderr: stderr.into(),
        };
        let error = super::rendered_manifests(output(256, "error: a\ntoken=Zq1Zq2")).unwrap_err();
        assert!(
            error.starts_with("manifest render failed: error: a"),
            "{error}"
        );
        assert!(!error.contains("Zq1"), "{error}");
        assert_eq!(
            super::rendered_manifests(output(0, "")),
            Ok(b"kind: X".to_vec())
        );
    }
}
