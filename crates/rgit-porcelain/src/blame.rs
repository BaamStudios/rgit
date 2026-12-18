// SPDX-License-Identifier: MIT
//! The blame computation: which commit last changed each line.
//!
//! Every line range of the final file starts out suspecting the final
//! version (a commit, or the work tree as a pseudo commit). Commits are
//! visited newest first (by committer date). For a commit, the file is
//! looked up in each parent (same path, else a rename found by rename
//! detection). When a parent has the very same blob, everything passes to
//! that parent. Otherwise the parent's version is diffed with the commit's
//! version, parent by parent: lines outside the changed regions pass to the
//! parent, the rest stays with the commit, which is then blamed for them.
//! Commits outside the given revision range, older than `--since`, and
//! (without `--root`) root commits are boundaries: they take all lines that
//! reach them.
//!
//! `-M` and `-C` add passes over the lines still left with the commit: each
//! such range is diffed against the whole parent version of the file (`-M`)
//! or against other files of the parent (`-C`); the common block with the
//! most alphanumeric characters, if it reaches the threshold, passes to the
//! parent and the rest of the range is tried again. They look for the
//! lines as they are in the final file.
//!
//! For an ignored commit (`--ignore-rev`) the changed lines are matched
//! with parent lines by similarity (`fuzzy`): matched lines pass
//! to the parent marked as ignored, the others stay marked as unblamable.

use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ops::Range;
use std::rc::Rc;

use rgit_diff::DiffOptions;
use rgit_hash::ObjectId;
use rgit_object::{Commit, ObjectKind, TreeIter};

use rgit_hash::HashKind;
use rgit_odb::ObjectDatabase;

mod fuzzy;
mod setup;

pub use setup::{
    IgnoreRevsError, WorkTreeError, children_towards, commit_parents, ignore_revs_files,
    index_paths, merge_heads, read_ignore_revs, textconv_filter, work_tree_origin,
};

/// The contents of one version of the file, split into lines.
pub struct Blob {
    pub data: Vec<u8>,
    /// Where the lines start, and the length of the data at the end: line
    /// `i` is `data[starts[i]..starts[i + 1]]` (with its newline).
    starts: Vec<usize>,
    /// The interned ids of the lines (see [`Scoreboard::ids`]).
    ids: OnceCell<Vec<u32>>,
}

impl Blob {
    pub fn new(data: Vec<u8>) -> Blob {
        let mut starts = Vec::with_capacity(data.len() / 24 + 2);
        if !data.is_empty() {
            starts.push(0);
        }
        let n = data.len();
        starts.extend(
            memchr::memchr_iter(b'\n', &data)
                .map(|p| p + 1)
                .filter(|&s| s < n),
        );
        starts.push(n);
        Blob {
            data,
            starts,
            ids: OnceCell::new(),
        }
    }

    /// The number of lines.
    pub fn len(&self) -> usize {
        self.starts.len() - 1
    }

    /// The file is empty.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Where line `i` starts (the length of the data for `i == len()`).
    fn start(&self, i: usize) -> usize {
        self.starts[i]
    }

    /// Where line `i` ends, after its newline.
    fn end(&self, i: usize) -> usize {
        self.starts[i + 1]
    }

    pub fn line(&self, i: usize) -> &[u8] {
        &self.data[self.starts[i]..self.starts[i + 1]]
    }

    pub fn lines(&self) -> Vec<&[u8]> {
        self.starts
            .windows(2)
            .map(|w| &self.data[w[0]..w[1]])
            .collect()
    }

    /// The bytes of lines `r`.
    fn bytes(&self, r: &Range<usize>) -> &[u8] {
        if r.is_empty() {
            return &[];
        }
        &self.data[self.starts[r.start]..self.starts[r.end]]
    }

    /// The number of lines of `r` that start within its first `len` bytes.
    fn lines_within(&self, r: &Range<usize>, len: usize) -> usize {
        if r.is_empty() {
            return 0;
        }
        let base = self.starts[r.start];
        self.starts[r.start..r.end].partition_point(|&s| s - base < len)
    }

    /// The number of alphanumeric characters in lines `r` (the score of a
    /// moved or copied block).
    fn score(&self, r: Range<usize>) -> usize {
        self.bytes(&r)
            .iter()
            .filter(|b| b.is_ascii_alphanumeric())
            .count()
    }
}

/// A commit taking part in the blame.
pub struct Node {
    /// Null for the pseudo commit of the work tree or `--contents`.
    pub id: ObjectId,
    /// The commit, once lines are blamed on it (`None` before and for
    /// the pseudo commit).
    pub commit: Option<Rc<Commit>>,
    parents: Option<Vec<ObjectId>>,
    tree: Option<ObjectId>,
    /// Committer time.
    pub time: i64,
    /// Ignored (`--ignore-rev`).
    ignored: bool,
    /// Reachable from an excluded revision.
    uninteresting: bool,
    /// Lines were blamed on it as a boundary commit.
    pub boundary: bool,
    queued: bool,
    /// The path list of the pseudo commit (for rename detection).
    fake_paths: Option<Rc<Flat>>,
}

/// The file at one path in one commit.
pub struct Origin {
    pub commit: usize,
    pub path: Vec<u8>,
    pub blob: ObjectId,
    content: OnceCell<Rc<Blob>>,
    /// The version in the first parent that had the file (`previous` in
    /// the porcelain output).
    pub previous: Option<usize>,
}

/// Lines `lno..lno + num` of the final file, which are lines
/// `s_lno..s_lno + num` of the suspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub lno: usize,
    pub num: usize,
    pub suspect: usize,
    pub s_lno: usize,
    /// Passed on by an ignored commit (`--ignore-rev`).
    pub ignored: bool,
    /// Stayed with an ignored commit.
    pub unblamable: bool,
}

impl Entry {
    /// `next` (one line further in the final file) continues this entry
    /// in the same suspect, with the same marks.
    pub fn joins(&self, next: &Entry) -> bool {
        let key = |e: &Entry, n: usize| (e.suspect, e.s_lno + n, e.ignored, e.unblamable);
        key(self, self.num) == key(next, 0)
    }

    /// Lines `from..to` of the suspect (within this entry).
    fn piece(&self, from: usize, to: usize) -> Entry {
        Entry {
            lno: self.lno + (from - self.s_lno),
            num: to - from,
            s_lno: from,
            ..*self
        }
    }
}

/// Path → (mode, blob) of a whole tree.
type Flat = std::collections::BTreeMap<Vec<u8>, (u32, ObjectId)>;

