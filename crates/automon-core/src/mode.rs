//! Production/development mode rule (`automations/core/runtime_mode.py`).

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Runtime mode selected by the root folder name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Folder name contains `production` (case-insensitive).
    Production,
    /// Any other folder name.
    Development,
}

impl Mode {
    /// `"production"` or `"development"`, as used by Python and the API.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Production => "production",
            Mode::Development => "development",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Mode of a root: its folder *name* containing `production`
/// (case-insensitive) means production, anything else development.
pub fn mode_of_root(root: &Path) -> Mode {
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.contains("production") {
        Mode::Production
    } else {
        Mode::Development
    }
}

/// Problems that prevent running automations from `root` with `python` in
/// the `expected` mode. Empty means usable.
pub fn validate_root(root: &Path, python: &Path, expected: Mode) -> Vec<String> {
    let mut problems = Vec::new();
    if root.as_os_str().is_empty() {
        problems.push(format!("The {expected} root folder is not set"));
    } else if !root.is_dir() {
        problems.push(format!("Root folder not found: {}", root.display()));
    } else {
        let config = root.join("automations").join("config").join("automation_paths.json");
        if !config.is_file() {
            problems.push(format!("Missing configuration file: {}", config.display()));
        }
    }
    if python.as_os_str().is_empty() {
        problems.push(format!("The {expected} Python interpreter is not set"));
    } else if !python.is_file() {
        problems.push(format!("Python interpreter not found: {}", python.display()));
    }
    if !root.as_os_str().is_empty() {
        let actual = mode_of_root(root);
        if actual != expected {
            problems.push(format!(
                "Root folder name '{}' selects {actual} mode, but {expected} is required{}",
                root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                if expected == Mode::Production {
                    " (the folder name must contain 'production')"
                } else {
                    " (the folder name must not contain 'production')"
                }
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_follows_folder_name() {
        assert_eq!(mode_of_root(Path::new(r"C:\x\Automations-PRODUCTION")), Mode::Production);
        assert_eq!(mode_of_root(Path::new(r"C:\production\code")), Mode::Development);
        assert_eq!(mode_of_root(Path::new(r"C:\x\code\")), Mode::Development);
    }

    #[test]
    fn validate_reports_every_problem() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("code");
        let problems = validate_root(&root, &root.join("python.exe"), Mode::Production);
        assert_eq!(problems.len(), 3, "{problems:?}");

        let config = root.join("automations").join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("automation_paths.json"), "{}").unwrap();
        let python = root.join("python.exe");
        std::fs::write(&python, "").unwrap();
        assert!(validate_root(&root, &python, Mode::Development).is_empty());
        let wrong = validate_root(&root, &python, Mode::Production);
        assert_eq!(wrong.len(), 1);
        assert!(wrong[0].contains("development mode"));
    }
}
