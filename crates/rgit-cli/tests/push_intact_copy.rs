// SPDX-License-Identifier: MIT
//! `push` looks for an intact copy of an object that does not hash to its id
//! before it refuses to send it (#958): another pack, the loose object, an
//! alternate. The reference git sends such an object unchecked and the
//! receiver rejects the push, so these cases are not compared with it; the
//! reference only builds the repositories and checks the receiving side.
//!
//! Without an intact copy rgit still refuses (the deliberate difference of
//! t5504 cases 6-9, #528).

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use rgit_difftest::Fixture;

/// A source repository with one commit whose blob `f1` is the object the
/// tests damage, and an empty bare destination.
struct Repo {
    fx: Fixture,
    blob: String,
    content: Vec<u8>,
}

impl Repo {
    fn new() -> Option<Repo> {
        let f1: String = (1..=2000).map(|i| format!("{i}\n")).collect();
        let f2: String = (3000..=5000).map(|i| format!("{i}\n")).collect();
        let fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q", "-b", "main"])
            .write("f1", &f1)
            .write("f2", &f2)
            .git(["add", "f1", "f2"])
            .git(["commit", "-q", "-m", "one"])
            .git(["repack", "-adq"])
            .git(["init", "-q", "--bare", "dst"]);
        if fx.is_skipped() {
            return None;
        }
        let blob = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:f1"]))
            .expect("utf8")
            .trim()
            .to_string();
        Some(Repo {
            fx,
            blob,
            content: f1.into_bytes(),
        })
    }

    fn objects(&self) -> PathBuf {
        self.fx.work_dir().join(".git/objects")
    }

    fn pack_dir(&self) -> PathBuf {
        self.objects().join("pack")
    }

    /// The only pack of the source.
    fn pack(&self) -> PathBuf {
        let mut packs: Vec<PathBuf> = fs::read_dir(self.pack_dir())
            .expect("pack dir")
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "pack"))
            .collect();
        assert_eq!(packs.len(), 1);
        packs.remove(0)
    }

    /// Run the reference git in `dir` with `stdin`.
    fn git_in(&self, dir: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(self.fx.reference_git())
            .args(args)
            .current_dir(dir)
            .envs(self.base_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("git");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin.as_bytes())
            .expect("write");
        child.wait_with_output().expect("wait")
    }

    fn base_env(&self) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("HOME", self.fx.home_dir()),
            ("XDG_CONFIG_HOME", self.fx.home_dir().join(".config")),
            ("GIT_CONFIG_NOSYSTEM", PathBuf::from("1")),
        ]
    }

    /// Replace the pack by one without the damaged blob.
    fn drop_blob_from_packs(&self) {
        let work = self.fx.work_dir();
        let listed = self.git_in(&work, &["rev-list", "--objects", "--all"], "");
        let ids: String = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter_map(|l| l.split(' ').next())
            .filter(|id| *id != self.blob)
            .map(|id| format!("{id}\n"))
            .collect();
        let tmp = work.join(".git/newpack");
        let out = self.git_in(
            &work,
            &["pack-objects", "-q", tmp.to_str().expect("utf8")],
            &ids,
        );
        assert!(out.status.success(), "pack-objects");
        for e in fs::read_dir(self.pack_dir()).expect("pack dir") {
            let p = e.expect("entry").path();
            make_writable(&p);
            fs::remove_file(p).expect("remove");
        }
        for e in fs::read_dir(work.join(".git")).expect(".git") {
            let p = e.expect("entry").path();
            let name = p.file_name().expect("name").to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix("newpack") {
                fs::rename(&p, self.pack_dir().join(format!("pack{rest}"))).expect("move");
            }
        }
    }

    /// An alternate object directory (a bare clone: everything packed).
    fn alternate_with_pack(&self) -> PathBuf {
        let alt = self.fx.work_dir().join("alt.git");
        let out = self.git_in(
            &self.fx.work_dir(),
            &["clone", "-q", "--bare", ".", alt.to_str().expect("utf8")],
            "",
        );
        assert!(out.status.success(), "clone");
        alt.join("objects")
    }

    fn use_alternate(&self, objects: &Path) {
        let info = self.objects().join("info");
        fs::create_dir_all(&info).expect("info");
        fs::write(info.join("alternates"), format!("{}\n", objects.display())).expect("alternates");
    }

    fn push(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rgit"))
            .args(["push", "dst", "main"])
            .current_dir(self.fx.work_dir())
            .envs(self.base_env())
            .output()
            .expect("rgit")
    }

    /// Whether the destination has `main` and passes `fsck`.
    fn destination_ok(&self) -> bool {
        let dst = self.fx.work_dir().join("dst");
        let refs = self.git_in(
            &dst,
            &["rev-parse", "--verify", "-q", "refs/heads/main"],
            "",
        );
        let fsck = self.git_in(&dst, &["fsck", "--strict"], "");
        refs.status.success() && fsck.status.success()
    }
}

