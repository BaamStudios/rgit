// SPDX-License-Identifier: MIT
//! `for-each-ref` and its format language against the reference git:
//! every atom over branches, tags of every kind and remote-tracking refs,
//! opening atoms, quoting, colours, sorting, the reachability filters
//! and the error messages. Dates are fixed by the fixture.

use rgit_difftest::{Check, Fixture};

const CHECKS: [Check; 3] = [Check::ExitCode, Check::Stdout, Check::Stderr];

/// History with trailers and multi-line messages, tags of every kind,
/// branches with upstreams (one gone), a push remote, a mailmap and a
/// linked work tree.
fn fixture() -> Option<Fixture> {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write(
            ".mailmap",
            "A Thor <athor@example.com> A U Thor <author@example.com>\n",
        )
        .write("a", "1\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "first line\nsecond line\n\nbody one\n\tbody two\n\nAcked-by: X <x@y>\n  folded\nSigned-off-by: A U Thor <author@example.com>"])
        .tick()
        .git(["tag", "v1.2"])
        .git(["tag", "-a", "-m", "annotated\n\nwith body\n\nKey: value", "v1.10"])
        .git(["-c", "advice.nestedTag=false", "tag", "-a", "-m", "nested", "nest", "v1.10"])
        .git(["tag", "-a", "-m", "of a tree", "tree-tag", "HEAD^{tree}"])
        .git(["tag", "blob-tag", "HEAD:a"])
        .write("sig", "signed-looking\n-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----\n")
        .git(["tag", "-F", "sig", "--cleanup=verbatim", "fake-sig"])
        .git(["branch", "side"])
        .write("a", "2\n")
        .git(["commit", "-q", "-a", "-m", "two"])
        .tick()
        .git(["tag", "v1.9"])
        .write("a", "3\n")
        .git(["commit", "-q", "-a", "-m", "three: a subject. with -- odd chars"])
        .tick()
        .git(["remote", "add", "origin", "/nowhere"])
        .git(["remote", "add", "fork", "/elsewhere"])
        .git(["config", "remote.fork.push", "refs/heads/*:refs/heads/pushed/*"])
        .git(["update-ref", "refs/remotes/origin/main", "HEAD~1"])
        .git(["update-ref", "refs/remotes/origin/side", "HEAD"])
        .git(["update-ref", "refs/remotes/fork/pushed/main", "HEAD~2"])
        .git(["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"])
        .git(["branch", "--set-upstream-to=origin/main", "main"])
        .git(["config", "branch.main.pushRemote", "fork"])
        .git(["config", "branch.side.remote", "origin"])
        .git(["config", "branch.side.merge", "refs/heads/side"])
        .git(["branch", "gone"])
        .git(["config", "branch.gone.remote", "origin"])
        .git(["config", "branch.gone.merge", "refs/heads/gone"])
        .git(["branch", "local", "HEAD~2"])
        .git(["config", "branch.local.remote", "."])
        .git(["config", "branch.local.merge", "refs/heads/main"])
        .git(["worktree", "add", "-q", "-b", "wt", "../wt", "HEAD~1"]);
    (!fx.is_skipped()).then_some(fx)
}

#[track_caller]
fn all_same(fx: &mut Fixture, cases: &[&[&str]]) {
    let mut failures = Vec::new();
    for args in cases {
        if let Err(m) = fx.compare(*args).checks(CHECKS).try_run() {
            failures.push(m.to_string());
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn object_and_name_atoms() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &["for-each-ref"],
            &[
                "for-each-ref",
                "--format=%(refname)|%(refname:short)|%(refname:lstrip=-1)|%(refname:rstrip=-2)|%(HEAD)|%(symref)|%(symref:short)|%(*refname)",
            ],
            &[
                "for-each-ref",
                "--format=%(objectname)|%(objectname:short)|%(objectname:short=12)|%(objecttype)|%(objectsize)|%(objectsize:disk)|%(deltabase)",
            ],
            &[
                "for-each-ref",
                "--format=%(tree)|%(tree:short)|%(parent:short=5)|%(numparent)|%(object)|%(type)|%(tag)|%(raw:size)",
            ],
            &[
                "for-each-ref",
                "--format=%(*objectname)|%(*objecttype)|%(*objectsize)|%(*subject)|%(*authorname)|%(*tree:short)",
                "refs/tags",
            ],
            &[
                "for-each-ref",
                "--format=%(raw)",
                "refs/tags/v1.10",
                "refs/heads/main",
            ],
        ],
    );
}

#[test]
fn person_and_message_atoms() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &[
                "for-each-ref",
                "--format=%(author)|%(authorname)|%(authoremail)|%(authoremail:trim)|%(authoremail:localpart)|%(authordate)|%(authordate:iso8601)|%(authordate:unix)",
            ],
            // `%(creator)` stays out of the formats with mailmap atoms: git
            // reads freed memory for `%(creator)` after a committer mailmap
            // atom (AddressSanitizer: heap-use-after-free), so its output
            // there depends on the allocator (empty on macOS).
            &[
                "for-each-ref",
                "--format=%(committer)|%(committername:mailmap)|%(committeremail:mailmap,trim)|%(tagger)|%(taggerdate:short)|%(authorname:mailmap)|%(authoremail:mailmap)",
            ],
            &[
                "for-each-ref",
                "--format=%(committer)|%(tagger)|%(taggerdate:short)|%(creator)|%(creatordate:rfc2822)",
            ],
            &[
                "for-each-ref",
                "--format=[%(subject)][%(subject:sanitize)][%(body)][%(contents:subject)][%(contents:body)][%(contents:signature)][%(contents:size)]",
            ],
            &[
                "for-each-ref",
                "--format=[%(contents)][%(contents:lines=1)][%(contents:lines=3)][%(contents:lines=0)]",
            ],
            &[
                "for-each-ref",
                "--format=%(author:mailmap)|%(creator:x)|%(object:short)",
            ],
        ],
    );
}

