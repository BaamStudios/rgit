// SPDX-License-Identifier: MIT
//! The values of atoms for one reference, and expanding a parsed format
//! (opening atoms `%(if)` and `%(align)`, quoting, colours).

use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;

use bstr::ByteSlice;
use rgit_config::ConfigSet;
use rgit_date::{DateContext, DateMode};
use rgit_hash::ObjectId;
use rgit_object::{Commit, ObjectKind, SignatureRef, Tag};
use rgit_progress::callback::Sink;
use rgit_refs::files::FilesStore;
use rgit_refs::{RefStore, Target};
use rgit_remote::{BranchConfig, PushDefault, Remotes};
use rgit_repo::Setup;
use rgit_revwalk::walk::{CommitInfo, CommitSource, Walk, WalkOptions};

use super::RefObjects;
use super::format::{
    Abbrev, Atom, Contents, IfCond, Kind, NameMod, PersonPart, Piece, Position, RemoteMod, SigPart,
    TrailerOpts, Who,
};
use super::messages as msg;
use crate::pretty::Mailmap;
use crate::signature::Check;
use crate::{Error, Result};

/// Quoting of atom values (`--shell`, `--perl`, `--python`, `--tcl`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quote {
    /// As they are.
    #[default]
    None,
    /// `--shell`: in single quotes.
    Shell,
    /// `--perl`: a Perl string.
    Perl,
    /// `--python`: a Python string.
    Python,
    /// `--tcl`: a Tcl string.
    Tcl,
}

/// A listed reference.
#[derive(Clone, Debug)]
pub struct RefItem {
    /// The full name (`refs/heads/main`).
    pub name: String,
    /// The object it points to (resolved for a symbolic reference).
    pub oid: ObjectId,
    /// The target of a symbolic reference.
    pub symref: Option<String>,
    /// What the object peels to, when the reference store knows it
    /// (`packed-refs`): spares reading a tag.
    pub peeled: Option<ObjectId>,
}

/// The value of an atom: bytes, and a number for atoms that sort
/// numerically.
#[derive(Clone, Debug, Default)]
pub struct Value {
    /// The text the atom expands to.
    pub bytes: Vec<u8>,
    /// The number it sorts by (sizes, dates), if it sorts numerically.
    pub num: Option<u64>,
}

impl Value {
    /// A value that sorts by its bytes.
    pub fn text(b: impl Into<Vec<u8>>) -> Value {
        Value {
            bytes: b.into(),
            num: None,
        }
    }

    fn number(n: u64) -> Value {
        Value {
            bytes: n.to_string().into_bytes(),
            num: Some(n),
        }
    }

    fn empty() -> Value {
        Value::default()
    }

    /// Compares for sorting: numbers as numbers, everything else by bytes.
    pub fn compare(&self, other: &Value, icase: bool) -> Ordering {
        match (self.num, other.num) {
            (Some(a), Some(b)) => a.cmp(&b),
            _ if icase => self
                .bytes
                .to_ascii_lowercase()
                .cmp(&other.bytes.to_ascii_lowercase()),
            _ => self.bytes.cmp(&other.bytes),
        }
    }
}

/// What the engine asks its caller: revisions, `%(describe)` and
/// `%(signature)`. Called rarely (once per `<committish>`, per described
/// or signed object), so a trait object.
pub trait RefHooks {
    /// The object revision `name` stands for, quietly (`<committish>` of
    /// `%(ahead-behind:...)` and `%(is-base:...)`, `mailmap.blob`).
    fn resolve(&self, name: &str) -> Option<ObjectId>;

    /// `git describe` of `id` with the options of the atom (`--tags`,
    /// `--abbrev=<n>`, `--match=<glob>`, `--exclude=<glob>`), without the
    /// line feed; empty when it cannot be described (the default).
    fn describe(&self, store: &FilesStore, id: &ObjectId, args: &[String]) -> Vec<u8> {
        let _ = (store, id, args);
        Vec::new()
    }

    /// For every commit of `tips` how many commits are reachable from it
    /// and not from `base` and the reverse, from one shared walk; `None`
    /// (the default) when that is not possible: the counts are taken per
    /// reference then.
    fn ahead_behind_many(&self, base: &ObjectId, tips: &[ObjectId]) -> Option<Vec<(usize, usize)>> {
        let _ = (base, tips);
        None
    }

    /// The signature check of the raw `commit` object (of hash algorithm
    /// `hash`) for `%(signature)` with the settings of `config` (an unsigned commit gives
    /// [`Check::default`]); `None` (the default) leaves the atom empty.
    ///
    /// # Errors
    /// What ends the listing: an invalid `gpg.format`, ...
    /// `$HOME`, for `~/` in `mailmap.file` (default: none).
    fn home_dir(&self) -> Option<std::path::PathBuf> {
        None
    }

    fn verify_signature(
        &self,
        config: &ConfigSet,
        hash: rgit_hash::HashKind,
        commit: &[u8],
    ) -> Option<Result<Check>> {
        let _ = (config, hash, commit);
        None
    }
}

/// Repository parts that `upstream`, `push`, `ahead-behind`,
/// `worktreepath`, `HEAD` and `:mailmap` need.
#[derive(Clone, Copy)]
pub struct RepoParts<'a> {
    /// Where the repository is.
    pub setup: &'a Setup,
    /// Its configuration.
    pub config: &'a ConfigSet,
    /// Revisions, `%(describe)`, `%(signature)`.
    pub hooks: &'a dyn RefHooks,
}

/// An object as read from the database.
struct Loaded {
    id: ObjectId,
    kind: ObjectKind,
    data: Vec<u8>,
}

/// Where a walk along annotated tags ends.
enum Walked {
    Full(std::rc::Rc<Loaded>),
    Head(ObjectId, ObjectKind),
}

/// What one reference's atoms read, loaded at most once.
#[derive(Default)]
pub struct ItemCache {
    object: OnceCell<Option<std::rc::Rc<Loaded>>>,
    peeled: OnceCell<Option<std::rc::Rc<Loaded>>>,
    /// The signature checks of the item's commits (`%(signature)`).
    signatures: RefCell<Vec<(ObjectId, std::rc::Rc<Check>)>>,
}

/// Evaluates atoms over the references of one repository.
///
/// Messages git prints while it goes on (`error: object ... is a tree,
/// not a commit`) go to [`Env::sink`]; what ends the listing is an
/// [`Error`].
pub struct Env<'a, O: RefObjects + ?Sized> {
    /// The objects.
    pub objects: &'a O,
    /// The references.
    pub store: &'a FilesStore,
    /// What repository-dependent atoms need; without it they are empty.
    pub repo: Option<RepoParts<'a>>,
    /// Whether `%(color:...)` prints colours.
    pub color: bool,
    /// How values at the top level are quoted.
    pub quote: Quote,
    /// Where diagnostics go.
    pub sink: Sink,
    /// Dates of `%(<who>date)` (the time zone, "now" for relative dates).
    pub date_ctx: DateContext,
    head: OnceCell<Option<Target>>,
    abbrev: OnceCell<usize>,
    mailmap: OnceCell<Mailmap>,
    worktrees: OnceCell<HashMap<String, String>>,
    remotes: OnceCell<Option<Remotes>>,
    bases: HashMap<String, ObjectId>,
    /// `%(ahead-behind:<name>)` of each listed commit, counted together
    /// ([`Env::choose_bases`]).
    ahead_behind: HashMap<String, HashMap<ObjectId, (usize, usize)>>,
    /// `%(is-base:<name>)`: the commit of each name and the reference
    /// chosen for it ([`Env::choose_bases`]).
    is_bases: HashMap<String, ObjectId>,
    is_base_of: HashMap<String, String>,
    /// References whose non-commit object was reported already.
    reported: std::cell::RefCell<std::collections::HashSet<String>>,
    /// The type each object was first known as while peeling tags (the
    /// `type` a tag claims for its target): a later tag that claims
    /// another type for the same object is broken.
    claimed: RefCell<HashMap<ObjectId, ObjectKind>>,
    /// Missing commits reported already while counting.
    missing_reported: RefCell<Vec<ObjectId>>,
}

