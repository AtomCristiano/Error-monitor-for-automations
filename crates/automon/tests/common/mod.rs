//! Test fixtures: fake production/development roots with fake Python
//! automations, a fake `System`, and a stub monitor API.
#![allow(dead_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use automon::engine::{Api, Context, System};
use automon_core::api::ApiClient;
use automon_core::Settings;
use automon_win::lock::LockDir;
use automon_win::procs::{AppKind, AppState, CloseOutcome, OfficeApp, ProcInfo};
use serde_json::json;

/// The workspace venv Python used to run the fake scripts.
pub fn python() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"..\..\..\venv\Scripts\python.exe");
    assert!(p.is_file(), "test Python not found: {}", p.display());
    p
}

const RESULT_HELPER: &str = r#"
import json, os

def report(status, message):
    path = os.environ["AUTOMATION_LOCAL_RESULT_FILE"]
    with open(path, "w", encoding="utf-8") as f:
        json.dump({"status": status, "message": message, "time": "2026-01-01T00:00:00",
                   "run_id": os.environ.get("AUTOMATION_MONITOR_RUN_ID")}, f)
"#;

fn script(name: &str, body: &str) -> String {
    format!("AUTOMATION_NAME = \"{name}\"\n{RESULT_HELPER}\n\nif __name__ == \"__main__\":\n{body}\n")
}

/// Fake scripts in `automations/other`.
pub fn scripts() -> Vec<(&'static str, String)> {
    vec![
        ("fake_ok", script("FAKE OK", "    print('hello from fake_ok')\n    report('completed', 'all done')")),
        ("fake_incomplete", script("FAKE INCOMPLETE", "    report('incomplete', '2 left')")),
        ("fake_raise", script("FAKE RAISE", "    print('about to fail')\n    raise RuntimeError('boom')")),
        ("fake_sleep", script("FAKE SLEEP", "    import time\n    print('sleeping', flush=True)\n    time.sleep(60)\n    report('completed', 'woke up')")),
        ("fake_noresult", script("FAKE NORESULT", "    print('no result')")),
        (
            "fake_env",
            script(
                "FAKE ENV",
                r#"    keys = ["PYTHONUNBUFFERED", "PYTHONIOENCODING", "AUTOMATION_LOCAL_RESULT_FILE",
            "AUTOMATION_MONITOR_RUN_ID", "AUTOMATION_SANDBOX_ROOT", "AUTOMATION_SANDBOX_MANAGED",
            "AUTOMATION_SANDBOX_REPORT"]
    out = os.path.join(os.path.dirname(os.environ["AUTOMATION_LOCAL_RESULT_FILE"]), "env.json")
    with open(out, "w", encoding="utf-8") as f:
        json.dump({k: os.environ.get(k) for k in keys}, f)
    rep = os.environ.get("AUTOMATION_SANDBOX_REPORT")
    if rep:
        sb = os.environ["AUTOMATION_SANDBOX_ROOT"]
        with open(rep, "a", encoding="utf-8") as f:
            f.write(json.dumps({"name": "output_folder", "production": "J:/out", "sandbox": os.path.join(sb, "drives", "J", "out"),
                                "exists": False, "is_source": False, "time": "2026-01-01T00:00:00"}) + "\n")
    report("completed", "env dumped")"#,
            ),
        ),
        ("fake_guard", script("FAKE GUARD", "    import time\n    time.sleep(2.5)\n    report('completed', 'guarded')")),
        (
            "fake_cancel",
            script(
                "FAKE CANCEL",
                r#"    import time
    run_dir = os.path.dirname(os.environ["AUTOMATION_LOCAL_RESULT_FILE"])
    out = os.path.join(run_dir, "out")
    made = os.path.join(out, "made.txt")
    keep = os.path.join(run_dir, "existing.txt")
    backup = os.path.join(run_dir, "backup", "existing.txt")
    with open(keep, "w") as f:
        f.write("old")
    os.makedirs(os.path.dirname(backup))
    with open(backup, "w") as f:
        f.write("old")
    with open(os.environ["AUTOMATION_ARTIFACTS_FILE"], "a", encoding="utf-8") as f:
        f.write(json.dumps({"op": "dir", "path": out}) + "\n")
        f.write(json.dumps({"op": "file", "path": made, "backup": None}) + "\n")
        f.write(json.dumps({"op": "file", "path": keep, "backup": backup}) + "\n")
    os.makedirs(out)
    with open(made, "w") as f:
        f.write("new")
    with open(keep, "w") as f:
        f.write("changed")
    with open(os.environ["AUTOMATION_PROGRESS_FILE"], "w", encoding="utf-8") as f:
        json.dump({"total": 3, "done": 1, "unit": "articles", "label": "123456",
                   "run_id": os.environ.get("AUTOMATION_MONITOR_RUN_ID")}, f)
    time.sleep(60)
    report("completed", "not cancelled")"#,
            ),
        ),
        (
            "fake_commit",
            script(
                "FAKE COMMIT",
                r#"    import time
    with open(os.environ["AUTOMATION_COMMIT_GATE"], "x") as f:
        f.write("commit\nlogdata write\n")
    with open(os.environ["AUTOMATION_PROGRESS_FILE"], "w", encoding="utf-8") as f:
        json.dump({"total": 1, "done": 1, "unit": "articles"}, f)
    time.sleep(3)
    report("completed", "written")"#,
            ),
        ),
    ]
}

