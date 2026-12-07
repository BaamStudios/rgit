// SPDX-License-Identifier: MIT
//! The maintenance API against the reference `git`: repositories are
//! built with git, the library maintains them, and git checks the result
//! or answers the same question.

use rgit::{
    CommitGraphOptions, GcOptions, MaintenanceTask, MultiPackIndexOptions, OpenOptions,
    PackRefsOptions, PruneOptions, Pruned, RepackOptions, Repository,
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

/// Three commits on `main`, a branch and an annotated tag.
fn small_history() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "one\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("a.txt", "one\ntwo\n")
        .git(["commit", "-q", "-am", "second"])
        .git(["tag", "-a", "-m", "release", "v1"])
        .git(["branch", "side"])
        .tick()
        .write("b.txt", "bee\n")
        .git(["add", "b.txt"])
        .git(["commit", "-q", "-m", "third"])
}

/// The value of `key: <n>` in `git count-objects -v`.
fn counted(out: &str, key: &str) -> u64 {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}: ")))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no {key} in {out}"))
}

#[test]
fn count_objects_matches_git() {
    let fx = small_history()
        .git(["repack", "-q", "-d"])
        .write(".git/objects/pack/junk", "x");
    if fx.is_skipped() {
        return;
    }
    // One loose object besides the pack.
    let fx = fx.write("c.txt", "sea\n").git(["add", "c.txt"]);
    let repo = open(&fx);
    let counts = repo.count_objects().unwrap();
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counts.loose, counted(&git, "count"));
    assert_eq!(counts.in_pack, counted(&git, "in-pack"));
    assert_eq!(counts.packs, counted(&git, "packs"));
    assert_eq!(counts.prune_packable, counted(&git, "prune-packable"));
    assert_eq!(counts.garbage, counted(&git, "garbage"));
    assert_eq!(counts.loose_size / 1024, counted(&git, "size"));
    assert_eq!(counts.pack_size / 1024, counted(&git, "size-pack"));
    let diagnostics = repo.take_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|d| d.to_string().starts_with("warning: garbage found: ")),
        "{diagnostics:?}"
    );
}

#[test]
fn pack_refs_packs_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let before = fx.git_stdout(["for-each-ref"]);
    let repo = open(&fx);
    repo.pack_refs(&PackRefsOptions::new().all(true)).unwrap();
    assert_eq!(fx.git_stdout(["for-each-ref"]), before);
    let git_dir = fx.work_dir().join(".git");
    assert!(!git_dir.join("refs/heads/main").exists());
    assert!(!git_dir.join("refs/tags/v1").exists());
    let packed = std::fs::read_to_string(git_dir.join("packed-refs")).unwrap();
    // The annotated tag is peeled, as git writes it.
    assert!(packed.lines().any(|l| l.starts_with('^')), "{packed}");
    assert!(packed.starts_with("# pack-refs with: peeled fully-peeled sorted"));
}

#[test]
fn pack_refs_default_packs_only_tags() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    repo.pack_refs(&PackRefsOptions::new()).unwrap();
    let git_dir = fx.work_dir().join(".git");
    assert!(git_dir.join("refs/heads/main").exists());
    assert!(!git_dir.join("refs/tags/v1").exists());
}

#[test]
fn prune_removes_what_git_prune_would() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.write("lost.txt", "nobody refers to me\n");
    let lost = text(fx.git_stdout(["hash-object", "-w", "lost.txt"]));
    let lost = lost.trim();
    let expected = text(fx.git_stdout(["prune", "-n"]));
    assert_eq!(expected, format!("{lost} blob\n"));

    let repo = open(&fx);
    let mut seen = Vec::new();
    repo.prune_each(&PruneOptions::new().dry_run(true), |p| {
        if let Pruned::Object(id) = p {
            seen.push(id.to_string());
        }
    })
    .unwrap();
    assert_eq!(seen, [lost.to_string()]);
    assert!(fx.git_output(["cat-file", "-e", lost]).status.success());

    let report = repo.prune(&PruneOptions::new()).unwrap();
    assert_eq!(report.objects, 1);
    assert!(!fx.git_output(["cat-file", "-e", lost]).status.success());
    assert!(fx.git_output(["fsck", "--no-progress"]).status.success());
}

#[test]
fn prune_keeps_recent_objects() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("lost.txt", "recent\n")
        .git(["hash-object", "-w", "lost.txt"]);
    let repo = open(&fx);
    let long_ago = std::time::UNIX_EPOCH;
    let report = repo.prune(&PruneOptions::new().expire(long_ago)).unwrap();
    assert_eq!(report.objects, 0);
}

#[test]
fn prune_can_be_cancelled() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let cancel = rgit::Cancel::new();
    cancel.cancel();
    let err = repo.prune(&PruneOptions::new().cancel(cancel)).unwrap_err();
    assert!(matches!(err, rgit::Error::Cancelled), "{err:?}");
}

