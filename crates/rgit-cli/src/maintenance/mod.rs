// SPDX-License-Identifier: MIT
//! Repository maintenance (Documentation/git-maintenance.adoc,
//! Documentation/config/maintenance.adoc): the tasks of
//! `git maintenance run` ([`tasks`]), the background schedulers
//! ([`schedule`]) and the automatic maintenance after the commands that
//! write to the repository.
//!
//! git v2.56.1 runs `git maintenance run --auto` after `commit`, a `merge`
//! that made a commit or fast-forwarded, `fetch`, `am` once the series is
//! done, and `rebase` when the branch is already up to date or on
//! `--abort`. It is disabled by `maintenance.auto=false`, without that
//! setting by `gc.auto` of 0 or less, and by `fetch --no-auto-maintenance`.
//! The child gets `--detach` unless `maintenance.autoDetach` (else
//! `gc.autoDetach`, else `GIT_TEST_MAINT_AUTO_DETACH`) is false.

use crate::argv::CommandArgs as _;
pub mod schedule;
pub mod tasks;

use rgit_config::ConfigSet;

use crate::prelude::*;
use crate::repository::Repo;

/// Runs the automatic maintenance of the current repository. Problems are
/// reported like a failing `git maintenance` child; they never change the
/// outcome of the calling command.
pub fn run_auto(ctx: &Context) {
    run_auto_quiet(ctx, false);
}

/// [`run_auto`] for a command run with `--quiet`, which git passes on as
/// `maintenance run --auto --quiet`.
pub fn run_auto_quiet(ctx: &Context, quiet: bool) {
    run_auto_with(ctx, quiet, false);
}

/// [`run_auto_quiet`] after `fetch --refetch`: the new pack holds every
/// object again, so the child is told to consolidate the packs
/// (`gc.autoPackLimit=1` and `maintenance.incremental-repack.auto=-1`,
/// each unless configured to 0, which switches the check off).
pub fn run_auto_after_refetch(ctx: &Context, quiet: bool) {
    run_auto_with(ctx, quiet, true);
}

fn run_auto_with(ctx: &Context, quiet: bool, refetch: bool) {
    let Ok(Some(repo)) = Repo::open_gently(ctx) else {
        return;
    };
    run_auto_configured(ctx, &repo.config, quiet, refetch);
}

/// [`run_auto_quiet`] (`refetch`: [`run_auto_after_refetch`]) for a
/// caller that already holds the repository's current configuration.
pub fn run_auto_configured(ctx: &Context, config: &ConfigSet, quiet: bool, refetch: bool) {
    if !auto_enabled(config) {
        return;
    }
    let detach = auto_detach(config);
    let mut overrides: Vec<(&str, &str)> = Vec::new();
    if refetch {
        let off = |name: &str| config.int(name).ok().flatten() == Some(0);
        if !off("gc.autopacklimit") {
            overrides.push(("gc.autoPackLimit", "1"));
        }
        if !off("maintenance.incremental-repack.auto") {
            overrides.push(("maintenance.incremental-repack.auto", "-1"));
        }
    }
    let Ok(exe) = rgit_fs::spawn::self_exe() else {
        return;
    };
    let args = [
        "maintenance",
        "run",
        "--auto",
        if quiet { "--quiet" } else { "--no-quiet" },
        if detach { "--detach" } else { "--no-detach" },
    ];
    let mut cmd = std::process::Command::new(exe);
    cmd.raw_args(args).stdin(std::process::Stdio::null());
    for (k, v) in ctx.child_env() {
        cmd.env(k, v);
    }
    if !overrides.is_empty() {
        let mut params: Vec<String> = ctx
            .config_parameters_env()
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        for (k, v) in &overrides {
            params.push(format!(
                "{}={}",
                crate::context::sq_quote(k),
                crate::context::sq_quote(v)
            ));
        }
        cmd.env("GIT_CONFIG_PARAMETERS", params.join(" "));
    }
    let _ = rgit_trace::trace2::status(
        &mut cmd,
        Default::default(),
        &rgit_trace::trace2::git_argv(&args),
    );
}

/// `maintenance.auto`, else a `gc.auto` above 0.
fn auto_enabled(config: &ConfigSet) -> bool {
    rgit_porcelain::maintenance::auto_enabled(config)
}

/// Whether the automatic maintenance continues in the background.
fn auto_detach(config: &ConfigSet) -> bool {
    if let Some(v) = config.bool("maintenance.autodetach").ok().flatten() {
        return v;
    }
    if let Some(v) = config.bool("gc.autodetach").ok().flatten() {
        return v;
    }
    std::env::var("GIT_TEST_MAINT_AUTO_DETACH")
        .ok()
        .and_then(|v| rgit_config::value::parse_bool(Some(v.as_bytes())))
        .unwrap_or(true)
}
