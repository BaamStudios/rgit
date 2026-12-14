// SPDX-License-Identifier: MIT
//! Differential tests of partial clones (#24): object filters in
//! `rev-list`, missing and promisor objects, `clone`/`fetch --filter`,
//! promisor packs and fetching missing objects on demand.
//!
//! The server side (`upload-pack` and the `pack-objects` it runs) is the
//! reference git on both sides: `PATH` starts with its directory.

use rgit_difftest::{Check, Fixture, Normalizer};

mod common;
use common::servers::server_path;

fn commit(fx: Fixture, path: &str, text: &str) -> Fixture {
    fx.write(path, text)
        .git(["add", path])
        .git(["commit", "-q", "-m", path])
        .tick()
}

/// Two commits with files at several depths and a pattern blob for
/// `sparse:oid`.
fn repo() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    fx = commit(fx, "top", "top\n");
    fx = commit(fx, "dir1/a", "a\n");
    fx = commit(fx, "dir1/sub/b", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n");
    fx = commit(fx, "pattern", "dir1/\n");
    fx.git(["tag", "-m", "t", "tg"])
}

#[test]
fn rev_list_filters_same_as_git() {
    let mut fx = repo();
    if fx.is_skipped() {
        return;
    }
    for args in [
        &["rev-list", "--objects", "--filter=blob:none", "HEAD"][..],
        &["rev-list", "--objects", "--filter=blob:limit=10", "HEAD"],
        &["rev-list", "--objects", "--filter=blob:limit=1k", "HEAD"],
        &["rev-list", "--objects", "--filter=tree:0", "HEAD"],
        &["rev-list", "--objects", "--filter=tree:1", "HEAD"],
        &["rev-list", "--objects", "--filter=tree:2", "HEAD"],
        &["rev-list", "--objects", "--filter=tree:3", "HEAD"],
        &["rev-list", "--objects", "--filter=object:type=blob", "HEAD"],
        &["rev-list", "--objects", "--filter=object:type=tree", "HEAD"],
        &[
            "rev-list",
            "--objects",
            "--filter=object:type=commit",
            "HEAD",
        ],
        &["rev-list", "--objects", "--filter=object:type=tag", "tg"],
        &[
            "rev-list",
            "--objects",
            "--filter=object:type=blob",
            "--filter-provided-objects",
            "HEAD",
        ],
        &[
            "rev-list",
            "--objects",
            "--filter=sparse:oid=main:pattern",
            "HEAD",
        ],
        &[
            "rev-list",
            "--objects",
            "--filter=combine:tree:2+blob:none",
            "HEAD",
        ],
        &[
            "rev-list",
            "--objects",
            "--filter=tree:3",
            "--filter=blob:limit=5",
            "HEAD",
        ],
        &[
            "rev-list",
            "--objects",
            "--filter=blob:none",
            "HEAD",
            "HEAD:top",
        ],
        &[
            "rev-list",
            "--objects",
            "--filter=tree:0",
            "--filter-print-omitted",
            "HEAD~3",
        ],
        &["rev-list", "--objects", "--filter=tree:1", "HEAD^{tree}"],
        &[
            "rev-list",
            "--objects",
            "--count",
            "--filter=blob:none",
            "HEAD",
        ],
        &[
            "rev-list",
            "--objects",
            "--filter=blob:none",
            "--no-filter",
            "HEAD",
        ],
        // Errors.
        &["rev-list", "--filter=blob:none", "HEAD"],
        &["rev-list", "--objects", "--filter=blob:nope", "HEAD"],
        &["rev-list", "--objects", "--filter=tree:x", "HEAD"],
        &["rev-list", "--objects", "--filter=object:type=x", "HEAD"],
        &["rev-list", "--objects", "--filter=sparse:path=x", "HEAD"],
        &["rev-list", "--objects", "--filter=sparse:oid=nope", "HEAD"],
        &["rev-list", "--objects", "--filter=combine:", "HEAD"],
        &[
            "rev-list",
            "--objects",
            "--filter=combine:tree:2+blob~x",
            "HEAD",
        ],
        &["rev-list", "--objects", "--missing-only", "HEAD"],
        &[
            "rev-list",
            "--objects",
            "--missing=print",
            "--exclude-promisor-objects",
            "HEAD",
        ],
    ] {
        fx.compare(args).checks(Check::OUTPUT).run();
    }
}

