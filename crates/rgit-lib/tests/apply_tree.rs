// SPDX-License-Identifier: MIT
//! `Repository::apply_to_tree` against the reference `git`: a corpus of
//! patches (made by `git diff` and `git format-patch`) applied with `git
//! apply --cached` to an index read from a tree, followed by `git
//! write-tree`, and with the facade; the same tree, the same failure,
//! the same rejected files, the same conflicted paths.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rgit::{
    ApplyOptions, Cancel, Error, ObjectId, OpenOptions, Repository, TreeApplyOutcome,
    WhitespaceAction,
};

#[allow(dead_code)]
fn assert_send() {
    fn is_send<T: Send>() {}
    is_send::<TreeApplyOutcome>();
    is_send::<rgit::FileRejects>();
    is_send::<rgit::ApplyConflict>();
    is_send::<rgit::ConflictStage>();
}

/// A file of a scenario: path, content, kind (`b'f'` file, `b'x'`
/// executable, `b'l'` symbolic link).
type F = (&'static str, Vec<u8>, u8);

fn f(path: &'static str, text: &str) -> F {
    (path, text.as_bytes().to_vec(), b'f')
}

fn x(path: &'static str, text: &str) -> F {
    (path, text.as_bytes().to_vec(), b'x')
}

fn lines(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

/// What an application did, in the terms both sides can tell.
#[derive(Debug, PartialEq, Eq, Clone)]
enum Result_ {
    Applied(String),
    Rejected(String, BTreeSet<String>),
    Conflicted(BTreeSet<String>),
    Failed,
}

impl Result_ {
    fn kind(&self) -> &'static str {
        match self {
            Result_::Applied(_) => "applied",
            Result_::Rejected(..) => "rejected",
            Result_::Conflicted(_) => "conflicted",
            Result_::Failed => "failed",
        }
    }
}

struct Env {
    root: tempfile::TempDir,
    git: PathBuf,
}

impl Env {
    fn new(sha256: bool) -> Option<Env> {
        let git = rgit_difftest::env::reference_git()?;
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("home")).unwrap();
        std::fs::create_dir(root.path().join("w")).unwrap();
        let env = Env { root, git };
        let mut args = vec!["init", "-q"];
        if sha256 {
            args.push("--object-format=sha256");
        }
        env.run(&args, b"", &[]);
        Some(env)
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("w")
    }

    fn cmd(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        self.cmd_in(&self.work(), args, env)
    }

    fn cmd_in(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(&self.git);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_INDEX_FILE", self.root.path().join("idx"))
            .env("GIT_AUTHOR_NAME", "A U Thor")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A U Thor")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .current_dir(dir)
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "user.useConfigOnly=false",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }

    fn output(&self, args: &[&str], stdin: &[u8]) -> std::process::Output {
        let mut child = self.cmd(args, &[]).spawn().unwrap();
        let mut sin = child.stdin.take().unwrap();
        let data = stdin.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = sin.write_all(&data);
        });
        let out = child.wait_with_output().unwrap();
        writer.join().unwrap();
        out
    }

    fn run(&self, args: &[&str], stdin: &[u8], _env: &[(&str, &str)]) -> Vec<u8> {
        let out = self.output(args, stdin);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.run(args, b"", &[]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    /// Makes the work tree hold exactly `files` and commits it; returns
    /// the commit.
    fn commit(&self, files: &[F]) -> String {
        for entry in std::fs::read_dir(self.work()).unwrap() {
            let p = entry.unwrap().path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() && !p.is_symlink() {
                std::fs::remove_dir_all(&p).unwrap();
            } else {
                std::fs::remove_file(&p).unwrap();
            }
        }
        // Without symbolic links and an executable bit in the file system
        // (Windows), those entries are set in the index instead.
        #[cfg(not(unix))]
        let mut links: Vec<String> = Vec::new();
        for (path, data, kind) in files {
            let full = self.work().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            match kind {
                b'l' => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(String::from_utf8_lossy(data).as_ref(), &full)
                        .unwrap();
                    #[cfg(not(unix))]
                    {
                        let id = String::from_utf8(self.run(
                            &["hash-object", "-w", "--stdin"],
                            data,
                            &[],
                        ))
                        .unwrap();
                        links.push(format!("120000,{},{path}", id.trim_end()));
                    }
                }
                _ => {
                    std::fs::write(&full, data).unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = if *kind == b'x' { 0o755 } else { 0o644 };
                        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode))
                            .unwrap();
                    }
                }
            }
        }
        self.run(&["add", "-A", "-f", "."], b"", &[]);
        #[cfg(not(unix))]
        {
            for info in &links {
                self.run(&["update-index", "--add", "--cacheinfo", info], b"", &[]);
            }
            for (path, _, kind) in files {
                match kind {
                    b'l' => {}
                    b'x' => {
                        self.run(&["update-index", "--chmod=+x", path], b"", &[]);
                    }
                    _ => {
                        self.run(&["update-index", "--chmod=-x", path], b"", &[]);
                    }
                }
            }
        }
        self.run(&["commit", "-q", "--allow-empty", "-m", "c"], b"", &[]);
        self.text(&["rev-parse", "HEAD"])
    }

    fn tree(&self, commit: &str) -> String {
        self.text(&["rev-parse", &format!("{commit}^{{tree}}")])
    }

    fn clean_rejects(&self) {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|e| e == "rej") {
                    out.push(p);
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.work(), &mut found);
        for p in found {
            std::fs::remove_file(p).unwrap();
        }
    }

    fn rejects(&self) -> BTreeSet<String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                if p.is_dir() {
                    walk(root, &p, out);
                } else if p.extension().is_some_and(|e| e == "rej") {
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    out.insert(rel.trim_end_matches(".rej").to_owned());
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.work(), &self.work(), &mut out);
        out
    }

    /// `git read-tree`, `git apply --cached`, `git write-tree`.
    fn reference(&self, tree: Option<&str>, args: &[&str], patch: &[u8]) -> Result_ {
        let _ = std::fs::remove_file(self.root.path().join("idx"));
        self.clean_rejects();
        match tree {
            Some(t) => self.run(&["read-tree", t], b"", &[]),
            None => self.run(&["read-tree", "--empty"], b"", &[]),
        };
        if args.contains(&"--reject") {
            return self.reference_reject(tree, args, patch);
        }
        let mut full = vec!["apply", "--cached"];
        full.extend_from_slice(args);
        let out = self.output(&full, patch);
        let rejects = self.rejects();
        self.clean_rejects();
        if out.status.success() {
            return Result_::Applied(self.text(&["write-tree"]));
        }
        if !rejects.is_empty() {
            return Result_::Rejected(self.text(&["write-tree"]), rejects);
        }
        let unmerged = self.output(&["ls-files", "-u"], b"");
        let unmerged: BTreeSet<String> = String::from_utf8_lossy(&unmerged.stdout)
            .lines()
            .map(|l| l.split('\t').nth(1).unwrap().to_owned())
            .collect();
        if !unmerged.is_empty() {
            return Result_::Conflicted(unmerged);
        }
        Result_::Failed
    }

    /// `git apply --cached --reject` leaves the index as it was (git
    /// exits before it writes it), so the reference for the partial
    /// result is `git apply --reject` in a work tree that holds the
    /// tree, staged afterwards without the `.rej` files.
    fn reference_reject(&self, tree: Option<&str>, args: &[&str], patch: &[u8]) -> Result_ {
        let dir = self.root.path().join("scratch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let git_dir = self.work().join(".git");
        let wt = |this: &Env, a: &[&str], stdin: &[u8]| {
            let mut cmd = this.cmd_in(
                &dir,
                a,
                &[
                    ("GIT_DIR", git_dir.to_str().unwrap()),
                    ("GIT_WORK_TREE", dir.to_str().unwrap()),
                ],
            );
            let mut child = cmd.spawn().unwrap();
            child.stdin.take().unwrap().write_all(stdin).unwrap();
            child.wait_with_output().unwrap()
        };
        let _ = std::fs::remove_file(self.root.path().join("idx"));
        match tree {
            Some(t) => assert!(wt(self, &["read-tree", t], b"").status.success()),
            None => assert!(wt(self, &["read-tree", "--empty"], b"").status.success()),
        }
        assert!(
            wt(self, &["checkout-index", "-a", "-f"], b"")
                .status
                .success()
        );
        let mut full = vec!["apply"];
        full.extend_from_slice(args);
        let out = wt(self, &full, patch);
        if out.status.success() {
            panic!("--reject without rejects in a case that expects some");
        }
        let mut rejects = BTreeSet::new();
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|e| e == "rej") {
                    rejects.insert(
                        p.strip_prefix(&dir)
                            .unwrap()
                            .to_string_lossy()
                            .trim_end_matches(".rej")
                            .to_owned(),
                    );
                    std::fs::remove_file(&p).unwrap();
                }
            }
        }
        if rejects.is_empty() {
            return Result_::Failed;
        }
        assert!(wt(self, &["add", "-A", "-f", "."], b"").status.success());
        let w = wt(self, &["write-tree"], b"");
        assert!(w.status.success());
        Result_::Rejected(
            String::from_utf8(w.stdout).unwrap().trim().to_owned(),
            rejects,
        )
    }

    fn facade(
        &self,
        repo: &Repository,
        tree: Option<&str>,
        patch: &[u8],
        opts: &ApplyOptions,
    ) -> Result_ {
        let id = tree.map(|t| t.parse::<ObjectId>().unwrap());
        match repo.apply_to_tree(id.as_ref(), patch, opts) {
            Ok(TreeApplyOutcome::Applied { tree, .. }) => Result_::Applied(tree.to_hex()),
            Ok(TreeApplyOutcome::Rejected { tree, rejects, .. }) => Result_::Rejected(
                tree.to_hex(),
                rejects.iter().map(|r| r.path.to_string()).collect(),
            ),
            Ok(TreeApplyOutcome::Conflicted { conflicts, .. }) => {
                Result_::Conflicted(conflicts.iter().map(|c| c.path.to_string()).collect())
            }
            Ok(other) => panic!("unknown outcome {other:?}"),
            Err(Error::Conflict { .. } | Error::Refused { .. } | Error::InvalidArgument { .. }) => {
                Result_::Failed
            }
            Err(e) => panic!("unexpected error {e:?}"),
        }
    }
}

