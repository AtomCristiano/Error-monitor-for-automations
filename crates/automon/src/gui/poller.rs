//! Background thread that tails `events.jsonl`, lists running markers and
//! watches the production `error.txt` files, so the UI thread never touches
//! the disk for monitoring.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use automon_core::api::truncate_chars;
use automon_core::events::{self, EventLog, RunEvent, RunningMarker};
use automon_core::runctl::{GateState, Progress, RunFiles};
use automon_core::{Mode, RunStatus};
use chrono::Local;
use eframe::egui;

use crate::engine::System;

/// What the poller reports.
pub enum PollUpdate {
    /// New events; `reset` = the data folder changed, replace the list.
    Events { events: Vec<RunEvent>, reset: bool },
    /// Runs in progress.
    Running(Vec<RunningRun>),
}

/// A run in progress with what its script reports.
#[derive(Clone, Debug)]
pub struct RunningRun {
    /// The running marker.
    pub marker: RunningMarker,
    /// Progress from `progress.json` (scripts that support it).
    pub progress: Option<Progress>,
    /// Commit gate: whether the run can still be cancelled.
    pub gate: GateState,
}

impl RunningRun {
    fn read(marker: RunningMarker) -> RunningRun {
        let files = marker.run_dir.as_deref().map(RunFiles::in_dir);
        RunningRun {
            progress: files.as_ref().and_then(RunFiles::progress),
            gate: files.as_ref().map(RunFiles::gate).unwrap_or(GateState::Open),
            marker,
        }
    }

    /// Commit gate file, when the run has a run folder.
    pub fn gate_path(&self) -> Option<PathBuf> {
        self.marker.run_dir.as_deref().map(|d| RunFiles::in_dir(d).gate)
    }
}

/// Folders the poller watches (changed when settings are saved).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollConfig {
    /// Data folder with `events.jsonl` and `running\`.
    pub data_dir: PathBuf,
    /// Production root whose `automations\{other,sap}\error.txt` are watched.
    pub production_root: PathBuf,
}

/// Handle owned by the UI.
pub struct Poller {
    rx: Receiver<PollUpdate>,
    config: Arc<Mutex<PollConfig>>,
}

impl Poller {
    /// Start the thread.
    pub fn start(config: PollConfig, system: Arc<dyn System>, ctx: egui::Context) -> Poller {
        let (tx, rx) = mpsc::channel();
        let config = Arc::new(Mutex::new(config));
        let shared = Arc::clone(&config);
        thread::Builder::new()
            .name("automon-poller".into())
            .spawn(move || poll_loop(shared, system, tx, ctx))
            .expect("spawn poller thread");
        Poller { rx, config }
    }

    /// Change the watched folders.
    pub fn set_config(&self, config: PollConfig) {
        if let Ok(mut c) = self.config.lock() {
            *c = config;
        }
    }

    /// Updates received since the last call.
    pub fn drain(&self) -> Vec<PollUpdate> {
        self.rx.try_iter().collect()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    hash: u64,
}

fn stamp(path: &Path) -> Option<(Stamp, String)> {
    let bytes = fs::read(path).ok()?;
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    Some((Stamp { len: bytes.len() as u64, hash: h.finish() }, String::from_utf8_lossy(&bytes).trim().to_string()))
}

/// Watches `error.txt` files: content present at the first scan is the
/// baseline; later new or changed non-empty content is reported.
struct ErrorWatch {
    root: PathBuf,
    seen: HashMap<PathBuf, Option<Stamp>>,
}

impl ErrorWatch {
    fn new(root: PathBuf) -> ErrorWatch {
        let mut w = ErrorWatch { root, seen: HashMap::new() };
        for path in w.files() {
            let s = stamp(&path).map(|(s, _)| s);
            w.seen.insert(path, s);
        }
        w
    }

    fn files(&self) -> Vec<PathBuf> {
        if self.root.as_os_str().is_empty() {
            return Vec::new();
        }
        ["other", "sap"].iter().map(|c| self.root.join("automations").join(c).join("error.txt")).collect()
    }

