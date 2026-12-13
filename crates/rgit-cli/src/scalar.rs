// SPDX-License-Identifier: MIT
//! `scalar` (Documentation/scalar.adoc): the large-repository front end.
//! rgit runs it when invoked under the name `scalar` (a link to the rgit
//! binary), as git ships it as a program of its own.
//!
//! Scalar sets recommended configuration, clones with a blob-less partial
//! clone and a cone sparse-checkout, and registers enlistments for
//! background maintenance. Like the reference, the work is done by `git`
//! child processes (`init`, `fetch`, `checkout`, `maintenance`,
//! `config --global`, ...); those are rgit run as `git`, and trace2 shows
//! them as `git ...` children. Only the recommended settings are written
//! in-process.
//!
//! Behaviour observed from the reference `scalar`: the enlistment is the
//! given directory (its `src/` subdirectory holds the work tree when it
//! exists); without an argument the work tree containing the current
//! directory, or its parent when the work tree is called `src`.

use crate::argv::CommandArgs as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::messages::scalar as msg;
use crate::prelude::*;
use crate::repo;

/// The subcommands, in the order the usage lists them.
const COMMANDS: &[&str] = &[
    "clone",
    "list",
    "register",
    "unregister",
    "run",
    "reconfigure",
    "delete",
    "help",
    "version",
    "diagnose",
];

/// Entry point: `args[0]` is the program name.
pub fn main(ctx: &mut Context, args: &[String]) -> CmdResult {
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-C" => {
                let Some(dir) = args.get(i + 1) else {
                    return Err(Die::Fatal(msg::C_REQUIRES_DIRECTORY.into()));
                };
                if !dir.is_empty() {
                    std::env::set_current_dir(&*crate::argv::path(dir)).map_err(|e| {
                        Die::Fatal(msg::cannot_change_to(dir, &crate::global::strerror(&e)))
                    })?;
                }
                i += 2;
            }
            "-c" => {
                let Some(spec) = args.get(i + 1) else {
                    return Err(Die::Fatal(msg::C_REQUIRES_CONFIG.into()));
                };
                ctx.config_parameters.push(match spec.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => (spec.clone(), None),
                });
                i += 2;
            }
            _ => break,
        }
    }
    let Some(cmd) = args.get(i).filter(|c| COMMANDS.contains(&c.as_str())) else {
        return Err(main_usage());
    };
    rgit_trace::trace_builtin(&args[i..]);
    ctx.command = format!("scalar-{cmd}");
    let argv = &args[i..];
    match cmd.as_str() {
        "clone" => clone(ctx, argv),
        "list" => list(ctx, argv),
        "register" => register(ctx, argv),
        "unregister" => unregister(ctx, argv),
        "run" => run(ctx, argv),
        "reconfigure" => reconfigure(ctx, argv),
        "delete" => delete(ctx, argv),
        "help" => help(ctx, argv),
        "version" => version(argv),
        _ => diagnose(ctx, argv),
    }
}

fn main_usage() -> Die {
    let mut text = msg::USAGE.to_string();
    for c in COMMANDS {
        text.push('\t');
        text.push_str(c);
        text.push('\n');
    }
    text.push('\n');
    Die::Output(rgit_options::Exit {
        code: rgit_options::EXIT_USAGE,
        stdout: String::new(),
        stderr: text,
    })
}

// ------------------------------------------------------------ child git

/// A `git <args>` child: rgit itself, named `git`, in the current
/// directory, with the `-c` settings.
fn git(ctx: &Context, args: &[&str]) -> Command {
    let exe = rgit_fs::spawn::self_exe().unwrap_or_else(|_| PathBuf::from("git"));
    let mut cmd = Command::new(exe);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.arg0("git");
    }
    cmd.raw_args(args);
    for (k, v) in ctx.child_env() {
        cmd.env(k, v);
    }
    cmd
}

/// Runs `git <args>` (standard streams inherited); whether it succeeded.
fn run_git(ctx: &Context, args: &[&str]) -> bool {
    let argv = rgit_trace::trace2::git_argv(args);
    rgit_trace::trace2::status(&mut git(ctx, args), Default::default(), &argv)
        .is_ok_and(|s| s.success())
}

