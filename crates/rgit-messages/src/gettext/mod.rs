// SPDX-License-Identifier: MIT
//! Translated messages from git's installed message catalogs.
//!
//! rgit's messages are git's message ids verbatim (CLEANROOM.md), so the
//! translations git installs (text domain `git`, GNU gettext `.mo` files at
//! `<localedir>/<language>/LC_MESSAGES/git.mo`) apply to them unchanged.
//! Behaviour as observed from the reference git 2.56 (`GIT_TEXTDOMAINDIR`
//! is the variable git's test suite and `git-sh-i18n` use to name the
//! locale directory) and documented in the GNU gettext manual (locale
//! variables, catalog format):
//!
//! - the locale directory is `GIT_TEXTDOMAINDIR`, else the system's
//!   ([`DEFAULT_LOCALEDIR`]);
//! - the language comes from `LANGUAGE`/`LC_ALL`/`LC_MESSAGES`/`LANG`
//!   (module `locale`); under `C`/`POSIX`, without catalog or for a
//!   message the catalog lacks, the message stays as it is;
//! - translations are converted from the charset of the catalog to the
//!   charset of the character-type locale (`LC_ALL`/`LC_CTYPE`/`LANG`), so
//!   an `is_IS.ISO-8859-1` locale gets ISO-8859-1 bytes; a translation that
//!   cannot be converted is not used.
//!
//! [`tr`] and [`ntr`] are the `_()`/`Q_()` of rgit: they return text for
//! `String` messages. The byte variants [`gettext`], [`ngettext`] and
//! [`tr_bytes`] return exactly what git prints, also in charsets other than
//! UTF-8; [`format`] fills the `printf` placeholders of a translated
//! template (translators may reorder them with `%1$s`).

mod locale;
mod mo;
mod plural;

use std::borrow::Cow;
use std::sync::OnceLock;

use mo::Catalog;

/// The locale directory when `GIT_TEXTDOMAINDIR` is not set; a build can
/// choose another one with the environment variable `RGIT_LOCALEDIR`.
pub const DEFAULT_LOCALEDIR: &str = match option_env!("RGIT_LOCALEDIR") {
    Some(dir) => dir,
    None => "/usr/share/locale",
};

/// The text domain of git's catalogs.
const DOMAIN: &str = "git";

/// The catalogs of this process and the charset it writes.
#[derive(Debug, Default)]
struct Translations {
    catalogs: Vec<Catalog>,
    charset: String,
}

static STATE: OnceLock<Translations> = OnceLock::new();

fn state() -> &'static Translations {
    STATE.get_or_init(load)
}

fn load() -> Translations {
    let var = |name: &str| std::env::var(name).ok();
    let langs = locale::languages(&var, &locale::messages_locale_exists);
    if langs.is_empty() {
        return Translations::default();
    }
    let dir = var("GIT_TEXTDOMAINDIR")
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| DEFAULT_LOCALEDIR.to_owned());
    let dir = std::path::Path::new(&dir);
    let mut catalogs = Vec::new();
    for lang in &langs {
        let found = locale::variants(lang).into_iter().find_map(|v| {
            let path = dir.join(v).join("LC_MESSAGES").join(format!("{DOMAIN}.mo"));
            Catalog::parse(std::fs::read(path).ok()?)
        });
        catalogs.extend(found);
    }
    let charset = if catalogs.is_empty() {
        String::new()
    } else {
        locale::output_charset()
    };
    Translations { catalogs, charset }
}

impl Translations {
    /// The translation of `msgid`, plural form `n` when `n` is given, in
    /// the output charset.
    fn lookup(&'static self, msgid: &str, n: Option<u64>) -> Option<Cow<'static, [u8]>> {
        if msgid.is_empty() {
            return None;
        }
        for cat in &self.catalogs {
            let Some(forms) = cat.lookup(msgid.as_bytes()) else {
                continue;
            };
            let text = match n {
                None => forms.split(|&b| b == 0).next().unwrap_or_default(),
                Some(n) => match forms.split(|&b| b == 0).nth(cat.plural.index(n)) {
                    Some(t) => t,
                    None => continue,
                },
            };
            if text.is_empty() {
                continue;
            }
            if locale::same_charset(&cat.charset, &self.charset) {
                return Some(Cow::Borrowed(text));
            }
            return locale::convert(text, &cat.charset, &self.charset).map(Cow::Owned);
        }
        None
    }
}

/// The translation of `msgid` in the output charset; `None` when there is
/// none (C locale, no catalog, message not translated).
#[must_use]
pub fn gettext(msgid: &str) -> Option<Cow<'static, [u8]>> {
    state().lookup(msgid, None)
}

