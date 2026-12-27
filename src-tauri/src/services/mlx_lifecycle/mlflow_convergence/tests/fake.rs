//! A local stand-in for the MLflow tracking API, on a free port. Reply shapes are the ones
//! MLflow 3.14.0 returned (`run.info`, `run.data.metrics`, `run_info`).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

#[derive(Default)]
pub struct Script {
    /// run id -> (status, start_time, metric timestamps)
    pub runs: HashMap<String, (String, i64, Vec<i64>)>,
    /// Replaces the reply to every `runs/get` or `runs/update`.
    pub get: Option<(u16, String)>,
    pub update: Option<(u16, String)>,
    /// Closes the connection instead of answering.
    pub hang_up: bool,
    pub hang_up_update: bool,
    /// Runs deleted by the user: MLflow still reports them `RUNNING`.
    pub deleted: HashSet<String>,
    /// Runs whose `runs/get` reply is larger than the app reads.
    pub huge: HashSet<String>,
    pub gets: Vec<String>,
    pub updates: Vec<Value>,
}

pub struct Fake {
    pub url: String,
    pub script: Arc<Mutex<Script>>,
}

impl Fake {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let script = Arc::new(Mutex::new(Script::default()));
        let served = script.clone();
        // Lives until the test process ends.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                if reader.read_line(&mut request).is_err() {
                    continue;
                }
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let Some((code, reply)) = answer(&served, &request, &body) else {
                    continue;
                };
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        Self { url, script }
    }

    pub fn run(&self, id: &str, status: &str, start: i64, metrics: &[i64]) {
        self.script
            .lock()
            .unwrap()
            .runs
            .insert(id.into(), (status.into(), start, metrics.to_vec()));
    }

    pub fn updates(&self) -> Vec<Value> {
        self.script.lock().unwrap().updates.clone()
    }

    pub fn requests(&self) -> usize {
        let script = self.script.lock().unwrap();
        script.gets.len() + script.updates.len()
    }
}

fn answer(script: &Mutex<Script>, request: &str, body: &[u8]) -> Option<(u16, String)> {
    let mut script = script.lock().unwrap();
    let mut words = request.split(' ');
    let (method, target) = (words.next()?, words.next()?);
    let get = target.strip_prefix("/api/2.0/mlflow/runs/get?run_id=");
    if let (true, Some(id)) = (method == "GET", get) {
        script.gets.push(id.into());
        if script.hang_up {
            return None;
        }
        if let Some(reply) = &script.get {
            return Some(reply.clone());
        }
        if script.huge.contains(id) {
            return Some((200, " ".repeat(17 * 1024 * 1024)));
        }
        let Some((status, start, metrics)) = script.runs.get(id) else {
            return Some((
                404,
                json!({"error_code": "RESOURCE_DOES_NOT_EXIST"}).to_string(),
            ));
        };
        let metrics: Vec<Value> = metrics
            .iter()
            .enumerate()
            .map(|(i, at)| json!({"key": format!("m{i}"), "value": 1.0, "timestamp": at}))
            .collect();
        let run = json!({"run": {
            "info": {"run_id": id, "status": status, "start_time": start,
                     "lifecycle_stage": if script.deleted.contains(id) { "deleted" } else { "active" }},
            "data": {"metrics": metrics},
        }});
        return Some((200, run.to_string()));
    }
    if (method, target) != ("POST", "/api/2.0/mlflow/runs/update") {
        return Some((404, String::new()));
    }
    let update: Value = serde_json::from_slice(body).ok()?;
    script.updates.push(update.clone());
    if script.hang_up_update {
        return None;
    }
    if let Some(reply) = &script.update {
        return Some(reply.clone());
    }
    let id = update["run_id"].as_str()?.to_string();
    let status = update["status"].as_str()?.to_string();
    if let Some(run) = script.runs.get_mut(&id) {
        run.0 = status.clone();
    }
    Some((
        200,
        json!({"run_info": {"run_id": id, "status": status}}).to_string(),
    ))
}
