// SPDX-License-Identifier: MIT
//! `pack-objects` writes the same bytes as git for the same input and
//! settings (one thread): the order the objects are written in, the bases
//! the delta search picks, and what `repack` hands it. Differential against
//! git on small generated histories.

use rgit_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .git(["config", "maintenance.auto", "false"])
}

/// Text that changes a little with each revision, so that the blobs make
/// delta chains.
fn text(file: usize, rev: usize) -> String {
    let mut s = String::new();
    for line in 0..40 {
        if (line + rev) % 7 == 0 {
            s.push_str(&format!(
                "file {file} line {line} changed in revision {rev}\n"
            ));
        } else {
            s.push_str(&format!(
                "file {file} line {line} of the common text of the file\n"
            ));
        }
    }
    s
}

/// `n` commits over a few files in two directories, then every kind of tag:
/// annotated, lightweight, nested, and one that points to a tree.
fn history(n: usize, tags: bool) -> Fixture {
    let mut fx = fixture();
    for rev in 0..n {
        for file in 0..4 {
            if (rev + file) % 3 != 2 {
                fx = fx.write(format!("dir{}/f{file}.txt", file % 2), text(file, rev));
            }
        }
        fx = fx
            .write("top.txt", text(9, rev / 2))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("revision {rev}")])
            .tick();
    }
    if tags {
        fx = fx
            .git(["tag", "-a", "-m", "annotated", "v1", "HEAD~3"])
            .git(["tag", "light", "HEAD~5"])
            .git(["tag", "-a", "-m", "nested", "nest", "v1"])
            .git(["tag", "-a", "-m", "of a tree", "treetag", "HEAD~2^{tree}"])
            .git(["tag", "-a", "-m", "last", "v2"]);
    }
    fx
}

/// Write the pack to a file: the name `pack-objects` prints is the checksum
/// of the pack, so equal output means equal bytes.
fn same_pack(fx: &mut Fixture, args: &[&str]) {
    let mut full = vec!["-c", "pack.threads=1", "pack-objects", "-q"];
    full.extend_from_slice(args);
    full.push(".git/test-pack");
    fx.compare(full)
        .checks([Check::ExitCode, Check::Stdout])
        .run();
}

#[test]
fn pack_objects_all_with_tags() {
    let mut fx = history(14, true);
    for variant in [
        &["--all", "--window=10"][..],
        &["--all", "--window=10", "--depth=3", "--delta-base-offset"],
        &["--all", "--window=250", "--depth=50", "--no-reuse-delta"],
        &["--all", "--window=2"],
        &["--all", "--window=0"],
        &["--all", "--window=10", "-f", "--delta-base-offset"],
    ] {
        same_pack(&mut fx, variant);
    }
}

#[test]
fn pack_objects_all_without_tags() {
    let mut fx = history(14, false);
    for variant in [
        &["--all", "--window=10"][..],
        &["--all", "--window=5", "--depth=2", "--no-reuse-delta"],
        &["--all", "--window=10", "--reflog", "--indexed-objects"],
    ] {
        same_pack(&mut fx, variant);
    }
}

/// The objects the index holds (changed and not committed) are listed after
/// the commits, and named by the first path a tree has them under.
#[test]
fn pack_objects_indexed_objects() {
    let mut fx = history(10, true)
        .write("dir0/f0.txt", text(0, 99))
        .write("new.txt", text(5, 3))
        .git(["add", "-A"]);
    for variant in [
        &["--all", "--indexed-objects", "--window=10"][..],
        &[
            "--all",
            "--reflog",
            "--indexed-objects",
            "--window=10",
            "--no-reuse-delta",
        ],
    ] {
        same_pack(&mut fx, variant);
    }
}

/// A range of revisions on the standard input.
#[test]
fn pack_objects_revs() {
    let mut fx = history(14, true);
    fx.compare([
        "-c",
        "pack.threads=1",
        "pack-objects",
        "-q",
        "--revs",
        "--window=10",
        ".git/test-pack",
    ])
    .stdin("HEAD\n^HEAD~6\n")
    .checks([Check::ExitCode, Check::Stdout])
    .run();
}

/// `repack -a -d -f` reads `pack.window` and `--window` (one thread) and
/// ends with the same size of pack as git.
#[test]
fn repack_uses_the_search_settings() {
    for args in [
        &["-a", "-d", "-f", "--window=10"][..],
        &[
            "-a",
            "-d",
            "-f",
            "--window=5",
            "--depth=3",
            "--window-memory=0",
        ],
    ] {
        let mut fx = history(14, true)
            .write("dir1/f1.txt", text(1, 77))
            .git(["add", "-A"]);
        let mut full = vec!["-c", "pack.threads=1", "repack", "-q"];
        full.extend_from_slice(args);
        fx.compare(full).checks([Check::ExitCode]).run();
        fx.compare(["count-objects", "-v"])
            .checks([Check::ExitCode, Check::Stdout])
            .run();
    }
}
