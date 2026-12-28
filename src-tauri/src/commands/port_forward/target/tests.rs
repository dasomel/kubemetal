use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// A loopback server that records every request and accepts it.
pub(crate) struct Stub {
    pub port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    pub(crate) fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let seen = seen.clone();
                std::thread::spawn(move || answer(stream, &seen));
            }
        });
        Self { port, requests }
    }

    /// `METHOD /path` of each request so far.
    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn answer(stream: std::net::TcpStream, seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        let line = line.to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let _ = reader.read_exact(&mut vec![0; length]);
    let request = first.rsplit_once(' ').map_or("", |r| r.0).to_string();
    seen.lock().unwrap().push(request);
    let body = r#"{"id":"run-1","model_version":{"version":"3"}}"#;
    let _ = write!(
        reader.get_mut(),
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// A reading of the saved target `saved/ns` with one forward per `(service, state, port)`.
pub(crate) fn reading(forwards: &[(&str, &str, u16)]) -> Reading {
    Reading {
        context: "saved".into(),
        namespace: "ns".into(),
        forwards: forwards
            .iter()
            .map(|(service, state, port)| ForwardStatus {
                service: (*service).into(),
                state: (*state).into(),
                port: *port,
                target: (*state == "other_target").then(|| "old".into()),
                tracked: true,
                // `other_target` leads to `old/ns`, anything else to the saved target.
                to: match *state {
                    "saved" => Some(("saved".into(), "ns".into())),
                    "other_target" => Some(("old".into(), "ns".into())),
                    _ => None,
                },
            })
            .collect(),
    }
}

/// The three ways a service can fail the check, each pointing at `port`.
pub(crate) fn refused(service: &'static str, port: u16) -> [(&'static str, Reading); 3] {
    [
        ("other_target", reading(&[(service, "other_target", port)])),
        ("unknown", reading(&[(service, "unknown", port)])),
        ("none", reading(&[])),
    ]
}

pub(crate) fn assert_refused(error: &str, state: &str) {
    let body = error.strip_prefix("forward_refused:").expect(error);
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["state"], state, "{error}");
    assert_eq!(body["saved"], "saved/ns", "{error}");
}

#[test]
fn only_a_forward_to_the_saved_target_gives_an_address() {
    let found = reading(&[("mlflow", "saved", 5007)]).endpoint("mlflow");
    assert_eq!(
        found.unwrap(),
        Endpoint {
            url: "http://127.0.0.1:5007".into(),
            context: "saved".into(),
            namespace: "ns".into(),
        }
    );
    for (state, reading) in refused("mlflow", 5007) {
        let refusal = reading.endpoint("mlflow").expect_err(state);
        assert_eq!(
            refusal.target.as_deref(),
            (state == "other_target").then_some("old")
        );
        assert_refused(&String::from(refusal), state);
    }
}

#[tokio::test]
async fn credentials_are_of_the_endpoints_target_and_unread_when_refused() {
    let reads = AtomicUsize::new(0);
    let fetch = |context: String, namespace: String| {
        reads.fetch_add(1, Ordering::SeqCst);
        async move {
            Ok(vec![CredentialItem {
                key: "access-key-id".into(),
                value: format!("{context}/{namespace}"),
            }])
        }
    };
    for (state, reading) in refused("seaweedfs-s3", 8399) {
        let error = s3_remote(&reading, fetch).await.map(|r| r.url).unwrap_err();
        assert_refused(&error, state);
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    let saved = reading(&[("seaweedfs-s3", "saved", 8399)]);
    let remote = s3_remote(&saved, fetch).await.unwrap();
    assert_eq!(remote.url, "http://127.0.0.1:8399");
    assert_eq!(remote.access_key, "saved/ns");
    // A key the Secret does not give keeps the manifest's default.
    assert_eq!(remote.secret_key, "kubemetal-local");
}

/// Upload succeeded or failed, against a forward that stayed, moved, or cannot be read after.
#[tokio::test]
async fn an_upload_is_reported_by_where_it_went() {
    for push in [Ok("done".to_string()), Err("push broke".to_string())] {
        for after in ["same", "moved", "unreadable"] {
            let reads = AtomicUsize::new(0);
            let read = || {
                let first = reads.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    match after {
                        _ if first => Ok(reading(&[("seaweedfs-s3", "saved", 8399)])),
                        "same" => Ok(reading(&[("seaweedfs-s3", "saved", 8399)])),
                        "moved" => Ok(reading(&[("seaweedfs-s3", "other_target", 8399)])),
                        _ => Err("no target".to_string()),
                    }
                }
            };
            let pushed = push.clone();
            let outcome =
                s3_upload(read, |_, _| async { Ok(Vec::new()) }, |_| async { pushed }).await;
            assert_eq!(reads.load(Ordering::SeqCst), 2, "{push:?} {after}");
            if after == "same" {
                assert_eq!(outcome, push);
                continue;
            }
            let error = outcome.unwrap_err();
            let state = if after == "moved" {
                "moved_during_upload"
            } else {
                "unconfirmed_after_upload"
            };
            assert_refused(&error, state);
            let body = error.strip_prefix("forward_refused:").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                body["push_error"].as_str(),
                push.as_ref().err().map(String::as_str)
            );
        }
    }
}

