// SPDX-License-Identifier: MIT
//! Remotes, fetch, push and clone (#732) against the reference `git`, with
//! path remotes: the same operation done by git in a twin repository must
//! leave the same refs, configuration and files.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rgit::{
    CloneOptions, Error, FetchOptions, FetchStatus, MessageLevel, Messages, OpenOptions,
    PushOptions, PushStatus, Repository, TagFetch,
};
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
    isolated().open(path).expect("open")
}

/// `upstream` (main with two commits, a tag, a side branch), and two
/// empty repositories `ours` (for rgit) and `twin` (for git).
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
        .git(["-C", "upstream", "tag", "-a", "-m", "release", "v1"])
        .git(["-C", "upstream", "branch", "side", "HEAD~1"])
        .git(["init", "-q", "-b", "main", "ours"])
        .git(["init", "-q", "-b", "main", "twin"])
}

fn refs(fx: &Fixture, dir: &str) -> String {
    text(fx.git_stdout([
        "-C",
        dir,
        "for-each-ref",
        "--format=%(refname) %(objectname) %(symref)",
    ]))
}

fn config(fx: &Fixture, dir: &str, pattern: &str) -> String {
    text(
        fx.git_output(["-C", dir, "config", "--local", "--get-regexp", pattern])
            .stdout,
    )
}

#[derive(Default)]
struct Collect(Mutex<Vec<(MessageLevel, String)>>);

impl Messages for Collect {
    fn message(&self, level: MessageLevel, text: &str) {
        self.0.lock().unwrap().push((level, text.to_owned()));
    }
}

#[test]
fn add_rename_remove_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let fx = fx
        .git(["-C", "twin", "remote", "add", "origin", &up])
        .git(["-C", "twin", "config", "branch.main.remote", "origin"])
        .git([
            "-C",
            "twin",
            "config",
            "branch.main.merge",
            "refs/heads/main",
        ]);
    let repo = open(&root.join("ours"));
    let added = repo.add_remote("origin", &up).unwrap();
    let fx = fx
        .git(["-C", "ours", "config", "branch.main.remote", "origin"])
        .git([
            "-C",
            "ours",
            "config",
            "branch.main.merge",
            "refs/heads/main",
        ]);
    assert_eq!(added.urls, std::slice::from_ref(&up));
    assert_eq!(config(&fx, "ours", "."), config(&fx, "twin", "."));
    assert_eq!(repo.remotes().unwrap(), std::slice::from_ref(&added));
    assert_eq!(repo.remote("origin").unwrap(), added);

    let dup = repo.add_remote("origin", &up).unwrap_err();
    assert_eq!(dup.to_string(), "remote origin already exists.");
    let nested = repo.add_remote("origin/x", &up).unwrap_err();
    assert!(matches!(nested, Error::InvalidArgument { .. }));
    assert_eq!(
        nested.to_string(),
        "remote name 'origin/x' is a subset of existing remote 'origin'"
    );

    // Rename with remote-tracking refs.
    repo.fetch("origin", FetchOptions::new()).unwrap();
    let fx = fx
        .git(["-C", "twin", "fetch", "-q", "origin"])
        .git(["-C", "twin", "remote", "rename", "origin", "upstream"]);
    repo.rename_remote("origin", "upstream").unwrap();
    assert_eq!(config(&fx, "ours", "."), config(&fx, "twin", "."));
    assert_eq!(refs(&fx, "ours"), refs(&fx, "twin"));

    let fx = fx.git(["-C", "twin", "remote", "remove", "upstream"]);
    repo.remove_remote("upstream").unwrap();
    assert_eq!(config(&fx, "ours", "."), config(&fx, "twin", "."));
    assert_eq!(refs(&fx, "ours"), refs(&fx, "twin"));
    assert!(repo.remotes().unwrap().is_empty());
    assert!(matches!(
        repo.remove_remote("upstream"),
        Err(Error::InvalidArgument { .. })
    ));
}

