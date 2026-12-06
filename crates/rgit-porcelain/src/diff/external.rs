// SPDX-License-Identifier: MIT
//! External diff programs: `GIT_EXTERNAL_DIFF`, `diff.external` and
//! `diff.<driver>.command` (Documentation/git.adoc, gitattributes(5)).
//!
//! Interface as documented and checked against the `git` binary: the
//! program runs in the top directory of the work tree with the arguments
//! `<path> <old-file> <old-hex> <old-mode> <new-file> <new-hex>
//! <new-mode>`, plus `<new-path> <header>` for renames and copies. A
//! missing side is `/dev/null . .`; a side in the work tree is passed as
//! its path, other contents as a temporary file named like the path.
//! `GIT_DIFF_PATH_COUNTER` and `GIT_DIFF_PATH_TOTAL` count the pairs. An
//! unmerged path gets the path as its only argument. Without
//! `trustExitCode` any exit code but 0 is fatal; with it, 1 means "the
//! files differ" and 0 "they do not".

use std::io::Read;
use std::path::Path;
use std::process::Stdio;

use rgit_config::{ConfigSet, Environment};
use rgit_hash::ObjectId;

/// A program and whether its exit code tells about differences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// The command line (run by the shell, the arguments appended).
    pub cmd: String,
    /// Exit code 1 means "differ", 0 "same" (else any code but 0 is
    /// fatal).
    pub trust_exit_code: bool,
}

/// The program dies or fails: `external diff died, stopping at <path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Died {
    /// The path of the pair.
    pub path: Vec<u8>,
}

impl std::fmt::Display for Died {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&super::messages::external_diff_died(
            &String::from_utf8_lossy(&self.path),
        ))
    }
}

impl std::error::Error for Died {}

/// `GIT_EXTERNAL_DIFF` (with `GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE`), else
/// `diff.external` (with `diff.trustExitCode`).
pub fn global(config: Option<&ConfigSet>, env: &dyn Environment) -> Option<Program> {
    if let Some(cmd) = env.var("GIT_EXTERNAL_DIFF").filter(|v| !v.is_empty()) {
        let trust = env
            .var("GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE")
            .and_then(|v| rgit_config::value::parse_bool(Some(v.as_encoded_bytes())));
        return Some(Program {
            cmd: cmd.to_string_lossy().into_owned(),
            trust_exit_code: trust.unwrap_or(false),
        });
    }
    let config = config?;
    let cmd = config.string("diff.external").ok().flatten()?.to_string();
    Some(Program {
        cmd,
        trust_exit_code: config
            .bool("diff.trustexitcode")
            .ok()
            .flatten()
            .unwrap_or(false),
    })
}

/// One side of a pair for the program.
#[derive(Debug)]
pub struct ExtSide<'a> {
    /// The contents in their work tree form (unless `in_worktree`).
    pub data: Vec<u8>,
    /// The object id.
    pub oid: ObjectId,
    /// The mode.
    pub mode: u32,
    /// The side is the work tree file `file`.
    pub in_worktree: bool,
    /// The path (names the temporary file).
    pub path: &'a [u8],
    /// The work tree file, relative to where the program runs.
    pub file: Vec<u8>,
}

/// A call of the program.
#[derive(Debug)]
pub struct Call<'a> {
    /// The path of the pair (its old name).
    pub path: &'a [u8],
    /// `None` for an unmerged path.
    pub sides: Option<(Option<ExtSide<'a>>, Option<ExtSide<'a>>)>,
    /// New path and extended header of a rename or copy.
    pub rename: Option<(&'a [u8], String)>,
    /// The number of the pair (from 1).
    pub counter: usize,
    /// The number of pairs.
    pub total: usize,
}

/// The extended header of a rename or copy for the program:
/// `similarity index <n>%`, `rename from`/`rename to` (or `copy`), with
/// names as `quote` writes them, and when the contents changed an
/// `index <old>..<new>[ <mode>]` line with the ids as `abbrev` gives them
/// (the mode when both sides have it).
#[must_use]
pub fn rename_header(
    pair: &super::collect::Pair,
    quote: impl Fn(&[u8]) -> String,
    abbrev: impl Fn(&ObjectId) -> String,
) -> String {
    let word = if pair.renamed == Some(b'C') {
        "copy"
    } else {
        "rename"
    };
    let mut header = format!(
        "similarity index {}%\n{word} from {}\n{word} to {}\n",
        pair.percent(),
        quote(&pair.old_path),
        quote(&pair.path)
    );
    if let (Some(o), Some(n)) = (&pair.old, &pair.new) {
        if o.oid != n.oid {
            header.push_str(&format!("index {}..{}", abbrev(&o.oid), abbrev(&n.oid)));
            if o.mode == n.mode {
                header.push_str(&format!(" {:06o}", o.mode));
            }
            header.push('\n');
        }
    }
    header
}

