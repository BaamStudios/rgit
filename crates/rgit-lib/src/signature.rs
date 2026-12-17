// SPDX-License-Identifier: MIT
//! Signatures of commits and tags (ADR 0005, step 6, #728):
//! [`Repository::verify_commit`] and [`Repository::verify_tag`], what
//! `git verify-commit`, `git verify-tag` and `%G?` report.
//!
//! The check is done by the code the command line uses
//! (`rgit_porcelain::signature`): the configured program (`gpg`, `gpgsm`
//! or `ssh-keygen`, `gpg.<format>.program`) is run on the signed payload.

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_porcelain::signature::{self as porcelain, Check, Settings};

use crate::{Error, Repository, Result};

/// The verdict on a signature: the letters of `%G?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignatureStatus {
    /// `G`: a good signature by a trusted key.
    Good,
    /// `U`: a good signature, the validity of the key is unknown.
    GoodUntrusted,
    /// `B`: a bad signature.
    Bad,
    /// `X`: a good signature that has expired.
    ExpiredSignature,
    /// `Y`: a good signature made by a key that has expired.
    ExpiredKey,
    /// `R`: a good signature made by a revoked key.
    RevokedKey,
    /// `E`: the signature cannot be checked (a missing key, a program that
    /// cannot be run, more than one signature).
    CannotCheck,
    /// `N`: the object is not signed.
    Unsigned,
}

impl SignatureStatus {
    fn from_letter(letter: u8) -> SignatureStatus {
        match letter {
            b'G' => SignatureStatus::Good,
            b'U' => SignatureStatus::GoodUntrusted,
            b'B' => SignatureStatus::Bad,
            b'X' => SignatureStatus::ExpiredSignature,
            b'Y' => SignatureStatus::ExpiredKey,
            b'R' => SignatureStatus::RevokedKey,
            b'E' => SignatureStatus::CannotCheck,
            _ => SignatureStatus::Unsigned,
        }
    }

    /// The letter `%G?` shows.
    ///
    /// ```
    /// assert_eq!(rgit::SignatureStatus::Unsigned.letter(), 'N');
    /// ```
    #[must_use]
    pub fn letter(self) -> char {
        match self {
            SignatureStatus::Good => 'G',
            SignatureStatus::GoodUntrusted => 'U',
            SignatureStatus::Bad => 'B',
            SignatureStatus::ExpiredSignature => 'X',
            SignatureStatus::ExpiredKey => 'Y',
            SignatureStatus::RevokedKey => 'R',
            SignatureStatus::CannotCheck => 'E',
            SignatureStatus::Unsigned => 'N',
        }
    }
}

/// How far the key of a signature is trusted (`%GT`,
/// `gpg.minTrustLevel`), in increasing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[non_exhaustive]
pub enum TrustLevel {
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

impl TrustLevel {
    fn from_porcelain(t: porcelain::Trust) -> TrustLevel {
        match t {
            porcelain::Trust::Undefined => TrustLevel::Undefined,
            porcelain::Trust::Never => TrustLevel::Never,
            porcelain::Trust::Marginal => TrustLevel::Marginal,
            porcelain::Trust::Fully => TrustLevel::Fully,
            porcelain::Trust::Ultimate => TrustLevel::Ultimate,
        }
    }
}

/// The result of [`Repository::verify_commit`] and
/// [`Repository::verify_tag`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignatureCheck {
    /// The verdict (`%G?`).
    pub status: SignatureStatus,
    /// The trust level of the key (`%GT`).
    pub trust: TrustLevel,
    /// The key (`%GK`).
    pub key: Option<String>,
    /// The signer (`%GS`).
    pub signer: Option<String>,
    /// The fingerprint of the key (`%GF`).
    pub fingerprint: Option<String>,
    /// The fingerprint of the primary key (`%GP`).
    pub primary_key_fingerprint: Option<String>,
    /// The text of the program for the user (`%GG`, what `git
    /// verify-commit` prints).
    pub output: BString,
    /// The status lines of the program (`git verify-commit --raw`).
    pub raw_output: BString,
    /// The signed payload: the object without its signature (`git
    /// verify-commit -v`). Empty when the object is not signed.
    pub payload: BString,
    good: bool,
}

