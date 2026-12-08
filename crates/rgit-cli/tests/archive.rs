// SPDX-License-Identifier: MIT
//! Differential tests of `rgit archive`, `upload-archive` and
//! `get-tar-commit-id` against the reference git. Archives are written
//! with `-o` so that the work tree comparison checks them byte for byte.
//! Deflated output (zip levels above 0, tgz) depends on the deflate
//! implementation and is checked by round trips in `rgit-archive` instead.

use rgit_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    let long = "x".repeat(120);
    let deep = "abcdefghi/".repeat(17);
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("a", "simple\n")
        .write(format!("d/{long}/f"), "long dir\n")
        .write(&long, "long name\n")
        .write(format!("{deep}file"), "deep\n")
        .write(format!("{}/q", "p".repeat(154)), "prefix 154\n")
        .write(format!("{}/q", "r".repeat(155)), "prefix 155\n")
        .write("bin", b"\0\x01\x02".as_slice())
        .write("subst", "A$Format:%H %s$O\n")
        .write(".gitattributes", "subst export-subst\nign* export-ignore\n")
        .write("ignd/x", "ignored\n")
        .write("ignf", "ignored\n")
        .write_executable("run", "#!/bin/sh\n")
        .symlink("a", "link")
        .symlink(long.repeat(2), "longlink")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .git(["tag", "-a", "-m", "t", "v1"])
}

fn check(fx: &mut Fixture, args: &[&str]) {
    let _ = std::fs::remove_file(fx.work_dir().join("out.bin"));
    let mut argv = vec!["archive", "-o", "out.bin"];
    argv.extend_from_slice(args);
    fx.compare(&argv)
        .checks([Check::ExitCode, Check::Stderr, Check::Worktree])
        .run();
}

#[test]
fn tar_is_byte_identical() {
    let mut fx = fixture();
    for args in [
        &["HEAD"][..],
        &["v1"],
        &["--prefix=pre/fix/", "HEAD"],
        &["--prefix=olde-", "HEAD"],
        &["--mtime=2002-02-02T02:02:02-0200", "HEAD"],
        &["HEAD", "d", "link"],
        &["HEAD", ":(glob)**/f"],
        &["HEAD", ":!d"],
        &[
            "--prefix=a/",
            "--add-file=a",
            "--prefix=b/",
            "--add-virtual-file=v/w:hello",
            "HEAD",
        ],
        &["--format=tar", "-v", "HEAD"],
    ] {
        check(&mut fx, args);
    }
}

#[test]
fn tar_umask() {
    let mut fx = fixture().git(["config", "tar.umask", "022"]);
    check(&mut fx, &["HEAD"]);
}

#[test]
fn stored_zip_is_byte_identical() {
    let mut fx = fixture();
    for args in [
        &["--format=zip", "-0", "HEAD"][..],
        &["--format=zip", "-0", "--prefix=p/", "HEAD"],
    ] {
        check(&mut fx, args);
    }
}

