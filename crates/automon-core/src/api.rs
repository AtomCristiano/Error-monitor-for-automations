//! Monitor API client (production only).

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use chrono::{SecondsFormat, Utc};
use chrono_tz::Europe::Lisbon;
use serde_json::{json, Value};

use crate::result::RunStatus;

/// Environment header value sent with every request.
pub const ENVIRONMENT: &str = "production";
/// Maximum message length accepted by the API.
pub const MAX_MESSAGE_CHARS: usize = 4000;
/// Attempts per request.
pub const ATTEMPTS: u32 = 3;
/// Default delay between attempts.
pub const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Request timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Current time in `Europe/Lisbon`, ISO-8601 with offset.
pub fn lisbon_now() -> String {
    Utc::now().with_timezone(&Lisbon).to_rfc3339_opts(SecondsFormat::Millis, false)
}

/// `%COMPUTERNAME%` (empty when unset).
pub fn machine_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// First `max` characters of `text`.
pub fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((index, _)) => text[..index].to_string(),
        None => text.to_string(),
    }
}

/// Body of `POST /api/runs/start`.
pub fn start_body(api_name: &str, machine: &str, run_id: &str, time: &str) -> Value {
    json!({
        "automation_name": api_name,
        "machine_name": machine,
        "message": "Started by automon",
        "run_id": run_id,
        "event_time_lisbon": time,
    })
}

/// Body of `POST /api/runs/cancel`.
pub fn cancel_body(run_id: &str, time: &str) -> Value {
    json!({"run_id": run_id, "event_time_lisbon": time})
}

/// Endpoint and body for a final status; `None` for `Completed` (never
/// sent) and `Cancelled` (sent with [`ApiClient::cancel`]).
pub fn finish_request(run_id: &str, status: RunStatus, message: &str, time: &str) -> Option<(&'static str, Value)> {
    let message = truncate_chars(message, MAX_MESSAGE_CHARS);
    match status {
        RunStatus::Completed | RunStatus::Cancelled => None,
        RunStatus::Failed => Some((
            "/api/runs/fail",
            json!({"run_id": run_id, "error_message": message, "event_time_lisbon": time}),
        )),
        RunStatus::Incomplete => Some((
            "/api/runs/incomplete",
            json!({"run_id": run_id, "message": message, "event_time_lisbon": time}),
        )),
    }
}

/// Error from a single request attempt.
#[derive(Debug)]
enum Attempt {
    /// Retry later (connect error, timeout, 408, 429, 5xx).
    Retry(String),
    /// Give up now (other HTTP status).
    Fatal(u16, String),
}

/// Client for the automation monitor API.
#[derive(Clone)]
pub struct ApiClient {
    base_url: String,
    key: String,
    agent: ureq::Agent,
    /// Delay between attempts (5 s; tests shorten it).
    pub retry_delay: Duration,
}

impl std::fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiClient").field("base_url", &self.base_url).finish_non_exhaustive()
    }
}

impl ApiClient {
    /// Client for `url` (base, without `/api/...`) with the ingest `key`.
    /// Proxies from the environment (`HTTPS_PROXY`, ...) are honoured.
    pub fn new(url: &str, key: &str) -> ApiClient {
        ApiClient::build(url, key, true)
    }

    fn build(url: &str, key: &str, proxy_from_env: bool) -> ApiClient {
        let mut builder = ureq::AgentBuilder::new().timeout(REQUEST_TIMEOUT).try_proxy_from_env(proxy_from_env);
        if let Ok(connector) = native_tls::TlsConnector::new() {
            builder = builder.tls_connector(Arc::new(connector));
        }
        ApiClient {
            base_url: url.trim().trim_end_matches('/').to_string(),
            key: key.to_string(),
            agent: builder.build(),
            retry_delay: RETRY_DELAY,
        }
    }

