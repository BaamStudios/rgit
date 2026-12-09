// SPDX-License-Identifier: MIT

//! `core.precomposeUnicode` (git-config(1)): macOS stores or reports file
//! names in decomposed form (NFD, `a` + combining diaeresis) where every
//! other system uses the precomposed form (NFC, `ä`). With the setting,
//! file names read from a directory and names given on the command line
//! are converted to the precomposed form, so a repository holds the same
//! names on every system.
//!
//! git only implements the setting on macOS; elsewhere it is ignored, and
//! so it is here ([`supported`], [`Precompose::for_platform`]). The
//! setting is a value the caller holds per repository ([`Precompose`]) and
//! passes where names are read, for example with
//! [`Checker::with_precompose`](crate::stat::Checker::with_precompose); nothing
//! here is process-wide. (The command line's test switch
//! `RGIT_TEST_PRECOMPOSE_UNICODE=1`, which makes other platforms honour
//! the setting to test this code on a file system that does not tell the
//! two forms apart, docs/platforms.md, is read by the command line and
//! applied with [`Precompose::new`].)

use std::borrow::Cow;
use std::ffi::OsStr;

use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};

/// Whether this platform implements `core.precomposeUnicode` (macOS).
pub const fn supported() -> bool {
    cfg!(target_os = "macos")
}

/// Whether names read from directories are converted to precomposed form:
/// `core.precomposeUnicode` as it applies to one repository. The default
/// converts nothing.
///
/// ```
/// use rgit_worktree::precompose::Precompose;
///
/// let on = Precompose::new(true);
/// assert_eq!(on.file_name("A\u{308}".as_ref()), "\u{c4}".as_bytes());
/// assert_eq!(Precompose::default().file_name("A\u{308}".as_ref()), "A\u{308}".as_bytes());
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Precompose {
    on: bool,
}

impl Precompose {
    /// Converts names when `on`, on every platform.
    #[must_use]
    pub const fn new(on: bool) -> Self {
        Precompose { on }
    }

    /// The value of the setting `core.precomposeUnicode` on this platform:
    /// on where it is [`supported`] and `setting` is true.
    #[must_use]
    pub const fn for_platform(setting: bool) -> Self {
        Precompose::new(setting && supported())
    }

    /// Whether names are converted.
    #[must_use]
    pub const fn enabled(self) -> bool {
        self.on
    }

    /// The bytes of a name read from a directory, precomposed when
    /// [`enabled`](Precompose::enabled).
    #[must_use]
    pub fn file_name(self, name: &OsStr) -> Vec<u8> {
        let bytes = &*rgit_fs::path::bytes_of_os(name);
        if self.on {
            to_nfc(bytes).into_owned()
        } else {
            bytes.to_vec()
        }
    }
}

/// `name` in precomposed form (NFC). Names that are ASCII, already
/// precomposed or not UTF-8 are returned as they are.
pub fn to_nfc(name: &[u8]) -> Cow<'_, [u8]> {
    if name.is_ascii() {
        return Cow::Borrowed(name);
    }
    let Ok(text) = std::str::from_utf8(name) else {
        return Cow::Borrowed(name);
    };
    if is_nfc_quick(text.chars()) == IsNormalized::Yes {
        return Cow::Borrowed(name);
    }
    let composed: String = text.nfc().collect();
    if composed == text {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(composed.into_bytes())
    }
}

/// A command-line argument, precomposed (the caller checks the setting).
pub fn argument(arg: &mut String) {
    if arg.is_ascii() || is_nfc_quick(arg.chars()) == IsNormalized::Yes {
        return;
    }
    let composed: String = arg.nfc().collect();
    *arg = composed;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composes_decomposed_names() {
        assert_eq!(&*to_nfc("A\u{308}".as_bytes()), "\u{c4}".as_bytes());
        assert_eq!(
            &*to_nfc("d.A\u{308}/f.O\u{308}".as_bytes()),
            "d.\u{c4}/f.\u{d6}".as_bytes()
        );
        // Hangul: conjoining jamo compose to a syllable.
        assert_eq!(
            &*to_nfc("\u{1100}\u{1161}".as_bytes()),
            "\u{ac00}".as_bytes()
        );
    }

    #[test]
    fn leaves_other_names_alone() {
        for name in ["plain.txt", "\u{c4}", "\u{c6}\u{c6}", "\u{4e2d}\u{6587}"] {
            assert!(
                matches!(to_nfc(name.as_bytes()), Cow::Borrowed(_)),
                "{name}"
            );
        }
        // Not UTF-8: kept byte for byte.
        let invalid = b"\xc3\xff";
        assert_eq!(&*to_nfc(invalid), invalid);
    }

    #[test]
    fn arguments() {
        let mut arg = String::from("f.A\u{308}");
        argument(&mut arg);
        assert_eq!(arg, "f.\u{c4}");
        let mut plain = String::from("--option=x");
        argument(&mut plain);
        assert_eq!(plain, "--option=x");
    }
}
