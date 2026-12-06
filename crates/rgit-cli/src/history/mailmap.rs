// SPDX-License-Identifier: MIT
//! `.mailmap` (Documentation/gitmailmap.adoc, config/mailmap.adoc): the
//! map lives in [`rgit_porcelain::pretty::mailmap`]; this module loads it
//! for the commands.

use rgit_object::ObjectKind;
use rgit_revwalk::revision::ObjectLookup;

use super::Repo;
pub use rgit_porcelain::pretty::mailmap::BlobLookup;

/// A loaded mailmap ([`rgit_porcelain::pretty::Mailmap`]) with the
/// loaders of the commands.
#[derive(Debug, Default, Clone)]
pub struct Mailmap(pub rgit_porcelain::pretty::Mailmap);

impl std::ops::Deref for Mailmap {
    type Target = rgit_porcelain::pretty::Mailmap;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Mailmap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Mailmap {
    /// Load the repository's mailmap: `.mailmap` in the work tree, then
    /// `mailmap.blob` (default `HEAD:.mailmap` in a bare repository), then
    /// `mailmap.file`; later entries win.
    pub fn load(repo: &Repo<'_>) -> Mailmap {
        Mailmap::load_lookup(repo.setup, repo.config, &|spec| {
            let Ok(id) = repo.resolver.resolve(spec) else {
                return BlobLookup::Unresolved;
            };
            match repo.objects.read(&id) {
                Ok(Some((ObjectKind::Blob, data))) => BlobLookup::Blob(data),
                Ok(Some(_)) => BlobLookup::NotBlob,
                _ => BlobLookup::Unresolved,
            }
        })
    }

    /// The mailmap of the repository of the current directory (for
    /// commands without a walk of their own).
    pub fn load_for(ctx: &crate::Context) -> Result<Mailmap, crate::Die> {
        let Some(setup) = crate::repo::setup_gently(ctx)? else {
            return Ok(Mailmap::default());
        };
        let config = crate::repo::load_config(ctx, &setup)?;
        Ok(Mailmap::load_lookup(&setup, &config, &|spec| {
            crate::revisions::read_blob(ctx, spec, "")
        }))
    }

    /// [`Mailmap::load`] for callers with their own object access:
    /// `read_blob` returns the blob a revision (`HEAD:.mailmap`) names.
    pub fn load_with(
        setup: &rgit_repo::Setup,
        config: &rgit_config::ConfigSet,
        read_blob: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> Mailmap {
        Mailmap::load_lookup(setup, config, &|spec| match read_blob(spec) {
            Some(data) => BlobLookup::Blob(data),
            None => BlobLookup::Unresolved,
        })
    }

    /// [`Mailmap::load_with`] that can tell a name of something other
    /// than a blob (reported as an error) from a missing one (ignored).
    pub fn load_lookup(
        setup: &rgit_repo::Setup,
        config: &rgit_config::ConfigSet,
        read_blob: &dyn Fn(&str) -> BlobLookup,
    ) -> Mailmap {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let mut diagnostics = Vec::new();
        let mm = rgit_porcelain::pretty::Mailmap::load(
            setup,
            config,
            home.as_deref(),
            read_blob,
            &mut diagnostics,
        );
        for d in diagnostics {
            eprintln!("{d}");
        }
        Mailmap(mm)
    }
}
