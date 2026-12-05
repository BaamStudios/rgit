// SPDX-License-Identifier: MIT
//! The legacy graft file (`$GIT_DIR/info/grafts`, `$GIT_GRAFT_FILE`,
//! `gitrepository-layout(5)`): one line per commit, `<commit> <parent>...`,
//! that overrides the parents commands see. Superseded by
//! `git replace --graft`; reading it prints a deprecation hint
//! (`advice.graftFileDeprecated`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rgit_config::ConfigSet;
use rgit_hash::HashKind;
use rgit_messages::advice::{Advice, Advisor};

use crate::messages::grafts as msg;

/// The file was read (and reported on) by this process already.
static REPORTED: AtomicBool = AtomicBool::new(false);
/// Reading the file must not print the deprecation hint
/// (`replace --convert-graft-file`).
static QUIET_HINT: AtomicBool = AtomicBool::new(false);

/// The graft file of a repository: `$GIT_GRAFT_FILE` if set and not empty,
/// else `<common dir>/info/grafts`.
pub fn file(common_dir: &Path) -> PathBuf {
    rgit_porcelain::grafts::file(common_dir, &rgit_config::SystemEnv::default())
}

/// Print what reading the graft file found, the first time the process
/// reads it: the deprecation hint when `advice` allows it, then
/// `error: bad graft data: <line>` for malformed lines.
fn report(bad: &[rgit_porcelain::Diagnostic], advice: Option<&Advisor>) {
    if REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    if !QUIET_HINT.load(Ordering::Relaxed) {
        if let Some(a) = advice {
            let _ = a.advise_without_footer(Advice::GraftFileDeprecated, msg::HINT_DEPRECATED);
        }
    }
    for d in bad {
        eprintln!("{d}");
    }
}

/// The advisor for the deprecation hint.
pub fn advisor(config: &ConfigSet) -> Advisor {
    crate::global::advisor(config).unwrap_or_else(|_| Advisor::silent())
}

/// Do not print the deprecation hint in this process.
pub fn quiet_hint() {
    QUIET_HINT.store(true, Ordering::Relaxed);
}

/// The graft file as the revision machinery uses it
/// ([`rgit_porcelain::grafts::Lazy`]), reporting like git when it is read.
pub struct Lazy;

impl Lazy {
    /// The graft file of the repository at `common_dir`, if there is one.
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        common_dir: &Path,
        hash: HashKind,
        config: &ConfigSet,
    ) -> rgit_porcelain::grafts::Lazy {
        let lazy = rgit_porcelain::grafts::Lazy::new(file(common_dir), hash);
        if !lazy.exists() {
            return lazy;
        }
        let advice = advisor(config);
        lazy.on_read(Box::new(move |bad| report(bad, Some(&advice))))
    }
}