/// Temporary production and development roots plus folders for one test.
pub struct Fixture {
    pub tmp: tempfile::TempDir,
    pub prod_root: PathBuf,
    pub dev_root: PathBuf,
    pub sandbox: PathBuf,
    pub data_dir: PathBuf,
    pub lock_dir: PathBuf,
    pub offline: PathBuf,
    pub share: PathBuf,
}

fn write_root(root: &Path, share: &Path, offline: &Path) {
    let auto = root.join("automations");
    let config = auto.join("config");
    let other = auto.join("other");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(auto.join("__init__.py"), "").unwrap();
    fs::write(other.join("__init__.py"), "").unwrap();
    let paths = json!({
        "development": {"paths": {
            "automation_seasons": "{repo}/automations/config/automation_seasons.json",
            "input_folder": "{sandbox_root}/inputs",
            "api_offline_fallback_root": null
        }},
        "production": {"paths": {
            "automation_seasons": "{repo}/automations/config/automation_seasons.json",
            "input_folder": share.join("inputs").to_string_lossy(),
            "api_offline_fallback_root": offline.to_string_lossy()
        }}
    });
    fs::write(config.join("automation_paths.json"), serde_json::to_string_pretty(&paths).unwrap()).unwrap();
    let sandbox = json!({
        "root": "{local_appdata}/automation_sandbox",
        "recent_file_limit": 5,
        "full_copy_sources": [],
        "refresh_on_change_sources": [],
        "passthrough": [],
        "sources": ["input_folder"]
    });
    fs::write(config.join("sandbox.json"), serde_json::to_string_pretty(&sandbox).unwrap()).unwrap();
    fs::write(config.join("automation_seasons.json"), r#"{"HOC": "SS27", "E2E": "AW27"}"#).unwrap();
    for (name, body) in scripts() {
        fs::write(other.join(format!("{name}.py")), body).unwrap();
    }
}

impl Fixture {
    /// Build the fake roots.
    pub fn new() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        let f = Fixture {
            prod_root: base.join("Automations-PRODUCTION"),
            dev_root: base.join("automations-dev"),
            sandbox: base.join("sandbox"),
            data_dir: base.join("data"),
            lock_dir: base.join("lock"),
            offline: base.join("offline"),
            share: base.join("share"),
            tmp,
        };
        fs::create_dir_all(f.share.join("inputs")).unwrap();
        fs::write(f.share.join("inputs").join("input.csv"), "a,b\n1,2\n").unwrap();
        write_root(&f.prod_root, &f.share, &f.offline);
        write_root(&f.dev_root, &f.share, &f.offline);
        f
    }

    /// Settings pointing at the fixture (API URL unused unless the fake
    /// system builds a client).
    pub fn settings(&self) -> Settings {
        Settings {
            production_root: self.prod_root.to_string_lossy().into_owned(),
            production_python: python().to_string_lossy().into_owned(),
            development_root: self.dev_root.to_string_lossy().into_owned(),
            development_python: python().to_string_lossy().into_owned(),
            sandbox_root: self.sandbox.to_string_lossy().into_owned(),
            data_dir: self.data_dir.to_string_lossy().into_owned(),
            api_url: "http://127.0.0.1:9".to_string(),
            production_wait_minutes: 0,
            ..Settings::default()
        }
    }

    /// Engine context with a fake system and the fixture lock folder. The
    /// API URL environment variable is ignored.
    pub fn ctx(&self, settings: Settings, system: Arc<FakeSystem>) -> Context {
        let env = |k: &str| std::env::var(k).ok();
        let resolved = settings.resolved_with(&env, None);
        Context::with(settings, resolved, LockDir::new(&self.lock_dir), system)
    }

    /// Lines of `events.jsonl`.
    pub fn events(&self) -> Vec<automon_core::events::RunEvent> {
        automon_core::events::EventLog::open(&self.data_dir).unwrap().read_all().unwrap()
    }
}