impl SignatureCheck {
    fn new(check: Check, min: porcelain::Trust, payload: Vec<u8>) -> SignatureCheck {
        SignatureCheck {
            good: check.good(min),
            status: SignatureStatus::from_letter(check.result),
            trust: TrustLevel::from_porcelain(check.trust),
            key: check.key,
            signer: check.signer,
            fingerprint: check.fingerprint,
            primary_key_fingerprint: check.primary_key_fingerprint,
            output: check.output.into(),
            raw_output: check.status.into(),
            payload: payload.into(),
        }
    }

    /// Whether `git verify-commit` / `git verify-tag` accept the
    /// signature: the program verified it, the status is good (`G`, `U`,
    /// or `Y`), and the key is trusted at least as far as
    /// `gpg.minTrustLevel` asks.
    #[must_use]
    pub fn is_good(&self) -> bool {
        self.good
    }
}

/// The format of a signature, read from its armor line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignatureFormat {
    /// OpenPGP (`-----BEGIN PGP SIGNATURE-----`, also `PGP MESSAGE`).
    OpenPgp,
    /// SSH (`-----BEGIN SSH SIGNATURE-----`).
    Ssh,
    /// X.509 / CMS (`-----BEGIN SIGNED MESSAGE-----`).
    X509,
    /// None of the armor lines above. `git verify-commit` treats this as
    /// OpenPGP; the caller decides what to do.
    Unknown,
}

impl SignatureFormat {
    /// Detect the format from the first line of an armored signature,
    /// the way the command line does.
    ///
    /// ```
    /// use rgit::SignatureFormat;
    /// assert_eq!(
    ///     SignatureFormat::detect(b"-----BEGIN SSH SIGNATURE-----\n"),
    ///     SignatureFormat::Ssh
    /// );
    /// assert_eq!(SignatureFormat::detect(b"junk"), SignatureFormat::Unknown);
    /// ```
    #[must_use]
    pub fn detect(signature: &[u8]) -> SignatureFormat {
        match porcelain::Format::of_signature(signature) {
            Some(porcelain::Format::OpenPgp) => SignatureFormat::OpenPgp,
            Some(porcelain::Format::Ssh) => SignatureFormat::Ssh,
            Some(porcelain::Format::X509) => SignatureFormat::X509,
            None => SignatureFormat::Unknown,
        }
    }
}

/// A signature and the exact bytes it signs, for verifying with an own key
/// store (no program is run). See [`Repository::commit_signature`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignedPayload {
    format: SignatureFormat,
    signature: Vec<u8>,
    payload: Vec<u8>,
}

impl SignedPayload {
    pub(crate) fn new(signed: (Vec<u8>, Vec<u8>)) -> SignedPayload {
        let (payload, signature) = signed;
        SignedPayload {
            format: SignatureFormat::detect(&signature),
            signature,
            payload,
        }
    }

    /// The format of the signature.
    #[must_use]
    pub fn format(&self) -> SignatureFormat {
        self.format
    }

    /// The armored signature, ending in a newline (what `git` writes to the
    /// signature file for the verifying program).
    #[must_use]
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    /// The signed bytes: the object without its signature.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Take the signature and the payload apart.
    #[must_use]
    pub fn into_parts(self) -> (Vec<u8>, Vec<u8>) {
        (self.signature, self.payload)
    }
}

