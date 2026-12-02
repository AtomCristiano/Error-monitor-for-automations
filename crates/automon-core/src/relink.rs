//! Rewrite external workbook links inside sandbox workbooks so they point at
//! sandbox copies instead of production files.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::fsutil::{mtime_ns, read_json_or_none, with_suffix, write_json_atomic};
use crate::pathconfig::{from_sandbox_path, home_dir, to_sandbox_path_with_home};
use crate::sandbox::{refresh_file, SyncState, LOCKS_DIR};
use crate::winpath::{Prefix, WinPath};

/// Relink state file below the sandbox root.
pub const RELINK_STATE_FILE: &str = "automon_relink_state.json";
/// Maximum depth of followed links (the scanned workbook is depth 0).
pub const MAX_LINK_DEPTH: u8 = 3;
/// Workbook extensions that are relinked.
pub const WORKBOOK_EXTENSIONS: [&str; 4] = ["xlsx", "xlsm", "xltx", "xltm"];

/// A rewritten external link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkChange {
    /// Zip entry of the relationship (`xl/externalLinks/_rels/...`).
    pub entry: String,
    /// Original target as stored.
    pub from: String,
    /// New target (`file:///C:/...`).
    pub to: String,
}

/// An external link left unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkLeft {
    /// Zip entry of the relationship.
    pub entry: String,
    /// Target as stored.
    pub target: String,
    /// Why it was not rewritten.
    pub reason: String,
}

/// Relink result for one workbook.
#[derive(Clone, Debug, Default)]
pub struct WorkbookRelink {
    /// Sandbox workbook.
    pub path: PathBuf,
    /// Production counterpart, when known.
    pub production: Option<PathBuf>,
    /// 0 for workbooks found in the sandbox, n for files reached through links.
    pub depth: u8,
    /// Links rewritten.
    pub rewritten: Vec<LinkChange>,
    /// Links left as they are.
    pub left: Vec<LinkLeft>,
    /// Recorded but unchanged content: connections, Power Query, VBA, copies.
    pub notes: Vec<String>,
    /// Linked production files copied into the sandbox.
    pub copied: Vec<PathBuf>,
    /// Failure reading or rewriting the workbook.
    pub error: Option<String>,
}

/// Result of [`relink`].
#[derive(Clone, Debug, Default)]
pub struct RelinkReport {
    /// Workbooks examined (changed since the last relink).
    pub workbooks: Vec<WorkbookRelink>,
    /// Workbooks skipped because they did not change.
    pub unchanged: usize,
    /// Problems with the state files.
    pub errors: Vec<String>,
}

impl RelinkReport {
    /// Total links rewritten.
    pub fn rewritten_links(&self) -> usize {
        self.workbooks.iter().map(|w| w.rewritten.len()).sum()
    }
}

impl fmt::Display for RelinkReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} workbook(s) checked, {} unchanged, {} link(s) rewritten",
            self.workbooks.len(),
            self.unchanged,
            self.rewritten_links()
        )?;
        for wb in &self.workbooks {
            writeln!(f, "{}", wb.path.display())?;
            if let Some(error) = &wb.error {
                writeln!(f, "  error: {error}")?;
            }
            for c in &wb.rewritten {
                writeln!(f, "  rewritten: {} -> {}", c.from, c.to)?;
            }
            for l in &wb.left {
                writeln!(f, "  left: {} ({})", l.target, l.reason)?;
            }
            for n in &wb.notes {
                writeln!(f, "  note: {n}")?;
            }
        }
        for e in &self.errors {
            writeln!(f, "error: {e}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    mtime: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RelinkState {
    files: BTreeMap<String, Stamp>,
}

fn stamp(meta: &fs::Metadata) -> Stamp {
    Stamp { size: meta.len(), mtime: mtime_ns(meta) }
}

fn key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Whether the file name has a relinked workbook extension.
pub fn is_workbook(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    !name.starts_with("~$")
        && path
            .extension()
            .is_some_and(|e| WORKBOOK_EXTENSIONS.iter().any(|w| e.eq_ignore_ascii_case(w)))
}

/// Relink every changed workbook in the sandbox (`%USERPROFILE%` as home).
pub fn relink(sandbox_root: &Path, repo: &Path, copy_missing: bool) -> RelinkReport {
    relink_with_home(sandbox_root, repo, copy_missing, &home_dir())
}

struct Ctx<'a> {
    sandbox_root: &'a Path,
    repo: &'a Path,
    home: &'a Path,
    copy_missing: bool,
    sync_state: SyncState,
    sync_changed: bool,
}

