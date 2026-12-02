//! Machine-wide run lock shared by production and debug runs.
//!
//! The lock is the file `run.lock` opened with share mode 0 and kept open for
//! the whole run. Windows closes the handle when the process exits (even when
//! it crashes or is killed), so a dead holder never leaves the lock taken.
//! Holder details live next to it in `run.lock.json`; they are only reported
//! while the lock file is really held.
//!
//! A production run that finds a debug run holding the lock asks it to stop
//! with [`request_yield`] (file `yield.request`); the debug run polls
//! [`yield_requested`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

/// Lock file name inside the lock directory.
pub const LOCK_FILE: &str = "run.lock";
/// Holder information file name inside the lock directory.
pub const INFO_FILE: &str = "run.lock.json";
/// Yield request file name inside the lock directory.
pub const YIELD_FILE: &str = "yield.request";

const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;
const POLL_INTERVAL: Duration = Duration::from_millis(1000);

/// Kind of run holding the machine lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockKind {
    /// Headless production run (`automon run <ID>`).
    Production,
    /// Debug run started from the window or `automon run <ID> --dev`.
    Debug,
    /// The lock is held but its holder file is missing or unreadable.
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for LockKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LockKind::Production => "production",
            LockKind::Debug => "debug",
            LockKind::Unknown => "unknown",
        })
    }
}

/// Contents of `run.lock.json`: who holds the lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    /// Production or debug.
    pub kind: LockKind,
    /// Automation id (or any label) of the holder.
    #[serde(default)]
    pub automation: String,
    /// Process id of the holder (0 when unknown).
    #[serde(default)]
    pub pid: u32,
    /// When the lock was acquired (`None` when unknown).
    #[serde(default)]
    pub started: Option<DateTime<Local>>,
}

impl LockInfo {
    fn unknown() -> Self {
        LockInfo {
            kind: LockKind::Unknown,
            automation: String::new(),
            pid: 0,
            started: None,
        }
    }
}

/// A lock directory. [`LockDir::default_location`] is the machine-wide one;
/// [`LockDir::new`] / [`MachineLock::with_dir`] take any directory (tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockDir {
    dir: PathBuf,
}

