// SPDX-License-Identifier: MIT
//! `git receive-pack <git-dir>` (Documentation/git-receive-pack.adoc): the
//! server side of `git push`. The protocol, the policies and the hooks
//! are in `rgit_server::receive_pack`; this file opens the repository and
//! implements its [`Backend`]: the quarantine directory, `index-pack` /
//! `unpack-objects` / `rev-list` children (started from this binary, as
//! git starts its own programs), the reference transactions, the hooks and
//! `updateInstead`.
//!
//! Children and hooks that write to standard error while the client gets
//! a sideband have their output relayed to sideband 2.

use crate::argv::CommandArgs as _;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_ingest::Quarantine;
use rgit_repo::Setup;
use rgit_server::receive_pack::{
    self as rp, Backend, HookCall, IngestOptions, ProcReceive, RefChange, RefFailure, Settings,
    Sink, messages as m,
};

use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repo::{self, Mode};

const USAGE_TAIL_SHORT: &str = "\n    -q, --[no-]quiet      quiet\n\n";
const USAGE_TAIL_ERROR: &str = "\n    -q, --[no-]quiet      quiet\n    --[no-]advertise-refs ...\n                          alias of --http-backend-info-refs\n\n";
const USAGE_TAIL_ALL: &str = "\n    -q, --[no-]quiet      quiet\n    --[no-]skip-connectivity-check\n    --[no-]stateless-rpc\n    --[no-]http-backend-info-refs\n    --[no-]advertise-refs alias of --http-backend-info-refs\n    --[no-]reject-thin-pack-for-testing\n\n";

fn usage_error(msg: &str) -> Die {
    Die::Output(rgit_options::Exit {
        code: rgit_options::EXIT_USAGE,
        stdout: String::new(),
        stderr: format!("fatal: {msg}\n\nusage: {}\n{USAGE_TAIL_ERROR}", m::USAGE),
    })
}

/// Reads file descriptor 0 without buffering, so that children started
/// for the pack see the stream exactly where the commands ended.
struct RawStdin;

impl Read for RawStdin {
    // Windows: a duplicate of the standard input handle, read as a file
    // (std's `Stdin` buffers bytes a child was meant to read).
    #[cfg(windows)]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::io::AsHandle;
        use std::sync::{Mutex, OnceLock};
        static STDIN: OnceLock<Mutex<std::fs::File>> = OnceLock::new();
        if STDIN.get().is_none() {
            let h = std::io::stdin().as_handle().try_clone_to_owned()?;
            let _ = STDIN.set(Mutex::new(std::fs::File::from(h)));
        }
        let mut f = STDIN
            .get()
            .expect("set above")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f.read(buf)
    }

    #[cfg(not(any(unix, windows)))]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::io::stdin().lock().read(buf)
    }

    #[cfg(unix)]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            // SAFETY: reads into a valid buffer of the given length.
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// Writes to file descriptor 1 directly: packets reach the client
/// without a buffer in between (and from relay threads). Also for other
/// binary output that must go out as it is written: std's `Stdout` cuts
/// every write at its last newline.
pub(crate) struct RawStdout;

