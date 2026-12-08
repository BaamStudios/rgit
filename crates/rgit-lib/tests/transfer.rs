// SPDX-License-Identifier: MIT
//! The transfer features of library wave 8 against the reference `git`:
//! `--force-if-includes`, signed pushes, `push.negotiate`,
//! `--recurse-submodules` for push, and the pull modes.

use std::path::Path;
use std::sync::Arc;

use rgit::{Error, OpenOptions, PushOptions, PushStatus, Repository, SubmodulePush};
use rgit_difftest::Fixture;

/// [`OpenOptions::isolated`] with the `PATH` of the process (and
/// `SYSTEMROOT` on Windows): the local transport runs `git-upload-pack` and
/// `git-receive-pack` from it. A POSIX shell finds them in its default
/// search path when there is no `PATH`; the shell of Git for Windows does
/// not.
fn isolated() -> OpenOptions {
    let mut options = OpenOptions::isolated();
    for name in ["PATH", "SYSTEMROOT"] {
        if let Some(value) = std::env::var_os(name) {
            options = options.env_var(name, value);
        }
    }
    options
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

fn open(path: &Path) -> Repository {
    isolated()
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

fn refs(fx: &Fixture, dir: &str) -> String {
    text(fx.git_stdout([
        "-C",
        dir,
        "for-each-ref",
        "--format=%(refname) %(objectname) %(symref)",
    ]))
}

fn local_config(fx: &Fixture, dir: &str, pattern: &str) -> String {
    text(
        fx.git_output(["-C", dir, "config", "--local", "--get-regexp", pattern])
            .stdout,
    )
}

#[test]
fn clone_mirror_revision_separate_git_dir_like_git() {
    let fx = setup()
        .git([
            "-C", "upstream", "tag", "-a", "-m", "release", "v1", "HEAD~1",
        ])
        .git(["-C", "upstream", "branch", "side", "HEAD~1"]);
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let open_options = || isolated().config_override("protocol.file.allow", Some("always"));
    let clone_options = || rgit::CloneOptions::new().open_options(open_options());

    // --mirror
    let fx = fx.git(["clone", "-q", "--mirror", &up, "mirror-twin"]);
    Repository::clone(&up, root.join("mirror-ours"), clone_options().mirror(true)).unwrap();
    assert_eq!(refs(&fx, "mirror-ours"), refs(&fx, "mirror-twin"));
    assert_eq!(
        local_config(&fx, "mirror-ours", "^remote\\."),
        local_config(&fx, "mirror-twin", "^remote\\.")
    );
    assert_eq!(
        local_config(&fx, "mirror-ours", "^core\\.bare"),
        local_config(&fx, "mirror-twin", "^core\\.bare")
    );

    // --revision
    let fx = fx.git(["clone", "-q", "--revision", "refs/tags/v1", &up, "rev-twin"]);
    Repository::clone(
        &up,
        root.join("rev-ours"),
        clone_options().revision("refs/tags/v1"),
    )
    .unwrap();
    assert_eq!(refs(&fx, "rev-ours"), refs(&fx, "rev-twin"));
    assert_eq!(rev(&fx, "rev-ours", "HEAD"), rev(&fx, "rev-twin", "HEAD"));
    assert_eq!(
        local_config(&fx, "rev-ours", "^remote\\."),
        local_config(&fx, "rev-twin", "^remote\\.")
    );
    let err = Repository::clone(
        &up,
        root.join("rev-bad"),
        clone_options().revision("main").branch("main"),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "options '--revision' and '--branch' cannot be used together"
    );

    // --separate-git-dir
    let fx = fx.git([
        "clone",
        "-q",
        "--separate-git-dir",
        "sep-twin.git",
        &up,
        "sep-twin",
    ]);
    let repo = Repository::clone(
        &up,
        root.join("sep-ours"),
        clone_options().separate_git_dir(root.join("sep-ours.git")),
    )
    .unwrap();
    assert_eq!(repo.work_dir(), Some(root.join("sep-ours").as_path()));
    // The `.git` file names the real path as git writes it (no `\\?\`
    // prefix, slashes on Windows).
    let gitfile = std::fs::read_to_string(root.join("sep-ours/.git")).unwrap();
    let twin = std::fs::read_to_string(root.join("sep-twin/.git")).unwrap();
    assert_eq!(gitfile.replace("sep-ours", "sep-twin"), twin);
    assert_eq!(refs(&fx, "sep-ours"), refs(&fx, "sep-twin"));
    assert_eq!(
        text(fx.git_stdout(["-C", "sep-ours", "status", "--porcelain"])),
        text(fx.git_stdout(["-C", "sep-twin", "status", "--porcelain"]))
    );
    assert!(
        !root
            .join("sep-ours.git/config")
            .read_to_string_ok()
            .contains("worktree")
    );
}

trait ReadOk {
    fn read_to_string_ok(&self) -> String;
}

impl ReadOk for std::path::PathBuf {
    fn read_to_string_ok(&self) -> String {
        std::fs::read_to_string(self).unwrap_or_default()
    }
}

#[test]
fn clone_cleanup_local_copy_and_sparse_like_git() {
    let fx = setup()
        .write("upstream/dir/inner.txt", "inner\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "dir"]);
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let clone_options = || rgit::CloneOptions::new().open_options(isolated());

    // A failure removes the new directory again.
    let err = Repository::clone(
        &root.join("nothing-here").display().to_string(),
        root.join("failed"),
        clone_options(),
    );
    assert!(err.is_err());
    assert!(!root.join("failed").exists());
    // An empty directory that existed stays (empty).
    std::fs::create_dir(root.join("kept")).unwrap();
    let err = Repository::clone(
        &root.join("nothing-here").display().to_string(),
        root.join("kept"),
        clone_options(),
    );
    assert!(err.is_err());
    assert!(root.join("kept").is_dir());
    assert_eq!(std::fs::read_dir(root.join("kept")).unwrap().count(), 0);

    // A local clone hard-links the object files.
    let fx = fx.git(["-C", "upstream", "gc", "-q"]);
    let repo = Repository::clone(&up, root.join("local-ours"), clone_options()).unwrap();
    let pack_dir = repo.git_dir().join("objects/pack");
    let _pack = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "pack"))
        .expect("a pack")
        .path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert!(std::fs::metadata(&_pack).unwrap().nlink() > 1);
    }
    let fx = fx.git(["clone", "-q", &up, "local-twin"]);
    assert_eq!(refs(&fx, "local-ours"), refs(&fx, "local-twin"));

    // --sparse: the top level files only.
    let fx = fx.git(["clone", "-q", "--sparse", &up, "sparse-twin"]);
    Repository::clone(&up, root.join("sparse-ours"), clone_options().sparse(true)).unwrap();
    for f in ["a.txt", "b.txt", "dir/inner.txt"] {
        assert_eq!(
            root.join("sparse-ours").join(f).exists(),
            root.join("sparse-twin").join(f).exists(),
            "{f}"
        );
    }
    assert_eq!(
        text(fx.git_stdout(["-C", "sparse-ours", "ls-files", "-t"])),
        text(fx.git_stdout(["-C", "sparse-twin", "ls-files", "-t"]))
    );
    assert_eq!(
        std::fs::read_to_string(root.join("sparse-ours/.git/config.worktree")).unwrap(),
        std::fs::read_to_string(root.join("sparse-twin/.git/config.worktree")).unwrap()
    );
    assert_eq!(
        local_config(&fx, "sparse-ours", "^extensions\\."),
        local_config(&fx, "sparse-twin", "^extensions\\.")
    );
    assert_eq!(
        std::fs::read(root.join("sparse-ours/.git/info/sparse-checkout")).unwrap(),
        std::fs::read(root.join("sparse-twin/.git/info/sparse-checkout")).unwrap()
    );
}

