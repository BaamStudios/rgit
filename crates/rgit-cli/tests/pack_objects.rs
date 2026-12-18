// SPDX-License-Identifier: MIT
//! `rgit pack-objects` against the reference git: error output must match
//! byte for byte; packs need not be byte-identical, but must be accepted
//! by `git index-pack --strict` and `git verify-pack`, and give the same
//! objects (same ids and the same `cat-file` output) as git's pack.

use rgit_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    Fixture::new().rgit(env!("CARGO_BIN_EXE_rgit"))
}

/// A repository with packed and loose objects, branches, a merge, tags
/// and subdirectories.
fn repo() -> Fixture {
    let mut fx = fixture().git(["init", "-q"]);
    let mut text = String::new();
    for i in 0..80 {
        text.push_str(&format!("line {i} of some text\n"));
    }
    for c in 0..6 {
        text.insert_str((c * 53) % text.len(), &format!("edit {c}\n"));
        fx = fx
            .write("a.txt", &text)
            .write(format!("d/e{}/f.txt", c % 2), &text[c..])
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("c{c}")])
            .tick();
    }
    fx = fx
        .git(["tag", "-a", "-m", "tag", "v1"])
        .git(["repack", "-adq"])
        .git(["checkout", "-q", "-b", "side", "HEAD~2"])
        .write("side.txt", "side\n")
        .git(["add", "side.txt"])
        .git(["commit", "-q", "-m", "side"])
        .tick()
        .git(["checkout", "-q", "main"])
        .git(["merge", "-q", "--no-edit", "side"])
        .tick()
        .write_executable("run.sh", "#!/bin/sh\n")
        .git(["add", "run.sh"])
        .git(["commit", "-q", "-m", "loose"])
        .git(["tag", "-a", "-m", "tree tag", "t-tree", "HEAD^{tree}"]);
    fx
}

/// The objects in `pack` (written to `name` in the work tree), after
/// checking it with `index-pack --strict` and `verify-pack`.
fn check_pack(fx: Fixture, pack: &[u8], name: &str) -> (Fixture, Vec<String>) {
    let file = format!("{name}.pack");
    let fx = fx.write(&file, pack);
    fx.git_stdout(["index-pack", "--strict", &file]);
    let listing = fx.git_stdout(["verify-pack", "-v", &format!("{name}.idx")]);
    let mut ids: Vec<String> = String::from_utf8(listing)
        .unwrap()
        .lines()
        .filter_map(|l| {
            let mut parts = l.split(' ');
            let id = parts.next()?;
            let kind = parts.find(|p| !p.is_empty())?;
            matches!(kind, "commit" | "tree" | "blob" | "tag").then(|| id.to_string())
        })
        .collect();
    ids.sort();
    (fx, ids)
}

/// Run `pack-objects` with `args` and `input` on both sides; check that
/// rgit's pack is valid and holds the same objects as git's.
fn same_objects(fx: Fixture, args: &[&str], input: &str) -> Fixture {
    same_objects_in(fx, &[], args, input)
}

/// [`same_objects`] with global options (`-C <dir>`) before the command.
fn same_objects_in(fx: Fixture, global: &[&str], args: &[&str], input: &str) -> Fixture {
    let mut fx = fx;
    let mut argv = global.to_vec();
    argv.push("pack-objects");
    argv.extend_from_slice(args);
    let Some(outcome) = fx
        .compare(&argv)
        .stdin(input)
        .checks([Check::ExitCode, Check::Stderr])
        .run()
    else {
        return fx;
    };
    assert_eq!(
        outcome.git.code,
        Some(0),
        "git pack-objects {args:?} <<< {input:?}"
    );
    let (fx, ours) = check_pack(fx, &outcome.rgit.stdout, "ours");
    let (fx, theirs) = check_pack(fx, &outcome.git.stdout, "theirs");
    assert_eq!(ours, theirs, "pack-objects {args:?} <<< {input:?}");
    assert!(!ours.is_empty() || input.is_empty(), "empty pack: {args:?}");
    // Same content through cat-file: one bare repository per pack.
    let mut fx = fx;
    let mut dumps = Vec::new();
    for name in ["ours", "theirs"] {
        let dir = format!("{name}.git");
        fx = fx.git(["init", "-q", "--bare", &dir]);
        for ext in ["pack", "idx"] {
            let from = fx.work_dir().join(format!("{name}.{ext}"));
            let to = fx
                .work_dir()
                .join(format!("{dir}/objects/pack/pack-x.{ext}"));
            std::fs::rename(from, to).unwrap();
        }
        dumps.push(fx.git_stdout([
            "--git-dir",
            &dir,
            "cat-file",
            "--batch-all-objects",
            "--batch",
        ]));
        std::fs::remove_dir_all(fx.work_dir().join(&dir)).unwrap();
    }
    assert!(dumps[0] == dumps[1], "cat-file output differs");
    fx
}

#[test]
fn revs_all() {
    let fx = repo();
    let fx = same_objects(fx, &["--revs", "--stdout", "--all"], "");
    let fx = same_objects(
        fx,
        &["--revs", "--stdout", "--all", "--delta-base-offset"],
        "",
    );
    let fx = same_objects(fx, &["--all", "--stdout", "--no-reuse-delta", "-q"], "");
    same_objects(
        fx,
        &["--all", "--stdout", "--no-reuse-object", "--compression=1"],
        "",
    );
}

