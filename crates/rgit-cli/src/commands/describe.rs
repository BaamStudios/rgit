// SPDX-License-Identifier: MIT
//! `git describe` (Documentation/git-describe.adoc): the nearest tag (or
//! reference) of a commit, `--contains` through name-rev, `--dirty` and
//! `--broken`, and blobs as `<commit-ish>:<path>`.

use crate::argv::CommandArgs as _;
use std::collections::HashMap;
use std::io::Write;

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_refs::files::FilesStore;
use rgit_porcelain::describe::{self, Name};
use rgit_revwalk::describe::MAX_CANDIDATES;
use rgit_revwalk::revision::{Flags, ObjectLookup, Resolver};

use super::name_rev::{self, bad_object, peel};
use crate::messages::describe as msg;
use crate::prelude::*;
use crate::refs_support::{self, Revs};
use crate::repo::{self, Mode};

const DEFAULT_CANDIDATES: i32 = 10;
const MIN_ABBREV: usize = 4;

/// What `%(describe)` of many references shares: the names of each set of
/// options and the commits read so far.
#[derive(Default)]
pub(crate) struct Shared {
    names: HashMap<(Vec<String>, Vec<String>), rgit_hash::OidMap<Name>>,
    commits: rgit_hash::OidMap<rgit_revwalk::walk::CommitInfo>,
}

/// `%(describe[:<options>])` of `id`: `git describe` with the options
/// `--tags`, `--abbrev=<n>`, `--match=<glob>` and `--exclude=<glob>`
/// (`args`), in this process. Empty when `git describe` would fail; no
/// messages.
pub(crate) fn for_format(revs: &Revs, store: &FilesStore, id: &ObjectId, args: &[String]) -> Vec<u8> {
    let mut s = Settings {
        all: false,
        tags: false,
        long: false,
        first_parent: false,
        debug: false,
        always: false,
        abbrev: None,
        candidates: DEFAULT_CANDIDATES as usize,
    };
    let (mut patterns, mut excludes) = (Vec::new(), Vec::new());
    for a in args {
        if a == "--tags" {
            s.tags = true;
        } else if let Some(n) = a.strip_prefix("--abbrev=") {
            s.abbrev = match n.parse::<usize>() {
                Ok(0) => Some(0),
                Ok(n) => Some(n.max(MIN_ABBREV)),
                Err(_) => return Vec::new(),
            };
        } else if let Some(g) = a.strip_prefix("--match=") {
            patterns.push(g.to_owned());
        } else if let Some(g) = a.strip_prefix("--exclude=") {
            excludes.push(g.to_owned());
        }
    }
    let line = revs.with_resolver(|r| {
        let objects = r.repo().objects;
        let mut shared = revs.describe_cache.borrow_mut();
        let key = (patterns, excludes);
        if !shared.names.contains_key(&key) {
            let names = describe::collect_names(
                objects,
                store,
                &describe::Names {
                    all: false,
                    patterns: &key.0,
                    excludes: &key.1,
                },
            )
            .ok()?;
            shared.names.insert(key.clone(), names);
        }
        let Shared { names, commits } = &mut *shared;
        let names = &names[&key];
        if names.is_empty() {
            return None;
        }
        let cache = RefCell::new(std::mem::take(commits));
        let d = Describer {
            r,
            objects,
            names,
            s: &s,
            quiet: true,
            cache: Some(&cache),
        };
        let line = d.describe_arg(&id.to_hex()).ok();
        *commits = cache.into_inner();
        line
    });
    line.map(String::into_bytes).unwrap_or_default()
}

