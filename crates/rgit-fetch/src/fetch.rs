// SPDX-License-Identifier: MIT
//! `git fetch` from one remote: the whole sequence on top of the pieces in
//! the other modules.

use std::collections::HashSet;

use bstr::{BString, ByteSlice};
use rgit_hash::{HashKind, ObjectId};
use rgit_protocol::ProtocolVersion;
use rgit_protocol::v2::RemoteRef;
use rgit_refs::{RefStore, RefUpdate};
use rgit_remote::{BranchConfig, Direction, Refspec, RefspecSet, Remote, TagOpt};
use rgit_transport::helper::HelperContext;

use crate::display::{self, display_url};
use crate::refmap::{self, Entry, Origin};
use crate::repo::LocalRepo;
use crate::session::{ConnectSettings, PackOptions, ReceivedPack, Session};
use crate::update::{self, RefLine, Status};
use crate::{Error, Result, graph, messages, shallow};

/// What to fetch and how (the command-line options of `git fetch`).
#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    /// Command-line refspecs; empty uses `remote.<name>.fetch`.
    pub refspecs: Vec<String>,
    /// `--tags` / `--no-tags`; `None` uses `remote.<name>.tagOpt`.
    pub tags: Option<TagOpt>,
    /// `--prune` / `--no-prune`; `None` uses `remote.<name>.prune`, then
    /// `fetch.prune`.
    pub prune: Option<bool>,
    /// `--force`: allow non-fast-forward updates for every ref.
    pub force: bool,
    /// `--dry-run`: change no ref and no `FETCH_HEAD`.
    pub dry_run: bool,
    /// `--update-head-ok`.
    pub update_head_ok: bool,
    /// Write `FETCH_HEAD` (`--no-write-fetch-head` clears it).
    pub write_fetch_head: bool,
    /// `--append`: add to `FETCH_HEAD` instead of replacing it.
    pub append: bool,
    /// Reflog action (`fetch <args>` or `$GIT_REFLOG_ACTION`).
    pub reflog_action: String,
    /// Ask the server not to send progress.
    pub no_progress: bool,
    /// Where the meters of the received pack are drawn when progress is
    /// shown (not `no_progress`).
    pub meters: rgit_progress::Meters,
    /// `-o` / `--server-option`.
    pub server_options: Vec<String>,
    /// `-k` / `--keep`: always keep the received pack.
    pub keep: bool,
    /// `--refmap`: replaces `remote.<name>.fetch` for the opportunistic
    /// updates of command-line refspecs (`Some(vec![])` for `--refmap=`).
    pub refmap: Option<Vec<String>>,
    /// `--prune-tags` / `--no-prune-tags`; `None` uses
    /// `remote.<name>.pruneTags`, then `fetch.pruneTags`.
    pub prune_tags: Option<bool>,
    /// Branches checked out (or being rebased or bisected) in a worktree,
    /// with the worktree's path: fetching into them is refused unless
    /// `update_head_ok`.
    pub checked_out: Vec<(String, std::path::PathBuf)>,
    /// `--refetch`: tell the server about no objects we have.
    pub refetch: bool,
    /// `--atomic`: update the refs in one transaction, all or none.
    pub atomic: bool,
    /// `--negotiation-restrict` / `--negotiation-tip` (and
    /// `--negotiation-include`): the commits the negotiation starts from;
    /// `None` uses every local ref.
    pub negotiation_tips: Option<Vec<ObjectId>>,
    /// `--negotiation-include`: commits sent as `have` before the others.
    pub negotiation_include: Vec<ObjectId>,
    /// `--depth` (`deepen <n>`), `--deepen` (with
    /// [`deepen_relative`](Self::deepen_relative)) or `--unshallow`
    /// (`deepen 2147483647`).
    pub deepen: Option<u32>,
    /// `--deepen`: the depth counts from the current shallow boundary.
    pub deepen_relative: bool,
    /// `--shallow-since` as a timestamp.
    pub deepen_since: Option<i64>,
    /// `--shallow-exclude` revisions.
    pub deepen_not: Vec<String>,
    /// `--update-shallow`: accept refs whose history the server cut.
    pub update_shallow: bool,
    /// `--no-show-forced-updates` (`fetch.showForcedUpdates=false`): a
    /// forced update is not checked for being a fast-forward and is
    /// reported as one.
    pub no_show_forced_updates: bool,
    /// `--prefetch`: store under `refs/prefetch/`, without tag refspecs
    /// and without the remote's HEAD.
    pub prefetch: bool,
    /// `--filter` (or `remote.<name>.partialCloneFilter`): the filter
    /// spec sent to the server.
    pub filter: Option<String>,
    /// The remote is a promisor remote: received packs get a `.promisor`
    /// file and may refer to objects that are not here.
    pub promisor: bool,
    /// Runs the connectivity checks as `rev-list` child processes, as git
    /// does; without it they are made in this process.
    pub rev_list: Option<RevList>,
}

/// Runs `git rev-list <args>` as a child process with the given object
/// ids on its standard input, its error output discarded when `quiet`.
/// `Some(true)` when it succeeded, `None` when it could not be started.
pub type RevListFn = dyn Fn(&[String], &[ObjectId], bool) -> Option<bool> + Send + Sync;

/// A shared [`RevListFn`].
#[derive(Clone)]
pub struct RevList(pub std::sync::Arc<RevListFn>);

impl std::fmt::Debug for RevList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RevList")
    }
}

impl RevList {
    /// Run `rev-list` with `args` and `tips` on its standard input.
    pub fn run(&self, args: &[String], tips: &[ObjectId], quiet: bool) -> Option<bool> {
        (self.0)(args, tips, quiet)
    }
}

