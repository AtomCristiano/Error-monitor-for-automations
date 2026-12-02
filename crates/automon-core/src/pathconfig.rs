//! `automation_paths.json`, `sandbox.json` and the seasons file of a root:
//! template expansion (with wildcards for unknown placeholders) and the
//! production → sandbox path mapping shared with Python.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::fsutil::read_text_bom;
use crate::mode::Mode;
use crate::winpath::{eq_ci, wildcard_match, Prefix, WinPath};

/// Maximum number of paths a wildcard expansion returns.
pub const MAX_EXPANSION_RESULTS: usize = 200;

/// Marks an unknown placeholder while a template is turned into a pattern.
const WILDCARD: char = '\u{1}';

/// Contents of `automations/config/sandbox.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxSettings {
    /// Python's sandbox root (`{local_appdata}/automation_sandbox`), resolved.
    /// automon uses its own `sandbox_root` setting instead and passes it to
    /// Python through `AUTOMATION_SANDBOX_ROOT`.
    pub root: PathBuf,
    /// Newest files copied from a source folder.
    pub recent_file_limit: usize,
    /// Python's refresh period in days (informational for automon).
    pub refresh_after_days: u32,
    /// Source folders copied completely.
    pub full_copy_sources: BTreeSet<String>,
    /// Sources Python refreshes when production changes.
    pub refresh_on_change_sources: BTreeSet<String>,
    /// Path names that are never mirrored.
    pub passthrough: BTreeSet<String>,
    /// Path names copied from production, in file order.
    pub sources: Vec<String>,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        SandboxSettings {
            root: PathBuf::new(),
            recent_file_limit: 5,
            refresh_after_days: 7,
            full_copy_sources: BTreeSet::new(),
            refresh_on_change_sources: BTreeSet::new(),
            passthrough: BTreeSet::new(),
            sources: Vec::new(),
        }
    }
}

/// Path configuration of one root (production or development checkout).
#[derive(Clone, Debug)]
pub struct PathConfig {
    /// The root the configuration was loaded from (`{repo}`).
    pub repo: PathBuf,
    /// `{home}` (`%USERPROFILE%`); may be replaced, e.g. in tests.
    pub home: PathBuf,
    /// `{username}` (`%USERNAME%`).
    pub username: String,
    /// Development profile `paths` (`None` = JSON `null`).
    pub development: BTreeMap<String, Option<String>>,
    /// Production profile `paths` (`None` = JSON `null`).
    pub production: BTreeMap<String, Option<String>>,
    /// `sandbox.json` (defaults when the file is missing).
    pub sandbox: SandboxSettings,
    /// Distinct season values from the seasons file, sorted.
    pub seasons: Vec<String>,
}

/// `%USERPROFILE%` (Python `Path.home()` on Windows).
pub fn home_dir() -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(profile);
    }
    match (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
        (Some(drive), Some(path)) => {
            let mut joined = drive;
            joined.push(path);
            PathBuf::from(joined)
        }
        _ => PathBuf::new(),
    }
}

fn local_appdata(home: &Path) -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Local"))
}

fn read_paths(document: &Value, profile: &str, file: &Path) -> Result<BTreeMap<String, Option<String>>> {
    let Some(section) = document.get(profile) else {
        return Ok(BTreeMap::new());
    };
    let Some(paths) = section.get("paths") else {
        return Ok(BTreeMap::new());
    };
    let object = paths
        .as_object()
        .ok_or_else(|| anyhow!("'{profile}.paths' must be an object in {}", file.display()))?;
    let mut out = BTreeMap::new();
    for (name, value) in object {
        let value = match value {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => bail!("Path '{name}' in '{profile}' must be a string or null in {}", file.display()),
        };
        out.insert(name.clone(), value);
    }
    Ok(out)
}

fn string_set(document: &Value, key: &str, file: &Path) -> Result<Vec<String>> {
    match document.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow!("'{key}' must be a list of path names in {}", file.display()))
            })
            .collect(),
        Some(_) => bail!("'{key}' must be a list of path names in {}", file.display()),
    }
}

