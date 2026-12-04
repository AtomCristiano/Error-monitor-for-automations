//! Script results (`result.json`) and run classification.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Final status of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    /// The script reported success.
    Completed,
    /// The script ended without finishing its work.
    Incomplete,
    /// The script or the launch failed.
    Failed,
    /// The user cancelled the run before it wrote to the database; its files
    /// were removed and the run was dropped from the monitor.
    Cancelled,
}

impl RunStatus {
    /// `"completed"`, `"incomplete"`, `"failed"` or `"cancelled"`.
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Completed => "completed",
            RunStatus::Incomplete => "incomplete",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
        }
    }

    /// Process exit code of `automon run`: 0 completed, 2 incomplete,
    /// 1 failed, 3 cancelled.
    pub fn exit_code(self) -> i32 {
        match self {
            RunStatus::Completed => 0,
            RunStatus::Incomplete => 2,
            RunStatus::Failed => 1,
            RunStatus::Cancelled => 3,
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RunStatus::Completed => "Completed",
            RunStatus::Incomplete => "Incomplete",
            RunStatus::Failed => "Failed",
            RunStatus::Cancelled => "Cancelled",
        })
    }
}

/// Contents of `result.json` written by the Python side.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalResult {
    /// Reported status.
    pub status: RunStatus,
    /// Reported message.
    #[serde(default)]
    pub message: String,
    /// ISO time of the report.
    #[serde(default)]
    pub time: Option<String>,
    /// API run id the script used, if any.
    #[serde(default)]
    pub run_id: Option<String>,
}

impl LocalResult {
    /// Read `result.json`; `None` when missing or malformed.
    pub fn read(path: &Path) -> Option<LocalResult> {
        crate::fsutil::read_json_or_none(path)
    }
}

/// Number of stderr lines used when there is no `error.txt`.
pub const STDERR_TAIL_LINES: usize = 40;

/// Hours formatted without needless decimals (`8`, `23.5`, `0.25`).
pub fn format_hours(duration: Duration) -> String {
    let hours = duration.as_secs_f64() / 3600.0;
    let text = format!("{hours:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Classify a finished run.
///
/// Timeout → Failed "Timeout error after X h"; a local result → its status
/// and message; no result and a non-zero (or unknown) exit → Failed
/// "Exit code N: <error.txt or last 40 stderr lines>"; no result and exit 0
/// → Incomplete "Script ended without reporting a result".
pub fn classify(
    local: Option<&LocalResult>,
    exit_code: Option<i32>,
    timed_out: bool,
    timeout: Duration,
    stderr_tail: &[String],
    error_txt: Option<&str>,
) -> (RunStatus, String) {
    if timed_out {
        return (RunStatus::Failed, format!("Timeout error after {} h", format_hours(timeout)));
    }
    if let Some(local) = local {
        return (local.status, local.message.clone());
    }
    match exit_code {
        Some(0) => (RunStatus::Incomplete, "Script ended without reporting a result".to_string()),
        code => {
            let label = match code {
                Some(n) => format!("Exit code {n}"),
                None => "Exit code unknown".to_string(),
            };
            let detail = error_txt
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let start = stderr_tail.len().saturating_sub(STDERR_TAIL_LINES);
                    stderr_tail[start..].join("\n").trim().to_string()
                });
            if detail.is_empty() {
                (RunStatus::Failed, label)
            } else {
                (RunStatus::Failed, format!("{label}: {detail}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_result_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        assert!(LocalResult::read(&path).is_none());
        std::fs::write(&path, r#"{"status": "incomplete", "message": "2 left", "time": "2026-01-01T10:00:00", "run_id": null}"#).unwrap();
        let r = LocalResult::read(&path).unwrap();
        assert_eq!(r.status, RunStatus::Incomplete);
        assert_eq!(r.message, "2 left");
        assert_eq!(r.run_id, None);
        std::fs::write(&path, r#"{"status": "weird"}"#).unwrap();
        assert!(LocalResult::read(&path).is_none());
    }

    #[test]
    fn classification_rules() {
        let h8 = Duration::from_secs(8 * 3600);
        let ok = LocalResult { status: RunStatus::Completed, message: "done".into(), time: None, run_id: None };
        assert_eq!(classify(Some(&ok), Some(1), true, h8, &[], None), (RunStatus::Failed, "Timeout error after 8 h".into()));
        assert_eq!(
            classify(None, None, true, Duration::from_secs(84_600), &[], None).1,
            "Timeout error after 23.5 h"
        );
        assert_eq!(classify(Some(&ok), Some(1), false, h8, &[], None), (RunStatus::Completed, "done".into()));
        assert_eq!(
            classify(None, Some(0), false, h8, &[], None),
            (RunStatus::Incomplete, "Script ended without reporting a result".into())
        );
        assert_eq!(
            classify(None, Some(3), false, h8, &["x".into()], Some(" Traceback: boom \n")),
            (RunStatus::Failed, "Exit code 3: Traceback: boom".into())
        );
        let lines: Vec<String> = (0..50).map(|i| format!("l{i}")).collect();
        let (_, msg) = classify(None, Some(1), false, h8, &lines, Some("  "));
        assert!(msg.starts_with("Exit code 1: l10\n") && msg.ends_with("l49"));
        assert_eq!(classify(None, None, false, h8, &[], None).1, "Exit code unknown");
        assert_eq!(RunStatus::Incomplete.exit_code(), 2);
        assert_eq!(RunStatus::Failed.to_string(), "Failed");
    }
}