#[test]
fn commit_graph_write_is_verified_by_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let report = repo.commit_graph_write(&CommitGraphOptions::new()).unwrap();
    assert_eq!(report.commits, 3);
    let verify = fx.git_output(["commit-graph", "verify"]);
    assert!(verify.status.success(), "{verify:?}");
    assert!(
        fx.work_dir()
            .join(".git/objects/info/commit-graph")
            .exists()
    );
}

#[test]
fn multi_pack_index_write_is_verified_by_git() {
    let fx = small_history().git(["repack", "-q", "-d"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("c.txt", "sea\n")
        .git(["add", "c.txt"])
        .git(["commit", "-q", "-m", "fourth"])
        .git(["repack", "-q", "-d"]);
    let repo = open(&fx);
    let sum = repo
        .multi_pack_index_write(&MultiPackIndexOptions::new())
        .unwrap();
    assert!(sum.is_some());
    let verify = fx.git_output(["multi-pack-index", "verify", "--no-progress"]);
    assert!(verify.status.success(), "{verify:?}");
}

/// `git fsck` finds nothing wrong.
fn assert_fsck(fx: &Fixture) {
    let out = fx.git_output(["fsck", "--no-progress", "--strict"]);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn repack_packs_loose_objects() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let report = repo.repack(&RepackOptions::new().delete(true)).unwrap();
    assert_eq!(report.packs.len(), 1);
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "count"), 0, "{git}");
    assert_eq!(counted(&git, "packs"), 1, "{git}");
    assert_fsck(&fx);
    // Nothing new: no new pack.
    let again = repo.repack(&RepackOptions::new().delete(true)).unwrap();
    assert!(again.packs.is_empty(), "{again:?}");
}

#[test]
fn repack_all_replaces_the_old_packs() {
    let fx = small_history().git(["repack", "-q", "-d"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("c.txt", "sea\n")
        .git(["add", "c.txt"])
        .git(["commit", "-q", "-m", "fourth"])
        .git(["repack", "-q", "-d"]);
    let repo = open(&fx);
    let report = repo
        .repack(&RepackOptions::new().all(true).delete(true).local(true))
        .unwrap();
    assert_eq!(report.packs.len(), 1);
    assert_eq!(report.deleted_packs, 2);
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "packs"), 1, "{git}");
    assert_fsck(&fx);
}

#[test]
fn repack_loosens_unreachable_objects() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    // An unreachable object only the old pack has.
    let fx = fx
        .write("lost.txt", "unreachable\n")
        .git(["hash-object", "-w", "lost.txt"])
        .git(["repack", "-q", "-a", "-d", "-k"]);
    let lost = text(fx.git_stdout(["hash-object", "lost.txt"]));
    let repo = open(&fx);
    let report = repo
        .repack(&RepackOptions::new().loosen_unreachable(true).delete(true))
        .unwrap();
    assert_eq!(report.loosened, 1, "{report:?}");
    assert_eq!(report.deleted_packs, 1, "{report:?}");
    assert!(
        fx.git_output(["cat-file", "-e", lost.trim()])
            .status
            .success()
    );
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "count"), 1, "{git}");
    assert_eq!(counted(&git, "packs"), 1, "{git}");
    assert_fsck(&fx);
}

#[test]
fn repack_refuses_to_delete_precious_objects() {
    let fx = small_history()
        .git(["config", "core.repositoryformatversion", "1"])
        .git(["config", "extensions.preciousObjects", "true"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let err = repo.repack(&RepackOptions::new().delete(true)).unwrap_err();
    assert!(matches!(err, rgit::Error::Maintenance { .. }), "{err:?}");
}

#[test]
fn gc_cleans_up_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("lost.txt", "nobody refers to me\n")
        .git(["hash-object", "-w", "lost.txt"]);
    let lost = text(fx.git_stdout(["hash-object", "lost.txt"]));
    let repo = open(&fx);
    let report = repo
        .gc(&GcOptions::new()
            .prune_before(std::time::SystemTime::now() + std::time::Duration::from_secs(60)))
        .unwrap();
    assert!(report.ran);
    assert_eq!(report.prune.objects, 1, "{report:?}");
    assert_eq!(report.commit_graph.commits, 3);
    assert!(
        !fx.git_output(["cat-file", "-e", lost.trim()])
            .status
            .success()
    );
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "count"), 0, "{git}");
    assert_eq!(counted(&git, "packs"), 1, "{git}");
    assert!(fx.work_dir().join(".git/packed-refs").exists());
    assert!(!fx.work_dir().join(".git/gc.pid").exists());
    assert_fsck(&fx);
    let verify = fx.git_output(["commit-graph", "verify"]);
    assert!(verify.status.success(), "{verify:?}");
}