struct Settings {
    all: bool,
    tags: bool,
    long: bool,
    first_parent: bool,
    debug: bool,
    always: bool,
    /// 0: no hex part; otherwise at least this many digits.
    abbrev: Option<usize>,
    candidates: usize,
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let contains = Cell::new(false);
    let debug = Cell::new(false);
    let all = Cell::new(false);
    let tags = Cell::new(false);
    let long = Cell::new(false);
    let first_parent = Cell::new(false);
    // None: default abbreviation; Some(0): none.
    let abbrev: Cell<Option<i64>> = Cell::new(None);
    let candidates = Cell::new(DEFAULT_CANDIDATES);
    let patterns = RefCell::new(Vec::new());
    let excludes = RefCell::new(Vec::new());
    let always = Cell::new(false);
    let dirty: RefCell<Option<String>> = RefCell::new(None);
    let broken: RefCell<Option<String>> = RefCell::new(None);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag(None, "contains", &contains, msg::HELP_CONTAINS),
            Opt::flag(None, "debug", &debug, msg::HELP_DEBUG),
            Opt::flag(None, "all", &all, msg::HELP_ALL),
            Opt::flag(None, "tags", &tags, msg::HELP_TAGS),
            Opt::flag(None, "long", &long, msg::HELP_LONG),
            Opt::flag(None, "first-parent", &first_parent, msg::HELP_FIRST_PARENT),
            Opt::callback(None, "abbrev", Some("n"), msg::HELP_ABBREV, |v, unset| {
                if unset {
                    abbrev.set(Some(0));
                    return Ok(());
                }
                match v {
                    None => abbrev.set(None),
                    Some(v) => match v.parse::<i64>() {
                        Ok(n) => abbrev.set(Some(n)),
                        Err(_) => {
                            return Err(CallbackError::Error(
                                crate::messages::abbrev_not_numeric("abbrev"),
                            ));
                        }
                    },
                }
                Ok(())
            })
            .optional(None),
            Opt::callback(None, "exact-match", None, msg::HELP_EXACT_MATCH, |_, unset| {
                candidates.set(if unset { DEFAULT_CANDIDATES } else { 0 });
                Ok(())
            })
            .noarg(),
            Opt::integer(None, "candidates", &candidates, msg::HELP_CANDIDATES),
            Opt::string_list(None, "match", &patterns, "pattern", msg::HELP_MATCH),
            Opt::string_list(None, "exclude", &excludes, "pattern", msg::HELP_EXCLUDE),
            Opt::flag(None, "always", &always, msg::HELP_ALWAYS),
            Opt::callback(None, "dirty", Some("mark"), msg::HELP_DIRTY, |v, unset| {
                *dirty.borrow_mut() = (!unset).then(|| v.unwrap_or("-dirty").to_owned());
                Ok(())
            })
            .optional(None),
            Opt::callback(None, "broken", Some("mark"), msg::HELP_BROKEN, |v, unset| {
                *broken.borrow_mut() = (!unset).then(|| v.unwrap_or("-broken").to_owned());
                Ok(())
            })
            .optional(None),
        ],
    );
    let mut args = parser.parse(argv)?.args;
    drop(parser);
    let abbrev = match abbrev.get() {
        None => None,
        Some(0) => Some(0),
        Some(n) => Some(usize::try_from(n).unwrap_or(0).max(MIN_ABBREV)),
    };
    if long.get() && abbrev == Some(0) {
        return Err(Die::Fatal(msg::incompatible("--long", "--abbrev=0")));
    }
    let patterns = patterns.take();
    let excludes = excludes.take();

    if contains.get() {
        let mut opts = name_rev::Options {
            name_only: true,
            tags: !all.get(),
            allow_undefined: false,
            always: always.get(),
            peel_tag: true,
            ..Default::default()
        };
        let kinds: &[&str] = if all.get() {
            &["refs/heads/", "refs/remotes/", "refs/tags/"]
        } else {
            &["refs/tags/"]
        };
        for p in &patterns {
            opts.refs.extend(kinds.iter().map(|k| format!("{k}{p}")));
        }
        for p in &excludes {
            opts.exclude.extend(kinds.iter().map(|k| format!("{k}{p}")));
        }
        if args.is_empty() {
            args.push("HEAD".into());
        }
        return name_rev::name_revs(ctx, &opts, &args);
    }

    let dirty = dirty.take();
    let broken = broken.take();
    if !args.is_empty() {
        if dirty.is_some() {
            return Err(Die::Fatal(msg::option_and_commitishes("--dirty")));
        }
        if broken.is_some() {
            return Err(Die::Fatal(msg::option_and_commitishes("--broken")));
        }
    }

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = refs_support::load_config(ctx, &setup)?;
    let store = refs_support::ref_store(&setup, &config);
    let mut revs = Revs::new(ctx, &setup)?;
    revs.use_commit_graph(&setup);
    let settings = Settings {
        all: all.get(),
        tags: tags.get(),
        long: long.get(),
        first_parent: first_parent.get(),
        debug: debug.get(),
        always: always.get(),
        abbrev,
        candidates: usize::try_from(candidates.get()).unwrap_or(0),
    };

    let suffix = if dirty.is_some() || broken.is_some() {
        work_tree_suffix(ctx, dirty.as_deref(), broken.as_deref())?
    } else {
        String::new()
    };
    if args.is_empty() {
        args.push("HEAD".into());
    }

    revs.with_resolver(|r| {
        let objects = r.repo().objects;
        let names = describe::collect_names(
            objects,
            &store,
            &describe::Names {
                all: settings.all,
                patterns: &patterns,
                excludes: &excludes,
            },
        )
        .map_err(Die::Fatal)?;
        if names.is_empty() && !settings.always {
            return Err(Die::Fatal(msg::NO_NAMES.to_owned()));
        }
        let commit_cache = RefCell::new(Default::default());
        let d = Describer {
            r,
            objects,
            names: &names,
            s: &settings,
            quiet: false,
            cache: Some(&commit_cache),
        };
        let mut out = crate::argv::stdout();
        for arg in &args {
            let line = d.describe_arg(arg)?;
            let _ = writeln!(out, "{line}{suffix}");
            let _ = out.flush();
        }
        Ok(0)
    })
}