#[test]
fn fetch_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let fx = fx
        .git(["-C", "twin", "remote", "add", "origin", &up])
        .git(["-C", "twin", "fetch", "-q", "origin"]);
    let repo = open(&root.join("ours"));
    repo.add_remote("origin", &up).unwrap();
    let outcome = repo.fetch("origin", FetchOptions::new()).unwrap();
    assert_eq!(refs(&fx, "ours"), refs(&fx, "twin"));
    assert!(!outcome.has_errors());
    assert_eq!(outcome.url, up);
    let main = outcome
        .updates
        .iter()
        .find(|u| {
            u.local
                .as_ref()
                .is_some_and(|l| l == "refs/remotes/origin/main")
        })
        .unwrap();
    assert_eq!(main.status, FetchStatus::NewBranch);
    assert!(
        outcome
            .updates
            .iter()
            .any(|u| u.status == FetchStatus::NewTag)
    );
    assert_eq!(
        std::fs::read(root.join("ours/.git/FETCH_HEAD")).unwrap(),
        std::fs::read(root.join("twin/.git/FETCH_HEAD"))
            .unwrap()
            .into_iter()
            .collect::<Vec<u8>>()
    );

    // A rewritten side branch: rejected without force, then pruned and
    // forced.
    let fx = fx
        .git(["-C", "upstream", "branch", "-f", "side", "HEAD"])
        .git([
            "-C",
            "upstream",
            "commit",
            "-q",
            "--amend",
            "-m",
            "second again",
        ])
        .git(["-C", "upstream", "branch", "-D", "side"]);
    let outcome = repo
        .fetch(
            "origin",
            FetchOptions::new()
                .refspec("refs/heads/main:refs/remotes/origin/main")
                .tags(TagFetch::None),
        )
        .unwrap();
    assert_eq!(
        outcome.updates[0].status,
        FetchStatus::RejectedNonFastForward
    );
    assert!(outcome.has_errors());
    let fx = fx.git(["-C", "twin", "fetch", "-q", "--prune", "origin"]);
    let outcome = repo
        .fetch("origin", FetchOptions::new().prune(true))
        .unwrap();
    assert!(
        outcome
            .updates
            .iter()
            .any(|u| u.status == FetchStatus::Pruned)
    );
    assert!(
        outcome
            .updates
            .iter()
            .any(|u| u.status == FetchStatus::Forced)
    );
    assert_eq!(refs(&fx, "ours"), refs(&fx, "twin"));

    // Errors.
    assert!(matches!(
        repo.fetch("/nonexistent/repository", FetchOptions::new()),
        Err(Error::Network { .. } | Error::Transfer { .. })
    ));
}