/// Runs `git <args>` and returns its standard output if it succeeded.
fn git_output(ctx: &Context, args: &[&str]) -> Option<Vec<u8>> {
    let argv = rgit_trace::trace2::git_argv(args);
    let mut cmd = git(ctx, args);
    cmd.stdin(Stdio::null()).stderr(Stdio::inherit());
    let out = rgit_trace::trace2::output(&mut cmd, Default::default(), &argv).ok()?;
    out.status.success().then_some(out.stdout)
}

// ------------------------------------------------------------ enlistments

fn absolute(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    // git's own form: `/` on every platform.
    rgit_fs::path::to_slash(out)
}

fn display(p: &Path) -> String {
    rgit_fs::path::to_slash(p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// A repository found for an enlistment.
struct Enlistment {
    /// The enlistment directory (absolute).
    dir: PathBuf,
    /// The work tree (absolute); the current directory after setup.
    worktree: PathBuf,
    setup: rgit_repo::Setup,
}

/// Enters the enlistment `arg` (its `src` subdirectory when there is one)
/// or stays in the current directory; dies when it does not exist.
/// Returns the enlistment directory when `src` was entered.
fn enter(arg: Option<&str>) -> Result<Option<PathBuf>, Die> {
    let Some(arg) = arg else {
        return Ok(None);
    };
    let dir = absolute(Path::new(arg));
    if !dir.exists() {
        return Err(Die::Fatal(msg::does_not_exist(&display(&dir))));
    }
    let src = dir.join("src");
    let entered_src = src.is_dir();
    let target = if entered_src { src } else { dir.clone() };
    std::env::set_current_dir(&target).map_err(|e| {
        Die::Fatal(msg::cannot_change_to(
            &display(&target),
            &crate::global::strerror(&e),
        ))
    })?;
    Ok(entered_src.then_some(dir))
}

/// [`enter`] the enlistment and set up its repository; dies without one
/// or without a work tree. The enlistment is the given directory when its
/// `src` holds the work tree, else the work tree.
fn setup_enlistment(ctx: &Context, arg: Option<&str>) -> Result<Enlistment, Die> {
    let dir = enter(arg)?;
    let setup = repo::setup(ctx, repo::Mode::Required)?;
    let Some(wt) = setup.work_tree.clone() else {
        return Err(Die::Fatal(msg::NEED_WORKTREE.into()));
    };
    let worktree = absolute(&setup.cwd.join(wt));
    Ok(Enlistment {
        dir: dir.unwrap_or_else(|| worktree.clone()),
        worktree,
        setup,
    })
}

/// At most one argument after the options, else the usage.
fn one_arg<'a>(parser: &Parser<'_>, args: &'a [String]) -> Result<Option<&'a str>, Die> {
    if args.len() > 1 {
        return Err(parser.usage_error().into());
    }
    Ok(args.first().map(String::as_str))
}

// ------------------------------------------------------------ configuration

/// One recommended setting: key (spelled as written), value, and whether
/// `reconfigure` overwrites a value already set.
struct Setting {
    key: &'static str,
    value: &'static str,
    overwrite_on_reconfigure: bool,
}

const fn s(key: &'static str, value: &'static str) -> Setting {
    Setting {
        key,
        value,
        overwrite_on_reconfigure: false,
    }
}

/// The recommended settings (Documentation/scalar.adoc, "RECOMMENDED
/// CONFIG VALUES"), in the order they are written.
fn recommended() -> Vec<Setting> {
    let mut v = vec![
        s("am.keepCR", "true"),
        s("commitGraph.changedPaths", "true"),
        s("commitGraph.generationVersion", "1"),
        s("core.autoCRLF", "false"),
        s("core.logAllRefUpdates", "true"),
        s("core.safeCRLF", "false"),
        s("credential.https://dev.azure.com.useHttpPath", "true"),
        s("feature.experimental", "false"),
        s("feature.manyFiles", "false"),
        s("fetch.showForcedUpdates", "false"),
        s("fetch.unpackLimit", "1"),
        s("fetch.writeCommitGraph", "false"),
        s("gc.auto", "0"),
        s("gui.GCWarning", "false"),
        Setting {
            key: "index.skipHash",
            value: "true",
            overwrite_on_reconfigure: true,
        },
        s("index.threads", "true"),
        s("index.version", "4"),
        s("merge.renames", "true"),
        s("merge.stat", "false"),
        s("pack.useBitmaps", "false"),
        s("pack.usePathWalk", "true"),
        s("receive.autoGC", "false"),
        s("status.aheadBehind", "false"),
    ];
    if cfg!(windows) {
        v.push(s("core.untrackedCache", "false"));
        v.push(s("http.sslBackend", "schannel"));
    } else {
        v.push(s("core.untrackedCache", "true"));
    }
    if fsmonitor_supported() {
        v.push(s("core.fsmonitor", "true"));
    }
    v.push(s("log.excludeDecoration", "refs/prefetch/*"));
    v
}

fn fsmonitor_supported() -> bool {
    cfg!(any(target_os = "linux", windows))
}

/// The lookup name of `key`: section and variable in lower case, the
/// subsection as it is.
fn canonical(key: &str) -> String {
    let (Some(first), Some(last)) = (key.find('.'), key.rfind('.')) else {
        return key.to_ascii_lowercase();
    };
    if first == last {
        return key.to_ascii_lowercase();
    }
    format!(
        "{}{}{}",
        key[..first].to_ascii_lowercase(),
        &key[first..last],
        key[last..].to_ascii_lowercase()
    )
}

fn set_local(
    setup: &rgit_repo::Setup,
    shared: rgit_fs::SharedRepository,
    key: &str,
    value: Option<&str>,
) -> Result<(), Die> {
    use rgit_config::edit::{SetRequest, ValuePattern};
    let req = SetRequest {
        key: key.as_bytes(),
        value: value.map(str::as_bytes),
        pattern: &ValuePattern::Any,
        all: value.is_none(),
        comment: value.map(|_| msg::SET_BY_SCALAR.as_bytes()),
    };
    match rgit_config::write::set_in_file(
        &setup.absolute_common_dir().join("config"),
        &rgit_fs::LockOptions::new(shared),
        &req,
    ) {
        Ok(()) => Ok(()),
        // Unsetting what is not there is fine.
        Err(_) if value.is_none() => Ok(()),
        Err(e) => Err(Die::Fatal(e.to_string())),
    }
}

/// Writes the recommended settings that are not set yet (in any scope);
/// `reconfigure` also overwrites the ones marked for it.
fn set_recommended_config(
    ctx: &Context,
    setup: &rgit_repo::Setup,
    reconfigure: bool,
) -> Result<(), Die> {
    let config = repo::load_config(ctx, setup).unwrap_or_else(|_| repo::config(ctx, setup));
    for st in recommended() {
        let present = config.get(canonical(st.key)).is_some();
        if present && !(reconfigure && st.overwrite_on_reconfigure) {
            continue;
        }
        set_local(setup, config.shared_repository(), st.key, Some(st.value))?;
    }
    Ok(())
}

// ------------------------------------------------------------ registration

#[cfg(unix)]
fn fsmonitor_running(setup: &rgit_repo::Setup) -> bool {
    let socket = crate::fsmonitor::socket_path(&setup.absolute_git_dir());
    crate::commands::credential_cache::imp::with_short_path(&socket, |p| {
        std::os::unix::net::UnixStream::connect(p)
    })
    .is_ok()
}

#[cfg(windows)]
fn fsmonitor_running(setup: &rgit_repo::Setup) -> bool {
    crate::commands::fsmonitor__daemon::daemon_running(&crate::fsmonitor::socket_path(
        &setup.absolute_git_dir(),
    ))
}

#[cfg(not(any(unix, windows)))]
fn fsmonitor_running(_setup: &rgit_repo::Setup) -> bool {
    false
}

/// Starts the built-in file system monitor unless it runs already.
fn start_fsmonitor(ctx: &Context, setup: &rgit_repo::Setup) -> i32 {
    if !fsmonitor_supported() || fsmonitor_running(setup) {
        return 0;
    }
    if run_git(ctx, &["fsmonitor--daemon", "start"]) {
        0
    } else {
        eprintln!("error: {}", msg::FSMONITOR_FAILED);
        1
    }
}

/// Adds `worktree` to the global `scalar.repo` unless it is there.
fn add_scalar_repo(ctx: &Context, worktree: &str) -> bool {
    if run_git(
        ctx,
        &[
            "config",
            "--global",
            "--get",
            "--fixed-value",
            "scalar.repo",
            worktree,
        ],
    ) {
        return true;
    }
    run_git(
        ctx,
        &[
            "config",
            "--global",
            "--add",
            "--no-fixed-value",
            "scalar.repo",
            worktree,
        ],
    )
}

/// Removes `worktree` from the global `scalar.repo` if it is there.
fn remove_scalar_repo(ctx: &Context, worktree: &str) -> bool {
    if !run_git(
        ctx,
        &[
            "config",
            "--global",
            "--get",
            "--fixed-value",
            "scalar.repo",
            worktree,
        ],
    ) {
        return true;
    }
    run_git(
        ctx,
        &[
            "config",
            "--global",
            "--unset",
            "--fixed-value",
            "scalar.repo",
            worktree,
        ],
    )
}

/// `git maintenance start` (`enable`) or `git maintenance unregister
/// --force`; a failure is a warning.
fn toggle_maintenance(ctx: &Context, enable: bool) {
    let args: &[&str] = if enable {
        &["maintenance", "start"]
    } else {
        &["maintenance", "unregister", "--force"]
    };
    if !run_git(ctx, args) {
        eprintln!("warning: {}", msg::TOGGLE_MAINTENANCE);
    }
}

/// Configures and registers the enlistment set up in the current
/// directory.
fn register_dir(ctx: &Context, e: &Enlistment, maintenance: bool) -> CmdResult {
    set_recommended_config(ctx, &e.setup, false)?;
    if !add_scalar_repo(ctx, &display(&e.worktree)) {
        return Ok(1);
    }
    if maintenance {
        toggle_maintenance(ctx, true);
    }
    Ok(start_fsmonitor(ctx, &e.setup))
}

/// Unregisters the enlistment set up in the current directory.
fn unregister_dir(ctx: &Context, e: &Enlistment) -> i32 {
    let mut res = 0;
    if !run_git(ctx, &["maintenance", "unregister", "--force"]) {
        eprintln!("warning: {}", msg::TOGGLE_MAINTENANCE);
        res = 1;
    }
    if !remove_scalar_repo(ctx, &display(&e.worktree)) {
        res = 1;
    }
    res
}

/// Removes `dir` from the global `scalar.repo` and `maintenance.repo`.
fn remove_registrations(ctx: &Context, dir: &str) {
    for key in ["scalar.repo", "maintenance.repo"] {
        run_git(
            ctx,
            &["config", "--global", "--unset", "--fixed-value", key, dir],
        );
    }
}

// ------------------------------------------------------------ subcommands

fn maintenance_opt<'a>(cell: &'a Cell<i32>) -> Opt<'a> {
    Opt::bool(None, "maintenance", cell, msg::H_MAINTENANCE)
}

