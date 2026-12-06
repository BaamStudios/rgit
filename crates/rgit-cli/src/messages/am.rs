// SPDX-License-Identifier: MIT
//! Usage, option help and messages of `git am` (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here).

pub const USAGE: &[&str] = &[
    "git am [<options>] [(<mbox> | <Maildir>)...]",
    "git am [<options>] (--continue | --skip | --abort)",
];

pub const HELP_INTERACTIVE: &str = "run interactively";
pub const HELP_NO_VERIFY: &str = "bypass pre-applypatch and applypatch-msg hooks";
pub const HELP_VERIFY: &str = "opposite of --no-verify";
pub const HELP_BINARY: &str = "historical option -- no-op";
pub const HELP_3WAY: &str = "allow fall back on 3way merging if needed";
pub const HELP_QUIET: &str = "be quiet";
pub const HELP_SIGNOFF: &str = "add a Signed-off-by trailer to the commit message";
pub const HELP_UTF8: &str = "recode into utf8 (default)";
pub const HELP_KEEP: &str = "pass -k flag to git-mailinfo";
pub const HELP_KEEP_NON_PATCH: &str = "pass -b flag to git-mailinfo";
pub const HELP_MESSAGE_ID: &str = "pass -m flag to git-mailinfo";
pub const HELP_KEEP_CR: &str = "pass --keep-cr flag to git-mailsplit for mbox format";
pub const HELP_SCISSORS: &str = "strip everything before a scissors line";
pub const HELP_QUOTED_CR: &str = "pass it through git-mailinfo";
pub const HELP_APPLY: &str = "pass it through git-apply";
pub const HELP_PATCH_FORMAT: &str = "format the patch(es) are in";
pub const HELP_RESOLVEMSG: &str = "override error message when patch failure occurs";
pub const HELP_CONTINUE: &str = "continue applying patches after resolving a conflict";
pub const HELP_RESOLVED: &str = "synonyms for --continue";
pub const HELP_SKIP: &str = "skip the current patch";
pub const HELP_ABORT: &str = "restore the original branch and abort the patching operation";
pub const HELP_QUIT: &str = "abort the patching operation but keep HEAD where it is";
pub const HELP_SHOW_CURRENT_PATCH: &str = "show the patch being applied";
pub const HELP_RETRY: &str = "try to apply current patch again";
pub const HELP_ALLOW_EMPTY: &str = "record the empty patch as an empty commit";
pub const HELP_COMMITTER_DATE: &str = "lie about committer date";
pub const HELP_IGNORE_DATE: &str = "use current timestamp for author date";
pub const HELP_RERERE: &str = "update the index with reused conflict resolution if possible";
pub const HELP_GPG_SIGN: &str = "GPG-sign commits";
pub const HELP_EMPTY: &str = "how to handle empty patches";
pub const HELP_REBASING: &str = "(internal use for git-rebase)";

pub use rgit_porcelain::messages::am::*;
