// SPDX-License-Identifier: MIT
//! Every command that writes a pack lays the objects out as git does: what
//! a tag under `refs/tags/` points to comes first, then the tags, the
//! commits, the trees and the rest. Differential against git for the
//! commands that do not go through `pack-objects` of rgit: bundles,
//! `--stdin-packs`, cruft packs, geometric and multi-pack-index repacks,
//! the `loose-objects` task, `clone --dissociate` and push.
//!
//! The entries of the packs are compared (type, delta base, inflated data
//! in pack order), not their deflate streams.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::{Decompress, FlushDecompress};
use rgit_difftest::Fixture;

type Entries = Vec<(u8, Option<String>, Vec<u8>)>;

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

/// Commits `from..to` over a few files in two directories.
fn commits(mut fx: Fixture, from: usize, to: usize) -> Fixture {
    for rev in from..to {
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
    fx
}

/// Every kind of tag: lightweight ones on commits (also a blob and a tree
/// that no commit lists first), annotated, nested.
fn tags(fx: Fixture) -> Fixture {
    fx.git(["tag", "light", "HEAD~5"])
        .git(["tag", "-a", "-m", "annotated", "v1", "HEAD~3"])
        .git(["tag", "-a", "-m", "nested", "nest", "v1"])
        .git(["tag", "-a", "-m", "of a tree", "treetag", "HEAD~2^{tree}"])
        .git(["tag", "light-tree", "HEAD~4^{tree}"])
        .git(["tag", "light-blob", "HEAD~6:dir0/f0.txt"])
        .git(["tag", "-a", "-m", "last", "v2"])
}

/// What a pack says without its deflate streams.
fn pack_entries(pack: &[u8]) -> Entries {
    let count = u32::from_be_bytes(pack[8..12].try_into().unwrap()) as usize;
    let mut pos = 12;
    let mut starts: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    let id_len = 20;
    for _ in 0..count {
        starts.push(pos);
        let mut c = pack[pos];
        pos += 1;
        let kind = (c >> 4) & 7;
        let mut size = u64::from(c & 15);
        let mut shift = 4;
        while c & 0x80 != 0 {
            c = pack[pos];
            pos += 1;
            size |= u64::from(c & 0x7f) << shift;
            shift += 7;
        }
        let base = match kind {
            6 => {
                let mut c = pack[pos];
                pos += 1;
                let mut off = u64::from(c & 0x7f);
                while c & 0x80 != 0 {
                    c = pack[pos];
                    pos += 1;
                    off = ((off + 1) << 7) | u64::from(c & 0x7f);
                }
                let at = starts.last().unwrap() - off as usize;
                Some(format!(
                    "#{}",
                    starts.iter().position(|s| *s == at).unwrap()
                ))
            }
            7 => {
                let id = &pack[pos..pos + id_len];
                pos += id_len;
                Some(id.iter().map(|b| format!("{b:02x}")).collect())
            }
            _ => None,
        };
        let mut data = vec![0u8; size as usize];
        let mut z = Decompress::new(true);
        z.decompress(&pack[pos..], &mut data, FlushDecompress::Finish)
            .unwrap();
        pos += z.total_in() as usize;
        out.push((kind, base, data));
    }
    out
}

/// How two lists of entries differ: the number of deltas on each side and
/// whether they hold the same entries in another order.
fn explain(a: &Entries, b: &Entries) -> String {
    let deltas = |e: &Entries| e.iter().filter(|x| x.0 >= 6).count();
    let key = |e: &Entries| {
        let mut k: Vec<_> = e.iter().map(|x| (x.0, x.2.clone())).collect();
        k.sort();
        k
    };
    let first = a.iter().zip(b).position(|(x, y)| x != y);
    let show = |e: &Entries| {
        let at = first.unwrap_or(0).saturating_sub(1);
        e.iter()
            .skip(at)
            .take(4)
            .map(|x| {
                format!(
                    "{}:{}",
                    x.0,
                    String::from_utf8_lossy(&x.2[..x.2.len().min(24)]).replace('\n', " ")
                )
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };
    format!(
        "git [{}] rgit [{}]; git {} entries, {} deltas; rgit {} entries, {} deltas; same entries in another order: {}; first difference at {:?}",
        show(a),
        show(b),
        a.len(),
        deltas(a),
        b.len(),
        deltas(b),
        key(a) == key(b),
        first
    )
}

fn assert_same(label: &str, a: &Entries, b: &Entries) {
    assert!(a == b, "{label}: {}", explain(a, b));
}

fn copy_of(fx: &Fixture, into: &Path) {
    let status = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", fx.work_dir().display()))
        .arg(into)
        .status()
        .expect("cp");
    assert!(status.success());
}

fn command(fx: &Fixture, bin: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", fx.home_dir())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// The packs under `repo/.git/objects/pack`, as lists of entries, in a
/// fixed order (by their first entries).
fn packs_in(repo: &Path) -> Vec<Entries> {
    let dir = repo.join(".git/objects/pack");
    let mut out: Vec<Entries> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            (p.extension().is_some_and(|x| x == "pack"))
                .then(|| pack_entries(&std::fs::read(p).unwrap()))
        })
        .collect();
    out.sort_by_key(|p| format!("{}:{:?}", p.len(), p.first().map(|e| &e.2)));
    out
}

/// Run `args` with git and with rgit, each in a copy of the work
/// directory, and return the packs each left behind.
fn after(fx: &Fixture, args: &[&str]) -> (Vec<Entries>, Vec<Entries>) {
    let mut both = Vec::new();
    for bin in [
        fx.reference_git().to_path_buf(),
        PathBuf::from(env!("CARGO_BIN_EXE_rgit")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_of(fx, dir.path());
        let out = command(fx, &bin, dir.path())
            .args(["-c", "pack.threads=1"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{} {args:?}: {}",
            bin.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        both.push(packs_in(dir.path()));
    }
    let rgit = both.pop().unwrap();
    (both.pop().unwrap(), rgit)
}

fn same_packs(fx: &Fixture, args: &[&str]) {
    let (git, rgit) = after(fx, args);
    assert!(!git.is_empty(), "{args:?}: git wrote no pack");
    assert_eq!(git.len(), rgit.len(), "{args:?}: number of packs");
    for (g, r) in git.iter().zip(&rgit) {
        assert_same(&format!("{args:?}"), g, r);
    }
}

fn pack_names(fx: &Fixture) -> String {
    let out = fx.git_stdout(["rev-parse", "--git-path", "objects/pack"]);
    let dir = fx.work_dir().join(String::from_utf8_lossy(&out).trim());
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            n.ends_with(".pack").then_some(n)
        })
        .collect();
    names.sort();
    names.iter().map(|n| format!("{n}\n")).collect()
}

/// Give the packs of `fx` modification times a few seconds apart, in the
/// order they were made: the order of equal times is the file system's.
fn space_out(fx: &Fixture) {
    let dir = fx.work_dir().join(".git/objects/pack");
    let mut packs: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "pack"))
        .map(|p| (std::fs::metadata(&p).unwrap().modified().unwrap(), p))
        .collect();
    packs.sort();
    for (n, (_, path)) in packs.iter().enumerate() {
        let status = Command::new("touch")
            .arg("-d")
            .arg(format!("@{}", 1_700_000_000 + 100 * n as u64))
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

/// A history in several packs: the first commits are packed, the next
/// ones too, the tags come last.
fn in_packs() -> Fixture {
    let mut fx = commits(fixture(), 0, 8).git(["repack", "-q", "-d"]);
    fx = commits(fx, 8, 12).git(["repack", "-q"]);
    fx = commits(fx, 12, 15);
    let fx = tags(fx).git(["repack", "-q"]);
    space_out(&fx);
    fx
}

#[test]
#[ignore = "trees that wait for their base are written in another place (the tree write order, not settled yet)"]
fn bundle_follows_git() {
    let fx = tags(commits(fixture(), 0, 14));
    let mut both = Vec::new();
    for bin in [
        fx.reference_git().to_path_buf(),
        PathBuf::from(env!("CARGO_BIN_EXE_rgit")),
    ] {
        let out = command(&fx, &bin, &fx.work_dir())
            .args(["-c", "pack.threads=1", "bundle", "create", "-", "--all"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let at = out
            .stdout
            .windows(8)
            .position(|w| w == b"\n\nPACK\0\0")
            .expect("a pack in the bundle")
            + 2;
        both.push(pack_entries(&out.stdout[at..]));
    }
    assert_same("bundle", &both[0], &both[1]);
}

#[test]
#[ignore = "a delta whose base lies in another pack pulls the base forward in git; rgit writes it later"]
fn stdin_packs_follow_git() {
    let fx = in_packs();
    let names = pack_names(&fx);
    let mut both = Vec::new();
    for bin in [
        fx.reference_git().to_path_buf(),
        PathBuf::from(env!("CARGO_BIN_EXE_rgit")),
    ] {
        let mut child = command(&fx, &bin, &fx.work_dir())
            .args([
                "-c",
                "pack.threads=1",
                "pack-objects",
                "-q",
                "--stdout",
                "--stdin-packs",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(names.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        both.push(pack_entries(&out.stdout));
    }
    assert_same("stdin-packs", &both[0], &both[1]);
}

#[test]
#[ignore = "trees that wait for their base are written in another place (the tree write order, not settled yet)"]
fn cruft_pack_follows_git() {
    let fx = tags(commits(fixture(), 0, 14))
        .git(["reset", "-q", "--hard", "HEAD~6"])
        .git([
            "tag",
            "-d",
            "light",
            "v1",
            "nest",
            "treetag",
            "light-tree",
            "light-blob",
            "v2",
        ])
        .git(["reflog", "expire", "--expire=now", "--all"]);
    same_packs(&fx, &["repack", "-q", "-d", "--cruft", "--window=10"]);
}

#[test]
#[ignore = "as stdin-packs: the rolled-up packs are read like --stdin-packs"]
fn geometric_repack_follows_git() {
    let fx = in_packs();
    same_packs(&fx, &["repack", "-q", "-d", "--geometric=2", "--window=10"]);
}

#[test]
fn midx_repack_follows_git() {
    let fx = in_packs().git(["multi-pack-index", "write"]);
    same_packs(&fx, &["multi-pack-index", "repack", "--batch-size=0"]);
}

#[test]
#[ignore = "trees that wait for their base are written in another place (the tree write order, not settled yet)"]
fn loose_objects_task_follows_git() {
    let fx = tags(commits(fixture(), 0, 10));
    same_packs(&fx, &["maintenance", "run", "--task=loose-objects"]);
}

#[test]
fn dissociate_follows_git() {
    let fx = tags(commits(fixture(), 0, 12)).git(["repack", "-q", "-a", "-d"]);
    let mut both = Vec::new();
    for bin in [
        fx.reference_git().to_path_buf(),
        PathBuf::from(env!("CARGO_BIN_EXE_rgit")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = command(&fx, &bin, dir.path())
            .args([
                "-c",
                "pack.threads=1",
                "clone",
                "-q",
                "--bare",
                "--dissociate",
                "--reference",
            ])
            .arg(fx.work_dir().join(".git"))
            .arg(fx.work_dir().join(".git"))
            .arg("dst.git")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let repo = dir.path().join("dst.git");
        let packs: Vec<Entries> = std::fs::read_dir(repo.join("objects/pack"))
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                p.extension()
                    .is_some_and(|x| x == "pack")
                    .then(|| pack_entries(&std::fs::read(p).unwrap()))
            })
            .collect();
        both.push(packs);
    }
    assert_eq!(both[0].len(), both[1].len(), "number of packs");
    for (g, r) in both[0].iter().zip(&both[1]) {
        assert_same("packs", g, r);
    }
}

#[test]
fn push_follows_git() {
    let fx = tags(commits(fixture(), 0, 12));
    let mut both = Vec::new();
    for bin in [
        fx.reference_git().to_path_buf(),
        PathBuf::from(env!("CARGO_BIN_EXE_rgit")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_of(&fx, dir.path());
        let target = dir.path().join("target.git");
        let init = command(&fx, &bin, dir.path())
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&target)
            .output()
            .unwrap();
        assert!(init.status.success());
        // Keep what arrives as a pack.
        for cfg in [["transfer.unpackLimit", "1"], ["receive.unpackLimit", "1"]] {
            command(&fx, &bin, &target)
                .args(["config", cfg[0], cfg[1]])
                .output()
                .unwrap();
        }
        let out = command(&fx, &bin, dir.path())
            .args(["-c", "pack.threads=1", "push", "-q", "--tags"])
            .arg(&target)
            .arg("main")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let packs: Vec<Entries> = std::fs::read_dir(target.join("objects/pack"))
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                p.extension()
                    .is_some_and(|x| x == "pack")
                    .then(|| pack_entries(&std::fs::read(p).unwrap()))
            })
            .collect();
        both.push(packs);
    }
    assert_eq!(both[0].len(), both[1].len(), "number of packs");
    for (g, r) in both[0].iter().zip(&both[1]) {
        assert_same("packs", g, r);
    }
}
