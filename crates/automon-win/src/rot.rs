//! Documents registered in the Running Object Table (e.g. workbooks open in
//! Excel register file monikers there).

use std::collections::HashSet;
use std::path::PathBuf;

use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, CreateBindCtx, GetRunningObjectTable, IMoniker,
    COINIT_MULTITHREADED, MKSYS_FILEMONIKER,
};

/// Paths of all file monikers in the Running Object Table, deduplicated
/// case-insensitively, in ROT order. COM is initialized (MTA) for the call
/// when the thread has not initialized it yet; any failure gives an empty or
/// partial list.
pub fn open_documents() -> Vec<PathBuf> {
    // SAFETY: balanced CoInitializeEx/CoUninitialize on this thread. If the
    // thread already uses another apartment (RPC_E_CHANGED_MODE), COM is
    // usable as is and must not be uninitialized by us.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let out = unsafe { collect() }.unwrap_or_default();
    if hr.is_ok() {
        unsafe { CoUninitialize() };
    }
    out
}

unsafe fn collect() -> windows::core::Result<Vec<PathBuf>> {
    let rot = GetRunningObjectTable(0)?;
    let monikers = rot.EnumRunning()?;
    let ctx = CreateBindCtx(0)?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    loop {
        let mut slot: [Option<IMoniker>; 1] = [None];
        let mut fetched = 0u32;
        let hr = monikers.Next(&mut slot, Some(&mut fetched));
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(moniker) = slot[0].take() else { break };
        match moniker.IsSystemMoniker() {
            Ok(kind) if kind == MKSYS_FILEMONIKER.0 as u32 => {}
            _ => continue,
        }
        let Ok(name) = moniker.GetDisplayName(&ctx, None) else { continue };
        let text = name.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
        let text = text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        if seen.insert(text.to_lowercase()) {
            out.push(PathBuf::from(text));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_documents_runs() {
        let docs = open_documents();
        let unique: HashSet<String> = docs.iter().map(|p| p.to_string_lossy().to_lowercase()).collect();
        assert_eq!(unique.len(), docs.len());
        // Calling twice (COM init/uninit balance) works too.
        let _ = open_documents();
    }
}
