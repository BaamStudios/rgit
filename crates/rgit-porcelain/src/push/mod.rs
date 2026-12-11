// SPDX-License-Identifier: MIT
//! The core of a push (`git push`, `git send-pack`): matching refspecs
//! against local and remote refs, the client-side checks and leases, the
//! `receive-pack` exchange with the pack, the server's status report and
//! the remote-tracking refs that follow it.
//!
//! - [`matching`]: refspec expansion against local and remote refs.
//! - [`send`]: connection, commands, pack and status report.
//! - [`messages`]: the texts of the errors.
//!
//! Rendering the status table and the advice is the caller's.

pub mod helper;
pub mod matching;
pub mod messages;
pub mod send;
pub mod submodules;

use std::collections::HashSet;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::{Commit, ObjectKind, Tag};
use rgit_odb::ObjectDatabase;
use rgit_pack::write::WriteOptions;
use rgit_refs::RefUpdate;
use rgit_remote::{BranchConfig, PushDefault, Remote, Remotes};

/// What happened to one ref. The numbers git prints for the rejections
/// (`atomic push failed for ref ... status: <n>`) are [`Status::code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// To be sent.
    None,
    /// Updated (`ok` from the server, or nothing to send in a dry run).
    Ok,
    /// The remote ref already has the value.
    UpToDate,
    /// Not a fast-forward.
    RejectNonFf,
    /// A tag that exists on the remote.
    RejectAlreadyExists,
    /// The remote ref has an object that is not here.
    RejectFetchFirst,
    /// The update needs force (the old or new value is not a commit).
    RejectNeedsForce,
    /// `--force-with-lease`: the remote ref is not at the expected value.
    RejectStale,
    /// `--force-if-includes`: the remote-tracking tip was never part of
    /// the local branch.
    RejectRemoteUpdated,
    /// The server refused it (`ng`).
    RemoteReject,
    /// The server did not report on it.
    RemoteFailure,
    /// Not sent: another ref of an `--atomic` push was rejected.
    AtomicFailed,
}

impl Status {
    /// Whether the ref was not updated as asked.
    pub fn is_error(self) -> bool {
        !matches!(self, Status::None | Status::Ok | Status::UpToDate)
    }

    /// git's number for the status (as observed with `--atomic`).
    pub fn code(self) -> u32 {
        match self {
            Status::None => 0,
            Status::Ok => 1,
            Status::RejectNonFf => 2,
            Status::RejectAlreadyExists => 3,
            Status::RejectFetchFirst => 5,
            Status::RejectNeedsForce => 6,
            Status::RejectStale => 7,
            Status::RejectRemoteUpdated => 9,
            Status::UpToDate => 10,
            Status::RemoteReject => 11,
            Status::RemoteFailure => 12,
            Status::AtomicFailed => 13,
        }
    }
}

/// One remote ref the push touches.
#[derive(Debug, Clone)]
pub struct PushRef {
    /// Full remote ref name.
    pub dst: String,
    /// Its value on the server; `None` if it does not exist.
    pub old: Option<ObjectId>,
    /// The value to set; `None` deletes.
    pub new: Option<ObjectId>,
    /// The local source as named: a full ref name, `HEAD` or an object
    /// name.
    pub src: Option<String>,
    /// The update may be forced (`+`, `--force` or a lease).
    pub force: bool,
    /// The outcome.
    pub status: Status,
    /// A forced update that is not a fast-forward.
    pub forced_update: bool,
    /// The server's reason for `ng`.
    pub remote_msg: Option<String>,
    /// `force` comes from a matching `--force-with-lease` only.
    pub lease_forced: bool,
}

/// Object lookups for the checks.
pub struct Objects<'a> {
    /// The objects.
    pub odb: &'a ObjectDatabase,
    /// Their hash algorithm.
    pub hash: HashKind,
}