impl Write for RawStdout {
    #[cfg(not(unix))]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut out = std::io::stdout().lock();
        let n = out.write(buf)?;
        out.flush()?;
        Ok(n)
    }

    #[cfg(unix)]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            // SAFETY: writes from a valid buffer of the given length.
            let n = unsafe { libc::write(1, buf.as_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut opts = rp::Options {
        stderr: Some(rp::StderrSink(std::sync::Arc::new(|data| {
            use std::io::Write as _;
            let mut e = std::io::stderr();
            let _ = e.write_all(data);
            let _ = e.flush();
        }))),
        ..Default::default()
    };
    let mut dir: Option<String> = None;
    let mut reject_thin = false;
    let mut only_args = false;
    for arg in &argv[1..] {
        if only_args || !arg.starts_with('-') || arg == "-" {
            if dir.is_some() {
                return Err(usage_error("too many arguments"));
            }
            dir = Some(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => only_args = true,
            "-h" => {
                print!("usage: {}\n{USAGE_TAIL_SHORT}", m::USAGE);
                return Ok(0);
            }
            "--help-all" => {
                print!("usage: {}\n{USAGE_TAIL_ALL}", m::USAGE);
                return Ok(0);
            }
            "-q" | "--quiet" => opts.quiet = true,
            "--no-quiet" => opts.quiet = false,
            "--stateless-rpc" => opts.stateless_rpc = true,
            "--no-stateless-rpc" => opts.stateless_rpc = false,
            "--http-backend-info-refs" | "--advertise-refs" => opts.advertise_refs = true,
            "--no-http-backend-info-refs" | "--no-advertise-refs" => opts.advertise_refs = false,
            "--skip-connectivity-check" => opts.skip_connectivity_check = true,
            "--no-skip-connectivity-check" => opts.skip_connectivity_check = false,
            "--reject-thin-pack-for-testing" => reject_thin = true,
            "--no-reject-thin-pack-for-testing" => reject_thin = false,
            other => {
                let name = other.trim_start_matches('-');
                let msg = if other.starts_with("--") {
                    format!("error: unknown option `{name}'\n")
                } else {
                    format!("error: unknown switch `{}'\n", &name[..1.min(name.len())])
                };
                return Err(Die::Output(rgit_options::Exit {
                    code: rgit_options::EXIT_USAGE,
                    stdout: String::new(),
                    stderr: format!("{msg}usage: {}\n{USAGE_TAIL_SHORT}", m::USAGE),
                }));
            }
        }
    }
    let Some(dir) = dir else {
        return Err(usage_error(m::MUST_SPECIFY_DIRECTORY));
    };
    let found = super::upload_pack::find_repo(&dir, false)?
        .ok_or_else(|| Die::Fatal(m::not_a_repository(&dir)))?;
    super::upload_pack::check_ownership(ctx, &found)?;
    let git_dir = found.git_dir;
    std::env::set_current_dir(&git_dir).map_err(|_| Die::Fatal(m::not_a_repository(&dir)))?;
    ctx.git_dir = Some(".".to_string());
    repo::ignore_ref_backend_env();
    let setup = repo::setup(ctx, Mode::Required)?;
    let config = refs_support::load_config(ctx, &setup)?;
    if let Some(e) = config
        .get_all("receive.fsck.skiplist")
        .find(|e| e.value.is_none())
    {
        crate::messages::print_error(&format!(
            "missing value for '{}'",
            "receive.fsck.skiplist"
        ));
        return Err(Die::Fatal(crate::revisions::unable_to_parse(
            "receive.fsck.skiplist",
            e,
        )));
    }
    let mut settings = Settings::from_config(&config).map_err(|e| Die::from_error(&e))?;
    // `receive.fsck.<msg-id>`: unknown ids are skipped with a warning,
    // unknown severities are fatal.
    let mut msgs = Vec::new();
    for (id, value) in std::mem::take(&mut settings.fsck_msgs) {
        if id == "skiplist" {
            msgs.push((id, value));
            continue;
        }
        if rgit_object::fsck::MsgId::from_name(&id).is_none() {
            eprintln!("warning: skipping unknown msg id '{id}'");
            continue;
        }
        if !["error", "warn", "ignore"].contains(&value.to_ascii_lowercase().as_str()) {
            return Err(Die::Fatal(format!(
                "Unknown fsck message type: '{value}'"
            )));
        }
        msgs.push((id, value));
    }
    settings.fsck_msgs = msgs;
    let namespace = ctx
        .namespace
        .clone()
        .or_else(|| crate::argv::env_string("GIT_NAMESPACE"))
        .filter(|n| !n.is_empty())
        .map(|n| {
            n.split('/')
                .filter(|c| !c.is_empty())
                .map(|c| format!("refs/namespaces/{c}/"))
                .collect::<String>()
        })
        .filter(|n| !n.is_empty());
    opts.namespace = namespace;
    opts.protocol_v1 = std::env::var("GIT_PROTOCOL")
        .ok()
        .is_some_and(|p| p.split(':').any(|v| v == "version=1"));
    opts.agent = rgit_protocol::agent::agent().to_string();
    opts.session_id = Some(rgit_trace::trace2::session_id().to_string());
    let abs_git_dir = rgit_fs::path::current_dir().unwrap_or_else(|_| git_dir.clone());
    if let Some(seed) = &settings.cert_nonce_seed {
        let stamp = now();
        opts.push_cert_nonce = Some(nonce(seed, &abs_git_dir, stamp));
    }
    let hooks = crate::hooks::for_repo(ctx, &setup, &config)?;
    // How the objects of the push are written: the repository's settings
    // (`core.sharedRepository`, `core.looseCompression`, `core.fsync`).
    let mut warnings = Vec::new();
    let loose = rgit_odb::LooseOptions::from_config(&config, &mut warnings)
        .map_err(|e| Die::from_error(&e))?;
    {
        let mut err = crate::argv::stderr();
        for w in warnings {
            let _ = writeln!(err, "warning: {w}");
        }
    }
    let mut backend = CliBackend {
        ctx: ctx.clone(),
        hash: setup.format.object_format,
        bare: config.bool("core.bare").ok().flatten().unwrap_or(false),
        work_tree: config
            .string("core.worktree")
            .ok()
            .flatten()
            .map(|w| PathBuf::from(w.to_string()))
            .unwrap_or_else(|| PathBuf::from("..")),
        setup,
        config,
        hooks,
        git_dir: abs_git_dir,
        exe: rgit_fs::spawn::self_exe().unwrap_or_else(|_| PathBuf::from("rgit")),
        loose,
        quarantine: None,
        keep_file: None,
        keep_name: None,
        shallow_roots: Vec::new(),
        objects: None,
        reject_thin,
        nonce_seed: settings.cert_nonce_seed.clone(),
        shallow_file: None,
    };
    let _ = std::io::stdout().flush();
    let result = rp::serve(&mut backend, &settings, &opts, RawStdin, RawStdout);
    backend.discard_quarantine();
    backend.remove_keep();
    if let Some(f) = backend.shallow_file.take() {
        let _ = std::fs::remove_file(f);
    }
    match result {
        Ok(()) => Ok(0),
        Err(rp::Fatal(msg)) => Err(Die::Fatal(msg)),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// HMAC-SHA1 (RFC 2104) over `msg` with `key`, hex.
fn hmac_sha1(key: &[u8], msg: &[u8]) -> String {
    let sha1 = |data: &[u8]| -> Vec<u8> {
        rgit_hash::hash(HashKind::Sha1, data)
            .map(|o| o.as_bytes().to_vec())
            .unwrap_or_default()
    };
    let mut k = if key.len() > 64 {
        sha1(key)
    } else {
        key.to_vec()
    };
    k.resize(64, 0);
    let mut inner: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(msg);
    let ih = sha1(&inner);
    let mut outer: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&ih);
    sha1(&outer).iter().map(|b| format!("{b:02x}")).collect()
}

/// The push certificate nonce: `<stamp>-<HMAC(seed, <path>:<stamp>)>`.
fn nonce(seed: &str, path: &Path, stamp: i64) -> String {
    let msg = format!("{}:{stamp}", path.display());
    format!("{stamp}-{}", hmac_sha1(seed.as_bytes(), msg.as_bytes()))
}

struct CliBackend {
    ctx: Context,
    setup: Setup,
    config: ConfigSet,
    hooks: rgit_hook::Hooks,
    hash: HashKind,
    bare: bool,
    /// `core.worktree`, else `..` (relative to the git directory).
    work_tree: PathBuf,
    /// The absolute git directory (also the current directory).
    git_dir: PathBuf,
    exe: PathBuf,
    /// How loose objects are written.
    loose: rgit_odb::LooseOptions,
    quarantine: Option<Quarantine>,
    /// The `.keep` file the pack got (removed after the push), by name
    /// below `objects/pack`.
    keep_file: Option<PathBuf>,
    /// The name of the `.keep` file in the quarantine, until the objects
    /// are migrated.
    keep_name: Option<String>,
    /// The client's shallow commits that are new to us.
    shallow_roots: Vec<ObjectId>,
    objects: Option<Objects>,
    reject_thin: bool,
    nonce_seed: Option<String>,
    /// A temporary shallow file with the client's shallow commits
    /// (`GIT_SHALLOW_FILE` for the children).
    shallow_file: Option<PathBuf>,
}

/// Runs `f` with this process's standard error (and so that of the
/// children and hooks it starts) relayed to `sink` when the sink is a
/// sideband.
#[cfg(windows)]
fn relay_stderr<T>(sink: &dyn Sink, f: impl FnOnce() -> T) -> T {
    use std::os::windows::io::AsRawHandle;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn SetStdHandle(which: u32, handle: *mut std::ffi::c_void) -> i32;
    }
    if !sink.is_sideband() {
        return f();
    }
    let _ = std::io::stderr().flush();
    let Ok((mut reader, writer)) = std::io::pipe() else {
        return f();
    };
    // SAFETY: plain Win32 calls; the saved handle is put back below and the
    // writer lives until then. Children inherit (a duplicate of) the
    // standard error handle at the time they start.
    let saved = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, writer.as_raw_handle().cast()) } == 0 {
        return f();
    }
    std::thread::scope(|scope| {
        let relay = scope.spawn(move || copy_to_sink(&mut reader, sink));
        let result = f();
        let _ = std::io::stderr().flush();
        // SAFETY: restores the handle saved above.
        unsafe { SetStdHandle(STD_ERROR_HANDLE, saved) };
        drop(writer);
        let _ = relay.join();
        result
    })
}

