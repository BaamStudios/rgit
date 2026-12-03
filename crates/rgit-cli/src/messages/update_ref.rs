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
pub const EMPTY_COMMAND: &str = "empty command in input";
pub const PREPARED_ONLY_CLOSE: &str = "prepared transactions can only be closed";
pub const CANNOT_RESTART: &str = "cannot restart ongoing transaction";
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
pub const TRANSACTION_CLOSED: &str = "transaction is closed";

/// `--batch-updates`: one update that was left out of the batch.
pub fn rejected(name: &str, new: &str, old: &str, reason: &str) -> String {
    format!("rejected {name} {new} {old} {reason}")
}

/// A value that was not given, in a `rejected` line (as git prints it).
pub const REJECT_NO_VALUE: &str = "(null)";

// Rejection reasons of `--batch-updates`.
pub const REJECT_INVALID_NEW: &str = "invalid new value provided";
pub const REJECT_MISSING: &str = "reference does not exist";
pub const REJECT_EXISTS: &str = "reference already exists";
pub const REJECT_INCORRECT_OLD: &str = "incorrect old value provided";
pub const REJECT_EXPECTED_SYMREF: &str = "expected symref but found regular ref";
pub const REJECT_NAME_CONFLICT: &str = "refname conflict";
pub const REJECT_CASE_CONFLICT: &str = "reference conflict due to case-insensitive filesystem";

pub fn not_valid_sha1(arg: &str) -> String {
    format!("{arg}: not a valid SHA1")
}

pub fn not_valid_old_sha1(arg: &str) -> String {
    format!("{arg}: not a valid old SHA1")
}

pub fn update_ref_failed(name: &str, err: &str) -> String {
    format!("update_ref failed for ref '{name}': {err}")
}

pub fn whitespace_before_command(line: &str) -> String {
    format!("whitespace before command: {line}")
}

pub fn unknown_command(line: &str) -> String {
    format!("unknown command: {line}")
}

pub fn badly_quoted(arg: &str) -> String {
    format!("badly quoted argument: {arg}")
}

pub fn junk_after_quoted(arg: &str) -> String {
    format!("unexpected character after quoted argument: {arg}")
}

pub fn missing_ref(cmd: &str) -> String {
    format!("{cmd}: missing <ref>")
}

pub fn invalid_ref_format(name: &str) -> String {
    format!("invalid ref format: {name}")
}

pub fn missing_field(cmd: &str, name: &str, field: &str) -> String {
    format!("{cmd} {name}: missing {field}")
}

pub fn missing_treat_zero(cmd: &str, name: &str, field: &str) -> String {
    format!("{cmd} {name}: missing {field}, treating as zero")
}

pub fn unexpected_eof(cmd: &str, name: &str, field: &str) -> String {
    format!("{cmd} {name}: unexpected end of input when reading {field}")
}

pub fn invalid_field(cmd: &str, name: &str, field: &str, value: &str) -> String {
    format!("{cmd} {name}: invalid {field}: {value}")
}

pub fn zero_field(cmd: &str, name: &str, field: &str) -> String {
    format!("{cmd} {name}: zero {field}")
}

pub fn extra_input(cmd: &str, name: &str, rest: &str) -> String {
    format!("{cmd} {name}: extra input: {rest}")
}

pub fn invalid_old_arg(cmd: &str, name: &str, arg: &str) -> String {
    format!("{cmd} {name}: invalid arg '{arg}' for old value")
}

pub fn invalid_oid(cmd: &str, name: &str, arg: &str) -> String {
    format!("{cmd} {name}: invalid oid: {arg}")
}

pub fn deref_mode(cmd: &str) -> String {
    format!("{cmd}: cannot operate with deref mode")
}

pub fn option_unknown(rest: &str) -> String {
    format!("option unknown: {rest}")
}

pub fn ok(cmd: &str) -> String {
    format!("{cmd}: ok")
}

/// `--stdin`: the transaction step `cmd` (`prepare`, `commit`) failed.
pub fn step_failed(cmd: &str, reason: &str) -> String {
    format!("{cmd}: {reason}")
}
