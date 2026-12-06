// SPDX-License-Identifier: MIT
//! Making signatures for commits and tags with the external programs:
//! `gpg` (OpenPGP), `gpgsm` (X.509) and `ssh-keygen` (SSH), as
//! `git commit -S` and `git tag -s` do. The command line and the facade
//! share it; verification is [`crate::signature`].
//!
//! - OpenPGP and X.509: the payload is fed to `<program> --status-fd=2
//!   -bsau <key>`; a signature counts only when the status lines report
//!   `SIG_CREATED`.
//! - SSH: the payload is written to a temporary file and signed with
//!   `ssh-keygen -Y sign -n git -f <key> <file>`, which writes `<file>.sig`.
//!   A literal public key (`key::<key>` or `ssh-<type> ...`) is written to
//!   a temporary file and used with `-U` (the private key is in the agent).
//!
//! The key is `-S<key>`, else `user.signingKey`, else for SSH the output
//! of `gpg.ssh.defaultKeyCommand` and for the other formats the committer
//! identity. What git prints on the way comes back as diagnostics; the
//! caller decides about SIGPIPE (see [`crate::signature::run`]). The programs
//! start from [`Settings::child_env`].

use std::process::Stdio;

use rgit_hash::HashKind;
use rgit_object::{Commit, Header};

use crate::Diagnostic;
use crate::signature::{Format, Settings, run_with, strip_cr, temp_arg, temp_file};

/// Shown instead of the signing program's standard error when it printed
/// nothing.
pub const NO_GPG_OUTPUT: &str = "(no gpg output)";
/// `gpg.format=ssh` without a key.
pub const SSH_KEY_NEEDED: &str =
    "either user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured";
/// `user.signingKey` set but empty with `gpg.format=ssh`.
pub const SSH_SIGNING_KEY_UNSET: &str = "user.signingKey needs to be set for ssh signing";
/// An `ssh-keygen` without `-Y sign`.
pub const SSH_SIGN_NEEDED: &str =
    "ssh-keygen -Y sign is needed for ssh signing (available in openssh version 8.2p1+)";

/// `git tag -s` could not sign the tag object.
pub const UNABLE_TO_SIGN_TAG: &str = "unable to sign the tag";

/// The signing program failed; `stderr` is its standard error.
#[must_use]
pub fn sign_failed(stderr: &str) -> String {
    format!("gpg failed to sign the data:\n{stderr}")
}

/// `gpg.ssh.defaultKeyCommand` failed.
#[must_use]
pub fn default_key_command_failed(stderr: &str, stdout: &str) -> String {
    format!("gpg.ssh.defaultKeyCommand failed: {stderr} {stdout}")
}

/// `gpg.ssh.defaultKeyCommand` printed no `key::` line.
#[must_use]
pub fn default_key_command_no_keys(stderr: &str, stdout: &str) -> String {
    format!("gpg.ssh.defaultKeyCommand succeeded but returned no keys: {stderr} {stdout}")
}

/// The signature file of `ssh-keygen` could not be read.
#[must_use]
pub fn failed_reading_ssh_signature(path: &str, reason: &str) -> String {
    format!("failed reading ssh signing data buffer from '{path}': {reason}")
}

