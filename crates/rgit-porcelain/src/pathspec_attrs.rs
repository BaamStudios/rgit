// SPDX-License-Identifier: MIT
//! The `attr:` magic of pathspecs (gitglossary(7), "pathspec"): which
//! attributes a path has, read lazily on the first path an item with
//! `attr:` matches, and the computed `builtin_objectmode` attribute.
//!
//! The command line and the facade share [`PathspecAttrs`]; where the
//! attributes come from (the work tree with the index as fall-back, a
//! tree, the index alone) is [`source`].

use std::path::{Path, PathBuf};

use rgit_attr::{Attributes, Order, Source};
use rgit_config::{ConfigSet, Environment};
use rgit_hash::ObjectId;
use rgit_index::{Index, Stage};
use rgit_odb::ObjectDatabase;

/// Where the attributes of a command come from: `tree` (from
/// `--source`, `--attr-source` or `attr.tree`; `Some(None)` is the empty
/// tree) when given, else the work tree `root` with `index` as fall-back,
/// else (bare) the top-level files only. With `cached`, `.gitattributes`
/// come from the index alone.
pub fn source<'a>(
    odb: &'a ObjectDatabase,
    index: &'a Index,
    root: Option<&Path>,
    tree: Option<Option<ObjectId>>,
    cached: bool,
) -> Source<'a> {
    if cached {
        Source::Index(index, odb)
    } else if let Some(tree) = tree {
        Source::Tree(tree, odb)
    } else if let Some(root) = root {
        Source::WorkTree {
            root: root.to_path_buf(),
            index: Some((index, odb)),
            order: Order::WorkTreeFirst,
        }
    } else {
        Source::None
    }
}

/// `builtin_objectmode` of `path` (relative to the top, no trailing `/`):
/// from the index entry with `cached` (`None` without one), else from the
/// file in the work tree `root`.
///
/// # Errors
/// The error of `lstat` when the work tree file cannot be examined.
pub fn object_mode(
    root: &Path,
    index: &Index,
    path: &[u8],
    cached: bool,
) -> std::io::Result<Option<String>> {
    if cached {
        return Ok(index
            .get(path, Stage::MERGED)
            .map(|e| format!("{:06o}", e.mode.0)));
    }
    let full = root.join(path_from_bytes(path));
    let meta = std::fs::symlink_metadata(&full)?;
    let ft = meta.file_type();
    let mode = if ft.is_symlink() {
        0o120000
    } else if ft.is_dir() {
        if crate::submodule::submodule_head(&full, index.hash_kind()).is_some() {
            0o160000
        } else {
            0o040000
        }
    } else if is_executable(&meta) {
        0o100755
    } else {
        0o100644
    };
    Ok(Some(format!("{mode:06o}")))
}

/// Evaluates the `attr:` magic of pathspecs: the attributes read on the
/// first check, `builtin_objectmode` from the work tree file, else from
/// the index entry. Warnings about the attribute files collect until
/// [`PathspecAttrs::take_warnings`].
pub struct PathspecAttrs<'a> {
    config: &'a ConfigSet,
    common_dir: Option<&'a Path>,
    env: &'a dyn Environment,
    odb: &'a ObjectDatabase,
    index: &'a Index,
    work_tree: Option<&'a Path>,
    tree: Option<Option<ObjectId>>,
    attrs: Option<Attributes<'a>>,
}

impl<'a> PathspecAttrs<'a> {
    /// The evaluator for the repository whose configuration is `config`
    /// (`common_dir` adds `info/attributes`), reading `.gitattributes` as
    /// [`source`] does for `work_tree`, `index` and `tree`.
    pub fn new(
        config: &'a ConfigSet,
        common_dir: Option<&'a Path>,
        env: &'a dyn Environment,
        odb: &'a ObjectDatabase,
        index: &'a Index,
        work_tree: Option<&'a Path>,
        tree: Option<Option<ObjectId>>,
    ) -> Self {
        PathspecAttrs {
            config,
            common_dir,
            env,
            odb,
            index,
            work_tree,
            tree,
            attrs: None,
        }
    }

    /// Whether `path` meets the requirements of `spec`.
    pub fn check(&mut self, path: &[u8], spec: &rgit_pathspec::AttrSpec) -> bool {
        let (index, work_tree) = (self.index, self.work_tree);
        let (config, common_dir, env, odb, tree) =
            (self.config, self.common_dir, self.env, self.odb, self.tree);
        let attrs = self.attrs.get_or_insert_with(|| {
            let options = crate::worktree_content::attribute_options(config, common_dir, env);
            Attributes::new(&options, source(odb, index, work_tree, tree, false))
        });
        let out = attrs.lookup(path, false);
        spec.requirements.iter().all(|r| {
            if r.name() == rgit_attr::BUILTIN_OBJECTMODE {
                let mode = work_tree
                    .and_then(|root| object_mode(root, index, path, false).ok().flatten())
                    .or_else(|| object_mode(Path::new(""), index, path, true).ok().flatten());
                let state = mode.map_or(rgit_attr::State::Unspecified, |m| {
                    rgit_attr::State::Value(m.into_bytes())
                });
                rgit_attr::requirement_met(r, &state)
            } else {
                let id = attrs.id(r.name());
                rgit_attr::requirement_met(r, out.get(id))
            }
        })
    }

    /// The warnings about attribute files met so far (git prints them).
    pub fn take_warnings(&mut self) -> Vec<String> {
        self.attrs
            .as_mut()
            .map(Attributes::take_warnings)
            .unwrap_or_default()
    }
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn path_from_bytes(b: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(b))
}

#[cfg(not(unix))]
fn path_from_bytes(b: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(b).into_owned())
}
