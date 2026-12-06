// SPDX-License-Identifier: MIT
//! Messages about the index file and its configuration (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here).

/// A numeric configuration value is too large.
pub fn value_exceeds_maximum(key: &str, max: i64) -> String {
    format!("value for '{key}' exceeds maximum of {max}")
}
