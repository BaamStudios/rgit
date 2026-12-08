// SPDX-License-Identifier: MIT
//! Differential tests of `receive-pack` (#69, #175): the same request
//! (commands, push options and pack bytes, as `send-pack` writes them) fed
//! to `git receive-pack` and `rgit receive-pack`; the answer, the messages
//! and the resulting references and objects must be identical. Also
//! `git push` (the reference client) against `rgit receive-pack`.

use std::path::Path;
use std::process::{Command, Stdio};

use rgit_difftest::{Check, Fixture};

const CHECKS: [Check; 6] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Refs,
    Check::Reflogs,
    Check::Objects,
];

const Z: &str = "0000000000000000000000000000000000000000";

/// Capabilities, commands, push options and pack bytes of one request.
type Case<'a> = (&'a str, Vec<String>, &'a [&'a str], Vec<u8>);

fn pkt(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{:04x}", s.len() + 4).into_bytes();
    v.extend_from_slice(s);
    v
}

/// A request as `send-pack` writes it.
fn request(caps: &str, commands: &[String], options: &[&str], pack: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, c) in commands.iter().enumerate() {
        let mut line = c.clone().into_bytes();
        if i == 0 {
            line.push(0);
            line.extend_from_slice(caps.as_bytes());
        }
        out.extend(pkt(&line));
    }
    out.extend_from_slice(b"0000");
    if caps.split(' ').any(|c| c == "push-options") {
        for o in options {
            out.extend(pkt(o.as_bytes()));
        }
        out.extend_from_slice(b"0000");
    }
    out.extend_from_slice(pack);
    out
}

/// A pack of `revs` (pack-objects `--revs` input) from the repository
/// `src`, made by the reference git.
fn pack(fx: &Fixture, revs: &str) -> Vec<u8> {
    std::fs::write(fx.work_dir().join("revs"), format!("{revs}\n")).unwrap();
    fx.git_stdout([
        "-C",
        "src",
        "-c",
        "alias.mkpack=!git pack-objects --stdout --revs -q <../revs",
        "mkpack",
    ])
}

fn rev(fx: &Fixture, name: &str) -> String {
    String::from_utf8(fx.git_stdout(["-C", "src", "rev-parse", name]))
        .unwrap()
        .trim()
        .to_string()
}

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "src"])
        .write("src/a", "1\n")
        .git(["-C", "src", "add", "a"])
        .git(["-C", "src", "commit", "-q", "-m", "one"])
        .tick()
        .write("src/a", "2\n")
        .git(["-C", "src", "commit", "-q", "-am", "two"])
        .tick()
        .write("src/b", "3\n")
        .git(["-C", "src", "add", "b"])
        .git(["-C", "src", "commit", "-q", "-m", "three"])
        .git(["-C", "src", "tag", "-a", "-m", "tag", "v1", "HEAD~1"])
        .git(["init", "-q", "--bare", "srv.git"])
        .git([
            "-C",
            "src",
            "push",
            "-q",
            "../srv.git",
            "HEAD~2:refs/heads/main",
            "HEAD~2:refs/heads/other",
            "HEAD~2:refs/heads/sym-target",
        ])
        .git([
            "-C",
            "srv.git",
            "symbolic-ref",
            "refs/heads/sym",
            "refs/heads/sym-target",
        ])
}

