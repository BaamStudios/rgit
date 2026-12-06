// SPDX-License-Identifier: MIT
//! Changing the sparse checkout (`git sparse-checkout set`, `add`,
//! `reapply`, `disable`, `list`) against the reference `git`: the same
//! repository is built twice, git runs the command in one and the
//! library in the other, then git describes both (the index with its
//! skip-worktree bits and sparse directories, the files, the pattern
//! file and the configuration).

use rgit::{Error, MapEnv, OpenOptions, Repository, SparseCheckoutOptions, SparsePatterns};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    let home = fx.home_dir();
    OpenOptions::new()
        .environment(MapEnv::new([
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ATTR_NOSYSTEM", "1"),
        ]))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// `a`, `in/b`, `in/deep/c`, `out/d`, `out2/e` committed.
fn base() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a", "a\n")
        .write("in/b", "b\n")
        .write("in/deep/c", "c\n")
        .write("out/d", "d\n")
        .write("out2/e", "e\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
}

fn files(dir: &std::path::Path, rel: &str, out: &mut Vec<String>) {
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
    names.sort_by_key(std::fs::DirEntry::file_name);
    for e in names {
        let name = e.file_name().to_string_lossy().into_owned();
        if rel.is_empty() && name == ".git" {
            continue;
        }
        let path = format!("{rel}{name}");
        if e.path().is_dir() {
            out.push(format!("{path}/"));
            files(&e.path(), &format!("{path}/"), out);
        } else {
            out.push(path);
        }
    }
}

fn state(fx: &Fixture) -> String {
    let run = |args: &[&str]| String::from_utf8_lossy(&fx.git_output(args).stdout).into_owned();
    let mut listed = Vec::new();
    files(&fx.work_dir(), "", &mut listed);
    let read = |p: &str| std::fs::read_to_string(fx.work_dir().join(p)).unwrap_or_default();
    format!(
        "ls {}\nsparse {}\nfiles {listed:?}\npatterns {}\nconfig.worktree {}\nconfig {}",
        run(&["ls-files", "-t"]),
        run(&["ls-files", "--sparse"]),
        read(".git/info/sparse-checkout"),
        read(".git/config.worktree"),
        read(".git/config"),
    )
}

#[test]
fn set_add_reapply_disable_like_git() {
    let opts = SparseCheckoutOptions::new;
    type Step = Box<dyn Fn(&Repository)>;
    type Case = (&'static str, Vec<Vec<&'static str>>, Vec<Step>);
    let cases: Vec<Case> = vec![
        (
            "set cone",
            vec![vec!["sparse-checkout", "set", "in"]],
            vec![Box::new(move |r| {
                r.sparse_checkout_set(["in"], opts()).unwrap()
            })],
        ),
        (
            "set cone deep",
            vec![vec!["sparse-checkout", "set", "in/deep/"]],
            vec![Box::new(move |r| {
                r.sparse_checkout_set(["in/deep/"], opts()).unwrap()
            })],
        ),
        (
            "set non-cone",
            vec![vec![
                "sparse-checkout",
                "set",
                "--no-cone",
                "/out/",
                "!/out/d",
                "a",
            ]],
            vec![Box::new(move |r| {
                r.sparse_checkout_set(["/out/", "!/out/d", "a"], opts().cone(false))
                    .unwrap()
            })],
        ),
        (
            "set no patterns",
            vec![vec!["sparse-checkout", "set"]],
            vec![Box::new(move |r| {
                r.sparse_checkout_set(Vec::<&str>::new(), opts()).unwrap()
            })],
        ),
        (
            "set sparse index",
            vec![vec!["sparse-checkout", "set", "--sparse-index", "in"]],
            vec![Box::new(move |r| {
                r.sparse_checkout_set(["in"], opts().sparse_index(true))
                    .unwrap()
            })],
        ),
        (
            "add cone",
            vec![
                vec!["sparse-checkout", "set", "in"],
                vec!["sparse-checkout", "add", "out"],
            ],
            vec![
                Box::new(move |r| r.sparse_checkout_set(["in"], opts()).unwrap()),
                Box::new(move |r| r.sparse_checkout_add(["out"], opts()).unwrap()),
            ],
        ),
        (
            "add non-cone",
            vec![
                vec!["sparse-checkout", "set", "--no-cone", "/in/"],
                vec!["sparse-checkout", "add", "/out2/"],
            ],
            vec![
                Box::new(move |r| r.sparse_checkout_set(["/in/"], opts().cone(false)).unwrap()),
                Box::new(move |r| r.sparse_checkout_add(["/out2/"], opts()).unwrap()),
            ],
        ),
        (
            "reapply to non-cone",
            vec![
                vec!["sparse-checkout", "set", "in"],
                vec!["sparse-checkout", "reapply", "--no-cone"],
            ],
            vec![
                Box::new(move |r| r.sparse_checkout_set(["in"], opts()).unwrap()),
                Box::new(move |r| r.sparse_checkout_reapply(opts().cone(false)).unwrap()),
            ],
        ),
        (
            "disable",
            vec![
                vec!["sparse-checkout", "set", "--sparse-index", "in"],
                vec!["sparse-checkout", "disable"],
            ],
            vec![
                Box::new(move |r| {
                    r.sparse_checkout_set(["in"], opts().sparse_index(true))
                        .unwrap()
                }),
                Box::new(|r| r.sparse_checkout_disable().unwrap()),
            ],
        ),
    ];
    for (name, git_steps, lib_steps) in cases {
        let mut git = base();
        for args in git_steps {
            git = git.git(args);
        }
        let lib = base();
        // Each step on a new handle: a handle keeps its configuration.
        for step in &lib_steps {
            step(&open(&lib));
        }
        let lib_state = state(&lib);
        assert_eq!(lib_state, state(&git), "{name}");
        if name == "set cone" {
            assert!(
                lib_state.contains("S out/d") && !lib_state.contains("\"out/d\""),
                "{lib_state}"
            );
        }
        if name == "set sparse index" {
            assert!(
                lib_state.contains("sparse ") && lib_state.contains("out/\n"),
                "{lib_state}"
            );
        }
    }
}