/// [`relink`] with an explicit home folder.
pub fn relink_with_home(sandbox_root: &Path, repo: &Path, copy_missing: bool, home: &Path) -> RelinkReport {
    let mut report = RelinkReport::default();
    let state_path = sandbox_root.join(RELINK_STATE_FILE);
    let mut state: RelinkState = read_json_or_none(&state_path).unwrap_or_default();
    let mut ctx = Ctx {
        sandbox_root,
        repo,
        home,
        copy_missing,
        sync_state: SyncState::load(sandbox_root),
        sync_changed: false,
    };

    let mut queue: VecDeque<(PathBuf, Option<PathBuf>, u8)> = VecDeque::new();
    let locks = sandbox_root.join(LOCKS_DIR);
    let mut found: Vec<PathBuf> = walkdir::WalkDir::new(sandbox_root)
        .into_iter()
        .filter_entry(|e| e.path() != locks)
        .flatten()
        .filter(|e| e.file_type().is_file() && is_workbook(e.path()))
        .map(|e| e.into_path())
        .collect();
    found.sort();
    for path in found {
        let production = production_of(&ctx, &path);
        queue.push_back((path, production, 0));
    }

    let mut visited: HashSet<String> = HashSet::new();
    while let Some((path, production, depth)) = queue.pop_front() {
        if !visited.insert(key(&path)) {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else { continue };
        if state.files.get(&key(&path)) == Some(&stamp(&meta)) {
            report.unchanged += 1;
            continue;
        }
        let (result, followups) = relink_workbook(&mut ctx, &path, production, depth);
        if result.error.is_none() {
            if let Ok(meta) = fs::metadata(&path) {
                state.files.insert(key(&path), stamp(&meta));
            }
        }
        report.workbooks.push(result);
        if depth < MAX_LINK_DEPTH {
            for (sandbox, production) in followups {
                queue.push_back((sandbox, Some(production), depth + 1));
            }
        }
    }

    if let Err(e) = write_json_atomic(&state_path, &state) {
        report.errors.push(format!("Could not save {}: {e}", state_path.display()));
    }
    if ctx.sync_changed {
        if let Err(e) = ctx.sync_state.save(sandbox_root) {
            report.errors.push(format!("Could not save the sync state: {e}"));
        }
    }
    report
}

fn production_of(ctx: &Ctx<'_>, sandbox: &Path) -> Option<PathBuf> {
    ctx.sync_state
        .source_of(sandbox)
        .or_else(|| from_sandbox_path(sandbox, ctx.sandbox_root, ctx.home))
}

fn relationship_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<Relationship\b[^>]*>").expect("valid regex"))
}

fn attribute_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"([\w:]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid regex"))
}

type Followups = Vec<(PathBuf, PathBuf)>;

