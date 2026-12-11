// SPDX-License-Identifier: MIT
//! Writing a list of file pairs in the requested formats
//! (Documentation/diff-format.adoc, diff-generate-patch.adoc): raw,
//! `--name-only`, `--name-status`, `--numstat`, `--stat`, `--shortstat`,
//! `--summary` and patches, in that order.

use std::io::Write;

use rgit_diff::diffcore::{self, Detect, filter::DiffFilter};
use rgit_diff::{
    PatchExtra, PatchFile, PatchOptions, diff_text, is_binary, quote_path, write_file_patch_extra,
};
use rgit_hash::{HashKind, ObjectId};
use rgit_object::Object;

use rgit_config::ConfigSet;

use super::collect::{GITLINK_MODE, Pair, Side, TREE_MODE, type_bits};
use super::color::{DiffColors, WsContext};
use super::driver::{DiffAttr, Drivers};
use super::external;
use super::options::SubmoduleFormat;
use super::options::{DiffOpts, Formats, usage_exit};
use super::stat::{self, FileStat, StatKind, StatLayout};
use crate::Die;
use crate::messages::diff as msg;
use crate::repository::Repo;
use rgit_diff::ws_rule::{self, WsRule};
use rgit_porcelain::diff::format::PathStyle;

use rgit_porcelain::diff::patch::suppress_blank_empty;

/// An abbreviation length of [`Output`]: the repository's default
/// (`core.abbrev` or derived from the number of objects), looked up when
/// the first id is written. Counting the objects lists every loose object
/// directory, which a diff without output does not need (#952).
pub const AUTO_ABBREV: usize = usize::MAX;

/// An abbreviated object id of a raw line, followed by "..." when
/// `GIT_PRINT_SHA1_ELLIPSIS` is `yes` (git(1), ENVIRONMENT).
pub fn raw_ellipsis(mut id: String, hash: HashKind) -> String {
    if id.len() < hash.hex_len()
        && std::env::var("GIT_PRINT_SHA1_ELLIPSIS").is_ok_and(|v| v.eq_ignore_ascii_case("yes"))
    {
        id.push_str("...");
    }
    id
}

/// Starts the output of an external program in rendered bytes
/// ([`Output::mark_external`]).
pub const EXTERNAL_START: &[u8] = b"\x00\x01rgit-external-start\x01\x00";
/// Ends it.
pub const EXTERNAL_END: &[u8] = b"\x00\x01rgit-external-end\x01\x00";

/// Output settings, resolved from options and configuration.
pub struct Output<'a> {
    pub repo: Option<&'a Repo>,
    /// Whether work tree files are converted to their blob form (not with
    /// `--no-index`).
    pub convert: bool,
    pub hash: HashKind,
    pub formats: Formats,
    pub nul: bool,
    pub reverse: bool,
    pub quote_high: bool,
    /// Digits of object ids in raw output; 0 for full ids,
    /// [`AUTO_ABBREV`] for the repository's default length.
    pub raw_abbrev: usize,
    /// Digits of object ids on `index` lines; 0 for full ids,
    /// [`AUTO_ABBREV`] for the repository's default length.
    pub index_abbrev: usize,
    pub patch: PatchOptions,
    pub stat: StatLayout,
    /// `git diff`: pairs whose sides turn out to be identical are dropped.
    pub porcelain: bool,
    /// Unmerged paths would need a combined diff in patch output.
    pub combined_unmerged: bool,
    /// Colours, when colouring.
    pub colors: Option<DiffColors>,
    /// `--compact-summary`: creations, deletions and mode changes go into
    /// the stat names ("(new)", "(gone)", "(mode +x)") instead of summary
    /// lines.
    pub compact_summary: bool,
    /// Break, rename and copy detection.
    pub core: diffcore::Options,
    /// `-S` / `-G` / `--find-object`.
    pub pickaxe: Option<Pickaxe>,
    pub pickaxe_all: bool,
    pub filter: DiffFilter,
    pub irreversible_delete: bool,
    /// `diff.suppressBlankEmpty`: empty context lines without the space.
    pub suppress_blank_empty: bool,
    /// `--submodule=<format>` (or `diff.submodule` for the porcelain).
    pub submodule_format: SubmoduleFormat,
    /// The rename limit that would have been needed (warned about after
    /// the output).
    limit_needed: std::cell::Cell<Option<(usize, bool)>>,
    /// `core.whitespace`.
    ws_rule: WsRule,
    /// `--ws-error-highlight` / `diff.wsErrorHighlight`.
    pub ws_highlight: u8,
    /// `--check` found whitespace errors.
    ws_errors: std::cell::Cell<bool>,
    /// `--word-diff` and the word regex (`--word-diff-regex`,
    /// `diff.wordRegex`).
    word_diff: Option<(super::words::Mode, Option<rgit_diff::WordRegex>)>,
    /// The word regex came from the command line (it beats the diff
    /// driver's `wordRegex`).
    word_regex_cli: bool,
    /// `--line-prefix`.
    pub line_prefix: Option<Vec<u8>>,
    /// The signs of added, removed and context lines
    /// (`--output-indicator-*`).
    pub indicators: [u8; 3],
    /// The patterns of `-O<orderfile>` / `diff.orderFile`.
    pub order: Vec<Vec<u8>>,
    /// Why the order file could not be read: git fails when there is
    /// something to order.
    pub order_error: Option<String>,
    /// `--rotate-to` / `--skip-to` (`true`).
    rotate_to: Option<(bool, Vec<u8>)>,
    /// See [`DiffOpts::rotate_lenient`].
    rotate_lenient: bool,
    /// `--output=<file>`, resolved.
    output: Option<std::path::PathBuf>,
    /// Standard input (`-`) and named pipes of `--no-index`, read once;
    /// they have no object id.
    pub streams: Vec<(std::path::PathBuf, Vec<u8>)>,
    /// Whether an external diff program may get the work tree file of a
    /// side whose contents it holds (as git does where the index was
    /// read: not for `diff <commit> <commit>`, blobs, log or show).
    pub worktree_files: bool,
    /// Whether the output of external diff programs goes into the
    /// rendered bytes (for commands that write it with other output
    /// later: log, show, diff-tree) instead of straight to the output.
    pub capture_external: bool,
    /// With [`Output::capture_external`]: the captured output of each
    /// program is put between [`EXTERNAL_START`] and [`EXTERNAL_END`]
    /// (for `log --graph`, which draws no graph beside it, like git).
    pub mark_external: bool,
    /// The index and its mtime, read when an external program first
    /// asks for a work tree file.
    ext_index: std::cell::OnceCell<Option<(rgit_index::Index, Option<rgit_index::Time>)>>,
    /// `--relative[=<path>]` / `diff.relative`: the directory prefix.
    pub relative: Option<Vec<u8>>,
    /// `--dirstat` parameters (with `diff.dirstat`).
    dirstat: super::dirstat::Params,
    /// `--color-moved` / `diff.colorMoved` and `--color-moved-ws` /
    /// `diff.colorMovedWS`.
    color_moved: (super::moved::Mode, super::moved::MovedWs),
    /// Diff drivers (the `diff` attribute).
    drivers: Drivers,
    /// The path the `diff` attribute was looked up for last, and the
    /// answer.
    last_diff_attr: std::cell::RefCell<Option<(Vec<u8>, DiffAttr)>>,
    /// `--attr-source` / `GIT_ATTR_SOURCE` / `attr.tree`: the tree the
    /// `diff` attribute is read from (see [`crate::attributes::tree_source`]).
    pub attr_tree: Option<Option<ObjectId>>,
    /// Outside a repository (`diff --no-index`): the configuration and the
    /// system and global attributes, for diff drivers.
    pub outside: Option<(
        ConfigSet,
        std::cell::RefCell<rgit_attr::Attributes<'static>>,
    )>,
    /// The textconv caches of the drivers that ran.
    textconv_caches:
        std::cell::RefCell<std::collections::HashMap<String, super::textconv_cache::Cache>>,
    /// Run textconv filters (`--textconv`).
    pub textconv: bool,
    /// External diff programs are allowed (`--ext-diff`): with the
    /// program of `GIT_EXTERNAL_DIFF` / `diff.external`, if any.
    pub external: Option<Option<external::Program>>,
    /// `-a`: no file is binary.
    pub text: bool,
    /// `--quiet`.
    pub quiet: bool,
    /// The command line chose the diff algorithm (it beats the driver's).
    cli_algorithm: bool,
    /// Output was written to `--output` already (by external diff
    /// programs): the rest is appended.
    output_started: std::cell::Cell<bool>,
}

/// `diff.submodule` (an unknown value is warned about and ignored).
fn submodule_format_config(repo: Option<&Repo>) -> SubmoduleFormat {
    let Some(v) = repo.and_then(|r| r.config.get("diff.submodule")) else {
        return SubmoduleFormat::Short;
    };
    let v = v.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
    SubmoduleFormat::parse(&v).unwrap_or_else(|| {
        eprintln!(
            "warning: {}",
            crate::messages::submodule::unknown_diff_submodule(&v)
        );
        SubmoduleFormat::Short
    })
}

pub use rgit_porcelain::diff::core::Pickaxe;

/// The settings [`Output::new`] and [`Output::set_color`] take from the
/// configuration and the environment, kept with the repository: `log -p`
/// and `log --stat` make an [`Output`] for every commit, and git reads
/// these once per command. A value is kept only once it was read without
/// an error (an error ends the command anyway).
#[derive(Default)]
pub struct ConfigCache {
    /// [`rgit_porcelain::diff::settings::Settings::read`], for plumbing
    /// (`[0]`) and porcelain (`[1]`).
    settings: [std::cell::OnceCell<std::rc::Rc<rgit_porcelain::diff::settings::Settings>>; 2],
    /// The context from `GIT_DIFF_OPTS`.
    diff_opts_context: std::cell::OnceCell<Option<usize>>,
    /// `diff.colorMoved` (porcelain).
    color_moved: std::cell::OnceCell<Option<super::moved::Mode>>,
    /// `core.whitespace`.
    ws_rule: std::cell::OnceCell<WsRule>,
    /// `diff.wsErrorHighlight`.
    ws_highlight: std::cell::OnceCell<u8>,
    /// `diff.relative`.
    relative: std::cell::OnceCell<bool>,
    /// `diff.submodule` (porcelain).
    submodule_format: std::cell::OnceCell<SubmoduleFormat>,
    /// `$COLUMNS` or 80.
    terminal_width: std::cell::OnceCell<usize>,
    /// Whether to colour, for the `--color` option it was decided for
    /// (porcelain, plumbing).
    color_on: [std::cell::OnceCell<(Option<rgit_config::color::ColorBool>, bool)>; 2],
    /// The colours from `color.diff.<slot>`.
    colors: std::cell::OnceCell<DiffColors>,
}

