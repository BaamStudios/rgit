// SPDX-License-Identifier: MIT
//! Reachability bitmaps against the reference git: MIDX bitmaps written by
//! rgit are byte-identical, git accepts the pack bitmaps rgit writes
//! (`rev-list --test-bitmap`), and `rev-list --use-bitmap-index` answers
//! like git from git's bitmaps.

use std::path::Path;
use std::process::Command;

use rgit_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    Fixture::new().rgit(env!("CARGO_BIN_EXE_rgit"))
}

/// Two branches with a merge and a tag, `n` commits on the main line.
fn history(n: usize) -> Fixture {
    let mut fx =
        fixture()
            .git(["init", "-q", "-b", "main"])
            .git(["config", "maintenance.auto", "false"]);
    for c in 0..n {
        if c == n / 2 {
            fx = fx.git(["checkout", "-q", "-b", "side", "HEAD~3"]);
        }
        if c == n / 2 + 4 {
            fx = fx
                .git(["checkout", "-q", "main"])
                .git(["merge", "-q", "--no-edit", "side"]);
        }
        fx = fx
            .write(format!("d{}/f{}.txt", c % 3, c % 5), format!("line {c}\n"))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("c{c}")])
            .tick();
    }
    fx.git(["tag", "-a", "-m", "t", "v1", "HEAD~2"])
}

/// Run `bin` with `args` in `dir` with the fixture's isolated environment.
fn run(fx: &Fixture, bin: &Path, dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin)
        .current_dir(dir)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("XDG_CONFIG_HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn copy_dir(from: &Path, to: &Path) {
    let st = Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn rev_list_with_git_bitmap() {
    let mut fx = history(30).git(["repack", "-adbq"]);
    if fx.is_skipped() {
        return;
    }
    for args in [
        &["rev-list", "--use-bitmap-index", "HEAD"][..],
        &["rev-list", "--use-bitmap-index", "--objects", "HEAD"],
        &["rev-list", "--use-bitmap-index", "--count", "HEAD"],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--count",
            "--objects",
            "--all",
        ],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "HEAD~5..HEAD",
        ],
        &["rev-list", "--use-bitmap-index", "--objects", "v1"],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--disk-usage",
            "--objects",
            "HEAD",
        ],
        &["rev-list", "--use-bitmap-index", "--count", "main...side"],
    ] {
        fx.compare(args)
            .checks([Check::ExitCode, Check::Stdout])
            .run();
    }
    // Objects outside the bitmapped pack come after it.
    let mut fx = fx
        .write("new.txt", "new\n")
        .git(["add", "new.txt"])
        .git(["commit", "-q", "-m", "new"]);
    fx.compare(["rev-list", "--use-bitmap-index", "--objects", "HEAD"])
        .checks([Check::ExitCode, Check::Stdout])
        .run();
    // An excluded tip outside the bitmapped pack: git walks as usual (and
    // names the objects).
    for args in [
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "HEAD",
            "^HEAD",
        ][..],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "main",
            "^HEAD",
        ],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "HEAD~1",
            "^HEAD",
        ],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--count",
            "--objects",
            "HEAD",
            "^HEAD~1",
        ],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "HEAD",
            "^HEAD~3",
        ],
    ] {
        fx.compare(args)
            .checks([Check::ExitCode, Check::Stdout])
            .run();
    }
    fx.compare(["rev-list", "--test-bitmap", "HEAD~1"])
        .checks([Check::ExitCode])
        .run();
}

