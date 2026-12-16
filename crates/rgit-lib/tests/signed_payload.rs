// SPDX-License-Identifier: MIT
//! Signed payload access (rgit-cove #70): the signature and the signed
//! bytes of commits and tags, checked by `ssh-keygen -Y verify` and
//! `gpg --verify` with throwaway keys, and against `git cat-file`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rgit::{Error, ObjectId, OpenOptions, Repository, SignatureFormat, SignedPayload};

#[allow(dead_code)]
fn assert_send<T: Send>() {}
#[allow(dead_code)]
fn send_types() {
    assert_send::<SignedPayload>();
    assert_send::<SignatureFormat>();
}

struct Env {
    root: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("home")).unwrap();
        let gh = root.path().join("gnupg");
        std::fs::create_dir(&gh).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Env { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn cmd(&self, program: &str, dir: &Path) -> Command {
        let mut c = Command::new(program);
        c.current_dir(dir)
            .env("HOME", self.path("home"))
            .env("GNUPGHOME", gnupg_home(&self.path("gnupg")))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "A U Thor")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A U Thor")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, program: &str, dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = self.cmd(program, dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Vec<u8> {
        self.run("git", dir, args)
    }
}

/// The value of `GNUPGHOME` for `path`. The gpg of Git for Windows is an
/// MSYS program and reads a native `C:\...` path as a relative one; it
/// understands `/c/...`.
fn gnupg_home(path: &Path) -> std::ffi::OsString {
    let text = path.to_string_lossy();
    let b = text.as_bytes();
    if cfg!(windows) && b.len() > 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        let rest = text[2..].replace('\\', "/");
        return format!("/{}{rest}", b[0].to_ascii_lowercase() as char).into();
    }
    path.as_os_str().to_owned()
}

