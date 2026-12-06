// SPDX-License-Identifier: MIT
//! Cherry-pick and revert with `-e` (the message callback), `--cleanup`,
//! `--allow-empty-message`, `-S` (a signing callback) and `-s resolve`
//! against the reference `git` (#587).

use std::path::{Path, PathBuf};

use rgit::{
    MapEnv, MergeStrategy, MessageCleanup, MessageKind, OpenOptions, PickOptions, Repository,
    SequenceOutcome,
};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

/// A copy of the fixture's work tree next to it (`../lib`).
fn copy(fx: &Fixture) -> PathBuf {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &target);
            } else if e.file_name().to_string_lossy().ends_with(".lock") {
                // A lock of git's detached auto maintenance, still running.
            } else if let Err(err) = std::fs::copy(e.path(), &target) {
                // The maintenance may also remove a file between listing
                // and copying it (seen on macOS).
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
            }
        }
    }
    let to = fx.work_dir().parent().unwrap().join("lib");
    let _ = std::fs::remove_dir_all(&to);
    walk(&fx.work_dir(), &to);
    to
}

/// The library on `dir`, with the identities and the clock of the
/// fixture.
fn open(fx: &Fixture, dir: &Path) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let env = MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("HOME", home.to_str().unwrap()),
        ("GIT_AUTHOR_NAME", AUTHOR_NAME),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
        ("GIT_AUTHOR_DATE", &date),
        ("GIT_COMMITTER_NAME", COMMITTER_NAME),
        ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
        ("GIT_COMMITTER_DATE", &date),
        ("TZ", "UTC"),
    ]);
    OpenOptions::new().environment(env).open(dir).unwrap()
}

/// What git prints (and whether it succeeds) on both sides.
fn both(fx: &Fixture, args: &[&str]) -> [(bool, Vec<u8>); 2] {
    let mut lib = vec!["-C", "../lib"];
    lib.extend_from_slice(args);
    let a = fx.git_output(lib);
    let b = fx.git_output(args.to_vec());
    [
        (a.status.success(), a.stdout),
        (b.status.success(), b.stdout),
    ]
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read(dir.join(rel))
        .ok()
        .map(|d| String::from_utf8_lossy(&d).into_owned())
}

/// The same commits, index, files and state on both sides.
fn assert_same(fx: &Fixture, lib: &Path, files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %s"][..],
        &["log", "-1", "--format=%B"],
        &["rev-parse", "HEAD"],
        &["ls-files", "-s"],
        &["status", "--porcelain"],
        &["reflog", "-1", "--format=%gs"],
    ] {
        let [lib, git] = both(fx, args);
        assert_eq!(
            String::from_utf8_lossy(&lib.1),
            String::from_utf8_lossy(&git.1),
            "git {args:?}"
        );
        assert_eq!(lib.0, git.0, "git {args:?}");
    }
    let git = fx.work_dir();
    for f in files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// `main` and `topic`, which adds `t.txt` and changes `a.txt`.
fn fixture() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "1\n2\n3\n4\n5\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["switch", "-q", "-c", "topic"])
        .write("t.txt", "t\n")
        .write("a.txt", "1\n2\n3\n4\n5 topic\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic change\n\nbody  "])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "1 main\n2\n3\n4\n5\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
}