/// Settings of the computation.
#[derive(Clone, Default)]
pub struct Settings {
    pub first_parent: bool,
    pub show_root: bool,
    /// `--since`: commits older than this are boundaries.
    pub since: Option<i64>,
    pub diff: DiffOptions,
    /// `-w`.
    pub ignore_whitespace: bool,
    /// `-M`: the minimum score of a block moved within the file.
    pub moves: Option<usize>,
    /// How often `-C` was given (0 to 3).
    pub copies: u8,
    /// The minimum score of a block copied from another file.
    pub copy_score: usize,
    /// `--ignore-rev`, `--ignore-revs-file`, `blame.ignoreRevsFile`.
    pub ignore: std::collections::HashSet<ObjectId>,
}

/// A block found by [`Scoreboard::best_match`]: `len` lines at `t` of the
/// suspect come from line `p` of origin `origin`.
#[derive(Clone, Copy)]
struct Match {
    score: usize,
    origin: usize,
    t: usize,
    p: usize,
    len: usize,
}

/// The state of one blame computation.
pub struct Scoreboard<'r> {
    odb: &'r ObjectDatabase,
    hash: HashKind,
    pub nodes: Vec<Node>,
    ids: HashMap<ObjectId, usize>,
    pub origins: Vec<Origin>,
    origin_ids: HashMap<(usize, Vec<u8>), usize>,
    pending: HashMap<usize, Vec<Entry>>,
    queue: BinaryHeap<(i64, Reverse<u64>, usize)>,
    seq: u64,
    /// Entries whose suspect is final.
    pub done: Vec<Entry>,
    /// Where each batch of entries finished together starts in `done`
    /// (the order of `--incremental`).
    pub batches: Vec<usize>,
    /// `--show-stats`: blobs read, diffs made, commits examined.
    pub stats: [Cell<usize>; 3],
    settings: Settings,
    shallow: std::collections::HashSet<ObjectId>,
    /// `info/grafts`: commits with replaced parents.
    grafts: HashMap<ObjectId, Vec<ObjectId>>,
    /// The textconv filter of a path's diff driver, applied to every
    /// version (`--textconv`, on by default).
    pub textconv: Option<TextConv<'r>>,
    /// Line ids shared by all versions, and a scratch table that maps them
    /// to dense ids for one diff (stamp, id).
    interner: RefCell<rgit_diff::Interner>,
    /// `--reverse`: the children of each commit (walked instead of the
    /// parents), and the start, which takes the lines changed after it.
    children: Option<HashMap<ObjectId, Vec<ObjectId>>>,
    pub reverse_start: Option<usize>,
    /// The final version of the file (`-M`/`-C` look for its lines).
    pub final_blob: Option<Rc<Blob>>,
    dense: RefCell<(u32, Vec<(u32, u32)>)>,
    /// [`Scoreboard::lookup`] results by remaining path and tree: the
    /// subtrees of a nested path are mostly the same from commit to
    /// commit, so only the trees that changed are read.
    lookups: RefCell<HashMap<Vec<u8>, HashMap<ObjectId, Found>>>,
    /// Origins holding contents they were handed or loaded as a parent
    /// (cost in bytes, and the origins ordered by the time of their commit,
    /// the one needed last first). A long history leaves thousands of
    /// commits waiting with a version of the file each; over
    /// [`HELD_BUDGET`] the ones needed last are dropped (and read again if
    /// they are ever needed).
    held: RefCell<Held>,
    /// The line ids of versions dropped by [`Scoreboard::trim_held`]: hashing
    /// the lines of a big file again is what costs most when the version
    /// is read back (at most [`IDS_BUDGET`] bytes).
    kept_ids: RefCell<(usize, HashMap<usize, Vec<u32>>)>,
    /// The version whose line ids were used last: a version read again
    /// (or never compared to a neighbour) takes the ids of the lines it
    /// shares with it instead of hashing every line.
    donor: RefCell<Option<Rc<Blob>>>,
}

/// Bytes of line ids kept for dropped versions at most.
const IDS_BUDGET: usize = 256 << 20;

/// What [`Scoreboard::held`] counts: the bytes kept, the origins ordered by
/// time, and how many origins share each version (by address): a version
/// handed down a long chain of commits that did not touch the file is one
/// copy in memory and is counted once.
#[derive(Default)]
struct Held {
    bytes: usize,
    order: BinaryHeap<Reverse<(i64, usize)>>,
    users: HashMap<usize, usize>,
}

impl Held {
    fn add(&mut self, blob: &Rc<Blob>) {
        let n = self.users.entry(Rc::as_ptr(blob) as usize).or_insert(0);
        *n += 1;
        if *n == 1 {
            self.bytes += blob_cost(blob);
        }
    }

    fn remove(&mut self, blob: &Rc<Blob>) {
        let key = Rc::as_ptr(blob) as usize;
        if let Some(n) = self.users.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                self.users.remove(&key);
                self.bytes = self.bytes.saturating_sub(blob_cost(blob));
            }
        }
    }
}

/// Bytes of file versions kept for waiting commits at most (see
/// [`Scoreboard::held`]).
const HELD_BUDGET: usize = 192 << 20;

/// What a version of the file takes in memory.
fn blob_cost(b: &Blob) -> usize {
    b.data.len() + b.starts.len() * 8
}

/// A [`Scoreboard::lookup`] result: mode and blob id of the file, if any.
type Found = Option<(u32, ObjectId)>;

/// Cached [`Scoreboard::lookup`] results kept at most.
const MAX_LOOKUPS: usize = 1 << 16;

/// Converts the contents of a path (see [`Scoreboard::textconv`]).
pub type TextConv<'r> = Box<dyn Fn(&[u8], Vec<u8>) -> Vec<u8> + 'r>;

/// Why the computation stopped.
#[derive(Debug)]
pub enum Error {
    /// An object could not be read.
    Missing(ObjectId),
}

type Res<T> = Result<T, Error>;

impl<'r> Scoreboard<'r> {
    /// A scoreboard reading objects from `odb`. The shallow boundary and
    /// `info/grafts` are read from `common_dir`.
    pub fn new(
        odb: &'r ObjectDatabase,
        hash: HashKind,
        common_dir: &std::path::Path,
        settings: Settings,
    ) -> Scoreboard<'r> {
        let shallow = std::fs::read_to_string(common_dir.join("shallow"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| ObjectId::from_hex(hash, l.trim().as_bytes()).ok())
            .collect();
        Scoreboard {
            odb,
            hash,
            nodes: Vec::new(),
            ids: HashMap::new(),
            origins: Vec::new(),
            origin_ids: HashMap::new(),
            pending: HashMap::new(),
            queue: BinaryHeap::new(),
            seq: 0,
            done: Vec::new(),
            batches: Vec::new(),
            stats: Default::default(),
            settings,
            shallow,
            grafts: read_grafts(hash, common_dir),
            textconv: None,
            interner: RefCell::new(rgit_diff::Interner::new()),
            final_blob: None,
            children: None,
            reverse_start: None,
            dense: RefCell::new((0, Vec::new())),
            lookups: RefCell::new(HashMap::new()),
            held: RefCell::new(Held::default()),
            kept_ids: RefCell::new((0, HashMap::new())),
            donor: RefCell::new(None),
        }
    }

