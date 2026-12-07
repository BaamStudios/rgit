// SPDX-License-Identifier: MIT
//! Signed tags, the hooks of branch and tag updates, and `add_worktree`
//! in its settings (reftable, `extensions.worktreeConfig`, sparse,
//! `worktree.useRelativePaths`), against the reference `git`: the same
//! repository is built twice, git runs the command in one and the
//! library in the other, then git describes both.

use rgit::{MapEnv, OpenOptions, Repository};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

fn open(fx: &Fixture) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    OpenOptions::new()
        .environment(MapEnv::new([
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", AUTHOR_NAME),
            ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
            ("GIT_AUTHOR_DATE", &date),
            ("GIT_COMMITTER_NAME", COMMITTER_NAME),
            ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
            ("GIT_COMMITTER_DATE", &date),
            ("TZ", "UTC"),
        ]))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// Reports `SIG_CREATED` and prints a fixed armoured signature.
#[cfg(unix)]
const GPG_STUB: &str = "#!/bin/sh\n\
echo \"$*\" >>gpg-args\n\
cat >/dev/null\n\
echo '[GNUPG:] SIG_CREATED D 1 8 00 1 X' >&2\n\
printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nc2ln\\n-----END PGP SIGNATURE-----\\n'\n";

#[cfg(unix)]
fn signing() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write_executable("gpg-stub", GPG_STUB)
        .write(".gitignore", "gpg-*\n")
        .git(["config", "gpg.program", "./gpg-stub"])
        .git(["config", "user.signingKey", "KEY1"])
        .write("a", "a\n")
        .git(["add", "a", ".gitignore"])
        .git(["commit", "-q", "-m", "base"])
}

#[cfg(unix)]
#[test]
fn create_tag_signs_with_the_configured_program() {
    use rgit::TagOptions;
    let cat = |fx: &Fixture| fx.git_stdout(["cat-file", "tag", "v1"]);
    let args = |fx: &Fixture| std::fs::read_to_string(fx.work_dir().join("gpg-args")).unwrap();

    // `git tag -s` with the default key.
    let git = signing().git(["tag", "-s", "-m", "one", "v1"]);
    let lib = signing();
    open(&lib)
        .create_tag(
            "v1",
            "HEAD",
            TagOptions::new().message("one").sign_with_key(None),
        )
        .unwrap();
    assert_eq!(cat(&lib), cat(&git));
    assert_eq!(args(&lib), args(&git));

    // `-u <key>`.
    let git = signing().git(["tag", "-u", "OTHER", "-m", "one", "v1"]);
    let lib = signing();
    open(&lib)
        .create_tag(
            "v1",
            "HEAD",
            TagOptions::new()
                .message("one")
                .sign_with_key(Some("OTHER")),
        )
        .unwrap();
    assert_eq!(cat(&lib), cat(&git));
    assert_eq!(args(&lib), args(&git));

    // `tag.gpgSign` with `config_signing(true)`; not read without it.
    let git = signing()
        .git(["config", "tag.gpgSign", "true"])
        .git(["tag", "-m", "one", "v1"]);
    let lib = signing().git(["config", "tag.gpgSign", "true"]);
    open(&lib)
        .create_tag(
            "v1",
            "HEAD",
            TagOptions::new().message("one").config_signing(true),
        )
        .unwrap();
    assert_eq!(cat(&lib), cat(&git));
    let lib = signing().git(["config", "tag.gpgSign", "true"]);
    open(&lib)
        .create_tag("v1", "HEAD", TagOptions::new().message("one"))
        .unwrap();
    assert!(!lib.work_dir().join("gpg-args").exists());

    // A callback signs instead of the program.
    let lib = signing();
    open(&lib)
        .create_tag(
            "v1",
            "HEAD",
            TagOptions::new()
                .message("one")
                .sign(Box::new(|_| Ok(b"SIG\n".to_vec()))),
        )
        .unwrap();
    assert!(cat(&lib).ends_with(b"one\nSIG\n"));

    // A failing program: git's message, no tag.
    let failing = || {
        signing().write_executable(
            "gpg-stub",
            "#!/bin/sh\ncat >/dev/null\necho 'no secret key' >&2\nexit 2\n",
        )
    };
    let git = failing();
    let out = git.git_output(["tag", "-s", "-m", "one", "v1"]);
    assert!(!out.status.success());
    let lib = failing();
    let repo = open(&lib);
    let err = repo
        .create_tag(
            "v1",
            "HEAD",
            TagOptions::new().message("one").sign_with_key(None),
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "unable to sign the tag");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error: unable to sign the tag"), "{stderr}");
    if let rgit::Error::Refused { diagnostics, .. } = &err {
        let said: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
        assert!(
            said.iter().all(|d| stderr.contains(d.as_str())),
            "{said:?} {stderr}"
        );
    } else {
        panic!("{err:?}");
    }
    assert!(
        lib.git_output(["rev-parse", "-q", "--verify", "refs/tags/v1"])
            .stdout
            .is_empty()
    );

    // Signing needs a message.
    let err = open(&signing())
        .create_tag("v1", "HEAD", TagOptions::new().sign_with_key(None))
        .unwrap_err();
    assert!(
        matches!(err, rgit::Error::InvalidArgument { .. }),
        "{err:?}"
    );
}