#[test]
fn gc_keeps_recent_unreachable_objects() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("lost.txt", "recent\n")
        .git(["hash-object", "-w", "lost.txt"]);
    let lost = text(fx.git_stdout(["hash-object", "lost.txt"]));
    let repo = open(&fx);
    let report = repo.gc(&GcOptions::new()).unwrap();
    assert_eq!(report.prune.objects, 0);
    assert!(
        fx.git_output(["cat-file", "-e", lost.trim()])
            .status
            .success()
    );
    assert_fsck(&fx);
}

#[test]
fn gc_auto_does_nothing_in_a_small_repository() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let report = repo.gc(&GcOptions::new().auto(true)).unwrap();
    assert!(!report.ran);
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "packs"), 0, "{git}");
}

#[test]
fn gc_respects_a_running_gc() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    // A gc of another host, fresh: it cannot be checked, so it counts.
    let fx = fx.write(".git/gc.pid", "1 some-other-host-of-the-test");
    let repo = open(&fx);
    let err = repo.gc(&GcOptions::new()).unwrap_err();
    assert!(
        err.to_string().starts_with("gc is already running"),
        "{err}"
    );
    assert!(repo.gc(&GcOptions::new().force(true)).unwrap().ran);
}

#[test]
fn maintenance_run_runs_the_tasks() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    repo.maintenance_run(&[MaintenanceTask::PackRefs, MaintenanceTask::CommitGraph])
        .unwrap();
    let verify = fx.git_output(["commit-graph", "verify"]);
    assert!(verify.status.success(), "{verify:?}");
}

#[test]
fn fsck_finds_dangling_objects_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("lost.txt", "dangling\n")
        .git(["hash-object", "-w", "lost.txt"]);
    let git = text(fx.git_stdout(["fsck", "--no-progress", "--no-reflogs"]));
    let repo = open(&fx);
    let mut dangling = Vec::new();
    let report = repo
        .fsck_each(&rgit::FsckOptions::new(), |f| {
            if let rgit::FsckFinding::Dangling { id, kind } = f {
                dangling.push(format!("dangling {kind} {id}"));
            }
        })
        .unwrap();
    assert!(report.is_ok(), "{report:?}");
    let expected: Vec<&str> = git.lines().collect();
    assert_eq!(dangling, expected);
    assert_eq!(report.dangling, 1);
}

#[test]
fn fsck_reports_missing_and_broken_objects() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    // A commit whose author line lacks the email, and a removed blob.
    let tree = text(fx.git_stdout(["rev-parse", "HEAD^{tree}"]));
    let fx = fx.write(
        "bad.txt",
        format!(
            "tree {}\nauthor nobody 1 +0000\ncommitter A <a@b> 1 +0000\n\nbad\n",
            tree.trim()
        ),
    );
    let bad = text(fx.git_stdout([
        "hash-object",
        "-t",
        "commit",
        "--literally",
        "-w",
        "bad.txt",
    ]));
    let blob = text(fx.git_stdout(["rev-parse", "HEAD:b.txt"]));
    let blob = blob.trim();
    std::fs::remove_file(
        fx.work_dir()
            .join(format!(".git/objects/{}/{}", &blob[..2], &blob[2..])),
    )
    .unwrap();
    let repo = open(&fx);
    let mut object_errors = Vec::new();
    let mut missing = Vec::new();
    let report = repo
        .fsck_each(&rgit::FsckOptions::new(), |f| match f {
            rgit::FsckFinding::Object { id, message_id, .. } => {
                object_errors.push((id.to_string(), message_id));
            }
            rgit::FsckFinding::Missing { id, kind, .. } => missing.push((id.to_string(), kind)),
            _ => {}
        })
        .unwrap();
    assert!(!report.is_ok());
    assert_eq!(object_errors, [(bad.trim().to_string(), "missingEmail")]);
    assert_eq!(missing, [(blob.to_string(), rgit::ObjectKind::Blob)]);
    assert!(!fx.git_output(["fsck", "--no-progress"]).status.success());
}

#[test]
fn fsck_reports_roots_tags_and_references_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.write(".git/refs/heads/bad", "nonsense\n");
    let git = fx.git_output(["fsck", "--no-progress", "--root", "--tags"]);
    let repo = open(&fx);
    let mut lines = Vec::new();
    let mut references = Vec::new();
    let report = repo
        .fsck_each(
            &rgit::FsckOptions::new().root(true).tags(true),
            |f| match f {
                rgit::FsckFinding::Root { id } => lines.push(format!("root {id}")),
                rgit::FsckFinding::Tagged {
                    tag,
                    id,
                    kind,
                    name,
                } => lines.push(format!(
                    "tagged {kind} {id} ({}) in {tag}",
                    String::from_utf8_lossy(name)
                )),
                rgit::FsckFinding::Reference {
                    name, message_id, ..
                } => references.push((name.to_owned(), message_id)),
                _ => {}
            },
        )
        .unwrap();
    let expected: Vec<String> = text(git.stdout).lines().map(str::to_owned).collect();
    assert_eq!(lines, expected);
    assert_eq!(references, [("refs/heads/bad".to_owned(), "badRefContent")]);
    assert_eq!(Some(report.exit_code), git.status.code());
    assert!(!report.is_ok());
}