/// Where the program's standard output goes.
#[derive(Debug)]
pub enum Output<'a> {
    /// Our standard output.
    Inherit,
    /// Discarded (`--quiet`).
    Null,
    /// A file (`--output`).
    File(std::fs::File),
    /// Collected (for a library caller).
    Capture(&'a mut Vec<u8>),
}

/// Bytes as an OS string (lossless on Unix).
#[must_use]
pub fn os(b: &[u8]) -> std::ffi::OsString {
    // Paths are bytes; on Unix they convert losslessly.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b).to_os_string()
    }
    #[cfg(not(unix))]
    {
        std::ffi::OsString::from(String::from_utf8_lossy(b).into_owned())
    }
}

/// Run `prog` for one pair in `cwd`, with `GIT_PREFIX` set to `prefix`
/// when given and temporary files below `tmp_dir`, started from the
/// environment `env` (a library passes [`crate::Repo::child_env`]);
/// returns whether the files differ.
///
/// # Errors
/// [`Died`] when the program cannot run, is killed or fails.
pub fn run(
    prog: &Program,
    call: &Call<'_>,
    cwd: Option<&Path>,
    prefix: Option<std::ffi::OsString>,
    output: Output<'_>,
    tmp_dir: &Path,
    env: &rgit_config::ChildEnv,
) -> Result<bool, Died> {
    let died = || Died {
        path: call.path.to_vec(),
    };
    let mut args: Vec<std::ffi::OsString> = vec![os(call.path)];
    let mut temps = Vec::new();
    if let Some((old, new)) = &call.sides {
        for side in [old, new] {
            match side {
                None => {
                    args.push("/dev/null".into());
                    args.push(".".into());
                    args.push(".".into());
                }
                Some(s) => {
                    if s.in_worktree {
                        args.push(os(&s.file));
                    } else {
                        let t = super::driver::BlobFile::new(&s.data, s.path, tmp_dir)
                            .map_err(|_| died())?;
                        args.push(t.path.clone().into_os_string());
                        temps.push(t);
                    }
                    args.push(s.oid.to_hex().into());
                    args.push(format!("{:06o}", s.mode).into());
                }
            }
        }
        if let Some((new_path, header)) = &call.rename {
            args.push(os(new_path));
            if !header.is_empty() {
                args.push(header.into());
            }
        }
    }
    let arg_refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
    let mut cmd = rgit_ident::editor::shell_command(&prog.cmd, &arg_refs);
    env.apply(&mut cmd);
    cmd.env("GIT_DIFF_PATH_COUNTER", call.counter.to_string())
        .env("GIT_DIFF_PATH_TOTAL", call.total.to_string());
    if let Some(p) = prefix {
        cmd.env("GIT_PREFIX", p);
    }
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    // Windows: a file handle is not a standard output the MSYS runtime of
    // the tool accepts ("write error: Bad file descriptor"), so a pipe is
    // copied to the file.
    let mut copy_to: Option<Box<dyn std::io::Write + '_>> = None;
    match output {
        Output::Inherit => {}
        Output::Null => {
            cmd.stdout(Stdio::null());
        }
        Output::File(f) => {
            if cfg!(windows) {
                cmd.stdout(Stdio::piped());
                copy_to = Some(Box::new(f));
            } else {
                cmd.stdout(f);
            }
        }
        Output::Capture(buf) => {
            cmd.stdout(Stdio::piped());
            copy_to = Some(Box::new(buf));
        }
    }
    let mut child = cmd.spawn().map_err(|_| died())?;
    if let (Some(mut sink), Some(mut out)) = (copy_to, child.stdout.take()) {
        let mut chunk = [0u8; 8192];
        loop {
            match out.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    }
    let status = child.wait().map_err(|_| died())?;
    drop(temps);
    match (status.code(), prog.trust_exit_code) {
        (Some(0), true) => Ok(false),
        (Some(1), true) | (Some(0), false) => Ok(true),
        _ => Err(died()),
    }
}
