// SPDX-License-Identifier: MIT
//! Differential tests of `core.ignoreCase` (#183) against the reference
//! git: index lookups that ignore case in `add`, `status`, `ls-files -o`
//! and `clean`, renames that change only the case, and switching between
//! trees whose paths differ only in case.
//!
//! git honours `core.ignoreCase=true` on every file system, so most cases
//! run with it on a case-sensitive file system too, where two spellings of
//! a name are two files. Those cases skip themselves where the file system
//! folds case; the others compare what git does on the platform at hand.

use rgit_difftest::{Check, Fixture};

const STATE: [Check; 5] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Index,
    Check::Worktree,
];

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .git(["config", "core.ignorecase", "true"])
}

/// Whether `a` and `A` are two files in the fixture's work directory.
fn case_sensitive(fx: &Fixture) -> bool {
    let dir = fx.work_dir();
    let probe = dir.join("CaseProbe");
    std::fs::write(&probe, "").expect("write probe");
    let folded = dir.join("caseprobe").exists();
    std::fs::remove_file(&probe).expect("remove probe");
    !folded
}

/// `Dir/a` and `file` are tracked; `dir/b`, `dir/A`, `FILE` and `new` exist
/// next to them under other spellings.
fn two_spellings() -> Option<Fixture> {
    let fx = fixture();
    if fx.is_skipped() || !case_sensitive(&fx) {
        return None;
    }
    Some(
        fx.write("Dir/a", "a\n")
            .write("file", "file\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "one"])
            .tick()
            .write("dir/b", "b\n")
            .write("dir/A", "other a\n")
            .write("FILE", "other file\n")
            .write("new", "new\n"),
    )
}

#[test]
fn add_uses_the_spelling_of_the_index() {
    let cases: &[&[&str]] = &[
        &["add", "dir/b"],
        &["add", "-v", "dir"],
        &["add", "FILE"],
        &["add", "dir/A"],
        &["add", "."],
        &["add", "-A"],
        &["add", "-n", "."],
        &["add", "-u", "FILE"],
        &["add", "dir/b", "new", "Dir"],
    ];
    for args in cases {
        let Some(mut fx) = two_spellings() else {
            return;
        };
        fx.compare(*args).checks(STATE).run();
    }
}

#[test]
fn new_directories_keep_one_spelling() {
    let Some(fx) = two_spellings() else { return };
    let mut fx = fx
        .write("Sub/Deep/x", "x\n")
        .git(["add", "Sub"])
        .write("sub/deep/y", "y\n")
        .write("sub/other/z", "z\n")
        .write("dir/more/w", "w\n");
    fx.compare(["add", "sub", "dir/more"]).checks(STATE).run();
}

#[test]
fn untracked_files_are_looked_up_without_case() {
    let cases: &[&[&str]] = &[
        &["status", "--porcelain"],
        &["status", "--porcelain", "-uall"],
        &["status", "--porcelain", "-uall", "--ignored"],
        &["status", "--porcelain", "dir"],
        &["status"],
        &["ls-files", "-o"],
        &["ls-files", "-o", "--directory"],
        &["ls-files", "-o", "dir"],
        &["ls-files", "FILE"],
        &["ls-files", "--error-unmatch", "FILE"],
        &["clean", "-n"],
        &["clean", "-n", "-d"],
        &["clean", "-f", "-d"],
    ];
    for args in cases {
        let Some(mut fx) = two_spellings() else {
            return;
        };
        fx.compare(*args).checks(STATE).run();
    }
}

#[test]
fn without_the_setting_spellings_are_distinct() {
    for args in [
        &["add", "."][..],
        &["status", "--porcelain", "-uall"],
        &["ls-files", "-o"],
    ] {
        let Some(fx) = two_spellings() else { return };
        let mut fx = fx.git(["config", "core.ignorecase", "false"]);
        fx.compare(args).checks(STATE).run();
    }
}

#[test]
fn mv_changes_only_the_case() {
    let cases: &[&[&str]] = &[
        &["mv", "camelcase", "CamelCase"],
        &["mv", "-v", "camelcase", "CAMELCASE"],
        &["mv", "-n", "camelcase", "CamelCase"],
        &["mv", "camelcase", "other"],
        &["mv", "-f", "camelcase", "OTHER"],
        &["mv", "d/f", "d/F"],
    ];
    for args in cases {
        let fx = fixture();
        if fx.is_skipped() {
            return;
        }
        let both = case_sensitive(&fx);
        let mut fx = fx
            .write("camelcase", "c\n")
            .write("other", "o\n")
            .write("d/f", "f\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "one"])
            .tick();
        if both {
            // The destination exists as a file of its own.
            fx = fx.write("CamelCase", "second\n").write("d/F", "second\n");
        }
        fx.compare(*args).checks(STATE).run();
    }
}

/// `main` has `camelcase` and `Gitweb`; `topic` renamed the first to
/// `CamelCase`, `tree` has `gitweb/subdir/file` instead of the file `Gitweb`.
fn renamed() -> Fixture {
    fixture()
        .git(["symbolic-ref", "HEAD", "refs/heads/main"])
        .write("camelcase", "c\n")
        .write("Gitweb", "g\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "initial"])
        .git(["tag", "initial"])
        .tick()
        .git(["checkout", "-q", "-b", "topic"])
        .git(["mv", "camelcase", "tmp"])
        .git(["mv", "tmp", "CamelCase"])
        .git(["commit", "-q", "-m", "rename"])
        .tick()
        .git(["checkout", "-q", "-b", "tree", "initial"])
        .git(["rm", "-q", "Gitweb"])
        .write("gitweb/subdir/file", "f\n")
        .git(["add", "gitweb"])
        .git(["commit", "-q", "-m", "directory"])
        .tick()
        .git(["checkout", "-q", "-f", "main"])
}

#[test]
fn switching_between_spellings() {
    let cases: &[&[&[&str]]] = &[
        &[&["checkout", "topic"], &["checkout", "main"]],
        &[&["merge", "topic"]],
        &[&["checkout", "tree"], &["checkout", "main"]],
        &[&["checkout", "tree"], &["checkout", "topic"]],
        &[&["reset", "--hard", "topic"], &["status", "--porcelain"]],
        &[&["read-tree", "-m", "-u", "main", "topic"]],
        &[&["cherry-pick", "topic"]],
    ];
    for steps in cases {
        let mut fx = renamed();
        if fx.is_skipped() {
            return;
        }
        for args in *steps {
            fx.compare(*args).checks(STATE).run();
        }
    }
}

#[test]
fn files_in_the_way_under_another_spelling() {
    // Untracked files whose names differ from tracked or incoming paths
    // only in case; on a file system that folds case they are those paths.
    let cases: &[&[&str]] = &[
        &["checkout", "topic"],
        &["merge", "topic"],
        &["checkout", "tree"],
        &["reset", "--hard", "tree"],
        &["read-tree", "-m", "-u", "main", "tree"],
    ];
    for args in cases {
        let fx = renamed();
        if fx.is_skipped() || !case_sensitive(&fx) {
            return;
        }
        let mut fx = fx
            .write("CamelCase", "in the way\n")
            .write("GITWEB", "in the way\n")
            .write("Unrelated", "u\n");
        fx.compare(*args).checks(STATE).run();
    }
}

#[test]
fn clone_reports_colliding_paths() {
    // Where the file system folds case, `A`/`a` and `DIR/X`/`dir/x` end up
    // in one file each and `clone` lists them; elsewhere nothing collides.
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "src"])
        .git(["-C", "src", "config", "core.ignorecase", "false"])
        .write("src/a", "a\n")
        .write("src/zzz", "z\n")
        .git(["-C", "src", "add", "a", "zzz"]);
    if fx.is_skipped() {
        return;
    }
    let blob = String::from_utf8(fx.git_stdout(["-C", "src", "rev-parse", ":a"])).unwrap();
    let blob = blob.trim();
    let mut fx = fx;
    for path in ["A", "dir/x", "DIR/X", "Dir/y"] {
        let info = format!("100644,{blob},{path}");
        fx = fx.git(["-C", "src", "update-index", "--add", "--cacheinfo", &info]);
    }
    let mut fx = fx.git(["-C", "src", "commit", "-q", "-m", "colliding paths"]);
    fx.compare(["clone", "src", "c"])
        .repo("c")
        .checks([Check::ExitCode, Check::Stderr, Check::Worktree])
        .run();
    fx.compare(["-C", "c", "ls-files", "-s"]).run();
}

// ---------------------------------------------------------------------
// #685: references, literal pathspec prefixes, grep, untracked cache,
// sparse checkout, symlink collisions.

/// A repository with `core.ignorecase=true` and two commits.
fn with_commits() -> Fixture {
    fixture()
        .git(["symbolic-ref", "HEAD", "refs/heads/main"])
        .write("f", "f\n")
        .git(["add", "f"])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("g", "g\n")
        .git(["add", "g"])
        .git(["commit", "-q", "-m", "two"])
        .tick()
}

#[test]
fn packed_references_are_looked_up_by_the_lower_cased_name() {
    // With `core.ignorecase` a packed `a` blocks `A/b` (the message names
    // `a/b`) while a packed `A/b` does not block `a`; a packed `A` does not
    // block `A/b` either. Loose references are the file system's business.
    let setups: &[(&str, &[&str])] = &[
        ("a", &["A/b", "A/B/c", "a/b", "A", "aA/x"]),
        ("a/b", &["A", "a", "A/B/c", "A/b/c"]),
        ("a/b/c", &["A", "A/B", "A/b/c/d"]),
        ("Aa", &["aA/x", "Aa/x"]),
        ("A/b", &["A", "a", "a/b"]),
        ("A", &["A/b", "a/b"]),
    ];
    for (first, nexts) in setups {
        for next in *nexts {
            for pack in [true, false] {
                let fx = with_commits();
                if fx.is_skipped() || !case_sensitive(&fx) {
                    return;
                }
                let mut fx = fx.git(["branch", first]);
                if pack {
                    fx = fx.git(["pack-refs", "--all", "--prune"]);
                }
                fx.compare(["branch", next]).checks(STATE).run();
                fx.compare(["for-each-ref"]).run();
                fx.compare(["update-ref", &format!("refs/tags/{next}"), "HEAD"])
                    .checks(STATE)
                    .run();
            }
        }
    }
}

#[test]
fn reference_transactions_check_packed_names_in_lower_case() {
    for next in ["A/b", "a/b", "A", "a"] {
        let fx = with_commits();
        if fx.is_skipped() || !case_sensitive(&fx) {
            return;
        }
        let mut fx = fx
            .git(["branch", "a"])
            .git(["pack-refs", "--all", "--prune"]);
        fx.compare(["update-ref", &format!("refs/heads/{next}"), "HEAD"])
            .checks(STATE)
            .run();
    }
}

#[test]
fn a_log_in_the_way_names_the_reference() {
    // The reflog of `f` is a file where `f/g` needs a directory, and the
    // reflog directory `d` is where the log of `d` goes: both abort with
    // `cannot update the ref '<name>': ...`.
    for next in ["f/g", "d"] {
        let fx = with_commits();
        if fx.is_skipped() {
            return;
        }
        let mut fx = fx
            .write(".git/logs/refs/heads/f", "")
            .write(".git/logs/refs/heads/d/x", "x\n");
        fx.compare(["branch", next]).checks(STATE).run();
    }
}

#[test]
fn sparse_checkout_cones_stay_as_typed() {
    for args in [
        &["sparse-checkout", "set", "dir"][..],
        &["sparse-checkout", "set", "DIR/SUB"],
        &["sparse-checkout", "set", "--skip-checks", "DIR"],
        &["sparse-checkout", "set", "dir", "OTHER/x"],
    ] {
        let fx = fixture();
        if fx.is_skipped() {
            return;
        }
        let mut fx = fx
            .write("Dir/a", "a\n")
            .write("Dir/Sub/b", "b\n")
            .write("Other/o", "o\n")
            .write("Other/x/y", "y\n")
            .write("top", "t\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "one"]);
        fx.compare(args)
            .checks([
                Check::ExitCode,
                Check::Stdout,
                Check::Stderr,
                Check::Index,
                Check::Worktree,
            ])
            .run();
        fx.compare(["sparse-checkout", "list"]).run();
        fx.compare(["-c", "core.ignorecase=false", "sparse-checkout", "list"])
            .run();
    }
}

#[test]
fn orphan_without_an_index_starts_from_the_checkout() {
    // `clone --no-checkout` leaves no index; `checkout --orphan` then
    // checks out the old commit and stages it.
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "src"])
        .write("src/x", "x\n")
        .write("src/d/y", "y\n")
        .git(["-C", "src", "add", "."])
        .git(["-C", "src", "commit", "-q", "-m", "one"])
        .git(["clone", "-q", "-n", "src", "c"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    fx.compare(["-C", "c", "checkout", "--orphan", "o"])
        .repo("c")
        .checks(STATE)
        .run();
    fx.compare(["-C", "c", "status", "--porcelain"]).run();
}

#[test]
fn a_fast_forward_says_that_the_message_is_ignored() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .git(["symbolic-ref", "HEAD", "refs/heads/main"])
        .git(["commit", "-q", "--allow-empty", "-m", "one"])
        .tick()
        .git(["checkout", "-q", "-b", "side"])
        .git(["commit", "-q", "--allow-empty", "-m", "two"])
        .tick()
        .git(["checkout", "-q", "main"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    fx.compare(["merge", "-m", "msg", "side"])
        .checks(STATE)
        .run();
}

/// `Dir/a` is tracked; on disk `Dir` is `dir`-typed in the pathspecs.
/// Needs a file system that folds case, so that the typed spelling finds
/// the directory: skipped where `a` and `A` are two files.
fn folding_fs() -> Option<Fixture> {
    let fx = fixture();
    if fx.is_skipped() || case_sensitive(&fx) {
        return None;
    }
    Some(
        fx.write("Dir/a", "a\n")
            .write("Dir/Sub/b", "b\n")
            .write("tracked", "t\n")
            .write(".gitignore", "*.log\n")
            .git(["add", "Dir/a", "Dir/Sub/b", "tracked", ".gitignore"])
            .git(["commit", "-q", "-m", "one"])
            .tick()
            .write("Dir/new", "new\n")
            .write("Dir/Sub/new2", "new\n")
            .write("Dir/Sub/b2", "new\n")
            .write("Dir/U/f", "u\n")
            .write("Dir/x.log", "log\n"),
    )
}

#[test]
fn literal_pathspec_prefixes_are_walked_as_typed() {
    let commands: &[&[&str]] = &[
        &["status", "--porcelain"],
        &["status", "--porcelain", "-uall"],
        &["status", "--porcelain", "--ignored"],
        &["ls-files", "-o"],
        &["ls-files", "-o", "--directory"],
        &["ls-files", "-o", "--exclude-standard"],
        &["ls-files", "-o", "-i", "--exclude-standard"],
        &["clean", "-n"],
        &["clean", "-n", "-d"],
        &["clean", "-n", "-x"],
        &["grep", "--untracked", "-l", "."],
        &["grep", "--no-index", "-l", "."],
        &["grep", "--no-index", "--exclude-standard", "-l", "."],
    ];
    let specs = [
        "dir/",
        "dir/sub/",
        "DIR/Sub",
        "dir/a",
        "dir/sub/b",
        "dir/u/",
        "dir/u",
        "dir",
        "dir/n*",
        "dIR/*",
        "Dir/sub",
        "dir/*/b",
    ];
    for cmd in commands {
        for spec in specs {
            let Some(mut fx) = folding_fs() else { return };
            let mut args: Vec<&str> = cmd.to_vec();
            args.push("--");
            args.push(spec);
            fx.compare(args).checks(STATE).run();
        }
    }
}

#[test]
fn the_untracked_cache_looks_up_tracked_paths_in_any_case() {
    let Some(fx) = folding_fs() else { return };
    let mut fx = fx
        .git(["config", "core.untrackedCache", "true"])
        .git(["update-index", "--untracked-cache"]);
    fx.compare(["status", "--porcelain"]).checks(STATE).run();
    // The directory is renamed to another case, the cache has seen it.
    let mut fx = fx.git(["mv", "Dir", "tmp"]).git(["mv", "tmp", "dir"]);
    fx.compare(["status", "--porcelain"]).checks(STATE).run();
    fx.compare(["status", "--porcelain"]).checks(STATE).run();
}

#[test]
fn a_symlink_leaves_the_directory_it_collides_with() {
    symlink_collision(false);
}

/// The same with `core.symlinks=false` (what a Windows without the
/// privilege has): the entry is written as a plain file, but it is a
/// symlink entry and still gives way to the directory. On Linux this runs
/// on a case-folding tmpfs in a user namespace; where that is not
/// possible the test is skipped.
#[cfg(target_os = "linux")]
#[test]
fn a_symlink_entry_without_core_symlinks_leaves_the_directory() {
    const NAME: &str = "a_symlink_entry_without_core_symlinks_leaves_the_directory";
    if std::env::var_os("RGIT_CASEFOLD_CHILD").is_some() {
        symlink_collision(true);
        return;
    }
    // Unprivileged user namespaces can be switched off (CI runners).
    let userns = std::process::Command::new("unshare")
        .args(["-Urm", "true"])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    if !userns {
        return;
    }
    let dir = std::env::temp_dir().join(format!("rgit-casefold-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = "mount -t tmpfs -o casefold tmpfs \"$1\" && mkdir \"$1/t\" && chattr +F \"$1/t\" || exit 77; \
         RGIT_CASEFOLD_CHILD=1 TMPDIR=\"$1/t\" exec \"$2\" --exact \"$3\" --nocapture";
    let status = std::process::Command::new("unshare")
        .args(["-Urm", "sh", "-c", script, "sh"])
        .arg(&dir)
        .arg(std::env::current_exe().unwrap())
        .arg(NAME)
        .status();
    let _ = std::fs::remove_dir(&dir);
    match status {
        Ok(st) if st.code() == Some(77) => {}
        Err(_) => {}
        Ok(st) => assert!(st.success(), "child run failed: {st}"),
    }
}

fn symlink_collision(no_symlinks: bool) {
    // `A/dir/b` is written first; the symlink `a` finds the directory and
    // gives way, both paths are reported.
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "src"])
        .git(["-C", "src", "config", "core.ignorecase", "false"])
        .write("src/z", "a")
        .git(["-C", "src", "add", "z"]);
    if fx.is_skipped() {
        return;
    }
    let blob = String::from_utf8(fx.git_stdout(["-C", "src", "rev-parse", ":z"])).unwrap();
    let blob = blob.trim().to_owned();
    let mut fx = fx;
    for entry in [
        format!("100644,{blob},A/dir/b"),
        format!("120000,{blob},a"),
        format!("120000,{blob},A/dir2"),
    ] {
        fx = fx.git(["-C", "src", "update-index", "--add", "--cacheinfo", &entry]);
    }
    let mut fx = fx.git(["-C", "src", "rm", "-q", "--cached", "z"]).git([
        "-C",
        "src",
        "commit",
        "-q",
        "-m",
        "colliding",
    ]);
    let mut args = vec!["clone", "src", "c"];
    if no_symlinks {
        args.splice(1..1, ["-c", "core.symlinks=false"]);
    }
    fx.compare(args)
        .repo("c")
        .checks([Check::ExitCode, Check::Stderr, Check::Worktree])
        .run();
}

#[test]
fn a_directory_named_by_the_monitor_is_not_read_again() {
    // With the untracked cache, a name the hook reports invalidates the
    // directories leading to it, as for a file: naming `Dir/Sub` (or
    // `Dir/Sub/`) leaves the cached `Dir/Sub` as it was. Hook versions 1
    // and 2; the hook reports the name once the file `.m` exists.
    for (version, names) in [
        (2, "Dir/Sub"),
        (2, "Dir/Sub/"),
        (2, "Dir/Sub/new"),
        (2, "Dir"),
        (1, "Dir/Sub"),
        (1, "Dir/Sub/new"),
    ] {
        let fx = fixture();
        if fx.is_skipped() {
            return;
        }
        let token = if version == 2 {
            "printf 'tok\\0'; "
        } else {
            ""
        };
        let hook = format!("{token}test -e .m && printf '%s\\0' '{names}'; true");
        let mut fx = fx
            .write("Dir/a", "a\n")
            .write("Dir/Sub/b", "b\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "one"])
            .git(["config", "core.untrackedCache", "true"])
            .git(["config", "core.fsmonitorHookVersion", &version.to_string()])
            .git(["config", "core.fsmonitor", &hook])
            .git(["update-index", "--fsmonitor"])
            .git(["status", "--porcelain"])
            .write("Dir/Sub/new", "n\n")
            .write(".m", "");
        fx.compare(["status", "--porcelain"]).checks(STATE).run();
    }
}

/// `add -A` reads the work tree against the whole index (`dir/a` is the
/// tracked `Dir/a`), then removes the files that are gone and only then adds
/// the new ones: a directory that only the removed files were in does not
/// decide how new files are spelled.
#[test]
fn add_all_forgets_removed_directories_first() {
    for (files, extra) in [
        (&["b"][..], false),
        (&["b"], true),
        (&["a"], false),
        (&["a", "A"], false),
        (&["b", "a", "A"], false),
        (&["b", "a"], true),
    ] {
        let fx = fixture();
        if fx.is_skipped() || !case_sensitive(&fx) {
            return;
        }
        let mut fx = fx
            .write("Dir/a", "a\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "one"])
            .tick()
            .remove("Dir/a");
        for f in files {
            fx = fx.write(format!("dir/{f}"), "x\n");
        }
        if extra {
            fx = fx.write("DIR/c", "c\n");
        }
        fx.compare(["add", "-A"]).checks(STATE).run();
    }
}

/// A file that differs from a tracked one only in case is that file: it
/// does not keep a directory outside the cone, and is removed with it.
#[test]
fn cone_directories_hold_no_untracked_case_variants() {
    for args in [
        &["sparse-checkout", "init", "--cone"][..],
        &["sparse-checkout", "set", "other"],
    ] {
        for extra in [false, true] {
            let fx = fixture();
            if fx.is_skipped() || !case_sensitive(&fx) {
                return;
            }
            let mut fx = fx
                .write("Dir/a", "a\n")
                .write("other/o", "o\n")
                .git(["add", "."])
                .git(["commit", "-q", "-m", "one"])
                .write("Dir/A", "variant\n");
            if extra {
                fx = fx.write("Dir/new", "untracked\n");
            }
            fx.compare(args).checks(STATE).run();
        }
    }
}