#[test]
fn revs_ranges() {
    let fx = repo();
    let fx = same_objects(fx, &["--revs", "--stdout"], "main\n^v1\n");
    let fx = same_objects(fx, &["--revs", "--stdout"], "HEAD\n--not\nside\n");
    let fx = same_objects(fx, &["--revs", "--stdout"], "HEAD~1\n^HEAD~3\n");
    let fx = same_objects(fx, &["--revs", "--stdout"], "v1\nt-tree\n");
    let fx = same_objects(fx, &["--revs", "--stdout"], "HEAD~1^2\n^HEAD~1^1\n");
    same_objects(fx, &["--revs", "--stdout"], "side~1^{tree}\n");
}

#[test]
fn object_list() {
    let fx = repo();
    let list = String::from_utf8(fx.git_stdout(["rev-list", "--objects", "HEAD~2"])).unwrap();
    let fx = same_objects(fx, &["--stdout"], &list);
    let head = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD", "v1"])).unwrap();
    same_objects(fx, &["--stdout", "--delta-base-offset"], &head);
}

#[test]
fn empty_input() {
    let mut fx = repo();
    fx.compare(["pack-objects", "--stdout"])
        .stdin("")
        .checks(Check::OUTPUT)
        .run();
    fx.compare(["pack-objects", "--stdout", "--non-empty"])
        .stdin("")
        .checks(Check::OUTPUT)
        .run();
}

#[test]
fn errors() {
    let mut fx = repo();
    for (args, input) in [
        (&["--revs", "--stdout"][..], "nosuch\n"),
        (&["--revs", "--stdout"][..], "--bogus\n"),
        (
            &["--revs", "--stdout"][..],
            "1234567890123456789012345678901234567890\n",
        ),
        (&["--stdout"][..], "HEAD\n"),
        (
            &["--stdout"][..],
            "1234567890123456789012345678901234567890\n",
        ),
        (&["--stdout", "--compression=12"][..], ""),
        (&["--stdout", "base"][..], ""),
        (
            &["--stdout"][..],
            "1234567890123456789012345678901234567890\n-xyz\n",
        ),
        (&["--thin", "base"][..], ""),
        (&["--index-version=3", "base"][..], ""),
        (&["--index-version=x", "base"][..], ""),
        (&[][..], ""),
        (&["--bogus"][..], ""),
    ] {
        let mut argv = vec!["pack-objects"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .stdin(input)
            .checks([Check::ExitCode, Check::Stderr])
            .run();
    }
}

#[test]
fn depth_warning() {
    let mut fx = repo();
    fx.compare(["pack-objects", "--stdout", "--depth=5000", "-q"])
        .stdin("")
        .checks(Check::OUTPUT)
        .run();
}

/// Run the reference git with the fixture's isolated environment, feeding
/// `input`.
fn git_with_input(fx: &Fixture, dir: &str, args: &[&str], input: &[u8]) -> Vec<u8> {
    run_with_input(fx, fx.reference_git(), dir, args, input)
}

/// Run `program` (git or rgit) in `dir` of the work tree with the
/// fixture's isolated environment, feeding `input`; it must succeed.
fn run_with_input(
    fx: &Fixture,
    program: &std::path::Path,
    dir: &str,
    args: &[&str],
    input: &[u8],
) -> Vec<u8> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let home = fx.home_dir();
    let mut child = Command::new(program)
        .args(args)
        .current_dir(fx.work_dir().join(dir))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Objects per delta chain length in a pack's `verify-pack -v` listing.
fn chain_lengths(fx: &Fixture, idx: &str) -> Vec<(u32, u32)> {
    let listing = String::from_utf8(fx.git_stdout(["verify-pack", "-v", idx])).unwrap();
    listing
        .lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("chain length = ")?;
            let (depth, count) = rest.split_once(": ")?;
            let count = count.split(' ').next()?;
            Some((depth.parse().ok()?, count.parse().ok()?))
        })
        .collect()
}

/// A repository with many versions of a few files, so that the delta
/// search has work to do.
fn history() -> Fixture {
    let mut fx = fixture().git(["init", "-q"]);
    let mut text = String::new();
    for i in 0..200 {
        text.push_str(&format!("line {i}: the quick brown fox jumps\n"));
    }
    for c in 0..12 {
        text.insert_str((c * 997) % text.len(), &format!("edit {c}\n"));
        fx = fx
            .write("big.txt", &text)
            .write("sub/copy.txt", &text[c * 3..])
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("c{c}")])
            .tick();
    }
    fx
}

/// New deltas are found, `--depth` and `pack.depth` are respected, and
/// `--window=0` turns the search off.
#[test]
fn delta_search() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let fx = same_objects(fx, &["--all", "--stdout", "--no-reuse-delta"], "");
    let mut fx = fx;
    for (args, max_depth) in [
        (&["--depth=2"][..], 2),
        (&["--depth=1", "--window=3"][..], 1),
        (&["--window=0"][..], 0),
        (&["--threads=1", "--window-memory=1k"][..], 50),
    ] {
        let mut argv = vec![
            "pack-objects",
            "--all",
            "--revs",
            "--stdout",
            "--no-reuse-delta",
            "--delta-base-offset",
        ];
        argv.extend_from_slice(args);
        let Some(outcome) = fx
            .compare(&argv)
            .stdin("")
            .checks([Check::ExitCode, Check::Stderr])
            .run()
        else {
            return;
        };
        let (next, _) = check_pack(fx, &outcome.rgit.stdout, "ours");
        fx = next;
        let chains = chain_lengths(&fx, "ours.idx");
        let deepest = chains.iter().map(|c| c.0).max().unwrap_or(0);
        assert!(deepest <= max_depth, "{args:?}: {chains:?}");
        if max_depth > 0 {
            assert!(!chains.is_empty(), "{args:?}: no deltas");
        }
        // Not much larger than git's pack.
        let ours = outcome.rgit.stdout.len();
        let theirs = outcome.git.stdout.len();
        assert!(ours * 10 <= theirs * 13, "{args:?}: {ours} vs {theirs}");
    }
    let mut fx = fx.git(["config", "pack.depth", "1"]);
    let Some(outcome) = fx
        .compare(["pack-objects", "--all", "--revs", "--stdout", "-q"])
        .stdin("")
        .checks([Check::ExitCode, Check::Stderr])
        .run()
    else {
        return;
    };
    let (fx, _) = check_pack(fx, &outcome.rgit.stdout, "cfg");
    let chains = chain_lengths(&fx, "cfg.idx");
    assert!(chains.iter().all(|c| c.0 <= 1), "{chains:?}");
}

