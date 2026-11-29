// SPDX-License-Identifier: MIT
//! User-visible messages of the front end, in one place for review
//! (see CLEANROOM.md, "User-visible messages").

pub mod add;
pub mod am;
pub mod apply;
pub mod archive;
pub mod backfill;
pub mod bisect;
pub mod bitmap;
pub mod blame;
pub mod branch;
pub mod bugreport;
pub mod bundle;
pub mod cat_file;
pub mod check_attr;
pub mod check_ignore;
pub mod check_mailmap;
pub mod checkout_index;
pub mod cherry;
pub mod clean;
pub mod clone;
pub mod column;
pub mod comment;
pub mod commit;
pub mod commit_graph;
pub mod config;
pub mod deprecated;
pub mod describe;
pub mod diff;
pub mod diff_pairs;
pub mod diff_tree;
pub mod dumb_http;
pub mod fast_export;
pub mod fast_import;
pub mod fetch;
pub mod fetch_pack;
pub mod filter_branch;
pub mod fmt_merge_msg;
pub mod for_each_ref;
pub mod format_patch;
pub mod format_rev;
pub mod fsck;
pub mod fsmonitor;
pub mod grafts;
pub mod grep;
pub mod hash_object;
pub mod help;
pub mod helpers;
pub mod history;
pub mod hook;
pub mod housekeeping;
pub mod imap_send;
pub mod index_files;
pub mod init;
pub mod interactive;
pub mod interpret_trailers;
pub mod last_modified;
pub mod ls_files;
pub mod ls_remote;
pub mod ls_tree;
pub mod mailinfo;
pub mod maintenance;
pub mod merge;
pub mod merge_base;
pub mod merge_file;
pub mod merge_plumbing;
pub mod merge_tree;
pub mod mergetool;
pub mod mktag;
pub mod mktree;
pub mod multi_pack_index;
pub mod mv;
pub mod name_rev;
pub mod notes;
pub mod objects;
pub mod pack_objects;
pub mod pack_redundant;
pub mod pack_refs;
pub mod pager;
pub mod patch_id;
pub mod promisor;
pub mod pull;
pub mod push;
pub mod range_diff;
pub mod read_tree;
pub mod rebase;
pub mod recurse_submodules;
pub mod ref_filter;
pub mod reflog;
pub mod refs;
pub mod remote;
pub mod remote_helper;
pub mod replace;
pub mod replay;
pub mod repo_cmd;
pub mod request_pull;
pub mod rerere;
pub mod reset;
pub mod restore;
pub mod rev_list;
pub mod rm;
pub mod scalar;
pub mod send_email;
pub mod sequencer;
pub mod shell;
pub mod shortlog;
pub mod show_branch;
pub mod show_ref;
pub mod signing;
pub mod sparse_checkout;
pub mod stash;
pub mod status;
pub mod stripspace;
pub mod submodule;
pub mod submodule_cmd;
pub mod subtree;
pub mod switch;
pub mod tag;
pub mod tracking;
pub mod unpack_objects;
pub mod update_index;
pub mod update_ref;
pub mod upload_pack;
pub mod url_parse;
pub mod userdiff;
pub mod var;
pub mod verify_pack;
pub mod worktree;
pub mod write_tree;
pub mod wt_status;

/// The top-level usage (git's SYNOPSIS, reproduced because scripts and
/// tests compare it).
pub const GIT_USAGE: &str = "\
usage: git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]
           [--exec-path[=<path>]] [--html-path] [--man-path] [--info-path]
           [-p | --paginate | -P | --no-pager] [--no-replace-objects] [--no-lazy-fetch]
           [--no-optional-locks] [--no-advice] [--bare] [--git-dir=<path>]
           [--work-tree=<path>] [--namespace=<name>] [--config-env=<name>=<envvar>]
           <command> [<args>]
";

pub fn unknown_option(opt: &str) -> String {
    format!("unknown option: {opt}")
}

pub fn no_directory_given(opt: &str) -> String {
    format!("no directory given for '{opt}' option")
}