/// `--dirty`/`--broken`: refresh the index and compare the work tree with
/// `HEAD` through `update-index` and `diff-index` child processes.
fn work_tree_suffix(
    ctx: &Context,
    dirty: Option<&str>,
    broken: Option<&str>,
) -> Result<String, Die> {
    let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::Fatal(e.to_string()))?;
    let run = |args: &[&str]| -> Option<i32> {
        std::process::Command::new(&exe)
            .raw_args(args)
            .envs(ctx.child_env())
            .status()
            .ok()
            .and_then(|s| s.code())
    };
    let dirty_mark = dirty.unwrap_or("-dirty").to_owned();
    let refreshed = run(&["update-index", "--unmerged", "-q", "--refresh"]);
    let diff = run(&["diff-index", "--quiet", "HEAD", "--"]);
    match broken {
        Some(mark) => Ok(match diff {
            Some(0) => String::new(),
            Some(1) => dirty_mark,
            _ => mark.to_owned(),
        }),
        None => {
            if !matches!(refreshed, Some(0 | 1)) {
                return Err(Die::Exit(refreshed.unwrap_or(rgit_messages::EXIT_FATAL)));
            }
            match diff {
                Some(0) => Ok(String::new()),
                Some(1) => Ok(dirty_mark),
                code => Err(Die::Exit(code.unwrap_or(rgit_messages::EXIT_FATAL))),
            }
        }
    }
}

/// Describes the arguments of the command.
struct Describer<'a, 'r> {
    r: &'a Resolver<'r>,
    objects: &'a dyn ObjectLookup,
    names: &'a rgit_hash::OidMap<Name>,
    s: &'a Settings,
    /// No warnings (`%(describe)`).
    quiet: bool,
    /// Commits read by earlier searches.
    cache: Option<&'a RefCell<rgit_hash::OidMap<rgit_revwalk::walk::CommitInfo>>>,
}

impl Describer<'_, '_> {
    fn describe_arg(&self, arg: &str) -> Result<String, Die> {
        let flags = Flags {
            quiet: true,
            ..Flags::default()
        };
        let oid = self
            .r
            .resolve_with(arg, flags)
            .map_err(|_| Die::Fatal(msg::not_a_valid_object(arg)))?;
        let peeled = peel(self.objects, &oid);
        let kind = |id: &ObjectId| self.objects.kind(id).ok().flatten();
        if let Some(c) = peeled.filter(|p| kind(p) == Some(ObjectKind::Commit)) {
            return self.describe_commit(&c, arg);
        }
        if kind(&oid) == Some(ObjectKind::Blob) {
            return self.describe_blob(&oid);
        }
        Err(Die::Fatal(msg::neither_commit_nor_blob(arg)))
    }

    fn hex(&self, id: &ObjectId) -> String {
        let len = match self.s.abbrev {
            None => self.r.default_abbrev(),
            Some(0) => return id.to_hex(),
            Some(n) => n,
        };
        if len >= id.kind().hex_len() {
            return id.to_hex();
        }
        self.r
            .unique_abbrev(id, len)
            .unwrap_or_else(|_| id.to_hex_with_len(len))
    }