/// The `rev-list` arguments of git's connectivity check of a fetch (also
/// of the check whether anything needs to be fetched at all): everything
/// reachable from the tips on the standard input must be here or be
/// reachable from a ref (observed with `GIT_TRACE`).
pub fn connectivity_args(repo: &LocalRepo) -> Vec<String> {
    let mut args: Vec<String> = ["rev-list", "--objects", "--stdin"]
        .map(String::from)
        .to_vec();
    // A repository with a promisor remote (partial clone).
    let partial = repo.config.get("extensions.partialclone").is_some()
        || repo.config.entries().iter().any(|e| {
            e.name.starts_with(b"remote.")
                && e.name.ends_with(b".promisor")
                && e.bool().unwrap_or(false)
        });
    if partial {
        args.push("--exclude-promisor-objects".into());
    }
    args.extend(
        [
            "--not",
            "--exclude-hidden=fetch",
            "--all",
            "--quiet",
            "--alternate-refs",
        ]
        .map(String::from),
    );
    args
}

impl FetchOptions {
    fn deepens(&self) -> bool {
        self.deepen.is_some() || self.deepen_since.is_some() || !self.deepen_not.is_empty()
    }
}

/// `fetch.unpackLimit`, else `transfer.unpackLimit`, else 100; 0 or less
/// means every pack is unpacked.
pub fn unpack_limit(config: &rgit_config::ConfigSet) -> u32 {
    let n = config
        .int("fetch.unpackLimit")
        .ok()
        .flatten()
        .or_else(|| config.int("transfer.unpackLimit").ok().flatten())
        .unwrap_or(100);
    u32::try_from(n).ok().filter(|&n| n > 0).unwrap_or(u32::MAX)
}

/// The result of [`fetch`].
#[derive(Debug, Clone, Default)]
pub struct FetchResult {
    /// The URL as shown (`From <url>`).
    pub url: String,
    /// One line per ref, in display order (pruned refs first).
    pub lines: Vec<RefLine>,
    /// Messages to print with `error: ` before the summary.
    pub errors: Vec<String>,
    /// Messages to print with `warning: ` before the errors.
    pub warnings: Vec<String>,
    /// The final ref map (what `FETCH_HEAD` lists).
    pub entries: Vec<Entry>,
    /// The `followRemoteHEAD` warning (printed on standard output).
    pub head_warning: Option<HeadWarning>,
    /// Something asked for could not be fetched (exit code 1).
    pub failed: bool,
    /// Errors to print with `error: ` after the table of updated refs;
    /// the fetch then ends with exit code 255.
    pub late_errors: Vec<String>,
    /// The local names of the promisor remotes the server advertised and
    /// this fetch accepted ([`crate::promisor::Accepted::local_names`]).
    pub promisors: Vec<String>,
}

impl FetchResult {
    /// Exit code of `git fetch`: 1 if any ref was rejected or failed.
    pub fn exit_code(&self) -> i32 {
        if !self.late_errors.is_empty() {
            255
        } else if self.failed || self.lines.iter().any(|l| l.status.is_error()) {
            1
        } else {
            0
        }
    }
}

/// Parse a fetch refspec; `hash` decides what a full object name looks
/// like.
fn parse_spec(s: &str, hash: HashKind) -> Result<Refspec> {
    Refspec::parse_with_hash(rgit_bstr::to_bytes(s), Direction::Fetch, hash)
        .map_err(|e| Error::fatal(e.to_string()))
}

/// `remote.<name>.followRemoteHEAD` (or `fetch.followRemoteHEAD`).
fn follow_remote_head(repo: &LocalRepo, name: &[u8]) -> String {
    let key = format!("remote.{}.followremotehead", name.to_str_lossy());
    let v = repo
        .config
        .string(&key)
        .ok()
        .flatten()
        .or_else(|| repo.config.string("fetch.followremotehead").ok().flatten());
    v.map(|v| v.to_string().to_ascii_lowercase())
        .unwrap_or_else(|| "create".into())
}

