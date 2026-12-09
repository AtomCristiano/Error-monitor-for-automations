//! Run control shared with `automations/core/run_control.py`: progress,
//! the commit gate that decides whether a run can still be cancelled, and
//! the artifact log used to undo a cancelled run.
//!
//! Files in the run folder (paths passed to Python in environment variables):
//! - `progress.json`: `{"total", "done", "unit", "label", "run_id",
//!   "cancellable", "time"}`, rewritten atomically by Python. `cancellable`
//!   is false for scripts that only report progress (no commit gate or
//!   artifact log); a missing value means true.
//! - `commit.gate`: created exclusively by whoever decides first. Python
//!   writes `commit` right before its first database or KPI write; automon
//!   writes `cancel` when the user cancels. The loser reads the winner's word.
//! - `artifacts.jsonl`: one line per path Python is about to create or
//!   overwrite, written before the change:
//!   `{"op":"file","path":..,"backup":..|null}`, `{"op":"dir","path":..}`,
//!   `{"op":"lock","path":..,"owner":..}`. Backups live in `backup\`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Environment variable: path of `progress.json`.
pub const PROGRESS_ENV: &str = "AUTOMATION_PROGRESS_FILE";
/// Environment variable: path of `artifacts.jsonl`.
pub const ARTIFACTS_ENV: &str = "AUTOMATION_ARTIFACTS_FILE";
/// Environment variable: path of `commit.gate`.
pub const GATE_ENV: &str = "AUTOMATION_COMMIT_GATE";

const PROGRESS_FILE: &str = "progress.json";
const ARTIFACTS_FILE: &str = "artifacts.jsonl";
const GATE_FILE: &str = "commit.gate";
const GATE_CANCEL: &str = "cancel";

/// The run-control files of one run folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunFiles {
    /// `progress.json`.
    pub progress: PathBuf,
    /// `artifacts.jsonl`.
    pub artifacts: PathBuf,
    /// `commit.gate`.
    pub gate: PathBuf,
}

impl RunFiles {
    /// Files of `run_dir`.
    pub fn in_dir(run_dir: &Path) -> RunFiles {
        RunFiles {
            progress: run_dir.join(PROGRESS_FILE),
            artifacts: run_dir.join(ARTIFACTS_FILE),
            gate: run_dir.join(GATE_FILE),
        }
    }

    /// Environment variables for the Python child.
    pub fn env(&self) -> Vec<(String, String)> {
        [(PROGRESS_ENV, &self.progress), (ARTIFACTS_ENV, &self.artifacts), (GATE_ENV, &self.gate)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned()))
            .collect()
    }

    /// Progress reported by the script, if any.
    pub fn progress(&self) -> Option<Progress> {
        crate::fsutil::read_json_or_none(&self.progress)
    }

    /// State of the commit gate.
    pub fn gate(&self) -> GateState {
        gate_state(&self.gate)
    }
}

/// Progress reported by a script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// Items to process (`None` while the script is still counting).
    #[serde(default)]
    pub total: Option<u64>,
    /// Items processed.
    #[serde(default)]
    pub done: u64,
    /// What an item is (`articles`).
    #[serde(default)]
    pub unit: String,
    /// What the script is doing now.
    #[serde(default)]
    pub label: String,
    /// API run id the script uses (also when it started its own run).
    #[serde(default)]
    pub run_id: Option<String>,
    /// Whether the script honours the commit gate and records its artifacts,
    /// so the run can be cancelled (false: progress only).
    #[serde(default = "default_true")]
    pub cancellable: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Progress {
    fn default() -> Progress {
        Progress { total: None, done: 0, unit: String::new(), label: String::new(), run_id: None, cancellable: true }
    }
}

impl Progress {
    /// Fraction done in `0..=1` (`None` without a total).
    pub fn fraction(&self) -> Option<f32> {
        match self.total {
            Some(0) => Some(1.0),
            Some(total) => Some((self.done.min(total) as f32) / (total as f32)),
            None => None,
        }
    }
}

/// Who won the commit gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateState {
    /// Nobody yet: the run can still be cancelled.
    Open,
    /// The script started writing to the database (reason given by it).
    Committed(String),
    /// The run was cancelled.
    Cancelled,
}

/// Read the gate file.
pub fn gate_state(gate: &Path) -> GateState {
    match fs::read_to_string(gate) {
        Err(_) => GateState::Open,
        Ok(text) => parse_gate(&text),
    }
}

fn parse_gate(text: &str) -> GateState {
    let mut lines = text.lines();
    let word = lines.next().unwrap_or("").trim().to_ascii_lowercase();
    if word == GATE_CANCEL {
        GateState::Cancelled
    } else {
        // Anything else (also a half-written file) counts as committed: never
        // undo a run that may have written to the database.
        GateState::Committed(lines.collect::<Vec<_>>().join(" ").trim().to_string())
    }
}

