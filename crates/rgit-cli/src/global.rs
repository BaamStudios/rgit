// SPDX-License-Identifier: MIT
//! Global options: `git [<global options>] <command> [<args>]`
//! (Documentation/git.adoc, OPTIONS). These are not parse-options options:
//! no abbreviation, and most take their value as the next word.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::context::Context;
use crate::messages as msg;
use crate::{Die, commands};

/// What to do after the global options.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Run a command; `argv[0]` is the command name.
    Run(Vec<String>),
    /// No command given.
    NoCommand,
    /// Done (e.g. `--exec-path` printed it).
    Exit(i32),
}

/// `--no-advice`, for advisors built where the [`Context`] is not at hand.
/// The command line owns the process, so this switch lives here and not in
/// `rgit_messages`.
static NO_ADVICE: AtomicBool = AtomicBool::new(false);

/// The advice settings of `config` and the process environment, off when
/// `--no-advice` was given (see [`NO_ADVICE`]).
pub fn advisor(config: &rgit_config::ConfigSet) -> Result<rgit_messages::Advisor, String> {
    let off = NO_ADVICE.load(Ordering::Relaxed);
    rgit_messages::Advisor::new(config, &rgit_config::SystemEnv::default(), off)
}

fn usage_error(text: &str) -> Die {
    Die::Output(rgit_options::Exit {
        code: rgit_options::EXIT_USAGE,
        stdout: String::new(),
        stderr: format!("{text}\n{}", msg::GIT_USAGE),
    })
}

/// `strerror`-style text of an I/O error (without Rust's "(os error N)").
pub fn strerror(e: &std::io::Error) -> String {
    rgit_messages::strerror(e)
}

/// Take the value of `--name=<v>` or `--name <v>`.
fn value_of(args: &[String], i: &mut usize, name: &str) -> Option<Option<String>> {
    let a = &args[*i];
    if a == name {
        *i += 1;
        return Some(args.get(*i).cloned());
    }
    a.strip_prefix(name)
        .and_then(|r| r.strip_prefix('='))
        .map(|v| Some(v.to_string()))
}