#[test]
fn receive_pack_requests_same_as_git() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let (c1, c2, c3) = (rev(&fx, "HEAD~2"), rev(&fx, "HEAD~1"), rev(&fx, "HEAD"));
    let tag = rev(&fx, "v1");
    let p23 = pack(&fx, &format!("{c3}\n^{c1}"));
    let p2 = pack(&fx, &format!("{c2}\n^{c1}"));
    let ptag = pack(&fx, &format!("{tag}\n^{c1}"));
    let cmd = |o: &str, n: &str, r: &str| format!("{o} {n} {r}");
    let cases: Vec<Case<'_>> = vec![
        // Fast-forward with a sideband.
        (
            "report-status side-band-64k quiet",
            vec![cmd(&c1, &c3, "refs/heads/main")],
            &[],
            p23.clone(),
        ),
        // Wrong old value, a creation, a duplicate.
        (
            "report-status",
            vec![
                cmd(&c2, &c3, "refs/heads/other"),
                cmd(Z, &c2, "refs/heads/new"),
            ],
            &[],
            p23.clone(),
        ),
        (
            "report-status-v2",
            vec![cmd(Z, &c2, "refs/heads/d"), cmd(Z, &c2, "refs/heads/d")],
            &[],
            p2.clone(),
        ),
        // Funny names, deletions of missing and existing refs.
        (
            "report-status",
            vec![
                cmd(Z, &c2, "HEAD"),
                cmd(Z, &c2, "refs/x"),
                cmd(Z, &c2, "refs/heads/a..b"),
                cmd(Z, Z, "refs/heads/nothere"),
                cmd(&c1, Z, "refs/heads/nothere2"),
                cmd(&c1, Z, "refs/heads/other"),
            ],
            &[],
            p2.clone(),
        ),
        // Atomic: one bad update fails all.
        (
            "report-status atomic",
            vec![
                cmd(Z, &c3, "refs/heads/at"),
                cmd(&c1, &c3, "refs/heads/main"),
            ],
            &[],
            p23.clone(),
        ),
        // A symbolic ref and its target with different changes.
        (
            "report-status",
            vec![
                cmd(&c1, &c2, "refs/heads/sym"),
                cmd(&c1, &c3, "refs/heads/sym-target"),
            ],
            &[],
            p23.clone(),
        ),
        // An annotated tag; a missing object.
        (
            "report-status",
            vec![
                cmd(Z, &tag, "refs/tags/v1"),
                cmd(
                    Z,
                    "1234567890123456789012345678901234567890",
                    "refs/heads/m",
                ),
            ],
            &[],
            ptag.clone(),
        ),
        // No report requested; a bad pack header; garbage.
        ("", vec![cmd(Z, &c2, "refs/heads/q")], &[], p2.clone()),
        (
            "report-status",
            vec![cmd(Z, &c2, "refs/heads/q2")],
            &[],
            b"PACX".to_vec(),
        ),
        (
            "report-status",
            vec!["garbage".to_string()],
            &[],
            Vec::new(),
        ),
        (
            "report-status object-format=sha256",
            vec![cmd(Z, &c2, "refs/heads/q3")],
            &[],
            p2.clone(),
        ),
    ];
    for (caps, commands, options, data) in cases {
        let input = request(caps, &commands, options, &data);
        fx.compare(["receive-pack", "srv.git"])
            .stdin(input)
            .env("GIT_USER_AGENT", "test-agent")
            .repo("srv.git")
            .checks(CHECKS)
            .run();
    }
    // Advertisement only, plain and stateless.
    for argv in [
        &["receive-pack", "--advertise-refs", "srv.git"][..],
        &[
            "receive-pack",
            "--stateless-rpc",
            "--http-backend-info-refs",
            "srv.git",
        ],
        &["receive-pack", "srv"],
        &["receive-pack", "nonexistent"],
        &["receive-pack"],
        &["receive-pack", "a", "b"],
        &["receive-pack", "--bogus", "srv.git"],
        &["receive-pack", "-h"],
        &["receive-pack", "--help-all"],
    ] {
        fx.compare(argv)
            .env("GIT_USER_AGENT", "test-agent")
            .checks(Check::OUTPUT)
            .run();
    }
    // Protocol v1 adds a version line; v2 is not spoken by receive-pack.
    for protocol in ["version=1", "version=2"] {
        fx.compare(["receive-pack", "--advertise-refs", "srv.git"])
            .env("GIT_USER_AGENT", "test-agent")
            .env("GIT_PROTOCOL", protocol)
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn receive_pack_policies_same_as_git() {
    let mut fx = fixture()
        .git([
            "-C",
            "srv.git",
            "config",
            "receive.denyNonFastForwards",
            "true",
        ])
        .git(["-C", "srv.git", "config", "receive.denyDeletes", "true"])
        .git([
            "-C",
            "srv.git",
            "config",
            "receive.hideRefs",
            "refs/heads/sym",
        ])
        .git(["-C", "srv.git", "config", "receive.unpackLimit", "1"]);
    if fx.is_skipped() {
        return;
    }
    let (c1, c2, c3) = (rev(&fx, "HEAD~2"), rev(&fx, "HEAD~1"), rev(&fx, "HEAD"));
    let p23 = pack(&fx, &format!("{c3}\n^{c1}"));
    let cmd = |o: &str, n: &str, r: &str| format!("{o} {n} {r}");
    let input = request(
        "report-status side-band-64k",
        &[
            cmd(&c1, &c3, "refs/heads/main"),
            cmd(&c1, Z, "refs/heads/other"),
            cmd(Z, &c3, "refs/heads/sym-target/x"),
            cmd(Z, &c3, "refs/heads/sym"),
            cmd(Z, &c2, "refs/heads/kept"),
        ],
        &[],
        &p23,
    );
    fx.compare(["receive-pack", "srv.git"])
        .stdin(input)
        .env("GIT_USER_AGENT", "test-agent")
        .repo("srv.git")
        .checks(CHECKS)
        .run();
    // Not a fast-forward any more.
    let p1 = pack(&fx, &c1);
    let input = request(
        "report-status",
        &[cmd(&c3, &c1, "refs/heads/main")],
        &[],
        &p1,
    );
    fx.compare(["receive-pack", "srv.git"])
        .stdin(input)
        .env("GIT_USER_AGENT", "test-agent")
        .repo("srv.git")
        .checks(CHECKS)
        .run();
}

#[test]
fn receive_pack_hooks_same_as_git() {
    let hook = |name: &str| {
        format!(
            "#!/bin/sh\necho \"{name} $*\" >&2\nwhile read -r o n r; do echo \"{name}< $o $n $r\" >&2; done\n\
             echo \"{name} options=${{GIT_PUSH_OPTION_COUNT-unset}} ${{GIT_PUSH_OPTION_0-}}\" >&2\n\
             test -z \"$GIT_QUARANTINE_PATH\" || echo \"{name} quarantined\" >&2\n\
             exit ${{FAIL_{}:-0}}\n",
            name.replace('-', "_").to_uppercase()
        )
    };
    let mut fx = fixture()
        .git([
            "-C",
            "srv.git",
            "config",
            "receive.advertisePushOptions",
            "true",
        ])
        .write_executable("srv.git/hooks/pre-receive", hook("pre-receive"))
        .write_executable("srv.git/hooks/update", hook("update"))
        .write_executable("srv.git/hooks/post-receive", hook("post-receive"))
        .write_executable("srv.git/hooks/post-update", hook("post-update"));
    if fx.is_skipped() {
        return;
    }
    let (c1, c2, c3) = (rev(&fx, "HEAD~2"), rev(&fx, "HEAD~1"), rev(&fx, "HEAD"));
    let p23 = pack(&fx, &format!("{c3}\n^{c1}"));
    let cmd = |o: &str, n: &str, r: &str| format!("{o} {n} {r}");
    for (caps, fail) in [
        ("report-status push-options", ""),
        ("report-status push-options", "FAIL_UPDATE"),
        ("report-status", "FAIL_PRE_RECEIVE"),
    ] {
        let input = request(
            caps,
            &[
                cmd(&c1, &c3, "refs/heads/main"),
                cmd(Z, &c2, "refs/heads/n"),
            ],
            &["opt=1"],
            &p23,
        );
        let mut cmp = fx
            .compare(["receive-pack", "srv.git"])
            .stdin(input)
            .env("GIT_USER_AGENT", "test-agent")
            .repo("srv.git")
            .checks(CHECKS);
        if !fail.is_empty() {
            cmp = cmp.env(fail, "1");
        }
        cmp.run();
    }
}

/// Runs the reference git with an isolated configuration.
fn git(reference: &Path, home: &Path, dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(reference)
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env_remove("GIT_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// `git push` (the reference client) into a non-bare repository through
/// `git receive-pack` and through `rgit receive-pack`: same output, same
/// references, same work tree (`updateInstead`).
#[test]
fn push_from_git_to_rgit_receive_pack() {
    push_to_rgit_receive_pack("sha1");
}

/// The same in SHA-256 repositories.
#[test]
fn push_from_git_to_rgit_receive_pack_sha256() {
    push_to_rgit_receive_pack("sha256");
}

fn push_to_rgit_receive_pack(format: &str) {
    let Some(reference) = rgit_difftest::env::reference_git() else {
        return;
    };
    let rgit = env!("CARGO_BIN_EXE_rgit");
    // The program runs through a POSIX shell: on Windows quote it, with `/`.
    let program = |p: &str| {
        if cfg!(windows) {
            format!("'{}'", p.replace('\\', "/"))
        } else {
            p.to_owned()
        }
    };
    let tmp = tempfile::tempdir().unwrap();
    // git prints the long form of the path; the runner's temp dir may be
    // an 8.3 short name (`RUNNER~1`).
    let tmp_path = rgit_fs::path::canonicalize(tmp.path()).unwrap();
    let mut results = Vec::new();
    for (side, server) in [
        (
            "git",
            format!("{} receive-pack", program(&reference.display().to_string())),
        ),
        ("rgit", format!("{} receive-pack", program(rgit))),
    ] {
        let root = tmp_path.join(side);
        std::fs::create_dir_all(&root).unwrap();
        let run = |dir: &Path, args: &[&str]| git(&reference, &tmp_path, dir, args);
        let object_format = format!("--object-format={format}");
        run(&root, &["init", "-q", &object_format, "-b", "main", "srv"]);
        std::fs::write(root.join("srv/f"), "1\n").unwrap();
        run(&root.join("srv"), &["add", "f"]);
        run(&root.join("srv"), &["commit", "-q", "-m", "one"]);
        run(&root, &["clone", "-q", "srv", "wk"]);
        let wk = root.join("wk");
        std::fs::write(wk.join("f"), "2\n").unwrap();
        run(&wk, &["commit", "-q", "-am", "two"]);
        let rp = format!("--receive-pack={server}");
        let mut log = String::new();
        let mut push = |args: &[&str]| {
            let mut a = vec!["push", rp.as_str()];
            a.extend_from_slice(args);
            let out = run(&wk, &a);
            log.push_str(&format!(
                "$ {}\n{}{}exit {}\n",
                args.join(" "),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
                out.status.code().unwrap_or(-1)
            ));
        };
        push(&["origin", "main"]);
        push(&["origin", "main:side", "main:refs/tags/t"]);
        push(&["--atomic", "origin", "main:a", "main:main"]);
        push(&["origin", ":side", ":nothere"]);
        run(
            &root.join("srv"),
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        push(&["origin", "main"]);
        std::fs::write(root.join("srv/f"), "dirty\n").unwrap();
        std::fs::write(wk.join("f"), "3\n").unwrap();
        run(&wk, &["commit", "-q", "-am", "three"]);
        push(&["origin", "main"]);
        let refs = run(&root.join("srv"), &["for-each-ref"]);
        log.push_str(&String::from_utf8_lossy(&refs.stdout));
        log.push_str(&std::fs::read_to_string(root.join("srv/f")).unwrap());
        // Paths differ between the two sides.
        // (git prints a Windows path with `/`.)
        let shown = root.display().to_string();
        results.push(
            log.replace(&shown, "<root>")
                .replace(&shown.replace('\\', "/"), "<root>"),
        );
    }
    rgit_difftest::assert_same_text("push to receive-pack", &results[0], &results[1]);
    // The pushes really went through (not failing the same way).
    assert!(
        results[1].contains(" * [new branch]      main -> side"),
        "{}",
        results[1]
    );
}

/// `receive.denyCurrentBranch` with a namespace (t5509 15): the name the
/// client sent, without the namespace, is compared with the checked-out
/// branches and named in the messages; `updateInstead` updates the work
/// tree.
#[test]
fn current_branch_in_a_namespace_same_as_git() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "src"]);
    if fx.is_skipped() {
        return;
    }
    fx = fx
        .write("src/f", "f\n")
        .git(["-C", "src", "add", "f"])
        .git(["-C", "src", "commit", "-q", "-m", "f"])
        .git(["-C", "src", "config", "protocol.ext.allow", "always"])
        .git(["init", "-q", "-b", "main", "unborn"])
        .git(["init", "-q", "-b", "main", "born"])
        .git(["-C", "born", "commit", "-q", "--allow-empty", "-m", "b"])
        .git(["init", "-q", "-b", "main", "nshead"])
        .git([
            "-C",
            "nshead",
            "symbolic-ref",
            "HEAD",
            "refs/namespaces/ns/refs/heads/main",
        ])
        .git(["init", "-q", "--bare", "-b", "main", "bare.git"])
        .git([
            "-C",
            "src",
            "push",
            "-q",
            "../bare.git",
            "main:refs/namespaces/ns/refs/heads/main",
            "main:refs/namespaces/other/refs/heads/main",
        ])
        .git([
            "-C",
            "bare.git",
            "symbolic-ref",
            "HEAD",
            "refs/namespaces/ns/refs/heads/main",
        ]);
    let remote = |repo: &str| format!("ext::git --namespace=ns %s ../{repo}");
    let push = |fx: &mut Fixture, repo: &str, refspec: &str| {
        fx.compare(["-C", "src", "push", &remote(repo), refspec])
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Refs])
            .repo(repo)
            .run();
    };
    push(&mut fx, "unborn", "HEAD:main");
    push(&mut fx, "born", "HEAD:main");
    push(&mut fx, "nshead", "HEAD:main");
    push(&mut fx, "bare.git", ":main");
    fx = fx.git([
        "-C",
        "unborn",
        "config",
        "receive.denyCurrentBranch",
        "updateInstead",
    ]);
    fx.compare(["-C", "src", "push", &remote("unborn"), "HEAD:main"])
        .checks([
            Check::ExitCode,
            Check::Stdout,
            Check::Stderr,
            Check::Refs,
            Check::Index,
            Check::Worktree,
        ])
        .repo("unborn")
        .run();
    fx = fx.git(["-C", "born", "config", "receive.denyCurrentBranch", "warn"]);
    push(&mut fx, "born", "HEAD:main");
    fx = fx.git([
        "-C",
        "born",
        "config",
        "receive.denyCurrentBranch",
        "refuse",
    ]);
    push(&mut fx, "born", ":main");
}

