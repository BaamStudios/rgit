// SPDX-License-Identifier: MIT
//! What follows a rewrite or a conflict, against the reference `git`
//! (#587): notes copied and `post-rewrite` after a rebase of either back
//! end, rerere after conflicted merges, picks, rebases and `am`, an `am`
//! session through `continue_operation`, and the pick callbacks of a
//! cherry-pick `--continue`. Author, committer and dates are the same
//! on both sides, so the commits must have the same ids.

use std::path::{Path, PathBuf};

use rgit::{
    AmOptions, AmOutcome, MapEnv, MergeOptions, OpenOptions, PickOptions, Repository,
    SequenceOutcome,
};
#[cfg(unix)]
use rgit::{PickCallbacks, RebaseCallbacks, RebaseOptions};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

/// A copy of the fixture's work tree next to it (`../lib`).
fn copy(fx: &Fixture) -> PathBuf {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &target);
            } else if e.file_name().to_string_lossy().ends_with(".lock") {
                // A lock of git's detached auto maintenance, still running.
            } else if let Err(err) = std::fs::copy(e.path(), &target) {
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
            }
        }
    }
    let to = fx.work_dir().parent().unwrap().join("lib");
    let _ = std::fs::remove_dir_all(&to);
    walk(&fx.work_dir(), &to);
    to
}

/// The library on `dir`, with the identities and the clock of the
/// fixture.
fn open(fx: &Fixture, dir: &Path) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let env = MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("HOME", home.to_str().unwrap()),
        ("GIT_AUTHOR_NAME", AUTHOR_NAME),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
        ("GIT_AUTHOR_DATE", &date),
        ("GIT_COMMITTER_NAME", COMMITTER_NAME),
        ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
        ("GIT_COMMITTER_DATE", &date),
        ("TZ", "UTC"),
    ]);
    OpenOptions::new().environment(env).open(dir).unwrap()
}

/// What git prints (and whether it succeeds) on both sides.
fn both(fx: &Fixture, args: &[&str]) -> [(bool, Vec<u8>); 2] {
    let mut lib = vec!["-C", "../lib"];
    lib.extend_from_slice(args);
    let a = fx.git_output(lib);
    let b = fx.git_output(args.to_vec());
    [
        (a.status.success(), a.stdout),
        (b.status.success(), b.stdout),
    ]
}

fn in_lib(fx: &Fixture, args: &[&str]) {
    let mut all = vec!["-C", "../lib"];
    all.extend_from_slice(args);
    let out = fx.git_output(all);
    assert!(out.status.success(), "git {args:?}");
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read(dir.join(rel))
        .ok()
        .map(|d| String::from_utf8(d).unwrap())
}

/// The same commits, refs, index, files and state on both sides.
fn assert_same(fx: &Fixture, lib: &Path, state_files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %s %an %ad %cn %cd%n%B"][..],
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        &["rev-parse", "HEAD"],
        &["ls-files", "-s"],
        &["status", "--porcelain"],
        &["symbolic-ref", "-q", "HEAD"],
        &["log", "-g", "--format=%H %gs", "HEAD"],
    ] {
        let [(lo, lib), (go, git)] = both(fx, args);
        assert_eq!(
            (lo, String::from_utf8_lossy(&lib)),
            (go, String::from_utf8_lossy(&git)),
            "git {args:?}"
        );
    }
    let git = fx.work_dir();
    for f in state_files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// The rr-cache (file names and contents) and `MERGE_RR` of `dir`.
