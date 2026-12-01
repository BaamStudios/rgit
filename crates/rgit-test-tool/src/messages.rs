// SPDX-License-Identifier: MIT

//! User-visible message texts, reproduced from the reference `test-tool` where
//! the test scripts depend on them (see `CLEANROOM.md`). Collected here so they
//! are reviewable in one place.

use std::fmt::Display;

use bstr::BStr;
use rgit_config::Origin;

/// First line of the subcommand list.
pub const USAGE: &str = "usage: test-tool <toolname> [args]";

/// Unknown subcommand.
pub fn no_such_tool(name: &str) -> String {
    format!("error: there is no tool named '{name}'")
}

/// `-C <dir>` failed.
pub fn cannot_chdir(dir: &str, _err: &dyn Display) -> String {
    format!("fatal: Could not cd to '{dir}'")
}

// ----- parse-options, parse-options-flags, parse-subcommand ------------

/// `--abbrev=<n>` with a non-numeric `<n>`.
pub const ABBREV_NOT_NUMERIC: &str = "option `abbrev' expects a numerical value";
/// `--no-expect`.
pub const EXPECT_MALFORMED: &str = "malformed --expect option";
/// `--expect` without a colon.
pub const EXPECT_NO_COLON: &str = "malformed --expect option, lacking a colon";
/// `--expect` twice for the same key (the trailing space is the reference's).
pub const EXPECT_DUPLICATE: &str = "malformed --expect option, duplicate ";
/// `parse-options-flags` / `parse-subcommand` without `cmd`.
pub const CMD_MANDATORY: &str = "'cmd' is mandatory";

/// A callback rejecting its argument.
pub fn invalid_value(option: &str, value: &str) -> String {
    format!("invalid value for '{option}': '{value}'")
}

/// Exit code of the reference binary after a `BUG:` message.
pub const BUG_EXIT_CODE: i32 = 99;
/// Flag combinations the reference rejects as programming errors; the
/// location is part of its observed output.
pub const BUG_SUBCOMMAND_OPTIONAL_WITHOUT_SUBCOMMANDS: &str =
    "BUG: parse-options.c:764: Using PARSE_OPT_SUBCOMMAND_OPTIONAL without subcommands";
pub const BUG_SUBCOMMANDS_STOP_AT_NON_OPTION: &str =
    "BUG: parse-options.c:767: subcommands are incompatible with PARSE_OPT_STOP_AT_NON_OPTION";
pub const BUG_SUBCOMMANDS_KEEP_UNKNOWN_OPT: &str = "BUG: parse-options.c:770: subcommands are incompatible with PARSE_OPT_KEEP_UNKNOWN_OPT unless in combination with PARSE_OPT_SUBCOMMAND_OPTIONAL";
pub const BUG_SUBCOMMANDS_KEEP_DASHDASH: &str = "BUG: parse-options.c:772: subcommands are incompatible with PARSE_OPT_KEEP_DASHDASH unless in combination with PARSE_OPT_SUBCOMMAND_OPTIONAL";
pub const BUG_STOP_AT_NON_OPTION_KEEP_UNKNOWN: &str =
    "BUG: parse-options.c:778: STOP_AT_NON_OPTION and KEEP_UNKNOWN don't go together";

/// Prefix of fatal errors (exit code 128).
pub fn fatal(msg: impl Display) -> String {
    format!("fatal: {msg}")
}

// ----- config -----------------------------------------------------------

/// `config` with an unknown function or the wrong number of arguments.
pub const CONFIG_SYNTAX: &str = "config: Please check the syntax and the function name";
/// `config` without arguments.
pub const CONFIG_NO_COMMAND: &str = "Please, provide a command name on the command-line";
/// No repository found.
pub const NOT_A_REPOSITORY: &str = "not a git repository (or any of the parent directories): .git";
/// No repository found before a file system boundary.
pub fn not_a_repository_fs(mount_point: &str) -> String {
    format!(
        "not a git repository (or any parent up to mount point {mount_point})\nStopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set)."
    )
}

/// How C's printf shows a null string.
pub const C_NULL: &[u8] = b"(null)";

/// A lookup found nothing.
pub fn value_not_found(key: &str) -> String {
    format!("Value not found for \"{key}\"")
}

/// `config get` with a key without section or variable name.
pub fn key_no_section(key: &str) -> String {
    format!("Key \"{key}\" has no section")
}