#[test]
fn trailers() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &[
                "for-each-ref",
                "--format=%(trailers)|",
                "refs/heads/side",
                "refs/tags/v1.10",
            ],
            &[
                "for-each-ref",
                "--format=%(trailers:only)|%(trailers:unfold)|%(contents:trailers:key=acked-by:)",
                "refs/heads/side",
            ],
            &[
                "for-each-ref",
                "--format=%(trailers:key=Signed-off-by,valueonly,separator=%x2C)|%(trailers:keyonly,separator=%x3B)|%(trailers:key_value_separator=%x3D,unfold)",
                "refs/heads/side",
            ],
            &["for-each-ref", "--format=%(trailers:bogus)"],
            &["for-each-ref", "--format=%(trailers:key)"],
            &["for-each-ref", "--format=%(contents:trailersonly)"],
        ],
    );
}

#[test]
fn tracking_and_worktrees() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &[
                "for-each-ref",
                "--format=%(refname:short)|%(upstream)|%(upstream:short)|%(upstream:track)|%(upstream:trackshort)|%(upstream:track,nobracket)|%(upstream:remotename)|%(upstream:remoteref)",
                "refs/heads",
            ],
            &[
                "for-each-ref",
                "--format=%(refname:short)|%(push)|%(push:short)|%(push:track)|%(push:trackshort)|%(push:remotename)|%(push:remoteref)|%(upstream:lstrip=-1)",
                "refs/heads",
            ],
            &[
                "for-each-ref",
                "--format=%(refname:short) %(ahead-behind:main) %(ahead-behind:side)",
            ],
            &[
                "for-each-ref",
                "--format=%(refname:short) %(worktreepath)",
                "refs/heads",
            ],
            &["for-each-ref", "--format=%(ahead-behind)"],
            &["for-each-ref", "--format=%(ahead-behind:nope)"],
            &["for-each-ref", "--format=%(upstream:short,track)"],
            &["for-each-ref", "--format=%(refname:lstrip=x)"],
        ],
    );
}

