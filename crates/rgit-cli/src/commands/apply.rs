// SPDX-License-Identifier: MIT
//! `git apply` (Documentation/git-apply.adoc): apply patches to the work
//! tree and/or the index. Parsing and hunk matching live in `rgit-apply`;
//! this file reads the inputs, checks every patch against the files, and
//! writes the results.
//!
//! Behaviour determined against the reference git (spec gaps, issue #149):
//!
//! - Every input file is parsed, checked and written on its own; the first
//!   input that fails stops the command. The index is written once at the
//!   end, and only when nothing failed.
//! - Within one input, all patches are checked before anything is written.
//!   Writing removes files (deletions, rename sources) first and creates
//!   or updates files afterwards, in patch order.
//! - A patch that modifies or deletes a path changed by an earlier patch
//!   of the same input works on that result; renames and copies always
//!   read the original file. A path renamed away or deleted earlier cannot
//!   be modified again.
//! - A new file may take the place of a file that the input deletes or
//!   renames away.
//! - `-R` reverses each patch and also their order.
//! - From a subdirectory, traditional patches are relative to it, git
//!   patches to the top; git patches outside the subdirectory are skipped.
//! - `--include`/`--exclude` match the whole path with `*` matching `/`;
//!   the first matching pattern decides.
//! - `--reject` implies `--verbose` (unless `--quiet`).
//! - `--build-fake-ancestor` writes the index file and applies nothing.
//!
//! Binary patches (`GIT binary patch`, literal and delta) are applied
//! when the preimage has the object id of the `index` line, and so must
//! the result; without data the new blob must be in the repository.
//!
//! `--3way` merges from the preimage blob of the `index` line (labels
//! `ours`/`theirs`, `merge.conflictStyle`, `--ours`/`--theirs`/`--union`),
//! leaving conflicts in index stages 1-3; without the blob, and for
//! created or deleted files, the patch is applied directly.
//!
//! Whitespace errors of added lines (`core.whitespace`, the `whitespace`
//! attribute) are reported, fixed or fatal as `--whitespace` /
//! `apply.whitespace` say; `--ignore-space-change` /
//! `apply.ignoreWhitespace=change` match context lines regardless of the
//! amount of whitespace.
//!
//! Submodules (gitlinks) are `Subproject commit <id>` texts: the preimage
//! comes from the index (else the submodule's `HEAD`), the result goes
//! into the index; their directories are only removed when empty.
//! `--inaccurate-eof` drops the final line feed of the last lines of the
//! last hunk.

use std::cell::OnceCell;
use std::io::{Read, Write};
use std::rc::Rc;

use rgit_apply::{ApplyOptions, ParseOptions};
use rgit_porcelain::apply::WsAction;
use rgit_porcelain::apply::session::{self, Session, Settings};
use rgit_progress::callback::Sink;

use crate::messages::apply as msg;
use crate::prelude::*;
use crate::repository::Repo;

/// The command's [`session::Host`]: messages to standard error, the
/// statistics to standard output, the repository's content filters.
struct Host<'a> {
    repo: Option<&'a Repo>,
    converter: OnceCell<Option<Rc<crate::convert::Converter>>>,
    sink: Sink,
}

impl Host<'_> {
    fn converter(&self) -> Option<&crate::convert::Converter> {
        self.converter
            .get_or_init(|| self.repo.and_then(|r| r.converter().ok()))
            .as_deref()
    }
}

impl session::Host for Host<'_> {
    fn repo(&self) -> Option<&rgit_porcelain::Repo> {
        self.repo.map(|r| &***r)
    }

    fn out(&self, text: &[u8]) {
        let _ = rgit_fs::stdio::stdout().write_all(text);
    }

    fn err(&self, text: &str) {
        eprintln!("{text}");
    }

    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Option<Vec<u8>> {
        match self.converter() {
            Some(conv) => conv.to_git(path, data, rgit_convert::Options::QUIET).ok(),
            None => Some(data),
        }
    }

    fn to_worktree(&self, path: &[u8], id: &rgit_hash::ObjectId, data: Vec<u8>) -> Vec<u8> {
        match self.converter() {
            Some(conv) => conv.to_worktree(path, id, data),
            None => data,
        }
    }

    fn attr(&self, path: &[u8], name: &[u8]) -> rgit_attr::State {
        match self.converter() {
            Some(conv) => conv.attr(path, name),
            None => rgit_attr::State::Unspecified,
        }
    }

    fn expand_sparse(&self, path: &[u8]) {
        crate::sparse_index::expand_for_path(path);
    }

    fn sink(&self) -> &Sink {
        &self.sink
    }
}

