// SPDX-License-Identifier: MIT
//! `Repository::cherry_pick_tree` and `Repository::replay` against the
//! reference `git`: the same trees as `git cherry-pick` and, with fixed
//! identities and dates, the same commit ids as `git cherry-pick` and
//! `git rebase` in a work tree.

use std::path::PathBuf;
use std::process::Command;

use rgit::{
    Cancel, Error, ObjectId, OpenOptions, PickTreeOptions, ReplayOptions, Repository, Signature,
    Time,
};
use rgit_difftest::Fixture;

const COMMITTER_TIME: i64 = 1_800_000_000;

struct Env {
    // Keeps the temporary directory alive.
    _fx: Fixture,
    git: PathBuf,
    home: PathBuf,
    work: PathBuf,
    repo: Repository,
    clock: std::cell::Cell<i64>,
}

fn committer() -> Signature {
    Signature::new("Cee Committer", "cee@example.com").with_time(Time {
        seconds: COMMITTER_TIME,
        offset_minutes: 0,
    })
}

impl Env {
    fn new() -> Option<Env> {
        let fx = Fixture::new();
        if fx.is_skipped() {
            return None;
        }
        let git = fx.reference_git().to_path_buf();
        let home = fx.home_dir();
        let work = fx.work_dir().join("w");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env {
            git,
            home,
            work: work.clone(),
            repo: {
                // The repository is created below; open it afterwards.
                let init = Command::new(fx.reference_git())
                    .args(["init", "-q", "-b", "main"])
                    .arg(&work)
                    .env("HOME", fx.home_dir())
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .status()
                    .unwrap();
                assert!(init.success());
                OpenOptions::isolated().open(&work).unwrap()
            },
            _fx: fx,
            clock: std::cell::Cell::new(1_700_000_000),
        };
        Some(env)
    }

    fn command(&self, committer_time: i64) -> Command {
        let mut cmd = Command::new(&self.git);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("GIT_EDITOR", "true")
            .env("GIT_COMMITTER_NAME", "Cee Committer")
            .env("GIT_COMMITTER_EMAIL", "cee@example.com")
            .env("GIT_COMMITTER_DATE", format!("{committer_time} +0000"))
            .env("GIT_AUTHOR_NAME", "Ay Author")
            .env("GIT_AUTHOR_EMAIL", "ay@example.com")
            .env("GIT_AUTHOR_DATE", format!("{} +0000", self.clock.get()))
            .current_dir(&self.work);
        cmd
    }

    /// Runs git; returns (success, stdout).
    fn try_git(&self, args: &[&str]) -> (bool, String) {
        let out = self.command(COMMITTER_TIME).args(args).output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
        )
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.command(COMMITTER_TIME).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
    }

    fn write(&self, path: &str, text: &str) {
        let p = self.work.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// Commits the work tree on the current branch with a new author date.
    fn commit(&self, message: &str) -> ObjectId {
        self.clock.set(self.clock.get() + 100);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        self.id("HEAD")
    }

    fn id(&self, rev: &str) -> ObjectId {
        self.git(&["rev-parse", rev]).parse().unwrap()
    }

    fn reset_to(&self, rev: &str) {
        self.git(&["checkout", "-q", "-f", "--detach", rev]);
        self.git(&["clean", "-qfdx"]);
    }

    fn tree_of(&self, rev: &str) -> String {
        self.git(&["rev-parse", &format!("{rev}^{{tree}}")])
    }
}

/// A base with a ten-line file and one more file; `main` and `topic`
/// start there.
fn base(env: &Env) {
    let lines: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    env.write("a.txt", &lines);
    env.write("b.txt", "bee\n");
    env.commit("base");
}

fn skip_or(env: Option<Env>) -> Option<Env> {
    if env.is_none() {
        eprintln!("no reference git: skipped");
    }
    env
}

