// SPDX-License-Identifier: MIT
//! `git grep` (Documentation/git-grep.adoc, Documentation/config/grep.adoc):
//! search the tracked files of the work tree, the index (`--cached`),
//! trees and blobs (`<rev>...`), untracked files too (`--untracked`) or a
//! plain directory (`--no-index`, `grep.fallbackToNoIndex`).
//!
//! The search is in `rgit_porcelain::grep` (shared with the library),
//! printing in [`crate::grep`]. Behaviour checked against
//! the `git` binary:
//!
//! - The work tree search reads the tracked regular files (symbolic links
//!   and submodules are skipped); entries marked assume-unchanged or
//!   skip-worktree are read from the index instead, unless they are
//!   intent-to-add. `--cached` skips intent-to-add entries.
//! - Without `--`, the arguments after the pattern are revisions as long
//!   as they resolve, then paths that must exist. Before `--` every
//!   argument must be a revision. Files of a tree are shown as
//!   `<rev>:<path>`, a blob as `<rev>`.
//! - Paths are shown relative to the current directory (`--full-name`:
//!   to the top) and quoted unless `-z`; without pathspecs, only the
//!   current directory is searched.
//! - `--max-depth` counts the directories below the pathspec item a path
//!   matched; items with wildcards do not limit the depth.
//! - The `diff` attribute decides about binary files (`-diff` binary,
//!   `diff` text, `diff=<driver>` by `diff.<driver>.binary`); the driver's
//!   `funcname`/`xfuncname` define function lines for `-p`/`-W`, its
//!   `textconv` is used with `--textconv`.
//!
//! - `--recurse-submodules` (or `submodule.recurse`) also searches the
//!   checked-out submodules (their index and work tree, or with `--cached`
//!   their index), and for a tree the commits it records, read from the
//!   submodule's repository when that exists. Their paths are shown below
//!   the submodule's path; pathspecs apply to those full paths.
//! - Replace refs (`core.useReplaceRefs`) apply per repository.
//!
//! Not implemented yet: the built-in function name patterns of `diff=<language>` drivers (#147).
//!
//! Work tree, index and tree searches run on `--threads` / `grep.threads` workers (default: the
//! number of cores, at most 8); the output stays in path order.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rgit_config::ConfigSet;
use rgit_index::Index;
use rgit_object::{Object, ObjectKind};
use rgit_pathspec::{DirInterest, ParseOptions, Pathspec};
use rgit_porcelain::grep::diff_attribute;
use rgit_porcelain::grep::source::{IndexItem, IndexWalk, TreeWalk, read_worktree_file, within_depth};

use crate::grep::pattern::{Atom, Matcher, Syntax, Token};
use crate::grep::{Colors, FuncName, Options, Printer, Source};
use crate::messages::grep as msg;
use crate::prelude::*;
use crate::quote::{relative_to, write_quoted};
use crate::repo::Mode;
use crate::repo_objects::Replacements;
use crate::repository::{self, Repo};
use crate::revision::Failure;

const TYPE_UNSET: i32 = 0;
const TYPE_BASIC: i32 = 1;
const TYPE_EXTENDED: i32 = 2;
const TYPE_FIXED: i32 = 3;
const TYPE_PERL: i32 = 4;

/// Parse a context length (`-A`, `-B`, `-C`, `-<n>`).
fn context_len(v: Option<&str>, switch: char) -> Result<usize, CallbackError> {
    v.unwrap_or_default()
        .parse::<usize>()
        .map_err(|_| CallbackError::Error(msg::expects_numerical(switch)))
}

/// Read the patterns of `-f <file>` (`-` is standard input), one per
/// line; empty lines are skipped.
fn pattern_file(file: &str) -> Result<Vec<String>, CallbackError> {
    let data = if file == "-" {
        let mut d = Vec::new();
        std::io::stdin()
            .read_to_end(&mut d)
            .map_err(|e| CallbackError::Fatal(msg::cannot_open(file, &rgit_messages::strerror(&e))))?;
        d
    } else {
        std::fs::read(&*crate::argv::path(file))
            .map_err(|e| CallbackError::Fatal(msg::cannot_open(file, &rgit_messages::strerror(&e))))?
    };
    Ok(data
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty())
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect())
}

/// The command line, parsed.
struct Args {
    tokens: Vec<Token>,
    /// Where each pattern token came from (for the error message).
    origins: Vec<String>,
    rest: Vec<String>,
    dashdash: Option<usize>,
    cached: bool,
    no_index: bool,
    untracked: bool,
    exclude_standard: i32,
    /// `--[no-]recurse-submodules`: 1, 0, -1 when not given.
    recurse_submodules: i32,
    invert: bool,
    icase: bool,
    word: bool,
    textconv: bool,
    max_depth: i32,
    pattern_type: i32,
    line_number: i32,
    column: i32,
    with_filename: bool,
    full_name: i32,
    color: Option<rgit_config::color::ColorBool>,
    threads: Option<i32>,
    all_match: bool,
    open_pager: Option<Option<String>>,
    opts: Options,
}