/// A repository with `main`, `topic` (merged) and tag `v1`, whose
/// `reference-transaction` and `post-checkout` hooks log to
/// `.git/hook.log`.
#[cfg(unix)]
fn hooked() -> Fixture {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "base"])
        .git(["branch", "topic"])
        .git(["tag", "v1"]);
    let log = fx.work_dir().join(".git/hook.log");
    let script = |name: &str| {
        format!(
            "#!/bin/sh\necho \"{name} $*\" >>'{}'\ntest {name} = post-checkout || cat >>'{}'\n",
            log.display(),
            log.display()
        )
    };
    fx.write_executable(
        ".git/hooks/reference-transaction",
        script("reference-transaction"),
    )
    .write_executable(".git/hooks/post-checkout", script("post-checkout"))
}

#[cfg(unix)]
fn hook_log(fx: &Fixture) -> String {
    std::fs::read_to_string(fx.work_dir().join(".git/hook.log")).unwrap_or_default()
}

#[cfg(unix)]
#[test]
fn branch_and_tag_updates_run_the_hooks() {
    use rgit::{DeleteBranchOptions, DeleteTagOptions, RenameBranchOptions};
    // `git branch -d topic`.
    let git = hooked().git(["branch", "-q", "-d", "topic"]);
    let lib = hooked();
    open(&lib)
        .delete_branch_with("topic", DeleteBranchOptions::new().run_hooks(true))
        .unwrap();
    assert_eq!(hook_log(&lib), hook_log(&git));
    assert!(!hook_log(&lib).is_empty());

    // `git branch -m topic renamed`.
    let git = hooked().git(["branch", "-m", "topic", "renamed"]);
    let lib = hooked();
    open(&lib)
        .rename_branch_with(
            "topic",
            "renamed",
            RenameBranchOptions::new().run_hooks(true),
        )
        .unwrap();
    assert_eq!(hook_log(&lib), hook_log(&git));

    // `git tag -d v1`.
    let git = hooked().git(["tag", "-d", "v1"]);
    let lib = hooked();
    open(&lib)
        .delete_tag_with("v1", DeleteTagOptions::new().run_hooks(true))
        .unwrap();
    assert_eq!(hook_log(&lib), hook_log(&git));

    // Without `run_hooks` nothing runs.
    let lib = hooked();
    let repo = open(&lib);
    repo.delete_branch("topic", false).unwrap();
    repo.rename_branch("main", "trunk", false).unwrap();
    repo.delete_tag("v1").unwrap();
    assert_eq!(hook_log(&lib), "");

    // A hook that refuses stops the deletion.
    let refusing = || {
        hooked().write_executable(
            ".git/hooks/reference-transaction",
            "#!/bin/sh\ncat >/dev/null\ntest \"$1\" != prepared\n",
        )
    };
    let git = refusing();
    assert!(!git.git_output(["branch", "-d", "topic"]).status.success());
    let lib = refusing();
    let err = open(&lib)
        .delete_branch_with("topic", DeleteBranchOptions::new().run_hooks(true))
        .unwrap_err();
    assert!(matches!(err, rgit::Error::Conflict { .. }), "{err:?}");
    let branches = |fx: &Fixture| fx.git_stdout(["branch", "--list"]);
    assert_eq!(branches(&lib), branches(&git));
}

#[cfg(unix)]
#[test]
fn add_worktree_runs_the_hooks() {
    use rgit::WorktreeAddOptions;
    let git = hooked().git(["worktree", "add", "-q", "-b", "new", "../wt"]);
    let lib = hooked();
    let repo = open(&lib);
    repo.add_worktree(
        "../wt",
        WorktreeAddOptions::new().new_branch("new").run_hooks(true),
    )
    .unwrap();
    assert_eq!(hook_log(&lib), hook_log(&git));
    assert!(
        hook_log(&lib).contains("post-checkout "),
        "{}",
        hook_log(&lib)
    );
}

