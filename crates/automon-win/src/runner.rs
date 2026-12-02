//! Child process runner: Job Object containment, hidden console, captured
//! stdout/stderr (log file + channel), timeout and whole-tree kill.
//!
//! The child is started with `std::process::Command` (`CREATE_NO_WINDOW`) and
//! assigned to a fresh Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
//! right after spawning. There is a tiny window between `CreateProcess` and
//! `AssignProcessToJobObject` in which a grandchild started by the child would
//! escape the job; for `python -m ...` this cannot happen in practice (the
//! interpreter needs far longer to start than the assignment takes).
//!
//! If automon itself runs inside a job that forbids nesting (some Power
//! Automate setups), the assignment fails; the child then runs without a job
//! ([`RunningJob::job_assigned`] is `false`) and [`RunningJob::kill`] falls back
//! to killing the process tree found through parent links.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
};

use crate::procs;

/// Number of stderr lines kept for [`RunningJob::stderr_tail`].
pub const STDERR_TAIL_LINES: usize = 200;
const STILL_ACTIVE: u32 = 259;
const READER_DRAIN: Duration = Duration::from_secs(3);

/// What to run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandSpec {
    /// Executable (e.g. the venv `python.exe`).
    pub program: PathBuf,
    /// Arguments (e.g. `["-m", "automations.sap.E2E"]`).
    pub args: Vec<String>,
    /// Working directory; empty = inherit automon's.
    pub cwd: PathBuf,
    /// Extra environment variables (added to automon's environment).
    pub env: Vec<(String, String)>,
}

/// One line of child output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    /// `true` for stderr, `false` for stdout.
    pub stderr: bool,
    /// The line without its line ending (lossy UTF-8).
    pub text: String,
}

/// Owned Job Object handle stored as an integer so [`RunningJob`] is
/// `Send + Sync`.
#[derive(Debug)]
struct JobHandle(isize);

impl JobHandle {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut core::ffi::c_void)
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        // SAFETY: owned handle from CreateJobObjectW, closed once. With
        // KILL_ON_JOB_CLOSE this terminates whatever is still in the job.
        unsafe {
            let _ = CloseHandle(self.handle());
        }
    }
}

#[derive(Debug, Default)]
struct Shared {
    tail: Mutex<VecDeque<String>>,
    readers_done: AtomicUsize,
}

/// A running child process (and its descendants, via the Job Object).
///
/// All methods take `&self`, so the job can be shared (`Arc`) between a
/// waiting thread and a thread that may call [`RunningJob::kill`].
/// Dropping it closes the job, which kills anything still running in it.
#[derive(Debug)]
pub struct RunningJob {
    child: Child,
    pid: u32,
    job: Option<JobHandle>,
    job_error: Option<String>,
    shared: Arc<Shared>,
    exit_code: OnceLock<i32>,
    log_path: PathBuf,
    started: Instant,
}

impl RunningJob {
    /// Start `spec` with hidden console, piped stdout/stderr and a Job Object
    /// (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`). Every output line is appended to
    /// `log_path` (created with its parent folders, opened in append mode) as
    /// `[out] text` / `[err] text` and sent to `tx` (send errors are ignored).
    pub fn spawn(spec: &CommandSpec, log_path: &Path, tx: Sender<OutputLine>) -> io::Result<RunningJob> {
        Self::spawn_impl(spec, log_path, tx, true)
    }

    fn spawn_impl(
        spec: &CommandSpec,
        log_path: &Path,
        tx: Sender<OutputLine>,
        use_job: bool,
    ) -> io::Result<RunningJob> {
        if let Some(parent) = log_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let log = Arc::new(Mutex::new(
            OpenOptions::new().create(true).append(true).open(log_path)?,
        ));

        let (job, mut job_error) = if use_job {
            match create_job() {
                Ok(j) => (Some(j), None),
                Err(e) => (None, Some(format!("CreateJobObject: {e}"))),
            }
        } else {
            (None, Some("job disabled".to_string()))
        };

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW.0);
        if !spec.cwd.as_os_str().is_empty() {
            cmd.current_dir(&spec.cwd);
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();

        let job = match job {
            Some(j) => {
                let ph = HANDLE(child.as_raw_handle());
                // SAFETY: both handles are valid and owned by us.
                match unsafe { AssignProcessToJobObject(j.handle(), ph) } {
                    Ok(()) => Some(j),
                    Err(e) => {
                        job_error = Some(format!("AssignProcessToJobObject: {e}"));
                        None
                    }
                }
            }
            None => None,
        };

        let shared = Arc::new(Shared::default());
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut readers = 0;
        if let Some(out) = stdout {
            spawn_reader(out, false, log.clone(), tx.clone(), shared.clone());
            readers += 1;
        }
        if let Some(err) = stderr {
            spawn_reader(err, true, log, tx, shared.clone());
            readers += 1;
        }
        // Count missing pipes as already drained.
        shared.readers_done.fetch_add(2 - readers, Ordering::SeqCst);

        Ok(RunningJob {
            child,
            pid,
            job,
            job_error,
            shared,
            exit_code: OnceLock::new(),
            log_path: log_path.to_path_buf(),
            started: Instant::now(),
        })
    }

