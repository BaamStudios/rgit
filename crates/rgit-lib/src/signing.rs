// SPDX-License-Identifier: MIT
//! Signing with the configured programs (`gpg`, `gpgsm`, `ssh-keygen`)
//! for [`CommitOptions::sign_with_key`](crate::CommitOptions::sign_with_key),
//! [`CommitOptions::config_signing`](crate::CommitOptions::config_signing)
//! and [`TagOptions::sign_with_key`](crate::TagOptions::sign_with_key):
//! `rgit_porcelain::signing`, the code of `rgit commit -S` and `rgit tag
//! -s`, with the settings of the handle (`gpg.format`, `gpg.program`,
//! `user.signingKey`, `gpg.ssh.defaultKeyCommand`).

use std::cell::RefCell;

use rgit_porcelain::signature::Settings;
use rgit_porcelain::signing::SignError;

use crate::error::Diagnostic;
use crate::{Error, Repository, Result};

/// Signs payloads with the programs of the configuration.
pub(crate) struct ProgramSigner {
    settings: Settings,
    key: Option<String>,
    ident: String,
    /// Why the last signature failed, for [`ProgramSigner::error`].
    failure: std::sync::Mutex<Option<SignError>>,
}

impl ProgramSigner {
    /// The signature of `payload`; on failure `Err` with an empty text
    /// (the reason is kept for [`ProgramSigner::error`]).
    pub(crate) fn sign(&self, payload: &[u8]) -> std::result::Result<Vec<u8>, String> {
        let mut said = Vec::new();
        let done = rgit_porcelain::signing::signing_key(
            &self.settings,
            self.key.as_deref(),
            &self.ident,
            &mut said,
        )
        .and_then(|key| {
            rgit_porcelain::signing::sign_buffer(&self.settings, payload, &key, &mut said)
        });
        done.map_err(|e| {
            *self
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e);
            String::new()
        })
    }

    /// Whether a signature failed.
    pub(crate) fn failed(&self) -> bool {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// The error for a failed signature: `failed` (git's message of the
    /// command, `failed to write commit object`) after what the program
    /// said; a missing setting is [`Error::Config`]. `None` when no
    /// signature failed.
    pub(crate) fn error(&self, failed: &str) -> Option<Error> {
        let diagnostics = |said: Vec<rgit_porcelain::Diagnostic>| -> Vec<Diagnostic> {
            said.into_iter().map(crate::branch::diagnostic).collect()
        };
        Some(
            match self
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()?
            {
                SignError::Failed(said) => Error::Refused {
                    message: failed.to_owned(),
                    diagnostics: diagnostics(said),
                },
                SignError::Fatal(text, _) => Error::Config { message: text },
            },
        )
    }
}

impl Repository {
    /// A signer with the settings of the configuration; `key` is
    /// `-S<key>` (`None`: `user.signingKey`, else `ident`).
    pub(crate) fn program_signer(
        &self,
        key: Option<String>,
        ident: String,
    ) -> Result<ProgramSigner> {
        let mut settings = Settings::from_config(&self.config, &*self.env)
            .map_err(|b| Error::Config { message: b.message })?;
        // Programs run where git runs them: at the top of the work tree.
        settings.program_dir = Some(self.work_dir().unwrap_or(self.git_dir()).to_path_buf());
        Ok(ProgramSigner {
            settings,
            key,
            ident,
            failure: std::sync::Mutex::new(None),
        })
    }
}
