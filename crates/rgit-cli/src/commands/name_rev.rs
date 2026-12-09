// SPDX-License-Identifier: MIT
//! `git name-rev` (Documentation/git-name-rev.adoc): names of commits
//! relative to references, for arguments, `--all` or text on stdin. Also
//! serves `git describe --contains`.

use std::io::{BufRead, Write};

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_porcelain::name_rev::{
    GenerationSource, Names, all_order, annotate_line, collect_tips, commit_date, cutoff, name_tips,
    shown,
};
pub use rgit_porcelain::name_rev::Options;
use rgit_refs::files::FilesStore;
use rgit_revwalk::name_rev::{Namer, RevName};
use rgit_revwalk::revision::{Flags, Resolver};
use rgit_revwalk::walk::CommitSource;

use crate::messages::name_rev as msg;
use crate::prelude::*;
use crate::refs_support::{self, Revs};
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let name_only = Cell::new(false);
    let tags = Cell::new(false);
    let refs = RefCell::new(Vec::new());
    let exclude = RefCell::new(Vec::new());
    let all = Cell::new(false);
    let stdin = Cell::new(false);
    let annotate = Cell::new(false);
    let undefined = Cell::new(true);
    let always = Cell::new(false);
    let peel_tag = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag(None, "name-only", &name_only, msg::HELP_NAME_ONLY),
            Opt::flag(None, "tags", &tags, msg::HELP_TAGS),
            Opt::string_list(None, "refs", &refs, "pattern", msg::HELP_REFS),
            Opt::string_list(None, "exclude", &exclude, "pattern", msg::HELP_EXCLUDE),
            Opt::group(""),
            Opt::flag(None, "all", &all, msg::HELP_ALL),
            Opt::flag(None, "stdin", &stdin, msg::HELP_STDIN).hidden(),
            Opt::flag(None, "annotate-stdin", &annotate, msg::HELP_ANNOTATE_STDIN),
            Opt::flag(None, "undefined", &undefined, msg::HELP_UNDEFINED),
            Opt::flag(None, "always", &always, msg::HELP_ALWAYS),
            Opt::flag(None, "peel-tag", &peel_tag, msg::HELP_PEEL_TAG).hidden(),
        ],
    );
    let args = parser.parse(argv)?.args;
    if stdin.get() {
        eprintln!("warning: {}", msg::STDIN_DEPRECATED);
        annotate.set(true);
    }
    let modes =
        usize::from(all.get()) + usize::from(!args.is_empty()) + usize::from(annotate.get());
    if modes > 1 {
        return Err(parser.error_with_usage(msg::LIST_OR_ALL).into());
    }
    drop(parser);
    let opts = Options {
        name_only: name_only.get(),
        tags: tags.get(),
        refs: refs.take(),
        exclude: exclude.take(),
        all: all.get(),
        annotate_stdin: annotate.get(),
        allow_undefined: undefined.get(),
        always: always.get(),
        peel_tag: peel_tag.get(),
    };
    name_revs(ctx, &opts, &args)
}

/// Commits read from the object database for the naming walk.
pub(crate) use rgit_porcelain::history::Commits as Source;

/// `fatal: bad object <id>` for an unreadable commit.
pub(crate) fn bad_object(id: ObjectId) -> Die {
    Die::Fatal(msg::bad_object(&id.to_hex()))
}

pub(crate) use rgit_porcelain::history::peel;

/// Run name-rev with `opts` on `args` (revision arguments).
pub fn name_revs(ctx: &Context, opts: &Options, args: &[String]) -> CmdResult {
    let setup = repo::setup(ctx, Mode::Required)?;
    let config = refs_support::load_config(ctx, &setup)?;
    let store = refs_support::ref_store(&setup, &config);
    let revs = Revs::new(ctx, &setup)?;
    // Commits read through a commit-graph file do not bring their trees
    // into git's object table, which changes the `--all` order.
    let info = crate::odb_env::objects_dir(&setup.common_dir).join("info");
    let graph = (info.join("commit-graph").exists() || info.join("commit-graphs").exists())
        && crate::commit_graph::enabled(&config);
    // With a usable commit-graph the walk stops at generation numbers
    // rather than commit dates, so a commit dated before its parent does
    // not cut a tag off.
    let generations = graph
        && crate::commit_graph::history_unchanged(
            &setup.common_dir,
            &setup.common_dir.join("shallow"),
        );
    revs.with_resolver(|r| {
        let loaded = generations
            .then(|| {
                let hash = r.repo().objects.hash_kind();
                crate::commit_graph::load(
                    &crate::odb_env::objects_dir(&setup.common_dir),
                    crate::commit_graph::load_options(&config, hash),
                )
            })
            .flatten();
        run_with(r, &store, opts, args, !graph, loaded.as_ref())
    })
}

