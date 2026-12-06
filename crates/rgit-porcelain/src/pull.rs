// SPDX-License-Identifier: MIT
//! `git pull` past the fetch: how the fetched commits are integrated
//! (`pull.rebase`, `branch.<name>.rebase`, `pull.ff`), the heads
//! `FETCH_HEAD` marks for merging and the title of the merge, shared by
//! `rgit pull` and the facade's `Repository::pull`.

use bstr::ByteSlice;
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};

use crate::merge::HeadKind;
use crate::messages::pull as msg;
use crate::{Error, Result};

/// How the fetched commits are integrated (`--rebase=<mode>`,
/// `pull.rebase`, `branch.<name>.rebase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rebase {
    /// Merge.
    False,
    /// Rebase.
    True,
    /// Rebase, keeping merges (`merges`).
    Merges,
    /// Rebase interactively (`interactive`).
    Interactive,
}

/// `true`, `false` (any boolean), `merges`/`m`, `interactive`/`i`.
pub fn parse_rebase(value: &str) -> Option<Rebase> {
    match value {
        "merges" | "m" => return Some(Rebase::Merges),
        "interactive" | "i" => return Some(Rebase::Interactive),
        _ => {}
    }
    match rgit_config::value::parse_bool(Some(value.as_bytes())) {
        Some(true) => Some(Rebase::True),
        Some(false) => Some(Rebase::False),
        None => None,
    }
}

/// The last value of `key`, `None` when unset (a value-less key is
/// "true").
fn config_value(config: &ConfigSet, key: &str) -> Option<String> {
    let e = config.get(rgit_bstr::to_bytes(key))?;
    Some(e.value.as_ref().map_or_else(
        || "true".to_owned(),
        |v| rgit_bstr::from_bytes(v).into_owned(),
    ))
}

/// `branch.<branch>.rebase`, else `pull.rebase`; `None` when neither is
/// set.
///
/// # Errors
///
/// A value that is not a mode (git's message).
pub fn configured_rebase(config: &ConfigSet, branch: Option<&str>) -> Result<Option<Rebase>> {
    let mut keys = Vec::new();
    if let Some(b) = branch {
        keys.push(format!("branch.{b}.rebase"));
    }
    keys.push("pull.rebase".to_owned());
    for key in keys {
        if let Some(v) = config_value(config, &key) {
            return parse_rebase(&v)
                .map(Some)
                .ok_or_else(|| Error::fatal(msg::invalid_option_value(&key, &v)));
        }
    }
    Ok(None)
}

/// `pull.ff` as the option it stands for: `--ff-only`, `--ff` or
/// `--no-ff`; `None` when unset.
///
/// # Errors
///
/// A value that is neither a boolean nor `only` (git's message).
pub fn configured_ff(config: &ConfigSet) -> Result<Option<&'static str>> {
    let Some(v) = config_value(config, "pull.ff") else {
        return Ok(None);
    };
    if v == "only" {
        return Ok(Some("--ff-only"));
    }
    match rgit_config::value::parse_bool(Some(v.as_bytes())) {
        Some(true) => Ok(Some("--ff")),
        Some(false) => Ok(Some("--no-ff")),
        None => Err(Error::fatal(msg::invalid_option_value("pull.ff", &v))),
    }
}

/// The lines of `FETCH_HEAD` (its contents `data`) marked for merging:
/// the object and the description ("branch 'x' of \<url\>").
pub fn merge_heads(data: &[u8], hash: HashKind) -> Vec<(ObjectId, &str)> {
    let mut heads = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let mut parts = line.splitn(3, |&b| b == b'\t');
        let (Some(id), Some(flag)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !flag.is_empty() {
            continue;
        }
        if let Ok(id) = ObjectId::from_hex(hash, id) {
            let desc = parts.next().and_then(|d| d.to_str().ok()).unwrap_or("");
            heads.push((id, desc));
        }
    }
    heads
}

/// The title of the merge of the `FETCH_HEAD` heads `heads` into the
/// branch `into` (short name, `HEAD` when detached), as
/// `git fmt-merge-msg` writes it ("Merge branch 'x' of \<url\>").
pub fn merge_title(config: &ConfigSet, heads: &[(ObjectId, &str)], into: &str) -> String {
    let kind = HeadKind::Fetch;
    crate::merge::title(config, heads.iter().map(|(_, d)| (&kind, *d)), into)
}
