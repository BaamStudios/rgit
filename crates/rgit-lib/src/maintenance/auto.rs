// SPDX-License-Identifier: MIT
//! `git maintenance run --auto`: the automatic maintenance after a
//! command, with the task selection and thresholds the command line uses
//! ([`rgit_porcelain::maintenance::auto`]).

use rgit_porcelain::maintenance as pm;
use rgit_porcelain::maintenance::auto::Task;

use super::{
    CommitGraphOptions, GcOptions, MaintenanceRunOptions, MaintenanceTask, PackRefsOptions,
};
use crate::cancel::check;
use crate::error::Diagnostic;
use crate::{Cancel, Error, Repository, Result};

/// How [`Repository::maintenance_run_auto`] runs.
///
/// ```
/// let options = rgit::MaintenanceAutoOptions::new().run_hooks(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct MaintenanceAutoOptions {
    run_hooks: bool,
    cancel: Option<Cancel>,
}

impl MaintenanceAutoOptions {
    /// Run the due tasks without hooks.
    #[must_use]
    pub fn new() -> MaintenanceAutoOptions {
        MaintenanceAutoOptions::default()
    }

    /// Run the hooks git runs: `pre-auto-gc` before the tasks (a failing
    /// hook stops the run) and the `gc.recentObjectsHook` commands of
    /// `gc` and `geometric-repack`, with the handle's child environment.
    /// Without it, those two tasks are skipped with a warning when
    /// `gc.recentObjectsHook` is configured: the library runs no command
    /// unasked.
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> MaintenanceAutoOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`] when `cancel` is cancelled: checked
    /// at the start and before each due task, and handed to `gc` and
    /// `commit-graph`. Unlike a failing task, a cancelled one stops the
    /// run; tasks that finished stay done.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> MaintenanceAutoOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// What [`Repository::maintenance_run_auto`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MaintenanceAutoReport {
    /// The tasks that ran, in order.
    pub ran: Vec<MaintenanceTask>,
    /// Those of them that failed (their errors are warnings in
    /// [`Repository::take_diagnostics`]).
    pub failed: Vec<MaintenanceTask>,
}

fn facade_task(t: Task) -> MaintenanceTask {
    match t {
        Task::Prefetch => MaintenanceTask::Prefetch,
        Task::LooseObjects => MaintenanceTask::LooseObjects,
        Task::IncrementalRepack => MaintenanceTask::IncrementalRepack,
        Task::GeometricRepack => MaintenanceTask::GeometricRepack,
        Task::Gc => MaintenanceTask::Gc,
        Task::CommitGraph => MaintenanceTask::CommitGraph,
        Task::PackRefs => MaintenanceTask::PackRefs,
        Task::ReflogExpire => MaintenanceTask::ReflogExpire,
        Task::WorktreePrune => MaintenanceTask::WorktreePrune,
        Task::RerereGc => MaintenanceTask::RerereGc,
    }
}

impl Repository {
    /// The automatic maintenance git runs after `commit`, `merge`,
    /// `fetch` and others (`git maintenance run --auto`), in this
    /// process: nothing when `maintenance.auto` (else `gc.auto=0`)
    /// switches it off or another maintenance run holds
    /// `objects/maintenance.lock`; else the tasks `maintenance.strategy`
    /// and `maintenance.<task>.enabled` select (without a strategy:
    /// `pack-refs`, `reflog-expire`, `geometric-repack`, `commit-graph`,
    /// `worktree-prune`, `rerere-gc`) whose `maintenance.<task>.auto`
    /// threshold is reached. A failing task does not stop the others; its
    /// error becomes a warning.
    ///
    /// There is no detached run (`maintenance.autoDetach`): a caller that
    /// wants one runs this on a thread of its own, as described for
    /// [`Repository::gc`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let report = repo.maintenance_run_auto(&rgit::MaintenanceAutoOptions::new().run_hooks(true))?;
    /// for task in &report.ran {
    ///     println!("ran {}", task.name());
    /// }
    /// for d in repo.take_diagnostics() {
    ///     eprintln!("{d}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] for an unknown `maintenance.strategy` or a
    /// setting that does not parse; [`Error::Maintenance`] when the
    /// `pre-auto-gc` hook cannot be run; [`Error::Cancelled`] when the
    /// token of [`MaintenanceAutoOptions::cancel`] is cancelled.
    pub fn maintenance_run_auto(
        &self,
        options: &MaintenanceAutoOptions,
    ) -> Result<MaintenanceAutoReport> {
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        let mut report = MaintenanceAutoReport::default();
        let config = &self.config;
        if !pm::auto_enabled(config) {
            return Ok(report);
        }
        let config_error = |message: String| Error::Config { message };
        let tasks = pm::auto::select(config, &[], None).map_err(config_error)?;
        let objects = self.objects_dir();
        let pid_file = config
            .bool("core.lockfilepid")
            .ok()
            .flatten()
            .unwrap_or(false);
        let Ok(_lock) = rgit_fs::LockFile::acquire(
            objects.join("maintenance"),
            &rgit_fs::LockOptions::new(self.repo.shared()).pid_file(pid_file),
        ) else {
            return Ok(report);
        };
        let sources = self.reach_sources();
        let date = self.date_context();
        let local_packs = || {
            self.maintenance_odb()
                .map(|odb| pm::store::local_packs(&odb, &[]))
                .unwrap_or_default()
        };
        let probe = pm::auto::Probe {
            repo: &self.repo,
            objects: &objects,
            sources: &sources,
            date: &date,
            local_packs: &local_packs,
        };
        let mut due = Vec::new();
        for t in tasks {
            if pm::auto::condition(&probe, t).map_err(|e| config_error(e.to_string()))? {
                due.push(t);
            }
        }
        if due.is_empty() {
            return Ok(report);
        }
        if options.run_hooks {
            if !self.pre_auto_gc()? {
                return Ok(report);
            }
        } else if config.get("gc.recentobjectshook").is_some() {
            due.retain(|&t| {
                let needs_hook = matches!(t, Task::Gc | Task::GeometricRepack);
                if needs_hook {
                    self.push_diagnostics([Diagnostic::warning(
                        crate::messages::auto_task_skipped_hook(t.name()),
                    )]);
                }
                !needs_hook
            });
        }
        // The foreground parts first, as git does.
        let order: Vec<Task> = due
            .iter()
            .copied()
            .filter(|t| t.has_foreground() && !t.has_background())
            .chain(due.iter().copied().filter(|t| t.has_background()))
            .collect();
        for t in order {
            check(cancel)?;
            let task = facade_task(t);
            report.ran.push(task);
            if let Err(e) = self.auto_task(task, options.run_hooks, cancel) {
                if matches!(e, Error::Cancelled) {
                    return Err(e);
                }
                report.failed.push(task);
                self.push_diagnostics([
                    Diagnostic::warning(e.to_string()),
                    Diagnostic::warning(crate::messages::auto_task_failed(t.name())),
                ]);
            }
        }
        Ok(report)
    }

    /// One task of an automatic run.
    fn auto_task(
        &self,
        task: MaintenanceTask,
        run_hooks: bool,
        cancel: Option<&Cancel>,
    ) -> Result<()> {
        match task {
            MaintenanceTask::Gc => {
                let mut gc = GcOptions::new().auto(true).run_hooks(run_hooks);
                if let Some(c) = cancel {
                    gc = gc.cancel(c.clone());
                }
                self.gc(&gc)?;
            }
            MaintenanceTask::PackRefs => {
                self.pack_refs(&PackRefsOptions::new().all(true).auto(true))?;
            }
            MaintenanceTask::CommitGraph => {
                let mut graph = CommitGraphOptions::new().split(true);
                if let Some(c) = cancel {
                    graph = graph.cancel(c.clone());
                }
                self.commit_graph_write(&graph)?;
            }
            MaintenanceTask::GeometricRepack => self.geometric_repack_task(run_hooks)?,
            other => {
                let mut run = MaintenanceRunOptions::new();
                if let Some(c) = cancel {
                    run = run.cancel(c.clone());
                }
                self.maintenance_run_with(&[other], &run)?;
            }
        }
        Ok(())
    }
}
