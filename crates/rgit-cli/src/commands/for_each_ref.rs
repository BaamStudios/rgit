// SPDX-License-Identifier: MIT
//! `git for-each-ref` (Documentation/git-for-each-ref.adoc,
//! for-each-ref-options.adoc, ref-reachability-filters.adoc): patterns,
//! `--exclude`, `--stdin`, `--include-root-refs`, `--start-after`, the
//! reachability filters `--points-at`, `--[no-]merged`,
//! `--[no-]contains`, `--sort` (several keys, `version:`), `--count`,
//! `--color`, quoting styles and the format language of
//! [`crate::ref_filter`].

use std::io::Write;

use rgit_config::color::ColorBool;
use rgit_porcelain::ref_filter::{Filters, ItemCache, Listed, Select, Selection, Which};

use crate::messages::for_each_ref as msg;
use crate::messages::ref_filter as rmsg;
use crate::prelude::*;
use crate::ref_filter::{self, FormatError, Quote, RepoParts, SortKey};
use crate::refs_support::{self, Objects, Revs};
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    run_with_usage(ctx, argv, msg::USAGE)
}

/// `for-each-ref` with another usage text (`git refs list`).
pub fn run_with_usage(ctx: &mut Context, argv: &[String], usage: &[&str]) -> CmdResult {
    let quote = Cell::new(Quote::None);
    let quote_count = Cell::new(0);
    let omit_empty = Cell::new(false);
    let count = Cell::new(0);
    let format: RefCell<Option<String>> = RefCell::new(None);
    let start_after: RefCell<Option<String>> = RefCell::new(None);
    let excludes: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let sorts: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let points_at: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let reach: RefCell<Vec<(Which, String)>> = RefCell::new(Vec::new());
    let color: Cell<Option<ColorBool>> = Cell::new(None);
    let ignore_case = Cell::new(false);
    let stdin = Cell::new(false);
    let root_refs = Cell::new(false);
    let quote_opt = |short: Option<char>, long: &'static str, q: Quote, help: &'static str| {
        let quote = &quote;
        let quote_count = &quote_count;
        Opt::callback(short, long, None, help, move |_, unset| {
            if unset {
                quote.set(Quote::None);
            } else {
                quote.set(q);
                quote_count.set(quote_count.get() + 1);
            }
            Ok(())
        })
        .noarg()
    };
    let reach_opt = |long: &'static str, which: Which, help: &'static str| {
        let reach = &reach;
        Opt::callback(None, long, Some("commit"), help, move |v, _| {
            reach
                .borrow_mut()
                .push((which, v.unwrap_or("HEAD").to_owned()));
            Ok(())
        })
        .lastarg_default("HEAD")
        .noneg()
    };
    let mut parser = Parser::new(
        usage,
        vec![
            quote_opt(Some('s'), "shell", Quote::Shell, msg::HELP_SHELL),
            quote_opt(Some('p'), "perl", Quote::Perl, msg::HELP_PERL),
            quote_opt(None, "python", Quote::Python, msg::HELP_PYTHON),
            quote_opt(None, "tcl", Quote::Tcl, msg::HELP_TCL),
            Opt::flag(None, "omit-empty", &omit_empty, msg::HELP_OMIT_EMPTY),
            Opt::group(""),
            Opt::integer(None, "count", &count, msg::HELP_COUNT),
            Opt::string(None, "format", &format, "format", msg::HELP_FORMAT),
            Opt::string(
                None,
                "start-after",
                &start_after,
                "marker",
                msg::HELP_START_AFTER,
            ),
            Opt::callback(None, "color", Some("when"), msg::HELP_COLOR, |v, unset| {
                color.set(Some(crate::color::parse_when(v, unset)?));
                Ok(())
            })
            .optional(None),
            Opt::string_list(None, "exclude", &excludes, "pattern", msg::HELP_EXCLUDE),
            Opt::string_list(None, "sort", &sorts, "key", msg::HELP_SORT),
            Opt::string_list(None, "points-at", &points_at, "object", msg::HELP_POINTS_AT),
            reach_opt("merged", Which::Merged, msg::HELP_MERGED),
            reach_opt("no-merged", Which::NoMerged, msg::HELP_NO_MERGED),
            reach_opt("contains", Which::Contains, msg::HELP_CONTAINS),
            reach_opt("no-contains", Which::NoContains, msg::HELP_NO_CONTAINS),
            Opt::flag(None, "ignore-case", &ignore_case, msg::HELP_IGNORE_CASE),
            Opt::flag(None, "stdin", &stdin, msg::HELP_STDIN),
            Opt::flag(
                None,
                "include-root-refs",
                &root_refs,
                msg::HELP_INCLUDE_ROOT_REFS,
            ),
        ],
    );
    let args = parser.parse(argv)?.args;
    let max = match count.get() {
        n if n < 0 => {
            return Err(parser
                .error_with_usage(&msg::invalid_count(&n.to_string()))
                .into());
        }
        0 => None,
        n => Some(n as usize),
    };
    if quote_count.get() > 1 {
        return Err(parser.error_with_usage(msg::MORE_THAN_ONE_QUOTING).into());
    }
    let fmt = format
        .borrow()
        .clone()
        .unwrap_or_else(|| msg::DEFAULT_FORMAT.to_owned());
    let fmt = match crate::ref_filter::parse_format(&fmt) {
        Ok(f) => f,
        Err(FormatError::Malformed(rest)) => {
            return Err(parser
                .error_with_usage(&rmsg::malformed_format(&rest))
                .into());
        }
        Err(e) => return Err(e.into()),
    };
    drop(parser);
    let quote = quote.get();
    if fmt.has_raw() && matches!(quote, Quote::Shell | Quote::Python | Quote::Tcl) {
        return Err(Die::Fatal(rmsg::RAW_QUOTED.to_owned()));
    }
    if fmt.has_rest() {
        return Err(Die::Fatal(rmsg::rejected_atom("rest")));
    }
    let custom_sort = !sorts.borrow().is_empty();
    let keys = if custom_sort {
        ref_filter::parse_sort_keys(&sorts.borrow())?
    } else {
        vec![SortKey::parse("refname")?]
    };

    let mut patterns = args.clone();
    if stdin.get() {
        if !args.is_empty() {
            return Err(Die::Fatal(msg::STDIN_AND_PATTERNS.to_owned()));
        }
        let input = std::io::stdin();
        let mut line = String::new();
        while std::io::BufRead::read_line(&mut input.lock(), &mut line).unwrap_or(0) > 0 {
            patterns.push(line.trim_end_matches('\n').to_owned());
            line.clear();
        }
    }
    let start_after = start_after.borrow().clone();
    if start_after.is_some() {
        if !patterns.is_empty() {
            return Err(Die::Fatal(msg::START_AFTER_PATTERNS.to_owned()));
        }
        if custom_sort {
            return Err(Die::Fatal(msg::START_AFTER_SORT.to_owned()));
        }
    }

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = refs_support::load_config(ctx, &setup)?;
    let store = refs_support::ref_store(&setup, &config);
    let mut objects = Objects::open(&setup);
    objects.use_commit_graph(&setup, &config);
    let mut revs = Revs::new(ctx, &setup)?;
    revs.use_commit_graph(&setup);

    let filters = resolve_filters(&points_at.borrow(), &reach.borrow(), &objects, &revs)?;

    let mut env = ref_filter::env(
        &objects,
        &store,
        Some(RepoParts {
            setup: &setup,
            config: &config,
            revs: &revs,
        }),
    );
    env.quote = quote;
    env.color = match color.get() {
        Some(ColorBool::Always) => true,
        Some(ColorBool::Never) => false,
        Some(ColorBool::Auto) | None => crate::color::auto(&config),
    };
    env.prepare(fmt.atoms().chain(keys.iter().map(|k| &k.atom)))?;

    let icase = ignore_case.get();
    let excludes = excludes.borrow();
    let selection = Selection {
        patterns: &patterns,
        excludes: &excludes,
        ignore_case: icase,
        start_after: start_after.as_deref(),
        include_root_refs: root_refs.get(),
    };
    // Read as it goes (loose references merged with packed-refs).
    let listed = Select::new(&store, &objects, selection, filters)?;
    let mut out = Output::new();
    let listing = || -> Result<(), Die> {
        let mut shown = 0;
        let show = |out: &mut Output, mut line: Vec<u8>| {
            if omit_empty.get() && line.is_empty() {
                return;
            }
            line.push(b'\n');
            out.write(&line);
        };
        if ref_filter::in_store_order(&keys, icase, fmt.atoms()) {
            // Already in order: each reference is formatted as it is read
            // (git does the same, also with the reachability filters).
            for entry in listed {
                if max.is_some_and(|m| shown >= m) {
                    break;
                }
                let Some(it) = report(entry?) else { continue };
                shown += 1;
                let line = env.render(&fmt.pieces, &it, &ItemCache::default(), fmt.reset_at_eol)?;
                show(&mut out, line);
            }
        } else {
            let mut items = Vec::new();
            for entry in listed {
                if let Some(it) = report(entry?) {
                    items.push(it);
                }
            }
            env.choose_bases(items.iter().map(|it| (it.name.as_str(), it.oid)));
            let suffixes = if keys.iter().any(|k| k.version) {
                ref_filter::version_suffixes(&config)
            } else {
                Vec::new()
            };
            let items = env.sort(items, &keys, icase, &suffixes)?;
            for (it, cache) in items.iter().take(max.unwrap_or(usize::MAX)) {
                let line = env.render(&fmt.pieces, it, cache, fmt.reset_at_eol)?;
                show(&mut out, line);
            }
        }
        Ok(())
    };
    match listing() {
        Ok(()) => {
            out.finish();
            Ok(0)
        }
        Err(die) => {
            // git's buffered standard output reaches a pipe or file when
            // it exits, after the messages on standard error.
            let code = die.emit();
            out.finish();
            Err(Die::Exit(code))
        }
    }
}

