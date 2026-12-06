// SPDX-License-Identifier: MIT
//! `Repository::status` beyond the plain entries, against the reference
//! `git`: renames, the upstream with ahead/behind, the operation in
//! progress and what changed inside submodules (#726).

use rgit::{
    AheadBehind, Change, IgnoreSubmodules, InProgress, OpenOptions, Renames, Repository, State,
    StatusOptions, SubmoduleStatus,
};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

/// A repository with two commits on `main` and one on `side`.
fn base() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "alpha\nbeta\ngamma\ndelta\nepsilon\n")
        .write("dir/b.txt", "one\ntwo\nthree\nfour\nfive\nsix\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .git(["branch", "side"])
        .write("c.txt", "c\n")
        .git(["add", "c.txt"])
        .git(["commit", "-q", "-m", "second"])
        .tick()
}

/// The entries as the tokens of `git status --porcelain -z`: `XY path`,
/// followed by the old path of a rename.
fn porcelain_tokens(repo: &Repository, options: StatusOptions) -> Vec<String> {
    let mut out = Vec::new();
    for e in repo.status(options).expect("status").entries {
        out.push(format!("{} {}", String::from_utf8_lossy(&e.code()), e.path));
        if let Some(from) = e.source.as_ref().or(e.worktree_source.as_ref()) {
            out.push(from.path.to_string());
        }
    }
    out
}

fn git_tokens(fx: &Fixture, args: &[&str]) -> Vec<String> {
    let mut all = vec!["status", "--porcelain", "-z"];
    all.extend_from_slice(args);
    text(fx.git_stdout(all))
        .split_terminator('\0')
        .map(str::to_string)
        .collect()
}