/// `config get` with an invalid key.
pub fn key_invalid(key: &str) -> String {
    format!("Key \"{key}\" is invalid")
}

/// An integer value that does not parse.
pub fn bad_numeric(value: &BStr, name: &BStr, source: Option<String>, why: &str) -> String {
    match source {
        Some(s) => format!("bad numeric config value '{value}' for '{name}' in {s}: {why}"),
        None => format!("bad numeric config value '{value}' for '{name}': {why}"),
    }
}

/// A boolean value that does not parse.
pub fn bad_boolean(value: &BStr, name: &BStr) -> String {
    format!("bad boolean config value '{value}' for '{name}'")
}

/// A value-less key where a string is needed.
pub fn missing_value(name: &BStr) -> String {
    format!("missing value for '{name}'")
}

/// The fatal line after [`missing_value`] for a file or blob.
pub fn bad_config_variable(name: &BStr, origin: &Origin, line: usize) -> String {
    format!(
        "bad config variable '{name}' in {} '{}' at line {line}",
        origin.kind(),
        origin.name()
    )
}

/// The fatal line after [`missing_value`] for the command line.
pub fn unable_to_parse_cmdline(name: &BStr) -> String {
    format!("unable to parse '{name}' from command-line config")
}

/// `configset_*` could not read a file.
pub fn configset_read_error(file: &str) -> String {
    format!("Error (-1) reading configuration file {file}.")
}

/// Early configuration skips a repository it cannot use.
pub fn ignoring_git_dir(git_dir: &str, reason: &str) -> String {
    format!("ignoring git dir '{git_dir}': {reason}")
}

/// Repository format version too new.
pub fn repo_version(max: i64, found: i64) -> String {
    format!("Expected git repo version <= {max}, found {found}")
}

/// Unknown repository extensions.
pub fn unknown_extensions(names: &[String]) -> String {
    let mut s = String::from(if names.len() == 1 {
        "unknown repository extension found:"
    } else {
        "unknown repository extensions found:"
    });
    for n in names {
        s.push_str("\n\t");
        s.push_str(n);
    }
    s
}

/// A syntactically fine entry with an unusable value, after the `error:`.
pub fn bad_config_line(line: usize, file: &std::path::Path) -> String {
    format!("bad config line {line} in file {}", file.display())
}

// ----- date -------------------------------------------------------------

/// `test-tool date` usage (stderr, exit 129).
pub const DATE_USAGE: &str = concat!(
    "usage: \n",
    "  test-tool date relative [time_t]...\n",
    "  test-tool date human [time_t]...\n",
    "  test-tool date show:<format> [time_t]...\n",
    "  test-tool date parse [date]...\n",
    "  test-tool date approxidate [date]...\n",
    "  test-tool date timestamp [date]...\n",
    "  test-tool date getnanos [start-nanos]\n",
    "  test-tool date is64bit\n",
    "  test-tool date time_t-is64bit\n",
    "\n",
);

/// A time beyond the signed 64-bit range.
pub fn timestamp_too_large(time: u64) -> String {
    format!("Timestamp too large for this system: {time}")
}

/// A time that overflows once shifted into its zone.
pub fn timestamp_tz_too_large(time: u64, tz: i32) -> String {
    format!("Timestamp+tz too large: {time} {tz:+05}")
}

/// A time before the epoch once shifted into its zone (the zone printed
/// like C's `%04d`).
pub fn before_epoch(time: u64, tz: i32) -> String {
    format!("Timestamp before Unix epoch: {time} {tz:04}")
}

// ----- ref-store --------------------------------------------------------

/// A missing argument (`ref store`, `refname`, `flags`, ...).
pub fn required(what: &str) -> String {
    format!("{what} required")
}

/// `<store>` is neither `main` nor `worktree:<id>`.
pub fn unknown_backend(spec: &str) -> String {
    format!("unknown backend {spec}")
}

/// `worktree:<id>` names no worktree.
pub fn no_such_worktree(id: &str) -> String {
    format!("no such worktree: {id}")
}

/// `submodule:<path>` without a repository there.
pub const NO_REF_STORE: &str = "no ref store";

/// A write to a store opened for reading (`submodule:<path>`).
pub fn store_cannot_write(op: &str) -> String {
    format!("refs/files-backend.c:223: operation {op} requires abilities 0x2, but only have 0x5")
}