#[test]
fn opening_atoms_quoting_and_color() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &[
                "for-each-ref",
                "--format=%(if)%(*objectname)%(then)annotated %(*objecttype)%(else)plain%(end)|%(if:equals=main)%(refname:short)%(then)M%(end)|%(if:notequals=main)%(refname:short)%(then)N%(end)",
            ],
            &[
                "for-each-ref",
                "--format=|%(align:20)%(refname:short)%(end)|%(align:middle,20)%(refname:short)%(end)|%(align:width=20,position=right)%(refname:short)%(end)|",
            ],
            &[
                "for-each-ref",
                "--shell",
                "--format=|%(align:30,middle)'%(refname:short)| %(authorname)'%(end)|%(if)%(HEAD)%(then)it's head%(end)",
            ],
            &["for-each-ref", "--perl", "--format=%(subject) %(refname)"],
            &["for-each-ref", "--python", "--format=%(subject) %(body)"],
            &["for-each-ref", "--tcl", "--format=%(subject) [%(refname)]"],
            &["for-each-ref", "--python", "--format=%(raw)"],
            &[
                "for-each-ref",
                "--perl",
                "--format=%(raw:size)",
                "refs/heads",
            ],
            &[
                "for-each-ref",
                "--color",
                "--format=%(color:red)%(refname:short)%(color:reset) %(color:bold blue)x",
            ],
            &[
                "for-each-ref",
                "--color=never",
                "--format=%(color:red)%(refname:short)",
            ],
            &["for-each-ref", "--format=%(color:red)%(refname:short)"],
            &[
                "for-each-ref",
                "--omit-empty",
                "--format=%(if)%(upstream)%(then)%(refname)%(end)",
            ],
            &["for-each-ref", "--format=%(if)"],
            &["for-each-ref", "--format=%(then)"],
            &["for-each-ref", "--format=%(if)%(then)%(then)%(end)"],
            &["for-each-ref", "--format=%(if)%(then)%(else)%(else)%(end)"],
            &["for-each-ref", "--format=%(if)%(else)%(end)"],
            &["for-each-ref", "--format=%(if)%(end)"],
            &["for-each-ref", "--format=%(end)"],
            &["for-each-ref", "--format=%(align)"],
            &["for-each-ref", "--format=%(align:left,right)"],
            &["for-each-ref", "--format=%(align:position=up)"],
            &["for-each-ref", "--format=%(color)"],
            &["for-each-ref", "--format=%(color:nocolor)"],
            &["for-each-ref", "--format=%(rest)"],
            &["for-each-ref", "--format=%(authoremail:trim,bad)"],
            &["for-each-ref", "--format=%(contents:lines=-1)"],
            &["for-each-ref", "--format=%(objectname:short=0)"],
            &["for-each-ref", "--format=%(authordate:bogus)"],
            &["for-each-ref", "--format=%()"],
        ],
    );
}

#[test]
fn sorting_and_filters() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=version:refname",
                "refs/tags",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=-v:refname",
                "--sort=objecttype",
            ],
            &[
                "for-each-ref",
                "--format=%(refname) %(creatordate:unix)",
                "--sort=-refname",
                "--sort=creatordate",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=objectsize",
                "--sort=raw",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=contents:size",
                "--ignore-case",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=refname",
                "--no-sort",
            ],
            &["for-each-ref", "--format=%(refname)", "--merged=HEAD~1"],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--merged",
                "--no-merged=HEAD~2",
            ],
            &["for-each-ref", "--format=%(refname)", "--contains=HEAD~1"],
            &["for-each-ref", "--format=%(refname)", "--no-contains=HEAD"],
            &["for-each-ref", "--format=%(refname)", "--points-at=v1.10"],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--count=3",
                "--sort=-refname",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--exclude=refs/tags/v*",
                "refs/tags",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--start-after=refs/remotes",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--start-after=x",
                "refs/tags",
            ],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--start-after=x",
                "--sort=refname",
            ],
            &["for-each-ref", "--format=%(refname)", "--merged=nope"],
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--contains=HEAD^{tree}",
            ],
            &["for-each-ref", "--count=nope"],
            &["for-each-ref", "--sort=bogus"],
        ],
    );
    fx.compare(["for-each-ref", "--format=%(refname)", "--stdin"])
        .stdin(b"refs/tags/v*\nrefs/heads/s\nrefs/heads/side\n".to_vec())
        .checks(CHECKS)
        .run();
}

