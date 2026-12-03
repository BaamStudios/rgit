// SPDX-License-Identifier: MIT
//! `git filter-branch` (Documentation/git-filter-branch.adoc): rewrite the
//! commits of the branches named by the rev-list arguments through shell
//! filters.
//!
//! The walk is `rev-list --reverse --topo-order --parents
//! --simplify-merges` over the arguments (and the `--subdirectory-filter`
//! directory as path limiter). For every commit, in this order: the
//! environment (`GIT_COMMIT`, author and committer) is set and the env
//! filter runs; for the tree and index filters the commit's tree is read
//! into a temporary index (and, for the tree filter, checked out into
//! `<tempdir>/t`, after which every file there is taken over, whatever the
//! ignore rules say); the parent string (` -p <id>` per rewritten parent,
//! duplicates dropped) goes through the parent filter, the message
//! through the message filter, and the commit filter (by default `git
//! commit-tree "$@"`, with `--prune-empty` `git_commit_non_empty_tree
//! "$@"`) prints the id(s) the commit is rewritten to. The filters run in
//! one shell (see [`driver`]).
//!
//! Then each positive ref of the arguments is moved to the rewrite of its
//! commit (or deleted when the commit was dropped), the old value kept
//! under `refs/original/`; a ref whose commit was excluded by a path
//! limiter goes to the rewrite of its nearest included ancestor. With
//! `--tag-name-filter` tags pointing to rewritten commits are rewritten
//! (annotated tags as new tag objects, signatures stripped), with
//! `--state-branch` the mapping is kept on a branch. Formats and messages
//! follow the reference `git filter-branch` (observed behaviour, t7003,
//! t7008).

#[path = "filter_branch/driver.rs"]
mod driver;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use bstr::ByteSlice;
use rgit_hash::ObjectId;
use rgit_object::{Object, ObjectKind};

use crate::argv::CommandArgs as _;
use crate::messages::filter_branch as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;
use driver::{Filters, Reply, Shell, sq};

struct Options {
    filters: Filters,
    subdir: Option<String>,
    prune_empty: bool,
    original: String,
    tempdir: Option<String>,
    force: bool,
    state_branch: Option<String>,
    args: Vec<String>,
}

/// The options before the rev-list arguments; `Err(code)` after printing
/// the usage.
fn parse(argv: &[String]) -> Result<Options, i32> {
    let mut o = Options {
        filters: Filters::default(),
        subdir: None,
        prune_empty: false,
        original: "refs/original/".into(),
        tempdir: None,
        force: false,
        state_branch: None,
        args: Vec::new(),
    };
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        if !a.starts_with('-') {
            break;
        }
        i += 1;
        match a {
            "--" => break,
            "-f" | "--force" => o.force = true,
            "--prune-empty" => o.prune_empty = true,
            // Remapping to the ancestor always happens.
            "--remap-to-ancestor" => {}
            _ => {
                let Some(value) = argv.get(i).cloned() else {
                    eprint!("{}", msg::USAGE);
                    return Err(1);
                };
                let slot = match a {
                    "--setup" => &mut o.filters.setup,
                    "--subdirectory-filter" => &mut o.subdir,
                    "--env-filter" => &mut o.filters.env,
                    "--tree-filter" => &mut o.filters.tree,
                    "--index-filter" => &mut o.filters.index,
                    "--parent-filter" => &mut o.filters.parent,
                    "--msg-filter" => &mut o.filters.msg,
                    "--commit-filter" => &mut o.filters.commit,
                    "--tag-name-filter" => &mut o.filters.tag_name,
                    "--original" => {
                        o.original = value.trim_end_matches('/').to_string() + "/";
                        i += 1;
                        continue;
                    }
                    "-d" => &mut o.tempdir,
                    "--state-branch" => &mut o.state_branch,
                    _ => {
                        eprint!("{}", msg::USAGE);
                        return Err(1);
                    }
                };
                *slot = Some(value);
                i += 1;
            }
        }
    }
    o.args = argv[i..].to_vec();
    Ok(o)
}

