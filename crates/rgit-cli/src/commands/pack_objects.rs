// SPDX-License-Identifier: MIT
//! `git pack-objects` (Documentation/git-pack-objects.adoc): packs from an
//! object list or from `--revs`, to standard output or to
//! `<base-name>-<hash>.{pack,idx,rev}`, with delta search (`--window`,
//! `--depth`, `pack.*`), reuse of existing deltas and objects, and thin
//! packs (`--thin`). See `rgit_pack::write`.
//!
//! Progress: `Enumerating objects`, `Counting objects`, `Compressing
//! objects`, `Writing objects` (`--all-progress`, or `<base-name>`
//! output), the `Total` line.
//!
//! Selection: `--include-tag`, `--reflog`, `--indexed-objects`, and
//! leaving out objects with `--local`, `--incremental`, `--unpacked`,
//! `--honor-pack-keep`, `--keep-pack=<name>`. `--unpack-unreachable`
//! loosens the unreachable objects of the local packs (not those of kept
//! packs, of packs older than its time, or that an alternate has).
//!
//! Shallow histories: the commits in the repository's `shallow` file (or
//! the file of `git --shallow-file`) and those named by `--shallow <id>`
//! lines before the revisions have no parents; `--shallow` builds the
//! thin pack for a reader with a shallow history. `--filter=<spec>`
//! leaves objects out (partial clone), see `rgit_pack::write::ObjectFilter`;
//! `--exclude-promisor-objects[-best-effort]` leaves out the objects of
//! the promisor remote (the input is read as revisions then).
//!
//! `--stdin-packs[=follow]` packs the objects of listed packs (see
//! `housekeeping::stdin_packs`).
//!
//! `--write-bitmap-index` writes the reachability bitmap of a pack of
//! everything reachable (see `crate::bitmaps`).
//!
//! `--path-walk` (`pack.usePathWalk`) groups the objects of a walk of
//! revisions by path and searches deltas within each path first
//! (`Compressing objects by path`), then over the rest; a reachability
//! bitmap used for `--stdout` takes precedence, as in git.
//!
//! The `delta` attribute (`-delta`) keeps the objects of a path out of the
//! delta search (`housekeeping::delta_attr`).