impl<'a, O: RefObjects + ?Sized> Env<'a, O> {
    /// An evaluator over `objects` and `store` without the repository
    /// parts, colours, quoting, `describe` or signature checks; dates in
    /// UTC as of `now` = 0 (set [`Env::date_ctx`] for local dates).
    pub fn new(objects: &'a O, store: &'a FilesStore) -> Env<'a, O> {
        Env {
            objects,
            store,
            repo: None,
            color: false,
            quote: Quote::None,
            sink: Sink::discard(),
            date_ctx: DateContext::utc(0),
            head: OnceCell::new(),
            abbrev: OnceCell::new(),
            mailmap: OnceCell::new(),
            worktrees: OnceCell::new(),
            remotes: OnceCell::new(),
            bases: HashMap::new(),
            ahead_behind: HashMap::new(),
            is_bases: HashMap::new(),
            is_base_of: HashMap::new(),
            reported: Default::default(),
            claimed: Default::default(),
            missing_reported: RefCell::default(),
        }
    }

    /// Resolves what the atoms refer to (the `<committish>` of
    /// `%(ahead-behind:...)`), and rejects atoms rgit does not support.
    pub fn prepare<'p>(&mut self, atoms: impl IntoIterator<Item = &'p Atom>) -> Result<()> {
        for atom in atoms {
            match &atom.kind {
                Kind::AheadBehind(name) if !self.bases.contains_key(name) => {
                    let id = self.base_commit(name)?;
                    self.bases.insert(name.clone(), id);
                }
                Kind::IsBase(name) if !self.is_bases.contains_key(name) => {
                    let id = self.base_commit(name)?;
                    self.is_bases.insert(name.clone(), id);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The commit `name` (of `%(ahead-behind:<name>)`, `%(is-base:<name>)`)
    /// stands for; anything else is fatal.
    fn base_commit(&self, name: &str) -> Result<ObjectId> {
        let id = self
            .repo
            .and_then(|r| r.hooks.resolve(name))
            .and_then(|id| self.objects.peel(&id))
            .ok_or_else(|| Error::fatal(msg::failed_to_find(name)))?;
        match self.objects.kind(&id) {
            Some(ObjectKind::Commit) => Ok(id),
            Some(k) => {
                self.sink.error(&msg::not_a_commit(&id.to_hex(), k.name()));
                Err(Error::fatal(msg::failed_to_find(name)))
            }
            None => Err(Error::fatal(msg::failed_to_find(name))),
        }
    }

    /// `HEAD` of the current work tree.
    fn head(&self) -> Option<&Target> {
        self.head
            .get_or_init(|| match self.repo {
                Some(r) => {
                    let text = rgit_refs::read_head_text(&r.setup.git_dir).ok()?;
                    let text = text.trim_end();
                    match text.strip_prefix("ref: ") {
                        Some(name) => Some(Target::Symbolic(name.to_owned())),
                        None => ObjectId::from_hex(self.objects.hash(), text.as_bytes())
                            .ok()
                            .map(Target::Object),
                    }
                }
                None => self.store.read_raw("HEAD").ok().flatten(),
            })
            .as_ref()
    }

    /// The error for a tag whose target is gone: git names the object when
    /// the reference came with a peeled value (a packed reference), and
    /// calls the tag bad otherwise.
    fn missing_target(&self, it: &RefItem, next: &ObjectId) -> Error {
        if it.peeled.is_some() {
            Error::fatal(msg::missing_object(&next.to_hex(), &it.name))
        } else {
            Error::fatal(msg::BAD_TAG.to_owned())
        }
    }

    fn missing(&self, it: &RefItem) -> Error {
        Error::fatal(msg::missing_object(&it.oid.to_hex(), &it.name))
    }

    fn load(&self, id: &ObjectId) -> Option<std::rc::Rc<Loaded>> {
        let (kind, data) = self.objects.read(id)?;
        Some(std::rc::Rc::new(Loaded {
            id: *id,
            kind,
            data,
        }))
    }

    fn load_scattered(&self, id: &ObjectId) -> Option<std::rc::Rc<Loaded>> {
        let (kind, data) = self.objects.read_scattered(id)?;
        Some(std::rc::Rc::new(Loaded {
            id: *id,
            kind,
            data,
        }))
    }

    /// The object of `it` (`deref`: what its annotated tag points to, or
    /// `None` when it is not a tag).
    fn object(
        &self,
        it: &RefItem,
        cache: &ItemCache,
        deref: bool,
    ) -> Result<Option<std::rc::Rc<Loaded>>> {
        let main = cache
            .object
            .get_or_init(|| self.load(&it.oid))
            .clone()
            .ok_or_else(|| self.missing(it))?;
        if !deref {
            return Ok(Some(main));
        }
        if main.kind != ObjectKind::Tag {
            return Ok(None);
        }
        if let Some(p) = cache.peeled.get() {
            return Ok(p.clone());
        }
        match self.walk_tags(it, main, false)? {
            Walked::Full(cur) => {
                let _ = cache.peeled.set(Some(cur.clone()));
                Ok(Some(cur))
            }
            Walked::Head(..) => unreachable!("full walk"),
        }
    }

    /// The id and type of what the annotated tag of `it` points to
    /// (`None` when `it` is no tag), without reading the target's contents
    /// (`%(*objectname)`, `%(*objecttype)`). The tags themselves are read
    /// and checked as by [`Env::object`]; the target is checked by its
    /// header alone.
    fn peeled_head(
        &self,
        it: &RefItem,
        cache: &ItemCache,
    ) -> Result<Option<(ObjectId, ObjectKind)>> {
        if let Some(p) = cache.peeled.get() {
            return Ok(p.as_ref().map(|l| (l.id, l.kind)));
        }
        let main = cache
            .object
            .get_or_init(|| self.load(&it.oid))
            .clone()
            .ok_or_else(|| self.missing(it))?;
        if main.kind != ObjectKind::Tag {
            return Ok(None);
        }
        Ok(Some(match self.walk_tags(it, main, true)? {
            Walked::Head(id, kind) => (id, kind),
            Walked::Full(l) => (l.id, l.kind),
        }))
    }

    /// Follows the tags from `main` to the object they point to. With
    /// `head_only` the final target is checked by its header and not read.
    fn walk_tags(
        &self,
        it: &RefItem,
        main: std::rc::Rc<Loaded>,
        head_only: bool,
    ) -> Result<Walked> {
        let mut cur = main;
        for _ in 0..64 {
            if cur.kind != ObjectKind::Tag {
                break;
            }
            let tag = Tag::parse(self.objects.hash(), &cur.data).map_err(|_| self.missing(it))?;
            let (Ok(next), Ok(claimed)) = (tag.object(), tag.target_kind()) else {
                return Err(self.missing(it));
            };
            let known = *self.claimed.borrow_mut().entry(next).or_insert(claimed);
            if known != claimed {
                let hex = next.to_hex();
                self.sink.error(&msg::object_type_mismatch(
                    &hex,
                    known.name(),
                    claimed.name(),
                ));
                self.sink
                    .error(&msg::bad_tag_pointer(&hex, &cur.id.to_hex()));
                return Err(Error::fatal(msg::parse_object_buffer_failed(
                    &cur.id.to_hex(),
                    &it.name,
                )));
            }
            if head_only && claimed != ObjectKind::Tag {
                let kind = self
                    .objects
                    .kind_scattered(&next)
                    .ok_or_else(|| self.missing_target(it, &next))?;
                if kind != claimed {
                    return Err(self.wrong_kind(&next, claimed, kind));
                }
                return Ok(Walked::Head(next, kind));
            }
            let loaded = self
                .load_scattered(&next)
                .ok_or_else(|| self.missing_target(it, &next))?;
            if loaded.kind != claimed {
                return Err(self.wrong_kind(&next, claimed, loaded.kind));
            }
            cur = loaded;
        }
        Ok(Walked::Full(cur))
    }

    /// The error for a tag whose target is not of the type the tag claims.
    fn wrong_kind(&self, next: &ObjectId, claimed: ObjectKind, actual: ObjectKind) -> Error {
        self.sink.error(
            &msg::not_a_commit(&next.to_hex(), claimed.name())
                .replace(", not a commit", &format!(", not a {}", actual.name())),
        );
        Error::fatal(msg::BAD_TAG.to_owned())
    }

    /// The default abbreviation length (`core.abbrev`, else from the
    /// number of objects).
    fn default_abbrev(&self) -> usize {
        *self.abbrev.get_or_init(|| {
            let hex_len = self.objects.hash().hex_len();
            if let Some(cfg) = self.repo.map(|r| r.config) {
                if let Ok(Some(v)) = cfg.string("core.abbrev") {
                    let v = v.to_string();
                    if v.eq_ignore_ascii_case("no") {
                        return hex_len;
                    }
                    if let Ok(n) = v.parse::<usize>() {
                        return n.clamp(4, hex_len);
                    }
                }
            }
            let count = self.objects.approximate_count().max(1) as u64;
            let bits = 64 - count.leading_zeros() as usize;
            bits.div_ceil(2).max(7).min(hex_len)
        })
    }

    fn abbrev(&self, id: &ObjectId, a: Abbrev) -> Vec<u8> {
        match a {
            Abbrev::Full => id.to_hex().into_bytes(),
            Abbrev::Default => self.objects.abbrev(id, self.default_abbrev()).into_bytes(),
            Abbrev::Len(n) => self.objects.abbrev(id, n).into_bytes(),
        }
    }

    /// The value of `atom` for `it`.
    pub fn value(&self, atom: &Atom, it: &RefItem, cache: &ItemCache) -> Result<Value> {
        let deref = atom.deref;
        let name_value = |name: &str, m: NameMod| {
            let mut v = rgit_bstr::to_bytes(&self.shorten(name, m)).into_owned();
            if deref {
                v.extend_from_slice(b"^{}");
            }
            Value::text(v)
        };
        match &atom.kind {
            Kind::Refname(m) => return Ok(name_value(&it.name, *m)),
            Kind::Symref(m) => {
                return Ok(match &it.symref {
                    Some(t) => name_value(t, *m),
                    None if deref => Value::text(b"^{}".to_vec()),
                    None => Value::empty(),
                });
            }
            Kind::Upstream(m) => return Ok(self.upstream(it, *m, false)),
            Kind::Push(m) => return Ok(self.upstream(it, *m, true)),
            Kind::Head => {
                // `branch --format` names a detached `HEAD` "(HEAD detached
                // at ...)", which no reference name can start with.
                let is_head = match self.head() {
                    Some(Target::Symbolic(t)) => *t == it.name,
                    Some(Target::Object(_)) => it.name.starts_with('('),
                    None => false,
                };
                return Ok(Value::text(if is_head { "*" } else { " " }));
            }
            Kind::Color(seq) => {
                return Ok(if self.color {
                    Value::text(seq.as_bytes().to_vec())
                } else {
                    Value::empty()
                });
            }
            Kind::AheadBehind(name) => {
                let Some(base) = self.bases.get(name) else {
                    return Ok(Value::empty());
                };
                if let Some(&(ahead, behind)) =
                    self.ahead_behind.get(name).and_then(|m| m.get(&it.oid))
                {
                    return Ok(Value::text(format!("{ahead} {behind}")));
                }
                let Some(tip) = self.objects.peel(&it.oid) else {
                    return Ok(Value::empty());
                };
                match self.objects.kind(&tip) {
                    Some(ObjectKind::Commit) => {}
                    Some(k) => {
                        if self.reported.borrow_mut().insert(it.name.clone()) {
                            self.sink
                                .error(&msg::not_a_commit(&it.oid.to_hex(), k.name()));
                        }
                        return Ok(Value::empty());
                    }
                    None => return Ok(Value::empty()),
                }
                if let Some(&(ahead, behind)) =
                    self.ahead_behind.get(name).and_then(|m| m.get(&tip))
                {
                    return Ok(Value::text(format!("{ahead} {behind}")));
                }
                let ahead = self.count_only(&tip, base);
                let behind = self.count_only(base, &tip);
                return Ok(Value::text(format!("{ahead} {behind}")));
            }
            Kind::IsBase(name) => {
                return Ok(match self.is_base_of.get(name) {
                    Some(r) if *r == it.name => Value::text(format!("({name})")),
                    _ => Value::empty(),
                });
            }
            Kind::Worktreepath => {
                return Ok(Value::text(
                    self.worktrees()
                        .get(&it.name)
                        .cloned()
                        .unwrap_or_default()
                        .into_bytes(),
                ));
            }
            Kind::Align { .. } | Kind::If(_) | Kind::Then | Kind::Else | Kind::End | Kind::Rest => {
                return Ok(Value::empty());
            }
            Kind::Objectname(a) if !deref => return Ok(Value::text(self.abbrev(&it.oid, *a))),
            // The type alone needs no contents (the default format).
            Kind::Objecttype if !deref && cache.object.get().is_none() => {
                if let Some(kind) = self.objects.kind(&it.oid) {
                    return Ok(Value::text(kind.name()));
                }
            }
            _ => {}
        }
        let numeric = matches!(
            &atom.kind,
            Kind::Objectsize { .. }
                | Kind::Raw { size: true }
                | Kind::Contents(Contents::Size)
                | Kind::Person(_, PersonPart::Date(None))
        );
        let none = || {
            Ok(if numeric {
                Value {
                    bytes: Vec::new(),
                    num: Some(0),
                }
            } else {
                Value::empty()
            })
        };
        if deref && matches!(&atom.kind, Kind::Objectname(_) | Kind::Objecttype) {
            let Some((id, kind)) = self.peeled_head(it, cache)? else {
                return none();
            };
            return Ok(match &atom.kind {
                Kind::Objectname(a) => Value::text(self.abbrev(&id, *a)),
                _ => Value::text(kind.name()),
            });
        }
        let Some(obj) = self.object(it, cache, deref)? else {
            return none();
        };
        let hash = self.objects.hash();
        let v = match &atom.kind {
            Kind::Objectname(a) => Value::text(self.abbrev(&obj.id, *a)),
            Kind::Objecttype => Value::text(obj.kind.name()),
            Kind::Objectsize { disk: false } => Value::number(obj.data.len() as u64),
            Kind::Objectsize { disk: true } => Value::number(self.objects.disk_size(&obj.id)),
            Kind::Deltabase => Value::text(self.objects.delta_base(&obj.id).to_hex()),
            Kind::Raw { size: false } => Value::text(obj.data.clone()),
            Kind::Raw { size: true } => Value::number(obj.data.len() as u64),
            Kind::Signature(part) => {
                if obj.kind != ObjectKind::Commit {
                    return none();
                }
                let Some(r) = self.repo else {
                    return none();
                };
                let cached = cache
                    .signatures
                    .borrow()
                    .iter()
                    .find(|(id, _)| *id == obj.id)
                    .map(|(_, c)| c.clone());
                let c = match cached {
                    Some(c) => c,
                    None => {
                        let Some(c) = r.hooks.verify_signature(r.config, hash, &obj.data) else {
                            return none();
                        };
                        let c = std::rc::Rc::new(c?);
                        cache.signatures.borrow_mut().push((obj.id, c.clone()));
                        c
                    }
                };
                let text =
                    |v: &Option<String>| Value::text(v.clone().unwrap_or_default().into_bytes());
                match part {
                    SigPart::Output => Value::text(c.output.clone()),
                    SigPart::Grade => Value::text(vec![c.result]),
                    SigPart::Signer => text(&c.signer),
                    SigPart::Key => text(&c.key),
                    SigPart::Fingerprint => text(&c.fingerprint),
                    SigPart::PrimaryKeyFingerprint => text(&c.primary_key_fingerprint),
                    SigPart::TrustLevel => Value::text(c.trust.name()),
                }
            }
            Kind::Tree(_) | Kind::Parent(_) | Kind::Numparent => {
                if obj.kind != ObjectKind::Commit {
                    return none();
                }
                let c = Commit::parse(hash, &obj.data).map_err(|_| self.missing(it))?;
                match &atom.kind {
                    Kind::Tree(a) => match c.tree() {
                        Ok(t) => Value::text(self.abbrev(&t, *a)),
                        Err(_) => Value::empty(),
                    },
                    Kind::Parent(a) => {
                        let parents = c.parents().unwrap_or_default();
                        let mut out = Vec::new();
                        for (i, p) in parents.iter().enumerate() {
                            if i > 0 {
                                out.push(b' ');
                            }
                            out.extend_from_slice(&self.abbrev(p, *a));
                        }
                        Value::text(out)
                    }
                    _ => Value::number(c.parents().map_or(0, |p| p.len() as u64)),
                }
            }
            Kind::Describe(args) => match self.repo {
                Some(r) => Value::text(r.hooks.describe(self.store, &obj.id, args)),
                None => Value::empty(),
            },
            Kind::Object | Kind::Type | Kind::Tag => {
                if obj.kind != ObjectKind::Tag {
                    return none();
                }
                let t = Tag::parse(hash, &obj.data).map_err(|_| self.missing(it))?;
                let header = match &atom.kind {
                    Kind::Object => "object",
                    Kind::Type => "type",
                    _ => "tag",
                };
                Value::text(
                    t.headers()
                        .iter()
                        .find(|h| h.name == header.as_bytes())
                        .map(|h| h.value.clone())
                        .unwrap_or_default(),
                )
            }
            Kind::Person(who, part) => self.person(&obj, *who, part)?.unwrap_or_else(|| {
                if numeric {
                    Value {
                        bytes: Vec::new(),
                        num: Some(0),
                    }
                } else {
                    Value::empty()
                }
            }),
            Kind::Subject { sanitize } => {
                let Some(m) = message(&obj, hash) else {
                    return none();
                };
                let parts = MessageParts::new(&m);
                let s = parts.subject();
                Value::text(if *sanitize { sanitize_subject(&s) } else { s })
            }
            Kind::Body => {
                let Some(m) = message(&obj, hash) else {
                    return none();
                };
                Value::text(MessageParts::new(&m).body_with_signature().to_vec())
            }
            Kind::Contents(c) => {
                let Some(m) = message(&obj, hash) else {
                    return none();
                };
                let parts = MessageParts::new(&m);
                match c {
                    Contents::All => Value::text(parts.contents().to_vec()),
                    Contents::Subject => Value::text(parts.subject()),
                    Contents::Body => Value::text(parts.body().to_vec()),
                    Contents::Signature => Value::text(parts.signature().to_vec()),
                    Contents::Size => Value::number(parts.contents().len() as u64),
                    Contents::Lines(n) => Value::text(parts.lines(*n)),
                    Contents::Trailers(opts) => Value::text(self.trailers(parts.text(), opts)),
                }
            }
            _ => Value::empty(),
        };
        Ok(v)
    }

    fn person(&self, obj: &Loaded, who: Who, part: &PersonPart) -> Result<Option<Value>> {
        let hash = self.objects.hash();
        let (raw, sig): (Option<Vec<u8>>, Option<OwnedSig>) = match (obj.kind, who) {
            (ObjectKind::Commit, Who::Author | Who::Committer | Who::Creator) => {
                let Ok(c) = Commit::parse(hash, &obj.data) else {
                    return Ok(None);
                };
                let (raw, sig) = if who == Who::Author {
                    (c.author_raw(), c.author())
                } else {
                    (c.committer_raw(), c.committer())
                };
                (raw.map(<[u8]>::to_vec), sig.as_ref().map(OwnedSig::from))
            }
            (ObjectKind::Tag, Who::Tagger | Who::Creator) => {
                let Ok(t) = Tag::parse(hash, &obj.data) else {
                    return Ok(None);
                };
                (
                    t.tagger_raw().map(<[u8]>::to_vec),
                    t.tagger().as_ref().map(OwnedSig::from),
                )
            }
            _ => return Ok(None),
        };
        let Some(raw) = raw else {
            return Ok(None);
        };
        Ok(Some(match part {
            PersonPart::Whole => Value::text(raw),
            PersonPart::Nothing => Value::empty(),
            PersonPart::Name { mailmap } => {
                let Some(sig) = sig else {
                    return Ok(Some(Value::empty()));
                };
                let (name, _) = self.mapped(&sig, *mailmap);
                Value::text(name)
            }
            PersonPart::Email {
                mailmap,
                trim,
                localpart,
            } => {
                let Some(sig) = sig else {
                    return Ok(Some(Value::empty()));
                };
                let (_, email) = self.mapped(&sig, *mailmap);
                if *localpart {
                    let end = email.iter().position(|&b| b == b'@').unwrap_or(email.len());
                    Value::text(email[..end].to_vec())
                } else if *trim {
                    Value::text(email)
                } else {
                    let mut v = b"<".to_vec();
                    v.extend_from_slice(&email);
                    v.push(b'>');
                    Value::text(v)
                }
            }
            PersonPart::Date(mode) => {
                let Some((secs, tz)) = sig.and_then(|s| s.time) else {
                    return Ok(Some(Value {
                        bytes: Vec::new(),
                        num: mode.is_none().then_some(0),
                    }));
                };
                let default = DateMode::default();
                let text = rgit_date::show_date(
                    secs,
                    tz,
                    mode.as_ref().unwrap_or(&default),
                    &self.date_ctx,
                )
                .unwrap_or_default();
                Value {
                    bytes: text.into_bytes(),
                    num: mode.is_none().then_some(secs),
                }
            }
        }))
    }

    fn mapped(&self, sig: &OwnedSig, mailmap: bool) -> (Vec<u8>, Vec<u8>) {
        if !mailmap {
            return (sig.name.clone(), sig.email.clone());
        }
        let mm = self.mailmap.get_or_init(|| self.load_mailmap());
        let (n, e) = mm.map(&sig.name, &sig.email);
        (n.to_vec(), e.to_vec())
    }

    /// `.mailmap` in the work tree, `mailmap.blob` (default
    /// `HEAD:.mailmap` in a bare repository), `mailmap.file`.
    fn load_mailmap(&self) -> Mailmap {
        let mut mm = Mailmap::default();
        let Some(r) = self.repo else {
            return mm;
        };
        if let Some(top) = &r.setup.work_tree {
            let path = r.setup.cwd.join(top).join(".mailmap");
            if let Ok(meta) = path.symlink_metadata()
                && meta.is_file()
                && let Ok(text) = std::fs::read(&path)
            {
                mm.add(&text);
            }
        }
        let blob = match r.config.string("mailmap.blob") {
            Ok(Some(v)) => Some(v.to_string()),
            _ if r.setup.work_tree.is_none() => Some("HEAD:.mailmap".to_owned()),
            _ => None,
        };
        if let Some(spec) = blob
            && let Some(id) = r.hooks.resolve(&spec)
            && let Some((ObjectKind::Blob, data)) = self.objects.read(&id)
        {
            mm.add(&data);
        }
        if let Ok(Some(file)) = r.config.string("mailmap.file") {
            let file = file.to_string();
            let path = match file.strip_prefix("~/") {
                Some(rest) => r
                    .hooks
                    .home_dir()
                    .map(|h| h.join(rest))
                    .unwrap_or_else(|| file.clone().into()),
                None => file.into(),
            };
            if let Ok(text) = std::fs::read(path) {
                mm.add(&text);
            }
        }
        mm
    }

    /// `%(trailers)`: the trailer block of `text`.
    fn trailers(&self, text: &[u8], opts: &TrailerOpts) -> Vec<u8> {
        let conf = self
            .repo
            .and_then(|r| rgit_trailer::Config::from_config(r.config).ok())
            .map(|(c, _)| c)
            .unwrap_or_default();
        let parse_opts = rgit_trailer::ParseOptions {
            comment: b"#",
            divider: false,
        };
        let info = rgit_trailer::parse(text, &conf, &parse_opts);
        if !info.found {
            return Vec::new();
        }
        if !opts.formatted {
            // The block as written, without the empty lines after it.
            let block = &text[info.start..info.end.min(text.len())];
            let Some(last) = block.iter().rposition(|b| !b.is_ascii_whitespace()) else {
                return Vec::new();
            };
            let end = block[last..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(block.len(), |nl| last + nl + 1);
            return block[..end].to_vec();
        }
        let only = opts.only.unwrap_or(!opts.keys.is_empty());
        let mut pieces: Vec<Vec<u8>> = Vec::new();
        for line in &info.lines {
            match line {
                rgit_trailer::Line::Trailer(t) => {
                    if !opts.keys.is_empty()
                        && !opts.keys.iter().any(|k| k.eq_ignore_ascii_case(&t.token))
                    {
                        continue;
                    }
                    let value = if opts.unfold {
                        rgit_trailer::unfold_value(&t.value)
                    } else {
                        t.value.to_vec()
                    };
                    let mut p = Vec::new();
                    if !opts.valueonly {
                        p.extend_from_slice(&t.token);
                    }
                    if !opts.keyonly && !opts.valueonly {
                        p.extend_from_slice(opts.kv_separator.as_deref().unwrap_or(b": "));
                    }
                    if !opts.keyonly {
                        p.extend_from_slice(&value);
                    }
                    pieces.push(p);
                }
                rgit_trailer::Line::Other(raw) => {
                    if !only {
                        let raw: &[u8] = raw;
                        pieces.push(if opts.separator.is_some() {
                            raw.trim_end().to_vec()
                        } else {
                            raw.to_vec()
                        });
                    }
                }
            }
        }
        match &opts.separator {
            Some(sep) => pieces.join(sep.as_slice()),
            None => {
                let mut out = Vec::new();
                for p in pieces {
                    out.extend_from_slice(&p);
                    out.push(b'\n');
                }
                out
            }
        }
    }

    fn remotes(&self) -> Option<&Remotes> {
        self.remotes
            .get_or_init(|| self.repo.and_then(|r| Remotes::from_config(r.config).ok()))
            .as_ref()
    }

    /// `%(upstream...)` and `%(push...)`.
    fn upstream(&self, it: &RefItem, m: RemoteMod, push: bool) -> Value {
        let (Some(r), Some(short)) = (self.repo, it.name.strip_prefix("refs/heads/")) else {
            return Value::empty();
        };
        let Ok(b) = BranchConfig::from_config(r.config, &rgit_bstr::to_bytes(short)) else {
            return Value::empty();
        };
        let Some(remotes) = self.remotes() else {
            return Value::empty();
        };
        let git_dir = Some(r.setup.git_dir.as_path());
        let push_default = PushDefault::from_config(r.config).unwrap_or_default();
        let target = if push {
            rgit_remote::push_ref(remotes, git_dir, Some(&b), push_default).ok()
        } else {
            rgit_remote::upstream_ref(remotes, git_dir, Some(&b)).ok()
        };
        let target = target.map(|t| rgit_bstr::from_vec(t.into()));
        match m {
            RemoteMod::Name(nm) => match target {
                Some(t) => Value::text(rgit_bstr::to_bytes(&self.shorten(&t, nm)).into_owned()),
                None => Value::empty(),
            },
            RemoteMod::RemoteName => {
                if push {
                    Value::text(Self::push_remote_name(remotes, &b).unwrap_or_default())
                } else if b.merge.is_empty() {
                    Value::empty()
                } else {
                    Value::text(b.remote.clone().map(|r| r.to_vec()).unwrap_or_default())
                }
            }
            RemoteMod::RemoteRef => {
                if push {
                    Value::text(self.push_remote_ref(remotes, &b))
                } else if b.remote.is_some() {
                    Value::text(b.merge.first().map(|m| m.to_vec()).unwrap_or_default())
                } else {
                    Value::empty()
                }
            }
            RemoteMod::Track { brackets } => {
                let Some(t) = target else {
                    return Value::empty();
                };
                let text = match self.track_counts(it, &t) {
                    None => msg::GONE.to_owned(),
                    Some((0, 0)) => return Value::empty(),
                    Some((a, 0)) => msg::ahead(a),
                    Some((0, b)) => msg::behind(b),
                    Some((a, b)) => msg::ahead_behind(a, b),
                };
                Value::text(if brackets { format!("[{text}]") } else { text })
            }
            RemoteMod::TrackShort => {
                let Some(t) = target else {
                    return Value::empty();
                };
                Value::text(match self.track_counts(it, &t) {
                    None => "",
                    Some((0, 0)) => "=",
                    Some((_, 0)) => ">",
                    Some((0, _)) => "<",
                    Some(_) => "<>",
                })
            }
        }
    }

    /// The explicitly configured push remote of a branch:
    /// `branch.<name>.pushRemote`, `remote.pushDefault`,
    /// `branch.<name>.remote` (no `origin` fallback).
    fn push_remote_name(remotes: &Remotes, b: &BranchConfig) -> Option<Vec<u8>> {
        b.push_remote
            .as_ref()
            .map(|r| r.to_vec())
            .or_else(|| remotes.push_default().map(|r| r.to_vec()))
            .or_else(|| b.remote.as_ref().map(|r| r.to_vec()))
    }

    /// The destination ref on the push remote (`%(push:remoteref)`): only
    /// known from `remote.<name>.push` refspecs.
    fn push_remote_ref(&self, remotes: &Remotes, b: &BranchConfig) -> Vec<u8> {
        let (Some(r), Some(name)) = (self.repo, Self::push_remote_name(remotes, b)) else {
            return Vec::new();
        };
        let Ok(remote) = remotes.get(&name, Some(r.setup.git_dir.as_path())) else {
            return Vec::new();
        };
        if remote.push.is_empty() {
            return Vec::new();
        }
        remote
            .push
            .map_src(&b.full_name())
            .map(|d| d.to_vec())
            .unwrap_or_default()
    }

    /// Commits `it` is ahead of and behind `upstream`; `None` when the
    /// upstream ref does not exist.
    fn track_counts(&self, it: &RefItem, upstream: &str) -> Option<(usize, usize)> {
        let up = match self.store.read_raw(upstream) {
            Ok(Some(Target::Object(o))) => o,
            Ok(Some(Target::Symbolic(_))) => self.store.resolve_oid(upstream).ok().flatten()?,
            _ => return None,
        };
        let ahead = self.count_only(&it.oid, &up);
        let behind = self.count_only(&up, &it.oid);
        Some((ahead, behind))
    }

    /// Branch refs checked out in a work tree, with the work tree's path.
    fn worktrees(&self) -> &HashMap<String, String> {
        self.worktrees.get_or_init(|| {
            let mut map = HashMap::new();
            let Some(r) = self.repo else {
                return map;
            };
            let common = &r.setup.common_dir;
            // Absolute, without `.` components and doubled separators.
            let abs = |p: &std::path::Path| {
                rgit_fs::path::to_slash(
                    r.setup
                        .cwd
                        .join(p)
                        .components()
                        .collect::<std::path::PathBuf>(),
                )
                .to_string_lossy()
                .into_owned()
            };
            let head_of = |dir: &std::path::Path| {
                rgit_refs::read_head_text(dir)
                    .ok()
                    .and_then(|t| t.trim_end().strip_prefix("ref: ").map(str::to_owned))
            };
            let bare = r.config.bool("core.bare").ok().flatten().unwrap_or(false);
            if bare {
                // A bare repository is its own main worktree.
                if let Some(head) = head_of(common) {
                    map.insert(head, abs(common));
                }
            } else {
                let main = if r.setup.git_dir == *common {
                    r.setup.work_tree.clone()
                } else {
                    None
                }
                .map(|w| r.setup.cwd.join(w))
                .or_else(|| common.parent().map(|p| p.to_path_buf()));
                if let (Some(main), Some(head)) = (main, head_of(common)) {
                    map.insert(head, abs(&main));
                }
            }
            if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
                for e in entries.flatten() {
                    let dir = e.path();
                    let Some(head) = head_of(&dir) else { continue };
                    let Ok(gitdir) = std::fs::read_to_string(dir.join("gitdir")) else {
                        continue;
                    };
                    let path = std::path::PathBuf::from(gitdir.trim_end());
                    if let Some(wt) = path.parent() {
                        map.entry(head).or_insert_with(|| abs(wt));
                    }
                }
            }
            map
        })
    }

    fn shorten(&self, name: &str, m: NameMod) -> String {
        match m {
            NameMod::Full => name.to_owned(),
            NameMod::Short => self.shorten_unambiguous(name),
            NameMod::Lstrip(n) => lstrip(name, n),
            NameMod::Rstrip(n) => rstrip(name, n),
        }
    }

    /// The shortest name that still resolves to `name` with git's lookup
    /// rules (`refname:short`); with `core.warnAmbiguousRefs` off, only
    /// the rule the name came from must not match another ref first.
    fn shorten_unambiguous(&self, name: &str) -> String {
        const RULES: [(&str, &str); 6] = [
            ("", ""),
            ("refs/", ""),
            ("refs/tags/", ""),
            ("refs/heads/", ""),
            ("refs/remotes/", ""),
            ("refs/remotes/", "/HEAD"),
        ];
        let strict = self
            .repo
            .and_then(|r| r.config.bool("core.warnambiguousrefs").ok().flatten())
            .unwrap_or(true);
        for i in (1..RULES.len()).rev() {
            let (pre, suf) = RULES[i];
            let Some(short) = name
                .strip_prefix(pre)
                .and_then(|s| s.strip_suffix(suf))
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let rules_to_check = if strict { RULES.len() } else { i };
            let ambiguous = RULES[..rules_to_check]
                .iter()
                .enumerate()
                .any(|(j, (p, s))| {
                    if j == i {
                        return false;
                    }
                    let candidate = format!("{p}{short}{s}");
                    candidate != name && matches!(self.store.read_raw(&candidate), Ok(Some(_)))
                });
            if !ambiguous {
                return short.to_owned();
            }
        }
        name.to_owned()
    }

    /// Expands `pieces` for one reference.
    pub fn render(
        &self,
        pieces: &[Piece],
        it: &RefItem,
        cache: &ItemCache,
        reset_at_eol: bool,
    ) -> Result<Vec<u8>> {
        let mut stack: Vec<Frame> = vec![Frame {
            kind: FrameKind::Base,
            buf: Vec::new(),
        }];
        for p in pieces {
            match p {
                Piece::Lit(b) => stack.last_mut().expect("base").buf.extend_from_slice(b),
                Piece::Atom(a) => match &a.kind {
                    Kind::Align { width, position } => stack.push(Frame {
                        kind: FrameKind::Align {
                            width: *width,
                            position: *position,
                        },
                        buf: Vec::new(),
                    }),
                    Kind::If(cond) => stack.push(Frame {
                        kind: FrameKind::If {
                            cond: cond.clone(),
                            state: IfState::Condition,
                            result: false,
                            then_part: Vec::new(),
                        },
                        buf: Vec::new(),
                    }),
                    Kind::Then => {
                        let top = stack.last_mut().expect("base");
                        let FrameKind::If {
                            cond,
                            state,
                            result,
                            ..
                        } = &mut top.kind
                        else {
                            return Err(fatal(msg::THEN_WITHOUT_IF));
                        };
                        if *state != IfState::Condition {
                            return Err(fatal(msg::THEN_TWICE));
                        }
                        *result = match cond {
                            IfCond::NotEmpty => top.buf.iter().any(|b| !b.is_ascii_whitespace()),
                            IfCond::Equals(s) => top.buf == *s,
                            IfCond::NotEquals(s) => top.buf != *s,
                        };
                        *state = IfState::Then;
                        top.buf.clear();
                    }
                    Kind::Else => {
                        let top = stack.last_mut().expect("base");
                        let FrameKind::If {
                            state, then_part, ..
                        } = &mut top.kind
                        else {
                            return Err(fatal(msg::ELSE_WITHOUT_IF));
                        };
                        match state {
                            IfState::Condition => return Err(fatal(msg::ELSE_WITHOUT_THEN)),
                            IfState::Else => return Err(fatal(msg::ELSE_TWICE)),
                            IfState::Then => {}
                        }
                        *state = IfState::Else;
                        *then_part = std::mem::take(&mut top.buf);
                    }
                    Kind::End => {
                        if stack.len() == 1 {
                            return Err(fatal(msg::END_WITHOUT));
                        }
                        let frame = stack.pop().expect("frame");
                        let out = match frame.kind {
                            FrameKind::Base => unreachable!("base frame is never popped"),
                            FrameKind::Align { width, position } => {
                                align(frame.buf, width, position)
                            }
                            FrameKind::If {
                                state,
                                result,
                                then_part,
                                ..
                            } => match state {
                                IfState::Condition => return Err(fatal(msg::IF_WITHOUT_THEN)),
                                IfState::Then if result => frame.buf,
                                IfState::Then => Vec::new(),
                                IfState::Else if result => then_part,
                                IfState::Else => frame.buf,
                            },
                        };
                        self.append(&mut stack, &out);
                    }
                    _ => {
                        let v = self.value(a, it, cache)?;
                        self.append(&mut stack, &v.bytes);
                    }
                },
            }
        }
        if stack.len() > 1 {
            return Err(fatal(msg::END_MISSING));
        }
        if reset_at_eol && self.color {
            self.append(&mut stack, crate::pretty::RESET.as_bytes());
        }
        Ok(stack.pop().expect("base").buf)
    }

    /// Appends an expanded value: quoted when it lands at the top level.
    fn append(&self, stack: &mut [Frame], v: &[u8]) {
        let top_level = stack.len() == 1;
        let buf = &mut stack.last_mut().expect("base").buf;
        if top_level {
            quote_into(buf, v, self.quote);
        } else {
            buf.extend_from_slice(v);
        }
    }
}

fn fatal(m: &str) -> Error {
    Error::fatal(m)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IfState {
    Condition,
    Then,
    Else,
}

enum FrameKind {
    Base,
    Align {
        width: usize,
        position: Position,
    },
    If {
        cond: IfCond,
        state: IfState,
        result: bool,
        then_part: Vec<u8>,
    },
}

struct Frame {
    kind: FrameKind,
    buf: Vec<u8>,
}

/// Display width: characters, without colour escape sequences.
fn display_width(b: &[u8]) -> usize {
    let s = String::from_utf8_lossy(b);
    let mut n = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        n += 1;
    }
    n
}

fn align(content: Vec<u8>, width: usize, position: Position) -> Vec<u8> {
    let w = display_width(&content);
    if w >= width {
        return content;
    }
    let pad = width - w;
    let (left, right) = match position {
        Position::Left => (0, pad),
        Position::Right => (pad, 0),
        Position::Middle => (pad / 2, pad - pad / 2),
    };
    let mut out = vec![b' '; left];
    out.extend_from_slice(&content);
    out.resize(out.len() + right, b' ');
    out
}

/// Appends `v` quoted for `q`.
pub fn quote_into(out: &mut Vec<u8>, v: &[u8], q: Quote) {
    match q {
        Quote::None => out.extend_from_slice(v),
        Quote::Shell => {
            out.push(b'\'');
            for &c in v {
                if c == b'\'' || c == b'!' {
                    out.extend_from_slice(b"'\\");
                    out.push(c);
                    out.push(b'\'');
                } else {
                    out.push(c);
                }
            }
            out.push(b'\'');
        }
        Quote::Perl => {
            out.push(b'\'');
            for &c in v {
                if c == b'\'' || c == b'\\' {
                    out.push(b'\\');
                }
                out.push(c);
            }
            out.push(b'\'');
        }
        Quote::Python => {
            out.push(b'\'');
            for &c in v {
                match c {
                    b'\'' | b'\\' => {
                        out.push(b'\\');
                        out.push(c);
                    }
                    b'\n' => out.extend_from_slice(b"\\n"),
                    _ => out.push(c),
                }
            }
            out.push(b'\'');
        }
        Quote::Tcl => {
            out.push(b'"');
            for &c in v {
                match c {
                    b'[' | b']' | b'{' | b'}' | b'$' | b'\\' | b'"' => {
                        out.push(b'\\');
                        out.push(c);
                    }
                    0x0c => out.extend_from_slice(b"\\f"),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    0x0b => out.extend_from_slice(b"\\v"),
                    _ => out.push(c),
                }
            }
            out.push(b'"');
        }
    }
}

/// An identity with an owned name and email.
struct OwnedSig {
    name: Vec<u8>,
    email: Vec<u8>,
    /// Seconds and `±hhmm` offset.
    time: Option<(u64, i32)>,
}

impl From<&SignatureRef<'_>> for OwnedSig {
    fn from(s: &SignatureRef<'_>) -> OwnedSig {
        OwnedSig {
            name: s.name.to_vec(),
            email: s.email.to_vec(),
            time: s.time().map(|t| {
                let abs = t.offset_minutes.abs();
                let hhmm = abs / 60 * 100 + abs % 60;
                (
                    u64::try_from(t.seconds).unwrap_or(0),
                    if t.offset_minutes < 0 { -hhmm } else { hhmm },
                )
            }),
        }
    }
}

/// The message of a commit or tag.
fn message(obj: &Loaded, hash: rgit_hash::HashKind) -> Option<Vec<u8>> {
    match obj.kind {
        ObjectKind::Commit => Commit::parse(hash, &obj.data)
            .ok()
            .map(|c| c.message().to_vec()),
        ObjectKind::Tag => Tag::parse(hash, &obj.data)
            .ok()
            .map(|t| t.message().to_vec()),
        _ => None,
    }
}

/// A message cut into subject, body and signature.
struct MessageParts<'m> {
    /// From the subject (leading empty lines skipped) to the end.
    all: &'m [u8],
    /// `all` without the signature.
    text: &'m [u8],
    /// Length of the subject paragraph in `text`.
    subject_len: usize,
    /// Start of the body in `all`.
    body_start: usize,
}

/// The length of an empty line (`\n` or `\r\n`) at the start of `b`.
fn empty_line(b: &[u8]) -> Option<usize> {
    if b.starts_with(b"\n") {
        Some(1)
    } else if b.starts_with(b"\r\n") {
        Some(2)
    } else {
        None
    }
}

impl<'m> MessageParts<'m> {
    fn new(msg: &'m [u8]) -> MessageParts<'m> {
        let mut s = 0;
        while let Some(n) = empty_line(&msg[s..]) {
            s += n;
        }
        let all = &msg[s..];
        let (text, _) = rgit_object::split_signature(all);
        let mut subject_len = text.len();
        let mut i = 0;
        while let Some(nl) = text[i..].iter().position(|&b| b == b'\n') {
            let at = i + nl;
            if empty_line(&text[at + 1..]).is_some() {
                subject_len = at;
                break;
            }
            i = at + 1;
        }
        let mut body_start = subject_len;
        while let Some(n) = empty_line(&all[body_start..]) {
            body_start += n;
        }
        MessageParts {
            all,
            text,
            subject_len,
            body_start,
        }
    }

    fn contents(&self) -> &'m [u8] {
        self.all
    }

    fn text(&self) -> &'m [u8] {
        self.text
    }

    fn subject(&self) -> Vec<u8> {
        let region = &self.text[..self.subject_len];
        let mut lines: Vec<&[u8]> = region
            .split(|&b| b == b'\n')
            .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join(&b' ')
    }

    fn body_with_signature(&self) -> &'m [u8] {
        &self.all[self.body_start.min(self.all.len())..]
    }

    fn body(&self) -> &'m [u8] {
        if self.body_start >= self.text.len() {
            return b"";
        }
        &self.text[self.body_start..]
    }

    fn signature(&self) -> &'m [u8] {
        &self.all[self.text.len()..]
    }

    /// `contents:lines=<n>`: the first `n` lines, continued lines
    /// indented by four spaces.
    fn lines(&self, n: usize) -> Vec<u8> {
        let text = self.text.strip_suffix(b"\n").unwrap_or(self.text);
        if n == 0 || self.text.is_empty() {
            return Vec::new();
        }
        let lines: Vec<&[u8]> = text.split(|&b| b == b'\n').take(n).collect();
        lines.join(&b"\n    "[..])
    }
}