fn parse_args(argv: &[String]) -> Result<Args, Die> {
    let tokens: RefCell<Vec<Token>> = RefCell::new(Vec::new());
    let origins: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let cached = Cell::new(false);
    let no_index = Cell::new(0);
    let untracked = Cell::new(false);
    let exclude_standard = Cell::new(-1);
    let recurse = Cell::new(-1);
    let invert = Cell::new(false);
    let icase = Cell::new(false);
    let word = Cell::new(false);
    let text = Cell::new(false);
    let skip_binary = Cell::new(false);
    let textconv = Cell::new(false);
    let max_depth = Cell::new(-1);
    let pattern_type = Cell::new(TYPE_UNSET);
    let line_number = Cell::new(-1);
    let column = Cell::new(-1);
    let with_filename = Cell::new(1);
    let full_name = Cell::new(-1);
    let files_with = Cell::new(false);
    let files_without = Cell::new(false);
    let null = Cell::new(false);
    let only_matching = Cell::new(false);
    let count = Cell::new(false);
    let color = Cell::new(None);
    let file_break = Cell::new(false);
    let heading = Cell::new(false);
    let before = Cell::new(0usize);
    let after = Cell::new(0usize);
    let threads = Cell::new(i32::MIN);
    let show_function = Cell::new(false);
    let function_context = Cell::new(false);
    let quiet = Cell::new(false);
    let all_match = Cell::new(false);
    let open_pager: RefCell<Option<Option<String>>> = RefCell::new(None);
    let ext_grep = Cell::new(false);
    let max_count = Cell::new(-1);
    let push = |t: Token| {
        tokens.borrow_mut().push(t);
        Ok(())
    };

    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag(None, "cached", &cached, msg::HELP_CACHED),
            Opt::set_int(None, "no-index", &no_index, msg::HELP_NO_INDEX, 1).noneg(),
            Opt::set_int(None, "index", &no_index, msg::HELP_INDEX, 0).noneg(),
            Opt::flag(None, "untracked", &untracked, msg::HELP_UNTRACKED),
            Opt::bool(
                None,
                "exclude-standard",
                &exclude_standard,
                msg::HELP_EXCLUDE_STANDARD,
            ),
            Opt::bool(
                None,
                "recurse-submodules",
                &recurse,
                msg::HELP_RECURSE_SUBMODULES,
            ),
            Opt::group(""),
            Opt::flag('v', "invert-match", &invert, msg::HELP_INVERT),
            Opt::flag('i', "ignore-case", &icase, msg::HELP_ICASE),
            Opt::flag('w', "word-regexp", &word, msg::HELP_WORD),
            Opt::flag('a', "text", &text, msg::HELP_TEXT),
            Opt::flag('I', None, &skip_binary, msg::HELP_I),
            Opt::flag(None, "textconv", &textconv, msg::HELP_TEXTCONV),
            Opt::callback('r', "recursive", None, msg::HELP_RECURSIVE, |_, neg| {
                max_depth.set(if neg { 0 } else { -1 });
                Ok(())
            })
            .noarg(),
            Opt::integer(None, "max-depth", &max_depth, msg::HELP_MAX_DEPTH).noneg(),
            Opt::group(""),
            Opt::set_int('E', "extended-regexp", &pattern_type, msg::HELP_ERE, TYPE_EXTENDED),
            Opt::set_int('G', "basic-regexp", &pattern_type, msg::HELP_BRE, TYPE_BASIC),
            Opt::set_int('F', "fixed-strings", &pattern_type, msg::HELP_FIXED, TYPE_FIXED),
            Opt::set_int('P', "perl-regexp", &pattern_type, msg::HELP_PERL, TYPE_PERL),
            Opt::group(""),
            Opt::bool('n', "line-number", &line_number, msg::HELP_LINE_NUMBER),
            Opt::bool(None, "column", &column, msg::HELP_COLUMN),
            Opt::set_int('h', None, &with_filename, msg::HELP_NO_FILENAME, 0),
            Opt::set_int('H', None, &with_filename, msg::HELP_FILENAME, 1),
            Opt::bool(None, "full-name", &full_name, msg::HELP_FULL_NAME),
            Opt::flag(
                'l',
                "files-with-matches",
                &files_with,
                msg::HELP_FILES_WITH_MATCHES,
            ),
            Opt::flag(None, "name-only", &files_with, msg::HELP_NAME_ONLY),
            Opt::flag(
                'L',
                "files-without-match",
                &files_without,
                msg::HELP_FILES_WITHOUT_MATCH,
            ),
            Opt::flag('z', "null", &null, msg::HELP_NULL),
            Opt::flag('o', "only-matching", &only_matching, msg::HELP_ONLY_MATCHING),
            Opt::flag('c', "count", &count, msg::HELP_COUNT),
            Opt::callback(None, "color", Some("when"), msg::HELP_COLOR, |v, neg| {
                color.set(Some(crate::color::parse_when(v, neg)?));
                Ok(())
            })
            .optional(None),
            Opt::flag(None, "break", &file_break, msg::HELP_BREAK),
            Opt::flag(None, "heading", &heading, msg::HELP_HEADING),
            Opt::group(""),
            Opt::callback('C', "context", Some("n"), msg::HELP_CONTEXT, |v, neg| {
                let n = if neg { 0 } else { context_len(v, 'C')? };
                before.set(n);
                after.set(n);
                Ok(())
            }),
            Opt::callback('B', "before-context", Some("n"), msg::HELP_BEFORE, |v, _| {
                before.set(context_len(v, 'B')?);
                Ok(())
            })
            .noneg(),
            Opt::callback('A', "after-context", Some("n"), msg::HELP_AFTER, |v, _| {
                after.set(context_len(v, 'A')?);
                Ok(())
            })
            .noneg(),
            Opt::integer(None, "threads", &threads, msg::HELP_THREADS),
            Opt::number(msg::HELP_NUM, |digits| {
                let n = context_len(Some(digits), 'C')?;
                before.set(n);
                after.set(n);
                Ok(())
            }),
            Opt::flag('p', "show-function", &show_function, msg::HELP_SHOW_FUNCTION),
            Opt::flag(
                'W',
                "function-context",
                &function_context,
                msg::HELP_FUNCTION_CONTEXT,
            ),
            Opt::group(""),
            Opt::callback('f', None, Some("file"), msg::HELP_FILE, |v, _| {
                let file = v.unwrap_or_default();
                for (n, p) in pattern_file(file)?.into_iter().enumerate() {
                    origins.borrow_mut().push(format!("In '{file}' at {}", n + 1));
                    tokens.borrow_mut().push(Token::Pattern(p));
                }
                Ok(())
            })
            .noneg(),
            Opt::callback('e', None, Some("pattern"), msg::HELP_PATTERN, |v, _| {
                origins.borrow_mut().push("-e option".into());
                push(Token::Pattern(v.unwrap_or_default().to_string()))
            })
            .noneg(),
            Opt::callback(None, "and", None, msg::HELP_AND, |_, _| push(Token::And))
                .noarg()
                .noneg(),
            Opt::callback(None, "or", None, "", |_, _| push(Token::Or))
                .noarg()
                .noneg(),
            Opt::callback(None, "not", None, "", |_, _| push(Token::Not))
                .noarg()
                .noneg(),
            Opt::callback('(', None, None, "", |_, _| push(Token::Open))
                .noarg()
                .noneg()
                .nodash(),
            Opt::callback(')', None, None, "", |_, _| push(Token::Close))
                .noarg()
                .noneg()
                .nodash(),
            Opt::flag('q', "quiet", &quiet, msg::HELP_QUIET),
            Opt::flag(None, "all-match", &all_match, msg::HELP_ALL_MATCH),
            Opt::group(""),
            Opt::callback(
                'O',
                "open-files-in-pager",
                Some("pager"),
                msg::HELP_OPEN_PAGER,
                |v, neg| {
                    *open_pager.borrow_mut() = if neg {
                        None
                    } else {
                        Some(v.filter(|s| !s.is_empty()).map(str::to_string))
                    };
                    Ok(())
                },
            )
            .optional(None),
            Opt::flag(None, "ext-grep", &ext_grep, msg::HELP_EXT_GREP),
            Opt::integer('m', "max-count", &max_count, msg::HELP_MAX_COUNT),
        ],
    )
    .flags(ParseFlags {
        keep_dashdash: true,
        stop_at_non_option: true,
        ..Default::default()
    });
    if argv.len() == 2 && argv[1] == "-h" {
        print!("{}", parser.usage_text(false));
        return Err(Die::Exit(0));
    }
    let rest = parser.parse(argv)?.args;
    drop(parser);
    let threads = threads.get();
    Ok(Args {
        tokens: tokens.into_inner(),
        origins: origins.into_inner(),
        rest,
        dashdash: None,
        cached: cached.get(),
        no_index: no_index.get() == 1,
        untracked: untracked.get(),
        exclude_standard: exclude_standard.get(),
        recurse_submodules: recurse.get(),
        invert: invert.get(),
        icase: icase.get(),
        word: word.get(),
        textconv: textconv.get(),
        max_depth: max_depth.get(),
        pattern_type: pattern_type.get(),
        line_number: line_number.get(),
        column: column.get(),
        with_filename: with_filename.get() != 0,
        full_name: full_name.get(),
        color: color.get(),
        threads: (threads != i32::MIN).then_some(threads),
        all_match: all_match.get(),
        open_pager: open_pager.into_inner(),
        opts: Options {
            files_with_matches: files_with.get(),
            files_without_match: files_without.get(),
            count: count.get(),
            quiet: quiet.get(),
            only_matching: only_matching.get(),
            null: null.get(),
            heading: heading.get(),
            file_break: file_break.get(),
            before: before.get(),
            after: after.get(),
            show_function: show_function.get(),
            function_context: function_context.get(),
            max_count: usize::try_from(max_count.get()).ok(),
            text: text.get(),
            skip_binary: skip_binary.get(),
            ..Default::default()
        },
    })
}

