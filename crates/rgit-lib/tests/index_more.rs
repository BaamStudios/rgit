// SPDX-License-Identifier: MIT
//! `attr:` pathspec magic, submodules in `remove` and `rename`, and
//! `remove` in a sparse checkout, against the reference `git`: the same
//! repository is built twice, git runs the command in one and the
//! library in the other, then git describes both.

use rgit::{AddOptions, Error, MapEnv, MoveOptions, OpenOptions, RemoveOptions, Repository};
use rgit::{ResetMode, RestoreOptions};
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

/// What git says about a repository.
fn state(fx: &Fixture) -> String {
    let mut out = String::new();
    for args in [
        &["ls-files", "--stage"][..],
        &["status", "--porcelain", "--untracked-files=all"],
    ] {
        out.push_str(&format!("$ git {}\n", args.join(" ")));
        out.push_str(&String::from_utf8(fx.git_output(args).stdout).unwrap());
    }
    out
}

/// `a.txt` and `c.txt` carry the attribute `foo`; every file is changed.
fn attributed() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write(".gitattributes", "a.txt foo\nc.txt foo\n")
        .write("a.txt", "a\n")
        .write("b.txt", "b\n")
        .write("c.txt", "c\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .write("a.txt", "a2\n")
        .write("b.txt", "b2\n")
        .write("c.txt", "c2\n")
}

#[test]
fn add_with_attr_magic() {
    let git = attributed().git(["add", ":(attr:foo)"]);
    let lib = attributed();
    open(&lib).add([":(attr:foo)"], AddOptions::new()).unwrap();
    assert_eq!(state(&lib), state(&git));
}

#[test]
fn remove_with_attr_magic() {
    let git = attributed().git(["rm", "-q", "-r", "--cached", ":(attr:foo)"]);
    let lib = attributed();
    let removed = open(&lib)
        .remove(
            [":(attr:foo)"],
            RemoveOptions::new().cached(true).recursive(true),
        )
        .unwrap();
    assert_eq!(removed, ["a.txt", "c.txt"]);
    assert_eq!(state(&lib), state(&git));
}

#[test]
fn restore_and_reset_with_attr_magic() {
    let git = attributed()
        .git(["add", "."])
        .git(["reset", "-q", "--", ":(attr:foo)"])
        .git(["restore", ":(exclude,attr:foo)*.txt"]);
    let lib = attributed().git(["add", "."]);
    let repo = open(&lib);
    repo.reset("HEAD", ResetMode::Mixed, [":(attr:foo)"])
        .unwrap();
    repo.restore(RestoreOptions::new([":(exclude,attr:foo)*.txt"]))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
}

/// A superproject with the submodule `lib` (git directory embedded or
/// absorbed as `git submodule add` leaves it).
fn with_submodule() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "upstream"])
        .write("upstream/u.txt", "u\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "u"])
        .git(["init", "-q"])
        .write("top.txt", "t\n")
        .git([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "./upstream",
            "lib",
        ])
        .git(["add", "top.txt"])
        .git(["commit", "-q", "-m", "with lib"])
}

/// `lib` with its git directory inside its work tree, as a clone made
/// there by hand would have it.
fn with_embedded_submodule() -> Fixture {
    let fx = with_submodule();
    let lib = fx.work_dir().join("lib");
    let modules = fx.work_dir().join(".git/modules/lib");
    std::fs::remove_file(lib.join(".git")).unwrap();
    std::fs::rename(&modules, lib.join(".git")).unwrap();
    fx.git([
        "config",
        "--file",
        "lib/.git/config",
        "--unset",
        "core.worktree",
    ])
}

fn tree(fx: &Fixture) -> String {
    let mut out = state(fx);
    out.push_str("$ cat .gitmodules\n");
    out.push_str(&std::fs::read_to_string(fx.work_dir().join(".gitmodules")).unwrap_or_default());
    out.push_str(&format!(
        "lib exists: {}, modules/lib: {}\n",
        fx.work_dir().join("lib").exists(),
        fx.work_dir().join(".git/modules/lib").is_dir()
    ));
    out
}

#[test]
fn remove_absorbs_an_embedded_submodule() {
    let git = with_embedded_submodule().git(["rm", "-q", "lib"]);
    let lib = with_embedded_submodule();
    let removed = open(&lib).remove(["lib"], RemoveOptions::new()).unwrap();
    assert_eq!(removed, ["lib"]);
    assert_eq!(tree(&lib), tree(&git));
    assert!(lib.work_dir().join(".git/modules/lib/HEAD").is_file());
}