#[test]
fn clean_pick_matches_git() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    base(&env);
    env.git(&["branch", "topic"]);
    // main changes the top of a.txt, topic the bottom and adds a file.
    let text = std::fs::read_to_string(env.work.join("a.txt")).unwrap();
    env.write("a.txt", &text.replace("line 1\n", "line one\n"));
    env.commit("main change");
    env.git(&["checkout", "-q", "topic"]);
    env.write("a.txt", &text.replace("line 10\n", "line ten\n"));
    env.write("dir/new.txt", "new\n");
    let picked = env.commit("topic change");

    env.reset_to("main");
    let main = env.id("main");
    env.git(&["cherry-pick", &picked.to_string()]);
    let git_tree = env.tree_of("HEAD");
    let git_commit = env.id("HEAD");

    let out = env
        .repo
        .cherry_pick_tree(&picked, &main, &PickTreeOptions::new())
        .unwrap();
    assert!(out.is_clean());
    assert_eq!(out.tree.to_string(), git_tree);

    // A one-commit replay is `git cherry-pick` with the same identities
    // (the committer date is fixed in the environment).
    let replay = env
        .repo
        .replay(&[picked], &main, &ReplayOptions::new(committer()))
        .unwrap();
    assert!(replay.is_complete());
    assert_eq!(replay.tip, git_commit);
    assert_eq!(replay.replayed.len(), 1);
}

#[test]
fn merge_commit_needs_and_uses_mainline() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    base(&env);
    let root = env.id("HEAD");
    env.git(&["checkout", "-q", "-b", "side"]);
    env.write("side.txt", "side\n");
    env.commit("side work");
    env.git(&["checkout", "-q", "main"]);
    env.write("main.txt", "main\n");
    env.commit("main work");
    env.git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
    let merge = env.id("HEAD");

    // The target: the base commit plus an unrelated change.
    env.reset_to(&root.to_string());
    env.write("b.txt", "bee two\n");
    let target = env.commit("target");

    let none = env
        .repo
        .cherry_pick_tree(&merge, &target, &PickTreeOptions::new());
    assert!(
        matches!(none, Err(Error::InvalidArgument { .. })),
        "{none:?}"
    );
    let far = env
        .repo
        .cherry_pick_tree(&merge, &target, &PickTreeOptions::new().mainline(3));
    assert!(matches!(far, Err(Error::InvalidArgument { .. })), "{far:?}");
    let plain = env
        .repo
        .cherry_pick_tree(&root, &target, &PickTreeOptions::new().mainline(1));
    assert!(
        matches!(plain, Err(Error::InvalidArgument { .. })),
        "{plain:?}"
    );

    for m in ["1", "2"] {
        env.reset_to(&target.to_string());
        env.git(&["cherry-pick", "-m", m, &merge.to_string()]);
        let git_tree = env.tree_of("HEAD");
        let out = env
            .repo
            .cherry_pick_tree(
                &merge,
                &target,
                &PickTreeOptions::new().mainline(m.parse().unwrap()),
            )
            .unwrap();
        assert!(out.is_clean());
        assert_eq!(out.tree.to_string(), git_tree, "-m {m}");
    }
}

/// Builds a conflict: both branches change line 5 of a.txt differently.
fn conflicting(env: &Env) -> (ObjectId, ObjectId) {
    base(env);
    env.git(&["branch", "topic"]);
    let text = std::fs::read_to_string(env.work.join("a.txt")).unwrap();
    env.write("a.txt", &text.replace("line 5\n", "line five (main)\n"));
    env.write("b.txt", "bee main\n");
    let main = env.commit("main edits");
    env.git(&["checkout", "-q", "topic"]);
    env.write("a.txt", &text.replace("line 5\n", "line five (topic)\n"));
    env.write("b.txt", "bee topic\n");
    env.write("c.txt", "clean\n");
    let topic = env.commit("topic edits, with a (subject)");
    (main, topic)
}

fn unmerged_paths(env: &Env) -> Vec<String> {
    let mut paths: Vec<String> = env
        .git(&["ls-files", "-u"])
        .lines()
        .map(|l| l.split('\t').nth(1).unwrap().to_owned())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

#[test]
fn conflicting_pick_matches_git_markers() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let (main, topic) = conflicting(&env);
    for style in ["merge", "diff3"] {
        env.git(&["config", "merge.conflictStyle", style]);
        // A fresh handle reads the configuration of the repository.
        let repo = OpenOptions::isolated().open(&env.work).unwrap();
        env.reset_to(&main.to_string());
        let (ok, _) = env.try_git(&["cherry-pick", &topic.to_string()]);
        assert!(!ok, "the pick must conflict");
        let git_paths = unmerged_paths(&env);
        assert_eq!(git_paths, ["a.txt", "b.txt"]);

        let out = repo
            .cherry_pick_tree(&topic, &main, &PickTreeOptions::new())
            .unwrap();
        let mut paths: Vec<String> = out.conflicts.iter().map(|c| c.path.to_string()).collect();
        paths.sort();
        assert_eq!(paths, git_paths, "{style}");
        for path in &git_paths {
            let ours = std::fs::read(env.work.join(path)).unwrap();
            let spec = format!("{}:{path}", out.tree);
            let theirs = Command::new(&env.git)
                .args(["cat-file", "blob", &spec])
                .current_dir(&env.work)
                .output()
                .unwrap()
                .stdout;
            assert_eq!(
                String::from_utf8_lossy(&theirs),
                String::from_utf8_lossy(&ours),
                "{style}: {path}"
            );
        }
        // The clean file merged as well.
        assert_eq!(
            std::fs::read_to_string(env.work.join("c.txt")).unwrap(),
            "clean\n"
        );
        env.git(&["cherry-pick", "--abort"]);
    }
}

