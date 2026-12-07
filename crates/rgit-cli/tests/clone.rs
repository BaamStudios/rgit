// SPDX-License-Identifier: MIT
//! Differential tests of `clone` (#64) from local paths, `file://`, ssh,
//! `git daemon` and smart HTTP: output, refs, reflogs, config, index and
//! work tree equal git's.
//!
//! The server side (`upload-pack` and the `pack-objects` it runs) is the
//! reference git on both sides: `PATH` starts with its directory.

use rgit_difftest::{Check, Fixture, Normalizer};

mod common;
use common::servers::{server_path, start_daemon, start_http};

fn source() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "src"])
        .git(["-C", "src", "commit", "-q", "--allow-empty", "-m", "zero"])
        .tick()
        .write("src/a", "a\n")
        .write_executable("src/d/b", "#!/bin/sh\n")
        .write("src/d/e/f", "deep\n")
        .symlink("a", "src/l")
        .git(["-C", "src", "add", "."])
        .git(["-C", "src", "commit", "-q", "-m", "one"])
        .git(["-C", "src", "branch", "side", "HEAD~1"])
        .git(["-C", "src", "tag", "v1", "HEAD~1"])
        .git(["-C", "src", "tag", "-a", "-m", "annotated", "v2"])
}

/// Compare `args`, with the work tree check unless `dir` is a bare
/// repository (its templates are rgit's own).
fn compare(fx: &mut Fixture, args: &[&str], dir: &str) {
    let path = server_path(fx);
    // The checkout's progress meter appears when the clone takes longer
    // than the progress delay (a loaded runner), on either side: its lines
    // are not compared.
    let c = fx
        .compare(args)
        .repo(dir)
        .env("PATH", path)
        .normalize_stderr(Normalizer::regex(r"Updating files: [^\r\n]*[\r\n]", ""));
    if dir.ends_with(".git") || dir == "c15" {
        c.skip(Check::Worktree).run();
    } else {
        c.run();
    }
}

#[test]
fn clone_local_and_file_url_same_as_git() {
    let mut fx = source()
        .git(["init", "-q", "--bare", "empty.git"])
        .git(["clone", "-q", "--bare", "src", "bare.git"]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}/src", fx.work_dir().display());
    let cases: &[(&[&str], &str)] = &[
        (&["clone", "src", "c1"], "c1"),
        (&["clone", "--no-local", "src", "c2"], "c2"),
        (&["clone", &url, "c3"], "c3"),
        (&["clone", "--bare", "src", "c4.git"], "c4.git"),
        (&["clone", "--mirror", "src", "c5.git"], "c5.git"),
        (&["clone", "-b", "side", "src", "c6"], "c6"),
        (&["clone", "-o", "up", "src", "c7"], "c7"),
        (&["clone", "--single-branch", "src", "c8"], "c8"),
        // A local clone copies every object, so git also writes tags outside
        // the branch; rgit clones local paths like --no-local (#64).
        (
            &[
                "clone",
                "--no-local",
                "--single-branch",
                "-b",
                "side",
                "src",
                "c9",
            ],
            "c9",
        ),
        (&["clone", "--no-local", "--no-tags", "src", "c10"], "c10"),
        (&["clone", "-n", "src", "c11"], "c11"),
        (&["clone", "-q", "src", "c12"], "c12"),
        (
            &[
                "clone",
                "-c",
                "foo.bar=baz",
                "-c",
                "foo.bar=qux",
                "src",
                "c13",
            ],
            "c13",
        ),
        (&["clone", "empty.git", "c14"], "c14"),
        (&["clone", "--bare", "empty.git", "c15"], "c15"),
        (&["clone", "bare.git"], "bare"),
        (&["clone", "src/.git", "c16"], "c16"),
        (&["clone", "--", "src", "c17"], "c17"),
        (
            &["clone", "--bare", "-o", "up", "src", "c18.git"],
            "c18.git",
        ),
        (&["clone", "-v", &url, "c19"], "c19"),
        (
            &["clone", "--single-branch", "--no-tags", &url, "c20"],
            "c20",
        ),
        (
            &["clone", "-b", "v2", "--single-branch", &url, "c21"],
            "c21",
        ),
    ];
    for (args, dir) in cases {
        compare(&mut fx, args, dir);
    }
}

