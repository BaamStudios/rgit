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
    /// `section.key` or `section.x.key` (any subsection), lower case.
    pub key: &'static str,
    pub kind: Kind,
    pub cmds: &'static Cmds,
}

/// The rule for a canonical entry name, if any.
fn rule_for(name: &[u8]) -> Option<&'static Rule> {
    let name = std::str::from_utf8(name).ok()?;
    let first = name.find('.')?;
    let last = name.rfind('.')?;
    let sub = first != last;
    rules::RULES.iter().find(|r| {
        if !sub {
            return r.key == name;
        }
        let (rs, rest) = r.key.split_once('.').unwrap_or_default();
        let Some((rsub, rk)) = rest.rsplit_once('.') else {
            return false;
        };
        rsub == "x" && rs == &name[..first] && rk == &name[last + 1..]
    })
}

/// Whether any variable is validated in `command`.
pub fn applies(command: &str) -> bool {
    rules::RULES.iter().any(|r| r.cmds.has(command))
}

/// Check the typed variables of `config` that `command` validates; the
/// first bad value in reading order is fatal.
pub fn check(config: &ConfigSet, command: &str) -> Result<(), Die> {
    for e in config.entries() {
        let Some(rule) = rule_for(&e.name) else {
            continue;
        };
        if !rule.cmds.has(command) {
            continue;
        }
        let r = match rule.kind {
            Kind::Bool => e.bool().map(|_| ()),
            Kind::Int(w) => e.int(w).map(|_| ()),
        };
        if let Err(err) = r {
            return Err(Die::Fatal(err.to_string()));
        }
    }
    Ok(())
}