/// Parse the global options in `args` (everything after argv[0]).
pub fn parse(ctx: &mut Context, args: &[String]) -> Result<Action, Die> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !a.starts_with('-') {
            break;
        }
        match a {
            "-h" | "--help" => {
                let mut argv = vec!["help".to_string()];
                argv.extend(args[i + 1..].iter().cloned());
                return Ok(Action::Run(argv));
            }
            "-v" | "--version" => {
                let mut argv = vec!["version".to_string()];
                argv.extend(args[i + 1..].iter().cloned());
                return Ok(Action::Run(argv));
            }
            "-C" => {
                i += 1;
                let Some(dir) = args.get(i) else {
                    return Err(usage_error(&msg::no_directory_given("-C")));
                };
                if !dir.is_empty() {
                    std::env::set_current_dir(&*crate::argv::path(dir))
                        .map_err(|e| Die::Fatal(msg::cannot_change_to(dir, &strerror(&e))))?;
                }
            }
            "-c" => {
                i += 1;
                let Some(spec) = args.get(i) else {
                    return Err(usage_error(msg::C_EXPECTS_CONFIG));
                };
                let entry = match spec.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => (spec.clone(), None),
                };
                ctx.config_parameters.push(entry);
            }
            "--shallow-file" => {
                i += 1;
                let Some(file) = args.get(i) else {
                    return Err(usage_error(msg::NO_SHALLOW_FILE));
                };
                ctx.shallow_file = Some(file.clone());
            }
            "-p" | "--paginate" => ctx.paginate = Some(true),
            "-P" | "--no-pager" => ctx.paginate = Some(false),
            "--bare" => {
                ctx.bare = true;
                if ctx.git_dir.is_none() && std::env::var_os("GIT_DIR").is_none() {
                    let cwd = rgit_fs::path::current_dir()
                        .map_err(|e| Die::Fatal(crate::messages::cannot_get_cwd(&strerror(&e))))?;
                    ctx.git_dir = Some(cwd.to_string_lossy().into_owned());
                }
            }
            "--no-replace-objects" => {
                ctx.no_replace_objects = true;
                crate::replace_objects::disable();
            }
            "--no-lazy-fetch" => ctx.no_lazy_fetch = true,
            "--no-optional-locks" => ctx.no_optional_locks = true,
            "--no-advice" => {
                ctx.no_advice = true;
                NO_ADVICE.store(true, Ordering::Relaxed);
            }
            "--literal-pathspecs" => ctx.literal_pathspecs = true,
            "--glob-pathspecs" => ctx.glob_pathspecs = true,
            "--noglob-pathspecs" => ctx.noglob_pathspecs = true,
            "--icase-pathspecs" => ctx.icase_pathspecs = true,
            "--exec-path" => {
                println!("{}", ctx.exec_path.display());
                return Ok(Action::Exit(0));
            }
            // rgit only: write git-sh-setup and git-sh-i18n into the exec
            // path (or the given directory), see `shell_libs`.
            "--install-shell-libs" => {
                crate::shell_libs::install(&ctx.exec_path)?;
                return Ok(Action::Exit(0));
            }
            "--html-path" | "--man-path" | "--info-path" => {
                println!("{}", doc_path(&ctx.exec_path, a).display());
                return Ok(Action::Exit(0));
            }
            _ => {
                if let Some(p) = a.strip_prefix("--exec-path=") {
                    ctx.exec_path = p.into();
                    ctx.exec_path_overridden = true;
                } else if let Some(dir) = a.strip_prefix("--install-shell-libs=") {
                    crate::shell_libs::install(Path::new(dir))?;
                    return Ok(Action::Exit(0));
                } else if let Some(groups) = a.strip_prefix("--list-cmds=") {
                    list_cmds(ctx, groups)?;
                    return Ok(Action::Exit(0));
                } else if let Some(v) = value_of(args, &mut i, "--git-dir") {
                    let v = v.ok_or_else(|| usage_error(&msg::no_directory_given("--git-dir")))?;
                    ctx.git_dir = Some(v);
                } else if let Some(v) = value_of(args, &mut i, "--work-tree") {
                    let v =
                        v.ok_or_else(|| usage_error(&msg::no_directory_given("--work-tree")))?;
                    ctx.work_tree = Some(v);
                } else if let Some(v) = value_of(args, &mut i, "--namespace") {
                    ctx.namespace = Some(v.ok_or_else(|| usage_error(msg::NO_NAMESPACE))?);
                } else if let Some(v) = value_of(args, &mut i, "--attr-source") {
                    ctx.attr_source = Some(v.ok_or_else(|| usage_error(msg::NO_ATTR_SOURCE))?);
                } else if let Some(v) = value_of(args, &mut i, "--config-env") {
                    let spec = v.ok_or_else(|| usage_error(msg::NO_CONFIG_KEY))?;
                    let Some((key, var)) = spec.rsplit_once('=') else {
                        return Err(Die::Fatal(msg::invalid_config_format(&spec)));
                    };
                    if var.is_empty() {
                        return Err(Die::Fatal(msg::missing_env_name_for_config(key)));
                    }
                    let value = std::env::var(var)
                        .map_err(|_| Die::Fatal(msg::missing_env_for_config(var, key)))?;
                    ctx.config_parameters.push((key.to_string(), Some(value)));
                } else {
                    return Err(usage_error(&msg::unknown_option(a)));
                }
            }
        }
        i += 1;
    }
    if i >= args.len() {
        return Ok(Action::NoCommand);
    }
    Ok(Action::Run(args[i..].to_vec()))
}

/// rgit installs no HTML/man/info pages; report where they would live
/// relative to the installation prefix.
pub fn doc_path(exec_path: &Path, which: &str) -> std::path::PathBuf {
    let prefix = exec_path.parent().unwrap_or(exec_path);
    match which {
        "--html-path" => prefix.join("share/doc/rgit"),
        "--man-path" => prefix.join("share/man"),
        _ => prefix.join("share/info"),
    }
}

