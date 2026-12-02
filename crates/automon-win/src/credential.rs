//! API key from Windows Credential Manager, as written by Python `keyring`
//! (service `ECCO_AUTOMATION_MONITOR`, username `INGEST_API_KEY`).
//!
//! `keyring` stores a generic credential with target `<service>` and
//! `UserName = <username>`; when that target already belongs to another
//! username it uses the target `<username>@<service>`. The blob is UTF-16LE
//! (older writers: UTF-8).

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};

/// `keyring` service name.
pub const SERVICE: &str = "ECCO_AUTOMATION_MONITOR";
/// `keyring` username.
pub const USERNAME: &str = "INGEST_API_KEY";

/// The ingest API key, or `None` when no matching credential exists or its
/// blob is empty/undecodable.
pub fn read_api_key() -> Option<String> {
    read_keyring_password(SERVICE, USERNAME)
}

/// Read a password stored by Python `keyring` for `service`/`username`:
/// target `service` with a matching `UserName` (case-insensitive), else
/// target `username@service`.
pub fn read_keyring_password(service: &str, username: &str) -> Option<String> {
    if let Some((user, blob)) = read_generic(service) {
        if user.eq_ignore_ascii_case(username) {
            if let Some(v) = decode_blob(&blob) {
                return Some(v);
            }
        }
    }
    let (_, blob) = read_generic(&format!("{username}@{service}"))?;
    decode_blob(&blob)
}

/// Generic credential `(UserName, blob)` for `target`, if it exists.
fn read_generic(target: &str) -> Option<(String, Vec<u8>)> {
    let target = HSTRING::from(target);
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: CredReadW allocates `cred`; it is read here and freed once.
    unsafe {
        CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, 0, &mut cred).ok()?;
        if cred.is_null() {
            return None;
        }
        let c = &*cred;
        let user = if c.UserName.is_null() {
            String::new()
        } else {
            c.UserName.to_string().unwrap_or_default()
        };
        let blob = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
        };
        CredFree(cred as *const core::ffi::c_void);
        Some((user, blob))
    }
}

/// Decode a credential blob as UTF-16LE (what `keyring` writes) or UTF-8.
/// When both decodings are valid, the one with fewer control characters
/// wins; on a tie UTF-16LE wins only if the blob contains zero bytes (so
/// even-length ASCII UTF-8 is not misread as UTF-16). Trailing NULs and
/// surrounding whitespace are removed; empty results give `None`.
pub fn decode_blob(blob: &[u8]) -> Option<String> {
    let utf16 = || -> Option<String> {
        let (pairs, rest) = blob.as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16(&units).ok()
    };
    let utf8 = std::str::from_utf8(blob).ok().map(clean);
    let utf16 = utf16().map(|s| clean(&s));
    let text = match (utf16, utf8) {
        (Some(a), Some(b)) => {
            let (sa, sb) = (control_chars(&a), control_chars(&b));
            if sa < sb || (sa == sb && blob.contains(&0)) {
                a
            } else {
                b
            }
        }
        (a, b) => a.or(b)?,
    };
    (!text.is_empty()).then_some(text)
}

fn clean(s: &str) -> String {
    s.trim_end_matches('\0').trim().to_string()
}

/// Control characters other than tab/CR/LF: a wrong decoding produces them
/// (UTF-16 ASCII read as UTF-8 yields NULs; Cyrillic yields `\u{4}`).
fn control_chars(s: &str) -> usize {
    s.chars()
        .filter(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn decodes_utf16le() {
        assert_eq!(decode_blob(&utf16le("abc123-KEY")).as_deref(), Some("abc123-KEY"));
        assert_eq!(decode_blob(&utf16le("ключ")).as_deref(), Some("ключ"));
        let mut with_nul = utf16le("key");
        with_nul.extend_from_slice(&[0, 0]);
        assert_eq!(decode_blob(&with_nul).as_deref(), Some("key"));
    }

    #[test]
    fn decodes_utf8() {
        // Even length, no zero bytes: must not be read as UTF-16.
        assert_eq!(decode_blob(b"abcd").as_deref(), Some("abcd"));
        assert_eq!(decode_blob(b"abc").as_deref(), Some("abc"));
        assert_eq!(decode_blob("søren".as_bytes()).as_deref(), Some("søren"));
        assert_eq!(decode_blob(b" key\n").as_deref(), Some("key"));
    }

    #[test]
    fn empty_or_invalid_is_none() {
        assert_eq!(decode_blob(b""), None);
        assert_eq!(decode_blob(&[0, 0]), None);
        assert_eq!(decode_blob(&[0xff]), None);
    }

    #[test]
    fn missing_credential_is_none() {
        assert_eq!(
            read_keyring_password("AUTOMON_TEST_NO_SUCH_SERVICE_7f3a", "nobody"),
            None
        );
        // Must not panic; the result depends on the machine.
        let _ = read_api_key();
    }
}
