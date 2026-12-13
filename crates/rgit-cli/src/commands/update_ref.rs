// SPDX-License-Identifier: MIT
//! `git update-ref` (Documentation/git-update-ref.adoc): update, create,
//! delete and verify references from the command line or from `--stdin`
//! (the session is [`rgit_porcelain::update_ref`]).

use std::io::Write;

use rgit_hash::ObjectId;
use rgit_refs::files::FilesStore;
use rgit_refs::{RefUpdate, Transaction};

use crate::messages::update_ref as msg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let message: RefCell<Option<String>> = RefCell::new(None);
    let delete = Cell::new(false);
    let no_deref = Cell::new(false);
    let nul = Cell::new(false);
    let stdin = Cell::new(false);
    let create_reflog = Cell::new(false);
    let batch = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::string('m', None, &message, "reason", msg::HELP_MESSAGE),
            Opt::flag('d', None, &delete, msg::HELP_DELETE).noneg(),
            Opt::callback(None, "no-deref", None, msg::HELP_NO_DEREF, |_, _| {
                no_deref.set(true);
                Ok(())
            })
            .noarg()
            .noneg(),
            Opt::callback(None, "deref", None, msg::HELP_DEREF, |_, _| {
                no_deref.set(false);
                Ok(())
            })
            .noarg()
            .noneg(),
            Opt::flag('z', None, &nul, msg::HELP_Z).noneg(),
            Opt::flag(None, "stdin", &stdin, msg::HELP_STDIN),
            Opt::flag(None, "create-reflog", &create_reflog, msg::HELP_CREATE_REFLOG),
            Opt::flag('0', "batch-updates", &batch, msg::HELP_BATCH),
        ],
    );
    let args = parser.parse(argv)?.args;
    let message = message.borrow().clone();
    if message.as_deref() == Some("") {
        return Err(Die::Fatal(msg::EMPTY_MESSAGE.to_owned()));
    }
    let message = message.unwrap_or_default();

    if stdin.get() {
        if delete.get() || !args.is_empty() {
            return Err(parser.usage_error().into());
        }
    } else if nul.get() || batch.get() {
        return Err(parser.usage_error().into());
    } else if delete.get() {
        if args.is_empty() || args.len() > 2 {
            return Err(parser.usage_error().into());
        }
    } else if args.len() < 2 || args.len() > 3 {
        return Err(parser.usage_error().into());
    }

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = refs_support::load_config(ctx, &setup)?;
    let store = refs_support::ref_store(&setup, &config);
    let objects = Objects::open(&setup);
    let revs = refs_support::Revs::new(ctx, &setup)?;
    let mut hooks = UpdateHooks::new(&setup, &config, &objects)
        .with_transaction_hook(crate::hooks::for_repo(ctx, &setup, &config)?);

    let mut opts = rgit_porcelain::update_ref::Options::new(message);
    opts.create_reflog = create_reflog.get();
    if stdin.get() {
        opts.z = nul.get();
        opts.no_deref = no_deref.get();
        opts.batch = batch.get();
        opts.symlinks = matches!(config.bool("core.prefersymlinkrefs"), Ok(Some(true)));
        let input = std::io::stdin();
        let resolve = |s: &str| revs.resolve(s);
        rgit_porcelain::update_ref::run(
            &store,
            &resolve,
            setup.format.object_format,
            &opts,
            input.lock(),
            &mut hooks.0,
            &mut StdReport,
        )
        .map_err(crate::repo_objects::die)?;
        return Ok(0);
    }

    let name = &args[0];
    let hash = setup.format.object_format;
    if delete.get() {
        // Outside `refs/` only root references can be deleted: a file such
        // as `$GIT_DIR/config` is refused.
        if !name.starts_with("refs/") && !rgit_refs::name::is_root_ref_syntax(name) {
            return Err(Die::Error(
                rgit_refs::messages::bad_name(name),
                1,
            ));
        }
        let old = match args.get(1) {
            None => None,
            Some(s) if s.is_empty() => None,
            Some(s) => Some(
                revs.resolve(s)
                    .ok_or_else(|| Die::Fatal(msg::not_valid_old_sha1(s)))?,
            ),
        };
        let update = RefUpdate::delete(name.as_str(), hash, old)
            .no_deref(no_deref.get())
            .message(opts.message.as_str());
        let mut tx = Transaction::new(&store);
        return tx
            .push(update)
            .and_then(|()| tx.commit(&mut hooks))
            .map(|()| 0)
            .map_err(|e| Die::Error(e.to_string(), 1).noted_by(&e));
    }
    let new = revs.resolve(&args[1])
        .ok_or_else(|| Die::Fatal(msg::not_valid_sha1(&args[1])))?;
    let old = match args.get(2) {
        None => None,
        Some(s) if s.is_empty() => Some(ObjectId::null(hash)),
        Some(s) => Some(
            revs.resolve(s)
                .ok_or_else(|| Die::Fatal(msg::not_valid_old_sha1(s)))?,
        ),
    };
    let update = RefUpdate::update(name.as_str(), new, old)
        .no_deref(no_deref.get())
        .message(opts.message.as_str())
        .create_reflog(opts.create_reflog);
    let mut tx = Transaction::new(&store);
    tx.push(update)
        .and_then(|()| tx.commit(&mut hooks))
        .map(|()| 0)
        .map_err(|e| Die::Fatal(msg::update_ref_failed(name, &e.to_string())).noted_by(&e))
}

/// The session's report on standard output and standard error.
struct StdReport;

impl rgit_porcelain::update_ref::Report for StdReport {
    fn output(&mut self, line: &str) {
        let mut out = rgit_fs::stdio::stdout();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn diagnostic(&mut self, d: rgit_porcelain::Diagnostic) {
        eprintln!("{d}");
    }

    fn symlink_refs(&mut self) {
        eprint!("{}", msg::PREFER_SYMLINK_REFS_WARNING);
    }
}

/// `core.preferSymlinkRefs`: warns like git and replaces the symbolic
/// references just written (`name`, `target`) by symbolic links.
pub(crate) fn symrefs_as_symlinks(store: &FilesStore, symrefs: Vec<(String, String)>) {
    eprint!("{}", msg::PREFER_SYMLINK_REFS_WARNING);
    rgit_porcelain::update_ref::symrefs_as_symlinks(store, symrefs);
}