#[test]
fn rev_list_missing_objects_same_as_git() {
    let fx = repo();
    if fx.is_skipped() {
        return;
    }
    let tree = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:dir1/sub"])).unwrap();
    let tree = tree.trim();
    let path = format!(".git/objects/{}/{}", &tree[..2], &tree[2..]);
    let mut fx = fx.remove(path);
    for args in [
        &["rev-list", "--objects", "HEAD"][..],
        &["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        &["rev-list", "--objects", "--missing=print", "HEAD"],
        &["rev-list", "--objects", "--missing=print-info", "HEAD"],
        &[
            "rev-list",
            "--objects",
            "--missing=print",
            "--missing-only",
            "HEAD",
        ],
        &["rev-list", "--objects", "--missing=allow-promisor", "HEAD"],
        &["rev-list", "--objects", "--missing=print", tree],
        // `--missing-only` lists, it does not count (#743).
        &[
            "rev-list",
            "--objects",
            "--missing=print",
            "--missing-only",
            "--count",
            "HEAD",
        ],
        &[
            "rev-list",
            "--objects",
            "--missing=print",
            "--missing-only",
            "--disk-usage",
            "HEAD",
        ],
        &["rev-list", "-z", "--objects", "--missing=print", "HEAD"],
        &[
            "rev-list",
            "-z",
            "--objects",
            "--no-object-names",
            "--missing=print-info",
            "HEAD",
        ],
        &[
            "rev-list",
            "-z",
            "--objects",
            "--missing=print-info",
            "--missing-only",
            "HEAD",
        ],
    ] {
        fx.compare(args).checks(Check::OUTPUT).run();
    }
}

/// A server allowing filters, its partial clone, then the files read on
/// demand.
#[test]
fn partial_clone_same_as_git() {
    let mut fx = repo().git(["config", "uploadpack.allowfilter", "1"]).git([
        "config",
        "uploadpack.allowanysha1inwant",
        "1",
    ]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().display());
    let path = server_path(&fx);
    // The pack names depend on the pack contents only.
    fx.compare([
        "clone",
        "-q",
        "--no-checkout",
        "--filter=blob:none",
        &url,
        "pc",
    ])
    .repo("pc")
    .env("PATH", &path)
    .skip(Check::Worktree)
    .run();
    for args in [
        // (The order of `?` lines follows git's hash table.)
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--missing=allow-any",
            "HEAD",
        ][..],
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--missing=print",
            "HEAD~3",
        ],
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--exclude-promisor-objects",
            "HEAD",
        ],
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--missing=allow-promisor",
            "HEAD",
        ],
        &["-C", "pc", "fsck"],
    ] {
        fx.compare(args).checks(Check::OUTPUT).run();
    }
    // Reading a missing blob fetches it.
    fx.compare(["-C", "pc", "cat-file", "-p", "HEAD:dir1/a"])
        .env("PATH", &path)
        .checks(Check::OUTPUT)
        .run();
    fx.compare(["--no-lazy-fetch", "-C", "pc", "cat-file", "-e", "HEAD:top"])
        .checks(Check::OUTPUT)
        .run();
    // The checkout fetches what it needs.
    fx.compare(["-C", "pc", "checkout", "-q", "main"])
        .env("PATH", &path)
        .repo("pc")
        .normalize_state(Normalizer::pack_names())
        .checks([
            Check::Stdout,
            Check::Stderr,
            Check::ExitCode,
            Check::Worktree,
        ])
        .run();
}

/// `fetch --filter` makes a remote a promisor remote.
#[test]
fn fetch_filter_registers_promisor_same_as_git() {
    let fx = repo()
        .git(["config", "uploadpack.allowfilter", "1"])
        .git(["init", "-q", "other"]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().display());
    let path = server_path(&fx);
    let mut fx = fx.git(["-C", "other", "remote", "add", "o", &url]);
    fx.compare(["-C", "other", "fetch", "-q", "--filter=blob:limit=1k", "o"])
        .env("PATH", &path)
        .repo("other")
        .checks([
            Check::Stdout,
            Check::Stderr,
            Check::ExitCode,
            Check::GitFiles,
        ])
        .run();
    fx.compare(["-C", "other", "fetch", "--filter=bogus", "o"])
        .env("PATH", &path)
        .checks(Check::OUTPUT)
        .run();
}

