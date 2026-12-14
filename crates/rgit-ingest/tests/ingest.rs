// SPDX-License-Identifier: MIT
//! The ingestion library against packs made by the `git` binary.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use rgit_hash::{HashKind, ObjectId};
use rgit_ingest::{
    Checks, Disconnected, FsckSettings, Level, PackSettings, Quarantine, Report, StoreParams,
    UnpackError, UnpackParams, check_connected, store_pack, unpack_objects,
};
use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};
use rgit_pack::index_pack::Options;

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> Repo {
        let r = Repo {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(r.dir.path().join("home")).unwrap();
        r.git(&["init", "-q", "-b", "main", "."], None);
        r
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str], input: Option<&[u8]>) -> Vec<u8> {
        let mut c = Command::new("git");
        c.current_dir(self.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.path().join("home"))
            .env("XDG_CONFIG_HOME", self.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if let Some(data) = input {
            stdin.write_all(data).unwrap();
        }
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.git(args, None))
            .unwrap()
            .trim()
            .to_string()
    }

    fn commit(&self, name: &str, content: &str) -> String {
        std::fs::write(self.path().join(name), content).unwrap();
        self.git(&["add", "-A"], None);
        self.git(&["commit", "-q", "-m", name], None);
        self.text(&["rev-parse", "HEAD"])
    }

    fn objects(&self) -> PathBuf {
        self.path().join(".git/objects")
    }

    fn odb(&self) -> ObjectDatabase {
        ObjectDatabase::open_with_packs(
            self.objects(),
            HashKind::Sha1,
            LooseOptions::default(),
            &ObjectDirs::default(),
        )
    }

    /// A pack of `revs` (what `git pack-objects --revs` lists).
    fn pack(&self, revs: &str) -> Vec<u8> {
        self.git(
            &["pack-objects", "--revs", "--stdout", "-q"],
            Some(revs.as_bytes()),
        )
    }
}

fn oid(hex: &str) -> ObjectId {
    ObjectId::from_hex(HashKind::Sha1, hex.as_bytes()).unwrap()
}

#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl Report for Lines {
    fn line(&self, level: Level, text: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}{text}", level.prefix()));
    }
}

/// An empty repository to receive into.
fn receiver() -> Repo {
    Repo::new()
}

#[test]
fn store_pack_keeps_the_pack_with_index_and_keep_file() {
    let src = Repo::new();
    src.commit("a.txt", "one\n");
    let head = src.commit("b.txt", "two\n");
    let pack = src.pack("HEAD\n");
    let dst = receiver();
    let odb = dst.odb();
    let settings = FsckSettings::default();
    let report = Lines::default();
    let checks = Checks::new(
        HashKind::Sha1,
        true,
        true,
        &settings,
        HashSet::new(),
        &report,
    );
    let params = StoreParams {
        objects_dir: &dst.objects(),
        odb: &odb,
        options: Options::new(HashKind::Sha1),
        checks: Some(&checks),
        self_contained: false,
        index_version: PackSettings::default().index_version,
        write_rev: true,
        keep: Some("test"),
        promisor: None,
        index_path: None,
        shared: rgit_fs::SharedRepository::Umask,
    };
    let stored = store_pack(&mut pack.as_slice(), &params, None, None).unwrap();
    assert!(stored.kept);
    let hex = stored.checksum.to_hex();
    for ext in ["pack", "idx", "rev", "keep"] {
        assert!(
            dst.objects()
                .join(format!("pack/pack-{hex}.{ext}"))
                .is_file(),
            "{ext}"
        );
    }
    // The repository reads what the pack brought, and git agrees.
    assert!(dst.odb().contains(&oid(&head)));
    dst.git(&["fsck", "--strict"], None);
    assert!(report.0.lock().unwrap().is_empty());
}