fn rr_state(dir: &Path) -> Vec<(String, Option<String>)> {
    let mut out = vec![("MERGE_RR".to_owned(), read(dir, ".git/MERGE_RR"))];
    let cache = dir.join(".git/rr-cache");
    let mut ids: Vec<_> = std::fs::read_dir(&cache)
        .map(|r| r.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    ids.sort();
    for id in ids {
        let mut files: Vec<_> = std::fs::read_dir(cache.join(&id))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        files.sort();
        for f in files {
            let rel = format!(
                ".git/rr-cache/{}/{}",
                id.to_string_lossy(),
                f.to_string_lossy()
            );
            out.push((rel.clone(), read(dir, &rel)));
        }
    }
    out
}

fn same_rerere(fx: &Fixture, lib: &Path) {
    assert_eq!(rr_state(lib), rr_state(&fx.work_dir()));
    assert!(rr_state(lib).len() > 1, "nothing recorded");
}

const HOOK: &str =
    "#!/bin/sh\necho \"post-rewrite $*\" >> .git/rewrite.log\ncat >> .git/rewrite.log\n";

/// `main` and `topic` fork from `base`; the second topic commit conflicts
/// with `main` when `conflict`. The topic commits have notes, which a
/// rewrite copies (`notes.rewriteRef`); rerere is on.
fn chain(conflict: bool) -> Fixture {
    let second = if conflict {
        "1\n2\n3 topic\n"
    } else {
        "1\n2\n3\n"
    };
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .git(["config", "notes.rewriteRef", "refs/notes/commits"])
        .git(["config", "rerere.enabled", "true"])
        .write_executable(".git/hooks/post-rewrite", HOOK)
        .write("a.txt", "1\n2\n3\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["branch", "topic"])
        .write("a.txt", "1\n2\n3 main\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("f0.txt", "one\n")
        .git(["add", "f0.txt"])
        .git(["commit", "-q", "-m", "topic one"])
        .tick()
        .git(["notes", "add", "-m", "note one"])
        .tick()
        .write("a.txt", second)
        .write("f1.txt", "two\n")
        .git(["add", "a.txt", "f1.txt"])
        .git(["commit", "-q", "-m", "topic two"])
        .tick()
        .git(["notes", "add", "-m", "note two"])
        .tick()
}

fn resolve(fx: Fixture, lib: &Path) -> Fixture {
    std::fs::write(lib.join("a.txt"), "1\n2\n3 both\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    fx.write("a.txt", "1\n2\n3 both\n").git(["add", "a.txt"])
}

#[cfg(unix)]
fn notes(fx: &Fixture) {
    let [l, g] = both(fx, &["log", "--format=%H %N", "refs/notes/commits"]);
    assert_eq!(l, g, "notes commits");
    let [l, g] = both(fx, &["notes", "list"]);
    assert_eq!(l, g, "notes");
}

#[cfg(unix)]
#[test]
fn rebase_copies_notes_and_runs_post_rewrite_like_git() {
    for apply in [false, true] {
        let fx = chain(false);
        if fx.is_skipped() {
            return;
        }
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let callbacks = RebaseCallbacks::new().run_hooks(true);
        repo.rebase(
            &RebaseOptions::new("main")
                .apply_backend(apply)
                .callbacks(callbacks),
        )
        .unwrap();
        let mut args = vec!["rebase", "-q"];
        if apply {
            args.push("--apply");
        }
        args.push("main");
        let fx = fx.git(args);
        assert!(read(&lib, ".git/rewrite.log").is_some(), "no hook ran");
        assert_same(&fx, &lib, &[".git/rewrite.log"]);
        notes(&fx);
    }
}

#[cfg(unix)]
#[test]
fn rebase_after_a_stop_copies_notes_like_git() {
    for apply in [false, true] {
        let fx = chain(true);
        if fx.is_skipped() {
            return;
        }
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let callbacks = RebaseCallbacks::new().run_hooks(true);
        repo.rebase(
            &RebaseOptions::new("main")
                .apply_backend(apply)
                .callbacks(callbacks.clone()),
        )
        .unwrap();
        let mut args = vec!["rebase", "-q"];
        if apply {
            args.push("--apply");
        }
        args.push("main");
        let fx = may_fail(fx, &args);
        same_rerere(&fx, &lib);
        let fx = resolve(fx, &lib);
        let outcome = repo.continue_operation_with(&callbacks).unwrap();
        assert!(
            matches!(outcome, SequenceOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let fx = fx.env("GIT_EDITOR", "true").git(["rebase", "--continue"]);
        assert!(read(&lib, ".git/rewrite.log").is_some(), "no hook ran");
        assert_same(&fx, &lib, &["a.txt", ".git/rewrite.log"]);
        notes(&fx);
        same_rerere(&fx, &lib);
    }
}

/// Runs git, which may stop (a conflict).
fn may_fail(fx: Fixture, args: &[&str]) -> Fixture {
    let _ = fx.git_output(args.to_vec());
    fx
}

#[test]
fn merge_records_and_replays_with_rerere_like_git() {
    let fx = chain(true);
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["switch", "-q", "main"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo.merge("topic", &MergeOptions::new()).unwrap();
    assert!(!matches!(outcome, rgit::MergeOutcome::Merged { .. }));
    let fx = may_fail(fx, &["merge", "-q", "topic"]);
    same_rerere(&fx, &lib);

    let fx = resolve(fx, &lib);
    repo.continue_operation().unwrap();
    let fx = fx.env("GIT_EDITOR", "true").git(["merge", "--continue"]);
    assert_same(&fx, &lib, &["a.txt"]);
    same_rerere(&fx, &lib);

    // The same conflict again: the resolution is replayed.
    in_lib(&fx, &["reset", "-q", "--hard", "HEAD^"]);
    let fx = fx.git(["reset", "-q", "--hard", "HEAD^"]).tick();
    let repo = open(&fx, &lib);
    repo.merge("topic", &MergeOptions::new()).unwrap();
    let fx = may_fail(fx, &["merge", "-q", "topic"]);
    assert_eq!(read(&lib, "a.txt"), Some("1\n2\n3 both\n".to_owned()));
    assert_eq!(read(&lib, "a.txt"), read(&fx.work_dir(), "a.txt"));
    let [l, g] = both(&fx, &["ls-files", "-s"]);
    assert_eq!(l, g);
    same_rerere(&fx, &lib);
}

#[test]
fn pick_and_am_record_with_rerere_like_git() {
    // cherry-pick
    let fx = chain(true);
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["switch", "-q", "main"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let two = repo.rev_parse("topic").unwrap();
    repo.cherry_pick(&[two], &PickOptions::new()).unwrap();
    let fx = may_fail(fx, &["cherry-pick", "topic"]);
    same_rerere(&fx, &lib);

    // am -3
    let fx = chain(true);
    let mbox = fx.git_stdout(["format-patch", "--stdout", "main..topic"]);
    let fx = fx.git(["switch", "-q", "main"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo.am(&mbox, &AmOptions::new().three_way(true)).unwrap();
    assert!(
        matches!(outcome, AmOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    let path = fx.work_dir().parent().unwrap().join("series.mbox");
    std::fs::write(&path, &mbox).unwrap();
    let fx = may_fail(fx, &["am", "-q", "-3", path.to_str().unwrap()]);
    same_rerere(&fx, &lib);

    // continue_operation goes on with the am session.
    let fx = resolve(fx, &lib);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let fx = fx.git(["am", "-q", "--continue"]);
    assert_same(&fx, &lib, &["a.txt", "f1.txt"]);
    same_rerere(&fx, &lib);
}

#[test]
fn continue_and_skip_operation_go_on_with_am() {
    let fx = chain(true);
    if fx.is_skipped() {
        return;
    }
    let mbox = fx.git_stdout(["format-patch", "--stdout", "main..topic"]);
    let fx = fx.git(["switch", "-q", "main"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo.am(&mbox, &AmOptions::new()).unwrap();
    assert!(matches!(outcome, AmOutcome::Failed { patch: 2, .. }));
    // Nothing added: the session stops again, as `git am --continue`.
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(
            outcome,
            SequenceOutcome::Am {
                outcome: AmOutcome::Empty { patch: 2, .. }
            }
        ),
        "{outcome:?}"
    );
    let outcome = repo.skip_operation_with(&AmOptions::new()).unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let path = fx.work_dir().parent().unwrap().join("series.mbox");
    std::fs::write(&path, &mbox).unwrap();
    let fx = may_fail(fx, &["am", "-q", path.to_str().unwrap()]);
    let fx = may_fail(fx, &["am", "-q", "--continue"]).git(["am", "-q", "--skip"]);
    assert_same(&fx, &lib, &["a.txt", "f0.txt"]);
}

#[cfg(unix)]
#[test]
fn pick_continue_with_callbacks_like_git() {
    let fx = chain(true);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["switch", "-q", "main"])
        .write_executable("../editor.sh", "#!/bin/sh\nprintf 'Edited.\\n' >> \"$1\"\n");
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let one = repo.rev_parse("topic~1").unwrap();
    let two = repo.rev_parse("topic").unwrap();
    // A sequence with an editor: `topic two` stops, `topic one` follows.
    let keep = PickOptions::new().edit(|_| None);
    repo.cherry_pick(&[two, one], &keep).unwrap();
    let editor = fx.work_dir().parent().unwrap().join("editor.sh");
    let fx = fx.env("GIT_EDITOR", editor.to_str().unwrap());
    let fx = may_fail(fx, &["cherry-pick", "-e", "topic", "topic~1"]);
    let fx = resolve(fx, &lib);
    let callbacks = PickCallbacks::new().edit(|request| {
        // git's editor file has the comment template after a blank line;
        // the script appends below it.
        let mut m = request.message.to_vec();
        if !m.contains(&b'#') {
            m.push(b'\n');
        }
        m.extend_from_slice(b"Edited.\n");
        Some(m)
    });
    let outcome = repo.continue_operation_with(&callbacks).unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let fx = fx.git(["cherry-pick", "--continue"]);
    assert_same(&fx, &lib, &["a.txt", "f0.txt", "f1.txt"]);
    let [l, g] = both(&fx, &["log", "--format=%B", "-2"]);
    assert_eq!(l, g);

    // Signing: the commit of the stopped pick and the rest are signed.
    let fx = fx.tick();
    let repo = open(&fx, &lib);
    in_lib(&fx, &["reset", "-q", "--hard", "main@{2}"]);
    repo.cherry_pick(&[two, one], &PickOptions::new()).unwrap();
    std::fs::write(lib.join("a.txt"), "1\n2\n3 both\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let signed =
        PickCallbacks::new().sign(|_| Ok(b"-----BEGIN SIG-----\nx\n-----END SIG-----\n".to_vec()));
    repo.continue_operation_with(&signed).unwrap();
    for rev in ["HEAD", "HEAD^"] {
        let out = fx.git_stdout(["-C", "../lib", "cat-file", "commit", rev]);
        assert!(
            String::from_utf8_lossy(&out).contains("gpgsig -----BEGIN SIG-----"),
            "{rev}"
        );
    }
}
