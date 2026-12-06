// SPDX-License-Identifier: MIT
//! The transfer features of library wave 8 against the reference `git`:
//! `--force-if-includes`, signed pushes, `push.negotiate`,
//! `--recurse-submodules` for push, and the pull modes.

use std::path::Path;
use std::sync::Arc;

use rgit::{Error, OpenOptions, PushOptions, PushStatus, Repository, SubmodulePush};
use rgit_difftest::Fixture;

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

fn open(path: &Path) -> Repository {
    OpenOptions::isolated()
        .config_override("user.name", Some("A U Thor"))
        .config_override("user.email", Some("author@example.com"))
        .config_override("protocol.file.allow", Some("always"))
        .open(path)
        .expect("open")
}

/// `upstream` with two commits on `main`, cloned bare as `server` and
/// `twin-server`, with working clones `ours` and `twin`.
fn setup() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main", "upstream"])
        .write("upstream/a.txt", "one\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "first"])
        .tick()
        .write("upstream/b.txt", "two\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "second"])
        .git(["clone", "-q", "--bare", "upstream", "server"])
        .git(["clone", "-q", "--bare", "upstream", "twin-server"])
        .git(["clone", "-q", "server", "ours"])
        .git(["clone", "-q", "twin-server", "twin"])
}

fn rev(fx: &Fixture, dir: &str, spec: &str) -> String {
    text(fx.git_stdout(["-C", dir, "rev-parse", spec]))
        .trim()
        .to_owned()
}

/// Commit `file` in `dir` with git.
fn commit(fx: Fixture, dir: &str, file: &str, message: &str) -> Fixture {
    fx.write(format!("{dir}/{file}"), format!("{message}\n"))
        .git(["-C", dir, "add", "."])
        .git(["-C", dir, "commit", "-q", "-m", message])
}

#[test]
fn force_if_includes_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    // Somebody else pushes; we fetch it but do not integrate it.
    let fx = fx.git(["clone", "-q", "server", "other"]).git([
        "clone",
        "-q",
        "twin-server",
        "twin-other",
    ]);
    let fx = commit(fx, "other", "o.txt", "other");
    let fx = commit(fx, "twin-other", "o.txt", "other")
        .git(["-C", "other", "push", "-q", "origin", "main"])
        .git(["-C", "twin-other", "push", "-q", "origin", "main"])
        .git(["-C", "ours", "fetch", "-q"])
        .git(["-C", "twin", "fetch", "-q"]);
    let fx = commit(fx, "ours", "m.txt", "mine");
    let fx = commit(fx, "twin", "m.txt", "mine");
    let git = fx.git_output([
        "-C",
        "twin",
        "push",
        "--force-with-lease",
        "--force-if-includes",
        "origin",
        "main",
    ]);
    assert!(!git.status.success());
    let repo = open(&root.join("ours"));
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .force_with_lease_all(true)
                .force_if_includes(true),
        )
        .unwrap();
    // git: "remote ref updated since checkout".
    assert_eq!(outcome.updates[0].status, PushStatus::RejectedRemoteUpdated);
    assert_eq!(rev(&fx, "server", "main"), rev(&fx, "other", "main"));
    // Without the check, the lease alone lets it through, as in git.
    let fx = fx.git([
        "-C",
        "twin",
        "push",
        "-q",
        "--force-with-lease",
        "origin",
        "main",
    ]);
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .force_with_lease_all(true),
        )
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    assert_eq!(rev(&fx, "server", "main"), rev(&fx, "ours", "main"));
    assert_eq!(rev(&fx, "twin-server", "main"), rev(&fx, "twin", "main"));
}