use std::io::{BufRead, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_object::ObjectKind;
use rgit_odb::{ObjectDatabase, PrefixMatch};
use rgit_pack::index_pack::IndexVersion;
use rgit_pack::write::{self as pw, ListedObject, Tip, WriteOptions};
use rgit_refs::files::FilesStore;
use rgit_refs::name::{RefNameFlags, is_valid_refname};
use rgit_refs::{IterItem, IterOptions, MAX_SYMREF_DEPTH, RefStore, Target};

use crate::messages::pack_objects as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    // -1: not given (a terminal shows progress), 0: none, 1: no writing
    // meter with `--stdout`, 2: all meters.
    let progress = Cell::new(-1);
    let all_progress_implied = Cell::new(false);
    let window = Cell::new(i32::MIN);
    let window_memory = Cell::new(u64::MAX);
    let depth = Cell::new(i32::MIN);
    let reuse_delta = Cell::new(true);
    let reuse_object = Cell::new(true);
    let ofs_delta = Cell::new(false);
    let threads = Cell::new(i32::MIN);
    let index_version: RefCell<Option<String>> = RefCell::new(None);
    let max_pack_size = Cell::new(u64::MAX);
    let non_empty = Cell::new(false);
    let revs = Cell::new(false);
    let all = Cell::new(false);
    let stdout = Cell::new(false);
    let sparse = Cell::new(-1);
    let thin = Cell::new(false);
    let shallow = Cell::new(false);
    let filters: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let missing: RefCell<Option<String>> = RefCell::new(None);
    let include_tag = Cell::new(false);
    let reflog = Cell::new(false);
    let indexed_objects = Cell::new(false);
    let incremental = Cell::new(false);
    let unpacked = Cell::new(false);
    let honor_pack_keep = Cell::new(false);
    let keep_pack: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let uri_protocols: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let keep_true_parents = Cell::new(false);
    let local = Cell::new(false);
    let path_walk = Cell::new(-1);
    let delta_islands = Cell::new(false);
    let use_bitmap = Cell::new(-1);
    // 0: no bitmap, 1: `--write-bitmap-index`, 2: `--write-bitmap-index-quiet`.
    let write_bitmap = Cell::new(0);
    let name_hash_version = Cell::new(1);
    let compression = Cell::new(i32::MIN);
    // Options that change what is packed or written, not implemented yet:
    // remember the first one given and refuse to run.
    let unsupported: RefCell<Option<String>> = RefCell::new(None);
    // `--exclude-promisor-objects` and `--exclude-promisor-objects-best-effort`.
    let exclude_promisor = Cell::new(false);
    let best_effort = Cell::new(false);
    // Every option given of those (for the checks against `--cruft`).
    let given: RefCell<Vec<&'static str>> = RefCell::new(Vec::new());
    // `--unpack-unreachable[=<time>]`: `Some(time)`.
    let unpack_unreachable: RefCell<Option<Option<String>>> = RefCell::new(None);
    let pack_loose_unreachable = Cell::new(false);
    let reject = |name: &'static str| {
        let unsupported = &unsupported;
        let given = &given;
        move |_: Option<&str>, unset: bool| -> Result<(), CallbackError> {
            if !unset {
                unsupported.borrow_mut().get_or_insert_with(|| format!("--{name}"));
                given.borrow_mut().push(name);
            }
            Ok(())
        }
    };
    // `--stdin-packs`: `Some(follow)`.
    let stdin_packs: Cell<Option<bool>> = Cell::new(None);
    let bad_stdin_packs: RefCell<Option<String>> = RefCell::new(None);
    let cruft = Cell::new(false);
    let cruft_expiration: RefCell<Option<String>> = RefCell::new(None);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::set_int('q', "quiet", &progress, msg::H_QUIET, 0),
            Opt::set_int(None, "progress", &progress, msg::H_PROGRESS, 1),
            Opt::set_int(None, "all-progress", &progress, msg::H_ALL_PROGRESS, 2),
            Opt::flag(
                None,
                "all-progress-implied",
                &all_progress_implied,
                msg::H_ALL_PROGRESS_IMPLIED,
            ),
            Opt::string(
                None,
                "index-version",
                &index_version,
                "<version>[,<offset>]",
                msg::H_INDEX_VERSION,
            )
            .literal_argh()
            .noneg(),
            Opt::unsigned(None, "max-pack-size", &max_pack_size, msg::H_MAX_PACK_SIZE),
            Opt::flag(None, "local", &local, msg::H_LOCAL),
            Opt::flag(None, "incremental", &incremental, msg::H_INCREMENTAL),
            Opt::integer(None, "window", &window, msg::H_WINDOW),
            Opt::unsigned(None, "window-memory", &window_memory, msg::H_WINDOW_MEMORY),
            Opt::integer(None, "depth", &depth, msg::H_DEPTH),
            Opt::flag(None, "reuse-delta", &reuse_delta, msg::H_REUSE_DELTA),
            Opt::flag(None, "reuse-object", &reuse_object, msg::H_REUSE_OBJECT),
            Opt::flag(None, "delta-base-offset", &ofs_delta, msg::H_DELTA_BASE_OFFSET),
            Opt::integer(None, "threads", &threads, msg::H_THREADS),
            Opt::flag(None, "non-empty", &non_empty, msg::H_NON_EMPTY),
            Opt::flag(None, "revs", &revs, msg::H_REVS),
            Opt::flag(None, "unpacked", &unpacked, msg::H_UNPACKED).noneg(),
            Opt::flag(None, "all", &all, msg::H_ALL).noneg(),
            Opt::flag(None, "reflog", &reflog, msg::H_REFLOG).noneg(),
            Opt::flag(None, "indexed-objects", &indexed_objects, msg::H_INDEXED_OBJECTS).noneg(),
            Opt::callback(
                None,
                "stdin-packs",
                Some("mode"),
                msg::H_STDIN_PACKS,
                |v: Option<&str>, unset: bool| {
                    stdin_packs.set(match (unset, v) {
                        (true, _) => None,
                        (false, None) => Some(false),
                        (false, Some("follow")) => Some(true),
                        (false, Some(other)) => {
                            bad_stdin_packs.borrow_mut().get_or_insert_with(|| other.to_string());
                            Some(false)
                        }
                    });
                    Ok(())
                },
            )
            .optional(None),
            Opt::flag(None, "stdout", &stdout, msg::H_STDOUT),
            Opt::flag(None, "include-tag", &include_tag, msg::H_INCLUDE_TAG),
            Opt::callback(
                None,
                "keep-unreachable",
                None,
                msg::H_KEEP_UNREACHABLE,
                reject("keep-unreachable"),
            )
            .noarg(),
            Opt::callback(
                None,
                "pack-loose-unreachable",
                None,
                msg::H_PACK_LOOSE_UNREACHABLE,
                |_: Option<&str>, unset: bool| -> Result<(), CallbackError> {
                    pack_loose_unreachable.set(!unset);
                    if !unset {
                        given.borrow_mut().push("pack-loose-unreachable");
                        revs.set(true);
                    }
                    Ok(())
                },
            )
            .noarg(),
            Opt::callback(
                None,
                "unpack-unreachable",
                Some("time"),
                msg::H_UNPACK_UNREACHABLE,
                |v: Option<&str>, unset: bool| -> Result<(), CallbackError> {
                    *unpack_unreachable.borrow_mut() = if unset {
                        None
                    } else {
                        given.borrow_mut().push("unpack-unreachable");
                        revs.set(true);
                        Some(v.map(str::to_string))
                    };
                    Ok(())
                },
            )
            .optional(None),
            Opt::flag(None, "cruft", &cruft, msg::H_CRUFT),
            Opt::callback(
                None,
                "cruft-expiration",
                Some("time"),
                msg::H_CRUFT_EXPIRATION,
                |v: Option<&str>, unset: bool| {
                    *cruft_expiration.borrow_mut() = if unset {
                        None
                    } else {
                        Some(v.unwrap_or("now").to_string())
                    };
                    Ok(())
                },
            )
            .optional(None),
            Opt::bool(None, "sparse", &sparse, msg::H_SPARSE),
            Opt::flag(None, "thin", &thin, msg::H_THIN),
            Opt::bool(None, "path-walk", &path_walk, msg::H_PATH_WALK),
            Opt::flag(None, "shallow", &shallow, msg::H_SHALLOW),
            Opt::flag(None, "honor-pack-keep", &honor_pack_keep, msg::H_HONOR_PACK_KEEP),
            Opt::string_list(None, "keep-pack", &keep_pack, "name", msg::H_KEEP_PACK),
            Opt::integer(None, "compression", &compression, msg::H_COMPRESSION),
            // rgit's walk does not apply grafts: the true parents are kept
            // anyway.
            Opt::flag(None, "keep-true-parents", &keep_true_parents, msg::H_KEEP_TRUE_PARENTS),
            Opt::bool(None, "use-bitmap-index", &use_bitmap, msg::H_USE_BITMAP_INDEX),
            Opt::set_int(
                None,
                "write-bitmap-index",
                &write_bitmap,
                msg::H_WRITE_BITMAP_INDEX,
                1,
            ),
            Opt::set_int(
                None,
                "write-bitmap-index-quiet",
                &write_bitmap,
                msg::H_WRITE_BITMAP_INDEX,
                2,
            )
            .hidden(),
            Opt::callback(None, "filter", Some("args"), msg::H_FILTER, |arg, unset| {
                match arg {
                    Some(spec) if !unset => filters.borrow_mut().push(spec.to_owned()),
                    _ => filters.borrow_mut().clear(),
                }
                Ok(())
            }),
            Opt::string(None, "missing", &missing, "action", msg::H_MISSING).noneg(),
            Opt::callback(
                None,
                "exclude-promisor-objects",
                None,
                msg::H_EXCLUDE_PROMISOR_OBJECTS,
                |_, unset| {
                    exclude_promisor.set(!unset);
                    Ok(())
                },
            )
            .noarg(),
            Opt::callback(
                None,
                "exclude-promisor-objects-best-effort",
                None,
                msg::H_EXCLUDE_PROMISOR_OBJECTS_BEST_EFFORT,
                |_, unset| {
                    best_effort.set(!unset);
                    Ok(())
                },
            )
            .noarg(),
            Opt::flag(None, "delta-islands", &delta_islands, msg::H_DELTA_ISLANDS),
            Opt::string_list(
                None,
                "uri-protocol",
                &uri_protocols,
                "protocol",
                msg::H_URI_PROTOCOL,
            ),
            Opt::integer(
                None,
                "name-hash-version",
                &name_hash_version,
                msg::H_NAME_HASH_VERSION,
            ),
        ],
    );
    let args = parser.parse(argv)?.args;
    // A thin pack needs the edge of the walk: `--thin` reads revisions.
    if all.get() || thin.get() || reflog.get() || indexed_objects.get() {
        revs.set(true);
    }
    if stdout.get() != args.is_empty() || args.len() > 1 {
        return Err(parser.usage_error().into());
    }
    // Negative versions mean version 1.
    let name_hash_version = match name_hash_version.get() {
        v if v < 0 => 1,
        v @ (1 | 2) => v,
        v => return Err(Die::Fatal(msg::invalid_name_hash_version(v))),
    };
    if let Some(v) = bad_stdin_packs.borrow().as_deref() {
        return Err(Die::Fatal(msg::invalid_stdin_packs(v)));
    }
    if stdin_packs.get().is_some() {
        let given = given.borrow();
        let walks = ["keep-unreachable", "pack-loose-unreachable", "unpack-unreachable"];
        if revs.get() || given.iter().any(|g| walks.contains(g)) {
            return Err(Die::Fatal(msg::STDIN_PACKS_REVS.into()));
        }
        if !filters.borrow().is_empty() {
            return Err(Die::Fatal(msg::STDIN_PACKS_FILTER.into()));
        }
    }
    if cruft.get() {
        let given = given.borrow();
        if stdin_packs.get().is_some() {
            return Err(Die::Fatal(msg::CRUFT_STDIN_PACKS.into()));
        }
        let walks = ["keep-unreachable", "pack-loose-unreachable", "unpack-unreachable"];
        if revs.get() || given.iter().any(|g| walks.contains(g)) {
            return Err(Die::Fatal(msg::CRUFT_REVS.into()));
        }
    }
    // `--exclude-promisor-objects` walks the revisions read (as observed:
    // the input is read as with `--revs`), leaving out the promisor
    // objects (`--stdin-packs` leaves out promisor packs instead).
    if exclude_promisor.get() && best_effort.get() {
        return Err(Die::Fatal(msg::PROMISOR_BEST_EFFORT.into()));
    }
    let omit_promisor = (exclude_promisor.get() || best_effort.get()) && stdin_packs.get().is_none();
    if let Some(opt) = unsupported.borrow().as_deref() {
        return Err(Die::Fatal(msg::not_supported(opt)));
    }
    if thin.get() && !stdout.get() {
        return Err(Die::Fatal(msg::THIN_NOT_INDEXABLE.into()));
    }
    // Several `--filter` options combine.
    let filter = {
        let specs = filters.borrow();
        let mut parsed = Vec::new();
        for spec in specs.iter() {
            parsed.push(pw::ObjectFilter::parse(spec).map_err(|e| Die::Fatal(e.to_string()))?);
        }
        match parsed.len() {
            0 => None,
            1 => parsed.pop(),
            _ => Some(pw::ObjectFilter::Combine(parsed)),
        }
    };
    let idx_version = match index_version.borrow().as_deref() {
        Some(v) => Some(parse_index_version(v)?),
        None => None,
    };

    let setup = repo::setup(ctx, Mode::Required)?;
    let hash = setup.format.object_format;
    let config = repo::config(ctx, &setup);
    let mut opts = config_options(&config)?;
    if compression.get() != i32::MIN {
        opts.compression = check_level(compression.get() as i64)?;
    }
    if window.get() != i32::MIN {
        opts.window = window.get().max(0) as usize;
    }
    if window_memory.get() != u64::MAX {
        opts.window_memory = window_memory.get();
    }
    if threads.get() != i32::MIN {
        opts.threads = threads.get().max(0) as usize;
    }
    if depth.get() != i32::MIN {
        opts.max_depth = depth.get().max(0) as u32;
    }
    if opts.max_depth > pw::MAX_DEPTH {
        eprintln!(
            "warning: {}",
            msg::depth_too_large(opts.max_depth, pw::MAX_DEPTH)
        );
        opts.max_depth = pw::MAX_DEPTH;
    }
    opts.ofs_delta = ofs_delta.get();
    // `--no-quiet` (as maintenance passes it) shows progress.
    if argv
        .iter()
        .take_while(|a| a.as_str() != "--")
        .filter(|a| matches!(a.as_str(), "-q" | "--quiet" | "--no-quiet" | "--progress"))
        .last()
        .is_some_and(|a| a == "--no-quiet")
    {
        progress.set(1);
    }
    let mut level = match progress.get() {
        -1 => i32::from(std::io::stderr().is_terminal()),
        v => v,
    };
    if all_progress_implied.get() && level > 0 {
        level = 2;
    }
    let show_progress = level > 0;
    opts.progress = pw::WriteProgress {
        meters: crate::callbacks::meters(true),
        compress: show_progress,
        write: level > 1 || (show_progress && !stdout.get()),
        throughput: level > 1 && stdout.get(),
    };
    opts.reuse_object = reuse_object.get();
    opts.reuse_delta = reuse_delta.get() && reuse_object.get();
    opts.release_memory = Some(release_memory);

    let odb = repo::odb_with_config(&setup, &config)?;
    let cache_limit = odb.delta_base_cache_limit();
    let missing_action = match missing.borrow().as_deref() {
        // `--exclude-promisor-objects-best-effort` implies `allow-any`.
        None if best_effort.get() => Missing::AllowAny,
        None | Some("error") => Missing::Error,
        Some("allow-any") => Missing::AllowAny,
        Some("allow-promisor") => Missing::AllowPromisor,
        Some(other) => return Err(Die::Fatal(msg::invalid_missing(other))),
    };
    // Allowing missing objects means not fetching them; so does leaving
    // out the promisor objects.
    if missing_action != Missing::Error || omit_promisor {
        crate::promisor::lazy().set_enabled(false);
    }
    let allow_missing = |id: &ObjectId| match missing_action {
        Missing::Error => false,
        Missing::AllowAny => true,
        Missing::AllowPromisor => odb.is_promisor_object(id),
    };
    let repo = Repo {
        ctx,
        source: &odb,
        refs: Refs::new(&setup),
        hash,
    };

    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut cruft_mtimes: Option<std::collections::HashMap<ObjectId, u32>> = None;
    // The objects come from a walk of revisions (where `--path-walk`
    // applies).
    let mut from_revs = false;
    let mut included_packs: Vec<std::sync::Arc<rgit_pack::Pack>> = Vec::new();
    // The `delta` attribute matters when deltas are searched; git applies
    // it to the objects of a walk of revisions only, not to an object list.
    let search_wanted = opts.window > 0 && opts.max_depth > 0;
    // The excluded tips of the walk (what the reader has).
    let mut haves: Vec<ObjectId> = Vec::new();
    let mut wants: Vec<ObjectId> = Vec::new();
    let mut has_shallow = false;
    let (listed, mut bases): (Vec<ListedObject>, Vec<ListedObject>) = if cruft.get() {
        let packs = crate::housekeeping::store::local_packs(&odb, &[]);
        let discarded = crate::housekeeping::cruft::read_pack_list(&mut input, &packs)?;
        let date_ctx = rgit_date::DateContext::from_env();
        // Like git, an expiration that does not parse expires nothing.
        let expire = cruft_expiration
            .borrow()
            .as_deref()
            .and_then(|v| rgit_date::parse_expiry_date(v, &date_ctx).ok())
            .filter(|&t| t != 0)
            // "now" is the present: objects dated in the future stay.
            .map(|t| t.min(date_ctx.now.max(0) as u64));
        let recent = if expire.is_some() {
            crate::housekeeping::recent_objects_hook(&config, &odb).map_err(|e| match e {
                Die::Fatal(_) => Die::Fatal(crate::messages::housekeeping::HOOK_FAILED.into()),
                other => other,
            })?
        } else {
            Vec::new()
        };
        let selection = crate::housekeeping::cruft::select(
            &odb,
            &packs,
            &discarded,
            expire,
            &recent,
            local.get(),
        )?;
        cruft_mtimes = Some(selection.mtimes);
        (selection.objects, Vec::new())
    } else if let Some(follow) = stdin_packs.get() {
        let (objects, included) = crate::housekeeping::stdin_packs::select(
            &odb,
            &mut input,
            follow,
            unpacked.get(),
            exclude_promisor.get(),
        )?;
        included_packs = included;
        (objects, Vec::new())
    } else if revs.get() || omit_promisor {
        from_revs = true;
        let mut tips = Vec::new();
        if all.get() {
            for id in repo.refs.all() {
                tips.push(Tip { id, exclude: false });
            }
        }
        let mut extra = Vec::new();
        if reflog.get() {
            extra.extend(crate::housekeeping::reach::all_reflog_objects(&crate::housekeeping::sources(&setup)));
        }
        let mut index_names = std::collections::HashMap::new();
        if indexed_objects.get() {
            let (ids, names) =
                crate::housekeeping::reach::all_index_objects_named(&crate::housekeeping::sources(&setup));
            extra.extend(ids);
            index_names = names;
        }
        for id in extra {
            if odb.contains(&id) {
                tips.push(Tip { id, exclude: false });
            }
        }
        let mut shallow_commits: std::collections::HashSet<ObjectId> =
            shallow_file_commits(ctx, &setup).into_iter().collect();
        // Tips from `--all`, `--reflog` and `--indexed-objects`, as opposed
        // to the revisions read next.
        let from_sets: Vec<ObjectId> = tips.iter().map(|t| t.id).collect();
        let mut tip_names = index_names;
        read_revs(
            &mut input,
            &repo,
            &mut tips,
            &mut shallow_commits,
            &mut tip_names,
        )?;
        let sparse = match sparse.get() {
            -1 => config.bool("pack.usesparse").ok().flatten().unwrap_or(true),
            v => v > 0,
        };
        has_shallow = !shallow_commits.is_empty();
        let source = pw::ShallowSource {
            inner: repo.source,
            shallow: shallow_commits,
        };
        // For a reader with a shallow history the edge also holds the
        // trees of the excluded tips (see `--shallow`).
        let aggressive = shallow.get() && thin.get();
        let source = MissingOk {
            inner: &source,
            allow: &allow_missing,
        };
        // Blobs in promisor packs are packed all the same (as observed).
        let in_promisor_packs: std::collections::HashSet<ObjectId> = if best_effort.get() {
            odb.promisor_pack_objects()
                .into_iter()
                .filter(|id| !matches!(odb.header(id), Ok(Some(h)) if h.kind == ObjectKind::Blob))
                .collect()
        } else {
            Default::default()
        };
        // The patterns of `sparse:oid=<blob-ish>` filters.
        let patterns = match &filter {
            Some(f) => sparse_patterns(ctx, f)?,
            None => Vec::new(),
        };
        let pattern_refs: Vec<&dyn pw::SparsePatterns> =
            patterns.iter().map(|p| p as &dyn pw::SparsePatterns).collect();
        let walk = pw::EnumerateOptions {
            sparse: sparse && !aggressive,
            aggressive,
            filter: filter.as_ref(),
            unnamed_tips: &from_sets,
            sparse_patterns: &pattern_refs,
            tip_names: Some(&tip_names),
            leave_out: match (omit_promisor, best_effort.get()) {
                (false, _) => pw::LeaveOut::Nothing,
                (true, false) => pw::LeaveOut::Objects(odb.promisor_objects()),
                (true, true) => pw::LeaveOut::BestEffort(&in_promisor_packs),
            },
            release: Some(release_memory),
        };
        haves = tips.iter().filter(|t| t.exclude).map(|t| t.id).collect();
        // The walk reads many trees; a part of the usual cache serves it as
        // well (set back to the whole when the walk is over).
        odb.set_delta_base_cache_limit(cache_limit.min(WALK_CACHE));
        wants = tips.iter().filter(|t| !t.exclude).map(|t| t.id).collect();
        let (mut listed, bases) = pw::enumerate_with(&source, hash, &tips, &walk)
            .map_err(|e| Die::Fatal(e.to_string()))?;
        // `--missing=allow-*`: the missing objects allowed are left out.
        if missing_action != Missing::Error {
            listed.retain(|o| odb.contains(&o.id) || !allow_missing(&o.id));
        }
        (listed, if thin.get() { bases } else { Vec::new() })
    } else {
        let (list, edges) = read_object_list(&mut input, hash)?;
        let ids: Vec<ObjectId> = list.iter().map(|(id, _, _)| *id).collect();
        let packs = repo
            .source
            .packs()
            .map(|p| p.set().packs())
            .unwrap_or_default();
        let source = pw::PacksFirst {
            packs: &packs,
            inner: repo.source,
        };
        let mut listed =
            pw::describe(&source, hash, &ids).map_err(|e| Die::Fatal(e.to_string()))?;
        for (o, (_, name_hash, _)) in listed.iter_mut().zip(&list) {
            o.name_hash = *name_hash;
        }
        // Like git, edge objects serve as bases of a pack written to
        // standard output, which may make it thin.
        let bases = if stdout.get() {
            edge_objects(&repo, &edges)
        } else {
            Vec::new()
        };
        (listed, bases)
    };
    let mut listed = listed;
    if pack_loose_unreachable.get() {
        // `--pack-loose-unreachable`: the loose objects not listed go in too.
        let objects = crate::odb_env::objects_dir(&setup.cwd.join(&setup.common_dir));
        let have: std::collections::HashSet<ObjectId> = listed.iter().map(|o| o.id).collect();
        let mut extra: Vec<ObjectId> =
            crate::housekeeping::store::loose_objects(&objects, hash)
                .into_iter()
                .map(|(id, _, _)| id)
                .filter(|id| !have.contains(id))
                .collect();
        extra.sort();
        listed.extend(
            pw::describe(&repo.source, hash, &extra).map_err(|e| Die::Fatal(e.to_string()))?,
        );
    }
    let skip = Skip {
        local: local.get(),
        // With `--stdin-packs`, `--unpacked` adds the loose objects.
        packed: incremental.get() || (unpacked.get() && stdin_packs.get().is_none()),
        kept: honor_pack_keep.get(),
        keep_packs: keep_pack.borrow().clone(),
    };
    // Bitmaps are written only for packs of everything reachable.
    let mut bitmap = if stdout.get() || !all.get() {
        0
    } else {
        write_bitmap.get()
    };
    if bitmap > 0 && name_hash_version != 1 {
        eprintln!("warning: {}", msg::BITMAP_NEEDS_NAME_HASH_V1);
        bitmap = 0;
    }
    // `--unpack-unreachable`: what is reachable, also when left out.
    let unpack = unpack_unreachable.take().filter(|_| !stdout.get());
    let reachable: std::collections::HashSet<ObjectId> = if unpack.is_some() {
        listed.iter().map(|o| o.id).collect()
    } else {
        Default::default()
    };
    // A cruft pack's contents are decided by its pack list alone.
    if skip.any() && !cruft.get() {
        let before = listed.len();
        skip.apply(&odb, &setup, &mut listed);
        if listed.len() != before && bitmap > 0 {
            if bitmap == 1 {
                eprintln!("warning: {}", msg::BITMAP_DISABLED_NOT_PACKED);
            }
            bitmap = 0;
        }
    }
    let walk_commits: Vec<ObjectId> = if bitmap > 0 {
        listed
            .iter()
            .filter(|o| o.kind == ObjectKind::Commit)
            .map(|o| o.id)
            .collect()
    } else {
        Vec::new()
    };
    if include_tag.get() {
        add_tags(&repo, &mut listed);
    }
    if search_wanted && from_revs && !cruft.get() {
        crate::housekeeping::delta_attr::mark(ctx, &setup, &odb, hash, &mut listed)?;
    }
    // Objects a reachability bitmap lets git send verbatim from the
    // bitmapped pack ("pack-reused"); only counted, the pack is written
    // the same way.
    let use_bitmaps = match use_bitmap.get() {
        -1 => {
            stdout.get()
                && config
                    .bool("pack.usebitmaps")
                    .ok()
                    .flatten()
                    .unwrap_or(true)
        }
        v => v > 0,
    };
    // With a bitmap the objects of the walk are exactly those reachable
    // from the wanted tips and not from the excluded ones (a plain walk
    // also lists objects of older excluded commits that new commits
    // happen to contain), in the order of the bitmap.
    let mut bitmap_order: Option<Vec<ObjectId>> = None;
    if use_bitmaps
        && stdout.get()
        && revs.get()
        && !skip.any()
        && !has_shallow
        && filter.is_none()
    {
        if let Some(found) = crate::history::bitmap::walk(ctx, &setup, &wants, &haves) {
            let have: std::collections::HashSet<ObjectId> = found.iter().copied().collect();
            listed.retain(|o| have.contains(&o.id));
            bitmap_order = Some(found);
        }
    }
    let reuse_mode = crate::bitmaps::PackReuse::from_config(&config);
    let reused = if use_bitmaps && stdout.get() && revs.get() && !skip.any() && !has_shallow {
        crate::bitmaps::reusable(&odb, &listed, reuse_mode)
    } else {
        crate::bitmaps::Reused::default()
    };
    let pack_reused = reused.ids.len();
    // Like git, a reachability bitmap is preferred to the path walk.
    let bitmap_walk = use_bitmaps
        && stdout.get()
        && revs.get()
        && !skip.any()
        && odb
            .packs()
            .is_some_and(|p| crate::bitmaps::open(p.set()).is_some());
    if bitmap_walk {
        rgit_trace::trace2::data_int("bitmap", "bitmap/hits", 1, true);
        if thin.get() {
            bitmap_thin_bases(&odb, &haves, &listed, &mut bases);
        }
    }
    let path_walk = match path_walk.get() {
        -1 => use_path_walk(&config),
        v => v > 0,
    };
    if path_walk && from_revs && !bitmap_walk {
        opts.path_groups = Some(path_groups(repo.source, hash, &listed, &bases)?);
    }
    if delta_islands.get() && from_revs {
        opts.islands = delta_island_sets(&setup, &config, repo.source, hash)?;
    }
    if show_progress {
        show_enumerated_reused(&listed, &bases, pack_reused);
    }
    let mut ordered = match &bitmap_order {
        Some(order) => {
            let mut by_id: std::collections::HashMap<ObjectId, ListedObject> =
                listed.iter().map(|o| (o.id, *o)).collect();
            let mut out: Vec<ListedObject> = order.iter().filter_map(|id| by_id.remove(id)).collect();
            // Whatever the bitmap walk did not name keeps its place at the end.
            out.extend(listed.iter().filter(|o| by_id.contains_key(&o.id)).copied());
            out
        }
        None => {
            let tag_map = pw::tag_targets(repo.source, &listed);
            pw::pack_order_tagged(&listed, &tag_map, &tagged_objects(&repo))
        }
    };
    // The ordered copy is all the writing needs.
    drop(listed);
    // What the walk read of the trees is not needed again.
    odb.set_delta_base_cache_limit(cache_limit);
    // Pack reuse: the objects sent verbatim come first, in the order of
    // the bitmapped pack, followed by the others in their usual order.
    if !reused.order.is_empty() {
        let mut by_id: std::collections::HashMap<ObjectId, ListedObject> = ordered
            .iter()
            .filter(|o| reused.ids.contains(&o.id))
            .map(|o| (o.id, *o))
            .collect();
        let mut front: Vec<ListedObject> = Vec::with_capacity(by_id.len());
        let mut uids: Vec<u64> = Vec::with_capacity(by_id.len());
        for (id, uid) in &reused.order {
            if let Some(o) = by_id.remove(id) {
                front.push(o);
                uids.push(*uid);
            }
        }
        front.extend(ordered.iter().filter(|o| !reused.ids.contains(&o.id)).copied());
        ordered = front;
        opts.verbatim = Some(std::sync::Arc::new(pw::Verbatim { packs: uids }));
    }
    // `--uri-protocol`: blobs of `uploadpack.blobPackfileUri` with a URI
    // of these protocols are left out; the client fetches their packs.
    let uri_lines = if stdout.get() && !uri_protocols.borrow().is_empty() {
        blob_packfile_uris(&config, hash, &uri_protocols.borrow(), &mut ordered)?
    } else {
        Vec::new()
    };
    let unpack_expiry = match unpack.as_ref() {
        Some(Some(v)) => {
            let date_ctx = rgit_date::DateContext::from_env();
            Some(Some(rgit_date::parse_expiry_date(v, &date_ctx).map_err(|_| {
                Die::Fatal(crate::messages::housekeeping::malformed_expiration(v))
            })?))
        }
        Some(None) => Some(None),
        None => None,
    };
    if ordered.is_empty() && non_empty.get() {
        if let Some(expiry) = unpack_expiry {
            loosen_unreachable(&odb, &setup, &skip, &reachable, expiry)?;
        }
        return Ok(0);
    }

    let packs = odb.packs().map(|p| p.set().packs()).unwrap_or_default();
    if stdin_packs.get().is_some() {
        // An object is taken from the first of the named packs that has it.
        opts.source_packs = Some(included_packs.iter().map(|p| p.path().to_path_buf()).collect());
    }
    let write_region = rgit_trace::trace2::region("pack-objects", "write-pack-file", true);
    let summaries = if stdout.get() {
        let mut out = BufWriter::with_capacity(1 << 16, rgit_fs::stdio::stdout().lock());
        for line in &uri_lines {
            writeln!(out, "{line}").map_err(|e| Die::Fatal(e.to_string()))?;
        }
        let (summary, mut out) =
            pw::write_thin_pack(out, hash, &ordered, &bases, &repo.source, &packs, &opts)
                .map_err(|e| Die::Fatal(e.to_string()))?;
        out.flush().map_err(|e| Die::Fatal(e.to_string()))?;
        vec![summary]
    } else {
        // At least 1 MiB, as git-pack-objects(1) says.
        let limit = match max_pack_size.get() {
            u64::MAX => config
                .int64("pack.packsizelimit")
                .map_err(|e| Die::Fatal(e.to_string()))?
                .filter(|&v| v > 0)
                .map(|v| v as u64),
            0 => None,
            v => Some(v),
        }
        .map(|v| v.max(1 << 20));
        let files = PackFiles {
            base: crate::argv::path(&args[0]).into_owned(),
            hash,
            index_version: match idx_version {
                Some(v) => v,
                None => config_index_version(&config)?,
            },
            rev: config
                .bool("pack.writereverseindex")
                .ok()
                .flatten()
                .unwrap_or(true),
            max_pack_size: limit,
            mtimes: cruft_mtimes.as_ref(),
        };
        let summaries = files.write(&ordered, repo.source, &packs, &opts)?;
        if bitmap > 0 && summaries.len() == 1 {
            crate::bitmaps::write_for_pack(
                &setup,
                &config,
                &odb,
                &files.final_name(&summaries[0].checksum, "idx"),
                &walk_commits,
                None,
                show_progress,
            )?;
        }
        for s in &summaries {
            println!("{}", s.checksum);
        }
        summaries
    };
    rgit_trace::trace2::data(
        "pack-objects",
        "write_pack_file/wrote",
        &summaries.iter().map(|s| s.entries.len()).sum::<usize>().to_string(),
        true,
    );
    rgit_trace::trace2::data(
        "pack-objects",
        "write_pack_file/wrote_bytes",
        &summaries.iter().map(|s| s.pack_len).sum::<u64>().to_string(),
        true,
    );
    drop(write_region);
    if let Some(expiry) = unpack_expiry {
        loosen_unreachable(&odb, &setup, &skip, &reachable, expiry)?;
    }
    // Objects sent verbatim are not counted as written by the pack
    // writer (git copies them before its own entries).
    let objects: usize = summaries.iter().map(|s| s.entries.len()).sum();
    let verbatim_deltas = summaries
        .iter()
        .flat_map(|s| &s.entries)
        .filter(|e| e.delta && reused.ids.contains(&e.id))
        .count() as u32;
    let sum = |f: fn(&pw::PackSummary) -> u32| summaries.iter().map(f).sum::<u32>();
    let deltas = sum(|s| s.deltas).saturating_sub(verbatim_deltas);
    let reused_objects = sum(|s| s.reused).saturating_sub(pack_reused as u32);
    let reused_deltas = sum(|s| s.reused_deltas).saturating_sub(verbatim_deltas);
    if show_progress {
        eprintln!(
            "{}",
            msg::total_reused(
                objects,
                deltas,
                reused_objects,
                reused_deltas,
                pack_reused,
                reused.packs,
            )
        );
    }
    for (key, value) in [
        ("written", objects),
        ("written/delta", deltas as usize),
        ("reused", reused_objects as usize),
        ("reused/delta", reused_deltas as usize),
        ("pack-reused", pack_reused),
        ("packs-reused", reused.packs),
    ] {
        rgit_trace::trace2::data("pack-objects", key, &value.to_string(), true);
    }
    Ok(0)
}

