// SPDX-License-Identifier: MIT
//! Objects that rgit compresses are the same bytes as git writes (when
//! the reference git deflates with zlib-ng, as rgit does): loose objects,
//! large blobs written to a pack by `hash-object`, objects exploded by
//! `unpack-objects` and `fast-import` (streamed in pieces above
//! `core.bigFileThreshold`), packs of `fast-import`, and the bases
//! `index-pack --fix-thin` appends. How the input is handed to zlib decides
//! the bytes, so these compare files, not just content.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rgit_difftest::Fixture;

/// The reference git when it exists and compresses with zlib-ng.
fn reference() -> Option<PathBuf> {
    let fx = Fixture::new().rgit(env!("CARGO_BIN_EXE_rgit"));
    if fx.is_skipped() {
        return None;
    }
    let git = fx.reference_git().to_path_buf();
    let opts = Command::new(&git)
        .args(["version", "--build-options"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&opts.stdout)
        .contains("zlib-ng")
        .then_some(git)
}

/// Run `exe` in `dir` with `stdin` as a file: a pipe gives git short reads
/// of unpredictable size, and `unpack-objects` feeds zlib in pieces that
/// follow them.
fn run(exe: &Path, dir: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let input = tempfile::NamedTempFile::new().unwrap();
    fs::write(input.path(), stdin).unwrap();
    let out = Command::new(exe)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "a")
        .env("GIT_AUTHOR_EMAIL", "a@b")
        .env("GIT_COMMITTER_NAME", "a")
        .env("GIT_COMMITTER_EMAIL", "a@b")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .stdin(fs::File::open(input.path()).unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{} {args:?}: {}",
        exe.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Pseudo-random text lines that compress to about a third.
fn text(lines: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::new();
    for i in 0..lines {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let word = match (state >> 33) % 4 {
            0 => "alpha".to_string(),
            1 => "beta".to_string(),
            2 => "gamma".to_string(),
            _ => format!("x{}", (state >> 20) % 1_000_000),
        };
        out.extend_from_slice(format!("line {i} {word}\n").as_bytes());
    }
    out
}

/// Every file below `dir/.git/objects` (without indexes), by path.
fn objects(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(at).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else if p.extension().is_none_or(|x| x != "idx") {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let root = dir.join(".git/objects");
    let mut out = BTreeMap::new();
    walk(&root, &root, &mut out);
    out
}

/// Run `setup` then `act` on a fresh repository with git and with rgit;
/// the object files must be equal.
fn same_files(git: &Path, label: &str, act: &dyn Fn(&Path, &Path, &Path)) {
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let tmp = tempfile::tempdir().unwrap();
    let mut seen = Vec::new();
    for (name, exe) in [("git", git), ("rgit", rgit)] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        run(git, &dir, &["init", "-q"], b"");
        act(exe, &dir, tmp.path());
        seen.push(objects(&dir));
    }
    assert!(
        !seen[0].is_empty() && seen[0].keys().eq(seen[1].keys()),
        "{label}: the files differ: {:?} / {:?}",
        seen[0].keys().collect::<Vec<_>>(),
        seen[1].keys().collect::<Vec<_>>()
    );
    for (path, bytes) in &seen[0] {
        assert!(
            *bytes == seen[1][path],
            "{label}: {path} differs ({} / {} bytes)",
            bytes.len(),
            seen[1][path].len()
        );
    }
}

#[test]
fn loose_objects() {
    let Some(git) = reference() else { return };
    for (name, lines) in [("small", 30usize), ("medium", 20_000)] {
        same_files(&git, name, &|exe, dir, root| {
            let f = root.join(format!("{name}.txt"));
            fs::write(&f, text(lines, 7)).unwrap();
            run(exe, dir, &["hash-object", "-w", f.to_str().unwrap()], b"");
            run(
                exe,
                dir,
                &[
                    "-c",
                    "core.compression=9",
                    "hash-object",
                    "-w",
                    f.to_str().unwrap(),
                ],
                b"",
            );
        });
    }
}

#[test]
fn large_blob_goes_to_a_pack() {
    let Some(git) = reference() else { return };
    same_files(&git, "bulk", &|exe, dir, root| {
        let f = root.join("big.txt");
        fs::write(&f, text(60_000, 3)).unwrap();
        run(
            exe,
            dir,
            &[
                "-c",
                "core.bigFileThreshold=100k",
                "hash-object",
                "-w",
                f.to_str().unwrap(),
            ],
            b"",
        );
    });
}

/// A pack of a small history with a large file, made by git.
fn source_pack(git: &Path, root: &Path) -> Vec<u8> {
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    run(git, &src, &["init", "-q"], b"");
    fs::write(src.join("big.txt"), text(60_000, 3)).unwrap();
    fs::write(src.join("small.txt"), text(40, 5)).unwrap();
    run(git, &src, &["add", "."], b"");
    run(git, &src, &["commit", "-q", "-m", "x"], b"");
    run(
        git,
        &src,
        &["pack-objects", "--revs", "--stdout", "-q"],
        b"HEAD\n",
    )
}

#[test]
fn unpack_objects_streams_large_blobs() {
    let Some(git) = reference() else { return };
    let holder = tempfile::tempdir().unwrap();
    let pack = source_pack(&git, holder.path());
    for threshold in ["core.bigFileThreshold=512m", "core.bigFileThreshold=100k"] {
        same_files(&git, threshold, &|exe, dir, _| {
            run(exe, dir, &["-c", threshold, "unpack-objects", "-q"], &pack);
        });
    }
}

fn import_stream() -> Vec<u8> {
    let mut s = Vec::new();
    for (mark, data) in [(1, text(60_000, 3)), (2, text(40, 5)), (3, text(300, 9))] {
        s.extend_from_slice(format!("blob\nmark :{mark}\ndata {}\n", data.len()).as_bytes());
        s.extend_from_slice(&data);
        s.push(b'\n');
    }
    s.extend_from_slice(
        b"commit refs/heads/main\ncommitter a <a@b> 1700000000 +0000\ndata 2\nx\n\
M 100644 :1 big.txt\nM 100644 :2 small.txt\nM 100644 :3 mid.txt\n\n",
    );
    s
}

#[test]
fn fast_import_pack_and_loose() {
    let Some(git) = reference() else { return };
    let stream = import_stream();
    for config in [
        ["fastimport.unpackLimit=100", "core.bigFileThreshold=512m"],
        ["fastimport.unpackLimit=100", "core.bigFileThreshold=100k"],
        ["fastimport.unpackLimit=1", "core.bigFileThreshold=512m"],
        ["fastimport.unpackLimit=1", "core.bigFileThreshold=100k"],
    ] {
        same_files(&git, &config.join(" "), &|exe, dir, _| {
            run(
                exe,
                dir,
                &["-c", config[0], "-c", config[1], "fast-import", "--quiet"],
                &stream,
            );
        });
    }
}

#[test]
fn index_pack_fix_thin_appends_the_base() {
    let Some(git) = reference() else { return };
    let holder = tempfile::tempdir().unwrap();
    let src = holder.path().join("src");
    fs::create_dir(&src).unwrap();
    run(&git, &src, &["init", "-q"], b"");
    let mut big = text(20_000, 3);
    fs::write(src.join("big.txt"), &big).unwrap();
    run(&git, &src, &["add", "."], b"");
    run(&git, &src, &["commit", "-q", "-m", "one"], b"");
    big.extend_from_slice(b"one more line\n");
    fs::write(src.join("big.txt"), &big).unwrap();
    run(&git, &src, &["commit", "-q", "-a", "-m", "two"], b"");
    let first = run(
        &git,
        &src,
        &["pack-objects", "--revs", "--stdout", "-q"],
        b"HEAD~1\n",
    );
    let thin = run(
        &git,
        &src,
        &["pack-objects", "--revs", "--thin", "--stdout", "-q"],
        b"HEAD\n^HEAD~1\n",
    );
    for level in ["pack.compression=1", "pack.compression=9"] {
        same_files(&git, level, &|exe, dir, _| {
            run(&git, dir, &["unpack-objects", "-q"], &first);
            run(
                exe,
                dir,
                &["-c", level, "index-pack", "--stdin", "--fix-thin"],
                &thin,
            );
        });
    }
}