fn positive_int(document: &Value, key: &str, default: u64, file: &Path) -> Result<u64> {
    match document.get(key) {
        None => Ok(default),
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => Ok(n),
            _ => bail!("'{key}' must be a positive integer in {}", file.display()),
        },
    }
}

impl PathConfig {
    /// Load `automations/config/automation_paths.json`, `sandbox.json` and the
    /// development profile's `automation_seasons` file of `root`.
    /// A missing `sandbox.json` gives defaults; a missing seasons file gives
    /// no seasons (then `{season}` becomes a wildcard).
    pub fn load(root: &Path) -> Result<PathConfig> {
        let config_dir = root.join("automations").join("config");
        let paths_file = config_dir.join("automation_paths.json");
        let text = read_text_bom(&paths_file)
            .with_context(|| format!("Could not read automation configuration {}", paths_file.display()))?;
        let document: Value = serde_json::from_str(&text)
            .with_context(|| format!("Invalid JSON in {}", paths_file.display()))?;
        if !document.is_object() {
            bail!("Configuration must be a JSON object: {}", paths_file.display());
        }
        let home = home_dir();
        let mut config = PathConfig {
            repo: root.to_path_buf(),
            username: std::env::var("USERNAME").unwrap_or_default(),
            development: read_paths(&document, Mode::Development.as_str(), &paths_file)?,
            production: read_paths(&document, Mode::Production.as_str(), &paths_file)?,
            sandbox: SandboxSettings::default(),
            seasons: Vec::new(),
            home,
        };

        let sandbox_file = config_dir.join("sandbox.json");
        if sandbox_file.is_file() {
            config.sandbox = config.read_sandbox_settings(&sandbox_file)?;
        } else {
            config.sandbox.root = local_appdata(&config.home).join("automation_sandbox");
        }
        config.reload_seasons()?;
        Ok(config)
    }