#[test]
fn clone_bundle_uri_like_git() {
    let fx = setup().git([
        "-C",
        "upstream",
        "bundle",
        "create",
        "../all.bundle",
        "--all",
    ]);
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = format!("file://{}", root.join("upstream").display());
    let bundle = root.join("all.bundle").display().to_string();
    let fx = fx.git([
        "-c",
        "protocol.file.allow=always",
        "clone",
        "-q",
        "--bundle-uri",
        &bundle,
        &up,
        "bundle-twin",
    ]);
    Repository::clone(
        &up,
        root.join("bundle-ours"),
        rgit::CloneOptions::new()
            .open_options(isolated().config_override("protocol.file.allow", Some("always")))
            .bundle_uri(&bundle),
    )
    .unwrap();
    assert_eq!(refs(&fx, "bundle-ours"), refs(&fx, "bundle-twin"));
}

/// `leaf` inside `mid` inside `top` (each with one commit more).
fn nested_setup() -> Fixture {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main", "leaf"])
        .write("leaf/l.txt", "leaf\n")
        .git(["-C", "leaf", "add", "."])
        .git(["-C", "leaf", "commit", "-q", "-m", "leaf"])
        .git(["init", "-q", "-b", "main", "mid"])
        .write("mid/m.txt", "mid\n")
        .git(["-C", "mid", "add", "."])
        .git(["-C", "mid", "commit", "-q", "-m", "mid"])
        .git(["init", "-q", "-b", "main", "top"])
        .write("top/t.txt", "top\n")
        .git(["-C", "top", "add", "."])
        .git(["-C", "top", "commit", "-q", "-m", "top"]);
    let root = fx.work_dir();
    let leaf = root.join("leaf").display().to_string();
    let mid = root.join("mid").display().to_string();
    fx.git([
        "-C",
        "mid",
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        &leaf,
        "leaf",
    ])
    .git(["-C", "mid", "commit", "-q", "-m", "add leaf"])
    .git([
        "-C",
        "top",
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        &mid,
        "mid",
    ])
    .git(["-C", "top", "commit", "-q", "-m", "add mid"])
}

