// SPDX-License-Identifier: MIT
//! When to colour output and with which colours
//! (Documentation/config/color.adoc, `--color[=<when>]`).
//!
//! The setting comes from the command line, else from the command's
//! variable (`color.diff`, `color.branch`, ...), else from `color.ui`,
//! else `auto`. `auto` colours when `TERM` is set and not `dumb`, and
//! stdout is a terminal or goes to a pager (unless `color.pager` is
//! false). Checked against the `git` binary.

use std::io::IsTerminal;

use rgit_config::ConfigSet;
use rgit_config::color::{ColorBool, parse_color, parse_colorbool};
use rgit_options::CallbackError;

use crate::Die;
use crate::messages::config as cmsg;
use crate::messages::pager as msg;

/// Ends a coloured part.
pub const RESET: &str = "\x1b[m";

/// The value of `--color[=<when>]` (`None`: no value) or `--no-color`
/// (`negated`).
pub fn parse_when(arg: Option<&str>, negated: bool) -> Result<ColorBool, CallbackError> {
    if negated {
        return Ok(ColorBool::Never);
    }
    match arg {
        None | Some("always") => Ok(ColorBool::Always),
        Some("never") => Ok(ColorBool::Never),
        Some("auto") => Ok(ColorBool::Auto),
        Some(_) => Err(CallbackError::Error(msg::color_expects("color"))),
    }
}

/// [`parse_when`] for commands that parse their arguments by hand:
/// `Some` for `--color`, `--color=<when>` and `--no-color`.
pub fn parse_arg(arg: &str) -> Option<Result<ColorBool, Die>> {
    let when = match arg {
        "--color" => None,
        "--no-color" => return Some(Ok(ColorBool::Never)),
        _ => Some(arg.strip_prefix("--color=")?),
    };
    Some(parse_when(when, false).map_err(|e| match e {
        CallbackError::Error(m) | CallbackError::Usage(m) | CallbackError::Fatal(m) => {
            Die::Error(m, rgit_options::EXIT_USAGE)
        }
        CallbackError::Silent => Die::Exit(rgit_options::EXIT_USAGE),
    }))
}

/// A colour boolean variable; a value that is none is fatal like in git.
fn colorbool(config: &ConfigSet, key: &str) -> Result<Option<ColorBool>, Die> {
    let Some(e) = config.get(key) else {
        return Ok(None);
    };
    match parse_colorbool(e.value.as_ref().map(|v| v.as_slice())) {
        Some(c) => Ok(Some(c)),
        None => {
            let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
            Err(Die::Fatal(cmsg::bad_boolean(&v, key)))
        }
    }
}

/// Whether `auto` colours stdout now.
pub fn auto(config: &ConfigSet) -> bool {
    match std::env::var_os("TERM") {
        None => return false,
        Some(t) if t == "dumb" => return false,
        Some(_) => {}
    }
    if std::io::stdout().is_terminal() {
        return true;
    }
    crate::pager::in_use() && config.bool("color.pager").ok().flatten().unwrap_or(true)
}

/// Whether to colour stdout: `cli` from `--color`/`--no-color`, else
/// `var` (e.g. `color.diff`), else `color.ui`.
pub fn want(config: &ConfigSet, var: Option<&str>, cli: Option<ColorBool>) -> Result<bool, Die> {
    let setting = match cli {
        Some(c) => c,
        None => {
            let from_var = match var {
                Some(v) => colorbool(config, v)?,
                None => None,
            };
            match from_var {
                Some(c) => c,
                None => colorbool(config, "color.ui")?.unwrap_or(ColorBool::Auto),
            }
        }
    };
    Ok(match setting {
        ColorBool::Always => true,
        ColorBool::Never => false,
        ColorBool::Auto => auto(config),
    })
}

/// Whether to colour messages on stderr for a variable that does not
/// fall back to `color.ui` (`color.push`, `color.transport`, as observed
/// from git): unset or `auto` colours when stderr is a terminal.
pub fn want_stderr(config: &ConfigSet, var: &str) -> bool {
    match colorbool(config, var).ok().flatten() {
        Some(ColorBool::Always) => true,
        Some(ColorBool::Never) => false,
        _ => {
            std::env::var_os("TERM").is_some_and(|t| t != "dumb") && std::io::stderr().is_terminal()
        }
    }
}

/// The colour of slot `key`, or `default` when unset or invalid.
pub fn slot_or(config: &ConfigSet, key: &str, default: &str) -> String {
    config
        .get(key)
        .and_then(|e| e.value.as_ref())
        .and_then(|v| parse_color(&v.to_string()))
        .unwrap_or_else(|| default.to_owned())
}

/// The remote message settings of this command (`color.remote`,
/// `sideband.allowControlCharacters`), set once the configuration is read
/// and used by [`crate::callbacks::remote_progress`].
static REMOTE_COLORS: std::sync::Mutex<Option<rgit_protocol::sideband::RemoteColors>> =
    std::sync::Mutex::new(None);
static ALLOWED_CONTROLS: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(rgit_protocol::sideband::ALLOW_COLOR);

/// Colour remote messages from now on (`None`: no colours).
pub fn set_remote_colors(colors: Option<rgit_protocol::sideband::RemoteColors>) {
    *REMOTE_COLORS.lock().unwrap_or_else(|e| e.into_inner()) = colors;
}