/// The `delta` attribute (`-delta`) keeps the blobs of a path out of the
/// delta search of a `--revs` walk.
#[test]
fn delta_attribute() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let delta_objects = |fx: &Fixture, idx: &str| -> usize {
        chain_lengths(fx, idx).iter().map(|c| c.1 as usize).sum()
    };
    let argv = [
        "pack-objects",
        "--revs",
        "--stdout",
        "--no-reuse-delta",
        "--window=10",
    ];
    let mut fx = fx;
    let mut counts = Vec::new();
    for attr in ["", "big.txt -delta\n", "*.txt -delta\n", "*.txt delta\n"] {
        fx = fx.write(".git/info/attributes", attr);
        let Some(outcome) = fx
            .compare(argv)
            .stdin("HEAD\n")
            .checks([Check::ExitCode])
            .run()
        else {
            return;
        };
        let (next, _) = check_pack(fx, &outcome.rgit.stdout, "ours");
        let (next, _) = check_pack(next, &outcome.git.stdout, "theirs");
        fx = next;
        let ours = delta_objects(&fx, "ours.idx");
        let theirs = delta_objects(&fx, "theirs.idx");
        if attr.starts_with('*') && attr.contains("-delta") {
            assert_eq!((ours, theirs), (0, 0), "{attr}");
        }
        if attr.starts_with("big") {
            // Only `sub/copy.txt` has deltas left.
            assert!(ours > 0 && theirs > 0, "{attr}: {ours} vs {theirs}");
        }
        counts.push(ours);
    }
    assert!(counts[1] < counts[0], "{counts:?}");
}

/// `pack-objects <base-name>` writes `.pack`, `.idx` and `.rev` named
/// after the checksum, and prints it; the index is the one git builds.
#[test]
fn base_name_files() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let list = String::from_utf8(fx.git_stdout(["rev-list", "--objects", "--all"])).unwrap();
    let fx = fx.git(["init", "-q", "--bare", "out.git"]);
    let rgit = std::path::Path::new(env!("CARGO_BIN_EXE_rgit"));
    let out = run_with_input(
        &fx,
        rgit,
        "",
        &["pack-objects", "out.git/objects/pack/pack"],
        list.as_bytes(),
    );
    let hash = String::from_utf8(out).unwrap();
    let hash = hash.trim();
    assert_eq!(hash.len(), 40);
    let base = format!("out.git/objects/pack/pack-{hash}");
    for ext in ["pack", "idx", "rev"] {
        let p = fx.work_dir().join(format!("{base}.{ext}"));
        assert!(p.exists(), "{p:?}");
    }
    fx.git_stdout(["verify-pack", &format!("{base}.idx")]);
    // git's own index of the same pack.
    fx.git_stdout([
        "index-pack",
        "--rev-index",
        "-o",
        "check.idx",
        &format!("{base}.pack"),
    ]);
    let read = |p: String| std::fs::read(fx.work_dir().join(p)).unwrap();
    assert!(read(format!("{base}.idx")) == read("check.idx".into()));
    assert!(read(format!("{base}.rev")) == read("check.rev".into()));
    // The repository holding only that pack has every object.
    let dump = fx.git_stdout([
        "--git-dir",
        "out.git",
        "cat-file",
        "--batch-all-objects",
        "--batch-check",
    ]);
    assert_eq!(
        String::from_utf8(dump).unwrap().lines().count(),
        list.lines().count()
    );
    // Version 1 index.
    let out = run_with_input(
        &fx,
        rgit,
        "",
        &["pack-objects", "--index-version=1", "v1"],
        list.as_bytes(),
    );
    let hash = String::from_utf8(out).unwrap();
    let idx = std::fs::read(fx.work_dir().join(format!("v1-{}.idx", hash.trim()))).unwrap();
    assert_ne!(&idx[..4], b"\xfftOc");
    fx.git_stdout(["verify-pack", &format!("v1-{}.idx", hash.trim())]);
}

