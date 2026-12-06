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

use std::process::{Command, Stdio};

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::HashKind;
use rgit_object::{Commit, Header, Signature};
use rgit_porcelain::signature::{strip_cr, temp_arg, temp_file};

use crate::Die;
use crate::messages::signing as msg;

pub(crate) use rgit_porcelain::signature::{Format, Trust};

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

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Program output inside an `error:` message: control characters other
/// than tab and newline become `?`, like git's message printing does.
fn reported(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_control() && c != '\t' && c != '\n' {
                '?'
            } else {
                c
            }
        })
        .collect()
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
    let mut value = sign_buffer(&settings, &commit.serialize(), &key)?;
    while value.last() == Some(&b'\n') {
        value.pop();
    }
    let name: &[u8] = match hash {
        HashKind::Sha256 => b"gpgsig-sha256",
        _ => b"gpgsig",
    };
    commit.block_mut().headers.push(Header::new(name, value));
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
/// committer identity `ident`.
pub(crate) fn signing_key(
    settings: &Settings,
    sign: &Sign,
    ident: &str,
) -> Result<String, SignError> {
    if let Sign::Key(k) = sign {
        return Ok(k.clone());
    }
    match &settings.signing_key {
        Some(k) if !k.is_empty() || settings.format != Format::Ssh => return Ok(k.clone()),
        Some(_) => {
            // Set but empty: the default key command is not asked.
            eprintln!("error: {}", msg::SSH_SIGNING_KEY_UNSET);
            return Err(SignError::Failed);
        }
        None => {}
    }
    if settings.format != Format::Ssh {
        return Ok(ident.to_owned());
    }
    let Some(command) = &settings.default_key_command else {
        return Err(SignError::Die(Die::Fatal(msg::SSH_KEY_NEEDED.to_owned())));
    };
    let out = Command::new(rgit_fs::spawn::shell_path())
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .output();
    let (ok, stdout, stderr) = match out {
        Ok(o) => (o.status.success(), o.stdout, o.stderr),
        Err(_) => (false, Vec::new(), Vec::new()),
    };
    let (stdout, stderr) = (lossy(&stdout), lossy(&stderr));
    if !ok {
        eprintln!(
            "warning: {}",
            msg::default_key_command_failed(&stderr, &stdout)
        );
    } else if let Some(key) = stdout.lines().find(|l| l.starts_with("key::")) {
        return Ok(key.to_owned());
    } else {
        eprintln!(
            "warning: {}",
            msg::default_key_command_no_keys(&stderr, &stdout)
        );
    }
    eprintln!("error: {}", msg::SSH_SIGNING_KEY_UNSET);
    Err(SignError::Failed)
}

/// Signs `payload` with `key` in the configured format and returns the
/// armoured signature (ending with a newline).
pub(crate) fn sign_buffer(
    settings: &Settings,
    payload: &[u8],
    key: &str,
) -> Result<Vec<u8>, SignError> {
    let program = settings.program(settings.format);
    if settings.format == Format::Ssh {
        return sign_ssh(settings, &program, payload, key);
    }
    let (ok, signature, status) = run(&program, &["--status-fd=2", "-bsau", key], Some(payload));
    let status = if status.is_empty() {
        msg::NO_GPG_OUTPUT.as_bytes().to_vec()
    } else {
        status
    };
    let created = status.starts_with(b"[GNUPG:] SIG_CREATED ")
        || status.windows(22).any(|w| w == b"\n[GNUPG:] SIG_CREATED ");
    if !ok || !created || signature.is_empty() {
        eprintln!("error: {}", reported(&msg::sign_failed(&lossy(&status))));
        return Err(SignError::Failed);
    }
    Ok(strip_cr(&signature))
}

fn sign_ssh(
    settings: &Settings,
    program: &str,
    payload: &[u8],
    key: &str,
) -> Result<Vec<u8>, SignError> {
    let literal = key
        .strip_prefix("key::")
        .or_else(|| key.starts_with("ssh-").then_some(key));
    let key_file = match literal {
        Some(k) => match temp_file(&settings.temp_dir, ".git_signing_key_tmp", k.as_bytes()) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("error: {}", msg::cannot_create_temp(&e));
                return Err(SignError::Failed);
            }
        },
        None => None,
    };
    let buffer = match temp_file(&settings.temp_dir, ".git_signing_buffer_tmp", payload) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {}", msg::cannot_create_temp(&e));
            return Err(SignError::Failed);
        }
    };
    let key_path = key_file
        .as_ref()
        .map_or_else(|| settings.expand_home(key), |f| temp_arg(f.path()));
    let buffer_path = temp_arg(buffer.path());
    let mut args = vec!["-Y", "sign", "-n", "git", "-f", key_path.as_str()];
    if key_file.is_some() {
        args.push("-U");
    }
    args.push(&buffer_path);
    let (ok, _, stderr) = run(program, &args, None);
    let sig_path = format!("{buffer_path}.sig");
    if !ok {
        let _ = std::fs::remove_file(&sig_path);
        let stderr = lossy(&stderr);
        if stderr.contains("usage:") {
            eprintln!("error: {}", msg::SSH_SIGN_NEEDED);
        } else {
            eprintln!("error: {}", reported(&stderr));
        }
        return Err(SignError::Failed);
    }
    match std::fs::read(&sig_path) {
        Ok(sig) => {
            let _ = std::fs::remove_file(&sig_path);
            Ok(strip_cr(&sig))
        }
        Err(e) => {
            eprintln!(
                "error: {}",
                msg::failed_reading_ssh_signature(&sig_path, &rgit_messages::strerror(&e))
            );
            Err(SignError::Failed)
        }
    }
}

/// Runs `program args...`, feeding `input` (when given) to its standard
/// input: (success, standard output, standard error). A program that
/// cannot be started prints git's `cannot exec` message.
pub(crate) fn run(program: &str, args: &[&str], input: Option<&[u8]>) -> (bool, Vec<u8>, Vec<u8>) {
    // A program that exits without reading its input must not kill us
    // with SIGPIPE (git ignores it while feeding the program too).
    let _sigpipe = IgnoreSigpipe::new();
    let mut diagnostics = Vec::new();
    let out = rgit_porcelain::signature::run(None, program, args, input, &mut diagnostics);
    print_diagnostics(&diagnostics);
    out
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
