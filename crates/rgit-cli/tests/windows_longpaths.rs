// SPDX-License-Identifier: MIT
//! `core.longpaths` (#681): Git for Windows cannot create or open a path of
//! 260 characters or more unless the setting is on, and names the failure
//! "Filename too long". The expected text is what Git for Windows prints;
//! the file only exists on Windows.
#![cfg(windows)]

use rgit_difftest::{Check, Fixture};

const OUTPUT_AND_TREE: [Check; 4] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Worktree,
];

/// `dir/dir/...` below a directory `below` characters deep (absolute
/// path), so that the directory itself is `target` characters long.
fn chain(below: usize, target: usize) -> String {
    let mut dirs = Vec::new();
    let mut len = below;
    while len < target {
        // One component of at most 50 characters plus the separator.
        let n = (target - len - 1).min(50);
        dirs.push("d".repeat(n));
        len += n + 1;
    }
    dirs.join("/")
}

/// A repository `src` whose commit holds `rel`; the work directory also
/// has an empty `dst` of the same name length for the clones.
fn source(rel: &str) -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "src"])
        .write(format!("src/{rel}"), "x\n")
        .git(["-C", "src", "config", "core.longpaths", "true"])
        .git(["-C", "src", "add", "-A"])
        .git(["-C", "src", "commit", "-q", "-m", "one"])
}

fn work_len(fx: &Fixture) -> usize {
    fx.work_dir().as_os_str().len()
}

#[test]
fn add_of_a_path_of_260_characters_fails_without_longpaths() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    // The directory is short enough to be read, the file in it is not.
    let dir = chain(work_len(&fx) + 1, 235);
    let name = "f".repeat(40);
    fx = fx.write(format!("{dir}/{name}"), "x\n");
    // The system configuration of Git for Windows turns `core.fscache` on,
    // the tests have no system configuration; without it `add` stops with
    // `unable to stat` for such a file.
    fx.compare(["-c", "core.fscache=true", "add", "-A"])
        .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index])
        .run();
    fx.compare([
        "-c",
        "core.fscache=true",
        "-c",
        "core.longpaths=true",
        "add",
        "-A",
    ])
    .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index])
    .run();
}

#[test]
fn clone_of_a_long_file_fails_without_longpaths() {
    let probe = Fixture::new();
    if probe.is_skipped() {
        return;
    }
    let below = work_len(&probe) + "/dst/".len();
    drop(probe);
    // A directory that can be made, with a file name that cannot.
    let dir = chain(below, 235);
    let mut fx = source(&format!("{dir}/{}", "f".repeat(40)));
    for args in [
        ["clone", "-q", "src", "dst"].as_slice(),
        ["clone", "-q", "-c", "core.longpaths=true", "src", "dst"].as_slice(),
    ] {
        fx.compare(args.iter().copied())
            .checks(OUTPUT_AND_TREE)
            .run();
        fx = fx.remove_if_present("dst");
    }
}

#[test]
fn checkout_stops_at_the_directory_of_248_characters() {
    let probe = Fixture::new();
    if probe.is_skipped() {
        return;
    }
    let below = work_len(&probe) + "/dst/".len();
    drop(probe);
    // The 248th character of the absolute path is in a directory name.
    let dir = chain(below, 260);
    let mut fx = source(&format!("{dir}/f"));
    for args in [
        ["clone", "-q", "src", "dst"].as_slice(),
        ["clone", "-q", "-c", "core.longpaths=true", "src", "dst"].as_slice(),
    ] {
        fx.compare(args.iter().copied())
            .checks(OUTPUT_AND_TREE)
            .run();
        fx = fx.remove_if_present("dst");
    }
}

#[test]
fn checkout_of_a_long_path_in_an_existing_clone() {
    let probe = Fixture::new();
    if probe.is_skipped() {
        return;
    }
    let below = work_len(&probe) + "/dst/".len();
    drop(probe);
    let dir = chain(below, 235);
    let mut fx = source(&format!("{dir}/{}", "f".repeat(40)))
        .git(["clone", "-q", "-n", "src", "dst"])
        .git(["-C", "dst", "read-tree", "HEAD"]);
    for args in [
        ["-C", "dst", "checkout", "-f", "HEAD"].as_slice(),
        [
            "-C",
            "dst",
            "-c",
            "core.longpaths=true",
            "checkout",
            "-f",
            "HEAD",
        ]
        .as_slice(),
    ] {
        fx.compare(args.iter().copied())
            .checks(OUTPUT_AND_TREE)
            .run();
    }
}
<<<<<<< Updated upstream

#[test]
fn status_cannot_see_a_file_of_261_characters_without_longpaths() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .git(["config", "core.longpaths", "true"]);
    if fx.is_skipped() {
        return;
    }
    let dir = chain(work_len(&fx) + 1, 235);
    let name = "f".repeat(40);
    fx = fx
        .write(format!("{dir}/{name}"), "x\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "one"])
        .git(["config", "core.longpaths", "false"]);
    // The file counts as deleted, as the directory is read but the file
    // cannot be examined.
    for args in [
        ["-c", "core.fscache=true", "status", "--short"].as_slice(),
        ["-c", "core.fscache=true", "ls-files", "-d"].as_slice(),
    ] {
        fx.compare(args.iter().copied())
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
    }
}
=======
>>>>>>> Stashed changes