fn relink_workbook(ctx: &mut Ctx<'_>, path: &Path, production: Option<PathBuf>, depth: u8) -> (WorkbookRelink, Followups) {
    let mut result = WorkbookRelink { path: path.to_path_buf(), production: production.clone(), depth, ..Default::default() };
    let mut followups = Vec::new();
    let production_dir = production.as_deref().and_then(Path::parent).map(Path::to_path_buf);

    let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
    let read = (|| -> Result<(), String> {
        let file = fs::File::open(path).map_err(|e| format!("cannot open: {e}"))?;
        let mut archive = ZipArchive::new(BufReader::new(file)).map_err(|e| format!("not a valid workbook: {e}"))?;
        let names: Vec<String> = archive.file_names().map(str::to_string).collect();
        record_notes(&mut archive, &names, &mut result.notes);
        let mut rels: Vec<&String> = names
            .iter()
            .filter(|n| {
                let l = n.to_lowercase();
                l.starts_with("xl/externallinks/_rels/") && l.ends_with(".rels")
            })
            .collect();
        rels.sort();
        for entry in rels {
            let mut bytes = Vec::new();
            archive
                .by_name(entry)
                .and_then(|mut f| f.read_to_end(&mut bytes).map_err(Into::into))
                .map_err(|e| format!("cannot read {entry}: {e}"))?;
            let Ok(text) = String::from_utf8(bytes) else {
                result.notes.push(format!("{entry}: not UTF-8, left unchanged"));
                continue;
            };
            if let Some(new_text) = rewrite_rels(ctx, entry, &text, production_dir.as_deref(), &mut result, &mut followups) {
                replacements.insert(entry.clone(), new_text.into_bytes());
            }
        }
        Ok(())
    })();
    if let Err(e) = read {
        result.error = Some(e);
        return (result, Vec::new());
    }
    if !replacements.is_empty() {
        if let Err(e) = rewrite_zip(path, &replacements) {
            result.error = Some(format!("could not rewrite the workbook: {e}"));
            result.rewritten.clear();
            return (result, Vec::new());
        }
    }
    (result, followups)
}

fn rewrite_rels(
    ctx: &mut Ctx<'_>,
    entry: &str,
    text: &str,
    production_dir: Option<&Path>,
    result: &mut WorkbookRelink,
    followups: &mut Followups,
) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut changed = false;
    for element in relationship_regex().find_iter(text) {
        let mut target: Option<(std::ops::Range<usize>, String)> = None;
        let mut external = false;
        for caps in attribute_regex().captures_iter(element.as_str()) {
            let name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let value = caps.get(2).or_else(|| caps.get(3)).map(|m| m.as_str()).unwrap_or("");
            if name == "TargetMode" && value.eq_ignore_ascii_case("External") {
                external = true;
            }
            if name == "Target" {
                let whole = caps.get(0).expect("match");
                target = Some((whole.range(), xml_unescape(value)));
            }
        }
        let (Some((range, raw)), true) = (target, external) else { continue };
        let Some(new_target) = map_link(ctx, entry, &raw, production_dir, result, followups) else { continue };
        let start = element.start();
        out.push_str(&text[last..start + range.start]);
        out.push_str(&format!("Target=\"{}\"", xml_escape(&new_target)));
        last = start + range.end;
        changed = true;
    }
    if !changed {
        return None;
    }
    out.push_str(&text[last..]);
    Some(out)
}