impl Objects<'_> {
    /// The type of an object, if it is here.
    pub fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.odb.header(id).ok().flatten().map(|h| h.kind)
    }

    /// Follow tags to the first non-tag object.
    fn peel(&self, id: &ObjectId) -> Option<(ObjectId, ObjectKind)> {
        let mut cur = *id;
        for _ in 0..64 {
            let raw = self.odb.read(&cur).ok()??;
            if raw.kind != ObjectKind::Tag {
                return Some((cur, raw.kind));
            }
            cur = Tag::parse(self.hash, &raw.data).ok()?.object().ok()?;
        }
        None
    }

    /// Whether commit `anc` is reachable from commit `desc`.
    fn is_ancestor(&self, anc: &ObjectId, desc: &ObjectId) -> bool {
        let mut seen = HashSet::new();
        let mut todo = vec![*desc];
        while let Some(c) = todo.pop() {
            if c == *anc {
                return true;
            }
            if !seen.insert(c) {
                continue;
            }
            let Ok(Some(raw)) = self.odb.read(&c) else {
                continue;
            };
            if let Ok(commit) = Commit::parse(self.hash, &raw.data) {
                todo.extend(commit.parents().unwrap_or_default());
            }
        }
        false
    }

    /// The shortest unique abbreviation, at least 7 digits.
    pub fn abbrev(&self, id: &ObjectId) -> String {
        let hex = id.to_hex();
        for len in 7..hex.len() {
            let Ok(p) = rgit_hash::Prefix::from_hex(self.hash, &hex.as_bytes()[..len]) else {
                break;
            };
            if !matches!(
                self.odb.resolve_prefix(&p),
                Ok(rgit_odb::PrefixMatch::Ambiguous(_))
            ) {
                return hex[..len].to_owned();
            }
        }
        hex
    }
}

/// The client-side checks (`git-push.adoc`, "PUSH RULES"): up to date,
/// creations and deletions, tags, fast-forwards.
pub fn check_refs(refs: &mut [PushRef], objects: &Objects<'_>) {
    for r in refs.iter_mut().filter(|r| r.status == Status::None) {
        let (Some(old), Some(new)) = (r.old, r.new) else {
            continue;
        };
        if old == new {
            r.status = Status::UpToDate;
            continue;
        }
        let have_old = objects.odb.contains(&old);
        // An old value that is not here is not read: in a partial clone
        // that would fetch it from the promisor remote.
        let commits = match have_old.then(|| (objects.peel(&old), objects.peel(&new))) {
            Some((Some((o, ObjectKind::Commit)), Some((n, ObjectKind::Commit)))) => Some((o, n)),
            _ => None,
        };
        let ff = have_old && commits.is_some_and(|(o, n)| objects.is_ancestor(&o, &n));
        if r.force {
            r.forced_update |= !ff;
        } else if r.dst.starts_with("refs/tags/") {
            r.status = Status::RejectAlreadyExists;
        } else if !have_old {
            r.status = Status::RejectFetchFirst;
        } else if commits.is_none() {
            r.status = Status::RejectNeedsForce;
        } else if !ff {
            r.status = Status::RejectNonFf;
        }
    }
}

/// Take the server's report into the list. A report line answers the
/// first command for its ref (several updates of one ref: the later ones
/// get none). With `report-status-v2` one command can get several `ok`
/// lines whose options name what was really updated (a `proc-receive`
/// hook rewriting `refs/for/<branch>`): each becomes its own entry, in
/// report order after the command, with the reported name and values.
pub fn apply_report(list: &mut Vec<PushRef>, reports: &[rgit_protocol::push::RefReport]) {
    let mut answered: Vec<String> = Vec::new();
    let mut out = Vec::with_capacity(list.len());
    for mut r in list.drain(..) {
        if r.status != Status::None {
            out.push(r);
            continue;
        }
        let first = !answered.contains(&r.dst);
        answered.push(r.dst.clone());
        let lines: Vec<_> = if first {
            reports.iter().filter(|x| x.name == r.dst).collect()
        } else {
            Vec::new()
        };
        let Some((head, rest)) = lines.split_first() else {
            r.status = Status::RemoteFailure;
            out.push(r);
            continue;
        };
        let template = r.clone();
        apply_report_line(&mut r, head);
        out.push(r);
        for x in rest {
            let mut extra = template.clone();
            apply_report_line(&mut extra, x);
            out.push(extra);
        }
    }
    *list = out;
}

/// One report line for `r`: its status and the `report-status-v2`
/// options. With options the summary shows the reported values; the
/// update counts as forced only when the server says so.
pub fn apply_report_line(r: &mut PushRef, x: &rgit_protocol::push::RefReport) {
    if let Some(e) = &x.error {
        r.status = Status::RemoteReject;
        r.remote_msg = Some(e.clone()).filter(|m| !m.is_empty());
        return;
    }
    r.status = Status::Ok;
    let o = &x.options;
    if !o.any() {
        return;
    }
    if let Some(name) = &o.refname {
        r.dst = name.clone();
    }
    if let Some(old) = o.old_oid {
        r.old = Some(old).filter(|id| !id.is_null());
    }
    if let Some(new) = o.new_oid {
        r.new = Some(new).filter(|id| !id.is_null());
    }
    r.forced_update = o.forced_update;
}