/// The pattern syntax from the options and `grep.patternType` /
/// `grep.extendedRegexp`.
fn syntax(args: &Args, config: &ConfigSet) -> Syntax {
    match args.pattern_type {
        TYPE_BASIC => return Syntax::Basic,
        TYPE_EXTENDED => return Syntax::Extended,
        TYPE_FIXED => return Syntax::Fixed,
        TYPE_PERL => return Syntax::Perl,
        _ => {}
    }
    Syntax::configured(config)
}

/// A setting from the command line (`-1`: not given) or the configuration.
fn tristate(cli: i32, config: &ConfigSet, key: &str) -> bool {
    if cli >= 0 {
        return cli == 1;
    }
    config.bool(key).ok().flatten().unwrap_or(false)
}

fn colors(config: &ConfigSet) -> Result<Colors, Die> {
    let mut c = Colors {
        filename: "\x1b[35m".into(),
        separator: "\x1b[36m".into(),
        line_number: "\x1b[32m".into(),
        column: "\x1b[32m".into(),
        match_selected: "\x1b[1;31m".into(),
        match_context: "\x1b[1;31m".into(),
        ..Default::default()
    };
    for e in config.entries() {
        let name = e.name.to_string();
        let Some(slot) = name.strip_prefix("color.grep.") else {
            continue;
        };
        let target: Vec<&mut String> = match slot {
            "context" => vec![&mut c.context],
            "filename" => vec![&mut c.filename],
            "function" => vec![&mut c.function],
            "linenumber" => vec![&mut c.line_number],
            "column" => vec![&mut c.column],
            "match" => vec![&mut c.match_context, &mut c.match_selected],
            "matchcontext" => vec![&mut c.match_context],
            "matchselected" => vec![&mut c.match_selected],
            "selected" => vec![&mut c.selected],
            "separator" => vec![&mut c.separator],
            _ => continue,
        };
        let seq = crate::color::slot(config, &name, "")?;
        for t in target {
            t.clone_from(&seq);
        }
    }
    Ok(c)
}

/// Where to search.
enum Target {
    /// Tracked files of the work tree (and untracked ones).
    WorkTree { untracked: bool },
    Cached,
    /// Trees and blobs: the name as given, the object, whether it is a
    /// blob.
    Revs(Vec<(String, rgit_hash::ObjectId, bool)>),
}

/// Per-path attributes: binary, function names, textconv.
struct Attrs<'a> {
    attrs: Option<rgit_attr::Attributes<'a>>,
    diff: Option<rgit_attr::AttrId>,
    config: &'a ConfigSet,
    funcnames: HashMap<Vec<u8>, FuncName>,
    default_funcname: FuncName,
    textconv: bool,
    /// Outside a repository with `--attr-source` / `GIT_ATTR_SOURCE` and
    /// the attributes needed: fatal at the first file, as in git.
    no_repo_source: bool,
}

/// What the attributes say about one path.
struct PathInfo {
    binary: Option<bool>,
    driver: Option<Vec<u8>>,
}

impl Attrs<'_> {
    fn info(&mut self, path: &[u8]) -> PathInfo {
        let (Some(attrs), Some(id)) = (self.attrs.as_mut(), self.diff) else {
            return PathInfo {
                binary: None,
                driver: None,
            };
        };
        let found = attrs.lookup(path, false);
        let (binary, driver) = diff_attribute(found.get(id), self.config);
        PathInfo {
            binary,
            driver: driver.map(<[u8]>::to_vec),
        }
    }

    fn funcname(&mut self, driver: Option<&[u8]>) -> Result<&FuncName, Die> {
        let Some(drv) = driver else {
            return Ok(&self.default_funcname);
        };
        if !self.funcnames.contains_key(drv) {
            let f = rgit_porcelain::grep::funcname_of(self.config, drv).map_err(Die::Fatal)?;
            self.funcnames.insert(drv.to_vec(), f);
        }
        Ok(&self.funcnames[drv])
    }

    /// The textconv output for `data` (`--textconv` and a driver with a
    /// `textconv` command).
    fn textconv(&self, driver: Option<&[u8]>, data: &[u8]) -> Result<Option<Vec<u8>>, Die> {
        let Some(drv) = driver.filter(|_| self.textconv) else {
            return Ok(None);
        };
        let key = format!("diff.{}.textconv", String::from_utf8_lossy(drv));
        let Some(cmd) = self.config.string(&key).ok().flatten().map(|v| v.to_string()) else {
            return Ok(None);
        };
        run_textconv(&cmd, data).map(Some)
    }
}

fn run_textconv(cmd: &str, data: &[u8]) -> Result<Vec<u8>, Die> {
    rgit_porcelain::grep::run_textconv(
        cmd,
        data,
        &std::env::temp_dir(),
        &rgit_config::ChildEnv::inherit(),
    ).map_err(Die::Fatal)
}

struct Grepper<'a> {
    printer: Printer,
    matcher: &'a Matcher,
    pathspec: &'a Pathspec,
    max_depth: i32,
    prefix: Vec<u8>,
    full_name: bool,
    quote_high: bool,
    attrs: Attrs<'a>,
    /// Evaluates the `attr:` magic of the pathspec, when there is any.
    spec_attrs: Option<RefCell<crate::attributes::PathspecAttrs<'a>>>,
    /// `--recurse-submodules`: the context to open submodules with.
    submodules: Option<&'a Context>,
}

impl Grepper<'_> {
    fn wanted(&self, path: &[u8]) -> bool {
        let matched = match &self.spec_attrs {
            Some(a) => self
                .pathspec
                .match_path_with(path, None, &mut |p, spec| a.borrow_mut().check(p, spec))
                .is_some(),
            None => self.pathspec.match_path(path).is_some(),
        };
        matched && within_depth(self.pathspec, path, self.max_depth)
    }

    /// The name shown for `path` (relative to the top), after `label`.
    fn shown(&self, label: &[u8], path: &[u8]) -> Vec<u8> {
        let rel = if self.full_name {
            path.to_vec()
        } else {
            relative_to(path, &self.prefix)
        };
        let mut name = label.to_vec();
        if self.printer.opts.null || self.printer.collect.is_some() {
            name.extend_from_slice(&rel);
        } else {
            write_quoted(&mut name, &rel, self.quote_high);
        }
        name
    }

    /// Search `data` of `path` shown as `name`.
    fn search(&mut self, name: &[u8], path: Option<&[u8]>, data: &[u8]) -> Result<(), Die> {
        self.search_found(name, path, data, None)
    }

    /// [`Grepper::search`] with what a thread already found out.
    fn search_found(
        &mut self,
        name: &[u8],
        path: Option<&[u8]>,
        data: &[u8],
        found: Option<rgit_porcelain::grep::Found>,
    ) -> Result<(), Die> {
        if path.is_some() && self.attrs.no_repo_source {
            return Err(Die::Fatal(msg::ATTR_SOURCE_WITHOUT_REPO.into()));
        }
        let info = match path {
            Some(p) => self.attrs.info(p),
            None => PathInfo {
                binary: None,
                driver: None,
            },
        };
        let converted = self.attrs.textconv(info.driver.as_deref(), data)?;
        let (data, binary) = match &converted {
            Some(d) => (d.as_slice(), Some(false)),
            None => (data, info.binary),
        };
        let funcname = self.attrs.funcname(info.driver.as_deref())?;
        let src = Source {
            name,
            data,
            binary,
            funcname,
        };
        self.printer.grep(self.matcher, &src, found);
        if let Some(e) = self.printer.error.take() {
            self.flush();
            return Err(Die::Fatal(e));
        }
        if self.printer.out.len() >= 64 * 1024 {
            self.flush();
        }
        Ok(())
    }

    fn flush(&mut self) {
        let mut o = rgit_fs::stdio::stdout().lock();
        let _ = o.write_all(&self.printer.out);
        let _ = o.flush();
        self.printer.out.clear();
    }

    /// `-q`: the answer is known.
    fn done(&self) -> bool {
        self.printer.opts.quiet && self.printer.hit
    }
}

fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    crate::untracked::os_path(root, rel)
}

/// Regular files below `dir` (relative to `root`), sorted, without
/// `.git`; directories excluded by `ex` are skipped, and so are files it
/// excludes.
fn walk_dir(
    root: &Path,
    dir: &[u8],
    ex: &mut Option<rgit_worktree::ignore::Excludes>,
    pathspec: &Pathspec,
    out: &mut Vec<Vec<u8>>,
) {
    let precompose = crate::index_config::precompose();
    rgit_porcelain::grep::source::walk_dir(root, dir, precompose, ex, pathspec, out);
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut args = parse_args(argv)?;
    if args.tokens.is_empty() {
        if args.rest.first().is_some_and(|a| a == "--") {
            args.rest.remove(0);
        }
        if args.rest.is_empty() {
            return Err(Die::Fatal(msg::NO_PATTERN.into()));
        }
        let p = args.rest.remove(0);
        args.origins.push("command line".into());
        args.tokens.push(Token::Pattern(p));
    }
    args.dashdash = args.rest.iter().position(|a| a == "--");
    // An option after the first non-option argument is an error.
    let before_dashdash = args.dashdash.unwrap_or(args.rest.len());
    if let Some(o) = args.rest[..before_dashdash]
        .iter()
        .find(|a| a.len() > 1 && a.starts_with('-'))
    {
        return Err(Die::Fatal(crate::messages::option_after_path(o)));
    }
    if let Some(i) = args.dashdash {
        args.rest.remove(i);
    }
    let (expr, patterns) = crate::grep::pattern::parse(&args.tokens).map_err(Die::Fatal)?;

    // `--no-index` searches the directory the command started in, not the
    // top of a repository it happens to be in.
    let start_dir = rgit_fs::path::current_dir().ok();
    let repo = Repo::open_gently(ctx)?;
    let config = match &repo {
        Some(r) => r.config.clone(),
        None => crate::pager::config(ctx),
    };
    let fallback = repo.is_none()
        && config
            .bool("grep.fallbacktonoindex")
            .ok()
            .flatten()
            .unwrap_or(false);
    if repo.is_none() && !args.no_index && !fallback {
        Repo::open(ctx, Mode::RequiredQuiet)?;
    }
    let no_index = args.no_index || repo.is_none();
    if no_index && args.cached {
        return Err(Die::Fatal(msg::options_together("--no-index", "--cached")));
    }
    if no_index && args.untracked {
        return Err(Die::Fatal(msg::options_together("--no-index", "--untracked")));
    }
    if args.untracked && args.cached {
        return Err(Die::Fatal(msg::options_together("--untracked", "--cached")));
    }
    let recurse_submodules = match args.recurse_submodules {
        -1 => config
            .bool("submodule.recurse")
            .ok()
            .flatten()
            .unwrap_or(false),
        v => v == 1,
    };
    if recurse_submodules && args.untracked {
        return Err(Die::Fatal(msg::UNTRACKED_WITH_SUBMODULES.into()));
    }
    if let Some(n) = args.threads.filter(|n| *n < 0) {
        return Err(Die::Fatal(msg::bad_threads(i64::from(n))));
    }
    if let Ok(Some(n)) = config.int("grep.threads") {
        if n < 0 {
            return Err(Die::Fatal(msg::bad_config_threads(n)));
        }
    }

    let syn = syntax(&args, &config);
    let utf8 = crate::grep::pattern::utf8_locale();
    let mut atoms = Vec::new();
    for (i, p) in patterns.iter().enumerate() {
        // Only `-P` takes a NUL byte (which can only come from `-f`).
        if syn != Syntax::Perl && p.contains('\0') {
            return Err(Die::Fatal(msg::NUL_IN_PATTERN.into()));
        }
        let atom = Atom::new(p, syn, args.icase, args.word, utf8)
            .map_err(|reason| {
                let line = Atom::failing_line(p, syn, args.icase, args.word, utf8);
                let origin = args.origins.get(i).map_or("command line", String::as_str);
                Die::Fatal(msg::bad_pattern(origin, line, &reason))
            })?;
        atoms.push(atom);
    }
    let matcher = Matcher::new(expr, atoms, args.all_match, args.invert);
    if args.opts.max_count == Some(0) {
        return Ok(1);
    }

    let mut opts = args.opts.clone();
    opts.line_number = tristate(args.line_number, &config, "grep.linenumber");
    opts.column = tristate(args.column, &config, "grep.column");
    opts.with_filename = args.with_filename;
    let full_name = tristate(args.full_name, &config, "grep.fullname");
    if opts.files_with_matches && opts.files_without_match {
        // The later of -l/-L is not known; git lets -L win over -l.
        opts.files_with_matches = false;
    }

    // `-O`: the pager to open the files with, unless it is `cat`.
    let open_pager = match &args.open_pager {
        Some(Some(p)) => Some(p.clone()).filter(|p| p != "cat"),
        Some(None) => {
            let env = rgit_config::SystemEnv::default();
            crate::pager::command(&config, &env, None)
        }
        None => None,
    };
    let colors = if open_pager.is_some() || opts.quiet {
        None
    } else {
        crate::color::want(&config, Some("color.grep"), args.color)?
            .then(|| colors(&config))
            .transpose()?
    };
    if open_pager.is_some() {
        opts.files_with_matches = true;
        opts.files_without_match = false;
        opts.count = false;
    }

    if no_index {
        let outside = repo.is_none();
        if let Some(dir) = start_dir.filter(|_| !outside) {
            std::env::set_current_dir(&dir).map_err(|e| {
                Die::Fatal(crate::messages::cannot_chdir(
                    &dir.display().to_string(),
                    &crate::global::strerror(&e),
                ))
            })?;
        }
        return run_no_index(ctx, &args, &config, opts, colors, &matcher, open_pager, outside);
    }
    let mut repo = repo.expect("repository");
    let prefix = repo.prefix();

    // Revisions, then paths.
    let mut revs: Vec<(String, rgit_hash::ObjectId, bool)> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let split = args.dashdash.unwrap_or(args.rest.len());
    let work_tree = repo.setup.work_tree.clone();
    let exists = |repo: &Repo, arg: &str| -> bool {
        // Pathspecs with magic are taken as they are.
        if arg.starts_with(":(") || arg.starts_with(":!") || arg.starts_with(":^") {
            return true;
        }
        let Some(root) = &work_tree else {
            return false;
        };
        match repo.prefix_path(arg.as_bytes()) {
            Ok(p) => std::fs::symlink_metadata(os_path(root, &p)).is_ok(),
            Err(()) => false,
        }
    };
    let paths_only = args.untracked || args.no_index;
    for arg in &args.rest[..split] {
        if paths_only {
            if args.dashdash.is_some() {
                return Err(Die::Fatal(msg::NO_INDEX_WITH_REVS.into()));
            }
            if !exists(&repo, arg) {
                return Err(Die::Fatal(crate::messages::no_such_path(arg)));
            }
            paths.push(arg.clone());
            continue;
        }
        if paths.is_empty() {
            match crate::revision::resolver(&mut repo).resolve(arg) {
                Ok(r) => {
                    let kind = repo.odb().header(&r.oid).ok().flatten().map(|h| h.kind);
                    match kind {
                        Some(ObjectKind::Blob) => {
                            revs.push((arg.clone(), r.oid, true));
                            continue;
                        }
                        Some(_) => {
                            if let Some(t) = repo.peel_to(r.oid, ObjectKind::Tree) {
                                revs.push((arg.clone(), t, false));
                                continue;
                            }
                        }
                        None => {}
                    }
                    if args.dashdash.is_some() {
                        return Err(Die::Fatal(msg::unresolved_revision(arg)));
                    }
                }
                Err(Failure::Missing { diagnosis }) => {
                    if args.dashdash.is_some() {
                        return Err(Die::Fatal(msg::unresolved_revision(arg)));
                    }
                    if !exists(&repo, arg) {
                        return Err(Die::Fatal(
                            diagnosis.unwrap_or_else(|| crate::messages::ambiguous_argument(arg)),
                        ));
                    }
                }
                Err(Failure::Ambiguous) => return Err(Die::Exit(128)),
                Err(Failure::Fatal(m)) => return Err(Die::Fatal(m)),
            }
        } else if !exists(&repo, arg) {
            return Err(Die::Fatal(crate::messages::no_such_path(arg)));
        }
        paths.push(arg.clone());
    }
    paths.extend(args.rest[split..].iter().cloned());

    if args.cached && !revs.is_empty() {
        return Err(Die::Fatal(msg::CACHED_AND_TREES.into()));
    }
    if open_pager.is_some() && (args.cached || !revs.is_empty()) {
        return Err(Die::Fatal(msg::OPEN_ONLY_WORKTREE.into()));
    }

    let root = work_tree
        .as_ref()
        .map(|w| w.as_os_str().as_encoded_bytes().to_vec());
    let popts = ParseOptions {
        prefix: prefix.clone(),
        root,
        globals: repository::pathspec_globals(ctx),
        ..Default::default()
    };
    let spec_args: Vec<String> = if paths.is_empty() {
        vec![".".to_string()]
    } else {
        paths
    };
    let pathspec = Pathspec::parse(&spec_args, &popts).map_err(|e| Die::from_error(&e))?;

    let target = if !revs.is_empty() {
        Target::Revs(revs)
    } else if args.cached {
        Target::Cached
    } else {
        Target::WorkTree {
            untracked: args.untracked,
        }
    };
    if matches!(target, Target::WorkTree { .. }) {
        repo.work_tree()?;
    }

    if !opts.quiet && open_pager.is_none() {
        crate::pager::setup_for(ctx, &config, "grep", true)?;
    }

    let (index, _) = repo.read_index_sparse()?;
    let tree_source = crate::attributes::tree_source(ctx, &mut repo, None)?;
    let spec_tree = crate::attributes::PathspecAttrs::prepare(ctx, &mut repo, &pathspec)?;
    let replace = repo.replacement_lookup();
    let repo = repo;
    let mut attrs = crate::attributes::open(&repo, &index, tree_source, false);
    let diff = attrs.id(b"diff");
    let mut printer = Printer::new(opts, colors);
    if open_pager.is_some() {
        printer.collect = Some(Vec::new());
    }
    let mut g = Grepper {
        printer,
        matcher: &matcher,
        pathspec: &pathspec,
        max_depth: args.max_depth,
        prefix: prefix.clone(),
        full_name,
        quote_high: repo.quote_path(),
        attrs: Attrs {
            attrs: Some(attrs),
            diff: Some(diff),
            config: &config,
            funcnames: HashMap::new(),
            default_funcname: FuncName::Default,
            textconv: args.textconv,
            no_repo_source: false,
        },
        spec_attrs: spec_tree
            .map(|t| RefCell::new(crate::attributes::PathspecAttrs::new(&repo, &index, t))),
        submodules: recurse_submodules.then_some(&*ctx),
    };

    let threads = match args.threads.or_else(|| {
        config.int("grep.threads").ok().flatten().map(|n| n as i32)
    }) {
        Some(n) if n > 0 => n as usize,
        _ => std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(if matches!(syn, Syntax::Perl) { MAX_PCRE_THREADS } else { MAX_GREP_THREADS }),
    };
    let make_parallel = |g: &Grepper<'_>| {
        (threads > 1 && !recurse_submodules && !args.textconv && !g.printer.opts.files_without_match)
            .then_some(Parallel {
                threads,
                counts_only: {
                    let o = &g.printer.opts;
                    (o.count || o.files_with_matches || o.quiet) && !o.skip_binary
                },
                max_count: g.printer.opts.search_limit(),
                after: g.printer.opts.after,
            })
    };

    match target {
        Target::WorkTree { untracked } => {
            let root = work_tree.clone().expect("work tree");
            // Untracked files are searched among the tracked ones, in the
            // order of their paths.
            let mut queue = std::collections::VecDeque::new();
            if untracked {
                let mut ex = if args.exclude_standard != 0 {
                    Some(super::ls_files::build_excludes(
                        &repo,
                        &[super::ls_files::ExcludeArg::Standard],
                    )?)
                } else {
                    None
                };
                let tracked: std::collections::HashSet<&[u8]> =
                    index.entries().iter().map(|e| e.path()).collect();
                let mut files = Vec::new();
                let start = pathspec.common_prefix().to_vec();
                let start = match start.iter().rposition(|&b| b == b'/') {
                    Some(i) => start[..=i].to_vec(),
                    None => Vec::new(),
                };
                walk_dir(&root, &start, &mut ex, &pathspec, &mut files);
                files.retain(|p| !tracked.contains(p.as_slice()) && g.wanted(p));
                files.sort_unstable();
                queue.extend(files);
            }
            let mut queue = untracked.then_some(&mut queue);
            // Threads search the files; what is printed is decided in order
            // as before. Only when nothing else needs the files without a
            // match (`-L`, textconv) and no untracked files or submodules
            // are interleaved.
            let parallel = make_parallel(&g).filter(|_| queue.is_none());
            match parallel {
                Some(p) => grep_worktree_parallel(&mut g, &repo, &replace, &index, &root, &p)?,
                None => grep_index(&mut g, &repo, &replace, &index, Some(&root), b"", &mut queue)?,
            }
            if let Some(q) = queue {
                grep_untracked(&mut g, &root, q, None)?;
            }
        }
        Target::Cached => grep_index(&mut g, &repo, &replace, &index, None, b"", &mut None)?,
        Target::Revs(revs) => {
            for (name, id, blob) in revs {
                if g.done() {
                    break;
                }
                if blob {
                    let Some(obj) = repo.odb().read(&replace.get(&id)).ok().flatten() else {
                        continue;
                    };
                    let path = name.split_once(':').map(|(_, p)| p.as_bytes().to_vec());
                    g.search(name.as_bytes(), path.as_deref(), &obj.data)?;
                    continue;
                }
                let mut label = name.into_bytes();
                label.push(b':');
                // In a partial clone the blobs to search are fetched from
                // the promisor remote in one batch, like git does.
                let mut ids = Vec::new();
                tree_blobs(&g, &repo, &replace, &id, b"", &mut ids);
                repo.odb().prefetch(&ids);
                match make_parallel(&g) {
                    Some(p) => grep_tree_parallel(&mut g, &repo, &replace, &id, &label, &p)?,
                    None => grep_tree(&mut g, &repo, &replace, &id, b"", 0, &label)?,
                }
            }
        }
    }
    g.flush();
    if let Some(names) = g.printer.collect.take() {
        let hit = g.printer.hit;
        if !names.is_empty() {
            let pager = open_pager.expect("pager");
            let one_pattern = patterns.len() == 1;
            let cwd = work_tree.map(|w| os_path(&w, &prefix));
            open_files(&pager, &names, one_pattern.then(|| patterns[0].as_str()), cwd)?;
        }
        return Ok(if hit { 0 } else { 1 });
    }
    Ok(if g.printer.hit { 0 } else { 1 })
}