#[test]
fn strategy_option_theirs_matches_git() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let (main, topic) = conflicting(&env);
    env.reset_to(&main.to_string());
    env.git(&["cherry-pick", "-X", "theirs", &topic.to_string()]);
    let out = env
        .repo
        .cherry_pick_tree(
            &topic,
            &main,
            &PickTreeOptions::new().strategy_option("theirs"),
        )
        .unwrap();
    assert!(out.is_clean());
    assert_eq!(out.tree.to_string(), env.tree_of("HEAD"));
    let bad = env.repo.cherry_pick_tree(
        &topic,
        &main,
        &PickTreeOptions::new().strategy_option("bogus"),
    );
    assert!(matches!(bad, Err(Error::Unsupported { .. })), "{bad:?}");
}

#[test]
fn root_commit_picks_against_the_empty_tree() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    base(&env);
    let root = env.id("HEAD");
    env.git(&["checkout", "-q", "--orphan", "other"]);
    env.git(&["rm", "-rfq", "."]);
    env.write("o.txt", "other\n");
    env.commit("other root");
    let other = env.id("HEAD");
    env.reset_to(&root.to_string());
    env.git(&["cherry-pick", &other.to_string()]);
    let out = env
        .repo
        .cherry_pick_tree(&other, &root, &PickTreeOptions::new())
        .unwrap();
    assert!(out.is_clean());
    assert_eq!(out.tree.to_string(), env.tree_of("HEAD"));
}

/// Five commits on `topic` (touching different parts), `main` moved on.
fn five(env: &Env) -> Vec<ObjectId> {
    base(env);
    env.git(&["branch", "topic"]);
    env.write("m.txt", "main moved\n");
    env.commit("main moves");
    env.git(&["checkout", "-q", "topic"]);
    let mut commits = Vec::new();
    for i in 1..=5 {
        let text = std::fs::read_to_string(env.work.join("a.txt")).unwrap();
        env.write(
            "a.txt",
            &text.replace(&format!("line {i}\n"), &format!("LINE {i}\n")),
        );
        env.write(&format!("f{i}.txt"), &format!("file {i}\n"));
        commits.push(env.commit(&format!("topic {i}\n\nbody of {i}\n")));
    }
    commits
}

