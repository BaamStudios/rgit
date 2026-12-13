// SPDX-License-Identifier: MIT
//! `pack-objects` writes the same bytes as git for the same input and
//! settings (one thread): the order the objects are written in, the bases
//! the delta search picks, and what `repack` hands it. Differential against
//! git on small generated histories.

use rgit_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .git(["config", "maintenance.auto", "false"])
}

/// Text that changes a little with each revision, so that the blobs make
/// delta chains.
fn text(file: usize, rev: usize) -> String {
    let mut s = String::new();
    for line in 0..40 {
        if (line + rev) % 7 == 0 {
            s.push_str(&format!(
                "file {file} line {line} changed in revision {rev}\n"
            ));
        } else {
            s.push_str(&format!(
                "file {file} line {line} of the common text of the file\n"
            ));
        }
    }
    s
}

/// `n` commits over a few files in two directories, then every kind of tag:
/// annotated, lightweight, nested, and one that points to a tree.
fn history(n: usize, tags: bool) -> Fixture {
    let mut fx = fixture();
    for rev in 0..n {
        for file in 0..4 {
            if (rev + file) % 3 != 2 {
                fx = fx.write(format!("dir{}/f{file}.txt", file % 2), text(file, rev));
            }
        }
        fx = fx
            .write("top.txt", text(9, rev / 2))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("revision {rev}")])
            .tick();
    }
    if tags {
        fx = fx
            .git(["tag", "-a", "-m", "annotated", "v1", "HEAD~3"])
            .git(["tag", "light", "HEAD~5"])
            .git(["tag", "-a", "-m", "nested", "nest", "v1"])
            .git(["tag", "-a", "-m", "of a tree", "treetag", "HEAD~2^{tree}"])
            .git(["tag", "-a", "-m", "last", "v2"]);
    }
    fx
}

/// What a pack says without the bytes of its deflate streams: per entry
/// its type, the base of a delta and the inflated data, in the order of
/// the pack.
fn pack_entries(pack: &[u8]) -> Vec<(u8, Option<String>, Vec<u8>)> {
    use flate2::{Decompress, FlushDecompress};
    let count = u32::from_be_bytes(pack[8..12].try_into().unwrap()) as usize;
    let mut pos = 12;
    let mut starts: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    for _ in 0..count {
        starts.push(pos);
        let mut c = pack[pos];
        pos += 1;
        let kind = (c >> 4) & 7;
        let mut size = u64::from(c & 15);
        let mut shift = 4;
        while c & 0x80 != 0 {
            c = pack[pos];
            pos += 1;
            size |= u64::from(c & 0x7f) << shift;
            shift += 7;
        }
        let base = match kind {
            6 => {
                let mut c = pack[pos];
                pos += 1;
                let mut off = u64::from(c & 0x7f);
                while c & 0x80 != 0 {
                    c = pack[pos];
                    pos += 1;
                    off = ((off + 1) << 7) | u64::from(c & 0x7f);
                }
                let at = starts.last().unwrap() - off as usize;
                Some(format!(
                    "#{}",
                    starts.iter().position(|s| *s == at).unwrap()
                ))
            }
            7 => {
                let id = &pack[pos..pos + 20];
                pos += 20;
                Some(id.iter().map(|b| format!("{b:02x}")).collect())
            }
            _ => None,
        };
        let mut data = vec![0u8; size as usize];
        let mut z = Decompress::new(true);
        z.decompress(&pack[pos..], &mut data, FlushDecompress::Finish)
            .unwrap();
        pos += z.total_in() as usize;
        out.push((kind, base, data));
    }
    out
}

/// Run `pack-objects` on both sides (one thread) and compare the packs:
/// the entries always, the bytes when the reference git deflates like rgit
/// (zlib-ng); a git built with classic zlib writes other bytes for the
/// objects it compresses anew.
fn same_pack_with(fx: &mut Fixture, args: &[&str], stdin: Option<&str>) {
    let mut full = vec!["-c", "pack.threads=1", "pack-objects", "-q", "--stdout"];
    full.extend_from_slice(args);
    let zlib_ng =
        String::from_utf8_lossy(&fx.git_stdout(["version", "--build-options"])).contains("zlib-ng");
    let mut cmp = fx.compare(full).checks([Check::ExitCode]);
    if let Some(input) = stdin {
        cmp = cmp.stdin(input);
    }
    let Some(out) = cmp.run() else {
        return;
    };
    assert!(
        out.git.stdout.len() > 12 && out.rgit.stdout.len() > 12,
        "{args:?}: git wrote {} bytes, rgit {}: {}",
        out.git.stdout.len(),
        out.rgit.stdout.len(),
        String::from_utf8_lossy(&out.rgit.stderr)
    );
    assert!(
        pack_entries(&out.git.stdout) == pack_entries(&out.rgit.stdout),
        "{args:?}: the entries differ"
    );
    if zlib_ng {
        assert!(
            out.git.stdout == out.rgit.stdout,
            "{args:?}: the bytes differ"
        );
    }
}