/// `--unpack-unreachable[=<time>]`: the objects of the local packs that
/// are not reachable become loose, with the time of their pack, unless the
/// pack is older than `expiry`, the pack is kept (`--honor-pack-keep`,
/// `--keep-pack`) or an alternate object directory has the object.
fn loosen_unreachable(
    odb: &ObjectDatabase,
    setup: &rgit_repo::Setup,
    skip: &Skip,
    reachable: &std::collections::HashSet<ObjectId>,
    expiry: Option<u64>,
) -> Result<(), Die> {
    let objects = crate::odb_env::objects_dir(&setup.cwd.join(&setup.common_dir));
    let pack_dir = objects.join("pack");
    let alternates = crate::odb_env::resolve_alternates(&objects);
    let alt_packs: Vec<std::sync::Arc<rgit_pack::Pack>> = alternates
        .iter()
        .flat_map(|alt| rgit_pack::PackSet::open(alt.join("pack"), odb.hash_kind()).packs())
        .collect();
    let in_alternate = |id: &ObjectId| {
        let hex = id.to_hex();
        alt_packs.iter().any(|p| p.contains(id))
            || alternates
                .iter()
                .any(|alt| alt.join(&hex[..2]).join(&hex[2..]).is_file())
    };
    let local = rgit_pack::PackSet::open(&pack_dir, odb.hash_kind()).packs();
    for p in &local {
        let name = p
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if (skip.kept && p.path().with_extension("keep").exists())
            || skip.keep_packs.contains(&name)
        {
            continue;
        }
        let mtime = std::fs::metadata(p.path())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        if expiry.is_some_and(|e| mtime < e) {
            continue;
        }
        for id in p.index().ids() {
            if !reachable.contains(&id) && !in_alternate(&id) {
                crate::housekeeping::store::loosen(odb, &id, mtime)?;
            }
        }
    }
    Ok(())
}

