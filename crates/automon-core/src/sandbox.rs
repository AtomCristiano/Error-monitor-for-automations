//! Debug sandbox: source planning, pre-run file checks, sync from production
//! (read-only) and stale lock detection.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fsutil::{copy_file_atomic, looks_like_file, mtime_ns, now_iso, read_json_or_none, recent_files, write_json_atomic};
use crate::mode::Mode;
use crate::pathconfig::{to_sandbox_path_with_home, PathConfig};

/// Sync state file below the sandbox root.
pub const SYNC_STATE_FILE: &str = "automon_sync_state.json";
/// Manifest Python's `sandbox reset` requires.
pub const MANIFEST_FILE: &str = "sandbox_manifest.json";
/// Folder holding Excel automation locks.
pub const LOCKS_DIR: &str = "locks";

/// One production source and its sandbox location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePlan {
    /// Path name from `sandbox.json` `sources`.
    pub name: String,
    /// Production file or folder (only ever read).
    pub production: PathBuf,
    /// Location in the sandbox ([`crate::pathconfig::to_sandbox_path`]).
    pub sandbox: PathBuf,
    /// Folder source (decided without touching production: an existing
    /// sandbox copy, else a 1-5 letter extension means file). `sync`
    /// re-checks the production type.
    pub is_dir: bool,
    /// Copy every file of the folder instead of the newest ones.
    pub full_copy: bool,
    /// Newest files copied from a folder when not `full_copy`.
    pub recent_file_limit: usize,
}

impl SourcePlan {
    fn limit(&self) -> Option<usize> {
        (!self.full_copy).then_some(self.recent_file_limit)
    }
}

/// Plan every `sources` name of `sandbox.json` from the production profile,
/// expanded with [`PathConfig::expand`] (`{repo}` = `repo`). Paths that are
/// not mirrored (inside `repo` or the sandbox) are skipped. Only wildcard
/// segments list directories; literal production paths are not touched.
pub fn plan_sources(cfg: &PathConfig, sandbox_root: &Path, repo: &Path) -> Vec<SourcePlan> {
    let mut known = HashMap::new();
    known.insert("repo".to_string(), repo.to_string_lossy().into_owned());
    let mut plans: Vec<SourcePlan> = Vec::new();
    for name in &cfg.sandbox.sources {
        let Ok(paths) = cfg.expand(Mode::Production, name, &known) else { continue };
        for production in paths {
            let Some(sandbox) = to_sandbox_path_with_home(&production, sandbox_root, repo, &cfg.home) else {
                continue;
            };
            if plans.iter().any(|p| same_path(&p.sandbox, &sandbox)) {
                continue;
            }
            let is_dir = match fs::metadata(&sandbox) {
                Ok(meta) => meta.is_dir(),
                Err(_) => !looks_like_file(&production),
            };
            plans.push(SourcePlan {
                name: name.clone(),
                production,
                sandbox,
                is_dir,
                full_copy: cfg.sandbox.full_copy_sources.contains(name),
                recent_file_limit: cfg.sandbox.recent_file_limit,
            });
        }
    }
    plans
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// One line of `resolved_paths.jsonl` written by Python during a debug run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPathRecord {
    /// Path name.
    #[serde(default)]
    pub name: String,
    /// Production path.
    #[serde(default)]
    pub production: Option<String>,
    /// Sandbox path used instead.
    #[serde(default)]
    pub sandbox: Option<String>,
    /// Whether the sandbox location existed.
    #[serde(default)]
    pub exists: bool,
    /// Whether the name is a `sources` entry.
    #[serde(default)]
    pub is_source: bool,
    /// ISO time.
    #[serde(default)]
    pub time: Option<String>,
}

/// Read `resolved_paths.jsonl` (malformed lines skipped, missing file = empty).
pub fn read_resolved_paths(path: &Path) -> Vec<ResolvedPathRecord> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(|l| l.trim().trim_start_matches('\u{feff}'))
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// Checks

