// SPDX-License-Identifier: MIT

//! Two databases in one process do not share settings (#724): the extra
//! alternates and the lazy-fetch hook belong to the database they are
//! handed to.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_odb::lazy::LazyFetch;
use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rgit-odb-isolation-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn alternates_are_per_database() {
    let tmp = scratch("alternates");
    let (main, other) = (tmp.join("main/objects"), tmp.join("other/objects"));
    std::fs::create_dir_all(&main).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let hash = HashKind::Sha1;
    let id = ObjectDatabase::open(&other, hash, LooseOptions::default())
        .write(ObjectKind::Blob, b"borrowed\n")
        .unwrap();

    let with = ObjectDirs {
        alternates: Some(other.clone().into_os_string()),
        ..ObjectDirs::default()
    };
    let a = ObjectDatabase::open_with_packs(&main, hash, LooseOptions::default(), &with);
    let b = ObjectDatabase::open_with_packs(
        &main,
        hash,
        LooseOptions::default(),
        &ObjectDirs::default(),
    );
    assert!(a.contains(&id));
    assert!(!b.contains(&id));
    assert_eq!(a.object_dirs(), &with);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn lazy_fetch_is_per_database() {
    let tmp = scratch("lazy");
    let hash = HashKind::Sha1;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let lazy = Arc::new(LazyFetch::new(Arc::new(
        move |_: &std::path::Path, _: &[ObjectId]| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        },
    )));
    let mut a = ObjectDatabase::open(tmp.join("a"), hash, LooseOptions::default());
    a.set_lazy_fetch(Some(lazy.clone()));
    let b = ObjectDatabase::open(tmp.join("b"), hash, LooseOptions::default());

    let missing = rgit_hash::hash_object(hash, "blob", b"nowhere\n").unwrap();
    assert!(b.read(&missing).unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(a.read(&missing).unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Asked for in vain: not asked for again; off: not asked at all.
    assert!(a.read(&missing).unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    lazy.without(|| assert!(!lazy.enabled()));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn fsync_batches_are_per_store() {
    let tmp = scratch("batch");
    let (a, b) = (tmp.join("a/objects"), tmp.join("b/objects"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let options = LooseOptions {
        fsync: Some(rgit_fs::FsyncMethod::Batch),
        ..LooseOptions::default()
    };
    let hash = HashKind::Sha1;
    let da = ObjectDatabase::open(&a, hash, options.clone());
    let db = ObjectDatabase::open(&b, hash, options);
    let id_a = da.write(ObjectKind::Blob, b"in a\n").unwrap();
    let id_b = db.write(ObjectKind::Blob, b"in b\n").unwrap();
    assert!(da.contains(&id_a) && db.contains(&id_b));
    // The flush of one store uses its own directory, not the other's.
    let scratch_name = format!("bulk-fsync_{}", std::process::id());
    assert!(!a.join(&scratch_name).exists() && !b.join(&scratch_name).exists());
    drop(da);
    drop(db);
    assert!(!a.join(&scratch_name).exists() && !b.join(&scratch_name).exists());
    let _ = std::fs::remove_dir_all(&tmp);
}
