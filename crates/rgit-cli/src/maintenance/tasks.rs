// SPDX-License-Identifier: MIT
//! The tasks of `git maintenance run` (Documentation/git-maintenance.adoc,
//! "TASKS"; Documentation/config/maintenance.adoc).
//!
//! Which tasks run comes from `--task`, else from `maintenance.<task>.enabled`
//! and `maintenance.<task>.schedule` falling back to `maintenance.strategy`.
//! Without `--schedule`, an unset strategy means `geometric`; with it, an
//! unset strategy runs nothing. As observed with the reference git
//! (which rejects `none` like any unknown strategy):
//!
//! | strategy | without `--schedule` | scheduled |
//! |---|---|---|
//! | `gc` | `gc` | `gc` daily |
//! | `geometric` | `pack-refs`, `reflog-expire`, `geometric-repack`, `commit-graph`, `worktree-prune`, `rerere-gc` | `commit-graph` hourly; `pack-refs`, `geometric-repack` daily; `reflog-expire`, `worktree-prune`, `rerere-gc` weekly |
//! | `incremental` | `gc` | `prefetch`, `commit-graph` hourly; `loose-objects`, `incremental-repack` daily; `pack-refs` weekly |
//!
//! A run first does the foreground part of the selected tasks (`gc`,
//! `pack-refs`, `reflog-expire`; trace2 region category
//! `maintenance foreground`), then the rest (category `maintenance`), each
//! as child processes of the same binary. With `--auto` only the tasks whose
//! condition holds run, after the `pre-auto-gc` hook agreed.
//!
//! Until rgit has `commit-graph` (#22), `multi-pack-index` (#21; with it
//! `repack --geometric --write-midx`) and `rerere` (#156), a step that
//! needs one of them counts as done when the child reports it is missing,
//! and automatic runs leave those tasks out.

use crate::argv::CommandArgs as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use bstr::ByteSlice;
use rgit_config::ConfigSet;
use rgit_hash::ObjectId;
use rgit_repo::Setup;

use crate::housekeeping::store;
use crate::messages::maintenance as msg;
use crate::prelude::*;
use crate::repository::Repo;
use rgit_porcelain::maintenance::auto;
pub use rgit_porcelain::maintenance::auto::{
    Schedule, Task, multi_pack_index_enabled, select as select_tasks, split_factor,
};

fn config_bool(config: &ConfigSet, key: &str) -> Result<Option<bool>, Die> {
    config.bool(key).map_err(|e| Die::from_error(&e))
}

fn config_int(config: &ConfigSet, key: &str) -> Result<Option<i64>, Die> {
    config.int(key).map_err(|e| Die::from_error(&e))
}

fn config_string(config: &ConfigSet, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(|e| e.value.as_ref())
        .map(|v| v.to_str_lossy().into_owned())
}

/// The tasks a run considers
/// ([`rgit_porcelain::maintenance::auto::select`]).
pub fn select(
    config: &ConfigSet,
    explicit: &[Task],
    schedule: Option<Schedule>,
) -> Result<Vec<Task>, Die> {
    select_tasks(config, explicit, schedule).map_err(Die::Fatal)
}

/// Options of one run.
pub struct RunOptions {
    pub auto: bool,
    pub quiet: bool,
    pub detach: bool,
}

/// Runs the child processes of the tasks.
struct Children {
    exe: PathBuf,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    dir: PathBuf,
}

