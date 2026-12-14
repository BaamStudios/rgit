// SPDX-License-Identifier: MIT
//! Verifying the signatures of commits and tags (#51, #728) by driving
//! the external programs: `gpg` (OpenPGP), `gpgsm` (X.509) and
//! `ssh-keygen` (SSH). Signing stays with the command line (it needs the
//! terminal for passphrases); both read the `gpg.*` settings here.
//!
//! Observed with the `git` binary and stub programs:
//!
//! - OpenPGP: `gpg --keyid-format=long --status-fd=1 --verify <sigfile> -`
//!   with the payload on standard input; X.509 the same without
//!   `--keyid-format`. The status lines (standard output) give the result,
//!   standard error is the text shown to the user. The verification
//!   succeeds when the program exits with 0 and reported `GOODSIG` (or
//!   `EXPKEYSIG`).
//! - SSH: `ssh-keygen -Y find-principals -f <allowedSignersFile> -s
//!   <sigfile>` names the principals of the key; each is tried with `-Y
//!   verify -n git -f <file> -I <principal> -s <sigfile>` (plus `-r
//!   <revocationFile>`) until one succeeds. Without a principal, `-Y
//!   check-novalidate -n git -s <sigfile>` checks the signature alone (an
//!   untrusted result that never verifies). Every call gets
//!   `-Overify-time=<local YYYYMMDDHHMMSS>` of the payload's committer or
//!   tagger date.
//!
//! The results are the `%G?` letters: `G` good, `U` good with unknown
//! validity, `B` bad, `X` expired signature, `Y` expired key, `R` revoked
//! key, `E` cannot be checked, `N` no signature.
//!
//! Nothing here prints: what git writes to standard error while checking
//! (a program that cannot be started, a missing revocation file) is in
//! [`Check::diagnostics`]. The programs' standard input is written from a
//! helper thread; a program that exits without reading it raises SIGPIPE
//! in a process that does not ignore it (the command line ignores it
//! around these calls, Rust programs do by default).
//!
//! ```
//! use rgit_porcelain::signature::{Check, Trust, commit_signature};
//! use rgit_hash::HashKind;
//!
//! let raw = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
//!             author A <a@e> 1 +0000\ncommitter A <a@e> 1 +0000\n\nunsigned\n";
//! assert!(commit_signature(HashKind::Sha1, raw).is_none());
//! assert!(!Check::default().good(Trust::Undefined));
//! ```

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use rgit_config::{ConfigSet, Entry, Environment};
use rgit_date::DateContext;
use rgit_hash::HashKind;

use crate::Diagnostic;
use crate::messages::signing as msg;

/// The signature formats (`gpg.format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// OpenPGP (`gpg`).
    OpenPgp,
    /// X.509 (`gpgsm`).
    X509,
    /// SSH (`ssh-keygen`).
    Ssh,
}

impl Format {
    /// The program used when none is configured.
    #[must_use]
    pub fn default_program(self) -> &'static str {
        match self {
            Format::OpenPgp => "gpg",
            Format::X509 => "gpgsm",
            Format::Ssh => "ssh-keygen",
        }
    }

    /// The format of an armoured signature, from its first line.
    #[must_use]
    pub fn of_signature(sig: &[u8]) -> Option<Format> {
        const MARKERS: &[(&[u8], Format)] = &[
            (b"-----BEGIN PGP SIGNATURE-----", Format::OpenPgp),
            (b"-----BEGIN PGP MESSAGE-----", Format::OpenPgp),
            (b"-----BEGIN SIGNED MESSAGE-----", Format::X509),
            (b"-----BEGIN SSH SIGNATURE-----", Format::Ssh),
        ];
        MARKERS
            .iter()
            .find(|(m, _)| sig.starts_with(m))
            .map(|&(_, f)| f)
    }
}

/// Trust levels, in increasing order (`gpg.minTrustLevel`, `%GT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Trust {
    /// `undefined`
    #[default]
    Undefined,
    /// `never`
    Never,
    /// `marginal`
    Marginal,
    /// `fully`
    Fully,
    /// `ultimate`
    Ultimate,
}