/// `url.<base>.insteadOf` rewrites the URL as given, a `user:password`
/// part included; the rewritten local path is cloned like a local path,
/// `remote.origin.url` and the reflog keep the URL as given (#705).
#[test]
fn clone_url_instead_of_same_as_git() {
    let mut fx = source();
    if fx.is_skipped() {
        return;
    }
    let src = format!("{}/src", fx.work_dir().display());
    let with_pass = format!("url.{src}.insteadOf=https://user:pwd@example.com/");
    let plain = format!("url.{src}.insteadOf=https://example.com/");
    let with_path = format!("url.{}/.insteadOf=ex:", fx.work_dir().display());
    let cases: &[(&[&str], &str)] = &[
        (
            &[
                "-c",
                &with_pass,
                "clone",
                "https://user:pwd@example.com/",
                "i1",
            ],
            "i1",
        ),
        (&["-c", &plain, "clone", "https://example.com/", "i2"], "i2"),
        (&["-c", &with_path, "clone", "ex:src", "i3"], "i3"),
    ];
    for (args, dir) in cases {
        compare(&mut fx, args, dir);
    }
}

#[test]
fn clone_tag_and_detached_head_same_as_git() {
    let mut fx = source()
        .git(["clone", "-q", "src", "det"])
        .git(["-C", "det", "checkout", "-q", "--detach", "HEAD~1"]);
    if fx.is_skipped() {
        return;
    }
    compare(&mut fx, &["clone", "-b", "v1", "src", "t1"], "t1");
    compare(&mut fx, &["clone", "-b", "v2", "src", "t2"], "t2");
    compare(&mut fx, &["clone", "det", "t3"], "t3");
}

#[test]
fn clone_errors_and_cleanup_same_as_git() {
    let mut fx = source()
        .write("full/x", "x\n")
        .git(["init", "-q", "emptydir"]);
    if fx.is_skipped() {
        return;
    }
    std::fs::create_dir(fx.work_dir().join("hollow")).unwrap();
    let cases: &[&[&str]] = &[
        &["clone"],
        &["clone", "-h"],
        &["clone", "a", "b", "c"],
        &["clone", "nope", "x1"],
        &["clone", "src", "full"],
        &["clone", "src"],
        &["clone", "--depth", "0", "src", "x3"],
        &["clone", "-o", "bad name", "src", "x4"],
        &["clone", "-b", "nope", "src", "x5"],
        &["clone", "-b", "nope", "src", "hollow"],
        &["clone", "--upload-pack=false", "file://nowhere/x", "x6"],
    ];
    let path = server_path(&fx);
    for args in cases {
        fx.compare(*args)
            .env("PATH", &path)
            .checks([
                Check::ExitCode,
                Check::Stdout,
                Check::Stderr,
                Check::Worktree,
            ])
            .run();
    }
}

/// A tree path that may not be checked out: the clone succeeds, the
/// checkout fails, and the repository is kept without an index.
#[test]
fn clone_checkout_failure_same_as_git() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "src"])
        .write(
            "src/mk.sh",
            concat!(
                "b=$(echo hi | git hash-object -w --stdin)\n",
                "t=$(printf '100644 blob %s\\tx\\n' $b | git mktree)\n",
                "t2=$(printf '040000 tree %s\\t.GIT\\n100644 blob %s\\tok\\n' $t $b | git mktree)\n",
                "git update-ref refs/heads/main $(git commit-tree -m m $t2)\n",
            ),
        );
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx.git(["-C", "src", "-c", "alias.mk=!sh mk.sh", "mk"]);
    let path = server_path(&fx);
    fx.compare(["clone", "src", "bad"])
        .repo("bad")
        .env("PATH", path)
        .run();
}

