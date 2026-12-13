// SPDX-License-Identifier: MIT
//! `git pack-refs` (Documentation/git-pack-refs.adoc): the options; the
//! work is `rgit_porcelain::maintenance::pack_refs`.

use rgit_porcelain::maintenance::pack_refs::{PackRefsError, PackRefsOptions, pack_refs};

use crate::messages::pack_refs as msg;
use crate::prelude::*;
use crate::refs_support::{self, Objects};
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    run_with_usage(ctx, argv, msg::USAGE)
}

/// `pack-refs` with another usage text (`git refs optimize`).
pub fn run_with_usage(ctx: &mut Context, argv: &[String], usage: &[&str]) -> CmdResult {
    let all = Cell::new(false);
    let prune = Cell::new(true);
    let auto = Cell::new(false);
    let includes: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let excludes: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let mut parser = Parser::new(
        usage,
        vec![
            Opt::flag(None, "all", &all, msg::HELP_ALL),
            Opt::flag(None, "prune", &prune, msg::HELP_PRUNE),
            Opt::flag(None, "auto", &auto, msg::HELP_AUTO),
            Opt::string_list(None, "include", &includes, "pattern", msg::HELP_INCLUDE),
            Opt::string_list(None, "exclude", &excludes, "pattern", msg::HELP_EXCLUDE),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(parser.usage_error().into());
    }
    let setup = repo::setup(ctx, Mode::Required)?;
    let config = refs_support::load_config(ctx, &setup)?;
    let store = refs_support::ref_store(&setup, &config);
    let objects = Objects::open(&setup);
    let includes = includes.borrow();
    let excludes = excludes.borrow();
    let options = PackRefsOptions {
        all: all.get(),
        prune: prune.get(),
        auto: auto.get(),
        includes: &includes,
        excludes: &excludes,
    };
    // A tag whose target is not of the type it claims gets no peeled
    // value.
    let peel = |id: &rgit_hash::ObjectId| objects.peel_tag(id);
    match pack_refs(&store, &setup.absolute_common_dir(), &options, &peel) {
        Ok(()) => Ok(0),
        Err(PackRefsError::Compact(e)) => {
            eprintln!("error: {}", msg::unable_to_compact(&e));
            Err(Die::Exit(255))
        }
        Err(PackRefsError::Pack { message, notes }) => Err(Die::Noted {
            notes,
            inner: Box::new(Die::Fatal(message)),
        }),
    }
}