/// Unknown function name.
pub fn unknown_function(name: &str) -> String {
    format!("unknown function {name}")
}

/// A flag name that is not accepted.
pub fn unknown_flag(name: &str) -> String {
    format!("unknown flag \"{name}\"")
}

/// An object id argument that does not parse.
pub fn cannot_parse_sha1(text: &str) -> String {
    format!("cannot parse {text} as sha1")
}

/// `update-ref` failed.
pub fn update_ref_failed(name: &str, err: &str) -> String {
    format!("update_ref failed for ref '{name}': {err}")
}

/// `delete-refs`: one reference could not be deleted.
pub fn could_not_delete(name: &str, err: &str) -> String {
    format!("warning: could not delete reference {name}: {err}")
}

/// `rename-ref` of a missing reference.
pub fn refname_not_found(name: &str) -> String {
    format!("refname {name} not found")
}

/// `rename-ref` of a symbolic reference.
pub fn rename_symref(name: &str) -> String {
    format!("refname {name} is a symbolic ref, renaming it is not supported")
}

/// `for-each-ref` with a prefix that does not end in `/`.
pub const BUG_TRAILING_SLASH: &str = "BUG: ref pattern must end in a trailing slash when trimming";

/// `advise` called without exactly one argument (printed as `fatal: `).
pub const ADVISE_USAGE: &str = "usage: advise <advice>";

// ----- submodule ---------------------------------------------------------

/// Usage lines of `submodule`, one per action.
pub const SUBMODULE_USAGE: &[&str] = &[
    "test-tool submodule check-name",
    "test-tool submodule check-url",
    "test-tool submodule is-active <name>",
    "test-tool submodule resolve-relative-url <up_path> <remoteurl> <url>",
];

/// An action `submodule` does not know.
pub fn unknown_subcommand(name: &str) -> String {
    format!("fatal: unknown subcommand '{name}'")
}

// ----- pkt-line -----------------------------------------------------------

/// `pkt-line` without an action.
pub const TOO_FEW_ARGUMENTS: &str = "too few arguments";
/// `pkt-line pack`: a line longer than a packet can hold.
pub const IMPOSSIBLY_LONG_LINE: &str = "protocol error: impossibly long line";
/// `pkt-line pack-raw-stdin`: input longer than a packet can hold.
pub const PACKET_TOO_LONG: &str = "packet write failed - data exceeds max packet size";
/// A packet without a band byte.
pub const MISSING_SIDEBAND: &str = "protocol error: missing sideband designator";
/// The input ended inside a side-band stream.
pub const SIDEBAND_DISCONNECT: &str = "unexpected disconnect while reading sideband packet";
/// `pkt-line unpack-sideband` usage.
pub const UNPACK_SIDEBAND_USAGE: &str = "usage: test_tool unpack_sideband [options...]

    --[no-]reader-use-sideband
                          set use_sideband bit for packet reader (Default: off)
    --[no-]chomp-newline  chomp newline in packet (Default: on)

";

/// An unknown `pkt-line` action.
pub fn invalid_argument(arg: &str) -> String {
    format!("invalid argument '{arg}'")
}

/// A packet length that is not hexadecimal.
pub fn bad_line_length_character(raw: &str) -> String {
    format!("protocol error: bad line length character: {raw}")
}

/// A packet length below 4 that is no special packet.
pub fn bad_line_length(len: usize) -> String {
    format!("protocol error: bad line length {len}")
}

/// An unknown option of `pkt-line unpack-sideband`.
pub fn unknown_option(name: &str) -> String {
    format!("error: unknown option `{name}'")
}

/// A band other than 1, 2 or 3.
pub fn bad_band(band: u8) -> String {
    format!("protocol error: bad band #{band}")
}

/// A channel 3 message read by the packet reader.
pub fn remote_error(msg: &str) -> String {
    format!("remote error: {msg}")
}

/// Problems the packet reader reports.
pub fn reader_prefixed(msg: &str) -> String {
    format!("{}{msg}", READER_PREFIX)
}

/// Prefix of the packet reader's own messages.
const READER_PREFIX: &str = concat!("gi", "t: ");

/// Problems the side-band receiver reports.
pub fn sideband_prefixed(msg: &str) -> String {
    format!("sideband: {msg}")
}

/// `progress` with arguments.
pub const PROGRESS_USAGE: &str = "usage: test-tool progress <stdin";