/// Search the untracked files of `queue` (sorted, below `root`) that
/// come before `upto` (all without it).
fn grep_untracked(
    g: &mut Grepper<'_>,
    root: &Path,
    queue: &mut std::collections::VecDeque<Vec<u8>>,
    upto: Option<&[u8]>,
) -> Result<(), Die> {
    while let Some(path) = queue.front() {
        if g.done() || upto.is_some_and(|u| path.as_slice() >= u) {
            break;
        }
        let path = queue.pop_front().expect("front");
        let Ok(data) = std::fs::read(os_path(root, &path)) else {
            continue;
        };
        let name = g.shown(b"", &path);
        g.search(&name, Some(&path), &data)?;
    }
    Ok(())
}

/// The default number of threads at most (git's 8): on a tree the size of
/// linux.git's `kernel` and `lib` directories four threads were a few
/// milliseconds slower than git; the workers hold no line tables, so a
/// thread costs little memory.
const MAX_GREP_THREADS: usize = 8;

/// The same for `-P` patterns, whose matching costs enough to use more
/// (git uses up to 8).
const MAX_PCRE_THREADS: usize = 8;

/// What the threads of [`grep_parallel`] need.
struct Parallel {
    threads: usize,
    /// Only counts and names are put out (and binary files are not
    /// skipped): the threads need not hand over the file contents.
    counts_only: bool,
    max_count: Option<usize>,
    after: usize,
}

