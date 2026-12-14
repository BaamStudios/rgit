// SPDX-License-Identifier: MIT
//! Finding and running hooks (Documentation/githooks.adoc,
//! Documentation/git-hook.adoc, Documentation/config/hook.adoc,
//! `core.hooksPath` in Documentation/config/core.adoc).
//!
//! A hook event runs the hooks configured with `hook.<name>.event` in the
//! order of their configuration lines, then the executable file named
//! after the event in the hook directory (`$GIT_DIR/hooks` or
//! `core.hooksPath`). A file without the executable bit is skipped with the
//! `advice.ignoredHook` hint.
//!
//! Hooks run in the given directory (the top of the work tree, or the git
//! directory of a bare repository) with the caller's environment; standard
//! input is empty, a file or bytes fed through a pipe. The exit codes of
//! all hooks of an event are or-ed together.
//!
//! Their output goes where the caller's [`Output`] says: nowhere (the
//! default), collected into a writer, or (the command line) straight to
//! the process's standard error, with standard output kept apart when the
//! caller asks (`pre-push`).
//!
//! With more than one job (`-j`, `hook.<event>.jobs`, `hook.jobs`; the
//! configured values only when every configured hook has
//! `hook.<name>.parallel`), the output of each hook is collected and
//! written in one piece; events that work on shared state still run one
//! hook at a time.

mod config;
pub mod messages;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

use rgit_config::{ConfigSet, Scope};
use rgit_messages::{Advice, Advisor};

use config::HookConfig;
use messages as msg;

/// Every hook event `githooks(5)` describes.
pub const KNOWN_HOOKS: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

/// Events whose hooks never run at the same time (`hook.jobs` in
/// Documentation/config/hook.adoc).
pub const SERIAL_ONLY: &[&str] = &[
    "applypatch-msg",
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "post-checkout",
    "push-to-checkout",
];

/// Whether `name` is a hook event `githooks(5)` describes.
pub fn is_known(name: &str) -> bool {
    KNOWN_HOOKS.contains(&name)
}

/// A message for the user that does not stop the hooks: a configuration
/// warning or the `advice.ignoredHook` hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Notice<'a> {
    /// `warning: <text>`; the text has no prefix and no newline.
    Warning(&'a str),
    /// An advice hint, already rendered as git prints it (`hint: ` lines
    /// in the advice colour, newline-terminated).
    Hint(&'a str),
}

impl Notice<'_> {
    /// The bytes git writes to standard error for the notice.
    ///
    /// ```
    /// use rgit_hook::Notice;
    /// assert_eq!(Notice::Warning("w").stderr_text(), "warning: w\n");
    /// assert_eq!(Notice::Hint("hint: h\n").stderr_text(), "hint: h\n");
    /// ```
    pub fn stderr_text(&self) -> String {
        match self {
            Notice::Warning(t) => format!("warning: {t}\n"),
            Notice::Hint(t) => (*t).to_owned(),
        }
    }
}

