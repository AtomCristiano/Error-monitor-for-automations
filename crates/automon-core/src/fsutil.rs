//! Small filesystem helpers shared by the sandbox and relink modules.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::Serialize;

/// Modification time as nanoseconds since the Unix epoch (negative before it).
pub(crate) fn mtime_ns(meta: &fs::Metadata) -> i64 {
    match meta.modified() {
        Ok(time) => system_time_ns(time),
        Err(_) => 0,
    }
}

pub(crate) fn system_time_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX),
    }
}

/// Read a UTF-8 text file, dropping a leading BOM (Python `utf-8-sig`).
pub(crate) fn read_text_bom(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// Read a JSON file, returning `None` when missing or malformed.
pub(crate) fn read_json_or_none<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = read_text_bom(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write JSON through a temporary file and rename it into place.
pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(value).map_err(io::Error::other)?;
    let tmp = with_suffix(path, ".tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// `path` with `suffix` appended to its file name.
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Copy `source` to `<destination>.copying`, give it the source mtime, then
/// rename it over `destination`. The source is only read.
pub(crate) fn copy_file_atomic(source: &Path, destination: &Path) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let partial = with_suffix(destination, ".copying");
    let result = (|| {
        let meta = fs::metadata(source)?;
        fs::copy(source, &partial)?;
        let mut perms = fs::metadata(&partial)?.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(&partial, perms)?;
        }
        if let Ok(modified) = meta.modified() {
            let file = fs::OpenOptions::new().write(true).open(&partial)?;
            file.set_modified(modified)?;
        }
        fs::rename(&partial, destination)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

/// Files below `folder` (recursive, skipping Excel `~$` owner files), newest
/// first, ties broken by path descending, limited to `limit` when given.
/// Mirrors `automations/core/sandbox.py::_recent_files`.
pub(crate) fn recent_files(folder: &Path, limit: Option<usize>) -> Vec<PathBuf> {
    let mut candidates: Vec<(i64, String, PathBuf)> = Vec::new();
    for entry in walkdir::WalkDir::new(folder).follow_links(true).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with("~$") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let path = entry.into_path();
            candidates.push((mtime_ns(&meta), path.to_string_lossy().into_owned(), path));
        }
    }
    candidates.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    let iter = candidates.into_iter().map(|(_, _, p)| p);
    match limit {
        Some(n) => iter.take(n).collect(),
        None => iter.collect(),
    }
}

/// Python's `_looks_like_file`: a 1-5 letter alphabetic extension.
pub(crate) fn looks_like_file(path: &Path) -> bool {
    match path.extension() {
        Some(ext) => {
            let ext = ext.to_string_lossy();
            (1..=5).contains(&ext.chars().count()) && ext.chars().all(char::is_alphabetic)
        }
        None => false,
    }
}

/// Current local time in ISO-8601 with seconds.
pub(crate) fn now_iso() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}