#[test]
fn errors() {
    let mut fx = fixture();
    for args in [
        &["nope"][..],
        &["--format=foo", "HEAD"],
        &["-3", "HEAD"],
        &["--format=zip", "-10", "HEAD"],
        &["HEAD", "nope"],
        &["--add-virtual-file=nocolon", "HEAD"],
        &["--add-file=missing", "HEAD"],
    ] {
        let mut argv = vec!["archive"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(Check::OUTPUT).run();
    }
    fx.compare(["archive", "--list"])
        .checks(Check::OUTPUT)
        .run();
    fx.compare(["archive", "--list", "extra"])
        .checks(Check::OUTPUT)
        .run();
}

#[test]
fn remote_archive() {
    let mut fx = fixture();
    check(&mut fx, &["--remote=.", "HEAD"]);
    check(&mut fx, &["--remote=.", "--format=zip", "-0", "HEAD", "d"]);
    check(
        &mut fx,
        &["--remote=.", "--mtime=2002-02-02 02:02:02 +0000", "HEAD:d"],
    );
    fx.compare(["archive", "--remote=.", "--list"])
        .checks(Check::OUTPUT)
        .run();
    // Client and server share standard error; the order of their last
    // lines is a race in git too.
    fx.compare(["archive", "--remote=.", "HEAD^"])
        .checks([Check::ExitCode, Check::Stdout])
        .run();
}

#[test]
fn get_tar_commit_id() {
    let mut fx = fixture();
    let tar = fx.git_stdout(["archive", "HEAD"]);
    fx.compare(["get-tar-commit-id"])
        .stdin(tar)
        .checks(Check::OUTPUT)
        .run();
    let tar = fx.git_stdout(["archive", "HEAD^{tree}"]);
    fx.compare(["get-tar-commit-id"])
        .stdin(tar)
        .checks(Check::OUTPUT)
        .run();
}

/// A tree with a path that no checkout takes (`..`, `.git`, a symbolic
/// link `.gitmodules`) is not archived: the members would be `sub/../x`
/// or `.git/x` for whoever unpacks the archive. git refuses the tree when
/// it reads it into an index, whatever the pathspec selects.
#[cfg(unix)]
#[test]
fn invalid_paths_are_refused() {
    // `evil`: a, sub/../x and .git/x; `link`: a and the link .gitmodules.
    const TREES: &str = "!b=$(git hash-object -w a) && \
        x=$(printf '100644 blob %s\\tx\\n' $b | git mktree) && \
        d=$(printf '040000 tree %s\\t..\\n' $x | git mktree) && \
        t=$(printf '100644 blob %s\\ta\\n040000 tree %s\\tsub\\n040000 tree %s\\t.git\\n' $b $d $x | git mktree) && \
        git update-ref refs/heads/evil $(git commit-tree -m evil $t) && \
        l=$(printf '100644 blob %s\\ta\\n120000 blob %s\\t.gitmodules\\n' $b $b | git mktree) && \
        git update-ref refs/heads/link $(git commit-tree -m link $l)";
    let mut fx = fixture().git(["-c", &format!("alias.trees={TREES}"), "trees"]);
    if fx.is_skipped() {
        return;
    }
    for args in [
        &["evil"][..],
        &["evil", "a"],
        &["evil:sub"],
        &["--format=zip", "evil"],
        &["--prefix=p/", "evil"],
        &["link"],
        // Not what git refuses with: the entry is fine there.
        &["-0", "--format=zip", "HEAD"],
    ] {
        check(&mut fx, args);
    }
    // git archives such a tree with --worktree-attributes (it reads no
    // index then); rgit refuses it all the same.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .args(["archive", "--worktree-attributes", "evil"])
        .current_dir(fx.work_dir())
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("error: invalid path '.git/x'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--add-file` and `--add-virtual-file` name files of the machine that
/// makes the archive. In a request to `upload-archive` that is the
/// server: the options are refused, or a client could fetch any file the
/// server process can read.
#[test]
fn upload_archive_refuses_add_file() {
    fn request(args: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for a in args {
            let line = format!("argument {a}\n");
            out.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
        }
        out.extend_from_slice(b"0000");
        out
    }
    // An absolute path that exists on every platform the tests run on.
    let absolute = format!("--add-file={}/Cargo.toml", env!("CARGO_MANIFEST_DIR"));
    // The server works in the git directory: `config` is its file.
    for (args, refusal) in [
        (
            &["--add-file=config", "HEAD"][..],
            "cannot be used together",
        ),
        (&[absolute.as_str(), "HEAD"], "cannot be used together"),
        (&["--add-fil=config", "HEAD"], "cannot be used together"),
        (
            &["--add-virtual-file=x:y", "HEAD"],
            "cannot be used together",
        ),
        (
            &["--prefix=p/", "--add-file=HEAD", "--format=zip", "HEAD"],
            "cannot be used together",
        ),
        (&["--add-file=a", "HEAD"], "File not found: a"),
        (&["--add-virtual-file=nocolon", "HEAD"], "nocolon"),
    ] {
        let mut fx = fixture();
        let out = fx
            .compare(["upload-archive", "."])
            .stdin(request(args))
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
        let Some(out) = out else { return };
        let reply = String::from_utf8_lossy(&out.rgit.stdout);
        assert!(reply.contains(refusal), "{args:?}: {reply}");
        // No archive: nothing on the data band.
        assert!(
            !reply.contains("[core]") && !reply.contains("ustar"),
            "{args:?}: {reply}"
        );
    }
}