/// Receives the [`Notice`]s of a [`Hooks`] when git would print them.
pub type Notices = Box<dyn Fn(Notice<'_>)>;

/// Where the output of the hooks goes (see [`Hooks::with_output`]).
///
/// Without one, the hooks' standard output and standard error are
/// dropped. With [`Output::writer`], each hook's output (both streams) is
/// collected through a pipe and written to the writer when the hook ends,
/// together with the messages about hooks that cannot be started or die
/// of a signal.
///
/// ```
/// use std::sync::{Arc, Mutex};
///
/// #[derive(Clone, Default)]
/// struct Shared(Arc<Mutex<Vec<u8>>>);
/// impl std::io::Write for Shared {
///     fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
///         self.0.lock().unwrap().extend_from_slice(b);
///         Ok(b.len())
///     }
///     fn flush(&mut self) -> std::io::Result<()> {
///         Ok(())
///     }
/// }
///
/// let collected = Shared::default();
/// let output = rgit_hook::Output::writer(collected.clone());
/// # let _ = output;
/// ```
pub struct Output {
    writer: RefCell<Box<dyn Write>>,
    /// Hooks run one at a time get this as standard output (unless kept
    /// apart) and inherit standard error.
    direct: Option<Box<dyn Fn() -> Stdio>>,
    /// Called before the hooks of an event start.
    before: Option<Box<dyn Fn()>>,
}

impl Output {
    /// Collect the hooks' output into `writer`.
    pub fn writer(writer: impl Write + 'static) -> Output {
        Output {
            writer: RefCell::new(Box::new(writer)),
            direct: None,
            before: None,
        }
    }

    /// What the command line does: a hook that runs alone writes its
    /// standard output to `direct()` (the process's standard error) and
    /// inherits standard error; with [`RunOptions::separate_stdout`] it
    /// inherits standard output too. The output of hooks run in parallel
    /// and the messages about hooks go to `writer`. `before` runs before
    /// the hooks of an event start (the command line flushes its standard
    /// output).
    pub fn direct(
        writer: impl Write + 'static,
        direct: impl Fn() -> Stdio + 'static,
        before: impl Fn() + 'static,
    ) -> Output {
        Output {
            writer: RefCell::new(Box::new(writer)),
            direct: Some(Box::new(direct)),
            before: Some(Box::new(before)),
        }
    }

    fn write(&self, bytes: &[u8]) {
        let mut w = self.writer.borrow_mut();
        let _ = w.write_all(bytes);
        let _ = w.flush();
    }

    fn line(&self, text: &str) {
        let mut w = self.writer.borrow_mut();
        let _ = writeln!(w, "{text}");
        let _ = w.flush();
    }
}

fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// The hook directory.
#[derive(Debug, Clone)]
pub struct HookDir {
    /// As git names it in messages and `$0`: relative to the directory the
    /// hooks run in, or absolute.
    pub shown: PathBuf,
    /// Absolute.
    pub path: PathBuf,
}

/// Where a hook comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `hook.<name>.command`.
    Configured { name: String, command: String },
    /// A file in the hook directory.
    HookDir { shown: PathBuf, path: PathBuf },
}

/// A hook that will run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub source: Source,
    /// `hook.<name>.parallel`.
    pub parallel: bool,
}

/// State of a hook in `git hook list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Enabled,
    /// `hook.<name>.enabled = false`.
    Disabled,
    /// `hook.<event>.enabled = false`.
    EventDisabled,
}

/// One line of `git hook list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// The friendly name; `None` for the hook directory.
    pub name: Option<String>,
    /// Scope of the configuration that defines the hook.
    pub scope: Option<Scope>,
    pub state: State,
}

/// Standard input of the hooks.
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    /// `/dev/null`.
    Null,
    /// These bytes, through a pipe (each hook gets all of them).
    Data(&'a [u8]),
    /// This file, from the start for each hook.
    File(&'a Path),
}

/// How to run the hooks of an event.
#[derive(Debug, Clone)]
pub struct RunOptions<'a> {
    pub args: Vec<OsString>,
    pub stdin: Input<'a>,
    /// Keep the hooks' standard output apart from standard error
    /// (`pre-push`), as long as they run one at a time.
    pub separate_stdout: bool,
    /// `-j`: the job count (-1: CPU count); `None` uses the configuration.
    pub jobs: Option<i64>,
    /// Extra environment variables for this event.
    pub env: Vec<(OsString, OsString)>,
}

impl Default for RunOptions<'_> {
    fn default() -> Self {
        RunOptions {
            args: Vec::new(),
            stdin: Input::Null,
            separate_stdout: false,
            jobs: None,
            env: Vec::new(),
        }
    }
}