/// Without sideband and without Unix or Windows there is nothing to relay.
#[cfg(not(any(unix, windows)))]
fn relay_stderr<T>(_sink: &dyn Sink, f: impl FnOnce() -> T) -> T {
    f()
}

/// See the other definition: the Unix implementation.
#[cfg(unix)]
fn relay_stderr<T>(sink: &dyn Sink, f: impl FnOnce() -> T) -> T {
    if !sink.is_sideband() {
        return f();
    }
    let _ = std::io::stderr().flush();
    let mut fds = [0i32; 2];
    // SAFETY: plain pipe/dup calls on valid descriptors; the saved
    // descriptor is restored and every new one closed below.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return f();
        }
        let saved = libc::dup(2);
        if saved < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            return f();
        }
        libc::dup2(fds[1], 2);
        libc::close(fds[1]);
        let read_fd = fds[0];
        std::thread::scope(|scope| {
            let relay = scope.spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    let n = libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len());
                    if n <= 0 {
                        break;
                    }
                    sink.write(&buf[..n as usize]);
                }
                libc::close(read_fd);
            });
            let result = f();
            let _ = std::io::stderr().flush();
            libc::dup2(saved, 2);
            libc::close(saved);
            let _ = relay.join();
            result
        })
    }
}

/// Copies a child's standard error to `sink` until it ends.
#[cfg(windows)]
fn copy_to_sink(mut from: impl Read, sink: &dyn Sink) {
    let mut buf = [0u8; 4096];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => sink.write(&buf[..n]),
        }
    }
}

