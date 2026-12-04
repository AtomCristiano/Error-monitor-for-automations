//! Run events (`events.jsonl`), running markers and the offline CSV fallback.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::mode::Mode;
use crate::result::RunStatus;

/// Event log file name in the data folder.
pub const EVENTS_FILE: &str = "events.jsonl";
/// Running marker folder in the data folder.
pub const RUNNING_DIR: &str = "running";
/// Offline CSV file name.
pub const OFFLINE_CSV_FILE: &str = "automon_run_events.csv";
/// Offline CSV header.
pub const OFFLINE_CSV_HEADER: &str = "time,automation,mode,status,exit_code,message,api_run_id,log";

/// Event source written by automon itself.
pub const SOURCE_AUTOMON: &str = "automon";
/// Event source for failures detected from a script's `error.txt`.
pub const SOURCE_ERROR_TXT: &str = "error.txt";

/// One finished run (or an `error.txt` detection).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunEvent {
    /// Unique event id (uuid).
    pub id: String,
    /// Automation id (file stem).
    pub automation_id: String,
    /// API name.
    pub api_name: String,
    /// Production or development (debug).
    pub mode: Mode,
    /// Final status.
    pub status: RunStatus,
    /// Message shown to the user.
    pub message: String,
    /// Python exit code, if it exited.
    pub exit_code: Option<i32>,
    /// Start time.
    pub started: DateTime<Local>,
    /// End time.
    pub finished: DateTime<Local>,
    /// Duration in seconds.
    pub duration_s: f64,
    /// Output log of the run.
    pub log_path: Option<PathBuf>,
    /// Run folder (result.json, resolved_paths.jsonl, log).
    pub run_dir: Option<PathBuf>,
    /// API run id, when the API knew the run.
    pub api_run_id: Option<String>,
    /// `"automon"` or `"error.txt"`.
    pub source: String,
    /// Inputs report summary (debug runs).
    pub inputs_summary: Option<String>,
    /// Excel guard summary (debug runs).
    pub excel_summary: Option<String>,
}

impl Default for RunEvent {
    fn default() -> Self {
        let now = Local::now();
        RunEvent {
            id: new_id(),
            automation_id: String::new(),
            api_name: String::new(),
            mode: Mode::Production,
            status: RunStatus::Failed,
            message: String::new(),
            exit_code: None,
            started: now,
            finished: now,
            duration_s: 0.0,
            log_path: None,
            run_dir: None,
            api_run_id: None,
            source: SOURCE_AUTOMON.to_string(),
            inputs_summary: None,
            excel_summary: None,
        }
    }
}