/// Standard output as git's stdio has it: written line by line on a
/// terminal, else in blocks of [`Output::BLOCK`] bytes and at the end.
struct Output {
    buf: Vec<u8>,
    tty: bool,
}

impl Output {
    const BLOCK: usize = 4096;

    fn new() -> Output {
        Output {
            buf: Vec::new(),
            tty: std::io::IsTerminal::is_terminal(&std::io::stdout()),
        }
    }

    fn write(&mut self, line: &[u8]) {
        self.buf.extend_from_slice(line);
        if self.tty {
            self.finish();
            return;
        }
        if self.buf.len() >= Self::BLOCK {
            let whole = self.buf.len() / Self::BLOCK * Self::BLOCK;
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&self.buf[..whole]);
            let _ = out.flush();
            self.buf.drain(..whole);
        }
    }

    fn finish(&mut self) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&self.buf);
        let _ = out.flush();
        self.buf.clear();
    }
}

/// Warns about a broken reference; the listed reference otherwise.
fn report(entry: Listed) -> Option<ref_filter::RefItem> {
    match entry {
        Listed::Ref(it) => Some(it),
        Listed::Broken(n) => {
            crate::argv::errln(&format!("warning: {}", msg::ignoring_broken_ref(&n)));
            None
        }
        Listed::BadName(n) => {
            let w = rgit_refs::messages::ignoring_broken_name(&n);
            crate::argv::errln(&format!("warning: {w}"));
            None
        }
    }
}