    fn scan(&mut self) -> Vec<(PathBuf, String)> {
        let mut found = Vec::new();
        for path in self.files() {
            let current = stamp(&path);
            let previous = self.seen.get(&path).cloned().flatten();
            let changed = current.as_ref().map(|(s, _)| Some(s) != previous.as_ref()).unwrap_or(false);
            if changed {
                if let Some((_, text)) = &current {
                    if !text.is_empty() {
                        found.push((path.clone(), text.clone()));
                    }
                }
            }
            self.seen.insert(path, current.map(|(s, _)| s));
        }
        found
    }
}

fn error_event(path: &Path, text: &str) -> RunEvent {
    let category = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let now = Local::now();
    RunEvent {
        automation_id: format!("error.txt ({category})"),
        api_name: format!("error.txt ({category})"),
        mode: Mode::Production,
        status: RunStatus::Failed,
        message: truncate_chars(text, 4000),
        started: now,
        finished: now,
        log_path: Some(path.to_path_buf()),
        source: events::SOURCE_ERROR_TXT.to_string(),
        ..RunEvent::default()
    }
}

fn poll_loop(config: Arc<Mutex<PollConfig>>, system: Arc<dyn System>, tx: Sender<PollUpdate>, ctx: egui::Context) {
    let mut current: Option<PollConfig> = None;
    let mut offset = 0u64;
    let mut watch: Option<ErrorWatch> = None;
    let mut last_error_scan = Instant::now() - Duration::from_secs(10);
    let mut last_running: Option<Vec<String>> = None;
    loop {
        let cfg = match config.lock() {
            Ok(c) => c.clone(),
            Err(_) => return,
        };
        let mut reset = false;
        if current.as_ref() != Some(&cfg) {
            if current.as_ref().map(|c| &c.data_dir) != Some(&cfg.data_dir) {
                offset = 0;
                reset = true;
                last_running = None;
            }
            if current.as_ref().map(|c| &c.production_root) != Some(&cfg.production_root) {
                watch = Some(ErrorWatch::new(cfg.production_root.clone()));
            }
            current = Some(cfg.clone());
        }
        let mut changed = false;
        if let Ok(log) = EventLog::open(&cfg.data_dir) {
            if last_error_scan.elapsed() >= Duration::from_secs(3) {
                last_error_scan = Instant::now();
                if let Some(w) = watch.as_mut() {
                    for (path, text) in w.scan() {
                        let _ = log.append(&error_event(&path, &text));
                    }
                }
            }
            if let Ok((events, next)) = log.read_since(offset) {
                if next < offset {
                    reset = true;
                }
                offset = next;
                if !events.is_empty() || reset {
                    changed = true;
                    if tx.send(PollUpdate::Events { events, reset }).is_err() {
                        return;
                    }
                }
            }
            let running = log.running(&|pid| system.pid_alive(pid));
            let ids: Vec<String> = running.iter().map(|m| m.id.clone()).collect();
            if last_running.as_ref() != Some(&ids) || !running.is_empty() {
                last_running = Some(ids);
                changed = true;
                let running = running.into_iter().map(RunningRun::read).collect();
                if tx.send(PollUpdate::Running(running)).is_err() {
                    return;
                }
            }
        }
        if changed {
            ctx.request_repaint();
        }
        thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_watch_reports_only_new_content() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("automations").join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("error.txt"), "old crash").unwrap();
        let mut w = ErrorWatch::new(dir.path().to_path_buf());
        assert!(w.scan().is_empty());
        fs::write(other.join("error.txt"), "new crash").unwrap();
        let found = w.scan();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, "new crash");
        assert!(w.scan().is_empty());
        let e = error_event(&found[0].0, &found[0].1);
        assert_eq!(e.source, events::SOURCE_ERROR_TXT);
        assert_eq!(e.status, RunStatus::Failed);
    }
}