impl Children {
    fn new(ctx: &Context, setup: &Setup) -> Result<Children, Die> {
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::from_error(&e))?;
        let mut env = ctx.child_env();
        env.retain(|(k, _)| k != "GIT_DIR" && k != "GIT_WORK_TREE");
        env.push(("GIT_DIR".into(), setup.absolute_git_dir().into_os_string()));
        if let Some(wt) = &setup.work_tree {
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
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Runs `git <args>`; whether it succeeded.
    fn run(&self, args: &[&str]) -> bool {
        self.run_with(args, self.command(args).stdin(Stdio::null()))
    }

    fn run_with(&self, args: &[&str], cmd: &mut Command) -> bool {
        rgit_trace::trace2::status(cmd, Default::default(), &rgit_trace::trace2::git_argv(args))
            .is_ok_and(|s| s.success())
    }

    /// Runs a step rgit may not have yet (`commit-graph`,
    /// `multi-pack-index`, `rerere`, `repack --geometric`): when the child
    /// reports that, the step counts as done.
    fn run_optional(&self, args: &[&str]) -> bool {
        use std::io::Write;
        let out = rgit_trace::trace2::output(
            self.command(args).stdin(Stdio::null()),
            Default::default(),
            &rgit_trace::trace2::git_argv(args),
        );
        let Ok(out) = out else {
            return false;
        };
        let _ = rgit_fs::stdio::stdout().write_all(&out.stdout);
        if out.status.success() {
            let _ = std::io::stderr().write_all(&out.stderr);
            return true;
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("is not a git command") || err.contains("is not supported by rgit yet") {
            return true;
        }
        let _ = std::io::stderr().write_all(&out.stderr);
        false
    }
}

/// Whether rgit has what `task` needs. Automatic runs leave the other
/// tasks out.
fn available(task: Task) -> bool {
    let has = |name: &str| crate::commands::find(name).is_some();
    match task {
        Task::CommitGraph => has("commit-graph"),
        Task::IncrementalRepack | Task::GeometricRepack => has("multi-pack-index"),
        Task::RerereGc => has("rerere"),
        _ => true,
    }
}

/// `git maintenance run`: returns the exit code.
pub fn run(
    ctx: &Context,
    repo: &Repo,
    explicit: &[Task],
    schedule: Option<Schedule>,
    opts: &RunOptions,
) -> Result<i32, Die> {
    let config = &repo.config;
    let tasks = select(config, explicit, schedule)?;
    let objects = crate::repo_objects::objects_dir(&repo.setup);
    let pid_file = config_bool(config, "core.lockfilepid")?.unwrap_or(false);
    let lock = match rgit_fs::LockFile::acquire(
        rgit_fs::path::join(&objects, "maintenance"),
        &repo.index_lock_options().pid_file(pid_file),
    ) {
        Ok(l) => l,
        Err(e) => {
            // A lock whose permission bits could not be fixed is said so.
            crate::argv::noted(&e, String::new());
            if !opts.auto && !opts.quiet {
                let shown = rgit_fs::path::join(&objects, "maintenance");
                let shown = shown.strip_prefix(&repo.setup.cwd).unwrap_or(&shown);
                eprintln!(
                    "warning: {}",
                    msg::lock_skipping(&shown.display().to_string())
                );
            }
            return Ok(0);
        }
    };
    // With --auto each task's condition is checked when its turn comes:
    // those of the foreground parts first, those of the rest only after
    // detaching (as git does, so the caller does not wait for them). The
    // `pre-auto-gc` hook runs once, before the first task that is needed,
    // and its answer holds for the whole run.
    let mut hook_ok: Option<bool> = None;
    let mut decided: Vec<(Task, bool)> = Vec::new();
    let mut needed = |t: Task| -> Result<bool, Die> {
        if !opts.auto {
            return Ok(true);
        }
        if let Some(&(_, d)) = decided.iter().find(|(task, _)| *task == t) {
            return Ok(d);
        }
        let mut d = available(t) && auto_condition(repo, t)?;
        if d {
            if hook_ok.is_none() {
                let hooks = crate::hooks::for_repo(ctx, &repo.setup, config)?;
                let outcome = crate::hooks::run(&hooks, "pre-auto-gc", &Default::default())?;
                hook_ok = Some(outcome.code == 0);
            }
            d = hook_ok == Some(true);
        }
        decided.push((t, d));
        Ok(d)
    };
    let children = Children::new(ctx, &repo.setup)?;
    let mut code = 0;
    for &t in tasks.iter().filter(|t| t.has_foreground()) {
        if !needed(t)? {
            continue;
        }
        rgit_trace::trace2::region_enter("maintenance foreground", t.name(), None, true);
        let ok = foreground(repo, &children, t, opts);
        rgit_trace::trace2::region_leave();
        if !ok {
            eprintln!("error: {}", msg::task_failed(t.name()));
            code = 1;
        }
    }
    // git detaches whenever asked to, even with nothing left to do.
    if opts.detach {
        rgit_trace::trace2::region_enter("maintenance", "detach", None, true);
        rgit_trace::trace2::region_leave();
        daemonize();
    }
    for t in tasks.into_iter().filter(|t| t.has_background()) {
        if !needed(t)? {
            continue;
        }
        rgit_trace::trace2::region_enter("maintenance", t.name(), None, true);
        let ok = background_task(repo, &children, t, opts);
        rgit_trace::trace2::region_leave();
        if !ok {
            eprintln!("error: {}", msg::task_failed(t.name()));
            code = 1;
        }
    }
    drop(lock);
    Ok(code)
}

/// `git maintenance is-needed`: whether any of the tasks would run.
pub fn is_needed(repo: &Repo, explicit: &[Task], auto: bool) -> Result<bool, Die> {
    let tasks = select(&repo.config, explicit, None)?;
    if !auto {
        return Ok(!tasks.is_empty());
    }
    for t in tasks {
        if auto_condition(repo, t)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Continue in a background process: the parent returns success at once
/// and leaves the maintenance lock to the child, which removes it.
#[cfg(unix)]
fn daemonize() {
    use std::io::Write;
    let _ = rgit_fs::stdio::stdout().flush();
    let _ = std::io::stderr().flush();
    // SAFETY: rgit is single-threaded here; the child only continues
    // running ordinary Rust code of this thread.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return; // run in the foreground
    }
    if pid > 0 {
        // The parent: leave without running exit handlers, which would
        // remove the lock the child keeps holding.
        // SAFETY: plain process exit.
        unsafe { libc::_exit(0) };
    }
    // SAFETY: setsid/open/dup2 on the child's own descriptors.
    unsafe {
        libc::setsid();
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::dup2(null, 1);
            libc::dup2(null, 2);
            if null > 2 {
                libc::close(null);
            }
        }
    }
}

#[cfg(not(unix))]
fn daemonize() {}

fn progress_flag(opts: &RunOptions) -> &'static str {
    if opts.quiet {
        "--no-progress"
    } else {
        "--progress"
    }
}

fn foreground(repo: &Repo, children: &Children, task: Task, opts: &RunOptions) -> bool {
    match task {
        Task::PackRefs => pack_refs(children, opts),
        Task::ReflogExpire => children.run(&["reflog", "expire", "--all"]),
        Task::Gc => {
            // What `gc` itself does in the foreground.
            let config = &repo.config;
            let pack = match config.string("gc.packrefs").ok().flatten() {
                Some(v) if v == "notbare" => !repo.setup.is_bare(),
                _ => config.bool("gc.packrefs").ok().flatten().unwrap_or(true),
            };
            if pack && !pack_refs(children, opts) {
                return false;
            }
            let never = |key: &str| {
                config
                    .string(key)
                    .ok()
                    .flatten()
                    .is_some_and(|v| v == "never")
            };
            if !(never("gc.reflogexpire") && never("gc.reflogexpireunreachable")) {
                return children.run(&["reflog", "expire", "--all"]);
            }
            true
        }
        _ => true,
    }
}

fn pack_refs(children: &Children, opts: &RunOptions) -> bool {
    let mut args = vec!["pack-refs", "--all", "--prune"];
    if opts.auto {
        args.push("--auto");
    }
    children.run(&args)
}

fn background_task(repo: &Repo, children: &Children, task: Task, opts: &RunOptions) -> bool {
    let config = &repo.config;
    match task {
        Task::Prefetch => prefetch(repo, children, opts),
        Task::LooseObjects => loose_objects(repo, children, opts),
        Task::IncrementalRepack => incremental_repack(repo, children, opts),
        Task::GeometricRepack => geometric_repack(repo, children, opts),
        Task::Gc => {
            let mut args = vec!["gc"];
            if opts.auto {
                args.push("--auto");
            }
            args.push(if opts.quiet { "--quiet" } else { "--no-quiet" });
            args.extend(["--no-detach", "--skip-foreground-tasks"]);
            children.run(&args)
        }
        Task::CommitGraph => {
            if config_bool(config, "core.commitgraph").ok().flatten() == Some(false) {
                return true;
            }
            children.run_optional(&[
                "commit-graph",
                "write",
                "--split",
                "--reachable",
                progress_flag(opts),
            ])
        }
        Task::WorktreePrune => {
            let expire = config_string(config, "gc.worktreepruneexpire")
                .unwrap_or_else(|| "3.months.ago".into());
            children.run(&["worktree", "prune", "--expire", &expire])
        }
        Task::RerereGc => children.run_optional(&["rerere", "gc"]),
        Task::PackRefs | Task::ReflogExpire => true,
    }
}

fn prefetch(repo: &Repo, children: &Children, opts: &RunOptions) -> bool {
    let Ok(remotes) = rgit_remote::Remotes::from_config(&repo.config) else {
        return false;
    };
    let names: Vec<String> = remotes
        .names()
        .map(|n| n.to_str_lossy().into_owned())
        .collect();
    let mut ok = true;
    for name in names {
        let skip = remotes
            .get(name.as_bytes(), None)
            .is_ok_and(|r| r.skip_fetch_all);
        if skip {
            continue;
        }
        let mut args = vec![
            "fetch",
            &name,
            "--prefetch",
            "--prune",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
        ];
        if opts.quiet {
            args.push("--quiet");
        }
        if !children.run(&args) {
            ok = false;
        }
    }
    if !ok {
        eprintln!("error: {}", msg::PREFETCH_FAILED);
    }
    ok
}

fn loose_objects(repo: &Repo, children: &Children, opts: &RunOptions) -> bool {
    let mut args = vec!["prune-packed"];
    if opts.quiet {
        args.push("--quiet");
    }
    if !children.run(&args) {
        eprintln!("error: {}", msg::LOOSE_OBJECTS_FAILED);
        return false;
    }
    let batch = config_int(&repo.config, "maintenance.loose-objects.batchsize")
        .ok()
        .flatten()
        .unwrap_or(50_000);
    let objects = crate::repo_objects::objects_dir(&repo.setup);
    let objects = repo.setup.cwd.join(objects);
    let mut ids: Vec<ObjectId> = Vec::new();
    'fans: for fan in 0..=255u8 {
        for e in store::fan_entries(&objects, fan, repo.hash) {
            if let Some(id) = e.id {
                if batch > 0 && ids.len() as i64 >= batch {
                    break 'fans;
                }
                ids.push(id);
            }
        }
    }
    if ids.is_empty() {
        return true;
    }
    let base = objects.join("pack").join("loose");
    let base = base.to_string_lossy().into_owned();
    let mut args = vec!["pack-objects"];
    args.push(if opts.quiet { "--quiet" } else { "--no-quiet" });
    args.push(&base);
    let mut cmd = children.command(&args);
    cmd.stdin(Stdio::piped()).stdout(Stdio::null());
    let traced =
        rgit_trace::trace2::child_start(Default::default(), &rgit_trace::trace2::git_argv(&args));
    spawn_pack(cmd, &ids, traced)
}