#[test]
fn signed_push_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    // Without a nonce seed the server does not ask for certificates.
    let repo = open(&root.join("ours"));
    let signer: rgit::PushSigner = Arc::new(|cert: &[u8]| {
        assert!(
            cert.starts_with(b"certificate version 0.1\npusher A U Thor <author@example.com> ")
        );
        Ok(b"-----BEGIN PGP SIGNATURE-----\nstub\n-----END PGP SIGNATURE-----\n".to_vec())
    });
    let fx = commit(fx, "ours", "s.txt", "signed");
    let err = repo
        .push(
            "origin",
            PushOptions::new().refspec("main").sign(signer.clone()),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Refused { .. }), "{err:?}");
    assert_eq!(
        err.to_string(),
        "the receiving end does not support --signed push"
    );
    // `if-asked` goes on unsigned.
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .sign_if_asked(signer.clone()),
        )
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    let warnings = repo.take_diagnostics();
    assert!(
        warnings
            .iter()
            .any(|d| d.text.starts_with("not sending a push certificate")),
        "{warnings:?}"
    );

    // A server that asks: the certificate reaches its hooks.
    let fx = fx
        .git(["-C", "server", "config", "receive.certNonceSeed", "seed"])
        .write_executable(
            "server/hooks/post-receive",
            "#!/bin/sh\ngit cat-file blob \"$GIT_PUSH_CERT\" >../cert.txt\n",
        );
    let fx = commit(fx, "ours", "t.txt", "signed again");
    let outcome = repo
        .push("origin", PushOptions::new().refspec("main").sign(signer))
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    let cert = std::fs::read_to_string(root.join("cert.txt")).unwrap();
    let head = rev(&fx, "ours", "main");
    let old = rev(&fx, "ours", "main~1");
    assert!(cert.contains("\npushee "), "{cert}");
    assert!(cert.contains("\nnonce "), "{cert}");
    assert!(
        cert.contains(&format!("\n{old} {head} refs/heads/main\n")),
        "{cert}"
    );
    assert!(cert.ends_with("-----END PGP SIGNATURE-----\n"), "{cert}");
}

#[test]
fn push_negotiate_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let fx = commit(fx, "ours", "n.txt", "negotiated");
    let fx = commit(fx, "twin", "n.txt", "negotiated").git([
        "-C",
        "twin",
        "-c",
        "push.negotiate=true",
        "push",
        "-q",
        "origin",
        "main",
    ]);
    let repo = open(&root.join("ours"));
    let server = root.join("server").display().to_string();
    let outcome = repo
        .push(
            &format!("file://{server}"),
            PushOptions::new().refspec("main").negotiate(true),
        )
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    assert_eq!(rev(&fx, "server", "main"), rev(&fx, "ours", "main"));
    assert_eq!(rev(&fx, "twin-server", "main"), rev(&fx, "twin", "main"));
    // The negotiation itself worked (no warning about it).
    let diagnostics = repo.take_diagnostics();
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.text.contains("negotiation failed")),
        "{diagnostics:?}"
    );
}

/// A superproject `super` with the submodule `sub` (its server
/// `sub-server`), cloned as `super-ours` and `super-twin` with their
/// submodules, and the superproject's servers `super-server` and
/// `super-twin-server`.
fn submodule_setup() -> Fixture {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main", "sub"])
        .write("sub/s.txt", "sub\n")
        .git(["-C", "sub", "add", "."])
        .git(["-C", "sub", "commit", "-q", "-m", "sub one"])
        .git(["clone", "-q", "--bare", "sub", "sub-server"])
        .git(["clone", "-q", "--bare", "sub", "sub-twin-server"])
        .git(["init", "-q", "-b", "main", "super"]);
    let root = fx.work_dir();
    let sub_server = root.join("sub-server").display().to_string();
    let fx = fx
        .git([
            "-C",
            "super",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_server,
            "sub",
        ])
        .git(["-C", "super", "commit", "-q", "-m", "add sub"])
        .git(["clone", "-q", "--bare", "super", "super-server"])
        .git(["clone", "-q", "--bare", "super", "super-twin-server"]);
    let sub_twin = root.join("sub-twin-server").display().to_string();
    let mut fx = fx;
    for (dir, server, sub) in [
        ("super-ours", "super-server", &sub_server),
        ("super-twin", "super-twin-server", &sub_twin),
    ] {
        fx = fx
            .git(["clone", "-q", server, dir])
            .git(["-C", dir, "config", "submodule.sub.url", sub])
            .git([
                "-C",
                dir,
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "-q",
                "--init",
            ])
            .git(["-C", &format!("{dir}/sub"), "checkout", "-q", "main"]);
        fx = commit(fx, &format!("{dir}/sub"), "t.txt", "sub two")
            .git(["-C", dir, "add", "sub"])
            .git(["-C", dir, "commit", "-q", "-m", "move sub"]);
    }
    fx
}