impl Trust {
    /// The name of the level (`%GT`, `gpg.minTrustLevel`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Trust::Undefined => "undefined",
            Trust::Never => "never",
            Trust::Marginal => "marginal",
            Trust::Fully => "fully",
            Trust::Ultimate => "ultimate",
        }
    }

    /// The level named `s` (case does not matter).
    #[must_use]
    pub fn parse(s: &str) -> Option<Trust> {
        [
            Trust::Undefined,
            Trust::Never,
            Trust::Marginal,
            Trust::Fully,
            Trust::Ultimate,
        ]
        .into_iter()
        .find(|t| t.name().eq_ignore_ascii_case(s))
    }
}

/// The `gpg.*` settings (and `user.signingKey`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Settings {
    /// `gpg.format`.
    pub format: Format,
    /// `gpg.<format>.program` (and `gpg.program` for OpenPGP), by format.
    programs: [Option<String>; 3],
    /// `user.signingKey`.
    pub signing_key: Option<String>,
    /// `gpg.minTrustLevel`, when set.
    pub min_trust: Option<Trust>,
    /// `gpg.ssh.defaultKeyCommand`.
    pub default_key_command: Option<String>,
    /// `gpg.ssh.allowedSignersFile`.
    pub allowed_signers: Option<PathBuf>,
    /// `gpg.ssh.revocationFile`.
    pub revocation_file: Option<PathBuf>,
    /// Where temporary files for the programs go (`TMPDIR`).
    pub temp_dir: PathBuf,
    /// The directory the programs run in (a relative `gpg.program` is
    /// found from there); `None`: the current directory of the process.
    pub program_dir: Option<PathBuf>,
    /// `$HOME`, for `~/` in program names.
    home: Option<String>,
    /// The environment the programs start from
    /// ([`Environment::child_env`] of the environment the settings were
    /// read with).
    pub child_env: rgit_config::ChildEnv,
}