/// After a partial clone (#743): `rev-list --exclude-promisor-objects`
/// stops at the objects of promisor packs only, `pack-objects
/// --stdin-packs` refuses a promisor pack with
/// `--exclude-promisor-objects`, and a fetch without a filter stores its
/// objects like any other fetch.
#[test]
fn promisor_packs_after_partial_clone_same_as_git() {
    let fx = repo().git(["config", "uploadpack.allowfilter", "1"]).git([
        "config",
        "uploadpack.allowanysha1inwant",
        "1",
    ]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().display());
    let path = server_path(&fx);
    let mut fx = fx
        .git([
            "clone",
            "-q",
            "--no-checkout",
            "--filter=blob:none",
            &url,
            "pc",
        ])
        .git(["-C", "pc", "config", "maintenance.auto", "false"]);
    // A blob outside the promisor pack that a promisor tree names.
    let blob = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:top"])).unwrap();
    let blob = blob.trim().to_owned();
    fx = fx
        .write("pc/top-copy", "top\n")
        .git(["-C", "pc", "hash-object", "-w", "top-copy"]);
    for args in [
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--exclude-promisor-objects",
            &blob,
        ][..],
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--exclude-promisor-objects",
            "HEAD^{tree}",
        ],
        &[
            "-C",
            "pc",
            "rev-list",
            "--objects",
            "--exclude-promisor-objects",
            "--all",
        ],
    ] {
        fx.compare(args).checks(Check::OUTPUT).run();
    }
    let pack_dir = fx.work_dir().join("pc/.git/objects/pack");
    let promisor = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(".promisor"))
        .expect("a promisor pack");
    let pack = promisor.replace(".promisor", ".pack");
    fx.compare([
        "-C",
        "pc",
        "pack-objects",
        "--stdin-packs",
        "--exclude-promisor-objects",
        "--stdout",
    ])
    .stdin(format!("{pack}\n"))
    .checks(Check::OUTPUT)
    .run();
    // New history on the server, fetched without a filter.
    fx = commit(fx, "later", "later\n");
    fx.compare(["-C", "pc", "fetch", "-q", "--no-filter", "origin"])
        .env("PATH", &path)
        .repo("pc")
        .normalize_state(Normalizer::pack_names())
        .skip(Check::Worktree)
        .run();
}

/// `grep <rev>` in a partial clone fetches the blobs its pathspec selects
/// in one batch, not one by one: the same `promisor/fetch_count` trace2
/// data and output as git.
#[test]
fn grep_prefetches_in_one_batch_same_as_git() {
    let fx = repo().git(["config", "uploadpack.allowfilter", "1"]).git([
        "config",
        "uploadpack.allowanysha1inwant",
        "1",
    ]);
    if fx.is_skipped() {
        return;
    }
    let path = server_path(&fx);
    let run = |program: &std::path::Path, dir: &str| -> Vec<String> {
        let work = fx.work_dir();
        let cmd = |program: &std::path::Path| {
            let mut c = std::process::Command::new(program);
            c.current_dir(&work)
                .env("PATH", &path)
                .env("HOME", fx.home_dir())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("XDG_CONFIG_HOME", fx.home_dir().join(".config"));
            c
        };
        let url = format!("file://{}", work.display());
        let clone = cmd(fx.reference_git())
            .args([
                "clone",
                "-q",
                "--no-checkout",
                "--filter=blob:none",
                &url,
                dir,
            ])
            .status()
            .unwrap();
        assert!(clone.success());
        let mut seen = Vec::new();
        for (n, args) in [&["b", "HEAD", "--", "dir1"][..], &["t", "HEAD"]]
            .iter()
            .enumerate()
        {
            let file = work.join(format!("{dir}.{n}.trace"));
            let out = cmd(program)
                .args(["-C", dir, "grep", "-c"])
                .args(*args)
                .env("GIT_TRACE2_EVENT", &file)
                .output()
                .unwrap();
            seen.push(format!(
                "{:?} {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout)
            ));
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            seen.extend(
                text.lines()
                    .filter(|l| l.contains("\"key\":\"fetch_count\""))
                    .filter_map(|l| l.split("\"value\":\"").nth(1)?.split('"').next())
                    .map(|v| format!("fetch_count={v}")),
            );
        }
        seen
    };
    let git = run(fx.reference_git(), "with-git");
    let ours = run(
        std::path::Path::new(env!("CARGO_BIN_EXE_rgit")),
        "with-rgit",
    );
    assert_eq!(git, ours);
}

