//! `automon.toml`: user settings with placeholder expansion.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::mode::Mode;

/// Settings file name, next to the executable.
pub const SETTINGS_FILE_NAME: &str = "automon.toml";
/// Default monitor API base URL.
pub const DEFAULT_API_URL: &str =
    "https://api-automation-dshta5hpembgckhq.westeurope-01.azurewebsites.net";
/// Environment variable that overrides the API URL.
pub const API_URL_ENV: &str = "AUTOMATION_MONITOR_API_URL";

/// Per-automation overrides, keyed by automation id (file stem).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationOverride {
    /// Name registered in the monitor API (instead of `AUTOMATION_NAME`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_name: Option<String>,
    /// Timeout in hours (instead of the category default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_hours: Option<f64>,
}

/// Raw settings as stored in `automon.toml`. Path values may contain
/// `{production}`, `{development}` and `%VAR%` placeholders.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Production checkout (folder name contains `production`).
    pub production_root: String,
    /// Python used for production runs.
    pub production_python: String,
    /// Development checkout.
    pub development_root: String,
    /// Python used for debug runs.
    pub development_python: String,
    /// Sandbox folder for debug runs.
    pub sandbox_root: String,
    /// Monitor API base URL (the environment variable wins).
    pub api_url: String,
    /// Close zombie Excel before SAP scripts too.
    pub sap_scripts_close_excel: bool,
    /// Stop a debug run that opens a workbook outside the sandbox.
    pub strict_excel_guard: bool,
    /// How long a production run waits for the machine lock.
    pub production_wait_minutes: u64,
    /// Excel process names.
    pub excel_process_names: Vec<String>,
    /// SAP GUI process names.
    pub sap_process_names: Vec<String>,
    /// Folder for events, running markers and run folders.
    pub data_dir: String,
    /// Per-automation overrides keyed by automation id.
    pub automations: BTreeMap<String, AutomationOverride>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            production_root: String::new(),
            production_python: r"{production}\.venv\Scripts\python.exe".to_string(),
            development_root: String::new(),
            development_python: r"{development}\venv\Scripts\python.exe".to_string(),
            sandbox_root: r"%LOCALAPPDATA%\automon\sandbox".to_string(),
            api_url: DEFAULT_API_URL.to_string(),
            sap_scripts_close_excel: true,
            strict_excel_guard: false,
            production_wait_minutes: 30,
            excel_process_names: vec!["excel.exe".to_string()],
            sap_process_names: [
                "saplogon.exe",
                "sapgui.exe",
                "sapguiserver.exe",
                "sapguicontrolplugin.exe",
                "saplgpad.exe",
                "sapnativemessaginghost.exe",
                "sapshcut.exe",
                "nwbc.exe",
                "sapbusinessclient.exe",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            data_dir: r"%LOCALAPPDATA%\automon".to_string(),
            automations: BTreeMap::new(),
        }
    }
}

/// Settings with every placeholder expanded.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSettings {
    /// Production checkout.
    pub production_root: PathBuf,
    /// Production Python.
    pub production_python: PathBuf,
    /// Development checkout.
    pub development_root: PathBuf,
    /// Development Python.
    pub development_python: PathBuf,
    /// Sandbox folder.
    pub sandbox_root: PathBuf,
    /// Data folder (events, running markers, run folders).
    pub data_dir: PathBuf,
    /// Effective API URL: env `AUTOMATION_MONITOR_API_URL`, then settings, then default.
    pub api_url: String,
    /// See [`Settings::sap_scripts_close_excel`].
    pub sap_scripts_close_excel: bool,
    /// See [`Settings::strict_excel_guard`].
    pub strict_excel_guard: bool,
    /// Lock wait for production runs.
    pub production_wait: Duration,
    /// Excel process names.
    pub excel_process_names: Vec<String>,
    /// SAP process names.
    pub sap_process_names: Vec<String>,
    /// Per-automation overrides.
    pub automations: BTreeMap<String, AutomationOverride>,
}

impl ResolvedSettings {
    /// Root folder for a mode.
    pub fn root(&self, mode: Mode) -> &Path {
        match mode {
            Mode::Production => &self.production_root,
            Mode::Development => &self.development_root,
        }
    }

    /// Python interpreter for a mode.
    pub fn python(&self, mode: Mode) -> &Path {
        match mode {
            Mode::Production => &self.production_python,
            Mode::Development => &self.development_python,
        }
    }

    /// `<data_dir>\runs`, parent of per-run folders.
    pub fn runs_dir(&self) -> PathBuf {
        self.data_dir.join("runs")
    }
}