#[test]
fn rename_moves_a_submodule() {
    let git = with_submodule().git(["mv", "lib", "lib2"]);
    let lib = with_submodule();
    let moved = open(&lib)
        .rename("lib", "lib2", MoveOptions::new())
        .unwrap();
    assert_eq!(moved, [("lib".into(), "lib2".into())]);
    let show = |fx: &Fixture| {
        let mut out = tree(fx);
        out.push_str(&std::fs::read_to_string(fx.work_dir().join("lib2/.git")).unwrap());
        out.push_str(
            &String::from_utf8(fx.git_stdout(["-C", "lib2", "status", "--porcelain"])).unwrap(),
        );
        out
    };
    assert_eq!(show(&lib), show(&git));
}

fn sparse() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a/f", "1\n")
        .write("b/f", "2\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "i"])
        .git(["sparse-checkout", "set", "a"])
}

#[test]
fn remove_refuses_paths_outside_the_sparse_checkout() {
    let git = sparse();
    let out = git.git_output(["rm", "-q", "b/f", "a/f"]);
    assert_eq!(out.status.code(), Some(1));
    let lib = sparse();
    let err = open(&lib)
        .remove(["b/f", "a/f"], RemoveOptions::new())
        .unwrap_err();
    let Error::OutsideSparse { paths, done } = &err else {
        panic!("unexpected {err:?}");
    };
    assert_eq!(paths, &["b/f"]);
    assert_eq!(done, &["a/f"]);
    assert_eq!(err.exit_code(), 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains(&err.to_string()));
    assert_eq!(state(&lib), state(&git));

    // With `sparse(true)` (`git rm --sparse`) the path goes.
    let git = sparse().git(["rm", "-q", "--sparse", "--cached", "b/f"]);
    let lib = sparse();
    open(&lib)
        .remove(["b/f"], RemoveOptions::new().cached(true).sparse(true))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
}

/// Reports `SIG_CREATED` and prints a fixed armoured signature.
#[cfg(unix)]
const GPG_STUB: &str = "#!/bin/sh\n\
echo \"$*\" >>gpg-args\n\
cat >/dev/null\n\
echo '[GNUPG:] SIG_CREATED D 1 8 00 1 X' >&2\n\
printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nc2ln\\n-----END PGP SIGNATURE-----\\n'\n";

#[cfg(unix)]
fn signing(gpg_sign: bool) -> Fixture {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .write_executable("gpg-stub", GPG_STUB)
        .write(".gitignore", "gpg-*\n")
        .git(["config", "gpg.program", "./gpg-stub"])
        .git(["config", "user.signingKey", "KEY1"])
        .write("a", "a\n")
        .git(["add", "a", ".gitignore"]);
    if gpg_sign {
        fx.git(["config", "commit.gpgSign", "true"])
    } else {
        fx
    }
}

#[cfg(unix)]
#[test]
fn commit_signs_with_the_configured_program() {
    use rgit::CommitOptions;
    // `commit.gpgSign` with `config_signing(true)`.
    let git = signing(true).git(["commit", "-q", "-m", "signed"]);
    let lib = signing(true);
    open(&lib)
        .commit(CommitOptions::new().message("signed").config_signing(true))
        .unwrap();
    let cat = |fx: &Fixture| fx.git_stdout(["cat-file", "commit", "HEAD"]);
    assert_eq!(cat(&lib), cat(&git));
    let args = |fx: &Fixture| std::fs::read_to_string(fx.work_dir().join("gpg-args")).unwrap();
    assert_eq!(args(&lib), args(&git));

    // Without `config_signing` the setting is not read.
    let lib = signing(true);
    open(&lib)
        .commit(CommitOptions::new().message("signed"))
        .unwrap();
    assert!(!lib.work_dir().join("gpg-args").exists());

    // `-S<key>`.
    let git = signing(false).git(["commit", "-q", "-SOTHER", "-m", "signed"]);
    let lib = signing(false);
    open(&lib)
        .commit(
            CommitOptions::new()
                .message("signed")
                .sign_with_key(Some("OTHER")),
        )
        .unwrap();
    assert_eq!(cat(&lib), cat(&git));
    assert_eq!(args(&lib), args(&git));
}

#[cfg(unix)]
#[test]
fn commit_reports_a_failed_signature() {
    use rgit::CommitOptions;
    let lib = signing(false).write_executable(
        "gpg-stub",
        "#!/bin/sh\ncat >/dev/null\necho 'no secret key' >&2\nexit 2\n",
    );
    let err = open(&lib)
        .commit(CommitOptions::new().message("signed").sign_with_key(None))
        .unwrap_err();
    let Error::Refused {
        message,
        diagnostics,
    } = &err
    else {
        panic!("unexpected {err:?}");
    };
    assert_eq!(message, "failed to write commit object");
    assert_eq!(
        diagnostics[0].to_string(),
        "error: gpg failed to sign the data:\nno secret key\n"
    );
}