/// `--thin` packs use objects the receiver has as delta bases; they are
/// completed with `index-pack --fix-thin`.
#[test]
fn thin_packs() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let old = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD~3"])).unwrap();
    let fx = fx.git(["init", "-q", "--bare", "t.git"]).git([
        "-C",
        "t.git",
        "fetch",
        "-q",
        "..",
        &format!("{}:refs/heads/old", old.trim()),
    ]);
    let expect: usize =
        String::from_utf8(fx.git_stdout(["rev-list", "--objects", "HEAD", "^HEAD~3"]))
            .unwrap()
            .lines()
            .count();
    let mut fx = fx;
    for (args, input) in [
        (
            &["--revs", "--thin", "--stdout"][..],
            "HEAD\n^HEAD~3\n".to_string(),
        ),
        (
            &["--thin", "--stdout", "--delta-base-offset"][..],
            "HEAD\n--not\nHEAD~3\n".to_string(),
        ),
    ] {
        let mut argv = vec!["pack-objects"];
        argv.extend_from_slice(args);
        let Some(outcome) = fx
            .compare(&argv)
            .stdin(input)
            .checks([Check::ExitCode, Check::Stderr])
            .run()
        else {
            return;
        };
        let pack = outcome.rgit.stdout;
        let count = u32::from_be_bytes(pack[8..12].try_into().unwrap()) as usize;
        assert_eq!(count, expect);
        let out = git_with_input(
            &fx,
            "t.git",
            &["index-pack", "--strict", "--fix-thin", "--stdin"],
            &pack,
        );
        let name = String::from_utf8(out).unwrap();
        let name = name.trim().strip_prefix("pack\t").unwrap().to_string();
        let idx = format!("t.git/objects/pack/pack-{name}.idx");
        let listing = String::from_utf8(fx.git_stdout(["verify-pack", "-v", &idx])).unwrap();
        let objects = listing
            .lines()
            .filter(|l| {
                l.split(' ')
                    .any(|w| matches!(w, "commit" | "tree" | "blob"))
            })
            .count();
        // Bases were appended: the pack was thin.
        assert!(objects > expect, "{objects} objects, {expect} sent");
        fx.git_stdout(["-C", "t.git", "fsck", "--no-progress"]);
    }
}

/// `--max-pack-size` and `pack.packSizeLimit` split the output into
/// self-contained packs; an object larger than the limit gets its own.
#[test]
fn split_packs() {
    let mut fx = fixture().git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut noise = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    };
    for name in ["a_big", "b_big"] {
        fx = fx.write(name, noise(1_500_000));
    }
    fx = fx
        .write("small", "small\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "c"]);
    let list = String::from_utf8(fx.git_stdout(["rev-list", "--objects", "--all"])).unwrap();
    let rgit = std::path::Path::new(env!("CARGO_BIN_EXE_rgit"));
    for (args, packs) in [
        (&["pack-objects", "--max-pack-size=1m", "p"][..], 4),
        (&["-c", "pack.packSizeLimit=2m", "pack-objects", "q"][..], 2),
    ] {
        let out = run_with_input(&fx, rgit, "", args, list.as_bytes());
        let names: Vec<String> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(names.len(), packs, "{args:?}");
        let prefix = args.last().unwrap();
        let mut total = 0;
        for n in &names {
            let idx = format!("{prefix}-{n}.idx");
            let listing = String::from_utf8(fx.git_stdout(["verify-pack", "-v", &idx])).unwrap();
            total += listing
                .lines()
                .filter(|l| {
                    l.split(' ')
                        .any(|w| matches!(w, "commit" | "tree" | "blob"))
                })
                .count();
        }
        assert_eq!(total, list.lines().count(), "{args:?}");
    }
}

/// Stderr normalisers for the progress tests: the pack size and rate in
/// `Writing objects`, and the delta counts of the `Total` line (the delta
/// search need not find the same deltas as git, so delta bases may be
/// written ahead at other places, and `Writing objects` may skip other
/// counts; on a slow machine an intermediate line also carries size and
/// rate).
fn progress_normalizers() -> [rgit_difftest::Normalizer; 3] {
    use rgit_difftest::Normalizer;
    [
        Normalizer::regex(r"Writing objects: +\d+% \(\d+/\d+\)[^\r\n]*\r", ""),
        Normalizer::regex(
            r", [0-9.]+ (bytes|KiB|MiB) \| [0-9.]+ (bytes|KiB|MiB)/s",
            ", <SIZE> | <RATE>",
        ),
        Normalizer::regex(
            r"Total (\d+) \(delta \d+\), reused (\d+) \(delta \d+\)",
            "Total $1 (delta <D>), reused $2 (delta <D>)",
        ),
    ]
}

/// The progress meters: `Enumerating objects`, `Counting objects`,
/// `Delta compression using up to N threads`, `Compressing objects`,
/// `Writing objects` (with `--all-progress`, or for `<base-name>`
/// output), and which of `-q`, `--progress`, `--all-progress` wins.
#[test]
fn progress_meters() {
    let mut fx = history();
    if fx.is_skipped() {
        return;
    }
    let all = ["--all", "--stdout"];
    let cases: Vec<Vec<&str>> = vec![
        vec!["-c", "pack.threads=2", "pack-objects", "--all-progress"],
        vec!["-c", "pack.threads=1", "pack-objects", "--all-progress"],
        vec!["-c", "pack.threads=2", "pack-objects", "--progress"],
        vec![
            "-c",
            "pack.threads=2",
            "pack-objects",
            "--progress",
            "--all-progress-implied",
        ],
        vec![
            "-c",
            "pack.threads=2",
            "pack-objects",
            "--all-progress",
            "-q",
        ],
        vec!["-c", "pack.threads=2", "pack-objects", "-q", "--progress"],
        vec![
            "-c",
            "pack.threads=2",
            "pack-objects",
            "--progress",
            "--window=0",
        ],
    ];
    for mut args in cases {
        args.extend(all);
        progress_case(&mut fx, &args);
    }
    progress_case(
        &mut fx,
        &[
            "-c",
            "pack.threads=3",
            "pack-objects",
            "--progress",
            "--all",
            "p",
        ],
    );
    // Reused deltas are not searched again: they do not count. git's
    // threaded delta search hands work between threads as they finish, so
    // the pack a multi-threaded repack writes (and with it what is reused
    // below) depends on scheduling; one thread makes it reproducible.
    let mut fx = fx.git(["-c", "pack.threads=1", "repack", "-adq"]);
    progress_case(
        &mut fx,
        &[
            "-c",
            "pack.threads=2",
            "pack-objects",
            "--all-progress",
            "--all",
            "--stdout",
        ],
    );
}