/// Inside the quarantine of a push (`GIT_QUARANTINE_PATH` set, as for a
/// `pre-receive` hook) every reference update is refused like git does
/// (git-receive-pack(1), t5547 "updating a ref from quarantine is
/// forbidden", #741).
#[test]
fn ref_updates_are_refused_in_quarantine() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let quarantine = fx.work_dir().join("srv.git/objects/incoming");
    let q = quarantine.to_string_lossy().into_owned();
    let main = rev(&fx, "HEAD~2");
    let cases: Vec<(Vec<&str>, Option<String>)> = vec![
        (vec!["update-ref", "refs/heads/x", &main], None),
        (vec!["update-ref", "-d", "refs/heads/other"], None),
        (vec!["symbolic-ref", "HEAD", "refs/heads/other"], None),
        (vec!["branch", "y", "main"], None),
        (vec!["tag", "t1", "main"], None),
        (vec!["pack-refs", "--all"], None),
        (
            vec!["update-ref", "--stdin"],
            Some(format!(
                "start\ncreate refs/heads/s {main}\nprepare\ncommit\n"
            )),
        ),
        (
            vec!["update-ref", "--stdin"],
            Some(format!("start\ncreate refs/heads/s {main}\ncommit\n")),
        ),
    ];
    for (args, stdin) in cases {
        for value in [q.as_str(), ""] {
            let mut cmp = fx
                .compare(&args)
                .env("GIT_QUARANTINE_PATH", value)
                .in_dir("srv.git")
                .repo("srv.git")
                .checks(CHECKS);
            if let Some(input) = &stdin {
                cmp = cmp.stdin(input.clone().into_bytes());
            }
            cmp.run();
        }
    }
}