    fn read(&self, id: &ObjectId) -> Res<(ObjectKind, Vec<u8>)> {
        match self.odb.read(id) {
            Ok(Some(raw)) => Ok((raw.kind, raw.data)),
            _ => Err(Error::Missing(*id)),
        }
    }

    /// The node of commit `id`, loading it on first use.
    pub fn commit(&mut self, id: &ObjectId) -> Res<usize> {
        if let Some(&n) = self.ids.get(id) {
            return Ok(n);
        }
        let (kind, data) = self.read(id)?;
        if kind != ObjectKind::Commit {
            return Err(Error::Missing(*id));
        }
        let commit = Commit::parse(self.hash, &data).map_err(|_| Error::Missing(*id))?;
        let time = commit
            .committer()
            .and_then(|s| s.time())
            .map_or(0, |t| t.seconds);
        let tree = commit.tree().ok();
        let parents = if let Some(children) = &self.children {
            children.get(id).cloned().unwrap_or_default()
        } else if let Some(p) = self.grafts.get(id) {
            p.clone()
        } else if self.shallow.contains(id) {
            Vec::new()
        } else {
            commit.parents().unwrap_or_default()
        };
        self.nodes.push(Node {
            id: *id,
            // Kept only for the commits lines end up with (see `finish`).
            commit: None,
            parents: Some(parents),
            tree,
            time,
            ignored: self.settings.ignore.contains(id),
            uninteresting: false,
            boundary: false,
            queued: false,
            fake_paths: None,
        });
        let n = self.nodes.len() - 1;
        self.ids.insert(*id, n);
        Ok(n)
    }

    /// The pseudo commit holding the final contents (work tree or
    /// `--contents`) with the given parents. `paths` lists the files of the
    /// pseudo commit for rename detection.
    pub fn fake_commit(
        &mut self,
        parents: Vec<ObjectId>,
        time: i64,
        paths: std::collections::BTreeMap<Vec<u8>, (u32, ObjectId)>,
    ) -> usize {
        self.nodes.push(Node {
            id: ObjectId::null(self.hash),
            commit: None,
            parents: Some(parents),
            tree: None,
            time,
            ignored: false,
            uninteresting: false,
            boundary: false,
            queued: false,
            fake_paths: Some(Rc::new(paths)),
        });
        self.nodes.len() - 1
    }

    /// An origin with known contents (the final version).
    pub fn origin_with(
        &mut self,
        commit: usize,
        path: &[u8],
        blob: ObjectId,
        data: Rc<Blob>,
    ) -> usize {
        let o = self.origin(commit, path, blob);
        let _ = self.origins[o].content.set(data);
        o
    }

    /// Whether commit `n` has a file at `path`.
    pub fn has_path(&self, n: usize, path: &[u8]) -> Res<bool> {
        match self.nodes[n].tree {
            Some(tree) => Ok(self.lookup(tree, path)?.is_some()),
            None => Ok(false),
        }
    }

    /// The origin of the file at `path` in commit `n`, if it has one.
    pub fn final_origin(&mut self, n: usize, path: &[u8]) -> Res<Option<usize>> {
        let Some(tree) = self.nodes[n].tree else {
            return Ok(None);
        };
        Ok(self
            .lookup(tree, path)?
            .map(|(_, blob)| self.origin(n, path, blob)))
    }

    fn origin(&mut self, commit: usize, path: &[u8], blob: ObjectId) -> usize {
        let key = (commit, path.to_vec());
        if let Some(&o) = self.origin_ids.get(&key) {
            return o;
        }
        self.origins.push(Origin {
            commit,
            path: path.to_vec(),
            blob,
            content: OnceCell::new(),
            previous: None,
        });
        let o = self.origins.len() - 1;
        self.origin_ids.insert(key, o);
        o
    }

    /// The contents of origin `o`.
    pub fn content(&self, o: usize) -> Res<Rc<Blob>> {
        let origin = &self.origins[o];
        if let Some(c) = origin.content.get() {
            return Ok(c.clone());
        }
        self.stats[0].set(self.stats[0].get() + 1);
        let (_, data) = self.read(&origin.blob)?;
        let data = match &self.textconv {
            Some(conv) => conv(&origin.path, data),
            None => data,
        };
        let kept = self.kept_ids.borrow_mut().1.remove(&o);
        let donor = self.donor.borrow().clone();
        let blob = match donor.as_deref() {
            Some(d) if kept.is_none() && d.ids.get().is_some() => self.aligned(data, d),
            _ => Blob::new(data),
        };
        if let Some(ids) = kept {
            let mut k = self.kept_ids.borrow_mut();
            k.0 = k.0.saturating_sub(ids.len() * 4);
            if ids.len() == blob.len() {
                let _ = blob.ids.set(ids);
            }
        }
        let blob = Rc::new(blob);
        self.hold(o, &blob);
        Ok(blob)
    }

    /// The version `data`, split into lines and with line ids, taking both
    /// from `d` (another version, its ids known) for the runs of equal
    /// lines: only the lines that differ are searched for newlines and
    /// hashed.
    fn aligned(&self, data: Vec<u8>, d: &Blob) -> Blob {
        const WINDOW: usize = 512;
        let dids = d.ids.get().expect("the donor has ids");
        let n = data.len();
        let dl = d.len();
        let mut starts = Vec::with_capacity(d.starts.len() + 16);
        let mut ids = Vec::with_capacity(dl + 16);
        starts.push(0);
        let mut interner = self.interner.borrow_mut();
        let ws = self.settings.ignore_whitespace;
        let line_end =
            |from: usize| memchr::memchr(b'\n', &data[from..]).map_or(n, |p| from + p + 1);
        let (mut b, mut j) = (0usize, 0usize);
        let mut misses = 0;
        while b < n {
            if j < dl {
                let lj = d.start(j);
                let m = crate::history::common_prefix(&data[b..], &d.data[lj..]);
                let mut k = d.starts[j + 1..=dl].partition_point(|&e| e <= lj + m);
                // A last line without newline is the same only at the end.
                if k > 0 {
                    let de = d.end(j + k - 1);
                    if d.data[de - 1] != b'\n' && b + (de - lj) != n {
                        k -= 1;
                    }
                }
                if k > 0 {
                    let base = b as isize - lj as isize;
                    starts.extend(
                        d.starts[j + 1..=j + k]
                            .iter()
                            .map(|&x| (x as isize + base) as usize),
                    );
                    ids.extend_from_slice(&dids[j..j + k]);
                    b = *starts.last().expect("pushed");
                    j += k;
                    misses = 0;
                    if b >= n {
                        break;
                    }
                }
            }
            let end = line_end(b);
            let line = &data[b..end];
            let id = if ws {
                interner.id(&strip_ws(line))
            } else {
                interner.id(line)
            };
            ids.push(id);
            starts.push(end);
            if j < dl && misses < 16 {
                let hi = (j + WINDOW).min(dl);
                let next = if end < n {
                    &data[end..line_end(end)]
                } else {
                    &[][..]
                };
                let found = (j..hi).find(|&at| {
                    dids[at] == id && (end >= n || (at + 1 < dl && d.line(at + 1) == next))
                });
                match found {
                    Some(at) => {
                        j = at + 1;
                        misses = 0;
                    }
                    None => misses += 1,
                }
            }
            b = end;
        }
        if n == 0 {
            starts.clear();
            starts.push(0);
        }
        Blob {
            data,
            starts,
            ids: OnceCell::from(ids),
        }
    }

