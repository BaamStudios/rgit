// SPDX-License-Identifier: MIT
//! Process handling on Windows (#682): the pager, a pipe whose reader is
//! gone (status 141), `HOME` derived from the Windows variables, the
//! system configuration of Git for Windows and `usr/bin` on the `PATH` of
//! hooks. The expected values are what Git for Windows 2.56.1 does.
//!
//! The Ctrl+C cleanup of lock files is tested in `rgit-fs`
//! (`tests/signals_windows.rs`).
#![cfg(windows)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

/// A scratch directory with a home directory and a repository in it.
struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("home")).unwrap();
        Env { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    /// `program` with no configuration of the user or the machine.
    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut c = Command::new(program.as_ref());
        c.current_dir(self.repo())
            .env("HOME", self.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_PAGER")
            .env_remove("PAGER")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com");
        c
    }

    fn rgit(&self) -> Command {
        self.command(RGIT)
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self.rgit().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// A repository with one commit whose message is `message`.
    fn init(&self, message: &str) {
        std::fs::create_dir(self.repo()).unwrap();
        self.run(&["init", "-q"]);
        let file = self.dir.path().join("message.txt");
        std::fs::write(&file, message).unwrap();
        self.run(&[
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            file.to_str().unwrap(),
        ]);
    }
}

const RUNNER: &str = "RGIT_TEST_CONSOLE_RUNNER";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Entry of the process that [`Env::in_console`] starts: it has a console
/// (without a window), runs rgit with the console as standard input,
/// output and error, and reports the exit status of rgit.
#[test]
fn console_runner() {
    let Ok(spec) = std::env::var(RUNNER) else {
        return;
    };
    let args: Vec<&str> = spec.split('\u{1f}').collect();
    let out = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONOUT$")
        .unwrap();
    let input = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$")
        .unwrap();
    let status = Command::new(RGIT)
        .args(args)
        .stdin(input)
        .stderr(out.try_clone().unwrap())
        .stdout(out)
        .status()
        .unwrap();
    println!("RUNNER-EXIT {}", status.code().unwrap_or(-1));
}

impl Env {
    /// Runs rgit with a console as its standard streams (a pager starts
    /// only for a terminal); returns its exit status.
    fn in_console(&self, args: &[&str]) -> i32 {
        use std::os::windows::process::CommandExt;
        let out = self
            .command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "console_runner",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RUNNER, args.join("\u{1f}"))
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .find_map(|l| {
                l.trim_end()
                    .rsplit("RUNNER-EXIT ")
                    .next()
                    .filter(|_| l.contains("RUNNER-EXIT"))
            })
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("no exit status of rgit: {text}"))
    }
}

/// `path` the way a shell script in Git for Windows writes it.
fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

// ---------------------------------------------------------------- pipes

/// A command that writes more than a pipe holds, whose reader goes away:
/// Git for Windows ends with 141 (128 + SIGPIPE) and says nothing.
#[test]
fn log_into_a_closed_pipe_ends_with_141() {
    let env = Env::new();
    env.init(&format!("subject\n\n{}\n", "x".repeat(2_000_000)));
    for args in [&["log"][..], &["show", "HEAD"], &["log", "--format=%B"]] {
        let mut child = env
            .rgit()
            .arg("--no-pager")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut first = [0u8; 8];
        child.stdout.take().unwrap().read_exact(&mut first).unwrap();
        // The reader is gone: dropped with the line above.
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(141), "{args:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {:?}", out.stderr);
    }
}

/// A reader that is gone after the command has written everything is no
/// error: the output fitted in the pipe, nothing was lost.
#[test]
fn complete_output_before_the_reader_goes_is_no_error() {
    let env = Env::new();
    env.init("one\n");
    let mut child = env
        .rgit()
        .args(["rev-parse", "HEAD"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait for the end before the pipe is read or closed.
    let status = child.wait().unwrap();
    drop(child.stdout.take());
    assert_eq!(status.code(), Some(0));
}

/// Output that goes to a file is no pipe: no status 141.
#[test]
fn output_to_a_file_is_complete() {
    let env = Env::new();
    env.init(&format!("subject\n\n{}\n", "x".repeat(300_000)));
    let file = env.dir.path().join("log.txt");
    let st = env
        .rgit()
        .args(["--no-pager", "log"])
        .stdout(std::fs::File::create(&file).unwrap())
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(0));
    assert!(std::fs::metadata(&file).unwrap().len() > 300_000);
}

// ---------------------------------------------------------------- pager

/// With a terminal as standard output the pager is started and gets the
/// output; rgit waits for it to end, so the file is complete when rgit has
/// returned.
#[test]
fn pager_is_started_and_waited_for() {
    let env = Env::new();
    env.init("the subject\n");
    let out = env.dir.path().join("paged.txt");
    let pager = format!("sleep 1; cat > \"{}\"", slashes(&out));
    let code = env.in_console(&["-c", &format!("core.pager={pager}"), "log", "--format=%s"]);
    assert_eq!(code, 0);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "the subject\n");
}

