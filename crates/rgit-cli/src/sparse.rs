// SPDX-License-Identifier: MIT
//! Sparse checkout support shared by the commands (git-sparse-checkout(1),
//! git-read-tree(1) "SPARSE CHECKOUT", config/sparse.adoc).
//!
//! - [`load`]: the patterns of `$GIT_DIR/info/sparse-checkout` when
//!   `core.sparseCheckout` is on, read in cone mode with
//!   `core.sparseCheckoutCone`, warnings printed.
//! - [`clear_present`]: entries marked skip-worktree whose file exists
//!   after all lose the bit (unless `sparse.expectFilesOutsideOfPatterns`);
//!   done whenever a command reads the index.
//! - [`print_warnings`]: the paths an update left as they were.

use std::path::PathBuf;

use rgit_config::ConfigSet;
use rgit_worktree::sparse::Sparse;

pub use rgit_porcelain::sparse::{clear_present, clear_present_files, cone_config, enabled};

use crate::repository::Repo;

/// `$GIT_DIR/info/sparse-checkout` of the current worktree.
pub fn file_path(repo: &Repo) -> PathBuf {
    rgit_porcelain::sparse::file_path(&repo.setup.cwd.join(&repo.setup.git_dir))
}

/// `core.ignoreCase`.
pub fn ignore_case(config: &ConfigSet) -> bool {
    config
        .bool("core.ignorecase")
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// Prints a warning about the sparse patterns.
pub fn warn(w: String) {
    eprintln!("warning: {w}");
}

/// Reads the patterns in `data`, printing the warnings about the cone
/// form.
pub fn parse(data: &[u8], cone: bool, icase: bool) -> Sparse {
    let (sparse, warnings) = Sparse::parse(data, cone, icase);
    for w in warnings {
        warn(w);
    }
    sparse
}

/// The sparse checkout patterns when `core.sparseCheckout` is on and the
/// file exists.
pub fn load(repo: &Repo) -> Option<Sparse> {
    rgit_porcelain::sparse::load(
        &repo.config,
        &repo.setup.cwd.join(&repo.setup.git_dir),
        repo.setup.work_tree.is_some(),
        &mut warn,
    )
}

/// Prints what a work tree update left despite the sparse patterns:
/// grouped warnings for porcelain commands, one `error: ` line per path
/// for plumbing.
pub fn print_warnings(w: &rgit_unpack::SparseWarnings, porcelain: bool) {
    if w.is_empty() {
        return;
    }
    if porcelain {
        eprint!("{}", w.porcelain_text());
    } else {
        for m in w.plumbing_messages() {
            eprintln!("error: {m}");
        }
    }
}

pub use rgit_porcelain::sparse::Outside;

/// Which paths `add`, `rm` and `mv` leave alone in `repo`; `allowed` is
/// `--sparse` (nothing is outside then).
pub fn outside(repo: &Repo, allowed: bool) -> Outside {
    Outside::new(if allowed { None } else { load(repo) }, allowed)
}

/// Prints the refusal of `add`, `rm` and `mv` to touch `items` (paths or
/// pathspecs) outside the sparse checkout, with the `updateSparsePath`
/// advice.
pub fn report_outside(
    advisor: &rgit_messages::Advisor,
    items: &[Vec<u8>],
) -> Result<(), crate::Die> {
    use crate::messages::sparse_checkout as msg;
    let mut text = String::from(msg::OUTSIDE_SPARSE_HEADER);
    text.push('\n');
    for i in items {
        text.push_str(&String::from_utf8_lossy(i));
        text.push('\n');
    }
    eprint!("{text}");
    advisor
        .advise(
            rgit_messages::Advice::UpdateSparsePath,
            msg::UPDATE_SPARSE_PATH_HINT,
        )
        .map_err(crate::Die::Fatal)
}