#[test]
fn push_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let fx = fx
        .git(["clone", "-q", "--bare", "upstream", "server"])
        .git(["clone", "-q", "--bare", "upstream", "twin-server"])
        .git(["clone", "-q", "server", "ours2"])
        .git(["clone", "-q", "twin-server", "twin2"])
        .write("ours2/c.txt", "three\n")
        .write("twin2/c.txt", "three\n")
        .git(["-C", "ours2", "add", "."])
        .git(["-C", "twin2", "add", "."])
        .git(["-C", "ours2", "commit", "-q", "-m", "third"])
        .git(["-C", "twin2", "commit", "-q", "-m", "third"])
        .git(["-C", "twin2", "push", "-q", "origin", "main"]);
    let repo = open(&root.join("ours2"));
    let remote_messages = Arc::new(Collect::default());
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .remote_messages(remote_messages.clone()),
        )
        .unwrap();
    assert!(!outcome.has_rejections(), "{outcome:?}");
    assert_eq!(outcome.updates.len(), 1);
    assert_eq!(outcome.updates[0].remote, "refs/heads/main");
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    assert_eq!(refs(&fx, "server"), refs(&fx, "twin-server"));
    // The remote-tracking ref followed.
    assert_eq!(
        repo.rev_parse("refs/remotes/origin/main").unwrap(),
        repo.rev_parse("main").unwrap()
    );
    // Up to date now.
    let again = repo
        .push("origin", PushOptions::new().refspec("main"))
        .unwrap();
    assert!(again.is_up_to_date());

    // Somebody else pushes: our next push is rejected, not an error.
    let fx = fx
        .git(["clone", "-q", "server", "other"])
        .write("other/d.txt", "four\n")
        .git(["-C", "other", "add", "."])
        .git(["-C", "other", "commit", "-q", "-m", "fourth"])
        .git(["-C", "other", "push", "-q", "origin", "main"])
        .write("ours2/e.txt", "five\n")
        .git(["-C", "ours2", "add", "."])
        .git(["-C", "ours2", "commit", "-q", "-m", "fifth"]);
    let before = refs(&fx, "server");
    let outcome = repo
        .push("origin", PushOptions::new().refspec("main"))
        .unwrap();
    assert!(outcome.has_rejections());
    assert_eq!(outcome.updates[0].status, PushStatus::RejectedFetchFirst);
    // A lease on our (stale) remote-tracking value fails as well.
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .force_with_lease("main", None),
        )
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::RejectedStale);
    assert_eq!(refs(&fx, "server"), before);
    // Forced, it goes through.
    let outcome = repo
        .push("origin", PushOptions::new().refspec("+main"))
        .unwrap();
    assert_eq!(outcome.updates[0].status, PushStatus::Ok);
    assert!(outcome.updates[0].forced);
    assert_eq!(
        text(fx.git_stdout(["-C", "server", "rev-parse", "main"])),
        text(fx.git_stdout(["-C", "ours2", "rev-parse", "main"]))
    );

    // A deletion and a refspec that names nothing.
    let outcome = repo
        .push("origin", PushOptions::new().refspec(":refs/heads/side"))
        .unwrap();
    assert_eq!(outcome.updates[0].new, None);
    assert!(
        fx.git_output(["-C", "server", "rev-parse", "--verify", "-q", "side"])
            .stdout
            .is_empty()
    );
    let err = repo
        .push("origin", PushOptions::new().refspec("nope"))
        .unwrap_err();
    assert_eq!(err.to_string(), "src refspec nope does not match any");
}