fn register(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let maintenance = Cell::new(1);
    let mut parser = Parser::new(msg::REGISTER_USAGE, vec![maintenance_opt(&maintenance)]);
    let args = parser.parse(argv)?.args;
    let arg = one_arg(&parser, &args)?;
    let e = setup_enlistment(ctx, arg)?;
    register_dir(ctx, &e, maintenance.get() != 0)
}

fn unregister(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(msg::UNREGISTER_USAGE, vec![]);
    let args = parser.parse(argv)?.args;
    let arg = one_arg(&parser, &args)?;
    let Some(arg) = arg else {
        let e = setup_enlistment(ctx, None)?;
        return Ok(unregister_dir(ctx, &e));
    };
    // A vanished repository is still removed from the lists.
    let dir = absolute(Path::new(arg));
    let found = (|| {
        let src = dir.join("src");
        let target = if src.is_dir() { src } else { dir.clone() };
        std::env::set_current_dir(&target).ok()?;
        let setup = repo::setup_gently_quiet(ctx).ok()??;
        let worktree = absolute(&setup.cwd.join(setup.work_tree.clone()?));
        // Only the repository of the enlistment itself, not one around it.
        if worktree != dir && worktree != dir.join("src") {
            return None;
        }
        Some(Enlistment {
            dir: dir.clone(),
            worktree,
            setup,
        })
    })();
    match found {
        Some(e) => Ok(unregister_dir(ctx, &e)),
        None => {
            remove_registrations(ctx, &display(&dir.join("src")));
            remove_registrations(ctx, &display(&dir));
            Ok(0)
        }
    }
}

