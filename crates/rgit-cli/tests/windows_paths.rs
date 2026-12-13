// SPDX-License-Identifier: MIT
//! Differential tests of path forms Windows has (#681): drive letters,
//! network paths, `\\?\` prefixes, backslash separators in clone sources.
//! The expected text is what Git for Windows prints; the file only exists
//! on Windows.
#![cfg(windows)]

use rgit_difftest::{Check, Fixture};

const OUTPUT_AND_TREE: [Check; 4] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Worktree,
];

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("a", "a\n")
        .write("sub/f", "f\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
}

#[test]
fn clone_of_a_missing_drive_path_is_a_transport_error() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for source in [
        r"C:\rgit-681-no-such-dir\x",
        "C:/rgit-681-no-such-dir/x",
        "C:rgit-681-no-such-dir",
        "Z:",
        "no-such-dir",
        r".\no-such-dir",
    ] {
        fx.compare(["clone", "-q", source, "dest"])
            .checks(OUTPUT_AND_TREE)
            .run();
    }
}

#[test]
fn clone_names_the_directory_after_the_last_backslash_component() {
    let mut fx = fixture().git(["init", "-q", "src/repo"]).git([
        "-C",
        "src/repo",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    if fx.is_skipped() {
        return;
    }
    for source in [r"src\repo", r"src\repo\.git", r".\src\repo\"] {
        fx.compare(["clone", "-q", source])
            .checks(OUTPUT_AND_TREE)
            .run();
        fx = fx.remove_if_present("repo");
    }
}

#[test]
fn git_path_appends_what_it_is_given() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [
        r"C:\x",
        "C:/x",
        r"C:x",
        r"\x",
        r"info\exclude",
        "info/exclude",
    ] {
        fx.compare(["rev-parse", "--git-path", path])
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn network_and_device_pathspecs_are_outside_the_repository() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [
        // A share nobody can reach, and the administrative share of this
        // machine (which may or may not be open: git decides).
        r"\\localhost\C$",
        r"\\localhost\C$\x",
        r"\\localhost\C$\x\y",
        r"\\localhost\NoSuchShare$\x",
        r"\\?\UNC\localhost\C$\x",
        r"\\?\UNC\rgit-no-such-host",
        r"\\rgit-no-such-host\NoSuchShare$",
        r"\\rgit-no-such-host\NoSuchShare$\x",
        r"\\rgit-no-such-host\NoSuchShare$\x\y",
        "//rgit-no-such-host/NoSuchShare$/x/y/foo",
        r"\\?\C:",
        r"\\?\C:\x",
        r"\\?\UNC\rgit-no-such-host\NoSuchShare$\x",
        r"\\.\C:\x",
        r"\\?\",
        "D:x",
    ] {
        fx.compare(["ls-files", "-s", "--", path])
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn the_git_directory_is_never_added_in_any_case() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [".GIT/config", r".Git\config", ".git/config", ".GIT"] {
        fx.compare(["add", "-n", path])
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index])
            .run();
    }
}

/// The id of the blob `x\n`.
const BLOB_X: &str = "587be6b4c3f93f93c489c0111bba5596147a26cb";

/// Git for Windows opens a path whose bytes are not UTF-8 under the name
/// it makes of them (`E9` is U+00E9, a continuation byte `80`..`9F` its two
/// hexadecimal digits, encoded surrogates stay lone surrogates, which the
/// system reports back as U+FFFD).
#[test]
fn names_that_are_not_utf8_are_mapped_as_git_for_windows_does() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("blob", "x\n")
        .git(["hash-object", "-w", "blob"])
        .remove("blob");
    if fx.is_skipped() {
        return;
    }
    let names: [&[u8]; 9] = [
        b"a\xe9b",
        b"a\xc3b",
        b"a\xe2\x82b",
        b"a\x80b",
        b"a\x9fb",
        b"a\xff\xfeb",
        b"a\xf0\x9f\x98b",
        b"a\xed\xa0\x80b",
        b"a\xc3\xa9b",
    ];
    let mut stdin = Vec::new();
    for name in names {
        stdin.extend_from_slice(format!("100644 {BLOB_X}\t").as_bytes());
        stdin.extend_from_slice(name);
        stdin.push(b'\n');
    }
    fx.compare(["update-index", "--index-info"])
        .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index])
        .stdin(stdin)
        .run();
    fx.compare(["checkout-index", "-a", "-f"])
        .checks(OUTPUT_AND_TREE)
        .run();
    for args in [
        ["status", "--short"].as_slice(),
        ["ls-files", "-o"].as_slice(),
        ["ls-files", "-d"].as_slice(),
    ] {
        fx.compare(args.iter().copied())
            .checks(OUTPUT_AND_TREE)
            .run();
    }
}