/// Resolves `--points-at` (any object) and the reachability filters (a
/// commit; tags are peeled).
fn resolve_filters(
    points_at: &[String],
    reach: &[(Which, String)],
    objects: &Objects,
    revs: &Revs,
) -> Result<Filters, Die> {
    let mut f = Filters::default();
    for p in points_at {
        let id = revs
            .resolve(p)
            .ok_or_else(|| Die::Error(rmsg::malformed_object_name_quoted(p), 129))?;
        f.points_at.push(id);
    }
    for (which, name) in reach {
        let Some(id) = revs.resolve(name) else {
            return Err(match which {
                Which::Merged | Which::NoMerged => Die::Fatal(rmsg::malformed_object_name(name)),
                _ => Die::Error(rmsg::malformed_object_name(name), 129),
            });
        };
        if let Err(kind) = f.add(objects, *which, id) {
            if let Some(k) = kind {
                crate::argv::errln(&format!("error: {}", rmsg::not_a_commit(&id.to_hex(), k.name())));
            }
            return Err(Die::Error(
                match which {
                    Which::Merged => rmsg::must_point_to_commit("merged"),
                    Which::NoMerged => rmsg::must_point_to_commit("no-merged"),
                    _ => rmsg::no_such_commit(name),
                },
                129,
            ));
        }
    }
    Ok(f)
}
