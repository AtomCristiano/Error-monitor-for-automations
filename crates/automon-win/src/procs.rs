//! Process listing, automation detection, Office/SAP application state and
//! closing.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, ERROR_INVALID_PARAMETER, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow,
    IsWindowVisible, PostMessageW, WM_CLOSE,
};

const STILL_ACTIVE: u32 = 259;

/// Window classes that identify an Excel or SAP GUI main window even when the
/// window has no title.
pub const KNOWN_WINDOW_CLASSES: &[&str] = &["XLMAIN", "SAP_FRONTEND_SESSION", "SAP_FRONTEND"];

/// One running process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcInfo {
    /// Process id.
    pub pid: u32,
    /// Parent process id, when known.
    pub parent: Option<u32>,
    /// Image name, e.g. `python.exe`.
    pub name: String,
    /// Full executable path, when readable.
    pub exe: Option<PathBuf>,
    /// Command line split into arguments (empty when unreadable).
    pub cmdline: Vec<String>,
    /// Working directory, when readable (used to resolve relative `.py` paths).
    pub cwd: Option<PathBuf>,
    /// Start time in seconds since the Unix epoch (0 when unknown).
    pub start_time: u64,
}

impl ProcInfo {
    /// The command line joined with spaces (for display and matching).
    pub fn command_line(&self) -> String {
        self.cmdline.join(" ")
    }
}

/// All processes with command line, exe and working directory (sysinfo),
/// sorted by pid.
pub fn list() -> Vec<ProcInfo> {
    snapshot(true)
}

fn snapshot(details: bool) -> Vec<ProcInfo> {
    let mut sys = System::new();
    let kind = if details {
        ProcessRefreshKind::new()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
    } else {
        ProcessRefreshKind::new()
    };
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    let mut out: Vec<ProcInfo> = sys
        .processes()
        .values()
        .map(|p| ProcInfo {
            pid: p.pid().as_u32(),
            parent: p.parent().map(|pp| pp.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            exe: p.exe().map(Path::to_path_buf),
            cmdline: p.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect(),
            cwd: p.cwd().map(Path::to_path_buf).filter(|c| !c.as_os_str().is_empty()),
            start_time: p.start_time(),
        })
        .collect();
    out.sort_by_key(|p| p.pid);
    out
}

/// Python processes running an automation: `python*.exe` whose command line
/// has `-m automations.` or a `.py` file under one of `roots`. Excludes the
/// current process.
pub fn running_automations(roots: &[PathBuf]) -> Vec<ProcInfo> {
    match_automations(&list(), roots, std::process::id())
}

/// Pure matcher behind [`running_automations`]: the entries of `procs` that
/// are automation processes, excluding `exclude_pid`.
pub fn match_automations(procs: &[ProcInfo], roots: &[PathBuf], exclude_pid: u32) -> Vec<ProcInfo> {
    procs
        .iter()
        .filter(|p| p.pid != exclude_pid && is_automation_process(p, roots))
        .cloned()
        .collect()
}

/// Whether one process is a Python automation (see [`running_automations`]).
pub fn is_automation_process(p: &ProcInfo, roots: &[PathBuf]) -> bool {
    let name = p.name.to_ascii_lowercase();
    if !(name.starts_with("python") && name.ends_with(".exe")) {
        return false;
    }
    let joined = p.command_line().to_ascii_lowercase();
    if joined.contains("-m automations.") || joined.contains("-mautomations.") {
        return true;
    }
    let roots: Vec<String> = roots.iter().map(|r| normalize(r)).filter(|r| !r.is_empty()).collect();
    p.cmdline.iter().any(|arg| {
        let arg = arg.trim_matches('"');
        if !arg.to_ascii_lowercase().ends_with(".py") {
            return false;
        }
        let path = Path::new(arg);
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(cwd) = &p.cwd {
            cwd.join(path)
        } else {
            return false;
        };
        let full = normalize(&full);
        roots.iter().any(|r| full.starts_with(&format!("{r}\\")))
    })
}

/// Lower-case, backslash-separated, without `\\?\` prefix, `.`/`..`
/// segments or trailing separator.
fn normalize(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    let unc = s.starts_with(r"\\");
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("\\");
    let joined = if unc { format!(r"\\{joined}") } else { joined };
    joined.to_lowercase()
}

/// Whether Power Automate Desktop's robot (`PAD.Robot.exe`) is running.
pub fn pad_robot_running() -> bool {
    snapshot(false)
        .iter()
        .any(|p| p.name.eq_ignore_ascii_case("PAD.Robot.exe"))
}

/// Application family for [`office_apps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppKind {
    /// Microsoft Excel.
    Excel,
    /// SAP GUI / SAP Logon and helpers.
    Sap,
}