/// A push option ends at a NUL, as in git. With the NUL in the
/// environment of the hooks none of them could be started: a push with
/// such an option went through without its `post-receive`.
#[test]
fn push_option_ends_at_nul() {
    let hook = "#!/bin/sh\ncat >/dev/null\n\
        echo \"post-receive ran: $GIT_PUSH_OPTION_COUNT [$GIT_PUSH_OPTION_0] [$GIT_PUSH_OPTION_1]\" >&2\n";
    let mut fx = fixture()
        .git([
            "-C",
            "srv.git",
            "config",
            "receive.advertisePushOptions",
            "true",
        ])
        .write_executable("srv.git/hooks/post-receive", hook);
    if fx.is_skipped() {
        return;
    }
    let (c1, c3) = (rev(&fx, "HEAD~2"), rev(&fx, "HEAD"));
    let input = request(
        "report-status push-options",
        &[format!("{c1} {c3} refs/heads/main")],
        &["nul\0hidden", "second"],
        &pack(&fx, &format!("{c3}\n^{c1}")),
    );
    let out = fx
        .compare(["receive-pack", "srv.git"])
        .stdin(input)
        .env("GIT_USER_AGENT", "test-agent")
        .repo("srv.git")
        .checks(CHECKS)
        .run();
    let Some(out) = out else { return };
    let stderr = String::from_utf8_lossy(&out.rgit.stderr);
    assert!(
        stderr.contains("post-receive ran: 2 [nul] [second]"),
        "{stderr}"
    );
}