impl<'a> RunOptions<'a> {
    /// Options with these arguments.
    pub fn with_args<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        RunOptions {
            // Names that are not UTF-8 go to the hook as their raw bytes.
            args: args
                .into_iter()
                .map(|a| {
                    let a: OsString = a.into();
                    match a.to_str() {
                        Some(s) if rgit_bstr::has_escapes(s) => rgit_bstr::to_os(s).into_owned(),
                        _ => a,
                    }
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Add an environment variable.
    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Set the standard input.
    #[must_use]
    pub fn stdin(mut self, input: Input<'a>) -> Self {
        self.stdin = input;
        self
    }
}

/// What running an event did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// Whether any hook is configured or present for the event, even one
    /// that is disabled (`git hook run` reports a missing hook otherwise).
    pub found: bool,
    /// Number of hooks run.
    pub ran: usize,
    /// The or-ed exit codes (0: all succeeded or none ran).
    pub code: i32,
}

impl Outcome {
    /// Whether every hook succeeded (or none ran).
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// The hooks of a repository (or, outside one, the configured hooks).
pub struct Hooks {
    config: HookConfig,
    dir: Option<HookDir>,
    run_dir: PathBuf,
    env: Vec<(OsString, OsString)>,
    child_env: rgit_fs::spawn::ChildEnv,
    advisor: Advisor,
    warned: std::cell::Cell<bool>,
    notices: Option<Notices>,
    output: Option<Output>,
}

impl Hooks {
    /// Hooks configured in `config`, the hook directory `dir`, run in
    /// `run_dir` (absolute) with the extra environment `env`.
    ///
    /// Warnings about the configuration and advice hints go to `notices`
    /// when git prints them (the first ones while reading `config`, here);
    /// `None` drops them. The output of the hooks themselves is dropped
    /// unless [`Hooks::with_output`] says where it goes.
    pub fn new(
        config: &ConfigSet,
        dir: Option<HookDir>,
        run_dir: PathBuf,
        env: Vec<(OsString, OsString)>,
        advisor: Advisor,
        notices: Option<Notices>,
    ) -> Hooks {
        let mut hooks = Hooks {
            config: HookConfig::default(),
            dir,
            run_dir,
            env,
            child_env: rgit_fs::spawn::ChildEnv::inherit(),
            advisor,
            warned: std::cell::Cell::new(false),
            notices,
            output: None,
        };
        hooks.config = HookConfig::read(config, &|t| hooks.warn(t));
        hooks
    }

    /// Send the output of the hooks to `output` instead of dropping it.
    #[must_use]
    pub fn with_output(mut self, output: Output) -> Hooks {
        self.output = Some(output);
        self
    }

    /// Start the hooks from the environment `env` instead of the one of
    /// the process (a library passes the environment of its repository
    /// handle); the variables given to [`Hooks::new`] and
    /// [`RunOptions::env`] are set on top of it.
    ///
    /// ```
    /// use rgit_fs::spawn::ChildEnv;
    /// # let config = rgit_config::ConfigSet::new();
    /// let mut env = ChildEnv::empty();
    /// env.set("PATH", "/usr/bin:/bin");
    /// let hooks = rgit_hook::Hooks::new(
    ///     &config,
    ///     None,
    ///     std::env::temp_dir(),
    ///     Vec::new(),
    ///     rgit_messages::Advisor::default(),
    ///     None,
    /// )
    /// .with_child_env(env);
    /// assert!(!hooks.exists("pre-commit"));
    /// ```
    #[must_use]
    pub fn with_child_env(mut self, env: rgit_fs::spawn::ChildEnv) -> Hooks {
        self.child_env = env;
        self
    }

    /// Pass `warning: <text>` to the notice sink.
    fn warn(&self, text: &str) {
        if let Some(n) = &self.notices {
            n(Notice::Warning(text));
        }
    }

    /// The directory hooks run in.
    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    /// Fatal configuration errors, and the configuration warnings (once).
    fn check(&self) -> Result<(), String> {
        self.config.check()?;
        if !self.warned.replace(true) {
            self.config.warn_misplaced_jobs(&|t| self.warn(t));
        }
        Ok(())
    }

    /// The hook file for `event` in the hook directory, if it exists:
    /// `(shown, absolute, executable)`.
    fn hookdir_file(&self, event: &str) -> Option<(PathBuf, PathBuf, bool)> {
        let dir = self.dir.as_ref()?;
        let path = dir.path.join(event);
        std::fs::metadata(&path).ok()?;
        let exec = is_executable(&path);
        Some((rgit_fs::path::join(&dir.shown, event), path, exec))
    }

    fn advise_ignored(&self, shown: &Path) {
        if self.advisor.enabled(Advice::IgnoredHook).unwrap_or(false) {
            let text = msg::ignored_hook(&shown.to_string_lossy());
            if let Some(n) = &self.notices {
                n(Notice::Hint(&self.advisor.hint(&text)));
            }
        }
    }

    /// The hooks that run for `event`, in order. Prints the
    /// `advice.ignoredHook` hint for a hook file that is not executable.
    pub fn find(&self, event: &str) -> Result<Vec<Hook>, String> {
        self.check()?;
        let mut out = Vec::new();
        let event_off = self.config.event_disabled(event);
        for name in self.config.events.get(event).into_iter().flatten() {
            let n = &self.config.named[name];
            if n.enabled == Some(false) {
                if n.command.is_none() {
                    self.warn(&msg::disabled_without_command(name));
                }
                continue;
            }
            if event_off {
                continue;
            }
            if name == event && !is_known(event) {
                self.warn(&msg::same_as_event(name));
            }
            let Some((command, _)) = &n.command else {
                continue;
            };
            out.push(Hook {
                source: Source::Configured {
                    name: name.clone(),
                    command: command.clone(),
                },
                parallel: n.parallel == Some(true),
            });
        }
        if let Some((shown, path, exec)) = self.hookdir_file(event) {
            if exec {
                out.push(Hook {
                    source: Source::HookDir { shown, path },
                    parallel: true,
                });
            } else {
                self.advise_ignored(&shown);
            }
        }
        Ok(out)
    }

    /// Whether a hook would run for `event` (no messages).
    pub fn exists(&self, event: &str) -> bool {
        let configured = !self.config.event_disabled(event)
            && self
                .config
                .events
                .get(event)
                .into_iter()
                .flatten()
                .any(|name| {
                    let n = &self.config.named[name];
                    n.enabled != Some(false) && n.command.is_some()
                });
        configured || self.hookdir_file(event).is_some_and(|(_, _, x)| x)
    }

    /// The lines of `git hook list <event>`.
    pub fn list(&self, event: &str) -> Result<Vec<Listed>, String> {
        self.check()?;
        let mut out = Vec::new();
        let event_off = self.config.event_disabled(event);
        for name in self.config.events.get(event).into_iter().flatten() {
            let n = &self.config.named[name];
            if n.enabled == Some(false) && n.command.is_none() {
                self.warn(&msg::disabled_without_command(name));
            }
            let state = if event_off {
                State::EventDisabled
            } else if n.enabled == Some(false) {
                State::Disabled
            } else {
                State::Enabled
            };
            out.push(Listed {
                name: Some(name.clone()),
                scope: n.command.as_ref().map(|c| c.1).or(n.event_scope),
                state,
            });
        }
        if let Some((shown, _, exec)) = self.hookdir_file(event) {
            if exec {
                out.push(Listed {
                    name: None,
                    scope: None,
                    state: State::Enabled,
                });
            } else {
                self.advise_ignored(&shown);
            }
        }
        Ok(out)
    }

    /// Runs the hooks of `event`. `Err` is a fatal error (configuration,
    /// `-j` value).
    pub fn run(&self, event: &str, opts: &RunOptions<'_>) -> Result<Outcome, String> {
        if let Some(j) = opts.jobs {
            if j < -1 {
                return Err(msg::invalid_jobs_flag(j));
            }
        }
        // Like git, the job settings are checked (and warned about) even
        // when no hook runs.
        let configured_jobs = self.config.jobs_for(event, &|t| self.warn(t));
        let hooks = self.find(event)?;
        if hooks.is_empty() {
            let found = self.config.events.get(event).is_some_and(|l| !l.is_empty());
            return Ok(Outcome {
                found,
                ran: 0,
                code: 0,
            });
        }
        let configured = || {
            hooks.iter().filter_map(|h| match &h.source {
                Source::Configured { name, .. } => Some((name, h.parallel)),
                Source::HookDir { .. } => None,
            })
        };
        let jobs = match opts.jobs.filter(|&j| j != 0) {
            Some(j) => {
                let n = if j == -1 { cpus() } else { j as usize };
                if n > 1 {
                    // Every configured hook of the event, enabled or not.
                    for name in self.config.events.get(event).into_iter().flatten() {
                        if self.config.named[name].parallel != Some(true) {
                            self.warn(&msg::not_marked_parallel(name, &j.to_string()));
                        }
                    }
                }
                n
            }
            None => match configured_jobs {
                Some(n) if configured().all(|(_, p)| p) => n,
                _ => 1,
            },
        };
        let piped = jobs > 1;
        let width = if SERIAL_ONLY.contains(&event) {
            1
        } else {
            jobs
        };
        if let Some(before) = self.output.as_ref().and_then(|o| o.before.as_ref()) {
            before();
        }
        let _sigpipe = SigpipeIgnored::new();
        rgit_trace::trace2::region_enter("hook", event, Some(&format!("max:{width}")), false);
        let mut code = 0;
        let mut running: VecDeque<Running> = VecDeque::new();
        for hook in &hooks {
            while running.len() >= width {
                if let Some(r) = running.pop_front() {
                    code |= r.finish(self.output.as_ref());
                }
            }
            match self.start(event, hook, opts, piped) {
                Ok(r) => running.push_back(r),
                Err(c) => code |= c,
            }
        }
        while let Some(r) = running.pop_front() {
            code |= r.finish(self.output.as_ref());
        }
        rgit_trace::trace2::region_leave();
        Ok(Outcome {
            found: true,
            ran: hooks.len(),
            code,
        })
    }

    fn start(
        &self,
        event: &str,
        hook: &Hook,
        opts: &RunOptions<'_>,
        piped: bool,
    ) -> Result<Running, i32> {
        let use_shell = matches!(hook.source, Source::Configured { .. });
        let (mut cmd, shown) = match &hook.source {
            Source::Configured { command, .. } => {
                let args: Vec<&std::ffi::OsStr> =
                    opts.args.iter().map(OsString::as_os_str).collect();
                (
                    rgit_ident::editor::shell_command(command, &args),
                    command.clone(),
                )
            }
            Source::HookDir { shown, path } => {
                // Git for Windows cannot start a hook file that is neither
                // a program nor has a `#!` line.
                #[cfg(windows)]
                if !is_startable_on_windows(path) {
                    if let Some(o) = &self.output {
                        o.line(&format!(
                            "error: cannot spawn {}: No such file or directory",
                            shown.to_string_lossy()
                        ));
                    }
                    return Err(1);
                }
                // A relative name is relative to the directory the hook
                // runs in; scripts see it as `$0`.
                let mut c = rgit_fs::spawn::command_in(
                    if rgit_fs::path::is_absolute(shown) {
                        path
                    } else {
                        shown
                    },
                    Some(self.run_dir.as_ref()),
                );
                c.args(&opts.args);
                (c, shown.to_string_lossy().into_owned())
            }
        };
        cmd.current_dir(&self.run_dir);
        self.child_env.apply(&mut cmd);
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.envs(opts.env.iter().map(|(k, v)| (k, v)));
        let data = match opts.stdin {
            Input::Null => {
                cmd.stdin(Stdio::null());
                None
            }
            Input::Data(d) => {
                cmd.stdin(Stdio::piped());
                Some(d.to_vec())
            }
            Input::File(p) => {
                match std::fs::File::open(p) {
                    Ok(f) => cmd.stdin(f),
                    Err(_) => cmd.stdin(Stdio::null()),
                };
                None
            }
        };
        let mut reader = None;
        let direct = self.output.as_ref().and_then(|o| o.direct.as_ref());
        match (&self.output, direct) {
            (None, _) => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
            (Some(_), Some(direct)) if !piped => {
                if !opts.separate_stdout {
                    cmd.stdout(direct());
                }
            }
            (Some(_), _) => match std::io::pipe() {
                Ok((r, w)) => {
                    if let Ok(w2) = w.try_clone() {
                        cmd.stdout(w2);
                    }
                    cmd.stderr(w);
                    reader = Some(r);
                }
                Err(_) => {
                    match direct {
                        Some(direct) => cmd.stdout(direct()),
                        None => cmd.stdout(Stdio::null()).stderr(Stdio::null()),
                    };
                }
            },
        }
        let traced = if rgit_trace::trace2::enabled() {
            let mut argv = vec![shown.clone()];
            argv.extend(opts.args.iter().map(|a| a.to_string_lossy().into_owned()));
            rgit_trace::trace2::child_start(
                rgit_trace::trace2::ChildInfo {
                    class: "hook",
                    hook: Some(event),
                    use_shell,
                    cd: None,
                },
                &argv,
            )
        } else {
            None
        };
        let spawned = cmd.spawn();
        // The command holds the write end of the output pipe.
        drop(cmd);
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                if let Some(t) = traced {
                    t.exit(-1, -1);
                }
                if let Some(o) = &self.output {
                    o.line(&msg::cannot_exec(&shown, &strerror(&e)));
                }
                return Err(1);
            }
        };
        let feeder = match (data, child.stdin.take()) {
            (Some(d), Some(mut w)) => Some(std::thread::spawn(move || {
                let _ = w.write_all(&d);
            })),
            _ => None,
        };
        let output = reader.map(|mut r| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = r.read_to_end(&mut buf);
                buf
            })
        });
        Ok(Running {
            child,
            shown,
            feeder,
            output,
            traced,
        })
    }
}