    fn read_sandbox_settings(&self, file: &Path) -> Result<SandboxSettings> {
        let text = read_text_bom(file).with_context(|| format!("Could not read {}", file.display()))?;
        let document: Value =
            serde_json::from_str(&text).with_context(|| format!("Invalid JSON in {}", file.display()))?;
        if !document.is_object() {
            bail!("Sandbox settings must be a JSON object: {}", file.display());
        }
        let template = document
            .get("root")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("'root' must be a non-empty string in {}", file.display()))?;
        let mut values = HashMap::new();
        values.insert("local_appdata".to_string(), local_appdata(&self.home).to_string_lossy().into_owned());
        values.insert("home".to_string(), self.home.to_string_lossy().into_owned());
        values.insert("repo".to_string(), self.repo.to_string_lossy().into_owned());
        let tokens = parse_template(template)?;
        let mut root = String::new();
        for token in tokens {
            match token {
                Token::Lit(s) => root.push_str(&s),
                Token::Hole(name) => match values.get(&name) {
                    Some(v) => root.push_str(v),
                    None => bail!("Unknown placeholder {{{name}}} in sandbox root of {}", file.display()),
                },
            }
        }
        let mut sources = Vec::new();
        for name in string_set(&document, "sources", file)? {
            if !sources.contains(&name) {
                sources.push(name);
            }
        }
        let limit = positive_int(&document, "recent_file_limit", 5, file)?;
        let days = positive_int(&document, "refresh_after_days", 7, file)?;
        Ok(SandboxSettings {
            root: crate::winpath::normalize(Path::new(&root)),
            recent_file_limit: usize::try_from(limit).unwrap_or(usize::MAX),
            refresh_after_days: u32::try_from(days).unwrap_or(u32::MAX),
            full_copy_sources: string_set(&document, "full_copy_sources", file)?.into_iter().collect(),
            refresh_on_change_sources: string_set(&document, "refresh_on_change_sources", file)?
                .into_iter()
                .collect(),
            passthrough: string_set(&document, "passthrough", file)?.into_iter().collect(),
            sources,
        })
    }

    /// Re-read the seasons file (development profile `automation_seasons`),
    /// e.g. after changing [`PathConfig::home`].
    pub fn reload_seasons(&mut self) -> Result<()> {
        self.seasons.clear();
        if !matches!(self.development.get("automation_seasons"), Some(Some(_))) {
            return Ok(());
        }
        let file = self.resolve(Mode::Development, "automation_seasons", &HashMap::new())?;
        let Some(file) = file else { return Ok(()) };
        let text = match read_text_bom(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("Could not read seasons file {}", file.display())),
        };
        let document: Value =
            serde_json::from_str(&text).with_context(|| format!("Invalid JSON in {}", file.display()))?;
        let object = document
            .as_object()
            .ok_or_else(|| anyhow!("Seasons file must be a JSON object: {}", file.display()))?;
        let seasons: BTreeSet<String> = object
            .values()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        self.seasons = seasons.into_iter().collect();
        Ok(())
    }

    /// The `paths` object of a profile.
    pub fn paths(&self, profile: Mode) -> &BTreeMap<String, Option<String>> {
        match profile {
            Mode::Production => &self.production,
            Mode::Development => &self.development,
        }
    }

    /// Built-in substitutions: `home`, `username`, `repo`, and for the
    /// development profile `sandbox_root` (sandbox.json root).
    pub fn base_values(&self, profile: Mode) -> HashMap<String, String> {
        let mut values = HashMap::new();
        values.insert("home".to_string(), self.home.to_string_lossy().into_owned());
        values.insert("username".to_string(), self.username.clone());
        values.insert("repo".to_string(), self.repo.to_string_lossy().into_owned());
        if profile == Mode::Development {
            values.insert("sandbox_root".to_string(), self.sandbox.root.to_string_lossy().into_owned());
        }
        values
    }

    fn tokens(&self, profile: Mode, name: &str, known: &HashMap<String, String>) -> Result<Option<Vec<Token>>> {
        let paths = self.paths(profile);
        let template = match paths.get(name) {
            None => bail!("Path '{name}' is missing from the {profile} profile of {}", self.config_file().display()),
            Some(None) => return Ok(None),
            Some(Some(t)) => t,
        };
        let mut values = self.base_values(profile);
        values.extend(known.iter().map(|(k, v)| (k.clone(), v.clone())));
        let mut trail = vec![name.to_string()];
        resolve_tokens(template, paths, &values, &mut trail).map(Some)
    }

    /// Expand a named path of a profile into concrete paths.
    ///
    /// Placeholders are filled from `known`, the built-in values and other
    /// named paths (recursively). `{season}`, when not known, yields one path
    /// per distinct season. Every other placeholder that stays unknown
    /// becomes a wildcard for its path segment, expanded by listing
    /// directories (case-insensitive, at most [`MAX_EXPANSION_RESULTS`],
    /// missing parents give no results). A path without wildcards is
    /// returned even if it does not exist. A `null` path gives no paths.
    pub fn expand(&self, profile: Mode, name: &str, known: &HashMap<String, String>) -> Result<Vec<PathBuf>> {
        let Some(tokens) = self.tokens(profile, name, known)? else {
            return Ok(Vec::new());
        };
        let has_season = tokens.iter().any(|t| matches!(t, Token::Hole(h) if h == "season"));
        let variants: Vec<Vec<Token>> = if has_season && !self.seasons.is_empty() {
            self.seasons
                .iter()
                .map(|season| {
                    tokens
                        .iter()
                        .map(|t| match t {
                            Token::Hole(h) if h == "season" => Token::Lit(season.clone()),
                            other => other.clone(),
                        })
                        .collect()
                })
                .collect()
        } else {
            vec![tokens]
        };
        let mut out: Vec<PathBuf> = Vec::new();
        for variant in variants {
            let mut text = String::new();
            for token in &variant {
                match token {
                    Token::Lit(s) => text.push_str(s),
                    Token::Hole(_) => text.push(WILDCARD),
                }
            }
            let remaining = MAX_EXPANSION_RESULTS.saturating_sub(out.len());
            for path in expand_pattern(&text, remaining) {
                let key = path.to_string_lossy().to_lowercase();
                if !out.iter().any(|p| p.to_string_lossy().to_lowercase() == key) {
                    out.push(path);
                }
            }
            if out.len() >= MAX_EXPANSION_RESULTS {
                break;
            }
        }
        Ok(out)
    }

    /// Resolve a named path exactly: `Ok(None)` for `null`, an error when a
    /// placeholder is unknown.
    pub fn resolve(&self, profile: Mode, name: &str, known: &HashMap<String, String>) -> Result<Option<PathBuf>> {
        let Some(tokens) = self.tokens(profile, name, known)? else {
            return Ok(None);
        };
        let mut text = String::new();
        for token in tokens {
            match token {
                Token::Lit(s) => text.push_str(&s),
                Token::Hole(h) => bail!("Missing path placeholder: {h} (path '{name}')"),
            }
        }
        Ok(Some(crate::winpath::normalize(Path::new(&text))))
    }

    fn config_file(&self) -> PathBuf {
        self.repo.join("automations").join("config").join("automation_paths.json")
    }
}