/// `upload-pack` dies on `uploadpackfilter.*` values it cannot parse.
#[test]
fn upload_pack_filter_config_same_as_git() {
    let mut fx = repo();
    if fx.is_skipped() {
        return;
    }
    for config in [
        "uploadpackfilter.tree.maxdepth",
        "uploadpackfilter.tree.maxdepth=x",
        "uploadpackfilter.tree.maxdepth=-1",
        "uploadpackfilter.tree.maxdepth=5k",
        "uploadpackfilter.allow=maybe",
        "uploadpackfilter.blob:none.allow=maybe",
        "uploadpackfilter.blob:none.allow",
        "uploadpackfilter.Tree.maxDepth",
    ] {
        // (The advertisement names the agent: compare the errors.)
        fx.compare(["-c", config, "upload-pack", "."])
            .stdin("0000")
            .checks([Check::Stderr, Check::ExitCode])
            .run();
    }
}

/// An `--upload-pack` that runs the real one and replaces the pack of the
/// first fetch response (protocol v2) with one built from `$MODE`
/// (`blob-tag`: the commit only; `tag`: a tag and the commit without the
/// blob the tag points to; `thin`: HEAD as a thin pack against `HEAD^`).
/// What the replacement leaves out is what the client must cope with.
const PACK_REPLACER: &str = r#"#!/usr/bin/perl
use strict; use warnings; use IPC::Open2;
my ($dir) = @ARGV;
my $marker = "$ENV{PWD}/replaced-once";
my %cmd = (
  'blob-tag' => 'git rev-parse HEAD | git pack-objects --stdout',
  'tag' => '{ git rev-parse HEAD; git rev-parse myblob; echo --not; git rev-parse "HEAD^{tree}"; git rev-parse "myblob^{blob}"; } | git pack-objects --thin --stdout',
  'parent' => 'printf "HEAD\\n^HEAD^\\n" | git pack-objects --stdout --revs',
  'thin' => '{ git rev-parse HEAD; echo --not; git rev-parse HEAD^; } | git pack-objects --thin --stdout',
);
my $active = !-e $marker;
my $rep = '';
if ($active) {
  open(my $fh, '-|', 'sh', '-c', "cd '$dir' && $cmd{$ENV{MODE}}") or die;
  binmode $fh; local $/; $rep = <$fh>; close $fh;
}
my $pid = open2(my $out, my $in, 'git', 'upload-pack', $dir);
binmode $out; binmode $in; binmode STDOUT; binmode STDIN;
if (!fork) {
  my $buf;
  while (my $n = sysread(STDIN, $buf, 65536)) { syswrite($in, $buf, $n); }
  close $in; exit 0;
}
close $in;
sub readn { my ($n) = @_; my $b = ''; while (length($b) < $n) { my $r = read($out, my $c, $n - length($b)); last if !$r; $b .= $c; } $b }
my $done = 0;
my $v2 = ($ENV{GIT_PROTOCOL} // '') =~ /version=2/;
$| = 1;
while (1) {
  my $h = readn(4); last if length($h) < 4;
  my $n = hex($h);
  if ($n < 4) { print STDOUT $h; next; }
  my $body = readn($n - 4);
  if ($active && !$done && (($v2 && $body eq "packfile\n") || (!$v2 && $body =~ /^[\001\002]/))) {
    print STDOUT $h, $body if $v2;
    while (1) { my $h2 = readn(4); last if length($h2) < 4; my $n2 = hex($h2); last if $n2 < 4; readn($n2 - 4); }
    open(my $m, '>', $marker); close $m;
    printf STDOUT "%04x\001", length($rep) + 5;
    print STDOUT $rep, "0000";
    $done = 1;
    next;
  }
  print STDOUT $h, $body;
}
waitpid($pid, 0);
"#;

fn have_perl() -> bool {
    if cfg!(windows) {
        return false;
    }
    std::process::Command::new("perl")
        .arg("-e1")
        .status()
        .is_ok_and(|s| s.success())
}

/// The server of the three cases of `t5616` that need an HTTP server:
/// a pack that misses objects of the filtered clone.
fn replacer_fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "server"])
        .git(["-C", "server", "config", "uploadpack.allowfilter", "1"])
        .git([
            "-C",
            "server",
            "config",
            "uploadpack.allowanysha1inwant",
            "1",
        ])
        .git(["-C", "server", "config", "protocol.version", "2"])
        .write_executable("replace-pack", PACK_REPLACER)
        .write("server/foo.t", "foo\n")
        .git(["-C", "server", "add", "foo.t"])
        .git(["-C", "server", "commit", "-q", "-m", "foo"])
        .tick()
}

