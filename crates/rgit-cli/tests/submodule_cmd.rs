// SPDX-License-Identifier: MIT
//! Differential tests of `rgit submodule` (and `clone --recurse-submodules`)
//! against the reference git. Every case runs in a fresh copy of a
//! temporary fixture (rgit-difftest) with its own `$HOME`; nothing outside
//! it is touched.

use rgit_difftest::{Check, Fixture};

fn checks() -> impl Iterator<Item = Check> {
    Check::OUTPUT
        .into_iter()
        .chain([Check::Worktree, Check::Index, Check::Refs])
}

/// `up` (two commits, a lightweight and an annotated tag), `inner` (one
/// commit) and `mid` (a commit with `inner` as submodule `deep/inner`).
fn upstreams() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["config", "--global", "protocol.file.allow", "always"])
        .git(["init", "-q", "up"])
        .write("up/a", "a\n")
        .git(["-C", "up", "add", "a"])
        .git(["-C", "up", "commit", "-q", "-m", "first"])
        .git(["-C", "up", "tag", "-a", "-m", "v1", "v1"])
        .tick()
        .write("up/b", "b\n")
        .git(["-C", "up", "add", "b"])
        .git(["-C", "up", "commit", "-q", "-m", "second"])
        .git(["-C", "up", "tag", "light"])
        .git(["init", "-q", "inner"])
        .write("inner/i", "i\n")
        .git(["-C", "inner", "add", "i"])
        .git(["-C", "inner", "commit", "-q", "-m", "inner"])
        .git(["init", "-q", "mid"])
        .write("mid/m", "m\n")
        .git(["-C", "mid", "add", "m"])
        .git(["-C", "mid", "commit", "-q", "-m", "mid"])
        .git([
            "-C",
            "mid",
            "submodule",
            "add",
            "-q",
            "../inner",
            "deep/inner",
        ])
        .git(["-C", "mid", "commit", "-q", "-m", "add inner"])
}

/// `super` with the submodules `sub` (from `up`) and `lib/mid` (from
/// `mid`, which has a submodule of its own), committed.
fn fixture() -> Fixture {
    upstreams()
        .git(["init", "-q", "super"])
        .write("super/f", "f\n")
        .git(["-C", "super", "add", "f"])
        .git(["-C", "super", "commit", "-q", "-m", "init"])
        .git(["-C", "super", "submodule", "add", "-q", "../up", "sub"])
        .git(["-C", "super", "submodule", "add", "-q", "../mid", "lib/mid"])
        .git(["-C", "super", "commit", "-q", "-m", "submodules"])
}

/// A clone of `super` without its submodules.
fn cloned() -> Fixture {
    fixture().git(["clone", "-q", "super", "clone"])
}

fn compare(mut fx: Fixture, dir: &str, args: &[&str]) {
    let mut argv = vec!["submodule"];
    argv.extend_from_slice(args);
    fx.compare(&argv).in_dir(dir).checks(checks()).run();
}

#[test]
fn usage() {
    for args in [
        &["-h"][..],
        &["--recursive"],
        &["--"],
        &["no-such"],
        &["add"],
    ] {
        compare(fixture(), "super", args);
    }
}

#[test]
fn status_forms() {
    for args in [
        &[][..],
        &["status"],
        &["--cached"],
        &["status", "--recursive"],
        &["status", "sub"],
        &["status", "no-such"],
        &["--quiet", "status"],
    ] {
        compare(fixture(), "super", args);
    }
    compare(fixture(), "super/lib", &["status"]);
    // A submodule at another commit, an uninitialised one.
    let fx = fixture().git(["-C", "super/sub", "checkout", "-q", "HEAD^"]);
    compare(fx, "super", &["status"]);
    let fx = fixture().git(["-C", "super/sub", "checkout", "-q", "HEAD^"]);
    compare(fx, "super", &["status", "--cached"]);
    compare(cloned(), "clone", &["status", "--recursive"]);
}

