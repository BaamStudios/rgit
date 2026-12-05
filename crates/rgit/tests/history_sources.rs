// SPDX-License-Identifier: MIT
//! The history as the repository handle shared with the command line
//! sees it (#723): replace refs, the graft file, shallow clones, the
//! commit-graph and the reftable format, each compared with what the
//! reference `git` prints for the same question.

use rgit::{LogOptions, MapEnv, OpenOptions, Order, Repository};
use rgit_difftest::Fixture;

fn open_at(path: impl AsRef<std::path::Path>) -> Repository {
    OpenOptions::isolated()
        .open(path)
        .expect("open the fixture repository")
}

fn open(fx: &Fixture) -> Repository {
    open_at(fx.work_dir())
}

fn lines(bytes: Vec<u8>) -> Vec<String> {
    String::from_utf8(bytes)
        .expect("git output is UTF-8 in these tests")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn log_ids(repo: &Repository, options: LogOptions) -> Vec<String> {
    repo.log(options)
        .expect("start the walk")
        .map(|c| c.expect("read a commit").id.to_string())
        .collect()
}

/// `git log --format=%H %P` as lines.
fn log_with_parents(repo: &Repository, options: LogOptions) -> Vec<String> {
    repo.log(options)
        .expect("start the walk")
        .map(|c| {
            let c = c.expect("read a commit");
            let mut line = c.id.to_string();
            line.push(' ');
            let parents: Vec<String> = c.parents.iter().map(ToString::to_string).collect();
            line.push_str(&parents.join(" "));
            line
        })
        .collect()
}

/// Five commits on `main` with a merge of `side` in the middle.
fn history() -> Fixture {
    let mut fx = Fixture::new().git(["init", "-q", "-b", "main"]);
    for n in 1..=3 {
        fx = fx
            .write("f.txt", format!("{n}\n"))
            .git(["add", "f.txt"])
            .git(["commit", "-q", "-m", &format!("c{n}")])
            .tick();
    }
    fx.git(["switch", "-q", "-c", "side", "HEAD~1"])
        .write("s.txt", "side\n")
        .git(["add", "s.txt"])
        .git(["commit", "-q", "-m", "side"])
        .tick()
        .git(["switch", "-q", "main"])
        .git(["merge", "-q", "--no-edit", "side"])
        .tick()
        .write("f.txt", "5\n")
        .git(["commit", "-q", "-am", "c5"])
}

/// The cases of `rev-list` the log is compared with.
fn assert_log_like_git(fx: &Fixture, repo: &Repository, dir: &str) {
    let cases: Vec<(&[&str], LogOptions)> = vec![
        (&["HEAD"], LogOptions::new()),
        (
            &["--topo-order", "HEAD"],
            LogOptions::new().order(Order::Topological),
        ),
        (
            &["--first-parent", "HEAD"],
            LogOptions::new().first_parent(true),
        ),
        (&["side..main"], LogOptions::new().rev("side..main")),
    ];
    for (args, options) in cases {
        let mut command = vec!["-C", dir, "rev-list"];
        command.extend_from_slice(args);
        assert_eq!(
            log_ids(repo, options),
            lines(fx.git_stdout(&command)),
            "rev-list {args:?} in {dir}"
        );
    }
}

#[test]
fn log_and_rev_parse_follow_replace_refs() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    // Replace the parent of `c5` (the merge) with `c2`: the history
    // behind it loses the merge.
    let fx = fx.git(["replace", "HEAD~1", "HEAD~2"]);
    let repo = open(&fx);
    assert_log_like_git(&fx, &repo, ".");
    for spec in ["HEAD~1", "HEAD~2", "HEAD^{tree}", "HEAD~1^{tree}"] {
        assert_eq!(
            repo.rev_parse(spec).expect(spec).to_string(),
            lines(fx.git_stdout(["rev-parse", spec]))[0],
            "rev-parse {spec}"
        );
    }
    let parsed = log_with_parents(&repo, LogOptions::new().max_count(3));
    let expected = lines(fx.git_stdout(["log", "-3", "--format=%H %P"]));
    assert_eq!(parsed, expected);

    // `core.useReplaceRefs=false` reads the stored objects.
    let repo = OpenOptions::isolated()
        .config_override("core.useReplaceRefs", Some("false"))
        .open(fx.work_dir())
        .expect("open");
    assert_eq!(
        log_ids(&repo, LogOptions::new()),
        lines(fx.git_stdout(["--no-replace-objects", "rev-list", "HEAD"]))
    );
}