/// `--filter` with `--use-bitmap-index`: the same objects and order as
/// git, for objects in the bitmapped pack and after it, with the named
/// objects kept unless `--filter-provided-objects` is given.
#[test]
fn rev_list_bitmap_with_filters() {
    let fx = history(12).git(["repack", "-adbq"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx
        .write("big.txt", "a much larger blob\n")
        .write("small", "s\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "after"])
        .tick()
        .write("d0/f9.txt", "again\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "after 2"]);
    let filters = [
        "blob:none",
        "blob:limit=5",
        "tree:0",
        "tree:1",
        "object:type=commit",
        "object:type=tree",
        "object:type=blob",
        "object:type=tag",
        "combine:blob:limit=10+object:type=blob",
    ];
    let tips: [&[&str]; 6] = [
        &["HEAD"],
        &["HEAD", "HEAD:big.txt"],
        &["v1", "HEAD^{tree}", "HEAD:big.txt"],
        &["HEAD", "HEAD^{tree}", "HEAD:big.txt"],
        &["HEAD~1", "HEAD~1^{tree}", "HEAD~5^{tree}"],
        &["HEAD", "^HEAD~4"],
    ];
    for f in filters {
        let filter = format!("--filter={f}");
        for t in tips {
            for provided in [false, true] {
                let mut args = vec!["rev-list", "--use-bitmap-index", "--objects", &filter];
                if provided {
                    args.push("--filter-provided-objects");
                }
                args.extend_from_slice(t);
                fx.compare(&args)
                    .checks([Check::ExitCode, Check::Stdout])
                    .run();
            }
        }
    }
    fx.compare([
        "rev-list",
        "--use-bitmap-index",
        "--objects",
        "--filter=blob:none",
        "--count",
        "HEAD",
    ])
    .checks([Check::ExitCode, Check::Stdout])
    .run();
}

#[test]
fn git_accepts_rgit_pack_bitmap() {
    let fx = history(40);
    if fx.is_skipped() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ours = tmp.path().join("ours");
    copy_dir(&fx.work_dir(), &ours);
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let out = run(&fx, rgit, &ours, &["repack", "-adbq"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bitmaps: Vec<_> = std::fs::read_dir(ours.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".bitmap"))
        .collect();
    assert_eq!(bitmaps.len(), 1);
    let out = run(
        &fx,
        fx.reference_git(),
        &ours,
        &["rev-list", "--test-bitmap", "HEAD"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // And rgit reads it back like git.
    let a = run(
        &fx,
        fx.reference_git(),
        &ours,
        &["rev-list", "--use-bitmap-index", "--objects", "--all"],
    );
    let b = run(
        &fx,
        rgit,
        &ours,
        &["rev-list", "--use-bitmap-index", "--objects", "--all"],
    );
    assert_eq!(a.stdout, b.stdout);
}

#[test]
fn midx_bitmap_is_byte_identical() {
    let fx = history(30);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["repack", "-dq"])
        .write("x.txt", "x\n")
        .git(["add", "x.txt"])
        .git(["commit", "-q", "-m", "x"])
        .git(["repack", "-dq"]);
    // Distinct whole-second modification times: the oldest pack is the
    // preferred one, ties would depend on the directory order.
    let pack_dir = fx.work_dir().join(".git/objects/pack");
    let mut packs: Vec<_> = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pack"))
        .collect();
    packs.sort();
    for (i, p) in packs.iter().enumerate() {
        let t =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 - 100 * i as u64);
        rgit_fs::set_modified(p, t).unwrap();
    }
    for config in [&[][..], &["-c", "pack.writeBitmapLookupTable=true"][..]] {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("git"), tmp.path().join("rgit"));
        copy_dir(&fx.work_dir(), &a);
        copy_dir(&fx.work_dir(), &b);
        let mut args: Vec<&str> = config.to_vec();
        args.extend(["multi-pack-index", "write", "--bitmap"]);
        let out = run(&fx, fx.reference_git(), &a, &args);
        assert!(out.status.success());
        let out = run(&fx, Path::new(env!("CARGO_BIN_EXE_rgit")), &b, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let files = |d: &Path| {
            let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(d.join(".git/objects/pack"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("multi-pack-index"))
                .map(|n| {
                    let data = std::fs::read(d.join(".git/objects/pack").join(&n)).unwrap();
                    (n, data)
                })
                .collect();
            v.sort();
            v
        };
        let (fa, fb) = (files(&a), files(&b));
        if fa != fb
            && let Some(d) = std::env::var_os("RGIT_BITMAP_DUMP")
        {
            copy_dir(&a, &Path::new(&d).join("git"));
            copy_dir(&b, &Path::new(&d).join("rgit"));
        }
        assert_eq!(
            fa.iter().map(|f| &f.0).collect::<Vec<_>>(),
            fb.iter().map(|f| &f.0).collect::<Vec<_>>()
        );
        for ((name, x), (_, y)) in fa.iter().zip(&fb) {
            assert!(x == y, "{name} differs");
        }
    }
}

#[test]
fn fsck_checks_reverse_index() {
    let fx = history(10).git(["-c", "pack.writeReverseIndex=true", "repack", "-adq"]);
    if fx.is_skipped() {
        return;
    }
    let pack_dir = fx.work_dir().join(".git/objects/pack");
    let rev = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "rev"))
        .unwrap();
    let mut data = std::fs::read(&rev).unwrap();
    data[11] = 3;
    let mut perm = std::fs::metadata(&rev).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&rev, perm).unwrap();
    std::fs::write(&rev, &data).unwrap();
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let out = run(&fx, rgit, &fx.work_dir(), &["fsck"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("has unsupported hash id 3"));
    let out = run(&fx, rgit, &fx.work_dir(), &["fsck", "--connectivity-only"]);
    assert!(out.status.success());
}

/// Run `bin` with `args` in the work tree, `input` on standard input and
/// `extra` added to the isolated environment.
fn run_input(
    fx: &Fixture,
    bin: &Path,
    args: &[&str],
    input: &str,
    extra: &[(&str, &Path)],
) -> std::process::Output {
    use std::io::Write;
    let mut cmd = Command::new(bin);
    cmd.current_dir(fx.work_dir())
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("XDG_CONFIG_HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// The `pack-reused` and `packs-reused` trace2 values of `pack-objects
/// --stdout --revs` run by `bin` with `config`, reading `revs`.
fn pack_reuse(fx: &Fixture, bin: &Path, config: &str, revs: &str) -> (String, String) {
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace2.json");
    let args = [
        "-c",
        config,
        "pack-objects",
        "--stdout",
        "--revs",
        "--delta-base-offset",
    ];
    let out = run_input(fx, bin, &args, revs, &[("GIT_TRACE2_EVENT", &trace)]);
    assert!(out.status.success());
    let events = std::fs::read_to_string(&trace).unwrap();
    let value = |key: &str| {
        let pat = format!("\"category\":\"pack-objects\",\"key\":\"{key}\",\"value\":\"");
        let at = events.find(&pat).map(|i| i + pat.len());
        at.map(|i| events[i..].split('"').next().unwrap().to_string())
            .unwrap_or_default()
    };
    (value("pack-reused"), value("packs-reused"))
}

/// Objects sent verbatim from bitmapped packs (`pack.allowPackReuse`):
/// single-pack and multi-pack reuse count the same objects and packs as
/// git, leaving out deltas whose base is not sent from the same pack.
#[test]
fn pack_reuse_counts_like_git() {
    let seq = |n: usize| (1..=n).map(|i| format!("{i}\n")).collect::<String>();
    let fx = fixture()
        .git(["init", "-q", "-b", "main"])
        .git(["config", "maintenance.auto", "false"])
        .write("a.txt", "a\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "A"])
        .git(["tag", "A"])
        .tick()
        .write("f", seq(32))
        .git(["add", "f"])
        .git(["commit", "-q", "-m", "delta"])
        .git(["tag", "delta"])
        .tick()
        .write("f", seq(64))
        .git(["commit", "-q", "-a", "-m", "base"])
        .git(["tag", "base"])
        .tick()
        .write("other.txt", "other\n")
        .git(["add", "other.txt"])
        .git(["commit", "-q", "-m", "other"])
        .git(["tag", "other"])
        .git(["repack", "-adbq"]);
    if fx.is_skipped() {
        return;
    }
    let rev = |r: &str| String::from_utf8(fx.git_stdout(["rev-parse", r])).unwrap();
    let (a, delta, base, other) = (rev("A"), rev("delta"), rev("base"), rev("other"));
    let queries = |fx: &Fixture| {
        let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
        for config in [
            "pack.allowPackReuse=single",
            "pack.allowPackReuse=multi",
            "pack.allowPackReuse=false",
            "feature.experimental=true",
        ] {
            for revs in [
                other.clone(),
                format!("{other}^{base}"),
                delta.clone(),
                format!("{base}^{delta}"),
                format!("{other}^{a}"),
            ] {
                let want = pack_reuse(fx, fx.reference_git(), config, &revs);
                let got = pack_reuse(fx, rgit, config, &revs);
                assert_eq!(want, got, "{config} {revs:?}");
            }
        }
    };
    // A pack bitmap.
    queries(&fx);
    // A MIDX bitmap preferring a pack that holds one side of a delta.
    let input = format!("{base}^{delta}");
    let args = ["pack-objects", "--revs", ".git/objects/pack/pack"];
    let out = run_input(&fx, fx.reference_git(), &args, &input, &[]);
    assert!(out.status.success());
    let name = String::from_utf8(out.stdout).unwrap();
    let preferred = format!("--preferred-pack=pack-{}.idx", name.trim());
    let fx = fx.git(["multi-pack-index", "write", "--bitmap", &preferred]);
    queries(&fx);
}

/// The `num_selected_commits` and `num_maximal_commits` trace2 values of
/// `repack -adb` run by `bin` on a copy of the work tree.
fn bitmap_commit_counts(fx: &Fixture, bin: &Path) -> (String, String) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    copy_dir(&fx.work_dir(), &repo);
    let trace = tmp.path().join("trace2.json");
    let out = Command::new(bin)
        .current_dir(&repo)
        .args(["repack", "-adbq"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("XDG_CONFIG_HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TRACE2_EVENT", &trace)
        .env("GIT_TRACE2_EVENT_NESTING", "100")
        .output()
        .unwrap();
    assert!(out.status.success());
    let events = std::fs::read_to_string(&trace).unwrap();
    let value = |key: &str| {
        let pat = format!("\"key\":\"{key}\",\"value\":\"");
        let at = events.find(&pat).map(|i| i + pat.len());
        at.map(|i| events[i..].split('"').next().unwrap().to_string())
            .unwrap_or_default()
    };
    (value("num_selected_commits"), value("num_maximal_commits"))
}

/// Maximal commits of the bitmap writer: only first-parent edges carry
/// the selected commits that reach a commit. Here an old merge `d` (first
/// parent `a`) and a new branch `U` on its second parent `b` meet at `o`,
/// below a long history of which only some commits are selected.
#[test]
fn maximal_commits_follow_first_parents() {
    let mut fx = fixture()
        .git(["init", "-q", "-b", "main"])
        .git(["config", "maintenance.auto", "false"])
        .write("o", "o\n")
        .git(["add", "o"])
        .git(["commit", "-q", "-m", "o"])
        .tick()
        .git(["checkout", "-q", "-b", "side"])
        .write("b", "b\n")
        .git(["add", "b"])
        .git(["commit", "-q", "-m", "b"])
        .tick()
        .git(["checkout", "-q", "main"])
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "a"])
        .tick()
        .git(["merge", "-q", "--no-edit", "side"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    for c in 0..130 {
        fx = fx
            .write("n", format!("{c}\n"))
            .git(["add", "n"])
            .git(["commit", "-q", "-m", &format!("n{c}")])
            .tick();
    }
    let fx = fx
        .git(["checkout", "-q", "-b", "U", "side"])
        .write("u", "u\n")
        .git(["add", "u"])
        .git(["commit", "-q", "-m", "U"]);
    let want = bitmap_commit_counts(&fx, fx.reference_git());
    let got = bitmap_commit_counts(&fx, Path::new(env!("CARGO_BIN_EXE_rgit")));
    assert_eq!(want, got);
}

/// The files of an incremental MIDX chain (`multi-pack-index.d`), sorted.
fn chain_files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let d = dir.join(".git/objects/pack/multi-pack-index.d");
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(&d)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .map(|n| {
            let data = std::fs::read(d.join(&n)).unwrap();
            (n, data)
        })
        .collect();
    v.sort();
    v
}

/// `.idx` names in `dir`, sorted.
fn idx_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".idx"))
        .collect();
    v.sort();
    v
}

/// `multi-pack-index write --bitmap --incremental --stdin-packs` with
/// `bin` in `dir`, reading `input`.
fn write_layer(fx: &Fixture, bin: &Path, dir: &Path, input: &str) {
    use std::io::Write;
    let mut child = Command::new(bin)
        .current_dir(dir)
        .args([
            "multi-pack-index",
            "write",
            "--bitmap",
            "--incremental",
            "--stdin-packs",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("XDG_CONFIG_HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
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
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn incremental_midx_bitmaps_are_byte_identical() {
    let fx = history(12);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx.git(["repack", "-adq"]);
    let pack_dir = fx.work_dir().join(".git/objects/pack");
    let first = idx_names(&pack_dir);
    for c in 0..4 {
        fx = fx
            .write(format!("n{c}.txt"), format!("n {c}\n"))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("n{c}")])
            .tick()
            .git(["repack", "-dq"]);
    }
    // Distinct whole-second modification times: the oldest pack of a layer
    // is its preferred one.
    let mut packs: Vec<_> = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pack"))
        .collect();
    packs.sort();
    for (i, p) in packs.iter().enumerate() {
        let t =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 - 100 * i as u64);
        rgit_fs::set_modified(p, t).unwrap();
    }
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("git"), tmp.path().join("rgit"));
    copy_dir(&fx.work_dir(), &a);
    copy_dir(&fx.work_dir(), &b);
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    // Layer one: the first pack; layer two: the others.
    for input in [first.join("\n"), idx_names(&pack_dir).join("\n")] {
        write_layer(&fx, fx.reference_git(), &a, &input);
        write_layer(&fx, rgit, &b, &input);
    }
    let (fa, fb) = (chain_files(&a), chain_files(&b));
    assert_eq!(
        fa.iter().map(|f| &f.0).collect::<Vec<_>>(),
        fb.iter().map(|f| &f.0).collect::<Vec<_>>()
    );
    assert_eq!(fa.iter().filter(|f| f.0.ends_with(".bitmap")).count(), 2);
    for ((name, x), (_, y)) in fa.iter().zip(&fb) {
        assert!(x == y, "{name} differs");
    }
    // Both read the chain rgit wrote: commits of either layer check out.
    let count = ["rev-list", "--count", "--objects", "--all"];
    let want = run(&fx, fx.reference_git(), &a, &count).stdout;
    for bin in [fx.reference_git(), rgit] {
        for rev in ["HEAD", "HEAD~4"] {
            let out = run(&fx, bin, &b, &["rev-list", "--test-bitmap", rev]);
            assert!(
                out.status.success(),
                "{rev}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let mut args = vec!["rev-list", "--use-bitmap-index"];
        args.extend(&count[1..]);
        assert_eq!(run(&fx, bin, &b, &args).stdout, want);
    }
}

/// The `Found bitmap` line of `rev-list --test-bitmap` (the checksum is a
/// base-31 hash of the EWAH words) is the same as git's for commits with
/// and without an XOR base, and for a bitmap written by rgit.
#[test]
fn test_bitmap_reports_git_checksum() {
    let fx = history(40).git(["repack", "-adbq"]);
    if fx.is_skipped() {
        return;
    }
    let found = |fx: &Fixture, bin: &Path, rev: &str| -> String {
        let out = run(fx, bin, &fx.work_dir(), &["rev-list", "--test-bitmap", rev]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        err.lines()
            .find(|l| l.starts_with("Found bitmap"))
            .unwrap_or_default()
            .to_string()
    };
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let revs: Vec<String> = fx
        .git_stdout(["rev-list", "-n", "12", "HEAD"])
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect();
    let mut seen = 0;
    for r in &revs {
        let want = found(&fx, fx.reference_git(), r);
        if want.is_empty() {
            continue;
        }
        seen += 1;
        assert_eq!(want, found(&fx, rgit, r), "{r} (git's bitmap)");
    }
    assert!(seen > 2, "bitmaps found for {seen} commits");
    // And on a bitmap written by rgit.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("w");
    copy_dir(&fx.work_dir(), &dir);
    let out = run(&fx, rgit, &dir, &["repack", "-adbq"]);
    assert!(out.status.success());
    for r in &revs {
        let got = run(&fx, rgit, &dir, &["rev-list", "--test-bitmap", r]);
        let want = run(
            &fx,
            fx.reference_git(),
            &dir,
            &["rev-list", "--test-bitmap", r],
        );
        let line = |o: &std::process::Output| {
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .find(|l| l.starts_with("Found bitmap"))
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(line(&want), line(&got), "{r} (rgit's bitmap)");
    }
}

/// Two packs holding the same objects with `.pack` times in different
/// seconds whose fractions point the other way: the MIDX takes the pack of
/// the later second, like git (the fraction does not count).
#[test]
fn midx_duplicates_compare_whole_seconds() {
    let fx = history(12);
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["repack", "-adq"]);
    let pack_dir = fx.work_dir().join(".git/objects/pack");
    let first = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    // A second pack with all the objects.
    let out = run_input(
        &fx,
        fx.reference_git(),
        &["pack-objects", "--revs", ".git/objects/pack/pack"],
        "main\nside\n",
        &[],
    );
    assert!(out.status.success());
    let packs = |dir: &Path| -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir.join(".git/objects/pack"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "pack"))
            .collect();
        v.sort();
        v
    };
    assert!(packs(&fx.work_dir()).len() == 2 && first.exists());
    for (t0, t1) in [
        (
            (1_700_000_001u64, 100_000_000u32),
            (1_700_000_000u64, 900_000_000u32),
        ),
        ((1_700_000_000, 900_000_000), (1_700_000_001, 100_000_000)),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("git"), tmp.path().join("rgit"));
        for d in [&a, &b] {
            copy_dir(&fx.work_dir(), d);
            for (p, (secs, ns)) in packs(d).iter().zip([t0, t1]) {
                let t = std::time::UNIX_EPOCH + std::time::Duration::new(secs, ns);
                rgit_fs::set_modified(p, t).unwrap();
            }
        }
        for flag in [None, Some("--bitmap")] {
            let mut args = vec!["multi-pack-index", "write"];
            args.extend(flag);
            for (bin, d) in [
                (fx.reference_git(), &a),
                (Path::new(env!("CARGO_BIN_EXE_rgit")), &b),
            ] {
                for e in std::fs::read_dir(d.join(".git/objects/pack"))
                    .unwrap()
                    .flatten()
                {
                    if e.file_name()
                        .to_string_lossy()
                        .starts_with("multi-pack-index")
                    {
                        std::fs::remove_file(e.path()).unwrap();
                    }
                }
                assert!(run(&fx, bin, d, &args).status.success());
            }
            let midx =
                |d: &Path| std::fs::read(d.join(".git/objects/pack/multi-pack-index")).unwrap();
            assert!(midx(&a) == midx(&b), "multi-pack-index {flag:?} {t0:?}");
        }
    }
}

/// What a pack says without the bytes of its deflate streams: per entry
/// its type, the base of a delta (as the number of the entry, or the
/// object name) and the inflated data, in the order of the pack.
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

/// The bytes `pack-objects --stdout --revs` of `bin` writes for `revs`
/// with `config`.
fn pack_bytes(fx: &Fixture, bin: &Path, config: &str, revs: &str, extra: &[&str]) -> Vec<u8> {
    let mut args = vec!["-c", config, "pack-objects", "--stdout", "--revs"];
    args.extend(extra);
    let out = run_input(fx, bin, &args, revs, &[]);
    assert!(out.status.success(), "{config} {revs:?} {extra:?}");
    out.stdout
}

/// Objects reused from a bitmapped pack are copied first, in the order of
/// the pack, as git writes them: the pack is byte-identical, with and
/// without `--delta-base-offset`, for holes left by excluded commits, for
/// a pack bitmap and a MIDX bitmap over several packs, and with new
/// commits on top of the bitmapped ones. The bitmap also decides the set
/// of objects: those of an excluded side that new commits contain are
/// not sent.
#[test]
fn pack_reuse_writes_verbatim_like_git() {
    let seq = |n: usize| (1..=n).map(|i| format!("{i}\n")).collect::<String>();
    let mut fx =
        fixture()
            .git(["init", "-q", "-b", "main"])
            .git(["config", "maintenance.auto", "false"]);
    for i in 1..=8usize {
        fx = fx
            .write("f", seq(i * 20))
            .write("g", seq(i * 7 + 3))
            .write(format!("r{i}"), format!("random {i} {}\n", i * 7919 % 97))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("c{i}")])
            .git(["tag", &format!("t{i}")])
            .tick();
        if i == 4 {
            fx = fx.git(["branch", "side"]);
        }
    }
    let fx = fx.git(["repack", "-adbq"]);
    if fx.is_skipped() {
        return;
    }
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let zlib_ng =
        String::from_utf8_lossy(&fx.git_stdout(["version", "--build-options"])).contains("zlib-ng");
    let check = |fx: &Fixture, configs: &[&str]| {
        for config in configs.iter().copied() {
            for revs in [
                "main\n",
                "main\n^t3\n",
                "t6\n^t2\n",
                "main\n^side\n",
                "t8\n^t7\n",
            ] {
                for extra in [&[][..], &["--delta-base-offset"][..]] {
                    let want = pack_bytes(fx, fx.reference_git(), config, revs, extra);
                    let got = pack_bytes(fx, rgit, config, revs, extra);
                    if want != got
                        && let Some(d) = std::env::var_os("RGIT_BITMAP_DUMP")
                    {
                        let d = Path::new(&d);
                        std::fs::write(d.join("want.pack"), &want).unwrap();
                        std::fs::write(d.join("got.pack"), &got).unwrap();
                        copy_dir(&fx.work_dir(), &d.join("repo"));
                    }
                    // The deflated bytes of the objects written anew depend on
                    // the zlib git was built with (rgit matches zlib-ng).
                    let same = if zlib_ng {
                        want == got
                    } else {
                        pack_entries(&want) == pack_entries(&got)
                    };
                    assert!(same, "{config} {revs:?} {extra:?}");
                }
            }
        }
    };
    let both = ["pack.allowPackReuse=single", "pack.allowPackReuse=multi"];
    check(&fx, &both);
    // New commits on top: their objects follow the copied ones.
    let fx = fx
        .write("n1", "new one\n")
        .git(["add", "n1"])
        .git(["commit", "-q", "-m", "n1"])
        .tick()
        .write("n2", "new two\n")
        .git(["add", "n2"])
        .git(["commit", "-q", "-m", "n2"]);
    check(&fx, &both);
    // Several packs behind one MIDX bitmap.
    let fx = fx
        .git(["repack", "-dq"])
        .write("n3", "three\n")
        .git(["add", "n3"])
        .git(["commit", "-q", "-m", "n3"])
        .git(["repack", "-dq"]);
    let fx = fx.git(["multi-pack-index", "write", "--bitmap"]);
    // Everything is in the packs of the MIDX: with multi-pack reuse all
    // of it is copied (with single-pack reuse the rest goes through the
    // delta search, which picks its bases by its own heuristics).
    check(&fx, &["pack.allowPackReuse=multi"]);
}

/// The `--upload-pack` command for `bin`: git runs it through the shell,
/// where a Windows path needs forward slashes and quotes.
fn upload_pack_command(bin: &Path) -> String {
    format!(
        "'{}' upload-pack",
        bin.display().to_string().replace('\\', "/")
    )
}

/// What a server with a bitmap reports while serving a clone: the
/// `remote:` lines (counting, compressing and the `Total` line with the
/// objects reused verbatim) are git's.
#[test]
fn upload_pack_with_bitmaps_reports_like_git() {
    let fx = history(24).git(["repack", "-adbq"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("new.txt", "not in the bitmap\n")
        .git(["add", "new.txt"])
        .git(["commit", "-q", "-m", "new"]);
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let remote_lines = |upload_pack: &str| -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let out = Command::new(fx.reference_git())
            .current_dir(tmp.path())
            .args(["clone", "-q", "--progress", "--no-local"])
            .arg(format!("--upload-pack={upload_pack}"))
            .arg(fx.work_dir())
            .arg("dst")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", fx.home_dir())
            .env("XDG_CONFIG_HOME", fx.home_dir())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        let mut lines: Vec<String> = Vec::new();
        for l in text.split(['\r', '\n']) {
            let Some(rest) = l.strip_prefix("remote: ") else {
                continue;
            };
            // Percentages and counters move with timing; the final line
            // of each meter is what counts.
            if rest.contains('%') && !rest.contains("done") {
                continue;
            }
            lines.push(rest.trim_end().to_string());
        }
        lines
    };
    let want = remote_lines(&upload_pack_command(fx.reference_git()));
    let got = remote_lines(&upload_pack_command(rgit));
    assert!(!want.is_empty());
    assert_eq!(want, got);
}

/// Pseudo-merge bitmaps (`bitmapPseudoMerge.*`) in a MIDX bitmap are
/// byte-identical to git's: commits several references point at are listed
/// once per reference (also in the lookup table), the subgroups of capture
/// groups come in the order of git's string map, and both stable and
/// unstable (decayed, sampled) pseudo-merges are cut like git's.
#[test]
fn pseudo_merge_bitmaps_are_byte_identical() {
    let mut fx = history(40);
    if fx.is_skipped() {
        return;
    }
    for i in 0..12 {
        fx = fx.git(["branch", &format!("b{}", i * 3), &format!("HEAD~{i}")]);
    }
    for i in [1, 4, 7] {
        fx = fx.git([
            "tag",
            "-a",
            "-m",
            "t",
            &format!("a{i}"),
            &format!("HEAD~{i}"),
        ]);
    }
    let fx = fx.git(["repack", "-dq"]);
    let stable = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = ["threshold=now", "stableThreshold=now"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("refs/heads/*", stable(&["stableSize=5"])),
        ("refs/*", stable(&["stableSize=3"])),
        ("refs/*", stable(&["stableSize=1"])),
        ("refs/heads/b([0-9])([0-9]?)$", stable(&["stableSize=2"])),
        ("refs/heads/b([0-9]*)$", stable(&["stableSize=1"])),
        (
            "refs/*",
            vec![
                "threshold=now".into(),
                "stableThreshold=never".into(),
                "maxMerges=3".into(),
                "decay=2".into(),
                "sampleRate=0.5".into(),
            ],
        ),
    ];
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    for (pattern, opts) in &cases {
        for lookup in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let mut dirs = Vec::new();
            for bin in [fx.reference_git(), rgit] {
                let d = tmp.path().join(if bin == rgit { "rgit" } else { "git" });
                copy_dir(&fx.work_dir(), &d);
                let mut args: Vec<String> = Vec::new();
                for (k, v) in std::iter::once(("pattern".to_string(), pattern.to_string())).chain(
                    opts.iter().map(|o| {
                        let (k, v) = o.split_once('=').unwrap();
                        (k.to_string(), v.to_string())
                    }),
                ) {
                    args.push("-c".into());
                    args.push(format!("bitmapPseudoMerge.p.{k}={v}"));
                }
                if lookup {
                    args.extend(["-c".into(), "pack.writeBitmapLookupTable=true".into()]);
                }
                args.extend(["multi-pack-index".into(), "write".into(), "--bitmap".into()]);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let out = run(&fx, bin, &d, &args);
                assert!(
                    out.status.success(),
                    "{pattern} {opts:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                dirs.push(d);
            }
            let files = |d: &Path| {
                let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(d.join(".git/objects/pack"))
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("multi-pack-index"))
                    .map(|n| {
                        let data = std::fs::read(d.join(".git/objects/pack").join(&n)).unwrap();
                        (n, data)
                    })
                    .collect();
                v.sort();
                v
            };
            let (a, b) = (files(&dirs[0]), files(&dirs[1]));
            assert_eq!(
                a.iter().map(|f| &f.0).collect::<Vec<_>>(),
                b.iter().map(|f| &f.0).collect::<Vec<_>>(),
                "{pattern} {opts:?}"
            );
            // The bitmap has the pseudo-merge extension.
            let bm = a.iter().find(|f| f.0.ends_with(".bitmap")).expect("bitmap");
            assert!(
                bm.1[7] & 0x20 != 0 || !opts.iter().any(|o| o == "stableThreshold=now"),
                "no pseudo-merges written: {pattern} {opts:?}"
            );
            for ((name, x), (_, y)) in a.iter().zip(&b) {
                assert!(x == y, "{name} differs: {pattern} {opts:?} lookup={lookup}");
            }
        }
    }
}

/// The `(object, base)` pairs of the deltas in `pack`, as `verify-pack`
/// of the reference git reports them after `index-pack`.
fn delta_pairs(fx: &Fixture, pack: &[u8]) -> Vec<(String, String)> {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("r");
    assert!(
        Command::new(fx.reference_git())
            .args(["init", "-q"])
            .arg(&repo)
            .env("HOME", fx.home_dir())
            .status()
            .unwrap()
            .success()
    );
    let mut child = Command::new(fx.reference_git())
        .current_dir(&repo)
        .args(["index-pack", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .env("HOME", fx.home_dir())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(pack).unwrap();
    assert!(child.wait().unwrap().success());
    let idx = std::fs::read_dir(repo.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "idx"))
        .unwrap();
    let out = Command::new(fx.reference_git())
        .current_dir(&repo)
        .args(["verify-pack", "-v"])
        .arg(&idx)
        .env("HOME", fx.home_dir())
        .output()
        .unwrap();
    let mut v: Vec<(String, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f.len() >= 7)
        .map(|f| (f[0].to_string(), f[6].to_string()))
        .collect();
    v.sort();
    v
}

/// Delta islands (`pack.island`, `pack.islandCore`, `--delta-islands`)
/// keep deltas inside an island: the same bases as git's.
#[test]
fn delta_islands_choose_bases_like_git() {
    let seq = |n: usize| (1..=n).map(|i| format!("{i}\n")).collect::<String>();
    let mut fx = fixture()
        .git(["init", "-q", "-b", "main"])
        .git(["config", "maintenance.auto", "false"])
        .write("big", seq(400))
        .git(["add", "big"])
        .git(["commit", "-q", "-m", "base"])
        .tick();
    for b in ["a", "b", "c"] {
        fx = fx.git(["checkout", "-q", "-b", b, "main"]);
        for k in 1..=3usize {
            fx = fx
                .write("big", format!("{}{b}{k}\n", seq(400 + k * 7)))
                .write(format!("own_{b}"), format!("{b}\n"))
                .git(["add", "-A"])
                .git(["commit", "-q", "-m", &format!("{b}{k}")])
                .tick();
        }
    }
    let fx = fx.git(["checkout", "-q", "main"]).git(["repack", "-adq"]);
    if fx.is_skipped() {
        return;
    }
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let revs = "main\na\nb\nc\n";
    let configs: [&[&str]; 5] = [
        &[],
        &["-c", "pack.island=refs/heads/(.*)"],
        &[
            "-c",
            "pack.island=refs/heads/(a)",
            "-c",
            "pack.island=refs/heads/(b)",
            "-c",
            "pack.islandCore=a",
        ],
        &[
            "-c",
            "pack.island=refs/heads/(.*)",
            "-c",
            "pack.islandCore=main",
        ],
        &[
            "-c",
            "pack.island=refs/heads/(.)",
            "-c",
            "pack.islandCoreCore=nothing",
        ],
    ];
    for cfg in configs {
        for extra in [&["--no-reuse-delta"][..], &[][..]] {
            let mut args: Vec<&str> = cfg.to_vec();
            args.extend(["pack-objects", "--stdout", "--revs", "--delta-islands"]);
            args.extend(["--delta-base-offset"]);
            args.extend(extra);
            let want = run_input(&fx, fx.reference_git(), &args, revs, &[]);
            let got = run_input(&fx, rgit, &args, revs, &[]);
            assert!(want.status.success() && got.status.success());
            let (mut want_pairs, mut got_pairs) = (
                delta_pairs(&fx, &want.stdout),
                delta_pairs(&fx, &got.stdout),
            );
            // Observed in CI: with islands and reused deltas, git on macOS
            // picks other bases than git on Linux for the same repository
            // and the same stored deltas (rgit matches the Linux result).
            // There only the set of delta objects is compared; elsewhere
            // and without reuse, the bases too.
            if cfg!(target_os = "macos") && !cfg.is_empty() && extra.is_empty() {
                for pairs in [&mut want_pairs, &mut got_pairs] {
                    for p in pairs.iter_mut() {
                        if p.1.chars().any(|c| c != '-') {
                            p.1 = "delta".to_string();
                        }
                    }
                }
            }
            // The deltas stored by the setup's repack, for the log of a
            // platform where the two differ.
            assert!(
                want_pairs == got_pairs,
                "{cfg:?} {extra:?}\nstored: {}\ngit: {want_pairs:?}\nrgit: {got_pairs:?}",
                String::from_utf8_lossy(&fx.git_stdout([
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname) %(objecttype) %(deltabase)",
                ]))
            );
        }
    }
}

/// A shallow fetch from a bitmapped repository (t5311): the grafted
/// history does not match the bitmap, so the server must not use it, and
/// the repeated tree reaches the client.
#[test]
fn shallow_fetch_from_bitmapped_repo_gets_all_objects() {
    let fx = fixture()
        .git(["init", "-q", "-b", "main"])
        .write("file", "1\n")
        .git(["add", "file"])
        .git(["commit", "-q", "-m", "orig"])
        .tick()
        .write("file", "2\n")
        .git(["commit", "-q", "-a", "-m", "update"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let shallow = tmp.path().join("shallow.git");
    let (reference, home) = (
        fx.reference_git().to_path_buf(),
        fx.home_dir().to_path_buf(),
    );
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new(&reference)
            .current_dir(dir)
            .args(args)
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            "--bare",
            "--depth=1",
            fx.work_dir().to_str().unwrap(),
            "shallow.git",
        ],
    );
    let fx = fx
        .write("file", "1\n")
        .git(["commit", "-q", "-a", "-m", "repeat"])
        .git(["repack", "-adbq"]);
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    git(
        &shallow,
        &[
            "fetch",
            "-q",
            &format!("--upload-pack={}", upload_pack_command(rgit)),
            fx.work_dir().to_str().unwrap(),
            "main:refs/heads/main",
            "+refs/heads/main:refs/heads/other",
        ],
    );
    git(&shallow, &["fsck", "--no-dangling"]);
}

/// `repack -adb` of a history whose commits share one date (and have
/// reflog entries): git walks all tips in one queue, so the commits are
/// packed in another order than a walk from the branch alone, and the
/// bitmap selection (which follows the pack order) picks other commits.
#[test]
fn repack_bitmap_selection_of_equal_dates_matches_git() {
    let mut fx =
        fixture()
            .git(["init", "-q", "-b", "main"])
            .git(["config", "maintenance.auto", "false"]);
    for c in 0..120 {
        fx = fx
            .write(format!("f{}", c % 7), format!("{c}\n"))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", &format!("c{c}")]);
    }
    if fx.is_skipped() {
        return;
    }
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit"));
    let selected = |bin: &Path| -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("r");
        copy_dir(&fx.work_dir(), &d);
        let out = run(&fx, bin, &d, &["repack", "-adbq"]);
        assert!(out.status.success());
        let revs = run(&fx, fx.reference_git(), &d, &["rev-list", "main"]);
        String::from_utf8_lossy(&revs.stdout)
            .lines()
            .filter(|c| {
                run(
                    &fx,
                    fx.reference_git(),
                    &d,
                    &["rev-list", "--test-bitmap", c],
                )
                .status
                .success()
            })
            .map(str::to_string)
            .collect()
    };
    let want = selected(fx.reference_git());
    assert!(!want.is_empty());
    assert_eq!(want, selected(rgit));
}

/// `repack` lists the blobs and trees the index names after the commits it
/// walks (git's pending objects come last), so the delta search sees the
/// objects in git's order and finds the same deltas: a chain of three
/// versions of a file is stored as a chain of length two.
#[test]
fn repack_lists_indexed_objects_after_commits() {
    // Incompressible text of about 130 kB, like the blobs of git's t5003.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let base: String = (0..12000)
        .map(|_| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            format!("{:08x}\n", x >> 32)
        })
        .collect();
    let mut fx = fixture()
        .git(["init", "-q", "-b", "main"])
        .write("base", &base)
        .write("delta-1", format!("{base}trailing data\n"))
        .write("delta-2", format!("{base}trailing data\ntrailing data\n"))
        .git(["add", "."])
        .git(["commit", "-q", "-m", "blobs"]);
    if fx.is_skipped() {
        return;
    }
    // The deltas the repack found, read by the same binary that wrote them.
    fx.compare([
        "-c",
        "alias.chk=!git repack -Ad -q && git cat-file --batch-all-objects \
         --batch-check='%(objectname) %(objecttype) %(deltabase)'",
        "chk",
    ])
    .checks([Check::ExitCode, Check::Stdout])
    .run();
}