/// The exit status of the pager is not the status of the command.
#[test]
fn pager_exit_status_is_ignored() {
    let env = Env::new();
    env.init("the subject\n");
    let out = env.dir.path().join("paged.txt");
    let pager = format!("cat > \"{}\"; exit 3", slashes(&out));
    let code = env.in_console(&["-c", &format!("core.pager={pager}"), "log", "--format=%s"]);
    assert_eq!(code, 0);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "the subject\n");
}

/// `--no-pager` and a standard output that is no terminal: no pager.
#[test]
fn no_pager_without_a_terminal() {
    let env = Env::new();
    env.init("the subject\n");
    let out = env.dir.path().join("paged.txt");
    let pager = format!("cat > \"{}\"", slashes(&out));
    // Not a terminal, even with `-p` (as in git).
    let o = env
        .rgit()
        .args([
            "-c",
            &format!("core.pager={pager}"),
            "-p",
            "log",
            "--format=%s",
        ])
        .output()
        .unwrap();
    assert_eq!(o.stdout, b"the subject\n");
    assert!(!out.exists());
    // A terminal, but no pager asked for.
    let code = env.in_console(&[
        "-c",
        &format!("core.pager={pager}"),
        "--no-pager",
        "log",
        "--format=%s",
    ]);
    assert_eq!(code, 0);
    assert!(!out.exists());
}

// ----------------------------------------------------------------- HOME