/// The warning and its pause, unless squelched (`FILTER_BRANCH_SQUELCH_WARNING`,
/// or a run of git's test suite).
fn warn_and_wait() {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if set("FILTER_BRANCH_SQUELCH_WARNING") || set("GIT_TEST_DISALLOW_ABBREVIATED_OPTIONS") {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(msg::WARNING.as_bytes());
    let _ = out.flush();
    std::thread::sleep(std::time::Duration::from_secs(10));
    let _ = out.write_all(msg::PROCEEDING.as_bytes());
    let _ = out.flush();
}

/// Runs child rgit commands.
struct Runner {
    exe: PathBuf,
    env: Vec<(OsString, OsString)>,
    cwd: PathBuf,
    /// Author and committer variables to set (or unset) for the commands
    /// after the rewrite.
    idents: Vec<(&'static str, Option<OsString>)>,
}

/// The variables that carry the identities.
const IDENT_VARS: [&str; 6] = [
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

impl Runner {
    fn new(exe: &Path, env: Vec<(OsString, OsString)>, cwd: &Path) -> Runner {
        Runner {
            exe: exe.to_path_buf(),
            env,
            cwd: cwd.to_path_buf(),
            idents: Vec::new(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let _ = std::io::stdout().flush();
        let mut c = Command::new(&self.exe);
        c.raw_args(args)
            .current_dir(&self.cwd)
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        for (k, v) in &self.idents {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        c
    }

    /// The exit code; output goes to ours.
    fn status(&self, args: &[&str]) -> Result<i32, Die> {
        let s = self
            .command(args)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| Die::Fatal(e.to_string()))?;
        Ok(s.code().unwrap_or(128))
    }

    /// The exit code, without any output.
    fn quiet(&self, args: &[&str]) -> Result<i32, Die> {
        let s = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| Die::Fatal(e.to_string()))?;
        Ok(s.code().unwrap_or(128))
    }

    /// The exit code and standard output; `input` on standard input.
    fn capture(&self, args: &[&str], input: Option<&[u8]>, quiet_err: bool) -> Result<(i32, Vec<u8>), Die> {
        let mut c = self.command(args);
        c.stdout(Stdio::piped());
        c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
        if quiet_err {
            c.stderr(Stdio::null());
        }
        let mut child = c.spawn().map_err(|e| Die::Fatal(e.to_string()))?;
        if let Some(data) = input {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(data);
            }
        }
        let out = child.wait_with_output().map_err(|e| Die::Fatal(e.to_string()))?;
        Ok((out.status.code().unwrap_or(128), out.stdout))
    }

    /// `rev-parse -q --verify <name>`.
    fn verify(&self, name: &str) -> Result<Option<String>, Die> {
        let (code, out) = self.capture(&["rev-parse", "-q", "--verify", name], None, true)?;
        let s = String::from_utf8_lossy(&out).trim().to_string();
        Ok((code == 0 && !s.is_empty()).then_some(s))
    }
}

/// Removes the temporary directory when the run ends, however it ends.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn io_die(e: std::io::Error) -> Die {
    Die::Fatal(e.to_string())
}

/// `msg` on standard error and exit status `code`.
fn fail(m: &str, code: i32) -> Die {
    eprintln!("{m}");
    Die::Exit(code)
}

fn lines(out: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(out)
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Split an ident line `Name <email> date` into its parts; the date as
/// `@<seconds> <zone>`, how filters see it.
fn split_ident(raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let lt = raw.find_byte(b'<')?;
    let gt = lt + raw[lt..].find_byte(b'>')?;
    let name = raw[..lt].trim_end().to_vec();
    let email = raw[lt + 1..gt].to_vec();
    let mut date = b"@".to_vec();
    date.extend_from_slice(raw[gt + 1..].trim());
    Some((name, email, date))
}

/// The environment file the shell reads before the env filter.
fn env_script(commit: &ObjectId, author: Option<&[u8]>, committer: Option<&[u8]>) -> Vec<u8> {
    let mut s = format!("GIT_COMMIT={}\nexport GIT_COMMIT\n", commit.to_hex()).into_bytes();
    for (who, raw) in [("AUTHOR", author), ("COMMITTER", committer)] {
        match raw.and_then(split_ident) {
            Some((name, email, date)) => {
                for (k, v) in [("NAME", name), ("EMAIL", email), ("DATE", date)] {
                    s.extend_from_slice(format!("GIT_{who}_{k}=").as_bytes());
                    s.extend_from_slice(&sq(&v));
                    s.extend_from_slice(format!("\nexport GIT_{who}_{k}\n").as_bytes());
                }
            }
            None => s.extend_from_slice(
                format!("unset GIT_{who}_NAME GIT_{who}_EMAIL GIT_{who}_DATE\n").as_bytes(),
            ),
        }
    }
    s
}

/// Remove everything in `dir`.
fn clear_dir(dir: &Path) -> Result<(), Die> {
    for entry in std::fs::read_dir(dir).map_err(io_die)? {
        let entry = entry.map_err(io_die)?;
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let r = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        r.map_err(io_die)?;
    }
    Ok(())
}

/// The tag object `data` for `name` pointing to `commit`: the headers of
/// the original with the new object, type and name, the message without a
/// PGP signature. Whether a signature was removed.
fn rewrite_tag(data: &[u8], commit: &str, name: &str) -> (Vec<u8>, bool) {
    let (head, body) = match data.find(b"\n\n") {
        Some(p) => (&data[..p + 1], &data[p + 2..]),
        None => (data, &b""[..]),
    };
    let mut out = Vec::with_capacity(data.len());
    for line in head.lines_with_terminator() {
        if line.starts_with(b"object ") {
            out.extend_from_slice(format!("object {commit}\n").as_bytes());
        } else if line.starts_with(b"type ") {
            out.extend_from_slice(b"type commit\n");
        } else if line.starts_with(b"tag ") {
            out.extend_from_slice(format!("tag {name}\n").as_bytes());
        } else {
            out.extend_from_slice(line);
        }
    }
    out.push(b'\n');
    const SIG: &[u8] = b"-----BEGIN PGP SIGNATURE-----";
    let mut stripped = false;
    let mut pos = 0;
    let mut end = body.len();
    for line in body.lines_with_terminator() {
        if line.starts_with(SIG) {
            end = pos;
            stripped = true;
            break;
        }
        pos += line.len();
    }
    out.extend_from_slice(&body[..end]);
    (out, stripped)
}

/// The state of a run.
struct Rewrite<'a> {
    opts: &'a Options,
    repo: Repo,
    /// Child commands in the repository (top of the work tree).
    git: Runner,
    /// Child commands on the temporary index and work tree.
    index_git: Runner,
    /// `read-tree` into the temporary index.
    read_tree_git: Runner,
    tempdir: PathBuf,
    workdir: PathBuf,
    empty_tree: String,
    /// Original commit to what it was rewritten to (none, one or several).
    map: HashMap<ObjectId, Vec<String>>,
}

impl Rewrite<'_> {
    /// Record `old` -> `new`, also for the shell's `map`.
    fn set_map(&mut self, old: ObjectId, new: Vec<String>) -> Result<(), Die> {
        let mut text = String::new();
        for n in &new {
            text.push_str(n);
            text.push('\n');
        }
        std::fs::write(self.tempdir.join("map").join(old.to_hex()), text).map_err(io_die)?;
        self.map.insert(old, new);
        Ok(())
    }

    fn mapped(&self, id: &ObjectId) -> Vec<String> {
        match self.map.get(id) {
            Some(v) => v.clone(),
            None => vec![id.to_hex()],
        }
    }

    /// The tree a commit starts from: its own, or with
    /// `--subdirectory-filter` the directory's (the empty tree without it).
    fn base_tree(&mut self, commit: &ObjectId, tree: &ObjectId) -> String {
        let Some(dir) = &self.opts.subdir else {
            return tree.to_hex();
        };
        let dir = dir.trim_end_matches('/');
        let id = self
            .repo
            .resolve_entry(&format!("{}:{dir}", commit.to_hex()))
            .map(|(id, _, _)| id);
        match id {
            Some(id) if self.repo.object_kind(&id) == Some(ObjectKind::Tree) => id.to_hex(),
            _ => self.empty_tree.clone(),
        }
    }

    /// The exit for a failed request: the filter's message, or the
    /// shell's own exit status when a filter ended it.
    fn check(reply: Reply, what: &str, command: &Option<String>) -> Result<(), Die> {
        match reply {
            Reply::Status(0) => Ok(()),
            Reply::Status(_) => Err(fail(
                &msg::filter_failed(what, command.as_deref().unwrap_or("")),
                1,
            )),
            Reply::Exited(code) => Err(Die::Exit(code)),
        }
    }

    /// Rewrite one commit with `parents` (as rev-list rewrote them).
    fn commit(&mut self, sh: &mut Shell, id: ObjectId, parents: &[ObjectId]) -> Result<(), Die> {
        let f = &self.opts.filters;
        let Some(Object::Commit(c)) = self.repo.read_object(&id) else {
            return Err(Die::Fatal(format!("could not read commit {}", id.to_hex())));
        };
        let tree = c.tree().map_err(|e| Die::Fatal(e.to_string()))?;
        let env = env_script(&id, c.author_raw(), c.committer_raw());
        let message = c.message().to_vec();
        std::fs::write(self.tempdir.join("env"), env).map_err(io_die)?;
        Self::check(sh.request("env")?, "env", &f.env)?;

        let base = self.base_tree(&id, &tree);
        let tree = if f.tree.is_some() || f.index.is_some() {
            let code = if base == self.empty_tree {
                self.read_tree_git.status(&["read-tree", "--empty"])?
            } else {
                self.read_tree_git.status(&["read-tree", &base])?
            };
            if code != 0 {
                return Err(Die::Exit(1));
            }
            if f.tree.is_some() {
                clear_dir(&self.workdir)?;
                if self.index_git.status(&["checkout-index", "-f", "-u", "-a"])? != 0 {
                    return Err(fail(msg::CHECKOUT_FAILED, 1));
                }
                Self::check(sh.request("tree")?, "tree", &f.tree)?;
                self.take_work_tree()?;
            }
            if f.index.is_some() {
                Self::check(sh.request("index")?, "index", &f.index)?;
            }
            // A failing write-tree leaves no tree; the commit filter then
            // fails, as with git.
            let (_, out) = self.index_git.capture(&["write-tree"], None, false)?;
            String::from_utf8_lossy(&out).trim().to_string()
        } else {
            base
        };

        let mut seen = HashSet::new();
        let mut mapped: Vec<String> = Vec::new();
        for p in parents {
            for m in self.mapped(p) {
                if seen.insert(m.clone()) {
                    mapped.push(m);
                }
            }
        }
        let parent_words: Vec<String> = if f.parent.is_some() {
            let mut s: String = mapped.iter().map(|p| format!(" -p {p}")).collect();
            s.push('\n');
            std::fs::write(self.tempdir.join("parents"), s).map_err(io_die)?;
            Self::check(sh.request("parent")?, "parent", &f.parent)?;
            let out = std::fs::read(self.tempdir.join("parents-out")).map_err(io_die)?;
            String::from_utf8_lossy(&out)
                .split_whitespace()
                .map(str::to_string)
                .collect()
        } else {
            mapped.iter().flat_map(|p| ["-p".to_string(), p.clone()]).collect()
        };

        std::fs::write(self.tempdir.join("message"), &message).map_err(io_die)?;
        if f.msg.is_some() {
            Self::check(sh.request("msg")?, "msg", &f.msg)?;
        } else {
            std::fs::write(self.tempdir.join("message-out"), &message).map_err(io_die)?;
        }

        std::fs::write(self.tempdir.join("tree-id"), &tree).map_err(io_die)?;
        let mut request = "commit".to_string();
        for w in &parent_words {
            request.push(' ');
            request.push_str(w);
        }
        match sh.request(&request)? {
            Reply::Status(0) => {}
            Reply::Status(_) => return Err(fail(msg::COMMIT_FAILED, 1)),
            Reply::Exited(code) => return Err(Die::Exit(code)),
        }
        let out = std::fs::read(self.tempdir.join("commit-out")).map_err(io_die)?;
        let new: Vec<String> = String::from_utf8_lossy(&out)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        self.set_map(id, new)
    }

    /// After the tree filter: every file of the work directory into the
    /// index (new ones added, vanished ones removed, no ignore rules).
    fn take_work_tree(&self) -> Result<(), Die> {
        let (_, others) = self
            .index_git
            .capture(&["ls-files", "-z", "--others"], None, false)?;
        let (_, changed) = self.index_git.capture(
            &["diff-files", "--name-only", "-z", "--ignore-submodules"],
            None,
            false,
        )?;
        let mut list = others;
        list.extend_from_slice(&changed);
        if list.is_empty() {
            return Ok(());
        }
        let (code, _) = self.index_git.capture(
            &["update-index", "--add", "--replace", "--remove", "-z", "--stdin"],
            Some(&list),
            false,
        )?;
        if code != 0 {
            return Err(Die::Exit(1));
        }
        Ok(())
    }

    /// A ref whose commit was left out (path limiters): the rewrite of the
    /// nearest ancestor that was rewritten.
    fn remap_to_ancestor(&mut self, commit: ObjectId, negative: &[String]) -> Result<(), Die> {
        let mut args: Vec<String> = vec!["rev-list".into(), "-1".into(), commit.to_hex()];
        args.extend(negative.iter().cloned());
        args.push("--".into());
        let mut have_paths = false;
        if let Some(p) = self.opts.args.iter().position(|a| a == "--") {
            for a in &self.opts.args[p + 1..] {
                args.push(a.clone());
                have_paths = true;
            }
        }
        if let Some(d) = &self.opts.subdir {
            args.push(d.clone());
            have_paths = true;
        }
        if !have_paths {
            return Ok(());
        }
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, out) = self.git.capture(&argv, None, true)?;
        if code != 0 {
            return Ok(());
        }
        let Some(ancestor) = lines(&out)
            .first()
            .and_then(|l| ObjectId::from_hex_any(l.as_bytes()).ok())
        else {
            return Ok(());
        };
        if let Some(new) = self.map.get(&ancestor).cloned() {
            self.set_map(commit, new)?;
        }
        Ok(())
    }

    fn update_ref(&self, reflog: &str, name: &str, new: &str, old: Option<&str>) -> Result<bool, Die> {
        let mut args = vec!["update-ref", "-m", reflog, name, new];
        if let Some(o) = old {
            args.push(o);
        }
        Ok(self.git.quiet(&args)? == 0)
    }

    /// Move the refs named on the command line.
    fn update_refs(&mut self, refs: &[(String, ObjectId, String)]) -> Result<(), Die> {
        let ns = self.opts.original.clone();
        for (name, commit, raw) in refs {
            let hex = commit.to_hex();
            let new = self.mapped(commit);
            let annotated = *raw != hex;
            if new.len() == 1 && new[0] == hex {
                eprintln!("{}", msg::ref_unchanged(name));
                continue;
            }
            let backup = format!("{ns}{name}");
            if new.is_empty() {
                if !annotated {
                    let ok = self.git.quiet(&["update-ref", "-m", msg::REFLOG_DELETE, "-d", name, raw])? == 0;
                    if !ok {
                        return Err(fail(&msg::could_not_delete(name), 1));
                    }
                    println!("{}", msg::ref_deleted(name));
                }
            } else {
                println!("{}", msg::ref_rewritten(name));
                if annotated {
                    // The ref keeps its tag; --tag-name-filter rewrites it.
                    if self.opts.filters.tag_name.is_none() {
                        eprintln!("{}", msg::TAG_WITHOUT_FILTER);
                    }
                } else if new.len() != 1
                    || !self.update_ref(msg::REFLOG_REWRITE, name, &new[0], Some(raw))?
                {
                    return Err(fail(&msg::could_not_rewrite(name), 1));
                }
            }
            if !self.update_ref(msg::REFLOG_BACKUP, &backup, &hex, None)? {
                return Err(Die::Exit(1));
            }
        }
        Ok(())
    }

    /// `--tag-name-filter`: rewrite the tags that point to rewritten
    /// commits.
    fn rewrite_tags(&mut self, sh: &mut Shell) -> Result<(), Die> {
        let (_, out) = self.git.capture(
            &["for-each-ref", "--format=%(objectname) %(refname)", "refs/tags"],
            None,
            false,
        )?;
        for line in lines(&out) {
            let Some((oid, refname)) = line.split_once(' ') else {
                continue;
            };
            let Ok(oid) = ObjectId::from_hex_any(oid.as_bytes()) else {
                continue;
            };
            let name = refname.strip_prefix("refs/tags/").unwrap_or(refname);
            // Peel to the commit.
            let mut target = oid;
            let mut tag_data: Option<Vec<u8>> = None;
            let commit = loop {
                match self.repo.odb().read(&target) {
                    Ok(Some(raw)) if raw.kind == ObjectKind::Tag => {
                        let Ok(t) = rgit_object::Tag::parse(self.repo.hash, &raw.data) else {
                            break None;
                        };
                        if tag_data.is_none() {
                            tag_data = Some(raw.data.to_vec());
                        }
                        match t.object() {
                            Ok(next) => target = next,
                            Err(_) => break None,
                        }
                    }
                    Ok(Some(raw)) if raw.kind == ObjectKind::Commit => break Some(target),
                    _ => break None,
                }
            };
            let Some(commit) = commit else { continue };
            let Some(new) = self.map.get(&commit).cloned() else {
                continue;
            };
            let [new] = new.as_slice() else { continue };
            std::fs::write(self.tempdir.join("tag"), format!("{name}\n")).map_err(io_die)?;
            Self::check(sh.request("tag")?, "tag name", &self.opts.filters.tag_name)?;
            let out = std::fs::read(self.tempdir.join("tag-out")).map_err(io_die)?;
            let new_name = String::from_utf8_lossy(&out).trim_end_matches('\n').to_string();
            println!("{}", msg::tag_renamed(name, &new_name, &commit.to_hex(), new));
            let object = match &tag_data {
                Some(data) => {
                    let (tag, stripped) = rewrite_tag(data, new, &new_name);
                    if stripped {
                        eprintln!("{}", msg::signature_stripped(&oid.to_hex()));
                    }
                    let (code, out) = self.git.capture(&["hash-object", "-t", "tag", "-w", "--stdin"], Some(&tag), false)?;
                    if code != 0 {
                        eprintln!("{}", msg::could_not_create_tag(&new_name));
                        continue;
                    }
                    String::from_utf8_lossy(&out).trim().to_string()
                }
                None => new.clone(),
            };
            let refname = format!("refs/tags/{new_name}");
            if !self.update_ref(msg::REFLOG_TAG, &refname, &object, None)? {
                return Err(fail(&msg::could_not_write_tag(&new_name), 1));
            }
        }
        Ok(())
    }

    /// Load `--state-branch` (as the reference git does: the file's
    /// `<a>:<b>` lines become the mapping of `<b>` to `<a>`).
    fn load_state(&mut self, branch: &str) -> Result<Option<String>, Die> {
        let Some(commit) = self.git.verify(branch)? else {
            eprintln!("{}", msg::state_branch_missing(branch));
            return Ok(None);
        };
        eprintln!("{}", msg::state_populating(branch, &commit));
        let (code, out) = self.git.capture(
            &["cat-file", "blob", &format!("{commit}:{}", msg::STATE_FILE)],
            None,
            true,
        )?;
        if code == 0 {
            for line in lines(&out) {
                let Some((a, b)) = line.split_once(':') else {
                    continue;
                };
                if let Ok(key) = ObjectId::from_hex_any(b.as_bytes()) {
                    self.set_map(key, vec![a.to_string()])?;
                }
            }
        }
        Ok(Some(commit))
    }

    /// Save the mapping as a new commit on `--state-branch`.
    fn save_state(&self, branch: &str, parent: Option<&str>) -> Result<(), Die> {
        eprintln!("{}", msg::state_saving(branch));
        let mut keys: Vec<&ObjectId> = self.map.keys().collect();
        keys.sort_by_key(|k| k.to_hex());
        let mut text = String::new();
        for k in keys {
            text.push_str(&k.to_hex());
            text.push(':');
            text.push_str(&self.map[k].join("\n"));
            text.push('\n');
        }
        let (code, out) = self
            .git
            .capture(&["hash-object", "-w", "--stdin"], Some(text.as_bytes()), false)?;
        let blob = String::from_utf8_lossy(&out).trim().to_string();
        if code != 0 {
            return Err(Die::Exit(1));
        }
        let entry = format!("100644 blob {blob}\t{}\n", msg::STATE_FILE);
        let (code, out) = self.git.capture(&["mktree"], Some(entry.as_bytes()), false)?;
        let tree = String::from_utf8_lossy(&out).trim().to_string();
        if code != 0 {
            return Err(Die::Exit(1));
        }
        let mut args = vec!["commit-tree", tree.as_str()];
        if let Some(p) = parent {
            args.extend(["-p", p]);
        }
        let (code, out) = self
            .git
            .capture(&args, Some(msg::STATE_MESSAGE.as_bytes()), false)?;
        let commit = String::from_utf8_lossy(&out).trim().to_string();
        if code != 0 {
            return Err(Die::Exit(1));
        }
        if self.git.status(&["update-ref", branch, &commit])? != 0 {
            return Err(Die::Exit(1));
        }
        Ok(())
    }
}

