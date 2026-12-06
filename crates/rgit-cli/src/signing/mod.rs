// SPDX-License-Identifier: MIT
//! Signing and verifying commits and tags (#51) by driving the external
//! programs: `gpg` (OpenPGP), `gpgsm` (X.509) and `ssh-keygen` (SSH).
//!
//! Sources: Documentation/config/gpg.adoc (`gpg.format`, `gpg.program`,
//! `gpg.<format>.program`, `gpg.minTrustLevel`, `gpg.ssh.*`),
//! Documentation/config/user.adoc (`user.signingKey`, else the committer
//! identity), Documentation/gitformat-signature.adoc (the `gpgsig` header,
//! `gpgsig-sha256` in a SHA-256 repository, signatures appended to tag
//! messages) and the behaviour of the `git` binary with stub programs:
//!
//! - OpenPGP and X.509: the payload is fed to `<program> --status-fd=2
//!   -bsau <key>`; a signature counts only when the status lines report
//!   `SIG_CREATED`.
//! - SSH: the payload is written to a temporary file and signed with
//!   `ssh-keygen -Y sign -n git -f <key> <file>`, which writes `<file>.sig`.
//!   A literal public key (`key::<key>` or `ssh-<type> ...`) is written to
//!   a temporary file and used with `-U` (the private key is in the agent).
//!
//! Verification lives in [`verify`].

pub(crate) mod verify;

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::HashKind;
use rgit_object::{Commit, Signature};

use crate::Die;
use crate::messages::signing as msg;

pub(crate) use rgit_porcelain::signature::Trust;

/// The `gpg.*` settings ([`rgit_porcelain::signature::Settings`]) read
/// with the process environment.
#[derive(Debug, Clone)]
pub(crate) struct Settings(rgit_porcelain::signature::Settings);

impl std::ops::Deref for Settings {
    type Target = rgit_porcelain::signature::Settings;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Settings {
    /// Reads the settings; an invalid `gpg.format` or `gpg.minTrustLevel`
    /// is fatal, like in git.
    pub(crate) fn from_config(config: &ConfigSet) -> Result<Settings, Die> {
        rgit_porcelain::signature::Settings::from_config(config, &SystemEnv::default())
            .map(Settings)
            .map_err(|b| crate::comment::bad_entry(b.entry, &b.message))
    }
}

/// Which key signs: `-S` (the default key) or `-S<keyid>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sign {
    /// `user.signingKey`, else the committer identity.
    Default,
    Key(String),
}

impl Sign {
    /// From the value of `-S[<keyid>]`.
    pub(crate) fn from_arg(value: Option<&str>) -> Sign {
        match value {
            Some(k) if !k.is_empty() => Sign::Key(k.to_owned()),
            _ => Sign::Default,
        }
    }

    /// The option as git writes it into a rebase state (`gpg_sign_opt`).
    pub(crate) fn to_opt(&self) -> String {
        match self {
            Sign::Default => "-S".to_owned(),
            Sign::Key(k) => format!("-S{k}"),
        }
    }

    /// The inverse of [`Sign::to_opt`].
    pub(crate) fn from_opt(opt: &str) -> Option<Sign> {
        opt.strip_prefix("-S").map(|k| Sign::from_arg(Some(k)))
    }
}

/// The signing request of a command: `cli` is `Some(Some(_))` for
/// `-S[<keyid>]`, `Some(None)` for `--no-gpg-sign` and `None` when neither
/// was given; then `commit.gpgSign` decides.
pub(crate) fn resolve(config: &ConfigSet, cli: Option<Option<Sign>>) -> Option<Sign> {
    match cli {
        Some(s) => s,
        None => {
            (config.bool("commit.gpgsign").ok().flatten() == Some(true)).then_some(Sign::Default)
        }
    }
}

/// Why signing failed.
#[derive(Debug)]
pub(crate) enum SignError {
    /// The signing program failed; the message (with its standard error)
    /// has been printed.
    Failed,
    /// A configuration error.
    Die(Die),
}