#[test]
fn store_pack_completes_a_thin_pack_and_rejects_a_missing_base() {
    let src = Repo::new();
    let big: String = (0..3000).map(|i| format!("line {i}\n")).collect();
    let first = src.commit("big.txt", &big);
    let second = src.commit("big.txt", &format!("{big}tail\n"));
    // The first pack has the base; the second is thin against it.
    let base_pack = src.pack(&format!("{first}\n"));
    let thin = src.git(
        &["pack-objects", "--revs", "--stdout", "-q", "--thin"],
        Some(format!("{second}\n^{first}\n").as_bytes()),
    );
    let dst = receiver();
    let settings = FsckSettings::default();
    let report = Lines::default();
    let run = |pack: &[u8], fix_thin: bool| {
        let odb = dst.odb();
        let mut options = Options::new(HashKind::Sha1);
        options.fix_thin = fix_thin;
        let checks = Checks::new(
            HashKind::Sha1,
            true,
            true,
            &settings,
            HashSet::new(),
            &report,
        );
        let params = StoreParams {
            objects_dir: &dst.objects(),
            odb: &odb,
            options,
            checks: Some(&checks),
            self_contained: false,
            index_version: PackSettings::default().index_version,
            write_rev: true,
            keep: None,
            promisor: None,
            index_path: None,
            shared: rgit_fs::SharedRepository::Umask,
        };
        store_pack(&mut &*pack, &params, None, None)
    };
    // Without the base the thin pack cannot be completed.
    assert!(run(&thin, true).is_err());
    assert!(!dst.odb().contains(&oid(&second)));
    run(&base_pack, true).unwrap();
    run(&thin, true).unwrap();
    assert!(dst.odb().contains(&oid(&second)));
    dst.git(&["fsck", "--strict"], None);
}