/// `subject:sanitize`: a file name (like `%f` of `git log`).
fn sanitize_subject(s: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    for &c in s {
        if c.is_ascii_alphanumeric() || c == b'_' {
            out.push(c);
        } else if c == b'.' {
            if out.last() != Some(&b'.') {
                out.push(c);
            }
        } else if !out.is_empty() && out.last() != Some(&b'-') {
            out.push(b'-');
        }
    }
    while out.last().is_some_and(|&c| c == b'.' || c == b'-') {
        out.pop();
    }
    out
}

/// `:lstrip=<n>`: drop `n` leading components (negative: keep `-n`
/// trailing ones).
pub fn lstrip(name: &str, n: i64) -> String {
    let parts: Vec<&str> = name.split('/').collect();
    let drop = if n >= 0 {
        n as usize
    } else {
        parts.len().saturating_sub(n.unsigned_abs() as usize)
    };
    if drop >= parts.len() {
        return String::new();
    }
    parts[drop..].join("/")
}

/// `:rstrip=<n>`: drop `n` trailing components (negative: keep `-n`
/// leading ones).
pub fn rstrip(name: &str, n: i64) -> String {
    let parts: Vec<&str> = name.split('/').collect();
    let keep = if n >= 0 {
        parts.len().saturating_sub(n as usize)
    } else {
        (n.unsigned_abs() as usize).min(parts.len())
    };
    parts[..keep].join("/")
}

