//! Real machine implementation of [`crate::engine::System`] and small Win32
//! helpers (console attach, opening files in their default program).

use std::path::{Path, PathBuf};
use std::time::Duration;

use automon_core::api::ApiClient;
use automon_win::procs::{self, AppKind, CloseOutcome, OfficeApp, ProcInfo};
use automon_win::{credential, rot};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::engine::{Api, System};

const STILL_ACTIVE: u32 = 259;

/// The real machine: automon-win process/ROT/credential functions and the
/// monitor API client.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealSystem;

impl System for RealSystem {
    fn office_apps(&self, names: &[String], kind: AppKind) -> Vec<OfficeApp> {
        procs::office_apps(names, kind)
    }

    fn close_app(&self, pid: u32, graceful: Duration) -> CloseOutcome {
        procs::close(pid, graceful)
    }

    fn running_automations(&self, roots: &[PathBuf]) -> Vec<ProcInfo> {
        procs::running_automations(roots)
    }

    fn pad_robot_running(&self) -> bool {
        procs::pad_robot_running()
    }

    fn open_documents(&self) -> Vec<PathBuf> {
        rot::open_documents()
    }

    fn api(&self, url: &str) -> Result<Box<dyn Api>, String> {
        match credential::read_api_key() {
            Some(key) => Ok(Box::new(ApiClient::new(url, &key))),
            None => Err(format!(
                "no API key in Windows Credential Manager ({} / {})",
                credential::SERVICE,
                credential::USERNAME
            )),
        }
    }

    fn pid_alive(&self, pid: u32) -> bool {
        pid_alive(pid)
    }
}

/// Whether a process with this id is running.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    // SAFETY: plain query; the handle is closed below.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE;
        let _ = CloseHandle(handle);
        alive
    }
}

fn has_handle(which: STD_HANDLE) -> bool {
    // SAFETY: GetStdHandle only reads the process parameters.
    match unsafe { GetStdHandle(which) } {
        Ok(h) => !h.is_invalid() && !h.0.is_null(),
        Err(_) => false,
    }
}

/// Attach to the parent's console (GUI-subsystem exe started from a shell)
/// so CLI output is visible. Redirected handles (pipes, files) are kept.
pub fn attach_parent_console() {
    let has_out = has_handle(STD_OUTPUT_HANDLE);
    let has_err = has_handle(STD_ERROR_HANDLE);
    if has_out && has_err {
        return;
    }
    // SAFETY: plain Win32 calls; the console handle is owned by the process
    // for its lifetime (set as std handle).
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        let handle: HANDLE = match CreateFileW(
            &HSTRING::from("CONOUT$"),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        if !has_out {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
        }
        if !has_err {
            let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
}

/// Open a file or folder with its default program (`ShellExecuteW "open"`).
pub fn open_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("Not found: {}", path.display()));
    }
    let file = HSTRING::from(path.as_os_str());
    // SAFETY: valid null-terminated strings that outlive the call.
    let result = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &file, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("Could not open {} (code {})", path.display(), result.0 as isize))
    }
}