    /// Base URL in use.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Register a run start. `Ok(None)` when the automation is not
    /// registered (404): the script then starts its own run.
    pub fn start(&self, api_name: &str, machine: &str) -> Result<Option<String>> {
        let run_id = uuid::Uuid::new_v4().to_string();
        let body = start_body(api_name, machine, &run_id, &lisbon_now());
        match self.post("/api/runs/start", &body) {
            Ok(response) => {
                let returned = serde_json::from_str::<Value>(&response)
                    .ok()
                    .and_then(|v| v.get("run_id").and_then(Value::as_str).map(str::to_string))
                    .filter(|s| !s.is_empty());
                Ok(Some(returned.unwrap_or(run_id)))
            }
            Err(Attempt::Fatal(404, _)) => Ok(None),
            Err(e) => Err(describe("start", e)),
        }
    }

    /// Report a final status. `Completed` is never sent (scripts report it).
    pub fn finish(&self, run_id: &str, status: RunStatus, message: &str) -> Result<()> {
        let Some((path, body)) = finish_request(run_id, status, message, &lisbon_now()) else {
            return Ok(());
        };
        self.post(path, &body).map(|_| ()).map_err(|e| describe(path, e))
    }

    /// Drop a cancelled run: the API deletes the run, its logs and its
    /// summary-log rows and points the automation back at its previous run.
    /// A run the API no longer knows (404 "RunId not found") counts as
    /// dropped; any other 404 (an API without the route) is an error, so the
    /// caller falls back to `fail`.
    pub fn cancel(&self, run_id: &str) -> Result<()> {
        match self.post("/api/runs/cancel", &cancel_body(run_id, &lisbon_now())) {
            Ok(_) => Ok(()),
            Err(Attempt::Fatal(404, text)) if text.contains("RunId not found") => Ok(()),
            Err(e) => Err(describe("cancel", e)),
        }
    }

    fn post(&self, path: &str, body: &Value) -> std::result::Result<String, Attempt> {
        let url = format!("{}{}", self.base_url, path);
        let payload = body.to_string();
        let mut last = Attempt::Retry("no attempt made".to_string());
        for attempt in 1..=ATTEMPTS {
            match self.post_once(&url, &payload) {
                Ok(text) => return Ok(text),
                Err(Attempt::Fatal(code, text)) => return Err(Attempt::Fatal(code, text)),
                Err(retry) => last = retry,
            }
            if attempt < ATTEMPTS {
                std::thread::sleep(self.retry_delay);
            }
        }
        Err(last)
    }

    fn post_once(&self, url: &str, payload: &str) -> std::result::Result<String, Attempt> {
        let request = self
            .agent
            .post(url)
            .set("x-api-key", &self.key)
            .set("X-Automation-Environment", ENVIRONMENT)
            .set("Content-Type", "application/json");
        match request.send_string(payload) {
            Ok(response) => Ok(read_body(response)),
            Err(ureq::Error::Status(code, response)) => {
                let text = read_body(response);
                if code == 408 || code == 429 || code >= 500 {
                    Err(Attempt::Retry(format!("HTTP {code}: {}", truncate_chars(&text, 300))))
                } else {
                    Err(Attempt::Fatal(code, text))
                }
            }
            Err(ureq::Error::Transport(t)) => Err(Attempt::Retry(t.to_string())),
        }
    }
}

fn read_body(response: ureq::Response) -> String {
    let mut text = String::new();
    let _ = response.into_reader().take(1_000_000).read_to_string(&mut text);
    text
}

fn describe(what: &str, error: Attempt) -> anyhow::Error {
    match error {
        Attempt::Retry(reason) => anyhow!("API {what} failed after {ATTEMPTS} attempts: {reason}"),
        Attempt::Fatal(code, text) => anyhow!("API {what} rejected (HTTP {code}): {}", truncate_chars(&text, 300)),
    }
}

