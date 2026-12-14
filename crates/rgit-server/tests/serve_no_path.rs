// SPDX-License-Identifier: MIT
//! Serving a fetch needs no program at all: with an empty `PATH` (and a
//! service that was given no command) the request is answered with a
//! complete pack. This is the only test of its binary because it changes
//! the process environment.

use rgit_config::{ConfigSet, Origin, Scope, parse_bytes};
use rgit_difftest::Fixture;
use rgit_hash::HashKind;
use rgit_odb::{LooseOptions, ObjectDatabase};
use rgit_protocol::ProtocolVersion;
use rgit_refs::files::FilesStore;
use rgit_server::upload_pack::{Options, Repository, upload_pack};

#[test]
fn serving_with_an_empty_path() {
    let mut fx = Fixture::new().git(["init", "-q", "srv"]);
    for name in ["a", "b"] {
        fx = fx
            .write(format!("srv/{name}"), format!("{name}\n"))
            .git(["-C", "srv", "add", name])
            .git(["-C", "srv", "commit", "-q", "-m", name])
            .tick();
    }
    if fx.is_skipped() {
        return;
    }
    let main = String::from_utf8(fx.git_stdout(["-C", "srv", "rev-parse", "main"]))
        .unwrap()
        .trim()
        .to_owned();
    let git_dir = fx.work_dir().join("srv/.git");
    let odb = ObjectDatabase::open_with_packs(
        git_dir.join("objects"),
        HashKind::Sha1,
        LooseOptions::default(),
        &rgit_odb::ObjectDirs::default(),
    );
    let refs = FilesStore::new(&git_dir, HashKind::Sha1);
    let config: ConfigSet =
        parse_bytes(b"", Origin::CommandLine, Scope::Command).expect("configuration");
    let repo = Repository {
        hash: HashKind::Sha1,
        odb: &odb,
        refs: &refs,
        config: &config,
        shallow: Vec::new(),
        attributes: None,
    };
    let mut opts = Options::in_process();
    opts.protocol = ProtocolVersion::V2;
    opts.stateless_rpc = true;
    let line = format!("want {main}\n");
    let mut input = Vec::new();
    for part in [
        "command=fetch\n".to_owned(),
        "0001".to_owned(),
        line,
        "done\n".to_owned(),
        "0000".to_owned(),
    ] {
        if part == "0001" || part == "0000" {
            input.extend_from_slice(part.as_bytes());
        } else {
            input.extend_from_slice(format!("{:04x}{part}", part.len() + 4).as_bytes());
        }
    }
    let path = std::env::var_os("PATH");
    // SAFETY: the only test of this binary; no other thread reads the
    // environment meanwhile.
    unsafe { std::env::set_var("PATH", "") };
    let mut output = Vec::new();
    let served = upload_pack(&repo, &opts, input.as_slice(), &mut output);
    // SAFETY: as above.
    unsafe {
        match path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
    }
    served.expect("served without any program");
    assert!(output.windows(4).any(|w| w == b"PACK"), "a pack was sent");
}