#[test]
fn five_commit_rebase_gives_the_same_commit_ids() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let commits = five(&env);
    let main = env.id("main");
    env.git(&["rebase", "-q", "main"]);
    let git_log: Vec<String> = env
        .git(&["rev-list", "--reverse", "main..HEAD"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(git_log.len(), 5);

    let out = env
        .repo
        .replay(&commits, &main, &ReplayOptions::new(committer()))
        .unwrap();
    assert!(out.is_complete());
    let ours: Vec<String> = out
        .replayed
        .iter()
        .map(|r| r.new.unwrap().to_string())
        .collect();
    assert_eq!(ours, git_log);
    assert_eq!(out.tip.to_string(), env.id("HEAD").to_string());
    // No reference moved: the branch is where git left it.
    assert_eq!(env.id("topic").to_string(), out.tip.to_string());
}

#[test]
fn commit_that_becomes_empty_is_dropped() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    base(&env);
    env.git(&["branch", "topic"]);
    // main makes the same change topic's first commit makes.
    env.write("b.txt", "same change\n");
    env.commit("main: same change");
    env.git(&["checkout", "-q", "topic"]);
    env.write("b.txt", "same change\n");
    let first = env.commit("topic: same change");
    env.write("x.txt", "extra\n");
    let second = env.commit("topic: extra");
    let main = env.id("main");

    env.git(&["rebase", "-q", "main"]);
    let git_log: Vec<String> = env
        .git(&["rev-list", "--reverse", "main..HEAD"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(git_log.len(), 1, "git drops the empty commit");

    let out = env
        .repo
        .replay(&[first, second], &main, &ReplayOptions::new(committer()))
        .unwrap();
    assert!(out.is_complete());
    assert_eq!(out.replayed[0].new, None);
    assert_eq!(out.replayed[1].new.unwrap().to_string(), git_log[0]);
    assert_eq!(out.tip.to_string(), git_log[0]);

    // With keep_empty the first commit is written, as `--empty=keep`.
    env.reset_to("topic@{1}");
    env.git(&["checkout", "-q", "-B", "topic2", &second.to_string()]);
    env.git(&[
        "rebase",
        "-q",
        "--reapply-cherry-picks",
        "--empty=keep",
        "main",
    ]);
    let kept: Vec<String> = env
        .git(&["rev-list", "--reverse", "main..HEAD"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(kept.len(), 2);
    let out = env
        .repo
        .replay(
            &[first, second],
            &main,
            &ReplayOptions::new(committer()).keep_empty(true),
        )
        .unwrap();
    let ours: Vec<String> = out
        .replayed
        .iter()
        .map(|r| r.new.unwrap().to_string())
        .collect();
    assert_eq!(ours, kept);
}

#[test]
fn commit_that_was_empty_is_kept() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    base(&env);
    env.git(&["branch", "topic"]);
    env.write("m.txt", "main moved\n");
    env.commit("main moves");
    env.git(&["checkout", "-q", "topic"]);
    let empty = env.commit("topic: empty on purpose");
    env.write("y.txt", "y\n");
    let second = env.commit("topic: y");
    let main = env.id("main");
    env.git(&["rebase", "-q", "main"]);
    let git_log: Vec<String> = env
        .git(&["rev-list", "--reverse", "main..HEAD"])
        .lines()
        .map(str::to_owned)
        .collect();
    let out = env
        .repo
        .replay(&[empty, second], &main, &ReplayOptions::new(committer()))
        .unwrap();
    let ours: Vec<String> = out
        .replayed
        .iter()
        .filter_map(|r| r.new.map(|n| n.to_string()))
        .collect();
    assert_eq!(ours, git_log);
}

#[test]
fn replay_stops_at_the_first_conflict() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    base(&env);
    env.git(&["branch", "topic"]);
    env.write("b.txt", "bee main\n");
    env.commit("main edits b");
    env.git(&["checkout", "-q", "topic"]);
    env.write("ok.txt", "fine\n");
    let one = env.commit("topic: fine");
    env.write("b.txt", "bee topic\n");
    let two = env.commit("topic: conflicting");
    env.write("z.txt", "never reached\n");
    let three = env.commit("topic: after");
    let main = env.id("main");

    let out = env
        .repo
        .replay(&[one, two, three], &main, &ReplayOptions::new(committer()))
        .unwrap();
    assert!(!out.is_complete());
    let conflict = out.conflict.as_ref().unwrap();
    assert_eq!(conflict.commit, two);
    assert_eq!(conflict.conflicts.len(), 1);
    assert_eq!(conflict.conflicts[0].path, "b.txt");
    assert_eq!(out.replayed.len(), 1);
    // The tip is the one commit written so far, on top of main.
    let written = out.replayed[0].new.unwrap();
    assert_eq!(out.tip, written);
    assert_eq!(env.repo.find_commit(&written).unwrap().parents, vec![main]);

    // git stops at the same commit.
    env.git(&["checkout", "-q", "topic"]);
    let (ok, _) = env.try_git(&["rebase", "-q", "main"]);
    assert!(!ok);
    assert_eq!(unmerged_paths(&env), ["b.txt"]);
    assert_eq!(env.id("REBASE_HEAD"), two);
    assert_eq!(env.id("HEAD").to_string(), out.tip.to_string());
    env.git(&["rebase", "--abort"]);
}

#[test]
fn cancel_stops_before_the_next_commit() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let commits = five(&env);
    let main = env.id("main");
    let cancel = Cancel::new();
    cancel.cancel();
    let out = env.repo.replay(
        &commits,
        &main,
        &ReplayOptions::new(committer()).cancel(cancel.clone()),
    );
    assert!(matches!(out, Err(Error::Cancelled)), "{out:?}");
    let pick =
        env.repo
            .cherry_pick_tree(&commits[0], &main, &PickTreeOptions::new().cancel(cancel));
    assert!(matches!(pick, Err(Error::Cancelled)), "{pick:?}");
}

#[test]
fn committer_needs_a_name_and_a_time() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let commits = five(&env);
    let main = env.id("main");
    let no_time = Signature::new("Cee", "cee@example.com");
    let out = env
        .repo
        .replay(&commits, &main, &ReplayOptions::new(no_time));
    assert!(matches!(out, Err(Error::InvalidArgument { .. })), "{out:?}");
}