fn list(ctx: &mut Context, argv: &[String]) -> CmdResult {
    if argv.len() > 1 {
        return Err(Die::Fatal(msg::LIST_NO_ARGUMENTS.into()));
    }
    run_git(ctx, &["config", "--global", "--get-all", "scalar.repo"]);
    Ok(0)
}

fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    const TASKS: &[(&str, &str)] = &[
        ("config", ""),
        ("commit-graph", "commit-graph"),
        ("fetch", "prefetch"),
        ("loose-objects", "loose-objects"),
        ("pack-files", "incremental-repack"),
    ];
    let mut parser = Parser::new(msg::RUN_USAGE, vec![]);
    let args = parser.parse(argv)?.args;
    let Some(task) = args.first() else {
        return Err(parser.usage_error().into());
    };
    if args.len() > 2 {
        return Err(parser.usage_error().into());
    }
    if task != "all" && !TASKS.iter().any(|(t, _)| t == task) {
        return Err(parser.error_with_usage(&msg::no_such_task(task)).into());
    }
    let e = setup_enlistment(ctx, args.get(1).map(String::as_str))?;
    for (name, mtask) in TASKS {
        if task != "all" && task != name {
            continue;
        }
        let code = if *name == "config" {
            register_dir(ctx, &e, true)?
        } else if run_git(ctx, &["maintenance", "run", "--task", mtask]) {
            0
        } else {
            1
        };
        if code != 0 {
            return Ok(code);
        }
    }
    Ok(0)
}

