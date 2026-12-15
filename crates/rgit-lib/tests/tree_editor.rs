// SPDX-License-Identifier: MIT
//! `TreeEditor` and `Repository::commit_tree` against the reference
//! `git`: the same trees and commits as `git update-index --cacheinfo` +
//! `git write-tree`, `git mktree` and `git commit-tree`, in bare
//! repositories, with SHA-1 and SHA-256.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rgit::{
    Cancel, EntryMode, Error, NewCommit, ObjectId, OpenOptions, Repository, Signature, Time,
    TreeConflict, TreeEdit, TreePathProblem,
};
use rgit_difftest::Fixture;

const BLOB: u32 = 0o100644;
const EXEC: u32 = 0o100755;
const LINK: u32 = 0o120000;
const GITLINK: u32 = 0o160000;
const TREE: u32 = 0o040000;

fn mode(bits: u32) -> EntryMode {
    match bits {
        BLOB => EntryMode::BLOB,
        EXEC => EntryMode::BLOB_EXECUTABLE,
        LINK => EntryMode::LINK,
        GITLINK => EntryMode::COMMIT,
        TREE => EntryMode::TREE,
        _ => unreachable!(),
    }
}

/// A bare repository made by the reference git, and the means to run it.
struct Env {
    fx: Fixture,
    git_dir: PathBuf,
    repo: Repository,
}

impl Env {
    fn new(sha256: bool) -> Option<Env> {
        let fx = Fixture::new();
        if fx.is_skipped() {
            return None;
        }
        let git_dir = fx.work_dir().join("r.git");
        let fx = fx.write_executable("gpg-stub", STUB);
        let mut args = vec!["init", "-q", "--bare"];
        if sha256 {
            args.push("--object-format=sha256");
        }
        args.push("r.git");
        fx.git_stdout(&args);
        let repo = OpenOptions::isolated().open(&git_dir).unwrap();
        assert_eq!(repo.object_format() == rgit::HashKind::Sha256, sha256);
        Some(Env { fx, git_dir, repo })
    }

    /// Runs the reference git on the repository; returns stdout without
    /// the trailing line feed.
    fn git(&self, args: &[&str], stdin: &[u8], env: &[(&str, &str)]) -> String {
        let mut cmd = Command::new(self.fx.reference_git());
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.fx.home_dir())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_INDEX_FILE", self.fx.work_dir().join("idx"))
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .current_dir(self.fx.work_dir())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    fn blob(&self, text: &str) -> ObjectId {
        self.repo.write_blob(text.as_bytes()).unwrap()
    }

    /// The tree of `model` as `git update-index --cacheinfo` and
    /// `git write-tree` make it.
    fn git_tree(&self, model: &Model) -> String {
        let _ = std::fs::remove_file(self.fx.work_dir().join("idx"));
        for chunk in model.chunks() {
            let mut args = vec!["update-index".to_owned(), "--add".to_owned()];
            for (path, (m, id)) in chunk {
                args.push("--cacheinfo".into());
                args.push(format!("{m:o},{id},{path}"));
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            self.git(&args, b"", &[]);
        }
        self.git(&["write-tree"], b"", &[])
    }
}

/// What the index holds: path to mode and id.
#[derive(Clone, Default)]
struct Model(BTreeMap<String, (u32, ObjectId)>);

impl Model {
    fn chunks(&self) -> Vec<Vec<(&String, &(u32, ObjectId))>> {
        let all: Vec<_> = self.0.iter().collect();
        all.chunks(50).map(<[_]>::to_vec).collect()
    }
    fn set(&mut self, path: &str, m: u32, id: ObjectId) {
        // A file replaces a directory and the other way round.
        let prefix = format!("{path}/");
        self.0.retain(|k, _| !k.starts_with(&prefix));
        self.0.insert(path.to_owned(), (m, id));
    }
    fn remove(&mut self, path: &str) {
        let prefix = format!("{path}/");
        self.0.retain(|k, _| k != path && !k.starts_with(&prefix));
    }
    fn rename(&mut self, from: &str, to: &str) {
        let prefix = format!("{from}/");
        let moved: Vec<_> = self
            .0
            .iter()
            .filter(|(k, _)| *k == from || k.starts_with(&prefix))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        self.remove(from);
        for (k, v) in moved {
            self.0.insert(format!("{to}{}", &k[from.len()..]), v);
        }
    }
}

/// Runs each edit on the editor and the model; the ids must agree after
/// every step.
struct Steps<'e> {
    env: &'e Env,
    model: Model,
    base: Option<ObjectId>,
}