/// `--list-cmds=<group>[,<group>...]`.
fn list_cmds(ctx: &Context, groups: &str) -> Result<(), Die> {
    use crate::cmdlist::{self, Category};
    // `parseopt` stands alone: the built-ins with option parsing (those
    // that answer `--git-completion-helper`), on one line.
    if groups.starts_with("parseopt") {
        if groups != "parseopt" {
            return Err(Die::Fatal(msg::unsupported_listing(groups)));
        }
        let mut out = String::new();
        for c in builtins().filter(|n| !cmdlist::NO_PARSEOPT.contains(n)) {
            out.push_str(c);
            out.push(' ');
        }
        print!("{out}");
        return Ok(());
    }
    let mut names: Vec<String> = Vec::new();
    let mut early = None;
    for g in groups.split(',').filter(|g| !g.is_empty()) {
        match g {
            "builtins" => names.extend(builtins().map(str::to_string)),
            "main" => {
                // `subtree` is contrib in git: listed only when installed.
                let installed = cmdlist::programs_in(&ctx.exec_path);
                names.extend(
                    cmdlist::main_commands(ctx)
                        .into_iter()
                        .filter(|n| n != "subtree" || installed.contains(n)),
                );
            }
            "others" => {
                let main = cmdlist::main_commands(ctx);
                names.extend(cmdlist::other_commands(ctx, &main));
            }
            "alias" | "config" => {
                if early.is_none() {
                    early = Some(crate::alias::EarlyConfig::load(ctx)?);
                }
                let Some(e) = &early else { continue };
                if g == "alias" {
                    names.extend(crate::alias::list(&e.config).into_iter().map(|(n, _)| n));
                    continue;
                }
                // `completion.commands` (the last value): commands to add,
                // or with `-` to leave out.
                let Some(v) = e
                    .config
                    .get("completion.commands")
                    .and_then(|v| v.value.as_ref())
                else {
                    continue;
                };
                for word in String::from_utf8_lossy(v).split_whitespace() {
                    match word.strip_prefix('-') {
                        Some(drop) => {
                            if let Some(i) = names.iter().position(|n| n == drop) {
                                names.swap_remove(i);
                            }
                        }
                        None => names.push(word.to_string()),
                    }
                }
            }
            "deprecated" => names.extend(cmdlist::DEPRECATED.iter().map(|s| s.to_string())),
            // The helpers (`<command>--<helper>`) are left out of what is
            // listed so far.
            "nohelpers" => {
                let mut i = 0;
                while i < names.len() {
                    if names[i].contains("--") {
                        names.swap_remove(i);
                    } else {
                        i += 1;
                    }
                }
            }
            _ => {
                let cat = g.strip_prefix("list-").unwrap_or(g);
                if cat == "complete" {
                    names.extend(cmdlist::COMPLETE.iter().map(|s| s.to_string()));
                    continue;
                }
                let found = Category::ALL_LISTED
                    .iter()
                    .chain([&Category::Guide])
                    .find(|c| g.starts_with("list-") && c.list_name() == cat);
                match found {
                    Some(c) => names.extend(cmdlist::in_category(*c).map(|e| e.name.to_string())),
                    None => return Err(Die::Fatal(msg::unsupported_listing(cat))),
                }
            }
        }
    }
    let mut out = String::new();
    for n in names {
        out.push_str(&n);
        out.push('\n');
    }
    print!("{out}");
    Ok(())
}

/// The built-in commands (`--list-cmds=builtins`).
fn builtins() -> impl Iterator<Item = &'static str> {
    use crate::cmdlist;
    commands::COMMANDS
        .iter()
        .map(|c| c.name)
        .filter(|n| !cmdlist::NOT_BUILTIN.contains(n) && !cmdlist::SCRIPTS.contains(n))
}

static FAILURE_AT_END: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Makes the command end with status 1 when it would end with 0: for an
/// error git reports in the middle of its work and then goes on.
pub fn exit_with_failure_at_end() {
    FAILURE_AT_END.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether [`exit_with_failure_at_end`] was called.
pub fn failure_at_end() -> bool {
    FAILURE_AT_END.load(std::sync::atomic::Ordering::Relaxed)
}
