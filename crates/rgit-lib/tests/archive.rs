// SPDX-License-Identifier: MIT
//! `Repository::archive` against `rgit archive`: the library writes the
//! same bytes as the command line for tar, tar.gz and zip, with a prefix,
//! a path filter, `export-ignore` and `export-subst`; and against the
//! reference `git archive` for tar and zip (the compressed form differs
//! between deflate implementations, so gzip is compared with rgit only
//! and, decompressed, with git).

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use rgit::{ArchiveFormat, ArchiveOptions, Cancel, Error, ObjectId, OpenOptions, Repository};
use rgit_difftest::Fixture;

/// The `rgit` binary: `$RGIT_BIN`, else the one in the target directory
/// (built if it is not there).
fn rgit_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(p) = std::env::var_os("RGIT_BIN") {
            return PathBuf::from(p);
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let bin = target
            .join(profile)
            .join(if cfg!(windows) { "rgit.exe" } else { "rgit" });
        if !bin.exists() {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut cmd = Command::new(cargo);
            cmd.args(["build", "-q", "-p", "rgit-cli"])
                .current_dir(&root);
            if !cfg!(debug_assertions) {
                cmd.arg("--release");
            }
            assert!(
                cmd.status().expect("run cargo").success(),
                "building rgit-cli"
            );
        }
        bin
    })
}

struct Env {
    fx: Fixture,
    repo: Repository,
    commit: ObjectId,
    tag: ObjectId,
    tree: ObjectId,
}

const SUBST: &str = "id $Format:%H$\nsubject $Format:%s$\nauthor $Format:%an <%ae>$\nplain\n";

fn env() -> Option<Env> {
    let fx = Fixture::new();
    if fx.is_skipped() {
        return None;
    }
    let fx = fx
        .git(["init", "-q", "-b", "main"])
        .write(
            ".gitattributes",
            "ignored.txt export-ignore\ndocs/private export-ignore\nversion.txt export-subst\n",
        )
        .write("README.md", "# Project\n\nhello\n")
        .write("version.txt", SUBST)
        .write("ignored.txt", "not in the archive\n")
        .write("src/main.rs", "fn main() {}\n")
        .write("src/lib.rs", "pub fn f() {}\n")
        .write("docs/guide.md", "guide\n")
        .write("docs/private/secret.md", "secret\n")
        .write("data.bin", [0u8, 1, 2, 3, 255, 0, 7])
        .write_executable("run.sh", "#!/bin/sh\necho hi\n")
        .symlink("README.md", "link-to-readme")
        .write("deep/er/est/file.txt", "nested\n")
        .git(["add", "-A"])
        .tick()
        .git(["commit", "-q", "-m", "first commit"])
        .git(["tag", "-a", "-m", "release", "v1"]);
    let repo = OpenOptions::isolated()
        .env_var("TZ", "UTC")
        .open(fx.work_dir())
        .unwrap();
    let id = |rev: &str| repo.rev_parse(rev).unwrap();
    let commit = id("HEAD");
    let tag = id("v1");
    let tree = id("HEAD^{tree}");
    Some(Env {
        fx,
        repo,
        commit,
        tag,
        tree,
    })
}

impl Env {
    /// `rgit archive <args>` in the work directory: its standard output.
    fn cli(&self, args: &[&str]) -> Vec<u8> {
        self.cli_with(&[], args)
    }

    fn cli_with(&self, global: &[&str], args: &[&str]) -> Vec<u8> {
        let out = Command::new(rgit_bin())
            .args(global)
            .arg("archive")
            .args(args)
            .current_dir(self.fx.work_dir())
            .env_clear()
            .env("HOME", self.fx.home_dir())
            .env("TZ", "UTC")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run rgit");
        assert!(
            out.status.success(),
            "rgit archive {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        self.fx
            .git_stdout(["archive"].into_iter().chain(args.iter().copied()))
    }

    fn lib(&self, id: &ObjectId, options: &ArchiveOptions) -> Vec<u8> {
        let mut out = Vec::new();
        let summary = self.repo.archive(id, options, &mut out).unwrap();
        assert_eq!(summary.bytes as usize, out.len());
        out
    }
}

/// Inflates a gzip stream with the system's `gzip` (no extra dependency).
fn gunzip(data: &[u8]) -> Vec<u8> {
    use std::process::Stdio;
    let mut child = Command::new("gzip")
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("gzip");
    let mut stdin = child.stdin.take().unwrap();
    let data = data.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&data));
    let result = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(result.status.success());
    result.stdout
}

#[test]
fn tar_matches_the_command_line_and_git() {
    let Some(e) = env() else { return };
    let opts = ArchiveOptions::new(ArchiveFormat::Tar);
    let lib = e.lib(&e.commit, &opts);
    assert_eq!(lib, e.cli(&["--format=tar", "HEAD"]));
    assert_eq!(lib, e.git(&["--format=tar", "HEAD"]));
    // The tag gives the same archive (and the commit id of its target).
    assert_eq!(e.lib(&e.tag, &opts), lib);
    // export-ignore and export-subst did their work.
    let text = String::from_utf8_lossy(&lib).into_owned();
    assert!(!text.contains("not in the archive"));
    assert!(!text.contains("secret.md"));
    assert!(text.contains(&format!("id {}", e.commit)));
    assert!(text.contains("subject first commit"));
}