#[test]
fn init_and_update() {
    compare(cloned(), "clone", &["init"]);
    compare(cloned(), "clone", &["init", "sub"]);
    compare(cloned(), "clone", &["update"]);
    compare(cloned(), "clone", &["update", "sub"]);
    compare(cloned(), "clone", &["update", "--init"]);
    compare(cloned(), "clone", &["update", "--init", "--recursive"]);
    compare(
        cloned(),
        "clone/lib",
        &["update", "--init", "--recursive", "--", "mid"],
    );
    compare(cloned(), "clone", &["update", "--init", "--quiet"]);
    let fx = cloned().git(["-C", "clone", "config", "submodule.active", "sub"]);
    compare(fx, "clone", &["update"]);
    // Back to the recorded commit, with each strategy.
    for args in [
        &["update"][..],
        &["update", "--force"],
        &["update", "--merge"],
        &["update", "--rebase"],
        &["update", "--checkout"],
    ] {
        let fx = fixture().git(["-C", "super/sub", "checkout", "-q", "HEAD^"]);
        compare(fx, "super", args);
    }
    let fx = fixture().git(["-C", "super", "config", "submodule.sub.update", "none"]);
    compare(fx, "super", &["update"]);
    let fx = fixture()
        .git(["-C", "super/sub", "checkout", "-q", "HEAD^"])
        .git(["-C", "super", "config", "submodule.sub.update", "!echo run"]);
    compare(fx, "super", &["update", "sub"]);
    let fx = fixture().git(["-C", "super", "config", "submodule.sub.update", "bogus"]);
    compare(fx, "super", &["update", "sub"]);
}

#[test]
fn deinit() {
    for args in [
        &["deinit"][..],
        &["deinit", "sub"],
        &["deinit", "--all"],
        &["deinit", "-q", "."],
        &["deinit", "--all", "sub"],
    ] {
        compare(fixture(), "super", args);
    }
    let fx = fixture().write("super/sub/a", "changed\n");
    compare(fx, "super", &["deinit", "sub"]);
    let fx = fixture().write("super/sub/a", "changed\n");
    compare(fx, "super", &["deinit", "-f", "sub"]);
    compare(cloned(), "clone", &["deinit", "sub"]);
}

#[test]
fn foreach() {
    compare(
        fixture(),
        "super",
        &["foreach", "echo $name $sm_path $displaypath $sha1"],
    );
    compare(
        fixture(),
        "super/lib",
        &["foreach", "--recursive", "echo $displaypath $path"],
    );
    compare(fixture(), "super", &["foreach", "-q", "pwd"]);
    compare(fixture(), "super", &["foreach", "echo", "a b"]);
    compare(fixture(), "super", &["foreach", "false"]);
    compare(fixture(), "super", &["foreach", "--", "--not-an-option"]);
}

#[test]
fn sync_set_url_set_branch() {
    let fx = fixture().git(["-C", "super", "config", "submodule.sub.url", "elsewhere"]);
    compare(fx, "super", &["sync"]);
    compare(fixture(), "super", &["sync", "--recursive"]);
    let fx = fixture().git([
        "-C",
        "super",
        "config",
        "remote.origin.url",
        "/some/where/super",
    ]);
    compare(fx, "super", &["sync", "sub"]);
    compare(fixture(), "super", &["set-url", "sub", "../other"]);
    compare(fixture(), "super", &["set-url", "sub"]);
    compare(fixture(), "super", &["set-branch", "-b", "topic", "sub"]);
    compare(fixture(), "super", &["set-branch", "--default", "sub"]);
    compare(fixture(), "super", &["set-branch", "sub"]);
    compare(fixture(), "super", &["set-branch", "-b", "x", "-d", "sub"]);
    let fx = fixture().write("super/.gitmodules", "[submodule \"sub\"]\n\tpath = sub\n");
    compare(fx, "super", &["set-branch", "-b", "topic", "sub"]);
}