#[test]
fn push_recurse_submodules_like_git() {
    let fx = submodule_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    // `check`: the submodule commit is on no remote.
    let git = fx.git_output([
        "-C",
        "super-twin",
        "push",
        "--recurse-submodules=check",
        "origin",
        "main",
    ]);
    assert!(!git.status.success());
    let repo = open(&root.join("super-ours"));
    let err = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .recurse_submodules(SubmodulePush::Check),
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("The following submodule paths contain changes that can\nnot be found on any remote:\n  sub\n"),
        "{err}"
    );
    assert_eq!(rev(&fx, "super-server", "main"), rev(&fx, "super", "main"));

    // `on-demand`: the submodule goes first.
    let fx = fx.git([
        "-C",
        "super-twin",
        "-c",
        "protocol.file.allow=always",
        "push",
        "-q",
        "--recurse-submodules=on-demand",
        "origin",
        "main",
    ]);
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .recurse_submodules(SubmodulePush::OnDemand),
        )
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    assert_eq!(
        rev(&fx, "sub-server", "main"),
        rev(&fx, "super-ours/sub", "HEAD")
    );
    assert_eq!(
        rev(&fx, "sub-twin-server", "main"),
        rev(&fx, "super-twin/sub", "HEAD")
    );
    assert_eq!(
        rev(&fx, "super-server", "main"),
        rev(&fx, "super-ours", "main")
    );
    // Now everything is on a remote: `check` passes.
    repo.push(
        "origin",
        PushOptions::new()
            .refspec("main")
            .recurse_submodules(SubmodulePush::Check),
    )
    .unwrap();
}