/// Runs `bin` with `args` in `dir` the way the fixture does (no system
/// configuration, an isolated home) and returns the exit code, standard
/// output and standard error. The commands here only read: the directories
/// hold names the fixture's copy of its state cannot carry.
fn run_in(fx: &Fixture, bin: &std::path::Path, dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new(bin)
        .current_dir(dir)
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", fx.work_dir().parent().unwrap())
        .args(["-c", "core.fscache=true"])
        .args(args)
        .output()
        .expect("run");
    format!(
        "exit {:?}\n--- stdout\n{}--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Names Windows maps to other files (trailing space or dot, `aux`) and
/// the spellings of `.git` it also resolves, as Git for Windows sees them.
#[test]
fn names_windows_maps_to_other_files() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    let work = fx.work_dir();
    let verbatim = |rel: &str| {
        let plain = work.to_string_lossy().replace('/', r"\");
        let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain).to_owned();
        std::path::PathBuf::from(format!(r"\\?\{plain}\{rel}"))
    };
    for dir in ["sub ", "dot.", "d"] {
        std::fs::create_dir(verbatim(dir)).expect("mkdir");
    }
    for file in [r"sub \foo", r"dot.\bar", "aux", "con.txt", "nul", "ok"] {
        std::fs::write(verbatim(file), "x\n").expect("write");
    }
    let git = fx.reference_git().to_path_buf();
    let rgit = std::path::PathBuf::from(env!("CARGO_BIN_EXE_rgit"));
    let mut diffs = String::new();
    let top: [&[&str]; 9] = [
        &["status", "--short", "-uall"],
        &["add", "-n", "sub /foo"],
        &["add", "-n", "sub "],
        &["add", "-n", "dot./bar"],
        &["add", "-n", "dot."],
        &["add", "aux"],
        &["add", "con.txt"],
        &["add", "-n", "-A"],
        &["add", "-A"],
    ];
    for args in top {
        let want = run_in(&fx, &git, &work, args);
        let got = run_in(&fx, &rgit, &work, args);
        if got != want {
            diffs.push_str(&format!("git {args:?}\n--- git\n{want}--- rgit\n{got}\n"));
        }
    }
    let sub = work.join("d");
    let below: [&[&str]; 6] = [
        &["add", r"..\.git."],
        &["add", r"..\git~1"],
        &["add", r"..\.git"],
        &["add", r"..\.GIT\config"],
        &["add", r"..\.git...\config"],
        &["add", r"..\.git::$INDEX_ALLOCATION"],
    ];
    for args in below {
        let want = run_in(&fx, &git, &sub, args);
        let got = run_in(&fx, &rgit, &sub, args);
        if got != want {
            diffs.push_str(&format!("git {args:?}\n--- git\n{want}--- rgit\n{got}\n"));
        }
    }
    assert!(diffs.is_empty(), "{diffs}");
}

#[test]
fn paths_on_other_drives_are_resolved_before_they_are_outside() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [
        r"Z:\no\such\x",
        "Z:/no/x",
        r"z:\x",
        r"Z:\x\",
        // The drive of the system and of the work tree: the directory
        // exists, the path is outside or inside.
        r"C:\rgit-no-such-dir\x",
        r"C:\Windows\x",
    ] {
        fx.compare(["add", "-n", "--", path])
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
    }
}

#[test]
fn empty_home_is_not_replaced_by_the_windows_variables() {
    // Git for Windows derives `HOME` from `HOMEDRIVE`+`HOMEPATH` or
    // `USERPROFILE` only when it is unset; an empty one stays empty.
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let profile = std::env::temp_dir();
    let profile = profile.to_string_lossy().into_owned();
    for args in [
        &["config", "--global", "--show-origin", "-l"][..],
        &["config", "--global", "x.y"][..],
        &["-c", "x.p=~/foo", "config", "--type=path", "x.p"][..],
    ] {
        fx.compare(args)
            .env("HOME", "")
            .env("XDG_CONFIG_HOME", "")
            .env("HOMEDRIVE", "C:")
            .env("HOMEPATH", r"\Windows")
            .env("USERPROFILE", &profile)
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
    }
}
