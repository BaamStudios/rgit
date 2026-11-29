// SPDX-License-Identifier: MIT
//! Messages of `scalar` (Documentation/scalar.adoc); user-visible strings
//! as the reference `scalar` prints them (CLEANROOM.md).

/// The usage `scalar` prints without (or with an unknown) subcommand.
pub const USAGE: &str =
    "usage: scalar [-C <directory>] [-c <key>=<value>] <command> [<options>]\n\nCommands:\n";

pub const CLONE_USAGE: &[&str] = &[
    "scalar clone [--single-branch] [--branch <main-branch>] [--full-clone]\n\t[--[no-]src] [--[no-]tags] [--[no-]maintenance] <url> [<enlistment>]",
];
pub const REGISTER_USAGE: &[&str] = &["scalar register [--[no-]maintenance] [<enlistment>]"];
pub const UNREGISTER_USAGE: &[&str] = &["scalar unregister [<enlistment>]"];
pub const RUN_USAGE: &[&str] = &[
    "scalar run <task> [<enlistment>]\nTasks:\n\tconfig\n\tcommit-graph\n\tfetch\n\tloose-objects\n\tpack-files\n",
];
pub const RECONFIGURE_USAGE: &[&str] =
    &["scalar reconfigure [--maintenance=(enable|disable|keep)] [--all | <enlistment>]"];
pub const DELETE_USAGE: &[&str] = &["scalar delete <enlistment>"];
pub const DIAGNOSE_USAGE: &[&str] = &["scalar diagnose [<enlistment>]"];
pub const HELP_USAGE: &[&str] = &["scalar help"];
// Sic: the reference prints "verbose" here.
pub const VERSION_USAGE: &[&str] = &["scalar verbose [-v | --verbose] [--build-options]"];

pub const H_BRANCH: &str = "branch to checkout after clone";
pub const H_FULL_CLONE: &str = "when cloning, create full working directory";
pub const H_SINGLE_BRANCH: &str = "only download metadata for the branch that will be checked out";
pub const H_SRC: &str = "create repository within 'src' directory";
pub const H_TAGS: &str = "specify if tags should be fetched during clone";
pub const H_MAINTENANCE: &str = "specify if background maintenance should be enabled";
pub const H_ALL: &str = "reconfigure all registered enlistments";
pub const H_MAINTENANCE_MODE: &str = "signal how to adjust background maintenance";
pub const H_VERBOSE: &str = "include Git version";
pub const H_BUILD_OPTIONS: &str = "include Git's build options";

pub const C_REQUIRES_DIRECTORY: &str = "-C requires a <directory>";
pub const C_REQUIRES_CONFIG: &str = "-c requires a <key>=<value> argument";
pub const LIST_NO_ARGUMENTS: &str = "`scalar list` does not take arguments";
pub const NEED_WORKTREE: &str = "Scalar enlistments require a worktree";
pub const NO_REPOSITORY: &str = "You must specify a repository to clone.";
pub const ALL_OR_ENLISTMENT: &str = "--all or <enlistment>, but not both";
pub const TOGGLE_MAINTENANCE: &str = "could not toggle maintenance";
pub const FSMONITOR_FAILED: &str = "could not start the FSMonitor daemon";
pub const DEFAULT_BRANCH_FAILED: &str =
    "failed to get default branch name from remote; using local default";
pub const PARTIAL_CLONE_FAILED: &str = "partial clone failed; attempting full clone";
pub const DELETE_CWD: &str = "refusing to delete current working directory";
pub const SET_BY_SCALAR: &str = "set by scalar";

pub fn cannot_change_to(dir: &str, err: &str) -> String {
    format!("could not change to '{dir}': {err}")
}

pub fn does_not_exist(path: &str) -> String {
    format!("'{path}' does not exist")
}

pub fn exists_already(dir: &str) -> String {
    format!("directory '{dir}' exists already")
}

pub fn no_such_task(task: &str) -> String {
    format!("no such task: '{task}'")
}

pub fn unknown_maintenance_mode(mode: &str) -> String {
    format!("unknown mode for --maintenance option: {mode}")
}

pub fn removed_stale(dir: &str) -> String {
    format!("removed stale scalar.repo '{dir}'")
}

pub fn repository_not_found(dir: &str) -> String {
    format!(
        "repository not found in '{dir}'\nwarning: to unregister this repository from Scalar, run\n\tgit config --global --unset --fixed-value scalar.repo \"{dir}\""
    )
}

pub fn cannot_remove(dir: &str, err: &str) -> String {
    format!("could not remove '{dir}': {err}")
}