fn spawn_pack(
    mut cmd: Command,
    ids: &[ObjectId],
    traced: Option<rgit_trace::trace2::ChildTrace>,
) -> bool {
    use std::io::Write;
    let Ok(mut child) = cmd.spawn() else {
        if let Some(t) = traced {
            t.exit(-1, -1);
        }
        eprintln!("error: {}", msg::LOOSE_PACK_FAILED);
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let mut buf = String::with_capacity(ids.len() * 41);
        for id in ids {
            buf.push_str(&id.to_hex());
            buf.push('\n');
        }
        let _ = stdin.write_all(buf.as_bytes());
    }
    let status = child.wait();
    if let Some(t) = traced {
        match &status {
            Ok(s) => t.exit_status(child.id(), *s),
            Err(_) => t.exit(i64::from(child.id()), -1),
        }
    }
    let ok = status.is_ok_and(|s| s.success());
    if !ok {
        eprintln!("error: {}", msg::LOOSE_PACK_FAILED);
    }
    ok
}

fn incremental_repack(repo: &Repo, children: &Children, opts: &RunOptions) -> bool {
    if !multi_pack_index_enabled(&repo.config) {
        return true;
    }
    let progress = progress_flag(opts);
    if !children.run_optional(&["multi-pack-index", "write", progress]) {
        return false;
    }
    if !children.run_optional(&["multi-pack-index", "expire", progress]) {
        return false;
    }
    let batch = format!("--batch-size={}", repack_batch_size(repo));
    children.run_optional(&["multi-pack-index", "repack", progress, &batch])
}

