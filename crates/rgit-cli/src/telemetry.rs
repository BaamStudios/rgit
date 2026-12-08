// SPDX-License-Identifier: MIT
//! trace2 glue for the binary: settings from the system and global
//! configuration (Documentation/config/trace2.adoc: repository and `-c`
//! settings are not used), the command name and the "important" settings
//! listed as `def_param`.

use rgit_config::sources::{self, ScopeFilter};
use rgit_config::{ConfigSet, LoadOptions, SystemEnv};
use rgit_trace::trace2;

use crate::Context;

/// Start trace2 for this process.
pub fn init(args: &[String]) {
    let env = SystemEnv::default();
    if !may_set_trace2(&env) {
        trace2::init(args, &rgit_version::version(), &|_| None);
        return;
    }
    let mut config = ConfigSet::new();
    let filter = ScopeFilter {
        local: false,
        worktree: false,
        command: false,
        ..ScopeFilter::default()
    };
    // Unreadable files only mean there are no settings from them.
    let _ = sources::load_standard(
        LoadOptions {
            env: &env,
            repo: None,
            includes: true,
        },
        None,
        &Default::default(),
        filter,
        &mut config,
    );
    let lookup = |key: &str| -> Option<String> {
        config
            .get(key)
            .map(|e| e.value.as_ref().map_or_else(String::new, |v| v.to_string()))
    };
    trace2::init(args, &rgit_version::version(), &lookup);
}

/// Whether the system or global configuration may hold trace2 settings:
/// a file without a `trace2` section and without includes is not parsed,
/// which every process would otherwise do (#952). Files that cannot be
/// read are left to the full load.
fn may_set_trace2(env: &SystemEnv) -> bool {
    sources::system_config_path(env)
        .into_iter()
        .chain(sources::global_config_paths(env))
        .any(|path| match std::fs::read(&path) {
            Ok(data) => names_trace2_or_include(&data),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        })
}

/// Whether a section header of the configuration file `data` (a line
/// starting with `[`, which every header does) mentions `trace2` or
/// `include` (also `includeIf`), in any case. Comments and values do not
/// count; a continued value line that looks like a header does, which
/// only costs the full parse.
fn names_trace2_or_include(data: &[u8]) -> bool {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let mentions = |text: &[u8], word: &[u8]| {
        text.windows(word.len())
            .any(|w| w.eq_ignore_ascii_case(word))
    };
    data.split(|&c| c == b'\n').any(|line| {
        let Some(header) = line.trim_ascii_start().strip_prefix(b"[") else {
            return false;
        };
        let header = header.split(|&c| c == b']').next().unwrap_or(header);
        mentions(header, b"trace2") || mentions(header, b"include")
    })
}

/// Built-ins that git runs without looking for a repository first (the
/// others report the repository before their name).
const NO_SETUP: &[&str] = &[
    "check-ref-format",
    "clone",
    "diff",
    "hash-object",
    "help",
    "init",
    "ls-remote",
    "rev-parse",
    "stripspace",
    "version",
];

/// `cmd_name` followed by the `def_param` events (once per process).
/// `builtin`: `name` is a built-in command.
pub fn cmd_name(ctx: &Context, name: &str, builtin: bool) {
    if !trace2::enabled() {
        return;
    }
    let early = crate::alias::EarlyConfig::load(ctx).ok();
    if builtin && !NO_SETUP.contains(&name) {
        if let Some(setup) = early.as_ref().and_then(|e| e.setup.as_ref()) {
            if let Some(wt) = &setup.work_tree {
                trace2::def_repo(&setup.cwd.join(wt).to_string_lossy());
            }
        }
    }
    trace2::cmd_name(name);
    list_params(early.as_ref());
}

/// The configuration values matching `trace2.configParams` and the
/// variables of `trace2.envVars`.
fn list_params(early: Option<&crate::alias::EarlyConfig>) {
    let patterns = trace2::config_param_patterns();
    let mut params = Vec::new();
    if !patterns.is_empty() {
        if let Some(early) = early {
            for e in early.config.entries() {
                let key = e.name.to_string();
                if trace2::is_config_param(&patterns, &key) {
                    let value = e.value.as_ref().map_or_else(String::new, |v| v.to_string());
                    params.push((key, value, e.source.scope.as_str().to_string()));
                }
            }
        }
    }
    trace2::def_params(&params);
}

#[cfg(test)]
mod tests {
    use super::names_trace2_or_include;

    #[test]
    fn trace2_or_include_headers() {
        assert!(!names_trace2_or_include(b""));
        assert!(!names_trace2_or_include(
            b"[core]\n\tverbose = true # Include the diff\n; [trace2]\n"
        ));
        assert!(names_trace2_or_include(
            b"[Trace2]\n\tnormalTarget = /tmp/x\n"
        ));
        assert!(names_trace2_or_include(
            b"  [trace2 \"x\"] eventTarget = y\n"
        ));
        assert!(names_trace2_or_include(
            b"\xef\xbb\xbf[include]\npath = a\n"
        ));
        assert!(names_trace2_or_include(
            b"[core]\n[includeIf \"gitdir:/x/\"]\n"
        ));
        assert!(!names_trace2_or_include(
            b"[core]\n\teditor = include-trace2\n"
        ));
    }
}