/// Map a production path below the sandbox root, exactly like Python's
/// `automations/core/sandbox.py::to_sandbox_path` (with `%USERPROFILE%` as home).
/// Returns `None` for paths inside `repo` or already inside the sandbox, and
/// for relative paths.
pub fn to_sandbox_path(path: &Path, sandbox_root: &Path, repo: &Path) -> Option<PathBuf> {
    to_sandbox_path_with_home(path, sandbox_root, repo, &home_dir())
}

/// [`to_sandbox_path`] with an explicit home folder.
pub fn to_sandbox_path_with_home(path: &Path, sandbox_root: &Path, repo: &Path, home: &Path) -> Option<PathBuf> {
    let target = WinPath::from_path(path);
    if !target.is_absolute() {
        return None;
    }
    let is_under = |base: &Path| !base.as_os_str().is_empty() && target.starts_with(&WinPath::from_path(base));
    if is_under(repo) || is_under(sandbox_root) {
        return None;
    }
    let mut out = sandbox_root.to_path_buf();
    let home_path = WinPath::from_path(home);
    if !home.as_os_str().is_empty() && home_path.is_absolute() && target.starts_with(&home_path) {
        out.push("home");
        for part in &target.parts[home_path.parts.len()..] {
            out.push(part);
        }
        return Some(out);
    }
    match &target.prefix {
        Prefix::Drive(letter) => {
            out.push("drives");
            out.push(letter.to_ascii_uppercase().to_string());
        }
        Prefix::Unc(server, share) => {
            out.push("network");
            out.push(format!("{server}_{share}").replace('/', "_"));
        }
        Prefix::None => return None,
    }
    for part in &target.parts {
        out.push(part);
    }
    Some(out)
}

/// Best-effort inverse of [`to_sandbox_path_with_home`]: `home\..` and
/// `drives\<X>\..` map back; `network\..` is ambiguous and gives `None`.
pub fn from_sandbox_path(path: &Path, sandbox_root: &Path, home: &Path) -> Option<PathBuf> {
    let target = WinPath::from_path(path);
    let root = WinPath::from_path(sandbox_root);
    if !target.starts_with(&root) {
        return None;
    }
    let rest = &target.parts[root.parts.len()..];
    let (first, tail) = rest.split_first()?;
    if eq_ci(first, "home") && !home.as_os_str().is_empty() {
        let mut out = home.to_path_buf();
        out.extend(tail);
        return Some(out);
    }
    if eq_ci(first, "drives") {
        let (letter, tail) = tail.split_first()?;
        if letter.len() == 1 && letter.chars().all(|c| c.is_ascii_alphabetic()) {
            let mut out = PathBuf::from(format!("{}:\\", letter.to_ascii_uppercase()));
            out.extend(tail);
            return Some(out);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Templates (Python str.format subset)

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Lit(String),
    Hole(String),
}

/// Parse `{name}` fields like `string.Formatter().parse`: `{{`/`}}` are
/// literal braces, `:spec` and `!conv` are ignored.
fn parse_template(template: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut literal = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                literal.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                literal.push('}');
            }
            '{' => {
                let mut field = String::new();
                let mut closed = false;
                for f in chars.by_ref() {
                    if f == '}' {
                        closed = true;
                        break;
                    }
                    field.push(f);
                }
                if !closed {
                    bail!("Unmatched '{{' in path template: {template}");
                }
                let name = field.split([':', '!']).next().unwrap_or("").trim().to_string();
                if name.is_empty() {
                    bail!("Empty placeholder in path template: {template}");
                }
                if !literal.is_empty() {
                    tokens.push(Token::Lit(std::mem::take(&mut literal)));
                }
                tokens.push(Token::Hole(name));
            }
            '}' => bail!("Single '}}' in path template: {template}"),
            other => literal.push(other),
        }
    }
    if !literal.is_empty() {
        tokens.push(Token::Lit(literal));
    }
    Ok(tokens)
}