/// The `Enumerating objects` and `Counting objects` meters (also used by
/// push). Like git, both count the objects to pack plus the delta bases
/// the other side has under the path of a tree or blob that is packed.
pub(crate) fn show_enumerated(listed: &[ListedObject], bases: &[ListedObject]) {
    show_enumerated_reused(listed, bases, 0);
}

/// [`show_enumerated`]; `reused` objects sent verbatim from a bitmapped
/// pack are not counted.
fn show_enumerated_reused(listed: &[ListedObject], bases: &[ListedObject], reused: usize) {
    rgit_porcelain::push::send::show_enumerated(listed, bases, reused, &crate::callbacks::meters(true));
}

/// `pack.usePathWalk`: group objects by path for the delta search (also
/// used by push and repack).
pub(crate) fn use_path_walk(config: &ConfigSet) -> bool {
    config.bool("pack.usepathwalk").ok().flatten().unwrap_or(false)
}

/// The objects grouped by path for `--path-walk`
/// ([`pw::path_groups`]), traced like git's path walk: region
/// `pack-objects/path-walk` holding `path-walk/commit-walk` (data
/// `commits`) and `path-walk/path-walk` (data `paths`).
pub(crate) fn path_groups<S: pw::ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    listed: &[ListedObject],
    bases: &[ListedObject],
) -> Result<std::sync::Arc<pw::PathGroups>, Die> {
    use rgit_trace::trace2;
    let _region = trace2::region("pack-objects", "path-walk", true);
    // The commits were walked by the enumeration already; the region is
    // reported all the same.
    {
        let _commits = trace2::region("path-walk", "commit-walk", true);
        let n = listed.iter().filter(|o| o.kind == ObjectKind::Commit).count();
        trace2::data_int("path-walk", "commits", n as i64, true);
    }
    let _walk = trace2::region("path-walk", "path-walk", true);
    let groups =
        pw::path_groups(source, hash, listed, bases).map_err(|e| Die::Fatal(e.to_string()))?;
    trace2::data_int("path-walk", "paths", groups.paths as i64, true);
    Ok(std::sync::Arc::new(groups))
}