fn sub_state(fx: &Fixture, dir: &str) -> String {
    text(fx.git_stdout(["-C", dir, "submodule", "status", "--recursive"]))
}

#[test]
fn clone_recurse_submodules_and_foreach_like_git() {
    let fx = nested_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let top = root.join("top").display().to_string();
    let fx = fx.git([
        "-c",
        "protocol.file.allow=always",
        "clone",
        "-q",
        "--recurse-submodules",
        &top,
        "rec-twin",
    ]);
    let repo = Repository::clone(
        &top,
        root.join("rec-ours"),
        rgit::CloneOptions::new()
            .open_options(isolated().config_override("protocol.file.allow", Some("always")))
            .recurse_submodules(true),
    )
    .unwrap();
    assert_eq!(sub_state(&fx, "rec-ours"), sub_state(&fx, "rec-twin"));
    assert_eq!(
        local_config(&fx, "rec-ours", "^submodule\\."),
        local_config(&fx, "rec-twin", "^submodule\\.")
    );
    assert!(root.join("rec-ours/mid/leaf/l.txt").is_file());

    // foreach, recursive: git's order and variables.
    let git = text(fx.git_stdout([
        "-C",
        "rec-twin",
        "submodule",
        "foreach",
        "--quiet",
        "--recursive",
        "echo $name $sm_path $displaypath $sha1",
    ]));
    let mut ours = String::new();
    repo.submodule_foreach(true, &mut |v, _sub| {
        ours.push_str(&format!(
            "{} {} {} {}\n",
            v.name, v.sm_path, v.display_path, v.recorded
        ));
        Ok(())
    })
    .unwrap();
    assert_eq!(ours, git);
}