fn make_writable(p: &Path) {
    let mut perm = fs::metadata(p).expect("meta").permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    fs::set_permissions(p, perm).expect("chmod");
}

/// A loose object file of the blob `id` holding `content`.
fn write_loose(objects: &Path, id: &str, content: &[u8]) {
    let dir = objects.join(&id[..2]);
    fs::create_dir_all(&dir).expect("dir");
    let file = dir.join(&id[2..]);
    if file.exists() {
        make_writable(&file);
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(format!("blob {}\0", content.len()).as_bytes())
        .expect("header");
    z.write_all(content).expect("content");
    fs::write(file, z.finish().expect("finish")).expect("write");
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The copy used first is wrong; the intact one is packed in an alternate.
#[test]
fn intact_copy_in_an_alternate_pack() {
    let Some(r) = Repo::new() else { return };
    let alt = r.alternate_with_pack();
    r.drop_blob_from_packs();
    write_loose(&r.objects(), &r.blob, b"bye\n");
    r.use_alternate(&alt);
    let out = r.push();
    let err = stderr(&out);
    assert!(out.status.success(), "push failed: {err}");
    assert!(r.destination_ok());
    assert!(err.contains(&r.blob), "names the object: {err}");
    assert!(
        err.contains("using the intact copy in") && err.contains("alt.git"),
        "says where the copy came from: {err}"
    );
}

/// The intact copy is a loose object of an alternate.
#[test]
fn intact_copy_in_an_alternate_loose_object() {
    let Some(r) = Repo::new() else { return };
    let alt = r.fx.work_dir().join("alt.git/objects");
    fs::create_dir_all(&alt).expect("alt");
    write_loose(&alt, &r.blob, &r.content);
    r.drop_blob_from_packs();
    write_loose(&r.objects(), &r.blob, b"bye\n");
    r.use_alternate(&alt);
    let out = r.push();
    let err = stderr(&out);
    assert!(out.status.success(), "push failed: {err}");
    assert!(r.destination_ok());
    assert!(err.contains("using the intact copy in"), "{err}");
}

/// No intact copy anywhere: the push is refused as before (t5504 6-9).
#[test]
fn no_intact_copy_refuses_as_before() {
    let Some(r) = Repo::new() else { return };
    r.drop_blob_from_packs();
    write_loose(&r.objects(), &r.blob, b"bye\n");
    let out = r.push();
    let err = stderr(&out);
    assert!(!out.status.success(), "push must fail");
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!(
            "object {} is corrupt: its content does not match its id",
            r.blob
        )),
        "{err}"
    );
    assert!(!err.contains("using the intact copy"), "{err}");
    assert!(!r.destination_ok());
}

/// A damaged packed copy with an intact loose one pushes without a refusal.
#[test]
fn damaged_pack_entry_with_intact_copy_elsewhere() {
    let Some(r) = Repo::new() else { return };
    // The loose copy first (the pack still has the object).
    write_loose(&r.objects(), &r.blob, &r.content);
    let pack = r.pack();
    let idx = pack.with_extension("idx");
    let verify = r.git_in(
        &r.fx.work_dir(),
        &["verify-pack", "-v", idx.to_str().expect("utf8")],
        "",
    );
    let text = String::from_utf8_lossy(&verify.stdout).into_owned();
    let offset: usize = text
        .lines()
        .find(|l| l.starts_with(&r.blob))
        .and_then(|l| l.split_whitespace().nth(4))
        .and_then(|o| o.parse().ok())
        .expect("offset");
    make_writable(&pack);
    let mut bytes = fs::read(&pack).expect("pack");
    bytes[offset + 8] ^= 0xff;
    bytes[offset + 9] ^= 0xff;
    fs::write(&pack, bytes).expect("damage");
    let out = r.push();
    assert!(out.status.success(), "push failed: {}", stderr(&out));
    assert!(r.destination_ok());
}
