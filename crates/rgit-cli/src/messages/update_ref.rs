// SPDX-License-Identifier: MIT
//! Messages of `git update-ref`, as printed by the reference git.

pub const USAGE: &[&str] = &[
    "git update-ref [<options>] -d <refname> [<old-oid>]",
    "git update-ref [<options>]    <refname> <new-oid> [<old-oid>]",
    "git update-ref [<options>] --stdin [-z] [--batch-updates]",
];

pub const HELP_MESSAGE: &str = "reason of the update";
pub const HELP_DELETE: &str = "delete the reference";
pub const HELP_NO_DEREF: &str = "update <refname> not the one it points to";
pub const HELP_DEREF: &str = "opposite of --no-deref";
pub const HELP_Z: &str = "stdin has NUL-terminated arguments";
pub const HELP_STDIN: &str = "read updates from stdin";
pub const HELP_CREATE_REFLOG: &str = "create a reflog";
pub const HELP_BATCH: &str = "batch reference updates";

pub const EMPTY_MESSAGE: &str = "Refusing to perform update with empty message.";
/// Warning and advice when `core.preferSymlinkRefs` makes rgit write a
/// symbolic link.
pub const PREFER_SYMLINK_REFS_WARNING: &str = "\
warning: 'core.preferSymlinkRefs=true' is nominated for removal.
hint: The use of symbolic links for symbolic refs is deprecated
hint: and will be removed in Git 3.0. The configuration that
hint: tells Git to use them is thus going away. You can unset
hint: it with:
hint:
hint:\tgit config unset core.preferSymlinkRefs
hint:
hint: Git will then use the textual symref format instead.
";
pub fn not_valid_sha1(arg: &str) -> String {
    format!("{arg}: not a valid SHA1")
}
pub fn not_valid_old_sha1(arg: &str) -> String {
    format!("{arg}: not a valid old SHA1")
}
pub fn update_ref_failed(name: &str, err: &str) -> String {
    format!("update_ref failed for ref '{name}': {err}")
}