    /// The name to print for `n`, warning when an annotated tag's own name
    /// differs from its reference (such names always get the long form).
    fn display(&self, n: &Name) -> (String, bool) {
        let (shown, own) = describe::display(self.objects, n, self.s.all);
        if let Some(own) = own.as_ref().filter(|_| !self.quiet) {
            eprintln!("warning: {}", msg::externally_known(&n.path, own));
        }
        (shown, own.is_some())
    }

    fn format(&self, n: &Name, depth: usize, commit: &ObjectId) -> String {
        let (name, misnamed) = self.display(n);
        let long = misnamed || (self.s.abbrev != Some(0) && (depth > 0 || self.s.long));
        if !long {
            return name;
        }
        format!("{name}-{depth}-g{}", self.hex(commit))
    }

    fn describe_commit(&self, commit: &ObjectId, arg: &str) -> Result<String, Die> {
        let s = self.s;
        if s.debug {
            eprintln!("{}", msg::debug_describe(arg));
        }
        if let Some(n) = self.names.get(commit) {
            if search_usable(s, n) {
                return Ok(self.format(n, 0, commit));
            }
        }
        if s.candidates == 0 {
            return Err(Die::Fatal(msg::no_exact_match(&commit.to_hex())));
        }
        if s.debug {
            eprintln!("{}", msg::SEARCHING);
        }
        if self.names.is_empty() {
            return Ok(self.hex(commit));
        }
        let search = describe::Search {
            tags: s.tags,
            all: s.all,
            first_parent: s.first_parent,
            candidates: s.candidates,
        };
        let out = match self.cache {
            Some(cache) => describe::search_cached(
                self.objects,
                self.names,
                commit,
                &search,
                &mut cache.borrow_mut(),
            ),
            None => describe::search(self.objects, self.names, commit, &search),
        }
        .map_err(bad_object)?;
        if out.candidates.is_empty() {
            if s.always {
                return Ok(self.hex(commit));
            }
            let hex = commit.to_hex();
            return Err(Die::Fatal(if out.unusable_seen > 0 {
                msg::no_annotated_tags(&hex)
            } else {
                msg::no_tags(&hex)
            }));
        }
        if s.debug {
            if let Some(f) = &out.finished_at {
                eprintln!("{}", msg::debug_finished(&f.to_hex()));
            }
            for c in &out.candidates {
                let n = &self.names[&c.commit];
                let kind = match n.prio {
                    2 => msg::KIND_ANNOTATED,
                    1 => msg::KIND_LIGHTWEIGHT,
                    _ => msg::KIND_HEAD,
                };
                eprintln!("{}", msg::debug_candidate(kind, c.depth, &n.path));
            }
            eprintln!("{}", msg::debug_traversed(out.traversed));
            if let Some(g) = &out.gave_up_at {
                let max = s.candidates.min(MAX_CANDIDATES);
                eprintln!("{}", msg::debug_gave_up(max, &g.to_hex()));
            }
        }
        let best = &out.candidates[0];
        Ok(self.format(&self.names[&best.commit], best.depth, commit))
    }

    /// A blob as `<commit>:<path>`: the oldest commit (reverse walk from
    /// `HEAD`) whose tree holds it.
    fn describe_blob(&self, blob: &ObjectId) -> Result<String, Die> {
        let hex = blob.to_hex();
        let head = self.r.repo().refs.resolve("HEAD").ok().flatten();
        let Some(head) = head.and_then(|h| h.oid) else {
            return Err(Die::Fatal(msg::blob_unborn(&hex)));
        };
        let unreachable = || Die::Fatal(msg::blob_unreachable(&hex));
        let head = peel(self.objects, &head)
            .filter(|c| self.objects.kind(c).ok().flatten() == Some(ObjectKind::Commit))
            .ok_or_else(unreachable)?;
        let (c, path) = describe::find_blob(self.objects, &head, blob)
            .map_err(bad_object)?
            .ok_or_else(unreachable)?;
        let name = self.describe_commit(&c, &c.to_hex())?;
        Ok(format!("{name}:{}", String::from_utf8_lossy(&path)))
    }
}

/// Whether `n` may describe a commit under `s`.
fn search_usable(s: &Settings, n: &Name) -> bool {
    s.tags || s.all || n.prio == 2
}