/// A `gpg.*` setting whose value is not valid: git prints `error:
/// <message>` and dies naming the entry.
#[derive(Debug)]
pub struct BadSetting<'c> {
    /// The configuration entry.
    pub entry: &'c Entry,
    /// What is wrong with it.
    pub message: String,
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Drops carriage returns before newlines (programs on some systems
/// write CRLF).
#[must_use]
pub fn strip_cr(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for (i, &b) in data.iter().enumerate() {
        if b == b'\r' && data.get(i + 1) == Some(&b'\n') {
            continue;
        }
        out.push(b);
    }
    out
}

/// The temporary directory of `env`: `TMPDIR` (on Windows only when not
/// empty, then `TMP` and `TEMP`), else the system's default.
fn temp_dir(env: &dyn Environment) -> PathBuf {
    let var = |name: &str| env.var(name).filter(|v| !cfg!(windows) || !v.is_empty());
    if cfg!(windows) {
        var("TMPDIR")
            .or_else(|| var("TMP"))
            .or_else(|| var("TEMP"))
            .map_or_else(|| PathBuf::from("C:\\Windows\\Temp"), PathBuf::from)
    } else {
        var("TMPDIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
    }
}

impl Settings {
    /// Reads the settings of `config`; `env` gives `HOME` and `TMPDIR`.
    ///
    /// # Errors
    /// An invalid `gpg.format` or `gpg.minTrustLevel` (fatal in git).
    pub fn from_config<'c>(
        config: &'c ConfigSet,
        env: &dyn Environment,
    ) -> Result<Settings, BadSetting<'c>> {
        let mut s = Settings {
            format: Format::OpenPgp,
            programs: [None, None, None],
            signing_key: None,
            min_trust: None,
            default_key_command: None,
            allowed_signers: None,
            revocation_file: None,
            temp_dir: temp_dir(env),
            program_dir: None,
            home: env.var("HOME").map(|h| h.to_string_lossy().into_owned()),
            child_env: env.child_env(),
        };
        for e in config.entries() {
            let name: &[u8] = e.name.as_ref();
            let value = e.value.as_ref().map(|v| lossy(v.as_ref()));
            match name {
                b"gpg.format" => {
                    let v = value.unwrap_or_default();
                    s.format = match v.as_str() {
                        "openpgp" => Format::OpenPgp,
                        "x509" => Format::X509,
                        "ssh" => Format::Ssh,
                        _ => {
                            return Err(BadSetting {
                                entry: e,
                                message: msg::bad_format(&v),
                            });
                        }
                    };
                }
                b"gpg.mintrustlevel" => {
                    let v = value.unwrap_or_default();
                    match Trust::parse(&v) {
                        Some(t) => s.min_trust = Some(t),
                        None => {
                            return Err(BadSetting {
                                entry: e,
                                message: msg::bad_min_trust(&v),
                            });
                        }
                    }
                }
                b"gpg.program" | b"gpg.openpgp.program" => {
                    s.programs[0] = value.map(|v| s.expand_home(&v));
                }
                b"gpg.x509.program" => s.programs[1] = value.map(|v| s.expand_home(&v)),
                b"gpg.ssh.program" => s.programs[2] = value.map(|v| s.expand_home(&v)),
                b"user.signingkey" => s.signing_key = value,
                b"gpg.ssh.defaultkeycommand" => s.default_key_command = value,
                b"gpg.ssh.allowedsignersfile" => {
                    s.allowed_signers = e.path(env).ok().flatten();
                }
                b"gpg.ssh.revocationfile" => s.revocation_file = e.path(env).ok().flatten(),
                _ => {}
            }
        }
        Ok(s)
    }

    /// `~` and `~/...` relative to `$HOME`.
    #[must_use]
    pub fn expand_home(&self, s: &str) -> String {
        if s == "~" || s.starts_with("~/") {
            if let Some(home) = &self.home {
                return format!("{home}{}", &s[1..]);
            }
        }
        s.to_owned()
    }

    /// The program of `format`.
    #[must_use]
    pub fn program(&self, format: Format) -> String {
        let i = match format {
            Format::OpenPgp => 0,
            Format::X509 => 1,
            Format::Ssh => 2,
        };
        self.programs[i]
            .clone()
            .unwrap_or_else(|| format.default_program().to_owned())
    }

    /// The minimum trust level, `default` when `gpg.minTrustLevel` is
    /// unset (`undefined` for most commands, `marginal` for merges).
    #[must_use]
    pub fn min_trust_or(&self, default: Trust) -> Trust {
        self.min_trust.unwrap_or(default)
    }
}

/// The outcome of a signature check.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Check {
    /// The `%G?` letter.
    pub result: u8,
    /// The trust level of the key (`%GT`).
    pub trust: Trust,
    /// The key (`%GK`).
    pub key: Option<String>,
    /// The signer (`%GS`).
    pub signer: Option<String>,
    /// The fingerprint (`%GF`).
    pub fingerprint: Option<String>,
    /// The fingerprint of the primary key (`%GP`).
    pub primary_key_fingerprint: Option<String>,
    /// The human-readable output of the program.
    pub output: Vec<u8>,
    /// The raw status output (`--raw`); the output for SSH.
    pub status: Vec<u8>,
    /// The program itself accepted the signature.
    pub verified: bool,
    /// The program could not even be asked (no temporary file).
    pub not_run: bool,
    /// What git prints to standard error while checking (`error:` /
    /// `warning:` lines, `cannot exec`).
    pub diagnostics: Vec<Diagnostic>,
}

impl Default for Check {
    fn default() -> Self {
        Check {
            result: b'N',
            trust: Trust::Undefined,
            key: None,
            signer: None,
            fingerprint: None,
            primary_key_fingerprint: None,
            output: Vec::new(),
            status: Vec::new(),
            verified: false,
            not_run: false,
            diagnostics: Vec::new(),
        }
    }
}

impl Check {
    /// The verdict of `verify-commit`, `verify-tag` and `--show-signature`
    /// (the latter for the colour): verified, a good result and at least
    /// trust `min`.
    #[must_use]
    pub fn good(&self, min: Trust) -> bool {
        self.verified && matches!(self.result, b'G' | b'U' | b'Y') && self.trust >= min
    }
}