/// A copy of the fixture's repository at `twin` (objects with their
/// times), for git to work on beside the library.
fn twin(fx: &Fixture) -> std::path::PathBuf {
    let to = fx.home_dir().join("twin");
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(fx.work_dir())
        .arg(&to)
        .status()
        .expect("cp");
    assert!(status.success());
    to
}

fn git_in(fx: &Fixture, dir: &std::path::Path, args: &[&str]) -> String {
    let mut all = vec!["-C", dir.to_str().unwrap()];
    all.extend_from_slice(args);
    text(fx.git_stdout(all))
}

/// The objects of the cruft packs of `dir` (sorted), and how many there
/// are.
fn cruft_objects(dir: &std::path::Path) -> (usize, Vec<String>) {
    let pack_dir = dir.join(".git/objects/pack");
    let mut packs = 0;
    let mut ids = Vec::new();
    for e in std::fs::read_dir(&pack_dir).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "mtimes") {
            packs += 1;
            let out = std::process::Command::new("git")
                .arg("show-index")
                .stdin(std::fs::File::open(p.with_extension("idx")).unwrap())
                .output()
                .unwrap();
            for line in text(out.stdout).lines() {
                ids.push(line.split(' ').nth(1).unwrap().to_owned());
            }
        }
    }
    ids.sort();
    (packs, ids)
}

#[test]
fn gc_writes_cruft_packs_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    // A dropped commit (unreachable) and a loose blob nobody refers to.
    let fx = fx
        .git(["repack", "-q", "-d"])
        .write("c.txt", "dropped\n")
        .git(["add", "c.txt"])
        .git(["commit", "-q", "-m", "dropped"])
        .git(["reset", "-q", "--hard", "HEAD~1"])
        .git(["reflog", "expire", "--expire=now", "--all"])
        .git(["repack", "-q"])
        .write("lost.txt", "nobody refers to me\n")
        .git(["hash-object", "-w", "lost.txt"]);
    let twin = twin(&fx);
    git_in(&fx, &twin, &["gc", "-q"]);
    let repo = open(&fx);
    let report = repo.gc(&GcOptions::new()).unwrap();
    assert!(report.ran);
    let ours = fx.work_dir();
    let (packs, objects) = cruft_objects(&ours);
    assert_eq!(packs, 1);
    assert_eq!(objects.len(), 4, "{objects:?}");
    assert_eq!((packs, objects), cruft_objects(&twin));
    let count = |dir: &std::path::Path| {
        let out = git_in(&fx, dir, &["count-objects", "-v"]);
        (counted(&out, "count"), counted(&out, "packs"))
    };
    assert_eq!(count(&ours), count(&twin));
    assert_fsck(&fx);
    // A second gc keeps one cruft pack, as git does.
    git_in(&fx, &twin, &["gc", "-q"]);
    repo.gc(&GcOptions::new()).unwrap();
    assert_eq!(cruft_objects(&ours), cruft_objects(&twin));
    // `--prune=now` drops them.
    git_in(&fx, &twin, &["gc", "-q", "--prune=now"]);
    repo.gc(&GcOptions::new().prune_before(std::time::SystemTime::now()))
        .unwrap();
    assert_eq!(cruft_objects(&ours), cruft_objects(&twin));
    assert_eq!(count(&ours), count(&twin));
}

#[test]
fn gc_expires_reflogs_prunes_worktrees_and_rerere_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["config", "gc.reflogExpire", "now"])
        .git(["config", "gc.reflogExpireUnreachable", "now"])
        .git(["config", "gc.worktreePruneExpire", "now"])
        .git(["worktree", "add", "-q", "../gone", "side"])
        .write(
            ".git/rr-cache/0123456789012345678901234567890123456789/preimage",
            "x\n",
        );
    std::fs::remove_dir_all(fx.work_dir().join("../gone")).unwrap();
    // An unresolved record older than 15 days.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86400);
    let pre = fx
        .work_dir()
        .join(".git/rr-cache/0123456789012345678901234567890123456789/preimage");
    std::fs::File::options()
        .write(true)
        .open(&pre)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let twin = twin(&fx);
    git_in(&fx, &twin, &["gc", "-q"]);
    let repo = open(&fx);
    let report = repo.gc(&GcOptions::new()).unwrap();
    assert_eq!(report.worktrees.len(), 1, "{report:?}");
    assert!(report.reflogs.pruned > 0, "{report:?}");
    let ours = fx.work_dir();
    for dir in [&ours, &twin] {
        assert!(!dir.join(".git/worktrees").exists(), "{}", dir.display());
    }
    assert!(!pre.exists());
    assert_eq!(
        git_in(&fx, &ours, &["reflog", "show", "--all"]),
        git_in(&fx, &twin, &["reflog", "show", "--all"])
    );
    assert_eq!(
        twin.join(".git/rr-cache/0123456789012345678901234567890123456789/preimage")
            .exists(),
        pre.exists()
    );
}