    /// `target` is the version the next versions read are compared with.
    fn set_donor(&self, target: &Rc<Blob>) {
        if target.ids.get().is_none() {
            self.ids_like(target, None);
        }
        *self.donor.borrow_mut() = Some(target.clone());
    }

    /// Keep `blob` as the contents of origin `o` (if it has none yet).
    fn hold(&self, o: usize, blob: &Rc<Blob>) {
        let origin = &self.origins[o];
        if origin.content.set(blob.clone()).is_err() || self.nodes[origin.commit].id.is_null() {
            return;
        }
        let mut held = self.held.borrow_mut();
        held.add(blob);
        held.order
            .push(Reverse((self.nodes[origin.commit].time, o)));
    }

    /// Drop the contents kept for the commits that are needed last while
    /// more than [`HELD_BUDGET`] is kept.
    fn trim_held(&mut self) {
        while self.held.borrow().bytes > HELD_BUDGET {
            let Some(Reverse((_, o))) = self.held.borrow_mut().order.pop() else {
                break;
            };
            if let Some(c) = self.origins[o].content.take() {
                self.held.borrow_mut().remove(&c);
                // (A version shared with other origins stays in memory
                // with its ids; they are copied for this origin.)
                if let Some(ids) = c.ids.get() {
                    let mut k = self.kept_ids.borrow_mut();
                    if k.0 + ids.len() * 4 <= IDS_BUDGET {
                        k.0 += ids.len() * 4;
                        k.1.insert(o, ids.clone());
                    }
                }
            }
        }
    }

    /// Forget the contents of origin `o` (its lines have moved on).
    fn release(&mut self, o: usize) {
        if let Some(c) = self.origins[o].content.take() {
            self.held.borrow_mut().remove(&c);
        }
    }

    /// `-S <revs-file>`: more grafts (commits and their parents).
    pub fn add_grafts(&mut self, data: &[u8]) {
        parse_grafts(self.hash, data, &mut self.grafts);
    }

    /// `--reverse`: walk from commits to the given children.
    pub fn reverse(&mut self, children: HashMap<ObjectId, Vec<ObjectId>>) {
        self.children = Some(children);
    }

    /// Mark `id` as excluded (`^<rev>`).
    pub fn exclude(&mut self, id: &ObjectId) -> Res<()> {
        let n = self.commit(id)?;
        self.nodes[n].uninteresting = true;
        self.push(n);
        Ok(())
    }

    /// Start with `entries` suspecting origin `o`.
    /// Blame the line ranges `ranges` (sorted, not overlapping, end
    /// exclusive, empty ones skipped) of `final_blob`, the contents of
    /// origin `o`; then [`Scoreboard::run`] does the work. Returns the
    /// number of lines to blame.
    pub fn start(&mut self, o: usize, final_blob: Rc<Blob>, ranges: &[(usize, usize)]) -> usize {
        let entries: Vec<Entry> = ranges
            .iter()
            .filter(|(a, b)| b > a)
            .map(|&(a, b)| Entry {
                lno: a,
                num: b - a,
                suspect: o,
                s_lno: a,
                ignored: false,
                unblamable: false,
            })
            .collect();
        let total = entries.iter().map(|e| e.num).sum();
        self.final_blob = Some(final_blob);
        self.stats[0].set(self.stats[0].get() + 1);
        self.add(o, entries);
        total
    }

    pub fn add(&mut self, o: usize, entries: Vec<Entry>) {
        let c = self.origins[o].commit;
        self.pending.entry(c).or_default().extend(entries);
        self.push(c);
    }

    fn push(&mut self, n: usize) {
        if self.nodes[n].queued {
            return;
        }
        self.nodes[n].queued = true;
        self.seq += 1;
        // Newest first; oldest first when walking towards children.
        let time = if self.children.is_some() {
            -self.nodes[n].time
        } else {
            self.nodes[n].time
        };
        self.queue.push((time, Reverse(self.seq), n));
    }

    fn parents(&self, n: usize) -> Vec<ObjectId> {
        let mut p = self.nodes[n].parents.clone().unwrap_or_default();
        if self.settings.first_parent && self.children.is_none() {
            p.truncate(1);
        }
        p
    }

    /// Run until every line is blamed.
    pub fn run(&mut self) -> Res<()> {
        while !self.pending.is_empty() {
            let Some((_, _, n)) = self.queue.pop() else {
                break;
            };
            self.nodes[n].queued = false;
            if self.nodes[n].uninteresting {
                for p in self.nodes[n].parents.clone().unwrap_or_default() {
                    let pn = self.commit(&p)?;
                    if !self.nodes[pn].uninteresting {
                        self.nodes[pn].uninteresting = true;
                        self.push(pn);
                    }
                }
            }
            let Some(entries) = self.pending.remove(&n) else {
                continue;
            };
            // Group by suspect; the suspect that appeared last goes first.
            let mut groups: Vec<(usize, Vec<Entry>)> = Vec::new();
            for e in entries {
                match groups.iter_mut().find(|g| g.0 == e.suspect) {
                    Some(g) => g.1.push(e),
                    None => groups.push((e.suspect, vec![e])),
                }
            }
            for (o, es) in groups.into_iter().rev() {
                self.pass_blame(n, o, es)?;
                self.trim_held();
                // Its lines have moved on: the contents are needed again
                // only if more arrive (then they are read again), so they
                // do not pile up over the history. The pseudo commit's
                // contents cannot be read again and stay.
                if !self.nodes[self.origins[o].commit].id.is_null() {
                    self.release(o);
                }
            }
        }
        // Anything left (cannot happen) stays with its suspect.
        for (_, es) in std::mem::take(&mut self.pending) {
            self.finish(es)?;
        }
        Ok(())
    }