#[test]
fn tar_gz_matches_the_command_line() {
    let Some(e) = env() else { return };
    for level in [1u32, 6, 9] {
        let opts = ArchiveOptions::new(ArchiveFormat::TarGz { level });
        let lib = e.lib(&e.commit, &opts);
        assert_eq!(
            lib,
            e.cli(&["--format=tar.gz", &format!("-{level}"), "HEAD"]),
            "level {level}"
        );
        assert_eq!(gunzip(&lib), e.git(&["--format=tar", "HEAD"]));
    }
}

#[test]
fn zip_matches_the_command_line_and_git() {
    let Some(e) = env() else { return };
    let lib = e.lib(
        &e.commit,
        &ArchiveOptions::new(ArchiveFormat::Zip { level: 6 }),
    );
    assert_eq!(lib, e.cli(&["--format=zip", "HEAD"]));
    // Deflated bytes depend on the zlib build git links against, so the
    // byte comparison with git uses stored entries only.
    let fast = e.lib(
        &e.commit,
        &ArchiveOptions::new(ArchiveFormat::Zip { level: 0 }),
    );
    assert_eq!(fast, e.cli(&["--format=zip", "-0", "HEAD"]));
    assert_eq!(fast, e.git(&["--format=zip", "-0", "HEAD"]));
}

#[test]
fn prefix_and_paths_match_the_command_line() {
    let Some(e) = env() else { return };
    for (format, name) in [
        (ArchiveFormat::Tar, "tar"),
        (ArchiveFormat::TarGz { level: 6 }, "tar.gz"),
        (ArchiveFormat::Zip { level: 6 }, "zip"),
    ] {
        let fmt = format!("--format={name}");
        let opts = ArchiveOptions::new(format).prefix("proj-1.0/");
        assert_eq!(
            e.lib(&e.commit, &opts),
            e.cli(&[&fmt, "--prefix=proj-1.0/", "HEAD"]),
            "{name}: prefix"
        );
        // A prefix that is not a directory is put in front of every name.
        let opts = ArchiveOptions::new(format).prefix("p-");
        assert_eq!(
            e.lib(&e.commit, &opts),
            e.cli(&[&fmt, "--prefix=p-", "HEAD"]),
            "{name}: plain prefix"
        );
        let opts =
            ArchiveOptions::new(format)
                .prefix("x/")
                .paths(["src", "docs", "README.md", "deep/er"]);
        assert_eq!(
            e.lib(&e.commit, &opts),
            e.cli(&[
                &fmt,
                "--prefix=x/",
                "HEAD",
                "--",
                "src",
                "docs",
                "README.md",
                "deep/er"
            ]),
            "{name}: paths"
        );
        let opts = ArchiveOptions::new(format).paths([":(glob)**/*.rs", ":(exclude)src/lib.rs"]);
        assert_eq!(
            e.lib(&e.commit, &opts),
            e.cli(&[&fmt, "HEAD", "--", ":(glob)**/*.rs", ":(exclude)src/lib.rs"]),
            "{name}: magic paths"
        );
    }
}

#[test]
fn a_tree_gets_the_given_time_and_no_commit_id() {
    let Some(e) = env() else { return };
    let opts = ArchiveOptions::new(ArchiveFormat::Tar).mtime(1_700_000_000);
    let lib = e.lib(&e.tree, &opts);
    let tree = e.tree.to_string();
    assert_eq!(lib, e.cli(&["--mtime=@1700000000 +0000", &tree]));
    let mut out = Vec::new();
    let summary = e.repo.archive(&e.tree, &opts, &mut out).unwrap();
    assert_eq!(summary.commit, None);
    assert_eq!(summary.tree, e.tree);
    assert_eq!(summary.mtime, 1_700_000_000);
    // Without a time the entries have the current time.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut out = Vec::new();
    let summary = e
        .repo
        .archive(&e.tree, &ArchiveOptions::new(ArchiveFormat::Tar), &mut out)
        .unwrap();
    assert!(summary.mtime.abs_diff(now) < 60);
}

#[test]
fn umask_comes_from_the_configuration_or_the_options() {
    let Some(e) = env() else { return };
    let fx = &e.fx;
    fx.git_stdout(["config", "tar.umask", "0"]);
    let repo = OpenOptions::isolated()
        .env_var("TZ", "UTC")
        .open(fx.work_dir())
        .unwrap();
    let mut lib = Vec::new();
    repo.archive(
        &e.commit,
        &ArchiveOptions::new(ArchiveFormat::Tar),
        &mut lib,
    )
    .unwrap();
    assert_eq!(lib, e.cli(&["HEAD"]));
    let mut explicit = Vec::new();
    repo.archive(
        &e.commit,
        &ArchiveOptions::new(ArchiveFormat::Tar).umask(0o022),
        &mut explicit,
    )
    .unwrap();
    assert_ne!(explicit, lib);
    assert_eq!(explicit, e.cli_with(&["-c", "tar.umask=022"], &["HEAD"]));
}