#[test]
fn submodule_update_modes_like_git() {
    let fx = nested_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let top = root.join("top").display().to_string();
    let mut fx = fx;
    for d in ["ours", "twin"] {
        fx = fx.git([
            "-c",
            "protocol.file.allow=always",
            "clone",
            "-q",
            "--recurse-submodules",
            &top,
            d,
        ]);
        // A local commit on a branch in `mid`.
        fx = fx.git(["-C", &format!("{d}/mid"), "checkout", "-q", "-b", "work"]);
        fx = commit(fx, &format!("{d}/mid"), "w.txt", "work");
    }
    // Upstream `mid` moves on; `top` records it.
    let fx = commit(fx, "mid", "n.txt", "mid next")
        .git(["-C", "top/mid", "pull", "-q", "origin", "main"])
        .git(["-C", "top", "commit", "-q", "-am", "move mid"]);
    let fx = fx
        .git([
            "-C",
            "ours",
            "pull",
            "-q",
            "--no-recurse-submodules",
            "origin",
            "main",
        ])
        .git([
            "-C",
            "twin",
            "pull",
            "-q",
            "--no-recurse-submodules",
            "origin",
            "main",
        ])
        .git([
            "-C",
            "twin",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "-q",
            "--rebase",
        ]);
    let repo = open(&root.join("ours"));
    let ident = isolated()
        .config_override("protocol.file.allow", Some("always"))
        .config_override("user.name", Some("A U Thor"))
        .config_override("user.email", Some("author@example.com"));
    repo.submodule_update(
        rgit::SubmoduleUpdateOptions::new()
            .mode(rgit::SubmoduleUpdateMode::Rebase)
            .open_options(ident),
    )
    .unwrap();
    let log = |d: &str| text(fx.git_stdout(["-C", d, "log", "--format=%s %T", "work"]));
    assert_eq!(log("ours/mid"), log("twin/mid"));

    // `!command` only through the callback.
    let fx = fx
        .git(["-C", "ours", "config", "submodule.mid.update", "!true"])
        .git(["-C", "ours/mid", "checkout", "-q", "--detach", "HEAD~2"]);
    let err = repo
        .submodule_update(rgit::SubmoduleUpdateOptions::new().open_options(isolated()))
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err:?}");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    repo.submodule_update(
        rgit::SubmoduleUpdateOptions::new()
            .open_options(isolated())
            .command(Arc::new(move |dir, command, commit| {
                seen2
                    .lock()
                    .unwrap()
                    .push((dir.to_path_buf(), command.to_owned(), commit));
                Ok(())
            })),
    )
    .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1, "true");
    assert_eq!(seen[0].2.to_hex(), rev(&fx, "ours", "HEAD:mid"));
}

#[test]
fn submodule_remote_sync_deinit_like_git() {
    let fx = nested_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let top = root.join("top").display().to_string();
    let mut fx = fx;
    for d in ["ours", "twin"] {
        fx = fx.git([
            "-c",
            "protocol.file.allow=always",
            "clone",
            "-q",
            "--recurse-submodules",
            &top,
            d,
        ]);
    }
    // --remote: `mid` moved on upstream, `top` does not record it.
    let fx = commit(fx, "mid", "r.txt", "mid remote").git([
        "-C",
        "twin",
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "update",
        "-q",
        "--remote",
        "mid",
    ]);
    let repo = open(&root.join("ours"));
    repo.submodule_update(
        rgit::SubmoduleUpdateOptions::new()
            .remote(true)
            .path("mid")
            .open_options(isolated().config_override("protocol.file.allow", Some("always"))),
    )
    .unwrap();
    assert_eq!(rev(&fx, "ours/mid", "HEAD"), rev(&fx, "mid", "main"));
    assert_eq!(rev(&fx, "twin/mid", "HEAD"), rev(&fx, "mid", "main"));

    // sync: .gitmodules names a new URL.
    let moved = root.join("mid-moved").display().to_string();
    let mut fx = fx;
    for d in ["ours", "twin"] {
        fx = fx.git([
            "-C",
            d,
            "config",
            "-f",
            ".gitmodules",
            "submodule.mid.url",
            &moved,
        ]);
    }
    let fx = fx.git(["-C", "twin", "submodule", "sync", "-q", "--recursive"]);
    let synced = repo.submodule_sync(&[], true).unwrap();
    assert_eq!(synced, ["mid", "mid/leaf"]);
    assert_eq!(
        local_config(&fx, "ours", "^submodule\\."),
        local_config(&fx, "twin", "^submodule\\.")
    );
    assert_eq!(
        local_config(&fx, "ours/mid", "^remote\\."),
        local_config(&fx, "twin/mid", "^remote\\.")
    );

    // deinit: refused with local changes, then forced.
    let fx = fx
        .write("ours/mid/m.txt", "changed\n")
        .write("twin/mid/m.txt", "changed\n");
    let err = repo.submodule_deinit(&["mid"], false).unwrap_err();
    assert!(matches!(err, Error::Refused { .. }), "{err:?}");
    let fx = fx.git(["-C", "twin", "submodule", "deinit", "-q", "-f", "mid"]);
    repo.submodule_deinit(&["mid"], true).unwrap();
    assert_eq!(
        local_config(&fx, "ours", "^submodule\\."),
        local_config(&fx, "twin", "^submodule\\.")
    );
    assert_eq!(sub_state(&fx, "ours"), sub_state(&fx, "twin"));
    assert_eq!(std::fs::read_dir(root.join("ours/mid")).unwrap().count(), 0);
}