/// `upstream` with `main` and `side` (both ahead of what `ours` and
/// `twin` were cloned from), local commits in both clones.
fn pull_setup() -> Fixture {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main", "upstream"])
        .write("upstream/a.txt", "one\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "first"])
        .git(["clone", "-q", "upstream", "ours"])
        .git(["clone", "-q", "upstream", "twin"])
        .git(["-C", "upstream", "branch", "side"]);
    let fx = commit(fx, "upstream", "u.txt", "upstream main");
    let fx = fx.git(["-C", "upstream", "checkout", "-q", "side"]);
    let fx = commit(fx, "upstream", "s.txt", "upstream side")
        .git(["-C", "upstream", "checkout", "-q", "main"]);
    let fx = commit(fx, "ours", "l.txt", "local");
    commit(fx, "twin", "l.txt", "local")
}

#[test]
fn pull_octopus_like_git() {
    let fx = pull_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let fx = fx.git([
        "-C",
        "twin",
        "pull",
        "-q",
        "--no-rebase",
        "origin",
        "main",
        "side",
    ]);
    let repo = open(&root.join("ours"));
    let outcome = repo
        .pull(
            "origin",
            rgit::PullOptions::new()
                .refspec("main")
                .refspec("side")
                .rebase(false),
        )
        .unwrap();
    assert!(
        matches!(
            outcome,
            rgit::PullOutcome::Merged(rgit::MergeOutcome::Merged { .. })
        ),
        "{outcome:?}"
    );
    let head = |d: &str| text(fx.git_stdout(["-C", d, "log", "-1", "--format=%T %s%n%b"]));
    assert_eq!(head("ours"), head("twin"));
    let parents = |d: &str| text(fx.git_stdout(["-C", d, "log", "-1", "--format=%P"]));
    assert_eq!(parents("ours").split(' ').count(), 3);
    // Several heads cannot be rebased onto.
    let err = repo
        .pull(
            "origin",
            rgit::PullOptions::new()
                .refspec("main")
                .refspec("side")
                .rebase(true),
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "Cannot rebase onto multiple branches.");
}

#[test]
fn pull_rebase_merges_and_interactive_like_git() {
    let fx = pull_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    // A local merge to keep.
    let mut fx = fx;
    for d in ["ours", "twin"] {
        fx = fx.git(["-C", d, "checkout", "-q", "-b", "topic", "HEAD~1"]);
        fx = commit(fx, d, "t.txt", "topic");
        fx = fx.git(["-C", d, "checkout", "-q", "main"]).git([
            "-C",
            d,
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "merge topic",
            "topic",
        ]);
    }
    let fx = fx.git([
        "-C",
        "twin",
        "pull",
        "-q",
        "--rebase=merges",
        "origin",
        "main",
    ]);
    let repo = open(&root.join("ours"));
    let outcome = repo
        .pull(
            "origin",
            rgit::PullOptions::new()
                .refspec("main")
                .rebase_mode(rgit::PullRebase::Merges),
        )
        .unwrap();
    assert!(
        matches!(outcome, rgit::PullOutcome::Rebased(_)),
        "{outcome:?}"
    );
    let log = |d: &str| text(fx.git_stdout(["-C", d, "log", "--graph", "--format=%s %T", "main"]));
    assert_eq!(log("ours"), log("twin"));

    // Interactive: without an editor it is refused; the editor drops
    // the local commits here.
    let err = repo
        .pull(
            "origin",
            rgit::PullOptions::new().rebase_mode(rgit::PullRebase::Interactive),
        )
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    let fx = commit(fx, "ours", "x.txt", "to drop");
    let outcome = repo
        .pull(
            "origin",
            rgit::PullOptions::new()
                .refspec("main")
                .rebase_mode(rgit::PullRebase::Interactive)
                .interactive(
                    Arc::new(|mut todo: rgit::RebaseTodo| {
                        todo.commands_mut().clear();
                        Ok(todo)
                    }),
                    rgit::RebaseCallbacks::new(),
                ),
        )
        .unwrap();
    assert!(
        matches!(outcome, rgit::PullOutcome::Rebased(_)),
        "{outcome:?}"
    );
    assert_eq!(rev(&fx, "ours", "main"), rev(&fx, "upstream", "main"));
}

#[test]
fn pull_autostash_like_git() {
    let fx = pull_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let fx = fx
        .write("ours/l.txt", "dirty\n")
        .write("twin/l.txt", "dirty\n")
        .git([
            "-C",
            "twin",
            "pull",
            "-q",
            "--rebase",
            "--autostash",
            "origin",
            "main",
        ]);
    let repo = open(&root.join("ours"));
    let outcome = repo
        .pull(
            "origin",
            rgit::PullOptions::new()
                .refspec("main")
                .rebase(true)
                .autostash(true),
        )
        .unwrap();
    assert!(
        matches!(outcome, rgit::PullOutcome::Rebased(_)),
        "{outcome:?}"
    );
    let state = |d: &str| {
        (
            text(fx.git_stdout(["-C", d, "status", "--porcelain"])),
            text(fx.git_stdout(["-C", d, "stash", "list"])),
            text(fx.git_stdout(["-C", d, "log", "--format=%s %T"])),
            std::fs::read_to_string(root.join(d).join("l.txt")).unwrap(),
        )
    };
    assert_eq!(state("ours"), state("twin"));
    // Without it a rebase refuses the dirty tree.
    let fx = fx.write("ours/l.txt", "dirty again\n");
    assert!(
        repo.pull(
            "origin",
            rgit::PullOptions::new().refspec("main").rebase(true)
        )
        .is_err()
    );
    drop(fx);
}

#[test]
fn pull_into_unborn_branch_like_git() {
    let fx = pull_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let mut fx = fx;
    for d in ["empty-ours", "empty-twin"] {
        fx = fx
            .git(["init", "-q", "-b", "main", d])
            .write(format!("{d}/new.txt"), "staged\n")
            .git(["-C", d, "add", "new.txt"]);
    }
    let fx = fx.git(["-C", "empty-twin", "pull", "-q", &up, "main"]);
    let repo = open(&root.join("empty-ours"));
    let outcome = repo
        .pull(&up, rgit::PullOptions::new().refspec("main"))
        .unwrap();
    assert_eq!(
        outcome,
        rgit::PullOutcome::Started(repo.rev_parse("main").unwrap())
    );
    let state = |d: &str| {
        (
            text(fx.git_stdout(["-C", d, "status", "--porcelain"])),
            text(fx.git_stdout(["-C", d, "log", "--format=%H %s"])),
            text(fx.git_stdout(["-C", d, "reflog", "--format=%gs"])),
        )
    };
    assert_eq!(state("empty-ours"), state("empty-twin"));
}