/// A value of `receive.*` (or its `transfer.*` fallback) that is no
/// boolean or no number is an error, as in git. It used to stand for the
/// default: `receive.denyNonFastForwards = yess` allowed what it was
/// written to refuse, `receive.fsckObjects = yess` checked nothing.
#[test]
fn invalid_settings_are_fatal() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let (c1, c3) = (rev(&fx, "HEAD~2"), rev(&fx, "HEAD"));
    let input = request(
        "report-status",
        &[format!("{c1} {c3} refs/heads/main")],
        &[],
        &pack(&fx, &format!("{c3}\n^{c1}")),
    );
    for setting in [
        "receive.denyNonFastForwards=yess",
        "receive.denyDeletes=maybe",
        "receive.denyCurrentBranch=refuze",
        "receive.denyDeleteCurrent=nope",
        "receive.fsckObjects=yess",
        "transfer.fsckObjects=2x",
        "receive.maxInputSize=lots",
        "receive.unpackLimit=x",
        "transfer.unpackLimit=1q",
        "receive.keepAlive=soon",
        "receive.advertiseAtomic=si",
        "receive.advertisePushOptions=si",
        "receive.shallowUpdate=ok?",
        "receive.autogc=-",
        "receive.updateServerInfo=y e s",
        "receive.certNonceSlop=x",
        "transfer.advertiseSID=nein",
    ] {
        let out = fx
            .compare(["-c", setting, "receive-pack", "srv.git"])
            .stdin(input.clone())
            .env("GIT_USER_AGENT", "test-agent")
            .repo("srv.git")
            .checks(CHECKS)
            .run();
        let Some(out) = out else { return };
        assert_eq!(out.rgit.code, Some(128), "{setting}");
        // The limits are read when the pack arrives, the others before
        // anything is advertised.
        let advertised = !out.rgit.stdout.is_empty();
        assert_eq!(advertised, setting.contains("unpackLimit"), "{setting}");
    }
    // Both limits are read, whichever applies.
    for settings in [
        ["receive.unpackLimit=5", "transfer.unpackLimit=x"],
        ["receive.unpackLimit=x", "transfer.unpackLimit=5"],
        ["receive.unpackLimit=x", "transfer.unpackLimit=y"],
        ["transfer.unpackLimit=y", "receive.unpackLimit=x"],
    ] {
        fx.compare([
            "-c",
            settings[0],
            "-c",
            settings[1],
            "receive-pack",
            "srv.git",
        ])
        .stdin(input.clone())
        .env("GIT_USER_AGENT", "test-agent")
        .repo("srv.git")
        .checks(CHECKS)
        .run();
    }
    // Without a pack they are not read.
    let c3 = rev(&fx, "HEAD");
    let delete = request(
        "report-status",
        &[format!("{c3} {} refs/heads/other", "0".repeat(40))],
        &[],
        &[],
    );
    fx.compare(["-c", "receive.unpackLimit=x", "receive-pack", "srv.git"])
        .stdin(delete)
        .env("GIT_USER_AGENT", "test-agent")
        .repo("srv.git")
        .checks(CHECKS)
        .run();
    // What is a value still is one.
    for setting in [
        "receive.denyNonFastForwards=on",
        "receive.denyCurrentBranch=updateInstead",
        "receive.denyCurrentBranch=1",
        "receive.denyDeleteCurrent=WARN",
        "receive.unpackLimit=1k",
        "receive.maxInputSize=0",
        "receive.keepAlive=-1",
    ] {
        fx.compare(["-c", setting, "receive-pack", "srv.git"])
            .stdin(input.clone())
            .env("GIT_USER_AGENT", "test-agent")
            .repo("srv.git")
            .checks(CHECKS)
            .run();
    }
}