/// One corpus entry.
struct Case {
    name: &'static str,
    /// The files of the commit the patch is made from.
    a: Vec<F>,
    /// The files of the commit the patch leads to.
    b: Vec<F>,
    /// The files of the tree the patch is applied to (default `a`).
    target: Option<Vec<F>>,
    /// `git diff` arguments (`format-patch` for a mail).
    diff: &'static [&'static str],
    /// Changes the patch text.
    edit: Option<fn(Vec<u8>) -> Vec<u8>>,
    /// `git apply` arguments and what they mean for the facade.
    args: &'static [&'static str],
    opts: fn() -> ApplyOptions,
    /// What both must do.
    expect: &'static str,
    /// Apply to the empty tree.
    empty: bool,
    /// A fixed patch instead of one from `git diff`.
    patch: Option<&'static [u8]>,
}

impl Case {
    fn new(name: &'static str, a: Vec<F>, b: Vec<F>) -> Case {
        Case {
            name,
            a,
            b,
            target: None,
            diff: &["--binary"],
            edit: None,
            args: &[],
            opts: ApplyOptions::new,
            expect: "applied",
            empty: false,
            patch: None,
        }
    }
    fn target(mut self, t: Vec<F>) -> Case {
        self.target = Some(t);
        self
    }
    fn diff(mut self, d: &'static [&'static str]) -> Case {
        self.diff = d;
        self
    }
    fn edit(mut self, e: fn(Vec<u8>) -> Vec<u8>) -> Case {
        self.edit = Some(e);
        self
    }
    fn with(
        mut self,
        args: &'static [&'static str],
        opts: fn() -> ApplyOptions,
        expect: &'static str,
    ) -> Case {
        self.args = args;
        self.opts = opts;
        self.expect = expect;
        self
    }
    fn expect(mut self, e: &'static str) -> Case {
        self.expect = e;
        self
    }
}

