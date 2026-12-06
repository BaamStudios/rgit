// SPDX-License-Identifier: MIT
//! Messages of diff drivers: hunk-header patterns, textconv and external
//! diff programs.

pub fn external_diff_died(path: &str) -> String {
    format!("external diff died, stopping at {path}")
}

pub use rgit_porcelain::diff::messages::UNABLE_TO_READ_FILES;
