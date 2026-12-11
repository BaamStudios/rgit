// SPDX-License-Identifier: MIT
//! Generated repositories against the reference git: the object filters
//! of `rev-list --objects` (with omitted and missing objects), of
//! `pack-objects --revs` and of `bundle create --filter`
//! (`tree:<n>`, `blob:none`, `blob:limit`, `sparse:oid`, `object:type`,
//! `combine:`).

use rgit_difftest::{Check, Fixture};

/// A small deterministic generator.
struct Gen(u64);

impl Gen {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n
    }
}

const DIRS: [&str; 6] = ["a", "b", "lib", "src", "x", "sub"];
const FILES: [&str; 5] = ["f", "g", "top", "k.txt", "m.c"];

/// A repository of a few commits with files at depths 1 to 5, trees that
/// repeat, a tag of a commit and one of a tree.
/// Seeds to run: one on Windows, where process start-up makes every case
/// slow (the whole set ran past the 30-minute test limit there).
fn seeds(all: u64) -> u64 {
    if cfg!(windows) { 1 } else { all }
}

fn generated(seed: u64) -> Fixture {
    let mut g = Gen(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 1);
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    let commits = 2 + g.next(3);
    let mut paths: Vec<String> = Vec::new();
    for c in 0..commits {
        for _ in 0..(3 + g.next(8)) {
            let depth = 1 + g.next(5);
            let mut p = String::new();
            for _ in 1..depth {
                p.push_str(DIRS[g.next(DIRS.len())]);
                p.push('/');
            }
            p.push_str(FILES[g.next(FILES.len())]);
            // No file where a directory is, nor a directory where a file is.
            let clash = paths
                .iter()
                .any(|q| q.starts_with(&format!("{p}/")) || p.starts_with(&format!("{q}/")));
            if clash || paths.contains(&p) && g.next(3) == 0 {
                continue;
            }
            let body = match g.next(4) {
                0 => String::new(),
                1 => "same\n".to_owned(),
                2 => format!("{}\n", "0123456789".repeat(1 + g.next(6))),
                _ => format!("c{c} {}\n", g.next(1000)),
            };
            if !paths.contains(&p) {
                paths.push(p.clone());
            }
            fx = fx.write(&p, body);
        }
        fx = fx
            .git(["add", "-A"])
            .git(["commit", "-q", "--allow-empty", "-m", &format!("c{c}")])
            .tick();
    }
    fx.git(["tag", "-a", "-m", "t", "tagc", "main~1"]).git([
        "tag",
        "-a",
        "-m",
        "t",
        "tagtree",
        "main^{tree}",
    ])
}

/// Four sparse-checkout pattern blobs, named by `refs/pat/<i>`.
fn with_pattern_refs(fx: Fixture) -> Fixture {
    let mut fx = fx;
    for (i, text) in ["a/\n", "/*\n!/*/\n", "/*\n!/*/\n/lib/\n", "sub/\n/src/f\n"]
        .iter()
        .enumerate()
    {
        let id = {
            let f = std::path::Path::new(&fx.work_dir()).join(format!("pat{i}.tmp"));
            std::fs::write(&f, text).unwrap();
            String::from_utf8(fx.git_stdout(["hash-object", "-w", &format!("pat{i}.tmp")]))
                .unwrap()
                .trim()
                .to_owned()
        };
        fx = fx.git(["update-ref", &format!("refs/pat/{i}"), &id]);
    }
    fx
}