/// Kind of a pre-run file problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileIssueKind {
    /// An Excel owner file (`~$<name>`) exists next to the file.
    OpenInExcel {
        /// The `~$` owner file found.
        owner_file: PathBuf,
    },
    /// The file cannot be opened for reading.
    Locked,
    /// OneDrive placeholder (cloud-only); reading it triggers a download.
    CloudOnly,
    /// The source folder or drive is missing.
    Unreachable,
    /// `<sandbox>\locks\*.lock` exists while nothing is running.
    StaleLock,
}

impl FileIssueKind {
    /// `OpenInExcel` and `Locked` block a debug run (Retry / Continue anyway).
    pub fn is_blocker(&self) -> bool {
        matches!(self, FileIssueKind::OpenInExcel { .. } | FileIssueKind::Locked)
    }
}

/// A pre-run file problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIssue {
    /// File, folder or lock concerned.
    pub path: PathBuf,
    /// What is wrong.
    pub kind: FileIssueKind,
}

impl fmt::Display for FileIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = self.path.display();
        match &self.kind {
            FileIssueKind::OpenInExcel { owner_file } => {
                write!(f, "Open in Excel: {p} (owner file {})", owner_file.display())
            }
            FileIssueKind::Locked => write!(f, "Locked by another program: {p}"),
            FileIssueKind::CloudOnly => write!(f, "Cloud-only (not downloaded): {p}"),
            FileIssueKind::Unreachable => write!(f, "Unreachable: {p}"),
            FileIssueKind::StaleLock => write!(f, "Stale lock file: {p}"),
        }
    }
}

const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x40000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

/// Whether file attributes mark a cloud-only placeholder.
pub fn is_cloud_only_attributes(attributes: u32) -> bool {
    attributes & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(windows)]
fn attributes(meta: &fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes()
}

#[cfg(not(windows))]
fn attributes(_meta: &fs::Metadata) -> u32 {
    0
}

/// Excel owner files for `file`: `~$<name>` and Excel's shortened
/// `~$<name without its first two characters>`.
fn owner_file_for(file: &Path) -> Option<PathBuf> {
    let name = file.file_name()?.to_string_lossy().into_owned();
    let dir = file.parent()?;
    let mut candidates = vec![format!("~${name}")];
    let shortened: String = name.chars().skip(2).collect();
    if !shortened.is_empty() {
        candidates.push(format!("~${shortened}"));
    }
    candidates.into_iter().map(|c| dir.join(c)).find(|p| p.is_file())
}

fn check_file(path: &Path, issues: &mut Vec<FileIssue>) {
    let Ok(meta) = fs::metadata(path) else { return };
    if let Some(owner_file) = owner_file_for(path) {
        issues.push(FileIssue { path: path.to_path_buf(), kind: FileIssueKind::OpenInExcel { owner_file } });
        return;
    }
    if is_cloud_only_attributes(attributes(&meta)) {
        issues.push(FileIssue { path: path.to_path_buf(), kind: FileIssueKind::CloudOnly });
        return;
    }
    if fs::File::open(path).is_err() {
        issues.push(FileIssue { path: path.to_path_buf(), kind: FileIssueKind::Locked });
    }
}

/// `<sandbox>\locks\*.lock` files.
pub fn lock_files(sandbox_root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(sandbox_root.join(LOCKS_DIR)) else { return Vec::new() };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lock")))
        .collect();
    out.sort();
    out
}