/// How many files a search needs before threads are worth starting.
const PARALLEL_MIN_FILES: usize = 32;

/// Search `n` files with threads and print them in order as before.
/// `by_worker(i)`: a thread loads file `i` (`load`); the others are
/// loaded by the thread that prints. `target(i)`: the label and path of
/// file `i`. The threads search the files and hand over the result with
/// the file, those without a selected line are dropped (they print
/// nothing); a failed search is handed over too (the printing thread
/// dies with it).
fn grep_parallel(
    g: &mut Grepper<'_>,
    n: usize,
    p: &Parallel,
    by_worker: &(dyn Fn(usize) -> bool + Sync),
    load: &(dyn Fn(usize) -> Option<Vec<u8>> + Sync),
    target: &dyn Fn(usize) -> (Vec<u8>, Vec<u8>),
) -> Result<(), Die> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    /// How far the workers may run ahead of the output (bounds the
    /// matching file contents held at once).
    const AHEAD: usize = 1024;
    // Per item, once a worker is done with it: the contents and what the
    // search decided, if there is a selected line.
    type Done = Option<(Vec<u8>, rgit_porcelain::grep::Found)>;
    let found: Vec<Mutex<Option<Done>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let consumed = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    // Signals a finished item (to the output) and output progress (to
    // the workers); conditions are changed before and checked under it.
    let gate = (Mutex::new(()), Condvar::new());
    fn lock(m: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }
    let threads = p.threads.min(n.div_ceil(PARALLEL_MIN_FILES)).max(1);
    std::thread::scope(|s| -> Result<(), Die> {
        for _ in 0..threads {
            // Each worker has its own matcher (sharing the compiled
            // patterns).
            let m = g.matcher.clone();
            let (found, next, consumed, stop, gate) = (&found, &next, &consumed, &stop, &gate);
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    {
                        let mut guard = lock(&gate.0);
                        while i >= consumed.load(Ordering::Acquire) + AHEAD && !stop.load(Ordering::Acquire) {
                            guard = gate.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if !by_worker(i) {
                        continue;
                    }
                    // A failed search is left to the printing thread
                    // (it dies there).
                    let done: Done = load(i).and_then(|data| {
                        let found =
                            rgit_porcelain::grep::search_found(&m, &data, p.max_count, p.after);
                        let wanted = found.count > 0 || found.error.is_some();
                        let data = if p.counts_only { Vec::new() } else { data };
                        wanted.then_some((data, found))
                    });
                    *found[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
                    let _guard = lock(&gate.0);
                    gate.1.notify_all();
                }
            });
        }
        let finish = || {
            stop.store(true, Ordering::Release);
            let _guard = lock(&gate.0);
            gate.1.notify_all();
        };
        #[allow(clippy::needless_range_loop)] // `i` also indexes the callbacks
        for i in 0..n {
            if g.done() {
                break;
            }
            let (data, pre) = if by_worker(i) {
                let mut guard = lock(&gate.0);
                let done = loop {
                    if let Some(d) = found[i].lock().unwrap_or_else(|e| e.into_inner()).take() {
                        break d;
                    }
                    guard = gate.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                };
                consumed.store(i + 1, Ordering::Release);
                gate.1.notify_all();
                drop(guard);
                match done {
                    Some((d, f)) => (d, Some(f)),
                    None => continue,
                }
            } else {
                consumed.store(i + 1, Ordering::Release);
                match load(i) {
                    Some(d) => (d, None),
                    None => continue,
                }
            };
            let (label, path) = target(i);
            let name = g.shown(&label, &path);
            if let Err(err) = g.search_found(&name, Some(&path), &data, pre) {
                finish();
                return Err(err);
            }
        }
        finish();
        Ok(())
    })
}

/// [`grep_index`] of the work tree files, without untracked files and
/// submodules, with threads (see [`grep_parallel`]).
fn grep_worktree_parallel(
    g: &mut Grepper<'_>,
    repo: &Repo,
    replace: &Replacements,
    index: &Index,
    root: &Path,
    p: &Parallel,
) -> Result<(), Die> {
    let mut items = Vec::new();
    let mut walk = IndexWalk::new(true);
    while let Some(item) = walk.next(index.entries(), |p| g.wanted(p), |_| false) {
        if let IndexItem::File {
            entry,
            from_worktree,
        } = item
        {
            items.push((entry, from_worktree));
        }
    }
    let odb = repo.odb();
    let load = |i: usize| {
        let (e, from_worktree) = &items[i];
        if *from_worktree {
            read_worktree_file(root, e.path())
        } else {
            odb.read(&replace.get(&e.id)).ok().flatten().map(|o| o.data)
        }
    };
    grep_parallel(
        g,
        items.len(),
        p,
        &|i| items[i].1,
        &load,
        &|i| (Vec::new(), items[i].0.path().to_vec()),
    )
}

