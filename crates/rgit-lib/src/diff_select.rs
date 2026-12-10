// SPDX-License-Identifier: MIT
//! Which file pairs a [`Repository::diff`] keeps and how it shows them:
//! the pickaxe (`-S`, `-G`, `--find-object`), `--diff-filter`, break
//! detection (`-B`), `--relative`, `-R` and the order file (`-O`,
//! `diff.orderFile`). The work is that of the command line
//! (`rgit_porcelain::diff::core::transform`,
//! `rgit_porcelain::diff::order`).

use std::path::PathBuf;

use bstr::BString;
use rgit_diff::diffcore::{self, filter::DiffFilter};
use rgit_hash::ObjectId;
use rgit_porcelain::diff::collect::Pair;
use rgit_porcelain::diff::core::{CoreSide, Pickaxe, PickaxeRun};
use rgit_porcelain::diff::messages as msg;

use crate::{DiffOptions, Error, Repository, Result};

/// The kind of pickaxe of a [`DiffOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickaxeKind {
    Literal,
    Regex,
    Grep,
}

/// The selection settings of a [`DiffOptions`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Selection {
    pickaxe: Option<(String, PickaxeKind)>,
    pickaxe_all: bool,
    pickaxe_icase: bool,
    find_objects: Vec<ObjectId>,
    filter: Option<String>,
    break_rewrites: Option<(u32, u32)>,
    relative: Option<BString>,
    reverse: bool,
    order_file: Option<PathBuf>,
}

impl Selection {
    /// `-R` is on.
    pub(crate) fn is_reverse(&self) -> bool {
        self.reverse
    }
}

/// Selecting and ordering file pairs.
impl DiffOptions {
    /// `-S<string>`: only pairs where the number of occurrences of
    /// `string` differs between the sides (a line moved within the file
    /// does not count). Use [`DiffOptions::pickaxe_regex`] for a regular
    /// expression, [`DiffOptions::pickaxe_grep`] for `-G`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let parent = repo.rev_parse("HEAD~1")?;
    /// let diff = repo.diff(rgit::DiffOptions::tree_to_tree(Some(parent), Some(head)).pickaxe("fn main"))?;
    /// for entry in diff.entries() {
    ///     println!("{}", entry.new_path());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn pickaxe(mut self, string: impl Into<String>) -> DiffOptions {
        self.select.pickaxe = Some((string.into(), PickaxeKind::Literal));
        self
    }

    /// `-S<regex> --pickaxe-regex`: [`DiffOptions::pickaxe`] counting the
    /// matches of an extended regular expression.
    #[must_use]
    pub fn pickaxe_regex(mut self, regex: impl Into<String>) -> DiffOptions {
        self.select.pickaxe = Some((regex.into(), PickaxeKind::Regex));
        self
    }

    /// `-G<regex>`: only pairs whose patch adds or removes a line matching
    /// the extended regular expression.
    #[must_use]
    pub fn pickaxe_grep(mut self, regex: impl Into<String>) -> DiffOptions {
        self.select.pickaxe = Some((regex.into(), PickaxeKind::Grep));
        self
    }

    /// `--pickaxe-all`: when one pair matches the pickaxe, keep all
    /// pairs.
    #[must_use]
    pub fn pickaxe_all(mut self, all: bool) -> DiffOptions {
        self.select.pickaxe_all = all;
        self
    }

    /// The pickaxe ignores case (`git log -i` with `-S` or `-G`).
    #[must_use]
    pub fn pickaxe_ignore_case(mut self, icase: bool) -> DiffOptions {
        self.select.pickaxe_icase = icase;
        self
    }

    /// `--find-object=<id>`: only pairs where one side is the object
    /// (several calls add objects). Cannot be combined with the other
    /// pickaxes.
    #[must_use]
    pub fn find_object(mut self, id: ObjectId) -> DiffOptions {
        self.select.find_objects.push(id);
        self
    }

    /// `--diff-filter=<letters>`: only pairs whose status is one of the
    /// upper-case letters (`A`dded, `C`opied, `D`eleted, `M`odified,
    /// `R`enamed, `T`ype changed, `U`nmerged, `X` unknown, `B`roken
    /// pair); lower-case letters exclude, `*` selects all or none.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// // Modified files only, without added or deleted ones.
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree().diff_filter("M"))?;
    /// # let _ = diff;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn diff_filter(mut self, letters: impl Into<String>) -> DiffOptions {
        let letters = letters.into();
        match &mut self.select.filter {
            Some(f) => f.push_str(&letters),
            None => self.select.filter = Some(letters),
        }
        self
    }

    /// `-B<n>/<m>`: break a modification that changes more than `n`
    /// percent of the file into a deletion and a creation (so rename
    /// detection can pair the halves); kept as one rewritten pair when
    /// less than `m` percent survives. git's `-B` is `-B50/60`.
    #[must_use]
    pub fn break_rewrites(mut self, break_percent: u32, merge_percent: u32) -> DiffOptions {
        let score = |p: u32| p.min(100) * diffcore::MAX_SCORE / 100;
        self.select.break_rewrites = Some((score(break_percent), score(merge_percent)));
        self
    }

    /// `--relative=<dir>`: only paths below `dir` (relative to the top of
    /// the work tree), shown relative to it.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let diff = repo.diff(rgit::DiffOptions::index_to_work_tree().relative("src"))?;
    /// for entry in diff.entries() {
    ///     println!("{}", entry.new_path()); // lib.rs, not src/lib.rs
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn relative(mut self, dir: impl AsRef<[u8]>) -> DiffOptions {
        let mut dir = BString::from(dir.as_ref());
        if !dir.is_empty() && !dir.ends_with(b"/") {
            dir.push(b'/');
        }
        self.select.relative = Some(dir);
        self
    }

    /// `-R`: swap the sides (show the changes from new to old).
    #[must_use]
    pub fn reverse(mut self, reverse: bool) -> DiffOptions {
        self.select.reverse = reverse;
        self
    }

    /// `-O<orderfile>`: list the files in the order of the glob patterns
    /// in `path` (one per line); paths matching no pattern come last.
    /// Without it `diff.orderFile` is used (relative to the top of the
    /// work tree); `/dev/null` turns ordering off.
    #[must_use]
    pub fn order_file(mut self, path: impl Into<PathBuf>) -> DiffOptions {
        self.select.order_file = Some(path.into());
        self
    }
}