    fn pass_blame(&mut self, n: usize, o: usize, entries: Vec<Entry>) -> Res<()> {
        let node = &self.nodes[n];
        let too_old = self.settings.since.is_some_and(|s| node.time < s);
        if node.uninteresting || too_old {
            self.nodes[n].boundary = true;
            self.finish(entries)?;
            return Ok(());
        }
        let parents = self.parents(n);
        if parents.is_empty() {
            let root = self.children.is_none() && !self.settings.show_root;
            if (root && !self.nodes[n].id.is_null()) || self.reverse_start == Some(n) {
                self.nodes[n].boundary = true;
            }
            self.finish(entries)?;
            return Ok(());
        }
        let mut porigins = Vec::with_capacity(parents.len());
        let mut pnodes = Vec::with_capacity(parents.len());
        for p in &parents {
            let pn = self.commit(p)?;
            let po = self.find_origin(pn, n, o)?;
            if let Some(po) = po
                && self.same_content(po, o)?
            {
                // The contents (and their line ids) go along: the next
                // diff needs them in the parent.
                let same_path = self.origins[po].path == self.origins[o].path;
                if (same_path || self.textconv.is_none())
                    && let Some(c) = self.origins[o].content.get().cloned()
                {
                    self.hold(po, &c);
                }
                let moved = entries
                    .into_iter()
                    .map(|e| Entry { suspect: po, ..e })
                    .collect();
                self.add(po, moved);
                return Ok(());
            }
            porigins.push(po);
            pnodes.push(pn);
        }
        self.stats[2].set(self.stats[2].get() + 1);
        let mut rest = entries;
        for &po in porigins.iter().flatten() {
            if self.origins[o].previous.is_none() {
                self.origins[o].previous = Some(po);
            }
            rest = self.pass_to_parent(o, po, rest)?;
            if self.nodes[n].ignored && !rest.is_empty() {
                rest = self.pass_ignored(o, po, rest)?;
            }
            if rest.is_empty() {
                break;
            }
        }
        if let Some(min) = self.settings.moves {
            for &po in porigins.iter().flatten() {
                if rest.is_empty() {
                    break;
                }
                rest = self.pass_matches(o, rest, &[po], min)?;
            }
        }
        if self.settings.copies > 0 {
            for (i, &pn) in pnodes.iter().enumerate() {
                if rest.is_empty() {
                    break;
                }
                let candidates = self.copy_candidates(pn, n, o, porigins[i])?;
                if !candidates.is_empty() {
                    let min = self.settings.copy_score;
                    rest = self.pass_matches(o, rest, &candidates, min)?;
                }
            }
        }
        if !rest.is_empty() && self.reverse_start == Some(n) {
            self.nodes[n].boundary = true;
        }
        self.finish(rest)?;
        Ok(())
    }

    /// The suspects of `entries` are final.
    fn finish(&mut self, entries: Vec<Entry>) -> Res<()> {
        for e in &entries {
            let n = self.origins[e.suspect].commit;
            if self.nodes[n].commit.is_none() && !self.nodes[n].id.is_null() {
                let id = self.nodes[n].id;
                let (kind, data) = self.read(&id)?;
                if kind != ObjectKind::Commit {
                    return Err(Error::Missing(id));
                }
                let commit = Commit::parse(self.hash, &data).map_err(|_| Error::Missing(id))?;
                self.nodes[n].commit = Some(Rc::new(commit));
            }
        }
        if !entries.is_empty() {
            self.batches.push(self.done.len());
            self.done.extend(entries);
        }
        Ok(())
    }

    fn same_content(&self, a: usize, b: usize) -> Res<bool> {
        let (oa, ob) = (&self.origins[a], &self.origins[b]);
        if !oa.blob.is_null() && !ob.blob.is_null() {
            return Ok(oa.blob == ob.blob);
        }
        Ok(self.content(a)?.data == self.content(b)?.data)
    }

    /// The tree entry at `path` below `tree`.
    fn lookup(&self, tree: ObjectId, path: &[u8]) -> Res<Found> {
        // The (tree, remaining path) pairs walked through; all get the
        // result.
        let mut walked: Vec<(ObjectId, usize)> = Vec::new();
        let mut cur = tree;
        let mut start = 0;
        let found = loop {
            let rest = &path[start..];
            if let Some(&hit) = self.lookups.borrow().get(rest).and_then(|m| m.get(&cur)) {
                break hit;
            }
            walked.push((cur, start));
            let (comp, last) = match memchr::memchr(b'/', rest) {
                Some(i) => (&rest[..i], false),
                None => (rest, true),
            };
            let (kind, data) = self.read(&cur)?;
            if kind != ObjectKind::Tree {
                break None;
            }
            let Some(e) = TreeIter::new(self.hash, &data)
                .filter_map(Result::ok)
                .find(|e| e.name == comp)
            else {
                break None;
            };
            if last {
                break (!e.is_tree() && e.mode_bits & 0o170000 != 0o160000)
                    .then_some((e.mode_bits, e.oid));
            }
            if !e.is_tree() {
                break None;
            }
            cur = e.oid;
            start += comp.len() + 1;
        };
        let mut lookups = self.lookups.borrow_mut();
        if lookups.values().map(HashMap::len).sum::<usize>() > MAX_LOOKUPS {
            lookups.clear();
        }
        for (t, at) in walked {
            let rest = &path[at..];
            match lookups.get_mut(rest) {
                Some(m) => {
                    m.insert(t, found);
                }
                None => {
                    lookups.insert(rest.to_vec(), HashMap::from([(t, found)]));
                }
            }
        }
        Ok(found)
    }

    /// The files of a commit.
    fn flat(&self, n: usize) -> Res<Rc<Flat>> {
        if let Some(f) = &self.nodes[n].fake_paths {
            return Ok(f.clone());
        }
        let mut out = Flat::new();
        if let Some(tree) = self.nodes[n].tree {
            self.flatten(tree, b"", &mut out)?;
        }
        Ok(Rc::new(out))
    }

    fn flatten(&self, tree: ObjectId, base: &[u8], out: &mut Flat) -> Res<()> {
        let (_, data) = self.read(&tree)?;
        for e in TreeIter::new(self.hash, &data).filter_map(Result::ok) {
            let mut path = base.to_vec();
            path.extend_from_slice(e.name);
            if e.is_tree() {
                path.push(b'/');
                self.flatten(e.oid, &path, out)?;
            } else {
                out.insert(path, (e.mode_bits, e.oid));
            }
        }
        Ok(())
    }

    /// The files of `old` (path, blob) whose path is missing or different
    /// in `new` (both trees), skipping equal subtrees.
    fn changed_files(
        &self,
        old: ObjectId,
        new: Option<ObjectId>,
        base: &[u8],
        out: &mut Vec<(Vec<u8>, u32, ObjectId)>,
    ) -> Res<()> {
        let (_, data) = self.read(&old)?;
        let theirs: HashMap<Vec<u8>, (bool, ObjectId)> = match new {
            Some(t) => {
                let (_, d) = self.read(&t)?;
                TreeIter::new(self.hash, &d)
                    .filter_map(Result::ok)
                    .map(|e| (e.name.to_vec(), (e.is_tree(), e.oid)))
                    .collect()
            }
            None => HashMap::new(),
        };
        for e in TreeIter::new(self.hash, &data).filter_map(Result::ok) {
            let mut path = base.to_vec();
            path.extend_from_slice(e.name);
            let other = theirs.get(e.name);
            if e.is_tree() {
                path.push(b'/');
                let sub = match other {
                    Some(&(true, oid)) if oid == e.oid => continue,
                    Some(&(true, oid)) => Some(oid),
                    _ => None,
                };
                self.changed_files(e.oid, sub, &path, out)?;
            } else if other != Some(&(false, e.oid)) {
                out.push((path, e.mode_bits, e.oid));
            }
        }
        Ok(())
    }