/// Fake machine: office apps, running automations, ROT documents and an
/// optional API key are all set by the test; closing only records the pid.
#[derive(Default)]
pub struct FakeSystem {
    pub apps: Mutex<Vec<OfficeApp>>,
    pub closed: Mutex<Vec<u32>>,
    pub running: Mutex<Vec<ProcInfo>>,
    pub pad: AtomicBool,
    pub docs: Mutex<Vec<PathBuf>>,
    pub api_key: Mutex<Option<String>>,
    pub api_calls: AtomicUsize,
}

impl FakeSystem {
    pub fn new() -> Arc<FakeSystem> {
        Arc::new(FakeSystem::default())
    }

    pub fn with_key(key: &str) -> Arc<FakeSystem> {
        let s = FakeSystem::default();
        *s.api_key.lock().unwrap() = Some(key.to_string());
        Arc::new(s)
    }

    pub fn add_app(&self, pid: u32, kind: AppKind, name: &str, state: AppState) {
        self.apps.lock().unwrap().push(OfficeApp { pid, name: name.to_string(), kind, state });
    }

    pub fn closed(&self) -> Vec<u32> {
        let mut c = self.closed.lock().unwrap().clone();
        c.sort();
        c
    }
}

impl System for FakeSystem {
    fn office_apps(&self, names: &[String], kind: AppKind) -> Vec<OfficeApp> {
        self.apps
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.kind == kind && names.iter().any(|n| n.eq_ignore_ascii_case(&a.name)))
            .cloned()
            .collect()
    }

    fn close_app(&self, pid: u32, _graceful: Duration) -> CloseOutcome {
        self.closed.lock().unwrap().push(pid);
        self.apps.lock().unwrap().retain(|a| a.pid != pid);
        CloseOutcome::Closed
    }

    fn running_automations(&self, _roots: &[PathBuf]) -> Vec<ProcInfo> {
        self.running.lock().unwrap().clone()
    }

    fn pad_robot_running(&self) -> bool {
        self.pad.load(Ordering::SeqCst)
    }

    fn open_documents(&self) -> Vec<PathBuf> {
        self.docs.lock().unwrap().clone()
    }

    fn api(&self, url: &str) -> Result<Box<dyn Api>, String> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        match self.api_key.lock().unwrap().clone() {
            Some(key) => {
                let mut client = ApiClient::new(url, &key);
                client.retry_delay = Duration::from_millis(10);
                Ok(Box::new(client))
            }
            None => Err("no API key (fake)".to_string()),
        }
    }

    fn pid_alive(&self, pid: u32) -> bool {
        pid == std::process::id()
    }
}

/// A local HTTP stub of the monitor API recording `(path, body)`.
pub struct StubApi {
    pub url: String,
    pub requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl StubApi {
    pub fn start() -> StubApi {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                thread::spawn(move || handle(stream, shared));
            }
        });
        StubApi { url, requests }
    }

    pub fn paths(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
    }
}

fn handle(stream: TcpStream, requests: Arc<Mutex<Vec<(String, String)>>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; length];
    let _ = reader.read_exact(&mut body);
    requests.lock().unwrap().push((path.clone(), String::from_utf8_lossy(&body).into_owned()));
    let reply = if path.ends_with("/start") { r#"{"run_id": "stub-run-1"}"# } else { r#"{"ok": true}"# };
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    let _ = stream.flush();
}

/// A local port nothing listens on.
pub fn unused_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}