#[test]
fn legacy_remote_files_like_git() {
    let fx = Fixture::new()
        .git(["init", "-q", "ours"])
        .git(["init", "-q", "twin"]);
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let mut fx = fx;
    for d in ["ours", "twin"] {
        fx = fx
            .write(
                format!("{d}/.git/remotes/old"),
                "URL: ../up\nPull: refs/heads/main:refs/heads/origin\nPush: refs/heads/main:refs/heads/main\n",
            )
            .write(format!("{d}/.git/branches/br"), "../up#main\n");
    }
    let fx = fx
        .git(["-C", "twin", "remote", "rename", "old", "old"])
        .git(["-C", "twin", "remote", "rename", "br", "br"]);
    let repo = open(&root.join("ours"));
    assert!(repo.remotes().unwrap().is_empty());
    let old = repo.remote("old").unwrap();
    assert_eq!(old.legacy_file, Some(repo.git_dir().join("remotes/old")));
    assert_eq!(old.urls, ["../up"]);
    assert!(repo.remove_remote("br").is_err());
    repo.rename_remote("old", "old").unwrap();
    assert!(matches!(
        repo.rename_remote("br", "br2"),
        Err(Error::Refused { .. })
    ));
    repo.rename_remote("br", "br").unwrap();
    assert_eq!(
        local_config(&fx, "ours", "^remote\\."),
        local_config(&fx, "twin", "^remote\\.")
    );
    for f in ["remotes/old", "branches/br"] {
        assert!(!root.join("ours/.git").join(f).exists(), "{f}");
        assert!(!root.join("twin/.git").join(f).exists(), "{f}");
    }
    assert_eq!(repo.remote("br").unwrap().legacy_file, None);
}

#[test]
fn submodule_path_config_like_git() {
    let fx = nested_setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let top = root.join("top").display().to_string();
    let mut fx = fx;
    for d in ["ours", "twin"] {
        fx = fx
            .git(["clone", "-q", &top, d])
            .git(["-C", d, "config", "core.repositoryformatversion", "1"])
            .git(["-C", d, "config", "extensions.submodulePathConfig", "true"]);
    }
    let fx = fx.git([
        "-C",
        "twin",
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "update",
        "--init",
        "-q",
    ]);
    open(&root.join("ours"))
        .submodule_update(
            rgit::SubmoduleUpdateOptions::new()
                .init(true)
                .open_options(isolated().config_override("protocol.file.allow", Some("always"))),
        )
        .unwrap();
    assert_eq!(
        local_config(&fx, "ours", "^submodule\\."),
        local_config(&fx, "twin", "^submodule\\.")
    );
    assert_eq!(sub_state(&fx, "ours"), sub_state(&fx, "twin"));
    assert!(root.join("ours/.git/modules/mid/HEAD").is_file());
}