/// Try to cancel: create the gate with `cancel`. Returns [`GateState::Cancelled`]
/// when this call (or an earlier one) won, [`GateState::Committed`] when the
/// script already started writing.
pub fn request_cancel(gate: &Path) -> io::Result<GateState> {
    match OpenOptions::new().write(true).create_new(true).open(gate) {
        Ok(mut file) => {
            file.write_all(format!("{GATE_CANCEL}\n").as_bytes())?;
            file.sync_all()?;
            Ok(GateState::Cancelled)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // The winner may still be writing its word; give it a moment.
            for _ in 0..20 {
                if fs::read_to_string(gate).is_ok_and(|t| !t.trim().is_empty()) {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Ok(gate_state(gate))
        }
        Err(e) => Err(e),
    }
}

/// One change Python announced before making it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Artifact {
    /// A file created (`backup` = null) or overwritten (copy of the old one).
    File {
        /// Target path.
        path: PathBuf,
        /// Copy of the previous content.
        #[serde(default)]
        backup: Option<PathBuf>,
    },
    /// A folder that did not exist.
    Dir {
        /// Folder path.
        path: PathBuf,
    },
    /// A lock file the script owns while its content starts with `owner - `.
    Lock {
        /// Lock path.
        path: PathBuf,
        /// Owner name written in the lock.
        owner: String,
    },
}

/// Read `artifacts.jsonl` (malformed lines are skipped).
pub fn read_artifacts(path: &Path) -> Vec<Artifact> {
    fs::read_to_string(path)
        .map(|text| text.lines().filter_map(|line| serde_json::from_str(line.trim()).ok()).collect())
        .unwrap_or_default()
}

/// What [`undo`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UndoReport {
    /// Files deleted.
    pub deleted: usize,
    /// Files put back from their backup.
    pub restored: usize,
    /// Empty folders removed.
    pub dirs_removed: usize,
    /// Lock files released.
    pub locks_released: usize,
    /// Folders kept because something else is in them.
    pub dirs_kept: Vec<PathBuf>,
    /// Problems (path: error).
    pub errors: Vec<String>,
}

impl UndoReport {
    /// One-line summary.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "{} file(s) deleted, {} restored, {} folder(s) removed",
            self.deleted, self.restored, self.dirs_removed
        );
        if self.locks_released > 0 {
            text.push_str(&format!(", {} lock(s) released", self.locks_released));
        }
        if !self.errors.is_empty() {
            text.push_str(&format!(", {} problem(s)", self.errors.len()));
        }
        text
    }
}

/// Retry `op` while it fails (files may stay locked for a moment after the
/// script or Excel was killed).
fn retry(attempts: u32, delay: Duration, mut op: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut last = Ok(());
    for attempt in 0..attempts.max(1) {
        last = op();
        if last.is_ok() {
            break;
        }
        if attempt + 1 < attempts {
            thread::sleep(delay);
        }
    }
    last
}