#[test]
fn add() {
    for args in [
        &["add", "../up"][..],
        &["add", "-q", "../up", "dir/./x//"],
        &["add", "-b", "main", "../up", "br"],
        &["add", "--name", "other", "../up", "named"],
        &["add", "../up", "sub"],
        &["add", "../up", "f"],
        &["add", "--force", "../up", "sub"],
    ] {
        compare(fixture(), "super", args);
    }
    compare(fixture(), "super/lib", &["add", "../../up", "x"]);
    // An existing repository at the path.
    let fx = fixture()
        .git(["init", "-q", "super/own"])
        .write("super/own/o", "o\n")
        .git(["-C", "super/own", "add", "o"])
        .git(["-C", "super/own", "commit", "-q", "-m", "own"]);
    compare(fx, "super", &["add", "./own"]);
    let fx = fixture().git(["init", "-q", "super/empty"]);
    compare(fx, "super", &["add", "../up", "empty"]);
    let fx = fixture().write("super/.gitignore", "ign\n");
    compare(fx, "super", &["add", "../up", "ign"]);
}

#[test]
fn summary() {
    let fx = fixture().git(["-C", "super/sub", "checkout", "-q", "HEAD^"]);
    compare(fx, "super", &["summary"]);
    let fx = fixture()
        .git(["-C", "super/sub", "checkout", "-q", "HEAD^"])
        .git(["-C", "super", "add", "sub"]);
    compare(fx, "super", &["summary", "--cached"]);
    let fx = fixture().git(["-C", "super/sub", "checkout", "-q", "HEAD^"]);
    compare(fx, "super", &["summary", "--files"]);
    compare(fixture(), "super", &["summary", "HEAD^"]);
    compare(fixture(), "super", &["summary", "-n", "1", "HEAD^"]);
    compare(fixture(), "super", &["summary", "--cached", "--files"]);
}

#[test]
fn absorbgitdirs() {
    let fx = fixture()
        .git(["init", "-q", "super/emb"])
        .write("super/emb/e", "e\n")
        .git(["-C", "super/emb", "add", "e"])
        .git(["-C", "super/emb", "commit", "-q", "-m", "e"])
        .git(["-C", "super", "submodule", "add", "-q", "./emb"]);
    compare(fx, "super", &["absorbgitdirs"]);
    compare(fixture(), "super", &["absorbgitdirs"]);
}

/// The issue's acceptance check: a recursive clone has every nested
/// submodule initialised at the recorded commit.
#[test]
fn clone_recurse_submodules() {
    for args in [
        &["clone", "--recurse-submodules", "super", "c"][..],
        &["clone", "-q", "--recursive", "super", "c"],
        &["clone", "--recurse-submodules=lib", "super", "c"],
        &[
            "clone",
            "--recurse-submodules=.",
            "--recurse-submodules=:(exclude)sub",
            "super",
            "c",
        ],
    ] {
        // The work trees of the clones (submodules included) must match.
        let mut fx = fixture();
        fx.compare(args).checks(checks()).run();
        fx.compare(["submodule", "status", "--recursive"])
            .in_dir("c")
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn helper_get_default_remote() {
    let mut fx = fixture();
    fx.compare(["submodule--helper", "get-default-remote", "sub"])
        .in_dir("super")
        .checks(Check::OUTPUT)
        .run();
    let mut fx = fixture();
    fx.compare(["submodule--helper", "get-default-remote", "f"])
        .in_dir("super")
        .checks(Check::OUTPUT)
        .run();
}

/// `up`, `super` with `up` as its submodule `sub`, and `clone`, a clone of
/// `super` without the submodule; `protocol.file.allow` is not set, as on
/// a user's machine. `helper` holds a remote helper `git-remote-foo` that
/// leaves a mark when it runs.
fn untrusted_urls() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "up"])
        .write("up/a", "a\n")
        .git(["-C", "up", "add", "a"])
        .git(["-C", "up", "commit", "-q", "-m", "first"])
        .git(["init", "-q", "super"])
        .git([
            "-C",
            "super",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "../up",
            "sub",
        ])
        .git(["-C", "super", "commit", "-q", "-m", "submodule"])
        .git(["clone", "-q", "super", "clone"])
}

