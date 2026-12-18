// SPDX-License-Identifier: MIT
//! Fetches served by the library alone: `upload_pack` on one `Repository`
//! with no command to start (`Options::in_process`), in memory, and the
//! pack it sends checked by the reference git (`index-pack`, `fsck`). If
//! serving started a child process the call would fail, as there is no
//! command to run.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rgit_config::{ConfigSet, Origin, Scope, parse_bytes};
use rgit_difftest::Fixture;
use rgit_hash::HashKind;
use rgit_odb::{LooseOptions, ObjectDatabase};
use rgit_protocol::ProtocolVersion;
use rgit_refs::files::FilesStore;
use rgit_server::upload_pack::{Options, Repository, upload_pack};

/// `srv`: three commits on `main`, a tag on the first, an annotated tag on
/// the second.
fn fixture() -> Fixture {
    let mut fx = Fixture::new().git(["init", "-q", "srv"]);
    for name in ["one", "two", "three"] {
        let body = format!("{name}\n").repeat(200);
        fx = fx
            .write(format!("srv/{name}"), body)
            .git(["-C", "srv", "add", name])
            .git(["-C", "srv", "commit", "-q", "-m", name])
            .tick();
    }
    fx.git(["-C", "srv", "tag", "light", "HEAD~2"]).git([
        "-C",
        "srv",
        "tag",
        "-a",
        "-m",
        "annotated",
        "v1",
        "HEAD~1",
    ])
}

fn rev(fx: &Fixture, name: &str) -> String {
    String::from_utf8(fx.git_stdout(["-C", "srv", "rev-parse", name]))
        .unwrap()
        .trim()
        .to_owned()
}

fn pkt(line: &str) -> Vec<u8> {
    match line {
        "0000" | "0001" => line.as_bytes().to_vec(),
        _ => format!("{:04x}{line}\n", line.len() + 5).into_bytes(),
    }
}

fn request(lines: &[&str]) -> Vec<u8> {
    lines.iter().flat_map(|l| pkt(l)).collect()
}

/// What a response carried: the pack (sideband 1) and the progress text
/// (sideband 2); `sections` are the lines before the pack.
struct Reply {
    pack: Vec<u8>,
    progress: String,
    sections: Vec<String>,
}

fn decode(mut data: &[u8], v2: bool) -> Reply {
    let mut reply = Reply {
        pack: Vec::new(),
        progress: String::new(),
        sections: Vec::new(),
    };
    let mut in_pack = !v2;
    while data.len() >= 4 {
        let len = usize::from_str_radix(std::str::from_utf8(&data[..4]).unwrap(), 16).unwrap();
        if len < 4 {
            data = &data[4..];
            continue;
        }
        let payload = &data[4..len];
        data = &data[len..];
        if in_pack {
            match payload.first() {
                Some(1) => reply.pack.extend_from_slice(&payload[1..]),
                Some(2) => reply
                    .progress
                    .push_str(&String::from_utf8_lossy(&payload[1..])),
                Some(3) => panic!("error band: {}", String::from_utf8_lossy(&payload[1..])),
                _ => reply
                    .sections
                    .push(String::from_utf8_lossy(payload).into_owned()),
            }
            continue;
        }
        let line = String::from_utf8_lossy(payload).into_owned();
        if line == "packfile\n" {
            in_pack = true;
        }
        reply.sections.push(line);
    }
    reply
}

fn serve(fx: &Fixture, config: &str, protocol: ProtocolVersion, input: &[u8]) -> Reply {
    let git_dir = fx.work_dir().join("srv/.git");
    let odb = ObjectDatabase::open_with_packs(
        git_dir.join("objects"),
        HashKind::Sha1,
        LooseOptions::default(),
        &rgit_odb::ObjectDirs::default(),
    );
    let refs = FilesStore::new(&git_dir, HashKind::Sha1);
    let config: ConfigSet = parse_bytes(config.as_bytes(), Origin::CommandLine, Scope::Command)
        .expect("test configuration");
    let repo = Repository {
        hash: HashKind::Sha1,
        odb: &odb,
        refs: &refs,
        config: &config,
        shallow: Vec::new(),
        attributes: None,
    };
    let mut opts = Options::in_process();
    assert!(opts.pack_objects.git.is_empty(), "no command to start");
    opts.protocol = protocol;
    opts.stateless_rpc = true;
    let mut output = Vec::new();
    upload_pack(&repo, &opts, input, &mut output).expect("served");
    decode(&output, protocol == ProtocolVersion::V2)
}

