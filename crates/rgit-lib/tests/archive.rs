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

/// The content of `path` in a tar or zip archive, read by `tar` or
/// Python's `zipfile` (they check the sizes in the headers).
fn extract(archive: &[u8], zip: bool, path: &str) -> Vec<u8> {
    use std::process::Stdio;
    let mut cmd = if zip {
        let mut c = Command::new("python3");
        c.args([
            "-I",
            "-c",
            "import sys,zipfile,io; z=zipfile.ZipFile(io.BytesIO(sys.stdin.buffer.read())); \
             assert z.testzip() is None; sys.stdout.buffer.write(z.read(sys.argv[1]))",
            path,
        ]);
        c
    } else {
        let mut c = Command::new("tar");
        c.args(["-xOf", "-", path]);
        c
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("extract tool");
    let mut stdin = child.stdin.take().unwrap();
    let data = archive.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&data));
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap().ok();
    assert!(
        out.status.success(),
        "extract {path}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn a_content_filter_replaces_the_blob_in_tar_tar_gz_and_zip() {
    let Some(e) = env() else { return };
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = std::sync::Arc::clone(&seen);
    let filter: rgit::ArchiveFilter = std::sync::Arc::new(move |path, blob| {
        log.lock().unwrap().push(path.to_string());
        Ok(match path.to_string().as_str() {
            // Longer than the blob, so a header that kept the old size
            // would cut it.
            "README.md" => Some(b"# a much longer replacement of the pointer\n".repeat(50)),
            "data.bin" => Some(Vec::new()),
            "run.sh" => {
                assert_eq!(blob, b"#!/bin/sh\necho hi\n");
                None
            }
            _ => None,
        })
    });
    let long = b"# a much longer replacement of the pointer\n".repeat(50);
    for (format, zip) in [
        (ArchiveFormat::Tar, false),
        (ArchiveFormat::TarGz { level: 6 }, false),
        (ArchiveFormat::Zip { level: 6 }, true),
    ] {
        let plain = e.lib(&e.commit, &ArchiveOptions::new(format));
        let out = e.lib(
            &e.commit,
            &ArchiveOptions::new(format)
                .prefix("p/")
                .content_filter(std::sync::Arc::clone(&filter)),
        );
        let out = if matches!(format, ArchiveFormat::TarGz { .. }) {
            gunzip(&out)
        } else {
            out
        };
        assert_ne!(plain, out);
        assert_eq!(extract(&out, zip, "p/README.md"), long, "{format:?}");
        assert_eq!(extract(&out, zip, "p/data.bin"), b"", "{format:?}");
        assert_eq!(extract(&out, zip, "p/src/lib.rs"), b"pub fn f() {}\n");
        assert_eq!(extract(&out, zip, "p/run.sh"), b"#!/bin/sh\necho hi\n");
    }
    let seen = seen.lock().unwrap();
    assert!(seen.iter().any(|p| p == "src/main.rs"));
    // Not the symlink, not what export-ignore leaves out.
    assert!(!seen.iter().any(|p| p == "link-to-readme"));
    assert!(
        !seen
            .iter()
            .any(|p| p == "ignored.txt" || p.starts_with("docs/private"))
    );
}

#[test]
fn a_filter_that_returns_none_changes_nothing_and_an_error_stops_the_archive() {
    let Some(e) = env() else { return };
    let none: rgit::ArchiveFilter = std::sync::Arc::new(|_, _| Ok(None));
    for format in [ArchiveFormat::Tar, ArchiveFormat::Zip { level: 6 }] {
        assert_eq!(
            e.lib(
                &e.commit,
                &ArchiveOptions::new(format).content_filter(none.clone())
            ),
            e.lib(&e.commit, &ArchiveOptions::new(format)),
        );
    }
    let failing: rgit::ArchiveFilter = std::sync::Arc::new(|path, _| {
        if path == "src/lib.rs" {
            Err(Error::InvalidArgument {
                argument: path.to_string(),
                message: "no lfs object".to_owned(),
            })
        } else {
            Ok(None)
        }
    });
    let mut out = Vec::new();
    let err = e
        .repo
        .archive(
            &e.commit,
            &ArchiveOptions::new(ArchiveFormat::Tar).content_filter(failing),
            &mut out,
        )
        .unwrap_err();
    assert!(
        matches!(&err, Error::InvalidArgument { message, .. } if message == "no lfs object"),
        "{err:?}"
    );
}

/// What git does with `filter.<name>.smudge` and `text eol=crlf` in an
/// archive, against the library (conversions of the attributes) and the
/// command line.
#[test]
fn smudge_and_eol_conversion_against_git() {
    let fx = Fixture::new();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["init", "-q", "-b", "main"])
        .git(["config", "filter.x.smudge", "sed s/hello/HELLO/"])
        .git(["config", "filter.x.clean", "cat"])
        .write(".gitattributes", "*.f filter=x\n*.t text eol=crlf\n")
        .write("a.f", "hello\n")
        .write("b.t", "l1\nl2\n")
        .git(["add", "-A"])
        .tick()
        .git(["commit", "-q", "-m", "c"]);
    let repo = OpenOptions::isolated()
        .env_var("TZ", "UTC")
        .open(fx.work_dir())
        .unwrap();
    let head = repo.rev_parse("HEAD").unwrap();
    let mut lib = Vec::new();
    repo.archive(&head, &ArchiveOptions::new(ArchiveFormat::Tar), &mut lib)
        .unwrap();
    let git = fx.git_stdout(["archive", "--format=tar", "HEAD"]);
    // Git converts the line endings; the library does the same.
    assert_eq!(extract(&git, false, "b.t"), b"l1\r\nl2\r\n");
    assert_eq!(extract(&lib, false, "b.t"), b"l1\r\nl2\r\n");
    // Git runs the smudge driver, the library never starts one.
    assert_eq!(extract(&git, false, "a.f"), b"HELLO\n");
    assert_eq!(extract(&lib, false, "a.f"), b"hello\n");
    // A content filter takes its place.
    let filter: rgit::ArchiveFilter = std::sync::Arc::new(|_, blob| {
        Ok(Some(
            String::from_utf8_lossy(blob).to_uppercase().into_bytes(),
        ))
    });
    let mut filtered = Vec::new();
    repo.archive(
        &head,
        &ArchiveOptions::new(ArchiveFormat::Tar).content_filter(filter),
        &mut filtered,
    )
    .unwrap();
    assert_eq!(extract(&filtered, false, "a.f"), b"HELLO\n");
    // The conversion of the attributes still applies to its result.
    assert_eq!(extract(&filtered, false, "b.t"), b"L1\r\nL2\r\n");
}