#[test]
fn tag_list_formats() {
    let Some(mut fx) = fixture() else { return };
    all_same(
        &mut fx,
        &[
            &[
                "tag",
                "-l",
                "--format=%(refname:short) %(if)%(*objectname)%(then)%(contents:subject)%(end)|%(trailers:only)",
            ],
            &["tag", "-l", "--format=%(refname) %(ahead-behind:HEAD) !"],
            &[
                "tag",
                "-l",
                "--color",
                "--format=%(color:red)%(refname:short)",
            ],
            &[
                "-c",
                "color.ui=always",
                "tag",
                "-l",
                "--format=%(color:red)%(refname:short)",
            ],
            &["tag", "-l", "--sort=-taggerdate", "--sort=version:refname"],
            &[
                "tag",
                "-l",
                "--sort=tag",
                "--format=%(tag) %(refname:short)",
            ],
        ],
    );
}

/// A ref listed in name order before one whose history cannot be read:
/// git formats references as it reads them, so the first line is
/// printed, and its buffered standard output reaches a pipe after the
/// messages of the failure. A broken reference is warned about first
/// for the same reason.
#[test]
fn reachability_failure_and_warning_order() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    for i in 1..=3 {
        fx = fx
            .write("f", format!("{i}\n"))
            .git(["add", "f"])
            .git(["commit", "-q", "-m", &format!("c{i}")])
            .tick();
    }
    fx = fx
        .git(["branch", "a", "HEAD~1"])
        .git(["checkout", "-q", "--orphan", "other"])
        .git(["commit", "-q", "--allow-empty", "-m", "other"])
        .git(["checkout", "-q", "main"])
        .git(["branch", "0early", "other"])
        .write(".git/refs/heads/m-broken", "garbage\n");
    let root = String::from_utf8(fx.git_stdout(["rev-parse", "main~2"])).unwrap();
    let root = root.trim();
    let mut fx = fx.remove(format!(".git/objects/{}/{}", &root[..2], &root[2..]));

    let cases: &[&[&str]] = &[
        &["for-each-ref", "--format=%(refname)", "--contains=other"],
        &["for-each-ref", "--format=%(refname)", "--no-contains=other"],
        &[
            "for-each-ref",
            "--format=%(refname)",
            "--contains=other",
            "--sort=-refname",
        ],
        &["for-each-ref", "--format=%(refname)", "--points-at=other"],
        &["for-each-ref", "--format=%(refname)"],
    ];
    all_same(&mut fx, cases);

    // Both streams into one pipe: the order git writes them in.
    #[cfg(unix)]
    {
        let run = |program: &std::path::Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c")
                .arg("exec \"$0\" \"$@\" 2>&1")
                .arg(program)
                .args(args)
                .current_dir(fx.work_dir())
                .env("HOME", fx.home_dir())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(std::process::Stdio::null());
            let out = cmd.output().expect("run");
            (out.stdout, out.status.code())
        };
        let rgit = std::path::PathBuf::from(env!("CARGO_BIN_EXE_rgit"));
        for args in cases {
            let git = run(fx.reference_git(), args);
            let ours = run(&rgit, args);
            assert_eq!(
                String::from_utf8_lossy(&ours.0),
                String::from_utf8_lossy(&git.0),
                "{args:?}"
            );
            assert_eq!(ours.1, git.1, "{args:?}");
        }
    }
}