/// A walk source over the object database.
/// Commits for counting: an unreadable commit counts as one without
/// parents and is remembered in `.1`.
struct Commits<'a, 'm, O: RefObjects + ?Sized>(&'a O, &'m mut Vec<ObjectId>);

impl<O: RefObjects + ?Sized> CommitSource for Commits<'_, '_, O> {
    type Error = ();
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ()> {
        let Some((kind, data)) = self.0.read(id) else {
            if !self.1.contains(id) {
                self.1.push(*id);
            }
            return Ok(CommitInfo {
                parents: Vec::new(),
                time: 0,
            });
        };
        if kind != ObjectKind::Commit {
            return Err(());
        }
        let commit = Commit::parse(self.0.hash(), &data).map_err(|_| ())?;
        Ok(CommitInfo {
            parents: commit.parents().map_err(|_| ())?,
            time: commit
                .committer()
                .and_then(|s| s.time())
                .map_or(0, |t| t.seconds),
        })
    }
}

/// The first parent of commit `id`, `None` for a root or an unreadable
/// commit.
fn first_parent<O: RefObjects + ?Sized>(objects: &O, id: &ObjectId) -> Option<ObjectId> {
    let (kind, data) = objects.read(id)?;
    if kind != ObjectKind::Commit {
        return None;
    }
    let commit = Commit::parse(objects.hash(), &data).ok()?;
    commit.parents().ok()?.first().copied()
}