/// With a reachability bitmap the reader's objects are known beyond the
/// edge of the walk: a stored delta against any object reachable from a
/// bitmapped excluded commit can be sent as it is in a thin pack. Those
/// bases join `bases`.
fn bitmap_thin_bases(
    odb: &ObjectDatabase,
    haves: &[ObjectId],
    listed: &[ListedObject],
    bases: &mut Vec<ListedObject>,
) {
    let Some(store) = odb.packs() else { return };
    let Some(index) = crate::bitmaps::open(store.set()) else {
        return;
    };
    let mut have = rgit_pack::bitmap::Bitmap::new();
    for id in haves {
        if let Ok(Some(b)) = index.commit_bitmap(id) {
            have.or(&b);
        }
    }
    if have.is_empty() {
        return;
    }
    let wanted: std::collections::HashSet<ObjectId> = listed.iter().map(|o| o.id).collect();
    let mut known: std::collections::HashSet<ObjectId> = bases.iter().map(|o| o.id).collect();
    for o in listed {
        let Some((pack, offset)) = index.position(&o.id).and_then(|bit| index.location(bit))
        else {
            continue;
        };
        let Ok(Some(base)) = pack.delta_base(offset) else {
            continue;
        };
        if wanted.contains(&base) || known.contains(&base) {
            continue;
        }
        if index.position(&base).is_some_and(|bit| have.get(bit)) {
            known.insert(base);
            bases.push(ListedObject::new(base, o.kind));
        }
    }
}

/// The `<pack-hash> <uri>` lines for `--uri-protocol`: each value of
/// `uploadpack.blobPackfileUri` is `<object> <pack-hash> <uri>`; a blob
/// of `ordered` with such a value whose URI has one of `protocols` is
/// taken out of `ordered`.
fn blob_packfile_uris(
    config: &ConfigSet,
    hash: HashKind,
    protocols: &[String],
    ordered: &mut Vec<ListedObject>,
) -> Result<Vec<String>, Die> {
    let mut by_blob: std::collections::HashMap<ObjectId, String> =
        std::collections::HashMap::new();
    for entry in config.get_all("uploadpack.blobpackfileuri") {
        let value = entry.string().map(|v| v.to_string()).unwrap_or_default();
        let mut parts = value.splitn(3, ' ');
        let (Some(oid), Some(pack), Some(uri)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(Die::Fatal(msg::bad_blob_packfile_uri(&value)));
        };
        let id = ObjectId::from_hex(hash, oid.as_bytes())
            .map_err(|_| Die::Fatal(msg::bad_blob_packfile_uri(&value)))?;
        if pack.len() != hash.hex_len() {
            return Err(Die::Fatal(msg::bad_blob_packfile_uri(&value)));
        }
        let scheme = uri.split_once(':').map_or("", |(s, _)| s);
        if protocols.iter().any(|p| p == scheme) {
            by_blob.insert(id, format!("{pack} {uri}"));
        }
    }
    let mut lines = Vec::new();
    ordered.retain(|o| match by_blob.get(&o.id) {
        Some(line) if o.kind == ObjectKind::Blob => {
            lines.push(line.clone());
            false
        }
        _ => true,
    });
    Ok(lines)
}

/// `--delta-islands`: the islands of `pack.island` over the references
/// of the repository (also used by repack). Each value is a regular
/// expression anchored at the start of the reference name; the island is
/// named by its capture groups joined with `-`, and of several matching
/// expressions the last one counts. `pack.islandCore` names the island
/// written first. `None` when no reference is in an island.
pub(crate) fn delta_island_sets<S: pw::ObjectSource + ?Sized>(
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    source: &S,
    hash: HashKind,
) -> Result<Option<std::sync::Arc<pw::Islands>>, Die> {
    let mut patterns = Vec::new();
    for entry in config.get_all("pack.island") {
        let Ok(value) = entry.string() else { continue };
        let value = value.to_string();
        let re = regex::bytes::Regex::new(&format!("^(?:{value})"))
            .map_err(|_| Die::Fatal(msg::island_regex(&value)))?;
        patterns.push(re);
    }
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut tips: Vec<(ObjectId, usize)> = Vec::new();
    let store = crate::refs_support::ref_store(setup, config);
    if let Ok(items) = store.iter(&IterOptions::default()) {
        for item in items {
            let IterItem::Ref(r) = item else { continue };
            let Some(oid) = r.oid else { continue };
            let Some(caps) = patterns
                .iter()
                .rev()
                .find_map(|re| re.captures(r.name.as_bytes()))
            else {
                continue;
            };
            let name = caps
                .iter()
                .skip(1)
                .flatten()
                .map(|m| m.as_bytes())
                .collect::<Vec<_>>()
                .join(&b'-');
            let island = match names.iter().position(|n| *n == name) {
                Some(i) => i,
                None => {
                    names.push(name);
                    names.len() - 1
                }
            };
            tips.push((oid, island));
        }
    }
    if tips.is_empty() {
        return Ok(None);
    }
    let core = config
        .string("pack.islandcore")
        .ok()
        .flatten()
        .and_then(|c| names.iter().position(|n| n.as_slice() == c.as_ref() as &[u8]));
    Ok(Some(std::sync::Arc::new(pw::Islands::compute(
        source,
        hash,
        &tips,
        names.len(),
        core,
    ))))
}

/// The pack settings from configuration: `pack.window`, `pack.depth`,
/// `pack.windowMemory`, `pack.threads`, `pack.compression` (else
/// `core.compression`) and `core.bigFileThreshold`. Also used by `push`.
pub(crate) fn config_options(config: &ConfigSet) -> Result<WriteOptions, Die> {
    rgit_porcelain::push::pack_options(config).map_err(Die::Fatal)
}

/// `--index-version=<version>[,<offset>]`.
fn parse_index_version(v: &str) -> Result<IndexVersion, Die> {
    let bad = || Die::Fatal(msg::bad_index_version(v));
    let (ver, off) = match v.split_once(',') {
        Some((a, b)) => (a, Some(b)),
        None => (v, None),
    };
    let version: u32 = ver.parse().map_err(|_| bad())?;
    if version > 2 {
        return Err(Die::Fatal(msg::unsupported_index_version(version as i64)));
    }
    let mut out = IndexVersion {
        version,
        ..IndexVersion::default()
    };
    if let Some(off) = off {
        let parsed = match off.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16),
            None => off.parse::<u64>(),
        };
        out.large_offset_limit = parsed.map_err(|_| bad())?;
    }
    Ok(out)
}

/// `pack.indexVersion` (default 2).
fn config_index_version(config: &ConfigSet) -> Result<IndexVersion, Die> {
    let mut v = IndexVersion::default();
    if let Ok(Some(n)) = config.int("pack.indexversion") {
        if !(1..=2).contains(&n) {
            return Err(Die::Fatal(msg::bad_config_index_version(n)));
        }
        v.version = n as u32;
    }
    Ok(v)
}

