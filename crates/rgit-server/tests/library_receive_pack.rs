// SPDX-License-Identifier: MIT
//! A push by the `git` binary into the in-process receive-pack backend
//! ([`LibraryBackend`]): the server side runs in this process over a
//! loopback connection, with hooks as callbacks. The tests empty `PATH`
//! for the process, so that any attempt of the library path to start a
//! program by name fails, and put hook scripts in the repository that the
//! library path must not run.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use rgit_hash::{HashKind, ObjectId};
use rgit_ingest::PackSettings;
use rgit_odb::LooseOptions;
use rgit_refs::files::FilesStore;
use rgit_server::receive_pack::{
    self, HookContext, HookUpdate, HookVerdict, LibraryBackend, LibraryConfig, Options,
    ReceiveHooks, Settings,
};

/// Serializes the tests: they change `PATH` of the process.
static LOCK: Mutex<()> = Mutex::new(());

fn git_binary() -> &'static Path {
    static GIT: OnceLock<PathBuf> = OnceLock::new();
    GIT.get_or_init(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .flat_map(|d| [d.join("git"), d.join("git.exe")])
            .find(|p| p.is_file())
            .expect("a git binary")
    })
}

/// The environment a `git` child gets besides what a test sets: a fixed
/// `PATH` on Unix; on Windows the real one, since Git for Windows finds
/// its own tools through it, and `SystemRoot`, without which it cannot use
/// sockets.
fn base_env() -> Vec<(&'static str, std::ffi::OsString)> {
    #[cfg(windows)]
    {
        static PATH: OnceLock<std::ffi::OsString> = OnceLock::new();
        // Read before a test empties `PATH` of this process.
        let path = PATH.get_or_init(|| std::env::var_os("PATH").unwrap_or_default());
        let mut v = vec![("PATH", path.clone())];
        if let Some(root) = std::env::var_os("SystemRoot") {
            v.push(("SystemRoot", root));
        }
        v
    }
    #[cfg(not(windows))]
    {
        vec![("PATH", "/usr/bin:/bin".into())]
    }
}

/// A `core.gitProxy` that relays the connection of `git://` over standard
/// input and output. On Windows `git push` over a plain socket hangs
/// against any server, `git daemon` included: the `pack-objects` of the
/// push inherits the socket and never gets going. Through a pipe it works.
#[cfg(windows)]
const PROXY: &str = "#!/bin/sh\nexec 3<>/dev/tcp/$1/$2\ncat <&3 &\ncat >&3\nwait\n";

/// The test's world: a client repository and a bare repository served by
/// the library.
struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> World {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(w.dir.path().join("home")).unwrap();
        #[cfg(windows)]
        std::fs::write(w.dir.path().join("proxy.sh"), PROXY).unwrap();
        w.git(w.dir.path(), &["init", "-q", "-b", "main", "client"]);
        w.git(
            w.dir.path(),
            &["init", "-q", "--bare", "-b", "main", "srv.git"],
        );
        w
    }

    fn client(&self) -> PathBuf {
        self.dir.path().join("client")
    }

    fn srv(&self) -> PathBuf {
        self.dir.path().join("srv.git")
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut c = Command::new(git_binary());
        c.current_dir(cwd)
            .env_clear()
            .envs(base_env())
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
        #[cfg(windows)]
        c.env(
            "GIT_PROXY_COMMAND",
            self.dir
                .path()
                .join("proxy.sh")
                .to_string_lossy()
                .replace('\\', "/"),
        );
        c
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> Output {
        let out = self.command(cwd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn stdout(&self, cwd: &Path, args: &[&str]) -> String {
        String::from_utf8(self.git(cwd, args).stdout)
            .unwrap()
            .trim()
            .to_string()
    }

    /// Commits `files` (name, content) in the client.
    fn commit(&self, files: &[(&str, String)], message: &str) {
        for (name, content) in files {
            std::fs::write(self.client().join(name), content).unwrap();
        }
        self.git(&self.client(), &["add", "-A"]);
        self.git(&self.client(), &["commit", "-q", "-m", message]);
    }

    /// A hook script in the bare repository that leaves a marker file.
    fn marker_hook(&self, name: &str) -> PathBuf {
        let marker = self.dir.path().join(format!("{name}.ran"));
        let hook = self.srv().join("hooks").join(name);
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        marker
    }

    /// Serves one connection with the library backend.
    fn serve(
        &self,
        settings: Settings,
        hooks: Arc<dyn ReceiveHooks + Send + Sync>,
    ) -> (String, JoinHandle<Result<(), String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "git://127.0.0.1:{}/srv.git",
            listener.local_addr().unwrap().port()
        );
        let git_dir = self.srv();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().map_err(|e| e.to_string())?;
            let mut reader = stream.try_clone().map_err(|e| e.to_string())?;
            read_request(&mut reader)?;
            let store = FilesStore::new(&git_dir, HashKind::Sha1);
            let cfg = LibraryConfig {
                git_dir: git_dir.clone(),
                objects_dir: git_dir.join("objects"),
                hash: HashKind::Sha1,
                bare: true,
                loose: LooseOptions::default(),
                pack: PackSettings::default(),
            };
            let mut backend = LibraryBackend::new(cfg, &store, &*hooks);
            let opts = Options {
                agent: "rgit-library-test".to_string(),
                ..Options::default()
            };
            receive_pack::serve(&mut backend, &settings, &opts, reader, stream).map_err(|e| e.0)
        });
        (url, handle)
    }

    /// `git push <url> <args>` from the client.
    fn push(&self, url: &str, args: &[&str]) -> Output {
        self.command(&self.client())
            .arg("push")
            .arg(url)
            .args(args)
            .output()
            .unwrap()
    }

    fn srv_ref(&self, name: &str) -> Option<String> {
        let out = self
            .command(&self.srv())
            .args(["rev-parse", "-q", "--verify", name])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    }

    fn quarantines(&self) -> Vec<String> {
        std::fs::read_dir(self.srv().join("objects"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("tmp_objdir-incoming"))
            .collect()
    }
}