/// Pre-run checks of the production files a sync would read, plus stale
/// sandbox locks when `nothing_running`. Cloud-only files are never opened.
pub fn check_sources(plans: &[SourcePlan], sandbox_root: &Path, nothing_running: bool) -> Vec<FileIssue> {
    let mut issues = Vec::new();
    let mut unreachable: HashSet<String> = HashSet::new();
    for plan in plans {
        match fs::metadata(&plan.production) {
            Ok(meta) if meta.is_dir() => {
                for file in recent_files(&plan.production, plan.limit()) {
                    check_file(&file, &mut issues);
                }
            }
            Ok(_) => check_file(&plan.production, &mut issues),
            Err(_) => {
                let parent_missing = plan.production.parent().is_none_or(|p| !p.is_dir());
                if parent_missing && unreachable.insert(plan.production.to_string_lossy().to_lowercase()) {
                    issues.push(FileIssue { path: plan.production.clone(), kind: FileIssueKind::Unreachable });
                }
            }
        }
    }
    if nothing_running {
        for lock in lock_files(sandbox_root) {
            issues.push(FileIssue { path: lock, kind: FileIssueKind::StaleLock });
        }
    }
    issues
}

// ---------------------------------------------------------------------------
// Sync

/// What the state file remembers about one sandbox copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedFile {
    /// Production file it was copied from.
    pub source: PathBuf,
    /// Production size at copy time.
    pub size: u64,
    /// Production mtime at copy time (ns since the Unix epoch).
    pub mtime: i64,
}

/// `<sandbox>\automon_sync_state.json`: sandbox path → copy record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// Records keyed by sandbox path.
    pub files: BTreeMap<String, SyncedFile>,
}

impl SyncState {
    /// Read the state (empty when missing or unreadable).
    pub fn load(sandbox_root: &Path) -> SyncState {
        read_json_or_none(&sandbox_root.join(SYNC_STATE_FILE)).unwrap_or_default()
    }

    /// Write the state.
    pub fn save(&self, sandbox_root: &Path) -> std::io::Result<()> {
        write_json_atomic(&sandbox_root.join(SYNC_STATE_FILE), self)
    }

    /// Record for a sandbox path (case-insensitive).
    pub fn get(&self, sandbox: &Path) -> Option<&SyncedFile> {
        let key = sandbox.to_string_lossy();
        self.files
            .get(key.as_ref())
            .or_else(|| self.files.iter().find(|(k, _)| k.to_lowercase() == key.to_lowercase()).map(|(_, v)| v))
    }

    /// Store a record.
    pub fn insert(&mut self, sandbox: &Path, record: SyncedFile) {
        let key = sandbox.to_string_lossy().into_owned();
        let lower = key.to_lowercase();
        self.files.retain(|k, _| k == &key || k.to_lowercase() != lower);
        self.files.insert(key, record);
    }

    /// Production source recorded for a sandbox path.
    pub fn source_of(&self, sandbox: &Path) -> Option<PathBuf> {
        self.get(sandbox).map(|r| r.source.clone())
    }
}

/// Delete the sync state so the next sync copies everything again ("Fresh sandbox").
pub fn reset_sync_state(sandbox_root: &Path) -> std::io::Result<()> {
    match fs::remove_file(sandbox_root.join(SYNC_STATE_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Create the sandbox folder and `sandbox_manifest.json`
/// (`{"created": iso, "copies": []}`) when missing.
pub fn ensure_sandbox(sandbox_root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(sandbox_root)?;
    let manifest = sandbox_root.join(MANIFEST_FILE);
    if !manifest.exists() {
        write_json_atomic(&manifest, &serde_json::json!({"created": now_iso(), "copies": []}))?;
    }
    Ok(())
}

/// Progress reported while syncing.
#[derive(Clone, Debug)]
pub struct SyncProgress {
    /// Zero-based index of the source being processed.
    pub index: usize,
    /// Number of sources.
    pub total: usize,
    /// Source name.
    pub name: String,
    /// File being copied, if any.
    pub file: Option<PathBuf>,
}

/// Outcome for one source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    /// Nothing changed in production.
    UpToDate,
    /// This many files were copied.
    Refreshed(usize),
    /// The sandbox keeps an older copy (reason).
    Stale(String),
    /// No production source and no sandbox copy.
    Missing,
}

impl fmt::Display for SyncStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncStatus::UpToDate => f.write_str("up to date"),
            SyncStatus::Refreshed(n) => write!(f, "refreshed ({n} file{})", if *n == 1 { "" } else { "s" }),
            SyncStatus::Stale(reason) => write!(f, "stale: {reason}"),
            SyncStatus::Missing => f.write_str("missing"),
        }
    }
}

