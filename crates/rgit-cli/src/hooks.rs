// SPDX-License-Identifier: MIT
//! Glue between the commands and `rgit-hook`: the hook directory
//! (`core.hooksPath` or `$GIT_DIR/hooks`), the directory hooks run in and
//! the environment they inherit (githooks(5)).

use std::path::{Path, PathBuf};

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hook::{HookDir, Hooks, Outcome, RunOptions};
use rgit_repo::Setup;

use crate::{Context, Die};

/// Strips a leading `./` (git names `$GIT_DIR/hooks` of a bare repository
/// entered directly as `hooks/...`).
fn tidy(p: &Path) -> PathBuf {
    p.strip_prefix(".")
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| p.to_path_buf())
}

pub use rgit_porcelain::HookContext;

/// What hooks inherit from the command line: the environment of child
/// processes (`-c` settings, `--git-dir`, ...) and `--no-advice`.
pub fn hook_context(ctx: &Context) -> HookContext {
    HookContext::new(ctx.child_env(), ctx.no_advice)
}

/// The hooks of an opened repository.
pub fn of(repo: &crate::repo_objects::Repo) -> Result<Hooks, Die> {
    with_context(&repo.hook_context, &repo.setup, &repo.config)
}

/// The hooks of the repository of `setup`.
pub fn for_repo(ctx: &Context, setup: &Setup, config: &ConfigSet) -> Result<Hooks, Die> {
    with_context(&hook_context(ctx), setup, config)
}

/// The hooks of the repository of `setup`, for `hc`.
pub fn with_context(hc: &HookContext, setup: &Setup, config: &ConfigSet) -> Result<Hooks, Die> {
    // Hooks run at the top of the work tree, or in the git directory of a
    // bare repository.
    let run_dir = match &setup.work_tree {
        Some(w) => w.clone(),
        None if setup.git_dir == Path::new(".") => setup.cwd.clone(),
        None => setup.cwd.join(&setup.git_dir),
    };
    let env = SystemEnv::default();
    let custom = config
        .path("core.hookspath", &env)
        .map_err(|e| Die::Fatal(e.to_string()))?;
    let dir = match custom {
        Some(p) if rgit_fs::path::is_absolute(&p) => HookDir {
            shown: p.clone(),
            path: p,
        },
        Some(p) => HookDir {
            path: run_dir.join(&p),
            shown: p,
        },
        None => {
            let d = rgit_fs::path::join(&setup.common_dir, "hooks");
            let path = rgit_fs::path::join(&setup.cwd, &d);
            let shown = if run_dir == setup.cwd {
                tidy(&d)
            } else {
                path.clone()
            };
            HookDir { shown, path }
        }
    };
    let mut child_env = hc.env().to_vec();
    // In a bare repository the hooks run in the git directory, and git
    // tells them so.
    if setup.work_tree.is_none()
        && !child_env.iter().any(|(k, _)| k == "GIT_DIR")
        && std::env::var_os("GIT_DIR").is_none()
    {
        child_env.push(("GIT_DIR".into(), ".".into()));
    }
    if let Some(p) = &setup.prefix {
        child_env.push(("GIT_PREFIX".into(), p.clone()));
    }
    let advisor = rgit_messages::Advisor::new(config, &env, hc.no_advice()).map_err(Die::Fatal)?;
    Ok(Hooks::new(config, Some(dir), run_dir, child_env, advisor, notices()).with_output(output()))
}

/// The configured hooks outside a repository (they run in `cwd`).
pub fn outside_repo(ctx: &Context, cwd: PathBuf, config: &ConfigSet) -> Result<Hooks, Die> {
    Ok(Hooks::new(
        config,
        None,
        cwd,
        ctx.child_env(),
        ctx.advisor(config)?,
        notices(),
    )
    .with_output(output()))
}

/// The hooks' warnings and hints go to standard error.
fn notices() -> Option<rgit_hook::Notices> {
    Some(Box::new(|n| {
        use std::io::Write as _;
        let _ = std::io::stderr().write_all(n.stderr_text().as_bytes());
    }))
}

/// The hooks' output goes to standard error as git sends it: a hook run
/// alone writes there directly, and our standard output is flushed first.
fn output() -> rgit_hook::Output {
    rgit_hook::Output::direct(std::io::stderr(), stderr_stdio, || {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    })
}

