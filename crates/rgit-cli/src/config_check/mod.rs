// SPDX-License-Identifier: MIT
//! Configuration variables git validates eagerly.
//!
//! git reads the whole configuration through a callback when a command
//! starts, and a value of the wrong type ends the command at once
//! (`fatal: bad boolean config value 'x' for 'core.quotepath'`), whether
//! or not the command would use it. rgit's commands read most variables
//! where they use them, so this module checks the typed ones up front, in
//! the commands where git does (`rules.rs` was observed on the reference
//! git: the type of each variable and the commands that fail).
//!
//! The origin of the value does not matter: `-c`, `GIT_CONFIG_COUNT` and
//! the files all end up in the same [`ConfigSet`].

use rgit_config::{ConfigSet, IntWidth};

use crate::Die;

mod crules;
mod custom;
mod rules;

/// The type a variable is parsed as.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Bool,
    Int(IntWidth),
}

/// The commands that validate a variable.
pub(crate) enum Cmds {
    Only(&'static [&'static str]),
    Except(&'static [&'static str]),
}

impl Cmds {
    fn has(&self, command: &str) -> bool {
        match self {
            Cmds::Only(l) => l.contains(&command),
            Cmds::Except(l) => !l.contains(&command),
        }
    }
}

pub(crate) struct Rule {
    /// The name as git prints it, when not lower case.
    pub shown: Option<&'static str>,
    /// `section.key` or `section.x.key` (any subsection), lower case.
    pub key: &'static str,
    pub kind: Kind,
    pub cmds: &'static Cmds,
}

/// Whether the canonical entry `name` is the rule key `key` (`x` stands
/// for any subsection).
fn key_matches(key: &str, name: &str) -> bool {
    // Every form below starts with the section: most rules fail on its
    // first byte, which spares the dot searches (this runs for each
    // configuration entry against each rule).
    let (k, n) = (key.as_bytes(), name.as_bytes());
    if k.first() != n.first() {
        return false;
    }
    if k == n {
        return true;
    }
    // Only `<section>.x.<variable>` stands for more than itself.
    let Some(kd) = k.iter().position(|&b| b == b'.') else {
        return false;
    };
    let rk = &k[kd + 1..];
    let Some(rk) = rk.strip_prefix(b"x.") else {
        return false;
    };
    if rk.contains(&b'.') {
        return false;
    }
    let (Some(first), Some(last)) = (
        n.iter().position(|&b| b == b'.'),
        n.iter().rposition(|&b| b == b'.'),
    ) else {
        return false;
    };
    first != last && k[..kd] == n[..first] && rk == &n[last + 1..]
}

/// The positions of the rules by the first byte of their key, in rule
/// order: an entry is compared with the few rules of its section's initial
/// only (built on first use).
struct ByInitial {
    rules: Vec<Vec<u16>>,
    crules: Vec<Vec<u16>>,
}

fn by_initial() -> &'static ByInitial {
    static INDEX: std::sync::OnceLock<ByInitial> = std::sync::OnceLock::new();
    INDEX.get_or_init(|| {
        let mut rules = vec![Vec::new(); 256];
        let mut crules = vec![Vec::new(); 256];
        for (i, r) in rules::RULES.iter().enumerate() {
            if let Some(&b) = r.key.as_bytes().first() {
                rules[b as usize].push(i as u16);
            }
        }
        for (i, r) in crules::CRULES.iter().enumerate() {
            if let Some(&b) = r.key.as_bytes().first() {
                crules[b as usize].push(i as u16);
            }
        }
        ByInitial { rules, crules }
    })
}

/// The rule for a canonical entry name, if any.
fn rule_for(name: &str) -> Option<&'static Rule> {
    let b = *name.as_bytes().first()?;
    by_initial().rules[b as usize]
        .iter()
        .map(|&i| &rules::RULES[i as usize])
        .find(|r| key_matches(r.key, name))
}

/// The value rule for a canonical entry name, if any.
fn crule_for(name: &str, command: &str) -> Option<&'static custom::CRule> {
    let b = *name.as_bytes().first()?;
    by_initial().crules[b as usize]
        .iter()
        .map(|&i| &crules::CRULES[i as usize])
        .find(|r| key_matches(r.key, name) && r.cmds.has(command))
}

/// Whether any variable is validated in `command`.
pub fn applies(command: &str) -> bool {
    rules::SETS.iter().any(|c| c.has(command)) || crules::CSETS.iter().any(|c| c.has(command))
}