/// Decide the new target of one external link; `None` leaves it unchanged.
fn map_link(
    ctx: &mut Ctx<'_>,
    entry: &str,
    raw: &str,
    production_dir: Option<&Path>,
    result: &mut WorkbookRelink,
    followups: &mut Followups,
) -> Option<String> {
    let leave = |result: &mut WorkbookRelink, reason: String| {
        result.left.push(LinkLeft { entry: entry.to_string(), target: raw.to_string(), reason });
        None
    };
    let target = match decode_target(raw, production_dir) {
        Ok(path) => path,
        Err(reason) => return leave(result, reason),
    };
    let parsed = WinPath::from_path(&target);
    if parsed.starts_with(&WinPath::from_path(ctx.sandbox_root)) {
        return leave(result, "already points into the sandbox".to_string());
    }
    let Some(sandbox) = to_sandbox_path_with_home(&target, ctx.sandbox_root, ctx.repo, ctx.home) else {
        return leave(result, "inside the development repository".to_string());
    };
    if ctx.copy_missing {
        match fs::metadata(&target) {
            Ok(meta) if meta.is_file() => match refresh_file(&mut ctx.sync_state, &target, &meta, &sandbox) {
                Ok(true) => {
                    ctx.sync_changed = true;
                    result.notes.push(format!("copied linked file {}", target.display()));
                    result.copied.push(sandbox.clone());
                }
                Ok(false) => {}
                Err(e) => result.notes.push(format!("could not copy linked file {}: {e}", target.display())),
            },
            Ok(_) => result.notes.push(format!("linked path is a folder: {}", target.display())),
            Err(_) if !sandbox.exists() => {
                result.notes.push(format!("linked file not found in production or the sandbox: {}", target.display()))
            }
            Err(_) => {}
        }
    } else if !sandbox.exists() {
        result.notes.push(format!("linked file not present in the sandbox: {}", sandbox.display()));
    }
    if is_workbook(&sandbox) && sandbox.is_file() {
        followups.push((sandbox.clone(), target.clone()));
    }
    let to = file_url(&sandbox);
    result.rewritten.push(LinkChange { entry: entry.to_string(), from: raw.to_string(), to: to.clone() });
    Some(to)
}

/// Decode a relationship target into an absolute path. Relative targets are
/// resolved against the workbook's production folder.
pub fn decode_target(raw: &str, production_dir: Option<&Path>) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Err("web address (SharePoint/OneDrive URL)".to_string());
    }
    let text = if lower.starts_with("file:") {
        let rest = &trimmed[5..];
        if let Some(r) = rest.strip_prefix("///") {
            r.to_string()
        } else if let Some(r) = rest.strip_prefix("//") {
            if r.to_lowercase().starts_with("localhost/") {
                r[10..].to_string()
            } else {
                format!("\\\\{r}")
            }
        } else {
            rest.to_string()
        }
    } else {
        trimmed.to_string()
    };
    let decoded = percent_decode_str(&text).decode_utf8_lossy().into_owned();
    if decoded.is_empty() {
        return Err("empty target".to_string());
    }
    let parsed = WinPath::parse(&decoded);
    if parsed.is_absolute() {
        return Ok(parsed.to_path_buf());
    }
    let Some(dir) = production_dir else {
        return Err("relative link and the workbook's production folder is unknown".to_string());
    };
    let base = WinPath::from_path(dir);
    if !matches!(parsed.prefix, Prefix::None) {
        return Err("drive-relative link".to_string());
    }
    let joined = if parsed.rooted {
        format!("{}{}", base.anchor().trim_end_matches('\\'), decoded.replace('/', "\\"))
    } else {
        format!("{}\\{}", dir.to_string_lossy(), decoded)
    };
    let result = WinPath::parse(&joined);
    if result.is_absolute() {
        Ok(result.to_path_buf())
    } else {
        Err("could not resolve the relative link".to_string())
    }
}

/// `file:///C:/...` URL with spaces, `%` and `#` percent-encoded.
pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let encoded: String = text
        .chars()
        .map(|c| match c {
            ' ' => "%20".to_string(),
            '%' => "%25".to_string(),
            '#' => "%23".to_string(),
            other => other.to_string(),
        })
        .collect();
    match encoded.strip_prefix("//") {
        Some(unc) => format!("file://{unc}"),
        None => format!("file:///{encoded}"),
    }
}