fn filters() -> Vec<String> {
    let mut v: Vec<String> = [
        "tree:0",
        "tree:1",
        "tree:2",
        "tree:3",
        "tree:5",
        "blob:none",
        "blob:limit=10",
        "blob:limit=40",
        "object:type=blob",
        "object:type=tree",
        "object:type=commit",
        "object:type=tag",
        "sparse:oid=refs/pat/0",
        "sparse:oid=refs/pat/1",
        "sparse:oid=refs/pat/2",
        "sparse:oid=refs/pat/3",
        "combine:tree:2+blob:none",
        "combine:blob:limit=10+tree:1",
        "combine:sparse:oid=refs/pat/0+blob:none",
        "combine:sparse:oid=refs/pat/1+tree:3",
        "combine:sparse:oid=refs/pat/2+object:type=tree",
        "combine:sparse:oid=refs/pat/0+sparse:oid=refs/pat/1",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    v.sort();
    v
}

#[test]
fn rev_list_filters_on_generated_repositories() {
    for seed in 0..seeds(4) {
        let mut fx = with_pattern_refs(generated(seed));
        if fx.is_skipped() {
            return;
        }
        for f in filters() {
            let filter = format!("--filter={f}");
            for revs in [&["main"][..], &["--all"], &["main", "tagtree"], &["tagc"]] {
                for extra in [
                    &[][..],
                    &["--filter-print-omitted"],
                    &["--filter-provided-objects"],
                ] {
                    let mut args = vec!["rev-list", "--objects", filter.as_str()];
                    args.extend_from_slice(extra);
                    args.extend_from_slice(revs);
                    fx.compare(&args).checks(Check::OUTPUT).run();
                }
            }
        }
    }
}

/// Objects removed from the repository: `--missing=` in every mode.
#[test]
fn rev_list_missing_with_filters_on_generated_repositories() {
    for seed in 0..seeds(3) {
        let fx = with_pattern_refs(generated(seed));
        if fx.is_skipped() {
            return;
        }
        // One tree below the root and one blob go missing.
        let listing = String::from_utf8(fx.git_stdout(["rev-list", "--objects", "main"])).unwrap();
        let ids: Vec<&str> = listing
            .lines()
            .filter(|l| l.contains(' '))
            .map(|l| l.split(' ').next().unwrap())
            .collect();
        if ids.len() < 4 {
            continue;
        }
        let blob = ids
            .iter()
            .find(|id| fx.git_stdout(["cat-file", "-t", id]) == b"blob\n")
            .copied();
        let tree = ids
            .iter()
            .find(|id| fx.git_stdout(["cat-file", "-t", id]) == b"tree\n")
            .copied();
        for victim in [blob, tree].into_iter().flatten() {
            let mut fx = generated(seed);
            let dir = &victim[..2];
            let path = fx
                .work_dir()
                .join(format!(".git/objects/{dir}/{}", &victim[2..]));
            let _ = std::fs::remove_file(path);
            for f in ["tree:0", "tree:1", "tree:2", "blob:none", "blob:limit=10"] {
                let filter = format!("--filter={f}");
                for mode in [
                    "--missing=print",
                    "--missing=print-info",
                    "--missing=allow-any",
                    "--missing=allow-promisor",
                    "--missing=error",
                ] {
                    for revs in [&["main"][..], &["--all"]] {
                        let mut args = vec![
                            "rev-list",
                            "--objects",
                            filter.as_str(),
                            mode,
                            "--filter-print-omitted",
                        ];
                        args.extend_from_slice(revs);
                        fx.compare(&args).checks(Check::OUTPUT).run();
                    }
                }
            }
        }
    }
}

/// The object ids of a pack, sorted.
fn pack_ids(fx: Fixture, pack: &[u8], name: &str) -> (Fixture, Vec<String>) {
    let file = fx.work_dir().join(format!("{name}.pack"));
    std::fs::write(&file, pack).unwrap();
    let fx = fx.git(["index-pack", &format!("{name}.pack")]);
    let out =
        String::from_utf8(fx.git_stdout(["verify-pack", "-v", &format!("{name}.idx")])).unwrap();
    let mut ids: Vec<String> = out
        .lines()
        .filter(|l| {
            l.len() > 40
                && l.as_bytes()[40] == b' '
                && l[..40].bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(|l| l[..40].to_owned())
        .collect();
    ids.sort();
    let _ = std::fs::remove_file(fx.work_dir().join(format!("{name}.pack")));
    let _ = std::fs::remove_file(fx.work_dir().join(format!("{name}.idx")));
    (fx, ids)
}

#[test]
fn pack_objects_filters_on_generated_repositories() {
    for seed in 0..seeds(3) {
        let mut fx = with_pattern_refs(generated(seed));
        if fx.is_skipped() {
            return;
        }
        for f in filters() {
            let filter = format!("--filter={f}");
            for input in ["main\n", "--all\n", "main\ntagtree\n", "tagc\nmain\n"] {
                let Some(o) = fx
                    .compare(["pack-objects", "--revs", "--stdout", filter.as_str()])
                    .stdin(input)
                    .checks([Check::ExitCode, Check::Stderr])
                    .run()
                else {
                    return;
                };
                if o.git.code != Some(0) {
                    continue;
                }
                let (x, ours) = pack_ids(fx, &o.rgit.stdout, "ours");
                let (x, theirs) = pack_ids(x, &o.git.stdout, "theirs");
                fx = x;
                assert_eq!(ours, theirs, "pack-objects {f} <<< {input:?} (seed {seed})");
            }
        }
    }
}

#[test]
fn bundle_create_filters_on_generated_repositories() {
    for seed in 0..seeds(3) {
        let mut fx = with_pattern_refs(generated(seed));
        if fx.is_skipped() {
            return;
        }
        for f in filters() {
            let filter = format!("--filter={f}");
            for revs in [&["main"][..], &["--all"], &["main", "tagtree"]] {
                let mut args = vec!["bundle", "create", "-q", "-", filter.as_str()];
                args.extend_from_slice(revs);
                let Some(o) = fx
                    .compare(&args)
                    .checks([Check::ExitCode, Check::Stderr])
                    .run()
                else {
                    return;
                };
                let body = |b: &[u8]| -> Vec<u8> {
                    b.windows(2)
                        .position(|w| w == b"\n\n")
                        .map_or_else(Vec::new, |p| b[p + 2..].to_vec())
                };
                let head =
                    |b: &[u8]| b[..b.windows(2).position(|w| w == b"\n\n").unwrap_or(0)].to_vec();
                assert_eq!(head(&o.rgit.stdout), head(&o.git.stdout), "{f} {revs:?}");
                if o.git.code != Some(0) {
                    continue;
                }
                let (x, ours) = pack_ids(fx, &body(&o.rgit.stdout), "ours");
                let (x, theirs) = pack_ids(x, &body(&o.git.stdout), "theirs");
                fx = x;
                assert_eq!(ours, theirs, "bundle create {f} {revs:?} (seed {seed})");
            }
        }
    }
}