fn git(fx: &Fixture, dir: &Path, args: &[&str], stdin: &[u8]) -> (bool, String) {
    let mut child = Command::new(fx.reference_git())
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("HOME", fx.home_dir())
        .env("XDG_CONFIG_HOME", fx.home_dir().join("xdg"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// A fresh repository `name` in which the pack is completed.
fn receive(fx: &Fixture, name: &str, pack: &[u8]) -> std::path::PathBuf {
    let dir = fx.work_dir().join(name);
    let (ok, text) = git(fx, &fx.work_dir(), &["init", "-q", name], b"");
    assert!(ok, "{text}");
    let (ok, text) = git(fx, &dir, &["index-pack", "--stdin", "--fix-thin"], pack);
    assert!(ok, "index-pack: {text}");
    dir
}

#[test]
fn clone_by_wants_with_tags() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let (main, v1) = (rev(&fx, "main"), rev(&fx, "v1"));
    let req = request(&[
        "command=fetch",
        "0001",
        &format!("want {main}"),
        "ofs-delta",
        "include-tag",
        "thin-pack",
        "done",
        "0000",
    ]);
    let reply = serve(&fx, "", ProtocolVersion::V2, &req);
    assert_eq!(reply.sections[0], "packfile\n");
    let dst = receive(&fx, "dst", &reply.pack);
    // Everything arrived, the annotated tag along with it (`include-tag`).
    for id in [&main, &v1] {
        let (ok, text) = git(&fx, &dst, &["cat-file", "-e", id], b"");
        assert!(ok, "{id}: {text}");
    }
    let (ok, text) = git(&fx, &dst, &["rev-list", "--objects", &main], b"");
    assert!(ok, "{text}");
    assert_eq!(text.lines().count(), 3 + 3 + 3, "commits, trees, blobs");
    let (ok, text) = git(&fx, &dst, &["fsck", "--no-dangling"], b"");
    assert!(ok, "fsck: {text}");
}

#[test]
fn thin_pack_against_haves() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let (main, old) = (rev(&fx, "main"), rev(&fx, "main~1"));
    let req = request(&[
        "command=fetch",
        "0001",
        &format!("want {main}"),
        &format!("have {old}"),
        "thin-pack",
        "ofs-delta",
        "done",
        "0000",
    ]);
    let reply = serve(&fx, "", ProtocolVersion::V2, &req);
    // The receiver has the old history already.
    let base = reply.pack.clone();
    let full = serve(
        &fx,
        "",
        ProtocolVersion::V2,
        &request(&[
            "command=fetch",
            "0001",
            &format!("want {old}"),
            "done",
            "0000",
        ]),
    );
    let dst = receive(&fx, "dst", &full.pack);
    let (ok, text) = git(&fx, &dst, &["index-pack", "--stdin", "--fix-thin"], &base);
    assert!(ok, "{text}");
    let (ok, text) = git(&fx, &dst, &["cat-file", "-e", &main], b"");
    assert!(ok, "{text}");
    // Only the new commit, its tree and its blob are in the pack.
    assert!(base.len() < full.pack.len(), "thin pack is smaller");
}

#[test]
fn shallow_and_filtered_fetch_with_progress() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let main = rev(&fx, "main");
    let req = request(&[
        "command=fetch",
        "0001",
        &format!("want {main}"),
        "deepen 1",
        "filter blob:none",
        "done",
        "0000",
    ]);
    let reply = serve(
        &fx,
        "[uploadpack]\nallowFilter = true\n",
        ProtocolVersion::V2,
        &req,
    );
    assert!(
        reply.sections.iter().any(|l| l.starts_with("shallow ")),
        "{:?}",
        reply.sections
    );
    let dst = receive(&fx, "dst", &reply.pack);
    let (ok, text) = git(
        &fx,
        &dst,
        &["rev-list", "--objects", "--missing=print", &main],
        b"",
    );
    assert!(ok, "{text}");
    // One commit and its tree arrived; the blobs (and the parent behind
    // the shallow boundary) did not.
    assert_eq!(
        text.lines().filter(|l| !l.starts_with('?')).count(),
        2,
        "{text}"
    );
    // Progress goes on sideband 2 like `pack-objects --progress` does.
    assert!(
        reply.progress.contains("Enumerating objects"),
        "{}",
        reply.progress
    );
    assert!(reply.progress.contains("Total "), "{}", reply.progress);
}

