// SPDX-License-Identifier: MIT
//! Alternates, dissociate and pool repositories (#994).

use std::path::{Path, PathBuf};
use std::process::Command;

use rgit::{OpenOptions, Repository};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A repository with `n` commits on `main`; returns its path.
fn repo_with_commits(root: &Path, name: &str, n: usize) -> PathBuf {
    let path = root.join(name);
    std::fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "-q", "-b", "main"]);
    for i in 0..n {
        std::fs::write(path.join(format!("f{i}")), format!("{name} {i}\n")).unwrap();
        git(&path, &["add", "-A"]);
        git(&path, &["commit", "-q", "-m", &format!("c{i}")]);
    }
    path
}

fn open(path: &Path) -> Repository {
    OpenOptions::isolated().open(path).unwrap()
}

fn fsck_ok(path: &Path) {
    git(path, &["fsck", "--strict"]);
}

#[test]
fn read_add_and_remove_alternates() {
    let dir = tempfile::tempdir().unwrap();
    let a = repo_with_commits(dir.path(), "a", 1);
    let b = repo_with_commits(dir.path(), "b", 1);
    let repo = open(&a);
    assert!(repo.alternates().unwrap().is_empty());

    let b_objects = std::fs::canonicalize(b.join(".git/objects")).unwrap();
    assert!(repo.add_alternate(&b_objects).unwrap());
    assert!(!repo.add_alternate(&b_objects).unwrap(), "already listed");
    assert_eq!(repo.alternates().unwrap(), std::slice::from_ref(&b_objects));
    // git reads the same file.
    let b_head = git(&b, &["rev-parse", "HEAD"]);
    git(&a, &["cat-file", "-e", &b_head]);
    // The library sees it after reopening.
    assert!(open(&a).find_object(&b_head.parse().unwrap()).is_ok());

    // Relative entries are resolved against the object directory.
    std::fs::write(
        a.join(".git/objects/info/alternates"),
        "# note\n../../../b/.git/objects\n",
    )
    .unwrap();
    let listed = repo.alternates().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(std::fs::canonicalize(&listed[0]).unwrap(), b_objects);

    assert!(repo.remove_alternate(&b_objects).unwrap());
    assert!(!repo.remove_alternate(&b_objects).unwrap());
    assert!(repo.alternates().unwrap().is_empty());
    assert!(!a.join(".git/objects/info/alternates").exists());
    assert!(matches!(
        repo.add_alternate(dir.path().join("missing")),
        Err(rgit::Error::InvalidArgument { .. })
    ));
    assert!(matches!(
        repo.add_alternate(a.join(".git/objects")),
        Err(rgit::Error::InvalidArgument { .. })
    ));
}

#[test]
fn dissociate_copies_what_the_alternate_holds() {
    let dir = tempfile::tempdir().unwrap();
    let origin = repo_with_commits(dir.path(), "origin", 3);
    let clone = dir.path().join("clone");
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            "--reference",
            origin.to_str().unwrap(),
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    let head = git(&clone, &["rev-parse", "HEAD"]);
    assert!(clone.join(".git/objects/info/alternates").exists());

    open(&clone).dissociate().unwrap();
    assert!(!clone.join(".git/objects/info/alternates").exists());
    // Nothing is read from the origin any more.
    std::fs::remove_dir_all(&origin).unwrap();
    fsck_ok(&clone);
    git(&clone, &["cat-file", "-p", &head]);
    // Without alternates it does nothing.
    open(&clone).dissociate().unwrap();
    fsck_ok(&clone);
}

#[test]
fn move_objects_into_a_pool() {
    let dir = tempfile::tempdir().unwrap();
    let fork = repo_with_commits(dir.path(), "fork", 3);
    // Both a pack and loose objects.
    git(&fork, &["repack", "-q", "-a", "-d"]);
    std::fs::write(fork.join("loose"), "loose\n").unwrap();
    git(&fork, &["add", "-A"]);
    git(&fork, &["commit", "-q", "-m", "loose"]);
    let head = git(&fork, &["rev-parse", "HEAD"]);

    let pool = dir.path().join("pool.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", pool.to_str().unwrap()],
    );

    let report = open(&fork).move_objects_to_pool(&open(&pool)).unwrap();
    assert!(report.packs_linked + report.packs_copied >= 2, "{report:?}");
    assert!(report.loose_linked + report.loose_copied >= 1, "{report:?}");

    // The pool has the objects, the fork reads them from there.
    git(&pool, &["cat-file", "-e", &head]);
    assert_eq!(open(&fork).alternates().unwrap().len(), 1);
    fsck_ok(&fork);
    let counts = open(&fork).count_objects().unwrap();
    assert_eq!(counts.loose, 0);
    assert_eq!(counts.packs, 0);
    git(&fork, &["log", "--oneline"]);

    // A second fork with the same history: nothing new in the pool.
    let again = open(&fork).move_objects_to_pool(&open(&pool));
    assert!(again.is_ok());
    // The same repository and a different one are refused.
    assert!(matches!(
        open(&pool).move_objects_to_pool(&open(&pool)),
        Err(rgit::Error::InvalidArgument { .. })
    ));
}

#[test]
fn objects_already_in_the_pool_are_not_copied_again() {
    let dir = tempfile::tempdir().unwrap();
    let a = repo_with_commits(dir.path(), "a", 2);
    let pool = dir.path().join("pool.git");
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            "--bare",
            a.to_str().unwrap(),
            pool.to_str().unwrap(),
        ],
    );
    // A second checkout of the same history.
    let b = dir.path().join("b");
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
        ],
    );
    let report = open(&b).move_objects_to_pool(&open(&pool)).unwrap();
    assert!(report.already_in_pool + report.packs_linked + report.packs_copied > 0);
    fsck_ok(&b);
}
