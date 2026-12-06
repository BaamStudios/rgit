# Credentials

A server that wants a user name and a password (or a token) gets them from
a **`Credentials` callback**. The library never asks anybody on its own:
without a callback only the credential helpers configured with
`credential.helper` are asked, never the terminal and never an askpass
program (ADR 0005, "Callbacks"; #732). The `rgit` command passes a
callback that does what `git` does: helpers, then `GIT_ASKPASS` /
`core.askPass` / `SSH_ASKPASS`, then the terminal unless
`GIT_TERMINAL_PROMPT` is false.

| Task | API |
|---|---|
| Ask the repository's helpers for the credential of a URL (`git credential fill`) | `Repository::fill_credential(url)` |
| Tell the helpers a credential worked / was refused (`approve` / `reject`) | `Repository::approve_credential(&cred)`, `Repository::reject_credential(&cred)` |
| Supply credentials from the program (a token store, a secrets service) | implement `rgit::Credentials` |
| Fall back to the configured helpers inside a callback | `Repository::credential_helpers()` (a `HelperCredentials`) |

## The callback

```rust,ignore
pub trait Credentials: Send {
    /// Complete `cred`: `username` and `password`, or `authtype` and
    /// `credential` for a pre-encoded `Authorization` value.
    fn fill(&mut self, cred: &mut Credential) -> Result<(), CredentialError>;
    /// The server accepted `cred` (default: nothing).
    fn approve(&mut self, cred: &Credential) {}
    /// The server refused `cred` (default: nothing).
    fn reject(&mut self, cred: &Credential) {}
}
```

`Credential` holds the attributes of git's credential helper protocol
(`gitcredentials(7)`): `protocol`, `host` (with port), `path`, `username`,
`password`, the server's `wwwauth[]` headers, and for helpers that know
the `authtype` capability `authtype` and `credential`. All values are byte
strings (`BString`). `fill` is called at most once per authentication
round, on the thread that runs the transfer; returning an error ends the
transfer with that message (git's text for the case is `could not read
Username for '<url>': terminal prompts disabled`).

A token for one host and the configured helpers for every other:

```rust
use rgit::{Credential, CredentialError, Credentials, HelperCredentials};

struct Token {
    token: String,
    helpers: HelperCredentials,
}

impl Credentials for Token {
    fn fill(&mut self, cred: &mut Credential) -> Result<(), CredentialError> {
        if cred.host.as_ref().is_some_and(|h| h == "git.example.com") {
            cred.username = Some("x-access-token".into());
            cred.password = Some(self.token.as_str().into());
            return Ok(());
        }
        self.helpers.fill(cred)
    }

    fn reject(&mut self, cred: &Credential) {
        // A refused token: tell whoever issued it, then the helpers.
        self.helpers.reject(cred);
    }
}

fn callback(repo: &rgit::Repository, token: String) -> Token {
    Token { token, helpers: repo.credential_helpers() }
}
```

A pre-encoded value (`Authorization: Bearer <token>`) is given as
`authtype` and `credential`; set `cred.capa_authtype.helper = true` as
well, as a helper that announces the capability would, or the transport
ignores the two.

## Asking the helpers directly

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::OpenOptions::isolated().open("/srv/checkout")?;
let cred = repo.fill_credential("https://git.example.com/project.git")?;
// ... use it; when the server accepted it:
repo.approve_credential(&cred)?;
# Ok(())
# }
```

`fill_credential` reads `credential.helper`, `credential.username`,
`credential.useHttpPath` and the `credential.<url>.*` sections of the
repository's configuration and runs the helpers in order until one
supplies a complete credential. A helper that cannot be started, or a
`credential.<url>` that cannot be parsed, is reported through
`Repository::take_diagnostics` with git's text. If no helper answers, the
call fails with `Error::Credential` (exit code 128) instead of prompting.

Helpers are programs, run like git runs them: `credential.helper = store`
runs `git credential-store`, an absolute path runs that program, and a
value starting with `!` is a shell snippet. They get the environment of
the handle (`OpenOptions::environment`, `env_var`, `env_remove`; the
process environment for `OpenOptions::new()`).

## In the plumbing

The trait and its implementations live in
`rgit_transport::credential` (`Credentials`, `HelperCredentials`,
`CredentialSource`). Transports take a `CredentialSource` in their settings
(`rgit_transport::Settings::credentials`,
`rgit_fetch::ConnectSettings::credentials`):

| `CredentialSource` | Who uses it | What happens |
|---|---|---|
| `Helpers` (default) | the library | the configured helpers only |
| `Interactive` | the `rgit` command | helpers, askpass, terminal (`/dev/tty`), as git |
| `Callback(SharedCredentials)` | a program | the program's callback |

The command line's behaviour is unchanged by the callback: it passes
`Interactive` everywhere it connects, so `GIT_ASKPASS`, `core.askPass`,
`SSH_ASKPASS` and `GIT_TERMINAL_PROMPT` work as before. The callback is
asked once per connection setup or authentication round, never on the
data path, so the indirection costs nothing measurable.