/// Name, `git apply` arguments, options, what must happen.
type WsCase = (
    &'static str,
    &'static [&'static str],
    fn() -> ApplyOptions,
    &'static str,
);

fn corpus() -> Vec<Case> {
    let l10 = lines(10);
    let l10_changed = l10.replace("line 5\n", "line five\n");
    let l20 = lines(20);
    let l20_two = l20
        .replace("line 3\n", "line three\n")
        .replace("line 17\n", "line seventeen\n");
    let bin_a: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
    let mut bin_b = bin_a.clone();
    bin_b[1500] ^= 0xff;
    bin_b.extend_from_slice(b"\0tail");
    let ws_b = "line 1\ntrailing space \nline 3\n";

    let mut v = vec![
        Case::new(
            "add",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("new.txt", "hello\n")],
        ),
        Case::new(
            "add-in-new-dirs",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("a/b/c/new.txt", "x\n")],
        ),
        Case::new(
            "delete",
            vec![f("keep", "k\n"), f("old.txt", "bye\n")],
            vec![f("keep", "k\n")],
        ),
        Case::new(
            "delete-last-in-dir",
            vec![f("d/e/only.txt", "bye\n"), f("keep", "k\n")],
            vec![f("keep", "k\n")],
        ),
        Case::new(
            "modify",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        ),
        Case::new(
            "modify-two-hunks",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20_two)],
        ),
        Case::new(
            "modify-no-newline",
            vec![f("m.txt", "a\nb")],
            vec![f("m.txt", "a\nc")],
        ),
        Case::new(
            "add-newline",
            vec![f("m.txt", "a\nb")],
            vec![f("m.txt", "a\nb\n")],
        ),
        Case::new(
            "empty-file",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("empty", "")],
        ),
        Case::new("rename", vec![f("o.txt", &l10)], vec![f("n.txt", &l10)])
            .diff(&["--binary", "-M"]),
        Case::new(
            "rename-into-dir",
            vec![f("o.txt", &l10)],
            vec![f("sub/n.txt", &l10)],
        )
        .diff(&["--binary", "-M"]),
        Case::new(
            "rename-edit",
            vec![f("o.txt", &l10)],
            vec![f("n.txt", &l10_changed)],
        )
        .diff(&["--binary", "-M"]),
        Case::new(
            "copy",
            vec![f("o.txt", &l10)],
            vec![f("o.txt", &l10), f("c.txt", &l10)],
        )
        .diff(&["--binary", "-C", "--find-copies-harder"]),
        Case::new(
            "mode-exec",
            vec![f("s.sh", "echo\n")],
            vec![x("s.sh", "echo\n")],
        ),
        Case::new(
            "mode-unexec-edit",
            vec![x("s.sh", "echo\n")],
            vec![f("s.sh", "echo hi\n")],
        ),
        Case::new(
            "add-exec",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), x("run.sh", "go\n")],
        ),
        Case::new(
            "symlink-add",
            vec![f("t", "target\n")],
            vec![f("t", "target\n"), ("l", b"t".to_vec(), b'l')],
        ),
        Case::new(
            "symlink-change",
            vec![("l", b"t".to_vec(), b'l')],
            vec![("l", b"u".to_vec(), b'l')],
        ),
        Case::new(
            "binary-add",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), ("b.bin", bin_a.clone(), b'f')],
        ),
        Case::new(
            "binary-modify",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        ),
        Case::new(
            "binary-delete",
            vec![("b.bin", bin_a.clone(), b'f'), f("keep", "k\n")],
            vec![f("keep", "k\n")],
        ),
        Case::new(
            "binary-no-data",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        )
        .diff(&[])
        .expect("failed"),
        Case::new(
            "multi",
            vec![
                f("a.txt", &l10),
                f("d/b.txt", &l20),
                f("gone", "x\n"),
                f("r.txt", "r\n"),
            ],
            vec![
                f("a.txt", &l10_changed),
                f("d/b.txt", &l20_two),
                f("new/n", "n\n"),
                f("rr.txt", "r\n"),
            ],
        )
        .diff(&["--binary", "-M"]),
        Case::new(
            "file-to-dir",
            vec![f("p", "file\n")],
            vec![f("p/q", "inside\n")],
        ),
        Case::new(
            "dir-to-file",
            vec![f("p/q", "inside\n")],
            vec![f("p", "file\n")],
        ),
        Case::new(
            "add-onto-empty-tree",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("n", "n\n")],
        ),
        Case::new(
            "format-patch",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed), f("n.txt", "n\n")],
        )
        .diff(&["format-patch"]),
        Case::new(
            "in-subdir-directory",
            vec![f("sub/m.txt", &l10)],
            vec![f("sub/m.txt", &l10_changed)],
        )
        .diff(&["--binary", "--relative=sub"])
        .with(
            &["--directory=sub"],
            || ApplyOptions::new().directory("sub"),
            "applied",
        ),
        Case::new(
            "no-prefix-p0",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .diff(&["--no-prefix"])
        .with(&["-p0"], || ApplyOptions::new().strip(0), "applied"),
        Case::new(
            "prefix-p0-wrong",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .with(&["-p0"], || ApplyOptions::new().strip(0), "failed"),
        Case::new(
            "p2",
            vec![f("x/y/m.txt", &l10)],
            vec![f("x/y/m.txt", &l10_changed)],
        )
        .diff(&["--binary", "--src-prefix=a/q/", "--dst-prefix=b/q/"])
        .with(&["-p2"], || ApplyOptions::new().strip(2), "applied"),
        Case::new(
            "reverse",
            vec![f("m.txt", &l10_changed)],
            vec![f("m.txt", &l10)],
        )
        .target(vec![f("m.txt", &l10)])
        .with(&["-R"], || ApplyOptions::new().reverse(true), "applied"),
        Case::new(
            "reverse-binary",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        )
        .target(vec![("b.bin", bin_b.clone(), b'f')])
        .with(&["-R"], || ApplyOptions::new().reverse(true), "applied"),
        Case::new(
            "empty-patch",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10)],
        )
        .expect("failed"),
        Case::new("garbage", vec![f("m.txt", &l10)], vec![f("m.txt", &l10)])
            .edit(|_| b"hello\nworld\n".to_vec())
            .expect("failed"),
        Case::new(
            "truncated",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .edit(|p| p[..p.len() - 12].to_vec())
        .expect("failed"),
    ];
    // Empty base tree.
    let mut c = Case::new(
        "empty-base",
        vec![],
        vec![f("n.txt", "n\n"), f("d/m", "m\n")],
    );
    c.empty = true;
    v.push(c);
    let mut c = Case::new(
        "empty-base-modify-fails",
        vec![f("n.txt", "n\n")],
        vec![f("n.txt", "m\n")],
    )
    .expect("failed");
    c.empty = true;
    v.push(c);

    // Patches that do not apply, with and without --reject.
    let moved = l20_two.replace("line 17\n", "line 17 moved\n");
    v.push(
        Case::new(
            "no-apply",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20_two)],
        )
        .target(vec![f("m.txt", &moved)])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "reject-one-hunk",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20_two)],
        )
        .target(vec![f("m.txt", &moved)])
        .with(
            &["--reject"],
            || ApplyOptions::new().reject(true),
            "rejected",
        ),
    );
    v.push(
        Case::new(
            "reject-two-files",
            vec![f("m.txt", &l20), f("o.txt", &l10), f("fine.txt", "x\n")],
            vec![
                f("m.txt", &l20_two),
                f("o.txt", &l10_changed),
                f("fine.txt", "y\n"),
            ],
        )
        .target(vec![
            f("m.txt", &moved),
            f("o.txt", &l10.replace("line 5\n", "other\n")),
            f("fine.txt", "x\n"),
        ])
        .with(
            &["--reject"],
            || ApplyOptions::new().reject(true),
            "rejected",
        ),
    );
    v.push(
        Case::new(
            "missing-file",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .target(vec![f("other", "x\n")])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "add-existing",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("n", "n\n")],
        )
        .target(vec![f("keep", "k\n"), f("n", "different\n")])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "binary-mismatch",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        )
        .target(vec![("b.bin", bin_b.clone(), b'f')])
        .expect("failed"),
    );

    // Fuzz and context options.
    let ctx_changed = l10.replace("line 2\n", "line two\n");
    v.push(
        Case::new(
            "context-mismatch",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .target(vec![f("m.txt", &ctx_changed)])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "context-c1",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .target(vec![f("m.txt", &ctx_changed)])
        .with(&["-C1"], || ApplyOptions::new().context(1), "applied"),
    );
    v.push(
        Case::new(
            "unidiff-zero-needed",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20_two)],
        )
        .diff(&["--binary", "-U0"])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "unidiff-zero",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20_two)],
        )
        .diff(&["--binary", "-U0"])
        .with(
            &["--unidiff-zero"],
            || ApplyOptions::new().unidiff_zero(true),
            "applied",
        ),
    );
    v.push(
        Case::new(
            "recount-needed",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .edit(|p| {
            String::from_utf8(p)
                .unwrap()
                .replace("@@ -2,7 +2,7 @@", "@@ -2,7 +2,9 @@")
                .into_bytes()
        })
        .expect("failed"),
    );
    v.push(
        Case::new(
            "recount",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .edit(|p| {
            String::from_utf8(p)
                .unwrap()
                .replace("@@ -2,7 +2,7 @@", "@@ -2,7 +2,9 @@")
                .into_bytes()
        })
        .with(
            &["--recount"],
            || ApplyOptions::new().recount(true),
            "applied",
        ),
    );
    let spaced = l10.replace("line 4\n", "line  4\n");
    v.push(
        Case::new(
            "space-mismatch",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .target(vec![f("m.txt", &spaced)])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "ignore-space-change",
            vec![f("m.txt", &l10)],
            vec![f("m.txt", &l10_changed)],
        )
        .target(vec![f("m.txt", &spaced)])
        .with(
            &["--ignore-space-change"],
            || ApplyOptions::new().ignore_space_change(true),
            "applied",
        ),
    );

    // Whitespace.
    let wa = vec![f("w.txt", "line 1\nline 3\n")];
    let wb = vec![f("w.txt", ws_b)];
    let ws_cases: [WsCase; 6] = [
        (
            "ws-nowarn",
            &["--whitespace=nowarn"],
            || ApplyOptions::new().whitespace(WhitespaceAction::Ignore),
            "applied",
        ),
        (
            "ws-warn",
            &["--whitespace=warn"],
            || ApplyOptions::new().whitespace(WhitespaceAction::Warn),
            "applied",
        ),
        (
            "ws-fix",
            &["--whitespace=fix"],
            || ApplyOptions::new().whitespace(WhitespaceAction::Fix),
            "applied",
        ),
        (
            "ws-error",
            &["--whitespace=error"],
            || ApplyOptions::new().whitespace(WhitespaceAction::ErrorFirst),
            "failed",
        ),
        (
            "ws-error-all",
            &["--whitespace=error-all"],
            || ApplyOptions::new().whitespace(WhitespaceAction::Error),
            "failed",
        ),
        ("ws-default", &[], ApplyOptions::new, "applied"),
    ];
    for (name, args, opts, expect) in ws_cases {
        v.push(Case::new(name, wa.clone(), wb.clone()).with(args, opts, expect));
    }
    v.push(
        Case::new(
            "ws-fix-new-file",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("n.txt", "a \n\tb\n        c\n\n\n")],
        )
        .with(
            &["--whitespace=fix"],
            || ApplyOptions::new().whitespace(WhitespaceAction::Fix),
            "applied",
        ),
    );
    v.push(
        Case::new(
            "ws-error-new-file",
            vec![f("keep", "k\n")],
            vec![f("keep", "k\n"), f("n.txt", "a \n\tb\n        c\n\n\n")],
        )
        .with(
            &["--whitespace=error"],
            || ApplyOptions::new().whitespace(WhitespaceAction::ErrorFirst),
            "failed",
        ),
    );
    v.push(
        Case::new(
            "ws-attr-off",
            vec![f(".gitattributes", "*.txt -whitespace\n"), f("keep", "k\n")],
            vec![
                f(".gitattributes", "*.txt -whitespace\n"),
                f("keep", "k\n"),
                f("n.txt", "a \n"),
            ],
        )
        .with(
            &["--whitespace=error"],
            || ApplyOptions::new().whitespace(WhitespaceAction::ErrorFirst),
            "applied",
        ),
    );

    // Three-way.
    let side = l20.replace("line 4\n", "line four\n");
    let side_far = l20
        .replace("line 4\n", "line four\n")
        .replace("line 5\n", "line five\n");
    let _ = side_far;
    let mid_a = l20.clone();
    let mid_b = l20.replace("line 10\n", "line ten\n");
    let mid_target = l20
        .replace("line 10\n", "line 10!\n")
        .replace("line 8\n", "line eight\n");
    let _ = (&mid_a, &mid_b, &mid_target);
    v.push(
        Case::new(
            "3way-needed",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .target(vec![f(
            "m.txt",
            &l20.replace("line 2\n", "line two\n")
                .replace("line 9\n", "line nine\n"),
        )])
        .expect("failed"),
    );
    v.push(
        Case::new(
            "3way-clean",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .target(vec![f(
            "m.txt",
            &l20.replace("line 2\n", "line two\n")
                .replace("line 9\n", "line nine\n"),
        )])
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-conflict",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .target(vec![f("m.txt", &l20.replace("line 5\n", "line FIVE\n"))])
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "conflicted",
        ),
    );
    v.push(
        Case::new(
            "3way-theirs",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .target(vec![f("m.txt", &l20.replace("line 5\n", "line FIVE\n"))])
        .with(
            &["--3way", "--theirs"],
            || {
                ApplyOptions::new()
                    .three_way(true)
                    .favor(rgit::ApplyFavor::Theirs)
            },
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-ours",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .target(vec![f("m.txt", &l20.replace("line 5\n", "line FIVE\n"))])
        .with(
            &["--3way", "--ours"],
            || {
                ApplyOptions::new()
                    .three_way(true)
                    .favor(rgit::ApplyFavor::Ours)
            },
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-union",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .target(vec![f("m.txt", &l20.replace("line 5\n", "line FIVE\n"))])
        .with(
            &["--3way", "--union"],
            || {
                ApplyOptions::new()
                    .three_way(true)
                    .favor(rgit::ApplyFavor::Union)
            },
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-already-applies",
            vec![f("m.txt", &l20)],
            vec![f("m.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-two-files",
            vec![f("a.txt", &l20), f("b.txt", &l20)],
            vec![
                f("a.txt", &l20.replace("line 5\n", "line five\n")),
                f("b.txt", &l20.replace("line 5\n", "line five\n")),
            ],
        )
        .target(vec![
            f(
                "a.txt",
                &l20.replace("line 2\n", "line two\n")
                    .replace("line 9\n", "line nine\n"),
            ),
            f("b.txt", &l20.replace("line 5\n", "line FIVE\n")),
        ])
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "conflicted",
        ),
    );
    let mut bin_c = bin_a.clone();
    bin_c[7] ^= 0x55;
    v.push(
        Case::new(
            "3way-binary-conflict",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        )
        .target(vec![("b.bin", bin_c.clone(), b'f')])
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "conflicted",
        ),
    );
    v.push(
        Case::new(
            "3way-binary-ours-is-base",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        )
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-binary-already-applied",
            vec![("b.bin", bin_a.clone(), b'f')],
            vec![("b.bin", bin_b.clone(), b'f')],
        )
        .target(vec![("b.bin", bin_b.clone(), b'f')])
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "applied",
        ),
    );
    v.push(
        Case::new(
            "3way-rename",
            vec![f("o.txt", &l20)],
            vec![f("n.txt", &l20.replace("line 5\n", "line five\n"))],
        )
        .diff(&["--binary", "-M"])
        .target(vec![f(
            "o.txt",
            &l20.replace("line 2\n", "line two\n")
                .replace("line 9\n", "line nine\n"),
        )])
        .with(
            &["--3way"],
            || ApplyOptions::new().three_way(true),
            "applied",
        ),
    );
    let _ = side;
    v
}

fn run_corpus(sha256: bool) -> (usize, usize) {
    let mut total = 0;
    let mut matched = 0;
    let mut failures = Vec::new();
    for case in corpus() {
        let Some(env) = Env::new(sha256) else {
            eprintln!("skipping: no reference git");
            return (0, 0);
        };
        let a = env.commit(&case.a);
        let b = env.commit(&case.b);
        let target = case.target.as_ref().map(|t| env.commit(t));
        let mut patch = if case.diff == ["format-patch"] {
            env.run(
                &["format-patch", "--stdout", "--binary", "-1", &b],
                b"",
                &[],
            )
        } else if case.patch.is_some() {
            case.patch.unwrap().to_vec()
        } else {
            let mut args = vec!["diff"];
            args.extend_from_slice(case.diff);
            args.extend([a.as_str(), b.as_str()]);
            env.run(&args, b"", &[])
        };
        if let Some(e) = case.edit {
            patch = e(patch);
        }
        let tree = if case.empty {
            None
        } else {
            Some(env.tree(target.as_deref().unwrap_or(&a)))
        };
        let repo = OpenOptions::isolated().open(env.work()).unwrap();
        let want = env.reference(tree.as_deref(), case.args, &patch);
        let got = env.facade(&repo, tree.as_deref(), &patch, &(case.opts)());
        total += 1;
        let ok = want == got && want.kind() == case.expect;
        if ok {
            matched += 1;
        } else {
            if let (
                Result_::Applied(a) | Result_::Rejected(a, _),
                Result_::Applied(b) | Result_::Rejected(b, _),
            ) = (&want, &got)
            {
                if a != b {
                    eprintln!(
                        "DIFF {}:\n{}",
                        case.name,
                        String::from_utf8_lossy(&env.run(&["diff", a, b], b"", &[]))
                    );
                }
            }
            failures.push(format!(
                "{}: git {:?}, facade {:?}, expected {}\n{}",
                case.name,
                want,
                got,
                case.expect,
                String::from_utf8_lossy(&patch)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {total} corpus patches differ:\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
    eprintln!("apply_to_tree: {matched} of {total} corpus patches match git (sha256: {sha256})");
    (matched, total)
}

#[test]
fn corpus_matches_git_sha1() {
    run_corpus(false);
}

#[test]
fn corpus_matches_git_sha256() {
    // The same patches in a SHA-256 repository.
    run_corpus(true);
}

#[test]
fn cancelled_before_start() {
    let Some(env) = Env::new(false) else { return };
    let a = env.commit(&[f("m.txt", "a\n")]);
    let b = env.commit(&[f("m.txt", "b\n")]);
    let patch = env.run(&["diff", &a, &b], b"", &[]);
    let repo = OpenOptions::isolated().open(env.work()).unwrap();
    let cancel = Cancel::new();
    cancel.cancel();
    let tree: ObjectId = env.tree(&a).parse().unwrap();
    let r = repo.apply_to_tree(Some(&tree), &patch, &ApplyOptions::new().cancel(cancel));
    assert!(matches!(r, Err(Error::Cancelled)));
}

#[test]
fn nothing_written_when_a_file_does_not_apply() {
    let Some(env) = Env::new(false) else { return };
    let a = env.commit(&[f("m.txt", "a\n"), f("n.txt", "n\n")]);
    let b = env.commit(&[f("m.txt", "b\n"), f("n.txt", "changed\n")]);
    let patch = env.run(&["diff", &a, &b], b"", &[]);
    let target = env.commit(&[f("m.txt", "a\n"), f("n.txt", "other\n")]);
    let repo = OpenOptions::isolated().open(env.work()).unwrap();
    let tree: ObjectId = env.tree(&target).parse().unwrap();
    let before = env.text(&["count-objects", "-v"]);
    let r = repo.apply_to_tree(Some(&tree), &patch, &ApplyOptions::new());
    match r {
        Err(Error::Conflict { paths, .. }) => {
            assert_eq!(paths.len(), 1);
            assert_eq!(paths[0], "n.txt");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(before, env.text(&["count-objects", "-v"]));
}

#[test]
fn conflict_stages_are_given() {
    let Some(env) = Env::new(false) else { return };
    let l = lines(20);
    let a = env.commit(&[f("m.txt", &l)]);
    let b = env.commit(&[f("m.txt", &l.replace("line 5\n", "line five\n"))]);
    let patch = env.run(&["diff", "--binary", &a, &b], b"", &[]);
    let target = env.commit(&[f("m.txt", &l.replace("line 5\n", "line FIVE\n"))]);
    let repo = OpenOptions::isolated().open(env.work()).unwrap();
    let tree: ObjectId = env.tree(&target).parse().unwrap();
    let r = repo
        .apply_to_tree(Some(&tree), &patch, &ApplyOptions::new().three_way(true))
        .unwrap();
    let TreeApplyOutcome::Conflicted { conflicts, .. } = r else {
        panic!("{r:?}")
    };
    assert_eq!(conflicts.len(), 1);
    let c = &conflicts[0];
    let blob = |id: &ObjectId| env.text(&["cat-file", "-p", &id.to_hex()]);
    assert_eq!(blob(&c.base.unwrap().id), l.trim_end());
    assert!(blob(&c.ours.unwrap().id).contains("line FIVE"));
    assert!(blob(&c.theirs.unwrap().id).contains("line five"));
}

#[test]
fn rejected_hunks_are_listed() {
    let Some(env) = Env::new(false) else { return };
    let l = lines(20);
    let two = l
        .replace("line 3\n", "line three\n")
        .replace("line 17\n", "line seventeen\n");
    let a = env.commit(&[f("m.txt", &l)]);
    let b = env.commit(&[f("m.txt", &two)]);
    let patch = env.run(&["diff", &a, &b], b"", &[]);
    let target = env.commit(&[f("m.txt", &l.replace("line 17\n", "line 17 moved\n"))]);
    let repo = OpenOptions::isolated().open(env.work()).unwrap();
    let tree: ObjectId = env.tree(&target).parse().unwrap();
    let r = repo
        .apply_to_tree(Some(&tree), &patch, &ApplyOptions::new().reject(true))
        .unwrap();
    let TreeApplyOutcome::Rejected { rejects, .. } = r else {
        panic!("{r:?}")
    };
    assert_eq!(rejects.len(), 1);
    assert_eq!(rejects[0].path, "m.txt");
    assert_eq!(rejects[0].hunks.len(), 1);
    assert_eq!(rejects[0].hunks[0].number, 2);
}

#[test]
fn reports_are_refused() {
    let Some(env) = Env::new(false) else { return };
    let repo = OpenOptions::isolated().open(env.work()).unwrap();
    let r = repo.apply_to_tree(None, b"", &ApplyOptions::new().stat(true));
    assert!(matches!(r, Err(Error::InvalidArgument { .. })));
    let r = repo.apply_to_tree(None, b"", &ApplyOptions::new().three_way(true).reject(true));
    assert!(matches!(r, Err(Error::InvalidArgument { .. })));
}