impl CliBackend {
    fn objects_dir(&self) -> PathBuf {
        rgit_fs::path::join(&self.git_dir, "objects")
    }

    fn objects(&mut self) -> &Objects {
        if self.objects.is_none() {
            self.objects = Some(Objects::open(&self.setup));
        }
        self.objects.as_ref().expect("opened above")
    }

    /// The environment of children and hooks while the quarantine exists.
    fn quarantine_env(&self) -> Vec<(OsString, OsString)> {
        let Some(q) = &self.quarantine else {
            return Vec::new();
        };
        let path = q.path().as_os_str().to_os_string();
        let alternates = q.alternates_value(std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES"));
        vec![
            ("GIT_OBJECT_DIRECTORY".into(), path.clone()),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), alternates),
            ("GIT_QUARANTINE_PATH".into(), path),
        ]
    }

    /// The objects as the push sees them: the quarantine and the
    /// repository while there is a quarantine.
    fn push_odb(&self) -> rgit_odb::ObjectDatabase {
        match &self.quarantine {
            Some(q) => q.open_with(std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES")),
            None => crate::odb_env::open_with_packs(
                self.objects_dir(),
                self.hash,
                self.loose.clone(),
            ),
        }
    }

    /// The repository's shallow commits and the client's.
    fn all_shallow(&mut self) -> std::collections::HashSet<ObjectId> {
        let mut all: std::collections::HashSet<ObjectId> = self.shallow().into_iter().collect();
        all.extend(self.shallow_roots.iter().copied());
        all
    }

    /// A child running this binary with `args`.
    fn child(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.exe);
        c.raw_args(args);
        c.envs(self.ctx.child_env());
        c.envs(self.quarantine_env());
        // The server works on the objects as stored: no replace refs
        // (git's receive-pack does not read them either).
        c.env("GIT_NO_REPLACE_OBJECTS", "1");
        if let Some(f) = &self.shallow_file {
            c.env("GIT_SHALLOW_FILE", f);
        }
        c
    }

    fn create_quarantine(&mut self) -> Result<(), String> {
        if self.quarantine.is_none() {
            self.quarantine = Some(Quarantine::create(
                &self.objects_dir(),
                self.hash,
                self.loose.clone(),
            )?);
        }
        Ok(())
    }

    fn remove_keep(&mut self) {
        if let Some(k) = self.keep_file.take() {
            let _ = std::fs::remove_file(k);
        }
    }

    /// Runs `merge-base --is-ancestor`.
    fn merge_base_is_ancestor(&self, a: &ObjectId, b: &ObjectId) -> bool {
        self.child(&["merge-base", "--is-ancestor", &a.to_hex(), &b.to_hex()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Applies reference changes (see [`rp::refs::update_refs`]) with the
    /// hooks of the command line: object checks, reflogs and the
    /// `reference-transaction` hook.
    fn apply(&self, changes: &[RefChange], atomic: bool) -> Result<Vec<Result<(), RefFailure>>, String> {
        let store = refs_support::ref_store(&self.setup, &self.config);
        let objects = Objects::open(&self.setup);
        let mut make = || -> Box<dyn rgit_refs::RefHooks + '_> {
            let mut hooks = UpdateHooks::new(&self.setup, &self.config, &objects);
            if let Ok(h) = crate::hooks::for_repo(&self.ctx, &self.setup, &self.config) {
                hooks = hooks.with_transaction_hook(h);
            }
            Box::new(hooks)
        };
        rp::refs::update_refs(&store, self.hash, &mut make, changes, atomic)
    }
}

fn verify_cert(config: &ConfigSet, cert: &[u8]) -> (Option<String>, Option<String>, String) {
    let (payload, sig) = rgit_object::split_signature(cert);
    let Some(sig) = sig else {
        return (None, None, "N".to_string());
    };
    let Ok(settings) = crate::signing::Settings::from_config(config) else {
        return (None, None, "E".to_string());
    };
    let check = crate::signing::verify::check(&settings, payload, sig);
    (
        check.signer.clone(),
        check.key.clone(),
        (check.result as char).to_string(),
    )
}

impl Backend for CliBackend {
    fn hash_kind(&self) -> HashKind {
        self.hash
    }

    fn refs(&mut self) -> Vec<(String, ObjectId)> {
        crate::refs::Refs::new(&self.setup).list("refs/")
    }

    fn ref_exists(&mut self, full: &str) -> bool {
        // What `list` gives for one name, without the list.
        full.starts_with("refs/") && crate::refs::Refs::new(&self.setup).resolve(full).is_some()
    }

    fn alternate_tips(&mut self) -> Vec<ObjectId> {
        // Refs of the repositories our alternates belong to.
        // `core.alternateRefsCommand` replaces `for-each-ref`;
        // `core.alternateRefsPrefixes` limits it.
        let text = |key: &str| {
            self.config
                .string(key)
                .ok()
                .flatten()
                .map(|v| v.to_string())
        };
        let command = text("core.alternaterefscommand").filter(|c| !c.is_empty());
        let prefixes: Vec<String> = text("core.alternaterefsprefixes")
            .map(|p| p.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let mut tips = Vec::new();
        for alt in crate::odb_env::resolve_alternates(&self.objects_dir()) {
            let Some(repo) = alt.parent() else { continue };
            let repo = std::path::absolute(repo).unwrap_or_else(|_| repo.to_path_buf());
            let mut c = match &command {
                Some(cmd) => {
                    let mut c = rgit_ident::editor::shell_command(cmd, &[repo.as_os_str()]);
                    c.env_remove("GIT_DIR");
                    c
                }
                None => {
                    let mut c = Command::new(&self.exe);
                    c.raw_args(["for-each-ref", "--format=%(objectname)"])
                        .raw_args(&prefixes)
                        .env("GIT_DIR", &repo);
                    c
                }
            };
            c.env_remove("GIT_OBJECT_DIRECTORY")
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            if let Ok(out) = c.output() {
                for line in out.stdout.split(|&b| b == b'\n') {
                    if let Ok(oid) = ObjectId::from_hex(self.hash, line) {
                        tips.push(oid);
                    }
                }
            }
        }
        tips
    }

    fn shallow(&mut self) -> Vec<ObjectId> {
        let Ok(data) = std::fs::read(self.git_dir.join("shallow")) else {
            return Vec::new();
        };
        data.split(|&b| b == b'\n')
            .filter_map(|l| ObjectId::from_hex(self.hash, l).ok())
            .collect()
    }

    fn set_shallow_roots(&mut self, roots: &[ObjectId]) {
        self.shallow_roots = roots.to_vec();
        let mut all: std::collections::BTreeSet<ObjectId> = self.shallow().into_iter().collect();
        all.extend(roots.iter().copied());
        let path = self
            .git_dir
            .join(format!("shallow_receive-pack_{}", std::process::id()));
        if rgit_fetch::shallow::write(&path, &all, self.config.shared_repository()).is_ok() {
            self.shallow_file = Some(path);
        }
    }

    fn shallow_roots_of(&mut self, tip: &ObjectId, roots: &[ObjectId]) -> Vec<ObjectId> {
        let mut cmd = self.child(&["rev-list", &tip.to_hex(), "--not", "--all"]);
        cmd.stdin(Stdio::null()).stderr(Stdio::null());
        let Ok(out) = cmd.output() else {
            return Vec::new();
        };
        let listed: std::collections::HashSet<ObjectId> = out
            .stdout
            .split(|&b| b == b'\n')
            .filter_map(|l| ObjectId::from_hex(self.hash, l).ok())
            .collect();
        roots.iter().filter(|r| listed.contains(r)).copied().collect()
    }

    fn add_shallow(&mut self, roots: &[ObjectId]) {
        let path = self.git_dir.join("shallow");
        let mut all: std::collections::BTreeSet<ObjectId> = self.shallow().into_iter().collect();
        all.extend(roots.iter().copied());
        let _ = rgit_fetch::shallow::write(&path, &all, self.config.shared_repository());
    }

    fn is_bare(&self) -> bool {
        self.bare
    }

    fn symref_target(&mut self, name: &str) -> Option<String> {
        let store = refs_support::ref_store(&self.setup, &self.config);
        match rgit_refs::RefStore::read_raw(&store, name).ok()? {
            Some(rgit_refs::Target::Symbolic(t)) => Some(t),
            _ => None,
        }
    }

    fn head_branch(&mut self) -> Option<String> {
        crate::refs::Refs::new(&self.setup).head_target()
    }

    fn checked_out(&mut self, name: &str) -> Option<String> {
        let head = self.head_branch();
        rp::refs::checked_out(&self.git_dir, self.bare, head.as_deref(), name)
    }

    fn has_object(&mut self, oid: &ObjectId) -> bool {
        self.objects().contains(oid)
    }

    fn is_ancestor(&mut self, ancestor: &ObjectId, descendant: &ObjectId) -> bool {
        self.merge_base_is_ancestor(ancestor, descendant)
    }

    fn ingest(
        &mut self,
        input: &mut dyn Read,
        opts: &IngestOptions,
        sink: &dyn Sink,
    ) -> Result<(), String> {
        self.create_quarantine()?;
        let odb = self.push_odb();
        let mut pack = rgit_ingest::PackSettings::from_config(&self.config).unwrap_or_default();
        super::pack_objects::tune_allocator();
        pack.release_memory = Some(super::pack_objects::release_memory);
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|h| h.trim().to_string())
            .unwrap_or_else(|_| "localhost".to_string());
        let label = format!("receive-pack {} on {host}", std::process::id());
        let shallow = self.all_shallow();
        let env = rp::ingest::IngestEnv {
            quarantine: self.quarantine.as_ref().expect("created above"),
            odb: &odb,
            pack: &pack,
            shallow,
            fix_thin: !self.reject_thin,
            keep_label: &label,
            cancel: None,
        };
        let keep = rp::ingest::ingest(input, opts, &env, sink)?;
        self.keep_name = keep;
        Ok(())
    }

    fn is_connected(&mut self, tips: &[ObjectId], _sink: &dyn Sink) -> bool {
        let odb = self.push_odb();
        let refs = crate::refs::Refs::new(&self.setup);
        let mut known: Vec<ObjectId> = refs.list("refs/").into_iter().map(|(_, id)| id).collect();
        known.extend(refs.resolve("HEAD"));
        let shallow = self.all_shallow();
        match rgit_ingest::check_connected(&odb, tips, &known, &shallow) {
            Ok(()) => true,
            Err(e) => {
                // What `rev-list` says about a tip that is not there.
                match e {
                    rgit_ingest::Disconnected::Missing(id) if tips.contains(&id) => {
                        eprintln!("fatal: bad object {id}");
                    }
                    rgit_ingest::Disconnected::Parents {
                        commit,
                        parent,
                        missing,
                    } => {
                        let parent = parent.to_hex();
                        if missing {
                            eprintln!("error: {}", crate::messages::rev_list::could_not_read(&parent));
                        } else {
                            eprintln!(
                                "error: {}",
                                crate::messages::rev_list::object_not_a_commit(&parent)
                            );
                        }
                        eprintln!(
                            "fatal: {}",
                            crate::messages::rev_list::failed_to_traverse_parents(&commit.to_hex())
                        );
                    }
                    _ => {}
                }
                false
            }
        }
    }

    fn run_hook(&mut self, name: &str, call: &HookCall<'_>, sink: &dyn Sink) -> Option<i32> {
        let mut opts = rgit_hook::RunOptions::with_args(call.args.iter().cloned());
        if let Some(input) = call.stdin {
            opts = opts.stdin(rgit_hook::Input::Data(input));
        }
        for (k, v) in self.quarantine_env() {
            opts = opts.env(k, v);
        }
        for (k, v) in &call.env {
            opts = opts.env(k, v);
        }
        let hooks = &self.hooks;
        let outcome = relay_stderr(sink, || hooks.run(name, &opts));
        match outcome {
            Ok(o) if o.ran > 0 => Some(o.code),
            Ok(_) => None,
            Err(e) => {
                sink.write(format!("error: {e}\n").as_bytes());
                Some(1)
            }
        }
    }

    fn start_proc_receive<'b>(
        &'b mut self,
        env: &[(String, String)],
        sink: &'b dyn Sink,
    ) -> Option<Box<dyn ProcReceive + 'b>> {
        let hook = self.hooks.find("proc-receive").ok()?.into_iter().next()?;
        let mut cmd = match &hook.source {
            rgit_hook::Source::Configured { command, .. } => {
                rgit_ident::editor::shell_command(command, &[])
            }
            rgit_hook::Source::HookDir { path, .. } => rgit_hook::file_command(path),
        };
        cmd.current_dir(self.hooks.run_dir());
        cmd.envs(self.ctx.child_env());
        cmd.envs(self.quarantine_env());
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        cmd.stderr(if sink.is_sideband() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });
        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let stderr = child
            .stderr
            .take()
            .map(|e| Box::new(e) as Box<dyn Read + Send>);
        Some(Box::new(ProcHook {
            child,
            stdin: Some(stdin),
            stdout,
            stderr,
            closed: std::io::sink(),
            _sigpipe: rgit_transport::sigpipe::IgnoreSigpipe::new(),
        }))
    }

    fn migrate_quarantine(&mut self) -> Result<(), String> {
        let Some(q) = self.quarantine.take() else {
            return Ok(());
        };
        self.objects = None;
        q.migrate()?;
        if let Some(name) = self.keep_name.take() {
            self.keep_file = Some(self.objects_dir().join("pack").join(name));
        }
        Ok(())
    }

    fn discard_quarantine(&mut self) {
        self.quarantine = None;
        self.keep_name = None;
        self.keep_file = None;
    }

    fn update_refs(
        &mut self,
        changes: &[RefChange],
        atomic: bool,
    ) -> Result<Vec<Result<(), RefFailure>>, String> {
        self.objects = None;
        self.apply(changes, atomic)
    }

    fn update_worktree(
        &mut self,
        worktree: &str,
        new: &ObjectId,
        env: &[(String, String)],
        sink: &dyn Sink,
    ) -> Result<(), String> {
        // The main work tree (key ""), or a linked one: its git directory
        // `worktrees/<id>`, whose `gitdir` names `<work tree>/.git`.
        let (wt_git_dir, work_tree) = if worktree.is_empty() {
            let w = rgit_repo::path::normalize(&self.git_dir.join(&self.work_tree));
            (self.git_dir.clone(), w)
        } else {
            let d = PathBuf::from(worktree);
            let link = std::fs::read_to_string(d.join("gitdir")).unwrap_or_default();
            let link = PathBuf::from(link.trim_end());
            let w = link
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| link.clone());
            (d, w)
        };
        let base_env: Vec<(OsString, OsString)> = vec![
            ("GIT_DIR".into(), wt_git_dir.clone().into_os_string()),
            ("GIT_WORK_TREE".into(), work_tree.clone().into_os_string()),
        ];
        let run = |args: &[&str], stdout_null: bool| -> bool {
            let mut c = Command::new(&self.exe);
            c.raw_args(args)
                .envs(self.ctx.child_env())
                .envs(base_env.iter().cloned())
                .current_dir(&work_tree)
                .stdin(Stdio::null());
            if stdout_null {
                c.stdout(Stdio::null());
            }
            c.status().is_ok_and(|s| s.success())
        };
        let refs = crate::refs::Refs::new(&self.setup);
        let head = match rp::refs::symbolic_head(&wt_git_dir) {
            Some(target) => refs.resolve(&target),
            None => rgit_refs::read_head_text(&wt_git_dir)
                .ok()
                .and_then(|h| ObjectId::from_hex(self.hash, h.trim().as_bytes()).ok()),
        };
        if self.hooks.exists("push-to-checkout") {
            let mut opts = rgit_hook::RunOptions::with_args([new.to_hex()]);
            for (k, v) in &base_env {
                opts = opts.env(k, v);
            }
            for (k, v) in env {
                opts = opts.env(k, v);
            }
            let hooks = &self.hooks;
            let outcome = relay_stderr(sink, || hooks.run("push-to-checkout", &opts));
            return match outcome {
                Ok(o) if o.ok() => Ok(()),
                _ => Err(m::REASON_PUSH_TO_CHECKOUT.to_string()),
            };
        }
        if !run(&["update-index", "-q", "--ignore-submodules", "--refresh"], true) {
            return Err(m::UP_TO_DATE_CHECK_FAILED.to_string());
        }
        if !run(&["diff-files", "--quiet", "--ignore-submodules", "--"], true) {
            return Err(m::UNSTAGED_CHANGES.to_string());
        }
        let empty_tree = rgit_hash::hash_object(self.hash, "tree", b"")
            .map(|o| o.to_hex())
            .unwrap_or_default();
        let base = head.map(|h| h.to_hex()).unwrap_or(empty_tree);
        if !run(
            &["diff-index", "--quiet", "--cached", "--ignore-submodules", &base, "--"],
            true,
        ) {
            return Err(m::STAGED_CHANGES.to_string());
        }
        let new_hex = new.to_hex();
        let ok = match head {
            Some(h) => run(&["read-tree", "-u", "-m", &h.to_hex(), &new_hex], false),
            None => run(&["read-tree", "-u", "-m", &new_hex], false),
        };
        if !ok {
            return Err(m::COULD_NOT_UPDATE_WORKTREE.to_string());
        }
        Ok(())
    }

    fn store_push_cert(&mut self, cert: &[u8]) -> Option<rp::PushCertInfo> {
        let mut cmd = self.child(&["hash-object", "-w", "--stdin"]);
        cmd.env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_QUARANTINE_PATH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().ok()?;
        if let Some(mut i) = child.stdin.take() {
            let _ = i.write_all(cert);
        }
        let out = child.wait_with_output().ok()?;
        let blob = ObjectId::from_hex(self.hash, String::from_utf8_lossy(&out.stdout).trim().as_bytes()).ok();
        let (signer, key, status) = verify_cert(&self.config, cert);
        Some(rp::PushCertInfo {
            blob,
            signer,
            key,
            status,
        })
    }

    fn nonce_stamp(&mut self, sent: &str) -> Option<i64> {
        let seed = self.nonce_seed.as_ref()?;
        let (stamp, _) = sent.split_once('-')?;
        let stamp: i64 = stamp.parse().ok()?;
        if nonce(seed, &self.git_dir, stamp) != sent {
            return None;
        }
        Some(stamp)
    }

    fn after_push(&mut self, auto_gc: bool, update_server_info: bool, sink: &dyn Sink) {
        self.remove_keep();
        if auto_gc {
            let ctx = &self.ctx;
            relay_stderr(sink, || crate::maintenance::run_auto_quiet(ctx, true));
        }
        if update_server_info {
            let mut c = self.child(&["update-server-info"]);
            c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let _ = c.status();
        }
    }
}

/// A running `proc-receive` hook.
struct ProcHook {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::process::ChildStdout,
    stderr: Option<Box<dyn Read + Send>>,
    /// Stands in for the standard input once it is closed.
    closed: std::io::Sink,
    /// A hook that exits without reading its input (`--die-read-commands`)
    /// must not kill us with SIGPIPE: the write fails and the commands
    /// are rejected with "fail to run proc-receive hook", like git.
    _sigpipe: rgit_transport::sigpipe::IgnoreSigpipe,
}

impl ProcReceive for ProcHook {
    fn input(&mut self) -> &mut dyn Write {
        match self.stdin.as_mut() {
            Some(s) => s,
            None => &mut self.closed,
        }
    }

    fn output(&mut self) -> &mut dyn Read {
        &mut self.stdout
    }

    fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
        self.stderr.take()
    }

    fn finish(&mut self) -> i32 {
        self.stdin = None;
        match self.child.wait() {
            Ok(s) => s.code().unwrap_or(1),
            Err(_) => 1,
        }
    }
}