#[test]
fn gc_auto_asks_the_pre_auto_gc_hook() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    // Two packs, one more than `gc.autoPackLimit`.
    let fx = fx
        .git(["repack", "-q"])
        .write("c.txt", "sea\n")
        .git(["add", "c.txt"])
        .git(["commit", "-q", "-m", "fourth"])
        .git(["repack", "-q"])
        .git(["config", "gc.autoPackLimit", "1"])
        .write_executable(".git/hooks/pre-auto-gc", "#!/bin/sh\nexit 1\n");
    let repo = open(&fx);
    // Without hooks the run happens; the hook vetoes it.
    let vetoed = repo
        .gc(&GcOptions::new().auto(true).run_hooks(true))
        .unwrap();
    assert!(!vetoed.ran);
    let out = fx.git_output(["gc", "--auto", "--no-detach"]);
    assert!(out.status.success());
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "packs"), 2, "{git}");
    assert!(repo.gc(&GcOptions::new().auto(true)).unwrap().ran);
    let git = text(fx.git_stdout(["count-objects", "-v"]));
    assert_eq!(counted(&git, "packs"), 1, "{git}");
}

#[test]
fn maintenance_tasks_like_git() {
    let fx = small_history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["clone", "-q", ".", "../upstream"]);
    let upstream = fx.work_dir().join("../upstream");
    let fx = fx.git(["remote", "add", "up", upstream.to_str().unwrap()]);
    let twin = twin(&fx);
    for task in ["loose-objects", "prefetch"] {
        git_in(
            &fx,
            &twin,
            &["maintenance", "run", "--quiet", &format!("--task={task}")],
        );
    }
    // The prefetch runs `git-upload-pack` from `PATH`: a POSIX shell finds
    // it in its default search path when the handle has none, the shell of
    // Git for Windows does not.
    let mut options = OpenOptions::isolated();
    for name in ["PATH", "SYSTEMROOT"] {
        if let Some(value) = std::env::var_os(name) {
            options = options.env_var(name, value);
        }
    }
    let repo = options.open(fx.work_dir()).unwrap();
    repo.maintenance_run(&[MaintenanceTask::LooseObjects, MaintenanceTask::Prefetch])
        .unwrap();
    let ours = fx.work_dir();
    let packs = |dir: &std::path::Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir.join(".git/objects/pack"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".pack"))
            .map(|n| n.split('-').next().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(packs(&ours), packs(&twin));
    let count = |dir: &std::path::Path| {
        let out = git_in(&fx, dir, &["count-objects", "-v"]);
        (counted(&out, "count"), counted(&out, "in-pack"))
    };
    assert_eq!(count(&ours), count(&twin));
    let prefetched = |dir: &std::path::Path| {
        git_in(&fx, dir, &["for-each-ref", "refs/prefetch", "refs/remotes"])
    };
    assert_eq!(prefetched(&ours), prefetched(&twin));
    assert!(prefetched(&ours).contains("refs/prefetch/remotes/up/main"));
    assert_fsck(&fx);
}

/// A copy of the fixture's repository named `name` beside it.
fn twin_named(fx: &Fixture, name: &str) -> std::path::PathBuf {
    let to = fx.home_dir().join(name);
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(fx.work_dir())
        .arg(&to)
        .status()
        .expect("cp");
    assert!(status.success());
    to
}

/// The object counts of the packs under `pack_dir` (sorted), cruft packs
/// marked by `true`.
fn pack_counts(pack_dir: &std::path::Path) -> Vec<(bool, usize)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(pack_dir).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "idx") {
            let listed = std::process::Command::new("git")
                .arg("show-index")
                .stdin(std::fs::File::open(&p).unwrap())
                .output()
                .unwrap();
            let n = text(listed.stdout).lines().count();
            out.push((p.with_extension("mtimes").exists(), n));
        }
    }
    out.sort();
    out
}

/// Run `script` with `sh` in the fixture's work tree.
fn sh(fx: &Fixture, script: &str) {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .current_dir(fx.work_dir())
        .output()
        .expect("sh");
    assert!(out.status.success(), "{script}: {out:?}");
}

