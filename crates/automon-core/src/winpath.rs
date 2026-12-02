//! Lexical Windows path handling that mirrors Python's `os.path.normpath` and
//! `PureWindowsPath` comparisons (case-insensitive), independent of the disk.

use std::path::{Path, PathBuf};

/// Drive or UNC share of a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Prefix {
    None,
    Drive(char),
    Unc(String, String),
}

/// A lexically normalized Windows path.
#[derive(Clone, Debug)]
pub(crate) struct WinPath {
    pub prefix: Prefix,
    /// True when the path starts at the root of its prefix (`C:\x`, `\\s\sh\x`, `\x`).
    pub rooted: bool,
    pub parts: Vec<String>,
}

impl WinPath {
    /// Parse and normalize (`/` → `\`, collapse separators, drop `.`, resolve `..`).
    pub fn parse(text: &str) -> WinPath {
        let mut s = text.replace('/', "\\");
        // Extended-length prefixes: \\?\C:\x and \\?\UNC\server\share\x
        if let Some(rest) = s.strip_prefix("\\\\?\\") {
            s = if let Some(unc) = rest.strip_prefix("UNC\\") {
                format!("\\\\{unc}")
            } else {
                rest.to_string()
            };
        }
        let (prefix, rest, rooted) = if let Some(rest) = s.strip_prefix("\\\\") {
            let mut pieces = rest.splitn(3, '\\');
            let server = pieces.next().unwrap_or("").to_string();
            let share = pieces.next().unwrap_or("").to_string();
            let tail = pieces.next().unwrap_or("").to_string();
            if server.is_empty() || share.is_empty() {
                (Prefix::None, rest.to_string(), true)
            } else {
                (Prefix::Unc(server, share), tail, true)
            }
        } else {
            let bytes = s.as_bytes();
            if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
                let drive = bytes[0] as char;
                let tail = &s[2..];
                let rooted = tail.starts_with('\\');
                (Prefix::Drive(drive), tail.to_string(), rooted)
            } else {
                let rooted = s.starts_with('\\');
                (Prefix::None, s.clone(), rooted)
            }
        };
        let mut parts: Vec<String> = Vec::new();
        for piece in rest.split('\\') {
            match piece {
                "" | "." => {}
                ".." => {
                    if parts.last().is_some_and(|p| p != "..") {
                        parts.pop();
                    } else if !rooted {
                        parts.push("..".to_string());
                    }
                }
                other => parts.push(other.to_string()),
            }
        }
        WinPath { prefix, rooted, parts }
    }

    /// Parse a `Path`.
    pub fn from_path(path: &Path) -> WinPath {
        WinPath::parse(&path.to_string_lossy())
    }

    /// Absolute in the Python sense: a drive or share plus a root.
    pub fn is_absolute(&self) -> bool {
        self.rooted && !matches!(self.prefix, Prefix::None)
    }

    /// The anchor text, e.g. `C:\` or `\\server\share\`.
    pub fn anchor(&self) -> String {
        let mut out = match &self.prefix {
            Prefix::None => String::new(),
            Prefix::Drive(d) => format!("{d}:"),
            Prefix::Unc(server, share) => format!("\\\\{server}\\{share}"),
        };
        if self.rooted {
            out.push('\\');
        }
        out
    }

    /// Path of the anchor alone.
    pub fn anchor_path(&self) -> PathBuf {
        PathBuf::from(self.anchor())
    }

    /// Back to a `PathBuf` with backslashes.
    pub fn to_path_buf(&self) -> PathBuf {
        let mut out = self.anchor();
        out.push_str(&self.parts.join("\\"));
        PathBuf::from(out)
    }

    fn same_prefix(&self, other: &WinPath) -> bool {
        match (&self.prefix, &other.prefix) {
            (Prefix::None, Prefix::None) => true,
            (Prefix::Drive(a), Prefix::Drive(b)) => a.eq_ignore_ascii_case(b),
            (Prefix::Unc(s1, h1), Prefix::Unc(s2, h2)) => eq_ci(s1, s2) && eq_ci(h1, h2),
            _ => false,
        }
    }

    /// Case-insensitive `is_relative_to`.
    pub fn starts_with(&self, base: &WinPath) -> bool {
        self.same_prefix(base)
            && self.rooted == base.rooted
            && base.parts.len() <= self.parts.len()
            && base.parts.iter().zip(&self.parts).all(|(a, b)| eq_ci(a, b))
    }
}

/// Case-insensitive comparison (Python `str.lower`).
pub(crate) fn eq_ci(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

/// Lexical normalization of a path (`os.path.normpath` on Windows).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    WinPath::from_path(path).to_path_buf()
}

/// Case-insensitive glob match of a file name against pattern pieces that
/// were separated by wildcards (`["Planning Cycle Tasks - ", ".xlsx"]`).
pub(crate) fn wildcard_match(pieces: &[&str], name: &str) -> bool {
    let name = name.to_lowercase();
    let pieces: Vec<String> = pieces.iter().map(|p| p.to_lowercase()).collect();
    if pieces.len() == 1 {
        return name == pieces[0];
    }
    let first = &pieces[0];
    let last = &pieces[pieces.len() - 1];
    if !name.starts_with(first.as_str()) || name.len() < first.len() + last.len() {
        return false;
    }
    if !name.ends_with(last.as_str()) {
        return false;
    }
    let mut middle = &name[first.len()..name.len() - last.len()];
    for piece in &pieces[1..pieces.len() - 1] {
        match middle.find(piece.as_str()) {
            Some(index) => middle = &middle[index + piece.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_normalizes_like_normpath() {
        assert_eq!(WinPath::parse("C:/a//b/./c/../d").to_path_buf(), PathBuf::from(r"C:\a\b\d"));
        assert_eq!(WinPath::parse(r"\\srv\share\x\y").to_path_buf(), PathBuf::from(r"\\srv\share\x\y"));
        assert_eq!(WinPath::parse("//srv/share/x").prefix, Prefix::Unc("srv".into(), "share".into()));
        assert!(!WinPath::parse("relative/x").is_absolute());
        assert!(!WinPath::parse(r"\rooted\no\drive").is_absolute());
        assert!(WinPath::parse(r"\\?\C:\x").is_absolute());
    }

    #[test]
    fn starts_with_ignores_case() {
        let a = WinPath::parse(r"c:\Users\ME\x.xlsx");
        assert!(a.starts_with(&WinPath::parse(r"C:\users\me")));
        assert!(!a.starts_with(&WinPath::parse(r"C:\users\m")));
        assert!(!a.starts_with(&WinPath::parse(r"D:\users")));
    }

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match(&["Planning Cycle Tasks - ", ".xlsx"], "planning cycle tasks - SS27.XLSX"));
        assert!(!wildcard_match(&["Planning Cycle Tasks - ", ".xlsx"], "Planning Cycle Tasks - SS27.xlsm"));
        assert!(wildcard_match(&["", ""], "anything"));
        assert!(wildcard_match(&["a", "b", "c"], "a-b-c"));
        assert!(!wildcard_match(&["ab", "ba"], "aba"));
    }
}