#[test]
fn clone_over_ssh_same_as_git() {
    // A fake ssh that runs the remote command locally (variant "ssh":
    // `-o SendEnv=GIT_PROTOCOL` options, then the host).
    let mut fx = source().write_executable(
        "fake-ssh",
        "#!/bin/sh\nwhile test \"$1\" = -o; do shift 2; done\nshift\nexec sh -c \"$*\"\n",
    );
    if fx.is_skipped() {
        return;
    }
    let ssh = fx.work_dir().join("fake-ssh");
    let path = server_path(&fx);
    for (args, dir) in [
        (&["clone", "host:src", "s1"][..], "s1"),
        (
            &["clone", "--bare", "ssh://host/./src", "s2.git"][..],
            "s2.git",
        ),
    ] {
        let c = fx
            .compare(args)
            .repo(dir)
            .env("PATH", &path)
            .env("GIT_SSH", &ssh)
            .env("GIT_SSH_VARIANT", "ssh");
        if dir.ends_with(".git") {
            c.skip(Check::Worktree).run();
        } else {
            c.run();
        }
    }
}

#[test]
fn clone_over_git_daemon_same_as_git() {
    let fx = source().git(["init", "-q", "--bare", "empty.git"]);
    if fx.is_skipped() {
        return;
    }
    let Some((_daemon, base)) = start_daemon(&fx) else {
        return;
    };
    let mut fx = fx;
    compare(&mut fx, &["clone", &format!("{base}/src"), "g1"], "g1");
    compare(
        &mut fx,
        &[
            "clone",
            "--single-branch",
            "-b",
            "side",
            &format!("{base}/src"),
            "g2",
        ],
        "g2",
    );
    compare(
        &mut fx,
        &["clone", &format!("{base}/empty.git"), "g3"],
        "g3",
    );
}

/// Protocol v0 and v1 (`protocol.version`, `GIT_TEST_PROTOCOL_VERSION`)
/// over `file://`, `git daemon` and smart HTTP.
#[test]
fn clone_protocol_v0_v1_same_as_git() {
    let fx = source()
        .git(["init", "-q", "--bare", "empty.git"])
        .git(["init", "-q", "-b", "main", "headless"])
        .git(["-C", "headless", "commit", "-q", "--allow-empty", "-m", "x"])
        .git(["-C", "headless", "update-ref", "refs/notbranch/x", "HEAD"])
        .git(["-C", "headless", "checkout", "-q", "--detach"])
        .git(["-C", "headless", "branch", "-q", "-D", "main"])
        .git(["-C", "headless", "symbolic-ref", "HEAD", "refs/heads/nope"]);
    if fx.is_skipped() {
        return;
    }
    let Some((_daemon, daemon)) = start_daemon(&fx) else {
        return;
    };
    let http = start_http(&fx);
    let file = format!("file://{}", fx.work_dir().display());
    let mut fx = fx;
    let mut n = 0;
    let all: &[(&[&str], &str)] = &[
        (&[][..], "src"),
        (&["--single-branch", "-b", "side"][..], "src"),
        (&["--bare"][..], "src"),
        (&["--mirror"][..], "src"),
        (&[][..], "empty.git"),
    ];
    for (base, v, cases) in [
        (&file, "protocol.version=0", all),
        (&file, "protocol.version=1", &all[..1]),
        (&daemon, "protocol.version=1", &all[..2]),
        (&http, "protocol.version=0", &all[..2]),
        (&http, "protocol.version=1", &all[4..]),
    ] {
        {
            for &(extra, repo) in cases {
                n += 1;
                let dir = if extra.contains(&"--bare") || extra.contains(&"--mirror") {
                    format!("p{n}.git")
                } else {
                    format!("p{n}")
                };
                let url = format!("{base}/{repo}");
                let mut args = vec!["-c", v, "clone"];
                args.extend_from_slice(extra);
                args.push(&url);
                args.push(&dir);
                compare(&mut fx, &args, &dir);
            }
        }
    }
    let url = format!("{file}/headless");
    compare(
        &mut fx,
        &["-c", "protocol.version=1", "clone", &url, "hl"],
        "hl",
    );
    let path = server_path(&fx);
    fx.compare(["clone", &format!("{file}/src"), "t0"])
        .repo("t0")
        .env("PATH", path)
        .env("GIT_TEST_PROTOCOL_VERSION", "0")
        .run();
}