/// The value in `cell`, else `f()` (kept when it is not an error).
fn cached<T: Clone>(
    cell: &std::cell::OnceCell<T>,
    f: impl FnOnce() -> Result<T, Die>,
) -> Result<T, Die> {
    if let Some(v) = cell.get() {
        return Ok(v.clone());
    }
    let v = f()?;
    let _ = cell.set(v.clone());
    Ok(v)
}

/// The diffcore settings: those of the configuration
/// ([`rgit_porcelain::diff::settings::Settings::core`]), then the command
/// line.
fn core_options(mut core: diffcore::Options, opts: &DiffOpts) -> diffcore::Options {
    if let Some(d) = opts.detect {
        core.detect = d;
    }
    if opts.copies_harder && opts.detect != Some(Detect::Off) {
        core.detect = Detect::Copies;
    }
    core.find_copies_harder = opts.copies_harder;
    if let Some(s) = opts.rename_score {
        core.rename_score = s;
    }
    core.break_rewrites = opts.break_rewrites;
    if let Some(l) = opts.rename_limit {
        core.rename_limit = l;
    }
    if let Some(e) = opts.rename_empty {
        core.rename_empty = e;
    }
    core
}

/// Columns a prefix takes on the terminal (colour sequences take none).
fn visible_width(text: &[u8]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < text.len() {
        if text[i] == 0x1b && text.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < text.len() && !text[i].is_ascii_alphabetic() {
                i += 1;
            }
            i += 1;
            continue;
        }
        n += 1;
        i += 1;
    }
    n
}

/// The width of the terminal for `--stat`: `$COLUMNS`, else 80.
fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(80)
}

use rgit_porcelain::diff::format::compact_note;

/// A side with its contents loaded.
struct Loaded {
    mode: u32,
    oid: ObjectId,
    data: Vec<u8>,
    /// The output of the textconv filter, if one ran.
    conv: Option<Vec<u8>>,
    /// The textconv filter failed (fatal when the pair is shown).
    conv_failed: bool,
    /// Read from the object database (the textconv cache applies).
    from_odb: bool,
    /// Above `core.bigFileThreshold`: the size, the contents were not
    /// read (`data` is empty) and the file counts as binary.
    big: Option<u64>,
}

impl Loaded {
    /// The contents shown in patches.
    fn shown(&self) -> &[u8] {
        self.conv.as_deref().unwrap_or(&self.data)
    }

    /// The size of the contents.
    fn size(&self) -> usize {
        self.big.map_or(self.data.len(), |s| s as usize)
    }
}

/// A coloured patch that waits for --color-moved.
struct Pending {
    rule: WsRule,
    highlight: u8,
    old_data: Vec<u8>,
    new_data: Vec<u8>,
    new_symlink: bool,
    old_symlink: bool,
}

/// The top of the work tree (the current directory) for relative
/// configured paths.
fn r_top(repo: Option<&Repo>) -> std::path::PathBuf {
    repo.and_then(|r| r.setup.work_tree.clone())
        .unwrap_or_else(|| rgit_fs::path::current_dir().unwrap_or_default())
}

/// Whether two loaded sides have the same contents (by id; standard
/// input and pipes have none, their data decides).
fn same_contents(o: &Loaded, n: &Loaded) -> bool {
    if o.oid.is_null() || n.oid.is_null() {
        o.data == n.data
    } else {
        o.oid == n.oid
    }
}

fn is_file_mode(mode: u32) -> bool {
    mode != TREE_MODE && type_bits(mode) != GITLINK_MODE
}