impl<O: RefObjects + ?Sized> Env<'_, O> {
    /// The commit `oid` peels to; a tag whose target is not of the type it
    /// claims is reported (and gives `None`).
    fn peel_reporting(&self, oid: ObjectId) -> Option<ObjectId> {
        let mut cur = oid;
        let (mut kind, mut data) = self.objects.read(&cur)?;
        for _ in 0..64 {
            if kind != ObjectKind::Tag {
                break;
            }
            let tag = Tag::parse(self.objects.hash(), &data).ok()?;
            let (next, claimed) = (tag.object().ok()?, tag.target_kind().ok()?);
            let (next_kind, next_data) = self.objects.read(&next)?;
            if next_kind != claimed {
                self.sink.error(&msg::object_type_mismatch(
                    &next.to_hex(),
                    next_kind.name(),
                    claimed.name(),
                ));
                self.sink
                    .error(&msg::bad_tag_pointer(&next.to_hex(), &cur.to_hex()));
                return None;
            }
            (cur, kind, data) = (next, next_kind, next_data);
        }
        (kind == ObjectKind::Commit).then_some(cur)
    }

    /// Counts each `%(ahead-behind:<name>)` for `items` in one walk and
    /// chooses the reference of each `%(is-base:<name>)`, see
    /// [`Env::choose_bases`].
    pub fn choose_bases_of(&mut self, items: &[RefItem]) {
        self.count_ahead_behind(items.iter().map(|it| (it.oid, it.peeled)));
        self.choose_is_bases(items.iter().map(|it| (it.name.as_str(), it.oid)));
    }

    /// Chooses the reference shown by each `%(is-base:<name>)`: the one
    /// whose first-parent history meets the first-parent history of
    /// `<name>` earliest (fewest commits of `<name>` not in it); ties go
    /// to the earlier reference of `refs` (in listing order, before
    /// sorting). References that are not commits take no part.
    ///
    /// Also counts `%(ahead-behind:<name>)` for all of `refs` in one walk.
    pub fn choose_bases<'r>(&mut self, refs: impl IntoIterator<Item = (&'r str, ObjectId)>) {
        let refs: Vec<(&str, ObjectId)> = refs.into_iter().collect();
        self.count_ahead_behind(refs.iter().map(|(_, oid)| (*oid, None)));
        self.choose_is_bases(refs);
    }

    fn choose_is_bases<'r>(&mut self, refs: impl IntoIterator<Item = (&'r str, ObjectId)>) {
        let refs: Vec<(&str, ObjectId)> = refs.into_iter().collect();
        if self.is_bases.is_empty() {
            return;
        }
        let tips: Vec<(&str, ObjectId)> = refs
            .into_iter()
            .filter_map(|(name, oid)| Some((name, self.peel_reporting(oid)?)))
            .collect();
        let mut chosen = HashMap::new();
        for (base_name, base) in &self.is_bases {
            // Position of each commit in the first-parent chain of the base.
            let mut pos = HashMap::new();
            let mut cur = Some(*base);
            while let Some(c) = cur {
                if pos.contains_key(&c) {
                    break;
                }
                pos.insert(c, pos.len());
                cur = first_parent(self.objects, &c);
            }
            // Where the first-parent chain of a commit meets that of the
            // base, shared between the references.
            // Per commit: where its first-parent chain meets the base's
            // (position there, steps to get there).
            let mut meets: HashMap<ObjectId, Option<(usize, usize)>> = HashMap::new();
            let mut best: Option<((usize, usize), &str)> = None;
            for (name, tip) in &tips {
                let mut path = Vec::new();
                let mut cur = Some(*tip);
                let found = loop {
                    let Some(c) = cur else { break None };
                    if let Some(p) = pos.get(&c) {
                        break Some((*p, 0));
                    }
                    if let Some(m) = meets.get(&c) {
                        break *m;
                    }
                    path.push(c);
                    cur = first_parent(self.objects, &c);
                };
                let n = path.len();
                for (i, c) in path.into_iter().enumerate() {
                    meets.insert(c, found.map(|(k, d)| (k, d + n - i)));
                }
                // Fewest base commits outside the ref's history, then a ref
                // whose tip is on the base's first-parent line, then
                // listing order.
                if let Some((k, d)) = found.map(|(k, d)| (k, usize::from(d + n > 0))) {
                    if best.is_none_or(|(b, _)| (k, d) < b) {
                        best = Some(((k, d), name));
                    }
                }
            }
            if let Some((_, name)) = best {
                chosen.insert(base_name.clone(), name.to_owned());
            }
        }
        self.is_base_of = chosen;
    }
}