/// Where and how `<base-name>` output is written.
struct PackFiles<'a> {
    base: PathBuf,
    hash: HashKind,
    index_version: IndexVersion,
    /// Also write a `.rev` file (`pack.writeReverseIndex`).
    rev: bool,
    /// Split into packs of at most this size (`--max-pack-size`,
    /// `pack.packSizeLimit`).
    max_pack_size: Option<u64>,
    /// For a cruft pack: the time of each object, written as `.mtimes`.
    mtimes: Option<&'a std::collections::HashMap<ObjectId, u32>>,
}

impl PackFiles<'_> {
    fn dir(&self) -> PathBuf {
        match self.base.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    }

    fn final_name(&self, checksum: &ObjectId, ext: &str) -> PathBuf {
        let mut s = self.base.as_os_str().to_owned();
        s.push(format!("-{checksum}.{ext}"));
        PathBuf::from(s)
    }

    /// Write `<base>-<hash>.pack`, `.idx` and maybe `.rev`, read-only,
    /// through temporary files in the same directory; with a size limit
    /// possibly several packs.
    fn write(
        &self,
        objects: &[ListedObject],
        source: &ObjectDatabase,
        packs: &[std::sync::Arc<rgit_pack::Pack>],
        opts: &WriteOptions,
    ) -> Result<Vec<pw::PackSummary>, Die> {
        let dir = self.dir();
        let mut temps = TempFiles(Vec::new());
        let fatal = |e: pw::WriteError| Die::Fatal(e.to_string());
        let mut written: Vec<(pw::PackSummary, PathBuf)> = Vec::new();
        match self.max_pack_size {
            None => {
                let tmp_pack = dir.join(format!("tmp_pack_{}", std::process::id()));
                let file =
                    std::fs::File::create(&tmp_pack).map_err(|e| write_error(&tmp_pack, &e))?;
                temps.0.push((tmp_pack.clone(), "pack"));
                let out = BufWriter::with_capacity(1 << 16, file);
                let (summary, out) =
                    pw::write_pack(out, self.hash, objects, source, packs, opts).map_err(fatal)?;
                let file = out
                    .into_inner()
                    .map_err(|e| write_error(&tmp_pack, e.error()))?;
                file.sync_all().map_err(|e| write_error(&tmp_pack, &e))?;
                written.push((summary, tmp_pack));
            }
            Some(limit) => {
                let mut paths = Vec::new();
                let mut open = || {
                    let p = dir.join(format!("tmp_pack_{}_{}", std::process::id(), paths.len()));
                    let f = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .open(&p)?;
                    paths.push(p);
                    Ok(f)
                };
                let result =
                    pw::write_pack_files(&mut open, self.hash, objects, source, packs, opts, limit);
                for p in &paths {
                    temps.0.push((p.clone(), "pack"));
                }
                for ((summary, file), path) in result.map_err(fatal)?.into_iter().zip(paths) {
                    file.sync_all().map_err(|e| write_error(&path, &e))?;
                    written.push((summary, path));
                }
            }
        }
        // Per pack: the pack first and the index last, as readers look for
        // the index.
        let mut summaries = Vec::new();
        for (n, (summary, tmp_pack)) in written.into_iter().enumerate() {
            let indexed = summary.indexed(self.hash);
            let mut files = vec![(tmp_pack, "pack")];
            if self.rev {
                let bytes = indexed.rev_bytes().map_err(|e| Die::Fatal(e.to_string()))?;
                let tmp = dir.join(format!("tmp_rev_{}_{n}", std::process::id()));
                temps.0.push((tmp.clone(), "rev"));
                std::fs::write(&tmp, bytes).map_err(|e| write_error(&tmp, &e))?;
                files.push((tmp, "rev"));
            }
            if let Some(times) = self.mtimes {
                let mut ids: Vec<ObjectId> = summary.entries.iter().map(|e| e.id).collect();
                ids.sort_unstable();
                let entries: Vec<u32> = ids
                    .iter()
                    .map(|id| times.get(id).copied().unwrap_or(0))
                    .collect();
                let bytes = rgit_pack::mtimes::mtimes_bytes(self.hash, &summary.checksum, &entries);
                let tmp = dir.join(format!("tmp_mtimes_{}_{n}", std::process::id()));
                temps.0.push((tmp.clone(), "mtimes"));
                std::fs::write(&tmp, bytes).map_err(|e| write_error(&tmp, &e))?;
                files.push((tmp, "mtimes"));
            }
            let bytes = indexed
                .index_bytes(self.index_version)
                .map_err(|e| Die::Fatal(e.to_string()))?;
            let tmp = dir.join(format!("tmp_idx_{}_{n}", std::process::id()));
            temps.0.push((tmp.clone(), "idx"));
            std::fs::write(&tmp, bytes).map_err(|e| write_error(&tmp, &e))?;
            files.push((tmp, "idx"));
            for (tmp, ext) in &files {
                set_read_only(tmp);
                let dest = self.final_name(&summary.checksum, ext);
                rgit_fs::rename(tmp, &dest).map_err(|e| write_error(&dest, &e))?;
                temps.0.retain(|(p, _)| p != tmp);
            }
            summaries.push(summary);
        }
        Ok(summaries)
    }
}

fn write_error(path: &Path, e: &dyn std::fmt::Display) -> Die {
    Die::Fatal(msg::unable_to_write(&path.display().to_string(), &e.to_string()))
}

/// Temporary files, removed when dropped unless cleared.
struct TempFiles(Vec<(PathBuf, &'static str)>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for (p, _) in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(unix)]
fn set_read_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444));
}

#[cfg(not(unix))]
fn set_read_only(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut p = meta.permissions();
        p.set_readonly(true);
        let _ = std::fs::set_permissions(path, p);
    }
}

/// `pack.compression`, else `core.compression`; `-1` is zlib's default.
fn check_level(level: i64) -> Result<Option<u32>, Die> {
    rgit_porcelain::push::compression_level(level).map_err(Die::Fatal)
}

fn read_line(input: &mut dyn BufRead) -> Result<Option<String>, Die> {
    let mut buf = Vec::new();
    match input.read_until(b'\n', &mut buf) {
        Ok(0) => Ok(None),
        Ok(_) => Ok(Some(String::from_utf8_lossy(&buf).into_owned())),
        Err(e) => Err(Die::Fatal(e.to_string())),
    }
}

/// The object list: one id per line, optionally followed by a space and a
/// path (a hint for the delta search), with the name hash of that path.
/// Lines `-<id>` name edge objects the receiver has (returned second): a
/// pack written to standard output may use them as delta bases.
#[allow(clippy::type_complexity)]
fn read_object_list(
    input: &mut dyn BufRead,
    hash: HashKind,
) -> Result<(Vec<(ObjectId, u32, Vec<u8>)>, Vec<ObjectId>), Die> {
    let mut list = Vec::new();
    let mut edges = Vec::new();
    let hex_len = hash.hex_len();
    while let Some(line) = read_line(input)? {
        if let Some(rest) = line.strip_prefix('-') {
            let id = rest
                .as_bytes()
                .get(..hex_len)
                .and_then(|h| ObjectId::from_hex(hash, h).ok());
            match id {
                Some(id) => edges.push(id),
                None => return Err(Die::Fatal(msg::expected_edge_id(&line))),
            }
            continue;
        }
        let hex = line.as_bytes().get(..hex_len);
        let rest = line.as_bytes().get(hex_len..).unwrap_or(b"");
        let id = hex.and_then(|h| ObjectId::from_hex(hash, h).ok());
        match id {
            Some(id) if rest.is_empty() || rest[0] == b' ' || rest[0] == b'\n' => {
                let path = rest.strip_prefix(b" ").unwrap_or(b"");
                let path = path.strip_suffix(b"\n").unwrap_or(path);
                list.push((id, pw::name_hash(path), path.to_vec()));
            }
            _ => return Err(Die::Fatal(msg::expected_object_id(&line))),
        }
    }
    Ok((list, edges))
}

/// The objects below the edge objects of an object list (commits stand for
/// their tree): delta bases for a pack the receiver completes. Objects that
/// cannot be read are left out.
fn edge_objects(repo: &Repo<'_>, edges: &[ObjectId]) -> Vec<ListedObject> {
    let mut out = Vec::new();
    for id in edges {
        match pw::ObjectSource::kind(&repo.source, id) {
            Ok(Some(ObjectKind::Blob)) => out.push(ListedObject::new(*id, ObjectKind::Blob)),
            Ok(Some(_)) => {
                let Some(tree) = peel(repo, *id, Some(ObjectKind::Tree)) else {
                    continue;
                };
                let tips = [Tip {
                    id: tree,
                    exclude: true,
                }];
                if let Ok((_, objects)) = pw::enumerate_with_edges(&repo.source, repo.hash, &tips, false) {
                    out.extend(objects);
                }
            }
            _ => {}
        }
    }
    out
}

/// What resolving revisions needs.
struct Repo<'a> {
    ctx: &'a crate::Context,
    source: &'a ObjectDatabase,
    refs: Refs,
    hash: HashKind,
}

/// The shallow commits of the repository: the file of `git
/// --shallow-file <file>` (empty: none), else `$GIT_SHALLOW_FILE`, else
/// `<common dir>/shallow`.
fn shallow_file_commits(ctx: &Context, setup: &rgit_repo::Setup) -> Vec<ObjectId> {
    let file = match ctx.shallow_file.as_deref() {
        Some("") => return Vec::new(),
        Some(f) => crate::argv::path(f).into_owned(),
        None => rgit_fetch::shallow::file_for(&setup.common_dir, &rgit_config::SystemEnv::default()),
    };
    rgit_fetch::shallow::read(&file, setup.format.object_format)
}

