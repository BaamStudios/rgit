// SPDX-License-Identifier: MIT
//! Differential tests of the sparse index against the reference git: every
//! step runs with both binaries from the same state (git's result of the
//! step before), so rgit reads indexes git wrote; the index check reads
//! the index rgit wrote with git (version, entry count, entries), so git
//! reads rgit's sparse directory entries. `ls-files --sparse` shows the
//! sparse directory entries themselves.

use rgit_difftest::Fixture;

fn fixture() -> Fixture {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("a", "a\n")
        .write("e", "e\n")
        .write("folder1/a", "a\n")
        .write("folder1/0/1", "1\n")
        .write("folder1/0/0/0", "0\n")
        .write("folder2/a", "a\n")
        .write("deep/a", "a\n")
        .write("deep/deeper1/a", "a\n")
        .write("deep/deeper1/deepest/a", "a\n")
        .write("deep/deeper2/a", "a\n")
        .write("x/a", "a\n");
    // Racily clean index entries would make git see the files as
    // modified; the index is written a second after them.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let fx = fx
        .git(["add", "."])
        .git(["commit", "-q", "-m", "initial"])
        .git(["checkout", "-q", "-b", "side"])
        .write("folder1/a", "side\n")
        .write("folder2/new", "new\n")
        .write("newdir/n", "n\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "side"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let fx = fx.git(["checkout", "-q", "main"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fx.git(["update-index", "--refresh"])
        .git(["config", "advice.sparseIndexExpanded", "false"])
        .tick()
}

const FILES: [&str; 3] = ["config.worktree", "info/sparse-checkout", "config"];

#[track_caller]
fn step(fx: &mut Fixture, args: &[&str]) {
    let mut c = fx.compare(args);
    for f in FILES {
        c = c.git_file(f);
    }
    c.run();
}

fn sparse_index(fx: &mut Fixture, cone: &[&str]) {
    step(fx, &["sparse-checkout", "init", "--cone", "--sparse-index"]);
    let mut args = vec!["sparse-checkout", "set"];
    args.extend_from_slice(cone);
    step(fx, &args);
    step(fx, &["ls-files", "--sparse", "--stage"]);
}

#[test]
fn collapse_and_expand() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    step(&mut fx, &["status"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["ls-files"]);
    step(&mut fx, &["sparse-checkout", "set", "deep/deeper1", "x"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["sparse-checkout", "set"]);
    step(&mut fx, &["ls-files", "--sparse"]);
    step(&mut fx, &["sparse-checkout", "add", "folder1"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["sparse-checkout", "init", "--no-sparse-index"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["sparse-checkout", "init", "--sparse-index"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["sparse-checkout", "disable"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}

#[test]
fn commands_on_a_sparse_index() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    // Directories appearing and changing outside the cone.
    step(&mut fx, &["checkout", "side"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["checkout", "main"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["reset", "--soft", "side"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["diff", "--cached", "--stat"]);
    step(&mut fx, &["reset", "--hard"]);
    step(&mut fx, &["reset", "side", "--", "folder1/a"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["reset", "--hard"]);
    // Changes inside the cone.
    fx = fx.write("deep/a", "changed\n");
    step(&mut fx, &["add", "deep/a"]);
    step(&mut fx, &["commit", "-q", "-m", "deep"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["cat-file", "-p", ":folder1/a"]);
    step(&mut fx, &["rev-parse", ":deep/a"]);
    // Whole sparse directories as one entry.
    step(&mut fx, &["rm", "--sparse", "-r", "-q", "folder2"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["reset", "--hard"]);
    step(&mut fx, &["rm", "--sparse", "folder1/*"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["reset", "--hard"]);
    step(&mut fx, &["checkout-index", "-f", "--", "folder1/"]);
    step(&mut fx, &["checkout-index", "--", "folder1/a"]);
    step(&mut fx, &["sparse-checkout", "reapply"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}

#[test]
fn files_present_outside_the_cone() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    step(
        &mut fx,
        &["config", "--unset", "advice.sparseIndexExpanded"],
    );
    fx = fx.write("folder1/a", "edited\n");
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage", "-t"]);
    step(&mut fx, &["add", "--refresh", "folder1/a"]);
    step(&mut fx, &["add", "--sparse", "folder1/a"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage", "-t"]);
    step(&mut fx, &["commit", "-q", "-m", "folder1"]);
    step(&mut fx, &["sparse-checkout", "reapply"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}

#[test]
fn hot_paths_inside_the_cone() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    fx = fx.write("deep/a", "changed\n").write("deep/new", "new\n");
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["diff"]);
    step(&mut fx, &["add", "-A"]);
    step(&mut fx, &["diff", "--cached", "--name-status"]);
    step(&mut fx, &["diff", "HEAD", "--stat"]);
    step(&mut fx, &["commit", "-q", "-m", "in cone"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    fx = fx.write("deep/deeper1/a", "more\n");
    step(&mut fx, &["commit", "-q", "-a", "-m", "all"]);
    step(&mut fx, &["reset", "-q", "HEAD~1"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    // Trees outside the cone that differ: expanded file by file.
    step(&mut fx, &["reset", "-q", "side"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    // Unpacking into the work tree writes the index collapsed completely
    // (#793), also directories the index read listed file by file.
    step(&mut fx, &["reset", "-q", "--hard", "HEAD"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}

/// After `reset <rev>` and `status` the index file lists every directory
/// outside the cone file by file (no sparse directory entry); the
/// commands unpacking trees into the work tree write it collapsed
/// completely (#793), the others keep the listing.
#[test]
fn unpacking_collapses_completely() {
    let commands: [&[&str]; 8] = [
        &["reset", "-q", "--hard", "HEAD"],
        &["reset", "-q", "--keep", "HEAD"],
        &["reset", "-q", "HEAD"],
        &["checkout", "-q", "-b", "topic"],
        &["checkout", "-q", "-B", "main"],
        &["switch", "-q", "-C", "topic"],
        &["read-tree", "-m", "-u", "HEAD"],
        &["read-tree", "-m", "HEAD"],
    ];
    for args in commands {
        let mut fx = fixture();
        sparse_index(&mut fx, &["deep"]);
        step(&mut fx, &["reset", "-q", "side"]);
        step(&mut fx, &["status", "--porcelain=v2"]);
        // The same without the files: only the index lists them.
        fx = fx.remove_if_present("folder1").remove_if_present("folder2");
        step(&mut fx, args);
        step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    }
}

/// `reset <rev>` expands the sparse index, with the hint, when a sparse
/// directory differs from `<rev>` (#793); limited by a pathspec to the
/// directories it reaches.
#[test]
fn reset_expansion_hint() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    step(
        &mut fx,
        &["config", "--unset", "advice.sparseIndexExpanded"],
    );
    step(&mut fx, &["reset", "-q", "side", "--", "deep"]);
    step(&mut fx, &["reset", "-q", "side", "--", "folder1"]);
    step(&mut fx, &["reset", "-q", "--hard", "main"]);
    step(&mut fx, &["reset", "-q", "side"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}

/// The commands working on sparse directory entries do not read the
/// trees below them: they succeed with such a tree missing.
#[test]
fn sparse_directories_are_not_read() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["sparse-checkout", "init", "--cone", "--sparse-index"])
        .git(["sparse-checkout", "set", "deep"]);
    let tree = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:folder1/0"])).unwrap();
    let tree = tree.trim();
    let fx = fx.remove(format!(".git/objects/{}/{}", &tree[..2], &tree[2..]));
    let rgit = |args: &[&str]| run_rgit(&fx, args);
    std::fs::write(fx.work_dir().join("deep/a"), "changed\n").unwrap();
    rgit(&["status"]);
    rgit(&["diff"]);
    rgit(&["add", "deep/a"]);
    rgit(&["diff", "--cached"]);
    rgit(&["commit", "-q", "-m", "deep"]);
    rgit(&["reset", "-q", "HEAD~1"]);
    rgit(&["reset", "-q", "--hard", "HEAD"]);
    rgit(&["switch", "-q", "-c", "topic"]);
    rgit(&["switch", "-q", "main"]);
}

/// Runs rgit in the fixture's work tree itself (no copies, so stat data
/// and timestamps stay as they are).
fn run_rgit(fx: &Fixture, args: &[&str]) {
    let home = fx.home_dir();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .args(args)
        .current_dir(fx.work_dir())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The entry count in the header of the fixture's index file.
fn index_entries(fx: &Fixture) -> u32 {
    let bytes = std::fs::read(fx.work_dir().join(".git/index")).unwrap();
    u32::from_be_bytes(bytes[8..12].try_into().unwrap())
}

/// `status` writes the index back after converting it between full and
/// sparse on reading, also when no entry is racily clean or refreshed
/// (#802: t1092 "index.sparse disabled inline uses full index" passed only
/// while the entries happened to be racy). The fixture's entries are a
/// second older than the index, so nothing else makes status write.
#[test]
fn status_writes_a_converted_index() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["sparse-checkout", "init", "--cone", "--sparse-index"])
        .git(["sparse-checkout", "set", "deep"]);
    // `sparse-checkout` checks the cone's files out again: an index
    // written in the same second would see them racily clean.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let fx = fx.git(["update-index", "--refresh"]);
    let sparse = index_entries(&fx);
    // Sparse file, sparse index off: written in full.
    run_rgit(&fx, &["-c", "index.sparse=false", "status"]);
    let full = index_entries(&fx);
    assert!(
        full > sparse,
        "full index: {full} entries, sparse: {sparse}"
    );
    // Full file, sparse index on: written sparse again.
    run_rgit(&fx, &["status"]);
    assert_eq!(index_entries(&fx), sparse);
}

#[test]
fn sparse_directories_stay_whole() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    // Plumbing and porcelain that read the index without its files.
    for args in [
        &["write-tree"][..],
        &["diff-files"],
        &["diff-index", "--cached", "HEAD"],
        &["grep", "--cached", "-n", "a", "--", "folder1"],
        &["grep", "--cached", "-c", "a"],
        &["ls-files", "--sparse", "-s", "folder2"],
        &["cat-file", "-p", ":folder2/a"],
        &["rev-parse", ":folder1/0/1"],
        &["clean", "-n"],
        &["restore", "--source=side", "--staged", "."],
        &["ls-files", "--sparse", "--stage"],
        &["reset", "--hard"],
        &["rm", "--cached", "-r", "folder1"],
        &["ls-files", "--sparse", "--stage"],
        &["reset", "--hard"],
    ] {
        step(&mut fx, args);
    }
    // update-index on files inside the cone and on a directory outside it.
    fx = fx.write("deep/a", "u\n");
    step(&mut fx, &["update-index", "deep/a"]);
    step(&mut fx, &["update-index", "--again"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["commit", "-q", "-a", "-m", "u"]);
    // Moving between commits that differ outside the cone.
    step(&mut fx, &["switch", "-q", "side"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["switch", "-q", "main"]);
    step(&mut fx, &["cherry-pick", "side"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    fx = fx.write("deep/a", "stashed\n");
    step(&mut fx, &["stash", "-q"]);
    step(&mut fx, &["stash", "pop", "-q"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
}

#[test]
fn literal_paths_inside_sparse_directories() {
    // `checkout side -- 'folder1/*'` is skipped on Windows, see
    // `checkout_of_a_tree_over_all_paths_expands`.
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    for args in [
        &["add", "folder1/0"][..],
        &["add", "folder1/0/1"],
        &["add", "folder1/*"],
        &["restore", "folder1/0"],
        &["restore", "--source=side", "--staged", "folder1/*"],
        &["checkout", "side", "--", "folder1/*"],
        &["mv", "folder1/0", "deep/0"],
        &["mv", "folder1", "folder3"],
        &["ls-files", "x"],
        &["ls-files", "deep/deeper1/zzz"],
        &["ls-files", "deep/deeper1/a"],
        &["ls-files", "folder3"],
    ] {
        if cfg!(windows) && args[0] == "checkout" {
            continue;
        }
        step(&mut fx, args);
    }
    fx = fx.write("deep/a", "changed\n");
    step(&mut fx, &["commit", "--dry-run", "-a", "-m", "x"]);
}

/// With `core.ignoreCase` (always on Windows) a literal path below a sparse
/// directory is just as unknown as without it: `add` says so (Git for Windows
/// 2.56.1, `fatal: pathspec ... did not match`), a wildcard that takes in
/// the directory gives the sparse advice, and neither reads the missing
/// directory. The stat settings keep the copies the harness makes between
/// the two runs of a step from counting as modified, so that the state really
/// has sparse directories (as it has on Windows).
#[test]
fn ignore_case_paths_inside_sparse_directories() {
    let mut fx = fixture()
        .git(["config", "core.ignorecase", "true"])
        .git(["config", "core.checkStat", "minimal"])
        .git(["config", "core.trustCtime", "false"]);
    sparse_index(&mut fx, &["deep"]);
    for args in [
        &["add", "folder1/0"][..],
        &["add", "folder1/0/1"],
        &["add", "folder1/*"],
        &["add", "FOLDER1/0"],
        &["restore", "folder1/0"],
        &["restore", "--source=side", "--staged", "folder1/*"],
        &["mv", "folder1/0", "deep/0"],
        &["ls-files", "folder1"],
    ] {
        step(&mut fx, args);
    }
}

/// A rebase onto a branch that differs outside the cone keeps the sparse
/// index (it checks the local changes and the work tree without expanding
/// the index) and ends with the index and files git has.
#[test]
fn rebase_keeps_sparse_directories() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    step(&mut fx, &["switch", "-q", "-c", "topic"]);
    fx = fx.write("deep/a", "topic\n");
    step(&mut fx, &["commit", "-q", "-a", "-m", "topic"]);
    fx = fx.write("deep/deeper2/a", "topic2\n");
    step(&mut fx, &["commit", "-q", "-a", "-m", "topic 2"]);
    step(&mut fx, &["rebase", "side"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
    step(&mut fx, &["log", "--format=%s", "-3"]);
    // Local changes in the cone still stop it.
    step(&mut fx, &["reset", "-q", "--hard", "HEAD~2"]);
    fx = fx.write("deep/a", "dirty\n");
    step(&mut fx, &["rebase", "main"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}

#[test]
fn checkout_of_a_tree_over_all_paths_expands() {
    // Only Linux and macOS: there the file copies the harness makes between
    // the two runs of a step look modified to `sparse-checkout set` (the
    // index records inode and change time), which leaves every file in place
    // and the index not sparse, so this step starts from a full index. On
    // Windows the state is a real sparse index, and git (2.56.1, Linux and
    // Git for Windows alike) then mishandles the checkout: it writes only some
    // of the files outside the cone and leaves duplicate, unsorted entries in
    // the index (`git fsck`: treeNotSorted, `ls-files`: "unordered stage
    // entries"). Not reproduced: it is a git defect.
    if cfg!(windows) {
        return;
    }
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    step(
        &mut fx,
        &["config", "--unset", "advice.sparseIndexExpanded"],
    );
    // Paths outside the cone are written and the index says so, as in git.
    step(&mut fx, &["checkout", "side", "--", "."]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
    step(&mut fx, &["status", "--porcelain=v2"]);
}

/// A pathspec inside the cone does not expand the sparse index (t1092
/// "sparse-index is not expanded"), a pathspec reaching sparse directories
/// does.
#[test]
fn checkout_of_a_tree_over_cone_paths_does_not_expand() {
    let mut fx = fixture();
    sparse_index(&mut fx, &["deep"]);
    step(&mut fx, &["checkout", "side", "--", "deep"]);
    step(&mut fx, &["ls-files", "--sparse", "--stage"]);
}