/// [`grep_tree`] of the blobs of `tree`, without submodules, with threads
/// (see [`grep_parallel`]).
fn grep_tree_parallel(
    g: &mut Grepper<'_>,
    repo: &Repo,
    replace: &Replacements,
    tree: &rgit_hash::ObjectId,
    label: &[u8],
    p: &Parallel,
) -> Result<(), Die> {
    let mut items: Vec<(Vec<u8>, rgit_hash::ObjectId)> = Vec::new();
    let mut walk = TreeWalk::new(*tree, b"");
    let read = |id: &rgit_hash::ObjectId| match repo.read_object(&replace.get(id)) {
        Some(Object::Tree(t)) => Some(t.entries),
        _ => None,
    };
    let dirs = |p: &[u8]| g.pathspec.dir_interest(p) != DirInterest::None;
    while let Some(item) = walk.next(read, dirs) {
        match item {
            Err(id) => return Err(Die::Fatal(msg::unable_to_read(&id.to_hex()))),
            Ok(item) if !item.submodule && g.wanted(item.path) => {
                items.push((item.path.to_vec(), replace.get(&item.id)));
            }
            Ok(_) => {}
        }
    }
    let odb = repo.odb();
    let load = |i: usize| odb.read(&items[i].1).ok().flatten().map(|o| o.data);
    grep_parallel(
        g,
        items.len(),
        p,
        &|_| true,
        &load,
        &|i| (label.to_vec(), items[i].0.clone()),
    )
}

/// Search the index entries: the work tree files when `root` is given
/// (assume-unchanged and skip-worktree entries from the index), else the
/// blobs; the untracked files of `untracked` (`--untracked`) in between.
fn grep_index(
    g: &mut Grepper<'_>,
    repo: &Repo,
    replace: &Replacements,
    index: &Index,
    root: Option<&Path>,
    base: &[u8],
    untracked: &mut Option<&mut std::collections::VecDeque<Vec<u8>>>,
) -> Result<(), Die> {
    let mut walk = IndexWalk::new(root.is_some());
    while !g.done() {
        let wanted = |p: &[u8]| {
            if base.is_empty() {
                g.wanted(p)
            } else {
                g.wanted(&[base, p].concat())
            }
        };
        let dir_wanted = |d: &[u8]| {
            let d = d.strip_suffix(b"/").unwrap_or(d);
            let d = if base.is_empty() { d.to_vec() } else { [base, d].concat() };
            g.pathspec.dir_interest(&d) != DirInterest::None
        };
        let Some(item) = walk.next(index.entries(), wanted, dir_wanted) else {
            break;
        };
        let (e, from_worktree) = match item {
            // A sparse directory: its tree is searched as the index has it.
            IndexItem::SparseDir(e) => {
                let path = [base, e.path()].concat();
                grep_tree(g, repo, replace, &e.id, &path, 0, b"")?;
                continue;
            }
            IndexItem::Submodule(e) => {
                let Some(ctx) = g.submodules else { continue };
                let path = [base, e.path()].concat();
                if g.pathspec.dir_interest(&path) == DirInterest::None {
                    continue;
                }
                if let Some(mut sub) = open_submodule(ctx, repo, e.path(), root) {
                    let sub_replace = sub.replacement_lookup();
                    let (sub_index, _) = sub.read_index()?;
                    let sub_root = sub.setup.work_tree.clone();
                    let mut sub_base = path;
                    sub_base.push(b'/');
                    grep_index(
                        g,
                        &sub,
                        &sub_replace,
                        &sub_index,
                        root.and(sub_root.as_deref()),
                        &sub_base,
                        &mut None,
                    )?;
                }
                continue;
            }
            IndexItem::File {
                entry,
                from_worktree,
            } => (entry, from_worktree),
        };
        if let (Some(q), Some(r)) = (untracked.as_deref_mut(), root) {
            grep_untracked(g, r, q, Some(e.path()))?;
            if g.done() {
                break;
            }
        }
        let data = match root {
            Some(r) if from_worktree => match read_worktree_file(r, e.path()) {
                Some(d) => d,
                None => continue,
            },
            _ => match repo.odb().read(&replace.get(&e.id)).ok().flatten() {
                Some(o) => o.data,
                None => continue,
            },
        };
        let path = [base, e.path()].concat();
        let name = g.shown(b"", &path);
        g.search(&name, Some(&path), &data)?;
    }
    Ok(())
}

/// Search a tree; `base` is the path of the tree relative to the top of
/// the searched tree, `label` the `<rev>:` prefix. The first `outer`
/// bytes of `base` are the path of the submodule `repo` is (0 for the
/// top).
fn grep_tree(
    g: &mut Grepper<'_>,
    repo: &Repo,
    replace: &Replacements,
    tree: &rgit_hash::ObjectId,
    base: &[u8],
    outer: usize,
    label: &[u8],
) -> Result<(), Die> {
    let mut walk = TreeWalk::new(*tree, base);
    let pathspec = g.pathspec;
    while !g.done() {
        let read = |id: &rgit_hash::ObjectId| match repo.read_object(&replace.get(id)) {
            Some(Object::Tree(t)) => Some(t.entries),
            _ => None,
        };
        let dirs = |p: &[u8]| pathspec.dir_interest(p) != DirInterest::None;
        let item = match walk.next(read, dirs) {
            None => break,
            Some(Err(id)) => return Err(Die::Fatal(msg::unable_to_read(&id.to_hex()))),
            Some(Ok(item)) => item,
        };
        let path = item.path;
        if item.submodule {
            let Some(ctx) = g.submodules else { continue };
            if g.pathspec.dir_interest(path) == DirInterest::None {
                continue;
            }
            let Some(mut sub) = open_submodule(ctx, repo, &path[outer..], None) else {
                continue;
            };
            let sub_replace = sub.replacement_lookup();
            let Some(sub_tree) = sub.read_object(&sub_replace.get(&item.id)).and_then(|o| match o {
                Object::Commit(c) => c.tree().ok(),
                _ => None,
            }) else {
                continue;
            };
            let mut path = path.to_vec();
            path.push(b'/');
            let outer = path.len();
            grep_tree(g, &sub, &sub_replace, &sub_tree, &path, outer, label)?;
            continue;
        }
        if !g.wanted(path) {
            continue;
        }
        let Some(obj) = repo.odb().read(&replace.get(&item.id)).ok().flatten() else {
            continue;
        };
        let name = g.shown(label, path);
        g.search(&name, Some(path), &obj.data)?;
    }
    Ok(())
}

/// The blobs of `tree` (below `base`) that [`grep_tree`] searches in
/// `repo` itself (not in submodules), for a batched prefetch.
fn tree_blobs(
    g: &Grepper<'_>,
    repo: &Repo,
    replace: &Replacements,
    tree: &rgit_hash::ObjectId,
    base: &[u8],
    ids: &mut Vec<rgit_hash::ObjectId>,
) {
    let mut walk = TreeWalk::new(*tree, base);
    let read = |id: &rgit_hash::ObjectId| match repo.read_object(&replace.get(id)) {
        Some(Object::Tree(t)) => Some(t.entries),
        _ => None,
    };
    let dirs = |p: &[u8]| g.pathspec.dir_interest(p) != DirInterest::None;
    while let Some(item) = walk.next(read, dirs) {
        if let Ok(item) = item {
            if !item.submodule && g.wanted(item.path) {
                ids.push(replace.get(&item.id));
            }
        }
    }
}