/// The translation of the message with the forms `singular` and `plural`
/// for the number `n`; `None` when there is none.
#[must_use]
pub fn ngettext(singular: &str, plural: &str, n: u64) -> Option<Cow<'static, [u8]>> {
    let _ = plural;
    state().lookup(singular, Some(n))
}

/// `msgid` translated, as bytes in the output charset; `msgid` itself when
/// there is no translation.
#[must_use]
pub fn tr_bytes(msgid: &'static str) -> Cow<'static, [u8]> {
    gettext(msgid).unwrap_or(Cow::Borrowed(msgid.as_bytes()))
}

/// `msgid` translated (git's `_()`); `msgid` itself when there is no
/// translation or the output charset turns it into something that is not
/// UTF-8 (call sites that print such charsets use [`tr_bytes`]).
#[must_use]
pub fn tr(msgid: &'static str) -> Cow<'static, str> {
    text_or(gettext(msgid), msgid)
}

/// The form of a countable message for `n` (git's `Q_()`): translated, or
/// `singular` for 1 and `plural` otherwise.
#[must_use]
pub fn ntr(singular: &'static str, plural: &'static str, n: u64) -> Cow<'static, str> {
    let fallback = if n == 1 { singular } else { plural };
    text_or(ngettext(singular, plural, n), fallback)
}

fn text_or(t: Option<Cow<'static, [u8]>>, fallback: &'static str) -> Cow<'static, str> {
    match t {
        Some(Cow::Borrowed(b)) => {
            std::str::from_utf8(b).map_or(Cow::Borrowed(fallback), Cow::Borrowed)
        }
        Some(Cow::Owned(b)) => String::from_utf8(b).map_or(Cow::Borrowed(fallback), Cow::Owned),
        None => Cow::Borrowed(fallback),
    }
}

/// `template` (a `printf` format of a message) with its conversions
/// replaced by `args` in order, or by position for `%<n>$...`; `%%` is a
/// percent sign. Flags, width, precision and length modifiers are dropped
/// with the conversion (messages pass every value as text); a conversion
/// without an argument stays as it is.
#[must_use]
pub fn format(template: &[u8], args: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(template.len() + args.iter().map(|a| a.len()).sum::<usize>());
    let mut next = 0usize;
    let mut i = 0;
    while i < template.len() {
        let c = template[i];
        if c != b'%' {
            out.push(c);
            i += 1;
            continue;
        }
        if template.get(i + 1) == Some(&b'%') {
            out.push(b'%');
            i += 2;
            continue;
        }
        // `%[<n>$][flags][width][.precision][length]<conversion>`
        let mut j = i + 1;
        let digits = template[j..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let mut position = None;
        if digits > 0 && template.get(j + digits) == Some(&b'$') {
            position = std::str::from_utf8(&template[j..j + digits])
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|p| p.checked_sub(1));
            j += digits + 1;
        }
        j += template[j..]
            .iter()
            .take_while(|b| b"-+ #0123456789.*hlLqjzt".contains(b))
            .count();
        let conversion = template.get(j).copied();
        let arg = match position {
            Some(p) => args.get(p),
            None => args.get(next),
        };
        match (conversion, arg) {
            (Some(conv), Some(arg)) if conv.is_ascii_alphabetic() => {
                if position.is_none() {
                    next += 1;
                }
                out.extend_from_slice(arg);
                i = j + 1;
            }
            _ => {
                out.push(b'%');
                i += 1;
            }
        }
    }
    out
}