impl Repository {
    /// The signature of commit `id` and the bytes it signs, or `None` when
    /// the commit is not signed. Reads the object only: no program is run,
    /// no configuration is read.
    ///
    /// The header that matches the repository's hash is used: `gpgsig` in a
    /// SHA-1 repository, `gpgsig-sha256` in a SHA-256 one; a commit that only
    /// has the other header counts as unsigned. The payload is the raw
    /// commit without both headers (continuation lines included), the
    /// message kept byte for byte. The signature is the header value with
    /// the one leading space of each continuation line removed.
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`], [`Error::Corrupt`] when `id` is not a
    /// commit.
    pub fn commit_signature(&self, id: &ObjectId) -> Result<Option<SignedPayload>> {
        let data = self.read_kind(id, ObjectKind::Commit)?;
        Ok(porcelain::commit_signature(self.object_format(), &data).map(SignedPayload::new))
    }

    /// The signature of the annotated tag `id` and the bytes it signs, or
    /// `None` when the tag is not signed. The signature is the trailing
    /// armor block of the message; the payload is everything before it.
    /// See [`Repository::commit_signature`].
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`], [`Error::Corrupt`] when `id` is not an
    /// annotated tag.
    pub fn tag_signature(&self, id: &ObjectId) -> Result<Option<SignedPayload>> {
        let data = self.read_kind(id, ObjectKind::Tag)?;
        Ok(porcelain::tag_signature(&data).map(SignedPayload::new))
    }

    /// Check the signature of commit `id` (`git verify-commit`).
    ///
    /// An unsigned commit is not an error: its status is
    /// [`SignatureStatus::Unsigned`] and [`SignatureCheck::is_good`] is
    /// false. What git prints while checking (a program that cannot be
    /// started, a missing revocation file) goes to
    /// [`Repository::take_diagnostics`].
    ///
    /// The program's standard input is written from a helper thread; a
    /// program that exits without reading it raises SIGPIPE, which Rust
    /// programs ignore by default.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q"]);
    /// # run(&["-c", "user.name=A", "-c", "user.email=a@e", "commit", "-q",
    /// #       "--allow-empty", "-m", "one"]);
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let check = repo.verify_commit(&head)?;
    /// assert_eq!(check.status, rgit::SignatureStatus::Unsigned);
    /// assert!(!check.is_good());
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`], [`Error::Corrupt`] when `id` is not a
    /// commit, [`Error::Config`] for an invalid `gpg.format` or
    /// `gpg.minTrustLevel`.
    pub fn verify_commit(&self, id: &ObjectId) -> Result<SignatureCheck> {
        let data = self.read_kind(id, ObjectKind::Commit)?;
        let signed = porcelain::commit_signature(self.object_format(), &data);
        self.verify(signed)
    }

    /// Check the signature of the annotated tag `id` (`git verify-tag`).
    /// See [`Repository::verify_commit`].
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`], [`Error::Corrupt`] when `id` is not an
    /// annotated tag, [`Error::Config`] for an invalid `gpg.format` or
    /// `gpg.minTrustLevel`.
    pub fn verify_tag(&self, id: &ObjectId) -> Result<SignatureCheck> {
        let data = self.read_kind(id, ObjectKind::Tag)?;
        self.verify(porcelain::tag_signature(&data))
    }

    fn verify(&self, signed: Option<(Vec<u8>, Vec<u8>)>) -> Result<SignatureCheck> {
        let mut settings = Settings::from_config(&self.config, &*self.env)
            .map_err(|b| Error::Config { message: b.message })?;
        // Programs run where git runs them: at the top of the work tree.
        settings.program_dir = Some(self.work_dir().unwrap_or(self.git_dir()).to_path_buf());
        let min = settings.min_trust_or(porcelain::Trust::Undefined);
        let Some((payload, signature)) = signed else {
            return Ok(SignatureCheck::new(Check::default(), min, Vec::new()));
        };
        let dates = rgit_date::DateContext::from_vars(|name| self.env.var(name));
        let mut check = porcelain::check(&settings, &dates, &payload, &signature);
        self.push_diagnostics(
            std::mem::take(&mut check.diagnostics)
                .into_iter()
                .map(crate::branch::diagnostic),
        );
        Ok(SignatureCheck::new(check, min, payload))
    }
}