impl Settings {
    /// `automon.toml` next to the running executable (or the current folder).
    pub fn default_path() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(SETTINGS_FILE_NAME)))
            .unwrap_or_else(|| PathBuf::from(SETTINGS_FILE_NAME))
    }

    /// Load the file, or the defaults when it does not exist.
    pub fn load_or_default(path: &Path) -> Result<Settings> {
        match fs::read(path) {
            Ok(bytes) => {
                let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                let text = String::from_utf8_lossy(bytes);
                toml::from_str(&text).with_context(|| format!("Invalid settings file {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e).with_context(|| format!("Could not read {}", path.display())),
        }
    }

    /// Write the settings as TOML (through a temporary file).
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("Could not serialize settings")?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Could not create {}", parent.display()))?;
            }
        }
        let tmp = crate::fsutil::with_suffix(path, ".tmp");
        fs::write(&tmp, text).with_context(|| format!("Could not write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("Could not replace {}", path.display()))
    }

    /// Override for an automation id (case-insensitive key match).
    pub fn automation_override(&self, id: &str) -> Option<&AutomationOverride> {
        self.automations
            .get(id)
            .or_else(|| self.automations.iter().find(|(k, _)| k.eq_ignore_ascii_case(id)).map(|(_, v)| v))
    }

    /// Expand `{production}`, `{development}` and `%VAR%` in every path.
    pub fn resolved(&self) -> ResolvedSettings {
        let env_lookup = |name: &str| std::env::var(name).ok();
        let api_env = std::env::var(API_URL_ENV).ok();
        self.resolved_with(&env_lookup, api_env.as_deref())
    }

    /// [`Settings::resolved`] with an explicit environment (for tests).
    pub fn resolved_with(&self, env: &dyn Fn(&str) -> Option<String>, api_env: Option<&str>) -> ResolvedSettings {
        let production = expand_env(&self.production_root, env);
        let development = expand_env(&self.development_root, env);
        let expand = |value: &str| -> PathBuf {
            let replaced = value
                .replace("{production}", production.trim_end_matches(['\\', '/']))
                .replace("{development}", development.trim_end_matches(['\\', '/']));
            PathBuf::from(expand_env(&replaced, env))
        };
        let api_url = [api_env.unwrap_or(""), self.api_url.as_str()]
            .into_iter()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or(DEFAULT_API_URL)
            .trim_end_matches('/')
            .to_string();
        ResolvedSettings {
            production_root: PathBuf::from(&production),
            production_python: expand(&self.production_python),
            development_root: PathBuf::from(&development),
            development_python: expand(&self.development_python),
            sandbox_root: expand(&self.sandbox_root),
            data_dir: expand(&self.data_dir),
            api_url,
            sap_scripts_close_excel: self.sap_scripts_close_excel,
            strict_excel_guard: self.strict_excel_guard,
            production_wait: Duration::from_secs(self.production_wait_minutes.saturating_mul(60)),
            excel_process_names: self.excel_process_names.clone(),
            sap_process_names: self.sap_process_names.clone(),
            automations: self.automations.clone(),
        }
    }
}

/// Replace `%VAR%` with environment values; unknown variables stay as written.
pub fn expand_env(value: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 && !after[..end].contains(['\\', '/', ' ']) => {
                let name = &after[..end];
                match env(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        match name {
            "LOCALAPPDATA" => Some(r"C:\Users\u\AppData\Local".to_string()),
            "USERPROFILE" => Some(r"C:\Users\u".to_string()),
            _ => None,
        }
    }

    #[test]
    fn resolved_expands_placeholders() {
        let settings = Settings {
            production_root: r"%USERPROFILE%\automations-production\".to_string(),
            development_root: r"C:\dev\code".to_string(),
            ..Settings::default()
        };
        let r = settings.resolved_with(&env, None);
        assert_eq!(r.production_python, PathBuf::from(r"C:\Users\u\automations-production\.venv\Scripts\python.exe"));
        assert_eq!(r.development_python, PathBuf::from(r"C:\dev\code\venv\Scripts\python.exe"));
        assert_eq!(r.sandbox_root, PathBuf::from(r"C:\Users\u\AppData\Local\automon\sandbox"));
        assert_eq!(r.data_dir, PathBuf::from(r"C:\Users\u\AppData\Local\automon"));
        assert_eq!(r.api_url, DEFAULT_API_URL);
        assert_eq!(r.production_wait, Duration::from_secs(1800));
        assert_eq!(settings.resolved_with(&env, Some("http://localhost:1/")).api_url, "http://localhost:1");
    }

    #[test]
    fn expand_env_leaves_unknown_and_lone_percent() {
        assert_eq!(expand_env("%NOPE%\\x", &env), "%NOPE%\\x");
        assert_eq!(expand_env("50% of %USERPROFILE%", &env), r"50% of C:\Users\u");
    }

    #[test]
    fn toml_round_trip_and_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("automon.toml");
        assert_eq!(Settings::load_or_default(&path).unwrap(), Settings::default());

        let mut settings = Settings {
            production_root: r"D:\automations-production".to_string(),
            ..Settings::default()
        };
        settings.automations.insert(
            "E2E".to_string(),
            AutomationOverride { api_name: Some("E2E X".to_string()), timeout_hours: Some(2.5) },
        );
        settings.save(&path).unwrap();
        assert_eq!(Settings::load_or_default(&path).unwrap(), settings);
        assert_eq!(settings.automation_override("e2e").unwrap().timeout_hours, Some(2.5));

        fs::write(&path, "strict_excel_guard = true\n[automations.HOC_TO_TEMPLATES]\ntimeout_hours = 3\n").unwrap();
        let partial = Settings::load_or_default(&path).unwrap();
        assert!(partial.strict_excel_guard);
        assert_eq!(partial.production_wait_minutes, 30);
        assert_eq!(partial.automations["HOC_TO_TEMPLATES"].timeout_hours, Some(3.0));

        fs::write(&path, "production_wait_minutes = \"x\"").unwrap();
        assert!(Settings::load_or_default(&path).is_err());
    }
}