/// `progress`: a line that is not a command.
pub fn progress_invalid_input(line: &str) -> String {
    format!("fatal: invalid input: '{line}'")
}

// ----- trace2 -------------------------------------------------------------

/// `trace2` without a known verb: the usage, one line per verb (the
/// trailing spaces of the `bug` verbs are the reference's).
pub const TRACE2_USAGE: &str = "usage:
\ttest-tool trace2 001return <exit_code>
\ttest-tool trace2 002exit <exit_code>
\ttest-tool trace2 003error <error_message>+
\ttest-tool trace2 004child [<child_command_line>]
\ttest-tool trace2 005exec <git_command_args>
\ttest-tool trace2 006data [<category> <key> <value>]+
\ttest-tool trace2 007bug\x20
\ttest-tool trace2 008bug\x20
\ttest-tool trace2 009bug_BUG\x20
\ttest-tool trace2 010bug_BUG\x20
\ttest-tool trace2 100timer <count> <ms_delay>
\ttest-tool trace2 101timer <count> <ms_delay> <threads>
\ttest-tool trace2 200counter <v1> [<v2> [<v3> [...]]]
\ttest-tool trace2 201counter <v1> <v2> <threads>
\ttest-tool trace2 300redact_start <argv...>
\ttest-tool trace2 301redact_child_start <argv...>
\ttest-tool trace2 302redact_exec <exe> <argv...>
\ttest-tool trace2 303redact_def_param <key> <value>
\ttest-tool trace2 400ancestry <target> <output_file> [<child_command_line>]
";

/// The argument lists the verbs complain about (`fatal: expect <...>`).
pub const TRACE2_EXPECT_EXIT_CODE: &str = "expect <exit_code>";
pub const TRACE2_EXPECT_ERROR: &str = "expect <error_message>";
pub const TRACE2_EXPECT_DATA: &str = "expect <cat0> <k0> <v0> [<cat1> <k1> <v1> [...]]";
pub const TRACE2_EXPECT_TIMER: &str = "expect <count> <ms_delay>";
pub const TRACE2_EXPECT_TH_TIMER: &str = "expect <count> <ms_delay> <threads>";
pub const TRACE2_EXPECT_COUNTER: &str = "expect <v1> [<v2> [...]]";
pub const TRACE2_EXPECT_TH_COUNTER: &str = "expect <v1> <v2> <threads>";
pub const TRACE2_EXPECT_ARGV: &str = "expect <argv...>";
pub const TRACE2_EXPECT_EXEC: &str = "expect <exe> <argv...>";
pub const TRACE2_EXPECT_PARAM: &str = "expect <key> <value>";
pub const TRACE2_EXPECT_ANCESTRY: &str = "expect <target> <output_file> <child_command_line>";

/// `200counter` with a value that is not a number (and its format).
pub fn trace2_invalid_value(value: &str) -> String {
    format!("invalid value[{value}] -- {TRACE2_EXPECT_COUNTER}")
}
pub const TRACE2_INVALID_VALUE_FMT: &str = "invalid value[%s] -- %s";

/// `400ancestry` with an unknown target.
pub fn trace2_invalid_target(target: &str) -> String {
    format!("invalid target '{target}', expected: normal, perf, event")
}
pub const TRACE2_INVALID_TARGET_FMT: &str = "invalid target '%s', expected: normal, perf, event";

/// A child process that could not be started; `reason` is the system's
/// error text. The trace2 format string has the reason filled in.
pub fn trace2_cannot_run(cmd: &str, reason: &str) -> (String, String) {
    (
        format!("cannot run {cmd}: {reason}"),
        format!("cannot run %s: {reason}"),
    )
}

/// The `bug()` / `BUG()` messages of the `bug` verbs.
pub const TRACE2_BUG_007: &str = "the bug message";
pub const TRACE2_BUG_A: &str = "a bug message";
pub const TRACE2_BUG_ANOTHER: &str = "another bug message";
pub const TRACE2_BUG_008_LAST: &str =
    "an explicit BUG_if_bug() following bug() call(s) is nice, but not required";
/// Format of the `010bug_BUG` messages (`a bug message`, `a BUG message`).
pub const TRACE2_BUG_010_FMT: &str = "a %s message";
/// At exit after `bug()` without `BUG_if_bug()`.
pub const TRACE2_BUG_UNCHECKED: &str =
    "on exit(): had bug() call(s) in this process without explicit BUG_if_bug()";
