//! Discovery of runnable automations in `automations/other` and `automations/sap`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::settings::Settings;

/// Automation category (= folder below `automations/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    /// `automations/other` (Excel based).
    Other,
    /// `automations/sap` (SAP GUI based).
    Sap,
}

impl Category {
    /// All categories in sort order.
    pub const ALL: [Category; 2] = [Category::Other, Category::Sap];

    /// Folder name below `automations/`.
    pub fn folder(self) -> &'static str {
        match self {
            Category::Other => "other",
            Category::Sap => "sap",
        }
    }

    /// Default timeout: `sap` 8 h, `other` 23.5 h.
    pub fn default_timeout(self) -> Duration {
        match self {
            Category::Other => Duration::from_secs(23 * 3600 + 1800),
            Category::Sap => Duration::from_secs(8 * 3600),
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.folder())
    }
}

/// A runnable automation script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Automation {
    /// File stem, e.g. `E2E`.
    pub id: String,
    /// Module run with `python -m`, e.g. `automations.sap.E2E`.
    pub module: String,
    /// Absolute script path.
    pub script: PathBuf,
    /// Category (folder).
    pub category: Category,
    /// API name: settings override, `AUTOMATION_NAME`, or the file stem.
    pub api_name: String,
    /// Timeout: settings override or the category default.
    pub timeout: Duration,
}

impl Automation {
    /// `error.txt` next to the script, where scripts write crash text.
    pub fn error_txt(&self) -> PathBuf {
        self.script.with_file_name("error.txt")
    }
}

fn main_guard_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?m)^if\s+__name__\s*==\s*['"]__main__['"]\s*:"#).expect("valid regex"))
}

fn automation_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?m)^AUTOMATION_NAME\s*(?::\s*[A-Za-z_][\w\.\[\]]*\s*)?=\s*(?:"([^"\r\n]*)"|'([^'\r\n]*)')"#)
            .expect("valid regex")
    })
}

/// `AUTOMATION_NAME = "..."` at module level, if present.
pub fn parse_automation_name(source: &str) -> Option<String> {
    let caps = automation_name_regex().captures(source)?;
    let name = caps.get(1).or_else(|| caps.get(2))?.as_str().trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Whether the source has an `if __name__ == "__main__":` guard.
pub fn has_main_guard(source: &str) -> bool {
    main_guard_regex().is_match(source)
}

/// Runnable automations of `root`, sorted by category then id
/// (case-insensitive).
pub fn discover(root: &Path, settings: &Settings) -> Result<Vec<Automation>> {
    let base = root.join("automations");
    if !base.is_dir() {
        bail!("No automations folder in {}", root.display());
    }
    let mut found = Vec::new();
    for category in Category::ALL {
        let folder = base.join(category.folder());
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("Could not list {}", folder.display())),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_py = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("py"));
            if !is_py || !path.is_file() {
                continue;
            }
            let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            if stem == "__init__" {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            let source = String::from_utf8_lossy(&bytes);
            if !has_main_guard(&source) {
                continue;
            }
            let overrides = settings.automation_override(&stem);
            let api_name = overrides
                .and_then(|o| o.api_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| parse_automation_name(&source))
                .unwrap_or_else(|| stem.clone());
            let timeout = overrides
                .and_then(|o| o.timeout_hours)
                .filter(|h| h.is_finite() && *h > 0.0)
                .map(|h| Duration::from_secs_f64(h * 3600.0))
                .unwrap_or_else(|| category.default_timeout());
            found.push(Automation {
                module: format!("automations.{}.{}", category.folder(), stem),
                id: stem,
                script: path,
                category,
                api_name,
                timeout,
            });
        }
    }
    found.sort_by(|a, b| {
        (a.category, a.id.to_lowercase(), &a.id).cmp(&(b.category, b.id.to_lowercase(), &b.id))
    });
    Ok(found)
}

/// The automation with id `id` (case-insensitive), if any.
pub fn find(root: &Path, settings: &Settings, id: &str) -> Result<Option<Automation>> {
    let all = discover(root, settings)?;
    Ok(all
        .iter()
        .find(|a| a.id == id)
        .or_else(|| all.iter().find(|a| a.id.eq_ignore_ascii_case(id)))
        .cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::AutomationOverride;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn parses_names_and_guards() {
        assert_eq!(parse_automation_name("x=1\nAUTOMATION_NAME      = \"P7 TO TEMPLATES\"\n").as_deref(), Some("P7 TO TEMPLATES"));
        assert_eq!(parse_automation_name("AUTOMATION_NAME: str = 'E2E'").as_deref(), Some("E2E"));
        assert_eq!(parse_automation_name("    AUTOMATION_NAME = \"nested\""), None);
        assert!(has_main_guard("def f():\n    pass\n\nif __name__ == '__main__':\n    f()\n"));
        assert!(!has_main_guard("# if __name__ == \"__main__\":\n"));
    }

    #[test]
    fn discovers_sorted_with_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let guard = "\nif __name__ == \"__main__\":\n    main()\n";
        write(&root.join("automations/sap/E2E.py"), &format!("AUTOMATION_NAME = \"E2E\"{guard}"));
        write(&root.join("automations/sap/stock_missing.py"), guard);
        write(&root.join("automations/sap/sap_window.py"), "def x(): pass\n");
        write(&root.join("automations/sap/__init__.py"), guard);
        write(&root.join("automations/other/P7_TO_TEMPLATES.py"), &format!("AUTOMATION_NAME = \"P7 TO TEMPLATES\"{guard}"));
        write(&root.join("automations/other/notes.txt"), guard);

        let mut settings = Settings::default();
        settings.automations.insert(
            "e2e".to_string(),
            AutomationOverride { api_name: Some("E2E OVERRIDE".to_string()), timeout_hours: Some(1.5) },
        );
        let found = discover(root, &settings).unwrap();
        let ids: Vec<_> = found.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["P7_TO_TEMPLATES", "E2E", "stock_missing"]);
        assert_eq!(found[0].api_name, "P7 TO TEMPLATES");
        assert_eq!(found[0].timeout, Duration::from_secs(84_600));
        assert_eq!(found[0].module, "automations.other.P7_TO_TEMPLATES");
        assert_eq!(found[1].api_name, "E2E OVERRIDE");
        assert_eq!(found[1].timeout, Duration::from_secs(5400));
        assert_eq!(found[2].api_name, "stock_missing");
        assert_eq!(found[2].timeout, Duration::from_secs(28_800));
        assert_eq!(found[2].error_txt(), root.join("automations").join("sap").join("error.txt"));

        assert_eq!(find(root, &settings, "STOCK_MISSING").unwrap().unwrap().id, "stock_missing");
        assert!(find(root, &settings, "nope").unwrap().is_none());
        assert!(discover(&root.join("missing"), &settings).is_err());
    }
}