/// Window state of an application process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppState {
    /// No visible window (background/leftover instance); safe to close.
    Zombie(String),
    /// Visible, responsive windows (titles).
    Visible(Vec<String>),
    /// At least one visible window is not responding (titles).
    Hung(Vec<String>),
}

/// A running Excel or SAP process and its window state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficeApp {
    /// Process id.
    pub pid: u32,
    /// Image name.
    pub name: String,
    /// Family it was queried as.
    pub kind: AppKind,
    /// Window state.
    pub state: AppState,
}

impl OfficeApp {
    /// Whether the process has no visible window.
    pub fn is_zombie(&self) -> bool {
        matches!(self.state, AppState::Zombie(_))
    }
}

#[derive(Debug, Clone)]
struct WindowInfo {
    hwnd: isize,
    pid: u32,
    visible: bool,
    title: String,
    class: String,
}

impl WindowInfo {
    /// A visible top-level window a user would see: it has a title or a
    /// known Excel/SAP class.
    fn is_relevant(&self) -> bool {
        self.visible
            && (!self.title.trim().is_empty()
                || KNOWN_WINDOW_CLASSES.iter().any(|c| self.class.eq_ignore_ascii_case(c)))
    }

    fn label(&self) -> String {
        if self.title.trim().is_empty() {
            format!("[{}]", self.class)
        } else {
            self.title.clone()
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut core::ffi::c_void)
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the &mut Vec passed by `top_level_windows`.
    let out = &mut *(lparam.0 as *mut Vec<WindowInfo>);
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let visible = IsWindowVisible(hwnd).as_bool();
    let mut buf = [0u16; 512];
    let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
    let title = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
    let class = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    out.push(WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        visible,
        title,
        class,
    });
    BOOL(1)
}

fn top_level_windows() -> Vec<WindowInfo> {
    let mut out: Vec<WindowInfo> = Vec::new();
    // SAFETY: the callback only runs during this call and only touches `out`.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut out as *mut Vec<WindowInfo> as isize));
    }
    out
}

/// Processes whose image name is in `names` (case-insensitive), with their
/// window state: no relevant visible top-level window = `Zombie("no visible
/// window")`, any visible window hung (`IsHungAppWindow`) = `Hung`, else
/// `Visible`.
pub fn office_apps(names: &[String], kind: AppKind) -> Vec<OfficeApp> {
    let wanted: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let procs: Vec<ProcInfo> = snapshot(false)
        .into_iter()
        .filter(|p| wanted.contains(&p.name.to_ascii_lowercase()))
        .collect();
    if procs.is_empty() {
        return Vec::new();
    }
    let windows = top_level_windows();
    procs
        .into_iter()
        .map(|p| {
            let own: Vec<&WindowInfo> = windows
                .iter()
                .filter(|w| w.pid == p.pid && w.is_relevant())
                .collect();
            let titles: Vec<String> = own.iter().map(|w| w.label()).collect();
            // SAFETY: plain query on a window handle; stale handles return FALSE.
            let hung = own.iter().any(|w| unsafe { IsHungAppWindow(w.hwnd()).as_bool() });
            let state = if own.is_empty() {
                AppState::Zombie("no visible window".to_string())
            } else if hung {
                AppState::Hung(titles)
            } else {
                AppState::Visible(titles)
            };
            OfficeApp {
                pid: p.pid,
                name: p.name,
                kind,
                state,
            }
        })
        .collect()
}