/// How a push reaches the server ([`connect`]).
pub enum Opened {
    /// A connection to `receive-pack` (start the exchange with
    /// [`send::start`]).
    Pack(Box<dyn rgit_transport::Connection>),
    /// A remote helper without `connect` (`list for-push`, `push` /
    /// `export`); also a dumb HTTP server, pushed to through
    /// `remote-http` as git does.
    Helper(Box<rgit_transport::helper::Helper>),
}

/// Open the way to `url` for a push: the transport or remote helper for
/// it, the `protocol.allow` check, then the connection made with the
/// options `options` returns (called after the check, so that its errors
/// come in git's order).
///
/// # Errors
///
/// No transport for the URL, a protocol that is not allowed, a failed
/// connection; git's message.
pub fn connect(
    url: &str,
    settings: &rgit_transport::Settings<'_>,
    ctx: &rgit_transport::helper::HelperContext,
    options: impl FnOnce() -> Result<rgit_transport::ConnectOptions, String>,
) -> Result<Opened, String> {
    use rgit_transport::helper::{Helper, HelperSpec, Target};
    let mut transport =
        match rgit_http::target_for(url, settings, ctx).map_err(|e| e.to_string())? {
            Some(Target::Transport(t)) => t,
            Some(Target::Helper(h)) => {
                rgit_remote::check_allowed(
                    rgit_fetch::protocol_name(url).as_bytes(),
                    settings.config,
                    settings.env,
                )
                .map_err(|e| e.to_string())?;
                options()?;
                return Ok(Opened::Helper(h));
            }
            None => return Err(messages::transport_not_supported(url)),
        };
    rgit_remote::check_allowed(
        rgit_fetch::protocol_name(url).as_bytes(),
        settings.config,
        settings.env,
    )
    .map_err(|e| e.to_string())?;
    let opts = options()?;
    match transport.connect(&opts) {
        Ok(c) => Ok(Opened::Pack(c)),
        Err(e) => {
            if transport.take_dumb().is_none() {
                return Err(e.to_string());
            }
            let spec = HelperSpec {
                name: url
                    .split("://")
                    .next()
                    .unwrap_or("http")
                    .to_ascii_lowercase(),
                remote: ctx.remote.clone().unwrap_or_else(|| url.to_string()),
                url: url.to_string(),
            };
            Helper::start(
                spec,
                &ctx.clone().with_env(settings.env),
                &settings.base_env,
            )
            .map(|h| Opened::Helper(Box::new(h)))
            .map_err(|e| e.to_string())
        }
    }
}

/// What a lease (`--force-with-lease`) expects of a remote ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// The value of our remote-tracking ref for it (absent: none).
    Tracking,
    /// This value (`None`: the ref must not exist).
    Value(Option<ObjectId>),
}

/// The leases of a push.
#[derive(Debug, Clone, Copy, Default)]
pub struct Leases<'a> {
    /// `--force-with-lease=<ref>[:<expect>]`, in command-line order.
    pub named: &'a [(String, Expect)],
    /// `--force-with-lease` without a value: every ref not named.
    pub all: bool,
    /// `--force-if-includes`.
    pub if_includes: bool,
}