/// Result for one source.
#[derive(Clone, Debug)]
pub struct SourceSync {
    /// Source name.
    pub name: String,
    /// Production path.
    pub production: PathBuf,
    /// Sandbox path.
    pub sandbox: PathBuf,
    /// Outcome.
    pub status: SyncStatus,
    /// Sandbox files written in this sync.
    pub copied: Vec<PathBuf>,
    /// Copy errors (the old copy, if any, is kept).
    pub errors: Vec<String>,
}

/// Result of [`sync`].
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    /// One entry per plan.
    pub sources: Vec<SourceSync>,
    /// Problems with the sandbox itself (manifest, state file).
    pub errors: Vec<String>,
}

impl SyncReport {
    /// Total files copied.
    pub fn copied_files(&self) -> usize {
        self.sources.iter().map(|s| s.copied.len()).sum()
    }
}

fn has_copy(sandbox: &Path) -> bool {
    match fs::metadata(sandbox) {
        Ok(meta) if meta.is_dir() => fs::read_dir(sandbox).is_ok_and(|mut d| d.next().is_some()),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// Copy `source` to `destination` when production changed since the
/// recorded copy or the copy is missing. Returns whether it copied.
pub(crate) fn refresh_file(
    state: &mut SyncState,
    source: &Path,
    meta: &fs::Metadata,
    destination: &Path,
) -> std::io::Result<bool> {
    let current = SyncedFile { source: source.to_path_buf(), size: meta.len(), mtime: mtime_ns(meta) };
    let unchanged = destination.is_file()
        && state.get(destination).is_some_and(|r| r.size == current.size && r.mtime == current.mtime);
    if unchanged {
        return Ok(false);
    }
    copy_file_atomic(source, destination)?;
    state.insert(destination, current);
    Ok(true)
}

/// Bring the sandbox copies of `plans` up to date. Production is only read;
/// an unreachable source keeps its old copy.
pub fn sync(plans: &[SourcePlan], sandbox_root: &Path, progress: &dyn Fn(SyncProgress)) -> SyncReport {
    let mut report = SyncReport::default();
    if let Err(e) = ensure_sandbox(sandbox_root) {
        report.errors.push(format!("Could not create the sandbox {}: {e}", sandbox_root.display()));
    }
    let mut state = SyncState::load(sandbox_root);
    let total = plans.len();
    for (index, plan) in plans.iter().enumerate() {
        progress(SyncProgress { index, total, name: plan.name.clone(), file: None });
        let mut entry = SourceSync {
            name: plan.name.clone(),
            production: plan.production.clone(),
            sandbox: plan.sandbox.clone(),
            status: SyncStatus::UpToDate,
            copied: Vec::new(),
            errors: Vec::new(),
        };
        match fs::metadata(&plan.production) {
            Err(e) => {
                entry.status = if has_copy(&plan.sandbox) {
                    SyncStatus::Stale(format!("source unavailable ({e}); keeping the existing copy"))
                } else {
                    SyncStatus::Missing
                };
            }
            Ok(meta) if meta.is_dir() => {
                let _ = fs::create_dir_all(&plan.sandbox);
                for file in recent_files(&plan.production, plan.limit()) {
                    let Ok(relative) = file.strip_prefix(&plan.production) else { continue };
                    let destination = plan.sandbox.join(relative);
                    let Ok(file_meta) = fs::metadata(&file) else { continue };
                    progress(SyncProgress { index, total, name: plan.name.clone(), file: Some(file.clone()) });
                    match refresh_file(&mut state, &file, &file_meta, &destination) {
                        Ok(true) => entry.copied.push(destination),
                        Ok(false) => {}
                        Err(e) => entry.errors.push(format!("{}: {e}", file.display())),
                    }
                }
            }
            Ok(meta) => {
                progress(SyncProgress { index, total, name: plan.name.clone(), file: Some(plan.production.clone()) });
                match refresh_file(&mut state, &plan.production, &meta, &plan.sandbox) {
                    Ok(true) => entry.copied.push(plan.sandbox.clone()),
                    Ok(false) => {}
                    Err(e) => entry.errors.push(format!("{}: {e}", plan.production.display())),
                }
            }
        }
        if !entry.errors.is_empty() {
            entry.status = if has_copy(&plan.sandbox) {
                SyncStatus::Stale(format!("copy failed: {}", entry.errors.join("; ")))
            } else {
                SyncStatus::Missing
            };
        } else if !entry.copied.is_empty() {
            entry.status = SyncStatus::Refreshed(entry.copied.len());
        }
        if !entry.copied.is_empty() {
            if let Err(e) = state.save(sandbox_root) {
                report.errors.push(format!("Could not save the sync state: {e}"));
            }
        }
        report.sources.push(entry);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &Path, secs_ago: u64) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(secs_ago)).unwrap();
    }

    fn plan(name: &str, production: PathBuf, sandbox: PathBuf, is_dir: bool, full_copy: bool) -> SourcePlan {
        SourcePlan { name: name.into(), production, sandbox, is_dir, full_copy, recent_file_limit: 2 }
    }

    #[test]
    fn sync_copies_changed_files_and_newest_folder_files() {
        let dir = tempfile::tempdir().unwrap();
        let prod = dir.path().join("prod");
        let sb = dir.path().join("sb");
        fs::create_dir_all(prod.join("folder/sub")).unwrap();
        fs::write(prod.join("book.xlsx"), "v1").unwrap();
        for (name, age) in [("a.txt", 400), ("b.txt", 300), ("sub/c.txt", 200), ("~$d.txt", 1)] {
            fs::write(prod.join("folder").join(name), name).unwrap();
            set_mtime(&prod.join("folder").join(name), age);
        }
        let plans = vec![
            plan("book", prod.join("book.xlsx"), sb.join("x/book.xlsx"), false, false),
            plan("folder", prod.join("folder"), sb.join("x/folder"), true, false),
            plan("all", prod.join("folder"), sb.join("x/all"), true, true),
            plan("gone", prod.join("gone.xlsx"), sb.join("x/gone.xlsx"), false, false),
        ];
        let calls = Cell::new(0);
        let report = sync(&plans, &sb, &|_| calls.set(calls.get() + 1));
        assert!(calls.get() >= 4);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let statuses: Vec<_> = report.sources.iter().map(|s| s.status.clone()).collect();
        assert_eq!(
            statuses,
            [SyncStatus::Refreshed(1), SyncStatus::Refreshed(2), SyncStatus::Refreshed(3), SyncStatus::Missing]
        );
        assert!(sb.join("x/folder/sub/c.txt").is_file());
        assert!(sb.join("x/folder/b.txt").is_file());
        assert!(!sb.join("x/folder/a.txt").exists());
        assert!(!sb.join("x/all/~$d.txt").exists());
        assert!(sb.join(MANIFEST_FILE).is_file());
        assert!(sb.join(SYNC_STATE_FILE).is_file());
        // mtime follows production
        let src = fs::metadata(prod.join("folder/b.txt")).unwrap().modified().unwrap();
        let dst = fs::metadata(sb.join("x/folder/b.txt")).unwrap().modified().unwrap();
        assert_eq!(src, dst);

        // Unchanged → up to date; a sandbox edit is kept.
        fs::write(sb.join("x/book.xlsx"), "edited in sandbox").unwrap();
        let again = sync(&plans, &sb, &|_| {});
        assert_eq!(again.sources[0].status, SyncStatus::UpToDate);
        assert_eq!(again.sources[1].status, SyncStatus::UpToDate);
        assert_eq!(fs::read_to_string(sb.join("x/book.xlsx")).unwrap(), "edited in sandbox");

        // Production change → refreshed.
        fs::write(prod.join("book.xlsx"), "v2 longer").unwrap();
        let changed = sync(&plans, &sb, &|_| {});
        assert_eq!(changed.sources[0].status, SyncStatus::Refreshed(1));
        assert_eq!(fs::read_to_string(sb.join("x/book.xlsx")).unwrap(), "v2 longer");

        // Source gone → stale, copy kept. Deleted sandbox copy → copied again.
        fs::remove_file(prod.join("book.xlsx")).unwrap();
        fs::remove_file(sb.join("x/folder/b.txt")).unwrap();
        let stale = sync(&plans, &sb, &|_| {});
        assert!(matches!(stale.sources[0].status, SyncStatus::Stale(_)));
        assert!(sb.join("x/book.xlsx").is_file());
        assert_eq!(stale.sources[1].status, SyncStatus::Refreshed(1));

        // Fresh sandbox copies everything again.
        reset_sync_state(&sb).unwrap();
        let fresh = sync(&plans, &sb, &|_| {});
        assert_eq!(fresh.sources[1].status, SyncStatus::Refreshed(2));
    }

    #[test]
    fn checks_find_owner_files_unreachable_and_stale_locks() {
        let dir = tempfile::tempdir().unwrap();
        let prod = dir.path().join("prod");
        let sb = dir.path().join("sb");
        fs::create_dir_all(&prod).unwrap();
        fs::write(prod.join("open.xlsx"), "x").unwrap();
        fs::write(prod.join("~$open.xlsx"), "owner").unwrap();
        fs::write(prod.join("Planning.xlsx"), "x").unwrap();
        fs::write(prod.join("~$anning.xlsx"), "owner").unwrap();
        fs::write(prod.join("fine.xlsx"), "x").unwrap();
        fs::create_dir_all(sb.join(LOCKS_DIR)).unwrap();
        fs::write(sb.join(LOCKS_DIR).join("excel_automation.lock"), "").unwrap();
        let plans = vec![
            plan("open", prod.join("open.xlsx"), sb.join("a"), false, false),
            plan("short", prod.join("Planning.xlsx"), sb.join("b"), false, false),
            plan("fine", prod.join("fine.xlsx"), sb.join("c"), false, false),
            plan("gone", prod.join("missing dir/x.xlsx"), sb.join("d"), false, false),
            plan("absent", prod.join("absent.xlsx"), sb.join("e"), false, false),
        ];
        let issues = check_sources(&plans, &sb, true);
        let kinds: Vec<_> = issues.iter().map(|i| (i.path.file_name().unwrap().to_string_lossy().into_owned(), i.kind.clone())).collect();
        assert_eq!(kinds.len(), 4, "{kinds:?}");
        assert!(matches!(&kinds[0], (n, FileIssueKind::OpenInExcel { .. }) if n == "open.xlsx"));
        assert!(matches!(&kinds[1], (n, FileIssueKind::OpenInExcel { .. }) if n == "Planning.xlsx"));
        assert_eq!(kinds[2].1, FileIssueKind::Unreachable);
        assert_eq!(kinds[3].1, FileIssueKind::StaleLock);
        assert!(issues[0].kind.is_blocker());
        assert_eq!(check_sources(&plans, &sb, false).len(), 3);
        assert!(is_cloud_only_attributes(0x400000));
        assert!(!is_cloud_only_attributes(0x20));
    }

    #[test]
    fn reads_resolved_paths_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolved_paths.jsonl");
        assert!(read_resolved_paths(&path).is_empty());
        fs::write(
            &path,
            "{\"name\": \"hoc_plan\", \"production\": \"C:/p\", \"sandbox\": \"C:/s\", \"exists\": true, \"is_source\": true, \"time\": \"t\"}\nbroken\n{\"name\": \"x\", \"production\": null, \"sandbox\": null, \"exists\": false, \"is_source\": false, \"time\": \"t\"}\n",
        )
        .unwrap();
        let records = read_resolved_paths(&path);
        assert_eq!(records.len(), 2);
        assert!(records[0].is_source && records[0].exists);
        assert_eq!(records[1].production, None);
    }

    /// Loads the repository's real `automation_paths.json` read-only. `{home}`
    /// points at an empty temp folder, so wildcard segments list nothing real
    /// and literal J: paths are only mapped, never touched.
    #[test]
    fn plans_real_config_without_touching_production() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("..");
        let repo = crate::winpath::normalize(&repo);
        if !repo.join("automations/config/automation_paths.json").is_file() {
            return; // crate built outside the repository
        }
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = PathConfig::load(&repo).unwrap();
        assert!(!cfg.seasons.is_empty());
        cfg.home = dir.path().join("home");
        let sb = dir.path().join("sandbox");
        let started = std::time::Instant::now();
        let plans = plan_sources(&cfg, &sb, &repo);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(plans.iter().all(|p| p.sandbox.starts_with(&sb)));
        let find = |name: &str| plans.iter().filter(|p| p.name == name).collect::<Vec<_>>();
        let hoc_data = find("hoc_data");
        assert_eq!(hoc_data.len(), 1);
        assert_eq!(hoc_data[0].production, PathBuf::from(r"J:\1 - HOC COSTING\DATABASE\HOC COSTING.xlsx"));
        assert_eq!(hoc_data[0].sandbox, sb.join(r"drives\J\1 - HOC COSTING\DATABASE\HOC COSTING.xlsx"));
        assert!(!hoc_data[0].is_dir);
        assert_eq!(find("hoc_plan").len(), cfg.seasons.len());
        assert!(find("hoc_plan").iter().all(|p| p.sandbox.starts_with(sb.join("home"))));
        let stock = find("stock_revaluation_output_root");
        assert_eq!(stock.len(), 1);
        assert!(stock[0].is_dir && stock[0].full_copy);
        assert!(find("hoc_templates").iter().all(|p| p.is_dir && p.full_copy));
        // Wildcard sources below the (empty) temp home expand to nothing.
        assert!(find("approval_prices_signed_root").is_empty());
        assert!(find("signed_docs_template").is_empty());
        assert!(!sb.exists(), "planning must not create the sandbox");
    }

    #[test]
    fn plan_from_config_uses_type_heuristic() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("code");
        let home = dir.path().join("home");
        let config = root.join("automations").join("config");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("automation_paths.json"),
            r#"{"production": {"paths": {"book": "{home}/A/b.xlsx", "folder": "{home}/A/stock", "in_repo": "{repo}/x.json", "drive": "Q:/x/y.xlsx"}}}"#,
        )
        .unwrap();
        fs::write(config.join("sandbox.json"), r#"{"root": "{home}/sb", "sources": ["book", "folder", "in_repo", "drive"], "full_copy_sources": ["folder"]}"#).unwrap();
        let mut cfg = PathConfig::load(&root).unwrap();
        cfg.home = home.clone();
        let sb = dir.path().join("sandbox");
        let plans = plan_sources(&cfg, &sb, &root);
        assert_eq!(plans.len(), 3);
        assert_eq!(plans[0].sandbox, sb.join("home").join("A").join("b.xlsx"));
        assert!(!plans[0].is_dir);
        assert!(plans[1].is_dir && plans[1].full_copy);
        assert_eq!(plans[2].sandbox, sb.join("drives").join("Q").join("x").join("y.xlsx"));
    }
}