impl LockDir {
    /// Lock directory at an explicit path (created on demand).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        LockDir { dir: dir.into() }
    }

    /// `C:\ProgramData\automon` (or `%ProgramData%\automon`) when it can be
    /// created, otherwise `%LOCALAPPDATA%\automon`.
    pub fn default_location() -> Self {
        LockDir::new(default_dir())
    }

    /// The directory path.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// Full path of `run.lock`.
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(LOCK_FILE)
    }

    /// Full path of `run.lock.json`.
    pub fn info_path(&self) -> PathBuf {
        self.dir.join(INFO_FILE)
    }

    /// Full path of `yield.request`.
    pub fn yield_path(&self) -> PathBuf {
        self.dir.join(YIELD_FILE)
    }

    /// Try to take the lock once. `Ok(None)` when someone else holds it.
    ///
    /// On success the holder file is written and any old yield request is
    /// cleared (a yield request always targets the current holder).
    pub fn try_acquire(&self, kind: LockKind, automation: &str) -> io::Result<Option<MachineLock>> {
        fs::create_dir_all(&self.dir)?;
        let lock_path = self.lock_path();
        let file = match open_exclusive(&lock_path, true) {
            Ok(f) => f,
            Err(e) if is_sharing_violation(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let info = LockInfo {
            kind,
            automation: automation.to_string(),
            pid: std::process::id(),
            started: Some(Local::now()),
        };
        // Best effort: the lock itself is the handle; the JSON is informative.
        let _ = write_info(&self.info_path(), &info);
        let _ = self.clear_yield();
        Ok(Some(MachineLock {
            dir: self.clone(),
            info,
            _file: file,
        }))
    }

    /// Poll [`LockDir::try_acquire`] every second until it succeeds or
    /// `timeout` elapses (`Ok(None)`). `on_wait` is called before every wait
    /// with the current holder (if known), e.g. to call [`LockDir::request_yield`]
    /// when a debug run holds the lock.
    pub fn acquire_waiting(
        &self,
        kind: LockKind,
        automation: &str,
        timeout: Duration,
        mut on_wait: impl FnMut(Option<&LockInfo>),
    ) -> io::Result<Option<MachineLock>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(lock) = self.try_acquire(kind, automation)? {
                return Ok(Some(lock));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let holder = self.holder();
            on_wait(holder.as_ref());
            std::thread::sleep(POLL_INTERVAL.min(deadline - now));
        }
    }

    /// Current holder, only when `run.lock` is really held by an open handle.
    /// A held lock whose JSON cannot be read reports [`LockKind::Unknown`].
    pub fn holder(&self) -> Option<LockInfo> {
        match open_exclusive(&self.lock_path(), false) {
            // Not held (we briefly held it ourselves; the handle closes here).
            Ok(_probe) => None,
            Err(e) if is_sharing_violation(&e) => {
                // The holder writes its JSON right after taking the lock.
                for attempt in 0..5 {
                    if let Some(info) = read_info(&self.info_path()) {
                        return Some(info);
                    }
                    if attempt < 4 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Some(LockInfo::unknown())
            }
            Err(_) => None,
        }
    }

    /// Ask the current holder to stop (creates `yield.request`).
    pub fn request_yield(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let text = format!(
            "{{\"pid\": {}, \"time\": \"{}\"}}\n",
            std::process::id(),
            Local::now().to_rfc3339()
        );
        fs::write(self.yield_path(), text)
    }

    /// Whether a yield request exists.
    pub fn yield_requested(&self) -> bool {
        self.yield_path().exists()
    }

    /// Remove a yield request (no error when there is none).
    pub fn clear_yield(&self) -> io::Result<()> {
        match fs::remove_file(self.yield_path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

impl Default for LockDir {
    fn default() -> Self {
        LockDir::default_location()
    }
}

/// The held machine lock. Released when dropped (and by Windows when the
/// process dies).
#[derive(Debug)]
pub struct MachineLock {
    dir: LockDir,
    info: LockInfo,
    // Dropped after `Drop::drop` removed the JSON, so nobody else can take
    // the lock before the JSON is gone.
    _file: File,
}

impl MachineLock {
    /// Lock directory at an explicit path (tests, alternative setups).
    pub fn with_dir(dir: impl Into<PathBuf>) -> LockDir {
        LockDir::new(dir)
    }

    /// Try once to take the machine-wide lock (see [`LockDir::try_acquire`]).
    pub fn try_acquire(kind: LockKind, automation: &str) -> io::Result<Option<MachineLock>> {
        LockDir::default_location().try_acquire(kind, automation)
    }

    /// Wait for the machine-wide lock (see [`LockDir::acquire_waiting`]).
    pub fn acquire_waiting(
        kind: LockKind,
        automation: &str,
        timeout: Duration,
        on_wait: impl FnMut(Option<&LockInfo>),
    ) -> io::Result<Option<MachineLock>> {
        LockDir::default_location().acquire_waiting(kind, automation, timeout, on_wait)
    }

    /// Holder of the machine-wide lock, only when it is really held.
    pub fn holder() -> Option<LockInfo> {
        LockDir::default_location().holder()
    }

    /// Ask the holder of the machine-wide lock to stop.
    pub fn request_yield() -> io::Result<()> {
        LockDir::default_location().request_yield()
    }

    /// Whether a yield request exists for the machine-wide lock.
    pub fn yield_requested() -> bool {
        LockDir::default_location().yield_requested()
    }

    /// Remove a yield request for the machine-wide lock.
    pub fn clear_yield() -> io::Result<()> {
        LockDir::default_location().clear_yield()
    }

    /// What was written to `run.lock.json`.
    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    /// The directory this lock lives in (use it for yield checks).
    pub fn dir(&self) -> &LockDir {
        &self.dir
    }

    /// Whether someone asked this holder to yield.
    pub fn is_yield_requested(&self) -> bool {
        self.dir.yield_requested()
    }
}

impl Drop for MachineLock {
    fn drop(&mut self) {
        // Still holding the handle here, so removing the JSON cannot race
        // with the next holder's write.
        let _ = fs::remove_file(self.dir.info_path());
    }
}

/// Holder of the machine-wide lock (same as [`MachineLock::holder`]).
pub fn holder() -> Option<LockInfo> {
    MachineLock::holder()
}

/// Ask the holder of the machine-wide lock to stop (same as [`MachineLock::request_yield`]).
pub fn request_yield() -> io::Result<()> {
    MachineLock::request_yield()
}

/// Whether a yield request exists (same as [`MachineLock::yield_requested`]).
pub fn yield_requested() -> bool {
    MachineLock::yield_requested()
}

/// Remove a yield request (same as [`MachineLock::clear_yield`]).
pub fn clear_yield() -> io::Result<()> {
    MachineLock::clear_yield()
}

/// Machine-wide lock directory: `%ProgramData%\automon` when it can be
/// created, otherwise `%LOCALAPPDATA%\automon`.
pub fn default_dir() -> PathBuf {
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let primary = program_data.join("automon");
    if fs::create_dir_all(&primary).is_ok() {
        return primary;
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("automon")
}

fn open_exclusive(path: &Path, create: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).share_mode(0);
    if create {
        // `create` needs write access in std; fall back to read-only when the
        // file exists but belongs to another user.
        let mut write_opts = opts.clone();
        write_opts.write(true).create(true);
        match write_opts.open(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && path.exists() => {}
            other => return other,
        }
    }
    opts.open(path)
}

fn is_sharing_violation(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION))
}

fn write_info(path: &Path, info: &LockInfo) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(serde_json::to_string_pretty(info)?.as_bytes())?;
        f.flush()?;
    }
    fs::rename(&tmp, path)
}

