// SPDX-License-Identifier: MIT
//! What the command line hands the object database (`rgit-odb` reads no
//! environment, prints nothing and keeps no process-wide hook):
//!
//! - `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES` from
//!   the environment of the process ([`object_dirs`]), read when needed;
//! - an error sink printing the object copies skipped during lookups as
//!   `error: ...`, as git does ([`print_error`]);
//! - the lazy fetcher of a partial clone ([`crate::promisor::lazy`]),
//!   shared by every database of the process.
//!
//! Every database a command opens goes through [`prepare`] (the `open_*`
//! functions here do that).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use rgit_config::ConfigSet;
use rgit_hash::HashKind;
use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};

/// `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES` of the
/// process.
pub fn object_dirs() -> ObjectDirs {
    let mut dirs = ObjectDirs::from_env(&rgit_config::SystemEnv::default());
    dirs.report = Some(rgit_odb::AlternatesReport::new(alternates_error));
    dirs
}

/// The `objects` directory of the repository with common directory
/// `common_dir`: `$GIT_OBJECT_DIRECTORY` if set and not empty, else
/// `<common_dir>/objects`.
pub fn objects_dir(common_dir: &Path) -> PathBuf {
    object_dirs().objects_dir(common_dir)
}

/// The alternate object directories of `objects_dir`, those of
/// `$GIT_ALTERNATE_OBJECT_DIRECTORIES` first.
pub fn resolve_alternates(objects_dir: &Path) -> Vec<PathBuf> {
    rgit_odb::resolve_alternates(objects_dir, &object_dirs())
}

/// Prints an error about the alternates (`error: <text>`), each text once
/// per process: the object directories are opened more than once.
pub fn alternates_error(text: &str) {
    if !already_told(text) {
        eprintln!("error: {text}");
    }
}

/// The error sink of the command line: every line of
/// [`rgit_odb::Error::skipped_copy_lines`] as `error: <line>` on standard
/// error, like git. An error git dies on in the middle of a read
/// ([`rgit_odb::Error::MultiPackIndex`]) ends the process there with
/// `fatal: <text>` and 128.
pub fn print_error(e: &rgit_odb::Error) {
    if let rgit_odb::Error::MultiPackIndex(text) = e {
        let _ = rgit_fs::stdio::stdout().flush();
        eprintln!("fatal: {text}");
        rgit_fs::exit(128);
    }
    let mut err = crate::argv::stderr();
    for line in e.skipped_copy_lines() {
        let _ = writeln!(err, "error: {line}");
    }
}

/// Whether `text` (an `object directory ...` or `unable to normalize ...`
/// message, with or without
/// `error: `) was printed before: git reads the alternates once per
/// process, so a command that opens the object database again must not
/// say it twice. Remembers other texts as new.
pub fn already_told(text: &str) -> bool {
    static TOLD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let bare = text.strip_prefix("error: ").unwrap_or(text);
    if !(bare.starts_with("object directory ")
        || bare.starts_with(crate::messages::odb_env::NORMALIZE_ALTERNATE_PATH))
    {
        return false;
    }
    match TOLD.lock() {
        Ok(mut told) => {
            if told.iter().any(|t| t == bare) {
                true
            } else {
                told.push(bare.to_owned());
                false
            }
        }
        Err(_) => false,
    }
}

/// Print problems with a multi-pack index as `error: <text>`.
fn print_midx_errors(errors: &[String]) {
    let mut err = crate::argv::stderr();
    for e in errors {
        if already_told(e) {
            continue;
        }
        let _ = writeln!(err, "error: {e}");
    }
}