/// A merge of `side` into `main` that conflicts in `f`, with rerere on.
fn conflicted() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .git(["config", "rerere.enabled", "true"])
        .write("f", "base\n")
        .git(["add", "f"])
        .git(["commit", "-q", "-m", "base"])
        .git(["checkout", "-q", "-b", "side"])
        .write("f", "side\n")
        .git(["commit", "-q", "-am", "side"])
        .git(["checkout", "-q", "main"])
        .write("f", "main\n")
        .git(["commit", "-q", "-am", "main"])
}

fn rr_cache(fx: &Fixture) -> Vec<String> {
    let mut out = Vec::new();
    for dir in std::fs::read_dir(fx.work_dir().join(".git/rr-cache")).unwrap() {
        let dir = dir.unwrap();
        for f in std::fs::read_dir(dir.path()).unwrap() {
            let f = f.unwrap().path();
            out.push(format!(
                "{}/{}: {}",
                dir.file_name().to_string_lossy(),
                f.file_name().unwrap().to_string_lossy(),
                std::fs::read_to_string(&f).unwrap()
            ));
        }
    }
    out.sort();
    out
}

#[test]
fn commit_records_the_resolution_with_rerere() {
    use rgit::CommitOptions;
    let resolved = |fx: Fixture| {
        let out = fx.git_output(["merge", "-q", "side"]);
        assert!(!out.status.success());
        fx.write("f", "resolved\n").git(["add", "f"])
    };
    let git = resolved(conflicted()).git(["commit", "-q", "--no-edit"]);
    let lib = resolved(conflicted());
    let repo = open(&lib);
    repo.commit(CommitOptions::new().message("Merge branch 'side'"))
        .unwrap();
    assert_eq!(rr_cache(&lib), rr_cache(&git));
    assert!(
        rr_cache(&lib)
            .iter()
            .any(|l| l.contains("postimage: resolved"))
    );
    let said: Vec<String> = repo
        .take_diagnostics()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(said, ["Recorded resolution for 'f'."]);
}

/// [`with_submodule`] with a second commit that moves `lib` forward and
/// changes `lib/u.txt` in the work tree of the submodule.
fn submodule_moved() -> Fixture {
    submodule_forward().write("lib/u.txt", "dirty\n")
}

/// [`with_submodule`] with a second commit that moves `lib` forward.
fn submodule_forward() -> Fixture {
    with_submodule()
        .write("lib/u.txt", "u2\n")
        .git(["-C", "lib", "commit", "-q", "-am", "u2"])
        .git(["add", "lib"])
        .git(["commit", "-q", "-m", "lib forward"])
}

fn submodule_state(fx: &Fixture) -> String {
    let mut out = state(fx);
    out.push_str(&String::from_utf8(fx.git_stdout(["-C", "lib", "rev-parse", "HEAD"])).unwrap());
    out.push_str(&std::fs::read_to_string(fx.work_dir().join("lib/u.txt")).unwrap());
    out.push_str(
        &String::from_utf8(fx.git_stdout(["-C", "lib", "status", "--porcelain"])).unwrap(),
    );
    out
}

#[test]
fn reset_hard_recurses_into_submodules() {
    use rgit::ResetOptions;
    let git = submodule_moved().git(["reset", "-q", "--hard", "--recurse-submodules", "HEAD~1"]);
    let lib = submodule_moved();
    open(&lib)
        .reset_with(
            "HEAD~1",
            ResetMode::Hard,
            [] as [&str; 0],
            ResetOptions::new().recurse_submodules(true),
        )
        .unwrap();
    assert_eq!(submodule_state(&lib), submodule_state(&git));

    // `submodule.recurse` without the option.
    let git = submodule_moved()
        .git(["config", "submodule.recurse", "true"])
        .git(["reset", "-q", "--hard", "HEAD~1"]);
    let lib = submodule_moved().git(["config", "submodule.recurse", "true"]);
    open(&lib)
        .reset("HEAD~1", ResetMode::Hard, [] as [&str; 0])
        .unwrap();
    assert_eq!(submodule_state(&lib), submodule_state(&git));
}

#[test]
fn restore_recurses_into_submodules() {
    let git = submodule_forward()
        .git(["-C", "lib", "checkout", "-q", "HEAD~1"])
        .git(["restore", "--recurse-submodules", "lib"]);
    let lib = submodule_forward().git(["-C", "lib", "checkout", "-q", "HEAD~1"]);
    open(&lib)
        .restore(RestoreOptions::new(["lib"]).recurse_submodules(true))
        .unwrap();
    assert_eq!(submodule_state(&lib), submodule_state(&git));
}