#[test]
fn local_changes_stay_and_reapply_cleans_up() {
    // A changed file outside the new cone stays, with a warning.
    let changed = || base().write("out/d", "changed\n");
    let git = changed().git(["sparse-checkout", "set", "in"]);
    let lib = changed();
    let repo = open(&lib);
    repo.sparse_checkout_set(["in"], SparseCheckoutOptions::new())
        .unwrap();
    assert_eq!(state(&lib), state(&git));
    let said: Vec<String> = repo
        .take_diagnostics()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(said.iter().any(|d| d.contains("out/d")), "{said:?}");

    // Once the change is gone, `reapply` removes the file.
    let git = git
        .git(["checkout", "--", "out/d"])
        .git(["sparse-checkout", "reapply"]);
    let lib = lib.git(["checkout", "--", "out/d"]);
    open(&lib)
        .sparse_checkout_reapply(SparseCheckoutOptions::new())
        .unwrap();
    assert_eq!(state(&lib), state(&git));

    // Untracked files keep a directory outside the cone (a warning);
    // ignored ones do not.
    let extra = || {
        base()
            .write(".gitignore", "*.o\n")
            .write("out/x.o", "o\n")
            .write("out2/new", "n\n")
    };
    let git = extra().git(["sparse-checkout", "set", "in"]);
    let lib = extra();
    let repo = open(&lib);
    repo.sparse_checkout_set(["in"], SparseCheckoutOptions::new())
        .unwrap();
    assert_eq!(state(&lib), state(&git));
    let said: Vec<String> = repo
        .take_diagnostics()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(
        said.contains(&"warning: directory 'out2/' contains untracked files, but is not in the sparse-checkout cone".to_string()),
        "{said:?}"
    );
}

#[test]
fn list_and_refusals() {
    let fx = base().git(["sparse-checkout", "set", "in", "out2"]);
    assert_eq!(
        open(&fx).sparse_checkout_list().unwrap(),
        SparsePatterns::Cone(vec!["in".into(), "out2".into()])
    );
    let fx = base().git([
        "sparse-checkout",
        "set",
        "--no-cone",
        "/in/",
        "# c",
        "!/in/b",
    ]);
    let git = String::from_utf8(fx.git_stdout(["sparse-checkout", "list"])).unwrap();
    let SparsePatterns::Patterns(lines) = open(&fx).sparse_checkout_list().unwrap() else {
        panic!("non-cone patterns");
    };
    let lines: Vec<String> = lines.iter().map(|l| format!("{l}\n")).collect();
    assert_eq!(lines.concat(), git);

    // Not sparse.
    let fx = base();
    let repo = open(&fx);
    let not_sparse = |e: Error, text: &str| {
        assert!(
            matches!(&e, Error::Refused { message, .. } if message == text),
            "{e:?}"
        );
    };
    not_sparse(
        repo.sparse_checkout_list().unwrap_err(),
        "this worktree is not sparse",
    );
    not_sparse(
        repo.sparse_checkout_add(["in"], SparseCheckoutOptions::new())
            .unwrap_err(),
        "no sparse-checkout to add to",
    );
    not_sparse(
        repo.sparse_checkout_reapply(SparseCheckoutOptions::new())
            .unwrap_err(),
        "must be in a sparse-checkout to reapply sparsity patterns",
    );

    // A file as a cone directory: git's message, nothing changes.
    let out = fx.git_output(["sparse-checkout", "set", "a"]);
    let err = repo
        .sparse_checkout_set(["a"], SparseCheckoutOptions::new())
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&err.to_string()),
        "{err}"
    );
    assert!(!fx.work_dir().join(".git/info/sparse-checkout").exists());
}