fn run_with(
    r: &Resolver<'_>,
    store: &FilesStore,
    opts: &Options,
    args: &[String],
    with_trees: bool,
    graph: Option<&rgit_commitgraph::Graph>,
) -> CmdResult {
    let objects = r.repo().objects;
    // The arguments, resolved.
    let mut wanted: Vec<(String, ObjectId)> = Vec::new();
    let mut oldest: Option<i64> = None;
    for a in args {
        let flags = Flags {
            quiet: true,
            ..Flags::default()
        };
        let Ok(mut oid) = r.resolve_with(a, flags) else {
            eprintln!("{}", msg::could_not_get_sha1(a));
            continue;
        };
        if opts.peel_tag {
            if let Some(peeled) = peel(objects, &oid) {
                oid = peeled;
            }
        }
        if objects.kind(&oid).ok().flatten() == Some(ObjectKind::Commit) {
            let d = match graph {
                Some(g) => GenerationSource {
                    inner: Source { objects },
                    graph: g,
                }
                .generation(&oid),
                None => commit_date(objects, &oid),
            };
            oldest = Some(oldest.map_or(d, |o: i64| o.min(d)));
        }
        wanted.push((a.clone(), oid));
    }
    let mut graph = graph;
    // A wanted commit the graph lacks has no generation number: the whole
    // walk is cut off by commit dates then.
    if oldest == Some(i64::MAX) {
        graph = None;
        oldest = wanted
            .iter()
            .filter(|(_, id)| objects.kind(id).ok().flatten() == Some(ObjectKind::Commit))
            .map(|(_, id)| commit_date(objects, id))
            .min();
    }
    let cutoff = cutoff(oldest, graph.is_some(), opts.all || opts.annotate_stdin);

    let names = collect_tips(objects, store, opts).map_err(Die::Fatal)?;
    match graph {
        Some(graph) => {
            let mut source = GenerationSource {
                inner: Source { objects },
                graph,
            };
            name_and_print(r, opts, &wanted, &names, Namer::new(&mut source, cutoff), with_trees)
        }
        None => {
            let mut source = Source { objects };
            name_and_print(r, opts, &wanted, &names, Namer::new(&mut source, cutoff), with_trees)
        }
    }
}

/// Name the tips in `names` and print the names asked for.
fn name_and_print<S: CommitSource<Error = ObjectId>>(
    r: &Resolver<'_>,
    opts: &Options,
    wanted: &[(String, ObjectId)],
    names: &Names,
    mut namer: Namer<'_, S>,
    with_trees: bool,
) -> CmdResult {
    let objects = r.repo().objects;
    name_tips(objects, names, &mut namer).map_err(bad_object)?;
    let lookup = |id: &ObjectId| -> Option<RevName> {
        namer
            .get(id)
            .cloned()
            .or_else(|| names.objects.get(id).cloned())
    };

    let mut out = rgit_fs::stdio::stdout().lock();
    if opts.annotate_stdin {
        let hexlen = objects.hash_kind().hex_len();
        let stdin = std::io::stdin();
        let mut line = Vec::new();
        let mut input = stdin.lock();
        loop {
            line.clear();
            match input.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let annotated = annotate_line(&line, hexlen, objects, |id| {
                lookup(id).map(|n| shown(opts, &n))
            }, opts.name_only);
            let _ = out.write_all(&annotated);
            let _ = out.flush();
        }
        return Ok(0);
    }
    if opts.all {
        let order = all_order(&names.loaded, &namer.order, objects, with_trees);
        for id in order {
            let name = lookup(&id);
            let mut line = String::new();
            if !opts.name_only {
                line.push_str(&id.to_hex());
                line.push(' ');
            }
            let _ = out.write_all(line.as_bytes());
            print_name(&mut out, r, opts, &id, name)?;
        }
        let _ = out.flush();
        return Ok(0);
    }
    for (arg, id) in wanted {
        if !opts.name_only {
            let _ = write!(out, "{arg} ");
        }
        print_name(&mut out, r, opts, id, lookup(id))?;
    }
    let _ = out.flush();
    Ok(0)
}

/// Print the name of `id` (or the fallback) and a newline.
fn print_name(
    out: &mut impl Write,
    r: &Resolver<'_>,
    opts: &Options,
    id: &ObjectId,
    name: Option<RevName>,
) -> Result<(), Die> {
    let text = match name {
        Some(n) => shown(opts, &n),
        None if opts.allow_undefined => msg::UNDEFINED.to_owned(),
        None if opts.always => r
            .unique_abbrev(id, r.default_abbrev())
            .unwrap_or_else(|_| id.to_hex()),
        None => {
            let _ = out.flush();
            return Err(Die::Fatal(msg::cannot_describe(&id.to_hex())));
        }
    };
    let _ = out.write_all(&rgit_bstr::to_bytes(&text));
    let _ = out.write_all(b"\n");
    Ok(())
}

