// SPDX-License-Identifier: MIT
//! The `diff.*` settings of the configuration (git-config(1), "diff.*"),
//! read once for `git diff` and its plumbing relatives, and for the
//! library's `Repository::diff`.
//!
//! [`Settings::read`] reads what the command line's options then
//! override: context, algorithm, indent heuristic, prefixes, rename
//! detection, the stat widths. Values that are not valid end the command
//! in git; the errors come back in git's order (`diff.context`,
//! `diff.interHunkContext`, `diff.algorithm`, `diff.renames`,
//! `diff.renameLimit`) with git's texts. Settings git reads leniently
//! (booleans such as `diff.noprefix`) ignore bad values here too.

use rgit_config::ConfigSet;
use rgit_diff::diffcore::{self, Detect};

use super::messages as msg;
use crate::{Diagnostic, Error, ErrorKind};

/// The `diff.*` settings of one configuration.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The line diff: `diff.context`, `diff.interHunkContext`,
    /// `diff.algorithm` (porcelain only), `diff.indentHeuristic`.
    pub diff: rgit_diff::DiffOptions,
    /// `diff.noprefix` (porcelain only).
    pub no_prefix: bool,
    /// `diff.srcPrefix` (porcelain only).
    pub src_prefix: Option<Vec<u8>>,
    /// `diff.dstPrefix` (porcelain only).
    pub dst_prefix: Option<Vec<u8>>,
    /// `diff.mnemonicPrefix`.
    pub mnemonic_prefix: bool,
    /// `diff.statNameWidth` (porcelain only).
    pub stat_name_width: Option<usize>,
    /// `diff.statGraphWidth` (porcelain only).
    pub stat_graph_width: Option<usize>,
    /// Rename detection: `diff.renames` (porcelain only, on by default
    /// there) and `diff.renameLimit`.
    pub core: diffcore::Options,
    /// `diff.suppressBlankEmpty`.
    pub suppress_blank_empty: bool,
    /// `core.quotePath` (on by default).
    pub quote_path: bool,
}

/// A setting whose value is not valid: `fatal: <text>`, with the
/// `error:` lines git prints before it.
fn bad_value(text: String, errors: Vec<String>) -> Error {
    Error::new(ErrorKind::ConfigValue(text))
        .with_diagnostics(errors.into_iter().map(Diagnostic::error).collect())
}

impl Settings {
    /// The settings of `config` (`None`: outside a repository, all
    /// defaults). `porcelain` is `git diff` (and the library): the
    /// settings that apply to it only are read too.
    ///
    /// # Errors
    /// [`ErrorKind::ConfigValue`] for `diff.context` or
    /// `diff.interHunkContext` that is not a non-negative integer, an
    /// unknown `diff.algorithm` (with an `error:` diagnostic first),
    /// `diff.renames` that is no boolean nor `copies`, `diff.renameLimit`
    /// that is no integer.
    pub fn read(config: Option<&ConfigSet>, porcelain: bool) -> Result<Settings, Error> {
        let get = |key: &str| config.and_then(|c| c.get(key));
        let lenient_bool = |key: &str| config.and_then(|c| c.bool(key).ok().flatten());
        let lenient_int = |key: &str| {
            config
                .and_then(|c| c.int(key).ok().flatten())
                .and_then(|v| usize::try_from(v).ok())
        };
        let value =
            |e: &rgit_config::Entry| e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();

        let mut diff = rgit_diff::DiffOptions::default();
        if porcelain {
            // A value that is no integer or is negative is fatal.
            let strict_int = |key: &str| -> Result<Option<usize>, Error> {
                let Some(e) = get(key) else {
                    return Ok(None);
                };
                let n = e
                    .int(rgit_config::IntWidth::I32)
                    .map_err(|err| bad_value(err.to_string(), Vec::new()))?;
                usize::try_from(n)
                    .map(Some)
                    .map_err(|_| bad_value(msg::unable_to_parse(key, e), Vec::new()))
            };
            if let Some(c) = strict_int("diff.context")? {
                diff.context = c;
            }
            if let Some(c) = strict_int("diff.interhunkcontext")? {
                diff.interhunk_context = c;
            }
        }
        if let Some(h) = lenient_bool("diff.indentheuristic") {
            diff.indent_heuristic = h;
        }
        if porcelain && let Some(e) = get("diff.algorithm") {
            let v = value(e);
            let Some((algorithm, minimal)) = rgit_diff::Algorithm::parse(&v) else {
                return Err(bad_value(
                    msg::unable_to_parse("diff.algorithm", e),
                    vec![msg::unknown_config_value("diff.algorithm", &v)],
                ));
            };
            diff.algorithm = algorithm;
            diff.minimal = minimal;
        }

        let string = |key: &str| {
            config
                .and_then(|c| c.string(key).ok().flatten())
                .map(|v| v.to_vec())
        };
        let (no_prefix, src_prefix, dst_prefix) = if porcelain {
            (
                lenient_bool("diff.noprefix") == Some(true),
                string("diff.srcprefix"),
                string("diff.dstprefix"),
            )
        } else {
            (false, None, None)
        };
        let (stat_name_width, stat_graph_width) = if porcelain {
            (
                lenient_int("diff.statnamewidth"),
                lenient_int("diff.statgraphwidth"),
            )
        } else {
            (None, None)
        };

        let mut core = diffcore::Options::default();
        if porcelain {
            core.detect = match get("diff.renames") {
                Some(e) => match value(e).to_ascii_lowercase().as_str() {
                    "copies" | "copy" => Detect::Copies,
                    _ => {
                        if e.bool()
                            .map_err(|err| bad_value(err.to_string(), Vec::new()))?
                        {
                            Detect::Renames
                        } else {
                            Detect::Off
                        }
                    }
                },
                None => Detect::Renames,
            };
        }
        if let Some(e) = get("diff.renamelimit") {
            let n = e
                .int(rgit_config::IntWidth::I32)
                .map_err(|err| bad_value(err.to_string(), Vec::new()))?;
            core.rename_limit = usize::try_from(n.max(0)).unwrap_or(0);
        }

        Ok(Settings {
            diff,
            no_prefix,
            src_prefix,
            dst_prefix,
            mnemonic_prefix: lenient_bool("diff.mnemonicprefix") == Some(true),
            stat_name_width,
            stat_graph_width,
            core,
            suppress_blank_empty: lenient_bool("diff.suppressblankempty") == Some(true),
            quote_path: lenient_bool("core.quotepath").unwrap_or(true),
        })
    }

    /// The prefixes of the old and new names the configuration asks for:
    /// none with `diff.noprefix`, else `diff.srcPrefix` and
    /// `diff.dstPrefix`, else `a/` and `b/`.
    #[must_use]
    pub fn prefixes(&self) -> (Vec<u8>, Vec<u8>) {
        if self.no_prefix {
            return (Vec::new(), Vec::new());
        }
        (
            self.src_prefix.clone().unwrap_or_else(|| b"a/".to_vec()),
            self.dst_prefix.clone().unwrap_or_else(|| b"b/".to_vec()),
        )
    }
}