/// [`format`] for text.
#[must_use]
pub fn format_str(template: &str, args: &[&str]) -> String {
    let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
    String::from_utf8_lossy(&format(template.as_bytes(), &args)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translations(charset: &str) -> Translations {
        let header: &[u8] = b"Content-Type: text/plain; charset=UTF-8\nPlural-Forms: nplurals=2; plural=(n % 10 != 1 || n % 100 == 11);\n";
        let first = mo::tests::build(
            &[
                (b"", header),
                (
                    b"Initialized empty Git repository in %s%s\n",
                    "Bjó til tóma Git lind í %s%s\n".as_bytes(),
                ),
                (b"Only in second", b""),
                (b"TEST: Old English Runes", "TILRAUN: ᚻᛖ ᚳᚹᚫᚦ".as_bytes()),
                (b"file\0files", "skjal\0skjöl".as_bytes()),
            ],
            false,
        );
        let second = mo::tests::build(
            &[
                (b"", b"Content-Type: text/plain; charset=ISO-8859-1\n"),
                (b"Only in second", b"Nur im zweiten \xe4"),
            ],
            true,
        );
        Translations {
            catalogs: vec![
                Catalog::parse(first).unwrap(),
                Catalog::parse(second).unwrap(),
            ],
            charset: charset.to_owned(),
        }
    }

    fn get(t: &'static Translations, msgid: &str, n: Option<u64>) -> Option<Vec<u8>> {
        t.lookup(msgid, n).map(Cow::into_owned)
    }

    #[test]
    fn lookups_in_utf8() {
        let t: &'static Translations = Box::leak(Box::new(translations("UTF-8")));
        assert_eq!(
            get(t, "Initialized empty Git repository in %s%s\n", None).unwrap(),
            "Bjó til tóma Git lind í %s%s\n".as_bytes()
        );
        assert_eq!(get(t, "not translated", None), None);
        assert_eq!(get(t, "", None), None);
        // An empty translation falls through to the next catalog, which
        // is converted from ISO-8859-1.
        #[cfg(target_os = "linux")]
        assert_eq!(
            get(t, "Only in second", None).unwrap(),
            "Nur im zweiten ä".as_bytes()
        );
        assert_eq!(get(t, "file", Some(1)).unwrap(), b"skjal");
        assert_eq!(get(t, "file", Some(2)).unwrap(), "skjöl".as_bytes());
        assert_eq!(get(t, "file", Some(21)).unwrap(), b"skjal");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lookups_converted_to_latin1() {
        let t: &'static Translations = Box::leak(Box::new(translations("ISO-8859-1")));
        assert_eq!(
            get(t, "Initialized empty Git repository in %s%s\n", None).unwrap(),
            b"Bj\xf3 til t\xf3ma Git lind \xed %s%s\n"
        );
        // Runes have no ISO-8859-1 form: the message stays untranslated.
        assert_eq!(get(t, "TEST: Old English Runes", None), None);
        assert_eq!(
            get(t, "Only in second", None).unwrap(),
            b"Nur im zweiten \xe4"
        );
    }

    #[test]
    fn untranslated_fallbacks() {
        // The test process runs without catalogs unless the environment
        // names one; either way these messages are not in git's catalogs.
        assert_eq!(tr("rgit: no such message"), "rgit: no such message");
        assert_eq!(ntr("rgit: one", "rgit: many", 1), "rgit: one");
        assert_eq!(ntr("rgit: one", "rgit: many", 0), "rgit: many");
        assert_eq!(
            &*tr_bytes("rgit: no such message"),
            b"rgit: no such message"
        );
    }

    #[test]
    fn printf_templates() {
        assert_eq!(
            format(
                b"Initialized empty Git repository in %s%s\n",
                &[b"/r/.git", b"/"]
            ),
            b"Initialized empty Git repository in /r/.git/\n"
        );
        assert_eq!(format_str("%2$s then %1$s", &["a", "b"]), "b then a");
        assert_eq!(format_str("100%% of %d files", &["3"]), "100% of 3 files");
        assert_eq!(format_str("%lu and %-5s", &["7", "x"]), "7 and x");
        assert_eq!(format_str("%s and %s", &["only"]), "only and %s");
        assert_eq!(format_str("trailing %", &[]), "trailing %");
        assert_eq!(format_str("%3$s", &["a"]), "%3$s");
    }
}