/// A started hook.
struct Running {
    child: Child,
    #[cfg_attr(not(unix), allow(dead_code))]
    shown: String,
    feeder: Option<JoinHandle<()>>,
    output: Option<JoinHandle<Vec<u8>>>,
    traced: Option<rgit_trace::trace2::ChildTrace>,
}

impl Running {
    /// Waits for the hook, passes on its collected output, and returns
    /// its exit code.
    fn finish(mut self, out: Option<&Output>) -> i32 {
        let status = self.child.wait();
        if let Some(t) = self.traced.take() {
            match &status {
                Ok(s) => t.exit_status(self.child.id(), *s),
                Err(_) => t.exit(i64::from(self.child.id()), -1),
            }
        }
        if let Some(f) = self.feeder.take() {
            let _ = f.join();
        }
        if let Some(o) = self.output.take() {
            if let (Ok(buf), Some(out)) = (o.join(), out) {
                out.write(&buf);
            }
        }
        match status {
            Ok(s) => match s.code() {
                Some(c) => c,
                None => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        if let Some(sig) = s.signal() {
                            if let Some(out) = out {
                                out.line(&msg::died_of_signal(&self.shown, sig));
                            }
                            return 128 + sig;
                        }
                    }
                    1
                }
            },
            Err(_) => 1,
        }
    }
}