fn body(error: &str) -> serde_json::Value {
    serde_json::from_str(error.strip_prefix("forward_refused:").expect(error)).unwrap()
}

#[tokio::test]
async fn training_is_refused_only_when_another_cluster_could_receive_the_run() {
    let listener = Stub::start();
    let free = {
        let socket = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        socket.local_addr().unwrap().port()
    };
    let url = |port: u16| format!("http://127.0.0.1:{port}");
    let with = |state: &str, port: u16| Ok(reading(&[("mlflow", state, port)]));

    // A forward to the saved target is used, whatever listens on the default port.
    let found = mlflow_for_training(with("saved", 5007), listener.port).await;
    assert_eq!(found, Ok(url(5007)));
    for state in ["other_target", "unknown"] {
        // On the port training would use: refused.
        let error = mlflow_for_training(with(state, free), free).await;
        assert_refused(&error.unwrap_err(), state);
        // Somewhere else (another project's forward): training has nothing to do with it.
        assert_eq!(
            mlflow_for_training(with(state, 15000), free).await,
            Ok(url(free))
        );
        // Only one forward per service is reported: a second one on the training port is
        // still a listener there.
        let error = mlflow_for_training(with(state, 15000), listener.port).await;
        assert_refused(&error.unwrap_err(), "port_taken");
    }
    // No forward: as before with a silent port, refused with a listener.
    let none = Ok(reading(&[]));
    assert_eq!(mlflow_for_training(none, free).await, Ok(url(free)));
    let none = Ok(reading(&[]));
    let error = mlflow_for_training(none, listener.port).await.unwrap_err();
    assert_refused(&error, "port_taken");
    assert_eq!(body(&error)["port"], listener.port);
    // A target that cannot be read is no forward.
    let unread = Err("unreadable".to_string());
    assert_eq!(mlflow_for_training(unread, free).await, Ok(url(free)));
    let unread = Err("unreadable".to_string());
    assert!(mlflow_for_training(unread, listener.port).await.is_err());
    assert!(listener.requests().is_empty());
}

/// Only the saved target changed during the upload: the forward kept leading where it did.
#[tokio::test]
async fn a_saved_target_changed_during_an_upload_is_not_a_moved_forward() {
    for (forward_after, expected) in [
        ("same", "target_changed_during_upload"),
        ("elsewhere", "moved_during_upload"),
        ("other port", "moved_during_upload"),
    ] {
        let reads = AtomicUsize::new(0);
        let read = || {
            let first = reads.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if first {
                    return Ok(reading(&[("seaweedfs-s3", "saved", 8399)]));
                }
                // The saved target is now `new/ns`.
                let mut now = reading(&[("seaweedfs-s3", "other_target", 8399)]);
                now.context = "new".into();
                let forward = &mut now.forwards[0];
                forward.target = Some("saved".into());
                forward.to = Some(("saved".into(), "ns".into()));
                match forward_after {
                    "elsewhere" => forward.to = Some(("third".into(), "ns".into())),
                    "other port" => forward.port = 8400,
                    _ => {}
                }
                Ok(now)
            }
        };
        let done = s3_upload(
            read,
            |_, _| async { Ok(Vec::new()) },
            |_| async { Ok("done".into()) },
        );
        let error = done.await.unwrap_err();
        let body = body(&error);
        assert_eq!(body["state"], expected, "{forward_after}");
        if forward_after == "same" {
            assert_eq!(body["target"], "saved/ns");
            assert_eq!(body["saved"], "new/ns");
        }
    }
}

/// The guard is that these files get an address only from a reading (`endpoint`): a default
/// port taken from the registry proves nothing about where it leads.
#[test]
fn cluster_writers_take_no_address_from_the_port_registry() {
    for (name, source) in [
        ("modelhub.rs", include_str!("../../modelhub.rs")),
        ("prefect.rs", include_str!("../../prefect.rs")),
        ("mlx.rs", include_str!("../../mlx.rs")),
        ("data_ingest.rs", include_str!("../../data_ingest.rs")),
        ("rag.rs", include_str!("../../rag.rs")),
    ] {
        assert!(!source.contains("local_url("), "{name}");
        // The MLflow port alone says nothing either: only the training check takes it.
        let code: String = source.split_whitespace().collect();
        assert_eq!(
            code.matches(r#"port_for("mlflow")"#).count(),
            code.matches(
                r#"mlflow_for_training(Reading::take(&app).await,ports::port_for("mlflow"))"#
            )
            .count(),
            "{name}"
        );
        assert_eq!(
            code.contains("mlflow_for_training(Reading::take(&app).await,"),
            name == "mlx.rs",
            "{name}"
        );
    }
}