#[test]
fn protocol_v0_with_sideband() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let main = rev(&fx, "main");
    let mut req = pkt(&format!("want {main} side-band-64k ofs-delta no-progress"));
    req.extend(pkt("0000"));
    req.extend(pkt("done"));
    let reply = serve(&fx, "", ProtocolVersion::V0, &req);
    let dst = receive(&fx, "dst", &reply.pack);
    let (ok, text) = git(&fx, &dst, &["fsck", "--no-dangling"], b"");
    assert!(ok, "{text}");
    assert!(reply.progress.is_empty(), "no-progress: {}", reply.progress);
}

/// A hook of `uploadpack.packObjectsHook` names a program; the library
/// path starts none, so the hook is not run.
#[test]
fn pack_objects_hook_is_not_run_in_process() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let marker = fx.work_dir().join("hook-ran");
    // Quoted, with the backslashes of a Windows path escaped.
    let quoted = marker.display().to_string().replace('\\', "\\\\");
    let config = format!("[uploadpack]\npackObjectsHook = \"touch {quoted}\"\n");
    let main = rev(&fx, "main");
    let req = request(&[
        "command=fetch",
        "0001",
        &format!("want {main}"),
        "done",
        "0000",
    ]);
    let reply = serve(&fx, &config, ProtocolVersion::V2, &req);
    assert!(!reply.pack.is_empty());
    assert!(!marker.exists(), "the hook ran");
}

/// A cancelled token stops pack generation before anything is written.
#[test]
fn cancelled_generation_stops() {
    use rgit_pack::write::Tip;
    use rgit_progress::callback::Cancel;
    use rgit_server::pack_gen::{PackError, PackRepo, Refs, Request, Selection, generate};

    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let git_dir = fx.work_dir().join("srv/.git");
    let odb = ObjectDatabase::open_with_packs(
        git_dir.join("objects"),
        HashKind::Sha1,
        LooseOptions::default(),
        &rgit_odb::ObjectDirs::default(),
    );
    let config = ConfigSet::default();
    let repo = PackRepo::new(HashKind::Sha1, &odb, &config);
    let main = rgit_hash::ObjectId::from_hex(HashKind::Sha1, rev(&fx, "main").as_bytes()).unwrap();
    let request = Request {
        selection: Selection {
            tips: vec![Tip {
                id: main,
                exclude: false,
            }],
            ..Default::default()
        },
        ofs_delta: true,
        include_tag: false,
        tags: Refs::default(),
        island_refs: Refs::default(),
        uri_protocols: Vec::new(),
        meters: rgit_progress::Meters::hidden(),
        options: None,
        release_memory: None,
    };
    let cancel = Cancel::new();
    let mut lines = |_: &[String]| Ok(());
    let (made, out) = generate(&repo, &request, &cancel, &mut lines, Vec::new()).unwrap();
    assert_eq!(made.summary.entries.len(), 9);
    assert_eq!(&out[..4], b"PACK");
    cancel.cancel();
    let err = generate(&repo, &request, &cancel, &mut lines, Vec::new()).unwrap_err();
    assert!(matches!(err, PackError::Cancelled), "{err}");
}

/// The `srv` repository of [`fixture`] with a reachability bitmap (and its
/// name-hash cache) over everything.
fn bitmapped() -> Fixture {
    fixture().git(["-C", "srv", "repack", "-adbq"])
}

fn open_odb(fx: &Fixture) -> ObjectDatabase {
    ObjectDatabase::open_with_packs(
        fx.work_dir().join("srv/.git/objects"),
        HashKind::Sha1,
        LooseOptions::default(),
        &rgit_odb::ObjectDirs::default(),
    )
}

