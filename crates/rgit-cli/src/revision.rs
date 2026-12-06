// SPDX-License-Identifier: MIT
//! Object names (`gitrevisions(7)`), the subset the plumbing commands
//! resolve directly: [`rgit_porcelain::object_name`] with the command
//! line's hooks (diagnostics printed when git prints them, the full
//! revision parser, the sparse-index aware index read, `fatal:` for a
//! broken chain of replace refs).

use rgit_hash::ObjectId;

pub use rgit_porcelain::object_name::{Failure, Resolved, Resolver, ResolverHooks, SymlinkEnd};

use crate::repo_objects::Repo;

/// A resolver for `repo` with the hooks of the command line.
pub fn resolver(repo: &mut rgit_porcelain::Repo) -> Resolver<'_> {
    let mut r = Resolver::new(repo, rgit_date::DateContext::from_env());
    r.hooks = ResolverHooks {
        report: Some(report),
        replace_failed: Some(replace_failed),
        full_parser: Some(full_parser),
        read_index: Some(read_index),
    };
    r
}

fn report(d: &rgit_porcelain::Diagnostic) {
    eprintln!("{}{}", d.prefix(), d.text);
}

fn replace_failed(message: &str) {
    crate::convert::die_now(message)
}

fn full_parser(repo: &rgit_porcelain::Repo, name: &str) -> Result<ObjectId, Failure> {
    use rgit_revwalk::revision::{Error, Flags};
    let revs = crate::refs_support::Revs::with_config(&repo.setup, repo.config.clone());
    match revs.with_resolver(|r| r.resolve_with(name, Flags::default())) {
        Ok(id) => Ok(id),
        Err(Error::Fatal(m)) => Err(Failure::Fatal(m)),
        Err(_) => Err(Failure::Missing { diagnosis: None }),
    }
}

fn read_index(repo: &rgit_porcelain::Repo, path: &[u8]) -> Option<rgit_index::Index> {
    let index_file = crate::index_config::index_path(&repo.setup.git_dir);
    let index =
        crate::sparse_index::read_file(&index_file, repo.hash, &rgit_index::ReadOptions::default())
            .ok()?;
    crate::sparse_index::note_lookup(&index, path);
    Some(index)
}

/// The default abbreviation length: `core.abbrev`, else derived from the
/// number of objects (at least 7).
pub fn default_abbrev(repo: &Repo) -> usize {
    rgit_porcelain::default_abbrev(&repo.config, repo.hash, || repo.approximate_object_count())
}
