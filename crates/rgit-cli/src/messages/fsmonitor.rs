// SPDX-License-Identifier: MIT
//! Messages of the file system monitor client and of `update-index
//! --fsmonitor` (CLEANROOM.md: user-visible strings are reproduced
//! verbatim from the `git` binary and collected here).

pub const EMPTY_TOKEN: &str = "Empty last update token.";
pub const UNSET_WARNING: &str =
    "core.fsmonitor is unset; set it if you really want to enable fsmonitor";
pub const SET_WARNING: &str =
    "core.fsmonitor is set; remove it if you really want to disable fsmonitor";

pub fn invalid_hook_version(v: i64) -> String {
    format!("Invalid hook version '{v}' in core.fsmonitorhookversion. Must be 1 or 2.")
}

pub fn cannot_exec(cmd: &str, err: &str) -> String {
    format!("cannot exec '{cmd}': {err}")
}

pub fn bare_incompatible(dir: &str) -> String {
    format!("bare repository '{dir}' is incompatible with fsmonitor")
}
pub fn virtual_incompatible(dir: &str) -> String {
    format!("virtual repository '{dir}' is incompatible with fsmonitor")
}

/// Trace lines of the fsmonitor client (`GIT_TRACE_FSMONITOR`), which git's
/// tests (t7527) compare verbatim.
pub const READ_EXTENSION_OK: &str = "read fsmonitor extension successful";

pub fn refresh_callback(path: &str, pos: i64) -> String {
    format!("fsmonitor_refresh_callback '{path}' pos {pos}")
}

pub fn refresh_callback_map(path: &str, spelled: &str) -> String {
    format!("fsmonitor_refresh_callback MAP: '{path}' '{spelled}'")
}