fn read_info(path: &Path) -> Option<LockInfo> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_held_and_released_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = MachineLock::with_dir(tmp.path());
        assert!(dir.holder().is_none());

        let lock = dir.try_acquire(LockKind::Debug, "E2E").unwrap().expect("lock");
        assert_eq!(lock.info().kind, LockKind::Debug);

        // Second attempt (same process, separate handle) sees it as held.
        assert!(dir.try_acquire(LockKind::Production, "HOC").unwrap().is_none());
        let h = dir.holder().expect("holder while held");
        assert_eq!(h.kind, LockKind::Debug);
        assert_eq!(h.automation, "E2E");
        assert_eq!(h.pid, std::process::id());
        assert!(h.started.is_some());

        drop(lock);
        assert!(dir.holder().is_none());
        assert!(!dir.info_path().exists());
        let again = dir.try_acquire(LockKind::Production, "HOC").unwrap();
        assert!(again.is_some());
    }

    #[test]
    fn stale_json_without_held_lock_is_not_a_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = LockDir::new(tmp.path());
        fs::write(dir.lock_path(), b"").unwrap();
        write_info(
            &dir.info_path(),
            &LockInfo {
                kind: LockKind::Production,
                automation: "X".into(),
                pid: 1,
                started: None,
            },
        )
        .unwrap();
        assert!(dir.holder().is_none());
    }

    #[test]
    fn acquire_waiting_times_out_and_reports_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = LockDir::new(tmp.path());
        let _held = dir.try_acquire(LockKind::Debug, "A").unwrap().unwrap();
        let mut seen = Vec::new();
        let got = dir
            .acquire_waiting(LockKind::Production, "B", Duration::from_millis(300), |h| {
                seen.push(h.map(|i| i.kind));
            })
            .unwrap();
        assert!(got.is_none());
        assert_eq!(seen.first(), Some(&Some(LockKind::Debug)));
    }

    #[test]
    fn acquire_waiting_gets_free_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = LockDir::new(tmp.path());
        let got = dir
            .acquire_waiting(LockKind::Production, "B", Duration::from_secs(1), |_| {})
            .unwrap();
        assert!(got.is_some());
    }

    #[test]
    fn yield_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = LockDir::new(tmp.path().join("sub"));
        assert!(!dir.yield_requested());
        dir.clear_yield().unwrap();
        dir.request_yield().unwrap();
        assert!(dir.yield_requested());
        let lock = dir.try_acquire(LockKind::Debug, "A").unwrap().unwrap();
        // Acquiring clears an old request.
        assert!(!lock.is_yield_requested());
        dir.request_yield().unwrap();
        assert!(lock.is_yield_requested());
        dir.clear_yield().unwrap();
        assert!(!dir.yield_requested());
    }

    #[test]
    fn unknown_kind_deserializes() {
        let info: LockInfo = serde_json::from_str(r#"{"kind":"other","pid":5}"#).unwrap();
        assert_eq!(info.kind, LockKind::Unknown);
        let info: LockInfo =
            serde_json::from_str(r#"{"kind":"production","automation":"E2E","pid":5,"started":null}"#)
                .unwrap();
        assert_eq!(info.kind, LockKind::Production);
    }
}