/// The signed payload and the signature of the raw commit `data`, for
/// the signature header of the repository's hash (`gpgsig` /
/// `gpgsig-sha256`). The payload is the commit without both signature
/// headers; the message is kept byte for byte (even with NULs).
#[must_use]
pub fn commit_signature(hash: HashKind, data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let wanted: &[u8] = match hash {
        HashKind::Sha256 => b"gpgsig-sha256",
        _ => b"gpgsig",
    };
    let mut payload = Vec::with_capacity(data.len());
    let mut sig = Vec::new();
    let mut found = false;
    let mut in_header = true;
    // Inside a signature header: whether it is the wanted one.
    let mut current: Option<bool> = None;
    for line in data.split_inclusive(|&b| b == b'\n') {
        if !in_header {
            payload.extend_from_slice(line);
            continue;
        }
        if line == b"\n" {
            in_header = false;
            payload.extend_from_slice(line);
            continue;
        }
        if let (Some(rest), Some(w)) = (line.strip_prefix(b" "), current) {
            if w {
                sig.extend_from_slice(rest);
            }
            continue;
        }
        let name = line.split(|&b| b == b' ').next().unwrap_or(line);
        if name == b"gpgsig" || name == b"gpgsig-sha256" {
            let w = name == wanted;
            current = Some(w);
            if w && !found {
                found = true;
                sig.extend_from_slice(&line[name.len() + 1..]);
            }
            continue;
        }
        current = None;
        payload.extend_from_slice(line);
    }
    if !found {
        return None;
    }
    if !sig.ends_with(b"\n") {
        sig.push(b'\n');
    }
    Some((payload, sig))
}

/// The signed payload and the signature of the raw tag object `data`.
#[must_use]
pub fn tag_signature(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    // The signature starts at the last line that begins with a marker;
    // header lines never do, so the whole object can be searched.
    let (payload, sig) = rgit_object::split_signature(data);
    let sig = sig?;
    // Signatures over the other hash's form (`gpgsig-sha256` headers) are
    // not part of the payload.
    let mut out = Vec::with_capacity(payload.len());
    let mut in_header = true;
    let mut skipping = false;
    for line in payload.split_inclusive(|&b| b == b'\n') {
        if in_header {
            if line == b"\n" {
                in_header = false;
            } else if skipping && line.starts_with(b" ") {
                continue;
            } else {
                skipping = line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 ");
                if skipping {
                    continue;
                }
            }
        }
        out.extend_from_slice(line);
    }
    Some((out, sig.to_vec()))
}

/// The committer (or tagger) date of a payload, for SSH's verify time.
fn payload_time(payload: &[u8]) -> Option<i64> {
    for line in payload.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        let rest = line
            .strip_prefix(b"committer ")
            .or_else(|| line.strip_prefix(b"tagger "));
        if let Some(rest) = rest {
            let close = rest.iter().rposition(|&b| b == b'>')?;
            let mut fields = rest[close + 1..]
                .split(|&b| b == b' ')
                .filter(|f| !f.is_empty());
            return std::str::from_utf8(fields.next()?).ok()?.parse().ok();
        }
    }
    None
}

/// `YYYYMMDDHHMMSS` in local time.
fn local_stamp(dates: &DateContext, t: i64) -> String {
    stamp(t + rgit_date::tz_to_minutes(dates.local_tz(t)) * 60)
}