/// `clone --filter` refuses refs whose objects the server did not send
/// (#743, t5616 46).
#[test]
fn clone_filter_ref_to_missing_blob_same_as_git() {
    if !have_perl() {
        return;
    }
    let mut fx = replacer_fixture()
        .write("blob", "blob-contents\n")
        .git(["-C", "server", "hash-object", "-w", "../blob"])
        .git([
            "-C",
            "server",
            "update-ref",
            "refs/tags/myblob",
            "6a801ea565f9ad83777bc2b252c6785f0f43f6d6",
        ]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().join("server").display());
    let up = format!("--upload-pack={}/replace-pack", fx.work_dir().display());
    let path = server_path(&fx);
    fx.compare([
        "-c",
        "protocol.version=2",
        "clone",
        "--filter=blob:none",
        &up,
        &url,
        "repo",
    ])
    .env("PATH", &path)
    .env("MODE", "blob-tag")
    .checks([Check::Stdout, Check::Stderr, Check::ExitCode])
    .run();
}

/// A tag to a blob the server leaves out is tolerated, and the second
/// fetch of the checkout works (#743, t5616 47).
#[test]
fn clone_filter_tolerates_missing_tag_target_same_as_git() {
    if !have_perl() {
        return;
    }
    let mut fx = replacer_fixture()
        .write("blob", "blob-contents\n")
        .git(["-C", "server", "hash-object", "-w", "../blob"])
        .git([
            "-C",
            "server",
            "tag",
            "-m",
            "message",
            "-a",
            "myblob",
            "6a801ea565f9ad83777bc2b252c6785f0f43f6d6",
        ]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().join("server").display());
    let up = format!("--upload-pack={}/replace-pack", fx.work_dir().display());
    let path = server_path(&fx);
    fx.compare([
        "-c",
        "protocol.version=2",
        "clone",
        "--filter=blob:none",
        &up,
        &url,
        "repo",
    ])
    .env("PATH", &path)
    .env("MODE", "tag")
    .repo("repo")
    .normalize_state(Normalizer::pack_names())
    .checks([
        Check::Stdout,
        Check::Stderr,
        Check::ExitCode,
        Check::Worktree,
        Check::Objects,
    ])
    .run();
}

