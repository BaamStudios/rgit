// SPDX-License-Identifier: MIT
//! `git count-objects` (Documentation/git-count-objects.adoc): count loose
//! objects and their disk usage; with `-v` also packs, objects that are
//! both loose and packed, garbage files and alternates.
//!
//! The counting is `rgit_porcelain::maintenance::count`; this file parses
//! the options and prints the result.

use rgit_porcelain::maintenance::count_objects;

use crate::messages::verify_pack as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};
use crate::repo_objects::Repo;

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let verbose = Cell::new(false);
    let human = Cell::new(false);
    let mut parser = Parser::new(
        msg::COUNT_OBJECTS_USAGE,
        vec![
            Opt::flag('v', "verbose", &verbose, msg::HELP_BE_VERBOSE),
            Opt::flag('H', "human-readable", &human, msg::HELP_HUMAN),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(parser.usage_error().into());
    }
    drop(parser);
    let setup = repo::setup(ctx, Mode::Required)?;
    let repo = Repo::open(ctx, setup)?;
    let objects = crate::repo_objects::objects_dir(&repo.setup);
    let hash = repo.hash;
    let sink = if verbose.get() {
        crate::callbacks::stderr_sink()
    } else {
        rgit_progress::callback::Sink::discard()
    };
    let counts = count_objects(&objects, hash, verbose.get(), &sink);
    let size = |n: u64| {
        if human.get() {
            rgit_pack::index_pack::messages::humanise_bytes(n)
        } else {
            (n / 1024).to_string()
        }
    };
    let mut out = String::new();
    if verbose.get() {
        out.push_str(&format!("count: {}\n", counts.count));
        out.push_str(&format!("size: {}\n", size(counts.size)));
        out.push_str(&format!("in-pack: {}\n", counts.in_pack));
        out.push_str(&format!("packs: {}\n", counts.packs));
        out.push_str(&format!("size-pack: {}\n", size(counts.size_pack)));
        out.push_str(&format!("prune-packable: {}\n", counts.prune_packable));
        out.push_str(&format!("garbage: {}\n", counts.garbage));
        out.push_str(&format!("size-garbage: {}\n", size(counts.size_garbage)));
        for alt in repo.alternate_dirs() {
            let abs = rgit_fs::path::canonicalize(&alt).unwrap_or(alt);
            let mut q = Vec::new();
            crate::quote::write_quoted(&mut q, abs.as_os_str().as_encoded_bytes(), true);
            out.push_str(&format!("alternate: {}\n", String::from_utf8_lossy(&q)));
        }
    } else {
        out.push_str(&msg::count_summary(counts.count, &size(counts.size), human.get()));
        out.push('\n');
    }
    print!("{out}");
    Ok(0)
}
