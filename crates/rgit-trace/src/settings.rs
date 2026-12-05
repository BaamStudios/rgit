// SPDX-License-Identifier: MIT
//! Where the tracing facility reads its settings.
//!
//! Tracing is a facility of the process (ADR 0005, "No process-wide
//! state"): its keys are statics and its output goes to targets of the
//! process. What it does not do is read the environment on its own. The
//! program decides once, before the first trace call, where the
//! `GIT_TRACE*`, `GIT_TRACE2*`, `GIT_TRACE_REDACT`, `GIT_TRACE_CURL_NO_DATA`
//! and `GIT_CURL_VERBOSE` settings come from:
//!
//! * nothing configured (the default for a library host): every setting is
//!   unset, so all tracing is off;
//! * [`TraceSettings::Environment`]: the process environment, read when a
//!   setting is first needed (the `rgit` command line);
//! * [`TraceSettings::Vars`]: a fixed list given by the host.
//!
//! Settings are read lazily, when a trace key or switch is first used, so
//! a target that cannot be opened is reported (and a trace file created)
//! only by a program that traces through that key.

use std::ffi::OsString;
use std::sync::OnceLock;

/// The source of the trace settings, given to [`configure`]. Without a
/// configuration every setting is unset and all tracing is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceSettings {
    /// Read each setting from the process environment when it is first
    /// needed.
    Environment,
    /// Exactly these settings (variable name, value); every other one is
    /// unset.
    Vars(Vec<(String, OsString)>),
}

static SETTINGS: OnceLock<TraceSettings> = OnceLock::new();

/// Sets where tracing reads its settings. Call it once, before the first
/// trace call: a key that was already used keeps the setting it read
/// (unset, if nothing was configured then).
///
/// # Errors
///
/// Returns `settings` back if the settings were already configured; the
/// first configuration stays.
///
/// ```
/// use std::ffi::OsString;
/// use rgit_trace::TraceSettings;
///
/// // A host that wants packet traces in a file, whatever its environment says.
/// rgit_trace::configure(TraceSettings::Vars(vec![(
///     "GIT_TRACE_PACKET".to_string(),
///     OsString::from("/tmp/packets.trace"),
/// )]))
/// .expect("configured once");
/// assert_eq!(
///     rgit_trace::setting("GIT_TRACE_PACKET"),
///     Some(OsString::from("/tmp/packets.trace"))
/// );
/// assert_eq!(rgit_trace::setting("GIT_TRACE"), None);
/// ```
pub fn configure(settings: TraceSettings) -> Result<(), TraceSettings> {
    SETTINGS.set(settings)
}

/// Reads the trace settings from the process environment, as `git` does.
/// For the command line; shorthand for
/// `configure(TraceSettings::Environment)`, ignoring an earlier
/// configuration.
pub fn configure_from_env() {
    let _ = configure(TraceSettings::Environment);
}

/// The value of the trace setting `name` (for example `GIT_TRACE` or
/// `GIT_TRACE_REDACT`) from the configured source, `None` when it is unset
/// or nothing was configured.
///
/// Meant for the crates that produce trace output; they call it once per
/// key or switch, not per traced event.
pub fn setting(name: &str) -> Option<OsString> {
    match SETTINGS.get()? {
        TraceSettings::Environment => std::env::var_os(name),
        TraceSettings::Vars(vars) => vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()),
    }
}