/// Check the typed variables of `config` that `command` validates; the
/// first bad value in reading order is fatal.
pub fn check(config: &ConfigSet, command: &str) -> Result<(), Die> {
    for e in config.entries() {
        let Ok(name) = std::str::from_utf8(&e.name) else {
            continue;
        };
        if name == "fetch.followremotehead" && matches!(command, "fetch" | "pull") {
            let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
            if !matches!(v.as_str(), "create" | "warn" | "always" | "never") {
                use std::io::Write as _;
                let _ = writeln!(
                    crate::argv::stderr(),
                    "{}",
                    crate::messages::config_check::unrecognized_follow_remote_head(&v)
                );
            }
        }
        let mut failed: Option<custom::Fail> = None;
        if let Some(rule) = rule_for(name).filter(|r| r.cmds.has(command)) {
            let abbrev_word = name == "core.abbrev"
                && e.value.as_ref().is_some_and(|v| {
                    let v = v.to_string().to_ascii_lowercase();
                    matches!(v.as_str(), "auto" | "no" | "false")
                });
            let extra_word = e.value.as_ref().is_some_and(|v| {
                let v = v.to_string().to_ascii_lowercase();
                EXTRA_WORDS
                    .iter()
                    .any(|(k, words)| key_matches(k, name) && words.contains(&v.as_str()))
            });
            let bool_or_int = matches!(rule.kind, Kind::Int(_))
                && BOOL_OR_INT.iter().any(|k| key_matches(k, name))
                && e.bool().is_ok();
            let r = match rule.kind {
                _ if abbrev_word || extra_word || bool_or_int => Ok(()),
                Kind::Bool => e.bool().map(|_| ()),
                Kind::Int(w) => e.int(w).map(|_| ()),
            };
            if let Err(mut err) = r {
                if let Some(shown) = rule.shown {
                    err.name = shown.into();
                }
                let mut f = custom::Fail {
                    pre: Vec::new(),
                    fatal: err.to_string(),
                };
                if name == "format.noprefix" {
                    f.pre.clear();
                }
                // Git for Windows reads the bad value without the warning.
                if name == "core.fsyncobjectfiles" && !cfg!(windows) {
                    f.pre.push(
                        crate::messages::config_check::FSYNC_OBJECT_FILES_DEPRECATED.to_owned(),
                    );
                }
                failed = Some(f);
            }
        }
        if failed.is_none() {
            if let Some(rule) = crule_for(name, command) {
                if let Err(f) = custom::check(e, rule.v, config) {
                    failed = Some(f);
                }
            }
        }
        if let Some(f) = failed {
            return die(name, command, f).map_or(Ok(()), Err);
        }
    }
    Ok(())
}

/// Words a variable takes besides the booleans (all lower case).
const EXTRA_WORDS: &[(&str, &[&str])] = &[
    ("branch.autosetupmerge", &["always", "simple", "inherit"]),
    ("color.advice", &["always", "never", "auto"]),
    ("color.branch", &["always", "never", "auto"]),
    ("color.diff", &["always", "never", "auto"]),
    ("color.grep", &["always", "never", "auto"]),
    ("color.interactive", &["always", "never", "auto"]),
    ("color.push", &["always", "never", "auto"]),
    ("color.remote", &["always", "never", "auto"]),
    ("color.showbranch", &["always", "never", "auto"]),
    ("color.status", &["always", "never", "auto"]),
    ("color.ui", &["always", "never", "auto"]),
    ("core.autocrlf", &["input"]),
    ("core.logallrefupdates", &["always", "never"]),
    ("core.safecrlf", &["warn"]),
    (
        "core.sharedrepository",
        &["all", "group", "umask", "world", "everybody"],
    ),
    ("diff.renames", &["copies", "copy"]),
    ("status.renames", &["copies", "copy"]),
    ("diff.x.binary", &["auto"]),
    ("format.coverletter", &["auto"]),
    ("format.numbered", &["auto"]),
    ("format.thread", &["deep", "shallow"]),
    ("format.useautobase", &["whenable"]),
];

/// Numeric variables that take a boolean too.
const BOOL_OR_INT: &[&str] = &[
    "commit.verbose",
    "index.threads",
    "merge.log",
    "status.submodulesummary",
];