/// Windows: whether the hook file is a program (`MZ`), a batch file, or
/// starts with `#!`.
#[cfg(windows)]
fn is_startable_on_windows(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 2];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    let head = if n == 2 { head } else { [0, 0] };
    let batch = path
        .extension()
        .is_some_and(|e| ["bat", "cmd"].iter().any(|x| e.eq_ignore_ascii_case(x)));
    batch || head == *b"MZ" || head == *b"#!"
}

/// A command that runs the hook file `path` (scripts too, on Windows: see
/// [`rgit_fs::spawn`]).
pub fn file_command(path: &Path) -> Command {
    rgit_fs::spawn::command(path)
}

/// The system's description of an I/O error, without Rust's
/// " (os error N)" suffix.
fn strerror(e: &std::io::Error) -> String {
    rgit_fs::messages::strerror(e)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated string that outlives the call.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Ignores SIGPIPE while hooks run, so that a hook that does not read its
/// input cannot kill us while we write it; restores the old action on drop.
struct SigpipeIgnored {
    #[cfg(unix)]
    old: libc::sighandler_t,
}

impl SigpipeIgnored {
    fn new() -> Self {
        #[cfg(unix)]
        {
            // SAFETY: changing the disposition of SIGPIPE has no
            // memory-safety impact; the previous value is restored on drop.
            let old = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
            SigpipeIgnored { old }
        }
        #[cfg(not(unix))]
        SigpipeIgnored {}
    }
}

impl Drop for SigpipeIgnored {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: see `SigpipeIgnored::new`.
        unsafe {
            libc::signal(libc::SIGPIPE, self.old);
        }
    }
}

#[cfg(test)]
mod tests;