fn same_pack(fx: &mut Fixture, args: &[&str]) {
    same_pack_with(fx, args, None);
}

#[test]
fn pack_objects_all_with_tags() {
    let mut fx = history(14, true);
    for variant in [
        &["--all", "--window=10"][..],
        &["--all", "--window=10", "--depth=3", "--delta-base-offset"],
        &["--all", "--window=250", "--depth=50", "--no-reuse-delta"],
        &["--all", "--window=2"],
        &["--all", "--window=0"],
        &[
            "--all",
            "--window=10",
            "--no-reuse-delta",
            "--delta-base-offset",
        ],
    ] {
        same_pack(&mut fx, variant);
    }
}

/// A packed history with tags: the deltas taken from the pack wait for the
/// last phase of the write order (the trees' too), the ones found anew do
/// not.
#[test]
fn pack_objects_packed_with_tags() {
    let mut fx = history(24, true).git(["gc", "-q", "--aggressive"]);
    for variant in [
        &["--all", "--window=0"][..],
        &["--all", "--window=10"],
        &["--all", "--window=10", "--delta-base-offset"],
        &["--all", "--window=10", "--no-reuse-delta"],
    ] {
        same_pack(&mut fx, variant);
    }
}

#[test]
fn pack_objects_all_without_tags() {
    let mut fx = history(14, false);
    for variant in [
        &["--all", "--window=10"][..],
        &["--all", "--window=5", "--depth=2", "--no-reuse-delta"],
        &["--all", "--window=10", "--reflog", "--indexed-objects"],
    ] {
        same_pack(&mut fx, variant);
    }
}

/// The objects the index holds (changed and not committed) are listed after
/// the commits, and named by the first path a tree has them under.
#[test]
fn pack_objects_indexed_objects() {
    let mut fx = history(10, true)
        .write("dir0/f0.txt", text(0, 99))
        .write("new.txt", text(5, 3))
        .git(["add", "-A"]);
    for variant in [
        &["--all", "--indexed-objects", "--window=10"][..],
        &[
            "--all",
            "--reflog",
            "--indexed-objects",
            "--window=10",
            "--no-reuse-delta",
        ],
    ] {
        same_pack(&mut fx, variant);
    }
}

/// A range of revisions on the standard input.
#[test]
fn pack_objects_revs() {
    let mut fx = history(14, true);
    same_pack_with(&mut fx, &["--revs", "--window=10"], Some("HEAD\n^HEAD~6\n"));
}

/// `repack -a -d -f` reads `pack.window` and `--window` (one thread) and
/// lists the same objects with the same delta bases as git.
#[test]
fn repack_uses_the_search_settings() {
    for args in [
        &["-a", "-d", "-f", "--window=10"][..],
        &[
            "-a",
            "-d",
            "-f",
            "--window=5",
            "--depth=3",
            "--window-memory=0",
        ],
    ] {
        let mut fx = history(14, true)
            .write("dir1/f1.txt", text(1, 77))
            .git(["add", "-A"]);
        let mut full = vec!["-c", "pack.threads=1", "repack", "-q"];
        full.extend_from_slice(args);
        fx.compare(full).checks([Check::ExitCode]).run();
        fx.compare([
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype) %(deltabase)",
        ])
        .checks([Check::ExitCode, Check::Stdout])
        .run();
    }
}

/// A commit that is taken as listed before the exclusion reaches it (the
/// history has a skewed date): which parents count as the other side's
/// follows git, for a plain commit and for a merge.
#[test]
fn pack_objects_revs_with_a_skewed_date() {
    fn commit(fx: Fixture, date: &str, msg: &str) -> Fixture {
        let stamp = format!("{date} +0000");
        fx.env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp)
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", msg])
    }
    let v1 = text(1, 1);
    for merge in [false, true] {
        let mut fx = fixture().write("keep.txt", &v1);
        fx = commit(fx, "1000000100", "q");
        if merge {
            fx = fx.git(["checkout", "-q", "-b", "other"]);
            fx = commit(fx.write("o.txt", "o\n"), "1000000120", "o");
            fx = fx.git(["checkout", "-q", "main"]);
            fx = commit(fx.write("q2.txt", "q2\n"), "1000000130", "q2");
            fx = fx.git(["merge", "-q", "--no-ff", "-m", "m", "other"]);
        }
        fx = commit(fx.write("keep.txt", text(1, 2)), "1000000300", "c");
        fx = fx.git(["checkout", "-q", "-b", "side"]);
        fx = commit(fx.write("d.txt", "d\n"), "1000000200", "d");
        fx = commit(fx.write("e.txt", "e\n"), "1000000900", "e");
        fx = fx.git(["checkout", "-q", "main"]);
        fx = commit(
            fx.write("keep.txt", &v1).write("h.txt", "h\n"),
            "1000001000",
            "h",
        );
        same_pack_with(&mut fx, &["--revs"], Some("main\n^side\n"));
    }
}