#[test]
fn staged_and_work_tree_renames_like_git() {
    let fx = base()
        // A staged rename with an edit.
        .git(["mv", "dir/b.txt", "moved.txt"])
        .write("moved.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\n")
        .git(["add", "moved.txt"])
        // A work tree rename: deleted, reappearing at an intent-to-add path.
        .remove("a.txt")
        .write("renamed-a.txt", "alpha\nbeta\ngamma\ndelta\nepsilon\n")
        .git(["add", "-N", "renamed-a.txt"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let with = StatusOptions::new().renames(Renames::FromConfig);
    assert_eq!(porcelain_tokens(&repo, with.clone()), git_tokens(&fx, &[]));
    assert_eq!(
        porcelain_tokens(&repo, StatusOptions::new()),
        git_tokens(&fx, &["--no-renames"])
    );

    let status = repo.status(with).unwrap();
    let moved = status
        .entries
        .iter()
        .find(|e| e.path == "moved.txt")
        .unwrap();
    assert!(matches!(
        moved.state,
        State::Tracked {
            index: Change::Renamed,
            ..
        }
    ));
    let source = moved.source.as_ref().unwrap();
    assert_eq!(source.path, "dir/b.txt");
    assert!(source.similarity > 50 && source.similarity < 100);

    // `status.renames=false` turns it off, `Renames::On` back on.
    let fx = fx.git(["config", "status.renames", "false"]);
    let repo = open(&fx);
    assert_eq!(
        porcelain_tokens(&repo, StatusOptions::new().renames(Renames::FromConfig)),
        git_tokens(&fx, &[])
    );
    assert_eq!(
        porcelain_tokens(&repo, StatusOptions::new().renames(Renames::On)),
        git_tokens(&fx, &["-M"])
    );
}

/// `# branch.ab +<ahead> -<behind>` of `git status --porcelain=v2 --branch`.
fn git_ahead_behind(fx: &Fixture) -> Option<(usize, usize)> {
    let out = text(fx.git_stdout(["status", "--porcelain=v2", "--branch"]));
    let line = out.lines().find_map(|l| l.strip_prefix("# branch.ab "))?;
    let (a, b) = line.split_once(' ')?;
    Some((
        a.trim_start_matches('+').parse().ok()?,
        b.trim_start_matches('-').parse().ok()?,
    ))
}

#[test]
fn upstream_and_ahead_behind_like_git() {
    let fx = base()
        .git(["switch", "-q", "side"])
        .write("s.txt", "s\n")
        .git(["add", "s.txt"])
        .git(["commit", "-q", "-m", "on side"])
        .tick()
        .write("t.txt", "t\n")
        .git(["add", "t.txt"])
        .git(["commit", "-q", "-m", "more on side"])
        .git(["switch", "-q", "main"])
        .git(["branch", "--set-upstream-to=side"]);
    if fx.is_skipped() {
        return;
    }
    let status = open(&fx).status(StatusOptions::new()).unwrap();
    let up = status.upstream().expect("an upstream");
    assert_eq!(up.name, "refs/heads/side");
    assert_eq!(up.shorthand, "side");
    let (ahead, behind) = git_ahead_behind(&fx).expect("git counts");
    assert_eq!(up.ahead_behind, AheadBehind::Counts { ahead, behind });
    assert_eq!((ahead, behind), (1, 2));
    assert_eq!(status.branch().upstream.as_ref(), Some(up));

    let quick = open(&fx)
        .status(StatusOptions::new().ahead_behind(false))
        .unwrap();
    assert_eq!(
        quick.upstream().unwrap().ahead_behind,
        AheadBehind::Different
    );

    // The upstream branch is deleted: gone.
    let fx = fx.git(["branch", "-q", "-D", "side"]);
    let status = open(&fx).status(StatusOptions::new()).unwrap();
    assert_eq!(status.upstream().unwrap().ahead_behind, AheadBehind::Gone);
    assert!(text(fx.git_stdout(["status", "--short", "--branch"])).contains("[gone]"));

    // No upstream configured, or detached: none.
    let fx = fx.git(["switch", "-q", "--detach"]);
    assert!(
        open(&fx)
            .status(StatusOptions::new())
            .unwrap()
            .upstream()
            .is_none()
    );
}

#[test]
fn operations_in_progress() {
    let fx = base()
        .git(["switch", "-q", "side"])
        .write("c.txt", "side c\n")
        .git(["add", "c.txt"])
        .git(["commit", "-q", "-m", "side c"])
        .tick()
        .git(["switch", "-q", "main"]);
    if fx.is_skipped() {
        return;
    }
    assert!(
        open(&fx)
            .status(StatusOptions::new())
            .unwrap()
            .operation()
            .is_none()
    );

    // A merge that stops at a conflict.
    let merge = fx.git_output(["merge", "-q", "side"]);
    assert!(!merge.status.success());
    let status = open(&fx).status(StatusOptions::new()).unwrap();
    assert_eq!(status.operation(), Some(&InProgress::Merge));
    let fx = fx.git(["merge", "--abort"]);

    // A cherry-pick that stops at a conflict.
    let side = text(fx.git_stdout(["rev-parse", "side"]))
        .trim()
        .to_string();
    let pick = fx.git_output(["cherry-pick", "side"]);
    assert!(!pick.status.success());
    match open(&fx).status(StatusOptions::new()).unwrap().operation() {
        Some(InProgress::CherryPick { commit: Some(id) }) => assert_eq!(id.to_string(), side),
        other => panic!("expected a cherry-pick, got {other:?}"),
    }
    let fx = fx.git(["cherry-pick", "--abort"]);

    // A rebase that stops at a conflict.
    let main_id = text(fx.git_stdout(["rev-parse", "main"]))
        .trim()
        .to_string();
    let fx = fx.git(["switch", "-q", "side"]);
    let rebase = fx.git_output(["rebase", "main"]);
    assert!(!rebase.status.success());
    match open(&fx).status(StatusOptions::new()).unwrap().operation() {
        Some(InProgress::Rebase(r)) => {
            assert!(!r.apply);
            assert_eq!(r.onto.map(|id| id.to_string()), Some(main_id));
            assert_eq!(r.branch.as_ref().unwrap(), "side");
            assert_eq!(r.done.len(), 1);
            assert!(r.done[0].starts_with("pick "), "{:?}", r.done);
            assert!(r.todo.is_empty());
            assert!(!r.editing);
        }
        other => panic!("expected a rebase, got {other:?}"),
    }
    let fx = fx.git(["rebase", "--abort"]);

    // A bisection.
    let fx = fx.git(["bisect", "start"]);
    let status = open(&fx).status(StatusOptions::new()).unwrap();
    assert_eq!(
        status.operations(),
        [InProgress::Bisect {
            start: Some("side".into())
        }]
    );
}

/// The `S<c><m><u>` field of the porcelain v2 line of `path`.
fn git_submodule_field(fx: &Fixture, path: &str) -> Option<String> {
    let out = text(fx.git_stdout(["status", "--porcelain=v2"]));
    out.lines()
        .filter(|l| l.starts_with("1 ") && l.ends_with(&format!(" {path}")))
        .find_map(|l| l.split(' ').nth(2).map(str::to_string))
}

fn field(s: SubmoduleStatus) -> String {
    let flag = |b: bool, c: char| if b { c } else { '.' };
    format!(
        "S{}{}{}",
        flag(s.new_commits, 'C'),
        flag(s.modified, 'M'),
        flag(s.untracked, 'U')
    )
}

#[test]
fn what_changed_inside_a_submodule_like_git() {
    let fx = base()
        .git(["init", "-q", "sub"])
        .write("sub/file", "x\n")
        .git(["-C", "sub", "add", "file"])
        .git(["-C", "sub", "commit", "-q", "-m", "in the submodule"])
        .git(["add", "sub"])
        .git(["commit", "-q", "-m", "add a gitlink"]);
    if fx.is_skipped() {
        return;
    }
    let sub_state = |fx: &Fixture, options: StatusOptions| {
        open(fx)
            .status(options)
            .unwrap()
            .entries
            .into_iter()
            .find(|e| e.path == "sub")
            .map(|e| (e.code(), e.submodule))
    };
    assert_eq!(sub_state(&fx, StatusOptions::new()), None);

    // Untracked content, then modified content, then a new commit.
    let fx = fx.write("sub/new", "n\n");
    let (code, sub) = sub_state(&fx, StatusOptions::new()).unwrap();
    assert_eq!(code, *b" M");
    assert_eq!(Some(field(sub.unwrap())), git_submodule_field(&fx, "sub"));
    assert_eq!(
        sub_state(
            &fx,
            StatusOptions::new().ignore_submodules(IgnoreSubmodules::Untracked)
        ),
        None
    );

    let fx = fx.write("sub/file", "changed\n");
    let (_, sub) = sub_state(&fx, StatusOptions::new()).unwrap();
    assert_eq!(Some(field(sub.unwrap())), git_submodule_field(&fx, "sub"));
    assert_eq!(
        sub_state(
            &fx,
            StatusOptions::new().ignore_submodules(IgnoreSubmodules::Dirty)
        ),
        None
    );

    let fx = fx
        .tick()
        .git(["-C", "sub", "commit", "-q", "-am", "moved on"]);
    let (_, sub) = sub_state(&fx, StatusOptions::new()).unwrap();
    assert_eq!(Some(field(sub.unwrap())), git_submodule_field(&fx, "sub"));
    assert_eq!(
        sub_state(
            &fx,
            StatusOptions::new().ignore_submodules(IgnoreSubmodules::All)
        ),
        None
    );
}

#[test]
fn refresh_index_records_touched_files_like_git() {
    let fx = base();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    // Touch every tracked file: same content, another time.
    let later = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let files = text(fx.git_stdout(["ls-files"]));
    for name in files.lines() {
        let f = std::fs::File::options()
            .write(true)
            .open(fx.work_dir().join(name))
            .unwrap();
        f.set_modified(later).unwrap();
    }
    // `diff-files` does not refresh: it lists the touched files.
    assert!(!fx.git_stdout(["diff-files", "--name-only"]).is_empty());
    let status = repo
        .status(StatusOptions::new().refresh_index(true))
        .expect("status");
    let _ = status;
    assert!(fx.git_stdout(["diff-files", "--name-only"]).is_empty());
    assert!(!repo.refresh_index().unwrap());
    let out = fx.git_output(["fsck", "--no-progress"]);
    assert!(out.status.success());
}

#[test]
fn submodule_ignore_settings_like_git() {
    let fx = base()
        .git(["init", "-q", "sub"])
        .write("sub/file", "x\n")
        .git(["-C", "sub", "add", "file"])
        .git(["-C", "sub", "commit", "-q", "-m", "in the submodule"])
        .write(
            ".gitmodules",
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .git(["add", "sub", ".gitmodules"])
        .git(["commit", "-q", "-m", "add a gitlink"])
        .write("sub/file", "changed\n")
        .write("sub/new", "n\n");
    if fx.is_skipped() {
        return;
    }
    let git_patch = |fx: &Fixture| text(fx.git_stdout(["diff"]));
    let rgit_patch = |repo: &Repository| {
        let mut out = Vec::new();
        repo.diff(rgit::DiffOptions::index_to_work_tree())
            .unwrap()
            .write_patch(&mut out)
            .unwrap();
        text(out)
    };
    let check = |fx: &Fixture, what: &str| {
        let repo = open(fx);
        assert_eq!(
            porcelain_tokens(&repo, StatusOptions::new()),
            git_tokens(fx, &[]),
            "status {what}"
        );
        assert_eq!(rgit_patch(&repo), git_patch(fx), "diff {what}");
    };
    check(&fx, "defaults");
    let fx = fx.git(["config", "submodule.sub.ignore", "dirty"]);
    check(&fx, "submodule.sub.ignore=dirty");
    let fx = fx.git(["config", "--unset", "submodule.sub.ignore"]).write(
        ".gitmodules",
        "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n",
    );
    check(&fx, ".gitmodules ignore=all");
    let fx = fx
        .write(
            ".gitmodules",
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .git(["config", "diff.ignoreSubmodules", "untracked"])
        .remove("sub/new");
    check(&fx, "diff.ignoreSubmodules=untracked");
    let fx = fx.git(["config", "diff.ignoreSubmodules", "bogus"]);
    let err = open(&fx).status(StatusOptions::new()).unwrap_err();
    let out = fx.git_output(["status", "--porcelain"]);
    assert_eq!(text(out.stderr), format!("fatal: {err}\n"));
}