/// A new random id (uuid v4, simple form).
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Marker for a run in progress: `<data_dir>\running\<id>.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunningMarker {
    /// Run id (also the file stem).
    pub id: String,
    /// Automation id.
    pub automation_id: String,
    /// API name.
    #[serde(default)]
    pub api_name: String,
    /// Mode of the run.
    pub mode: Mode,
    /// Pid of the automon process that owns the run.
    pub pid: u32,
    /// Start time.
    pub started: DateTime<Local>,
    /// Timeout in seconds, if any.
    #[serde(default)]
    pub timeout_s: Option<f64>,
    /// Output log.
    #[serde(default)]
    pub log_path: Option<PathBuf>,
    /// Run folder (progress, commit gate and artifact log; see `runctl`).
    #[serde(default)]
    pub run_dir: Option<PathBuf>,
}

/// Append-only JSONL event log in the data folder.
#[derive(Clone, Debug)]
pub struct EventLog {
    data_dir: PathBuf,
}

impl EventLog {
    /// Use `data_dir` (created when missing).
    pub fn open(data_dir: &Path) -> io::Result<EventLog> {
        fs::create_dir_all(data_dir)?;
        Ok(EventLog { data_dir: data_dir.to_path_buf() })
    }

    /// The data folder.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// `<data_dir>\events.jsonl`.
    pub fn path(&self) -> PathBuf {
        self.data_dir.join(EVENTS_FILE)
    }

    /// Append one event as a JSON line (file opened per write, one write call).
    pub fn append(&self, event: &RunEvent) -> io::Result<()> {
        let mut line = serde_json::to_string(event).map_err(io::Error::other)?;
        line.push('\n');
        let mut file = OpenOptions::new().create(true).append(true).open(self.path())?;
        file.write_all(line.as_bytes())?;
        file.flush()
    }

    /// Every readable event, oldest first (malformed lines skipped).
    pub fn read_all(&self) -> io::Result<Vec<RunEvent>> {
        Ok(self.read_since(0)?.0)
    }

    /// Events in complete lines after byte `offset`, and the offset to pass
    /// next time. A file shorter than `offset` (truncated) is read from 0.
    pub fn read_since(&self, offset: u64) -> io::Result<(Vec<RunEvent>, u64)> {
        let mut file = match fs::File::open(self.path()) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => return Err(e),
        };
        let len = file.metadata()?.len();
        let start = if len < offset { 0 } else { offset };
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let events = bytes[..complete]
            .split(|b| *b == b'\n')
            .filter_map(|line| {
                let line = String::from_utf8_lossy(line);
                let line = line.trim().trim_start_matches('\u{feff}');
                if line.is_empty() {
                    None
                } else {
                    serde_json::from_str::<RunEvent>(line).ok()
                }
            })
            .collect();
        Ok((events, start + complete as u64))
    }

    fn running_dir(&self) -> PathBuf {
        self.data_dir.join(RUNNING_DIR)
    }

    /// Write the running marker of a run.
    pub fn write_running(&self, marker: &RunningMarker) -> io::Result<()> {
        crate::fsutil::write_json_atomic(&self.running_dir().join(format!("{}.json", marker.id)), marker)
    }

    /// Remove the running marker of a run (missing is fine).
    pub fn remove_running(&self, id: &str) -> io::Result<()> {
        match fs::remove_file(self.running_dir().join(format!("{id}.json"))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Runs in progress whose owner pid is alive according to `is_alive`
    /// (the caller supplies the process check), oldest first.
    pub fn running(&self, is_alive: &dyn Fn(u32) -> bool) -> Vec<RunningMarker> {
        let Ok(entries) = fs::read_dir(self.running_dir()) else { return Vec::new() };
        let mut markers: Vec<RunningMarker> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))
            .filter_map(|p| crate::fsutil::read_json_or_none::<RunningMarker>(&p))
            .filter(|m| is_alive(m.pid))
            .collect();
        markers.sort_by_key(|m| m.started);
        markers
    }
}

/// Quote a CSV field (RFC 4180).
fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Append an event to `<dir>\automon_run_events.csv` (created with a UTF-8
/// BOM and the header). Returns the CSV path.
pub fn append_offline_csv(dir: &Path, event: &RunEvent) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join(OFFLINE_CSV_FILE);
    let mut text = String::new();
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(f) => {
            text.push('\u{feff}');
            text.push_str(OFFLINE_CSV_HEADER);
            text.push_str("\r\n");
            f
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => OpenOptions::new().append(true).open(&path)?,
        Err(e) => return Err(e),
    };
    file.seek(SeekFrom::End(0))?;
    let fields = [
        event.finished.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        event.api_name.clone(),
        event.mode.to_string(),
        event.status.as_str().to_string(),
        event.exit_code.map(|c| c.to_string()).unwrap_or_default(),
        event.message.clone(),
        event.api_run_id.clone().unwrap_or_default(),
        event.log_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
    ];
    let row: Vec<String> = fields.iter().map(|f| csv_field(f)).collect();
    text.push_str(&row.join(","));
    text.push_str("\r\n");
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, message: &str) -> RunEvent {
        RunEvent {
            automation_id: name.to_string(),
            api_name: name.to_string(),
            message: message.to_string(),
            exit_code: Some(1),
            ..RunEvent::default()
        }
    }

    #[test]
    fn append_read_and_tail() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(&dir.path().join("data")).unwrap();
        assert!(log.read_all().unwrap().is_empty());
        log.append(&event("A", "one")).unwrap();
        let (first, offset) = log.read_since(0).unwrap();
        assert_eq!(first.len(), 1);
        log.append(&event("B", "two\nlines")).unwrap();
        // A partial line from a concurrent writer is not consumed.
        OpenOptions::new().append(true).open(log.path()).unwrap().write_all(b"{\"id\":").unwrap();
        let (next, offset2) = log.read_since(offset).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].message, "two\nlines");
        let (none, offset3) = log.read_since(offset2).unwrap();
        assert!(none.is_empty());
        assert_eq!(offset2, offset3);
        assert_eq!(log.read_all().unwrap().len(), 2);
        let back = &log.read_all().unwrap()[0];
        assert_eq!(back.status, RunStatus::Failed);
        assert_eq!(back.mode, Mode::Production);
        // Truncated file restarts from 0.
        fs::write(log.path(), "").unwrap();
        assert_eq!(log.read_since(offset3).unwrap(), (Vec::new(), 0));
    }

    #[test]
    fn running_markers_ignore_dead_pids() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path()).unwrap();
        let marker = |id: &str, pid| RunningMarker {
            id: id.to_string(),
            automation_id: "E2E".to_string(),
            api_name: "E2E".to_string(),
            mode: Mode::Development,
            pid,
            started: Local::now(),
            timeout_s: Some(3600.0),
            log_path: None,
            run_dir: None,
        };
        log.write_running(&marker("a", 1)).unwrap();
        log.write_running(&marker("b", 2)).unwrap();
        let alive = log.running(&|pid| pid == 2);
        assert_eq!(alive.len(), 1);
        assert_eq!(alive[0].id, "b");
        log.remove_running("b").unwrap();
        log.remove_running("b").unwrap();
        assert!(log.running(&|_| true).iter().all(|m| m.id == "a"));
    }

    #[test]
    fn offline_csv_has_bom_header_and_quoting() {
        let dir = tempfile::tempdir().unwrap();
        let path = append_offline_csv(dir.path(), &event("P7 TO TEMPLATES", "said \"no\", twice")).unwrap();
        append_offline_csv(dir.path(), &event("E2E", "plain")).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"\xEF\xBB\xBF"));
        let text = String::from_utf8(bytes[3..].to_vec()).unwrap();
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(lines[0], OFFLINE_CSV_HEADER);
        assert!(lines[1].contains(",P7 TO TEMPLATES,production,failed,1,\"said \"\"no\"\", twice\",,"));
        assert!(lines[2].contains(",E2E,production,failed,1,plain,,"));
        assert_eq!(text.matches('\u{feff}').count(), 0);
    }
}