/// Reads the `git://` request packet (`git-receive-pack <path>`).
fn read_request(stream: &mut TcpStream) -> Result<(), String> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).map_err(|e| e.to_string())?;
    let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap();
    let mut body = vec![0u8; n - 4];
    stream.read_exact(&mut body).map_err(|e| e.to_string())?;
    assert!(body.starts_with(b"git-receive-pack "), "request {body:?}");
    let _ = stream.flush();
    Ok(())
}

/// Runs `f` with an empty `PATH` in this process.
fn without_path<T>(f: impl FnOnce() -> T) -> T {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old = std::env::var_os("PATH");
    // SAFETY: the tests of this file run one at a time (`LOCK`) and no
    // other thread of the process reads `PATH` meanwhile.
    unsafe { std::env::set_var("PATH", "") };
    let r = f();
    if let Some(old) = old {
        // SAFETY: as above.
        unsafe { std::env::set_var("PATH", old) };
    }
    r
}

/// Hooks that record what they see and can refuse.
#[derive(Default)]
struct Recorder {
    refuse_pre_receive: bool,
    refuse_update: Option<String>,
    pre: Mutex<Vec<Vec<HookUpdate>>>,
    updates: Mutex<Vec<HookUpdate>>,
    post: Mutex<Vec<Vec<HookUpdate>>>,
    post_update: Mutex<Vec<Vec<String>>>,
    options: Mutex<Vec<String>>,
    /// Whether the new objects were readable in `pre_receive`.
    saw_objects: Mutex<Option<bool>>,
}

impl ReceiveHooks for Recorder {
    fn pre_receive(&self, ctx: &HookContext<'_>, updates: &[HookUpdate]) -> HookVerdict {
        self.pre.lock().unwrap().push(updates.to_vec());
        *self.options.lock().unwrap() = ctx.push_options.to_vec();
        let seen = updates
            .iter()
            .filter(|u| !u.new.is_null())
            .all(|u| ctx.objects.contains(&u.new));
        *self.saw_objects.lock().unwrap() = Some(seen);
        if self.refuse_pre_receive {
            ctx.message("pushes are closed");
            return HookVerdict::Refuse;
        }
        HookVerdict::Accept
    }

    fn update(&self, ctx: &HookContext<'_>, update: &HookUpdate) -> HookVerdict {
        self.updates.lock().unwrap().push(update.clone());
        if self.refuse_update.as_deref() == Some(update.name.as_str()) {
            ctx.message(&format!("{} is protected", update.name));
            return HookVerdict::Refuse;
        }
        HookVerdict::Accept
    }

    fn post_receive(&self, _ctx: &HookContext<'_>, updates: &[HookUpdate]) {
        self.post.lock().unwrap().push(updates.to_vec());
    }