/// Result of [`close`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    /// The process did not exist (or had already exited).
    NotRunning,
    /// It exited after `WM_CLOSE`.
    Closed,
    /// It had to be terminated.
    Terminated,
    /// It could not be closed (access denied, still running, ...).
    Failed(String),
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn has_exited(h: HANDLE) -> bool {
    let mut code = 0u32;
    // SAFETY: valid process handle with query rights.
    unsafe { GetExitCodeProcess(h, &mut code).is_ok() && code != STILL_ACTIVE }
}

fn wait_handle(h: HANDLE, timeout: Duration) -> bool {
    let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    // SAFETY: valid process handle with SYNCHRONIZE.
    unsafe { WaitForSingleObject(h, ms) == WAIT_OBJECT_0 }
}

/// Close a process: post `WM_CLOSE` to its visible top-level windows, wait
/// up to `graceful`, then `TerminateProcess` (exit code 1). Without visible
/// windows it is terminated right away. Refuses the current process.
pub fn close(pid: u32, graceful: Duration) -> CloseOutcome {
    if pid == 0 || pid == std::process::id() {
        return CloseOutcome::Failed(format!("refusing to close pid {pid}"));
    }
    // SAFETY: plain OpenProcess; the handle is owned by OwnedHandle.
    let handle = match unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    } {
        Ok(h) => OwnedHandle(h),
        Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return CloseOutcome::NotRunning,
        Err(e) => return CloseOutcome::Failed(format!("OpenProcess({pid}): {e}")),
    };
    if has_exited(handle.0) {
        return CloseOutcome::NotRunning;
    }
    let targets: Vec<WindowInfo> = top_level_windows()
        .into_iter()
        .filter(|w| w.pid == pid && w.visible)
        .collect();
    let mut posted = false;
    for w in &targets {
        // SAFETY: posting a message to a (possibly stale) window handle is harmless.
        if unsafe { PostMessageW(w.hwnd(), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok() {
            posted = true;
        }
    }
    if posted && wait_handle(handle.0, graceful) {
        return CloseOutcome::Closed;
    }
    terminate_handle(handle.0, pid)
}

fn terminate_handle(h: HANDLE, pid: u32) -> CloseOutcome {
    // SAFETY: valid handle with PROCESS_TERMINATE.
    if let Err(e) = unsafe { TerminateProcess(h, 1) } {
        if has_exited(h) {
            return CloseOutcome::Closed;
        }
        return CloseOutcome::Failed(format!("TerminateProcess({pid}): {e}"));
    }
    if wait_handle(h, Duration::from_secs(5)) {
        CloseOutcome::Terminated
    } else {
        CloseOutcome::Failed(format!("pid {pid} still running after TerminateProcess"))
    }
}

/// Terminate a process immediately (no `WM_CLOSE`).
pub fn terminate(pid: u32) -> CloseOutcome {
    if pid == 0 || pid == std::process::id() {
        return CloseOutcome::Failed(format!("refusing to terminate pid {pid}"));
    }
    // SAFETY: see `close`.
    let handle = match unsafe {
        OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    } {
        Ok(h) => OwnedHandle(h),
        Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return CloseOutcome::NotRunning,
        Err(e) => return CloseOutcome::Failed(format!("OpenProcess({pid}): {e}")),
    };
    if has_exited(handle.0) {
        return CloseOutcome::NotRunning;
    }
    terminate_handle(handle.0, pid)
}

/// Pure helper: pids of all descendants of `root` in `procs` (breadth-first),
/// following parent links. A child must not be older than its parent, which
/// guards against reused parent pids.
pub fn descendants(procs: &[ProcInfo], root: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([root]);
    let mut queue: VecDeque<(u32, u64)> = VecDeque::new();
    let root_start = procs.iter().find(|p| p.pid == root).map(|p| p.start_time).unwrap_or(0);
    queue.push_back((root, root_start));
    while let Some((pid, start)) = queue.pop_front() {
        for p in procs {
            if p.parent == Some(pid) && p.start_time >= start && seen.insert(p.pid) {
                out.push(p.pid);
                queue.push_back((p.pid, p.start_time));
            }
        }
    }
    out
}

/// Terminate `root` and all its descendants (found through parent links
/// before killing anything). Returns how many processes were terminated.
/// Used when a child could not be put in a Job Object.
pub fn kill_tree(root: u32) -> usize {
    let tree = descendants(&snapshot(false), root);
    std::iter::once(root)
        .chain(tree)
        .filter(|pid| terminate(*pid) == CloseOutcome::Terminated)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, name: &str, cmd: &[&str]) -> ProcInfo {
        ProcInfo {
            pid,
            parent: None,
            name: name.into(),
            exe: None,
            cmdline: cmd.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            start_time: 0,
        }
    }

    #[test]
    fn list_contains_current_process() {
        let me = std::process::id();
        let procs = list();
        let mine = procs.iter().find(|p| p.pid == me).expect("own pid listed");
        assert!(mine.name.to_ascii_lowercase().ends_with(".exe"));
        assert!(!mine.cmdline.is_empty());
    }

    #[test]
    fn automation_matcher() {
        let roots = vec![PathBuf::from(r"C:\Prod\code_production")];
        let mut rel = proc(6, "python.exe", &["python", r"automations\other\X.py"]);
        rel.cwd = Some(PathBuf::from(r"c:\prod\CODE_PRODUCTION"));
        let procs = vec![
            proc(1, "python.exe", &[r"C:\x\python.exe", "-m", "automations.sap.E2E"]),
            proc(2, "pythonw.exe", &["pythonw", r"C:/PROD/code_production/automations/other/HOC.py"]),
            proc(3, "python.exe", &["python", r"C:\Other\automations\other\HOC.py"]),
            proc(4, "notepad.exe", &["notepad", "-m", "automations.sap.E2E"]),
            proc(5, "python.exe", &["python", "-m", "pip", "list"]),
            rel,
            proc(7, "python3.12.exe", &["python3.12", r"C:\Prod\code_production\..\code_production\a.py"]),
            proc(8, "python.exe", &["python", "-m", "automations.other.HOC"]),
            proc(9, "python.exe", &["python", r"C:\Prod\code_production_old\a.py"]),
        ];
        let got: Vec<u32> = match_automations(&procs, &roots, 8).iter().map(|p| p.pid).collect();
        assert_eq!(got, vec![1, 2, 6, 7]);
    }

    #[test]
    fn descendants_follow_parent_links() {
        let mut a = proc(10, "cmd.exe", &[]);
        a.start_time = 100;
        let mut b = proc(11, "ping.exe", &[]);
        b.parent = Some(10);
        b.start_time = 101;
        let mut c = proc(12, "conhost.exe", &[]);
        c.parent = Some(11);
        c.start_time = 102;
        let mut stale = proc(13, "old.exe", &[]);
        stale.parent = Some(10);
        stale.start_time = 50; // older than pid 10: reused parent pid
        let procs = vec![a, b, c, stale];
        assert_eq!(descendants(&procs, 10), vec![11, 12]);
        assert!(descendants(&procs, 99).is_empty());
    }

    #[test]
    fn office_apps_runs() {
        let names = vec!["excel.exe".to_string(), "saplogon.exe".to_string()];
        let apps = office_apps(&names, AppKind::Excel);
        for a in apps {
            assert_eq!(a.kind, AppKind::Excel);
        }
        let _ = pad_robot_running();
    }

    #[test]
    fn close_refuses_self_and_reports_missing() {
        assert!(matches!(close(std::process::id(), Duration::ZERO), CloseOutcome::Failed(_)));
        // Pids are small multiples of 4; this one is far outside the range.
        assert_eq!(terminate(0xFFFF_FFF1), CloseOutcome::NotRunning);
    }
}
