// SPDX-License-Identifier: MIT
//! Variables with a value set of their own (not just a boolean or a
//! number), and what git says about a value outside the set.

use rgit_config::{ConfigSet, Entry};

/// How a value is checked.
#[derive(Clone, Copy, Debug)]
pub(crate) enum V {
    AutoSetupRebase,
    CheckStat,
    DiffAlgorithm,
    ColorMoved,
    ColorMovedWs,
    WsErrorHighlight,
    FetchRecurse,
    FetchOutput,
    /// Expiry date of `gc` (no `all`).
    GcExpire,
    /// `gc.reflogExpire`: fatal `failed to parse`.
    ReflogFatal,
    /// Other reflog expiry settings: `is not a valid timestamp`.
    ReflogError,
    PatternType,
    DiffMerges,
    ConflictStyle,
    PackReuse,
    PullFf,
    PullRebase,
    PushDefault,
    PushGpgSign,
    PushRecurse,
    ShowUntracked,
    CredentialsInUrl,
    Column,
    Color,
    HookEvent,
}

pub(crate) struct CRule {
    pub key: &'static str,
    pub cmds: &'static super::Cmds,
    pub v: V,
}

/// A value git does not accept: lines it prints before the `fatal:` one.
pub(crate) struct Fail {
    pub pre: Vec<String>,
    pub fatal: String,
}

fn fatal(msg: String) -> Fail {
    Fail {
        pre: Vec::new(),
        fatal: msg,
    }
}

fn parse_fail(name: &str, e: &Entry, errors: &[String]) -> Fail {
    Fail {
        pre: errors.iter().map(|m| format!("error: {m}")).collect(),
        fatal: crate::revisions::unable_to_parse(name, e),
    }
}

fn bool_of(e: &Entry) -> Option<bool> {
    rgit_config::value::parse_bool(e.value.as_deref().map(|v| v.as_ref()))
}

fn reflog_ok(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let ctx = rgit_date::DateContext::from_env();
    rgit_date::parse_expiry_date(s, &ctx).is_ok() || s.bytes().all(|c| c.is_ascii_digit())
}