fn have(program: &str, arg: &str) -> bool {
    Command::new(program)
        .arg(arg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn open(dir: &Path) -> Repository {
    OpenOptions::isolated().open(dir).unwrap()
}

fn id_of(env: &Env, dir: &Path, rev: &str) -> ObjectId {
    let hex = String::from_utf8(env.git(dir, &["rev-parse", rev])).unwrap();
    open(dir).rev_parse(hex.trim()).unwrap()
}

fn raw(env: &Env, dir: &Path, kind: &str, rev: &str) -> Vec<u8> {
    env.git(dir, &["cat-file", kind, rev])
}

/// The commit without its `gpgsig` header, from `git cat-file`.
fn strip_gpgsig(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut in_header = true;
    let mut skip = false;
    for line in data.split_inclusive(|&b| b == b'\n') {
        if in_header {
            if line == b"\n" {
                in_header = false;
            } else if line.starts_with(b"gpgsig") {
                skip = true;
                continue;
            } else if skip && line.starts_with(b" ") {
                continue;
            } else {
                skip = false;
            }
        }
        out.push_all(line);
    }
    out
}

trait PushAll {
    fn push_all(&mut self, s: &[u8]);
}
impl PushAll for Vec<u8> {
    fn push_all(&mut self, s: &[u8]) {
        self.extend_from_slice(s);
    }
}

fn init(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let dir = env.path(name);
    std::fs::create_dir(&dir).unwrap();
    let mut args = vec!["init", "-q", "-b", "main"];
    args.extend_from_slice(extra);
    env.git(&dir, &args);
    dir
}

#[test]
fn ssh_commit_and_tag() {
    if !have("ssh-keygen", "-?") {
        eprintln!("skipping: no ssh-keygen");
        return;
    }
    let env = Env::new();
    let key = env.path("key");
    env.run(
        "ssh-keygen",
        env.root.path(),
        &[
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "a@example.com",
            "-f",
            key.to_str().unwrap(),
        ],
    );
    let pubkey = std::fs::read_to_string(env.path("key.pub")).unwrap();
    let allowed = env.path("allowed");
    std::fs::write(
        &allowed,
        format!("a@example.com namespaces=\"git\" {pubkey}"),
    )
    .unwrap();

    for (name, extra) in [("sha1", vec![]), ("sha256", vec!["--object-format=sha256"])] {
        let dir = init(&env, name, &extra);
        let sign = ["-c", "gpg.format=ssh", "-c"];
        let keyarg = format!("user.signingkey={}", key.display());
        env.git(&dir, &["commit", "-q", "--allow-empty", "-m", "unsigned"]);
        let mut a = sign.to_vec();
        a.extend([
            keyarg.as_str(),
            "commit",
            "-q",
            "--allow-empty",
            "-S",
            "-m",
            "signed\n\nbody",
        ]);
        env.git(&dir, &a);
        let mut a = sign.to_vec();
        a.extend([keyarg.as_str(), "tag", "-s", "-m", "signed tag", "st"]);
        env.git(&dir, &a);
        env.git(&dir, &["tag", "-a", "-m", "plain", "pt"]);

        let repo = open(&dir);
        assert!(
            repo.commit_signature(&id_of(&env, &dir, "HEAD~1"))
                .unwrap()
                .is_none()
        );
        assert!(
            repo.tag_signature(&id_of(&env, &dir, "pt"))
                .unwrap()
                .is_none()
        );

        let sc = repo
            .commit_signature(&id_of(&env, &dir, "HEAD"))
            .unwrap()
            .unwrap();
        assert_eq!(sc.format(), SignatureFormat::Ssh);
        assert_eq!(
            sc.payload(),
            strip_gpgsig(&raw(&env, &dir, "commit", "HEAD"))
        );
        ssh_verify(&env, &allowed, &sc, "commit");

        let st = repo
            .tag_signature(&id_of(&env, &dir, "st"))
            .unwrap()
            .unwrap();
        assert_eq!(st.format(), SignatureFormat::Ssh);
        let tag = raw(&env, &dir, "tag", "st");
        assert_eq!([st.payload(), st.signature()].concat(), tag);
        ssh_verify(&env, &allowed, &st, "tag");

        // Wrong object types are typed errors.
        let head = id_of(&env, &dir, "HEAD");
        assert!(matches!(
            repo.tag_signature(&head),
            Err(Error::Corrupt { .. })
        ));
        assert!(matches!(
            repo.commit_signature(&id_of(&env, &dir, "st")),
            Err(Error::Corrupt { .. })
        ));
    }
}

fn ssh_verify(env: &Env, allowed: &Path, s: &SignedPayload, label: &str) {
    let sig = env.path(&format!("{label}.sig"));
    std::fs::write(&sig, s.signature()).unwrap();
    let mut child = env
        .cmd("ssh-keygen", env.root.path())
        .args(["-Y", "verify", "-n", "git", "-I", "a@example.com", "-f"])
        .arg(allowed)
        .arg("-s")
        .arg(&sig)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), s.payload()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A changed payload does not verify.
    let mut child = env
        .cmd("ssh-keygen", env.root.path())
        .args(["-Y", "verify", "-n", "git", "-I", "a@example.com", "-f"])
        .arg(allowed)
        .arg("-s")
        .arg(&sig)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"tampered").unwrap();
    assert!(!child.wait().unwrap().success());
}

#[test]
fn gpg_commit_and_tag() {
    if !have("gpg", "--version") {
        eprintln!("skipping: no gpg");
        return;
    }
    let env = Env::new();
    env.run(
        "gpg",
        env.root.path(),
        &[
            "--batch",
            "--passphrase",
            "",
            "--quick-gen-key",
            "a@example.com",
            "ed25519",
            "sign",
            "never",
        ],
    );
    for (name, extra) in [("sha1", vec![]), ("sha256", vec!["--object-format=sha256"])] {
        let dir = init(&env, name, &extra);
        env.git(&dir, &["commit", "-q", "--allow-empty", "-m", "unsigned"]);
        env.git(
            &dir,
            &[
                "-c",
                "user.signingkey=a@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-S",
                "-m",
                "signed",
            ],
        );
        env.git(
            &dir,
            &[
                "-c",
                "user.signingkey=a@example.com",
                "tag",
                "-s",
                "-m",
                "signed tag",
                "st",
            ],
        );

        let repo = open(&dir);
        assert!(
            repo.commit_signature(&id_of(&env, &dir, "HEAD~1"))
                .unwrap()
                .is_none()
        );

        let sc = repo
            .commit_signature(&id_of(&env, &dir, "HEAD"))
            .unwrap()
            .unwrap();
        assert_eq!(sc.format(), SignatureFormat::OpenPgp);
        assert_eq!(
            sc.payload(),
            strip_gpgsig(&raw(&env, &dir, "commit", "HEAD"))
        );
        gpg_verify(&env, &sc, "commit");

        let st = repo
            .tag_signature(&id_of(&env, &dir, "st"))
            .unwrap()
            .unwrap();
        assert_eq!(st.format(), SignatureFormat::OpenPgp);
        assert_eq!(
            [st.payload(), st.signature()].concat(),
            raw(&env, &dir, "tag", "st")
        );
        gpg_verify(&env, &st, "tag");
    }
}