/// What a bad value ends the command with.
fn die(name: &str, command: &str, f: custom::Fail) -> Option<Die> {
    use std::io::Write as _;
    if let Some((_, cmds)) = rules::LATE.iter().find(|(k, _)| key_matches(k, name)) {
        if let Some((_, rc)) = cmds.iter().find(|(c, _)| *c == command) {
            // A child of the command (`maintenance`, `gc --auto`) reads
            // it after the work is done.
            let mut lines = f.pre.clone();
            lines.push(format!("fatal: {}", f.fatal));
            if let Ok(mut g) = LATE_REPORT.lock() {
                *g = Some((lines, *rc));
            }
            return None;
        }
    }
    let mut err = crate::argv::stderr();
    for l in &f.pre {
        let _ = writeln!(err, "{l}");
    }
    if command == "gc" {
        if let Some((_, rc, tail)) = rules::GC_TAILS.iter().find(|(k, ..)| key_matches(k, name)) {
            let _ = writeln!(err, "fatal: {}", f.fatal);
            for line in *tail {
                let _ = writeln!(
                    err,
                    "{}",
                    line.replace("{M}", &format!("fatal: {}", f.fatal))
                );
            }
            return Some(Die::Exit(*rc));
        }
    }
    if name == "format.noprefix" {
        let _ = writeln!(err, "fatal: {}", f.fatal);
        let _ = writeln!(
            err,
            "hint: 'format.noprefix' used to accept any value and treat that as 'true'."
        );
        let _ = writeln!(
            err,
            "hint: Now it only accepts boolean values, like what 'diff.noprefix' does."
        );
        return Some(Die::Exit(rgit_options::EXIT_FATAL));
    }
    Some(Die::Fatal(f.fatal))
}

/// The report of a child that failed after the command was done, and the
/// exit status git ends with then.
static LATE_REPORT: std::sync::Mutex<Option<(Vec<String>, i32)>> = std::sync::Mutex::new(None);

/// Print the report of a failed child and return the status to end with.
pub fn finish_late(natural: i32) -> i32 {
    use std::io::Write as _;
    let Some((lines, rc)) = LATE_REPORT.lock().ok().and_then(|mut g| g.take()) else {
        return natural;
    };
    // A command that failed on its own already told of the value when it
    // read it itself.
    if natural != 0 {
        return natural;
    }
    let mut err = crate::argv::stderr();
    for l in lines {
        let _ = writeln!(err, "{l}");
    }
    rc
}

/// Commands that do not read the command line configuration at their
/// start (git reports an invalid `-c` entry in all others).
const NO_COMMAND_LINE_CHECK: &[&str] = &[
    "check-ref-format",
    "config",
    "credential-cache",
    "credential-store",
    "get-tar-commit-id",
    "help",
    "mailsplit",
    "stripspace",
    "upload-archive--writer",
    "url-parse",
    "version",
];

/// Whether `command` reports invalid `-c` / `GIT_CONFIG_*` entries itself
/// at its start.
pub fn reads_command_line(command: &str) -> bool {
    !NO_COMMAND_LINE_CHECK.contains(&command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_by_name_or_subsection_wildcard() {
        assert!(key_matches("core.abbrev", "core.abbrev"));
        assert!(!key_matches("core.abbrev", "core.abbrevx"));
        assert!(!key_matches("core.abbrev", "color.abbrev"));
        // `x` stands for any subsection, and only for one.
        assert!(key_matches("branch.x.rebase", "branch.main.rebase"));
        assert!(key_matches("branch.x.rebase", "branch.a.b.rebase"));
        assert!(!key_matches("branch.x.rebase", "branch.rebase"));
        assert!(!key_matches("branch.x.rebase", "branch.main.merge"));
        assert!(!key_matches("branch.x.rebase", "remote.main.rebase"));
        assert!(!key_matches("branch.x.rebase", "branch"));
        // A literal subsection is not a wildcard.
        assert!(key_matches("a.b.c", "a.b.c"));
        assert!(!key_matches("a.b.c", "a.d.c"));
        assert!(!key_matches("", "a.b"));
    }

    #[test]
    fn every_rule_uses_a_listed_command_set() {
        for r in rules::RULES {
            assert!(
                rules::SETS.iter().any(|c| std::ptr::eq(*c, r.cmds)),
                "{}",
                r.key
            );
        }
        for r in crules::CRULES {
            assert!(crules::CSETS.iter().any(|c| std::ptr::eq(*c, r.cmds)));
        }
    }
}
