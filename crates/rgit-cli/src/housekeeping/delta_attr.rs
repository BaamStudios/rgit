// SPDX-License-Identifier: MIT
//! The `delta` attribute of `git pack-objects` (gitattributes(5)): see
//! [`rgit_server::pack_gen::delta_attr`]. This reads where the attributes
//! of the repository come from.

use rgit_hash::HashKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::write::ListedObject;
use rgit_server::pack_gen::delta_attr::{self, DeltaAttributes};

use crate::{Context, Die};

/// The attribute files, work tree and index of the repository (the
/// index is read when it is needed).
pub fn inputs(
    ctx: &Context,
    setup: &rgit_repo::Setup,
    config: &rgit_config::ConfigSet,
    hash: HashKind,
) -> DeltaAttributes<'static> {
    let options = rgit_porcelain::worktree_content::attribute_options(
        config,
        Some(&setup.common_dir),
        &rgit_config::SystemEnv::default(),
    );
    let (ctx, setup_owned) = (ctx.clone(), setup.clone());
    DeltaAttributes::new(options, setup.work_tree.clone(), move || {
        crate::repository::Repo::from_setup(&ctx, setup_owned.clone())
            .ok()
            .and_then(|repo| repo.read_index().ok().map(|(i, _)| i))
            .unwrap_or_else(|| rgit_index::Index::new(hash))
    })
}

/// Mark the objects of `listed` that the `delta` attribute keeps out of
/// the delta search (the paths are searched in the trees of the commits).
///
/// # Errors
/// A repository that cannot be opened.
pub fn mark(
    ctx: &Context,
    setup: &rgit_repo::Setup,
    odb: &ObjectDatabase,
    hash: HashKind,
    listed: &mut [ListedObject],
) -> Result<(), Die> {
    if listed.is_empty() {
        return Ok(());
    }
    let attributes = inputs(ctx, setup, &crate::repo::config(ctx, setup), hash);
    delta_attr::mark(odb, hash, &attributes, listed);
    Ok(())
}
