// SPDX-License-Identifier: MIT
//! Differential tests of `core.protectNTFS` and `core.protectHFS` (#183)
//! for the commands that write index entries: paths that NTFS or HFS+ take
//! for `.git` (and symbolic links they take for `.gitmodules`) are refused
//! with git's messages, depending on the two settings.

use rgit_difftest::{Check, Fixture};

const STATE: [Check; 4] = [Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index];

/// `.git` with a zero-width non-joiner, which HFS+ ignores.
const HFS_DOT_GIT: &str = ".g\u{200c}it";

const SETTINGS: [Option<&str>; 5] = [
    None,
    Some("core.protectNTFS=false"),
    Some("core.protectNTFS=true"),
    Some("core.protectHFS=true"),
    Some("core.protectHFS=false"),
];

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "one"])
}

fn with_setting<'a>(setting: Option<&'a str>, args: &[&'a str]) -> Vec<&'a str> {
    let mut argv = Vec::new();
    if let Some(s) = setting {
        argv.extend(["-c", s]);
    }
    argv.extend_from_slice(args);
    argv
}

#[test]
fn update_index_refuses_what_git_refuses() {
    let hfs_dir = format!("{HFS_DOT_GIT}/x");
    let hfs_modules = ".g\u{200c}itmodules".to_string();
    let hfs_modules_dir = ".g\u{200c}itmodules/f".to_string();
    let paths = [
        ".git/x",
        ".GIT/x",
        "git~1/x",
        "GIT~1",
        ".git /x",
        ".git./x",
        ".git . ./x",
        ".git::$INDEX_ALLOCATION/x",
        ".git:stream",
        "a\\.git\\x",
        "a\\git~1",
        "sub/.git",
        "sub/git~1",
        "sub/GIT~1/x",
        HFS_DOT_GIT,
        &hfs_dir,
        "git~2/x",
        "git~1.",
        "git~1 /x",
        "git~1:x",
        "git~10",
        "~1",
        "con",
        "a:b",
        "trail.",
        "trail ",
        "x/../y",
        ".gitmodules ",
        ".gitattributes.",
        "gitmod~1",
        "gi7eba~1",
        ".gitx",
        "x.git",
    ];
    let links = [
        ".gitmodules",
        ".GITMODULES",
        "sub/.gitmodules",
        ".gitmodules ",
        ".gitmodules.",
        ".gitmodules::$DATA",
        "gitmod~1",
        "GITMOD~1",
        "gi7eba~1",
        "gitmod~4",
        "gitmod~5",
        "gi7eba~9",
        "gi7eba~0",
        "gitmod~1. .",
        "gitmod~1:x",
        "sub\\.gitmodules",
        // The hashed short name with a longer number.
        "gi7eb~10",
        "GI7E~100",
        "sub/~1000000",
        "gi7eb~1",
        "gi7eb~01",
        "gi7eba~10",
        // A link below a directory of that name.
        ".gitmodules/f",
        "sub/.GITMODULES/f",
        ".gitmodules:$DATA/f",
        "GI7EBA~1:x/f",
        ".gitmodules /f",
        "gi7eba~1/f",
        &hfs_modules_dir,
        &hfs_modules,
        ".gitmodulesx",
        ".gitignore",
    ];
    for setting in SETTINGS {
        let mut fx = fixture();
        if fx.is_skipped() {
            return;
        }
        let blob = String::from_utf8(fx.git_stdout(["rev-parse", ":a"])).unwrap();
        let blob = blob.trim();
        for (mode, list) in [("100644", &paths[..]), ("120000", &links[..])] {
            for path in list {
                let info = format!("{mode},{blob},{path}");
                let args = with_setting(setting, &["update-index", "--add", "--cacheinfo", &info]);
                fx.compare(args).checks(STATE).run();
            }
        }
        fx.compare(["ls-files", "-s"]).run();
    }
}

/// The names exist on disk: only where the file system can hold them.
#[cfg(target_os = "linux")]
#[test]
fn add_and_mv_refuse_what_git_refuses() {
    let cases: &[&[&str]] = &[
        &["add", "-A"],
        &["add", "git~1/x"],
        &["add", HFS_DOT_GIT],
        &["add", "d"],
        &["add", "-v", "bs\\.git\\x"],
        &["add", ".gitmodules "],
        &["add", "gitmod~1"],
        &["add", ".gitmodules"],
        &["mv", "a", "GIT~1"],
        &["mv", "a", "d/.git "],
        &["status", "--porcelain"],
    ];
    for setting in SETTINGS {
        for args in cases {
            let mut fx = fixture()
                .write("git~1/x", "x\n")
                .write(".git /y", "y\n")
                .write("d/git~1", "z\n")
                .write(HFS_DOT_GIT, "w\n")
                .write("bs\\.git\\x", "v\n")
                .symlink("a", ".gitmodules ")
                .symlink("a", "gitmod~1")
                .symlink("a", ".gitmodules");
            if fx.is_skipped() {
                return;
            }
            fx.compare(with_setting(setting, args)).checks(STATE).run();
        }
    }
}

#[test]
fn checkout_refuses_what_git_refuses() {
    // The tree is built with the protection off, then read with it on.
    for (path, setting) in [
        ("git~1/x", "core.protectNTFS=true"),
        (".git /x", "core.protectNTFS=true"),
        (HFS_DOT_GIT, "core.protectHFS=true"),
        ("fine", "core.protectNTFS=true"),
    ] {
        let fx = fixture();
        if fx.is_skipped() {
            return;
        }
        let blob = String::from_utf8(fx.git_stdout(["rev-parse", ":a"])).unwrap();
        let info = format!("100644,{},{path}", blob.trim());
        let mut fx = fx
            .git([
                "-c",
                "core.protectNTFS=false",
                "-c",
                "core.protectHFS=false",
                "update-index",
                "--add",
                "--cacheinfo",
                &info,
            ])
            .git([
                "-c",
                "core.protectNTFS=false",
                "-c",
                "core.protectHFS=false",
                "commit",
                "-q",
                "-m",
                "odd path",
            ])
            .git(["tag", "odd"])
            .git(["read-tree", "HEAD^"]);
        for args in [
            &["read-tree", "odd"][..],
            &["read-tree", "-m", "odd"],
            &["reset", "--mixed", "odd"],
        ] {
            fx.compare(with_setting(Some(setting), args))
                .checks(STATE)
                .run();
        }
    }
}

#[test]
fn checkout_reports_every_invalid_path() {
    // git names each path it refuses, then ends without "Aborting."
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let blob = String::from_utf8(fx.git_stdout(["rev-parse", ":a"])).unwrap();
    let blob = blob.trim();
    let off = [
        "-c",
        "core.protectNTFS=false",
        "-c",
        "core.protectHFS=false",
    ];
    let mut fx = fx;
    for path in ["git~1/x", "b", ".git /y", "z/.git./f"] {
        let info = format!("100644,{blob},{path}");
        let mut args = off.to_vec();
        args.extend(["update-index", "--add", "--cacheinfo", &info]);
        fx = fx.git(args);
    }
    let mut commit = off.to_vec();
    commit.extend(["commit", "-q", "-m", "odd paths"]);
    let mut fx = fx
        .git(commit)
        .git(["tag", "odd"])
        .git(["checkout", "-q", "--detach", "HEAD^"]);
    for args in [
        &["-c", "core.protectNTFS=true", "checkout", "odd"][..],
        &["-c", "core.protectNTFS=true", "switch", "--detach", "odd"],
        &[
            "-c",
            "core.protectNTFS=true",
            "read-tree",
            "-m",
            "-u",
            "odd",
        ],
    ] {
        fx.compare(args).checks(STATE).run();
    }
}

/// The fixture with a commit tagged `odd` (a child of `HEAD`) that holds `paths` as `mode` entries. The tree is written as it is
/// (`hash-object --literally`), which the index writers would refuse.
fn with_odd_commit(mode: &str, paths: &[&str]) -> Option<Fixture> {
    let fx = fixture();
    if fx.is_skipped() {
        return None;
    }
    let blob = String::from_utf8(fx.git_stdout(["rev-parse", ":a"])).unwrap();
    let raw: Vec<u8> = (0..blob.trim().len() / 2)
        .map(|i| u8::from_str_radix(&blob.trim()[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    // `a` stays, so that the commit does not delete the tracked file.
    let mut sorted: Vec<(&str, &str)> = paths.iter().map(|p| (*p, mode)).collect();
    sorted.push(("a", "100644"));
    sorted.sort_unstable();
    let mut tree = Vec::new();
    for (path, mode) in sorted {
        // Only the first component is an entry of this tree.
        let (name, below) = match path.split_once('/') {
            Some((dir, _)) => (dir, true),
            None => (path, false),
        };
        assert!(!below, "{path}: use a name without a directory");
        tree.extend_from_slice(mode.as_bytes());
        tree.push(b' ');
        tree.extend_from_slice(name.as_bytes());
        tree.push(0);
        tree.extend_from_slice(&raw);
    }
    let fx = fx.write("../odd.tree", &tree);
    let id = String::from_utf8(fx.git_stdout([
        "hash-object",
        "-w",
        "-t",
        "tree",
        "--literally",
        "../odd.tree",
    ]))
    .unwrap();
    let commit = String::from_utf8(fx.git_stdout([
        "commit-tree",
        id.trim(),
        "-p",
        "HEAD",
        "-m",
        "odd paths",
    ]))
    .unwrap();
    Some(fx.git(["tag", "odd", commit.trim()]))
}

#[test]
fn restoring_from_a_tree_skips_what_git_skips() {
    // The entry is named only when the pathspec matches it, and does not
    // count as a match.
    let paths = ["ok", ".git", "git~1", ".git ", "d\\.git"];
    let cases: &[&[&str]] = &[
        &["checkout", "odd", "--", "."],
        &["checkout", "odd", "--", "ok"],
        &["checkout", "odd", "--", "git~1"],
        &["checkout", "odd", "--", ".git"],
        &["checkout", "odd", "--", "ok", "git~1"],
        &["restore", "--source=odd", "."],
        &["restore", "--source=odd", "ok"],
        &["restore", "--source=odd", "--staged", "."],
        &["restore", "--source=odd", "--staged", "--worktree", "."],
        &["restore", "--source=odd", "--", ".git "],
        &["restore", "--source=odd", "--", "d\\.git"],
    ];
    for args in cases {
        let Some(mut fx) = with_odd_commit("100644", &paths) else {
            return;
        };
        fx.compare(with_setting(Some("core.protectNTFS=true"), args))
            .checks(STATE)
            .run();
    }
}

#[test]
fn a_symbolic_link_named_gitmodules_is_refused_when_applying() {
    let cases: &[&[&str]] = &[
        &["apply", "--index", "../odd.patch"],
        &["apply", "--cached", "../odd.patch"],
        &["apply", "../odd.patch"],
        &["am", "../odd.mbox"],
    ];
    for (path, mode) in [
        (".gitmodules", "120000"),
        ("gitmod~1", "120000"),
        (".git ", "100644"),
        (".git", "100644"),
        ("fine", "100644"),
    ] {
        for args in cases {
            let Some(fx) = with_odd_commit(mode, &[path]) else {
                return;
            };
            let patch = fx.git_stdout(["diff", "HEAD", "odd"]);
            let mbox = fx.git_stdout(["format-patch", "--stdout", "-1", "odd"]);
            let mut fx = fx
                .write("../odd.patch", patch)
                .write("../odd.mbox", mbox)
                .git(["config", "user.name", "T"])
                .git(["config", "user.email", "t@example.com"]);
            let mut compare = fx.compare(with_setting(Some("core.protectNTFS=true"), args));
            compare = compare.checks(STATE);
            compare.run();
        }
    }
}

#[test]
fn fetch_with_fsck_refuses_what_git_refuses() {
    for path in [".git", ".GIT", "git~1", ".git ", ".git.", "fine"] {
        for key in ["fetch.fsckObjects", "transfer.fsckObjects"] {
            let Some(fx) = with_odd_commit("100644", &[path]) else {
                return;
            };
            let fx = fx.git(["init", "-q", "sub"]);
            let setting = format!("{key}=true");
            let mut fx = fx;
            fx.compare(["-c", &setting, "fetch", "-q", "..", "odd"])
                .in_dir("sub")
                .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
                .run();
        }
    }
}