fn xml_unescape(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let Some(end) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn record_notes<R: Read + io::Seek>(archive: &mut ZipArchive<R>, names: &[String], notes: &mut Vec<String>) {
    let read = |archive: &mut ZipArchive<R>, name: &str| -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        archive.by_name(name).ok()?.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    };
    if let Some(name) = names.iter().find(|n| n.eq_ignore_ascii_case("xl/connections.xml")) {
        if let Some(bytes) = read(archive, name) {
            let text = String::from_utf8_lossy(&bytes);
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(r#"(?i)(?:sourceFile|odcFile)\s*=\s*"([^"]*)"|Data Source=([^;"&]+)"#).expect("valid regex")
            });
            let mut paths: Vec<String> = re
                .captures_iter(&text)
                .filter_map(|c| c.get(1).or_else(|| c.get(2)).map(|m| xml_unescape(m.as_str().trim())))
                .filter(|s| !s.is_empty())
                .collect();
            paths.dedup();
            if paths.is_empty() {
                notes.push("xl/connections.xml: data connections present (not changed)".to_string());
            } else {
                for p in paths {
                    notes.push(format!("xl/connections.xml: connection source {p} (not changed)"));
                }
            }
        }
    }
    let utf16: Vec<u8> = "DataMashup".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let custom: Vec<&String> = names
        .iter()
        .filter(|n| n.to_lowercase().starts_with("customxml/") && !n.to_lowercase().contains("/_rels/"))
        .collect();
    for name in custom {
        if let Some(bytes) = read(archive, name) {
            let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            if contains(b"DataMashup") || contains(&utf16) {
                notes.push(format!("{name}: Power Query (DataMashup) present; its sources are not changed"));
            }
        }
    }
    if names.iter().any(|n| n.eq_ignore_ascii_case("xl/vbaProject.bin")) {
        notes.push("xl/vbaProject.bin: VBA project present; paths in macros are not changed".to_string());
    }
}