impl Steps<'_> {
    fn check(&mut self, edits: Vec<Edit>) -> ObjectId {
        let mut editor = self.env.repo.tree_editor(self.base.as_ref()).unwrap();
        for edit in edits {
            match edit {
                Edit::Set(path, m, id) => {
                    editor.set(path, mode(m), id).unwrap();
                    self.model.set(path, m, id);
                }
                Edit::Remove(path) => {
                    assert!(editor.remove(path).unwrap());
                    self.model.remove(path);
                }
                Edit::Rename(from, to) => {
                    editor.rename(from, to).unwrap();
                    self.model.rename(from, to);
                }
            }
        }
        let ours = editor.write().unwrap();
        let theirs = self.env.git_tree(&self.model);
        assert_eq!(ours.to_string(), theirs);
        self.base = Some(ours);
        ours
    }
}

enum Edit {
    Set(&'static str, u32, ObjectId),
    Remove(&'static str),
    Rename(&'static str, &'static str),
}

fn nested_edits(env: &Env) {
    let (a, b, c) = (env.blob("a\n"), env.blob("b\n"), env.blob("c\n"));
    // A submodule commit that is not in the repository.
    let gitlink = ObjectId::from_hex(
        env.repo.object_format(),
        "ab".repeat(env.repo.object_format().byte_len()).as_bytes(),
    )
    .unwrap();
    let mut steps = Steps {
        env,
        model: Model::default(),
        base: None,
    };
    // Sorting: `a` is a directory here, so `a.c`, `a-b` and `a0` sort
    // around `a/`.
    steps.check(vec![
        Edit::Set("a/x", BLOB, a),
        Edit::Set("a.c", BLOB, b),
        Edit::Set("a-b", BLOB, c),
        Edit::Set("a0", BLOB, a),
        Edit::Set("a+", BLOB, b),
        Edit::Set("b/c/d/e", EXEC, a),
        Edit::Set("b/c/link", LINK, b),
        Edit::Set("sub", GITLINK, gitlink),
        Edit::Set("sp ace/\u{fc}/\u{f6}.txt", BLOB, c),
        Edit::Set("z", BLOB, a),
    ]);
    // Replace a file by an executable, another blob, a link.
    steps.check(vec![
        Edit::Set("a.c", EXEC, a),
        Edit::Set("z", LINK, c),
        Edit::Set("a/x", BLOB, b),
    ]);
    // Removing the only file empties `b/c/d` and `b/c/link` is left.
    steps.check(vec![Edit::Remove("b/c/d/e")]);
    // Removing the last file takes the whole chain of directories.
    steps.check(vec![Edit::Remove("b/c/link")]);
    // Moves: a file, a file into new directories, a directory.
    steps.check(vec![
        Edit::Rename("a0", "n/e/w/a0"),
        Edit::Rename("a-b", "a/y"),
        Edit::Rename("a", "q/r/a"),
        Edit::Rename("sub", "sub2"),
    ]);
    // A file takes the place of a directory and the other way round.
    steps.check(vec![
        Edit::Set("q", BLOB, a),
        Edit::Set("z", BLOB, b),
        Edit::Set("z2/y", BLOB, c),
        Edit::Remove("n"),
        Edit::Remove("sp ace/\u{fc}"),
    ]);
    // No change at all is the same tree.
    let before = steps.base.unwrap();
    assert_eq!(steps.check(vec![]), before);
    // Everything gone: the empty tree.
    let empty = steps.check(vec![
        Edit::Remove("q"),
        Edit::Remove("a+"),
        Edit::Remove("a.c"),
        Edit::Remove("sub2"),
        Edit::Remove("z"),
        Edit::Remove("z2"),
    ]);
    assert_eq!(empty, env.repo.tree_editor(None).unwrap().write().unwrap());
    assert_eq!(env.repo.find_tree(&empty).unwrap().len(), 0);
    assert_eq!(empty.to_string(), env.git(&["mktree"], b"", &[]));
}

#[test]
fn nested_edits_match_update_index_sha1() {
    if let Some(env) = Env::new(false) {
        nested_edits(&env);
    }
}

#[test]
fn nested_edits_match_update_index_sha256() {
    if let Some(env) = Env::new(true) {
        nested_edits(&env);
    }
}

#[test]
fn matches_mktree() {
    for sha256 in [false, true] {
        let Some(env) = Env::new(sha256) else { return };
        let (a, b) = (env.blob("one\n"), env.blob("two\n"));
        // Bottom up with `git mktree`; `a` is a directory.
        let line = |m: u32, kind: &str, id: &ObjectId, name: &str| {
            format!("{m:06o} {kind} {id}\t{name}\n")
        };
        let inner = env.git(
            &["mktree"],
            [line(BLOB, "blob", &a, "f"), line(EXEC, "blob", &b, "g.sh")]
                .concat()
                .as_bytes(),
            &[],
        );
        let inner_id: ObjectId = inner.parse().unwrap();
        let top = env.git(
            &["mktree"],
            [
                line(TREE, "tree", &inner_id, "a"),
                line(BLOB, "blob", &b, "a.c"),
                line(BLOB, "blob", &a, "a-b"),
                line(LINK, "blob", &a, "ln"),
                line(BLOB, "blob", &a, "a0"),
            ]
            .concat()
            .as_bytes(),
            &[],
        );
        let mut editor = env.repo.tree_editor(None).unwrap();
        editor.insert("a/f", EntryMode::BLOB, a).unwrap();
        editor
            .insert("a/g.sh", EntryMode::BLOB_EXECUTABLE, b)
            .unwrap();
        editor.insert("a.c", EntryMode::BLOB, b).unwrap();
        editor.insert("a-b", EntryMode::BLOB, a).unwrap();
        editor.insert("ln", EntryMode::LINK, a).unwrap();
        editor.insert("a0", EntryMode::BLOB, a).unwrap();
        assert_eq!(editor.write().unwrap().to_string(), top);

        // A tree id inserted as a directory can be edited further.
        let mut editor = env.repo.tree_editor(None).unwrap();
        editor.insert("a", EntryMode::TREE, inner_id).unwrap();
        editor.insert("a/h", EntryMode::BLOB, b).unwrap();
        editor.remove("a/f").unwrap();
        let tree = editor.write().unwrap();
        let again = env.git(
            &["mktree"],
            [line(EXEC, "blob", &b, "g.sh"), line(BLOB, "blob", &b, "h")]
                .concat()
                .as_bytes(),
            &[],
        );
        let outer = env.git(
            &["mktree"],
            line(TREE, "tree", &again.parse().unwrap(), "a").as_bytes(),
            &[],
        );
        assert_eq!(tree.to_string(), outer);
        // An empty tree inserted as a directory stays, like in `mktree`.
        let empty: ObjectId = env.git(&["mktree"], b"", &[]).parse().unwrap();
        let mut editor = env.repo.tree_editor(None).unwrap();
        editor.insert("e", EntryMode::TREE, empty).unwrap();
        let kept = env.git(&["mktree"], line(TREE, "tree", &empty, "e").as_bytes(), &[]);
        assert_eq!(editor.write().unwrap().to_string(), kept);
    }
}

#[test]
fn edits_of_a_tree_made_by_git() {
    let Some(env) = Env::new(false) else { return };
    let (a, b) = (env.blob("one\n"), env.blob("two\n"));
    let mut model = Model::default();
    for (p, m, id) in [
        ("dir/a", BLOB, a),
        ("dir/sub/b", EXEC, b),
        ("dir.txt", BLOB, a),
        ("x", LINK, b),
    ] {
        model.set(p, m, id);
    }
    let base: ObjectId = env.git_tree(&model).parse().unwrap();
    let mut editor = env.repo.tree_editor(Some(&base)).unwrap();
    // Nothing edited: the base itself, nothing written anew.
    assert_eq!(editor.write().unwrap(), base);
    editor.rename("dir/sub", "dir/other/sub").unwrap();
    editor.replace("x", EntryMode::BLOB, a).unwrap();
    model.rename("dir/sub", "dir/other/sub");
    model.set("x", BLOB, a);
    assert_eq!(editor.write().unwrap().to_string(), env.git_tree(&model));
    assert_eq!(
        editor.mode("dir/other/sub/b").unwrap(),
        Some(EntryMode::BLOB_EXECUTABLE)
    );
    assert_eq!(editor.mode("dir/sub").unwrap(), None);
    assert_eq!(editor.mode("dir/a/deeper").unwrap(), None);
}

#[test]
fn batch_apply() {
    let Some(env) = Env::new(false) else { return };
    let a = env.blob("a\n");
    let mut editor = env.repo.tree_editor(None).unwrap();
    editor
        .apply([
            TreeEdit::Insert {
                path: "x/y".into(),
                mode: EntryMode::BLOB,
                id: a,
            },
            TreeEdit::Set {
                path: "x/z".into(),
                mode: EntryMode::BLOB,
                id: a,
            },
            TreeEdit::Replace {
                path: "x/z".into(),
                mode: EntryMode::LINK,
                id: a,
            },
            TreeEdit::Rename {
                from: "x/y".into(),
                to: "w".into(),
            },
            TreeEdit::Remove {
                path: "nothing".into(),
            },
        ])
        .unwrap();
    let mut model = Model::default();
    model.set("w", BLOB, a);
    model.set("x/z", LINK, a);
    assert_eq!(editor.write().unwrap().to_string(), env.git_tree(&model));

    // A failing edit stops the batch; the ones before it stay done.
    let err = editor
        .apply([
            TreeEdit::Remove { path: "w".into() },
            TreeEdit::Insert {
                path: "x/z".into(),
                mode: EntryMode::BLOB,
                id: a,
            },
            TreeEdit::Remove { path: "x".into() },
        ])
        .unwrap_err();
    assert!(matches!(
        err,
        Error::TreeEditConflict {
            conflict: TreeConflict::AlreadyExists,
            ..
        }
    ));
    model.remove("w");
    assert_eq!(editor.write().unwrap().to_string(), env.git_tree(&model));

    // A cancelled token stops before the next edit and the next tree.
    let cancel = Cancel::new();
    let mut editor = env
        .repo
        .tree_editor(None)
        .unwrap()
        .with_cancel(cancel.clone());
    editor
        .apply([TreeEdit::Insert {
            path: "k".into(),
            mode: EntryMode::BLOB,
            id: a,
        }])
        .unwrap();
    cancel.cancel();
    let more = [TreeEdit::Remove { path: "k".into() }];
    assert!(matches!(editor.apply(more), Err(Error::Cancelled)));
    assert!(matches!(editor.write(), Err(Error::Cancelled)));
    assert_eq!(editor.mode("k").unwrap(), Some(EntryMode::BLOB));
}

#[test]
fn bad_paths_and_conflicts_are_typed_errors() {
    let Some(env) = Env::new(false) else { return };
    let a = env.blob("a\n");
    let mut editor = env.repo.tree_editor(None).unwrap();
    editor.insert("d/f", EntryMode::BLOB, a).unwrap();
    editor.insert("file", EntryMode::BLOB, a).unwrap();
    let before = editor.write().unwrap();

    let invalid = |path: &[u8], problem: TreePathProblem| (path.to_vec(), problem);
    for (path, problem) in [
        invalid(b"", TreePathProblem::Empty),
        invalid(b"/a", TreePathProblem::EmptyComponent),
        invalid(b"a/", TreePathProblem::EmptyComponent),
        invalid(b"a//b", TreePathProblem::EmptyComponent),
        invalid(b".", TreePathProblem::CurrentDirectory),
        invalid(b"a/./b", TreePathProblem::CurrentDirectory),
        invalid(b"..", TreePathProblem::ParentDirectory),
        invalid(b"a/../b", TreePathProblem::ParentDirectory),
        invalid(b".git", TreePathProblem::DotGit),
        invalid(b"a/.GIT/x", TreePathProblem::DotGit),
        invalid(b".GiT", TreePathProblem::DotGit),
        invalid(b"a\0b", TreePathProblem::Nul),
    ] {
        let expect = |r: rgit::Result<()>| match r {
            Err(Error::InvalidTreePath {
                problem: p,
                path: got,
            }) => {
                assert_eq!(p, problem, "{path:?}");
                assert_eq!(got.as_slice(), path.as_slice());
            }
            other => panic!("{path:?}: {other:?}"),
        };
        expect(editor.insert(&path, EntryMode::BLOB, a));
        expect(editor.set(&path, EntryMode::BLOB, a));
        expect(editor.replace(&path, EntryMode::BLOB, a));
        expect(editor.remove(&path).map(|_| ()));
        expect(editor.rename("file", &path));
        expect(editor.mode(&path).map(|_| ()));
    }
    // Names that only look similar are fine.
    for ok in [".gitignore", ".git2", "git", "a.git", "...", "a b"] {
        editor.insert(ok, EntryMode::BLOB, a).unwrap();
        editor.remove(ok).unwrap();
    }

    let conflict = |r: rgit::Result<()>, c: TreeConflict| match r {
        Err(Error::TreeEditConflict { conflict, .. }) => assert_eq!(conflict, c),
        other => panic!("{other:?}"),
    };
    conflict(
        editor.insert("file", EntryMode::BLOB, a),
        TreeConflict::AlreadyExists,
    );
    conflict(
        editor.insert("d", EntryMode::BLOB, a),
        TreeConflict::AlreadyExists,
    );
    conflict(
        editor.insert("file/x", EntryMode::BLOB, a),
        TreeConflict::NotADirectory,
    );
    conflict(
        editor.set("file/x/y", EntryMode::BLOB, a),
        TreeConflict::NotADirectory,
    );
    conflict(
        editor.replace("nope", EntryMode::BLOB, a),
        TreeConflict::NotFound,
    );
    conflict(
        editor.replace("new/dir/f", EntryMode::BLOB, a),
        TreeConflict::NotFound,
    );
    conflict(editor.rename("nope", "x"), TreeConflict::NotFound);
    conflict(editor.rename("file", "d"), TreeConflict::AlreadyExists);
    conflict(
        editor.rename("file", "file/x"),
        TreeConflict::MoveIntoItself,
    );
    conflict(editor.rename("d", "d/x/y"), TreeConflict::MoveIntoItself);
    conflict(editor.rename("d/f", "file/x"), TreeConflict::NotADirectory);
    assert!(!editor.remove("nope").unwrap());
    assert!(!editor.remove("file/x").unwrap());
    assert!(!editor.remove("a/b/c").unwrap());
    // Nothing of that changed the tree (and no directory was left over).
    assert_eq!(editor.write().unwrap(), before);

    // Modes: only the five of git; ids: only of the repository's hash.
    assert!(matches!(
        editor.insert("m", rgit::EntryMode::BLOB_EXECUTABLE, a),
        Ok(())
    ));
    let sha256 = ObjectId::from_hex(rgit::HashKind::Sha256, "00".repeat(32).as_bytes()).unwrap();
    assert!(matches!(
        editor.insert("h", EntryMode::BLOB, sha256),
        Err(Error::InvalidArgument { .. })
    ));
    assert!(matches!(
        env.repo.tree_editor(Some(&sha256)),
        Err(Error::InvalidArgument { .. })
    ));
    // Same ids, written again: the same result.
    assert_eq!(editor.write().unwrap(), editor.write().unwrap());
}

#[test]
fn damaged_trees_are_errors() {
    let Some(env) = Env::new(false) else { return };
    let a = env.blob("a\n");
    // Not a tree; not there.
    assert!(matches!(
        env.repo.tree_editor(Some(&a)),
        Err(Error::Corrupt { .. })
    ));
    let missing = ObjectId::from_hex(rgit::HashKind::Sha1, "12".repeat(20).as_bytes()).unwrap();
    assert!(matches!(
        env.repo.tree_editor(Some(&missing)),
        Err(Error::ObjectNotFound { .. })
    ));
    // A subtree that is missing is found when an edit needs it.
    let mut editor = env.repo.tree_editor(None).unwrap();
    editor.insert("d", EntryMode::TREE, missing).unwrap();
    editor.insert("e", EntryMode::BLOB, a).unwrap();
    assert!(matches!(
        editor.insert("d/f", EntryMode::BLOB, a),
        Err(Error::ObjectNotFound { .. })
    ));
    assert!(matches!(
        editor.remove("d/f"),
        Err(Error::ObjectNotFound { .. })
    ));
    assert!(editor.mode("e").unwrap().is_some());
    // A tree with a name twice, and one cut short.
    let raw = |entries: &[u8]| -> ObjectId {
        env.git(
            &["hash-object", "-t", "tree", "-w", "--literally", "--stdin"],
            entries,
            &[],
        )
        .parse()
        .unwrap()
    };
    let mut twice = Vec::new();
    for _ in 0..2 {
        twice.extend_from_slice(b"100644 same\0");
        twice.extend_from_slice(a.as_bytes());
    }
    assert!(matches!(
        env.repo.tree_editor(Some(&raw(&twice))),
        Err(Error::Corrupt { .. })
    ));
    assert!(matches!(
        env.repo.tree_editor(Some(&raw(b"100644 short\0abc"))),
        Err(Error::Corrupt { .. })
    ));
}

const STUB: &str = "#!/bin/sh\n\
case \"$*\" in\n\
*-bsau*) n=$(wc -c | tr -d ' '); echo '[GNUPG:] SIG_CREATED D 1 8 00 1 X' >&2;\n\
  printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nlen%s\\n-----END PGP SIGNATURE-----\\n' \"$n\";;\n\
*) cat >/dev/null; exit 1;;\n\
esac\n";

fn who(name: &str, email: &str, seconds: i64, offset: i32) -> Signature {
    Signature::new(name, email).with_time(Time {
        seconds,
        offset_minutes: offset,
    })
}

struct Ident<'a> {
    author: (&'a str, &'a str, i64, i32, &'a str),
    committer: (&'a str, &'a str, i64, i32, &'a str),
}

fn ident_env(i: &Ident<'_>) -> Vec<(&'static str, String)> {
    vec![
        ("GIT_AUTHOR_NAME", i.author.0.to_owned()),
        ("GIT_AUTHOR_EMAIL", i.author.1.to_owned()),
        ("GIT_AUTHOR_DATE", format!("@{} {}", i.author.2, i.author.4)),
        ("GIT_COMMITTER_NAME", i.committer.0.to_owned()),
        ("GIT_COMMITTER_EMAIL", i.committer.1.to_owned()),
        (
            "GIT_COMMITTER_DATE",
            format!("@{} {}", i.committer.2, i.committer.4),
        ),
    ]
}

/// `git commit-tree` with `args` and `message` on stdin.
fn git_commit(env: &Env, i: &Ident<'_>, args: &[&str], message: &[u8]) -> String {
    let vars = ident_env(i);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.git(args, message, &vars)
}

fn commits(sha256: bool) {
    let Some(env) = Env::new(sha256) else { return };
    let a = env.blob("a\n");
    let mut editor = env.repo.tree_editor(None).unwrap();
    editor.insert("f", EntryMode::BLOB, a).unwrap();
    let tree = editor.write().unwrap();
    let tree_hex = tree.to_string();
    let stub = env.fx.work_dir().join("gpg-stub");
    let stub = stub.to_str().unwrap();
    let plain = Ident {
        author: ("Ada Author", "ada@example.com", 1_700_000_000, 0, "+0000"),
        committer: (
            "Cy Committer",
            "cy@example.com",
            1_700_000_100,
            330,
            "+0530",
        ),
    };
    let mut parents: Vec<ObjectId> = Vec::new();
    let check = |ident: &Ident<'_>, message: &[u8], extra: &[&str], c: NewCommit| {
        let mut args = vec!["commit-tree", tree_hex.as_str()];
        args.extend_from_slice(extra);
        let theirs = git_commit(&env, ident, &args, message);
        let ours = env.repo.commit_tree(c).unwrap();
        if ours.to_string() != theirs {
            let t: ObjectId = theirs.parse().unwrap();
            panic!(
                "{:?}\n{:?}",
                String::from_utf8_lossy(&env.repo.find_object(&ours).unwrap().data),
                String::from_utf8_lossy(&env.repo.find_object(&t).unwrap().data)
            );
        }
        ours
    };
    let new = |ident: &Ident<'_>, message: &[u8]| {
        NewCommit::new(
            tree,
            who(
                ident.author.0,
                ident.author.1,
                ident.author.2,
                ident.author.3,
            ),
            who(
                ident.committer.0,
                ident.committer.1,
                ident.committer.2,
                ident.committer.3,
            ),
            message,
        )
    };

    // A root commit; time zones east and west; a message without a final
    // line feed, an empty one, a long one with blank lines.
    let root = check(&plain, b"root\n", &[], new(&plain, b"root\n"));
    parents.push(root);
    let west = Ident {
        author: (
            "Ada Author",
            "ada@example.com",
            1_600_000_000,
            -420,
            "-0700",
        ),
        committer: ("Cy Committer", "cy@example.com", 86_400, 0, "+0000"),
    };
    check(&west, b"no newline", &[], new(&west, b"no newline"));
    check(&west, b"", &[], new(&west, b""));
    let long = "subject\n\nbody line\n\n\nmore \u{fc}\u{20ac} text\n";
    check(&plain, long.as_bytes(), &[], new(&plain, long.as_bytes()));

    // Parents: one, two, and a repeated one that is ignored.
    let root_hex = root.to_string();
    let second = check(
        &plain,
        b"second\n",
        &["-p", &root_hex],
        new(&plain, b"second\n").parent(root),
    );
    check(
        &plain,
        b"merge\n",
        &["-p", &root_hex, "-p", &second.to_string()],
        new(&plain, b"merge\n").parents([root, second]),
    );
    check(
        &plain,
        b"dup\n",
        &["-p", &root_hex, "-p", &root_hex],
        new(&plain, b"dup\n").parent(root).parent(root),
    );

    // The encoding header, with a message in that encoding.
    let latin1 = b"caf\xe9\n";
    let theirs = {
        let mut args = vec!["-c", "i18n.commitEncoding=ISO-8859-1", "commit-tree"];
        args.push(tree_hex.as_str());
        git_commit(&env, &plain, &args, latin1)
    };
    let ours = env
        .repo
        .commit_tree(new(&plain, latin1).encoding("ISO-8859-1"))
        .unwrap();
    assert_eq!(ours.to_string(), theirs);
    assert_eq!(
        env.repo.find_commit(&ours).unwrap().encoding.unwrap(),
        "ISO-8859-1"
    );

    // Not UTF-8 and no encoding: git stores the bytes as ISO-8859-1 text.
    check(&plain, latin1, &[], new(&plain, latin1));

    // Signed: the callback gets the bytes of the unsigned commit.
    let unsigned = check(&plain, b"signed\n", &[], new(&plain, b"signed\n"));
    let payload = env.repo.find_object(&unsigned).unwrap().data;
    let signer = {
        let payload = payload.clone();
        Box::new(move |bytes: &[u8]| {
            assert_eq!(bytes, payload.as_slice());
            Ok(format!(
                "-----BEGIN PGP SIGNATURE-----\n\nlen{}\n-----END PGP SIGNATURE-----\n",
                bytes.len()
            )
            .into_bytes())
        })
    };
    let program = format!("gpg.program={stub}");
    let mut args = vec!["-c", program.as_str()];
    args.extend_from_slice(&["commit-tree", tree_hex.as_str(), "-S"]);
    let theirs = git_commit(&env, &plain, &args, b"signed\n");
    let ours = env
        .repo
        .commit_tree(new(&plain, b"signed\n").sign(signer))
        .unwrap();
    assert_eq!(ours.to_string(), theirs);
    let text = String::from_utf8(env.repo.find_object(&ours).unwrap().data).unwrap();
    let header = if sha256 {
        "\ngpgsig-sha256 "
    } else {
        "\ngpgsig "
    };
    assert!(text.contains(header), "{text}");
    assert!(text.contains(" len"), "{text}");
    // Signed merge commit with an encoding, all together.
    let mut args = vec![
        "-c",
        program.as_str(),
        "-c",
        "i18n.commitEncoding=ISO-8859-1",
    ];
    let second_hex = second.to_string();
    args.extend_from_slice(&[
        "commit-tree",
        tree_hex.as_str(),
        "-S",
        "-p",
        &root_hex,
        "-p",
        &second_hex,
    ]);
    let theirs = git_commit(&env, &plain, &args, latin1);
    let ours = env
        .repo
        .commit_tree(
            new(&plain, latin1)
                .parents([root, second])
                .encoding("ISO-8859-1")
                .sign(Box::new(|bytes: &[u8]| {
                    Ok(format!(
                        "-----BEGIN PGP SIGNATURE-----\n\nlen{}\n-----END PGP SIGNATURE-----",
                        bytes.len()
                    )
                    .into_bytes())
                })),
        )
        .unwrap();
    assert_eq!(ours.to_string(), theirs);

    // A failing signer writes nothing and says why.
    let err = env
        .repo
        .commit_tree(new(&plain, b"never\n").sign(Box::new(|_| Err("no key".into()))))
        .unwrap_err();
    assert!(matches!(&err, Error::Refused { diagnostics, .. } if diagnostics[0].text == "no key"));

    // The commit reads back as given.
    let c = env.repo.find_commit(&second).unwrap();
    assert_eq!(c.tree, tree);
    assert_eq!(c.parents, vec![root]);
    assert_eq!(
        c.committer.time,
        Some(Time {
            seconds: 1_700_000_100,
            offset_minutes: 330
        })
    );
    assert_eq!(c.author.name, "Ada Author");

    // Bad input.
    let bad = |c: NewCommit| env.repo.commit_tree(c).unwrap_err();
    let nameless = NewCommit::new(tree, who("", "e@x", 1, 0), who("c", "e@x", 1, 0), "x");
    assert!(matches!(bad(nameless), Error::InvalidArgument { .. }));
    assert!(matches!(
        bad(NewCommit::new(
            tree,
            who("a<b", "e@x", 1, 0),
            who("c", "e@x", 1, 0),
            "x"
        )),
        Error::InvalidArgument { .. }
    ));
    assert!(matches!(
        bad(NewCommit::new(
            tree,
            Signature::new("a", "e@x"),
            who("c", "e@x", 1, 0),
            "x"
        )),
        Error::InvalidArgument { .. }
    ));
    assert!(matches!(
        bad(new(&plain, b"x").parent(tree)),
        Error::Corrupt { .. }
    ));
    assert!(matches!(
        bad(NewCommit::new(
            root,
            who("a", "e", 1, 0),
            who("a", "e", 1, 0),
            "x"
        )),
        Error::Corrupt { .. }
    ));
    let missing = ObjectId::from_hex(
        env.repo.object_format(),
        "12".repeat(env.repo.object_format().byte_len()).as_bytes(),
    )
    .unwrap();
    assert!(matches!(
        bad(new(&plain, b"x").parent(missing)),
        Error::ObjectNotFound { .. }
    ));
    assert!(matches!(
        bad(NewCommit::new(
            missing,
            who("a", "e", 1, 0),
            who("a", "e", 1, 0),
            "x"
        )),
        Error::ObjectNotFound { .. }
    ));
}

#[test]
fn commit_tree_matches_commit_tree_sha1() {
    commits(false);
}

#[test]
fn commit_tree_matches_commit_tree_sha256() {
    commits(true);
}