#[test]
fn fsck_refuses_a_tree_with_a_dot_git_entry() {
    let src = Repo::new();
    // `git mktree` refuses the entry, so the tree is written as bytes.
    let blob = {
        std::fs::write(src.path().join("f"), "x\n").unwrap();
        src.text(&["hash-object", "-w", "f"])
    };
    let mut tree = b"100644 .git\0".to_vec();
    tree.extend_from_slice(&hex_bytes(&blob));
    std::fs::write(src.path().join("tree.bin"), &tree).unwrap();
    let tree_id = src.text(&["hash-object", "-t", "tree", "-w", "--literally", "tree.bin"]);
    let pack = src.git(
        &["pack-objects", "--stdout", "-q"],
        Some(format!("{tree_id}\n{blob}\n").as_bytes()),
    );
    let dst = receiver();
    let settings = FsckSettings::default();
    let report = Lines::default();
    let odb = dst.odb();
    let params = UnpackParams {
        odb: &odb,
        objects_dir: &dst.objects(),
        settings: &settings,
        shallow: HashSet::new(),
        strict: true,
        dry_run: false,
        recover: false,
        pack_header: None,
        max_input_size: None,
        report: &report,
        shared: rgit_fs::SharedRepository::Umask,
        release_memory: None,
    };
    let err = unpack_objects(&mut pack.as_slice(), &params, None).unwrap_err();
    assert!(matches!(err, UnpackError::Pack(_)), "{err:?}");
    let lines = report.0.lock().unwrap().join("\n");
    assert!(lines.contains("hasDotgit"), "{lines}");
    assert!(!dst.odb().contains(&oid(&tree_id)));
    // Without --strict the tree is stored.
    let report = Lines::default();
    let params = UnpackParams {
        strict: false,
        report: &report,
        ..params
    };
    unpack_objects(&mut pack.as_slice(), &params, None).unwrap();
    assert!(dst.odb().contains(&oid(&tree_id)));
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn unpack_objects_writes_loose_objects_and_hands_back_trailing_input() {
    let src = Repo::new();
    let head = src.commit("a.txt", "one\n");
    let mut input = src.pack("HEAD\n");
    input.extend_from_slice(b"after the pack");
    let dst = receiver();
    let settings = FsckSettings::default();
    let odb = dst.odb();
    let params = UnpackParams {
        odb: &odb,
        objects_dir: &dst.objects(),
        settings: &settings,
        shallow: HashSet::new(),
        strict: true,
        dry_run: false,
        recover: false,
        pack_header: None,
        max_input_size: None,
        report: &rgit_ingest::Discard,
        shared: rgit_fs::SharedRepository::Umask,
        release_memory: None,
    };
    let done = unpack_objects(&mut input.as_slice(), &params, None).unwrap();
    assert_eq!(done.trailing, b"after the pack");
    assert_eq!(done.objects, 3);
    assert!(dst.odb().contains(&oid(&head)));
    dst.git(&["fsck", "--strict"], None);
}

#[test]
fn cancel_stops_unpacking() {
    let src = Repo::new();
    src.commit("a.txt", "one\n");
    let pack = src.pack("HEAD\n");
    let dst = receiver();
    let settings = FsckSettings::default();
    let odb = dst.odb();
    let params = UnpackParams {
        odb: &odb,
        objects_dir: &dst.objects(),
        settings: &settings,
        shallow: HashSet::new(),
        strict: false,
        dry_run: false,
        recover: false,
        pack_header: None,
        max_input_size: None,
        report: &rgit_ingest::Discard,
        shared: rgit_fs::SharedRepository::Umask,
        release_memory: None,
    };
    let cancel = rgit_progress::callback::Cancel::new();
    cancel.cancel();
    let err = unpack_objects(&mut pack.as_slice(), &params, Some(&cancel)).unwrap_err();
    assert!(matches!(err, UnpackError::Cancelled), "{err:?}");
}

#[test]
fn connectivity_finds_missing_objects_and_skips_what_the_refs_have() {
    let r = Repo::new();
    let first = r.commit("a.txt", "one\n");
    let second = r.commit("b.txt", "two\n");
    let odb = r.odb();
    let none = HashSet::new();
    check_connected(&odb, &[oid(&second)], &[oid(&first)], &none).unwrap();
    check_connected(&odb, &[oid(&second)], &[], &none).unwrap();
    // A new blob goes missing.
    let blob = r.text(&["rev-parse", "HEAD:b.txt"]);
    let path = r.objects().join(&blob[..2]).join(&blob[2..]);
    std::fs::remove_file(&path).unwrap();
    let odb = r.odb();
    assert_eq!(
        check_connected(&odb, &[oid(&second)], &[oid(&first)], &none),
        Err(Disconnected::Missing(oid(&blob)))
    );
    // A tip that is not there.
    let ghost = oid(&"1".repeat(40));
    assert_eq!(
        check_connected(&odb, &[ghost], &[], &none),
        Err(Disconnected::Missing(ghost))
    );
    // The known history is not walked: its own missing blob is not seen.
    let first_blob = r.text(&["rev-parse", "HEAD~1:a.txt"]);
    let p = r.objects().join(&first_blob[..2]).join(&first_blob[2..]);
    std::fs::remove_file(p).unwrap();
    let odb = r.odb();
    assert_eq!(
        check_connected(&odb, &[oid(&second)], &[oid(&second)], &none),
        Ok(())
    );
}

#[test]
fn quarantine_hides_objects_until_migrated_and_cleans_up() {
    let r = Repo::new();
    r.commit("a.txt", "one\n");
    let q = Quarantine::create(&r.objects(), HashKind::Sha1, LooseOptions::default()).unwrap();
    let dir = q.path().to_path_buf();
    assert!(dir.is_dir());
    let id = q
        .open()
        .write(rgit_object::ObjectKind::Blob, b"in quarantine\n")
        .unwrap();
    // The quarantine sees the repository; the repository does not see it.
    assert!(q.open().contains(&id));
    assert!(!r.odb().contains(&id));
    // Dropping removes it with its objects.
    drop(q);
    assert!(!dir.exists());
    let q = Quarantine::create(&r.objects(), HashKind::Sha1, LooseOptions::default()).unwrap();
    let dir = q.path().to_path_buf();
    let id = q
        .open()
        .write(rgit_object::ObjectKind::Blob, b"migrated\n")
        .unwrap();
    q.migrate().unwrap();
    assert!(!dir.exists());
    assert!(r.odb().contains(&id));
}

#[test]
fn settings_read_severities_and_skip_lists() {
    let dir = tempfile::tempdir().unwrap();
    let skip = dir.path().join("skip");
    std::fs::write(&skip, format!("{}\n", "ab".repeat(20))).unwrap();
    let s = FsckSettings::from_pairs(
        HashKind::Sha1,
        &[
            ("missingEmail".to_string(), "ignore".to_string()),
            ("skiplist".to_string(), skip.to_string_lossy().into_owned()),
        ],
    )
    .unwrap();
    assert!(s.skip.contains(&oid(&"ab".repeat(20))));
    assert_eq!(s.severities.len(), 1);
    assert!(
        FsckSettings::from_pairs(HashKind::Sha1, &[("nonsense".into(), "error".into())]).is_err()
    );
}