/// `%(*objectname)` of packed references whose objects are missing: a
/// peeled line does not stand in for reading the objects.
#[test]
fn deref_of_missing_objects_in_packed_refs() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["commit", "-q", "--allow-empty", "-m", "one"]);
    let head = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD"])).unwrap();
    let head = head.trim().to_owned();
    let ghost = "1".repeat(head.len());
    let ghost_peeled = "2".repeat(head.len());
    let gone = "4".repeat(head.len());
    let tag = format!("object {gone}\ntype commit\ntag dangling\ntagger a <a@b> 1 +0000\n\nmsg\n");
    let mut fx = fx.write("tagfile", tag);
    let dangling = String::from_utf8(fx.git_stdout([
        "hash-object",
        "-t",
        "tag",
        "-w",
        "--literally",
        "tagfile",
    ]))
    .unwrap();
    let dangling = dangling.trim();
    let header = "# pack-refs with: peeled fully-peeled sorted \n";
    let cases: [(&str, String); 3] = [
        (
            "ghost",
            format!("{header}{ghost} refs/tags/ghost\n^{ghost_peeled}\n"),
        ),
        (
            "dangling",
            format!("{header}{dangling} refs/tags/dangling\n^{gone}\n"),
        ),
        ("plain", format!("{header}{head} refs/tags/lw\n")),
    ];
    for (_, packed) in cases {
        fx = fx.write(".git/packed-refs", packed);
        for fmt in [
            "%(*objectname)",
            "%(refname) %(*objectname:short) %(*objecttype)",
        ] {
            let format = format!("--format={fmt}");
            all_same(&mut fx, &[&["for-each-ref", &format, "refs/tags"]]);
        }
    }
}

/// `%(*objectname)` and `%(*objecttype)` check the object a tag points to
/// by its type alone: a tag that claims another type than the object has,
/// a chain of tags and a target that is gone end as with git.
#[test]
fn deref_target_is_checked_without_its_contents() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["commit", "-q", "--allow-empty", "-m", "one"]);
    let hex = |fx: &Fixture, rev: &str| {
        String::from_utf8(fx.git_stdout(["rev-parse", rev]))
            .unwrap()
            .trim()
            .to_owned()
    };
    let commit = hex(&fx, "HEAD");
    let tree = hex(&fx, "HEAD^{tree}");
    let gone = "5".repeat(commit.len());
    let mut fx = fx;
    let mut tags = Vec::new();
    for (name, object, ty) in [
        ("fine", commit.as_str(), "commit"),
        ("claims-commit-is-tree", tree.as_str(), "commit"),
        ("claims-tree-is-commit", commit.as_str(), "tree"),
        ("claims-tag-is-commit", commit.as_str(), "tag"),
        ("gone", gone.as_str(), "commit"),
        ("gone-tag", gone.as_str(), "tag"),
    ] {
        let body =
            format!("object {object}\ntype {ty}\ntag {name}\ntagger a <a@b> 1 +0000\n\nmsg\n");
        fx = fx.write("tagfile", body);
        let id = String::from_utf8(fx.git_stdout([
            "hash-object",
            "-t",
            "tag",
            "-w",
            "--literally",
            "tagfile",
        ]))
        .unwrap();
        tags.push((name, id.trim().to_owned()));
    }
    let fine = tags[0].1.clone();
    let body = format!("object {fine}\ntype tag\ntag chain\ntagger a <a@b> 1 +0000\n\nmsg\n");
    fx = fx.write("tagfile", body);
    let chain = String::from_utf8(fx.git_stdout([
        "hash-object",
        "-t",
        "tag",
        "-w",
        "--literally",
        "tagfile",
    ]))
    .unwrap();
    tags.push(("chain", chain.trim().to_owned()));
    let mut packed = String::new();
    for (name, id) in &tags {
        packed.push_str(&format!("{id} refs/tags/{name}\n"));
    }
    let mut lines: Vec<&str> = packed.lines().collect();
    lines.sort_by_key(|l| l.split(' ').nth(1).map(str::to_owned));
    let packed = format!("# pack-refs with: sorted \n{}\n", lines.join("\n"));
    // Packed first, then the same references loose.
    fx = fx.write(".git/packed-refs", packed);
    for round in 0..2 {
        if round == 1 {
            fx = fx.write(".git/packed-refs", "# pack-refs with: sorted \n");
            for (name, id) in &tags {
                fx = fx.write(format!(".git/refs/tags/{name}"), format!("{id}\n"));
            }
        }
        for (name, _) in &tags {
            let pattern = format!("refs/tags/{name}");
            for fmt in [
                "%(*objectname)",
                "%(objectname) %(*objectname:short) %(*objecttype)",
                "%(*objecttype) %(*subject)",
            ] {
                let format = format!("--format={fmt}");
                all_same(&mut fx, &[&["for-each-ref", &format, &pattern]]);
            }
        }
    }
}