fn progress_case(fx: &mut Fixture, args: &[&str]) {
    let mut cmp = fx
        .compare(args)
        .stdin("")
        .checks([Check::ExitCode, Check::Stderr]);
    for n in progress_normalizers() {
        cmp = cmp.normalize_stderr(n);
    }
    cmp.run();
}

/// `--include-tag`, `--incremental`, `--unpacked`, `--honor-pack-keep`,
/// `--keep-pack=<name>`, `--keep-true-parents`.
#[test]
fn selection_options() {
    let fx = repo();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    for args in [
        &["--revs", "--stdout", "--include-tag"][..],
        &["--revs", "--stdout", "--incremental"],
        &["--revs", "--stdout", "--unpacked"],
        &["--revs", "--stdout", "--keep-true-parents"],
    ] {
        fx = same_objects(fx, args, "HEAD~1\n");
    }
    // Object list input with --include-tag.
    let list = String::from_utf8(fx.git_stdout(["rev-list", "--objects", "main~2"])).unwrap();
    fx = same_objects(fx, &["--stdout", "--include-tag"], &list);
    let pack_dir = fx.work_dir().join(".git/objects/pack");
    let pack = std::fs::read_dir(&pack_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(".pack"))
        .unwrap();
    let keep = format!("--keep-pack={pack}");
    fx = same_objects(fx, &["--revs", "--stdout", &keep], "HEAD\n");
    std::fs::write(pack_dir.join(pack.replace(".pack", ".keep")), "").unwrap();
    fx = same_objects(fx, &["--revs", "--stdout", "--honor-pack-keep"], "HEAD\n");
    // Reflog entries and index entries as further starting points.
    fx = fx
        .git(["reset", "-q", "--hard", "HEAD~2"])
        .write("staged", "staged\n")
        .git(["add", "staged"]);
    fx = same_objects(fx, &["--stdout", "--reflog"], "");
    fx = same_objects(fx, &["--stdout", "--indexed-objects"], "");
    fx = same_objects(
        fx,
        &["--stdout", "--reflog", "--indexed-objects"],
        "HEAD~1\n",
    );
    same_objects(fx, &["--revs", "--stdout"], "HEAD\n");
}

