// SPDX-License-Identifier: MIT
//! `git gc` (Documentation/git-gc.adoc, Documentation/config/gc.adoc).
//!
//! Runs, as separate commands like git: `pack-refs --all --prune`
//! (`gc.packRefs`), `reflog expire --all` (unless both reflog expiries
//! are `never`),
//! `worktree prune --expire <gc.worktreePruneExpire>`, `rerere gc`,
//! `repack -d -l` with `-A --unpack-unreachable=<date>`
//! (`-a` for `--prune=now`), and `prune --expire <date>`. `gc.pid` keeps
//! two runs apart (`--force` overrides it).
//!
//! `--auto` does nothing unless `objects/17` suggests more than `gc.auto`
//! loose objects, or more than `gc.autoPackLimit` packs without `.keep`
//! exist; the `pre-auto-gc` hook can veto. With `gc.autoDetach` (or
//! `--detach`) the work continues in a background process whose error
//! output goes to `gc.log`; a recent `gc.log` stops later automatic runs.
//!
//! Unreachable objects go into a cruft pack (`repack --cruft
//! --cruft-expiration=<date>`, with `--max-cruft-size` /
//! `gc.maxCruftSize` and `--expire-to`) unless `--no-cruft` or
//! `gc.cruftPacks=false`, then they are kept loose (`repack -A`).
//! With `gc.writeCommitGraph` (default true) the commit-graph of all
//! reachable commits is written last, as one file.

use crate::argv::CommandArgs as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rgit_porcelain::maintenance::gc;
use rgit_repo::Setup;

use crate::housekeeping::secs;
use crate::messages::housekeeping as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};

/// Environment variable naming the `gc.log.lock` a background run writes
/// its error output to.
const LOG_LOCK_ENV: &str = "RGIT_GC_LOG_LOCK";

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    if std::env::var_os(LOG_LOCK_ENV).is_none() {
        return gc(ctx, argv);
    }
    // A background run: everything on standard error goes to the log,
    // which is kept as gc.log only if it is not empty.
    let result = match gc(ctx, argv) {
        Err(Die::Fatal(m)) => {
            eprintln!("fatal: {m}");
            Err(Die::Exit(rgit_messages::EXIT_FATAL))
        }
        other => other,
    };
    finish_background_log();
    result
}

