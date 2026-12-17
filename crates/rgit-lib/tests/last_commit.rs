// SPDX-License-Identifier: MIT
//! `Repository::last_commits` against the reference `git`: for every entry
//! of a directory the commit `git log -1 <commit> -- <dir>/<entry>` shows,
//! on generated histories with merges, renames, deleted and re-added
//! files and nested directories, with and without a commit-graph and
//! changed-path Bloom filters.

use std::path::Path;
use std::time::Duration;

use rgit::{Cancel, Error, LastCommitOptions, ObjectId, OpenOptions, Repository};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// A small deterministic random number generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n
    }
}

fn files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|e| e.expect("entry").path())
        .collect();
    names.sort();
    for path in names {
        if path.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if path.is_dir() {
            files(&path, base, out);
        } else {
            out.push(
                path.strip_prefix(base)
                    .expect("inside")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
}

fn tracked(fx: &Fixture) -> Vec<String> {
    let mut out = Vec::new();
    files(&fx.work_dir(), &fx.work_dir(), &mut out);
    out
}

const DIRS: [&str; 4] = ["", "src/", "src/deep/", "docs/"];

/// One random change committed on the current branch.
fn change(mut fx: Fixture, rng: &mut Rng, counter: &mut usize, tick: bool) -> Fixture {
    *counter += 1;
    let existing = tracked(&fx);
    let kind = if existing.len() < 3 { 0 } else { rng.next(10) };
    let pick = |rng: &mut Rng| existing[rng.next(existing.len())].clone();
    match kind {
        // add a file
        0 | 1 => {
            let dir = DIRS[rng.next(DIRS.len())];
            let name = format!("{dir}f{}.txt", rng.next(12));
            fx = fx.write(&name, format!("new {counter}\n"));
        }
        // modify
        2..=4 => {
            let name = pick(rng);
            fx = fx.write(&name, format!("edit {counter}\n"));
        }
        // delete
        5 => {
            let name = pick(rng);
            fx = fx.remove(&name);
        }
        // rename
        6 => {
            let name = pick(rng);
            let dir = DIRS[rng.next(DIRS.len())];
            let to = format!("{dir}m{counter}.txt");
            std::fs::create_dir_all(fx.work_dir().join(&to).parent().expect("parent"))
                .expect("mkdir");
            fx = fx.git(["mv", &name, &to]);
        }
        // back to an earlier content (same blob as long ago)
        7 => {
            let name = pick(rng);
            fx = fx.write(&name, "same\n");
        }
        // executable bit
        8 => {
            let name = pick(rng);
            fx = fx.write_executable(&name, format!("exec {counter}\n"));
        }
        // a commit that changes nothing
        _ => {
            fx = fx.git(["commit", "-q", "--allow-empty", "-m", "empty"]);
            return if tick { fx.tick() } else { fx };
        }
    }
    fx = fx.git(["add", "-A"]);
    // Nothing to commit (a write of the same content): make an empty one.
    fx = fx.git([
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        &format!("change {counter}"),
    ]);
    if tick { fx.tick() } else { fx }
}

/// A history of `steps` changes with side branches merged in.
fn generate(seed: u64, steps: usize, tick: bool) -> Fixture {
    let mut rng = Rng(seed);
    let mut counter = 0;
    let mut fx = Fixture::new();
    if fx.is_skipped() {
        return fx;
    }
    fx = fx
        .git(["init", "-q", "-b", "main"])
        .write("README", "readme\n")
        .write("src/main.rs", "main\n")
        .write("src/deep/a.rs", "a\n")
        .write("docs/guide.txt", "guide\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "start"]);
    if tick {
        fx = fx.tick();
    }
    let mut side = 0;
    for _ in 0..steps {
        if rng.next(5) == 0 {
            // A side branch with one to three changes, merged back
            // after one or two more on main.
            side += 1;
            let branch = format!("side{side}");
            fx = fx.git(["switch", "-q", "-c", &branch]);
            for _ in 0..=rng.next(3) {
                fx = change(fx, &mut rng, &mut counter, tick);
            }
            fx = fx.git(["switch", "-q", "main"]);
            for _ in 0..rng.next(3) {
                fx = change(fx, &mut rng, &mut counter, tick);
            }
            let strategy: &[&str] = match rng.next(4) {
                0 => &["-s", "ours"],
                1 => &["-X", "theirs"],
                _ => &["-X", "ours"],
            };
            let mut args = vec!["merge", "-q", "--no-edit", "--no-ff"];
            args.extend(strategy);
            args.push(&branch);
            let out = fx.git_output(&args);
            if !out.status.success() {
                // modify/delete conflicts: take the commit as it is.
                fx.git_stdout(["merge", "--abort"]);
            }
            if tick {
                fx = fx.tick();
            }
        } else {
            fx = change(fx, &mut rng, &mut counter, tick);
        }
    }
    fx
}

fn id(repo: &Repository, rev: &str) -> ObjectId {
    repo.rev_parse(rev).expect("revision")
}

/// `git log -1` for each entry against `last_commits`.
fn check(fx: &Fixture, commit: &str, dir: &str) -> rgit::LastCommits {
    let repo = open(fx);
    let at = id(&repo, commit);
    let got = repo
        .last_commits(&at, dir, LastCommitOptions::new())
        .expect("last_commits");
    assert!(got.complete);
    let spec = if dir.is_empty() {
        at.to_hex()
    } else {
        format!("{}:{dir}", at.to_hex())
    };
    let listing =
        String::from_utf8(fx.git_stdout(["ls-tree", "--name-only", &spec])).expect("utf-8");
    let names: Vec<&str> = listing.lines().collect();
    assert_eq!(
        got.entries.len(),
        names.len(),
        "entries of {dir:?} at {commit}"
    );
    for (entry, name) in got.entries.iter().zip(&names) {
        assert_eq!(entry.name, name.as_bytes());
        let path = if dir.is_empty() {
            (*name).to_owned()
        } else {
            format!("{dir}/{name}")
        };
        let expected = String::from_utf8(fx.git_stdout([
            "--literal-pathspecs",
            "log",
            "-1",
            "--format=%H",
            &at.to_hex(),
            "--",
            &path,
        ]))
        .expect("utf-8");
        assert_eq!(
            entry.commit.map(|c| c.to_hex()).unwrap_or_default(),
            expected.trim(),
            "last commit of {path} at {commit}"
        );
    }
    got
}

fn check_all(fx: &Fixture) {
    for commit in ["HEAD", "HEAD~7", "HEAD~20"] {
        for dir in ["", "src", "src/deep", "docs", "/src/"] {
            let repo = open(fx);
            let at = repo.rev_parse(commit);
            let Ok(at) = at else { continue };
            let spec = if dir.is_empty() {
                at.to_hex()
            } else {
                format!("{}:{}", at.to_hex(), dir.trim_matches('/'))
            };
            let exists = fx.git_output(["cat-file", "-e", &spec]).status.success();
            if !exists {
                continue;
            }
            check(fx, commit, dir.trim_matches('/'));
        }
    }
}

fn run_modes(seed: u64, steps: usize, tick: bool) {
    let fx = generate(seed, steps, tick);
    if fx.is_skipped() {
        return;
    }
    let merges = fx.git_stdout(["rev-list", "--merges", "--count", "HEAD"]);
    assert!(
        String::from_utf8_lossy(&merges).trim() != "0",
        "the generated history has merges"
    );
    check_all(&fx);
    let fx = fx.git(["commit-graph", "write", "--reachable"]);
    check_all(&fx);
    let fx = fx.git(["commit-graph", "write", "--reachable", "--changed-paths"]);
    check_all(&fx);
}

#[test]
fn generated_history_one() {
    run_modes(1, 60, true);
}

#[test]
fn generated_history_two() {
    run_modes(2, 60, true);
}

#[test]
fn generated_history_three() {
    run_modes(3, 80, true);
}

#[test]
fn generated_history_equal_dates() {
    run_modes(4, 50, false);
}

/// A merge that took a file from its second parent unchanged, files
/// deleted and added again, a rename and a deep path.
#[test]
fn merges_renames_and_readded_files() {
    let fx = Fixture::new();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["init", "-q", "-b", "main"])
        .write("d/keep", "keep\n")
        .write("d/gone", "one\n")
        .write("d/sub/x", "x\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .git(["switch", "-q", "-c", "side"])
        .write("d/side", "side\n")
        .write("d/sub/x", "x2\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "side"])
        .tick()
        .git(["switch", "-q", "main"])
        .remove("d/gone")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "delete gone"])
        .tick()
        .write("d/gone", "one\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "gone again"])
        .tick()
        .git(["merge", "-q", "--no-edit", "--no-ff", "side"])
        .tick()
        .git(["mv", "d/keep", "d/kept"])
        .git(["commit", "-q", "-m", "rename"])
        .tick()
        .git(["commit-graph", "write", "--reachable", "--changed-paths"]);
    for dir in ["d", "d/sub", ""] {
        check(&fx, "HEAD", dir);
        check(&fx, "HEAD~2", dir);
    }
}

#[test]
fn time_budget_returns_a_partial_result() {
    let fx = generate(5, 30, true);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let head = id(&repo, "HEAD");
    let partial = repo
        .last_commits(
            &head,
            "src",
            LastCommitOptions::new().time_budget(Duration::ZERO),
        )
        .expect("partial");
    assert!(!partial.complete);
    assert!(partial.entries.iter().all(|e| e.commit.is_none()));
    let full = repo
        .last_commits(
            &head,
            "src",
            LastCommitOptions::new().time_budget(Duration::from_secs(600)),
        )
        .expect("full");
    assert!(full.complete);
    assert!(full.entries.iter().all(|e| e.commit.is_some()));
    assert!(full.get("main.rs").is_some());
}

#[test]
fn cancelled_and_bad_arguments() {
    let fx = generate(6, 10, true);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let head = id(&repo, "HEAD");
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(matches!(
        repo.last_commits(&head, "src", LastCommitOptions::new().cancel(cancel)),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        repo.last_commits(&head, "nope", LastCommitOptions::new()),
        Err(Error::PathNotFound { .. })
    ));
    assert!(matches!(
        repo.last_commits(&head, "README", LastCommitOptions::new()),
        Err(Error::PathNotFound { .. })
    ));
    assert!(matches!(
        repo.last_commits(&head, "src/../docs", LastCommitOptions::new()),
        Err(Error::InvalidArgument { .. })
    ));
    let blob = id(&repo, "HEAD:README");
    assert!(
        repo.last_commits(&blob, "", LastCommitOptions::new())
            .is_err()
    );
}

/// Many short random histories.
#[test]
fn many_generated_histories() {
    for seed in 10..30 {
        run_modes(seed, 35, seed % 4 != 0);
    }
}

/// A subset of names gives what the full call gives for these names, with
/// a walk that is not longer.
#[test]
fn names_subset_equals_the_full_call_restricted() {
    for seed in [3u64, 11, 29] {
        let fx = generate(seed, 40, true);
        if fx.is_skipped() {
            return;
        }
        let fx = fx.git(["commit-graph", "write", "--reachable", "--changed-paths"]);
        let repo = open(&fx);
        let head = id(&repo, "HEAD");
        for dir in DIRS {
            let full = repo
                .last_commits(&head, dir, LastCommitOptions::new())
                .expect("full");
            let all: Vec<_> = full.entries.iter().map(|e| e.name.clone()).collect();
            // every second entry, plus one that does not exist
            let mut pick: Vec<_> = all.iter().step_by(2).cloned().collect();
            pick.push("no-such-entry".into());
            let part = repo
                .last_commits(&head, dir, LastCommitOptions::new().names(&pick))
                .expect("subset");
            assert!(part.complete);
            let expected: Vec<_> = full
                .entries
                .iter()
                .filter(|e| pick.contains(&e.name))
                .cloned()
                .collect();
            assert_eq!(part.entries, expected, "seed {seed} dir {dir:?}");
            assert!(
                part.commits_visited <= full.commits_visited,
                "seed {seed} dir {dir:?}: {} > {}",
                part.commits_visited,
                full.commits_visited
            );
            let none = repo
                .last_commits(&head, dir, LastCommitOptions::new().names(["nope"]))
                .expect("none");
            assert!(none.entries.is_empty() && none.complete && none.commits_visited == 0);
        }
    }
}