#[test]
fn clone_over_smart_http_same_as_git() {
    let fx = source().git(["init", "-q", "--bare", "empty.git"]);
    if fx.is_skipped() {
        return;
    }
    let base = start_http(&fx);
    let mut fx = fx;
    compare(&mut fx, &["clone", &format!("{base}/src"), "h1"], "h1");
    compare(
        &mut fx,
        &[
            "clone",
            "--bare",
            "-o",
            "up",
            &format!("{base}/src"),
            "h2.git",
        ],
        "h2.git",
    );
    compare(
        &mut fx,
        &["clone", "--single-branch", &format!("{base}/src"), "h3"],
        "h3",
    );
    compare(
        &mut fx,
        &["clone", &format!("{base}/empty.git"), "h4"],
        "h4",
    );
    compare(&mut fx, &["clone", &format!("{base}/nope"), "h5"], "h5");
}

/// `--shared`, `--reference`, `--reference-if-able` and `--dissociate`
/// (#93), then commands that read objects through the alternates (#354).
#[test]
fn clone_with_alternates_same_as_git() {
    let mut fx = source()
        .git(["clone", "-q", "--bare", "src", "ref.git"])
        .git(["-C", "ref.git", "repack", "-q", "-a", "-d"])
        .git(["-C", "src", "commit", "-q", "--allow-empty", "-m", "two"])
        .write("notrepo/x", "x\n");
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}/src", fx.work_dir().display());
    let cases: &[(&[&str], &str)] = &[
        (&["clone", "-s", "src", "s1"], "s1"),
        (&["clone", "--shared", "--bare", "src", "s2.git"], "s2.git"),
        (&["clone", "--reference", "ref.git", "src", "r1"], "r1"),
        (&["clone", "--reference=ref.git", &url, "r2"], "r2"),
        (
            &[
                "clone",
                "--reference",
                "ref.git",
                "--dissociate",
                &url,
                "r3",
            ],
            "r3",
        ),
        (
            &["clone", "--reference-if-able", "notrepo", &url, "r4"],
            "r4",
        ),
        (&["clone", "-s", "--no-local", "src", "s3"], "s3"),
    ];
    for (args, dir) in cases {
        compare(&mut fx, args, dir);
    }
    for args in [
        &["clone", "--reference", "notrepo", "src", "x1"][..],
        &["clone", "--reference", "nope", "src", "x2"][..],
    ] {
        let path = server_path(&fx);
        fx.compare(args)
            .env("PATH", path)
            .checks([
                Check::ExitCode,
                Check::Stdout,
                Check::Stderr,
                Check::Worktree,
            ])
            .run();
    }
    // A local --dissociate clone keeps a single pack, like the
    // `repack -a -d` git runs (t5604 "clone, dissociate from partial
    // reference and repack").
    let work = fx.work_dir();
    let home = fx.home_dir();
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .args(["clone", "-q", "--bare", "--dissociate", "--reference=src"])
        .args(["ref.git", "d1.git"])
        .current_dir(&work)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", &work)
        .status()
        .unwrap();
    assert!(status.success());
    let packs = std::fs::read_dir(work.join("d1.git/objects/pack"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
        .count();
    assert_eq!(packs, 1);
    assert!(!work.join("d1.git/objects/info/alternates").exists());
    // Objects that only the alternate has (#354).
    for (args, dir) in [
        (&["-C", "s1", "switch", "side"][..], "s1"),
        (&["-C", "s1", "checkout", "main"][..], "s1"),
        (&["-C", "r1", "checkout", "-b", "new", "v1"][..], "r1"),
        (&["-C", "s1", "log", "--oneline"][..], "s1"),
        (&["-C", "r3", "log", "--oneline", "side"][..], "r3"),
    ] {
        fx.compare(args).repo(dir).run();
    }
}
