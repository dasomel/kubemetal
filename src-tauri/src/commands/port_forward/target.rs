//! #392 (D70): where a cluster write goes, and whose credentials go with it, both from one
//! reading of the saved deploy target. Only a forward verified as leading there is used.
use std::future::Future;
use std::time::Duration;
use tauri::Manager;

use super::status::{current, ForwardStatus};
use super::PortForwardState;
use crate::commands::access::{fetch_seaweedfs_credentials, CredentialItem};

/// How long a loopback connect may take before the port counts as taken.
const CONNECT_LIMIT: Duration = Duration::from_millis(500);

/// The saved target and the forwards as judged against it.
pub(crate) struct Reading {
    pub context: String,
    pub namespace: String,
    pub forwards: Vec<ForwardStatus>,
}

/// A forwarded address and the target it was verified to lead to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Endpoint {
    pub url: String,
    pub context: String,
    pub namespace: String,
}

/// Why nothing was sent. The frontend translates it (D31): `state` is the stable code.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Refusal {
    /// "other_target" | "unknown" | "none" | "moved" | "moved_during_upload" |
    /// "unconfirmed_after_upload" | "runner_stale"
    pub state: &'static str,
    pub service: String,
    /// Where the forward leads, for `other_target`.
    pub target: Option<String>,
    /// `context/namespace` of the saved target.
    pub saved: String,
    /// Requests of this operation that had already been accepted.
    pub sent: usize,
    /// For the `..._upload` states: the error of the upload, `None` when it reported success.
    pub push_error: Option<String>,
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        let body = serde_json::to_string(&refusal).unwrap_or_default();
        format!("forward_refused:{body}")
    }
}

impl Reading {
    pub(crate) async fn take(app: &tauri::AppHandle) -> Result<Self, String> {
        let target = crate::commands::deploy_target::load_deploy_target(app)?;
        let forwards = current(&target, &app.state::<PortForwardState>()).await?;
        Ok(Self {
            context: target.context,
            namespace: target.namespace,
            forwards,
        })
    }

    pub(crate) fn refusal(&self, state: &'static str, service: &str) -> Refusal {
        Refusal {
            state,
            service: service.into(),
            target: None,
            saved: format!("{}/{}", self.context, self.namespace),
            sent: 0,
            push_error: None,
        }
    }

    /// The address of `service`, only when its forward is verified as the saved target's.
    pub(crate) fn endpoint(&self, service: &str) -> Result<Endpoint, Refusal> {
        let Some(forward) = self.forwards.iter().find(|f| f.service == service) else {
            return Err(self.refusal("none", service));
        };
        match forward.state.as_str() {
            "saved" => Ok(Endpoint {
                url: local(forward.port),
                context: self.context.clone(),
                namespace: self.namespace.clone(),
            }),
            "other_target" => Err(Refusal {
                target: forward.target.clone(),
                ..self.refusal("other_target", service)
            }),
            _ => Err(self.refusal("unknown", service)),
        }
    }
}

fn local(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// The saved target's S3 endpoint with the credentials of that same target.
pub(crate) struct S3Remote {
    pub url: String,
    pub access_key: String,
    pub secret_key: String,
}

/// `fetch` is not called unless the forward check passed. When the Secret cannot be read the
/// manifest's `stringData` defaults are used (`seaweedfs-s3-credentials.yaml`, D13/D21).
pub(crate) async fn s3_remote<F: Future<Output = Vec<CredentialItem>>>(
    reading: &Reading,
    fetch: impl FnOnce(String, String) -> F,
) -> Result<S3Remote, String> {
    let endpoint = reading.endpoint("seaweedfs-s3")?;
    let mut remote = S3Remote {
        url: endpoint.url,
        access_key: "kubemetal".into(),
        secret_key: "kubemetal-local".into(),
    };
    for item in fetch(endpoint.context, endpoint.namespace).await {
        match item.key.as_str() {
            "access-key-id" => remote.access_key = item.value,
            "secret-access-key" => remote.secret_key = item.value,
            _ => {}
        }
    }
    Ok(remote)
}

/// What `s3_remote` reads credentials with outside tests.
pub(crate) async fn saved_credentials(context: String, namespace: String) -> Vec<CredentialItem> {
    fetch_seaweedfs_credentials(&context, &namespace).await.0
}

/// One upload to the saved target's S3: `read` and `fetch` happen right before `push`. `push`
/// runs for a long time with a fixed address, so the forward is read once more afterwards,
/// however it ended: a change, or a reading that fails, is reported with the upload's outcome.
pub(crate) async fn s3_upload<R, F, P>(
    read: impl Fn() -> R,
    fetch: impl FnOnce(String, String) -> F,
    push: impl FnOnce(S3Remote) -> P,
) -> Result<String, String>
where
    R: Future<Output = Result<Reading, String>>,
    F: Future<Output = Vec<CredentialItem>>,
    P: Future<Output = Result<String, String>>,
{
    let reading = read().await?;
    let first = reading.endpoint("seaweedfs-s3")?;
    let pushed = push(s3_remote(&reading, fetch).await?).await;
    let state = match read().await {
        Ok(now) if now.endpoint("seaweedfs-s3").ok().as_ref() == Some(&first) => return pushed,
        Ok(_) => "moved_during_upload",
        Err(_) => "unconfirmed_after_upload",
    };
    // `saved` is the target the upload was started for.
    Err(Refusal {
        push_error: pushed.err(),
        ..reading.refusal(state, "seaweedfs-s3")
    }
    .into())
}

/// Where training logs to. Training works without MLflow, so it is refused only when something
/// would receive the run and is not the saved target's: a forward leading elsewhere, or a
/// listener on `unforwarded_port` that no forward accounts for.
pub(crate) async fn mlflow_for_training(
    reading: Result<Reading, String>,
    unforwarded_port: u16,
) -> Result<String, String> {
    // A target that could not be read shows no forward; the listener check still applies.
    if let Ok(reading) = &reading {
        if reading.forwards.iter().any(|f| f.service == "mlflow") {
            return Ok(reading.endpoint("mlflow")?.url);
        }
    }
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", unforwarded_port));
    // Only a refused or failed connect shows that nothing would receive the run.
    if matches!(
        tokio::time::timeout(CONNECT_LIMIT, connect).await,
        Ok(Err(_))
    ) {
        return Ok(local(unforwarded_port));
    }
    Err(reading?.refusal("unknown", "mlflow").into())
}

#[cfg(test)]
pub(crate) mod tests;
