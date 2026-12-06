// SPDX-License-Identifier: MIT
//! The textconv cache of the command line: the cache of
//! `rgit_porcelain::diff::textconv_cache`, its ref read and moved here.

use rgit_hash::ObjectId;
use rgit_porcelain::diff::textconv_cache as porcelain;
use rgit_refs::{RefStore, RefUpdate, Transaction};

use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repository::Repo;

/// The cache of one driver.
pub struct Cache {
    ref_name: String,
    inner: porcelain::Cache,
}

impl Cache {
    /// Reads the cache of `driver` that is valid for `command`.
    pub fn open(repo: &Repo, driver: &str, command: &str) -> Cache {
        let ref_name = porcelain::ref_name(driver);
        let store = refs_support::ref_store(&repo.setup, &repo.config);
        let tip = store.resolve_oid(&ref_name).ok().flatten();
        Cache {
            inner: porcelain::Cache::open(repo.odb(), tip, command),
            ref_name,
        }
    }

    /// The cached text of blob `oid`.
    pub fn get(&self, repo: &Repo, oid: &ObjectId) -> Option<Vec<u8>> {
        self.inner.get(repo.odb(), oid)
    }

    /// Remembers the text `conv` of blob `oid` and writes the cache
    /// back right away, as git does for every new entry. Failures are
    /// silent (the cache is an optimisation only).
    pub fn put(&mut self, repo: &Repo, oid: &ObjectId, conv: &[u8]) {
        if self.inner.insert(repo.odb(), oid, conv) {
            let _ = self.write(repo);
        }
    }

    fn write(&self, repo: &Repo) -> Option<()> {
        let committer = ident(repo, rgit_ident::ident::Role::Committer)?;
        let author = ident(repo, rgit_ident::ident::Role::Author)?;
        let commit = self
            .inner
            .commit(repo.odb(), repo.hash, &author, &committer)?;
        let objects = Objects::open(&repo.setup);
        let store = refs_support::ref_store(&repo.setup, &repo.config);
        let mut hooks = UpdateHooks::new(&repo.setup, &repo.config, &objects);
        let update = RefUpdate::update(self.ref_name.as_str(), commit, None)
            .message(porcelain::REFLOG_MESSAGE);
        let mut tx = Transaction::new(&store);
        tx.push(update).and_then(|()| tx.commit(&mut hooks)).ok()
    }
}

/// The identity for the cache commit, without complaints.
fn ident(repo: &Repo, role: rgit_ident::ident::Role) -> Option<rgit_object::Signature> {
    porcelain::identity(&repo.config, &rgit_config::SystemEnv::default(), role)
}
