// SPDX-License-Identifier: MIT
//! Messages, usage and option help of `git init` (CLEANROOM.md:
//! user-visible strings are reproduced verbatim and collected here).

use rgit_messages::gettext;

pub const USAGE: &str = "git init [-q | --quiet] [--bare] [--template=<template-directory>]\n         [--separate-git-dir <git-dir>] [--object-format=<format>]\n         [--ref-format=<format>]\n         [-b <branch-name> | --initial-branch=<branch-name>]\n         [--shared[=<permissions>]] [<directory>]";

pub const HELP_TEMPLATE: &str = "directory from which templates will be used";
pub const HELP_BARE: &str = "create a bare repository";
pub const HELP_SHARED: &str =
    "specify that the git repository is to be shared amongst several users";
pub const HELP_QUIET: &str = "be quiet";
pub const HELP_SEPARATE_GIT_DIR: &str = "separate git dir from working tree";
pub const HELP_INITIAL_BRANCH: &str = "override the name of the initial branch";
pub const HELP_OBJECT_FORMAT: &str = "specify the hash algorithm to use";
pub const HELP_REF_FORMAT: &str = "specify the reference format to use";

pub const SEPARATE_AND_BARE: &str =
    "options '--separate-git-dir' and '--bare' cannot be used together";

pub const WORK_TREE_WITHOUT_GIT_DIR: &str = "GIT_WORK_TREE (or --work-tree=<directory>) not allowed without specifying GIT_DIR (or --git-dir=<directory>)";

pub fn cannot_mkdir(dir: &str, reason: &str) -> String {
    format!("cannot mkdir {dir}: {reason}")
}

pub fn cannot_chdir(dir: &str, reason: &str) -> String {
    format!("cannot chdir to {dir}: {reason}")
}

pub fn cannot_access_work_tree(dir: &str, reason: &str) -> String {
    format!("Cannot access work tree '{dir}': {reason}")
}

/// The last line of a successful run, newline included, translated
/// (rgit_messages::gettext) as bytes in the charset of the locale.
pub fn done(reinit: bool, shared: bool, git_dir: &str) -> Vec<u8> {
    let template = match (reinit, shared) {
        (false, false) => "Initialized empty Git repository in %s%s\n",
        (false, true) => "Initialized empty shared Git repository in %s%s\n",
        (true, false) => "Reinitialized existing Git repository in %s%s\n",
        (true, true) => "Reinitialized existing shared Git repository in %s%s\n",
    };
    // The directory "/" already ends in a slash; do not double it.
    let slash: &[u8] = if git_dir.ends_with('/') { b"" } else { b"/" };
    gettext::format(
        &gettext::tr_bytes(template),
        &[&rgit_bstr::to_bytes(git_dir), slash],
    )
}

/// Advice `defaultBranchName`. The final newline leaves an empty `hint:`
/// line before the "Disable this message" line.
pub const DEFAULT_BRANCH_ADVICE: &str = "\
Using 'master' as the name for the initial branch. This default branch name
will change to \"main\" in Git 3.0. To configure the initial branch name
to use in all of your new repositories, which will suppress this warning,
call:

\tgit config --global init.defaultBranch <name>

Names commonly chosen instead of 'master' are 'main', 'trunk' and
'development'. The just-created branch can be renamed via this command:

\tgit branch -m <name>
";