/// `YYYYMMDDHHMMSS` of `t` (seconds, already shifted into the zone).
fn stamp(t: i64) -> String {
    let (days, rem) = (t.div_euclid(86400), t.rem_euclid(86400));
    // Days since the epoch to the civil date (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Checks `signature` over `payload`; `dates` gives the local time zone
/// (SSH verifies at the payload's local time).
#[must_use]
pub fn check(settings: &Settings, dates: &DateContext, payload: &[u8], signature: &[u8]) -> Check {
    let format = Format::of_signature(signature).unwrap_or(Format::OpenPgp);
    let program = settings.program(format);
    if format == Format::Ssh {
        return check_ssh(settings, dates, &program, payload, signature);
    }
    let sig_file = match temp_file(&settings.temp_dir, ".git_vtag_tmp", signature) {
        Ok(f) => f,
        Err(e) => {
            return Check {
                not_run: true,
                diagnostics: vec![Diagnostic::error(msg::cannot_create_temp(&e))],
                ..Check::default()
            };
        }
    };
    let path = temp_arg(sig_file.path());
    let mut args = Vec::new();
    if format == Format::OpenPgp {
        args.push("--keyid-format=long");
    }
    args.extend(["--status-fd=1", "--verify", path.as_str(), "-"]);
    let mut diagnostics = Vec::new();
    let (ok, status, output) = run_with(
        settings.program_dir.as_deref(),
        &program,
        &args,
        Some(payload),
        &mut diagnostics,
        &settings.child_env,
    );
    drop(sig_file);
    let mut c = parse_gpg_status(&status);
    c.diagnostics = diagnostics;
    c.verified = ok
        && (contains(&status, b"\n[GNUPG:] GOODSIG ")
            || contains(&status, b"\n[GNUPG:] EXPKEYSIG "));
    c.output = output;
    c.status = status;
    c
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Interprets gpg's / gpgsm's status lines.
fn parse_gpg_status(status: &[u8]) -> Check {
    let mut c = Check::default();
    let mut seen_exclusive = false;
    for line in status.split(|&b| b == b'\n') {
        let Some(rest) = line.strip_prefix(b"[GNUPG:] ") else {
            continue;
        };
        let rest = lossy(rest);
        let (keyword, args) = rest.split_once(' ').unwrap_or((rest.as_str(), ""));
        let letter = match keyword {
            "GOODSIG" => Some(b'G'),
            "BADSIG" => Some(b'B'),
            "EXPSIG" => Some(b'X'),
            "EXPKEYSIG" => Some(b'Y'),
            "REVKEYSIG" => Some(b'R'),
            "ERRSIG" => Some(b'E'),
            _ => None,
        };
        if let Some(letter) = letter {
            if seen_exclusive {
                // More than one signature: cannot be checked.
                return Check {
                    result: b'E',
                    ..Check::default()
                };
            }
            seen_exclusive = true;
            c.result = letter;
            let (key, who) = args.split_once(' ').unwrap_or((args, ""));
            c.key = Some(key.to_owned());
            if letter != b'E' {
                c.signer = Some(who.to_owned());
            }
            continue;
        }
        match keyword {
            "VALIDSIG" => {
                let fields: Vec<&str> = args.split(' ').collect();
                c.fingerprint = fields.first().map(|s| (*s).to_owned());
                if let Some(p) = fields.get(9) {
                    c.primary_key_fingerprint = Some((*p).to_owned());
                }
            }
            "TRUST_UNDEFINED" => c.trust = Trust::Undefined,
            "TRUST_NEVER" => c.trust = Trust::Never,
            "TRUST_MARGINAL" => c.trust = Trust::Marginal,
            "TRUST_FULLY" => c.trust = Trust::Fully,
            "TRUST_ULTIMATE" => c.trust = Trust::Ultimate,
            _ => {}
        }
    }
    if c.result == b'G' && c.trust < Trust::Marginal {
        c.result = b'U';
    }
    c
}

fn check_ssh(
    settings: &Settings,
    dates: &DateContext,
    program: &str,
    payload: &[u8],
    signature: &[u8],
) -> Check {
    let allowed = settings.allowed_signers.as_ref().filter(|p| p.exists());
    let Some(allowed) = allowed else {
        return Check {
            diagnostics: vec![Diagnostic::error(msg::ALLOWED_SIGNERS_NEEDED)],
            ..Check::default()
        };
    };
    let mut diagnostics = Vec::new();
    let allowed = allowed.display().to_string();
    // A missing revocation file is reported for every verification.
    let revocation = |diagnostics: &mut Vec<Diagnostic>| {
        settings.revocation_file.as_ref().and_then(|p| {
            if p.exists() {
                Some(p.display().to_string())
            } else {
                diagnostics.push(Diagnostic::warning(msg::revocation_file_missing(
                    &p.display().to_string(),
                )));
                None
            }
        })
    };
    let sig_file = match temp_file(&settings.temp_dir, ".git_vtag_tmp", signature) {
        Ok(f) => f,
        Err(e) => {
            return Check {
                not_run: true,
                diagnostics: vec![Diagnostic::error(msg::cannot_create_temp(&e))],
                ..Check::default()
            };
        }
    };
    let sig_path = temp_arg(sig_file.path());
    let time = payload_time(payload).map(|t| format!("-Overify-time={}", local_stamp(dates, t)));
    let mut args = vec!["-Y", "find-principals", "-f", &allowed, "-s", &sig_path];
    args.extend(time.as_deref());
    let (found, principals, principals_err) = run_with(
        settings.program_dir.as_deref(),
        program,
        &args,
        None,
        &mut diagnostics,
        &settings.child_env,
    );
    let principals = lossy(&principals);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut verified_as = None;
    let lines: Vec<&str> = principals.lines().filter(|l| !l.is_empty()).collect();
    if found && !lines.is_empty() {
        for principal in lines {
            let mut args = vec![
                "-Y", "verify", "-n", "git", "-f", &allowed, "-I", principal, "-s", &sig_path,
            ];
            args.extend(time.as_deref());
            let revocation = revocation(&mut diagnostics);
            if let Some(r) = &revocation {
                args.extend(["-r", r.as_str()]);
            }
            let (ok, o, e) = run_with(
                settings.program_dir.as_deref(),
                program,
                &args,
                Some(payload),
                &mut diagnostics,
                &settings.child_env,
            );
            out = o;
            err = e;
            if ok {
                verified_as = Some(principal.to_owned());
                break;
            }
        }
    } else {
        let mut args = vec!["-Y", "check-novalidate", "-n", "git", "-s", &sig_path];
        args.extend(time.as_deref());
        let (_, o, e) = run_with(
            settings.program_dir.as_deref(),
            program,
            &args,
            Some(payload),
            &mut diagnostics,
            &settings.child_env,
        );
        out = o;
        err = e;
    }
    drop(sig_file);
    let mut output = strip_cr(&out);
    output.extend_from_slice(&strip_cr(&principals_err));
    output.extend_from_slice(&strip_cr(&err));
    let mut c = Check {
        result: b'B',
        trust: Trust::Never,
        output: output.clone(),
        status: output,
        diagnostics,
        ..Check::default()
    };
    let text = lossy(&out);
    let first = text.lines().next().unwrap_or("");
    let fingerprint = first
        .rfind(" key ")
        .map(|i| first[i + 5..].trim().to_owned());
    if let Some(principal) = verified_as {
        if first.starts_with(msg::SSH_GOOD_PREFIX) {
            c.result = b'G';
            c.trust = Trust::Fully;
            c.signer = Some(principal);
            c.key.clone_from(&fingerprint);
            c.fingerprint = fingerprint;
            c.verified = true;
        }
    } else if first.starts_with(msg::SSH_GOOD_UNTRUSTED_PREFIX) {
        c.result = b'U';
        c.trust = Trust::Undefined;
        c.key.clone_from(&fingerprint);
        c.fingerprint = fingerprint;
    }
    c
}

/// A temporary file in `dir` holding `data`.
///
/// # Errors
/// The text of the system error.
pub fn temp_file(dir: &Path, prefix: &str, data: &[u8]) -> Result<rgit_fs::TempFile, String> {
    let mut f = rgit_fs::TempFile::new_outside_repository(dir, prefix)
        .map_err(|e| rgit_messages::strerror(&e))?;
    f.write_all(data).map_err(|e| rgit_messages::strerror(&e))?;
    f.flush().map_err(|e| rgit_messages::strerror(&e))?;
    Ok(f)
}

/// A temporary file's path as handed to a program: git joins the directory
/// and the name with `/`, also on Windows.
#[must_use]
pub fn temp_arg(path: &Path) -> String {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) if cfg!(windows) => {
            format!("{}/{}", dir.display(), name.to_string_lossy())
        }
        _ => path.display().to_string(),
    }
}