/// `f` with changes at both ends (two hunks) and `g` deleted.
fn two_hunks() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("f", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n")
        .write("g", "g\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .write("f", "one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n")
        .remove("g")
}

#[test]
fn stash_patch_takes_the_picked_hunks() {
    use rgit::StashOptions;
    let fx = two_hunks();
    let repo = open(&fx);
    let mut offered = Vec::new();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    let id = repo
        .stash_push(StashOptions::new().patch(move |hunk| {
            log.lock()
                .unwrap()
                .push((hunk.path().to_string(), hunk.is_deletion()));
            hunk.text().starts_with(b"@@ -1,")
        }))
        .unwrap();
    assert!(id.is_some());
    offered.extend(seen.lock().unwrap().iter().cloned());
    assert_eq!(
        offered,
        [
            ("f".to_string(), false),
            ("f".to_string(), false),
            ("g".to_string(), true)
        ]
    );
    // The first hunk is in the entry and gone from the work tree; the
    // second and the deletion stay.
    let show = String::from_utf8(fx.git_stdout(["stash", "show", "-p"])).unwrap();
    assert!(show.contains("-1\n+one\n"), "{show}");
    assert!(!show.contains("+ten"), "{show}");
    assert_eq!(
        std::fs::read_to_string(fx.work_dir().join("f")).unwrap(),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n"
    );
    assert!(!fx.work_dir().join("g").exists());
    // git applies the entry: the picked hunk alone.
    let fx = fx.git(["checkout", "--", "f"]).git(["stash", "pop", "-q"]);
    assert_eq!(
        std::fs::read_to_string(fx.work_dir().join("f")).unwrap(),
        "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"
    );

    // Nothing picked: refused, nothing changes.
    let fx = two_hunks();
    let err = open(&fx)
        .stash_push(StashOptions::new().patch(|_| false))
        .unwrap_err();
    assert_eq!(err.to_string(), "No changes selected");
    assert!(
        fx.git_output(["rev-parse", "-q", "--verify", "refs/stash"])
            .stdout
            .is_empty()
    );
}

#[test]
fn stash_apply_records_conflicts_with_rerere() {
    use rgit::{StashApplyOptions, StashOutcome};
    let stashed = || {
        Fixture::new()
            .git(["init", "-q"])
            .git(["config", "rerere.enabled", "true"])
            .write("f", "base\n")
            .git(["add", "f"])
            .git(["commit", "-q", "-m", "base"])
            .write("f", "stashed\n")
            .git(["stash", "-q"])
            .write("f", "committed\n")
            .git(["commit", "-q", "-am", "next"])
    };
    let git = stashed();
    assert!(!git.git_output(["stash", "apply", "-q"]).status.success());
    let lib = stashed();
    let repo = open(&lib);
    let out = repo.stash_apply(0, StashApplyOptions::new()).unwrap();
    assert!(matches!(out, StashOutcome::Conflicts { .. }));
    assert_eq!(rr_cache(&lib), rr_cache(&git));
    assert_eq!(rr_cache(&lib).len(), 1);
    let said: Vec<String> = repo
        .take_diagnostics()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(
        said.contains(&"Recorded preimage for 'f'".to_string()),
        "{said:?}"
    );
}

#[test]
fn write_stash_show_follows_the_stash_settings() {
    let stashed = |settings: &[(&str, &str)]| {
        let mut fx = Fixture::new()
            .git(["init", "-q"])
            .write("f", "1\n2\n")
            .git(["add", "f"])
            .git(["commit", "-q", "-m", "base"])
            .write("f", "1\n3\n")
            .write("new", "n\n")
            .git(["stash", "-q", "-u"]);
        for (k, v) in settings {
            fx = fx.git(["config", k, v]);
        }
        fx
    };
    for settings in [
        &[][..],
        &[("stash.showPatch", "true")],
        &[("stash.showStat", "false"), ("stash.showPatch", "true")],
        &[
            ("stash.showIncludeUntracked", "true"),
            ("stash.showPatch", "true"),
        ],
        &[("stash.showStat", "false")],
        &[
            ("diff.context", "0"),
            ("stash.showPatch", "true"),
            ("stash.showStat", "false"),
        ],
    ] {
        let fx = stashed(settings);
        let mut out = Vec::new();
        open(&fx).write_stash_show(0, &mut out).unwrap();
        let git = fx.git_output(["stash", "show"]).stdout;
        assert_eq!(
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&git),
            "{settings:?}"
        );
    }
}
