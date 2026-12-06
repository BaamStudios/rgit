// SPDX-License-Identifier: MIT
//! Messages and usage of `git bisect` (CLEANROOM.md: user-visible strings
//! are reproduced verbatim and collected here).

/// `git bisect -h` (stdout) and the usage after errors (stderr).
pub const USAGE: &str = "\
usage: git bisect start [--term-(bad|new)=<term-new> --term-(good|old)=<term-old>]
                        [--no-checkout] [--first-parent] [--reset-when-found[=<where>]] [<bad> [<good>...]] [--] [<pathspec>...]
   or: git bisect (bad|new|<term-new>) [<rev>]
   or: git bisect (good|old|<term-old>) [<rev>...]
   or: git bisect terms [--term-(good|old) | --term-(bad|new)]
   or: git bisect skip [(<rev>|<range>)...]
   or: git bisect next
   or: git bisect reset [<commit>]
   or: git bisect (visualize|view)
   or: git bisect replay <logfile>
   or: git bisect log
   or: git bisect run [--reset-when-found[=<where>]] <cmd> [<arg>...]
   or: git bisect help

";

pub const NEED_COMMAND: &str = "need a command";
pub const NEED_START: &str = "You need to start by \"git bisect start\"\n";
pub const START_FOR_YOU: &str = "Do you want me to do it for you [Y/n]? ";
pub const RESET_ARGS: &str = "'git bisect reset' requires either no argument or a commit";
pub const TERMS_ARGS: &str = "'git bisect terms' requires 0 or 1 argument";
pub const NEXT_ARGS: &str = "'git bisect next' requires 0 arguments";
pub const NO_LOGFILE: &str = "no logfile given";
pub const RUN_NO_COMMAND: &str = "'git bisect run' failed: no command provided.";
pub const CANNOT_CONTINUE: &str = "bisect run cannot continue any more";

pub fn cannot_check_out_original(target: &str) -> String {
    format!("could not check out original HEAD '{target}'. Try 'git bisect reset <commit>'.")
}

pub fn checking_out_failed(start: &str) -> String {
    format!("checking out '{start}' failed. Try 'git bisect start <valid-branch>'.")
}

pub fn unknown_command(cmd: &str) -> String {
    format!("unknown command: '{cmd}'")
}

pub fn unrecognized_option(opt: &str) -> String {
    format!("unrecognized option: '{opt}'")
}

pub fn not_a_valid_revision(arg: &str) -> String {
    format!("'{arg}' does not appear to be a valid revision")
}

pub fn not_a_valid_commit(arg: &str) -> String {
    format!("'{arg}' is not a valid commit")
}

pub fn bad_rev_input(arg: &str) -> String {
    format!("Bad rev input: {arg}")
}

pub fn only_one_argument(term: &str) -> String {
    format!("'git bisect {term}' can take only one argument.")
}

pub fn invalid_command_terms(new: &str, old: &str) -> String {
    format!("Invalid command: you're currently in a {new}/{old} bisect")
}

pub fn invalid_terms_argument(arg: &str) -> String {
    format!(
        "invalid argument {arg} for 'git bisect terms'.\nSupported options are: --term-good|--term-old and --term-bad|--term-new."
    )
}

/// The diffstat of the first new commit failed (`fatal: `).
pub fn unable_to_start_show(hex: &str) -> String {
    format!("unable to start 'show' for object '{hex}'")
}

pub fn running(cmd: &str) -> String {
    format!("running {cmd}")
}

pub fn found_first(term: &str) -> String {
    format!("bisect found first '{term}' commit")
}

pub fn run_bad_exit(code: i32, cmd: &str) -> String {
    format!("bisect run failed: exit code {code} from {cmd} is < 0 or >= 128")
}

pub fn unable_to_verify(cmd: &str, old: &str) -> String {
    format!("unable to verify {cmd} on '{old}' revision")
}

pub fn bogus_exit_code(code: i32, old: &str) -> String {
    format!("bogus exit code {code} for '{old}' revision")
}

pub fn state_failed(state: &str, code: i32) -> String {
    format!("bisect run failed: 'git bisect {state}' exited with error code {code}")
}

pub fn cannot_read_replay(file: &str) -> String {
    format!("cannot read file '{file}' for replaying")
}

pub fn what_are_you_talking_about(word: &str) -> String {
    format!("'{word}'?? what are you talking about?")
}

/// The status banner (`git status`).
pub fn status_banner(start: &str) -> String {
    format!("You are currently bisecting, started from branch '{start}'.")
}

pub fn status_banner_detached() -> &'static str {
    "You are currently bisecting."
}

pub const STATUS_RESET_HINT: &str =
    "  (use \"git bisect reset\" to get back to the original branch)";

pub use rgit_porcelain::messages::bisect::{
    BAD_HEAD, CANNOT_BISECT_MORE, MERGE_BASE_MUST_BE_TESTED, NO_TERMS, NO_TESTABLE, NOT_BISECTING,
    ONLY_BAD, RESET_WHEN_FOUND_NO_CHECKOUT, bisecting, both_good_and_bad, current_terms, first_bad,
    invalid_reset_when_found, merge_base_is_bad, need_both, not_a_valid_term, not_ancestors,
    only_skipped,
};
