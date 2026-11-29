// SPDX-License-Identifier: MIT
//! `rgit --install-shell-libs` writes git-sh-setup and git-sh-i18n, and
//! shell code sourcing them works against rgit (#432).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

/// A directory with `git` -> rgit and the installed libraries.
fn install_dir(root: &Path) -> std::path::PathBuf {
    let dir = root.join("exec");
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(RGIT, dir.join("git")).unwrap();
    let out = Command::new(dir.join("git"))
        .arg("--install-shell-libs")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    dir
}

/// Run `script` with `sh` in `cwd`, rgit as `git` first on `PATH`.
fn sh(exec: &Path, home: &Path, cwd: &Path, script: &str) -> (i32, String, String) {
    let mut path = exec.as_os_str().to_owned();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let out = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("my-tool")
        .current_dir(cwd)
        .env("PATH", path)
        .env("GIT_EXEC_PATH", exec)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_AUTHOR_DATE", "1112911993 -0700")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_REFLOG_ACTION")
        .env_remove("GIT_INTERNAL_GETTEXT_TEST_FALLBACKS")
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn installs_sourceable_files() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = install_dir(tmp.path());
    for name in ["git-sh-setup", "git-sh-i18n"] {
        let meta = std::fs::metadata(exec.join(name)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o644, "{name}");
    }
    // An explicit directory, and a second run over existing files.
    let other = tmp.path().join("other");
    std::fs::create_dir(&other).unwrap();
    for _ in 0..2 {
        let st = Command::new(RGIT)
            .arg(format!("--install-shell-libs={}", other.display()))
            .status()
            .unwrap();
        assert!(st.success());
    }
    assert_eq!(
        std::fs::read(other.join("git-sh-setup")).unwrap(),
        std::fs::read(exec.join("git-sh-setup")).unwrap()
    );
}

#[test]
fn eval_gettext_substitutes_variables() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = install_dir(tmp.path());
    for fallback in ["", "1"] {
        let script = format!(
            "GIT_INTERNAL_GETTEXT_TEST_FALLBACKS={fallback}\n\
             . \"$(git --exec-path)/git-sh-i18n\" &&\n\
             foo=bar && foo_1=X &&\n\
             eval_gettextln 'a $foo ${{foo}}x $foo_1 $nope| ${{foo $(x) 5$' &&\n\
             gettextln 'keep $foo %s' &&\n\
             echo \"$TEXTDOMAIN\""
        );
        let (rc, out, err) = sh(&exec, tmp.path(), tmp.path(), &script);
        assert_eq!(rc, 0, "{err}");
        assert_eq!(out, "a bar barx X | ${foo $(x) 5$\nkeep $foo %s\ngit\n");
    }
}

#[test]
fn sh_setup_in_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = install_dir(tmp.path());
    let repo = tmp.path().join("repo");
    let setup = "git init -q repo && cd repo && mkdir sub && echo a >f && \
                 git add f && git commit -q -m init";
    let (rc, _, err) = sh(&exec, tmp.path(), tmp.path(), setup);
    assert_eq!(rc, 0, "{err}");

    let script = ". git-sh-setup &&\n\
        echo \"$GIT_DIR\" && echo \"$GIT_OBJECT_DIRECTORY\" &&\n\
        is_bare_repository && require_work_tree && require_clean_work_tree test &&\n\
        get_author_ident_from_commit HEAD &&\n\
        set_reflog_action one && set_reflog_action two && echo \"$GIT_REFLOG_ACTION\"";
    let (rc, out, err) = sh(&exec, tmp.path(), &repo, script);
    assert_eq!(rc, 0, "{err}");
    let (first, rest) = out.split_once('\n').unwrap();
    assert!(Path::new(first).is_absolute(), "{first}");
    assert_eq!(
        Path::new(first).canonicalize().unwrap(),
        repo.join(".git").canonicalize().unwrap()
    );
    assert_eq!(
        rest,
        ".git/objects\nfalse\n\
         GIT_AUTHOR_NAME='A U Thor'\n\
         GIT_AUTHOR_EMAIL='author@example.com'\n\
         GIT_AUTHOR_DATE='@1112911993 -0700'\none\n"
    );

    // Below the top level only with SUBDIRECTORY_OK.
    let (rc, _, err) = sh(&exec, tmp.path(), &repo.join("sub"), ". git-sh-setup");
    assert_eq!(rc, 1);
    assert_eq!(
        err,
        "You need to run this command from the toplevel of the working tree.\n"
    );
    let (rc, out, _) = sh(
        &exec,
        tmp.path(),
        &repo.join("sub"),
        "SUBDIRECTORY_OK=1 && . git-sh-setup && cd_to_toplevel && pwd -P",
    );
    assert_eq!(
        (rc, out),
        (0, format!("{}\n", repo.canonicalize().unwrap().display()))
    );

    // Dirty work tree and index.
    let (rc, _, err) = sh(
        &exec,
        tmp.path(),
        &repo,
        "echo b >f && git add f && echo c >f && . git-sh-setup && \
         require_clean_work_tree rebase 'Commit first.'",
    );
    assert_eq!(rc, 1);
    assert_eq!(
        err,
        "Cannot rebase: You have unstaged changes.\n\
         Additionally, your index contains uncommitted changes.\n\
         Commit first.\n"
    );
}

#[test]
fn sh_setup_usage_and_options() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = install_dir(tmp.path());
    let (rc, out, _) = sh(
        &exec,
        tmp.path(),
        tmp.path(),
        "USAGE='<x>' && LONG_USAGE='More.' && NONGIT_OK=1 && set -- -h && . git-sh-setup",
    );
    assert_eq!((rc, out.as_str()), (0, "usage: my-tool <x>\n\nMore.\n"));

    let (rc, _, err) = sh(
        &exec,
        tmp.path(),
        tmp.path(),
        "USAGE='<x>' && NONGIT_OK=1 && . git-sh-setup && usage",
    );
    assert_eq!((rc, err.as_str()), (1, "usage: my-tool <x>\n"));

    let spec = "OPTIONS_SPEC='my-tool [options]\n--\nq,quiet be quiet\nn=     a number\n' && \
                NONGIT_OK=1 && set -- -q -n 3 rest && . git-sh-setup && printf '<%s>' \"$@\"";
    let (rc, out, err) = sh(&exec, tmp.path(), tmp.path(), spec);
    assert_eq!(rc, 0, "{err}");
    assert_eq!(out, "<-q><-n><3><--><rest>");

    // Outside a repository without NONGIT_OK: rev-parse's error.
    let (rc, _, _) = sh(&exec, tmp.path(), tmp.path(), ". git-sh-setup");
    assert_eq!(rc, 128);
}
