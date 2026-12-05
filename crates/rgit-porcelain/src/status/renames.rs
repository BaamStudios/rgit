// SPDX-License-Identifier: MIT
//! Renames and copies in a status: staged ones (`HEAD` against the index)
//! and work tree renames (a deleted file whose content reappears at an
//! intent-to-add path).

use rgit_config::ConfigSet;
use rgit_diff::diffcore::{self, Detect, FilePair, Options, Side, parse_score};
use rgit_hash::ObjectId;

use super::{Changes, WtRename, type_bits};
use crate::Error;

/// The rename detection of a status: `status.renames` (else
/// `diff.renames`, default on; `copies` also finds copies) and
/// `status.renameLimit` (else `diff.renameLimit`), then `no_renames`
/// (`Some(true)`: `--no-renames`, `Some(false)`: `--renames`) and
/// `find` (`-M[<n>]`: `Some(None)` or `Some(Some(n))`).
///
/// # Errors
/// A setting that is not a boolean or an integer, with git's message.
pub fn options(
    config: &ConfigSet,
    no_renames: Option<bool>,
    find: Option<Option<&str>>,
) -> Result<Options, Error> {
    let mut core = Options::default();
    let entry = config
        .get("status.renames")
        .or_else(|| config.get("diff.renames"));
    core.detect = match entry {
        None => Detect::Renames,
        Some(e) => {
            let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
            match v.to_ascii_lowercase().as_str() {
                "copies" | "copy" => Detect::Copies,
                _ if e.bool().map_err(|e| Error::fatal(e.to_string()))? => Detect::Renames,
                _ => Detect::Off,
            }
        }
    };
    let limit = config
        .get("status.renamelimit")
        .or_else(|| config.get("diff.renamelimit"));
    if let Some(e) = limit {
        let n = e
            .int(rgit_config::IntWidth::I32)
            .map_err(|e| Error::fatal(e.to_string()))?;
        core.rename_limit = usize::try_from(n.max(0)).unwrap_or(0);
    }
    match no_renames {
        Some(true) => core.detect = Detect::Off,
        Some(false) if core.detect == Detect::Off => core.detect = Detect::Renames,
        _ => {}
    }
    if let Some(score) = find {
        // `-M` keeps copy detection from `status.renames=copies`.
        if core.detect == Detect::Off {
            core.detect = Detect::Renames;
        }
        // Unlike the diff commands, status takes `-M=<n>` and ignores
        // what does not parse (observed).
        if let Some(v) = score
            && let (Some(s), _) = parse_score(v.trim_start_matches('='))
        {
            core.rename_score = s;
        }
    }
    Ok(core)
}

fn side(path: &[u8], mode: u32, oid: ObjectId) -> Side<()> {
    Side {
        path: path.to_vec(),
        mode,
        oid,
        extra: (),
    }
}

/// Find staged renames and copies (`HEAD` against the index) among
/// `changes` and record them ([`super::Change::rename`],
/// [`super::Change::renamed_away`]). `blob(id)` is the content of a blob
/// (empty when it cannot be read).
pub fn staged(changes: &mut Changes, core: &Options, blob: impl Fn(&ObjectId) -> Vec<u8>) {
    if core.detect == Detect::Off {
        return;
    }
    let mut input: Vec<FilePair<()>> = Vec::new();
    for (path, c) in changes.iter() {
        if c.conflict_code().is_some() || c.index_letter() == b' ' {
            continue;
        }
        let one = c.head.map(|(m, id)| side(path, m, id));
        let two = match c.index {
            Some((m, id, false)) => Some(side(path, m, id)),
            _ => None,
        };
        input.push(FilePair::new(one, two));
    }
    let contents = |s: &Side<()>| blob(&s.oid);
    // status does not warn about the rename limit.
    let (out, _) = diffcore::run(input, core, &contents);
    for p in out {
        let letter = match p.status {
            diffcore::Status::Renamed => b'R',
            diffcore::Status::Copied => b'C',
            _ => continue,
        };
        let (Some(one), Some(two)) = (&p.one, &p.two) else {
            continue;
        };
        if letter == b'R'
            && let Some(src) = changes.get_mut(&one.path)
        {
            src.renamed_away = true;
        }
        if let Some(dst) = changes.get_mut(&two.path) {
            dst.rename = Some((one.path.clone(), letter, p.percent(), one.mode, one.oid));
        }
    }
}

/// Find work tree renames: a file deleted from the work tree whose
/// content reappears at an intent-to-add path (index against the work
/// tree). The source then shows no work tree change; the new path shows
/// `R` ([`super::Change::wt_rename`]).
///
/// `blob(id)` is the content of a blob (empty when it cannot be read);
/// `worktree(path, mode)` reads the file at `path` (with work tree mode
/// `mode`) and returns its id and content as a blob would store it
/// (`None`: it cannot be read, it is left out). It is called only when
/// there are both deleted files and intent-to-add files.
///
/// # Errors
/// What `worktree` returns.
pub fn worktree<E>(
    changes: &mut Changes,
    core: &Options,
    blob: impl Fn(&ObjectId) -> Vec<u8>,
    mut worktree: impl FnMut(&[u8], u32) -> Result<Option<(ObjectId, Vec<u8>)>, E>,
) -> Result<(), E> {
    if core.detect == Detect::Off {
        return Ok(());
    }
    let mut sources = Vec::new();
    let mut targets = Vec::new();
    for (path, c) in changes.iter() {
        if c.conflict_code().is_some() {
            continue;
        }
        match (c.wt, c.index) {
            (b'D', Some((m, id, false))) if type_bits(m) != 0o160_000 => {
                sources.push(side(path, m, id));
            }
            (b'A', Some((_, _, true))) => {
                if let Some(m) = c.wt_mode.filter(|m| type_bits(*m) != 0o160_000) {
                    targets.push((path.as_slice(), m));
                }
            }
            _ => {}
        }
    }
    if sources.is_empty() || targets.is_empty() {
        return Ok(());
    }
    let mut blobs: std::collections::HashMap<ObjectId, Vec<u8>> = Default::default();
    let mut input: Vec<FilePair<()>> = sources
        .into_iter()
        .map(|s| FilePair::new(Some(s), None))
        .collect();
    for (path, mode) in targets {
        let Some((oid, data)) = worktree(path, mode)? else {
            continue;
        };
        blobs.insert(oid, data);
        input.push(FilePair::new(None, Some(side(path, mode, oid))));
    }
    let contents = |s: &Side<()>| match blobs.get(&s.oid) {
        Some(d) => d.clone(),
        None => blob(&s.oid),
    };
    let (out, _) = diffcore::run(input, core, &contents);
    for p in out {
        if p.status != diffcore::Status::Renamed {
            continue;
        }
        let (Some(one), Some(two)) = (&p.one, &p.two) else {
            continue;
        };
        let Some(src) = changes.get_mut(&one.path) else {
            continue;
        };
        let index = (one.mode, one.oid);
        let head = match &src.rename {
            Some((_, _, _, m, id)) => (*m, *id),
            None => src.head.unwrap_or(index),
        };
        // The source is where the content went: no work tree change.
        src.wt = b' ';
        src.wt_mode = Some(one.mode);
        if let Some(dst) = changes.get_mut(&two.path) {
            dst.wt = b'R';
            dst.wt_rename = Some(WtRename {
                from: one.path.clone(),
                score: p.percent(),
                head,
                index,
            });
        }
    }
    Ok(())
}