/// What git says about the worktree `../wt` of `fx`: its files, status,
/// `HEAD`, reflog and administrative files.
fn worktree_state(fx: &Fixture) -> String {
    let wt = fx.work_dir().join("../wt");
    let wt = wt.to_str().unwrap();
    let run = |args: &[&str]| String::from_utf8_lossy(&fx.git_output(args).stdout).into_owned();
    let mut files: Vec<String> = Vec::new();
    for e in walk(std::path::Path::new(wt)) {
        files.push(e);
    }
    files.sort();
    let admin = fx.work_dir().join(".git/worktrees/wt");
    let read = |name: &str| std::fs::read_to_string(admin.join(name)).unwrap_or_default();
    // Git for Windows writes the paths with slashes; the fixture's may mix
    // in backslashes.
    let root = fx.work_dir().parent().unwrap().display().to_string();
    let slashed = root.replace('\\', "/");
    format!(
        "files {files:?}\nstatus {}\nls {}\nhead {}\nreflog {}\ngitdir {}\ndotgit {}\nconfig.worktree {}\nsparse {}\nconfig {}",
        run(&["-C", wt, "status", "--porcelain"]),
        run(&["-C", wt, "ls-files", "-t"]),
        run(&["-C", wt, "symbolic-ref", "-q", "HEAD"]),
        run(&["-C", wt, "reflog", "--format=%H %gs"]),
        read("gitdir"),
        std::fs::read_to_string(std::path::Path::new(wt).join(".git")).unwrap_or_default(),
        read("config.worktree"),
        read("info/sparse-checkout"),
        std::fs::read_to_string(fx.work_dir().join(".git/config")).unwrap(),
    )
    .replace(&root, "<root>")
    .replace(&slashed, "<root>")
}

/// The files below `dir` (not `.git`), relative.
fn walk(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_name() == ".git" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out
}

fn base(init: &[&str]) -> Fixture {
    let mut args = vec!["init", "-q", "-b", "main"];
    args.extend_from_slice(init);
    Fixture::new()
        .git(args)
        .write("a", "a\n")
        .write("d/b", "b\n")
        .write("e/c", "c\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
}

#[test]
fn add_worktree_in_all_settings() {
    use rgit::WorktreeAddOptions;
    type Case = (
        &'static str,
        Box<dyn Fn() -> Fixture>,
        WorktreeAddOptions,
        Vec<&'static str>,
    );
    let cases: Vec<Case> = vec![
        (
            "reftable",
            Box::new(|| base(&["--ref-format=reftable"])),
            WorktreeAddOptions::new().new_branch("topic"),
            vec!["worktree", "add", "-q", "-b", "topic", "../wt"],
        ),
        (
            "worktreeConfig",
            Box::new(|| {
                base(&[])
                    .git(["config", "extensions.worktreeConfig", "true"])
                    .git(["config", "--worktree", "user.name", "Main"])
                    .git([
                        "config",
                        "--worktree",
                        "core.worktree",
                        "/elsewhere-not-used",
                    ])
                    .git(["config", "--worktree", "--unset", "core.worktree"])
            }),
            WorktreeAddOptions::new(),
            vec!["worktree", "add", "-q", "--detach", "../wt"],
        ),
        (
            "sparse",
            Box::new(|| base(&[]).git(["sparse-checkout", "set", "d"])),
            WorktreeAddOptions::new().new_branch("topic"),
            vec!["worktree", "add", "-q", "-b", "topic", "../wt"],
        ),
        (
            "non-cone sparse",
            Box::new(|| base(&[]).git(["sparse-checkout", "set", "--no-cone", "/e/"])),
            WorktreeAddOptions::new(),
            vec!["worktree", "add", "-q", "--detach", "../wt"],
        ),
        (
            "useRelativePaths",
            Box::new(|| base(&[]).git(["config", "worktree.useRelativePaths", "true"])),
            WorktreeAddOptions::new(),
            vec!["worktree", "add", "-q", "--detach", "../wt"],
        ),
        (
            "relative_paths(true)",
            Box::new(|| base(&[])),
            WorktreeAddOptions::new().relative_paths(true),
            vec![
                "worktree",
                "add",
                "-q",
                "--relative-paths",
                "--detach",
                "../wt",
            ],
        ),
        (
            "relative_paths(false)",
            Box::new(|| base(&[]).git(["config", "worktree.useRelativePaths", "true"])),
            WorktreeAddOptions::new().relative_paths(false),
            vec![
                "worktree",
                "add",
                "-q",
                "--no-relative-paths",
                "--detach",
                "../wt",
            ],
        ),
    ];
    for (name, make, options, args) in cases {
        let git = make().git(args);
        let lib = make();
        open(&lib).add_worktree("../wt", options).unwrap();
        let state = worktree_state(&lib);
        assert_eq!(state, worktree_state(&git), "{name}");
        if name == "sparse" {
            assert!(
                state.contains("S e/c") && !state.contains("\"e/c\""),
                "{state}"
            );
        }
        if name == "worktreeConfig" {
            assert!(state.contains("name = Main"), "{state}");
        }
        if name.starts_with("relative_paths(true)") {
            assert!(state.contains("gitdir ../"), "{state}");
        }
    }
}