/// Standard error of this process as a child's standard output.
fn stderr_stdio() -> std::process::Stdio {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() {
            return std::process::Stdio::from(fd);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        if let Ok(handle) = std::io::stderr().as_handle().try_clone_to_owned() {
            return std::process::Stdio::from(handle);
        }
    }
    std::process::Stdio::inherit()
}

/// Runs `event` with `opts`; a configuration error is fatal.
pub fn run(hooks: &Hooks, event: &str, opts: &RunOptions<'_>) -> Result<Outcome, Die> {
    hooks.run(event, opts).map_err(Die::Fatal)
}

/// Runs `post-checkout` with `<old> <new> <flag>` (githooks(5)); a
/// missing old commit is the null id. Returns the or-ed exit codes.
pub fn post_checkout(
    repo: &crate::repo_objects::Repo,
    old: Option<rgit_hash::ObjectId>,
    new: Option<rgit_hash::ObjectId>,
    branch: bool,
) -> Result<i32, Die> {
    let null = rgit_hash::ObjectId::null(repo.hash);
    let hooks = of(repo)?;
    let args = [
        old.unwrap_or(null).to_hex(),
        new.unwrap_or(null).to_hex(),
        if branch { "1" } else { "0" }.to_owned(),
    ];
    Ok(run(&hooks, "post-checkout", &RunOptions::with_args(args))?.code)
}

/// What a command changed besides the index, for the arguments of
/// `post-index-change` (githooks(5)): the work tree, or the skip-worktree
/// bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexChange {
    Workdir,
    SkipWorktree,
}

/// The repository whose index writes run `post-index-change`.
struct IndexHook {
    /// The absolute path of its index file.
    index: PathBuf,
    hc: HookContext,
    setup: Setup,
    config: ConfigSet,
}

thread_local! {
    static INDEX_HOOK: std::cell::RefCell<Option<IndexHook>> = const { std::cell::RefCell::new(None) };
    static INDEX_FLAGS: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
}

/// Remember `repo` as the repository whose index writes run the
/// `post-index-change` hook (the first one a command opens).
pub fn watch_index(repo: &crate::repo_objects::Repo) {
    INDEX_HOOK.with(|h| {
        let mut h = h.borrow_mut();
        if h.is_some() {
            return;
        }
        let path = crate::index_config::index_path(&repo.setup.git_dir);
        *h = Some(IndexHook {
            index: absolute(&repo.setup.cwd.join(path)),
            hc: repo.hook_context.clone(),
            setup: repo.setup.clone(),
            config: repo.config.clone(),
        });
    });
}

/// What hooks of the command inherit (from the first repository it
/// opened), for code that has no [`Context`] at hand.
pub fn current_context() -> HookContext {
    INDEX_HOOK.with(|h| {
        h.borrow()
            .as_ref()
            .map(|h| h.hc.clone())
            .unwrap_or_default()
    })
}

/// The next index write also changed `what`.
pub fn index_changes(what: IndexChange) {
    INDEX_FLAGS.with(|f| {
        let (mut w, mut s) = f.get();
        match what {
            IndexChange::Workdir => w = true,
            IndexChange::SkipWorktree => s = true,
        }
        f.set((w, s));
    });
}

fn absolute(p: &Path) -> PathBuf {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    rgit_repo::path::normalize(&p)
}

/// Runs `post-index-change <updated-workdir> <updated-skipworktree>`
/// after the watched index file was written.
pub(crate) fn index_written(path: &Path) {
    let path = absolute(path);
    INDEX_HOOK.with(|h| {
        let h = h.borrow();
        let Some(h) = h.as_ref().filter(|h| h.index == path) else {
            return;
        };
        let (w, s) = INDEX_FLAGS.with(|f| f.replace((false, false)));
        let Ok(hooks) = with_context(&h.hc, &h.setup, &h.config) else {
            return;
        };
        let flag = |b: bool| if b { "1" } else { "0" }.to_owned();
        let _ = hooks.run(
            "post-index-change",
            &RunOptions::with_args([flag(w), flag(s)]),
        );
    });
}