/// `--force-with-lease`: a ref under a lease is forced when the server
/// still has the expected value and rejected as stale otherwise;
/// `--force-if-includes` also wants the remote-tracking tip a lease takes
/// as expectation to be part of the local ref's history or of its reflog
/// (`integrated(src, new, tip)`). `--force` and `+<refspec>` override
/// leases, and refs that are up to date stay so. `tracking(dst)` is our
/// remote-tracking ref's value for the remote ref `dst`.
pub fn apply_leases(
    list: &mut [PushRef],
    leases: &Leases<'_>,
    tracking: &dyn Fn(&str) -> Option<ObjectId>,
    integrated: &dyn Fn(Option<&str>, ObjectId, &ObjectId) -> bool,
) {
    if leases.named.is_empty() && !leases.all {
        return;
    }
    for r in list.iter_mut() {
        if r.status != Status::None || (r.old.is_some() && r.old == r.new) {
            continue;
        }
        let named = leases.named.iter().find(|(name, _)| {
            !name.is_empty()
                && rgit_remote::refspec::refname_match(name.as_bytes(), r.dst.as_bytes())
        });
        let expect = match named {
            Some((_, e)) => *e,
            None if leases.all => Expect::Tracking,
            None => continue,
        };
        // Forcing a ref under a lease is reported as a forced update
        // even when it fast-forwards.
        if r.force {
            r.forced_update = true;
            continue;
        }
        let (expected, from_tracking) = match expect {
            Expect::Value(v) => (v, false),
            Expect::Tracking => (tracking(&r.dst), true),
        };
        if r.old != expected {
            r.status = Status::RejectStale;
            continue;
        }
        if from_tracking && leases.if_includes {
            if let (Some(tip), Some(new)) = (expected, r.new) {
                if !integrated(r.src.as_deref(), new, &tip) {
                    r.status = Status::RejectRemoteUpdated;
                    continue;
                }
            }
        }
        // A remote helper does not see the lease (git sends it as
        // `option cas`, which the HTTP helper does not take).
        r.lease_forced = !r.force;
        r.force = true;
    }
}

/// Whether `tip` is reachable from `new` or from one of `reflog` (the
/// entries of the reflog of the local ref pushed), for
/// `--force-if-includes`.
pub fn integrated(
    odb: &ObjectDatabase,
    reflog: &[ObjectId],
    new: ObjectId,
    tip: &ObjectId,
) -> bool {
    rgit_fetch::graph::is_ancestor(odb, tip, &new)
        || reflog
            .iter()
            .rev()
            .any(|e| rgit_fetch::graph::is_ancestor(odb, tip, e))
}

/// The update of the remote-tracking ref of `remote` that follows the
/// pushed ref `r` (only for [`Status::Ok`] and [`Status::UpToDate`]), with
/// the reflog message of a push. `exists` says whether a ref exists (a
/// deletion of a missing remote-tracking ref is skipped). Returns the
/// remote-tracking ref's name and the update.
pub fn tracking_update(
    remote: &Remote,
    r: &PushRef,
    hash: HashKind,
    exists: impl FnOnce(&str) -> bool,
) -> Option<(String, RefUpdate)> {
    if !matches!(r.status, Status::Ok | Status::UpToDate) {
        return None;
    }
    let tracking = remote.fetch.map_src(r.dst.as_bytes())?.to_string();
    let update = match r.new {
        Some(new) => RefUpdate::update(&tracking, new, None),
        None => {
            if !exists(&tracking) {
                return None;
            }
            RefUpdate::delete(&tracking, hash, None)
        }
    }
    .message(messages::REFLOG_MESSAGE);
    Some((tracking, update))
}

/// A compression level of `pack.compression` and the like: `-1` is the
/// default (`None`), 0 to 9 a level.
///
/// # Errors
///
/// Any other value, with git's message.
pub fn compression_level(level: i64) -> Result<Option<u32>, String> {
    match level {
        -1 => Ok(None),
        0..=9 => Ok(Some(level as u32)),
        _ => Err(messages::bad_compression(level)),
    }
}

/// The pack settings from configuration: `pack.window`, `pack.depth`,
/// `pack.windowMemory`, `pack.threads`, `pack.compression` (else
/// `core.compression`) and `core.bigFileThreshold`.
///
/// # Errors
///
/// A value that is not valid, with git's message.
pub fn pack_options(config: &ConfigSet) -> Result<WriteOptions, String> {
    let mut compression = None;
    for key in ["pack.compression", "core.compression"] {
        if let Ok(Some(v)) = config.int(key) {
            compression = compression_level(v)?;
            break;
        }
    }
    let mut opts = WriteOptions {
        compression,
        ..WriteOptions::default()
    };
    let int = |key: &str, wide: bool| -> Result<Option<i64>, String> {
        let v = if wide {
            config.int64(key)
        } else {
            config.int(key)
        };
        v.map_err(|e| e.to_string())
    };
    if let Some(v) = int("pack.window", false)? {
        opts.window = v.max(0) as usize;
    }
    if let Some(v) = int("pack.depth", false)? {
        opts.max_depth = v.max(0) as u32;
    }
    if let Some(v) = int("pack.windowmemory", true)? {
        opts.window_memory = v.max(0) as u64;
    }
    if let Some(v) = int("pack.threads", false)? {
        opts.threads = v.max(0) as usize;
    }
    if let Some(v) = config
        .ulong("core.bigfilethreshold")
        .map_err(|e| e.to_string())?
    {
        opts.big_file_threshold = v;
    }
    Ok(opts)
}