/// Normalizes `--directory`: `.` and empty components dropped, `..`
/// resolved; `None` when it climbs above the start.
fn normalize_directory(d: &str) -> Option<Vec<u8>> {
    let mut parts: Vec<&str> = Vec::new();
    for c in d.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    let mut out = parts.join("/").into_bytes();
    if !out.is_empty() {
        out.push(b'/');
    }
    Some(out)
}


pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let stat = Cell::new(false);
    let numstat = Cell::new(false);
    let summary = Cell::new(false);
    let check = Cell::new(false);
    let index = Cell::new(false);
    let cached = Cell::new(false);
    let ita = Cell::new(false);
    let unsafe_paths = Cell::new(false);
    let force_apply = Cell::new(false);
    let no_add = Cell::new(false);
    let threeway = Cell::new(false);
    let conflict_style = Cell::new(0);
    let fake_ancestor: RefCell<Option<String>> = RefCell::new(None);
    let nul = Cell::new(false);
    let context = Cell::new(u64::MAX);
    let whitespace: RefCell<Option<String>> = RefCell::new(None);
    let ignore_ws = Cell::new(false);
    let reverse = Cell::new(false);
    let unidiff_zero = Cell::new(false);
    let reject = Cell::new(false);
    let overlap = Cell::new(false);
    let verbose = Cell::new(0);
    let quiet = Cell::new(0);
    let inaccurate_eof = Cell::new(false);
    let recount = Cell::new(false);
    let directory: RefCell<Option<String>> = RefCell::new(None);
    let allow_empty = Cell::new(false);
    let filters: RefCell<Vec<(bool, String)>> = RefCell::new(Vec::new());
    let p_value: Cell<Option<usize>> = Cell::new(None);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::callback(None, "exclude", Some("path"), msg::HELP_EXCLUDE, |v, _| {
                filters
                    .borrow_mut()
                    .push((false, v.unwrap_or_default().to_string()));
                Ok(())
            })
            .noneg(),
            Opt::callback(None, "include", Some("path"), msg::HELP_INCLUDE, |v, _| {
                filters
                    .borrow_mut()
                    .push((true, v.unwrap_or_default().to_string()));
                Ok(())
            })
            .noneg(),
            Opt::callback('p', None, Some("num"), msg::HELP_P, |v, _| {
                let arg = v.unwrap_or_default();
                match arg.parse::<usize>() {
                    Ok(n) if arg.bytes().all(|b| b.is_ascii_digit()) => {
                        p_value.set(Some(n));
                        Ok(())
                    }
                    _ => Err(CallbackError::Fatal(msg::bad_p_value(arg))),
                }
            }),
            Opt::flag(None, "no-add", &no_add, msg::HELP_NO_ADD).noneg(),
            Opt::callback(None, "add", None, msg::HELP_ADD, |_, _| {
                no_add.set(false);
                Ok(())
            })
            .noarg()
            .noneg(),
            Opt::flag(None, "stat", &stat, msg::HELP_STAT),
            Opt::flag(None, "numstat", &numstat, msg::HELP_NUMSTAT),
            Opt::flag(None, "summary", &summary, msg::HELP_SUMMARY),
            Opt::flag(None, "check", &check, msg::HELP_CHECK),
            Opt::flag(None, "index", &index, msg::HELP_INDEX),
            Opt::flag('N', "intent-to-add", &ita, msg::HELP_ITA),
            Opt::flag(None, "cached", &cached, msg::HELP_CACHED),
            Opt::flag(None, "unsafe-paths", &unsafe_paths, msg::HELP_UNSAFE),
            Opt::flag(None, "apply", &force_apply, msg::HELP_APPLY),
            Opt::flag('3', "3way", &threeway, msg::HELP_3WAY),
            Opt::set_int(None, "ours", &conflict_style, msg::HELP_OURS, 1).noneg(),
            Opt::set_int(None, "theirs", &conflict_style, msg::HELP_THEIRS, 2).noneg(),
            Opt::set_int(None, "union", &conflict_style, msg::HELP_UNION, 3).noneg(),
            Opt::filename(None, "build-fake-ancestor", &fake_ancestor, msg::HELP_FAKE_ANCESTOR),
            Opt::flag('z', None, &nul, msg::HELP_Z),
            Opt::unsigned('C', None, &context, msg::HELP_C),
            Opt::string(None, "whitespace", &whitespace, "action", msg::HELP_WHITESPACE),
            Opt::flag(None, "ignore-space-change", &ignore_ws, msg::HELP_IGNORE_WS),
            Opt::flag(None, "ignore-whitespace", &ignore_ws, msg::HELP_IGNORE_WS),
            Opt::flag('R', "reverse", &reverse, msg::HELP_REVERSE),
            Opt::flag(None, "unidiff-zero", &unidiff_zero, msg::HELP_UNIDIFF_ZERO),
            Opt::flag(None, "reject", &reject, msg::HELP_REJECT),
            Opt::flag(None, "allow-overlap", &overlap, msg::HELP_OVERLAP),
            Opt::verbose(&verbose, msg::HELP_VERBOSE),
            Opt::quiet(&quiet, msg::HELP_QUIET),
            Opt::flag(None, "inaccurate-eof", &inaccurate_eof, msg::HELP_INACCURATE_EOF),
            Opt::flag(None, "recount", &recount, msg::HELP_RECOUNT),
            Opt::string(None, "directory", &directory, "root", msg::HELP_DIRECTORY),
            Opt::flag(None, "allow-empty", &allow_empty, msg::HELP_ALLOW_EMPTY),
            // Old options, accepted and ignored.
            Opt::noop(None, "binary"),
            Opt::noop(None, "allow-binary-replacement"),
        ],
    );
    let args = parser.parse(argv)?.args;
    drop(parser);

    let mut root_dir = Vec::new();
    if let Some(d) = directory.borrow().as_deref() {
        root_dir = normalize_directory(d).ok_or_else(|| Die::Error(msg::bad_directory(d), 129))?;
    }
    if let Some(ws) = whitespace.borrow().as_deref() {
        if !matches!(ws, "nowarn" | "warn" | "fix" | "error" | "error-all" | "strip") {
            return Err(Die::Error(msg::bad_whitespace(ws), 129));
        }
    }
    if reject.get() && threeway.get() {
        return Err(Die::Error(msg::REJECT_AND_3WAY.into(), 128));
    }
    if conflict_style.get() != 0 && !threeway.get() {
        return Err(Die::Fatal(msg::OURS_NEEDS_3WAY.into()));
    }

    let repo = Repo::open_gently(ctx)?;
    let in_worktree = repo
        .as_ref()
        .is_some_and(|r| r.setup.work_tree.is_some() && !r.setup.is_inside_git_dir());
    let (index_wanted, cached_wanted) = (
        index.get() || cached.get() || threeway.get(),
        cached.get(),
    );
    if index_wanted && repo.is_none() {
        let opt = if cached_wanted { "--cached" } else { "--index" };
        return Err(Die::Error(msg::outside_repository(opt), 128));
    }
    let loaded;
    let config = match &repo {
        Some(r) => &r.config,
        None => {
            loaded = crate::repo_objects::load_config(ctx, None)?;
            &loaded
        }
    };
    let cfg_bool = |k: &str, d: bool| config.bool(k).ok().flatten().unwrap_or(d);
    let quote_path = cfg_bool("core.quotepath", true);
    let file_mode = cfg_bool("core.filemode", true);
    let symlinks = cfg_bool("core.symlinks", true);

    // `--whitespace`, else `apply.whitespace`; without either, warnings
    // only when the patch is applied.
    let applies = force_apply.get()
        || !(stat.get()
            || numstat.get()
            || summary.get()
            || check.get()
            || fake_ancestor.borrow().is_some());
    let ws_action = match whitespace.borrow().as_deref() {
        Some(v) => WsAction::parse(v).expect("checked"),
        None => match config.string("apply.whitespace").ok().flatten() {
            Some(v) => {
                let v = v.to_string();
                WsAction::parse(&v).ok_or_else(|| Die::Error(msg::bad_whitespace(&v), 128))?
            }
            None if applies => WsAction::Warn,
            None => WsAction::NoWarn,
        },
    };
    let ignore_ws_config = match config.string("apply.ignorewhitespace").ok().flatten() {
        Some(v) => match v.to_string().as_str() {
            "change" => true,
            "no" | "none" | "never" | "false" => false,
            other => return Err(Die::Error(msg::bad_ignore_whitespace(other), 128)),
        },
        None => false,
    };

    let quiet_v = quiet.get() > 0;
    let mut settings = Settings {
        stat: stat.get(),
        numstat: numstat.get(),
        summary: summary.get(),
        check: check.get(),
        index: (index.get() || threeway.get()) && !cached.get(),
        cached: cached.get(),
        ita: ita.get() && !index_wanted && in_worktree,
        unsafe_paths: unsafe_paths.get(),
        apply: true,
        no_add: no_add.get(),
        reverse: reverse.get(),
        reject: reject.get(),
        write_rej: reject.get(),
        verbose: !quiet_v && (verbose.get() > 0 || reject.get()),
        quiet: quiet_v,
        allow_empty: allow_empty.get(),
        nul: nul.get(),
        match_opts: ApplyOptions {
            min_context: usize::try_from(context.get()).unwrap_or(usize::MAX),
            unidiff_zero: unidiff_zero.get(),
            allow_overlap: overlap.get(),
            ignore_whitespace: ignore_ws.get() || ignore_ws_config,
        },
        filters: filters.take(),
        fake_ancestor: fake_ancestor.take(),
        quote_path,
        file_mode,
        symlinks,
        threeway: threeway.get(),
        favor: match conflict_style.get() {
            1 => rgit_diff::merge::Favor::Ours,
            2 => rgit_diff::merge::Favor::Theirs,
            3 => rgit_diff::merge::Favor::Union,
            _ => rgit_diff::merge::Favor::None,
        },
        conflict_style: config
            .string("merge.conflictstyle")
            .ok()
            .flatten()
            .and_then(|v| rgit_diff::merge::ConflictStyle::from_name(&v.to_string()))
            .unwrap_or_default(),
        ws_action,
        inaccurate_eof: inaccurate_eof.get(),
        ws_rule: config
            .string("core.whitespace")
            .ok()
            .flatten()
            .and_then(|v| rgit_diff::ws_rule::WsRule::parse(&v.to_string()).ok())
            .unwrap_or_default(),
        paths: crate::index_config::path_options(),
    };
    settings.apply = force_apply.get()
        || !(settings.stat
            || settings.numstat
            || settings.summary
            || settings.check
            || settings.fake_ancestor.is_some());

    let original_cwd = match &repo {
        Some(r) => r.setup.original_cwd.clone(),
        None => rgit_fs::path::current_dir().unwrap_or_default(),
    };
    let (root, prefix) = match &repo {
        Some(r) if in_worktree => (r.work_tree()?, r.prefix()),
        _ => (original_cwd.clone(), Vec::new()),
    };

    // The index, locked when it may be written.
    let writes_index = settings.apply && (index_wanted || settings.ita);
    // --build-fake-ancestor takes the blobs of patches without index lines
    // (pure renames and mode changes) from the index.
    // Submodules take their commit from the index in every mode.
    let needs_index = repo.is_some();
    let mut lock = None;
    let mut index_data = None;
    let mut checker = None;
    let mut index_mtime = None;
    if let (true, Some(r)) = (needs_index, &repo) {
        if writes_index {
            let path = r.setup.cwd.join(r.index_path());
            lock = Some(
                rgit_fs::LockFile::acquire(&path, &r.index_lock_options()).map_err(|e| {
                    if let Some(w) = e.warning() {
                        eprintln!("warning: {w}");
                    }
                    Die::Fatal(e.to_string())
                })?,
            );
        }
        let wanted = index_wanted
            || settings.ita
            || !settings.file_mode
            || settings.fake_ancestor.is_some();
        match r.read_index() {
            Ok((idx, mtime)) => {
                index_data = Some(idx);
                index_mtime = mtime;
                if in_worktree {
                    checker = Some(r.checker(mtime)?);
                }
            }
            Err(e) if wanted => return Err(e),
            Err(_) => {}
        }
    }

    let parse_prefix = prefix.clone();
    let host = Host {
        repo: repo.as_ref(),
        converter: OnceCell::new(),
        sink: crate::callbacks::stderr_sink(),
    };
    let parse_opts = ParseOptions {
        p_value: p_value.get().unwrap_or(1),
        p_explicit: p_value.get().is_some(),
        root: root_dir,
        recount: recount.get(),
        prefix: parse_prefix,
        names_from_top: false,
    };
    let mut state = Session::new(&settings, &host, root, prefix, parse_opts);
    state.index = index_data;
    state.checker = checker;
    state.index_mtime = index_mtime;

    let inputs: Vec<String> = if args.is_empty() {
        vec!["-".to_string()]
    } else {
        args
    };
    let mut code = 0;
    for arg in &inputs {
        let (data, source) = if arg == "-" {
            let mut d = Vec::new();
            std::io::stdin()
                .take(rgit_apply::MAX_PATCH_SIZE as u64 + 1)
                .read_to_end(&mut d)
                .map_err(|e| Die::Error(crate::global::strerror(&e), 128))?;
            if d.len() > rgit_apply::MAX_PATCH_SIZE {
                return Err(Die::Error(rgit_apply::messages::PATCH_TOO_LARGE.into(), 128));
            }
            (d, "<stdin>".to_string())
        } else {
            let path = original_cwd.join(arg);
            let d = std::fs::read(&path).map_err(|e| {
                Die::Error(msg::cannot_open(arg, &crate::global::strerror(&e)), 128)
            })?;
            if d.len() > rgit_apply::MAX_PATCH_SIZE {
                return Err(Die::Error(rgit_apply::messages::PATCH_TOO_LARGE.into(), 128));
            }
            (d, arg.clone())
        };
        match state.input(&data, &source) {
            Ok(c) => code |= c,
            Err(session::Error::Exit(c)) => return Ok(c),
            Err(session::Error::Error(m) | session::Error::Input(m)) => {
                return Err(Die::Error(m, 128));
            }
            Err(session::Error::Fatal(m)) => return Err(Die::Fatal(m)),
        }
        if code != 0 {
            return Ok(code);
        }
    }
    if let (Some(mut lock), Some(index), true) = (lock, &mut state.index, state.index_changed) {
        let r = repo.as_ref().expect("lock implies repository");
        // Racily clean entries are written with size 0, as git does.
        if let (Some(reference), Some(checker)) = (state.index_mtime, &state.checker) {
            let _ = rgit_worktree::stat::smudge_racy_entries(index, reference, checker);
        }
        let opts = crate::index_config::write_options(&r.config, index)?;
        crate::sparse_index::write_locked(index, &mut lock, &opts)
            .and_then(|()| lock.commit())
            .map_err(|e| Die::Fatal(e.to_string()))?;
    }
    if state.conflicted && repo.is_some() && !settings.cached {
        // A three-way merge left conflicts: rerere records or replays.
        crate::rerere::auto(ctx, None)?;
    }
    let ws = if state.ws_summary_printed {
        128
    } else {
        state.ws_summary()
    };
    if ws != 0 {
        return Ok(ws);
    }
    Ok(code | i32::from(state.conflicted))
}