/// A push certificate as `send-pack` writes it, with `body` between the
/// header and the signature; `end`: with its `push-cert-end`.
fn certificate(body: &[String], end: bool) -> Vec<u8> {
    let mut out = pkt(b"push-cert\0report-status\n");
    for line in [
        "certificate version 0.1\n",
        "pusher A <a@example.com> 1 +0000\n",
        "pushee x\n",
        "\n",
    ] {
        out.extend(pkt(line.as_bytes()));
    }
    for line in body {
        out.extend(pkt(format!("{line}\n").as_bytes()));
    }
    for line in [
        "-----BEGIN PGP SIGNATURE-----\n",
        "junk\n",
        "-----END PGP SIGNATURE-----\n",
    ] {
        out.extend(pkt(line.as_bytes()));
    }
    if end {
        out.extend(pkt(b"push-cert-end\n"));
    }
    out
}

/// What a push certificate signs is the list of commands that is carried
/// out, as in git: a line in it that is no command, or a second
/// certificate, ends the push with a protocol error. Such lines used to
/// be skipped, and the commands of every certificate were run; the hooks
/// were handed the last one.
#[test]
fn push_certificate_is_all_commands() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let zero = "0".repeat(40);
    let c3 = rev(&fx, "HEAD");
    let pack = pack(&fx, &c3);
    let create = |name: &str| format!("{zero} {c3} refs/heads/{name}");
    let junk = "x".repeat(300);
    let cases: Vec<(&str, Vec<u8>, bool)> = vec![
        ("one", certificate(&[create("c")], true), true),
        (
            "two commands",
            certificate(&[create("c"), create("d")], true),
            true,
        ),
        (
            "second certificate",
            [
                certificate(&[create("c")], true),
                certificate(&[create("d")], true),
            ]
            .concat(),
            false,
        ),
        (
            "no command",
            certificate(&[create("c"), junk.clone()], true),
            false,
        ),
        ("only junk", certificate(&[junk], true), false),
        (
            "half a command",
            certificate(&[format!("{zero} {c3}")], true),
            false,
        ),
        // The flush packet ends a certificate that has no end line.
        ("no end line", certificate(&[create("c")], false), true),
    ];
    for (name, cert, accepted) in cases {
        let mut input = cert;
        input.extend_from_slice(b"0000");
        input.extend_from_slice(&pack);
        let out = fx
            .compare(["receive-pack", "srv.git"])
            .stdin(input)
            .env("GIT_USER_AGENT", "test-agent")
            .repo("srv.git")
            // Without a hook to hand it to, git does not store the
            // certificate; rgit does (a blob nothing refers to).
            .checks(CHECKS)
            .skip(Check::Objects)
            .run();
        let Some(out) = out else { return };
        assert_eq!(out.rgit.code == Some(0), accepted, "{name}");
        if !accepted {
            let stderr = String::from_utf8_lossy(&out.rgit.stderr);
            assert!(stderr.contains("expected old/new/ref"), "{name}: {stderr}");
        }
        // The next case starts without the branches of this one.
        for branch in ["c", "d"] {
            fx = fx.git([
                "-C",
                "srv.git",
                "update-ref",
                "-d",
                &format!("refs/heads/{branch}"),
            ]);
        }
    }
}