    fn post_update(&self, _ctx: &HookContext<'_>, names: &[String]) {
        self.post_update.lock().unwrap().push(names.to_vec());
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn oid(hex: &str) -> ObjectId {
    ObjectId::from_hex(HashKind::Sha1, hex.as_bytes()).unwrap()
}

#[test]
fn push_is_stored_as_loose_objects_and_hooks_run() {
    let w = World::new();
    let ran = [
        w.marker_hook("pre-receive"),
        w.marker_hook("update"),
        w.marker_hook("post-receive"),
        w.marker_hook("post-update"),
    ];
    w.commit(&[("a.txt", "one\n".into())], "first");
    w.commit(&[("b.txt", "two\n".into())], "second");
    let head = w.stdout(&w.client(), &["rev-parse", "HEAD"]);
    let hooks = Arc::new(Recorder::default());
    let (url, server) = w.serve(Settings::default(), hooks.clone());
    let out = without_path(|| {
        let out = w.push(&url, &["main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(w.srv_ref("refs/heads/main").as_deref(), Some(head.as_str()));
    w.git(&w.srv(), &["fsck", "--strict"]);
    assert!(w.quarantines().is_empty(), "{:?}", w.quarantines());
    // The callbacks saw the push; the scripts did not run.
    let pre = hooks.pre.lock().unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(
        pre[0],
        vec![HookUpdate {
            name: "refs/heads/main".into(),
            old: ObjectId::null(HashKind::Sha1),
            new: oid(&head),
        }]
    );
    assert_eq!(*hooks.saw_objects.lock().unwrap(), Some(true));
    assert_eq!(hooks.updates.lock().unwrap().len(), 1);
    assert_eq!(hooks.post.lock().unwrap().len(), 1);
    assert_eq!(
        *hooks.post_update.lock().unwrap(),
        vec![vec!["refs/heads/main".to_string()]]
    );
    for marker in ran {
        assert!(!marker.exists(), "{} ran", marker.display());
    }
}

#[test]
fn large_push_is_kept_as_a_pack_and_thin_pack_is_completed() {
    let w = World::new();
    let big: String = (0..2000).map(|i| format!("line {i}\n")).collect();
    w.commit(&[("big.txt", big.clone())], "first");
    let settings = Settings {
        unpack_limit: 1,
        ..Settings::default()
    };
    let (url, server) = w.serve(settings.clone(), Arc::new(receive_pack::AcceptAll));
    let out = without_path(|| {
        let out = w.push(&url, &["main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(out.status.success(), "{}", stderr(&out));
    // A small change of the big file goes as a thin pack (delta against
    // the first version, which the server has).
    w.commit(&[("big.txt", format!("{big}one more\n"))], "second");
    let head = w.stdout(&w.client(), &["rev-parse", "HEAD"]);
    let (url, server) = w.serve(settings, Arc::new(receive_pack::AcceptAll));
    let out = without_path(|| {
        let out = w.push(&url, &["main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(w.srv_ref("refs/heads/main").as_deref(), Some(head.as_str()));
    w.git(&w.srv(), &["fsck", "--strict"]);
    let packs: Vec<String> = std::fs::read_dir(w.srv().join("objects/pack"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        packs.iter().filter(|n| n.ends_with(".pack")).count() >= 2,
        "{packs:?}"
    );
    assert!(packs.iter().all(|n| !n.ends_with(".keep")), "{packs:?}");
    assert!(w.quarantines().is_empty());
}

#[test]
fn pre_receive_refusal_leaves_nothing_behind() {
    let w = World::new();
    w.commit(&[("a.txt", "one\n".into())], "first");
    let hooks = Arc::new(Recorder {
        refuse_pre_receive: true,
        ..Recorder::default()
    });
    let (url, server) = w.serve(Settings::default(), hooks.clone());
    let head = w.stdout(&w.client(), &["rev-parse", "HEAD"]);
    let out = without_path(|| {
        let out = w.push(&url, &["main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("remote: pushes are closed"), "{err}");
    assert!(err.contains("pre-receive hook declined"), "{err}");
    assert_eq!(w.srv_ref("refs/heads/main"), None);
    // The quarantine is gone and the objects never reached the repository.
    assert!(w.quarantines().is_empty());
    let has = w
        .command(&w.srv())
        .args(["cat-file", "-e", &head])
        .status()
        .unwrap();
    assert!(!has.success(), "the refused commit is in the repository");
    assert!(hooks.post.lock().unwrap().is_empty());
}

#[test]
fn update_refusal_refuses_one_reference() {
    let w = World::new();
    w.commit(&[("a.txt", "one\n".into())], "first");
    w.git(&w.client(), &["branch", "protected"]);
    let hooks = Arc::new(Recorder {
        refuse_update: Some("refs/heads/protected".into()),
        ..Recorder::default()
    });
    let (url, server) = w.serve(Settings::default(), hooks.clone());
    let out = without_path(|| {
        let out = w.push(&url, &["main", "protected"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("remote: refs/heads/protected is protected"),
        "{err}"
    );
    assert!(err.contains("hook declined"), "{err}");
    assert!(w.srv_ref("refs/heads/main").is_some());
    assert_eq!(w.srv_ref("refs/heads/protected"), None);
    // Only what changed is reported to post-receive.
    let post = hooks.post.lock().unwrap();
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].len(), 1);
    assert_eq!(post[0][0].name, "refs/heads/main");
}

#[test]
fn atomic_push_with_a_refusal_changes_nothing() {
    let w = World::new();
    w.commit(&[("a.txt", "one\n".into())], "first");
    w.git(&w.client(), &["branch", "protected"]);
    let hooks = Arc::new(Recorder {
        refuse_update: Some("refs/heads/protected".into()),
        ..Recorder::default()
    });
    let (url, server) = w.serve(Settings::default(), hooks);
    let out = without_path(|| {
        let out = w.push(&url, &["--atomic", "main", "protected"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(!out.status.success());
    assert_eq!(w.srv_ref("refs/heads/main"), None);
    assert_eq!(w.srv_ref("refs/heads/protected"), None);
}

#[test]
fn push_options_reach_the_hooks_and_non_fast_forward_is_denied() {
    let w = World::new();
    w.commit(&[("a.txt", "one\n".into())], "first");
    let settings = Settings {
        advertise_push_options: true,
        deny_non_fast_forwards: true,
        ..Settings::default()
    };
    let hooks = Arc::new(Recorder::default());
    let (url, server) = w.serve(settings.clone(), hooks.clone());
    let out = without_path(|| {
        let out = w.push(&url, &["-o", "ci.skip", "-o", "topic=x", "main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        *hooks.options.lock().unwrap(),
        vec!["ci.skip".to_string(), "topic=x".to_string()]
    );
    // Rewrite history and force: refused by receive.denyNonFastForwards.
    w.git(&w.client(), &["commit", "-q", "--amend", "-m", "rewritten"]);
    let (url, server) = w.serve(settings, Arc::new(receive_pack::AcceptAll));
    let out = without_path(|| {
        let out = w.push(&url, &["--force", "main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("non-fast-forward"), "{err}");
}

#[test]
fn fsck_objects_push_works() {
    let w = World::new();
    w.commit(&[("a.txt", "one\n".into())], "first");
    let head = w.stdout(&w.client(), &["rev-parse", "HEAD"]);
    let settings = Settings {
        fsck_objects: true,
        ..Settings::default()
    };
    let (url, server) = w.serve(settings, Arc::new(Recorder::default()));
    let out = without_path(|| {
        let out = w.push(&url, &["main"]);
        server.join().unwrap().unwrap();
        out
    });
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(w.srv_ref("refs/heads/main").as_deref(), Some(head.as_str()));
    w.git(&w.srv(), &["fsck", "--strict"]);
}

/// Reads packets up to the next flush.
fn read_until_flush(stream: &mut TcpStream) -> Vec<u8> {
    let mut all = Vec::new();
    loop {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap();
        if n == 0 {
            return all;
        }
        let mut body = vec![0u8; n - 4];
        stream.read_exact(&mut body).unwrap();
        all.extend_from_slice(&body);
    }
}

fn pkt(data: &str) -> Vec<u8> {
    format!("{:04x}{data}", data.len() + 4).into_bytes()
}

#[test]
fn a_pack_without_its_tree_is_refused() {
    // The commit alone, no tree and no blob: git's client never sends
    // that, so the push is spoken by hand.
    let w = World::new();
    w.commit(&[("a.txt", "one\n".into())], "first");
    let head = w.stdout(&w.client(), &["rev-parse", "HEAD"]);
    let mut pack_cmd = w.command(&w.client());
    pack_cmd
        .args(["pack-objects", "--stdout", "-q"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = pack_cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{head}\n").as_bytes())
        .unwrap();
    let pack = child.wait_with_output().unwrap().stdout;
    let hooks = Arc::new(Recorder::default());
    let (url, server) = w.serve(Settings::default(), hooks.clone());
    let addr = url
        .trim_start_matches("git://")
        .split('/')
        .next()
        .unwrap()
        .to_string();
    let reply = without_path(|| {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(&pkt("git-receive-pack /srv.git\0host=localhost\0"))
            .unwrap();
        read_until_flush(&mut s);
        let zero = "0".repeat(40);
        s.write_all(&pkt(&format!(
            "{zero} {head} refs/heads/x\0report-status\n"
        )))
        .unwrap();
        s.write_all(b"0000").unwrap();
        s.write_all(&pack).unwrap();
        let mut reply = Vec::new();
        s.read_to_end(&mut reply).unwrap();
        server.join().unwrap().unwrap();
        String::from_utf8_lossy(&reply).into_owned()
    });
    assert!(reply.contains("unpack ok"), "{reply}");
    assert!(
        reply.contains("ng refs/heads/x missing necessary objects"),
        "{reply}"
    );
    assert_eq!(w.srv_ref("refs/heads/x"), None);
    assert!(w.quarantines().is_empty());
    let has = w
        .command(&w.srv())
        .args(["cat-file", "-e", &head])
        .status()
        .unwrap();
    assert!(!has.success(), "the commit reached the repository");
    assert!(hooks.pre.lock().unwrap().is_empty());
}