/// Pack the objects `HEAD` adds to `HEAD~1` (all with `first`) into a
/// pack of their own, as `git pack-objects` does, and drop the loose
/// copies.
fn pack_head(fx: &Fixture, first: bool) {
    let range = if first { "HEAD" } else { "HEAD ^HEAD~1" };
    sh(
        fx,
        &format!(
            "git rev-list --objects {range} | git pack-objects -q .git/objects/pack/pack >/dev/null \
             && git prune-packed"
        ),
    );
}

/// `small_history` in one pack, four more commits in a pack each, and
/// one more commit loose.
fn many_packs() -> Fixture {
    // No automatic maintenance after the commits.
    let fx = small_history()
        .git(["config", "maintenance.auto", "false"])
        .git(["config", "gc.auto", "0"]);
    if fx.is_skipped() {
        return fx;
    }
    pack_head(&fx, true);
    let mut fx = fx;
    for i in 0..4 {
        fx = fx
            .tick()
            .write(format!("f{i}.txt"), format!("file {i}\n").repeat(i + 1))
            .git(["add", "."])
            .git(["commit", "-q", "-m", &format!("commit {i}")]);
        pack_head(&fx, false);
    }
    fx.tick()
        .write("loose.txt", "loose\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "loose"])
}

#[test]
fn geometric_repack_like_git() {
    let fx = many_packs();
    if fx.is_skipped() {
        return;
    }
    let twin = twin_named(&fx, "geo");
    git_in(
        &fx,
        &twin,
        &["repack", "-q", "-d", "--geometric=2", "--write-midx"],
    );
    let repo = open(&fx);
    let before = pack_counts(&fx.work_dir().join(".git/objects/pack"));
    let report = repo
        .repack(
            &RepackOptions::new()
                .geometric(2)
                .delete(true)
                .write_midx(true),
        )
        .unwrap();
    let ours = fx.work_dir().join(".git/objects/pack");
    assert_eq!(report.packs.len(), 1, "{before:?} {:?}", pack_counts(&ours));
    assert_eq!(
        pack_counts(&ours),
        pack_counts(&twin.join(".git/objects/pack"))
    );
    assert!(ours.join("multi-pack-index").exists());
    assert_fsck(&fx);
    // `-a` and a geometric repack do not go together.
    let err = repo
        .repack(&RepackOptions::new().geometric(2).all(true))
        .unwrap_err();
    assert!(
        matches!(err, rgit::Error::InvalidArgument { .. }),
        "{err:?}"
    );
}

#[test]
fn incremental_and_geometric_repack_tasks_like_git() {
    let fx = many_packs();
    if fx.is_skipped() {
        return;
    }
    let pack_dir = |dir: &std::path::Path| dir.join(".git/objects/pack");
    for (task, name) in [
        (MaintenanceTask::IncrementalRepack, "incremental-repack"),
        (MaintenanceTask::GeometricRepack, "geometric-repack"),
    ] {
        let twin = twin_named(&fx, &format!("{name}-git"));
        let ours = twin_named(&fx, &format!("{name}-lib"));
        git_in(
            &fx,
            &twin,
            &["maintenance", "run", "--quiet", &format!("--task={name}")],
        );
        let repo = OpenOptions::isolated().open(&ours).unwrap();
        repo.maintenance_run(&[task]).unwrap();
        assert_eq!(
            pack_counts(&pack_dir(&ours)),
            pack_counts(&pack_dir(&twin)),
            "{name}"
        );
        assert_eq!(
            pack_dir(&ours).join("multi-pack-index").exists(),
            pack_dir(&twin).join("multi-pack-index").exists(),
            "{name}"
        );
        let fsck = std::process::Command::new("git")
            .args(["-C", ours.to_str().unwrap(), "fsck", "--no-progress"])
            .output()
            .unwrap();
        assert!(fsck.status.success(), "{name}: {fsck:?}");
    }
}

/// Bytes that do not compress: `n` of them from a simple generator.
fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

#[test]
fn cruft_packs_split_at_max_cruft_size_like_git() {
    let mut fx = small_history().git(["repack", "-q", "-d"]);
    if fx.is_skipped() {
        return;
    }
    // Five unreachable blobs of 600 KiB that do not compress.
    for i in 0..5 {
        let name = format!("big{i}.bin");
        fx = fx
            .write(&name, noise(i + 1, 600 << 10))
            .git(["hash-object", "-w", &name]);
    }
    let twin = twin_named(&fx, "split");
    git_in(
        &fx,
        &twin,
        &["repack", "-q", "-d", "--cruft", "--max-cruft-size=1m"],
    );
    let repo = open(&fx);
    repo.repack(
        &RepackOptions::new()
            .cruft(true)
            .delete(true)
            .max_cruft_size(1 << 20),
    )
    .unwrap();
    let ours = cruft_objects(&fx.work_dir());
    let theirs = cruft_objects(&twin);
    assert_eq!(ours.1.len(), 5);
    assert_eq!(ours, theirs);
    assert!(ours.0 >= 2, "{ours:?}");
    assert_fsck(&fx);
}

#[test]
fn recent_objects_hook_keeps_what_it_names() {
    let fx = small_history().git(["repack", "-q", "-d"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("kept.txt", "the hook names me\n")
        .write("lost.txt", "nobody names me\n")
        .git(["hash-object", "-w", "kept.txt", "lost.txt"]);
    let kept = text(fx.git_stdout(["hash-object", "kept.txt"]));
    let kept = kept.trim().to_owned();
    let lost = text(fx.git_stdout(["hash-object", "lost.txt"]));
    // Both objects are old: only the hook keeps one.
    for id in [kept.as_str(), lost.trim()] {
        let path = fx
            .work_dir()
            .join(".git/objects")
            .join(&id[..2])
            .join(&id[2..]);
        let status = std::process::Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let fx = fx
        .write_executable("hook.sh", format!("#!/bin/sh\necho {kept}\n"))
        .git(["config", "gc.recentObjectsHook", "./hook.sh"]);
    let twin = twin_named(&fx, "hooked");
    git_in(&fx, &twin, &["gc", "-q", "--prune=1.week.ago"]);
    let repo = open(&fx);
    let now = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 86400);
    // Without the opt-in the library runs no command and refuses.
    let err = repo.gc(&GcOptions::new().prune_before(now)).unwrap_err();
    assert!(matches!(err, rgit::Error::Unsupported { .. }), "{err:?}");
    let err = repo.prune(&PruneOptions::new()).unwrap_err();
    assert!(matches!(err, rgit::Error::Unsupported { .. }), "{err:?}");
    repo.gc(&GcOptions::new().prune_before(now).run_hooks(true))
        .unwrap();
    let diagnostics = repo.take_diagnostics();
    let ours = cruft_objects(&fx.work_dir());
    assert_eq!(ours.1, std::slice::from_ref(&kept), "{diagnostics:?}");
    assert_eq!(ours, cruft_objects(&twin));
    // A plain prune with the hook keeps the object as well.
    let report = repo.prune(&PruneOptions::new().run_hooks(true)).unwrap();
    assert_eq!(report.objects, 0);
    assert_fsck(&fx);
}

#[test]
fn filtered_repack_like_git() {
    let fx = many_packs();
    if fx.is_skipped() {
        return;
    }
    let twin = twin_named(&fx, "filtered");
    let git_to = fx.home_dir().join("git-blobs");
    let our_to = fx.home_dir().join("our-blobs");
    std::fs::create_dir_all(&git_to).unwrap();
    git_in(
        &fx,
        &twin,
        &[
            "repack",
            "-q",
            "-a",
            "-d",
            "--filter=blob:none",
            &format!("--filter-to={}", git_to.join("pack").display()),
        ],
    );
    let repo = open(&fx);
    repo.repack(
        &RepackOptions::new()
            .all(true)
            .delete(true)
            .filter("blob:none")
            .filter_to(our_to.join("pack")),
    )
    .unwrap();
    let ours = fx.work_dir().join(".git/objects/pack");
    assert_eq!(
        pack_counts(&ours),
        pack_counts(&twin.join(".git/objects/pack"))
    );
    assert_eq!(pack_counts(&our_to), pack_counts(&git_to));
    // Without `--filter-to` the left-out objects stay in a pack of their
    // own.
    let fx2 = many_packs();
    let twin2 = twin_named(&fx2, "filtered-here");
    git_in(
        &fx2,
        &twin2,
        &["repack", "-q", "-a", "-d", "--filter=object:type=commit"],
    );
    let repo2 = open(&fx2);
    repo2
        .repack(
            &RepackOptions::new()
                .all(true)
                .delete(true)
                .filter("object:type=commit"),
        )
        .unwrap();
    let ours2 = fx2.work_dir().join(".git/objects/pack");
    assert_eq!(
        pack_counts(&ours2),
        pack_counts(&twin2.join(".git/objects/pack"))
    );
    assert_fsck(&fx2);
    // A filter that leaves nothing out: git writes an empty pack.
    let fx3 = many_packs();
    let twin3 = twin_named(&fx3, "filtered-nothing");
    git_in(
        &fx3,
        &twin3,
        &["repack", "-q", "-a", "-d", "--filter=blob:limit=1m"],
    );
    let repo3 = open(&fx3);
    repo3
        .repack(
            &RepackOptions::new()
                .all(true)
                .delete(true)
                .filter("blob:limit=1m"),
        )
        .unwrap();
    let ours3 = pack_counts(&fx3.work_dir().join(".git/objects/pack"));
    assert_eq!(ours3, pack_counts(&twin3.join(".git/objects/pack")));
    assert_eq!(ours3[0], (false, 0), "{ours3:?}");
    assert_fsck(&fx3);
}

/// What the automatic maintenance leaves behind in `dir`: the packs,
/// whether there is a multi-pack index and a commit-graph, and the
/// packed references.
fn maintained_state(dir: &std::path::Path) -> (Vec<(bool, usize)>, bool, bool, String) {
    let git = dir.join(".git");
    let pack_dir = git.join("objects/pack");
    let graph = git.join("objects/info/commit-graph").exists()
        || git.join("objects/info/commit-graphs").exists();
    let packed = std::fs::read_to_string(git.join("packed-refs")).unwrap_or_default();
    (
        pack_counts(&pack_dir),
        pack_dir.join("multi-pack-index").exists(),
        graph,
        packed,
    )
}

/// A plain `git commit` in a copy of `fx` and the library's commit with
/// the automatic maintenance in another: the copies' paths.
fn commit_both(
    fx: &Fixture,
    name: &str,
    run_hooks: bool,
) -> (std::path::PathBuf, std::path::PathBuf, Vec<String>) {
    let theirs = twin_named(fx, &format!("{name}-git"));
    let ours = twin_named(fx, &format!("{name}-lib"));
    git_in(fx, &theirs, &["commit", "-q", "-m", "change"]);
    let repo = OpenOptions::isolated().open(&ours).unwrap();
    repo.take_diagnostics();
    repo.commit(
        rgit::CommitOptions::new()
            .message("change")
            .auto_maintenance(true)
            .run_hooks(run_hooks),
    )
    .unwrap();
    let diagnostics = repo
        .take_diagnostics()
        .iter()
        .map(ToString::to_string)
        .collect();
    (theirs, ours, diagnostics)
}

/// `many_packs` with the automatic maintenance on (git's defaults), an
/// identity, and a change staged.
fn due_for_maintenance() -> Fixture {
    many_packs()
        .git(["config", "--unset", "maintenance.auto"])
        .git(["config", "--unset", "gc.auto"])
        // git runs the automatic maintenance of a commit in the
        // background; in the foreground the state can be compared as soon
        // as the commit returns.
        .git(["config", "maintenance.autoDetach", "false"])
        .git(["config", "gc.autoDetach", "false"])
        .git(["config", "user.name", "A U Thor"])
        .git(["config", "user.email", "author@example.com"])
        .write("a.txt", "changed\n")
        .git(["add", "a.txt"])
}

#[test]
fn commit_runs_the_automatic_maintenance_like_git() {
    let fx = due_for_maintenance();
    if fx.is_skipped() {
        return;
    }
    let (theirs, ours, diagnostics) = commit_both(&fx, "due", false);
    let state = maintained_state(&ours);
    assert_eq!(state, maintained_state(&theirs), "{diagnostics:?}");
    // The packs were rolled up, with a multi-pack index.
    assert!(state.0.len() < 5, "{state:?}");
    assert!(state.1, "{state:?}");
    // A small repository: nothing is due, nothing changes.
    let small = small_history()
        .git(["config", "user.name", "A U Thor"])
        .git(["config", "user.email", "author@example.com"])
        .write("a.txt", "changed\n")
        .git(["add", "a.txt"]);
    let (theirs, ours, diagnostics) = commit_both(&small, "small", false);
    assert_eq!(
        maintained_state(&ours),
        maintained_state(&theirs),
        "{diagnostics:?}"
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn commit_maintenance_runs_the_recent_objects_hook_with_the_commit_hooks() {
    let fx = due_for_maintenance();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("kept.txt", "the hook names me\n")
        .write("lost.txt", "nobody names me\n")
        .git(["hash-object", "-w", "kept.txt", "lost.txt"]);
    let kept = text(fx.git_stdout(["hash-object", "kept.txt"]));
    let kept = kept.trim().to_owned();
    let lost = text(fx.git_stdout(["hash-object", "lost.txt"]));
    for id in [kept.as_str(), lost.trim()] {
        let path = fx
            .work_dir()
            .join(".git/objects")
            .join(&id[..2])
            .join(&id[2..]);
        let status = std::process::Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let fx = fx
        .write_executable("hook.sh", format!("#!/bin/sh\necho {kept}\n"))
        .git(["config", "gc.recentObjectsHook", "./hook.sh"]);
    let (theirs, ours, diagnostics) = commit_both(&fx, "hooked", true);
    let mine = cruft_objects(&ours);
    assert_eq!(mine, cruft_objects(&theirs), "{diagnostics:?}");
    assert_eq!(mine.1, std::slice::from_ref(&kept));
    assert_eq!(maintained_state(&ours), maintained_state(&theirs));
    // Without hooks the tasks that need the hook are skipped with a
    // warning; the others run.
    let (_, ours, diagnostics) = commit_both(&fx, "unhooked", false);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.contains("gc.recentObjectsHook")),
        "{diagnostics:?}"
    );
    assert_eq!(cruft_objects(&ours).0, 0);
    assert!(!maintained_state(&ours).1);
}