fn reconfigure(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let all = Cell::new(0);
    let mode: RefCell<Option<String>> = RefCell::new(None);
    let mut parser = Parser::new(
        msg::RECONFIGURE_USAGE,
        vec![
            Opt::bool('a', "all", &all, msg::H_ALL),
            Opt::string(
                None,
                "maintenance",
                &mode,
                "(enable|disable|keep)",
                msg::H_MAINTENANCE_MODE,
            )
            .literal_argh(),
        ],
    );
    let args = parser.parse(argv)?.args;
    if all.get() == 0 {
        let arg = one_arg(&parser, &args)?;
        let e = setup_enlistment(ctx, arg)?;
        set_recommended_config(ctx, &e.setup, true)?;
        return Ok(0);
    }
    if !args.is_empty() {
        return Err(parser.usage_msg(msg::ALL_OR_ENLISTMENT).into());
    }
    let maintenance = match mode.borrow().as_deref() {
        None | Some("enable") => Some(true),
        Some("disable") => Some(false),
        Some("keep") => None,
        Some(other) => return Err(Die::Fatal(msg::unknown_maintenance_mode(other))),
    };
    let global = repo::config_outside_repository(ctx);
    let dirs: Vec<String> = global
        .get_all("scalar.repo")
        .filter_map(|e| e.value.as_ref().map(|v| v.to_string()))
        .collect();
    let mut res = 0;
    for dir in dirs {
        if let Err(e) = std::env::set_current_dir(&dir) {
            if e.kind() == std::io::ErrorKind::NotFound {
                eprintln!("warning: {}", msg::removed_stale(&dir));
                remove_registrations(ctx, &dir);
            } else {
                eprintln!(
                    "warning: {}",
                    msg::cannot_change_to(&dir, &crate::global::strerror(&e))
                );
                res = 1;
            }
            continue;
        }
        let setup = match repo::setup_gently_quiet(ctx) {
            Ok(Some(s)) => s,
            _ => {
                eprintln!("warning: {}", msg::repository_not_found(&dir));
                res = 1;
                continue;
            }
        };
        if set_recommended_config(ctx, &setup, true).is_err() {
            res = 1;
            continue;
        }
        if let Some(enable) = maintenance {
            toggle_maintenance(ctx, enable);
        }
    }
    Ok(res)
}

fn delete(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(msg::DELETE_USAGE, vec![]);
    let args = parser.parse(argv)?.args;
    if args.len() != 1 {
        return Err(parser.usage_error().into());
    }
    let cwd = rgit_fs::path::current_dir().ok().map(|d| absolute(&d));
    let e = setup_enlistment(ctx, Some(&args[0]))?;
    if cwd.is_some_and(|c| c.starts_with(&e.dir)) {
        return Err(Die::Error(msg::DELETE_CWD.into(), 1));
    }
    let res = unregister_dir(ctx, &e);
    // A running daemon holds the work tree open (Windows cannot remove it).
    if cfg!(windows) && fsmonitor_supported() && fsmonitor_running(&e.setup) {
        run_git(ctx, &["fsmonitor--daemon", "stop"]);
    }
    // Leave the enlistment before removing it.
    let parent = e.dir.parent().unwrap_or(Path::new("/"));
    std::env::set_current_dir(parent).map_err(|err| {
        Die::Fatal(msg::cannot_change_to(
            &display(parent),
            &crate::global::strerror(&err),
        ))
    })?;
    if let Err(err) = std::fs::remove_dir_all(&e.dir) {
        return Err(Die::Error(
            msg::cannot_remove(&display(&e.dir), &crate::global::strerror(&err)),
            1,
        ));
    }
    Ok(res)
}