#[test]
fn errors_are_typed() {
    let Some(e) = env() else { return };
    let tar = ArchiveOptions::new(ArchiveFormat::Tar);
    let mut out = Vec::new();

    // A blob is no tree-ish.
    let blob = e.repo.rev_parse("HEAD:README.md").unwrap();
    assert!(matches!(
        e.repo.archive(&blob, &tar, &mut out),
        Err(Error::InvalidArgument { .. })
    ));
    // A missing object.
    let missing = ObjectId::from_hex(e.repo.object_format(), "1".repeat(40).as_bytes()).unwrap();
    assert!(matches!(
        e.repo.archive(&missing, &tar, &mut out),
        Err(Error::ObjectNotFound { id }) if id == missing
    ));
    // A pathspec that matches nothing, and one that does not parse.
    let nothing = ArchiveOptions::new(ArchiveFormat::Tar).paths(["no/such/path"]);
    assert!(matches!(
        e.repo.archive(&e.commit, &nothing, &mut out),
        Err(Error::PathNotFound { .. })
    ));
    let bad = ArchiveOptions::new(ArchiveFormat::Tar).paths([":(nonsense)x"]);
    assert!(matches!(
        e.repo.archive(&e.commit, &bad, &mut out),
        Err(Error::InvalidArgument { .. })
    ));
    // A level out of range.
    let level = ArchiveOptions::new(ArchiveFormat::TarGz { level: 10 });
    assert!(matches!(
        e.repo.archive(&e.commit, &level, &mut out),
        Err(Error::InvalidArgument { .. })
    ));
    // Nothing was written by any of them.
    assert!(out.is_empty());
}

struct Failing;

impl Write for Failing {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failing_writer_is_an_output_error() {
    let Some(e) = env() else { return };
    for format in [
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz { level: 6 },
        ArchiveFormat::Zip { level: 6 },
    ] {
        let r = e
            .repo
            .archive(&e.commit, &ArchiveOptions::new(format), &mut Failing);
        assert!(matches!(r, Err(Error::Output { .. })), "{format:?}: {r:?}");
    }
}

/// Cancels the token when the first bytes arrive.
struct CancelOnWrite(Cancel, Vec<u8>);

impl Write for CancelOnWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.cancel();
        self.1.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn cancelling_stops_the_archive() {
    let Some(e) = env() else { return };
    // Cancelled before the start: nothing is written.
    let cancel = Cancel::new();
    cancel.cancel();
    let mut out = Vec::new();
    let r = e.repo.archive(
        &e.commit,
        &ArchiveOptions::new(ArchiveFormat::Tar).cancel(cancel),
        &mut out,
    );
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(out.is_empty());

    // Cancelled while writing: the next entry stops, for every format.
    for format in [
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz { level: 6 },
        ArchiveFormat::Zip { level: 6 },
    ] {
        let cancel = Cancel::new();
        let mut sink = CancelOnWrite(cancel.clone(), Vec::new());
        let full = e.lib(&e.commit, &ArchiveOptions::new(format));
        let r = e.repo.archive(
            &e.commit,
            &ArchiveOptions::new(format).cancel(cancel),
            &mut sink,
        );
        assert!(matches!(r, Err(Error::Cancelled)), "{format:?}: {r:?}");
        assert!(sink.1.len() < full.len() || matches!(format, ArchiveFormat::TarGz { .. }));
    }
}

#[test]
fn the_types_are_send() {
    fn send<T: Send>() {}
    send::<ArchiveFormat>();
    send::<ArchiveOptions>();
    send::<rgit::ArchiveSummary>();
    send::<Error>();
    // The call itself runs on a blocking thread (`spawn_blocking`).
    let Some(e) = env() else { return };
    let handle = std::thread::spawn(move || {
        let mut out = Vec::new();
        e.repo
            .archive(
                &e.commit,
                &ArchiveOptions::new(ArchiveFormat::Zip { level: 6 }),
                &mut out,
            )
            .map(|s| (s.bytes, out.len()))
    });
    let (bytes, len) = handle.join().unwrap().unwrap();
    assert_eq!(bytes as usize, len);
}

#[test]
fn large_blobs_are_streamed_with_the_same_bytes() {
    let Some(e) = env() else { return };
    e.fx.git_stdout(["config", "core.bigFileThreshold", "10"]);
    let repo = OpenOptions::isolated()
        .env_var("TZ", "UTC")
        .open(e.fx.work_dir())
        .unwrap();
    for (format, name) in [
        (ArchiveFormat::Tar, "tar"),
        (ArchiveFormat::Zip { level: 6 }, "zip"),
    ] {
        let mut lib = Vec::new();
        repo.archive(&e.commit, &ArchiveOptions::new(format), &mut lib)
            .unwrap();
        assert_eq!(lib, e.cli(&[&format!("--format={name}"), "HEAD"]), "{name}");
    }
}