thread_local! {
    /// The pack stores of the databases opened so far that are still in
    /// use: a database over the same repository takes them, so that every
    /// pack file is mapped once.
    static PACK_STORES: std::cell::RefCell<Vec<std::sync::Weak<rgit_pack::PackSet>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Note the pack sets of `odb` for [`open_with_packs`].
pub fn remember_packs(odb: &ObjectDatabase) {
    remember_sets(odb.pack_sets());
}

/// Note the pack sets `sets` for [`open_with_packs`].
pub fn remember_sets(sets: Vec<std::sync::Arc<rgit_pack::PackSet>>) {
    PACK_STORES.with(|known| {
        let mut known = known.borrow_mut();
        known.retain(|w| w.strong_count() > 0);
        for store in sets {
            if !known.iter().any(|w| {
                w.upgrade()
                    .is_some_and(|k| std::sync::Arc::ptr_eq(&k, &store))
            }) {
                known.push(std::sync::Arc::downgrade(&store));
            }
        }
    });
}

/// The known pack store of `pack_dir`, if any.
pub(crate) fn known_packs(pack_dir: &Path) -> Option<std::sync::Arc<rgit_pack::PackSet>> {
    let want = std::path::absolute(pack_dir).ok()?;
    PACK_STORES.with(|known| {
        known.borrow().iter().find_map(|w| {
            let store = w.upgrade()?;
            (std::path::absolute(store.dir()).ok()? == want).then_some(store)
        })
    })
}

/// Give `odb` the error sink and the lazy fetcher of the command line.
pub fn prepare(odb: &mut ObjectDatabase) {
    odb.set_error_sink(print_error);
    odb.set_lazy_fetch(Some(crate::promisor::lazy().clone()));
}

/// [`ObjectDatabase::open_with_packs`] with the alternates of the
/// environment, [`prepare`]d.
pub fn open_with_packs(
    dir: impl Into<PathBuf>,
    hash: HashKind,
    options: LooseOptions,
) -> ObjectDatabase {
    let mut odb =
        ObjectDatabase::open_with_packs_reusing(dir, hash, options, &object_dirs(), &known_packs);
    prepare(&mut odb);
    remember_packs(&odb);
    odb
}

/// [`ObjectDatabase::open_with_midx`] with the alternates of the
/// environment, [`prepare`]d; problems with a multi-pack index are printed
/// as `error: ...`.
pub fn open_with_midx(
    dir: impl Into<PathBuf>,
    hash: HashKind,
    options: LooseOptions,
) -> Result<ObjectDatabase, rgit_odb::Error> {
    let mut errors = Vec::new();
    let result = ObjectDatabase::open_with_midx(dir, hash, options, &object_dirs(), &mut errors);
    print_midx_errors(&errors);
    let mut odb = result?;
    prepare(&mut odb);
    remember_packs(&odb);
    Ok(odb)
}

/// [`ObjectDatabase::open_for_repo`] with the object directories of the
/// environment, [`prepare`]d; problems with a multi-pack index are printed
/// as `error: ...`, configuration warnings are appended to `warnings`.
pub fn open_for_repo(
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    warnings: &mut Vec<String>,
) -> Result<ObjectDatabase, rgit_odb::Error> {
    let mut errors = Vec::new();
    let result =
        ObjectDatabase::open_for_repo(setup, config, &object_dirs(), warnings, &mut errors);
    print_midx_errors(&errors);
    let mut odb = result?;
    prepare(&mut odb);
    remember_packs(&odb);
    Ok(odb)
}

/// [`rgit_fetch::LocalRepo::open`] with the object directories of the
/// environment and the lazy fetcher of the process; its messages (problems
/// with a multi-pack index, skipped object copies) go to `sink`.
pub fn local_repo(
    setup: &rgit_repo::Setup,
    config: ConfigSet,
    sink: rgit_progress::callback::Sink,
) -> rgit_fetch::Result<rgit_fetch::LocalRepo> {
    let skipped = sink.clone();
    let mut repo = rgit_fetch::LocalRepo::open(setup, config, &object_dirs(), sink)?;
    let shallow =
        rgit_fetch::shallow::file_for(&repo.common_dir, &rgit_config::SystemEnv::default());
    repo.set_shallow_file(shallow);
    // As the sink of `LocalRepo::open`, but an error git dies on ends the
    // process like `print_error`.
    repo.odb.set_error_sink(move |e| {
        if matches!(e, rgit_odb::Error::MultiPackIndex(_)) {
            print_error(e);
        }
        for line in e.skipped_copy_lines() {
            skipped.error(&line);
        }
    });
    repo.odb
        .set_lazy_fetch(Some(crate::promisor::lazy().clone()));
    Ok(repo)
}