    fn process_handle(&self) -> HANDLE {
        HANDLE(self.child.as_raw_handle())
    }

    /// Process id of the direct child.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the child is contained in the Job Object. `false` means the
    /// assignment failed (see [`RunningJob::job_error`]) and [`RunningJob::kill`]
    /// uses the parent-link tree kill instead.
    pub fn job_assigned(&self) -> bool {
        self.job.is_some()
    }

    /// Why the child is not in a Job Object, if it is not.
    pub fn job_error(&self) -> Option<&str> {
        self.job_error.as_deref()
    }

    /// The log file lines are appended to.
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Time since spawn.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Exit code if the child has exited (non-blocking).
    pub fn exit_code(&self) -> Option<i32> {
        if let Some(c) = self.exit_code.get() {
            return Some(*c);
        }
        let mut code = 0u32;
        // SAFETY: the Child owns a valid process handle.
        let ok = unsafe { GetExitCodeProcess(self.process_handle(), &mut code) }.is_ok();
        if ok && code != STILL_ACTIVE {
            return Some(*self.exit_code.get_or_init(|| code as i32));
        }
        None
    }

    /// Whether the child is still running.
    pub fn is_running(&self) -> bool {
        self.exit_code().is_none()
    }

    /// Wait up to `timeout` for the child to exit. Returns its exit code, or
    /// `None` on timeout. After exit, waits up to 3 s for the output readers
    /// so [`RunningJob::stderr_tail`] is complete.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<i32> {
        if let Some(c) = self.exit_code.get() {
            return Some(*c);
        }
        let deadline = Instant::now().checked_add(timeout);
        loop {
            let left = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => Duration::from_secs(3600),
            };
            let ms = left.as_millis().min(3_600_000) as u32;
            // SAFETY: valid process handle.
            let r = unsafe { WaitForSingleObject(self.process_handle(), ms) };
            if r == WAIT_OBJECT_0 {
                let code = self.exit_code();
                self.drain_readers(READER_DRAIN);
                return code;
            }
            if let Some(d) = deadline {
                if Instant::now() >= d {
                    return self.exit_code();
                }
            }
        }
    }

    /// Terminate the whole job (child and descendants). Without a job, kills
    /// the process tree found through parent links. Waits up to 5 s for the
    /// child to exit.
    pub fn kill(&self) -> io::Result<()> {
        let mut result = Ok(());
        let mut tree_needed = self.job.is_none();
        if let Some(job) = &self.job {
            // SAFETY: valid job handle.
            if let Err(e) = unsafe { TerminateJobObject(job.handle(), 1) } {
                result = Err(io::Error::other(format!("TerminateJobObject: {e}")));
                tree_needed = true;
            }
        }
        if tree_needed {
            procs::kill_tree(self.pid);
            if self.exit_code().is_none() {
                // SAFETY: valid process handle with terminate rights (we created it).
                let _ = unsafe { TerminateProcess(self.process_handle(), 1) };
            }
            result = Ok(());
        }
        // SAFETY: valid process handle.
        unsafe {
            WaitForSingleObject(self.process_handle(), 5000);
        }
        if self.exit_code().is_none() {
            return Err(io::Error::other(format!("pid {} still running after kill", self.pid)));
        }
        self.drain_readers(READER_DRAIN);
        result
    }

    /// Last stderr lines (at most [`STDERR_TAIL_LINES`]), oldest first.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.shared
            .tail
            .lock()
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether both output pipes reached end of file.
    pub fn output_finished(&self) -> bool {
        self.shared.readers_done.load(Ordering::SeqCst) >= 2
    }

    fn drain_readers(&self, max: Duration) {
        let deadline = Instant::now() + max;
        while !self.output_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn create_job() -> windows::core::Result<JobHandle> {
    // SAFETY: plain Win32 calls; the handle is owned by JobHandle.
    unsafe {
        let h = CreateJobObjectW(None, PCWSTR::null())?;
        let job = JobHandle(h.0 as isize);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.handle(),
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )?;
        Ok(job)
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    pipe: R,
    stderr: bool,
    log: Arc<Mutex<File>>,
    tx: Sender<OutputLine>,
    shared: Arc<Shared>,
) {
    std::thread::spawn(move || {
        let prefix = if stderr { "[err] " } else { "[out] " };
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            while matches!(buf.last(), Some(b'\n' | b'\r')) {
                buf.pop();
            }
            let text = String::from_utf8_lossy(&buf).into_owned();
            if let Ok(mut f) = log.lock() {
                let _ = writeln!(f, "{prefix}{text}");
            }
            if stderr {
                if let Ok(mut tail) = shared.tail.lock() {
                    if tail.len() >= STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(text.clone());
                }
            }
            let _ = tx.send(OutputLine { stderr, text });
        }
        if let Ok(mut f) = log.lock() {
            let _ = f.flush();
        }
        shared.readers_done.fetch_add(1, Ordering::SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn cmd(args: &[&str]) -> CommandSpec {
        CommandSpec {
            program: PathBuf::from("cmd"),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: PathBuf::new(),
            env: Vec::new(),
        }
    }

    #[test]
    fn echo_output_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("logs").join("run.log");
        let (tx, rx) = mpsc::channel();
        let mut spec = cmd(&["/c", "echo hello %AUTOMON_TEST_VAR%"]);
        spec.env.push(("AUTOMON_TEST_VAR".into(), "world".into()));
        spec.cwd = tmp.path().to_path_buf();
        let job = RunningJob::spawn(&spec, &log, tx).unwrap();
        assert!(job.job_assigned(), "job error: {:?}", job.job_error());
        assert_eq!(job.wait_timeout(Duration::from_secs(20)), Some(0));
        assert!(job.output_finished());
        let lines: Vec<OutputLine> = rx.try_iter().collect();
        assert_eq!(
            lines,
            vec![OutputLine { stderr: false, text: "hello world".into() }]
        );
        drop(job);
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("[out] hello world"), "{text}");
    }

    #[test]
    fn stderr_tail_and_nonzero_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("run.log");
        let (tx, rx) = mpsc::channel();
        let spec = cmd(&["/c", "echo oops 1>&2 & echo fine & exit /b 3"]);
        let job = RunningJob::spawn(&spec, &log, tx).unwrap();
        assert_eq!(job.wait_timeout(Duration::from_secs(20)), Some(3));
        assert_eq!(job.exit_code(), Some(3));
        let tail = job.stderr_tail();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].trim(), "oops");
        let lines: Vec<OutputLine> = rx.try_iter().collect();
        assert!(lines.iter().any(|l| l.stderr && l.text.trim() == "oops"));
        assert!(lines.iter().any(|l| !l.stderr && l.text.trim() == "fine"));
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("[err] oops"), "{text}");
    }

    #[test]
    fn missing_program_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let spec = CommandSpec {
            program: tmp.path().join("does_not_exist.exe"),
            ..Default::default()
        };
        assert!(RunningJob::spawn(&spec, &tmp.path().join("x.log"), tx).is_err());
    }

    fn find_child(parent: u32, name: &str) -> Option<procs::ProcInfo> {
        for _ in 0..50 {
            if let Some(p) = procs::list()
                .into_iter()
                .find(|p| p.parent == Some(parent) && p.name.eq_ignore_ascii_case(name))
            {
                return Some(p);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    fn gone(p: &procs::ProcInfo) -> bool {
        for _ in 0..50 {
            let alive = procs::list()
                .iter()
                .any(|q| q.pid == p.pid && q.start_time == p.start_time);
            if !alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn timeout_kills_tree(use_job: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let spec = cmd(&["/c", "ping -n 30 127.0.0.1"]);
        let job = RunningJob::spawn_impl(&spec, &tmp.path().join("p.log"), tx, use_job).unwrap();
        assert_eq!(job.job_assigned(), use_job, "job error: {:?}", job.job_error());
        let ping = find_child(job.pid(), "PING.EXE").expect("ping grandchild started");
        let started = Instant::now();
        assert_eq!(job.wait_timeout(Duration::from_millis(500)), None);
        assert!(started.elapsed() >= Duration::from_millis(450));
        assert!(job.is_running());
        job.kill().unwrap();
        assert!(!job.is_running());
        assert_eq!(job.exit_code(), Some(1));
        assert!(gone(&ping), "ping grandchild {} survived", ping.pid);
    }

    #[test]
    fn timeout_and_kill_whole_job() {
        timeout_kills_tree(true);
    }

    #[test]
    fn kill_without_job_uses_tree_fallback() {
        timeout_kills_tree(false);
    }
}