/// The refspec `push.default` stands for when nothing else says what to
/// push.
///
/// # Errors
///
/// git's message when `push.default` gives nothing to push.
pub fn default_refspec(
    mode: PushDefault,
    remotes: &Remotes,
    remote: &str,
    branch: Option<&BranchConfig>,
    auto_setup: bool,
    set_upstream: &mut bool,
) -> Result<String, String> {
    if mode == PushDefault::Nothing {
        return Err(messages::PUSH_DEFAULT_NOTHING.to_owned());
    }
    if mode == PushDefault::Matching {
        return Ok(":".to_owned());
    }
    let Some(b) = branch else {
        return Err(messages::detached(remote));
    };
    let name = b.name.to_string();
    let current = format!("refs/heads/{name}:refs/heads/{name}");
    if mode == PushDefault::Current {
        return Ok(current);
    }
    // Without any remote in the configuration the one pushed to is the
    // default too.
    let fetch_remote = if b.remote.is_none() && remotes.names().next().is_none() {
        remote.into()
    } else {
        remotes.default_remote_name(b.remote.as_ref().map(|r| r.as_ref()))
    };
    let triangular = fetch_remote != remote;
    if triangular {
        return if mode == PushDefault::Upstream {
            Err(messages::not_upstream_remote(remote, &name))
        } else {
            Ok(current)
        };
    }
    if b.merge.is_empty() || b.remote.is_none() {
        if auto_setup {
            *set_upstream = true;
            return Ok(current);
        }
        return Err(messages::no_upstream(&name, remote));
    }
    if b.merge.len() > 1 {
        return Err(messages::multiple_upstreams(&name));
    }
    let merge = b.merge[0].to_string();
    if mode == PushDefault::Simple && merge != format!("refs/heads/{name}") {
        let short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        return Err(messages::upstream_mismatch(remote, short));
    }
    Ok(format!("refs/heads/{name}:{merge}"))
}

/// `--follow-tags` (`push.followTags`): annotated tags of `local_refs`
/// that the remote (`remote`, its advertisement) does not have and that
/// point into the history being pushed (the new values of `list`) join
/// `list`.
pub fn follow_tags(
    list: &mut Vec<PushRef>,
    local_refs: &[(String, ObjectId)],
    remote: &[rgit_protocol::push::AdvertisedRef],
    objects: &Objects<'_>,
) {
    let odb = objects.odb;
    let pushed: Vec<ObjectId> = list.iter().filter_map(|r| r.new).collect();
    if pushed.is_empty() {
        return;
    }
    for (name, oid) in local_refs {
        if !name.starts_with("refs/tags/")
            || objects.kind(oid) != Some(ObjectKind::Tag)
            || remote.iter().any(|r| r.name == *name)
            || list.iter().any(|r| r.dst == *name)
        {
            continue;
        }
        let Some(target) = rgit_fetch::graph::peel(odb, oid) else {
            continue;
        };
        if !pushed
            .iter()
            .any(|tip| rgit_fetch::graph::is_ancestor(odb, &target, tip))
        {
            continue;
        }
        list.push(PushRef {
            dst: name.clone(),
            old: None,
            new: Some(*oid),
            src: Some(name.clone()),
            force: false,
            status: Status::None,
            forced_update: false,
            lease_forced: false,
            remote_msg: None,
        });
    }
}

/// The standard input of the `pre-push` hook (githooks(5)): one line
/// `<local ref> <local id> <remote ref> <remote id>` per ref of `list`
/// still to be updated (`(delete)` and the null id `null` for a
/// deletion). Its arguments are the remote's name (the URL for a remote
/// given as a URL) and the URL.
pub fn pre_push_input(list: &[PushRef], null: ObjectId) -> String {
    let mut input = String::new();
    for r in list.iter().filter(|r| r.status == Status::None) {
        let src = match (&r.new, &r.src) {
            (None, _) => "(delete)",
            (Some(_), Some(s)) => s.as_str(),
            (Some(_), None) => r.dst.as_str(),
        };
        input.push_str(&format!(
            "{src} {} {} {}\n",
            r.new.unwrap_or(null).to_hex(),
            r.dst,
            r.old.unwrap_or(null).to_hex()
        ));
    }
    input
}