/// Runs `program args...`, feeding `input` (when given) to its standard
/// input, in `dir` (else the current directory): (success, standard
/// output, standard error). A program that cannot be started adds git's `cannot exec` message to `diagnostics`.
///
/// The caller decides about SIGPIPE (see the module documentation).
pub fn run(
    dir: Option<&Path>,
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    diagnostics: &mut Vec<Diagnostic>,
) -> (bool, Vec<u8>, Vec<u8>) {
    run_with(
        dir,
        program,
        args,
        input,
        diagnostics,
        &rgit_config::ChildEnv::inherit(),
    )
}

/// [`run`] with the program started from the environment `env` (a
/// library passes [`crate::Repo::child_env`], [`Settings::child_env`])
/// instead of the one of the process.
///
/// ```
/// # #[cfg(unix)] {
/// use rgit_config::ChildEnv;
/// use rgit_porcelain::signature::run_with;
///
/// let mut env = ChildEnv::empty();
/// env.set("GREETING", "hello");
/// let mut diagnostics = Vec::new();
/// let (ok, out, _) = run_with(None, "/bin/sh", &["-c", "printf %s \"$GREETING\""], None, &mut diagnostics, &env);
/// assert!(ok);
/// assert_eq!(out, b"hello");
/// # }
/// ```
pub fn run_with(
    dir: Option<&Path>,
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    diagnostics: &mut Vec<Diagnostic>,
    env: &rgit_config::ChildEnv,
) -> (bool, Vec<u8>, Vec<u8>) {
    // On Windows a relative program (`./gpg-stub`) is looked up in `dir`,
    // where it runs, not in the current directory of the process.
    let mut command = rgit_fs::spawn::command_with(program, dir, env);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let child = command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            diagnostics.push(msg::cannot_exec(program, &rgit_messages::strerror(&e)));
            return (false, Vec::new(), Vec::new());
        }
    };
    // A program that does not read its input is judged by its exit.
    let writer = match (child.stdin.take(), input) {
        (Some(mut stdin), Some(data)) => {
            let data = data.to_vec();
            Some(std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            }))
        }
        _ => None,
    };
    let out = child.wait_with_output();
    if let Some(w) = writer {
        let _ = w.join();
    }
    match out {
        Ok(o) => (o.status.success(), o.stdout, o.stderr),
        Err(_) => (false, Vec::new(), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_results() {
        let s = b"[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG K1 Name <e>\n\
                  [GNUPG:] VALIDSIG FPR 2026 1 0 4 0 17 2 00 PRIMARY\n\
                  [GNUPG:] TRUST_UNDEFINED 0 pgp\n";
        let c = parse_gpg_status(s);
        assert_eq!(c.result, b'U');
        assert_eq!(c.key.as_deref(), Some("K1"));
        assert_eq!(c.signer.as_deref(), Some("Name <e>"));
        assert_eq!(c.fingerprint.as_deref(), Some("FPR"));
        assert_eq!(c.primary_key_fingerprint.as_deref(), Some("PRIMARY"));
        let c = parse_gpg_status(b"[GNUPG:] GOODSIG K1 N\n[GNUPG:] TRUST_FULLY 0\n");
        assert_eq!((c.result, c.trust), (b'G', Trust::Fully));
        let c = parse_gpg_status(b"[GNUPG:] GOODSIG K1 N\n[GNUPG:] GOODSIG K2 M\n");
        assert_eq!((c.result, c.key), (b'E', None));
        let c = parse_gpg_status(b"[GNUPG:] ERRSIG K1 17 2 00 1 9 F\n");
        assert_eq!(
            (c.result, c.key.as_deref(), c.signer),
            (b'E', Some("K1"), None)
        );
        assert_eq!(parse_gpg_status(b"").result, b'N');
    }

    #[test]
    fn times() {
        let p = b"tree x\ncommitter C <c@e> 1112912653 -0700\n\nmsg\n";
        assert_eq!(payload_time(p), Some(1112912653));
        assert_eq!(payload_time(b"object x\n\ncommitter a <b> 5 +0000\n"), None);
        assert_eq!(stamp(1112912653), "20050407222413");
        assert_eq!(stamp(951782400), "20000229000000");
        assert_eq!(stamp(0), "19700101000000");
    }
}