/// The `--batch-size` for `multi-pack-index repack`: one more than the
/// size of the second-largest pack, at most 2 GiB - 1, so that the
/// largest pack stays as it is.
fn repack_batch_size(repo: &Repo) -> u64 {
    let objects = repo
        .setup
        .cwd
        .join(crate::repo_objects::objects_dir(&repo.setup));
    rgit_porcelain::maintenance::midx::repack_batch_size(&objects.join("pack"))
}

/// Which packs a geometric repack with `factor` would roll up.
fn geometry(repo: &Repo, factor: i64) -> rgit_porcelain::maintenance::geometric::Geometry {
    // `Repo::odb` reads through its stores and has no list of the local
    // packs: open the object database the way `repack` does.
    let packs = crate::repo::odb_with_config(&repo.setup, &repo.config)
        .map(|odb| store::local_packs(&odb, &[]))
        .unwrap_or_default();
    rgit_porcelain::maintenance::geometric::geometry(&packs, factor as u64)
}

fn geometric_repack(repo: &Repo, children: &Children, opts: &RunOptions) -> bool {
    let factor = split_factor(&repo.config);
    let g = geometry(repo, factor);
    let mut args: Vec<String> = vec!["repack".into(), "-d".into(), "-l".into()];
    if opts.quiet {
        args.push("-q".into());
    }
    if g.all_into_one {
        let expire =
            config_string(&repo.config, "gc.pruneexpire").unwrap_or_else(|| "2.weeks.ago".into());
        args.push("--cruft".into());
        args.push(format!("--cruft-expiration={expire}"));
    } else {
        args.push(format!("--geometric={factor}"));
    }
    args.push("--write-midx".into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    children.run_optional(&args)
}

/// `maintenance.<task>.auto`: `None` when the task must not run, `Some(n)`
/// with `n < 0` when it always runs.
/// Whether `task` should run with `--auto`
/// ([`rgit_porcelain::maintenance::auto::condition`]).
pub fn auto_condition(repo: &Repo, task: Task) -> Result<bool, Die> {
    let objects = repo
        .setup
        .cwd
        .join(crate::repo_objects::objects_dir(&repo.setup));
    let sources = crate::housekeeping::sources(&repo.setup);
    let date = rgit_date::DateContext::from_env();
    // `Repo::odb` reads through its stores and has no list of the local
    // packs: open the object database the way `repack` does.
    let local_packs = || {
        crate::repo::odb_with_config(&repo.setup, &repo.config)
            .map(|odb| store::local_packs(&odb, &[]))
            .unwrap_or_default()
    };
    let probe = auto::Probe {
        repo,
        objects: &objects,
        sources: &sources,
        date: &date,
        local_packs: &local_packs,
    };
    auto::condition(&probe, task).map_err(|e| match e {
        auto::ConditionError::Config(m) => Die::Fatal(m),
        auto::ConditionError::Reflog(b) => crate::comment::bad_entry(b.entry, &b.message),
    })
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