    /// The origins in parent `pn` of commit `n` that `-C` looks for copied
    /// lines in: the files changed by the commit; with `-C -C` all files if
    /// the commit creates the file (the parent has no file at the path of
    /// `o`, even if it was renamed); with `-C -C -C` all files. The parent
    /// version `po` of the file itself is left out (`-M` handles it).
    fn copy_candidates(
        &mut self,
        pn: usize,
        n: usize,
        o: usize,
        po: Option<usize>,
    ) -> Res<Vec<usize>> {
        let all = self.settings.copies >= 3
            || (self.settings.copies == 2 && !self.has_path(pn, &self.origins[o].path.clone())?);
        let mut files: Vec<(Vec<u8>, u32, ObjectId)> = Vec::new();
        if all || self.nodes[n].tree.is_none() {
            let old = self.flat(pn)?;
            let new = if all { None } else { Some(self.flat(n)?) };
            for (p, &(mode, oid)) in old.iter() {
                if let Some(new) = &new
                    && new.get(p) == Some(&(mode, oid))
                {
                    continue;
                }
                files.push((p.clone(), mode, oid));
            }
        } else if let Some(old) = self.nodes[pn].tree {
            let new = self.nodes[n].tree;
            if new != Some(old) {
                self.changed_files(old, new, b"", &mut files)?;
            }
        }
        let skip = po.map(|po| self.origins[po].path.clone());
        let mut out = Vec::new();
        for (path, mode, oid) in files {
            if mode & 0o170000 != 0o100000 || skip.as_deref() == Some(&path[..]) {
                continue;
            }
            out.push(self.origin(pn, &path, oid));
        }
        Ok(out)
    }

    /// The version of origin `o` (in commit `n`) in parent `pn`: the same
    /// path, or the source of a rename.
    fn find_origin(&mut self, pn: usize, n: usize, o: usize) -> Res<Option<usize>> {
        let path = self.origins[o].path.clone();
        if let Some(tree) = self.nodes[pn].tree
            && let Some((_, blob)) = self.lookup(tree, &path)?
        {
            return Ok(Some(self.origin(pn, &path, blob)));
        }
        // Rename detection between the parent and the commit.
        let old = self.flat(pn)?;
        let new = self.flat(n)?;
        use rgit_diff::diffcore::{self, Detect, FilePair, Side, Status};
        let side = |p: &[u8], (mode, oid): (u32, ObjectId)| Side {
            path: p.to_vec(),
            mode,
            oid,
            extra: (),
        };
        let mut pairs: Vec<FilePair<()>> = old
            .iter()
            .filter(|(p, _)| !new.contains_key(*p))
            .map(|(p, s)| FilePair::new(Some(side(p, *s)), None))
            .collect();
        let target = match new.get(&path) {
            Some(s) => *s,
            None => (0o100644, self.origins[o].blob),
        };
        pairs.push(FilePair::new(None, Some(side(&path, target))));
        let opts = diffcore::Options {
            detect: Detect::Renames,
            ..Default::default()
        };
        let fake = self.origins[o].blob;
        let contents = |s: &Side<()>| -> Vec<u8> {
            if s.oid == fake
                && let Ok(c) = self.content(o)
            {
                return c.data.clone();
            }
            match self.odb.read(&s.oid) {
                Ok(Some(raw)) if raw.kind == ObjectKind::Blob => raw.data,
                _ => Vec::new(),
            }
        };
        let (out, _) = diffcore::run(pairs, &opts, &contents);
        for p in out {
            if p.status == Status::Renamed
                && let (Some(one), Some(two)) = (&p.one, &p.two)
                && two.path == path
            {
                let (src, oid) = (one.path.clone(), one.oid);
                return Ok(Some(self.origin(pn, &src, oid)));
            }
        }
        Ok(None)
    }

    /// Pass the lines of `entries` (suspecting `o`) that are unchanged in
    /// parent origin `po` to it; returns the rest.
    fn pass_to_parent(&mut self, o: usize, po: usize, entries: Vec<Entry>) -> Res<Vec<Entry>> {
        let target = self.content(o)?;
        self.set_donor(&target);
        let parent = self.content(po)?;
        self.stats[1].set(self.stats[1].get() + 1);
        let blocks = self.common_blocks(&parent, 0..parent.len(), &target, 0..target.len());
        let mut passed = Vec::new();
        let mut rest = Vec::new();
        for e in entries {
            let end = e.s_lno + e.num;
            let mut cur = e.s_lno;
            // Blocks are sorted by target line.
            let first = blocks.partition_point(|b| b.0 + b.2 <= cur);
            for &(t, p, len) in &blocks[first..] {
                if cur >= end || t >= end {
                    break;
                }
                if t > cur {
                    rest.push(e.piece(cur, t));
                    cur = t;
                }
                let stop = end.min(t + len);
                if stop > cur {
                    let mut q = e.piece(cur, stop);
                    q.suspect = po;
                    q.s_lno = p + (cur - t);
                    passed.push(q);
                    cur = stop;
                }
            }
            if cur < end {
                rest.push(e.piece(cur, end));
            }
        }
        if !passed.is_empty() {
            self.add(po, passed);
        }
        Ok(rest)
    }