fn resolve_tokens(
    template: &str,
    paths: &BTreeMap<String, Option<String>>,
    values: &HashMap<String, String>,
    trail: &mut Vec<String>,
) -> Result<Vec<Token>> {
    let mut out = Vec::new();
    for token in parse_template(template)? {
        match token {
            Token::Lit(s) => out.push(Token::Lit(s)),
            Token::Hole(field) => {
                if let Some(value) = values.get(&field) {
                    out.push(Token::Lit(value.clone()));
                } else if trail.contains(&field) {
                    bail!("Circular path reference: {} -> {field}", trail.join(" -> "));
                } else if let Some(entry) = paths.get(&field) {
                    let Some(inner) = entry else {
                        bail!("Path '{}' refers to '{field}', which is null", trail.join(" -> "));
                    };
                    trail.push(field);
                    let resolved = resolve_tokens(inner, paths, values, trail)?;
                    trail.pop();
                    out.extend(resolved);
                } else {
                    out.push(Token::Hole(field));
                }
            }
        }
    }
    Ok(out)
}

/// Turn a path text containing [`WILDCARD`] marks into existing paths.
fn expand_pattern(text: &str, limit: usize) -> Vec<PathBuf> {
    let parsed = WinPath::parse(text);
    if !text.contains(WILDCARD) {
        return if limit == 0 { Vec::new() } else { vec![parsed.to_path_buf()] };
    }
    if !parsed.is_absolute() || limit == 0 {
        return Vec::new();
    }
    let mut candidates = vec![parsed.anchor_path()];
    let last = parsed.parts.len().saturating_sub(1);
    for (index, part) in parsed.parts.iter().enumerate() {
        if !part.contains(WILDCARD) {
            for candidate in &mut candidates {
                candidate.push(part);
            }
            continue;
        }
        let pieces: Vec<&str> = part.split(WILDCARD).collect();
        let mut next = Vec::new();
        'outer: for candidate in &candidates {
            let Ok(entries) = fs::read_dir(candidate) else { continue };
            let mut matched: Vec<PathBuf> = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !wildcard_match(&pieces, &name) {
                    continue;
                }
                let path = entry.path();
                if index < last && !path.is_dir() {
                    continue;
                }
                matched.push(path);
            }
            matched.sort();
            for path in matched {
                next.push(path);
                if index == last && next.len() >= limit {
                    break 'outer;
                }
            }
        }
        candidates = next;
        if candidates.is_empty() {
            return candidates;
        }
    }
    candidates.retain(|p| p.exists());
    candidates.truncate(limit);
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// Mirrors tests/test_automation_sandbox.py::test_mapping_keeps_production_structure_below_home_and_drives.
    #[test]
    fn mapping_keeps_production_structure_below_home_and_drives() {
        let home = p(r"C:\Users\tester");
        let root = p(r"C:\Users\tester\AppData\Local\automon\sandbox");
        let repo = p(r"C:\Users\tester\OneDrive - ECCO\Documents\code");
        let cases: Vec<(&str, Option<PathBuf>)> = vec![
            (r"C:\Users\tester\OneDrive\a.xlsx", Some(root.join("home").join("OneDrive").join("a.xlsx"))),
            ("J:/1 - HOC COSTING/db.xlsx", Some(root.join("drives").join("J").join("1 - HOC COSTING").join("db.xlsx"))),
            (r"C:\Users\tester\AppData\Local\automon\sandbox\already.xlsx", None),
            (r"C:\Users\tester\OneDrive - ECCO\Documents\code\automations\x.json", None),
            // Case-insensitive comparisons, normalization and other anchors.
            (r"c:\users\TESTER\onedrive\a.xlsx", Some(root.join("home").join("onedrive").join("a.xlsx"))),
            (r"C:\USERS\tester\appdata\local\AUTOMON\sandbox\x", None),
            (r"j:\x\..\y\.\z.xlsx", Some(root.join("drives").join("J").join("y").join("z.xlsx"))),
            ("C:/TEMP/E2E/out.xlsx", Some(root.join("drives").join("C").join("TEMP").join("E2E").join("out.xlsx"))),
            (r"\\server\share\dir\f.xlsx", Some(root.join("network").join("server_share").join("dir").join("f.xlsx"))),
            ("//server/share/f.xlsx", Some(root.join("network").join("server_share").join("f.xlsx"))),
            (r"C:\Users\testerX\f.xlsx", Some(root.join("drives").join("C").join("Users").join("testerX").join("f.xlsx"))),
            ("relative/x.xlsx", None),
        ];
        for (input, expected) in cases {
            assert_eq!(to_sandbox_path_with_home(Path::new(input), &root, &repo, &home), expected, "{input}");
        }
    }

    #[test]
    fn inverse_mapping() {
        let home = p(r"C:\Users\tester");
        let root = p(r"D:\sb");
        assert_eq!(from_sandbox_path(&p(r"D:\sb\home\OneDrive\a.xlsx"), &root, &home), Some(p(r"C:\Users\tester\OneDrive\a.xlsx")));
        assert_eq!(from_sandbox_path(&p(r"D:\SB\drives\j\x\y.xlsx"), &root, &home), Some(p(r"J:\x\y.xlsx")));
        assert_eq!(from_sandbox_path(&p(r"D:\sb\network\s_h\y.xlsx"), &root, &home), None);
        assert_eq!(from_sandbox_path(&p(r"D:\other\y.xlsx"), &root, &home), None);
    }

    #[test]
    fn template_parsing() {
        assert_eq!(
            parse_template("{a}/x {{b}} {c:02d}").unwrap(),
            vec![
                Token::Hole("a".into()),
                Token::Lit("/x {b} ".into()),
                Token::Hole("c".into())
            ]
        );
        assert!(parse_template("{a").is_err());
        assert!(parse_template("a}").is_err());
        assert!(parse_template("{}").is_err());
    }

    fn write_config(root: &Path, home: &Path) {
        let config = root.join("automations").join("config");
        fs::create_dir_all(&config).unwrap();
        let paths = serde_json::json!({
            "development": {"paths": {
                "automation_seasons": "{repo}/automations/config/automation_seasons.json",
                "lock": "{sandbox_root}/locks/x.lock"
            }},
            "production": {"paths": {
                "docs": "{home}/Docs",
                "plan": "{docs}/{season}/Planning Cycle Tasks - {season}.xlsx",
                "signed": "{docs}/{season}/{unit}/SIGNED PRICES",
                "tmpl": "{docs}/{season_folder}/T {season}.xlsx",
                "disabled": null,
                "uses_disabled": "{disabled}/x",
                "loop_a": "{loop_b}/a",
                "loop_b": "{loop_a}/b",
                "drive": "Q:/no such drive/{unit}/x.xlsx"
            }}
        });
        fs::write(config.join("automation_paths.json"), serde_json::to_string(&paths).unwrap()).unwrap();
        fs::write(
            config.join("sandbox.json"),
            "\u{feff}{\"root\": \"{local_appdata}/automation_sandbox\", \"recent_file_limit\": 3, \"sources\": [\"plan\", \"signed\", \"plan\"], \"full_copy_sources\": [\"signed\"]}",
        )
        .unwrap();
        fs::write(config.join("automation_seasons.json"), r#"{"HOC": "SS27", "E2E": "AW27", "P7": "SS27"}"#).unwrap();
        let docs = home.join("Docs");
        for (dir, files) in [
            ("SS27/BA/SIGNED PRICES", vec![]),
            ("SS27/OUT/SIGNED PRICES", vec![]),
            ("SS27/NOSIGNED", vec![]),
            ("AW27/BA/SIGNED PRICES", vec![]),
            ("SS27 FOLDER", vec!["T SS27.xlsx", "T AW27.xlsx"]),
        ] {
            fs::create_dir_all(docs.join(dir)).unwrap();
            for f in files {
                fs::write(docs.join(dir).join(f), "x").unwrap();
            }
        }
    }

    fn load(root: &Path, home: &Path) -> PathConfig {
        let mut cfg = PathConfig::load(root).unwrap();
        cfg.home = home.to_path_buf();
        cfg
    }

    #[test]
    fn load_and_expand() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("code");
        let home = dir.path().join("home");
        write_config(&root, &home);
        let cfg = load(&root, &home);
        assert_eq!(cfg.seasons, ["AW27", "SS27"]);
        assert_eq!(cfg.sandbox.recent_file_limit, 3);
        assert_eq!(cfg.sandbox.sources, ["plan", "signed"]);
        assert!(cfg.sandbox.full_copy_sources.contains("signed"));
        assert!(cfg.sandbox.root.ends_with("automation_sandbox"));

        let none = HashMap::new();
        let docs = home.join("Docs");
        // {season} → one path per season, kept even when missing.
        let plans = cfg.expand(Mode::Production, "plan", &none).unwrap();
        assert_eq!(
            plans,
            vec![
                normalize_join(&docs, "AW27/Planning Cycle Tasks - AW27.xlsx"),
                normalize_join(&docs, "SS27/Planning Cycle Tasks - SS27.xlsx"),
            ]
        );
        // Known season wins.
        let known: HashMap<String, String> = [("season".to_string(), "SS27".to_string())].into();
        assert_eq!(cfg.expand(Mode::Production, "plan", &known).unwrap().len(), 1);
        // {unit} → wildcard segment; only existing matches.
        let signed = cfg.expand(Mode::Production, "signed", &none).unwrap();
        assert_eq!(
            signed,
            vec![
                normalize_join(&docs, "AW27/BA/SIGNED PRICES"),
                normalize_join(&docs, "SS27/BA/SIGNED PRICES"),
                normalize_join(&docs, "SS27/OUT/SIGNED PRICES"),
            ]
        );
        // Wildcard inside a segment, case-insensitive.
        let tmpl = cfg.expand(Mode::Production, "tmpl", &known).unwrap();
        assert_eq!(tmpl, vec![normalize_join(&docs, "SS27 FOLDER/T SS27.xlsx")]);
        // Missing drive: no results, no error.
        assert!(cfg.expand(Mode::Production, "drive", &none).unwrap().is_empty());
        // null → nothing; references to null, loops and unknown names → errors.
        assert!(cfg.expand(Mode::Production, "disabled", &none).unwrap().is_empty());
        assert!(cfg.expand(Mode::Production, "uses_disabled", &none).is_err());
        assert!(cfg.expand(Mode::Production, "loop_a", &none).unwrap_err().to_string().contains("Circular"));
        assert!(cfg.expand(Mode::Production, "nope", &none).is_err());
        // Development profile knows {sandbox_root}.
        let lock = cfg.resolve(Mode::Development, "lock", &none).unwrap().unwrap();
        assert!(lock.starts_with(&cfg.sandbox.root));
        assert!(cfg.resolve(Mode::Production, "plan", &none).is_err());
        assert_eq!(cfg.resolve(Mode::Production, "disabled", &none).unwrap(), None);
    }

    fn normalize_join(base: &Path, rel: &str) -> PathBuf {
        crate::winpath::normalize(&base.join(rel))
    }

    #[test]
    fn expansion_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_EXPANSION_RESULTS + 20) {
            fs::write(dir.path().join(format!("f{i}.txt")), "").unwrap();
        }
        let pattern = format!("{}\\f{WILDCARD}.txt", dir.path().display());
        assert_eq!(expand_pattern(&pattern, MAX_EXPANSION_RESULTS).len(), MAX_EXPANSION_RESULTS);
    }
}