/// The URLs of `.gitmodules` are not the user's: every child of
/// `git submodule` runs with `GIT_PROTOCOL_FROM_USER=0`, so a protocol
/// with the policy `user` (the default of `file` and of every remote
/// helper) is refused for a submodule unless the configuration allows it
/// always (CVE-2022-39253).
#[test]
fn urls_of_gitmodules_are_not_from_the_user() {
    let run = |fx: Fixture, dir: &str, args: &[&str]| {
        let mut fx = fx;
        fx.compare(args).in_dir(dir).checks(checks()).run();
    };
    for args in [
        &["submodule", "update", "--init"][..],
        &["submodule", "add", "../up", "other"],
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
        &[
            "-c",
            "protocol.file.allow=user",
            "submodule",
            "update",
            "--init",
        ],
    ] {
        run(untrusted_urls(), "clone", args);
    }
    run(
        untrusted_urls(),
        "",
        &["clone", "-q", "--recurse-submodules", "super", "c2"],
    );
    // Also what `foreach` starts sees the variable, whatever it was.
    let populated = || {
        untrusted_urls().git([
            "-C",
            "clone",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "-q",
            "--init",
        ])
    };
    let foreach = [
        "submodule",
        "foreach",
        "-q",
        "echo \"$GIT_PROTOCOL_FROM_USER\"",
    ];
    run(populated(), "clone", &foreach);
    let mut fx = populated();
    let out = fx
        .compare(foreach)
        .in_dir("clone")
        .env("GIT_PROTOCOL_FROM_USER", "1")
        .checks(checks())
        .run();
    if let Some(out) = out {
        assert_eq!(out.rgit.stdout, b"0\n");
    }
}

/// A remote helper named by a URL in `.gitmodules` is not started.
#[cfg(unix)]
#[test]
fn remote_helper_of_gitmodules_is_not_started() {
    let mut fx = untrusted_urls()
        .write_executable(
            "helper/git-remote-foo",
            "#!/bin/sh\ntouch \"$MARK\"\nexit 1\n",
        )
        .git([
            "-C",
            "clone",
            "config",
            "-f",
            ".gitmodules",
            "submodule.sub.url",
            "foo::bar",
        ]);
    if fx.is_skipped() {
        return;
    }
    let work = fx.work_dir();
    let mark = work.join("mark");
    let path = std::env::join_paths(std::iter::once(work.join("helper")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let out = fx
        .compare(["submodule", "update", "--init"])
        .in_dir("clone")
        .env("PATH", path)
        .env("MARK", &mark)
        .checks(checks())
        .run()
        .expect("not skipped");
    assert!(
        String::from_utf8_lossy(&out.rgit.stderr).contains("transport 'foo' not allowed"),
        "{}",
        String::from_utf8_lossy(&out.rgit.stderr)
    );
    assert!(!mark.exists(), "the helper of a .gitmodules URL ran");
}

/// A superproject whose submodules `hippo` and `hippo/hooks` have git
/// directories that nest, checked out in `c` without them.
fn nested_names() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["config", "--global", "protocol.file.allow", "always"])
        .git(["init", "-q", "nested"])
        .write("nested/f", "f\n")
        .git(["-C", "nested", "add", "f"])
        .git(["-C", "nested", "commit", "-q", "-m", "init"])
        .write(
            "nested/.gitmodules",
            "[submodule \"hippo\"]\n\turl = .\n\tpath = thing1\n\
             [submodule \"hippo/hooks\"]\n\turl = .\n\tpath = thing2\n",
        )
        .git(["clone", "-q", "nested", "nested/thing1"])
        .git(["clone", "-q", "nested", "nested/thing2"])
        .git(["-C", "nested", "add", ".gitmodules", "thing1", "thing2"])
        .git(["-C", "nested", "commit", "-q", "-m", "submodules"])
        .git(["clone", "-q", "nested", "c"])
        .write("c/d/keep", "")
}