fn set_allowed_controls(allowed: u8) {
    ALLOWED_CONTROLS.store(allowed, std::sync::atomic::Ordering::Relaxed);
}

/// The remote message settings set so far.
pub fn remote_message_settings() -> (Option<rgit_protocol::sideband::RemoteColors>, u8) {
    (
        REMOTE_COLORS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        ALLOWED_CONTROLS.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// The colours of remote messages (`color.remote`, else `color.ui`;
/// `auto` when stderr is a terminal), `None` without colour. Invalid
/// `color.remote.<slot>` values keep the default.
/// `sideband.allowControlCharacters` (or `sideband.<url>.*` for `url`)
/// for remote messages: a comma-separated list of `color`, `cursor`,
/// `erase`, or `true`/`false`.
pub fn set_sideband_controls(config: &ConfigSet, url: Option<&str>) {
    use rgit_protocol::sideband as sb;
    let key = bstr::BStr::new("allowcontrolcharacters");
    let value = url
        .and_then(rgit_config::urlmatch::Url::parse)
        .and_then(|u| {
            rgit_config::urlmatch::best_entries(
                config.entries(),
                bstr::BStr::new("sideband"),
                Some(key),
                &u,
            )
            .into_iter()
            .next()
            .map(|(_, e)| e.value.clone())
        })
        .or_else(|| {
            config
                .get("sideband.allowcontrolcharacters")
                .map(|e| e.value.clone())
        });
    let Some(value) = value else {
        set_allowed_controls(sb::ALLOW_COLOR);
        return;
    };
    let Some(v) = value else {
        // A bare key is `true`.
        set_allowed_controls(sb::ALLOW_ALL);
        return;
    };
    let v = v.to_string().to_ascii_lowercase();
    let mut allowed = 0;
    for word in v.split(',').map(str::trim) {
        allowed |= match word {
            "color" => sb::ALLOW_COLOR,
            "cursor" => sb::ALLOW_CURSOR,
            "erase" => sb::ALLOW_ERASE,
            "false" | "no" | "off" | "0" => 0,
            "true" | "yes" | "on" | "1" => sb::ALLOW_ALL,
            _ => sb::ALLOW_COLOR,
        };
    }
    set_allowed_controls(allowed);
}

pub fn remote_colors(config: &ConfigSet) -> Option<rgit_protocol::sideband::RemoteColors> {
    let setting = match colorbool(config, "color.remote") {
        Ok(Some(c)) => c,
        _ => match colorbool(config, "color.ui") {
            Ok(Some(c)) => c,
            _ => ColorBool::Auto,
        },
    };
    let on = match setting {
        ColorBool::Always => true,
        ColorBool::Never => false,
        ColorBool::Auto => {
            std::env::var_os("TERM").is_some_and(|t| t != "dumb") && std::io::stderr().is_terminal()
        }
    };
    if !on {
        return None;
    }
    let mut colors = rgit_protocol::sideband::RemoteColors::default();
    for (key, slot) in [
        ("color.remote.error", &mut colors.error),
        ("color.remote.warning", &mut colors.warning),
        ("color.remote.hint", &mut colors.hint),
        ("color.remote.success", &mut colors.success),
    ] {
        let value = config
            .get(key)
            .and_then(|e| e.value.as_ref())
            .map(|v| v.to_string());
        if let Some(seq) = value.as_deref().and_then(parse_color) {
            *slot = seq.into_bytes();
        }
    }
    Some(colors)
}

/// The escape sequence for the colour slot `key` (e.g.
/// `color.diff.meta`), or `default`. An invalid value is fatal.
pub fn slot(config: &ConfigSet, key: &str, default: &str) -> Result<String, Die> {
    let Some(e) = config.get(key) else {
        return Ok(default.to_owned());
    };
    let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
    match parse_color(&v) {
        Some(seq) => Ok(seq),
        None => {
            eprintln!("error: {}", cmsg::invalid_color(&v));
            Err(Die::Fatal(crate::revisions::unable_to_parse(key, e)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_config::{Origin, Scope, parse_bytes};

    fn set(text: &str) -> ConfigSet {
        parse_bytes(text.as_bytes(), Origin::CommandLine, Scope::Command).unwrap()
    }

    #[test]
    fn when_values() {
        assert_eq!(parse_when(None, false), Ok(ColorBool::Always));
        assert_eq!(parse_when(Some("auto"), false), Ok(ColorBool::Auto));
        assert_eq!(parse_when(Some("never"), false), Ok(ColorBool::Never));
        assert_eq!(parse_when(None, true), Ok(ColorBool::Never));
        assert!(parse_when(Some("true"), false).is_err());
    }

    #[test]
    fn precedence() {
        let c = set("[color]\nui = always\ndiff = never\n");
        assert!(!want(&c, Some("color.diff"), None).unwrap());
        assert!(want(&c, Some("color.branch"), None).unwrap());
        assert!(want(&c, Some("color.diff"), Some(ColorBool::Always)).unwrap());
        assert!(want(&set("[color]\nui = bogus\n"), None, None).is_err());
    }

    #[test]
    fn slots() {
        let c = set("[color \"diff\"]\nmeta = reverse\n");
        assert_eq!(slot(&c, "color.diff.meta", "x").unwrap(), "\x1b[7m");
        assert_eq!(slot(&c, "color.diff.frag", "x").unwrap(), "x");
    }
}
