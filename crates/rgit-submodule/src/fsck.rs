// SPDX-License-Identifier: MIT
//! Checks of `.gitmodules` blobs (fsck-msgids `gitmodulesParse`,
//! `gitmodulesName`, `gitmodulesPath`, `gitmodulesUrl`,
//! `gitmodulesUpdate`), shared by `fsck`, `index-pack --strict` and the
//! object checks of `fetch` (`transfer.fsckObjects`).

use rgit_object::fsck::MsgId;

use crate::messages::fsck as msg;

/// Whether a submodule name may be used: not empty and without a `..`
/// path component (`/` and `\` both separate components).
fn valid_name(name: &[u8]) -> bool {
    !name.is_empty() && !name.split(|&b| b == b'/' || b == b'\\').any(|c| c == b"..")
}

/// Whether a submodule URL is acceptable (the check `submodule` itself
/// applies, [`crate::check_url`]).
fn valid_url(url: &[u8]) -> bool {
    crate::url::check_url(url)
}

/// The findings for `.gitmodules` content `data`.
pub fn check(data: &[u8]) -> Vec<(MsgId, String)> {
    let mut out = Vec::new();
    let file = match rgit_config::File::parse(data.to_vec()) {
        Ok(f) => f,
        Err(_) => {
            out.push((MsgId::GitmodulesParse, msg::GITMODULES_PARSE.to_string()));
            return out;
        }
    };
    for (name, entry) in file.entries() {
        let Some(rest) = name.strip_prefix(b"submodule.") else {
            continue;
        };
        let Some(dot) = rest.iter().rposition(|&b| b == b'.') else {
            continue;
        };
        let (sub, key) = (&rest[..dot], &rest[dot + 1..]);
        let shown = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
        if !valid_name(sub) {
            out.push((MsgId::GitmodulesName, msg::disallowed_name(&shown(sub))));
        }
        let Some(value) = entry.value.as_ref() else {
            continue;
        };
        let value: &[u8] = value.as_ref();
        match key {
            b"url" if !valid_url(value) => {
                out.push((MsgId::GitmodulesUrl, msg::disallowed_url(&shown(value))));
            }
            b"path" if value.first() == Some(&b'-') => {
                out.push((MsgId::GitmodulesPath, msg::disallowed_path(&shown(value))));
            }
            b"update" if value.first() == Some(&b'!') => {
                out.push((
                    MsgId::GitmodulesUpdate,
                    msg::disallowed_update(&shown(value)),
                ));
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_urls() {
        assert!(valid_name(b"a"));
        assert!(!valid_name(b"../x"));
        assert!(!valid_name(b"a\\..\\b"));
        assert!(valid_url(b"https://example.com:8080/x"));
        assert!(!valid_url(b"http://example.com:test/"));
        assert!(!valid_url(b"https://e.com/%0atest"));
        assert!(!valid_url(b"-u"));
        assert!(valid_url(b"./-u"));
    }
}