/// Signs `commit` (built without signature headers) and adds the
/// signature header. `committer` provides the default key.
pub(crate) fn sign_commit(
    config: &ConfigSet,
    hash: HashKind,
    commit: &mut Commit,
    sign: &Sign,
    committer: &Signature,
) -> Result<(), SignError> {
    let settings = Settings::from_config(config).map_err(SignError::Die)?;
    let ident = format!(
        "{} <{}>",
        String::from_utf8_lossy(&committer.name),
        String::from_utf8_lossy(&committer.email)
    );
    let key = signing_key(&settings, sign, &ident)?;
    let value = sign_buffer(&settings, &commit.serialize(), &key)?;
    rgit_porcelain::signing::add_commit_signature(commit, hash, value);
    Ok(())
}

/// Writes the commit `new`, signed when `sign` asks for it. A failed
/// signature is git's "failed to write commit object".
pub(crate) fn create_commit(
    repo: &crate::repo_objects::Repo,
    new: &rgit_commit::NewCommit<'_>,
    sign: Option<&Sign>,
) -> Result<rgit_hash::ObjectId, Die> {
    if !new.conforms() {
        eprintln!("{}", rgit_commit::messages::NOT_UTF8_WARNING);
    }
    let mut commit = new.to_commit();
    if let Some(sign) = sign {
        match sign_commit(&repo.config, repo.hash, &mut commit, sign, new.committer) {
            Ok(()) => {}
            Err(SignError::Die(d)) => return Err(d),
            Err(SignError::Failed) => {
                return Err(Die::Fatal(msg::FAILED_TO_WRITE_COMMIT.to_owned()));
            }
        }
    }
    repo.odb
        .write(rgit_object::ObjectKind::Commit, &commit.serialize())
        .map_err(|e| Die::Fatal(e.to_string()))
}

/// The key to sign with: `-S<key>`, `user.signingKey`, else for SSH the
/// output of `gpg.ssh.defaultKeyCommand` and for the other formats the
/// committer identity `ident` ([`rgit_porcelain::signing::signing_key`]).
pub(crate) fn signing_key(
    settings: &Settings,
    sign: &Sign,
    ident: &str,
) -> Result<String, SignError> {
    let key = match sign {
        Sign::Key(k) => Some(k.as_str()),
        Sign::Default => None,
    };
    let mut said = Vec::new();
    rgit_porcelain::signing::signing_key(settings, key, ident, &mut said).map_err(failed)
}

/// Signs `payload` with `key` in the configured format and returns the
/// armoured signature (ending with a newline,
/// [`rgit_porcelain::signing::sign_buffer`]).
pub(crate) fn sign_buffer(
    settings: &Settings,
    payload: &[u8],
    key: &str,
) -> Result<Vec<u8>, SignError> {
    // A program that exits without reading its input must not kill us
    // with SIGPIPE (git ignores it while feeding the program too).
    let _sigpipe = IgnoreSigpipe::new();
    let mut said = Vec::new();
    let signature =
        rgit_porcelain::signing::sign_buffer(settings, payload, key, &mut said).map_err(failed)?;
    print_diagnostics(&said);
    Ok(signature)
}

/// Prints what the signing code said and maps its error.
fn failed(e: rgit_porcelain::signing::SignError) -> SignError {
    match e {
        rgit_porcelain::signing::SignError::Failed(said) => {
            print_diagnostics(&said);
            SignError::Failed
        }
        rgit_porcelain::signing::SignError::Fatal(text, said) => {
            print_diagnostics(&said);
            SignError::Die(Die::Fatal(text))
        }
    }
}

/// Prints what the porcelain reports while checking or signing.
pub(crate) fn print_diagnostics(diagnostics: &[rgit_porcelain::Diagnostic]) {
    for d in diagnostics {
        eprintln!("{d}");
    }
}

/// Ignores SIGPIPE while it lives, then restores the previous action.
pub(crate) struct IgnoreSigpipe {
    #[cfg(unix)]
    previous: libc::sighandler_t,
}

impl IgnoreSigpipe {
    pub(crate) fn new() -> IgnoreSigpipe {
        IgnoreSigpipe {
            // SAFETY: setting a signal disposition to SIG_IGN has no
            // memory-safety impact; the previous one is restored on drop.
            #[cfg(unix)]
            previous: unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) },
        }
    }
}

impl Drop for IgnoreSigpipe {
    fn drop(&mut self) {
        // SAFETY: restores the disposition saved in `new`.
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, self.previous);
        }
    }
}
