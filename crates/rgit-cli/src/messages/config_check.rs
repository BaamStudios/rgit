// SPDX-License-Identifier: MIT
//! Messages of the configuration value checks (CLEANROOM.md: user-visible
//! strings are reproduced verbatim and collected here).

pub const COLOR_MOVED_SETTING: &str = "color moved setting must be one of 'no', 'default', 'blocks', 'zebra', 'dimmed-zebra', 'plain'";

pub fn unknown_color_moved_ws(tok: &str) -> String {
    format!(
        "unknown color-moved-ws mode '{tok}', possible values are 'ignore-space-change', 'ignore-space-at-eol', 'ignore-all-space', 'allow-indentation-change'"
    )
}

pub fn invalid_timestamp(value: &str, name: &str) -> String {
    format!("'{value}' for '{name}' is not a valid timestamp")
}

pub fn invalid_pack_reuse(value: &str) -> String {
    format!("invalid pack.allowPackReuse value: '{value}'")
}

pub const PUSH_DEFAULT_CHOICES: &str =
    "must be one of nothing, matching, simple, upstream or current";

pub fn unrecognized_credentials_in_url(value: &str) -> String {
    format!("unrecognized value transfer.credentialsInUrl: '{value}'")
}

pub fn hook_command_missing(hook: &str) -> String {
    format!(
        "'hook.{hook}.command' must be configured or 'hook.{hook}.event' must be removed; aborting."
    )
}

pub fn unrecognized_follow_remote_head(value: &str) -> String {
    format!("warning: unrecognized fetch.followRemoteHEAD value '{value}' ignored")
}

pub const FSYNC_OBJECT_FILES_DEPRECATED: &str =
    "warning: core.fsyncObjectFiles is deprecated; use core.fsync instead";