/// Runs `config --global` with `HOME` unset and the other variables as
/// given; it creates the file where the global configuration lives.
fn write_global_config(env: &Env, userprofile: Option<&Path>, home_drive_path: Option<&Path>) {
    let mut c = env.rgit();
    c.env_remove("HOME")
        .env_remove("HOMEDRIVE")
        .env_remove("HOMEPATH")
        .env_remove("USERPROFILE")
        .args(["config", "--global", "test.home", "x"]);
    if let Some(p) = userprofile {
        c.env("USERPROFILE", p);
    }
    if let Some(p) = home_drive_path {
        let text = p.to_str().unwrap();
        c.env("HOMEDRIVE", &text[..2]).env("HOMEPATH", &text[2..]);
    }
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Git for Windows sets `HOME` when it is unset: `HOMEDRIVE` + `HOMEPATH`
/// if that directory exists, else `USERPROFILE`.
#[test]
fn home_comes_from_the_windows_variables() {
    let env = Env::new();
    std::fs::create_dir(env.repo()).unwrap();
    let profile = env.dir.path().join("profile");
    let drive_path = env.dir.path().join("drivepath");
    std::fs::create_dir(&profile).unwrap();
    std::fs::create_dir(&drive_path).unwrap();

    // HOMEDRIVE + HOMEPATH win over USERPROFILE.
    write_global_config(&env, Some(&profile), Some(&drive_path));
    assert!(drive_path.join(".gitconfig").is_file());
    assert!(!profile.join(".gitconfig").exists());

    // Without them, or if their directory is missing: USERPROFILE.
    write_global_config(&env, Some(&profile), None);
    assert!(profile.join(".gitconfig").is_file());
    std::fs::remove_file(profile.join(".gitconfig")).unwrap();
    let missing = env.dir.path().join("missing");
    write_global_config(&env, Some(&profile), Some(&missing));
    assert!(profile.join(".gitconfig").is_file());
    assert!(!missing.exists());
}

/// A `HOME` that is set stays.
#[test]
fn home_that_is_set_is_kept() {
    let env = Env::new();
    std::fs::create_dir(env.repo()).unwrap();
    let profile = env.dir.path().join("profile");
    std::fs::create_dir(&profile).unwrap();
    let st = env
        .rgit()
        .env("USERPROFILE", &profile)
        .args(["config", "--global", "test.home", "x"])
        .output()
        .unwrap();
    assert!(st.status.success());
    assert!(env.home().join(".gitconfig").is_file());
    assert!(!profile.join(".gitconfig").exists());
}

// ------------------------------------------------------ system gitconfig

/// The system configuration is `<install>/etc/gitconfig` of the Git for
/// Windows tree the program is in (`<install>/<system>/bin/git.exe`).
#[test]
fn system_gitconfig_is_in_the_installation() {
    let env = Env::new();
    std::fs::create_dir(env.repo()).unwrap();
    let root = env.dir.path().join("gfw");
    let bin = root.join("ucrt64").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("usr").join("bin")).unwrap();
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(
        root.join("etc").join("gitconfig"),
        "[test]\n\tmarker = system\n",
    )
    .unwrap();
    let exe = bin.join("git.exe");
    std::fs::copy(RGIT, &exe).unwrap();

    let out = env
        .command(&exe)
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .env_remove("GIT_CONFIG_SYSTEM")
        .args(["config", "--show-origin", "--get", "test.marker"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.starts_with("file:"), "{text}");
    assert!(text.contains(&slashes(&root).to_lowercase()), "{text}");
    assert!(text.trim_end().ends_with("etc/gitconfig\tsystem"), "{text}");
}

// ----------------------------------------------------------------- PATH

/// Hooks run through `sh`; like Git for Windows, rgit puts the `usr/bin`
/// of the installation on their `PATH`, so that `sleep` and `cat` are found
/// also when rgit.exe is not inside the installation.
#[test]
fn hooks_find_the_unix_tools() {
    let Some(sh) = ["sh.exe"].iter().find_map(|n| find_in_path(n)) else {
        eprintln!("skipped: no Git for Windows");
        return;
    };
    let _ = sh;
    let env = Env::new();
    env.init("one\n");
    let hook = env.repo().join(".git").join("hooks").join("pre-commit");
    let out = env.dir.path().join("hook-path.txt");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nsleep 0 || exit 11\ncat /dev/null || exit 12\necho \"$PATH\" > \"{}\"\n",
            slashes(&out)
        ),
    )
    .unwrap();
    // Without the Unix tools in the PATH of the test itself.
    let clean: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .filter(|d| {
            let d = d.to_string_lossy().to_lowercase().replace('\\', "/");
            !(d.ends_with("/usr/bin") || d.ends_with("/bin") && d.contains("/git/"))
                && !d.ends_with("/mingw64/bin")
                && !d.ends_with("/ucrt64/bin")
        })
        .collect();
    let o = env
        .rgit()
        .env("PATH", std::env::join_paths(clean).unwrap())
        .env_remove("MSYSTEM")
        .args(["commit", "-q", "--allow-empty", "-m", "two"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{:?} {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    let path = std::fs::read_to_string(&out).unwrap();
    assert!(path.contains("/usr/bin"), "{path}");
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .or_else(|| {
            let p = PathBuf::from(r"C:\Program Files\Git\usr\bin").join(name);
            p.is_file().then_some(p)
        })
}

// ------------------------------------------------------ credential-cache

/// `credential-cache` keeps credentials in a daemon behind a Unix domain
/// socket, as Git for Windows does (the socket is a file below
/// `~/.cache/git/credential`).
#[test]
fn credential_cache_stores_and_forgets() {
    use std::io::Write;
    let env = Env::new();
    std::fs::create_dir(env.repo()).unwrap();
    let cache = |action: &str, input: &str| -> String {
        let mut child = env
            .rgit()
            .args(["credential-cache", "--timeout", "60", action])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{action}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let query = "protocol=https\nhost=example.com\n\n";
    // Nothing is stored, and asking starts no daemon.
    assert_eq!(cache("get", query), "");
    assert!(!env.home().join(".cache").exists());
    cache(
        "store",
        "protocol=https\nhost=example.com\nusername=u\npassword=p\n\n",
    );
    // `exists` cannot look at a socket file on Windows.
    let socket = env.home().join(".cache/git/credential/socket");
    assert!(std::fs::symlink_metadata(&socket).is_ok());
    let answer = cache("get", query);
    assert!(answer.contains("username=u\n"), "{answer}");
    assert!(answer.contains("password=p\n"), "{answer}");
    cache("exit", "");
    // The daemon removes its socket when it ends.
    for _ in 0..100 {
        if std::fs::symlink_metadata(&socket).is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(std::fs::symlink_metadata(&socket).is_err());
}

// ---------------------------------------------------------------- daemon

/// `daemon` listens on Windows too: a clone over `git://` is served by a
/// child process that has the connection as its standard input and output.
#[test]
fn daemon_serves_a_clone() {
    let env = Env::new();
    env.init("served\n");
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut daemon = env
        .rgit()
        .current_dir(env.dir.path())
        .arg("daemon")
        .args(["--export-all", "--listen=127.0.0.1", "--reuseaddr"])
        .arg(format!("--port={port}"))
        .arg(format!("--base-path={}", env.dir.path().display()))
        .arg(env.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let up = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    });
    let result = if up {
        env.rgit()
            .current_dir(env.dir.path())
            .args([
                "clone",
                "-q",
                &format!("git://127.0.0.1:{port}/repo"),
                "copy",
            ])
            .output()
            .unwrap()
    } else {
        daemon.kill().unwrap();
        panic!("the daemon does not listen");
    };
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let log = env
        .rgit()
        .current_dir(env.dir.path().join("copy"))
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(log.stdout, b"served\n");
}