impl<'a> Output<'a> {
    /// Settings from the options and the repository configuration.
    pub fn new(
        repo: Option<&'a Repo>,
        hash: HashKind,
        opts: &DiffOpts,
        formats: Formats,
        porcelain: bool,
    ) -> Result<Output<'a>, Die> {
        let config_bool = |key: &str| repo.and_then(|r| r.config.bool(key).ok().flatten());
        // Without a repository nothing is kept.
        let uncached = ConfigCache::default();
        let cache = repo.map_or(&uncached, |r| &r.diff_config);
        let default_abbrev = AUTO_ABBREV;
        let abbrev_len = |a: Option<usize>| match a {
            None => default_abbrev,
            Some(0) => 0,
            Some(n) => n.max(crate::repository::MIN_ABBREV),
        };
        let raw_abbrev = match opts.abbrev {
            None if porcelain => default_abbrev,
            None => 0,
            Some(a) => abbrev_len(a),
        };
        let index_abbrev = if opts.full_index {
            0
        } else {
            match opts.abbrev {
                Some(Some(n)) if n > 0 => n.max(crate::repository::MIN_ABBREV),
                _ => default_abbrev,
            }
        };
        // The `diff.*` settings, shared with the library (errors in git's
        // order: diff.context, diff.interHunkContext, diff.algorithm,
        // diff.renames, diff.renameLimit).
        let settings = cached(&cache.settings[usize::from(porcelain)], || {
            rgit_porcelain::diff::settings::Settings::read(repo.map(|r| &r.config), porcelain)
                .map(std::rc::Rc::new)
                .map_err(crate::repo_objects::die)
        })?;
        let mut diff = settings.diff.clone();
        if let Some(c) = opts.context {
            diff.context = c;
        }
        if let Some(c) = opts.interhunk {
            diff.interhunk_context = c;
        }
        // GIT_DIFF_OPTS=--unified=<n> or -u<n> wins over the command line
        // (Documentation/git.adoc).
        let env_context = cached(&cache.diff_opts_context, || {
            Ok(std::env::var("GIT_DIFF_OPTS").ok().and_then(|v| {
                v.strip_prefix("--unified=")
                    .or_else(|| v.strip_prefix("-u"))
                    .and_then(|n| n.parse::<usize>().ok())
            }))
        })?;
        if let Some(n) = env_context {
            diff.context = n;
        }
        if let Some(h) = opts.indent_heuristic {
            diff.indent_heuristic = h;
        }
        if let Some(a) = opts.algorithm {
            diff.algorithm = a;
        }
        if let Some(m) = opts.minimal {
            diff.minimal = m;
        }
        diff.anchors = opts.anchors.clone();
        diff.whitespace = opts.whitespace;
        diff.function_context = opts.function_context.unwrap_or(false);
        diff.ignore_blank_lines = opts.ignore_blank_lines;
        diff.ignore_regex = rgit_diff::IgnoreRegexes(opts.ignore_regex.clone());
        let quote_high = settings.quote_path;
        let (mut src, mut dst) = if porcelain && !opts.default_prefix {
            settings.prefixes()
        } else {
            (b"a/".to_vec(), b"b/".to_vec())
        };
        if opts.no_prefix {
            src.clear();
            dst.clear();
        }
        if let Some(p) = &opts.src_prefix {
            src = p.clone();
        }
        if let Some(p) = &opts.dst_prefix {
            dst = p.clone();
        }
        if opts.reverse {
            std::mem::swap(&mut src, &mut dst);
        }
        // diff.statNameWidth and diff.statGraphWidth apply to the
        // porcelain commands (not format-patch).
        let (stat_name_width, stat_graph_width) =
            (settings.stat_name_width, settings.stat_graph_width);
        let core = core_options(settings.core.clone(), opts);
        // diff.colorMoved / diff.colorMovedWS apply to the porcelain only.
        let config_value = |key: &str| {
            repo.filter(|_| porcelain)
                .and_then(|r| r.config.get(key))
                .map(|e| {
                    (
                        e.value.as_ref().map(|v| v.to_string()).unwrap_or_default(),
                        e,
                    )
                })
        };
        let configured_mode = if porcelain {
            cached(&cache.color_moved, || {
                match config_value("diff.colormoved") {
                    Some((v, e)) => match super::moved::Mode::parse(&v, true) {
                        Some(m) => Ok(Some(m)),
                        None => {
                            crate::messages::print_error(msg::COLOR_MOVED_MUST_BE);
                            Err(Die::Fatal(crate::revisions::unable_to_parse(
                                "diff.colormoved",
                                e,
                            )))
                        }
                    },
                    None => Ok(None),
                }
            })?
        } else {
            None
        };
        let moved_mode = match opts.color_moved {
            Some(Some(m)) => m,
            Some(None) => configured_mode
                .filter(|m| *m != super::moved::Mode::No)
                .unwrap_or(super::moved::Mode::Zebra),
            None => configured_mode.unwrap_or(super::moved::Mode::No),
        };
        let moved_ws = match opts.color_moved_ws {
            Some(w) => w,
            None => match config_value("diff.colormovedws") {
                Some((v, e)) => match super::moved::MovedWs::parse(&v) {
                    Ok(w) => w,
                    Err(reason) => {
                        crate::messages::print_error(&reason);
                        return Err(Die::Fatal(crate::revisions::unable_to_parse(
                            "diff.colormovedws",
                            e,
                        )));
                    }
                },
                None => super::moved::MovedWs::default(),
            },
        };
        let color_moved = (moved_mode, moved_ws);
        // File names on the command line are relative to the directory the
        // command started in.
        let cwd = repo.map_or_else(
            || rgit_fs::path::current_dir().unwrap_or_default(),
            |r| r.setup.original_cwd.clone(),
        );
        let orderfile = match &opts.orderfile {
            Some(o) => Some(cwd.join(&*crate::argv::path(o))),
            None if porcelain => repo
                .and_then(|r| {
                    r.config
                        .path("diff.orderfile", &rgit_config::SystemEnv::default())
                        .ok()
                })
                .flatten()
                .map(|p| r_top(repo).join(p)),
            None => None,
        };
        let mut order_error = None;
        let order = match orderfile {
            Some(p) if p != std::path::Path::new("/dev/null") => match std::fs::read(&p) {
                Ok(data) => super::order::parse(&data),
                Err(e) => {
                    order_error = Some(msg::orderfile_failed(
                        &opts
                            .orderfile
                            .clone()
                            .unwrap_or_else(|| rgit_bstr::from_os(p.as_os_str()).into_owned()),
                        &crate::global::strerror(&e),
                    ));
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };
        // diff.relative applies to the porcelain and format-patch.
        let relative_on = match &opts.relative {
            Some(r) => r.is_some(),
            None => {
                (porcelain || opts.format_patch)
                    && cached(&cache.relative, || {
                        Ok(config_bool("diff.relative") == Some(true))
                    })?
            }
        };
        let relative = match (&opts.relative, relative_on) {
            (_, false) => None,
            (Some(Some(Some(dir))), true) => Some(dir.as_bytes().to_vec()),
            _ => Some(repo.map(|r| r.prefix()).unwrap_or_default()),
        }
        .filter(|p| !p.is_empty());
        let mut dirstat = super::dirstat::Params::default();
        if formats.dirstat {
            if let Some(e) = repo.and_then(|r| r.config.get("diff.dirstat")) {
                let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                let errors = dirstat.apply(&v);
                if !errors.is_empty() {
                    eprint!("{}", msg::dirstat_config_errors(&errors.concat()));
                }
            }
            for v in opts.dirstat.iter().flatten() {
                dirstat.apply(v);
            }
        }
        let word_diff = match opts.word_diff {
            None => None,
            Some(mode) => {
                let regex = match &opts.word_regex {
                    Some(r) => Some(r.clone()),
                    None => match repo.and_then(|r| r.config.get("diff.wordregex")) {
                        Some(e) => {
                            let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                            Some(super::options::word_regex(&v)?)
                        }
                        None => None,
                    },
                };
                Some((mode, regex))
            }
        };
        let ws_rule = cached(&cache.ws_rule, || {
            Ok(match repo.and_then(|r| r.config.get("core.whitespace")) {
                Some(e) => {
                    let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                    for w in ws_rule::invalid_tab_widths(&v) {
                        eprintln!("warning: {}", msg::tab_width_out_of_range(w));
                    }
                    WsRule::parse(&v).map_err(|_| Die::Fatal(msg::WS_RULE_CONFLICT.to_string()))?
                }
                None => WsRule::default(),
            })
        })?;
        let ws_highlight = match opts.ws_error_highlight {
            Some(k) => k,
            None => cached(&cache.ws_highlight, || {
                match repo.and_then(|r| r.config.get("diff.wserrorhighlight")) {
                    Some(e) => {
                        let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                        let Some(k) = super::color::parse_highlight(&v) else {
                            crate::messages::print_error(&msg::unknown_config_value(
                                "diff.wserrorhighlight",
                                &v,
                            ));
                            return Err(Die::Fatal(crate::revisions::unable_to_parse(
                                "diff.wserrorhighlight",
                                e,
                            )));
                        };
                        Ok(k)
                    }
                    None => Ok(super::color::HIGHLIGHT_NEW),
                }
            })?,
        };
        if opts.pickaxe_both || (opts.pickaxe.is_some() && !opts.find_object.is_empty()) {
            return Err(Die::Fatal(msg::PICKAXE_EXCLUSIVE.to_string()));
        }
        if opts.pickaxe_all && !opts.find_object.is_empty() {
            return Err(Die::Fatal(msg::PICKAXE_ALL_WITH_FIND_OBJECT.to_string()));
        }
        let icase = opts.pickaxe_icase;
        let pickaxe = if !opts.find_object.is_empty() {
            if opts.found_objects.len() != opts.find_object.len() {
                return Err(usage_exit(msg::unable_to_resolve(&opts.find_object[0])));
            }
            Some(Pickaxe::Objects(opts.found_objects.clone()))
        } else {
            match &opts.pickaxe {
                None => None,
                Some((true, _)) if opts.pickaxe_regex => {
                    return Err(Die::Fatal(msg::G_WITH_PICKAXE_REGEX.to_string()));
                }
                Some((grep, p)) => Some(
                    Pickaxe::new(
                        p,
                        *grep,
                        opts.pickaxe_regex,
                        icase,
                        crate::grep::pattern::utf8_locale(),
                    )
                    .map_err(Die::Fatal)?,
                ),
            }
        };
        Ok(Output {
            core,
            pickaxe,
            pickaxe_all: opts.pickaxe_all,
            filter: opts.diff_filter.clone(),
            irreversible_delete: opts.irreversible_delete,
            suppress_blank_empty: settings.suppress_blank_empty,
            submodule_format: match opts.submodule_format {
                Some(f) => f,
                None if porcelain => *cache
                    .submodule_format
                    .get_or_init(|| submodule_format_config(repo)),
                None => SubmoduleFormat::Short,
            },
            limit_needed: std::cell::Cell::new(None),
            ws_rule,
            ws_highlight,
            ws_errors: std::cell::Cell::new(false),
            word_diff,
            word_regex_cli: opts.word_regex.is_some(),
            color_moved,
            dirstat,
            relative,
            streams: Vec::new(),
            worktree_files: true,
            capture_external: false,
            mark_external: false,
            ext_index: std::cell::OnceCell::new(),
            line_prefix: opts.line_prefix.clone(),
            indicators: [
                opts.indicators[0].unwrap_or(b'+'),
                opts.indicators[1].unwrap_or(b'-'),
                opts.indicators[2].unwrap_or(b' '),
            ],
            order,
            order_error,
            rotate_to: opts
                .rotate_to
                .as_ref()
                .map(|(s, p)| (*s, p.as_bytes().to_vec())),
            rotate_lenient: opts.rotate_lenient,
            output: opts
                .output
                .as_ref()
                .map(|o| cwd.join(&*crate::argv::path(o))),
            drivers: Drivers::default(),
            last_diff_attr: Default::default(),
            attr_tree: None,
            outside: None,
            textconv_caches: Default::default(),
            textconv: opts.textconv.unwrap_or(false),
            external: opts
                .ext_diff
                .unwrap_or(false)
                .then(|| external::global(repo.map(|r| &r.config))),
            text: opts.text,
            quiet: opts.quiet,
            cli_algorithm: opts.algorithm.is_some() || opts.minimal.is_some(),
            output_started: std::cell::Cell::new(false),
            repo,
            convert: repo.is_some(),
            hash,
            formats,
            nul: opts.nul,
            reverse: opts.reverse,
            quote_high,
            raw_abbrev,
            index_abbrev,
            patch: PatchOptions {
                diff,
                // Not consulted: the `index` lines go through `abbrev`.
                abbrev: if index_abbrev == AUTO_ABBREV {
                    7
                } else {
                    index_abbrev
                },
                quote_path: quote_high,
                src_prefix: src,
                dst_prefix: dst,
                text: opts.text,
                binary: opts.binary,
            },
            stat: StatLayout {
                // The terminal width (porcelain) or 80, less the
                // --line-prefix.
                width: opts.stat_width.unwrap_or_else(|| {
                    let w = if porcelain {
                        *cache.terminal_width.get_or_init(terminal_width)
                    } else {
                        80
                    };
                    let prefix = opts.line_prefix.as_deref().map_or(0, visible_width);
                    w.saturating_sub(prefix).max(1)
                }),
                name_width: opts.stat_name_width.or(stat_name_width),
                graph_width: opts.stat_graph_width.or(stat_graph_width),
                count: opts.stat_count,
            },
            porcelain,
            combined_unmerged: false,
            compact_summary: opts.compact_summary,
            colors: None,
        })
    }

    /// Decide about colours: `--color` (`opts.color`), and for `git diff`
    /// (`porcelain`) also `color.diff` and `color.ui`.
    pub fn set_color(&mut self, opts: &DiffOpts) -> Result<(), Die> {
        let empty = ConfigSet::new();
        let config = self.repo.map_or(&empty, |r| &r.config);
        let uncached = ConfigCache::default();
        let cache = self.repo.map_or(&uncached, |r| &r.diff_config);
        let decide = || {
            if self.porcelain {
                // `diff.color` is the old name of `color.diff`.
                let var =
                    if config.get("color.diff").is_none() && config.get("diff.color").is_some() {
                        "diff.color"
                    } else {
                        "color.diff"
                    };
                crate::color::want(config, Some(var), opts.color)
            } else {
                match opts.color {
                    Some(c) => crate::color::want(config, None, Some(c)),
                    None => Ok(false),
                }
            }
        };
        // Kept for the `--color` it was decided for.
        let cell = &cache.color_on[usize::from(self.porcelain)];
        let on = match cell.get() {
            Some((cli, on)) if *cli == opts.color => *on,
            _ => {
                let on = decide()?;
                let _ = cell.set((opts.color, on));
                on
            }
        };
        self.colors = if on {
            Some(cached(&cache.colors, || super::color::from_config(config))?)
        } else {
            None
        };
        Ok(())
    }

    /// Set the mnemonic prefixes (`diff.mnemonicPrefix`) for `git diff`.
    pub fn mnemonic(&mut self, opts: &DiffOpts, src: &str, dst: &str) {
        let on = self
            .repo
            .and_then(|r| r.config.bool("diff.mnemonicprefix").ok().flatten())
            == Some(true);
        if !on
            || opts.no_prefix
            || opts.default_prefix
            || opts.src_prefix.is_some()
            || opts.dst_prefix.is_some()
        {
            return;
        }
        if self.patch.src_prefix.is_empty() {
            return;
        }
        let (mut s, mut d) = (
            format!("{src}/").into_bytes(),
            format!("{dst}/").into_bytes(),
        );
        if self.reverse {
            std::mem::swap(&mut s, &mut d);
        }
        self.patch.src_prefix = s;
        self.patch.dst_prefix = d;
    }

    /// `len` with [`AUTO_ABBREV`] resolved.
    pub fn abbrev_len(&self, len: usize) -> usize {
        match (len, self.repo) {
            (AUTO_ABBREV, Some(r)) => r.default_abbrev(),
            (AUTO_ABBREV, None) => 7,
            _ => len,
        }
    }

    fn abbrev(&self, id: &ObjectId, len: usize) -> String {
        let len = self.abbrev_len(len);
        if len == 0 {
            return id.to_hex();
        }
        if id.is_null() {
            return "0".repeat(len.min(id.to_hex().len()));
        }
        match self.repo {
            Some(r) => r.abbrev(id, len),
            None => id.to_hex_with_len(len),
        }
    }

    fn read_file(&self, side: &Side) -> Result<Vec<u8>, Die> {
        let path = side.file.as_ref().expect("file side");
        if let Some((_, data)) = self.streams.iter().find(|(p, _)| p == path) {
            return Ok(data.clone());
        }
        let res = if type_bits(side.mode) == 0o120000 {
            // Without symlink support the work tree holds a plain file that
            // carries the link target (the mode comes from the index).
            rgit_fs::read_link_bytes(path).or_else(|e| std::fs::read(path).map_err(|_| e))
        } else {
            std::fs::read(path)
        };
        res.map_err(|_| Die::Error(msg::read_failed(&path.to_string_lossy()), 1))
    }

    /// The contents of `side` at `path` (work tree files in their blob
    /// form).
    pub fn contents(&self, side: &Side, path: &[u8]) -> Result<Vec<u8>, Die> {
        self.load(side, path).map(|l| l.data)
    }

    fn load(&self, side: &Side, path: &[u8]) -> Result<Loaded, Die> {
        if let (Some(dir), GITLINK_MODE) = (&side.file, type_bits(side.mode)) {
            // A submodule in the work tree: the commit checked out there.
            let oid = match crate::repository::submodule_head(dir, self.hash) {
                Some(oid) => oid,
                None if self.formats.needs_content()
                    && crate::repository::submodule_of_other_hash(dir, self.hash) =>
                {
                    eprintln!("error: {}", crate::messages::add::DIFFERENT_HASH);
                    return Err(Die::Fatal(format!(
                        "cannot hash {}",
                        String::from_utf8_lossy(path)
                    )));
                }
                None => side.oid,
            };
            return Ok(Loaded {
                mode: side.mode,
                oid,
                data: format!("Subproject commit {}\n", oid.to_hex()).into_bytes(),
                conv: None,
                conv_failed: false,
                from_odb: false,
                big: None,
            });
        }
        if side.file.is_some() {
            let mut data = self.read_file(side)?;
            if let (Some(repo), true) = (self.repo, self.convert && is_file_mode(side.mode)) {
                let conv = repo.converter()?;
                let opts = rgit_convert::Options::inspect(conv.config());
                data = conv.to_git(path, data, opts)?;
            }
            // Standard input and pipes have no object id.
            let stream = side
                .file
                .as_ref()
                .is_some_and(|f| self.streams.iter().any(|(p, _)| p == f));
            let oid = if stream {
                ObjectId::null(self.hash)
            } else {
                rgit_hash::hash_object(self.hash, "blob", &data)
                    .map_err(|e| Die::Fatal(e.to_string()))?
            };
            return Ok(Loaded {
                mode: side.mode,
                oid,
                data,
                conv: None,
                conv_failed: false,
                from_odb: false,
                big: None,
            });
        }
        let data = if is_file_mode(side.mode) {
            match self.repo.map(|r| r.read_object(&side.oid)) {
                Some(Some(Object::Blob(b))) => b.data,
                // A missing object (e.g. the null id in a bogus tree).
                Some(None) => return Err(Die::Fatal(msg::unable_to_read_blob(&side.oid.to_hex()))),
                _ => Vec::new(),
            }
        } else if type_bits(side.mode) == GITLINK_MODE {
            format!("Subproject commit {}\n", side.oid.to_hex()).into_bytes()
        } else {
            Vec::new()
        };
        Ok(Loaded {
            mode: side.mode,
            oid: side.oid,
            data,
            conv: None,
            conv_failed: false,
            from_odb: self.repo.is_some() && is_file_mode(side.mode),
            big: None,
        })
    }

    /// [`Output::load`] for a pair to be shown: contents above
    /// `core.bigFileThreshold` are not read (only hashed when they come
    /// from the work tree), as git treats such files as binary.
    ///
    /// With `whole` large contents are read and judged like others (as
    /// git does for `--text`, and for `--binary` without a diffstat).
    fn load_shown(&self, side: &Side, path: &[u8], whole: bool) -> Result<Loaded, Die> {
        if whole {
            return self.load(side, path);
        }
        if let Some(mut l) = self.load_big(side, path) {
            // A binary patch needs the contents; the file still counts
            // as binary.
            if self.patch.binary && self.formats.patch {
                l.data = self.load(side, path)?.data;
            }
            return Ok(l);
        }
        self.load(side, path)
    }

    fn load_big(&self, side: &Side, path: &[u8]) -> Option<Loaded> {
        let repo = self.repo?;
        if let Some(file) = &side.file {
            if self.streams.iter().any(|(p, _)| p == file) {
                return None;
            }
        }
        let (oid, size) =
            rgit_porcelain::diff::patch::big_side(repo.odb(), self.hash, side, || {
                self.convert && repo.converter().map_or(true, |c| c.converts(path))
            })?;
        let from_odb = side.file.is_none();
        Some(Loaded {
            mode: side.mode,
            oid,
            data: Vec::new(),
            conv: None,
            conv_failed: false,
            from_odb,
            big: Some(size),
        })
    }

    /// How raw and name lines write paths.
    fn path_style(&self) -> PathStyle {
        PathStyle {
            nul: self.nul,
            quote: self.quote_high,
        }
    }

    fn display_name(&self, p: &Pair) -> Vec<u8> {
        rgit_porcelain::diff::format::display_name(p, self.quote_high)
    }

    /// The contents of a side for diffcore (unreadable contents are empty;
    /// the output reports the error later).
    fn core_contents(&self, side: &rgit_porcelain::diff::core::CoreSide) -> Vec<u8> {
        let s = rgit_porcelain::diff::core::side_of(side);
        self.load(&s, &side.path)
            .map(|l| l.data)
            .unwrap_or_default()
    }

    /// Run the diffcore transformations (break, rename/copy detection,
    /// pickaxe, `--diff-filter`) on the pairs.
    pub fn diffcore(&self, pairs: Vec<Pair>) -> Result<Vec<Pair>, Die> {
        self.diffcore_with(pairs, true)
    }

    /// A partial clone fetches the blobs the diff will read in one batch
    /// (`Documentation/technical/partial-clone.adoc`): both sides of every
    /// pair when the output shows contents, else the added and deleted
    /// blobs that inexact rename or copy detection compares.
    fn prefetch(&self, pairs: &[Pair]) {
        let Some(repo) = self.repo else {
            return;
        };
        if !crate::promisor::lazy().enabled() {
            return;
        }
        let blob = |s: &Option<Side>| {
            s.as_ref()
                .filter(|s| s.file.is_none() && s.mode & 0o170000 != 0o160000 && !s.oid.is_null())
                .map(|s| s.oid)
        };
        let mut ids: Vec<ObjectId> = Vec::new();
        if self.formats.needs_content() || self.pickaxe.is_some() {
            for p in pairs {
                let (old, new) = (blob(&p.old), blob(&p.new));
                if old == new {
                    continue;
                }
                ids.extend(old);
                ids.extend(new);
            }
        } else if self.core.detect != Detect::Off || self.core.break_rewrites.is_some() {
            if self.core.break_rewrites.is_some() {
                // Every modified file may be a complete rewrite.
                for p in pairs {
                    if let (Some(old), Some(new)) = (blob(&p.old), blob(&p.new)) {
                        if old != new {
                            ids.push(old);
                            ids.push(new);
                        }
                    }
                }
            }
            let deleted: Vec<ObjectId> = pairs
                .iter()
                .filter(|p| p.new.is_none())
                .filter_map(|p| blob(&p.old))
                .collect();
            let added: Vec<ObjectId> = pairs
                .iter()
                .filter(|p| p.old.is_none())
                .filter_map(|p| blob(&p.new))
                .collect();
            let lone_deleted: Vec<ObjectId> = deleted
                .iter()
                .filter(|d| !added.contains(d))
                .copied()
                .collect();
            let lone_added: Vec<ObjectId> = added
                .iter()
                .filter(|a| !deleted.contains(a))
                .copied()
                .collect();
            if !lone_deleted.is_empty() && !lone_added.is_empty() {
                ids.extend(lone_deleted);
                ids.extend(lone_added);
            }
        }
        if !ids.is_empty() {
            repo.odb().prefetch(&ids);
        }
    }

    /// Whether a pickaxe (`-S`, `-G`, `--find-object`) is set.
    pub fn has_pickaxe(&self) -> bool {
        self.pickaxe.is_some()
    }

    /// [`Output::diffcore`], with the pickaxe only when `pickaxe`.
    pub fn diffcore_with(&self, pairs: Vec<Pair>, pickaxe: bool) -> Result<Vec<Pair>, Die> {
        self.prefetch(&pairs);
        let pick = self.pickaxe.as_ref().filter(|_| pickaxe);
        type Extra = rgit_porcelain::diff::core::Extra;
        let contents = |s: &diffcore::Side<Extra>| self.core_contents(s);
        // With textconv the pickaxe looks at the converted text (and a
        // failing filter is fatal).
        let conv_failed = std::cell::Cell::new(false);
        let converted = |s: &diffcore::Side<Extra>| {
            let data = self.core_contents(s);
            if !self.textconv || !is_file_mode(s.mode) || type_bits(s.mode) == 0o120000 {
                return data;
            }
            match self
                .diff_attr(&s.path)
                .ok()
                .and_then(|a| a.textconv().map(str::to_owned))
            {
                Some(cmd) => super::driver::run_textconv(&cmd, &data).unwrap_or_else(|()| {
                    conv_failed.set(true);
                    Vec::new()
                }),
                None => data,
            }
        };
        let run = pick.map(|how| rgit_porcelain::diff::core::PickaxeRun {
            how,
            all: self.pickaxe_all,
            // `-a`, and textconv output, count as text.
            text: matches!(how, Pickaxe::Grep(_))
                && (self.text || (self.textconv && self.any_textconv())),
        });
        let (pairs, report) = rgit_porcelain::diff::core::transform(
            pairs,
            &self.core,
            run,
            &self.filter,
            self.hash,
            &contents,
            &converted,
        );
        if let Some(n) = report.rename_limit_needed {
            self.limit_needed
                .set(Some((n, report.copies_from_modified_only)));
        }
        if conv_failed.get() {
            return Err(Die::Fatal(
                crate::messages::userdiff::UNABLE_TO_READ_FILES.into(),
            ));
        }
        Ok(pairs)
    }

    /// Write everything; returns the output and whether there were changes.
    pub fn render(&self, mut pairs: Vec<Pair>) -> Result<(Vec<u8>, bool), Die> {
        if self.reverse {
            rgit_porcelain::diff::core::reverse(&mut pairs);
        }
        // --no-index: files that are only on one side get their ids
        // (hashed for rename detection) when both added and deleted files
        // make rename detection run.
        let renames_ran = self.core.detect != Detect::Off
            && pairs.iter().any(|p| p.old.is_none())
            && pairs.iter().any(|p| p.new.is_none());
        // --relative: only paths below the directory, shown without it.
        if let Some(prefix) = &self.relative {
            pairs.retain(|p| p.path.starts_with(prefix) || p.old_path.starts_with(prefix));
        }
        let mut pairs = self.diffcore(pairs)?;
        if let Some(e) = &self.order_error {
            if !pairs.is_empty() {
                return Err(Die::Fatal(e.clone()));
            }
        }
        if !self.order.is_empty() {
            pairs.sort_by_cached_key(|p| super::order::rank(&self.order, p.shown_path()));
        }
        if let Some((skip, path)) = &self.rotate_to {
            let found = if self.rotate_lenient {
                // The first path at or after it; none: the diff unchanged.
                pairs.iter().position(|p| p.shown_path() >= &path[..])
            } else {
                let Some(at) = pairs.iter().position(|p| p.shown_path() == &path[..]) else {
                    return Err(Die::Fatal(msg::no_such_path_in_diff(
                        &String::from_utf8_lossy(path),
                    )));
                };
                Some(at)
            };
            if let Some(at) = found {
                let mut rest = pairs.split_off(at);
                if !skip {
                    rest.append(&mut pairs);
                }
                pairs = rest;
            }
        }
        if self.combined_unmerged && self.formats.patch && pairs.iter().any(|p| p.unmerged) {
            return Err(Die::Fatal(msg::not_supported(
                "combined diff of unmerged paths",
            )));
        }
        let f = self.formats;
        let whole = self.patch.text || (self.patch.binary && !(f.stat || f.numstat || f.shortstat));
        // Load contents where needed.
        // `-w`, `-I` and friends drop pairs whose differences are all
        // ignored, from every format (not `--ignore-blank-lines` alone).
        let d = &self.patch.diff;
        let check = d.whitespace.any() || !d.ignore_regex.0.is_empty();
        let shown = f.needs_content() || f.summary || check;
        // `--quiet` asks the drivers only where external programs are
        // allowed (`--ext-diff`, the default of `git diff`), as git does:
        // then a textconv filter may make the two sides equal, too.
        let external = self.quiet && self.external.is_some();
        let textconv = self.textconv && (f.patch || external);
        if self.quiet && !shown && !f.any() && self.relative.is_none() && pairs.iter().all(stored) {
            return Ok((Vec::new(), self.quiet_stored(&pairs, textconv, whole)?));
        }
        let mut loaded: Vec<(Option<Loaded>, Option<Loaded>)> = Vec::with_capacity(pairs.len());
        let mut keep = Vec::with_capacity(pairs.len());
        for p in &pairs {
            let has_file = p.old.iter().chain(p.new.iter()).any(|s| s.file.is_some());
            // `--quiet` alone asks for the contents only where a textconv
            // filter may make the two sides equal or an external program
            // tells: any other pair is a change by its ids, unread.
            let wanted =
                shown || (external && !p.unmerged && self.driver_wants_contents(p, textconv)?);
            let load = !p.unmerged && (wanted || (self.porcelain && has_file));
            let (mut o, mut n) = if load {
                (
                    p.old
                        .as_ref()
                        .map(|s| self.load_shown(s, &p.old_path, whole))
                        .transpose()?,
                    p.new
                        .as_ref()
                        .map(|s| self.load_shown(s, &p.path, whole))
                        .transpose()?,
                )
            } else {
                (None, None)
            };
            // A work tree file of the same size as the other side is read
            // to see whether it changed at all, and then its contents
            // decide whether it is binary (as in git).
            if let (Some(ol), Some(nl)) = (&o, &n) {
                if (ol.big.is_some() || nl.big.is_some()) && has_file && ol.size() == nl.size() {
                    o = p
                        .old
                        .as_ref()
                        .map(|s| self.load(s, &p.old_path))
                        .transpose()?;
                    n = p.new.as_ref().map(|s| self.load(s, &p.path)).transpose()?;
                }
            }
            // (Standard input has no id: its contents decide.)
            let same = match (&o, &n) {
                (Some(o), Some(n)) => o.mode == n.mode && same_contents(o, n),
                // Sides left unread for `--quiet` are the same by their ids.
                _ => {
                    self.quiet
                        && !load
                        && !p.unmerged
                        && matches!((&p.old, &p.new), (Some(o), Some(n)) if o.mode == n.mode
                            && !o.oid.is_null()
                            && o.oid == n.oid)
                }
            };
            let ignored = check
                && !p.is_rename()
                && matches!((&o, &n), (Some(o), Some(n)) if o.mode == n.mode
                    && is_file_mode(o.mode)
                    && !is_binary(&o.data)
                    && !is_binary(&n.data)
                    && diff_text(&o.data, &n.data, d).hunks.is_empty());
            let k =
                !(self.porcelain && same && !p.is_rename() && p.dirty_submodule == 0) && !ignored;
            // Pairs that drop out (e.g. only stat-dirty files) never run
            // the textconv filter (t4042).
            if textconv && load && k {
                if let Some(l) = o.as_mut() {
                    self.apply_textconv(&p.old_path, l)?;
                }
                if let Some(l) = n.as_mut() {
                    self.apply_textconv(&p.path, l)?;
                }
            }
            keep.push(k);
            // A pair that drops out (stat-dirty files with the same
            // contents) must not keep its contents until the end: with
            // every file of a checkout stat-dirty that is all of them.
            loaded.push(if k { (o, n) } else { (None, None) });
        }
        let mut items: Vec<(Pair, Option<Loaded>, Option<Loaded>)> = Vec::new();
        // The full paths (for attributes) before --relative cuts them.
        let mut full_paths: Vec<Vec<u8>> = Vec::new();
        let mut full_old_paths: Vec<Vec<u8>> = Vec::new();
        for ((mut p, (o, n)), k) in pairs.into_iter().zip(loaded).zip(keep) {
            if k {
                full_paths.push(p.path.clone());
                full_old_paths.push(p.old_path.clone());
                if let Some(prefix) = &self.relative {
                    let strip = |path: &mut Vec<u8>| {
                        if let Some(rest) = path.strip_prefix(&prefix[..]) {
                            *path = rest.strip_prefix(b"/").unwrap_or(rest).to_vec();
                        }
                    };
                    strip(&mut p.path);
                    strip(&mut p.old_path);
                }
                items.push((p, o, n));
            }
        }
        // Whether each pair counts as a change: textconv output that is
        // the same on both sides shows no patch and no change.
        let mut item_changed: Vec<bool> = items
            .iter()
            .map(|(p, o, n)| !textconv_equal(p, o, n))
            .collect();
        if self.quiet {
            self.external_quiet(&items, &mut item_changed)?;
        }
        let mut out = Vec::new();

        if f.raw {
            // After the content check git shows the hashed work tree files.
            let hashed = check;
            for (p, o, n) in &items {
                let null = ObjectId::null(self.hash);
                let one_sided = p.old.is_none() || p.new.is_none() || p.is_rename();
                let id = |s: &Side, l: &Option<Loaded>| match l {
                    Some(l) if hashed && s.file.is_some() => l.oid,
                    // --no-index files have no ids in raw output, except
                    // after rename detection.
                    _ if !self.convert && s.file.is_some() && !(one_sided && renames_ran) => null,
                    _ => s.oid,
                };
                let oo = p.old.as_ref().map_or(null, |s| id(s, o));
                let no = p.new.as_ref().map_or(null, |s| id(s, n));
                self.path_style().write_raw(
                    &mut out,
                    p,
                    &raw_ellipsis(self.abbrev(&oo, self.raw_abbrev), self.hash),
                    &raw_ellipsis(self.abbrev(&no, self.raw_abbrev), self.hash),
                );
            }
        }
        if f.name_only || f.name_status {
            for (p, _, _) in &items {
                if f.name_status {
                    self.path_style().write_status(&mut out, p);
                } else {
                    // The new side's name (they differ for --no-index and
                    // blob pairs).
                    self.path_style().write_path(&mut out, &p.path);
                }
            }
        }

        // Pairs with a visible content or mode difference.
        let differs = |p: &Pair, o: &Option<Loaded>, n: &Option<Loaded>| -> bool {
            if p.unmerged || p.is_rename() || p.dirty_submodule != 0 {
                return true;
            }
            !matches!((o, n), (Some(o), Some(n)) if same_contents(o, n) && o.mode == n.mode)
        };
        let mut stats: Vec<FileStat> = Vec::new();
        let mut names: Vec<Vec<u8>> = Vec::new();
        if f.numstat || f.stat || f.shortstat {
            for (p, o, n) in &items {
                if !differs(p, o, n) {
                    continue;
                }
                let is_file = |s: &Option<Side>| s.as_ref().is_none_or(|s| s.mode != TREE_MODE);
                if !p.unmerged && (!is_file(&p.old) || !is_file(&p.new)) {
                    continue;
                }
                let kind = if p.unmerged {
                    StatKind::Unmerged
                } else {
                    let od = o.as_ref().map_or(&[][..], |l| &l.data[..]);
                    let nd = n.as_ref().map_or(&[][..], |l| &l.data[..]);
                    let same = matches!((o, n), (Some(o), Some(n)) if same_contents(o, n));
                    let binary = self.pair_binary(p, o.as_ref(), n.as_ref(), false)?;
                    if binary && same {
                        StatKind::BinarySame
                    } else if binary {
                        StatKind::Binary {
                            old_size: o.as_ref().map_or(0, Loaded::size),
                            new_size: n.as_ref().map_or(0, Loaded::size),
                        }
                    } else {
                        let same = matches!((o, n), (Some(o), Some(n)) if same_contents(o, n));
                        if p.is_rewrite() {
                            StatKind::Text {
                                added: rgit_diff::split_lines(nd).len(),
                                deleted: rgit_diff::split_lines(od).len(),
                            }
                        } else if same {
                            StatKind::Text {
                                added: 0,
                                deleted: 0,
                            }
                        } else {
                            let d = diff_text(od, nd, &self.patch.diff);
                            StatKind::Text {
                                added: d.stats.insertions,
                                deleted: d.stats.deletions,
                            }
                        }
                    }
                };
                // Only ignored differences (`-w`, `--ignore-blank-lines`).
                let same_mode = matches!((&p.old, &p.new), (Some(a), Some(b)) if a.mode == b.mode);
                if matches!(
                    kind,
                    StatKind::Text {
                        added: 0,
                        deleted: 0
                    }
                ) && same_mode
                    && !p.is_rename()
                    && self.patch.diff.ignores_changes()
                {
                    continue;
                }
                let mut name = self.display_name(p);
                names.push(if self.nul && p.is_rename() {
                    let mut n = vec![0];
                    n.extend_from_slice(&p.old_path);
                    n.push(0);
                    n.extend_from_slice(&p.path);
                    n
                } else if self.nul {
                    p.path.clone()
                } else {
                    name.clone()
                });
                if self.compact_summary {
                    if let Some(note) = compact_note(p.old.as_ref(), p.new.as_ref()) {
                        name.extend_from_slice(format!(" ({note})").as_bytes());
                    }
                }
                stats.push(FileStat { name, kind });
            }
        }
        if f.numstat {
            stat::write_numstat(&mut out, &stats, &names, self.nul);
        }
        if f.stat {
            let colors = self
                .colors
                .as_ref()
                .map(|c| (c.new.as_str(), c.old.as_str()));
            stat::write_stat(&mut out, &stats, &self.stat, colors);
        } else if f.shortstat && !stats.is_empty() {
            stat::write_summary_line(&mut out, &stats);
        }
        if f.dirstat {
            let mut files: Vec<(Vec<u8>, u64)> = Vec::new();
            for (p, o, n) in &items {
                if p.unmerged || !differs(p, o, n) {
                    continue;
                }
                let od = o.as_ref().map_or(&[][..], |l| &l.data[..]);
                let nd = n.as_ref().map_or(&[][..], |l| &l.data[..]);
                let same = matches!((o, n), (Some(o), Some(n)) if same_contents(o, n));
                let dmg = if same {
                    0
                } else {
                    let lines = if is_binary(od) || is_binary(nd) {
                        None
                    } else if self.dirstat.measure == super::dirstat::Measure::Lines {
                        let d = diff_text(od, nd, &self.patch.diff);
                        Some((d.stats.insertions, d.stats.deletions))
                    } else {
                        Some((0, 0))
                    };
                    super::dirstat::damage(self.dirstat.measure, od, nd, lines)
                };
                files.push((p.shown_path().to_vec(), dmg));
            }
            super::dirstat::write(&mut out, &mut files, &self.dirstat);
        }
        if f.summary && !self.compact_summary {
            for (k, (p, o, n)) in items.iter().enumerate() {
                if p.unmerged || !differs(p, o, n) {
                    continue;
                }
                // (--relative does not cut the names here.)
                let mut full = p.clone();
                full.path = full_paths[k].clone();
                full.old_path = full_old_paths[k].clone();
                let name = self.display_name(&full);
                rgit_porcelain::diff::format::write_summary(&mut out, p, &name);
            }
        }
        if f.patch || f.check {
            if f.patch
                && !items.is_empty()
                && (f.raw || f.numstat || f.stat || f.shortstat || f.summary)
            {
                // The line terminator (NUL with `-z`, t4070).
                out.push(if self.nul { 0 } else { b'\n' });
            }
            let abbrev = |id: &ObjectId| self.abbrev(id, self.index_abbrev);
            // The whitespace rules of each path (`core.whitespace`, the
            // `whitespace` attribute), for colours and `--check`.
            let need_rules = f.check || self.colors.is_some();
            let need_driver = self.word_diff.is_some() && !self.word_regex_cli;
            let base_rule = self.ws_rule;
            let index = match (need_rules || need_driver, self.repo) {
                (true, Some(r)) => r.read_index().ok().map(|(i, _)| i),
                _ => None,
            };
            let mut attrs = match (self.repo, &index) {
                (Some(r), Some(i)) => Some(crate::attributes::open(r, i, None, false)),
                _ => None,
            };
            let ws_id = attrs.as_mut().map(|a| a.id(b"whitespace"));
            let marker_id = attrs.as_mut().map(|a| a.id(b"conflict-marker-size"));
            let diff_id = attrs.as_mut().map(|a| a.id(b"diff"));
            // `diff.<driver>.wordRegex` of the path's `diff` attribute.
            let mut driver_regex = |path: &[u8]| -> Result<Option<rgit_diff::WordRegex>, Die> {
                let (Some(a), Some(id), Some(repo)) = (attrs.as_mut(), diff_id, self.repo) else {
                    return Ok(None);
                };
                let rgit_attr::State::Value(drv) = a.lookup(path, false).get(id).clone() else {
                    return Ok(None);
                };
                let attr = self
                    .drivers
                    .resolve(&repo.config, &rgit_attr::State::Value(drv))?;
                Ok(attr.driver().and_then(|d| d.word_regex.clone()))
            };
            let mut driver_regexes = Vec::new();
            if need_driver {
                for path in &full_paths {
                    driver_regexes.push(driver_regex(path)?);
                }
            }
            // The whitespace rule and the `conflict-marker-size` (for
            // `--check`) of a path.
            let mut rule_for = |path: &[u8]| -> Result<(WsRule, usize), Die> {
                let (Some(a), Some(id), Some(marker_id)) = (attrs.as_mut(), ws_id, marker_id)
                else {
                    return Ok((base_rule, super::check::DEFAULT_MARKER_SIZE));
                };
                let found = a.lookup(path, false);
                let marker_size = match found.get(marker_id) {
                    rgit_attr::State::Value(v) => std::str::from_utf8(v)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(super::check::DEFAULT_MARKER_SIZE),
                    _ => super::check::DEFAULT_MARKER_SIZE,
                };
                let rule = match found.get(id).clone() {
                    rgit_attr::State::Set => Ok(WsRule {
                        bits: ws_rule::ATTRIBUTE_SET_RULES,
                        tab_width: base_rule.tab_width,
                    }),
                    rgit_attr::State::Unset => Ok(WsRule::none(base_rule.tab_width)),
                    rgit_attr::State::Value(v) => WsRule::parse(&String::from_utf8_lossy(&v))
                        .map_err(|_| Die::Fatal(msg::WS_RULE_CONFLICT.to_string())),
                    rgit_attr::State::Unspecified => Ok(base_rule),
                };
                Ok((rule?, marker_size))
            };
            // With --color-moved the coloured patches wait until all
            // patches are known: (offset in `out`, plain patch, settings).
            let defer_moved = self.colors.is_some() && self.color_moved.0 != super::moved::Mode::No;
            // (The contents are copied: a dirty submodule's text lives
            // only for one pair.)
            let mut pending: Vec<(usize, Vec<u8>, Pending)> = Vec::new();
            for (k, (p, o, n)) in items.iter().enumerate() {
                let idx = k;
                let attr = if p.unmerged || self.external.is_some() || o.is_some() || n.is_some() {
                    self.diff_attr(&p.old_path)?
                } else {
                    DiffAttr::Unspecified
                };
                if let Some(prog) = self.external_program(&attr) {
                    // The program writes to our output: what we have so
                    // far goes first (patches waiting for --color-moved
                    // keep their place).
                    if self.capture_external {
                        if self.mark_external {
                            out.extend_from_slice(EXTERNAL_START);
                        }
                        item_changed[idx] = self.run_external(
                            &prog,
                            p,
                            o,
                            n,
                            idx,
                            items.len(),
                            false,
                            Some(&mut out),
                        )?;
                        if self.mark_external {
                            out.extend_from_slice(EXTERNAL_END);
                        }
                        continue;
                    }
                    if pending.is_empty() {
                        self.write_out(&out);
                        out.clear();
                    }
                    item_changed[idx] =
                        self.run_external(&prog, p, o, n, idx, items.len(), false, None)?;
                    continue;
                }
                if !item_changed[idx] {
                    continue;
                }
                if o.iter().chain(n.iter()).any(|l| l.conv_failed) {
                    self.write_out(&out);
                    return Err(Die::Fatal(
                        crate::messages::userdiff::UNABLE_TO_READ_FILES.into(),
                    ));
                }
                if p.unmerged {
                    out.extend_from_slice(msg::UNMERGED_PATH.as_bytes());
                    let mut q = Vec::new();
                    quote_path(&mut q, &p.path, self.quote_high);
                    out.extend_from_slice(&q);
                    out.push(b'\n');
                    continue;
                }
                if !differs(p, o, n) {
                    continue;
                }
                let is_file = |s: &Option<Side>| s.as_ref().is_none_or(|s| s.mode != TREE_MODE);
                if !is_file(&p.old) || !is_file(&p.new) {
                    continue;
                }
                let dirty_data;
                let n = match n {
                    Some(l) if p.dirty_submodule != 0 => {
                        let mut d = l.data.clone();
                        if d.last() == Some(&b'\n') {
                            d.pop();
                        }
                        d.extend_from_slice(b"-dirty\n");
                        dirty_data = Loaded {
                            mode: l.mode,
                            oid: l.oid,
                            data: d,
                            conv: None,
                            conv_failed: false,
                            from_odb: false,
                            big: None,
                        };
                        Some(&dirty_data)
                    }
                    n => n.as_ref(),
                };
                let of = o.as_ref().map(|l| PatchFile {
                    path: &p.old_path,
                    mode: l.mode,
                    oid: l.oid,
                    data: l.shown(),
                });
                let nf = n.as_ref().map(|l| PatchFile {
                    path: &p.path,
                    mode: l.mode,
                    oid: l.oid,
                    data: l.shown(),
                });
                let new_data = nf.as_ref().map_or(&[][..], |f| f.data);
                let old_data = of.as_ref().map_or(&[][..], |f| f.data);
                let (rule, marker_size) = if need_rules {
                    rule_for(&full_paths[k])?
                } else {
                    (base_rule, super::check::DEFAULT_MARKER_SIZE)
                };
                let extra = PatchExtra {
                    rename: p.renamed.map(|c| (c == b'C', p.percent())),
                    rewrite: p.is_rewrite().then(|| p.percent()),
                    irreversible_delete: self.irreversible_delete,
                    same_id_differs: p.dirty_submodule != 0,
                    binary: Some(self.pair_binary(p, o.as_ref(), n, true)?),
                };
                let pair_opts = self.pair_options(&attr);
                let popts = pair_opts.as_ref().unwrap_or(&self.patch);
                let mut emit = |out: &mut Vec<u8>,
                                old: Option<&PatchFile<'_>>,
                                new: Option<&PatchFile<'_>>| {
                    let mut plain = Vec::new();
                    write_file_patch_extra(&mut plain, old, new, popts, &abbrev, &extra);
                    if self.suppress_blank_empty {
                        plain = suppress_blank_empty(&plain);
                    }
                    let ws = WsContext {
                        rule,
                        highlight: if f.check { 0 } else { self.ws_highlight },
                        old_data: if old.is_some() { old_data } else { &[][..] },
                        new_data: if new.is_some() { new_data } else { &[][..] },
                        new_symlink: new.is_some_and(|f| type_bits(f.mode) == 0o120000),
                        old_symlink: old.is_some_and(|f| type_bits(f.mode) == 0o120000),
                        indicators: self.indicators,
                    };
                    if f.check {
                        let name = String::from_utf8_lossy(&p.path).into_owned();
                        if super::check::check_patch(out, &plain, &ws, &name, marker_size) {
                            self.ws_errors.set(true);
                        }
                    } else if let Some((mode, regex)) = &self.word_diff {
                        let regex = driver_regexes
                            .get(k)
                            .and_then(Option::as_ref)
                            .or(regex.as_ref());
                        let w = super::words::Words {
                            mode: *mode,
                            regex,
                            colors: self.colors.as_ref().map(super::words::colors),
                            diff: &self.patch.diff,
                        };
                        w.patch(out, &plain);
                    } else if let Some(c) = &self.colors {
                        if defer_moved {
                            let owned = Pending {
                                rule: ws.rule,
                                highlight: ws.highlight,
                                old_data: ws.old_data.to_vec(),
                                new_data: ws.new_data.to_vec(),
                                new_symlink: ws.new_symlink,
                                old_symlink: ws.old_symlink,
                            };
                            pending.push((out.len(), plain, owned));
                        } else {
                            super::color::patch(out, c, &plain, &ws, &[]);
                        }
                    } else {
                        out.extend_from_slice(&self.with_indicators(plain));
                    }
                };
                let link = |f: &Option<PatchFile<'_>>| {
                    f.as_ref()
                        .is_some_and(|f| type_bits(f.mode) == GITLINK_MODE)
                };
                let new_in_worktree =
                    p.new.as_ref().is_some_and(|s| s.file.is_some()) && p.dirty_submodule != 0;
                let summary = |out: &mut Vec<u8>, old: Option<ObjectId>, new: Option<ObjectId>| {
                    if let Some(repo) = self.repo {
                        let dirty = if new.is_some() { p.dirty_submodule } else { 0 };
                        if self.submodule_format == SubmoduleFormat::Diff {
                            let wt = new.is_some() && new_in_worktree;
                            crate::submodules::summary_diff(
                                out,
                                repo,
                                &p.path,
                                old,
                                new,
                                dirty,
                                wt,
                                (&self.patch.src_prefix, &self.patch.dst_prefix),
                            );
                        } else {
                            crate::submodules::summary_log(out, repo, &p.path, old, new, dirty);
                        }
                    }
                };
                let log = self.submodule_format != SubmoduleFormat::Short && self.repo.is_some();
                if log && p.status() == b'T' {
                    // The submodule side as a summary, the file side as a
                    // patch, old side first.
                    if link(&of) {
                        summary(&mut out, of.as_ref().map(|f| f.oid), None);
                    } else {
                        emit(&mut out, of.as_ref(), None);
                    }
                    if link(&nf) {
                        summary(&mut out, None, nf.as_ref().map(|f| f.oid));
                    } else {
                        emit(&mut out, None, nf.as_ref());
                    }
                } else if log && (link(&of) || link(&nf)) {
                    summary(
                        &mut out,
                        of.as_ref().map(|f| f.oid),
                        nf.as_ref().map(|f| f.oid),
                    );
                } else if p.status() == b'T' {
                    emit(&mut out, of.as_ref(), None);
                    emit(&mut out, None, nf.as_ref());
                } else {
                    emit(&mut out, of.as_ref(), nf.as_ref());
                }
            }
            if let (Some(c), false) = (&self.colors, pending.is_empty()) {
                let plains: Vec<Vec<u8>> = pending.iter().map(|(_, p, _)| p.clone()).collect();
                let slots = super::moved::mark(&plains, self.color_moved.0, &self.color_moved.1);
                let rest = std::mem::take(&mut out);
                let mut at = 0;
                for ((offset, plain, w), moved) in pending.iter().zip(&slots) {
                    out.extend_from_slice(&rest[at..*offset]);
                    at = *offset;
                    let ws = WsContext {
                        rule: w.rule,
                        highlight: w.highlight,
                        old_data: &w.old_data,
                        new_data: &w.new_data,
                        new_symlink: w.new_symlink,
                        old_symlink: w.old_symlink,
                        indicators: self.indicators,
                    };
                    super::color::patch(&mut out, c, plain, &ws, moved);
                }
                out.extend_from_slice(&rest[at..]);
            }
        }
        let changed = item_changed.iter().any(|&c| c);
        let out = match &self.line_prefix {
            Some(prefix) if !out.is_empty() => {
                let mut prefixed = Vec::with_capacity(out.len() + prefix.len() * 16);
                for line in out.split_inclusive(|&c| c == b'\n') {
                    prefixed.extend_from_slice(prefix);
                    prefixed.extend_from_slice(line);
                }
                prefixed
            }
            _ => out,
        };
        Ok((out, changed))
    }

    /// `--output-indicator-*`: the signs of the lines of a plain patch.
    /// Writes plain file patches made elsewhere (`log -L`) the way
    /// patches are shown: word diff, colours (with moved lines) or custom
    /// output indicators. Each item is a patch with its old and new
    /// contents (for whitespace highlighting).
    pub fn decorate(&self, items: &[(Vec<u8>, Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some((mode, regex)) = &self.word_diff {
            let w = super::words::Words {
                mode: *mode,
                regex: regex.as_ref(),
                colors: self.colors.as_ref().map(super::words::colors),
                diff: &self.patch.diff,
            };
            for (plain, _, _) in items {
                w.patch(&mut out, plain);
            }
        } else if let Some(c) = &self.colors {
            let slots = if self.color_moved.0 != super::moved::Mode::No {
                let plains: Vec<Vec<u8>> = items.iter().map(|i| i.0.clone()).collect();
                super::moved::mark(&plains, self.color_moved.0, &self.color_moved.1)
            } else {
                Vec::new()
            };
            for (k, (plain, old, new)) in items.iter().enumerate() {
                let moved = slots.get(k).map_or(&[][..], |m| &m[..]);
                let ws = WsContext {
                    rule: self.ws_rule,
                    highlight: self.ws_highlight,
                    old_data: old,
                    new_data: new,
                    new_symlink: false,
                    old_symlink: false,
                    indicators: self.indicators,
                };
                super::color::patch(&mut out, c, plain, &ws, moved);
            }
        } else {
            for (plain, _, _) in items {
                out.extend_from_slice(&self.with_indicators(plain.clone()));
            }
        }
        out
    }

    fn with_indicators(&self, mut plain: Vec<u8>) -> Vec<u8> {
        if self.indicators == *b"+- " {
            return plain;
        }
        let mut in_header = true;
        let mut at = 0;
        while at < plain.len() {
            let end = plain[at..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(plain.len(), |p| at + p + 1);
            let first = plain[at];
            if first == b'@' {
                in_header = false;
            } else if !in_header {
                match first {
                    b'+' => plain[at] = self.indicators[0],
                    b'-' => plain[at] = self.indicators[1],
                    b' ' => plain[at] = self.indicators[2],
                    _ => {}
                }
            }
            at = end;
        }
        plain
    }
}

/// Whether both sides of `p` are stored objects with their ids (no work
/// tree file, no standard input).
fn stored(p: &Pair) -> bool {
    p.old
        .iter()
        .chain(p.new.iter())
        .all(|s| s.file.is_none() && !s.oid.is_null())
}

/// Both sides went through textconv (or one did) and show the same text:
/// no patch and no change.
fn textconv_equal(p: &Pair, o: &Option<Loaded>, n: &Option<Loaded>) -> bool {
    match (o, n) {
        (Some(o), Some(n)) => {
            (o.conv.is_some() || n.conv.is_some())
                && o.mode == n.mode
                && !p.is_rename()
                && o.shown() == n.shown()
        }
        _ => false,
    }
}

/// Diff drivers: binary decisions, textconv, hunk-header patterns and
/// external programs.
impl Output<'_> {
    /// What the `diff` attribute says about `path`.
    fn diff_attr(&self, path: &[u8]) -> Result<DiffAttr, Die> {
        let Some(repo) = self.repo else {
            let Some((config, attrs)) = &self.outside else {
                return Ok(DiffAttr::Unspecified);
            };
            let mut attrs = attrs.borrow_mut();
            let id = attrs.id(b"diff");
            let state = attrs.lookup(path, false).get(id).clone();
            return self.drivers.resolve(config, &state);
        };
        let state = match self.attr_tree {
            Some(tree) => {
                let (index, _) = repo.read_index()?;
                let mut attrs = crate::attributes::open(repo, &index, Some(tree), false);
                let id = attrs.id(b"diff");
                attrs.lookup(path, false).get(id).clone()
            }
            None => {
                // Asked several times per file (textconv of both sides,
                // binary check, ...): the last answer is kept.
                if let Some((p, attr)) = self.last_diff_attr.borrow().as_ref() {
                    if p == path {
                        return Ok(attr.clone());
                    }
                }
                let state = repo.converter()?.attr(path, b"diff");
                let attr = self.drivers.resolve(&repo.config, &state)?;
                *self.last_diff_attr.borrow_mut() = Some((path.to_vec(), attr.clone()));
                return Ok(attr);
            }
        };
        self.drivers.resolve(&repo.config, &state)
    }

    /// `path`'s contents `data` as a combined diff shows them: through
    /// the textconv filter (with `--textconv`), and whether the `diff`
    /// attribute makes the path binary (`Some(true)`) or text.
    pub fn combined_view(
        &self,
        path: &[u8],
        data: Vec<u8>,
    ) -> Result<(Vec<u8>, Option<bool>), Die> {
        let attr = self.diff_attr(path)?;
        if self.textconv {
            if let Some(cmd) = attr.textconv() {
                if let Ok(conv) = super::driver::run_textconv(cmd, &data) {
                    return Ok((conv, Some(false)));
                }
            }
        }
        Ok((data, attr.binary()))
    }

    /// Whether any diff driver has a textconv filter configured.
    fn any_textconv(&self) -> bool {
        let config = match (self.repo, &self.outside) {
            (Some(r), _) => &r.config,
            (None, Some((c, _))) => c,
            (None, None) => return false,
        };
        config.entries().iter().any(|e| {
            let n = e.name.as_slice();
            n.starts_with(b"diff.") && n.ends_with(b".textconv")
        })
    }

    /// For `--quiet` with external programs allowed: whether the contents
    /// of `p` are needed, for the program of its driver (or the one for
    /// every path) or, with `textconv`, for a textconv filter. The
    /// attributes are asked for no more paths than when every pair was
    /// read: the old path, and the new one for a regular file.
    fn driver_wants_contents(&self, p: &Pair, textconv: bool) -> Result<bool, Die> {
        let attr = self.diff_attr(&p.old_path)?;
        if self.external_program(&attr).is_some() {
            return Ok(true);
        }
        if !textconv {
            return Ok(false);
        }
        let regular = |side: &Option<Side>| {
            side.as_ref()
                .is_some_and(|s| is_file_mode(s.mode) && type_bits(s.mode) != 0o120000)
        };
        Ok((regular(&p.old) && attr.textconv().is_some())
            || (regular(&p.new) && self.diff_attr(&p.path)?.textconv().is_some()))
    }

    /// Run the textconv filter of `path`'s driver on `l`.
    fn apply_textconv(&self, path: &[u8], l: &mut Loaded) -> Result<(), Die> {
        if !is_file_mode(l.mode) || type_bits(l.mode) == 0o120000 || l.big.is_some() {
            return Ok(());
        }
        let attr = self.diff_attr(path)?;
        let Some(cmd) = attr.textconv() else {
            return Ok(());
        };
        // `diff.<driver>.cachetextconv`: blobs of the object database.
        let cache = match (self.repo, attr.driver()) {
            (Some(repo), Some(d))
                if d.cache_textconv && l.from_odb && l.oid != ObjectId::null(self.hash) =>
            {
                Some((repo, d.name.as_str()))
            }
            _ => None,
        };
        if let Some((repo, name)) = cache {
            let mut caches = self.textconv_caches.borrow_mut();
            let c = caches
                .entry(name.to_owned())
                .or_insert_with(|| super::textconv_cache::Cache::open(repo, name, cmd));
            if let Some(conv) = c.get(repo, &l.oid) {
                l.conv = Some(conv);
                return Ok(());
            }
        }
        match super::driver::run_textconv(cmd, &l.data) {
            Ok(conv) => {
                if let Some((repo, name)) = cache {
                    if let Some(c) = self.textconv_caches.borrow_mut().get_mut(name) {
                        c.put(repo, &l.oid, &conv);
                    }
                }
                l.conv = Some(conv);
            }
            Err(()) => l.conv_failed = true,
        }
        Ok(())
    }

    /// Whether a pair is binary: by the `diff` attribute or the contents
    /// of either side. In patches (`patch`) `-a` makes nothing binary, nor
    /// is a side after textconv; the diffstat ignores both.
    fn pair_binary(
        &self,
        p: &Pair,
        o: Option<&Loaded>,
        n: Option<&Loaded>,
        patch: bool,
    ) -> Result<bool, Die> {
        if patch && self.text {
            return Ok(false);
        }
        for (path, side) in [(&p.old_path, o), (&p.path, n)] {
            let Some(l) = side else { continue };
            if patch && l.conv.is_some() {
                continue;
            }
            if l.big.is_some() {
                return Ok(true);
            }
            // Symbolic links ignore diff drivers (t4011).
            let forced = if (self.repo.is_some() || self.outside.is_some())
                && type_bits(l.mode) != 0o120000
            {
                self.diff_attr(path)?.binary()
            } else {
                None
            };
            if forced.unwrap_or_else(|| is_binary(&l.data)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Patch options for a pair whose driver sets hunk-header patterns or
    /// an algorithm; `None` to use the common ones.
    fn pair_options(&self, attr: &DiffAttr) -> Option<PatchOptions> {
        let d = attr.driver()?;
        let algorithm = d.algorithm.filter(|_| !self.cli_algorithm);
        if d.funcname.is_none() && algorithm.is_none() {
            return None;
        }
        let mut o = self.patch.clone();
        o.diff.funcname = d.funcname.clone();
        if let Some((a, minimal)) = algorithm {
            o.diff.algorithm = a;
            o.diff.minimal = minimal;
        }
        Some(o)
    }

    /// The external program for a pair (its driver's `command` first),
    /// when external programs are allowed.
    fn external_program(&self, attr: &DiffAttr) -> Option<external::Program> {
        let global = self.external.as_ref()?;
        if let Some(cmd) = attr.driver().and_then(|d| d.command.clone()) {
            let d = attr.driver().expect("driver");
            return Some(external::Program {
                cmd,
                trust_exit_code: d.trust_exit_code,
            });
        }
        global.clone()
    }

    /// Run `prog` for pair number `idx` of `total`; returns whether it
    /// counts as a change.
    #[allow(clippy::too_many_arguments)]
    fn run_external(
        &self,
        prog: &external::Program,
        p: &Pair,
        o: &Option<Loaded>,
        n: &Option<Loaded>,
        idx: usize,
        total: usize,
        quiet: bool,
        capture: Option<&mut Vec<u8>>,
    ) -> Result<bool, Die> {
        let sides = if p.unmerged {
            None
        } else {
            Some((
                self.external_side(&p.old, o, &p.old_path)?,
                self.external_side(&p.new, n, &p.path)?,
            ))
        };
        // Two different names without a rename (`--no-index`): the new
        // name follows, without an extended header.
        let renamed_names = (p.renamed.is_none() && !p.unmerged && p.old_path != p.path)
            .then(|| (&p.path[..], String::new()));
        let rename = p.renamed.map(|_| {
            let q = |path: &[u8]| {
                let mut v = Vec::new();
                quote_path(&mut v, path, self.quote_high);
                String::from_utf8_lossy(&v).into_owned()
            };
            let abbrev = |id: &ObjectId| self.abbrev(id, self.index_abbrev);
            (
                &p.path[..],
                rgit_porcelain::diff::external::rename_header(p, q, abbrev),
            )
        });
        let rename = rename.or(renamed_names);
        let cwd = if self.convert {
            self.repo.and_then(|r| r.setup.work_tree.clone())
        } else {
            None
        };
        let call = external::Call {
            path: &p.old_path,
            sides,
            rename,
            counter: idx + 1,
            total,
        };
        let stdout = match (&self.output, quiet) {
            (Some(_), false) => self.output_handle(),
            _ => None,
        };
        // Like every command that set up a repository, the program sees
        // where in the work tree we were started (`GIT_PREFIX`).
        let prefix = self.repo.map(|r| external::os(&r.prefix()));
        external::run(prog, &call, cwd.as_deref(), prefix, quiet, stdout, capture)
    }

    /// The `--output` file, created by the first call and appended to
    /// by later ones.
    fn output_handle(&self) -> Option<std::fs::File> {
        let path = self.output.as_ref()?;
        let f = if self.output_started.replace(true) {
            std::fs::OpenOptions::new().append(true).open(path)
        } else {
            std::fs::File::create(path)
        };
        f.ok()
    }

    /// Write `out` to the output (`--output` file or stdout).
    fn write_out(&self, out: &[u8]) {
        match self.output.is_some() {
            true => {
                if let Some(mut f) = self.output_handle() {
                    let _ = f.write_all(out);
                }
            }
            false => {
                let mut o = rgit_fs::stdio::stdout().lock();
                let _ = o.write_all(out);
                let _ = o.flush();
            }
        }
    }

    /// A side as the external program sees it: the work tree file when
    /// it holds the contents, else the contents as they would be checked
    /// out.
    fn external_side<'x>(
        &self,
        s: &Option<Side>,
        l: &Option<Loaded>,
        path: &'x [u8],
    ) -> Result<Option<external::ExtSide<'x>>, Die> {
        let Some(s) = s.as_ref() else {
            return Ok(None);
        };
        let data = l.as_ref().map(|l| l.data.clone()).unwrap_or_default();
        let regular = is_file_mode(s.mode) && type_bits(s.mode) != GITLINK_MODE;
        // The file as the program (run at the top of the work tree) finds
        // it: the path before --relative cut it; `--no-index` files as
        // they were named.
        let mut file = match &self.relative {
            Some(prefix) if self.convert => {
                let mut full = prefix.clone();
                if !full.is_empty() && !full.ends_with(b"/") {
                    full.push(b'/');
                }
                full.extend_from_slice(path);
                full
            }
            _ => path.to_vec(),
        };
        let no_index_file = s.file.as_ref().filter(|_| !self.convert && regular);
        if let Some(f) = no_index_file {
            file = f.as_os_str().as_encoded_bytes().to_vec();
        }
        let mut in_worktree =
            (s.file.is_some() && self.convert && regular) || no_index_file.is_some();
        let repo = self.repo.filter(|_| self.convert && regular);
        let mut shown = data;
        if let (Some(repo), false) = (repo, in_worktree) {
            // git hands over the work tree file when its index entry (where
            // the index was read) has the side's contents and the file
            // is unchanged by its stat data; a racily clean file only when
            // its contents still match.
            if let Some(root) = repo
                .setup
                .work_tree
                .as_ref()
                .filter(|_| self.worktree_files)
            {
                let full = root.join(external::os(&file));
                let meta = std::fs::symlink_metadata(&full).ok();
                let index = self
                    .ext_index
                    .get_or_init(|| repo.read_index().ok())
                    .as_ref();
                if let (Some(meta), Some((index, mtime))) = (meta, index)
                    && meta.is_file()
                    && type_bits(s.mode) != 0o120000
                    && let Some(e) = index.get(&file, rgit_index::Stage::MERGED)
                {
                    in_worktree = e.id == s.oid
                        && matches!(
                            repo.checker(*mtime)?.check_with(e, &meta),
                            Ok(rgit_worktree::stat::Status::Unchanged)
                        );
                }
            }
            if !in_worktree && type_bits(s.mode) != 0o120000 {
                shown = repo.converter()?.to_worktree(path, &s.oid, shown);
            }
        }
        Ok(Some(external::ExtSide {
            data: shown,
            oid: s.oid,
            mode: s.mode,
            in_worktree,
            path,
            file,
        }))
    }

    /// `--quiet` over pairs of stored objects, with nothing to show:
    /// whether any of them is a change. As git does, the pairs are
    /// examined in order and the first change ends it: the pairs after it
    /// are not read, their attributes are not looked up and their filters
    /// and programs do not run.
    fn quiet_stored(&self, pairs: &[Pair], textconv: bool, whole: bool) -> Result<bool, Die> {
        let external = self.external.is_some();
        // The pairs that stay are known by their ids, unread.
        let kept: Vec<&Pair> = pairs
            .iter()
            .filter(|p| {
                let same = !p.unmerged
                    && matches!((&p.old, &p.new), (Some(o), Some(n)) if o.mode == n.mode
                        && o.oid == n.oid);
                !(self.porcelain && same && !p.is_rename() && p.dirty_submodule == 0)
            })
            .collect();
        for (idx, p) in kept.iter().enumerate() {
            let (mut o, mut n) = (None, None);
            if external && !p.unmerged && self.driver_wants_contents(p, textconv)? {
                o = p
                    .old
                    .as_ref()
                    .map(|s| self.load_shown(s, &p.old_path, whole))
                    .transpose()?;
                n = p
                    .new
                    .as_ref()
                    .map(|s| self.load_shown(s, &p.path, whole))
                    .transpose()?;
                if textconv {
                    if let Some(l) = o.as_mut() {
                        self.apply_textconv(&p.old_path, l)?;
                    }
                    if let Some(l) = n.as_mut() {
                        self.apply_textconv(&p.path, l)?;
                    }
                }
            }
            let mut changed = !textconv_equal(p, &o, &n);
            if external {
                let attr = self.diff_attr(&p.old_path)?;
                if let Some(prog) = self.external_program(&attr) {
                    changed = !prog.trust_exit_code
                        || self.run_external(&prog, p, &o, &n, idx, kept.len(), true, None)?;
                }
            }
            if changed {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `--quiet` with external programs: only programs that tell about
    /// differences by their exit code are run, and none after the first
    /// change (as in git).
    fn external_quiet(
        &self,
        items: &[(Pair, Option<Loaded>, Option<Loaded>)],
        changed: &mut [bool],
    ) -> Result<(), Die> {
        if self.external.is_none() {
            return Ok(());
        }
        for (idx, (p, o, n)) in items.iter().enumerate() {
            let attr = self.diff_attr(&p.old_path)?;
            if let Some(prog) = self.external_program(&attr) {
                changed[idx] = !prog.trust_exit_code
                    || self.run_external(&prog, p, o, n, idx, items.len(), true, None)?;
            }
            if changed[idx] {
                break;
            }
        }
        Ok(())
    }
}

impl Output<'_> {
    /// Write the output to stdout, then the warnings, and compute the
    /// exit code.
    pub fn finish(&self, out: &[u8], changed: bool, opts: &DiffOpts) -> i32 {
        let code = match &self.output {
            Some(path) => {
                let written = if self.output_started.get() {
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(path)
                        .and_then(|mut f| f.write_all(out))
                } else {
                    std::fs::write(path, out)
                };
                if written.is_err() {
                    crate::messages::print_error(&msg::could_not_open_output(
                        &path.to_string_lossy(),
                    ));
                    return 128;
                }
                i32::from(opts.wants_exit_code() && changed)
            }
            None => finish(out, changed, opts),
        };
        self.warn();
        code | self.check_code()
    }

    /// 2 when `--check` found whitespace errors, else 0.
    pub fn check_code(&self) -> i32 {
        if self.ws_errors.get() { 2 } else { 0 }
    }

    /// Warn that the rename limit was exceeded.
    pub fn warn(&self) {
        if let Some((n, degraded)) = self.limit_needed.take() {
            let mut e = crate::argv::stderr();
            let _ = e.write_all(if degraded {
                msg::RENAME_LIMIT_DEGRADED.as_bytes()
            } else {
                msg::RENAME_LIMIT_SKIPPED.as_bytes()
            });
            let _ = e.write_all(msg::rename_limit_hint(n).as_bytes());
        }
    }
}

/// Write the output to stdout and compute the exit code.
pub fn finish(out: &[u8], changed: bool, opts: &DiffOpts) -> i32 {
    let mut o = rgit_fs::stdio::stdout().lock();
    let _ = o.write_all(out);
    let _ = o.flush();
    i32::from(opts.wants_exit_code() && changed)
}
