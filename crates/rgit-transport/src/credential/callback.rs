// SPDX-License-Identifier: MIT
//! The [`Credentials`] callback: where a transport gets a user name and
//! password (or a token) when the server asks for one.
//!
//! The transports never decide on their own how to ask. They take a
//! [`CredentialSource`]: the configured helpers only (the default, never
//! asking anybody), the helpers followed by an askpass program and the
//! terminal as `git` does ([`CredentialSource::Interactive`], the command
//! line), or a callback of the caller.

use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use rgit_config::{ConfigSet, Environment, MapEnv};
use rgit_progress::callback::Sink;

use super::{Credential, CredentialContext, SystemPrompter};
use crate::Result;

/// Asked for a credential when a server wants one, and told whether it
/// worked.
///
/// The [`Credential`] carries what is known about the request
/// (`protocol`, `host`, `path`, a `username` from the URL, the server's
/// `wwwauth[]` headers); [`fill`](Credentials::fill) completes it with
/// `username` and `password`, or with `authtype` and `credential` for a
/// pre-encoded `Authorization` value (set
/// [`capa_authtype.helper`](Credential::capa_authtype) then, as a helper
/// that announces the capability would).
///
/// Called at most once per authentication round of a request, on the
/// thread that runs the transfer.
///
/// ```
/// use rgit_transport::credential::{Credential, Credentials};
///
/// /// Answers every request with a token.
/// struct Token(String);
///
/// impl Credentials for Token {
///     fn fill(&mut self, cred: &mut Credential) -> rgit_transport::Result<()> {
///         cred.username = Some("x-access-token".into());
///         cred.password = Some(self.0.as_str().into());
///         Ok(())
///     }
/// }
///
/// let mut token = Token("secret".into());
/// let mut cred = Credential::new();
/// token.fill(&mut cred).unwrap();
/// assert!(cred.is_complete());
/// ```
pub trait Credentials: Send {
    /// Complete `cred`.
    ///
    /// # Errors
    ///
    /// No credential can be had; the message ends the transfer (git's
    /// `could not read Username for '<url>': terminal prompts disabled`,
    /// for example).
    fn fill(&mut self, cred: &mut Credential) -> Result<()>;

    /// The server accepted `cred` (git's `credential approve`). The
    /// default does nothing.
    fn approve(&mut self, cred: &Credential) {
        let _ = cred;
    }

    /// The server refused `cred` (git's `credential reject`). The default
    /// does nothing.
    fn reject(&mut self, cred: &Credential) {
        let _ = cred;
    }
}

/// A [`Credentials`] callback shared by the connections of an operation.
/// The lock is taken once per authentication round, never on a data path.
pub type SharedCredentials = Arc<Mutex<dyn Credentials>>;

/// `callback` as a [`SharedCredentials`].
pub fn shared(callback: impl Credentials + 'static) -> SharedCredentials {
    Arc::new(Mutex::new(callback))
}

impl Credentials for SharedCredentials {
    fn fill(&mut self, cred: &mut Credential) -> Result<()> {
        self.lock().unwrap_or_else(|e| e.into_inner()).fill(cred)
    }

    fn approve(&mut self, cred: &Credential) {
        self.lock().unwrap_or_else(|e| e.into_inner()).approve(cred);
    }

    fn reject(&mut self, cred: &Credential) {
        self.lock().unwrap_or_else(|e| e.into_inner()).reject(cred);
    }
}

impl<T: Credentials + ?Sized> Credentials for Box<T> {
    fn fill(&mut self, cred: &mut Credential) -> Result<()> {
        (**self).fill(cred)
    }

    fn approve(&mut self, cred: &Credential) {
        (**self).approve(cred);
    }

    fn reject(&mut self, cred: &Credential) {
        (**self).reject(cred);
    }
}

/// Where the credentials of a transfer come from.
#[derive(Clone, Default)]
pub enum CredentialSource {
    /// The configured helpers (`credential.helper`) and nothing else: no
    /// askpass program, no terminal. What they do not supply ends the
    /// request. The default, and the library's.
    #[default]
    Helpers,
    /// The helpers, then an askpass program (`GIT_ASKPASS`,
    /// `core.askPass`, `SSH_ASKPASS`) and the terminal, unless
    /// `GIT_TERMINAL_PROMPT` is false: what `git` does. The command line.
    Interactive,
    /// The caller's callback.
    Callback(SharedCredentials),
}