/// Undo `artifacts` in reverse order: delete created files, restore
/// overwritten ones, remove created folders when empty and release owned
/// locks. Relative paths are ignored; folders are never deleted with content.
pub fn undo(artifacts: &[Artifact], attempts: u32, delay: Duration) -> UndoReport {
    let mut report = UndoReport::default();
    for artifact in artifacts.iter().rev() {
        match artifact {
            Artifact::File { path, .. } | Artifact::Dir { path } | Artifact::Lock { path, .. }
                if !path.is_absolute() =>
            {
                report.errors.push(format!("{}: not an absolute path, left alone", path.display()));
            }
            Artifact::File { path, backup: Some(backup) } => {
                let result = retry(attempts, delay, || crate::fsutil::copy_file_atomic(backup, path));
                match result {
                    Ok(()) => report.restored += 1,
                    Err(e) => report.errors.push(format!("{}: could not restore from {}: {e}", path.display(), backup.display())),
                }
            }
            Artifact::File { path, backup: None } => {
                if !path.is_file() {
                    continue;
                }
                match retry(attempts, delay, || fs::remove_file(path)) {
                    Ok(()) => report.deleted += 1,
                    Err(e) => report.errors.push(format!("{}: could not delete: {e}", path.display())),
                }
            }
            Artifact::Dir { path } => {
                if !path.is_dir() {
                    continue;
                }
                let empty = fs::read_dir(path).map(|mut d| d.next().is_none()).unwrap_or(false);
                if !empty {
                    report.dirs_kept.push(path.clone());
                    continue;
                }
                match retry(attempts, delay, || fs::remove_dir(path)) {
                    Ok(()) => report.dirs_removed += 1,
                    Err(e) => report.errors.push(format!("{}: could not remove folder: {e}", path.display())),
                }
            }
            Artifact::Lock { path, owner } => {
                let owned = fs::read_to_string(path)
                    .map(|t| t.trim_start_matches('\u{feff}').trim_start().starts_with(&format!("{owner} - ")))
                    .unwrap_or(false);
                if owned {
                    match fs::remove_file(path) {
                        Ok(()) => report.locks_released += 1,
                        Err(e) => report.errors.push(format!("{}: could not release lock: {e}", path.display())),
                    }
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(a: &Artifact) -> String {
        serde_json::to_string(a).unwrap()
    }

    #[test]
    fn gate_first_writer_wins() {
        let dir = tempfile::tempdir().unwrap();
        let files = RunFiles::in_dir(dir.path());
        assert_eq!(files.gate(), GateState::Open);
        assert_eq!(request_cancel(&files.gate).unwrap(), GateState::Cancelled);
        assert_eq!(request_cancel(&files.gate).unwrap(), GateState::Cancelled);

        let other = tempfile::tempdir().unwrap();
        let gate = other.path().join(GATE_FILE);
        fs::write(&gate, "commit\nHOC_logdata write\n").unwrap();
        assert_eq!(request_cancel(&gate).unwrap(), GateState::Committed("HOC_logdata write".into()));
        // An unreadable word never counts as cancelled.
        assert!(matches!(parse_gate("???"), GateState::Committed(_)));
    }

    #[test]
    fn progress_reads_and_fraction() {
        let dir = tempfile::tempdir().unwrap();
        let files = RunFiles::in_dir(dir.path());
        assert!(files.progress().is_none());
        fs::write(&files.progress, r#"{"total": 4, "done": 1, "unit": "articles", "label": "123456", "run_id": "r1"}"#)
            .unwrap();
        let p = files.progress().unwrap();
        assert_eq!(p.fraction(), Some(0.25));
        assert_eq!(p.run_id.as_deref(), Some("r1"));
        assert!(p.cancellable, "a missing flag keeps the cancel contract");
        fs::write(&files.progress, r#"{"total": null, "done": 0, "unit": "exports", "cancellable": false}"#).unwrap();
        let p = files.progress().unwrap();
        assert!(!p.cancellable);
        assert_eq!(p.fraction(), None);
        assert_eq!(Progress { total: None, ..Progress::default() }.fraction(), None);
        assert_eq!(Progress { total: Some(0), ..Progress::default() }.fraction(), Some(1.0));
        let env = files.env();
        assert_eq!(env.len(), 3);
        assert!(env.iter().any(|(k, _)| k == GATE_ENV));
    }

    #[test]
    fn undo_deletes_restores_and_keeps_foreign_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let out = root.join("out");
        let nested = out.join("PTEI");
        let created = nested.join("new.xlsm");
        let overwritten = root.join("existing.xlsx");
        let backup = root.join("backup").join("1_existing.xlsx");
        let kept_dir = root.join("shared");
        let lock = root.join("excel.lock");
        let foreign_lock = root.join("other.lock");

        fs::create_dir_all(&nested).unwrap();
        fs::write(&created, "new").unwrap();
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, "old").unwrap();
        fs::write(&overwritten, "changed").unwrap();
        fs::create_dir_all(&kept_dir).unwrap();
        fs::write(kept_dir.join("someone_else.txt"), "x").unwrap();
        fs::write(&lock, "HOC TO TEMPLATES - automation start\n").unwrap();
        fs::write(&foreign_lock, "P7 TO TEMPLATES - automation start\n").unwrap();

        let artifacts = vec![
            Artifact::Dir { path: out.clone() },
            Artifact::Dir { path: nested.clone() },
            Artifact::Dir { path: kept_dir.clone() },
            Artifact::File { path: created.clone(), backup: None },
            Artifact::File { path: overwritten.clone(), backup: Some(backup.clone()) },
            Artifact::File { path: root.join("never_made.xlsx"), backup: None },
            Artifact::Lock { path: lock.clone(), owner: "HOC TO TEMPLATES".into() },
            Artifact::Lock { path: foreign_lock.clone(), owner: "HOC TO TEMPLATES".into() },
            Artifact::File { path: PathBuf::from("relative.txt"), backup: None },
        ];
        let log = root.join(ARTIFACTS_FILE);
        let text: String = artifacts.iter().map(|a| line(a) + "\n").collect::<String>() + "not json\n";
        fs::write(&log, text).unwrap();
        let read = read_artifacts(&log);
        assert_eq!(read, artifacts);

        let report = undo(&read, 1, Duration::ZERO);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.restored, 1);
        assert_eq!(report.dirs_removed, 2);
        assert_eq!(report.locks_released, 1);
        assert_eq!(report.dirs_kept, vec![kept_dir.clone()]);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(!out.exists());
        assert_eq!(fs::read_to_string(&overwritten).unwrap(), "old");
        assert!(kept_dir.join("someone_else.txt").exists());
        assert!(!lock.exists());
        assert!(foreign_lock.exists());
        assert!(report.summary().starts_with("1 file(s) deleted, 1 restored, 2 folder(s) removed"));
    }
}