/// Why no signature was made.
#[derive(Debug)]
pub enum SignError {
    /// The signing program failed or found no key; the diagnostics say
    /// why (git prints them and then its command's own message, `failed
    /// to write commit object`, `unable to sign the tag`).
    Failed(Vec<Diagnostic>),
    /// A setting is missing: git dies with this message (after the
    /// diagnostics).
    Fatal(String, Vec<Diagnostic>),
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

/// The key to sign with: `key` (`-S<key>`) when given, `user.signingKey`,
/// else for SSH the output of `gpg.ssh.defaultKeyCommand` and for the
/// other formats the identity `ident` (`Name <email>`).
///
/// # Errors
/// [`SignError`] for SSH without a usable key.
///
/// ```no_run
/// # fn f(settings: &rgit_porcelain::signature::Settings) {
/// let mut said = Vec::new();
/// let key = rgit_porcelain::signing::signing_key(settings, None, "A U Thor <a@example.com>", &mut said);
/// # let _ = key;
/// # }
/// ```
pub fn signing_key(
    settings: &Settings,
    key: Option<&str>,
    ident: &str,
    said: &mut Vec<Diagnostic>,
) -> Result<String, SignError> {
    if let Some(k) = key {
        return Ok(k.to_owned());
    }
    match &settings.signing_key {
        Some(k) if !k.is_empty() || settings.format != Format::Ssh => return Ok(k.clone()),
        Some(_) => {
            // Set but empty: the default key command is not asked.
            said.push(Diagnostic::error(SSH_SIGNING_KEY_UNSET));
            return Err(SignError::Failed(std::mem::take(said)));
        }
        None => {}
    }
    if settings.format != Format::Ssh {
        return Ok(ident.to_owned());
    }
    let Some(command) = &settings.default_key_command else {
        return Err(SignError::Fatal(
            SSH_KEY_NEEDED.to_owned(),
            std::mem::take(said),
        ));
    };
    let dir = settings.program_dir.as_deref();
    let mut shell =
        rgit_fs::spawn::command_with(rgit_fs::spawn::shell_path(), dir, &settings.child_env);
    if let Some(dir) = dir {
        shell.current_dir(dir);
    }
    let out = shell.arg("-c").arg(command).stdin(Stdio::null()).output();
    let (ok, stdout, stderr) = match out {
        Ok(o) => (o.status.success(), o.stdout, o.stderr),
        Err(_) => (false, Vec::new(), Vec::new()),
    };
    let (stdout, stderr) = (lossy(&stdout), lossy(&stderr));
    if !ok {
        said.push(Diagnostic::warning(default_key_command_failed(
            &stderr, &stdout,
        )));
    } else if let Some(key) = stdout.lines().find(|l| l.starts_with("key::")) {
        return Ok(key.to_owned());
    } else {
        said.push(Diagnostic::warning(default_key_command_no_keys(
            &stderr, &stdout,
        )));
    }
    said.push(Diagnostic::error(SSH_SIGNING_KEY_UNSET));
    Err(SignError::Failed(std::mem::take(said)))
}

/// Signs `payload` with `key` in the configured format and returns the
/// armoured signature (ending with a newline). Messages of the programs
/// go to `said`.
///
/// # Errors
/// [`SignError::Failed`] when the program fails or makes no signature.
pub fn sign_buffer(
    settings: &Settings,
    payload: &[u8],
    key: &str,
    said: &mut Vec<Diagnostic>,
) -> Result<Vec<u8>, SignError> {
    let program = settings.program(settings.format);
    if settings.format == Format::Ssh {
        return sign_ssh(settings, &program, payload, key, said);
    }
    let dir = settings.program_dir.as_deref();
    let (ok, signature, status) = run_with(
        dir,
        &program,
        &["--status-fd=2", "-bsau", key],
        Some(payload),
        said,
        &settings.child_env,
    );
    let status = if status.is_empty() {
        NO_GPG_OUTPUT.as_bytes().to_vec()
    } else {
        status
    };
    let created = status.starts_with(b"[GNUPG:] SIG_CREATED ")
        || status.windows(22).any(|w| w == b"\n[GNUPG:] SIG_CREATED ");
    if !ok || !created || signature.is_empty() {
        said.push(Diagnostic::error(reported(&sign_failed(&lossy(&status)))));
        return Err(SignError::Failed(std::mem::take(said)));
    }
    Ok(strip_cr(&signature))
}

fn sign_ssh(
    settings: &Settings,
    program: &str,
    payload: &[u8],
    key: &str,
    said: &mut Vec<Diagnostic>,
) -> Result<Vec<u8>, SignError> {
    use crate::messages::signing::cannot_create_temp;
    let failed = |said: &mut Vec<Diagnostic>, text: String| {
        said.push(Diagnostic::error(text));
        SignError::Failed(std::mem::take(said))
    };
    let literal = key
        .strip_prefix("key::")
        .or_else(|| key.starts_with("ssh-").then_some(key));
    let key_file = match literal {
        Some(k) => match temp_file(&settings.temp_dir, ".git_signing_key_tmp", k.as_bytes()) {
            Ok(f) => Some(f),
            Err(e) => return Err(failed(said, cannot_create_temp(&e))),
        },
        None => None,
    };
    let buffer = match temp_file(&settings.temp_dir, ".git_signing_buffer_tmp", payload) {
        Ok(f) => f,
        Err(e) => return Err(failed(said, cannot_create_temp(&e))),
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
    let (ok, _, stderr) = run_with(
        settings.program_dir.as_deref(),
        program,
        &args,
        None,
        said,
        &settings.child_env,
    );
    let sig_path = format!("{buffer_path}.sig");
    if !ok {
        let _ = std::fs::remove_file(&sig_path);
        let stderr = lossy(&stderr);
        let text = if stderr.contains("usage:") {
            SSH_SIGN_NEEDED.to_owned()
        } else {
            reported(&stderr)
        };
        return Err(failed(said, text));
    }
    match std::fs::read(&sig_path) {
        Ok(sig) => {
            let _ = std::fs::remove_file(&sig_path);
            Ok(strip_cr(&sig))
        }
        Err(e) => Err(failed(
            said,
            failed_reading_ssh_signature(&sig_path, &rgit_messages::strerror(&e)),
        )),
    }
}

/// Signs `commit` (built without signature headers) with `key` (see
/// [`signing_key`]; `None` is the default key of `ident`) and adds the
/// `gpgsig` header (`gpgsig-sha256` in a SHA-256 repository).
///
/// # Errors
/// [`SignError`].
pub fn sign_commit(
    settings: &Settings,
    hash: HashKind,
    commit: &mut Commit,
    key: Option<&str>,
    ident: &str,
    said: &mut Vec<Diagnostic>,
) -> Result<(), SignError> {
    let key = signing_key(settings, key, ident, said)?;
    let value = sign_buffer(settings, &commit.serialize(), &key, said)?;
    add_commit_signature(commit, hash, value);
    Ok(())
}

/// Adds the signature `value` (trailing newlines dropped) to `commit` as
/// its `gpgsig` (or `gpgsig-sha256`) header.
pub fn add_commit_signature(commit: &mut Commit, hash: HashKind, mut value: Vec<u8>) {
    while value.last() == Some(&b'\n') {
        value.pop();
    }
    let name: &[u8] = match hash {
        HashKind::Sha256 => b"gpgsig-sha256",
        _ => b"gpgsig",
    };
    commit.block_mut().headers.push(Header::new(name, value));
}