/// The patterns of the `sparse:oid=<blob-ish>` filters in `filter`, in
/// order.
pub(crate) fn sparse_patterns(
    ctx: &crate::Context,
    filter: &pw::ObjectFilter,
) -> Result<Vec<crate::history::SparseBlob>, Die> {
    let specs = filter.sparse_specs();
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    crate::revisions::with_resolver(ctx, "", |resolver, objects| {
        use rgit_revwalk::revision::ObjectLookup as _;
        specs
            .iter()
            .map(|spec| {
                let id = resolver.resolve(spec).ok();
                crate::history::SparseBlob::load(spec, id, |id| objects.read(id).ok().flatten())
            })
            .collect()
    })
    .unwrap_or_else(|| Err(Die::Fatal(msg::unable_to_access_sparse_blob(specs[0]))))
}

/// Revision arguments, one per line: `<rev>`, `^<rev>`, `--not`, and
/// `--shallow <id>` for a commit to treat as having no parents. An empty
/// line ends the revisions. `names` gets the name each included object
/// was given by first.
fn read_revs(
    input: &mut dyn BufRead,
    repo: &Repo<'_>,
    tips: &mut Vec<Tip>,
    shallow: &mut std::collections::HashSet<ObjectId>,
    names: &mut std::collections::HashMap<ObjectId, Vec<u8>>,
) -> Result<(), Die> {
    let mut not = false;
    while let Some(line) = read_line(input)? {
        let line = line.strip_suffix('\n').unwrap_or(&line);
        if line.is_empty() {
            break;
        }
        if line == "--not" {
            not = !not;
            continue;
        }
        if let Some(name) = line.strip_prefix("--shallow ") {
            let id = ObjectId::from_hex(repo.hash, name.as_bytes())
                .map_err(|_| Die::Fatal(msg::not_an_object_name(name)))?;
            shallow.insert(id);
            continue;
        }
        if line.starts_with('-') {
            return Err(Die::Fatal(msg::not_a_rev(line)));
        }
        // `<a>..<b>`: `^<a> <b>` (an empty side is HEAD).
        if let Some((a, b)) = line.split_once("..").filter(|(_, b)| !b.starts_with('.')) {
            fn side(s: &str) -> &str {
                if s.is_empty() { "HEAD" } else { s }
            }
            let from = resolve(repo, side(a))?;
            let to = resolve(repo, side(b))?;
            tips.push(Tip { id: from, exclude: !not });
            tips.push(Tip { id: to, exclude: not });
            continue;
        }
        let (exclude, name) = match line.strip_prefix('^') {
            Some(rest) => (!not, rest),
            None => (not, line),
        };
        // A failure names the line as given, with its `^`.
        let id = resolve(repo, name).map_err(|e| match e {
            Die::Fatal(m) if m == msg::bad_revision(name) => Die::Fatal(msg::bad_revision(line)),
            e => e,
        })?;
        if !exclude {
            names
                .entry(id)
                .or_insert_with(|| name.as_bytes().to_vec());
        }
        tips.push(Tip { id, exclude });
    }
    Ok(())
}

