// SPDX-License-Identifier: MIT
//! `git prune` (Documentation/git-prune.adoc): delete loose objects that
//! nothing reaches, then run `prune-packed`, remove stale `tmp_*` files
//! and drop unreachable entries from `.git/shallow`.
//!
//! The work is `rgit_porcelain::maintenance::prune`; this file parses
//! the options and prints what is removed.

use std::io::Write;

use rgit_porcelain::maintenance::prune::{PruneOptions, Pruned, prune};

use crate::messages::housekeeping as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let dry_run = Cell::new(0);
    let verbose = Cell::new(0);
    let progress = Cell::new(false);
    let expire: RefCell<Option<String>> = RefCell::new(None);
    let exclude_promisor = Cell::new(false);
    let mut parser = Parser::new(
        msg::PRUNE_USAGE,
        vec![
            Opt::dry_run(&dry_run, msg::PRUNE_H_DRY_RUN),
            Opt::verbose(&verbose, msg::PRUNE_H_VERBOSE),
            Opt::flag(None, "progress", &progress, msg::PRUNE_H_PROGRESS),
            Opt::string(
                None,
                "expire",
                &expire,
                msg::PRUNE_ARGH_EXPIRE,
                msg::PRUNE_H_EXPIRE,
            ),
            Opt::flag(
                None,
                "exclude-promisor-objects",
                &exclude_promisor,
                msg::PRUNE_H_EXCLUDE_PROMISOR,
            ),
        ],
    );
    let args = parser.parse(argv)?.args;
    drop(parser);
    let dry_run = dry_run.get() != 0;
    let verbose = verbose.get() != 0;
    let expire = match expire.take() {
        None => u64::MAX,
        Some(v) => parse_expire(&v)?,
    };

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = repo::load_config(ctx, &setup)?;
    if setup.format.precious_objects {
        return Err(Die::Fatal(msg::PRUNE_PRECIOUS.into()));
    }
    let mut heads = Vec::new();
    if !args.is_empty() {
        let revs = crate::refs_support::Revs::new(ctx, &setup)?;
        for a in &args {
            match revs.resolve(a) {
                Some(id) => heads.push(id),
                None => return Err(Die::Fatal(msg::unrecognized_argument(a))),
            }
        }
    }
    let odb = repo::odb_with_config(&setup, &config)?;
    let objects = crate::odb_env::objects_dir(&setup.common_dir);
    let recent = || {
        // The hook fails only with fatal errors.
        crate::housekeeping::recent_objects_hook(&config, &odb).map_err(|e| match e {
            Die::Fatal(m) => rgit_porcelain::Error::fatal(m),
            _ => rgit_porcelain::Error::fatal(String::new()),
        })
    };
    let options = PruneOptions {
        expire,
        dry_run,
        heads: &heads,
        promisor: crate::promisor::has_remote(&config),
        recent: Some(&recent),
        cancel: None,
    };
    let mut out = rgit_fs::stdio::stdout().lock();
    let mut report = |p: Pruned<'_>| match p {
        Pruned::Object { id } => {
            if dry_run || verbose {
                let kind_name = odb
                    .loose()
                    .header(&id)
                    .ok()
                    .flatten()
                    .map_or("unknown", |h| h.kind.name());
                let _ = writeln!(out, "{} {kind_name}", id.to_hex());
            }
        }
        Pruned::Packed { path } => {
            let _ = writeln!(out, "rm -f {}", path.display());
        }
        Pruned::Stale { path } => {
            if dry_run || verbose {
                let _ = writeln!(out, "{}", msg::removing_stale(&path.display().to_string()));
            }
        }
    };
    prune(
        &crate::housekeeping::sources(&setup),
        &odb,
        &objects,
        &options,
        &mut report,
    )?;
    Ok(0)
}

fn parse_expire(v: &str) -> Result<u64, Die> {
    rgit_date::parse_expiry_date(v, &rgit_date::DateContext::from_env())
        .map_err(|_| Die::Fatal(msg::malformed_expiration(v)))
}