/// Parse a run id returned by `start` (helper for callers that log bodies).
pub fn parse_run_id(body: &str) -> Result<String> {
    let value: Value = serde_json::from_str(body).context("invalid JSON")?;
    value
        .get("run_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no run_id in response"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// Serve `responses` (status, body) in order on a local port; send each
    /// request (head + body) back through the channel.
    fn stub(responses: Vec<(u16, &'static str)>) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut payload = vec![0u8; length];
                reader.read_exact(&mut payload).unwrap();
                tx.send(format!("{head}{}", String::from_utf8_lossy(&payload))).unwrap();
                let mut stream = stream;
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });
        (url, rx, handle)
    }

    fn client(url: &str) -> ApiClient {
        let mut c = ApiClient::build(url, "secret", false);
        c.retry_delay = Duration::from_millis(10);
        c
    }

    #[test]
    fn request_bodies() {
        let body = start_body("E2E", "PC1", "id-1", "2026-01-01T00:00:00.000+00:00");
        assert_eq!(body["automation_name"], "E2E");
        assert_eq!(body["machine_name"], "PC1");
        assert_eq!(body["run_id"], "id-1");
        assert!(finish_request("r", RunStatus::Completed, "x", "t").is_none());
        assert!(finish_request("r", RunStatus::Cancelled, "x", "t").is_none());
        assert_eq!(cancel_body("r", "t")["run_id"], "r");
        let long = "é".repeat(5000);
        let (path, body) = finish_request("r", RunStatus::Failed, &long, "t").unwrap();
        assert_eq!(path, "/api/runs/fail");
        assert_eq!(body["error_message"].as_str().unwrap().chars().count(), 4000);
        let (path, body) = finish_request("r", RunStatus::Incomplete, "m", "t").unwrap();
        assert_eq!(path, "/api/runs/incomplete");
        assert_eq!(body["message"], "m");
        let now = lisbon_now();
        assert!(chrono::DateTime::parse_from_rfc3339(&now).is_ok(), "{now}");
    }

    #[test]
    fn start_retries_server_errors_and_sends_headers() {
        let (url, rx, handle) = stub(vec![(503, "{}"), (200, r#"{"run_id": "srv-1"}"#)]);
        let id = client(&url).start("P7 TO TEMPLATES", "PC1").unwrap();
        handle.join().unwrap();
        assert_eq!(id.as_deref(), Some("srv-1"));
        let first = rx.recv().unwrap();
        let lower = first.to_lowercase();
        assert!(first.starts_with("POST /api/runs/start "));
        assert!(lower.contains("x-api-key: secret"));
        assert!(lower.contains("x-automation-environment: production"));
        assert!(lower.contains("content-type: application/json"));
        let body: Value = serde_json::from_str(first.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["automation_name"], "P7 TO TEMPLATES");
        assert_eq!(body["run_id"].as_str().unwrap().len(), 36);
        assert!(rx.recv().is_ok());
    }

    #[test]
    fn start_404_means_not_registered_and_4xx_is_fatal() {
        let (url, _rx, handle) = stub(vec![(404, "{}"), (400, r#"{"detail": "bad"}"#)]);
        let c = client(&url);
        assert_eq!(c.start("X", "PC").unwrap(), None);
        let err = c.finish("r", RunStatus::Failed, "boom").unwrap_err().to_string();
        handle.join().unwrap();
        assert!(err.contains("HTTP 400"), "{err}");
        // Completed sends nothing (the stub has no more responses).
        c.finish("r", RunStatus::Completed, "ok").unwrap();
    }

    #[test]
    fn gives_up_after_three_attempts() {
        let (url, rx, handle) = stub(vec![(500, "{}"), (502, "{}"), (429, "{}")]);
        let err = client(&url).finish("r", RunStatus::Incomplete, "m").unwrap_err().to_string();
        handle.join().unwrap();
        assert!(err.contains("after 3 attempts"), "{err}");
        assert_eq!(rx.try_iter().count(), 3);
        assert!(parse_run_id(r#"{"run_id": "a"}"#).is_ok());
    }
}