#[test]
fn clone_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let fx = fx
        .write("upstream/.gitattributes", "*.crlf text eol=crlf\n")
        .write("upstream/x.crlf", "a\nb\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "attributes"])
        .git(["clone", "-q", &up, "twin-clone"]);
    let repo = Repository::clone(
        &up,
        root.join("our-clone"),
        CloneOptions::new().open_options(isolated()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-clone"), refs(&fx, "twin-clone"));
    assert_eq!(
        config(&fx, "our-clone", "^(remote|branch)\\."),
        config(&fx, "twin-clone", "^(remote|branch)\\.")
    );
    assert_eq!(
        text(fx.git_stdout(["-C", "our-clone", "symbolic-ref", "HEAD"])),
        "refs/heads/main\n"
    );
    assert!(
        fx.git_stdout(["-C", "our-clone", "status", "--porcelain"])
            .is_empty()
    );
    assert_eq!(
        std::fs::read(root.join("our-clone/x.crlf")).unwrap(),
        b"a\r\nb\r\n"
    );
    assert_eq!(
        std::fs::read(root.join("our-clone/b.txt")).unwrap(),
        std::fs::read(root.join("twin-clone/b.txt")).unwrap()
    );
    assert_eq!(
        repo.head().unwrap().id(),
        Some(repo.rev_parse("main").unwrap())
    );

    // Bare.
    let fx = fx.git(["clone", "-q", "--bare", &up, "twin-bare.git"]);
    Repository::clone(
        &up,
        root.join("our-bare.git"),
        CloneOptions::new().bare(true).open_options(isolated()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-bare.git"), refs(&fx, "twin-bare.git"));
    assert_eq!(
        text(fx.git_stdout(["-C", "our-bare.git", "symbolic-ref", "HEAD"])),
        "refs/heads/main\n"
    );

    // A branch, shallow (through file:// so the depth is honoured), no
    // checkout.
    let url = format!("file://{up}");
    let fx = fx.git([
        "clone",
        "-q",
        "--depth",
        "1",
        "--branch",
        "side",
        "--no-checkout",
        &url,
        "twin-shallow",
    ]);
    Repository::clone(
        &url,
        root.join("our-shallow"),
        CloneOptions::new()
            .depth(1)
            .branch("side")
            .no_checkout(true)
            .open_options(isolated()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-shallow"), refs(&fx, "twin-shallow"));
    assert_eq!(
        std::fs::read(root.join("our-shallow/.git/shallow")).unwrap(),
        std::fs::read(root.join("twin-shallow/.git/shallow")).unwrap()
    );
    assert!(!root.join("our-shallow/a.txt").exists());

    // Errors.
    let err = Repository::clone(
        &up,
        root.join("our-clone"),
        CloneOptions::new().open_options(isolated()),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Create { .. }));
    let err = Repository::clone(
        &up,
        root.join("no-branch"),
        CloneOptions::new().branch("nope").open_options(isolated()),
    )
    .unwrap_err();
    assert!(matches!(err, Error::ReferenceNotFound { .. }));
}

#[test]
fn clone_options_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let url = format!("file://{up}");
    let fx = fx
        .git(["-C", "upstream", "config", "uploadpack.allowfilter", "true"])
        .git(["clone", "-q", "--depth", "1", &url, "twin-depth"])
        .git(["clone", "-q", "--reference", &up, &url, "twin-ref"])
        .git(["clone", "-q", "--shared", &up, "twin-shared"])
        .git([
            "clone",
            "-q",
            "--filter=blob:none",
            "--no-checkout",
            &url,
            "twin-filter",
        ]);
    let iso = isolated;

    // A shallow clone without a branch: only the remote HEAD's branch.
    Repository::clone(
        &url,
        root.join("our-depth"),
        CloneOptions::new().depth(1).open_options(iso()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-depth"), refs(&fx, "twin-depth"));
    assert_eq!(
        config(&fx, "our-depth", "^(remote|branch)\\."),
        config(&fx, "twin-depth", "^(remote|branch)\\.")
    );
    assert_eq!(
        std::fs::read(root.join("our-depth/.git/shallow")).unwrap(),
        std::fs::read(root.join("twin-depth/.git/shallow")).unwrap()
    );

    // --reference: the objects stay in the reference repository.
    let repo = Repository::clone(
        &url,
        root.join("our-ref"),
        CloneOptions::new().reference(&up).open_options(iso()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-ref"), refs(&fx, "twin-ref"));
    assert_eq!(
        std::fs::read(root.join("our-ref/.git/objects/info/alternates")).unwrap(),
        std::fs::read(root.join("twin-ref/.git/objects/info/alternates")).unwrap()
    );
    assert!(repo.head().unwrap().id().is_some());
    assert!(
        fx.git_stdout(["-C", "our-ref", "status", "--porcelain"])
            .is_empty()
    );

    // --shared of a local path.
    Repository::clone(
        &up,
        root.join("our-shared"),
        CloneOptions::new().shared(true).open_options(iso()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-shared"), refs(&fx, "twin-shared"));
    assert_eq!(
        std::fs::read(root.join("our-shared/.git/objects/info/alternates")).unwrap(),
        std::fs::read(root.join("twin-shared/.git/objects/info/alternates")).unwrap()
    );

    // --reference --dissociate: every object copied, no alternates left.
    Repository::clone(
        &url,
        root.join("our-dissociate"),
        CloneOptions::new()
            .reference(&up)
            .dissociate(true)
            .open_options(iso()),
    )
    .unwrap();
    assert!(
        !root
            .join("our-dissociate/.git/objects/info/alternates")
            .exists()
    );
    fx.git_stdout(["-C", "our-dissociate", "fsck", "--connectivity-only"]);

    // --filter: a promisor remote with the filter.
    Repository::clone(
        &url,
        root.join("our-filter"),
        CloneOptions::new()
            .filter("blob:none")
            .no_checkout(true)
            .open_options(iso()),
    )
    .unwrap();
    assert_eq!(refs(&fx, "our-filter"), refs(&fx, "twin-filter"));
    assert_eq!(
        config(
            &fx,
            "our-filter",
            "^(remote|branch|core\\.repositoryformat)"
        ),
        config(
            &fx,
            "twin-filter",
            "^(remote|branch|core\\.repositoryformat)"
        )
    );
    let count = |dir: &str| {
        text(fx.git_stdout([
            "-C",
            dir,
            "rev-list",
            "--objects",
            "--all",
            "--missing=print",
        ]))
    };
    assert_eq!(count("our-filter"), count("twin-filter"));

    let err = Repository::clone(
        &url,
        root.join("bad-filter"),
        CloneOptions::new().filter("nonsense").open_options(iso()),
    )
    .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }));
}

#[test]
fn ls_remote_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let up = root.join("upstream").display().to_string();
    let ours = open(&root.join("ours"));
    let show = |refs: Vec<rgit::RemoteReference>| {
        let mut out = String::new();
        for r in refs {
            if let Some(t) = &r.symref_target {
                out.push_str(&format!("ref: {t}\t{}\n", r.name));
            }
            out.push_str(&format!("{}\t{}\n", r.id, r.name));
            if let Some(p) = r.peeled {
                out.push_str(&format!("{p}\t{}^{{}}\n", r.name));
            }
        }
        out
    };
    let all = ours.ls_remote(&up, rgit::LsRemoteOptions::new()).unwrap();
    assert_eq!(
        show(all),
        text(fx.git_stdout(["-C", "ours", "ls-remote", "--symref", &up]))
    );
    let tags = ours
        .ls_remote(&up, rgit::LsRemoteOptions::new().tags(true))
        .unwrap();
    assert_eq!(
        show(tags),
        text(fx.git_stdout(["-C", "ours", "ls-remote", "--tags", &up]))
    );
    let fx = fx.git(["-C", "ours", "remote", "add", "origin", &up]);
    let main = ours
        .ls_remote("origin", rgit::LsRemoteOptions::new().pattern("main"))
        .unwrap();
    assert_eq!(
        show(main),
        text(fx.git_stdout(["-C", "ours", "ls-remote", "origin", "main"]))
    );
    assert!(
        ours.ls_remote(
            &root.join("missing").display().to_string(),
            rgit::LsRemoteOptions::new()
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn push_follow_tags_and_pre_push_like_git() {
    use std::os::unix::fs::PermissionsExt;
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let fx = fx
        .git(["clone", "-q", "--bare", "upstream", "server"])
        .git(["clone", "-q", "--bare", "upstream", "twin-server"])
        .git(["clone", "-q", "server", "ours2"])
        .git(["clone", "-q", "twin-server", "twin2"]);
    let fx = ["ours2", "twin2"].iter().fold(fx, |fx, d| {
        fx.write(format!("{d}/c.txt"), "three\n")
            .git(["-C", d, "add", "."])
            .git(["-C", d, "commit", "-q", "-m", "third"])
            .git(["-C", d, "tag", "-a", "-m", "two", "v2"])
            .git(["-C", d, "tag", "light"])
    });
    let fx = fx.git([
        "-C",
        "twin2",
        "push",
        "-q",
        "--follow-tags",
        "origin",
        "main",
    ]);
    let repo = open(&root.join("ours2"));

    // A pre-push hook that refuses: nothing is sent.
    let hook = root.join("ours2/.git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\necho \"args $1 $2\"\ncat\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = refs(&fx, "server");
    let err = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .follow_tags(true)
                .run_hooks(true),
        )
        .unwrap_err();
    let Error::HookFailed {
        hook: name, output, ..
    } = err
    else {
        panic!("{err:?}");
    };
    assert_eq!(name, "pre-push");
    let main = text(fx.git_stdout(["-C", "ours2", "rev-parse", "main"]));
    let old = text(fx.git_stdout(["-C", "server", "rev-parse", "main"]));
    let tag = text(fx.git_stdout(["-C", "ours2", "rev-parse", "v2"]));
    let zero = "0".repeat(40);
    let output = output.to_string();
    assert!(output.starts_with("args origin "), "{output}");
    assert!(output.contains(&format!(
        "refs/heads/main {} refs/heads/main {}\n",
        main.trim(),
        old.trim()
    )));
    assert!(output.contains(&format!(
        "refs/tags/v2 {} refs/tags/v2 {zero}\n",
        tag.trim()
    )));
    assert_eq!(refs(&fx, "server"), before);

    // Without the hook: main and the annotated tag go, like git's.
    std::fs::remove_file(&hook).unwrap();
    let outcome = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("main")
                .follow_tags(true)
                .run_hooks(true),
        )
        .unwrap();
    assert_eq!(outcome.updates.len(), 2, "{outcome:?}");
    assert_eq!(refs(&fx, "server"), refs(&fx, "twin-server"));
}

#[test]
fn pull_like_git() {
    let fx = setup();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let fx = fx
        .git(["clone", "-q", "upstream", "ours3"])
        .git(["clone", "-q", "upstream", "twin3"])
        .write("upstream/u.txt", "upstream\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "upstream change"]);
    let repo = isolated()
        .config_override("user.name", Some("A U Thor"))
        .config_override("user.email", Some("author@example.com"))
        .open(root.join("ours3"))
        .unwrap();

    // A fast-forward.
    let fx = fx.git(["-C", "twin3", "pull", "-q", "--no-rebase", "origin"]);
    let outcome = repo
        .pull("origin", rgit::PullOptions::new().rebase(false))
        .unwrap();
    assert!(
        matches!(
            outcome,
            rgit::PullOutcome::Merged(rgit::MergeOutcome::FastForward { .. })
        ),
        "{outcome:?}"
    );
    assert_eq!(refs(&fx, "ours3"), refs(&fx, "twin3"));
    assert!(
        fx.git_stdout(["-C", "ours3", "status", "--porcelain"])
            .is_empty()
    );

    // A real merge: the message git writes.
    let fx = ["ours3", "twin3"]
        .iter()
        .fold(fx, |fx, d| {
            fx.write(format!("{d}/local.txt"), "local\n")
                .git(["-C", d, "add", "."])
                .git(["-C", d, "commit", "-q", "-m", "local"])
        })
        .write("upstream/v.txt", "again\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "upstream again"])
        .git(["-C", "twin3", "pull", "-q", "--no-rebase", "origin"]);
    let outcome = repo
        .pull("origin", rgit::PullOptions::new().rebase(false))
        .unwrap();
    assert!(
        matches!(
            outcome,
            rgit::PullOutcome::Merged(rgit::MergeOutcome::Merged { .. })
        ),
        "{outcome:?}"
    );
    let show = |d: &str| text(fx.git_stdout(["-C", d, "log", "-1", "--format=%s%n%T%n%P"]));
    let (ours, twin) = (show("ours3"), show("twin3"));
    let line = |s: &str, i: usize| s.lines().nth(i).unwrap_or("").to_owned();
    assert_eq!(line(&ours, 0), line(&twin, 0));
    assert_eq!(line(&ours, 1), line(&twin, 1));

    // A rebase onto the next upstream commit.
    let fx = fx
        .write("upstream/w.txt", "third\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "upstream third"])
        .write("ours3/mine.txt", "mine\n")
        .git(["-C", "ours3", "add", "."])
        .git(["-C", "ours3", "commit", "-q", "-m", "mine"])
        .write("twin3/mine.txt", "mine\n")
        .git(["-C", "twin3", "add", "."])
        .git(["-C", "twin3", "commit", "-q", "-m", "mine"])
        .git(["-C", "twin3", "pull", "-q", "--rebase", "origin"]);
    let outcome = repo
        .pull("origin", rgit::PullOptions::new().rebase(true))
        .unwrap();
    assert!(
        matches!(
            outcome,
            rgit::PullOutcome::Rebased(rgit::RebaseOutcome::Rebased { .. })
        ),
        "{outcome:?}"
    );
    let subjects = |d: &str| text(fx.git_stdout(["-C", d, "log", "--format=%s %T"]));
    assert_eq!(subjects("ours3"), subjects("twin3"));

    // Nothing to merge: a refspec that names no branch of the remote.
    let err = repo
        .pull(
            "origin",
            rgit::PullOptions::new()
                .refspec("refs/heads/nope")
                .rebase(false),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Transfer { .. } | Error::Refused { .. }),
        "{err:?}"
    );
}