/// The `NAME=value` NUL-separated dump of the identity variables: each
/// one set or, when missing, unset.
fn parse_idents(dump: &[u8]) -> Vec<(&'static str, Option<OsString>)> {
    let mut set: HashMap<&[u8], &[u8]> = HashMap::new();
    for item in dump.split(|&b| b == 0) {
        if let Some(eq) = item.find_byte(b'=') {
            set.insert(&item[..eq], &item[eq + 1..]);
        }
    }
    IDENT_VARS
        .iter()
        .map(|k| (*k, set.get(k.as_bytes()).map(|v| os_string(v))))
        .collect()
}

#[cfg(unix)]
fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).to_os_string()
}

#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

/// Is the work tree clean? Prints git's complaint when not.
fn require_clean(git: &Runner) -> Result<(), Die> {
    git.quiet(&["update-index", "-q", "--ignore-submodules", "--refresh"])?;
    let unstaged = git.quiet(&["diff-files", "--quiet", "--ignore-submodules"])? != 0;
    let staged = git.verify("HEAD")?.is_some()
        && git.quiet(&[
            "diff-index",
            "--cached",
            "--quiet",
            "--ignore-submodules",
            "HEAD",
            "--",
        ])? != 0;
    if unstaged {
        eprintln!("{}", msg::UNSTAGED);
        if staged {
            eprintln!("{}", msg::ALSO_UNCOMMITTED);
        }
        return Err(Die::Exit(1));
    }
    if staged {
        return Err(fail(msg::UNCOMMITTED, 1));
    }
    Ok(())
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    warn_and_wait();
    if argv.get(1).map(String::as_str) == Some("-h") {
        print!("{}", msg::USAGE);
        return Ok(0);
    }
    let repo = Repo::open(ctx, Mode::Required)?;
    let opts = match parse(argv) {
        Ok(o) => o,
        Err(code) => return Ok(code),
    };
    if cfg!(not(unix)) {
        return Err(Die::Fatal(msg::UNSUPPORTED.into()));
    }
    if opts.prune_empty && opts.filters.commit.is_some() {
        return Err(fail(msg::PRUNE_EMPTY_WITH_COMMIT_FILTER, 1));
    }
    let bare = repo.setup.work_tree.is_none();
    if !bare && !repo.prefix().is_empty() {
        return Err(fail(msg::NOT_TOPLEVEL, 1));
    }
    let top = match &repo.setup.work_tree {
        Some(w) => w.clone(),
        None => rgit_fs::path::current_dir().map_err(io_die)?,
    };
    let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);
    let exe = rgit_fs::spawn::self_exe().map_err(io_die)?;
    let mut env: Vec<(OsString, OsString)> = ctx
        .child_env()
        .into_iter()
        .filter(|(k, _)| k != "GIT_DIR" && k != "GIT_WORK_TREE" && k != "GIT_INDEX_FILE")
        .collect();
    env.push(("GIT_DIR".into(), git_dir.clone().into_os_string()));
    let mut repo_env = env.clone();
    if !bare {
        repo_env.push(("GIT_WORK_TREE".into(), top.clone().into_os_string()));
    }
    let git = Runner::new(&exe, repo_env, &top);
    if !bare {
        require_clean(&git)?;
    }

    let given = opts.tempdir.clone().unwrap_or_else(|| ".git-rewrite".into());
    let tempdir = top.join(&given);
    if std::fs::symlink_metadata(&tempdir).is_ok() {
        if !opts.force {
            return Err(fail(&msg::tempdir_exists(&given), 1));
        }
        let _ = std::fs::remove_dir_all(&tempdir);
    }
    let workdir = tempdir.join("t");
    std::fs::create_dir_all(&workdir).map_err(io_die)?;
    let _cleanup = TempDir(tempdir.clone());
    std::fs::create_dir_all(tempdir.join("map")).map_err(io_die)?;

    // Earlier backups.
    let (_, out) = git.capture(
        &["for-each-ref", "--format=%(refname)", &opts.original],
        None,
        false,
    )?;
    let backups = lines(&out);
    if !backups.is_empty() {
        if !opts.force {
            return Err(fail(&msg::backup_exists(&opts.original), 1));
        }
        for b in &backups {
            git.status(&["update-ref", "-d", b])?;
        }
    }
    let (_, out) = git.capture(&["for-each-ref"], None, false)?;
    std::fs::write(tempdir.join("backup-refs"), out).map_err(io_die)?;

    let index_file = workdir.join("..").join("index");
    let mut index_env = env.clone();
    index_env.push(("GIT_WORK_TREE".into(), workdir.clone().into_os_string()));
    index_env.push(("GIT_INDEX_FILE".into(), index_file.clone().into_os_string()));
    // Like git: a tree with a null object id still reads into the index
    // (with a warning), so that an index filter can remove the entry.
    let mut read_tree_env = index_env.clone();
    read_tree_env.push(("GIT_ALLOW_NULL_SHA1".into(), "1".into()));
    let read_tree_git = Runner::new(&exe, read_tree_env, &workdir);
    let index_git = Runner::new(&exe, index_env, &workdir);
    let empty_tree = rgit_hash::hash_object(repo.hash, "tree", b"")
        .map_err(|e| Die::Fatal(e.to_string()))?
        .to_hex();
    let mut rw = Rewrite {
        opts: &opts,
        repo,
        git,
        index_git,
        read_tree_git,
        tempdir: tempdir.clone(),
        workdir: workdir.clone(),
        empty_tree: empty_tree.clone(),
        map: HashMap::new(),
    };

    let state_commit = match &opts.state_branch {
        Some(b) => rw.load_state(b)?,
        None => None,
    };

    // The refs to rewrite: the positive ones of the arguments.
    let mut args: Vec<&str> = vec![
        "rev-parse",
        "--no-flags",
        "--revs-only",
        "--symbolic-full-name",
        "--default",
        "HEAD",
    ];
    args.extend(opts.args.iter().map(String::as_str));
    let (code, out) = rw.git.capture(&args, None, false)?;
    if code != 0 {
        return Err(Die::Exit(code));
    }
    let names = lines(&out);
    let negative: Vec<String> = names.iter().filter(|n| n.starts_with('^')).cloned().collect();
    let mut refs: Vec<(String, ObjectId, String)> = Vec::new();
    for name in names.iter().filter(|n| !n.starts_with('^')) {
        let commit = rw.git.verify(&format!("{name}^{{commit}}"))?;
        let raw = rw.git.verify(name)?;
        match (commit.and_then(|c| ObjectId::from_hex_any(c.as_bytes()).ok()), raw) {
            (Some(c), Some(r)) => refs.push((name.clone(), c, r)),
            _ => eprintln!("{}", msg::not_committish(name)),
        }
    }
    if refs.is_empty() {
        return Err(fail(msg::NO_REF, 1));
    }

    // The commits to rewrite, parents first.
    let mut args: Vec<String> = [
        "rev-list",
        "--reverse",
        "--topo-order",
        "--parents",
        "--simplify-merges",
    ]
    .map(String::from)
    .to_vec();
    let dashdash = opts.args.iter().position(|a| a == "--");
    let (revs_args, paths) = match dashdash {
        Some(p) => (&opts.args[..p], &opts.args[p + 1..]),
        None => (&opts.args[..], &opts.args[opts.args.len()..]),
    };
    args.extend(revs_args.iter().cloned());
    // `--default HEAD`: HEAD when the arguments name no revision.
    let mut probe: Vec<&str> = vec!["rev-parse", "--revs-only", "--no-flags"];
    probe.extend(revs_args.iter().map(String::as_str));
    let (_, out) = rw.git.capture(&probe, None, true)?;
    if !lines(&out).iter().any(|l| !l.starts_with('^')) {
        args.push("HEAD".into());
    }
    if dashdash.is_some() || opts.subdir.is_some() {
        args.push("--".into());
    }
    args.extend(paths.iter().cloned());
    if let Some(d) = &opts.subdir {
        args.push(d.clone());
    }
    let argv_list: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, out) = rw.git.capture(&argv_list, None, false)?;
    if code != 0 {
        return Err(Die::Exit(code));
    }
    let revs: Vec<Vec<ObjectId>> = lines(&out)
        .iter()
        .map(|l| {
            l.split(' ')
                .filter_map(|w| ObjectId::from_hex_any(w.as_bytes()).ok())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .collect();
    if revs.is_empty() {
        return Err(fail(msg::NOTHING_TO_REWRITE, 2));
    }

    let mut shell_env = env;
    shell_env.push(("GIT_WORK_TREE".into(), ".".into()));
    shell_env.push(("GIT_INDEX_FILE".into(), index_file.into_os_string()));
    let mut filters_for_shell = opts.filters.clone();
    if filters_for_shell.commit.is_none() {
        filters_for_shell.commit = Some(if opts.prune_empty {
            "git_commit_non_empty_tree \"$@\"".into()
        } else {
            "git commit-tree \"$@\"".into()
        });
    }
    let (mut sh, reply) = Shell::start(&filters_for_shell, &tempdir, &workdir, &empty_tree, &shell_env)?;
    match reply {
        Reply::Status(0) => {}
        Reply::Status(_) => {
            return Err(fail(
                &msg::setup_failed(opts.filters.setup.as_deref().unwrap_or("")),
                1,
            ));
        }
        Reply::Exited(code) => return Err(Die::Exit(code)),
    }

    let total = revs.len();
    let start = Instant::now();
    for (i, ids) in revs.iter().enumerate() {
        let count = i + 1;
        let elapsed = start.elapsed().as_secs();
        let remaining = elapsed * (total - count) as u64 / count as u64;
        {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(msg::progress(&ids[0].to_hex(), count, total, elapsed, remaining).as_bytes());
            let _ = out.flush();
        }
        if rw.map.contains_key(&ids[0]) {
            continue;
        }
        rw.commit(&mut sh, ids[0], &ids[1..])?;
    }
    println!();

    // The ref updates and the state commit see the identities the last
    // commit was written with (env filter included), as with git.
    match sh.request("ident")? {
        Reply::Status(_) => {
            let dump = std::fs::read(tempdir.join("ident")).map_err(io_die)?;
            rw.git.idents = parse_idents(&dump);
        }
        Reply::Exited(code) => return Err(Die::Exit(code)),
    }

    for (_, commit, _) in &refs {
        if !rw.map.contains_key(commit) {
            rw.remap_to_ancestor(*commit, &negative)?;
        }
    }
    rw.update_refs(&refs)?;
    if opts.filters.tag_name.is_some() {
        rw.rewrite_tags(&mut sh)?;
    }
    sh.finish();
    if let Some(b) = &opts.state_branch {
        // The state commit is written with the caller's identity.
        rw.git.idents.clear();
        rw.save_state(b, state_commit.as_deref())?;
    }
    let git = rw.git;
    drop(_cleanup);
    if !bare {
        let code = git.status(&["read-tree", "-u", "-m", "HEAD"])?;
        if code != 0 {
            return Err(Die::Exit(code));
        }
    }
    Ok(0)
}