#[test]
fn bitmap_listing_is_what_the_walk_finds() {
    use rgit_pack::write::ListedObject;
    use rgit_server::pack_gen::bitmap;
    let fx = bitmapped();
    if fx.is_skipped() {
        return;
    }
    let odb = open_odb(&fx);
    let env = bitmap::Env::QUIET;
    let index = bitmap::open(odb.packs().unwrap().set(), &env).expect("a bitmap");
    assert!(index.has_hash_cache(), "git writes the name-hash cache");
    let id = |name: &str| {
        rgit_hash::ObjectId::from_hex(HashKind::Sha1, rev(&fx, name).as_bytes()).unwrap()
    };
    for (wants, haves) in [
        (vec![id("main")], vec![]),
        (vec![id("main")], vec![id("main~1")]),
        (vec![id("v1")], vec![id("main~2")]),
        (vec![id("main"), id("v1")], vec![id("main~1")]),
    ] {
        let listed: Vec<ListedObject> =
            bitmap::list(&index, &odb, HashKind::Sha1, &wants, &haves).expect("listed");
        let walked = bitmap::walk(&odb, HashKind::Sha1, &wants, &haves, &env).expect("walked");
        let ids: Vec<_> = listed.iter().map(|o| o.id).collect();
        assert_eq!(ids, walked, "{wants:?} not {haves:?}");
        // Kinds are the real ones, and the files carry the hash of their
        // path (the commits and the trees of this history have none).
        for o in &listed {
            let (kind, _) = odb
                .header(&o.id)
                .unwrap()
                .map(|h| (h.kind, h.size))
                .unwrap();
            assert_eq!(o.kind, kind);
            let blob = o.kind == rgit_object::ObjectKind::Blob;
            assert_eq!(o.name_hash != 0, blob, "{:?}", o.kind);
        }
        let hash = |name: &str| rgit_pack::bitmap::name_hash_v1(name.as_bytes());
        for o in listed
            .iter()
            .filter(|o| o.kind == rgit_object::ObjectKind::Blob)
        {
            assert!(
                ["one", "two", "three"]
                    .iter()
                    .any(|n| hash(n) == o.name_hash)
            );
        }
    }
    // Nothing asked for, nothing to answer.
    assert!(bitmap::list(&index, &odb, HashKind::Sha1, &[], &[]).is_none());
}

#[test]
fn fetches_from_a_bitmapped_repository() {
    let fx = bitmapped();
    if fx.is_skipped() {
        return;
    }
    let (main, old) = (rev(&fx, "main"), rev(&fx, "main~1"));
    let ask = |extra: &[&str], have: Option<&str>| {
        let want = format!("want {main}");
        let have = have.map(|h| format!("have {h}"));
        let mut lines = vec!["command=fetch", "0001", &want, "ofs-delta"];
        lines.extend_from_slice(extra);
        if let Some(h) = &have {
            lines.push(h);
        }
        lines.extend(["done", "0000"]);
        serve(&fx, "", ProtocolVersion::V2, &request(&lines))
    };
    // A whole clone, with the options a clone may carry.
    for (n, extra) in [&["include-tag"][..], &["thin-pack"][..], &[][..]]
        .into_iter()
        .enumerate()
    {
        let reply = ask(extra, None);
        assert!(reply.progress.is_empty() || !reply.progress.contains("error"));
        let dst = receive(&fx, &format!("dst{n}"), &reply.pack);
        let (ok, text) = git(&fx, &dst, &["fsck", "--no-dangling"], b"");
        assert!(ok, "fsck: {text}");
        let (ok, text) = git(&fx, &dst, &["rev-list", "--objects", &main], b"");
        assert!(ok, "{text}");
        assert_eq!(text.lines().count(), 9);
        if extra == ["include-tag"] {
            // The annotated tag points into the pack: it goes along.
            let (ok, text) = git(&fx, &dst, &["cat-file", "-t", &rev(&fx, "v1")], b"");
            assert!(ok && text.trim() == "tag", "{text}");
        }
    }
    // What the reader lacks, with the old history at hand.
    let full = ask(&[], Some(&old));
    let thin = ask(&["thin-pack"], Some(&old));
    for (n, pack) in [full.pack, thin.pack].into_iter().enumerate() {
        let history = serve(
            &fx,
            "",
            ProtocolVersion::V2,
            &request(&[
                "command=fetch",
                "0001",
                &format!("want {old}"),
                "done",
                "0000",
            ]),
        );
        let dst = receive(&fx, &format!("inc{n}"), &history.pack);
        let (ok, text) = git(&fx, &dst, &["index-pack", "--stdin", "--fix-thin"], &pack);
        assert!(ok, "{text}");
        let (ok, text) = git(&fx, &dst, &["fsck", "--no-dangling"], b"");
        assert!(ok, "fsck: {text}");
        let (ok, text) = git(&fx, &dst, &["cat-file", "-e", &main], b"");
        assert!(ok, "{text}");
    }
}
