// SPDX-License-Identifier: MIT
//! Messages of `git http-fetch`, `git http-push` and the `remote-http`
//! helper (CLEANROOM.md: user-visible strings are reproduced verbatim and
//! collected here).

pub const HTTP_FETCH_USAGE: &str = "usage: git http-fetch [-c] [-t] [-a] [-v] [--recover] [-w ref] [--stdin | --packfile=hash | commit-id] url";

/// `error:` for a non-fast-forward update of `http-push`.
pub fn not_ancestor(remote: &str, local: &str) -> String {
    format!(
        "remote '{remote}' is not an ancestor of\nlocal '{local}'.\nMaybe you are not up-to-date and need to pull first?"
    )
}

/// `fatal:` of the helper's `get` command.
pub fn download_failed(url: &str) -> String {
    format!("failed to download file at URL '{url}'")
}

/// `error:` of the helper for a command it does not know.
pub fn unknown_command(cmd: &str) -> String {
    format!("remote-curl: unknown command '{cmd}' from git")
}