#[test]
fn nested_git_dirs_are_refused() {
    // The paths are shown relative to the top, also from a subdirectory.
    let mut fx = nested_names();
    fx.compare(["submodule", "update", "--init", "--", "thing1"])
        .in_dir("c")
        .checks(checks())
        .run();
    fx.compare(["submodule", "update", "--init", "--", "thing2"])
        .in_dir("c")
        .output_only()
        .run();
    fx.compare(["submodule", "update", "--init", "--", "../thing2"])
        .in_dir("c/d")
        .output_only()
        .run();
}

/// A git directory that appears while the clone of a nested one runs makes
/// that clone give way (the check is repeated after the clone). The hook
/// is a shell script, so the test runs where scripts are executable.
#[cfg(unix)]
#[test]
fn nested_git_dir_made_during_the_clone() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let run = |dir: &std::path::Path, bin: &str, args: &[&str]| {
        Command::new(bin)
            .args(args)
            .current_dir(dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "a")
            .env("GIT_AUTHOR_EMAIL", "a@a")
            .env("GIT_COMMITTER_NAME", "a")
            .env("GIT_COMMITTER_EMAIL", "a@a")
            .output()
            .unwrap()
    };
    let git = |dir: &std::path::Path, args: &[&str]| {
        let o = run(dir, "git", args);
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    };
    let rgit = env!("CARGO_BIN_EXE_rgit");
    git(
        &root,
        &["config", "--global", "protocol.file.allow", "always"],
    );
    git(&root, &["init", "-q", "up"]);
    let up = root.join("up");
    std::fs::write(up.join("f"), "f\n").unwrap();
    git(&up, &["add", "f"]);
    git(&up, &["commit", "-q", "-m", "i"]);
    let url = format!("file://{}", up.display());
    git(&root, &["init", "-q", "sup"]);
    let sup = root.join("sup");
    git(
        &sup,
        &[
            "submodule",
            "add",
            "-q",
            "--name",
            "hippo/hooks",
            &url,
            "thing2",
        ],
    );
    git(&sup, &["commit", "-q", "-m", "s"]);
    git(&root, &["clone", "-q", "sup", "c"]);
    let c = root.join("c");
    // While the upstream serves the clone, the enclosing git directory
    // `modules/hippo` springs into being.
    let outer = c.join(".git/modules/hippo");
    let hook = root.join("hook.sh");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nmkdir -p {o}/objects {o}/refs\necho 'ref: refs/heads/main' > {o}/HEAD\nexec \"$@\"\n",
            o = outer.display()
        ),
    )
    .unwrap();
    // The hook runs through the shell, so on Windows the mode does not matter.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(
        &root,
        &[
            "config",
            "--global",
            "uploadpack.packObjectsHook",
            hook.to_str().unwrap(),
        ],
    );
    let o = run(&c, rgit, &["submodule", "update", "--init", "--", "thing2"]);
    let err = String::from_utf8_lossy(&o.stderr);
    let inner = c.join(".git/modules/hippo/hooks");
    // `submodule update` retries a failed clone once, then gives up.
    assert!(!o.status.success(), "{err}");
    assert!(
        err.contains(&format!(
            "error: submodule git dir '{}' is inside git dir '{}'",
            inner.display(),
            outer.display()
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "fatal: refusing to create/use '{}' in another submodule's git dir. \
             Enabling extensions.submodulePathConfig should fix this.",
            inner.display()
        )),
        "{err}"
    );
    // No hint on the first failure (the retry is refused up front, with one).
    assert!(
        !err.split("Failed to clone")
            .next()
            .unwrap()
            .contains("hint:"),
        "{err}"
    );
    assert!(!inner.join("HEAD").exists(), "{err}");
    assert!(outer.join("HEAD").exists());
}