fn gc(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let quiet = Cell::new(false);
    let prune: RefCell<Option<String>> = RefCell::new(None);
    let no_prune = Cell::new(false);
    let cruft: Cell<Option<bool>> = Cell::new(None);
    let max_cruft_size = Cell::new(u64::MAX);
    let expire_to: RefCell<Option<String>> = RefCell::new(None);
    let aggressive = Cell::new(false);
    let auto = Cell::new(false);
    let detach: Cell<Option<bool>> = Cell::new(None);
    let force = Cell::new(false);
    let keep_largest = Cell::new(false);
    let skip_foreground = Cell::new(false);
    let mut parser = Parser::new(
        msg::GC_USAGE,
        vec![
            Opt::flag('q', "quiet", &quiet, msg::GC_H_QUIET),
            Opt::callback(
                None,
                "prune",
                Some(msg::GC_ARGH_PRUNE),
                msg::GC_H_PRUNE,
                |v: Option<&str>, unset: bool| {
                    no_prune.set(unset);
                    *prune.borrow_mut() = if unset { None } else { v.map(str::to_string) };
                    Ok(())
                },
            )
            .optional(None),
            Opt::callback(None, "cruft", None, msg::GC_H_CRUFT, |_: Option<&str>, unset| {
                cruft.set(Some(!unset));
                Ok(())
            })
            .noarg(),
            Opt::unsigned(None, "max-cruft-size", &max_cruft_size, msg::GC_H_MAX_CRUFT),
            Opt::flag(None, "aggressive", &aggressive, msg::GC_H_AGGRESSIVE),
            Opt::flag(None, "auto", &auto, msg::GC_H_AUTO),
            Opt::callback(
                None,
                "detach",
                None,
                msg::GC_H_DETACH,
                |_: Option<&str>, unset: bool| {
                    detach.set(Some(!unset));
                    Ok(())
                },
            )
            .noarg(),
            Opt::flag(None, "force", &force, msg::GC_H_FORCE),
            Opt::flag(None, "keep-largest-pack", &keep_largest, msg::GC_H_KEEP_LARGEST),
            Opt::string(None, "expire-to", &expire_to, "dir", msg::GC_H_EXPIRE_TO),
            Opt::flag(
                None,
                "skip-foreground-tasks",
                &skip_foreground,
                msg::GC_H_SKIP_FOREGROUND,
            )
            .hidden(),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(parser.usage_error().into());
    }
    drop(parser);

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = repo::load_config(ctx, &setup)?;
    let date_ctx = rgit_date::DateContext::from_env();

    // The grace period for unreachable objects.
    let given = prune.take();
    if let Some(p) = given.as_deref().filter(|_| !no_prune.get()) {
        rgit_date::parse_expiry_date(p, &date_ctx)
            .map_err(|_| Die::Fatal(msg::malformed_expiration(p)))?;
    }
    let settings = gc::Settings::read(
        &config,
        setup.is_bare(),
        no_prune.get() || given.is_some(),
        &date_ctx,
    )
    .map_err(|e| crate::comment::bad_entry(e.entry, &e.message))?;
    let prune_expire: Option<String> = if no_prune.get() {
        None
    } else {
        given.or_else(|| settings.prune_expire.clone())
    };
    let worktree_expire = settings.worktree_prune_expire.clone();
    let log_expiry = settings.log_expiry.clone();
    let gc_auto = settings.auto;
    let auto_pack_limit = settings.auto_pack_limit;
    let objects = crate::odb_env::objects_dir(&setup.common_dir);
    let common = setup.absolute_common_dir();
    let quiet = quiet.get();
    let mut full_repack = true;

    if auto.get() {
        if gc_auto <= 0 {
            return Ok(0);
        }
        let packs_too_many = auto_pack_limit > 0 && gc::count_packs(&objects) > auto_pack_limit;
        if !packs_too_many && !gc::too_many_loose(&objects, gc_auto, setup.format.object_format) {
            return Ok(0);
        }
        full_repack = packs_too_many;
        let hooks = crate::hooks::for_repo(ctx, &setup, &config)?;
        let outcome = crate::hooks::run(&hooks, "pre-auto-gc", &Default::default())?;
        if outcome.code != 0 {
            return Ok(0);
        }
    }

    let detach = auto.get() && detach.get().unwrap_or(settings.auto_detach);
    let in_background = std::env::var_os(LOG_LOCK_ENV).is_some();
    if auto.get() && !quiet && !in_background {
        let mut err = crate::argv::stderr();
        let _ = writeln!(
            err,
            "{}",
            if detach {
                msg::GC_AUTO_BACKGROUND
            } else {
                msg::GC_AUTO_FOREGROUND
            }
        );
        let _ = writeln!(err, "{}", msg::GC_SEE_HELP);
    }
    if detach {
        // A recent gc.log from a failed background run stops automatic gc.
        let log = common.join("gc.log");
        if let Ok(meta) = std::fs::metadata(&log) {
            let mtime = secs(meta.modified());
            if log_expiry == "now" || mtime > expiry_secs(&log_expiry, &date_ctx) {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                let shown = shown_path(&setup, &log);
                eprintln!("warning: {}", msg::gc_last_run(&shown, &text));
                return Ok(0);
            }
            let _ = std::fs::remove_file(&log);
        }
    }

    let children = Children::new(ctx, &setup)?;
    let _pid_lock = match gc::PidLock::take(
        &common,
        force.get(),
        config.shared_repository(),
    ) {
        Ok(Ok(lock)) => lock,
        Ok(Err(_)) if auto.get() => return Ok(0),
        Ok(Err(running)) => {
            return Err(Die::Fatal(msg::gc_running(&running.host, running.pid)));
        }
        Err(e) => return Err(Die::Fatal(e.to_string())),
    };

    if !skip_foreground.get() {
        if settings.pack_refs {
            children.run(&["pack-refs", "--all", "--prune"])?;
        }
        if settings.reflog_expire {
            children.run_optional(&["reflog", "expire", "--all"])?;
        }
    }

    if detach {
        drop(_pid_lock);
        return children.daemonize(&common, quiet);
    }

    if worktree_expire != "never" {
        children.run(&["worktree", "prune", "--expire", &worktree_expire])?;
    }
    children.run(&["rerere", "gc"])?;

    // extensions.preciousObjects: nothing may be deleted, so neither
    // repack nor prune runs.
    if setup.format.precious_objects {
        return Ok(0);
    }
    let odb = if full_repack {
        Some(repo::odb_with_config(&setup, &config)?)
    } else {
        None
    };
    let expire_to = expire_to.borrow().clone();
    let plan = match &odb {
        Some(odb) => gc::repack_plan(
            &settings,
            &gc::PlanOptions {
                prune_expire: prune_expire.as_deref(),
                aggressive: aggressive.get(),
                quiet,
                full: true,
                cruft: cruft.get(),
                max_cruft_size: (max_cruft_size.get() != u64::MAX).then_some(max_cruft_size.get()),
                expire_to: expire_to.as_deref(),
                keep_largest_pack: keep_largest.get(),
            },
            odb,
        ),
        None => gc::RepackPlan {
            aggressive: aggressive
                .get()
                .then_some((settings.aggressive_depth, settings.aggressive_window)),
            quiet,
            full: None,
            keep_packs: Vec::new(),
            filter: None,
            filter_to: None,
        },
    };
    let repack = plan.args();
    let repack: Vec<&str> = repack.iter().map(String::as_str).collect();
    children.run(&repack)?;

    if let Some(e) = prune_expire.as_deref() {
        if e != "never" {
            children.run(&["prune", "--expire", e])?;
        }
    }

    if settings.write_commit_graph {
        crate::commit_graph::write_reachable(&setup, &config, None, !quiet && !in_background);
    }

    if auto.get() && gc::too_many_loose(&objects, gc_auto, setup.format.object_format) {
        eprintln!("warning: {}", msg::GC_TOO_MANY_LOOSE);
    }
    Ok(0)
}

fn expiry_secs(v: &str, ctx: &rgit_date::DateContext) -> u64 {
    rgit_date::parse_expiry_date(v, ctx).unwrap_or(0)
}

/// `path` relative to the current directory when below it (`.git/gc.log`).
fn shown_path(setup: &Setup, path: &Path) -> String {
    let shown = path.strip_prefix(&setup.cwd).unwrap_or(path);
    rgit_fs::path::to_slash(shown.to_path_buf()).display().to_string()
}

/// The sub-commands gc runs, as the same binary.
struct Children {
    exe: PathBuf,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    dir: PathBuf,
}

impl Children {
    fn new(ctx: &Context, setup: &Setup) -> Result<Children, Die> {
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::Fatal(e.to_string()))?;
        let mut env = ctx.child_env();
        env.retain(|(k, _)| k != "GIT_DIR");
        env.push(("GIT_DIR".into(), setup.absolute_git_dir().into_os_string()));
        if let Some(wt) = &setup.work_tree {
            env.retain(|(k, _)| k != "GIT_WORK_TREE");
            env.push(("GIT_WORK_TREE".into(), setup.cwd.join(wt).into_os_string()));
        }
        Ok(Children {
            exe,
            env,
            dir: setup.cwd.clone(),
        })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.raw_args(args).current_dir(&self.dir);
        cmd.env_remove(LOG_LOCK_ENV);
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Run a step; its failure ends gc.
    fn run(&self, args: &[&str]) -> Result<(), Die> {
        let status = rgit_trace::trace2::status(
            &mut self.command(args),
            Default::default(),
            &rgit_trace::trace2::git_argv(args),
        )
        .map_err(|e| Die::Fatal(e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(Die::Fatal(msg::failed_to_run(args[0])))
        }
    }

    /// Run a step that rgit may not implement yet: when it reports so, the
    /// step is skipped.
    fn run_optional(&self, args: &[&str]) -> Result<(), Die> {
        let out = rgit_trace::trace2::output(
            self.command(args).stdin(Stdio::null()),
            Default::default(),
            &rgit_trace::trace2::git_argv(args),
        )
        .map_err(|e| Die::Fatal(e.to_string()))?;
        let _ = rgit_fs::stdio::stdout().write_all(&out.stdout);
        if out.status.success() {
            let _ = std::io::stderr().write_all(&out.stderr);
            return Ok(());
        }
        if String::from_utf8_lossy(&out.stderr).contains("is not supported yet") {
            return Ok(());
        }
        let _ = std::io::stderr().write_all(&out.stderr);
        Err(Die::Fatal(msg::failed_to_run(args[0])))
    }

    /// Continue in a background process (`gc --auto --no-detach
    /// --skip-foreground-tasks`) whose error output goes to `gc.log`.
    fn daemonize(&self, common: &Path, quiet: bool) -> CmdResult {
        let lock = common.join("gc.log.lock");
        let log = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
        {
            Ok(f) => f,
            // Another background run is writing its log.
            Err(_) => return Ok(0),
        };
        let mut args = vec!["gc", "--auto", "--no-detach", "--skip-foreground-tasks"];
        if quiet {
            args.push("--quiet");
        }
        let spawned = self
            .command(&args)
            .env(LOG_LOCK_ENV, &lock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn();
        if spawned.is_err() {
            let _ = std::fs::remove_file(&lock);
        }
        Ok(0)
    }
}

/// At the end of a background run: its log becomes `gc.log` when
/// anything was written, and is removed otherwise.
fn finish_background_log() {
    let Some(lock) = std::env::var_os(LOG_LOCK_ENV).map(PathBuf::from) else {
        return;
    };
    let empty = std::fs::metadata(&lock).map_or(true, |m| m.len() == 0);
    if empty {
        let _ = std::fs::remove_file(&lock);
    } else if let Some(dir) = lock.parent() {
        let _ = std::fs::rename(&lock, dir.join("gc.log"));
    }
}