/// Open the submodule at `path` (relative to the top of `repo`'s work
/// tree) when its repository exists. `root`: the work tree of `repo` is
/// searched, so the submodule must be checked out there.
pub(crate) fn open_submodule(ctx: &Context, repo: &Repo, path: &[u8], root: Option<&Path>) -> Option<Repo> {
    // Only active submodules (`submodule.<name>.active`, `submodule.active`,
    // `submodule.<name>.url`).
    let name = crate::submodules::load_gitmodules(repo, None)
        .ok()
        .and_then(|gm| gm.by_path(path).map(|s| s.name.to_vec()))
        .unwrap_or_else(|| path.to_vec());
    if !rgit_submodule::is_active(&repo.config, &name, path) {
        return None;
    }
    let git_dir = crate::submodules::sub_git_dir(repo, path)?;
    let work_tree = repo
        .setup
        .work_tree
        .as_ref()
        .map(|w| os_path(w, path))
        .filter(|d| rgit_submodule::gitdir::git_dir_of(d).is_some());
    if root.is_some() && work_tree.is_none() {
        return None;
    }
    let mut opts = rgit_repo::SetupOptions::from_process().ok()?;
    opts.cwd = work_tree.clone().unwrap_or_else(|| git_dir.clone());
    opts.git_dir = Some(git_dir);
    opts.work_tree = work_tree;
    opts.common_dir = None;
    opts.object_dir = None;
    let env = rgit_config::SystemEnv::default();
    let mut protected =
        rgit_repo::StandardProtectedConfig::new(&env, crate::repo::command_line(ctx));
    let setup = rgit_repo::setup(&opts, &mut protected).ok()?;
    Repo::from_setup(ctx, setup).ok()
}

/// Normalise a path relative to the current directory; `None` when it
/// leaves it.
fn normalise_inside(arg: &str) -> Option<Vec<u8>> {
    if arg.starts_with('/') {
        let cwd = rgit_fs::path::current_dir().ok()?;
        let rest = Path::new(arg).strip_prefix(&cwd).ok()?;
        return normalise_inside(rest.to_str()?).or(Some(Vec::new()));
    }
    let mut parts: Vec<&str> = Vec::new();
    for c in arg.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    let mut out = parts.join("/").into_bytes();
    if arg.ends_with('/') && !out.is_empty() {
        out.push(b'/');
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn run_no_index(
    ctx: &mut Context,
    args: &Args,
    config: &ConfigSet,
    mut opts: Options,
    colors: Option<Colors>,
    matcher: &Matcher,
    open_pager: Option<String>,
    outside: bool,
) -> CmdResult {
    // git reads the attributes of every file unless `-a` makes the `diff`
    // attribute irrelevant (`--textconv` and `-W` still need it); outside a
    // repository an attribute source is fatal then.
    let no_repo_source = outside
        && (ctx.attr_source.is_some() || std::env::var_os("GIT_ATTR_SOURCE").is_some())
        && (!opts.text || args.textconv || opts.function_context);
    let split = args.dashdash.unwrap_or(args.rest.len());
    if args.dashdash.is_some() && split > 0 {
        return Err(Die::Fatal(msg::NO_INDEX_WITH_REVS.into()));
    }
    let mut specs = Vec::new();
    for (i, arg) in args.rest.iter().enumerate() {
        if i < split && std::fs::symlink_metadata(arg).is_err() {
            return Err(Die::Fatal(crate::messages::no_such_path(arg)));
        }
        if normalise_inside(arg).is_none() {
            return Err(Die::Fatal(msg::outside_directory(arg)));
        }
        specs.push(arg.clone());
    }
    let cwd = rgit_fs::path::current_dir().map_err(|e| Die::from_error(&e))?;
    let popts = ParseOptions {
        prefix: Vec::new(),
        root: Some(cwd.as_os_str().as_encoded_bytes().to_vec()),
        globals: repository::pathspec_globals(ctx),
        ..Default::default()
    };
    if specs.is_empty() {
        specs.push(".".into());
    }
    let pathspec = Pathspec::parse(&specs, &popts).map_err(|e| Die::from_error(&e))?;
    if !opts.quiet && open_pager.is_none() {
        crate::pager::setup_for(ctx, config, "grep", true)?;
    }
    let mut ex = if args.exclude_standard == 1 {
        let mut ex = rgit_worktree::ignore::Excludes::new(cwd.clone());
        ex.set_per_directory(b".gitignore".to_vec());
        let env = rgit_config::SystemEnv::default();
        let file = match config.path("core.excludesfile", &env) {
            Ok(Some(p)) => Some(p),
            _ => rgit_worktree::ignore::default_excludes_file(|k| std::env::var_os(k)),
        };
        if let Some(f) = file {
            let shown = f.as_os_str().as_encoded_bytes().to_vec();
            let _ = ex.add_file(&f, shown);
        }
        Some(ex)
    } else {
        None
    };
    let mut files = Vec::new();
    // With `core.ignoreCase` git starts at the literal directory of the
    // pathspec as it was typed, whatever case the file system spells it in.
    let start = if config.bool("core.ignorecase").ok().flatten().unwrap_or(false) {
        let prefix = pathspec.common_prefix();
        prefix
            .iter()
            .rposition(|&b| b == b'/')
            .map_or_else(Vec::new, |i| prefix[..=i].to_vec())
    } else {
        Vec::new()
    };
    walk_dir(&cwd, &start, &mut ex, &pathspec, &mut files);
    opts.with_filename = args.with_filename;
    let mut printer = Printer::new(opts, colors);
    if open_pager.is_some() {
        printer.collect = Some(Vec::new());
    }
    let mut g = Grepper {
        printer,
        matcher,
        pathspec: &pathspec,
        max_depth: args.max_depth,
        prefix: Vec::new(),
        full_name: true,
        quote_high: config.bool("core.quotepath").ok().flatten().unwrap_or(true),
        attrs: Attrs {
            attrs: None,
            diff: None,
            config,
            funcnames: HashMap::new(),
            default_funcname: FuncName::Default,
            textconv: false,
            no_repo_source,
        },
        spec_attrs: None,
        submodules: None,
    };
    for path in files {
        if g.done() {
            break;
        }
        if !g.wanted(&path) {
            continue;
        }
        let Ok(data) = std::fs::read(os_path(&cwd, &path)) else {
            continue;
        };
        let name = g.shown(b"", &path);
        g.search(&name, Some(&path), &data)?;
    }
    g.flush();
    if let Some(names) = g.printer.collect.take() {
        if !names.is_empty() {
            let pager = open_pager.expect("pager");
            open_files(&pager, &names, None, Some(cwd))?;
        }
    }
    Ok(if g.printer.hit { 0 } else { 1 })
}

/// `-O`: run the pager on the matching files; `less` and `vi` are told to
/// jump to the only pattern.
fn open_files(
    pager: &str,
    names: &[Vec<u8>],
    pattern: Option<&str>,
    cwd: Option<PathBuf>,
) -> Result<(), Die> {
    let args = rgit_porcelain::grep::open_files_args(pager, names, pattern);
    let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
    let mut cmd = rgit_ident::editor::shell_command(pager, &refs);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let _ = rgit_fs::stdio::stdout().flush();
    cmd.status().map_err(|e| {
        eprintln!(
            "error: {}",
            crate::messages::pager::cannot_run(pager, &rgit_messages::strerror(&e))
        );
        Die::Exit(255)
    })?;
    Ok(())
}
