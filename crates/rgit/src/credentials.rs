// SPDX-License-Identifier: MIT
//! Credentials (ADR 0005, "Callbacks"; #732): the [`Credentials`]
//! callback, and the repository's credential helpers.
//!
//! The library never asks anybody: without a callback only the helpers
//! configured with `credential.helper` are asked, never the terminal or an
//! askpass program. A program that wants git's prompts passes a callback
//! that asks.

use std::sync::{Arc, Mutex};

use rgit_progress::callback::{Level as SinkLevel, Messages, Sink};
/// The error a [`Credentials`] callback returns: usually
/// `CredentialError::Other(message)`, the message git would print after
/// `fatal: `.
pub use rgit_transport::Error as CredentialError;
use rgit_transport::credential::CredentialContext;
pub use rgit_transport::credential::{Credential, Credentials, HelperCredentials};

use crate::error::{Diagnostic, Level};
use crate::{Error, Repository, Result};

/// Passes the messages of the credential code (a helper that cannot be
/// started, a `credential.<url>` that cannot be parsed) to the
/// repository's diagnostics.
struct ToDiagnostics(Arc<Mutex<Vec<Diagnostic>>>);

impl Messages for ToDiagnostics {
    fn message(&self, level: SinkLevel, text: &str) {
        let level = match level {
            SinkLevel::Fatal | SinkLevel::Error => Level::Error,
            SinkLevel::Hint => Level::Hint,
            _ => Level::Warning,
        };
        if let Ok(mut list) = self.0.lock() {
            list.push(Diagnostic {
                level,
                text: text.trim_end_matches('\n').to_owned(),
            });
        }
    }
}

impl Repository {
    /// A sink whose messages become [`Repository::take_diagnostics`]
    /// (credential helpers, checkout warnings).
    pub(crate) fn credential_sink(&self) -> Sink {
        Sink::new(Arc::new(ToDiagnostics(Arc::clone(&self.diagnostics))))
    }

    fn with_helpers<T>(&self, op: impl FnOnce(&mut CredentialContext<'_>) -> T) -> T {
        let sink = self.credential_sink();
        let env = rgit_config::MapEnv::default();
        let mut ctx = CredentialContext {
            env: &env,
            config: &self.config,
            child_env: &self.repo.child_env,
            base_env: &[],
            prompter: None,
            sink: &sink,
        };
        op(&mut ctx)
    }

    /// The credential helpers of this repository's configuration
    /// (`credential.helper`, `credential.<url>.*`) as a [`Credentials`]
    /// callback: what a transfer uses when the caller gives none. Nothing
    /// is asked beyond the helpers. Their complaints (a helper that cannot
    /// be started) become [`Repository::take_diagnostics`].
    ///
    /// A callback of its own can fall back to it:
    ///
    /// ```no_run
    /// use rgit::{Credential, CredentialError, Credentials, HelperCredentials};
    ///
    /// /// A token for one host, the helpers for the others.
    /// struct Token {
    ///     token: String,
    ///     helpers: HelperCredentials,
    /// }
    ///
    /// impl Credentials for Token {
    ///     fn fill(&mut self, cred: &mut Credential) -> Result<(), CredentialError> {
    ///         if cred.host.as_ref().is_some_and(|h| h == "git.example.com") {
    ///             cred.username = Some("token".into());
    ///             cred.password = Some(self.token.as_str().into());
    ///             return Ok(());
    ///         }
    ///         self.helpers.fill(cred)
    ///     }
    /// }
    ///
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let _callback = Token { token: "secret".into(), helpers: repo.credential_helpers() };
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn credential_helpers(&self) -> HelperCredentials {
        HelperCredentials::new(self.config.clone(), Vec::new(), self.credential_sink())
            .with_child_env(self.repo.child_env.clone())
    }

    /// Ask the credential helpers for the user name and password of `url`
    /// (`git credential fill`, without prompts). A user name or password
    /// in the URL is kept; `credential.<url>.username` supplies a missing
    /// user name.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let cred = repo.fill_credential("https://git.example.com/project.git")?;
    /// println!("user {:?}", cred.username);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Credential`] when the URL cannot be used or no helper
    /// supplies a complete credential (git's `could not read Username for
    /// '<url>': terminal prompts disabled`), or the `credential.*`
    /// configuration is invalid.
    pub fn fill_credential(&self, url: impl AsRef<[u8]>) -> Result<Credential> {
        let mut cred = Credential::new();
        cred.set_url(url.as_ref(), &self.credential_sink())
            .map_err(Error::credential)?;
        self.with_helpers(|ctx| cred.fill(ctx))
            .map_err(Error::credential)?;
        Ok(cred)
    }

    /// Tell the credential helpers that `cred` worked (`git credential
    /// approve`), so that they store it. A credential without user name
    /// and password, or with an expired password, is not passed on.
    ///
    /// # Errors
    ///
    /// [`Error::Credential`] when `cred` has no protocol or host, or the
    /// `credential.*` configuration is invalid.
    pub fn approve_credential(&self, cred: &Credential) -> Result<()> {
        let mut c = cred.clone();
        self.with_helpers(|ctx| c.approve(ctx))
            .map_err(Error::credential)
    }

    /// Tell the credential helpers that `cred` was refused (`git
    /// credential reject`), so that they forget it.
    ///
    /// # Errors
    ///
    /// As [`Repository::approve_credential`].
    pub fn reject_credential(&self, cred: &Credential) -> Result<()> {
        let mut c = cred.clone();
        self.with_helpers(|ctx| c.reject(ctx))
            .map_err(Error::credential)
    }
}

impl Error {
    fn credential(e: rgit_transport::Error) -> Error {
        Error::Credential {
            message: e.to_string(),
        }
    }
}