/// Resolve a revision: `<name>` followed by any number of `~<n>`, `^<n>`,
/// `^{}`, `^{commit}` or `^{tree}` (`git-rev-parse(1)`, "SPECIFYING
/// REVISIONS").
fn resolve(repo: &Repo<'_>, rev: &str) -> Result<ObjectId, Die> {
    // `<rev>:<path>` and `:<path>`: the revision parser of rev-parse.
    if rev.contains(':') {
        return crate::revisions::with_resolver(repo.ctx, "", |r, _| r.resolve(rev).ok())
            .flatten()
            .ok_or_else(|| Die::Fatal(msg::bad_revision(rev)));
    }
    let split = rev.find(['~', '^']).unwrap_or(rev.len());
    let (name, mut suffix) = rev.split_at(split);
    let mut id = resolve_name(repo, name, rev)?;
    let bad = || Die::Fatal(msg::bad_revision(rev));
    while !suffix.is_empty() {
        let op = suffix.as_bytes()[0];
        let rest = &suffix[1..];
        if op == b'^' && rest.starts_with('{') {
            let end = rest.find('}').ok_or_else(bad)?;
            let want = match &rest[1..end] {
                "" => None,
                "commit" => Some(ObjectKind::Commit),
                "tree" => Some(ObjectKind::Tree),
                _ => return Err(Die::Fatal(msg::rev_not_supported(rev))),
            };
            id = peel(repo, id, want).ok_or_else(bad)?;
            suffix = &rest[end + 1..];
            continue;
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let n: usize = if digits == 0 {
            1
        } else {
            rest[..digits].parse().map_err(|_| bad())?
        };
        suffix = &rest[digits..];
        id = peel(repo, id, Some(ObjectKind::Commit)).ok_or_else(bad)?;
        if op == b'^' {
            if n > 0 {
                let parents = parents(repo, &id).ok_or_else(bad)?;
                id = *parents.get(n - 1).ok_or_else(bad)?;
            }
        } else {
            for _ in 0..n {
                id = *parents(repo, &id).ok_or_else(bad)?.first().ok_or_else(bad)?;
            }
        }
    }
    Ok(id)
}

/// A full id, a ref name, or an unambiguous id prefix.
fn resolve_name(repo: &Repo<'_>, name: &str, rev: &str) -> Result<ObjectId, Die> {
    let hash = repo.hash;
    let is_hex = !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex && name.len() == hash.hex_len() {
        let id = ObjectId::from_hex(hash, name.as_bytes()).expect("hex checked");
        return match pw::ObjectSource::kind(&repo.source, &id) {
            Ok(Some(_)) => Ok(id),
            _ => Err(Die::Fatal(msg::bad_object(name))),
        };
    }
    if let Some(id) = repo.refs.dwim(name) {
        return Ok(id);
    }
    if is_hex && name.len() >= 4 && name.len() < hash.hex_len() {
        if let Some(id) = unique_prefix(repo.source, name) {
            return Ok(id);
        }
    }
    if rev.contains([':', '@', '{']) {
        return Err(Die::Fatal(msg::rev_not_supported(rev)));
    }
    Err(Die::Fatal(msg::bad_revision(rev)))
}

/// Follow tags (and from a commit to its tree when `want` is a tree)
/// until an object of type `want` (any non-tag for `None`).
fn peel(repo: &Repo<'_>, mut id: ObjectId, want: Option<ObjectKind>) -> Option<ObjectId> {
    for _ in 0..64 {
        let o = pw::ObjectSource::read(&repo.source, &id).ok()??;
        if Some(o.kind) == want || (want.is_none() && o.kind != ObjectKind::Tag) {
            return Some(id);
        }
        id = match o.kind {
            ObjectKind::Tag => rgit_object::Tag::parse(repo.hash, &o.data)
                .ok()?
                .object()
                .ok()?,
            ObjectKind::Commit if want == Some(ObjectKind::Tree) => {
                rgit_object::Commit::parse(repo.hash, &o.data)
                    .ok()?
                    .tree()
                    .ok()?
            }
            _ => return None,
        };
    }
    None
}

fn parents(repo: &Repo<'_>, id: &ObjectId) -> Option<Vec<ObjectId>> {
    let o = pw::ObjectSource::read(&repo.source, id).ok()??;
    rgit_object::Commit::parse(repo.hash, &o.data)
        .ok()?
        .parents()
        .ok()
}

/// Objects left out of the pack although listed.
struct Skip {
    /// `--local`: objects only found in alternate object directories.
    local: bool,
    /// `--incremental`, `--unpacked`: objects already in a pack.
    packed: bool,
    /// `--honor-pack-keep`: objects in a local pack with a `.keep` file.
    kept: bool,
    /// `--keep-pack=<name>`: objects in these packs (file names).
    keep_packs: Vec<String>,
}

impl Skip {
    fn any(&self) -> bool {
        self.local || self.packed || self.kept || !self.keep_packs.is_empty()
    }

    fn apply(&self, odb: &ObjectDatabase, setup: &rgit_repo::Setup, listed: &mut Vec<ListedObject>) {
        let local_packs = odb.packs().map(|p| p.set().packs()).unwrap_or_default();
        let objects = crate::odb_env::objects_dir(&setup.cwd.join(&setup.common_dir));
        let alternates = if self.packed || self.local {
            crate::odb_env::resolve_alternates(&objects)
        } else {
            Vec::new()
        };
        let alt_packs: Vec<std::sync::Arc<rgit_pack::Pack>> = alternates
                .iter()
                .flat_map(|alt| rgit_pack::PackSet::open(alt.join("pack"), odb.hash_kind()).packs())
                .collect();
        let in_alternate = |id: &ObjectId| {
            let hex = id.to_hex();
            alt_packs.iter().any(|p| p.contains(id))
                || alternates
                    .iter()
                    .any(|alt| alt.join(&hex[..2]).join(&hex[2..]).is_file())
        };
        let file_name = |p: &rgit_pack::Pack| {
            p.path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let mut dropped: Vec<std::sync::Arc<rgit_pack::Pack>> = Vec::new();
        for p in &local_packs {
            let name = file_name(p);
            let kept = self.kept && p.path().with_extension("keep").exists();
            if kept || self.keep_packs.contains(&name) {
                dropped.push(p.clone());
            }
        }
        listed.retain(|o| {
            // Like git, an object the alternates have is borrowed even when
            // there is a local copy.
            if self.local && in_alternate(&o.id) {
                return false;
            }
            if self.packed
                && (local_packs.iter().any(|p| p.contains(&o.id))
                    || alt_packs.iter().any(|p| p.contains(&o.id)))
            {
                return false;
            }
            !dropped.iter().any(|p| p.contains(&o.id))
        });
    }
}

/// Bytes of the delta base cache the walk of `--revs` keeps: it reads each
/// tree once or twice, and more only holds memory (the full cache is set
/// again for the writing).
const WALK_CACHE: usize = 32 << 20;

/// `--include-tag`: annotated tags under `refs/tags/` whose target
/// (through any further tags) is packed, with the tags in between.
/// What the references under `refs/tags/` point to, and what that peels to: the
/// objects git writes ahead of the others.
/// Give the allocator's free pages back: the walk and the search leave
/// much freed memory behind that the next phase would otherwise keep
/// next to its own.
pub(crate) fn release_memory() {
    tune_allocator();
    #[cfg(feature = "mimalloc")]
    // SAFETY: `mi_collect` may be called at any time.
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
    drop_code_pages();
}

/// Let go of the pages of the program's code that are mapped but not in
/// use: the kernel maps the pages around each one it faults in, so a run
/// of a second or two ends up with several MB of code resident that it
/// does not use (git has about 2 MB). The pages in use are faulted in
/// again from the page cache at once.
#[cfg(target_os = "linux")]
fn drop_code_pages() {
    static RANGES: std::sync::OnceLock<Vec<(usize, usize)>> = std::sync::OnceLock::new();
    let ranges = RANGES.get_or_init(|| {
        let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") else {
            return Vec::new();
        };
        // The read-only mappings of files (the program, libc, ...) that
        // hold no written page (`Anonymous: 0`; a relocated table does).
        let mut out = Vec::new();
        let mut current: Option<(usize, usize)> = None;
        for line in smaps.lines() {
            let mut f = line.split_whitespace();
            let first = f.next().unwrap_or("");
            if first.contains('-') && !first.ends_with(':') {
                current = None;
                let perms = f.next().unwrap_or("");
                let path = f.nth(3);
                if (perms.starts_with("r-x") || perms.starts_with("r--"))
                    && perms.ends_with('p')
                    && path.is_some_and(|p| p.starts_with('/'))
                    && let Some((a, b)) = first.split_once('-')
                    && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
                {
                    current = Some((a, b));
                }
            } else if first == "Anonymous:" {
                if let (Some(range), Some("0")) = (current.take(), f.next()) {
                    out.push(range);
                }
            }
        }
        out
    });
    for &(a, b) in ranges {
        // SAFETY: the range is a read-only mapping of the executable's
        // own file; dropped pages are read from the file again.
        unsafe {
            libc::madvise(a as *mut libc::c_void, b - a, libc::MADV_DONTNEED);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn drop_code_pages() {}

/// mimalloc purges the pages it no longer uses after a delay, but with
/// its option unset (as `main` leaves it) the large blocks of the delta
/// search stay around. Purging at once (the delay 0) kept the peak of
/// `git.git` and `gitea.git` with all threads about 80 MB lower than the
/// delay 10 did, without a change in time.
pub(crate) fn tune_allocator() {
    #[cfg(feature = "mimalloc")]
    // SAFETY: option 15 is `purge_delay` in mimalloc 2.x and 3.x.
    unsafe {
        const PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
        if libmimalloc_sys::mi_version() / 10000 >= 2 {
            libmimalloc_sys::mi_option_set(PURGE_DELAY, 0);
        }
    }
}

fn tagged_objects(repo: &Repo<'_>) -> rgit_hash::OidSet {
    let mut out = rgit_hash::OidSet::default();
    let Ok(items) = repo.refs.common.iter(&IterOptions::prefix("refs/tags/")) else {
        return out;
    };
    for item in items {
        let IterItem::Ref(r) = item else { continue };
        let Some(mut id) = r.oid else { continue };
        out.insert(id);
        for _ in 0..64 {
            let Ok(Some(o)) = pw::ObjectSource::read(&repo.source, &id) else {
                break;
            };
            if o.kind != ObjectKind::Tag {
                break;
            }
            match rgit_object::Tag::parse(repo.hash, &o.data).and_then(|t| t.object()) {
                Ok(next) => id = next,
                Err(_) => break,
            }
        }
        out.insert(id);
    }
    out
}

fn add_tags(repo: &Repo<'_>, listed: &mut Vec<ListedObject>) {
    let mut have: std::collections::HashSet<ObjectId> = listed.iter().map(|o| o.id).collect();
    let Ok(items) = repo.refs.common.iter(&IterOptions::prefix("refs/tags/")) else {
        return;
    };
    for item in items {
        let IterItem::Ref(r) = item else { continue };
        let Some(mut id) = r.oid else { continue };
        let mut chain = Vec::new();
        let peeled = loop {
            if chain.len() > 64 {
                break None;
            }
            let Ok(Some(o)) = pw::ObjectSource::read(&repo.source, &id) else {
                break None;
            };
            if o.kind != ObjectKind::Tag {
                break Some(id);
            }
            chain.push(id);
            match rgit_object::Tag::parse(repo.hash, &o.data).and_then(|t| t.object()) {
                Ok(next) => id = next,
                Err(_) => break None,
            }
        };
        if chain.is_empty() || !peeled.is_some_and(|p| have.contains(&p)) {
            continue;
        }
        for t in chain {
            if have.insert(t) {
                listed.push(ListedObject::new(t, ObjectKind::Tag));
            }
        }
    }
}

/// The only object whose id starts with `hex`.
fn unique_prefix(odb: &ObjectDatabase, hex: &str) -> Option<ObjectId> {
    let prefix = Prefix::from_hex(odb.hash_kind(), hex.as_bytes()).ok()?;
    match odb.resolve_prefix(&prefix) {
        Ok(PrefixMatch::Unique(id)) => Some(id),
        _ => None,
    }
}

/// References through `rgit_refs`: per-worktree names (`HEAD`, ...) from
/// the git directory, the rest from the common directory.
struct Refs {
    worktree: FilesStore,
    common: FilesStore,
}

impl Refs {
    fn new(setup: &rgit_repo::Setup) -> Refs {
        let kind = setup.format.object_format;
        Refs {
            worktree: FilesStore::new(setup.absolute_git_dir(), kind),
            common: FilesStore::new(setup.cwd.join(&setup.common_dir), kind),
        }
    }

    fn store(&self, name: &str) -> &FilesStore {
        let per_worktree = !name.starts_with("refs/")
            || name.starts_with("refs/bisect/")
            || name.starts_with("refs/worktree/")
            || name.starts_with("refs/rewritten/");
        if per_worktree {
            &self.worktree
        } else {
            &self.common
        }
    }

    /// Follow `name` (and symbolic refs) to an object id.
    fn resolve(&self, name: &str) -> Option<ObjectId> {
        if !is_valid_refname(name.as_bytes(), RefNameFlags::ONELEVEL) {
            return None;
        }
        let mut name = name.to_string();
        for _ in 0..MAX_SYMREF_DEPTH {
            match self.store(&name).read_raw(&name).ok()?? {
                Target::Object(id) => return Some(id),
                Target::Symbolic(next) => name = next,
            }
        }
        None
    }

    /// `<refname>` lookup order of `git-rev-parse(1)`.
    fn dwim(&self, name: &str) -> Option<ObjectId> {
        let root = !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
        let candidates = [
            name.to_string(),
            format!("refs/{name}"),
            format!("refs/tags/{name}"),
            format!("refs/heads/{name}"),
            format!("refs/remotes/{name}"),
            format!("refs/remotes/{name}/HEAD"),
        ];
        candidates
            .iter()
            .filter(|c| c.starts_with("refs/") || root)
            .find_map(|c| self.resolve(c))
    }

    /// `HEAD` and every reference under `refs/` (`--all`).
    fn all(&self) -> Vec<ObjectId> {
        let mut out: Vec<ObjectId> = self.resolve("HEAD").into_iter().collect();
        if let Ok(items) = self.common.iter(&IterOptions::default()) {
            for item in items {
                if let IterItem::Ref(r) = item {
                    out.extend(r.oid);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_list_lines() {
        let mut input: &[u8] = b"0123456789012345678901234567890123456789\n\
            1123456789012345678901234567890123456789 some/path\n\
            -2123456789012345678901234567890123456789\n";
        let (list, edges) = read_object_list(&mut input, HashKind::Sha1).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(edges.len(), 1);
        assert_eq!(list[0].1, 0);
        assert_eq!(list[1].1, pw::name_hash(b"some/path"));
        let mut bad: &[u8] = b"HEAD\n";
        assert!(read_object_list(&mut bad, HashKind::Sha1).is_err());
    }

    #[test]
    fn levels() {
        assert_eq!(check_level(-1).unwrap(), None);
        assert_eq!(check_level(9).unwrap(), Some(9));
        assert!(check_level(10).is_err());
    }

}

/// `--missing=<action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    Error,
    AllowAny,
    AllowPromisor,
}

/// An object source on which the missing objects `allow` accepts look
/// like blobs too large for any `blob:limit` filter, so that a filtered
/// walk leaves them out instead of failing (`--missing=allow-*`).
struct MissingOk<'a, S: pw::ObjectSource + ?Sized> {
    inner: &'a S,
    allow: &'a dyn Fn(&ObjectId) -> bool,
}

impl<S: pw::ObjectSource + ?Sized> pw::ObjectSource for MissingOk<'_, S> {
    fn read(&self, id: &ObjectId) -> Result<Option<rgit_pack::Object>, pw::SourceError> {
        self.inner.read(id)
    }

    fn stream(&self, id: &ObjectId) -> Result<Option<pw::SourceStream<'_>>, pw::SourceError> {
        self.inner.stream(id)
    }

    fn kind(&self, id: &ObjectId) -> Result<Option<ObjectKind>, pw::SourceError> {
        self.inner.kind(id)
    }

    fn header(&self, id: &ObjectId) -> Result<Option<(ObjectKind, u64)>, pw::SourceError> {
        match self.inner.header(id)? {
            None if (self.allow)(id) => Ok(Some((ObjectKind::Blob, u64::MAX))),
            h => Ok(h),
        }
    }

    fn is_shallow(&self, id: &ObjectId) -> bool {
        self.inner.is_shallow(id)
    }
}