pub const C_EXPECTS_CONFIG: &str = "-c expects a configuration string";
pub const NO_NAMESPACE: &str = "no namespace given for --namespace";
pub const NO_SHALLOW_FILE: &str = "no file given for '--shallow-file' option";
pub const NO_CONFIG_KEY: &str = "no config key given for --config-env";
pub const NO_ATTR_SOURCE: &str = "no attribute source given for --attr-source";

pub fn cannot_change_to(dir: &str, err: &str) -> String {
    format!("cannot change to '{dir}': {err}")
}

pub fn invalid_config_format(spec: &str) -> String {
    format!("invalid config format: {spec}")
}

pub fn missing_env_name_for_config(key: &str) -> String {
    format!("missing environment variable name for configuration '{key}'")
}

pub fn missing_env_for_config(var: &str, key: &str) -> String {
    format!("missing environment variable '{var}' for configuration '{key}'")
}

pub fn unsupported_listing(group: &str) -> String {
    format!("unsupported command listing type '{group}'")
}

pub fn not_a_git_command(cmd: &str) -> String {
    format!("git: '{cmd}' is not a git command. See 'git --help'.")
}

/// A command rgit hands off to an installed git (#710) that is not
/// installed.
pub fn not_built_in(cmd: &str, install: &str) -> String {
    format!("'{cmd}' is not built into rgit; install git-{cmd} ({install}) to use it")
}

/// An external `git-<cmd>` was killed by a signal.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn died_of_signal(prog: &str, sig: i32) -> String {
    format!("{prog} died of signal {sig}")
}

pub fn cannot_get_cwd(err: &str) -> String {
    format!("unable to get current working directory: {err}")
}

/// `version --build-options` when the build has no commit id.
pub const NO_BUILD_COMMIT: &str = "no commit associated with this build";

/// Second line of `version` when not invoked as `git`.
pub const NOT_OFFICIAL_GIT: &str = "rgit is an independent reimplementation, not the official git.";

/// `git symbolic-ref` usage lines.
pub const SYMBOLIC_REF_USAGE: &[&str] = &[
    "git symbolic-ref [-m <reason>] <name> <ref>",
    "git symbolic-ref [-q] [--short] [--no-recurse] <name>",
    "git symbolic-ref --delete [-q] <name>",
];
pub const SYMBOLIC_REF_HELP_QUIET: &str = "suppress error message for non-symbolic (detached) refs";
pub const SYMBOLIC_REF_HELP_DELETE: &str = "delete symbolic ref";
pub const SYMBOLIC_REF_HELP_SHORT: &str = "shorten ref output";
pub const SYMBOLIC_REF_HELP_RECURSE: &str = "recursively dereference (default)";
pub const SYMBOLIC_REF_HELP_REASON: &str = "reason of the update";

pub fn not_a_symbolic_ref(name: &str) -> String {
    format!("ref {name} is not a symbolic ref")
}

/// `rev-parse --show-object-format=<mode>` with a mode git does not know.
pub fn unknown_object_format_mode(mode: &str) -> String {
    format!("unknown mode for --show-object-format: {mode}")
}

/// rgit wording: a rev-parse argument that is not implemented yet.
pub fn rev_parse_not_supported(arg: &str) -> String {
    format!("rgit rev-parse: '{arg}' is not supported yet")
}

/// `--install-shell-libs` could not write a library (rgit only).
pub fn could_not_write(path: &str, err: &str) -> String {
    format!("could not write '{path}': {err}")
}

pub fn cannot_chdir(dir: &str, reason: &str) -> String {
    format!("cannot chdir to '{dir}': {reason}")
}

/// Print `error: <msg>` to standard error.
pub fn print_error(msg: &str) {
    crate::argv::errln(&format!("error: {msg}"));
}

/// A configuration value that cannot be used, given on the command line.
pub fn unable_to_parse_config(key: &str, source: &str) -> String {
    format!("unable to parse '{key}' from {source}")
}