#[test]
fn log_follows_the_graft_file() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    // `c5` grafted onto `c1`.
    let head = lines(fx.git_stdout(["rev-parse", "HEAD"]))[0].clone();
    let root = lines(fx.git_stdout(["rev-list", "--max-parents=0", "HEAD"]))[0].clone();
    let fx = fx.write(".git/info/grafts", format!("{head} {root}\n"));
    let repo = open(&fx);
    assert_log_like_git(&fx, &repo, ".");
    assert_eq!(
        log_with_parents(&repo, LogOptions::new()),
        lines(fx.git_stdout(["log", "--format=%H %P"]))
    );
    assert_eq!(
        repo.rev_parse("HEAD~1").expect("HEAD~1").to_string(),
        root,
        "HEAD~1 is the grafted parent"
    );
}

#[test]
fn a_malformed_graft_line_is_a_diagnostic() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.write(".git/info/grafts", "not a graft\n");
    let repo = open(&fx);
    assert_eq!(
        log_ids(&repo, LogOptions::new()),
        lines(fx.git_stdout(["rev-list", "HEAD"]))
    );
    let texts: Vec<String> = repo
        .take_diagnostics()
        .into_iter()
        .map(|d| d.to_string())
        .collect();
    assert!(
        texts.contains(&"error: bad graft data: not a graft".to_owned()),
        "{texts:?}"
    );
}

#[test]
fn log_reads_a_shallow_clone_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().display());
    let fx = fx.git(["clone", "-q", "--depth", "2", &url, "shallow"]);
    let repo = open_at(fx.work_dir().join("shallow"));
    assert_eq!(
        log_with_parents(&repo, LogOptions::new()),
        lines(fx.git_stdout(["-C", "shallow", "log", "--format=%H %P"]))
    );
}

#[test]
fn log_uses_the_commit_graph_and_agrees_with_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["commit-graph", "write", "--reachable"])
        // A commit the graph does not have yet.
        .write("f.txt", "6\n")
        .git(["commit", "-q", "-am", "c6"]);
    assert!(
        fx.work_dir()
            .join(".git/objects/info/commit-graph")
            .is_file()
    );
    let repo = open(&fx);
    assert_log_like_git(&fx, &repo, ".");
    assert_eq!(
        log_with_parents(&repo, LogOptions::new()),
        lines(fx.git_stdout(["log", "--format=%H %P"]))
    );
    // Merge bases use the generation numbers of the graph.
    assert_eq!(
        log_ids(&repo, LogOptions::new().rev("side...main")),
        lines(fx.git_stdout(["rev-list", "side...main"]))
    );
}

#[test]
fn reftable_repositories_are_read() {
    let fx = Fixture::new().git(["init", "-q", "-b", "main", "--ref-format=reftable"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("a.txt", "a\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("a.txt", "b\n")
        .git(["commit", "-q", "-am", "two"])
        .git(["tag", "v1", "HEAD~1"])
        .git(["branch", "topic", "HEAD~1"]);
    let repo = open(&fx);
    let head = repo.head().expect("HEAD");
    assert_eq!(
        head.id().map(|id| id.to_string()),
        Some(lines(fx.git_stdout(["rev-parse", "HEAD"]))[0].clone())
    );
    for spec in ["HEAD", "v1", "topic", "main~1", "HEAD@{1}", "main@{0}"] {
        assert_eq!(
            repo.rev_parse(spec).expect(spec).to_string(),
            lines(fx.git_stdout(["rev-parse", spec]))[0],
            "rev-parse {spec}"
        );
    }
    let names: Vec<String> = repo
        .references("refs/")
        .expect("references")
        .into_iter()
        .map(|r| r.name.to_string())
        .collect();
    assert_eq!(
        names,
        lines(fx.git_stdout(["for-each-ref", "--format=%(refname)"]))
    );
    assert_eq!(
        log_ids(&repo, LogOptions::new().rev("main").rev("^topic")),
        lines(fx.git_stdout(["rev-list", "main", "^topic"]))
    );
}

#[test]
fn the_object_directory_variables_of_the_environment_are_not_read() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let empty = fx.work_dir().join("empty-objects");
    std::fs::create_dir_all(&empty).expect("create a directory");
    let repo = OpenOptions::isolated()
        .environment(MapEnv::new([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_OBJECT_DIRECTORY", empty.to_str().expect("UTF-8 path")),
            ("GIT_INDEX_FILE", "/nonexistent/index"),
        ]))
        .open(fx.work_dir())
        .expect("open");
    assert_eq!(
        log_ids(&repo, LogOptions::new()),
        lines(fx.git_stdout(["rev-list", "HEAD"]))
    );
}
