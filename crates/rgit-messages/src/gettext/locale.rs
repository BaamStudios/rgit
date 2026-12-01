// SPDX-License-Identifier: MIT
//! Which catalogs a process reads and the charset it writes, from the
//! locale environment (POSIX "Locale" environment variables; GNU gettext
//! manual, "Locale Environment Variables" and "The LANGUAGE variable"):
//!
//! - the messages locale is the first non-empty one of `LC_ALL`,
//!   `LC_MESSAGES` and `LANG`; without one, or when it is `C`/`POSIX`
//!   (also `C.<codeset>`) or a locale the system does not have, messages
//!   stay untranslated and `LANGUAGE` is ignored;
//! - otherwise `LANGUAGE`, a colon-separated priority list, overrides the
//!   language of the messages locale;
//! - a name `language[_territory][.codeset][@modifier]` is looked up from
//!   the most to the least specific variant, the codeset also in its
//!   normalized spelling (lower case, alphanumerics only, `iso` before an
//!   all-digit name: `UTF-8` becomes `utf8`).

/// The languages whose catalogs are searched, most important first; empty
/// when messages stay untranslated. `var` reads an environment variable.
pub fn languages(var: &dyn Fn(&str) -> Option<String>, exists: &dyn Fn() -> bool) -> Vec<String> {
    let Some(locale) = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|v| var(v).filter(|s| !s.is_empty()))
    else {
        return Vec::new();
    };
    if is_c_locale(&locale) || !exists() {
        return Vec::new();
    }
    let list: Vec<String> = var("LANGUAGE")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if list.is_empty() { vec![locale] } else { list }
}

/// `C`, `POSIX` and `C.<codeset>` select the untranslated messages.
fn is_c_locale(name: &str) -> bool {
    name == "C" || name == "POSIX" || name.starts_with("C.") || name.starts_with("C@")
}

