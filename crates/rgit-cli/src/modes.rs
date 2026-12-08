// SPDX-License-Identifier: MIT
//! rgit's own modes for the command line (`rgit.correctness`,
//! `rgit.performance`; docs/modes/): resolved once per process from the
//! first configuration a command hands in, or from the environment and the
//! configuration outside a repository. The command line owns the process,
//! so the resolved value lives here; the libraries get it passed in
//! (`rgit_porcelain::Repo::modes`, option structs).

use std::sync::OnceLock;

use rgit_config::{ConfigSet, ModeOverrides, Modes, SystemEnv};

static MODES: OnceLock<Modes> = OnceLock::new();

/// The modes of this process: resolved from `config` (the configuration
/// of the repository the command works in, with system, global and `-c`
/// settings) the first time; warnings about invalid values are printed
/// then.
pub fn get(config: &ConfigSet) -> Modes {
    *MODES.get_or_init(|| {
        let mut warnings = Vec::new();
        let m = Modes::resolve(
            config,
            &SystemEnv::default(),
            ModeOverrides::default(),
            &mut warnings,
        );
        for w in warnings {
            eprintln!("warning: {w}");
        }
        if !m.performance.fsync {
            rgit_fs::skip_flushes();
        }
        m
    })
}

/// The modes of this process where no configuration is at hand (outside
/// a repository, before one is found): the configuration outside a
/// repository (system, global, `-c`) and the environment.
pub fn outside(ctx: &crate::Context) -> Modes {
    if let Some(m) = MODES.get() {
        return *m;
    }
    get(&crate::repo::config_outside_repository(ctx))
}

/// Whether `rgit.correctness=strict` (or `RGIT_CORRECTNESS=strict`) is in
/// effect, from the configuration outside a repository.
pub fn strict_outside(ctx: &crate::Context) -> bool {
    outside(ctx).correctness.is_strict()
}
