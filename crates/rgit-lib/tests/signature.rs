// SPDX-License-Identifier: MIT
//! Signature checks of commits and tags (#728) against the reference
//! `git`. The program is a stub in the work tree that signs with a fixed
//! signature and answers `--verify` with the status lines in the file
//! `status`; no real key is used.

use rgit::{Error, OpenOptions, SignatureStatus, TrustLevel};
use rgit_difftest::Fixture;

const STUB: &str = "#!/bin/sh\n\
case \"$*\" in\n\
*-bsau*) cat >/dev/null; echo '[GNUPG:] SIG_CREATED D 1 8 00 1 X' >&2;\n\
  printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nc2ln\\n-----END PGP SIGNATURE-----\\n';;\n\
*) cat >/dev/null; cat status 2>/dev/null; echo 'gpg: checked' >&2; exit 0;;\n\
esac\n";

fn signed() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write_executable("gpg-stub", STUB)
        .write(".git/info/exclude", "*\n")
        .git(["config", "gpg.program", "./gpg-stub"])
        .git(["commit", "-q", "--allow-empty", "-m", "unsigned"])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-S", "-m", "signed"])
        .git(["tag", "-s", "-m", "signed tag", "st"])
        .git(["tag", "-a", "-m", "annotated", "at"])
}

const STATUSES: &[&str] = &[
    "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG K1 C O Mitter <c@e>\n\
     [GNUPG:] VALIDSIG F1 2026-11-22 1 0 4 0 17 2 00 P1\n[GNUPG:] TRUST_ULTIMATE 0 pgp\n",
    "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG K2 Eris <d@n>\n[GNUPG:] TRUST_UNDEFINED 0 pgp\n",
    "[GNUPG:] NEWSIG\n[GNUPG:] BADSIG K1 N <e>\n",
    "[GNUPG:] NEWSIG\n[GNUPG:] EXPKEYSIG K1 N <e>\n[GNUPG:] TRUST_FULLY 0\n",
    "[GNUPG:] NEWSIG\n[GNUPG:] ERRSIG K1 17 2 00 1 9 -\n",
];

#[test]
fn commit_checks_match_git() {
    for status in STATUSES {
        let fx = signed().write("status", status);
        if fx.is_skipped() {
            return;
        }
        let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
        for rev in ["HEAD", "HEAD~1"] {
            let git = fx.git_stdout(["log", "-1", "--format=%G?|%GK|%GS|%GF|%GP|%GT", rev]);
            let id = repo.rev_parse(rev).unwrap();
            let check = repo.verify_commit(&id).unwrap();
            let ours = format!(
                "{}|{}|{}|{}|{}|{}\n",
                check.status.letter(),
                check.key.as_deref().unwrap_or(""),
                check.signer.as_deref().unwrap_or(""),
                check.fingerprint.as_deref().unwrap_or(""),
                check.primary_key_fingerprint.as_deref().unwrap_or(""),
                match check.trust {
                    TrustLevel::Undefined => "undefined",
                    TrustLevel::Never => "never",
                    TrustLevel::Marginal => "marginal",
                    TrustLevel::Fully => "fully",
                    TrustLevel::Ultimate => "ultimate",
                    _ => unreachable!(),
                }
            );
            assert_eq!(ours, String::from_utf8(git).unwrap(), "{rev} with {status}");
            let verified = fx.git_output(["verify-commit", rev]).status.success();
            assert_eq!(check.is_good(), verified, "{rev} with {status}");
        }
    }
}

#[test]
fn tag_checks_match_git() {
    let fx = signed().write("status", STATUSES[0]);
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let st = repo.rev_parse("st").unwrap();
    let check = repo.verify_tag(&st).unwrap();
    assert_eq!(check.status, SignatureStatus::Good);
    assert!(check.is_good());
    let out = fx.git_output(["verify-tag", "-v", "st"]);
    assert_eq!(check.output, out.stderr);
    assert_eq!(check.payload, out.stdout);
    let at = repo.rev_parse("at").unwrap();
    let check = repo.verify_tag(&at).unwrap();
    assert_eq!(check.status, SignatureStatus::Unsigned);
    assert!(!check.is_good());
    // Not a tag: an error.
    let head = repo.rev_parse("HEAD").unwrap();
    assert!(matches!(repo.verify_tag(&head), Err(Error::Corrupt { .. })));
}

#[test]
fn bad_settings_are_config_errors() {
    let fx = signed().git(["config", "gpg.minTrustLevel", "bogus"]);
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let head = repo.rev_parse("HEAD").unwrap();
    let err = repo.verify_commit(&head).unwrap_err();
    assert!(matches!(err, Error::Config { .. }), "{err:?}");
    assert_eq!(
        err.to_string(),
        "invalid value for 'gpg.mintrustlevel': 'bogus'"
    );
}

#[test]
fn missing_program_is_reported() {
    let fx = signed().git(["config", "gpg.program", "./no-such-gpg"]);
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let head = repo.rev_parse("HEAD").unwrap();
    let check = repo.verify_commit(&head).unwrap();
    assert!(!check.is_good());
    let diagnostics = repo.take_diagnostics();
    // Git for Windows starts programs without fork: `cannot spawn`.
    let expected = if cfg!(windows) {
        "cannot spawn ./no-such-gpg"
    } else {
        "cannot exec './no-such-gpg'"
    };
    assert!(
        diagnostics.iter().any(|d| d.to_string().contains(expected)),
        "{diagnostics:?}"
    );
}