/// Rewrite the zip with `replacements` into `<path>.relinking`, copying every
/// other entry raw (byte-identical), then replace the original.
fn rewrite_zip(path: &Path, replacements: &HashMap<String, Vec<u8>>) -> zip::result::ZipResult<()> {
    let tmp = with_suffix(path, ".relinking");
    let result = (|| {
        let mut archive = ZipArchive::new(BufReader::new(fs::File::open(path)?))?;
        let mut writer = ZipWriter::new(BufWriter::new(fs::File::create(&tmp)?));
        for index in 0..archive.len() {
            let file = archive.by_index_raw(index)?;
            if let Some(data) = replacements.get(file.name()) {
                let method = match file.compression() {
                    CompressionMethod::Stored => CompressionMethod::Stored,
                    _ => CompressionMethod::Deflated,
                };
                let mut options = SimpleFileOptions::default().compression_method(method);
                if let Some(time) = file.last_modified() {
                    options = options.last_modified_time(time);
                }
                let name = file.name().to_string();
                drop(file);
                writer.start_file(name, options)?;
                writer.write_all(data)?;
            } else {
                writer.raw_copy_file(file)?;
            }
        }
        let mut inner = writer.finish()?;
        inner.flush()?;
        drop(inner);
        drop(archive);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELS_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
    const LINK_TYPE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath";

    fn rels(targets: &[&str]) -> String {
        let mut s = format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<Relationships xmlns=\"{RELS_NS}\">");
        for (i, t) in targets.iter().enumerate() {
            s.push_str(&format!("<Relationship Id=\"rId{}\" Type=\"{LINK_TYPE}\" Target=\"{t}\" TargetMode=\"External\"/>", i + 1));
        }
        s.push_str("</Relationships>");
        s
    }

    fn build_xlsx(path: &Path, extra: &[(&str, &[u8], CompressionMethod)], link_targets: &[&str]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut w = ZipWriter::new(fs::File::create(path).unwrap());
        let deflate = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        w.start_file("[Content_Types].xml", deflate).unwrap();
        w.write_all(b"<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"/>").unwrap();
        w.start_file("xl/workbook.xml", stored).unwrap();
        w.write_all(b"<workbook><sheets><sheet name=\"A\"/></sheets></workbook>").unwrap();
        if !link_targets.is_empty() {
            w.start_file("xl/externalLinks/externalLink1.xml", deflate).unwrap();
            w.write_all(b"<externalLink><externalBook r:id=\"rId1\"/></externalLink>").unwrap();
            w.start_file("xl/externalLinks/_rels/externalLink1.xml.rels", deflate).unwrap();
            w.write_all(rels(link_targets).as_bytes()).unwrap();
        }
        for (name, data, method) in extra {
            w.start_file(*name, SimpleFileOptions::default().compression_method(*method)).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }

    fn raw_entries(path: &Path) -> Vec<(String, CompressionMethod, u32, Vec<u8>)> {
        let mut a = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        (0..a.len())
            .map(|i| {
                let mut f = a.by_index_raw(i).unwrap();
                let mut raw = Vec::new();
                f.read_to_end(&mut raw).unwrap();
                (f.name().to_string(), f.compression(), f.crc32(), raw)
            })
            .collect()
    }

    fn read_entry(path: &Path, name: &str) -> String {
        let mut a = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let mut s = String::new();
        a.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn decodes_targets() {
        let dir = Path::new(r"C:\Users\t\Prod\Main");
        assert_eq!(decode_target("file:///J:\\1%20-%20HOC\\db.xlsx", Some(dir)).unwrap(), PathBuf::from(r"J:\1 - HOC\db.xlsx"));
        assert_eq!(decode_target("file:///C:/a%20b/c.xlsx", None).unwrap(), PathBuf::from(r"C:\a b\c.xlsx"));
        assert_eq!(decode_target("file://srv/share/x.xlsx", None).unwrap(), PathBuf::from(r"\\srv\share\x.xlsx"));
        assert_eq!(decode_target("../Other%20Folder/x.xlsx", Some(dir)).unwrap(), PathBuf::from(r"C:\Users\t\Prod\Other Folder\x.xlsx"));
        assert_eq!(decode_target("x.xlsx", Some(dir)).unwrap(), PathBuf::from(r"C:\Users\t\Prod\Main\x.xlsx"));
        assert_eq!(decode_target("/Users/t/y.xlsx", Some(dir)).unwrap(), PathBuf::from(r"C:\Users\t\y.xlsx"));
        assert!(decode_target("https://ecco.sharepoint.com/x.xlsx", Some(dir)).is_err());
        assert!(decode_target("x.xlsx", None).is_err());
        assert_eq!(file_url(Path::new(r"C:\a b\c#1.xlsx")), "file:///C:/a%20b/c%231.xlsx");
        assert_eq!(xml_unescape("a&amp;b&#32;c&bogus;"), "a&b c&bogus;");
    }

    #[test]
    fn relinks_into_sandbox_and_keeps_other_entries_identical() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let sb = dir.path().join("sb");
        let repo = dir.path().join("repo");
        let prod = home.join("Prod");

        // Production linked workbook with its own link to a CSV.
        build_xlsx(&prod.join("Other Folder/linked.xlsx"), &[], &["../deep.csv"]);
        fs::write(prod.join("deep.csv"), "a,b").unwrap();

        // Sandbox copy of the main workbook (production folder = home\Prod\Main).
        let book = sb.join("home/Prod/Main/book.xlsm");
        let repo_target = format!("file:///{}", repo.join("x.xlsx").to_string_lossy().replace('\\', "/"));
        let extras: Vec<(&str, &[u8], CompressionMethod)> = vec![
            ("xl/vbaProject.bin", b"\x00VBA\x01", CompressionMethod::Stored),
            ("xl/connections.xml", b"<connections><connection id=\"1\" sourceFile=\"J:\\data\\q.accdb\"/></connections>", CompressionMethod::Deflated),
            ("customXml/item1.xml", b"<DataMashup xmlns=\"x\">AAA</DataMashup>", CompressionMethod::Deflated),
        ];
        build_xlsx(
            &book,
            &extras,
            &["../Other%20Folder/linked.xlsx", "https://ecco.sharepoint.com/x.xlsx", &repo_target, "missing%20file.xlsx"],
        );
        let before = raw_entries(&book);

        let report = relink_with_home(&sb, &repo, true, &home);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let main = &report.workbooks[0];
        assert!(main.error.is_none(), "{:?}", main.error);
        assert_eq!(main.depth, 0);
        assert_eq!(main.production.as_deref(), Some(prod.join("Main/book.xlsm").as_path()));
        assert_eq!(main.rewritten.len(), 2, "{:?}", main.rewritten);
        assert_eq!(main.left.len(), 2, "{:?}", main.left);
        assert!(main.notes.iter().any(|n| n.contains("q.accdb")));
        assert!(main.notes.iter().any(|n| n.contains("DataMashup")));
        assert!(main.notes.iter().any(|n| n.contains("vbaProject.bin")));
        assert!(main.notes.iter().any(|n| n.contains("not found")));

        let linked_sb = sb.join("home/Prod/Other Folder/linked.xlsx");
        assert!(linked_sb.is_file());
        assert_eq!(main.rewritten[0].to, file_url(&linked_sb));
        assert!(main.rewritten[0].to.starts_with("file:///") && main.rewritten[0].to.contains("Other%20Folder"));

        // The linked workbook was followed (depth 1) and its CSV copied.
        let linked = report.workbooks.iter().find(|w| w.path == linked_sb).unwrap();
        assert_eq!(linked.depth, 1);
        assert_eq!(linked.rewritten.len(), 1);
        assert!(sb.join("home/Prod/deep.csv").is_file());

        // Rels rewritten, every other entry byte-identical and in order.
        let after = raw_entries(&book);
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(&after) {
            assert_eq!(b.0, a.0);
            if b.0 == "xl/externalLinks/_rels/externalLink1.xml.rels" {
                assert_ne!(b.3, a.3);
            } else {
                assert_eq!(b, a, "{}", b.0);
            }
        }
        let new_rels = read_entry(&book, "xl/externalLinks/_rels/externalLink1.xml.rels");
        assert!(new_rels.contains(&format!("Target=\"{}\"", file_url(&linked_sb))));
        assert!(new_rels.contains("Target=\"https://ecco.sharepoint.com/x.xlsx\""));
        assert!(new_rels.contains(&format!("Target=\"{repo_target}\"")));
        assert!(new_rels.contains("TargetMode=\"External\""));

        // Second run: nothing changed.
        let again = relink_with_home(&sb, &repo, true, &home);
        assert!(again.workbooks.is_empty(), "{again}");
        assert_eq!(again.unchanged, 2);
    }

    #[test]
    fn maps_drive_links_without_touching_production() {
        let dir = tempfile::tempdir().unwrap();
        let sb = dir.path().join("sb");
        let book = sb.join("drives/J/1 - HOC COSTING/book.xlsx");
        build_xlsx(&book, &[], &["file:///J:\\2%20-%20SAP%20COSTING\\DATABASE\\SAP%20COSTING.xlsx"]);
        let report = relink_with_home(&sb, &dir.path().join("repo"), false, &dir.path().join("home"));
        let wb = &report.workbooks[0];
        assert_eq!(wb.production.as_deref(), Some(Path::new(r"J:\1 - HOC COSTING\book.xlsx")));
        let expected = sb.join("drives").join("J").join("2 - SAP COSTING").join("DATABASE").join("SAP COSTING.xlsx");
        assert_eq!(wb.rewritten[0].to, file_url(&expected));
        assert!(wb.notes.iter().any(|n| n.contains("not present")));

        // A rewritten link already points into the sandbox.
        fs::remove_file(sb.join(RELINK_STATE_FILE)).unwrap();
        let again = relink_with_home(&sb, &dir.path().join("repo"), false, &dir.path().join("home"));
        assert_eq!(again.workbooks[0].left[0].reason, "already points into the sandbox");

        // A non-zip workbook is reported, not fatal.
        fs::write(sb.join("broken.xlsx"), "not a zip").unwrap();
        let broken = relink_with_home(&sb, &dir.path().join("repo"), false, &dir.path().join("home"));
        assert!(broken.workbooks.iter().any(|w| w.error.is_some()));
    }
}