    /// The changed lines `rest` of an ignored commit: lines matched to a
    /// line of the parent `po` (in the region they replace, else anywhere
    /// if similar enough) pass there, marked as ignored; the others stay,
    /// marked as unblamable.
    fn pass_ignored(&mut self, o: usize, po: usize, rest: Vec<Entry>) -> Res<Vec<Entry>> {
        let target = self.content(o)?;
        self.set_donor(&target);
        let parent = self.content(po)?;
        let blocks = self.common_blocks(&parent, 0..parent.len(), &target, 0..target.len());
        // The changed regions: (target lines, parent lines).
        let mut hunks: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let (mut t0, mut p0) = (0, 0);
        for &(t, p, len) in &blocks {
            if t > t0 || p > p0 {
                hunks.push((t0..t, p0..p));
            }
            t0 = t + len;
            p0 = p + len;
        }
        if t0 < target.len() || p0 < parent.len() {
            hunks.push((t0..target.len(), p0..parent.len()));
        }
        let mut lines = fuzzy::Parent::new(&parent.lines());
        // Where each target line of the changed regions goes, region by
        // region (the parent lines remember what was matched before).
        let mut to: HashMap<usize, Option<usize>> = HashMap::new();
        for (tr, pr) in &hunks {
            if !rest
                .iter()
                .any(|e| e.s_lno < tr.end && tr.start < e.s_lno + e.num)
            {
                continue;
            }
            let tl: Vec<&[u8]> = tr.clone().map(|i| target.line(i)).collect();
            let found = lines.match_region(pr.clone(), &tl);
            for (k, p) in found.into_iter().enumerate() {
                to.insert(tr.start + k, p.map(|p| pr.start + p));
            }
            for t in tr.clone() {
                if to[&t].is_none() {
                    let p = lines.elsewhere(target.line(t), t);
                    to.insert(t, p);
                }
            }
        }
        let mut passed = Vec::new();
        let mut out = Vec::new();
        for e in rest {
            let mut run: Option<Entry> = None;
            for t in e.s_lno..e.s_lno + e.num {
                let mut line = e.piece(t, t + 1);
                // Matched lines pass on as ignored, the others are
                // unblamable (flags of earlier ignored commits stay).
                match to.get(&t) {
                    Some(&Some(p)) => {
                        line.suspect = po;
                        line.s_lno = p;
                        line.ignored = true;
                    }
                    Some(None) => line.unblamable = true,
                    None => {}
                }
                // Lines continuing the previous one join it.
                match &mut run {
                    Some(r) if r.joins(&line) => r.num += 1,
                    _ => {
                        if let Some(r) = run.replace(line) {
                            if r.suspect == po {
                                passed.push(r)
                            } else {
                                out.push(r)
                            }
                        }
                    }
                }
            }
            if let Some(r) = run {
                if r.suspect == po {
                    passed.push(r)
                } else {
                    out.push(r)
                }
            }
        }
        if !passed.is_empty() {
            self.add(po, passed);
        }
        Ok(out)
    }

    /// `-M`/`-C`: for each entry (suspecting `o`), the best block of lines
    /// that also appears in one of `candidates`; blocks scoring at least
    /// `min` pass to their candidate and the rest of the entry is tried
    /// again, until nothing more is found. Returns what stays.
    fn pass_matches(
        &mut self,
        o: usize,
        entries: Vec<Entry>,
        candidates: &[usize],
        min: usize,
    ) -> Res<Vec<Entry>> {
        // The lines as they are in the final file (they differ from the
        // suspect's after an ignored commit or with -w).
        let target = match &self.final_blob {
            Some(b) => b.clone(),
            None => self.content(o)?,
        };
        let mut contents = Vec::with_capacity(candidates.len());
        for &c in candidates {
            contents.push(self.content(c)?);
        }
        let mut todo = entries;
        let mut stays = Vec::new();
        let mut passed: Vec<(usize, Entry)> = Vec::new();
        while !todo.is_empty() {
            let mut again = Vec::new();
            for e in todo {
                let r = e.lno..e.lno + e.num;
                let mut best: Option<Match> = None;
                for (k, cand) in contents.iter().enumerate() {
                    if let Some(m) = self.best_match(cand, &target, r.clone())
                        && best.is_none_or(|b| m.score >= b.score)
                    {
                        best = Some(Match {
                            origin: candidates[k],
                            ..m
                        });
                    }
                }
                match best {
                    Some(m) if m.score >= min => {
                        // In the suspect's lines.
                        let t = e.s_lno + (m.t - e.lno);
                        let end = e.s_lno + e.num;
                        if t > e.s_lno {
                            again.push(e.piece(e.s_lno, t));
                        }
                        let mut q = e.piece(t, t + m.len);
                        q.suspect = m.origin;
                        q.s_lno = m.p;
                        passed.push((m.origin, q));
                        if t + m.len < end {
                            again.push(e.piece(t + m.len, end));
                        }
                    }
                    _ => stays.push(e),
                }
            }
            todo = again;
        }
        let mut by_origin: Vec<(usize, Vec<Entry>)> = Vec::new();
        for (c, q) in passed {
            match by_origin.iter_mut().find(|g| g.0 == c) {
                Some(g) => g.1.push(q),
                None => by_origin.push((c, vec![q])),
            }
        }
        for (c, qs) in by_origin {
            self.add(c, qs);
        }
        stays.sort_by_key(|e| e.lno);
        Ok(stays)
    }

    /// The block of lines `r` of `target` that also appears in `cand` with
    /// the highest score (`origin` is left 0).
    fn best_match(&self, cand: &Rc<Blob>, target: &Rc<Blob>, r: Range<usize>) -> Option<Match> {
        let blocks = self.common_blocks(cand, 0..cand.len(), target, r.clone());
        let mut best: Option<Match> = None;
        for (t, p, len) in blocks {
            let score = cand.score(p..p + len);
            if best.is_none_or(|b| score >= b.score) {
                best = Some(Match {
                    score,
                    origin: 0,
                    t: r.start + t,
                    p,
                    len,
                });
            }
        }
        best
    }