/// The directory names to try for the language `name`, most specific
/// first.
pub fn variants(name: &str) -> Vec<String> {
    let (rest, modifier) = match name.split_once('@') {
        Some((r, m)) => (r, Some(m)),
        None => (name, None),
    };
    let (rest, codeset) = match rest.split_once('.') {
        Some((r, c)) => (r, Some(c)),
        None => (rest, None),
    };
    let (language, territory) = match rest.split_once('_') {
        Some((l, t)) => (l, Some(t)),
        None => (rest, None),
    };
    let normalized = codeset
        .map(normalize_codeset)
        .filter(|n| Some(n.as_str()) != codeset);
    let mut out: Vec<String> = Vec::new();
    for with_modifier in [true, false] {
        if with_modifier && modifier.is_none() {
            continue;
        }
        for with_territory in [true, false] {
            if with_territory && territory.is_none() {
                continue;
            }
            let codesets = [codeset.map(str::to_owned), normalized.clone()];
            for cs in codesets.iter().flatten().map(Some).chain([None]) {
                let mut s = language.to_owned();
                if with_territory {
                    s.push('_');
                    s.push_str(territory.unwrap_or_default());
                }
                if let Some(cs) = cs {
                    s.push('.');
                    s.push_str(cs);
                }
                if with_modifier {
                    s.push('@');
                    s.push_str(modifier.unwrap_or_default());
                }
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out
}

/// The normalized spelling of a codeset name.
pub fn normalize_codeset(cs: &str) -> String {
    let s: String = cs
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        format!("iso{s}")
    } else {
        s
    }
}

/// Whether two charset names name the same charset (`UTF-8`, `utf8`).
pub fn same_charset(a: &str, b: &str) -> bool {
    normalize_codeset(a) == normalize_codeset(b)
}

#[cfg(target_os = "linux")]
mod sys {
    //! The C library answers which locales exist, the charset of the
    //! character-type locale, and converts between charsets (iconv), so the
    //! output matches what other programs of the system produce.

    use std::ffi::{CStr, CString};

    /// Creates the locale object of the categories `mask` from the
    /// environment, runs `f` on it and frees it; `None` when the system
    /// does not have that locale.
    fn with_locale<T>(mask: libc::c_int, f: impl FnOnce(libc::locale_t) -> T) -> Option<T> {
        // SAFETY: newlocale with an empty name reads the environment and
        // returns a new locale object or null; the object is freed below
        // and not used afterwards.
        unsafe {
            let loc = libc::newlocale(mask, c"".as_ptr(), std::ptr::null_mut());
            if loc.is_null() {
                return None;
            }
            let out = f(loc);
            libc::freelocale(loc);
            Some(out)
        }
    }

    /// Whether the messages locale named by the environment exists.
    pub fn messages_locale_exists() -> bool {
        with_locale(libc::LC_MESSAGES_MASK, |_| ()).is_some()
    }

    /// The charset of the character-type locale (`ANSI_X3.4-1968` for the
    /// C locale).
    pub fn output_charset() -> String {
        with_locale(libc::LC_CTYPE_MASK, |loc| {
            // SAFETY: nl_langinfo_l returns a NUL-terminated string owned
            // by the locale object, copied before the object is freed.
            unsafe {
                let p = libc::nl_langinfo_l(libc::CODESET, loc);
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ANSI_X3.4-1968".to_owned())
    }

    /// `text` converted from charset `from` to `to`; `None` when a
    /// character has no equivalent or a charset is unknown.
    pub fn convert(text: &[u8], from: &str, to: &str) -> Option<Vec<u8>> {
        let from = CString::new(from).ok()?;
        let to = CString::new(to).ok()?;
        // SAFETY: the conversion descriptor is checked for the error value
        // and closed on every path; the in/out pointers and lengths always
        // describe live parts of `input` and `out`.
        unsafe {
            let cd = libc::iconv_open(to.as_ptr(), from.as_ptr());
            if cd as isize == -1 {
                return None;
            }
            let mut input = text.to_vec();
            let mut out = vec![0u8; text.len() + 16];
            let mut in_ptr = input.as_mut_ptr().cast::<libc::c_char>();
            let mut in_left = input.len();
            let mut done = 0usize;
            let result = loop {
                let mut out_ptr = out.as_mut_ptr().add(done).cast::<libc::c_char>();
                let mut out_left = out.len() - done;
                let r = libc::iconv(cd, &mut in_ptr, &mut in_left, &mut out_ptr, &mut out_left);
                done = out.len() - out_left;
                if r != usize::MAX {
                    // Flush a final shift sequence.
                    let r = libc::iconv(
                        cd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut out_ptr,
                        &mut out_left,
                    );
                    done = out.len() - out_left;
                    break (r != usize::MAX).then_some(());
                }
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::E2BIG) {
                    out.resize(out.len() * 2, 0);
                    continue;
                }
                break None;
            };
            libc::iconv_close(cd);
            result?;
            out.truncate(done);
            Some(out)
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    //! Without the C library's locale objects: the locale is taken to
    //! exist, its charset is the codeset part of its name (UTF-8 without
    //! one), and only text that needs no conversion is used.

    pub fn messages_locale_exists() -> bool {
        true
    }

    pub fn output_charset() -> String {
        ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
            .and_then(|name| {
                let name = name.split('@').next().unwrap_or_default().to_owned();
                name.split_once('.').map(|(_, cs)| cs.to_owned())
            })
            .unwrap_or_else(|| "UTF-8".to_owned())
    }

    pub fn convert(text: &[u8], from: &str, to: &str) -> Option<Vec<u8>> {
        // ASCII text reads the same in the charsets in use.
        let _ = (from, to);
        text.is_ascii().then(|| text.to_vec())
    }
}

pub use sys::{convert, messages_locale_exists, output_charset};

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn language_list() {
        let yes = || true;
        let no = || false;
        assert!(languages(&env(&[]), &yes).is_empty());
        assert!(languages(&env(&[("LC_ALL", "C"), ("LANGUAGE", "is")]), &yes).is_empty());
        assert!(languages(&env(&[("LANG", "C.UTF-8"), ("LANGUAGE", "is")]), &yes).is_empty());
        assert!(languages(&env(&[("LANG", "POSIX")]), &yes).is_empty());
        assert!(languages(&env(&[("LANG", "de_DE.UTF-8")]), &no).is_empty());
        assert_eq!(
            languages(&env(&[("LANG", "de_DE.UTF-8")]), &yes),
            ["de_DE.UTF-8"]
        );
        assert_eq!(
            languages(
                &env(&[
                    ("LC_ALL", ""),
                    ("LC_MESSAGES", "is_IS.UTF-8"),
                    ("LANG", "C")
                ]),
                &yes
            ),
            ["is_IS.UTF-8"]
        );
        assert_eq!(
            languages(
                &env(&[("LC_ALL", "is_IS.UTF-8"), ("LANGUAGE", "is::de")]),
                &yes
            ),
            ["is", "de"]
        );
    }

    #[test]
    fn name_variants() {
        assert_eq!(
            variants("is_IS.UTF-8"),
            [
                "is_IS.UTF-8",
                "is_IS.utf8",
                "is_IS",
                "is.UTF-8",
                "is.utf8",
                "is"
            ]
        );
        assert_eq!(variants("pt_BR"), ["pt_BR", "pt"]);
        assert_eq!(variants("de"), ["de"]);
        assert_eq!(
            variants("sr_RS@latin"),
            ["sr_RS@latin", "sr@latin", "sr_RS", "sr"]
        );
    }

    #[test]
    fn codesets() {
        assert_eq!(normalize_codeset("UTF-8"), "utf8");
        assert_eq!(normalize_codeset("8859-1"), "iso88591");
        assert!(same_charset("utf8", "UTF-8"));
        assert!(same_charset("ISO-8859-1", "iso88591"));
        assert!(!same_charset("ISO-8859-1", "UTF-8"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn iconv_conversion() {
        assert_eq!(
            convert("Bjó".as_bytes(), "UTF-8", "ISO-8859-1").as_deref(),
            Some(&b"Bj\xf3"[..])
        );
        assert_eq!(convert("ᚻ".as_bytes(), "UTF-8", "ISO-8859-1"), None);
        assert_eq!(convert(b"x", "UTF-8", "no-such-charset"), None);
        let long = "ó".repeat(5000);
        assert_eq!(
            convert(long.as_bytes(), "ISO-8859-1", "UTF-8").map(|v| v.len()),
            Some(long.len() * 2)
        );
    }
}