/// Check `e` against `v`.
pub(crate) fn check(e: &Entry, v: V, config: &ConfigSet) -> Result<(), Fail> {
    let name = String::from_utf8_lossy(&e.name).into_owned();
    let val = e
        .value
        .as_ref()
        .map(|x| String::from_utf8_lossy(x).into_owned());
    let s = val.as_deref().unwrap_or("");
    let is_bool = bool_of(e).is_some();
    let bad = |errors: &[String]| Err(parse_fail(&name, e, errors));
    // A key without `=` where a string is needed.
    if e.value.is_none()
        && matches!(
            v,
            V::FetchOutput
                | V::ConflictStyle
                | V::AutoSetupRebase
                | V::CheckStat
                | V::DiffAlgorithm
                | V::PushDefault
        )
    {
        return bad(&[format!("missing value for '{name}'")]);
    }
    match v {
        V::AutoSetupRebase => {
            if !["never", "local", "remote", "always"].contains(&s) {
                return bad(&[format!("malformed value for {name}")]);
            }
        }
        V::CheckStat => {
            if !(s.eq_ignore_ascii_case("default") || s.eq_ignore_ascii_case("minimal")) {
                return bad(&[format!("invalid value for '{name}': '{s}'")]);
            }
        }
        V::DiffAlgorithm => {
            let l = s.to_ascii_lowercase();
            if !["default", "myers", "minimal", "patience", "histogram"].contains(&l.as_str()) {
                return bad(&[format!("unknown value for config '{name}': {s}")]);
            }
        }
        V::ColorMoved => {
            let ok = matches!(
                s,
                "no" | "default" | "blocks" | "zebra" | "dimmed-zebra" | "plain"
            ) || is_bool;
            if !ok {
                return bad(&["color moved setting must be one of 'no', 'default', 'blocks', 'zebra', 'dimmed-zebra', 'plain'".to_owned()]);
            }
        }
        V::ColorMovedWs => {
            for tok in s.split(',') {
                let tok = tok.trim();
                if !tok.is_empty()
                    && !matches!(
                        tok,
                        "no" | "ignore-space-change"
                            | "ignore-space-at-eol"
                            | "ignore-all-space"
                            | "allow-indentation-change"
                    )
                {
                    return bad(&[format!(
                        "unknown color-moved-ws mode '{tok}', possible values are 'ignore-space-change', 'ignore-space-at-eol', 'ignore-all-space', 'allow-indentation-change'"
                    )]);
                }
            }
        }
        V::WsErrorHighlight => {
            for tok in s.split([',', ' ']).filter(|t| !t.is_empty()) {
                if !matches!(tok, "none" | "default" | "all" | "old" | "new" | "context") {
                    return bad(&[format!("unknown value for config '{name}': {tok}")]);
                }
            }
        }
        V::FetchRecurse => {
            if val.is_some() && !is_bool && s != "on-demand" {
                return Err(fatal(format!("bad {name} argument: {s}")));
            }
        }
        V::FetchOutput => {
            if !(s.eq_ignore_ascii_case("full") || s.eq_ignore_ascii_case("compact")) {
                return Err(fatal(format!("invalid value for '{name}': '{s}'")));
            }
        }
        V::GcExpire => {
            let ctx = rgit_date::DateContext::from_env();
            if s == "all" || rgit_date::parse_expiry_date(s, &ctx).is_err() {
                return bad(&[format!("Invalid {name}: '{s}'")]);
            }
        }
        V::ReflogFatal => {
            if !reflog_ok(s) {
                return Err(fatal(format!("failed to parse '{name}' value '{s}'")));
            }
        }
        V::ReflogError => {
            if !reflog_ok(s) {
                return bad(&[format!("'{s}' for '{name}' is not a valid timestamp")]);
            }
        }
        V::PatternType => {
            if !matches!(s, "default" | "basic" | "extended" | "fixed" | "perl") {
                return Err(fatal(format!("bad {name} argument: {s}")));
            }
        }
        V::DiffMerges => {
            if !matches!(
                s,
                "off"
                    | "none"
                    | "on"
                    | "first-parent"
                    | "1"
                    | "separate"
                    | "c"
                    | "combined"
                    | "cc"
                    | "dense-combined"
                    | "m"
                    | "remerge"
            ) {
                return bad(&[]);
            }
        }
        V::ConflictStyle => {
            let l = s.to_ascii_lowercase();
            if !matches!(l.as_str(), "merge" | "diff3" | "zdiff3") {
                return bad(&[format!("unknown style '{s}' given for '{name}'")]);
            }
        }
        V::PackReuse => {
            if !is_bool && !matches!(s, "single" | "multi") {
                return Err(fatal(format!("invalid pack.allowPackReuse value: '{s}'")));
            }
        }
        V::PullFf => {
            if !is_bool && s != "only" {
                return Err(fatal(format!("invalid value for '{name}': '{s}'")));
            }
        }
        V::PullRebase => {
            if !is_bool && !matches!(s, "merges" | "interactive" | "i" | "m") {
                return Err(fatal(format!("invalid value for '{name}': '{s}'")));
            }
        }
        V::PushDefault => {
            if !matches!(
                s,
                "nothing" | "matching" | "simple" | "upstream" | "tracking" | "current"
            ) {
                return bad(&[
                    format!("malformed value for {name}: {s}"),
                    "must be one of nothing, matching, simple, upstream or current".to_owned(),
                ]);
            }
        }
        V::PushGpgSign => {
            if !is_bool && !s.eq_ignore_ascii_case("if-asked") {
                return bad(&[format!("invalid value for '{name}'")]);
            }
        }
        V::PushRecurse => {
            let ok = matches!(s, "check" | "on-demand" | "only") || bool_of(e) == Some(false);
            if !ok {
                return Err(fatal(format!("bad {name} argument: {s}")));
            }
        }
        V::ShowUntracked => {
            let l = s.to_ascii_lowercase();
            if !matches!(l.as_str(), "no" | "normal" | "all") {
                return bad(&[format!("Invalid untracked files mode '{s}'")]);
            }
        }
        V::CredentialsInUrl => {
            if !matches!(s, "allow" | "warn" | "die") {
                return Err(fatal(format!(
                    "unrecognized value transfer.credentialsInUrl: '{s}'"
                )));
            }
        }
        V::Column => {
            let mut mode = crate::column::Mode::default();
            if let Err(tok) = mode.apply(s) {
                return bad(&[
                    crate::messages::column::unsupported_option(&tok),
                    crate::messages::column::invalid_mode(&name, s),
                ]);
            }
        }
        V::Color => {
            if rgit_config::color::parse_color(s).is_none() {
                return bad(&[format!("invalid color value: {s}")]);
            }
        }
        V::HookEvent => {
            let hook = name
                .strip_prefix("hook.")
                .and_then(|r| r.strip_suffix(".event"))
                .unwrap_or("");
            if config.get(format!("hook.{hook}.command")).is_none() {
                return Err(fatal(format!(
                    "'hook.{hook}.command' must be configured or 'hook.{hook}.event' must be removed; aborting."
                )));
            }
        }
    }
    Ok(())
}
