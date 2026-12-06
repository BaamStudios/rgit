// SPDX-License-Identifier: MIT
//! Ref names shown next to commits: the decorations live in
//! [`rgit_porcelain::pretty::decorate`]; this module loads them for the
//! commands.

use rgit_config::ConfigSet;

use super::Repo;
use crate::Die;
pub use rgit_porcelain::pretty::decorate::{Colors, Decorations, Filter, Parts};

/// The colours of `color.decorate.<slot>`, with `commit` for the rest.
pub fn colors(config: &ConfigSet, commit: String) -> Result<Colors, Die> {
    Colors::load(commit, |name, default| {
        crate::color::slot(config, &format!("color.decorate.{name}"), default)
    })
}

/// Read the refs of `repo` through `filter` and the configuration.
pub fn load(repo: &Repo<'_>, filter: &Filter) -> Decorations {
    let replace_base = std::env::var("GIT_REPLACE_REF_BASE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "refs/replace/".to_owned());
    let mut diagnostics = Vec::new();
    let d = Decorations::load(
        repo.refs,
        repo.objects,
        repo.config,
        filter,
        (&replace_base, repo.objects.replacing()),
        &mut diagnostics,
    );
    for d in diagnostics {
        eprintln!("{d}");
    }
    d
}