/// Fetch from `remote` into `repo`: see the crate documentation. The
/// server's messages go to `progress`, the other messages to the sinks
/// of `repo` and `connect`.
///
/// # Errors
///
/// Whatever stops the fetch as a whole (connection, protocol, pack);
/// failed ref updates are reported in the result instead.
pub fn fetch(
    repo: &LocalRepo,
    remote: &Remote,
    opts: &FetchOptions,
    connect: &ConnectSettings<'_>,
    progress: &mut dyn rgit_progress::callback::Progress,
) -> Result<FetchResult> {
    let vcs = remote.vcs.as_ref().map(|v| v.to_str_lossy().into_owned());
    // A remote helper named by `remote.<name>.vcs` needs no URL.
    let url = match (remote.fetch_url(), &vcs) {
        (Some(url), _) => url.to_str_lossy().into_owned(),
        (None, Some(_)) => String::new(),
        (None, None) => return Err(Error::fatal(messages::NO_URL)),
    };
    let shown_url = display_url(&url);
    let cmdline = !opts.refspecs.is_empty();
    let tag_opt = opts.tags.unwrap_or(remote.tag_opt);
    // A bad `fetch.negotiationAlgorithm` fails before anything happens.
    let negotiation = crate::session::Negotiation::from_config(&repo.config)?;

    let mut specs = if cmdline {
        let mut s = RefspecSet::default();
        let mut it = opts.refspecs.iter();
        while let Some(r) = it.next() {
            if r == "tag" {
                let Some(t) = it.next() else {
                    return Err(Error::fatal(messages::NEED_TAG_NAME));
                };
                s.items.push(parse_spec(
                    &format!("refs/tags/{t}:refs/tags/{t}"),
                    repo.hash,
                )?);
            } else {
                s.items.push(parse_spec(r, repo.hash)?);
            }
        }
        s
    } else {
        remote.fetch.clone()
    };
    if opts.prefetch {
        specs = prefetch_specs(&specs, repo.hash)?;
    }
    // Whether anything is configured to fetch, not counting the tag
    // refspec of `--tags` / `--prune-tags`.
    let nothing_configured = specs.positive().next().is_none();
    let prune = opts.prune.or(remote.prune).unwrap_or_else(|| {
        repo.config
            .bool("fetch.prune")
            .ok()
            .flatten()
            .unwrap_or(false)
    });
    // `--prune-tags` adds the tag refspec, for fetching and pruning, when
    // no refspec is given on the command line.
    let prune_tags = prune
        && !cmdline
        && opts.prune_tags.or(remote.prune_tags).unwrap_or_else(|| {
            repo.config
                .bool("fetch.prunetags")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
    let tag_spec = || parse_spec("refs/tags/*:refs/tags/*", repo.hash);
    if prune_tags {
        specs.items.push(tag_spec()?);
    }
    // What `--prune` compares with: without the tags of `--tags`.
    let prune_specs = specs.clone();
    if tag_opt == TagOpt::All && !prune_tags {
        specs.items.push(tag_spec()?);
    }

    // Merge candidates of the current branch (also when its remote is a
    // URL such as `.`).
    let mut merge_refs: Vec<BString> = Vec::new();
    if !cmdline {
        if let Some(branch) = repo.current_branch() {
            let short = &branch["refs/heads/".len()..];
            if let Ok(bc) = BranchConfig::from_config(&repo.config, &rgit_bstr::to_bytes(short)) {
                if bc.remote.as_ref().map(|r| r.as_slice()) == Some(remote.name.as_slice()) {
                    merge_refs = bc.merge;
                }
            }
        }
    }
    // Nothing to fetch configured: the merge refs of the current branch,
    // else the remote's HEAD.
    if nothing_configured && merge_refs.is_empty() {
        specs.items.insert(0, parse_spec("HEAD", repo.hash)?);
    }
    let head_mode = follow_remote_head(repo, &remote.name);
    if let Ok(Some(v)) = repo.config.string(format!(
        "remote.{}.followremotehead",
        remote.name.to_str_lossy()
    )) {
        let v = v.to_string().to_ascii_lowercase();
        if !matches!(v.as_str(), "create" | "warn" | "always" | "never")
            && !v.starts_with("warn-if-not-")
        {
            repo.sink
                .warning(&messages::unrecognized_follow_remote_head(&v));
        }
    }
    let follow_head = !cmdline && !opts.prefetch && remote.is_configured() && head_mode != "never";

    let mut extra: Vec<String> = Vec::new();
    for m in &merge_refs {
        let m = rgit_bstr::from_bytes(m);
        if m.starts_with("refs/") {
            extra.push(m.into_owned());
        } else {
            for rule in [
                "{}",
                "refs/{}",
                "refs/tags/{}",
                "refs/heads/{}",
                "refs/remotes/{}",
            ] {
                extra.push(rule.replace("{}", &m));
            }
        }
    }
    if tag_opt != TagOpt::NoTags {
        extra.push("refs/tags/".into());
    }
    if follow_head {
        extra.push("HEAD".into());
    }
    let prefixes = refmap::ref_prefixes(&specs, &extra);

    // FETCH_HEAD is emptied before connecting (git leaves an empty file
    // behind when the fetch fails).
    let fetch_head = repo.git_dir.join("FETCH_HEAD");
    if opts.write_fetch_head && !opts.dry_run && !opts.append {
        std::fs::write(&fetch_head, "").map_err(|e| {
            Error::fatal(messages::cannot_open_fetch_head(
                &fetch_head,
                &rgit_transport_strerror(&e),
            ))
        })?;
    }

    let helper_ctx = HelperContext {
        remote: remote
            .is_configured()
            .then(|| remote.name.to_str_lossy().into_owned()),
        vcs,
        git_dir: Some(repo.git_dir.clone()),
        sink: connect.sink.clone(),
        ..Default::default()
    };
    let mut session = Session::connect_with(&url, connect, "fetch", &helper_ctx)?;
    session.check_server_options(&opts.server_options)?;
    // Promisor remotes the server offers; `--filter=auto` takes their
    // filters.
    let accepted = session.accept_promisor_remotes(&repo.config);
    if let Some(a) = &accepted {
        a.write(&repo.common_dir.join("config"), repo.shared());
    }
    let filter = match opts.filter.as_deref() {
        Some("auto") => accepted.as_ref().and_then(|a| a.auto_filter()),
        f => f.map(str::to_owned),
    };
    // `-o` replaces `remote.<name>.serverOption`.
    let server_options: Vec<String> = if opts.server_options.is_empty() {
        remote
            .server_options
            .iter()
            .map(|o| o.to_str_lossy().into_owned())
            .collect()
    } else {
        opts.server_options.clone()
    };
    // Only object ids to fetch (and no tags to follow): protocol v2 needs
    // no ref list (an empty prefix list would ask for all refs).
    let only_oids = extra.is_empty() && specs.positive().all(|s| s.exact_oid);
    let refs = if only_oids && session.version() == ProtocolVersion::V2 {
        Vec::new()
    } else {
        session.ls_refs(&prefixes, &server_options)?
    };

    // A remote helper that imports lists refs without values: import
    // what is to be fetched (and the tags that could be followed) first.
    let refs = if session.needs_import() {
        import_wanted(&mut session, repo, refs, &specs, tag_opt)?
    } else {
        // A fetching helper learns that tags are followed (also when
        // there is nothing to fetch).
        if tag_opt == TagOpt::Auto {
            session.helper_option("followtags", "true")?;
        }
        refs
    };

    let mut result = FetchResult {
        url: shown_url,
        promisors: accepted
            .as_ref()
            .map(|a| a.local_names())
            .unwrap_or_default(),
        ..FetchResult::default()
    };
    let is_symref = |local: &BString| {
        matches!(
            repo.refs.read_raw(&local.to_str_lossy()),
            Ok(Some(rgit_refs::Target::Symbolic(_)))
        )
    };
    let mut entries =
        refmap::map_refspecs_skipping(&specs, &refs, repo.hash, &mut result.errors, &is_symref)?;
    if cmdline {
        for e in &mut entries {
            e.for_merge = true;
            // A command-line refspec storing into a ref the configured
            // refspecs fill from another remote ref.
            let Some(local) = &e.local else { continue };
            if let Some(usual) = remote.fetch.map_dst(local) {
                if usual != e.remote {
                    result.warnings.push(messages::usually_tracks(
                        local.as_ref(),
                        usual.as_ref(),
                        e.remote.as_ref(),
                    ));
                }
            }
        }
    } else if !merge_refs.is_empty() {
        // `branch.<name>.merge` may be a short name (`two`): it names the
        // remote ref git's lookup rules find for it.
        let names: Vec<&[u8]> = refs
            .iter()
            .filter(|r| r.oid.is_some())
            .map(|r| r.name.as_slice())
            .collect();
        let merge_full: Vec<BString> = merge_refs
            .iter()
            .map(|m| {
                rgit_remote::refspec::find_by_abbrev(m, &names)
                    .map_or_else(|| m.clone(), |n| BString::from(*n))
            })
            .collect();
        for e in &mut entries {
            e.for_merge = merge_full.contains(&e.remote);
        }
        for m in &merge_full {
            if entries.iter().any(|e| &e.remote == m) {
                continue;
            }
            if let Some(oid) = refmap::advertised(&refs, m).and_then(|r| r.oid) {
                entries.push(Entry {
                    remote: m.clone(),
                    oid,
                    local: None,
                    force: false,
                    origin: Origin::Merge,
                    for_merge: true,
                });
            }
        }
    } else if let (Some(first), Some(e)) = (specs.items.first(), entries.first_mut()) {
        if !first.pattern && !first.negative && first.src_matches(&e.remote) {
            e.for_merge = true;
        }
    }
    // Merge candidates come first (in the summary as in FETCH_HEAD).
    let (mut entries, rest): (Vec<Entry>, Vec<Entry>) =
        entries.into_iter().partition(|e| e.for_merge);
    entries.extend(rest);
    let mut entries = refmap::dedup(entries)?;

    // Never move a branch checked out in a worktree (or one a rebase or
    // bisect works on). Without the list from the caller: the current
    // branch of this work tree.
    if !opts.update_head_ok {
        let mut busy = opts.checked_out.clone();
        if busy.is_empty() && !repo.is_bare() {
            if let (Some(cur), Some(wt)) = (repo.current_branch(), &repo.work_tree) {
                busy.push((cur, wt.clone()));
            }
        }
        for e in &entries {
            let Some(local) = &e.local else { continue };
            if let Some((name, wt)) = busy.iter().find(|(b, _)| b.as_bytes() == local.as_slice()) {
                return Err(Error::fatal(messages::refusing_to_fetch_into(name, wt)));
            }
        }
    }

    // Protocol v0/v1: unless the server allows it, objects that are no
    // advertised ref tip (peeled values do not count) cannot be asked for.
    if session.version() != rgit_protocol::ProtocolVersion::V2 {
        let caps = session.capabilities();
        let allowed = caps.contains("allow-tip-sha1-in-want")
            || caps.contains("allow-reachable-sha1-in-want");
        if !allowed {
            let before = entries.len();
            entries.retain(|e| {
                let refused = refmap::advertised(&refs, &e.remote).is_none()
                    && !refs.iter().any(|r| r.oid == Some(e.oid))
                    && !repo.has_object(&e.oid);
                if refused {
                    result
                        .errors
                        .push(messages::unadvertised_object(&e.oid.to_hex()));
                }
                !refused
            });
            result.failed |= entries.len() != before;
        }
    }

    // One `want` per ref whose object is missing, duplicates included
    // (as git sends them); deepening asks for every ref.
    let deepens = opts.deepens();
    let ref_in_want = session.supports_ref_in_want();
    let mut wants: Vec<ObjectId> = Vec::new();
    // A server with `ref-in-want` is asked for refs by name; their objects
    // still count as wanted for tag following below.
    let mut want_refs: Vec<String> = Vec::new();
    let mut by_name: Vec<ObjectId> = Vec::new();
    let mut by_id: Vec<ObjectId> = Vec::new();
    let mut want_ref_set: HashSet<String> = HashSet::new();
    let advertised_names: HashSet<&[u8]> = if ref_in_want {
        refs.iter().map(|r| r.name.as_slice()).collect()
    } else {
        HashSet::new()
    };
    for e in &entries {
        if deepens || opts.refetch || !repo.has_object(&e.oid) {
            wants.push(e.oid);
            if ref_in_want
                && e.remote.starts_with(b"refs/")
                && advertised_names.contains(e.remote.as_slice())
            {
                let name = e.remote.to_str_lossy().into_owned();
                if want_ref_set.insert(name.clone()) {
                    want_refs.push(name);
                }
                by_name.push(e.oid);
            } else {
                by_id.push(e.oid);
            }
        }
    }
    // Everything is here: unless its history is incomplete (objects of a
    // fetch whose refs were rejected), then all of it is asked for.
    // A tip that is already the value of its own destination is complete
    // (the usual no-op fetch); only otherwise all local refs are listed.
    let up_to_date = entries.iter().all(|e| {
        e.local
            .as_ref()
            .is_some_and(|l| repo.resolve(&l.to_str_lossy()) == Some(e.oid))
    });
    // Tips that are here but not complete: not common with the remote.
    let mut incomplete: HashSet<ObjectId> = HashSet::new();
    if wants.is_empty() && !entries.is_empty() {
        let tips: Vec<ObjectId> = entries.iter().map(|e| e.oid).collect();
        // git asks a quiet `rev-list` child whether everything reachable
        // from the tips is here, trees and blobs included (t5502). When
        // every tip is already the value of its destination ref (the usual
        // no-op fetch), `--not --all` excludes all of them and the child
        // can only succeed: it is run only where it shows, in the traces
        // (and when hidden refs may take tips out of `--all`).
        let child_needed = !up_to_date
            || rgit_trace::TRACE.enabled()
            || rgit_trace::trace2::enabled()
            || repo.config.get("transfer.hiderefs").is_some()
            || repo.config.get("fetch.hiderefs").is_some();
        let complete = opts
            .rev_list
            .as_ref()
            .filter(|_| child_needed)
            .and_then(|r| r.run(&connectivity_args(repo), &tips, true))
            .unwrap_or_else(|| {
                let mut complete: HashSet<ObjectId> =
                    repo.list_refs("").into_iter().map(|(_, id)| id).collect();
                let shallow: HashSet<ObjectId> = repo.shallow().into_iter().collect();
                up_to_date || graph::history_complete(&repo.odb, &tips, &mut complete, &shallow)
            });
        if !complete {
            incomplete.extend(tips.iter().copied());
            wants = tips;
        }
    }
    let follow_tags = tag_opt == TagOpt::Auto
        && entries
            .iter()
            .any(|e| e.origin == Origin::Refspec && e.local.is_some());
    // Order (as observed from git): refspec entries, tags pointing at
    // wanted or present objects, opportunistic remote-tracking updates,
    // then tags whose target only arrived with the pack.
    // Local tags, listed once for both rounds of tag following (no ref
    // changes in between).
    let local_tags: HashSet<BString> = if follow_tags {
        repo.list_refs("refs/tags/")
            .into_iter()
            .map(|(name, _)| BString::from(rgit_bstr::to_bytes(&name).into_owned()))
            .collect()
    } else {
        HashSet::new()
    };
    if follow_tags {
        let mut tags = Vec::new();
        add_followed_tags(
            repo,
            &refs,
            &entries,
            &local_tags,
            &mut tags,
            &mut wants,
            false,
        );
        entries.extend(tags);
    }
    if cmdline && !opts.prefetch {
        // `--refmap` replaces the configured refspecs here.
        let map = match &opts.refmap {
            Some(specs) => {
                let mut set = RefspecSet::default();
                for s in specs.iter().filter(|s| !s.is_empty()) {
                    set.items.push(parse_spec(s, repo.hash)?);
                }
                Some(set)
            }
            None => remote.is_configured().then(|| remote.fetch.clone()),
        };
        if let Some(map) = map {
            let extra = refmap::opportunistic(&entries, &map);
            entries.extend(extra);
        }
    }

    let advertised: Vec<ObjectId> = refs
        .iter()
        .filter_map(|r| r.oid)
        .filter(|id| !incomplete.contains(id))
        .collect();
    wants.retain(|w| !by_name.contains(w) || by_id.contains(w));
    let pack_opts = PackOptions {
        no_progress: opts.no_progress,
        meters: opts.meters.clone(),
        include_tag: follow_tags,
        server_options: server_options.clone(),
        unpack_limit: (!opts.keep).then(|| unpack_limit(&repo.config)),
        deepen: opts.deepen,
        deepen_relative: opts.deepen_relative,
        deepen_since: opts.deepen_since,
        deepen_not: opts.deepen_not.clone(),
        tips: opts.negotiation_tips.clone(),
        include: opts.negotiation_include.clone(),
        negotiation,
        want_refs,
        fsck: crate::session::FsckCheck::from_config(
            &repo.config,
            repo.hash,
            crate::messages::INDEX_PACK_FAILED,
        ),
        filter: filter.clone(),
        promisor: opts.promisor.then(String::new),
    };
    let mut packs: Vec<ReceivedPack> = Vec::new();
    // `--refetch`: no negotiation, everything is sent again.
    let haves = (!opts.refetch).then_some(advertised.as_slice());
    if let Some(p) = session.fetch_pack(repo, &wants, haves, &pack_opts, progress)? {
        // Refs asked for by name take the value the server sent with the
        // pack (it may have moved since the refs were listed).
        for (oid, name) in &p.wanted_refs {
            for e in entries
                .iter_mut()
                .filter(|e| e.remote.as_slice() == name.as_slice())
            {
                e.oid = *oid;
            }
        }
        packs.push(p);
    }
    if follow_tags {
        // Tags whose target arrived with the pack; fetch tag objects the
        // server did not include.
        // With --dry-run the first tags were not stored, so this second
        // look lists them once more, as with git.
        let mut more = Vec::new();
        let mut tags = Vec::new();
        let seen: &[Entry] = if opts.dry_run { &[] } else { &entries };
        add_followed_tags(repo, &refs, seen, &local_tags, &mut tags, &mut more, true);
        entries.extend(tags);
        let tag_opts = PackOptions {
            want_refs: Vec::new(),
            deepen: None,
            deepen_relative: false,
            deepen_since: None,
            deepen_not: Vec::new(),
            ..pack_opts.clone()
        };
        if let Some(p) = session.fetch_pack(repo, &more, Some(&advertised), &tag_opts, progress)? {
            packs.push(p);
        }
    }
    let shallow_info = session.take_shallow_info();
    session.close()?;

    let received: std::collections::HashSet<ObjectId> = packs
        .iter()
        .flat_map(|p| p.objects.iter().copied())
        .collect();
    // The shallow boundary: deepening (and --update-shallow) takes the
    // server's word; otherwise refs whose new history the server cut are
    // left out and the boundary stays.
    let current = repo.shallow();
    let mut new_shallow = None;
    if let Some(info) = &shallow_info {
        if deepens || opts.update_shallow {
            new_shallow = Some(shallow::apply(&current, info));
        } else {
            let cut: std::collections::HashSet<ObjectId> = info
                .shallow
                .iter()
                .filter(|id| !current.contains(id))
                .copied()
                .collect();
            if !cut.is_empty() {
                let mut kept = Vec::new();
                for e in entries {
                    if graph::reaches_any(&repo.odb, &e.oid, &received, &cut) {
                        let name = e.local.as_ref().unwrap_or(&e.remote);
                        result
                            .warnings
                            .push(messages::rejected_shallow_root(&name.to_str_lossy()));
                    } else {
                        kept.push(e);
                    }
                }
                entries = kept;
            }
        }
    }
    let boundary: std::collections::HashSet<ObjectId> = match &new_shallow {
        Some(set) => set.iter().copied().collect(),
        None => current.iter().copied().collect(),
    };
    let mut tips: Vec<ObjectId> = entries.iter().map(|e| e.oid).collect();
    // Commits that stop being shallow need their parents now.
    let unshallowed: Vec<ObjectId> = match (&new_shallow, &shallow_info) {
        (Some(_), Some(info)) => info.unshallow.clone(),
        _ => Vec::new(),
    };
    for id in &unshallowed {
        tips.extend(
            graph::commit_info(&repo.odb, id)
                .map(|c| c.parents)
                .unwrap_or_default(),
        );
    }
    // git checks what a non-promisor pack brought with a `rev-list` child
    // (with `--shallow-file` when the boundary moves: checked here then).
    let simple =
        !opts.promisor && !received.is_empty() && new_shallow.is_none() && current.is_empty();
    let child = opts
        .rev_list
        .as_ref()
        .filter(|_| simple)
        .and_then(|r| r.run(&connectivity_args(repo), &tips, false));
    let connected = child.unwrap_or_else(|| {
        graph::check_connected(&repo.odb, &tips, &received, &boundary, opts.promisor).is_ok()
    });
    if !connected {
        for p in &packs {
            p.release();
        }
        // `error:` and exit code 1: git goes on to the next remote.
        result.errors.push(messages::did_not_send_all(&result.url));
        result.failed = true;
        result.lines.clear();
        result.entries.clear();
        return Ok(result);
    }
    if let (Some(set), false) = (&new_shallow, opts.dry_run) {
        shallow::write(&repo.shallow_file(), set, repo.shared())?;
    }

    // `--atomic`: every ref update (prunes included) in one transaction,
    // nothing at all when one of them is refused.
    let mut atomic_failed = false;
    let mut atomic_write_failed = false;
    if opts.atomic && !opts.dry_run {
        let stale = if prune {
            update::stale_refs(repo, &prune_specs, &refs)
        } else {
            Vec::new()
        };
        let decided: Vec<Status> = entries
            .iter()
            .map(|e| update::decide_with(repo, e, opts.force, !opts.no_show_forced_updates))
            .collect();
        atomic_failed = decided.iter().any(Status::is_error);
        let mut updates = Vec::new();
        if !atomic_failed {
            for (name, old) in &stale {
                updates.push(
                    RefUpdate::delete(name.to_str_lossy().into_owned(), repo.hash, Some(*old))
                        .no_deref(true),
                );
            }
            for (e, status) in entries.iter().zip(&decided) {
                if let (Some(local), true) = (&e.local, status.changes_ref()) {
                    updates.push(update::ref_update(
                        local.as_bstr(),
                        e.oid,
                        status,
                        &opts.reflog_action,
                    ));
                }
            }
            if let Err(err) = update::write_all(repo, updates) {
                repo.sink.error(&err.to_string());
                atomic_failed = true;
                atomic_write_failed = true;
            }
        }
        // The summary lists the prunes also when the transaction failed.
        for (name, old) in stale {
            result.lines.push(RefLine {
                remote: None,
                local: Some(name),
                new: old,
                old: Some(old),
                status: Status::Deleted,
            });
        }
        for (e, status) in entries.iter().zip(decided) {
            let status = if atomic_write_failed && status.changes_ref() {
                Status::Failed(Box::new(status))
            } else {
                status
            };
            result.lines.push(RefLine {
                remote: Some(e.remote.clone()),
                local: e.local.clone(),
                new: e.oid,
                old: local_value(repo, e),
                status,
            });
        }
    }

    // Prune first, as git lists deletions first.
    if prune && !(opts.atomic && !opts.dry_run) {
        for (name, old) in update::stale_refs(repo, &prune_specs, &refs) {
            let status = if opts.dry_run {
                Status::Deleted
            } else {
                match update::delete(repo, name.as_bstr(), old) {
                    Ok(()) => Status::Deleted,
                    Err(e) => {
                        result.errors.push(e);
                        result.failed = true;
                        continue;
                    }
                }
            };
            result.lines.push(RefLine {
                remote: None,
                local: Some(name),
                new: old,
                old: Some(old),
                status,
            });
        }
    }

    let one_by_one = if opts.atomic && !opts.dry_run {
        &entries[..0]
    } else {
        &entries[..]
    };
    // Without --atomic: one transaction for all updates, in which single
    // references may fail (see `update::apply_all`).
    let olds: Vec<Option<ObjectId>> = one_by_one.iter().map(|e| local_value(repo, e)).collect();
    let decided: Vec<Status> = one_by_one
        .iter()
        .map(|e| update::decide_with(repo, e, opts.force, !opts.no_show_forced_updates))
        .collect();
    let written: Vec<Status> = if opts.dry_run {
        decided
    } else {
        let mut items = Vec::new();
        let mut slots = Vec::new();
        let mut out: Vec<Option<Status>> = Vec::new();
        for (e, status) in one_by_one.iter().zip(decided) {
            match &e.local {
                Some(local) => {
                    slots.push(out.len());
                    out.push(None);
                    items.push((local.clone(), e.oid, status));
                }
                None => out.push(Some(status)),
            }
        }
        for (slot, status) in
            slots
                .into_iter()
                .zip(update::apply_all(repo, items, &opts.reflog_action))
        {
            out[slot] = Some(status);
        }
        out.into_iter()
            .map(|s| s.unwrap_or(Status::UpToDate))
            .collect()
    };
    for ((e, old), status) in one_by_one.iter().zip(olds).zip(written) {
        result.lines.push(RefLine {
            remote: Some(e.remote.clone()),
            local: e.local.clone(),
            new: e.oid,
            old,
            status,
        });
    }

    if follow_head && !opts.dry_run {
        result.head_warning = update_remote_head(repo, remote, &refs, &head_mode);
    }

    if opts.write_fetch_head && !opts.dry_run && !atomic_failed {
        let path = repo.git_dir.join("FETCH_HEAD");
        // Only commits can be merged: a ref to a tree or blob (or a tag
        // of one) is `not-for-merge` even when named on the command line.
        let mut listed = entries.clone();
        for e in listed.iter_mut().filter(|e| e.for_merge) {
            let peeled = graph::peel(&repo.odb, &e.oid);
            let kind = peeled.and_then(|p| repo.odb.header(&p).ok().flatten().map(|h| h.kind));
            if kind.is_some_and(|k| k != rgit_object::ObjectKind::Commit) {
                e.for_merge = false;
            }
        }
        let text = display::fetch_head(&result.url, &listed);
        let written = if opts.append {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .and_then(|mut f| f.write_all(&rgit_bstr::to_bytes(&text)))
        } else {
            std::fs::write(&path, rgit_bstr::to_bytes(&text))
        };
        written.map_err(|e| {
            Error::fatal(messages::cannot_open_fetch_head(
                &path,
                &rgit_transport_strerror(&e),
            ))
        })?;
    }
    for p in &packs {
        p.release();
    }
    result.entries = entries;
    if let Ok(mut late) = repo.late_errors.lock() {
        result.late_errors.append(&mut late);
    }
    Ok(result)
}

/// The current value of the local ref `e` updates.
/// `--prefetch` (fetch-options.adoc): destinations move from `refs/<x>` to
/// `refs/prefetch/<x>` (other destinations get the prefix as they are);
/// refspecs for tags and without a destination are dropped, negative ones
/// stay.
/// Import the refs `specs` select (and, unless tags are off, the remote's
/// tags that do not exist here) through the remote helper, and return
/// `refs` with their values; refs whose value is still unknown are
/// dropped.
fn import_wanted(
    session: &mut Session,
    repo: &LocalRepo,
    mut refs: Vec<RemoteRef>,
    specs: &RefspecSet,
    tag_opt: TagOpt,
) -> Result<Vec<RemoteRef>> {
    let mut ignored = Vec::new();
    let mut names: Vec<Vec<u8>> = refmap::map_refspecs(specs, &refs, repo.hash, &mut ignored)?
        .into_iter()
        .map(|e| e.remote.to_vec())
        .collect();
    if tag_opt != TagOpt::NoTags {
        for r in &refs {
            let name = r.name.as_slice();
            if name.starts_with(b"refs/tags/")
                && !names.iter().any(|n| n == name)
                && repo.resolve(&name.to_str_lossy()).is_none()
            {
                names.push(name.to_vec());
            }
        }
    }
    if tag_opt == TagOpt::Auto {
        session.helper_option("followtags", "true")?;
    }
    session.import_refs(repo, &mut refs, &names)?;
    let null = ObjectId::null(session.object_format());
    refs.retain(|r| r.oid != Some(null));
    Ok(refs)
}

fn prefetch_specs(specs: &RefspecSet, hash: HashKind) -> Result<RefspecSet> {
    let mut out = RefspecSet::default();
    for r in &specs.items {
        if r.negative {
            out.items.push(r.clone());
            continue;
        }
        if r.src.starts_with(b"refs/tags/") {
            continue;
        }
        // Without a destination nothing would be stored: dropped.
        if let Some(d) = &r.dst {
            let rest = d.strip_prefix(b"refs/").unwrap_or(d);
            let spec = format!(
                "{}{}:refs/prefetch/{}",
                if r.force { "+" } else { "" },
                r.src.to_str_lossy(),
                rest.to_str_lossy()
            );
            out.items.push(parse_spec(&spec, hash)?);
        }
    }
    Ok(out)
}

fn local_value(repo: &LocalRepo, e: &Entry) -> Option<ObjectId> {
    repo.resolve(&e.local.as_ref()?.to_str_lossy())
}

fn rgit_transport_strerror(e: &std::io::Error) -> String {
    rgit_fs::messages::strerror(e)
}

/// Add tags of `refs` that point into the fetched history: tags missing
/// locally (not in `local_tags`) whose (peeled) target is wanted or
/// present. With `after_pack` only targets present locally count (the pack
/// has arrived). Tag objects that are not present are added to `wants`.
/// Tags already in `seen` are skipped; new entries go to `out`.
fn add_followed_tags(
    repo: &LocalRepo,
    refs: &[RemoteRef],
    seen: &[Entry],
    local_tags: &HashSet<BString>,
    out: &mut Vec<Entry>,
    wants: &mut Vec<ObjectId>,
    after_pack: bool,
) {
    // A tag counts as seen when an entry stores into it, or fetches it
    // without storing it under another name.
    let mut seen_names: HashSet<&[u8]> = HashSet::new();
    for e in seen {
        if let Some(l) = &e.local {
            seen_names.insert(l.as_slice());
        }
        if e.local.as_ref().is_none_or(|l| l == &e.remote) {
            seen_names.insert(e.remote.as_slice());
        }
    }
    let wanted: HashSet<ObjectId> = if after_pack {
        HashSet::new()
    } else {
        wants.iter().copied().collect()
    };
    for r in refs {
        let Some(oid) = r.oid else { continue };
        if !r.name.starts_with(b"refs/tags/") || r.name.ends_with(b"^{}") {
            continue;
        }
        if seen_names.contains(r.name.as_slice()) || local_tags.contains(r.name.as_bstr()) {
            continue;
        }
        let peeled = r.peeled.unwrap_or(oid);
        let reachable = repo.has_object(&peeled) || wanted.contains(&peeled);
        if !reachable {
            continue;
        }
        out.push(Entry {
            remote: r.name.clone().into(),
            oid,
            local: Some(r.name.clone().into()),
            force: false,
            origin: Origin::FollowedTag,
            for_merge: false,
        });
        if !repo.has_object(&oid) {
            wants.push(oid);
        }
    }
}

/// `refs/remotes/<name>/HEAD` against the remote's `HEAD`
/// (config/fetch.adoc, `followRemoteHEAD`): `create` (the default) makes
/// it when missing, `always` also moves it, `warn` and
/// `warn-if-not-<branch>` leave it and return the warning to print.
fn update_remote_head(
    repo: &LocalRepo,
    remote: &Remote,
    refs: &[RemoteRef],
    mode: &str,
) -> Option<HeadWarning> {
    let target = refmap::advertised(refs, b"HEAD").and_then(|h| h.symref_target.clone())?;
    let local = remote.fetch.map_src(&target)?;
    let local = local.to_str_lossy().into_owned();
    let name = remote.name.to_str_lossy();
    // A mirror refspec maps the remote's branches onto ours: the remote
    // HEAD becomes our HEAD, when that names no commit yet (or always).
    if local.as_bytes() == target.as_slice() {
        if repo.resolve(&local).is_some() && (mode == "always" || repo.resolve("HEAD").is_none()) {
            let _ = update::write(
                repo,
                RefUpdate::symref_update("HEAD", local, None)
                    .no_deref(true)
                    .message("fetch"),
            );
        }
        return None;
    }
    // Only into the remote's own namespace.
    let prefix = format!("refs/remotes/{name}/");
    let short = local.strip_prefix(&prefix)?.to_owned();
    repo.resolve(&local)?;
    let head = format!("{prefix}HEAD");
    let current = match repo.refs.read_raw(&head) {
        Ok(None) => None,
        Ok(Some(t)) => Some(t),
        Err(_) => return None,
    };
    let Some(current) = current else {
        let _ = update::write(repo, RefUpdate::symref_create(head, local).message("fetch"));
        return None;
    };
    let ours = match &current {
        rgit_refs::Target::Symbolic(t) => {
            let t = t.to_string();
            if t == local {
                if mode == "create" {
                    // git still prepares a create-only transaction for it,
                    // which the `reference-transaction` hook sees as
                    // "preparing" before the existing ref refuses it.
                    let _ =
                        update::write(repo, RefUpdate::symref_create(head, local).message("fetch"));
                }
                return None;
            }
            Some(t)
        }
        rgit_refs::Target::Object(_) => None,
    };
    if mode == "always" {
        let _ = update::write(
            repo,
            RefUpdate::symref_update(head, local, None)
                .no_deref(true)
                .message("fetch"),
        );
        return None;
    }
    let warn_unless = mode.strip_prefix("warn-if-not-");
    if mode != "warn" && warn_unless.is_none() {
        return None;
    }
    if warn_unless == Some(short.as_str()) {
        return None;
    }
    let text = match (ours, &current) {
        (Some(t), _) => {
            let t = t.strip_prefix(&prefix).unwrap_or(&t).to_owned();
            messages::remote_head_differs(&name, &short, &t)
        }
        (None, rgit_refs::Target::Object(oid)) => {
            messages::remote_head_detached(&name, &short, &oid.to_hex())
        }
        (None, _) => return None,
    };
    Some(HeadWarning {
        text,
        remote: name.into_owned(),
        branch: short,
    })
}

/// The `followRemoteHEAD=warn` message and what the advice names.
#[derive(Debug, Clone, Default)]
pub struct HeadWarning {
    /// The warning (standard output).
    pub text: String,
    /// The remote's name.
    pub remote: String,
    /// The branch the remote's `HEAD` points to.
    pub branch: String,
}