fn editor(fx: Fixture, script: &str) -> Fixture {
    let path = fx.home_dir().join("editor.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let editor = path.to_str().unwrap().to_owned();
    fx.env("GIT_EDITOR", editor)
}

#[test]
fn edit_like_git() {
    if cfg!(windows) {
        return;
    }
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = editor(
        fx,
        "{ printf 'edited: '; cat \"$1\"; echo '# note'; } > \"$1.new\" && mv \"$1.new\" \"$1\"",
    )
    .git(["cherry-pick", "-e", "topic"]);
    let topic = repo.rev_parse("topic").unwrap();
    let options = PickOptions::new().edit(move |request| {
        assert_eq!(request.kind, MessageKind::Pick);
        assert_eq!(request.commit, topic);
        let mut m = b"edited: ".to_vec();
        m.extend_from_slice(request.message);
        m.extend_from_slice(b"# note\n");
        Some(m)
    });
    let outcome = repo.cherry_pick(&[topic], &options).unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt", "t.txt"]);
}

#[test]
fn edit_to_an_empty_message_like_git() {
    if cfg!(windows) {
        return;
    }
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = editor(fx, ": > \"$1\"");
    let out = fx.git_output(["cherry-pick", "-e", "--allow-empty-message", "topic"]);
    assert!(!out.status.success());
    let topic = repo.rev_parse("topic").unwrap();
    let options = PickOptions::new()
        .edit(|_| Some(b"# only a comment\n".to_vec()))
        .allow_empty_message(true);
    let err = repo.cherry_pick(&[topic], &options).unwrap_err();
    assert!(matches!(err, rgit::Error::Refused { .. }), "{err:?}");
    assert_same(&fx, &lib, &["a.txt", "t.txt", ".git/CHERRY_PICK_HEAD"]);
}

#[test]
fn cleanup_like_git() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for (mode, name) in [
        (MessageCleanup::Verbatim, "verbatim"),
        (MessageCleanup::Strip, "strip"),
        (MessageCleanup::Whitespace, "whitespace"),
    ] {
        let fx = fixture();
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let fx = fx.git(["cherry-pick", &format!("--cleanup={name}"), "topic"]);
        let topic = repo.rev_parse("topic").unwrap();
        repo.cherry_pick(&[topic], &PickOptions::new().cleanup(mode))
            .unwrap();
        assert_same(&fx, &lib, &["a.txt"]);
    }
}

#[test]
fn resolve_strategy_like_git() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["cherry-pick", "--strategy=resolve", "topic"]);
    let topic = repo.rev_parse("topic").unwrap();
    let outcome = repo
        .cherry_pick(
            &[topic],
            &PickOptions::new().strategy(MergeStrategy::Resolve),
        )
        .unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt", "t.txt", ".git/AUTO_MERGE"]);

    let err = repo
        .cherry_pick(&[topic], &PickOptions::new().strategy(MergeStrategy::Ours))
        .unwrap_err();
    assert!(matches!(err, rgit::Error::Unsupported { .. }), "{err:?}");
}

const SIGNATURE: &str = "-----BEGIN PGP SIGNATURE-----\nfake\n-----END PGP SIGNATURE-----\n";

#[test]
fn sign_like_git() {
    if cfg!(windows) {
        return;
    }
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let gpg = fx.home_dir().join("fake-gpg");
    std::fs::write(
        &gpg,
        format!(
            "#!/bin/sh\ncat >/dev/null\necho '[GNUPG:] SIG_CREATED D 1 8 00 0 0' >&2\nprintf '%s' '{SIGNATURE}'\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gpg, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git([
        "-c",
        &format!("gpg.program={}", gpg.display()),
        "cherry-pick",
        "-S",
        "topic",
    ]);
    let topic = repo.rev_parse("topic").unwrap();
    let options = PickOptions::new().sign(|_payload| Ok(SIGNATURE.as_bytes().to_vec()));
    repo.cherry_pick(&[topic], &options).unwrap();
    assert_same(&fx, &lib, &["a.txt", "t.txt"]);
    let [lib_obj, git_obj] = both(&fx, &["cat-file", "commit", "HEAD"]);
    assert_eq!(lib_obj, git_obj);
    assert!(String::from_utf8_lossy(&git_obj.1).contains("gpgsig"));
}

#[test]
fn sequence_options_file_like_git() {
    let fx = fixture()
        .write("a.txt", "1 main\n2\n3\n4\n5 other\n")
        .git(["commit", "-q", "-am", "main clash"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output([
        "cherry-pick",
        "--strategy=resolve",
        "--cleanup=verbatim",
        "--allow-empty-message",
        "topic",
        "topic~1",
    ]);
    assert!(!out.status.success());
    let ids = [
        repo.rev_parse("topic").unwrap(),
        repo.rev_parse("topic~1").unwrap(),
    ];
    let options = PickOptions::new()
        .strategy(MergeStrategy::Resolve)
        .cleanup(MessageCleanup::Verbatim)
        .allow_empty_message(true);
    let outcome = repo.cherry_pick(&ids, &options).unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    assert_same(
        &fx,
        &lib,
        &[
            ".git/sequencer/opts",
            ".git/sequencer/todo",
            ".git/CHERRY_PICK_HEAD",
        ],
    );
}
