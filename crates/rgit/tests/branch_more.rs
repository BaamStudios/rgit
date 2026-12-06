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