/// A thin pack with a REF_DELTA against a promisor object the client does
/// not have: only that base is fetched (#743, t5616 48).
#[test]
fn fetch_thin_pack_with_missing_promisor_base_same_as_git() {
    if !have_perl() {
        return;
    }
    let fx = replacer_fixture();
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().join("server").display());
    let up = format!(
        "remote.origin.uploadpack={}/replace-pack",
        fx.work_dir().display()
    );
    let path = server_path(&fx);
    let mut fx = fx
        .write("server/foo.txt", "this is a line\n".repeat(10))
        .write("server/have.txt", "this is another line\n".repeat(10))
        .git(["-C", "server", "add", "foo.txt", "have.txt"])
        .git(["-C", "server", "commit", "-q", "-m", "bar"])
        .tick()
        .git([
            "-c",
            "protocol.version=2",
            "clone",
            "-q",
            "--no-checkout",
            "--filter=blob:none",
            &url,
            "repo",
        ])
        .git([
            "-C",
            "repo",
            "hash-object",
            "-w",
            "--",
            "../server/have.txt",
        ])
        .write(
            "server/foo.txt",
            "this is a line\n".repeat(10) + "abcdefghijklmnopqrstuvwxyz\n",
        )
        .write(
            "server/have.txt",
            "this is another line\n".repeat(10) + "abcdefghijklmnopqrstuvwxyz\n",
        )
        .git(["-C", "server", "add", "foo.txt", "have.txt"])
        .git(["-C", "server", "commit", "-q", "-m", "baz"]);
    fx.compare(["-C", "repo", "-c", "protocol.version=2", "-c", &up, "fetch"])
        .env("PATH", &path)
        .env("MODE", "thin")
        .repo("repo")
        .normalize_state(Normalizer::pack_names())
        .checks([
            Check::Stdout,
            Check::Stderr,
            Check::ExitCode,
            Check::Objects,
            Check::Refs,
        ])
        .run();
}

/// A pack that misses an object a ref or a received object refers to
/// (#743): `clone` names it as `fetch-pack` does, `fetch` reports the
/// URL and exits with 1; protocol v0 and v2.
#[test]
fn incomplete_pack_same_as_git() {
    if !have_perl() {
        return;
    }
    let base = replacer_fixture()
        .write("blob", "blob-contents\n")
        .git(["-C", "server", "hash-object", "-w", "../blob"])
        .git([
            "-C",
            "server",
            "update-ref",
            "refs/tags/myblob",
            "6a801ea565f9ad83777bc2b252c6785f0f43f6d6",
        ])
        .write("server/b.t", "b\n")
        .git(["-C", "server", "add", "b.t"])
        .git(["-C", "server", "commit", "-q", "-m", "two"])
        .tick();
    if base.is_skipped() {
        return;
    }
    let url = format!("file://{}", base.work_dir().join("server").display());
    let up = format!("--upload-pack={}/replace-pack", base.work_dir().display());
    let path = server_path(&base);
    let mut fx = base;
    for version in ["0", "2"] {
        let proto = format!("protocol.version={version}");
        // The tag's blob and the parent commit are missing.
        for mode in ["blob-tag", "parent"] {
            fx.compare(["-c", &proto, "clone", &up, &url, "repo"])
                .env("PATH", &path)
                .env("MODE", mode)
                .checks([Check::Stdout, Check::Stderr, Check::ExitCode])
                .run();
        }
    }
    // A fetch into a repository that has the first commit.
    let mut fx = fx
        .git(["clone", "-q", &url, "old"])
        .git([
            "-C",
            "server",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "three",
        ])
        .write("sblob", "second-blob\n")
        .git(["-C", "server", "hash-object", "-w", "../sblob"])
        .git([
            "-C",
            "server",
            "update-ref",
            "refs/tags/myblob2",
            "88222787e62fd7d1d0f3c26ea1d081f18b60d5f5",
        ])
        .tick();
    for version in ["0", "2"] {
        let proto = format!("protocol.version={version}");
        fx.compare(["-C", "old", "-c", &proto, "fetch", "--tags", &up, "origin"])
            .env("PATH", &path)
            .env("MODE", "parent")
            .repo("old")
            .checks([
                Check::Stdout,
                Check::Stderr,
                Check::ExitCode,
                Check::Refs,
                Check::GitFiles,
            ])
            .run();
    }
    // `fetch-pack` does not check what the pack completes.
    for version in ["0", "2"] {
        let proto = format!("protocol.version={version}");
        for mode in ["blob-tag", "parent"] {
            fx.compare([
                "-C",
                "old",
                "-c",
                &proto,
                "fetch-pack",
                &up,
                &url,
                "refs/heads/main",
            ])
            .env("PATH", &path)
            .env("MODE", mode)
            .checks([Check::Stdout, Check::Stderr, Check::ExitCode])
            .run();
        }
    }
}