/// A configuration value that cannot be used, in a file.
pub fn bad_config_variable(key: &str, file: &str, line: usize) -> String {
    format!("bad config variable '{key}' in file '{file}' at line {line}")
}

pub fn unknown_hint_type(value: &str) -> String {
    format!("unknown hint type for 'core.disambiguate': {value}")
}

pub fn abbrev_out_of_range(n: i64) -> String {
    format!("abbrev length out of range: {n}")
}

pub fn malformed_push_default(value: &str) -> String {
    format!("malformed value for push.default: {value}")
}

pub const PUSH_DEFAULT_VALUES: &str =
    "must be one of nothing, matching, simple, upstream or current";

/// `git rev-parse -h`.
pub const REV_PARSE_USAGE: &str = "\
usage: git rev-parse --parseopt [<options>] -- [<args>...]
   or: git rev-parse --sq-quote [<arg>...]
   or: git rev-parse [<options>] [<arg>...]

Run \"git rev-parse --parseopt -h\" for more information on the first usage.
";

/// `rev-parse --parseopt` (git-rev-parse(1), PARSEOPT).
pub const PARSEOPT_USAGE: &str = "git rev-parse --parseopt [<options>] -- [<args>...]";
pub const PARSEOPT_HELP_KEEP_DASHDASH: &str = "keep the `--` passed as an arg";
pub const PARSEOPT_HELP_STOP_AT_NON_OPTION: &str =
    "stop parsing after the first non-option argument";
pub const PARSEOPT_HELP_STUCK_LONG: &str = "output in stuck long form";
pub const PARSEOPT_PREMATURE_END: &str = "premature end of input";
pub const PARSEOPT_NO_USAGE: &str = "no usage string given before the `--' separator";
pub const PARSEOPT_MISSING_SPEC: &str = "missing opt-spec before option flags";

/// `rev-parse --verify` without exactly one revision.
pub const NEEDED_SINGLE_REVISION: &str = "Needed a single revision";

/// An argument that is neither a revision nor a path.
pub fn ambiguous_argument(arg: &str) -> String {
    format!(
        "ambiguous argument '{arg}': unknown revision or path not in the working tree.\n\
         Use '--' to separate paths from revisions, like this:\n\
         'git <command> [<revision>...] -- [<file>...]'"
    )
}

/// A path argument (after the first path) that does not exist.
pub fn no_such_path(arg: &str) -> String {
    format!(
        "{arg}: no such path in the working tree.\n\
         Use 'git <command> -- <path>...' to specify paths that do not exist locally."
    )
}

/// A non-revision before `--`.
pub fn bad_revision(arg: &str) -> String {
    format!("bad revision '{arg}'")
}

/// An option after a path.
pub fn option_after_path(arg: &str) -> String {
    format!("option '{arg}' must come before non-option arguments")
}

/// `rev-parse --resolve-git-dir` with a path that is no repository.
pub fn not_a_gitdir(path: &str) -> String {
    format!("not a gitdir '{path}'")
}

/// `rev-parse --path-format=<bad>`.
pub fn unknown_path_format(value: &str) -> String {
    format!("unknown argument to --path-format: {value}")
}

pub fn option_requires_argument(opt: &str) -> String {
    format!("{opt} requires an argument")
}

pub fn unknown_abbrev_ref_mode(mode: &str) -> String {
    format!("unknown mode for --abbrev-ref: {mode}")
}

pub fn bad_format_open(cmd: &str, element: &str) -> String {
    format!("bad {cmd} format: element '{element}' does not start with '('")
}

pub fn bad_format_close(cmd: &str, element: &str) -> String {
    format!("bad {cmd} format: element '{element}' does not end in ')'")
}

pub fn bad_format_field(cmd: &str, field: &str) -> String {
    format!("bad {cmd} format: %{field}")
}

pub fn abbrev_not_numeric(opt: &str) -> String {
    format!("option `{opt}' expects a numerical value")
}

/// A gentle setup ignores a repository it cannot use.
pub fn ignoring_git_dir(dir: &str, reason: &str) -> String {
    format!("ignoring git dir '{dir}': {reason}")
}