    /// The ids of the lines of `blob`; the lines it shares with `like`
    /// (another version, its ids known; else the last version compared)
    /// take their ids from there instead of being looked up.
    fn ids_like<'b>(&self, blob: &'b Blob, like: Option<&Blob>) -> &'b [u32] {
        blob.ids.get_or_init(|| {
            let mut out = vec![0u32; blob.len()];
            let donor = self.donor.borrow().clone();
            let like = match like {
                Some(l) if l.ids.get().is_some() => Some(l),
                _ => donor.as_deref().filter(|d| d.ids.get().is_some()),
            };
            let mut interner = self.interner.borrow_mut();
            let ws = self.settings.ignore_whitespace;
            let mut intern = |i: usize| {
                if ws {
                    interner.id(&strip_ws(blob.line(i)))
                } else {
                    interner.id(blob.line(i))
                }
            };
            let Some(l) = like else {
                for (i, id) in out.iter_mut().enumerate() {
                    *id = intern(i);
                }
                return out;
            };
            let lids = l.ids.get().expect("checked above");
            let (mut head, mut tail) = (0, blob.len());
            let mut ltail = l.len();
            let hp = crate::history::common_prefix(&blob.data, &l.data);
            head = head.max(blob.starts[1..].partition_point(|&e| e <= hp));
            out[..head].copy_from_slice(&lids[..head]);
            let s = crate::history::common_suffix(&blob.data[hp..], &l.data[hp..]);
            let (blen, llen) = (blob.data.len(), l.data.len());
            let mut t = blob.starts[..blob.len()].partition_point(|&st| st < blen - s);
            // The first shared line must start a line in `like` too.
            while t < blob.len() {
                let at = blob.start(t) + llen - blen;
                if at == 0 || l.data[at - 1] == b'\n' {
                    break;
                }
                t += 1;
            }
            let n = blob.len() - t;
            if n > 0
                && n <= l.len()
                && l.start(l.len() - n) == blob.start(t) + llen - blen
                && t >= head
            {
                out[t..].copy_from_slice(&lids[l.len() - n..]);
                tail = t;
                ltail = l.len() - n;
            }
            // Between head and tail: runs of equal lines are copied, the
            // lines in between hashed, and `like` is searched ahead for the
            // line they were followed by.
            let mend = blob.start(tail);
            let lend = l.start(ltail);
            let (mb, ml) = (&blob.data[..mend], &l.data[..lend]);
            const WINDOW: usize = 512;
            let (mut i, mut j) = (head, head.min(ltail));
            let mut misses = 0;
            while i < tail {
                if j < ltail {
                    let (bi, lj) = (blob.start(i), l.start(j));
                    let m = crate::history::common_prefix(&mb[bi..], &ml[lj..]);
                    let mut k = blob.starts[i + 1..=tail].partition_point(|&e| e <= bi + m);
                    k = k.min(ltail - j);
                    // A last line without newline must end in both.
                    if k > 0 && blob.end(i + k - 1) - bi != l.end(j + k - 1) - lj {
                        k -= 1;
                    }
                    if k > 0 {
                        out[i..i + k].copy_from_slice(&lids[j..j + k]);
                        i += k;
                        j += k;
                        misses = 0;
                        if i == tail {
                            break;
                        }
                    }
                }
                let id = intern(i);
                out[i] = id;
                if j < ltail && misses < 16 {
                    let end = (j + WINDOW).min(ltail);
                    let next_ok = |at: usize| {
                        i + 1 >= tail || (at + 1 < ltail && blob.line(i + 1) == l.line(at + 1))
                    };
                    match (j..end).find(|&at| lids[at] == id && next_ok(at)) {
                        Some(at) => {
                            j = at + 1;
                            misses = 0;
                        }
                        None => misses += 1,
                    }
                }
                i += 1;
            }
            out
        })
    }

    /// The unchanged regions between lines `pr` of `parent` and lines `tr`
    /// of `target`: (target line, parent line, length), relative to the
    /// ranges, sorted.
    fn common_blocks(
        &self,
        parent: &Rc<Blob>,
        pr: Range<usize>,
        target: &Rc<Blob>,
        tr: Range<usize>,
    ) -> Vec<(usize, usize, usize)> {
        let (a, b) = rgit_diff::trim_common_tail(parent.bytes(&pr), target.bytes(&tr));
        let na = parent.lines_within(&pr, a.len());
        let nb = target.lines_within(&tr, b.len());
        let ra = pr.start..pr.start + na;
        let rb = tr.start..tr.start + nb;
        let tids = self.ids_like(target, None);
        let pids = self.ids_like(parent, Some(target));
        *self.donor.borrow_mut() = Some(target.clone());
        // Dense ids for this diff.
        let (ia, ib, classes) = {
            let mut dense = self.dense.borrow_mut();
            let (stamp, table) = &mut *dense;
            *stamp = stamp.wrapping_add(1);
            if *stamp == 0 {
                table.iter_mut().for_each(|x| *x = (0, 0));
                *stamp = 1;
            }
            let size = self.interner.borrow().classes();
            if table.len() < size {
                table.resize(size, (0, 0));
            }
            let mut next = 0u32;
            let mut map = |id: u32| -> u32 {
                let slot = &mut table[id as usize];
                if slot.0 != *stamp {
                    *slot = (*stamp, next);
                    next += 1;
                }
                slot.1
            };
            let ia: Vec<u32> = pids[ra.clone()].iter().map(|&x| map(x)).collect();
            let ib: Vec<u32> = tids[rb.clone()].iter().map(|&x| map(x)).collect();
            (ia, ib, next as usize)
        };
        // With `-w` the ids ignore whitespace; the indent heuristic looks
        // at the lines as they are.
        let la: Vec<&[u8]> = ra.clone().map(|i| parent.line(i)).collect();
        let lb: Vec<&[u8]> = rb.clone().map(|i| target.line(i)).collect();
        let changes = rgit_diff::diff_interned(&ia, &ib, classes, &la, &lb, &self.settings.diff);
        let mut out = Vec::new();
        let (mut pa, mut pb) = (0, 0);
        for c in &changes {
            if c.b_start > pb {
                out.push((pb, pa, c.b_start - pb));
            }
            pa = c.a_start + c.a_len;
            pb = c.b_start + c.b_len;
        }
        // The rest of the kept lines plus the common tail cut off before.
        if tr.len() > pb {
            out.push((pb, pa, tr.len() - pb));
        }
        out
    }
}

/// The final entries in line order, with neighbours that continue each
/// other in the same suspect joined.
pub fn coalesce(mut entries: Vec<Entry>) -> Vec<Entry> {
    entries.sort_by_key(|e| e.lno);
    let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
    for e in entries {
        // Where the previous entry would continue, in both files.
        let next = out.last().map(|p| {
            (
                p.suspect,
                p.lno + p.num,
                p.s_lno + p.num,
                p.ignored,
                p.unblamable,
            )
        });
        match out.last_mut() {
            Some(p) if next == Some((e.suspect, e.lno, e.s_lno, e.ignored, e.unblamable)) => {
                p.num += e.num
            }
            _ => out.push(e),
        }
    }
    out
}

/// The grafts of `info/grafts`.
fn read_grafts(hash: HashKind, common_dir: &std::path::Path) -> HashMap<ObjectId, Vec<ObjectId>> {
    let data = std::fs::read(common_dir.join("info").join("grafts")).unwrap_or_default();
    let mut out = HashMap::new();
    parse_grafts(hash, &data, &mut out);
    out
}

/// Graft lines: a commit and its parents.
fn parse_grafts(
    kind: rgit_hash::HashKind,
    data: &[u8],
    out: &mut HashMap<ObjectId, Vec<ObjectId>>,
) {
    for line in data.split(|&b| b == b'\n') {
        if line.starts_with(b"#") {
            continue;
        }
        let mut ids = line
            .split(|b| b.is_ascii_whitespace())
            .filter(|w| !w.is_empty())
            .map(|w| ObjectId::from_hex(kind, w));
        if let Some(Ok(commit)) = ids.next() {
            out.insert(commit, ids.filter_map(Result::ok).collect());
        }
    }
}

/// A line without whitespace (`-w`).
fn strip_ws(l: &[u8]) -> Vec<u8> {
    l.iter()
        .copied()
        .filter(|c| !c.is_ascii_whitespace() && *c != 0x0b)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_lines() {
        let b = Blob::new(b"a\nb\nc".to_vec());
        assert_eq!(b.len(), 3);
        assert_eq!(b.line(2), b"c");
        assert_eq!(Blob::new(Vec::new()).len(), 0);
        assert_eq!(b.score(0..3), 3);
        assert_eq!(b.lines_within(&(1..3), 2), 1);
        assert_eq!(b.lines_within(&(1..3), 3), 2);
    }
}