impl CredentialSource {
    /// The callback for one connection. The helpers read `config`; for
    /// [`Interactive`](CredentialSource::Interactive) the askpass settings
    /// come from `env`. Helpers and askpass programs get `base_env`; their
    /// failures and warnings go to `sink`.
    pub fn credentials(
        &self,
        config: &ConfigSet,
        env: &dyn Environment,
        base_env: &[(OsString, OsString)],
        sink: &Sink,
    ) -> Box<dyn Credentials> {
        match self {
            CredentialSource::Helpers => Box::new(
                HelperCredentials::new(config.clone(), base_env.to_vec(), sink.clone())
                    .with_child_env(env.child_env()),
            ),
            CredentialSource::Interactive => Box::new(
                HelperCredentials::new(config.clone(), base_env.to_vec(), sink.clone())
                    .with_child_env(env.child_env())
                    .with_prompts(env),
            ),
            CredentialSource::Callback(c) => Box::new(Arc::clone(c)),
        }
    }
}

/// The environment variables prompting reads.
const PROMPT_VARS: [&str; 3] = ["GIT_ASKPASS", "SSH_ASKPASS", "GIT_TERMINAL_PROMPT"];

/// The configured credential helpers (`credential.helper`,
/// `credential.<url>.*`), and optionally git's prompts.
///
/// [`fill`](Credentials::fill) asks the helpers in turn
/// ([`Credential::fill`]); [`approve`](Credentials::approve) and
/// [`reject`](Credentials::reject) pass the outcome on to them.
pub struct HelperCredentials {
    config: ConfigSet,
    base_env: Vec<(OsString, OsString)>,
    sink: Sink,
    /// `Some` with the askpass variables: prompt as git does.
    prompts: Option<MapEnv>,
    /// [`HelperCredentials::with_child_env`].
    child_env: rgit_config::ChildEnv,
}

impl HelperCredentials {
    /// The helpers `config` names; nothing is asked. Helpers run with
    /// `base_env` added to their environment; their failures and
    /// configuration warnings go to `sink`.
    ///
    /// ```
    /// use rgit_config::ConfigSet;
    /// use rgit_transport::Sink;
    /// use rgit_transport::credential::{Credential, Credentials, HelperCredentials};
    ///
    /// let mut helpers = HelperCredentials::new(ConfigSet::new(), Vec::new(), Sink::discard());
    /// let mut cred = Credential::new();
    /// cred.protocol = Some("https".into());
    /// cred.host = Some("example.com".into());
    /// // No helper configured, and no prompting: an error.
    /// assert!(helpers.fill(&mut cred).is_err());
    /// ```
    pub fn new(config: ConfigSet, base_env: Vec<(OsString, OsString)>, sink: Sink) -> Self {
        HelperCredentials {
            config,
            base_env,
            sink,
            prompts: None,
            child_env: rgit_config::ChildEnv::inherit(),
        }
    }

    /// Start helpers and askpass programs with `env` (by default they
    /// inherit the environment of the process).
    ///
    /// ```
    /// use rgit_config::{ConfigSet, Environment, MapEnv};
    /// use rgit_transport::Sink;
    /// use rgit_transport::credential::HelperCredentials;
    ///
    /// let env = MapEnv::new([("PATH", "/usr/bin:/bin")]);
    /// let helpers = HelperCredentials::new(ConfigSet::new(), Vec::new(), Sink::discard())
    ///     .with_child_env(env.child_env());
    /// # let _ = helpers;
    /// ```
    #[must_use]
    pub fn with_child_env(mut self, env: rgit_config::ChildEnv) -> Self {
        self.child_env = env;
        self
    }

    /// After the helpers, ask as `git` does: an askpass program, then the
    /// terminal (`/dev/tty`), with `GIT_ASKPASS`, `SSH_ASKPASS` and
    /// `GIT_TERMINAL_PROMPT` taken from `env` now.
    #[must_use]
    pub fn with_prompts(mut self, env: &dyn Environment) -> Self {
        let vars = PROMPT_VARS
            .iter()
            .filter_map(|&name| env.var(name).map(|v| (name, v)));
        self.prompts = Some(MapEnv::new(vars));
        self
    }

    fn run<T>(&self, op: impl FnOnce(&mut CredentialContext<'_>) -> T) -> T {
        let none = MapEnv::default();
        let mut prompter =
            SystemPrompter::new(self.sink.clone()).with_child_env(self.child_env.clone());
        let mut ctx = CredentialContext {
            env: self.prompts.as_ref().unwrap_or(&none),
            config: &self.config,
            child_env: &self.child_env,
            base_env: &self.base_env,
            prompter: match self.prompts {
                Some(_) => Some(&mut prompter),
                None => None,
            },
            sink: &self.sink,
        };
        op(&mut ctx)
    }
}

impl Credentials for HelperCredentials {
    fn fill(&mut self, cred: &mut Credential) -> Result<()> {
        self.run(|ctx| cred.fill(ctx))
    }

    fn approve(&mut self, cred: &Credential) {
        let mut c = cred.clone();
        let _ = self.run(|ctx| c.approve(ctx));
    }

    fn reject(&mut self, cred: &Credential) {
        let mut c = cred.clone();
        let _ = self.run(|ctx| c.reject(ctx));
    }
}
