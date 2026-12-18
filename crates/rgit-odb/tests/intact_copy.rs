// SPDX-License-Identifier: MIT

//! `ObjectDatabase::read_intact` (#958): a copy that does not hash to its id
//! is skipped; the first of the other copies (other packs, the loose object,
//! alternates) that does is returned and reported once.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use common::{reference, repo};
use rgit_hash::HashKind;
use rgit_object::ObjectKind;
use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};

/// The loose file of `id` holding the blob `content` (wrong, when it is not
/// the content of `id`).
fn write_loose(objects: &std::path::Path, id: &str, content: &[u8]) {
    let dir = objects.join(&id[..2]);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(&id[2..]);
    let _ = std::fs::remove_file(&file);
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(format!("blob {}\0", content.len()).as_bytes())
        .unwrap();
    z.write_all(content).unwrap();
    std::fs::write(file, z.finish().unwrap()).unwrap();
}

#[test]
fn reads_the_intact_copy_of_an_alternate_and_reports_it() {
    let Some(bin) = reference() else { return };
    let kind = HashKind::Sha1;
    let alt = repo(&bin, "intact-alt", kind);
    std::fs::write(alt.dir.join("f"), "the real content\n").unwrap();
    alt.run(&["add", "f"], b"");
    let id = alt.oid(&["rev-parse", ":f"], b"");
    let hex = id.to_hex();
    // Loose copy in the alternate (git wrote the object loose on `add`).
    assert!(alt.objects().join(&hex[..2]).join(&hex[2..]).exists());

    let own = repo(&bin, "intact-own", kind);
    write_loose(&own.objects(), &hex, b"wrong\n");
    let dirs = ObjectDirs {
        alternates: Some(alt.objects().into_os_string()),
        ..ObjectDirs::default()
    };
    let mut odb =
        ObjectDatabase::open_with_packs(own.objects(), kind, LooseOptions::default(), &dirs);
    let told = Arc::new(Mutex::new(Vec::new()));
    let sink = told.clone();
    odb.set_error_sink(move |e| sink.lock().unwrap().extend(e.git_lines()));

    // The ordinary read returns the wrong copy; the intact one is found.
    let first = odb.read(&id).unwrap().unwrap();
    assert_eq!(first.data, b"wrong\n");
    let intact = odb.read_intact(&id).expect("an intact copy");
    assert_eq!(intact.kind, ObjectKind::Blob);
    assert_eq!(intact.data, b"the real content\n");
    let told = told.lock().unwrap();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains(&hex) && told[0].contains("using the intact copy in"),
        "{told:?}"
    );
}

#[test]
fn no_intact_copy_is_none() {
    let Some(bin) = reference() else { return };
    let kind = HashKind::Sha1;
    let g = repo(&bin, "intact-none", kind);
    std::fs::write(g.dir.join("f"), "content\n").unwrap();
    g.run(&["add", "f"], b"");
    let id = g.oid(&["rev-parse", ":f"], b"");
    let hex = id.to_hex();
    write_loose(&g.objects(), &hex, b"wrong\n");
    let odb = ObjectDatabase::open_with_packs(
        g.objects(),
        kind,
        LooseOptions::default(),
        &ObjectDirs::default(),
    );
    assert!(odb.read_intact(&id).is_none());
    let unknown: rgit_hash::ObjectId = "1234567890123456789012345678901234567890".parse().unwrap();
    assert!(odb.read_intact(&unknown).is_none());
}