impl<O: RefObjects + ?Sized> Env<'_, O> {
    /// Counts each `%(ahead-behind:<name>)` for the commits `refs` point
    /// to (peeled quietly; what is no commit is left to the per-reference
    /// path, which reports it).
    fn count_ahead_behind(&mut self, refs: impl Iterator<Item = (ObjectId, Option<ObjectId>)>) {
        let Some(repo) = self.repo else {
            return;
        };
        if self.bases.is_empty() {
            return;
        }
        let mut tips: Vec<ObjectId> = Vec::new();
        let mut peeled: Vec<(ObjectId, ObjectId)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (oid, peeled_hint) in refs {
            let oid = &oid;
            // A commit of the commit-graph needs no reading to know it is one.
            let tip = if self.objects.commit_generation(oid).is_some() {
                *oid
            } else if let Some(p) =
                peeled_hint.filter(|p| self.objects.commit_generation(p).is_some())
            {
                p
            } else {
                let Some(tip) = self.objects.peel(oid) else {
                    continue;
                };
                if self.objects.kind(&tip) != Some(ObjectKind::Commit) {
                    continue;
                }
                tip
            };
            if tip != *oid {
                peeled.push((*oid, tip));
            }
            if seen.insert(tip) {
                tips.push(tip);
            }
        }
        if tips.is_empty() {
            return;
        }
        let mut counted = HashMap::new();
        for (name, base) in &self.bases {
            if self.objects.kind(base) != Some(ObjectKind::Commit) {
                continue;
            }
            if let Some(counts) = repo.hooks.ahead_behind_many(base, &tips) {
                if counts.len() == tips.len() {
                    let mut by_tip: HashMap<ObjectId, (usize, usize)> =
                        tips.iter().copied().zip(counts).collect();
                    for (oid, tip) in &peeled {
                        by_tip.insert(*oid, by_tip[tip]);
                    }
                    counted.insert(name.clone(), by_tip);
                }
            }
        }
        self.ahead_behind = counted;
    }

    /// Commits reachable from `a` but not from `b`. A missing commit
    /// counts and ends its line of history; it is reported like git does
    /// (three times, as git's reachability code tries to read it), once
    /// per evaluator.
    pub fn count_only(&self, a: &ObjectId, b: &ObjectId) -> usize {
        let mut missing = Vec::new();
        let count = {
            let mut walk = Walk::new(Commits(self.objects, &mut missing), WalkOptions::default());
            if walk.push(a, false).is_err() || walk.push(b, true).is_err() {
                0
            } else {
                walk.collect_all().map(|v| v.len()).unwrap_or(0)
            }
        };
        let mut reported = self.missing_reported.borrow_mut();
        for id in missing {
            if reported.contains(&id) {
                continue;
            }
            reported.push(id);
            for _ in 0..3 {
                self.sink.error(&msg::could_not_read(&id.to_hex()));
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_parts() {
        let m = b"\n\nline one\nline two\n\n\n  body\n";
        let p = MessageParts::new(m);
        assert_eq!(p.subject(), b"line one line two");
        assert_eq!(p.body(), b"  body\n");
        assert_eq!(p.lines(2), b"line one\n    line two");
        assert_eq!(p.contents().len(), m.len() - 2);

        let m = b"subj\n-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n";
        let p = MessageParts::new(m);
        assert_eq!(p.subject(), b"subj");
        assert_eq!(p.body(), b"");
        assert!(p.body_with_signature().starts_with(b"-----BEGIN"));
        assert!(p.signature().starts_with(b"-----BEGIN"));

        let p = MessageParts::new(b"subj crlf\r\nmore\r\n\r\nbody\r\n");
        assert_eq!(p.subject(), b"subj crlf more");
        assert_eq!(p.body(), b"body\r\n");
    }

    #[test]
    fn sanitize() {
        for (i, o) in [
            ("a..b", "a.b"),
            (".hidden", ".hidden"),
            ("..x..", ".x"),
            ("x -- y", "x-y"),
            ("trail.", "trail"),
            ("--lead", "lead"),
            ("a. .b", "a.-.b"),
            ("Tagging at 1151968727", "Tagging-at-1151968727"),
        ] {
            assert_eq!(sanitize_subject(i.as_bytes()), o.as_bytes(), "{i}");
        }
    }

    #[test]
    fn strip_and_align() {
        assert_eq!(lstrip("refs/heads/main", -2), "heads/main");
        assert_eq!(lstrip("refs/heads/main", 5), "");
        assert_eq!(rstrip("refs/heads/main", -1), "refs");
        assert_eq!(align(b"ab".to_vec(), 5, Position::Middle), b" ab  ");
        assert_eq!(
            align(b"\x1b[31mab".to_vec(), 3, Position::Right),
            b" \x1b[31mab"
        );
    }

    #[test]
    fn quoting() {
        let mut o = Vec::new();
        quote_into(&mut o, b"it's", Quote::Shell);
        assert_eq!(o, b"'it'\\''s'");
    }
}