/// `--local` leaves out objects the alternates have, even with a local
/// copy.
#[test]
fn local_option() {
    let fx = fixture().git(["init", "-q", "alt"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx
        .write("alt/f", "one\n")
        .git(["-C", "alt", "add", "f"])
        .git(["-C", "alt", "commit", "-q", "-m", "one"])
        .tick()
        .git(["clone", "-q", "--shared", "alt", "o"])
        .write("o/g", "two\n")
        .git(["-C", "o", "add", "g"])
        .git(["-C", "o", "commit", "-q", "-m", "two"])
        .tick()
        .git(["-C", "o", "repack", "-adq"]);
    let args = ["pack-objects", "--revs", "--stdout", "--local", "-q"];
    let Some(out) = fx
        .compare(args)
        .in_dir("o")
        .stdin("HEAD\n")
        .checks([Check::ExitCode, Check::Stderr])
        .run()
    else {
        return;
    };
    // Same number of objects in the pack header.
    assert_eq!(out.git.stdout[8..12], out.rgit.stdout[8..12]);
}

/// `--filter=<spec>` (what a partial clone asks for) and commits cut off
/// with `--shallow <id>` lines.
#[test]
fn filters_and_shallow_lines() {
    let fx = repo();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    for filter in [
        "blob:none",
        "blob:limit=0",
        "blob:limit=20",
        "blob:limit=1k",
        "tree:0",
        "tree:1",
        "tree:2",
        "tree:3",
        "object:type=blob",
        "object:type=tree",
        "object:type=commit",
        "object:type=tag",
        "combine:blob:none+tree:2",
        "combine:object:type=tree+tree:1",
    ] {
        let filter = format!("--filter={filter}");
        for input in ["HEAD\n", "HEAD\n^HEAD~3\n", "v1\nside\n"] {
            fx = same_objects(fx, &["--revs", "--stdout", &filter], input);
        }
        fx = same_objects(fx, &["--stdout", "--all", &filter], "");
    }
    // Several filters combine; --no-filter forgets them.
    let two = [
        "--revs",
        "--stdout",
        "--filter=blob:none",
        "--filter=tree:2",
    ];
    fx = same_objects(fx, &two, "HEAD\n");
    let none = ["--revs", "--stdout", "--filter=blob:none", "--no-filter"];
    fx = same_objects(fx, &none, "HEAD\n");
    // Objects named as tips are packed whatever the filter says.
    fx = same_objects(
        fx,
        &["--revs", "--stdout", "--filter=tree:0"],
        "v1\nt-tree\n",
    );

    let rev = |fx: &Fixture, name: &str| {
        String::from_utf8(fx.git_stdout(["rev-parse", name]))
            .unwrap()
            .trim()
            .to_owned()
    };
    let (cut, side) = (rev(&fx, "HEAD~2"), rev(&fx, "side"));
    fx = same_objects(
        fx,
        &["--revs", "--stdout"],
        &format!("--shallow {cut}\nHEAD\n"),
    );
    fx = same_objects(
        fx,
        &["--revs", "--stdout", "--shallow", "--include-tag"],
        &format!("--shallow {cut}\n--shallow {side}\nHEAD\n--not\n{side}\n"),
    );

    for (args, input) in [
        (&["--revs", "--stdout", "--filter=bogus"][..], "HEAD\n"),
        (&["--revs", "--stdout", "--filter=tree:x"][..], "HEAD\n"),
        (
            &["--revs", "--stdout", "--filter=object:type=x"][..],
            "HEAD\n",
        ),
        (&["--revs", "--stdout", "--filter=combine:"][..], "HEAD\n"),
        (&["--revs", "--stdout"][..], "--shallow xyz\nHEAD\n"),
        (&["--revs", "--stdout"][..], "--shallow\nHEAD\n"),
    ] {
        let mut argv = vec!["pack-objects"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .stdin(input)
            .checks([Check::ExitCode, Check::Stderr])
            .run();
    }
    // `git --shallow-file` needs its file.
    fx.compare(["--shallow-file"])
        .checks([Check::ExitCode, Check::Stderr])
        .run();
}

/// `<a>..<b>` lines of `--revs` input.
#[test]
fn revs_dot_ranges() {
    let fx = repo();
    let fx = same_objects(fx, &["--revs", "--stdout"], "v1..main\n");
    same_objects(fx, &["--revs", "--stdout"], "side..\n");
}

/// A repository with one pack per commit range (`A`, `A..B`, `B..C`) and
/// the last commit loose; returns the pack file names.
fn packs_repo() -> (Fixture, Vec<String>) {
    let mut fx = fixture();
    if fx.is_skipped() {
        return (fx, Vec::new());
    }
    fx = fx.git(["init", "-q"]);
    for c in ["A", "B", "C", "D"] {
        fx = fx
            .write(format!("{c}.t"), format!("{c}\n"))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", c])
            .git(["tag", c])
            .tick();
    }
    let mut names = Vec::new();
    for range in ["A", "A..B", "B..C"] {
        let out = git_with_input(
            &fx,
            ".",
            &["pack-objects", "-q", "--revs", ".git/objects/pack/pack"],
            format!("{range}\n").as_bytes(),
        );
        names.push(format!(
            "pack-{}.pack",
            String::from_utf8(out).unwrap().trim()
        ));
    }
    (fx.git(["prune-packed"]), names)
}

#[test]
fn stdin_packs() {
    let (fx, p) = packs_repo();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    for (args, input) in [
        (
            &["--stdin-packs"][..],
            format!("{}\n^{}\n{}\n", p[0], p[1], p[2]),
        ),
        (&["--stdin-packs", "--unpacked"][..], format!("{}\n", p[0])),
        (&["--stdin-packs", "--unpacked"][..], format!("^{}\n", p[0])),
        (&["--stdin-packs=follow"][..], format!("{}\n", p[2])),
        (
            &["--stdin-packs=follow"][..],
            format!("{}\n^{}\n", p[2], p[1]),
        ),
        (
            &["--stdin-packs=follow"][..],
            format!("{}\n!{}\n", p[2], p[1]),
        ),
        (
            &["--stdin-packs=follow", "--unpacked"][..],
            format!("^{}\n^{}\n", p[1], p[2]),
        ),
        (&["--stdin-packs"][..], format!("{}\n{}\n", p[0], p[0])),
    ] {
        fx = same_objects(fx, &[args, &["--stdout"][..]].concat(), &input);
    }
    for (args, input) in [
        (&["--stdin-packs", "--stdout"][..], "zzz\naaa\n".to_string()),
        (&["--stdin-packs", "--stdout"][..], format!("!{}\n", p[0])),
        (&["--stdin-packs=bogus", "--stdout"][..], String::new()),
        (&["--stdin-packs", "--revs", "--stdout"][..], String::new()),
        (&["--stdin-packs", "--thin", "--stdout"][..], String::new()),
        (&["--stdin-packs", "--cruft", "base"][..], String::new()),
        (
            &["--cruft", "--stdin-packs", "--revs", "base"][..],
            String::new(),
        ),
        (
            &["--stdin-packs", "--stdout", "--filter=blob:none"][..],
            String::new(),
        ),
    ] {
        let mut argv = vec!["pack-objects"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .stdin(input)
            .checks([Check::ExitCode, Check::Stderr])
            .run();
    }
}

/// `--path-walk` and `pack.usePathWalk` (#558): the delta search goes
/// path by path first; the objects are those of the usual walk, also for
/// a range and with a filter.
#[test]
fn path_walk_packs_same_objects() {
    let fx = repo();
    let fx = same_objects(
        fx,
        &[
            "--revs",
            "--stdout",
            "--all",
            "--path-walk",
            "--no-reuse-delta",
        ],
        "",
    );
    let fx = same_objects(
        fx,
        &["--revs", "--stdout", "--path-walk", "--delta-base-offset"],
        "main\n^main~3\n",
    );
    let fx = same_objects(
        fx,
        &["--revs", "--stdout", "--path-walk", "--filter=blob:none"],
        "main\n",
    );
    same_objects_in(
        fx,
        &["-c", "pack.usePathWalk=true"],
        &["--revs", "--stdout", "--no-reuse-object"],
        "main\n",
    );
}

/// `--name-hash-version`: 1 and 2 (negative means 1), anything else is
/// fatal; version 2 turns `--write-bitmap-index` off with a warning.
#[test]
fn name_hash_version_checks_match_git() {
    let mut fx = repo();
    if fx.is_skipped() {
        return;
    }
    for v in ["0", "3"] {
        let arg = format!("--name-hash-version={v}");
        fx.compare(["pack-objects", "base", "--all", &arg])
            .stdin("")
            .checks([Check::ExitCode, Check::Stderr])
            .run();
    }
    fx.compare([
        "pack-objects",
        "--stdout",
        "--all",
        "--name-hash-version=-1",
    ])
    .stdin("")
    .checks([Check::ExitCode])
    .run();
    fx.compare([
        "pack-objects",
        "base",
        "--all",
        "--name-hash-version=2",
        "--write-bitmap-index",
    ])
    .stdin("")
    .checks([Check::ExitCode, Check::Stderr])
    .run();
}

/// `--filter=sparse:oid=<blob-ish>` (alone and combined), and trees named
/// as `<rev>:<path>` with `tree:<depth>` and `sparse:oid` (#639).
#[test]
fn sparse_and_tree_filters() {
    let fx = repo()
        .write("pat", "/*\n!/*/\n/d/\n!/d/e1/\n")
        .git(["add", "pat"])
        .git(["commit", "-q", "-m", "pattern"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    let sparse = "--filter=sparse:oid=HEAD:pat";
    let mut fx = fx;
    for (args, input) in [
        (&["--revs", "--stdout", sparse][..], "HEAD\n"),
        (&["--revs", "--stdout", sparse][..], "HEAD\n^HEAD~2\n"),
        (
            &[
                "--revs",
                "--stdout",
                "--filter=combine:sparse:oid=HEAD:pat+blob:limit=200",
            ][..],
            "HEAD\n",
        ),
        (&["--revs", "--stdout", sparse][..], "HEAD:d\n"),
        (&["--revs", "--stdout", "--filter=tree:0"][..], "HEAD:\n"),
        (&["--revs", "--stdout", "--filter=tree:1"][..], "HEAD:d\n"),
        (&["--revs", "--stdout"][..], "HEAD:d\n^HEAD:d/e0\n"),
        (&["--revs", "--stdout"][..], "HEAD~1:a.txt\n"),
    ] {
        fx = same_objects(fx, args, input);
    }
    for (args, input) in [
        (
            &["--revs", "--stdout", "--filter=sparse:oid=HEAD:nope"][..],
            "HEAD\n",
        ),
        (
            &["--revs", "--stdout", "--filter=sparse:oid=HEAD"][..],
            "HEAD\n",
        ),
        (&["--revs", "--stdout"][..], "HEAD:nope\n"),
    ] {
        let mut argv = vec!["pack-objects"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .stdin(input)
            .checks([Check::ExitCode, Check::Stderr])
            .run();
    }
}

/// `--exclude-promisor-objects` (with `--revs` or not) and
/// `--exclude-promisor-objects-best-effort` in a partial clone (#639).
#[test]
fn exclude_promisor_objects() {
    let fx = repo().git(["config", "uploadpack.allowfilter", "1"]).git([
        "config",
        "uploadpack.allowanysha1inwant",
        "1",
    ]);
    if fx.is_skipped() {
        return;
    }
    let url = format!("file://{}", fx.work_dir().display());
    let mut fx = fx
        .git(["clone", "-q", "--filter=blob:none", &url, "pc"])
        .git(["-C", "pc", "config", "maintenance.auto", "false"])
        .write("pc/new.txt", "new\n")
        .git(["-C", "pc", "add", "new.txt"])
        .git(["-C", "pc", "commit", "-q", "-m", "local"])
        .tick();
    for (args, input) in [
        (
            &["--revs", "--stdout", "--exclude-promisor-objects"][..],
            "HEAD\n",
        ),
        (&["--stdout", "--exclude-promisor-objects", "--all"][..], ""),
        (&["--stdout", "--exclude-promisor-objects"][..], "HEAD\n"),
        (
            &[
                "--revs",
                "--stdout",
                "--exclude-promisor-objects-best-effort",
            ][..],
            "HEAD\n",
        ),
    ] {
        fx = same_objects_in(fx, &["-C", "pc"], args, input);
    }
    fx.compare([
        "-C",
        "pc",
        "pack-objects",
        "--revs",
        "--stdout",
        "--exclude-promisor-objects",
        "--exclude-promisor-objects-best-effort",
    ])
    .stdin("HEAD\n")
    .checks([Check::ExitCode, Check::Stderr])
    .run();
}

/// A commit whose parent is missing: git prints `error: Could not read
/// <parent>` and `fatal: Failed to traverse parents of commit <commit>`
/// (#629). An excluded tip that is missing stays `fatal: bad object`.
#[test]
fn missing_parent_commit_messages() {
    let fx = fixture()
        .git(["init", "-q"])
        .write("a", "1\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("a", "2\n")
        .git(["commit", "-q", "-am", "two"])
        .tick()
        .write("a", "3\n")
        .git(["commit", "-q", "-am", "three"]);
    if fx.is_skipped() {
        return;
    }
    let parent = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD~1"]))
        .unwrap()
        .trim()
        .to_string();
    let mut fx = fx.remove(format!(".git/objects/{}/{}", &parent[..2], &parent[2..]));
    for input in [
        "HEAD\n".to_string(),
        format!("^{parent}\nHEAD\n"),
        format!("{parent}\n"),
        // Walking back from the missing commit: `error: Could not read`
        // before the `fatal: bad revision`.
        "HEAD\n^HEAD~2\n".to_string(),
        "HEAD~2\n".to_string(),
        "HEAD~1^\n".to_string(),
        "HEAD~1^0\n".to_string(),
        "^HEAD~1~\n".to_string(),
        "HEAD~1^{tree}\n".to_string(),
    ] {
        fx.compare(["pack-objects", "--revs", "--stdout"])
            .stdin(input)
            .checks([Check::ExitCode, Check::Stderr])
            .run();
    }
}

/// A thin pack with a `--filter` still uses the objects the receiver has
/// (trees and blobs of the excluded commit) as delta bases, as git does:
/// the same number of bases is appended by `index-pack --fix-thin` (#629).
#[test]
fn thin_packs_with_filters_use_bases() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let old = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD~1"])).unwrap();
    let mut fx = fx;
    for (n, filter) in [
        "tree:2",
        "tree:3",
        "blob:limit=100000",
        "object:type=blob",
        "combine:tree:2+blob:limit=100000",
    ]
    .iter()
    .enumerate()
    {
        let spec = format!("--filter={filter}");
        let argv = [
            "pack-objects",
            "--revs",
            "--thin",
            "--stdout",
            spec.as_str(),
        ];
        let Some(outcome) = fx
            .compare(argv)
            .stdin("HEAD\n^HEAD~1\n")
            .checks([Check::ExitCode, Check::Stderr])
            .run()
        else {
            return;
        };
        let mut appended = Vec::new();
        for (side, pack) in [("g", outcome.git.stdout), ("r", outcome.rgit.stdout)] {
            let dir = format!("t{n}{side}.git");
            fx = fx.git(["init", "-q", "--bare", &dir]).git([
                "-C",
                &dir,
                "fetch",
                "-q",
                "..",
                &format!("{}:refs/heads/old", old.trim()),
            ]);
            let out = git_with_input(&fx, &dir, &["index-pack", "--fix-thin", "--stdin"], &pack);
            let name = String::from_utf8(out).unwrap();
            let name = name.trim().strip_prefix("pack\t").unwrap().to_string();
            let count = u32::from_be_bytes(pack[8..12].try_into().unwrap()) as usize;
            let idx = format!("{dir}/objects/pack/pack-{name}.idx");
            let listing = String::from_utf8(fx.git_stdout(["verify-pack", "-v", &idx])).unwrap();
            let objects = listing
                .lines()
                .filter(|l| {
                    l.split(' ')
                        .any(|w| matches!(w, "commit" | "tree" | "blob"))
                })
                .count();
            appended.push(objects - count);
        }
        assert_eq!(appended[0], appended[1], "bases appended for {filter}");
    }
}

/// Filters over trees named as tips when the same tree is also found below
/// another tip (at several depths): `tree:<depth>` and `combine:` list a
/// tree only once, as git does (#629).
#[test]
fn filters_with_trees_reachable_at_several_depths() {
    let mut fx = fixture().git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    for p in [
        "a/b/c/f1",
        "a/b/f1",
        "a/f1",
        "f1",
        "z/a/b/c/f1",
        "z/a/f1",
        "z/b2/f1",
        "x/y/b/f1",
    ] {
        fx = fx.write(p, "shared content, long enough\n");
    }
    for p in ["a/b/t", "t", "z/b2/t"] {
        fx = fx.write(p, "tiny\n");
    }
    fx = fx.git(["add", "-A"]).git(["commit", "-q", "-m", "m"]);
    let filters = [
        "tree:0",
        "tree:1",
        "tree:2",
        "combine:tree:2+blob:limit=3",
        "combine:tree:3+object:type=blob",
        "combine:tree:1+object:type=blob",
        "combine:tree:3+object:type=tree",
        "combine:tree:2+tree:3",
    ];
    let inputs = [
        "HEAD:z\nHEAD:a\n",
        "HEAD:a\nHEAD:z\n",
        "HEAD:z\nHEAD:a/b\n",
        "HEAD:z\nHEAD:a\nHEAD:x/y/b\n",
        "HEAD^{tree}\nHEAD\n",
        // A tree met deeper down (omitted) and then named as a tip: its
        // entries have depth 1 then, not 0 (`tree:1` lists no blob).
        "HEAD:x\nHEAD:x/y/b\n",
        "HEAD:x\nHEAD:z/a/b/c\n",
        "HEAD:z\nHEAD:a/b\nHEAD:x/y/b\n",
    ];
    for filter in filters {
        for input in inputs {
            let spec = format!("--filter={filter}");
            fx = same_objects(fx, &["--revs", "--stdout", &spec], input);
        }
    }
    // The revision parser tells the same, once per attempt.
    for argv in [
        &["rev-parse", "HEAD~2"][..],
        &["rev-parse", "--verify", "HEAD~2"],
        &["rev-parse", "HEAD~1^"],
        &["rev-parse", "HEAD~1^0"],
        &["rev-list", "HEAD~2"],
        &["log", "-1", "HEAD~3"],
        // `cat-file` resolves names with its own parser.
        &["cat-file", "-t", "HEAD~2"],
        &["cat-file", "-s", "HEAD~2"],
        &["cat-file", "-e", "HEAD~2"],
        &["cat-file", "-p", "HEAD~2"],
        &["cat-file", "commit", "HEAD~2"],
        &["cat-file", "-t", "HEAD~1"],
        &["cat-file", "-e", "HEAD~1"],
        &["cat-file", "-t", "HEAD~1^"],
        &["cat-file", "-t", "HEAD~1^0"],
        &["cat-file", "-t", "HEAD~1~"],
        &["cat-file", "-t", "HEAD~1^{tree}"],
    ] {
        fx.compare(argv)
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
    }
    for mode in ["--batch", "--batch-check"] {
        fx.compare(["cat-file", mode])
            .stdin("HEAD~2\nHEAD~1^\nHEAD~1\nHEAD~0\n")
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
    }
}