/// The selection of one diff, compiled.
pub(crate) struct Prepared {
    pickaxe: Option<Pickaxe>,
    pickaxe_all: bool,
    filter: DiffFilter,
    relative: Option<BString>,
    reverse: bool,
    order: Vec<Vec<u8>>,
}

impl Prepared {
    /// Compile the selection of `options`; `core` gets the break setting.
    pub(crate) fn new(
        repo: &Repository,
        options: &DiffOptions,
        core: &mut diffcore::Options,
    ) -> Result<Prepared> {
        let s = &options.select;
        let invalid =
            |argument: String, message: String| Error::InvalidArgument { argument, message };
        if let Some(b) = s.break_rewrites {
            core.break_rewrites = Some(b);
        }
        let pickaxe = match (&s.pickaxe, s.find_objects.is_empty()) {
            (Some(_), false) => {
                return Err(invalid(
                    "--find-object".to_owned(),
                    msg::PICKAXE_EXCLUSIVE.to_owned(),
                ));
            }
            (None, false) => {
                if s.pickaxe_all {
                    return Err(invalid(
                        "--pickaxe-all".to_owned(),
                        msg::PICKAXE_ALL_WITH_FIND_OBJECT.to_owned(),
                    ));
                }
                Some(Pickaxe::Objects(s.find_objects.clone()))
            }
            (Some((pattern, kind)), true) => {
                let utf8 = rgit_porcelain::grep::pattern::utf8_locale(&*repo.env);
                Some(
                    Pickaxe::new(
                        pattern,
                        *kind == PickaxeKind::Grep,
                        *kind == PickaxeKind::Regex,
                        s.pickaxe_icase,
                        utf8,
                    )
                    .map_err(|m| invalid(pattern.clone(), m))?,
                )
            }
            (None, true) => None,
        };
        let mut filter = DiffFilter::default();
        if let Some(letters) = &s.filter {
            filter.parse_into(letters).map_err(|c| {
                invalid(
                    format!("--diff-filter={letters}"),
                    msg::unknown_change_class(c, letters),
                )
            })?;
        }
        let order_file = match &s.order_file {
            Some(p) => Some(p.clone()),
            None => repo
                .config
                .path("diff.orderfile", &*repo.env)
                .ok()
                .flatten()
                .map(|p| match repo.work_dir() {
                    Some(top) => top.join(p),
                    None => p,
                }),
        };
        let order = match order_file {
            Some(p) if p != std::path::Path::new("/dev/null") => {
                let data = std::fs::read(&p).map_err(|e| {
                    let shown = p.to_string_lossy().into_owned();
                    invalid(
                        shown.clone(),
                        msg::orderfile_failed(&shown, &rgit_messages::strerror(&e)),
                    )
                })?;
                rgit_porcelain::diff::order::parse(&data)
            }
            _ => Vec::new(),
        };
        Ok(Prepared {
            pickaxe,
            pickaxe_all: s.pickaxe_all,
            filter,
            relative: s.relative.clone(),
            reverse: s.reverse,
            order,
        })
    }

    /// `-R` and the `--relative` limit, before diffcore.
    pub(crate) fn before(&self, pairs: &mut Vec<Pair>) {
        if self.reverse {
            rgit_porcelain::diff::core::reverse(pairs);
        }
        if let Some(prefix) = &self.relative {
            pairs.retain(|p| p.path.starts_with(prefix) || p.old_path.starts_with(prefix));
        }
    }

    /// Diffcore (`core`), the pickaxe and the filter, then the order.
    pub(crate) fn transform(
        &self,
        pairs: Vec<Pair>,
        core: &diffcore::Options,
        hash: rgit_hash::HashKind,
        contents: &dyn diffcore::Contents<rgit_porcelain::diff::core::Extra>,
        converted: &dyn Fn(&CoreSide) -> Vec<u8>,
        text: bool,
    ) -> (Vec<Pair>, diffcore::Report) {
        let run = self.pickaxe.as_ref().map(|how| PickaxeRun {
            how,
            all: self.pickaxe_all,
            text,
        });
        let (mut pairs, report) = rgit_porcelain::diff::core::transform(
            pairs,
            core,
            run,
            &self.filter,
            hash,
            contents,
            &converted,
        );
        if !self.order.is_empty() {
            pairs.sort_by_cached_key(|p| {
                rgit_porcelain::diff::order::rank(&self.order, p.shown_path())
            });
        }
        (pairs, report)
    }

    /// The `--relative` directory (with its `/`).
    pub(crate) fn relative(&self) -> Option<&BString> {
        self.relative.as_ref()
    }
}

/// Cut the `--relative` directory off the paths of `pair`.
pub(crate) fn strip_relative(pair: &mut Pair, prefix: &[u8]) {
    for path in [&mut pair.path, &mut pair.old_path] {
        if let Some(rest) = path.strip_prefix(prefix) {
            *path = rest.to_vec();
        }
    }
}