fn gpg_verify(env: &Env, s: &SignedPayload, label: &str) {
    let sig = env.path(&format!("{label}.asc"));
    let payload = env.path(&format!("{label}.payload"));
    std::fs::write(&sig, s.signature()).unwrap();
    std::fs::write(&payload, s.payload()).unwrap();
    env.run(
        "gpg",
        env.root.path(),
        &[
            "--batch",
            "--verify",
            sig.to_str().unwrap(),
            payload.to_str().unwrap(),
        ],
    );
    std::fs::write(&payload, b"tampered").unwrap();
    let out = env
        .cmd("gpg", env.root.path())
        .args(["--batch", "--verify"])
        .arg(&sig)
        .arg(&payload)
        .output()
        .unwrap();
    assert!(!out.status.success());
}

/// SHA-1 repository, commit carrying both headers: the one for the
/// repository's hash is returned, and neither is part of the payload.
#[test]
fn header_selection_and_continuation() {
    let env = Env::new();
    let dir = init(&env, "hdr", &[]);
    env.git(&dir, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let tree = String::from_utf8(env.git(&dir, &["rev-parse", "HEAD^{tree}"])).unwrap();
    let body = format!(
        "tree {}author A <a@e> 1 +0000\ncommitter A <a@e> 1 +0000\n\
         gpgsig-sha256 -----BEGIN PGP SIGNATURE-----\n \n other\n -----END PGP SIGNATURE-----\n\
         gpgsig -----BEGIN PGP SIGNATURE-----\n \n one\n -----END PGP SIGNATURE-----\n\nmsg\n",
        tree
    );
    let file = env.path("obj");
    std::fs::write(&file, &body).unwrap();
    let hex = String::from_utf8(env.git(
        &dir,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            file.to_str().unwrap(),
        ],
    ))
    .unwrap();
    let repo = open(&dir);
    let id = repo.rev_parse(hex.trim()).unwrap();
    let s = repo.commit_signature(&id).unwrap().unwrap();
    assert_eq!(
        s.signature(),
        b"-----BEGIN PGP SIGNATURE-----\n\none\n-----END PGP SIGNATURE-----\n"
    );
    assert_eq!(
        s.payload(),
        format!(
            "tree {}author A <a@e> 1 +0000\ncommitter A <a@e> 1 +0000\n\nmsg\n",
            tree
        )
        .as_bytes()
    );
}

#[test]
fn unsigned_and_missing() {
    let env = Env::new();
    let dir = init(&env, "u", &[]);
    env.git(&dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
    env.git(&dir, &["tag", "-a", "-m", "t", "t"]);
    let repo = open(&dir);
    assert!(
        repo.commit_signature(&id_of(&env, &dir, "HEAD"))
            .unwrap()
            .is_none()
    );
    assert!(
        repo.tag_signature(&id_of(&env, &dir, "t"))
            .unwrap()
            .is_none()
    );
    let missing = ObjectId::from_hex(
        rgit::HashKind::Sha1,
        b"1234567890123456789012345678901234567890",
    )
    .unwrap();
    assert!(matches!(
        repo.commit_signature(&missing),
        Err(Error::ObjectNotFound { .. })
    ));
}

#[test]
fn format_detection() {
    let d = SignatureFormat::detect;
    assert_eq!(
        d(b"-----BEGIN PGP SIGNATURE-----\n"),
        SignatureFormat::OpenPgp
    );
    assert_eq!(
        d(b"-----BEGIN PGP MESSAGE-----\n"),
        SignatureFormat::OpenPgp
    );
    assert_eq!(d(b"-----BEGIN SSH SIGNATURE-----\n"), SignatureFormat::Ssh);
    assert_eq!(
        d(b"-----BEGIN SIGNED MESSAGE-----\nMIAG\n-----END SIGNED MESSAGE-----\n"),
        SignatureFormat::X509
    );
    assert_eq!(d(b"hello"), SignatureFormat::Unknown);
    assert_eq!(d(b""), SignatureFormat::Unknown);
}