#[test]
fn replay_touches_no_reference_and_no_index() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let commits = five(&env);
    let main = env.id("main");
    let refs_before = env.git(&["for-each-ref"]);
    let index = env.work.join(".git/index");
    let index_before = std::fs::read(&index).unwrap();
    env.repo
        .replay(&commits, &main, &ReplayOptions::new(committer()))
        .unwrap();
    assert_eq!(env.git(&["for-each-ref"]), refs_before);
    assert_eq!(std::fs::read(&index).unwrap(), index_before);
}

#[test]
fn types_are_send() {
    fn send<T: Send>() {}
    send::<PickTreeOptions>();
    send::<rgit::PickTree>();
    send::<ReplayOptions>();
    send::<rgit::ReplayOutcome>();
    send::<rgit::Replayed>();
    send::<rgit::ReplayConflict>();
}

#[test]
fn replay_signs_with_the_configured_ssh_key() {
    let Some(env) = skip_or(Env::new()) else {
        return;
    };
    let dir = env.home.join("keys");
    std::fs::create_dir_all(&dir).unwrap();
    let key = dir.join("key");
    let made = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "cee@example.com",
            "-f",
        ])
        .arg(&key)
        .output();
    let Ok(made) = made else {
        eprintln!("no ssh-keygen: skipped");
        return;
    };
    assert!(made.status.success());
    let pubkey = std::fs::read_to_string(dir.join("key.pub")).unwrap();
    let allowed = dir.join("allowed");
    std::fs::write(&allowed, format!("cee@example.com {pubkey}")).unwrap();

    let commits = five(&env);
    let main = env.id("main");
    env.git(&["config", "gpg.format", "ssh"]);
    env.git(&["config", "user.signingkey", key.to_str().unwrap()]);
    env.git(&[
        "config",
        "gpg.ssh.allowedSignersFile",
        allowed.to_str().unwrap(),
    ]);
    let repo = OpenOptions::isolated().open(&env.work).unwrap();

    let plain = repo
        .replay(&commits, &main, &ReplayOptions::new(committer()))
        .unwrap();
    let (ok, _) = env.try_git(&["verify-commit", &plain.tip.to_string()]);
    assert!(!ok, "unsigned replay must not verify");

    let out = repo
        .replay(
            &commits,
            &main,
            &ReplayOptions::new(committer()).sign_with_key(None),
        )
        .unwrap();
    assert!(out.is_complete());
    for r in &out.replayed {
        let id = r.new.unwrap().to_string();
        let (ok, _) = env.try_git(&["verify-commit", &id]);
        assert!(ok, "{id} is not signed");
    }
    // The signature does not change the trees or the parents.
    assert_eq!(
        env.tree_of(&out.tip.to_string()),
        env.tree_of(&plain.tip.to_string())
    );

    // commit.gpgSign is read only on request.
    env.git(&["config", "commit.gpgsign", "true"]);
    let repo = OpenOptions::isolated().open(&env.work).unwrap();
    let off = repo
        .replay(&commits, &main, &ReplayOptions::new(committer()))
        .unwrap();
    assert!(!env.try_git(&["verify-commit", &off.tip.to_string()]).0);
    let on = repo
        .replay(
            &commits,
            &main,
            &ReplayOptions::new(committer()).config_signing(true),
        )
        .unwrap();
    assert!(env.try_git(&["verify-commit", &on.tip.to_string()]).0);

    // A callback wins and its failure is reported.
    let failing: rgit::ReplaySigner = std::sync::Arc::new(|_| Err("no way".to_owned()));
    let err = repo.replay(
        &commits,
        &main,
        &ReplayOptions::new(committer()).sign(failing),
    );
    assert!(matches!(err, Err(Error::Refused { .. })), "{err:?}");
}