fn diagnose(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(msg::DIAGNOSE_USAGE, vec![]);
    let args = parser.parse(argv)?.args;
    let arg = one_arg(&parser, &args)?;
    let e = setup_enlistment(ctx, arg)?;
    let out = display(&e.dir.join(".scalarDiagnostics"));
    let ok = run_git(
        ctx,
        &["diagnose", "--mode=all", "-s", "%Y%m%d_%H%M%S", "-o", &out],
    );
    Ok(if ok { 0 } else { 1 })
}

fn help(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(msg::HELP_USAGE, vec![]);
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(parser.usage_error().into());
    }
    Ok(if run_git(ctx, &["help", "scalar"]) {
        0
    } else {
        1
    })
}

fn version(argv: &[String]) -> CmdResult {
    let verbose = Cell::new(0);
    let build_options = Cell::new(0);
    let mut parser = Parser::new(
        msg::VERSION_USAGE,
        vec![
            Opt::bool('v', "verbose", &verbose, msg::H_VERBOSE),
            Opt::bool(None, "build-options", &build_options, msg::H_BUILD_OPTIONS),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(parser.usage_error().into());
    }
    let mut out = format!("{}\n", rgit_version::version_line());
    if build_options.get() != 0 {
        out += &crate::commands::version::build_options_text();
    }
    println!("{out}");
    Ok(0)
}

// ------------------------------------------------------------ clone

/// The enlistment name `clone` derives from `url`: its last path
/// component without a trailing `.git`.
fn guess_enlistment(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let base = url.rsplit(['/', ':']).next().unwrap_or(url);
    base.strip_suffix(".git").unwrap_or(base).to_string()
}

/// The branch the remote's `HEAD` points at (`git ls-remote --symref`).
fn remote_default_branch(ctx: &Context, url: &str) -> Option<String> {
    let out = git_output(ctx, &["ls-remote", "--symref", url, "HEAD"])?;
    let text = String::from_utf8_lossy(&out);
    text.lines().find_map(|l| {
        let (target, name) = l.strip_prefix("ref: ")?.split_once('\t')?;
        (name == "HEAD")
            .then(|| target.strip_prefix("refs/heads/"))
            .flatten()
            .map(str::to_string)
    })
}

/// The branch `HEAD` of the current repository points at.
fn local_default_branch(ctx: &Context) -> Option<String> {
    let out = git_output(ctx, &["symbolic-ref", "--short", "HEAD"])?;
    let s = String::from_utf8_lossy(&out).trim_end().to_string();
    (!s.is_empty()).then_some(s)
}

fn clone(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let branch: RefCell<Option<String>> = RefCell::new(None);
    let full_clone = Cell::new(0);
    let single_branch = Cell::new(0);
    let src = Cell::new(1);
    let tags = Cell::new(1);
    let maintenance = Cell::new(1);
    let mut parser = Parser::new(
        msg::CLONE_USAGE,
        vec![
            Opt::string('b', "branch", &branch, "branch", msg::H_BRANCH),
            Opt::bool(None, "full-clone", &full_clone, msg::H_FULL_CLONE),
            Opt::bool(None, "single-branch", &single_branch, msg::H_SINGLE_BRANCH),
            Opt::bool(None, "src", &src, msg::H_SRC),
            Opt::bool(None, "tags", &tags, msg::H_TAGS),
            maintenance_opt(&maintenance),
        ],
    );
    let args = parser.parse(argv)?.args;
    if args.is_empty() || args.len() > 2 {
        return Err(parser.usage_msg(msg::NO_REPOSITORY).into());
    }
    let url = args[0].clone();
    let enlistment = match args.get(1) {
        Some(e) => e.clone(),
        None => guess_enlistment(&url),
    };
    if Path::new(&enlistment).exists() {
        return Err(Die::Fatal(msg::exists_already(&enlistment)));
    }
    let dir = if src.get() != 0 {
        format!("{enlistment}/src")
    } else {
        enlistment.clone()
    };
    let mut branch = branch.borrow().clone();
    let init_branch = match &branch {
        Some(b) => b.clone(),
        None => repo::config_outside_repository(ctx)
            .string("init.defaultbranch")
            .ok()
            .flatten()
            .map(|v| v.to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "master".into()),
    };
    let init_cfg = format!("init.defaultBranch={init_branch}");
    if !run_git(ctx, &["-c", &init_cfg, "init", "--", &dir]) {
        return Ok(1);
    }
    std::env::set_current_dir(&dir)
        .map_err(|e| Die::Fatal(msg::cannot_change_to(&dir, &crate::global::strerror(&e))))?;
    let setup = repo::setup(ctx, repo::Mode::RequiredQuiet)?;
    if branch.is_none() {
        branch = remote_default_branch(ctx, &url);
        if branch.is_none() {
            eprintln!("warning: {}", msg::DEFAULT_BRANCH_FAILED);
            branch = local_default_branch(ctx);
        }
    }
    let Some(branch) = branch else {
        return Ok(1);
    };
    let refspec = if single_branch.get() != 0 {
        format!("+refs/heads/{branch}:refs/remotes/origin/{branch}")
    } else {
        "+refs/heads/*:refs/remotes/origin/*".to_string()
    };
    let shared = repo::load_config(ctx, &setup)
        .map_or_else(|_| Default::default(), |c| c.shared_repository());
    let plain = |key: &str, value: Option<&str>| -> Result<(), Die> {
        use rgit_config::edit::{SetRequest, ValuePattern};
        let req = SetRequest {
            key: key.as_bytes(),
            value: value.map(str::as_bytes),
            pattern: &ValuePattern::Any,
            all: value.is_none(),
            comment: None,
        };
        match rgit_config::write::set_in_file(
            &setup.absolute_common_dir().join("config"),
            &rgit_fs::LockOptions::new(shared),
            &req,
        ) {
            Err(_) if value.is_none() => Ok(()),
            r => r.map_err(|e| Die::Fatal(e.to_string())),
        }
    };
    plain("remote.origin.url", Some(&url))?;
    plain("remote.origin.fetch", Some(&refspec))?;
    plain("remote.origin.promisor", Some("true"))?;
    plain("remote.origin.partialCloneFilter", Some("blob:none"))?;
    if tags.get() == 0 {
        plain("remote.origin.tagOpt", Some("--no-tags"))?;
    }
    if full_clone.get() == 0 && !run_git(ctx, &["sparse-checkout", "init", "--cone"]) {
        return Ok(1);
    }
    set_recommended_config(ctx, &setup, false)?;
    let progress = if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        "--progress"
    } else {
        "--no-progress"
    };
    let mut fetch = vec!["fetch", "--quiet", progress, "origin"];
    if tags.get() == 0 {
        fetch.push("--no-tags");
    }
    if !run_git(ctx, &fetch) {
        eprintln!("warning: {}", msg::PARTIAL_CLONE_FAILED);
        plain("remote.origin.promisor", None)?;
        plain("remote.origin.partialCloneFilter", None)?;
        if !run_git(ctx, &fetch) {
            return Ok(1);
        }
    }
    let fsmonitor = start_fsmonitor(ctx, &setup);
    if fsmonitor != 0 {
        return Ok(fsmonitor);
    }
    let upstream = format!("origin/{branch}");
    if !run_git(ctx, &["checkout", "-f", "-t", &upstream]) {
        return Ok(1);
    }
    let worktree = absolute(&rgit_fs::path::current_dir().unwrap_or_else(|_| PathBuf::from(&dir)));
    let e = Enlistment {
        dir: absolute(Path::new(&enlistment)),
        worktree,
        setup,
    };
    register_dir(ctx, &e, maintenance.get() != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enlistment_names() {
        assert_eq!(guess_enlistment("https://host/org/repo.git"), "repo");
        assert_eq!(guess_enlistment("https://host/org/repo/"), "repo");
        assert_eq!(guess_enlistment("host:repo"), "repo");
        assert_eq!(guess_enlistment("/srv/x"), "x");
    }

    #[test]
    fn canonical_keys() {
        assert_eq!(canonical("gui.GCWarning"), "gui.gcwarning");
        assert_eq!(
            canonical("credential.https://dev.azure.com.useHttpPath"),
            "credential.https://dev.azure.com.usehttppath"
        );
    }
}
