//! D70: against a stub server, so "nothing was sent" is counted, not assumed.
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::commands::port_forward::target::tests::{assert_refused, reading, refused, Stub};

struct Dir(PathBuf);

impl Dir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("km392-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.json", "b.json"] {
            std::fs::write(dir.join(name), "{}").unwrap();
        }
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The reading in which `service` fails the check in the way `state`.
async fn failing(service: &'static str, port: u16, state: &str) -> Result<Reading, String> {
    let mut all = refused(service, port).into_iter();
    Ok(all.find(|r| r.0 == state).unwrap().1)
}

#[tokio::test]
async fn nothing_is_sent_when_the_forward_is_not_the_saved_targets() {
    let stub = Stub::start();
    let dir = Dir::new("refused");
    for state in ["other_target", "unknown", "none"] {
        let read = || failing("seaweedfs-s3", stub.port, state);
        let error = upload_dir(&dir.0, "org/model", read).await;
        assert_refused(&error.unwrap_err(), state);
        let read = || failing("mlflow", stub.port, state);
        let error = register_at("org/model", read).await;
        assert_refused(&error.unwrap_err(), state);
        let reading = failing("mlflow", stub.port, state).await.unwrap();
        let error = list_at(&reading).await.map(|m| m.len());
        assert_refused(&error.unwrap_err(), state);
    }
    assert_eq!(stub.requests(), Vec::<String>::new());
}

#[tokio::test]
async fn a_matching_target_is_reached_on_the_forwards_own_port() {
    let stub = Stub::start();
    let dir = Dir::new("saved");
    let port = stub.port;
    let read = || async move {
        Ok(reading(&[
            ("seaweedfs-s3", "saved", port),
            ("mlflow", "saved", port),
        ]))
    };
    upload_dir(&dir.0, "org/model", read).await.unwrap();
    register_at("org/model", read).await.unwrap();
    list_at(&read().await.unwrap()).await.unwrap();

    let mut requests = stub.requests();
    requests[1..3].sort();
    assert_eq!(
        requests,
        [
            "PUT /models",
            "PUT /models/org__model/a.json",
            "PUT /models/org__model/b.json",
            "POST /api/2.0/mlflow/registered-models/create",
            "POST /api/2.0/mlflow/model-versions/create",
            "GET /api/2.0/mlflow/registered-models/search",
        ]
    );
}

/// A `saved` forward or, once `moved`, another one: to another target (`other_target`),
/// or to a target saved in the meantime.
async fn moving(service: &str, port: u16, after: &str, moved: bool) -> Result<Reading, String> {
    let state = if moved { after } else { "saved" };
    let mut now = reading(&[(service, state, port)]);
    if moved && after == "saved" {
        now.context = "new".into();
    }
    Ok(now)
}

/// The forward is read again before each request after the first.
#[tokio::test]
async fn a_forward_that_moves_mid_operation_stops_it() {
    for (after, expected) in [("other_target", "other_target"), ("saved", "moved")] {
        let stub = Stub::start();
        let dir = Dir::new(&format!("moving-{after}"));
        let reads = AtomicUsize::new(0);
        // Read 0 starts, read 1 is for the first file, read 2 finds the second one moved.
        let read = || {
            let moved = reads.fetch_add(1, Ordering::SeqCst) >= 2;
            moving("seaweedfs-s3", stub.port, after, moved)
        };
        let error = upload_dir(&dir.0, "org/model", read).await.unwrap_err();
        let body = error.strip_prefix("forward_refused:").expect(&error);
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["state"], expected);
        // The bucket and the first file.
        assert_eq!(body["sent"], 2);
        assert_eq!(stub.requests().len(), 2, "bucket and the first file only");

        // Refused right after the bucket: that request was accepted.
        let bucket_only = Stub::start();
        let reads = AtomicUsize::new(0);
        let read = || {
            let moved = reads.fetch_add(1, Ordering::SeqCst) >= 1;
            moving("seaweedfs-s3", bucket_only.port, after, moved)
        };
        let error = upload_dir(&dir.0, "org/model", read).await.unwrap_err();
        let body = error.strip_prefix("forward_refused:").expect(&error);
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["sent"], 1);

        let stub = Stub::start();
        let reads = AtomicUsize::new(0);
        let read = || {
            let moved = reads.fetch_add(1, Ordering::SeqCst) >= 1;
            moving("mlflow", stub.port, after, moved)
        };
        register_at("org/model", read).await.unwrap_err();
        assert_eq!(stub.requests().len(), 1, "no version in another registry");
    }
}
