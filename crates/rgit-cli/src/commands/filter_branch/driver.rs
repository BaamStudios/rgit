// SPDX-License-Identifier: MIT
//! The shell the filters run in.
//!
//! The documentation promises that filters are evaluated with `eval` in one
//! shell: what `--setup` defines (functions, variables) is visible to the
//! later filters, and shell state carries over from one commit to the
//! next. The commit filter is the exception, it runs in a shell of its
//! own (as `"git commit-tree"`) that only gets the convenience functions.
//!
//! So one `sh` lives for the whole run. rgit drives it over its standard
//! streams, which every platform can hand to a child (a native Windows
//! program cannot pass further descriptors to an MSYS2 shell): it writes a
//! request line to the shell's standard input (`env`, `tree`, `index`,
//! `parent`, `msg`, `commit <parent args>`, `tag`, `ident`). The shell's
//! standard output goes to rgit through a pipe; rgit passes it on to its own
//! standard output and takes the exit status of the evaluated filter from a
//! marker (`US token:status RS`, the token is random per run) the shell
//! prints after each request. Data goes through files in the temporary
//! directory. The filters read from the null device, not from the request
//! pipe. A filter that ends the shell (`exit`) ends the run with the
//! shell's exit status, as with git.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::prelude::*;

/// The filter snippets, as given on the command line.
#[derive(Clone, Default)]
pub struct Filters {
    pub setup: Option<String>,
    pub env: Option<String>,
    pub tree: Option<String>,
    pub index: Option<String>,
    pub parent: Option<String>,
    pub msg: Option<String>,
    pub commit: Option<String>,
    pub tag_name: Option<String>,
}

/// Quote `bytes` for the shell (`'...'`).
pub fn sq(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    out.push(b'\'');
    for &b in bytes {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

fn path_bytes(p: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        p.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        p.to_string_lossy().into_owned().into_bytes()
    }
}

/// The convenience functions every filter (also the commit filter) can
/// call: `map`, `skip_commit`, `git_commit_non_empty_tree`, `warn`, `die`
/// and the variable `EMPTY_TREE` (Documentation/git-filter-branch.adoc).
fn functions(map_dir: &Path, empty_tree: &str) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend_from_slice(b"EMPTY_TREE=");
    f.extend_from_slice(empty_tree.as_bytes());
    f.extend_from_slice(b"\nrgit_fb_map=");
    f.extend_from_slice(&sq(&path_bytes(map_dir)));
    f.extend_from_slice(
        br#"
warn () {
	printf '%s\n' "$*" >&2
}
die () {
	printf '%s\n' "$*" >&2
	exit 1
}
map () {
	if test -r "$rgit_fb_map/$1"
	then
		cat "$rgit_fb_map/$1"
	else
		printf '%s\n' "$1"
	fi
}
skip_commit () {
	shift
	while test -n "$1"
	do
		shift
		map "$1"
		shift
	done
}
git_commit_non_empty_tree () {
	if test $# = 3 && test "$1" = "$(git rev-parse "$3^{tree}")"
	then
		printf '%s\n' "$3"
	elif test $# = 1 && test "$1" = "$EMPTY_TREE"
	then
		:
	else
		git commit-tree "$@"
	fi
}
"#,
    );
    f
}

/// The shell program: the functions, the filters and the request loop.
fn driver(filters: &Filters, tempdir: &Path, workdir: &Path, empty_tree: &str, token: &str) -> Vec<u8> {
    let funcs = functions(&tempdir.join("map"), empty_tree);
    let var = |name: &str, value: &Option<String>| -> Vec<u8> {
        let mut v = format!("rgit_fb_{name}=").into_bytes();
        v.extend_from_slice(&sq(&crate::argv::bytes(value.as_deref().unwrap_or(""))));
        v.push(b'\n');
        v
    };
    let mut s = Vec::new();
    s.extend_from_slice(b"rgit_fb_functions=");
    s.extend_from_slice(&sq(&funcs));
    s.extend_from_slice(b"\neval \"$rgit_fb_functions\"\nrgit_fb_tmp=");
    s.extend_from_slice(&sq(&path_bytes(tempdir)));
    s.extend_from_slice(b"\nrgit_fb_token=");
    s.extend_from_slice(&sq(token.as_bytes()));
    s.extend_from_slice(b"\nrgit_fb_work=");
    s.extend_from_slice(&sq(&path_bytes(workdir)));
    s.extend_from_slice(b"\nrgit_fb_sh=");
    s.extend_from_slice(&sq(rgit_fs::spawn::shell_path().as_encoded_bytes()));
    s.push(b'\n');
    s.extend(var("setup", &filters.setup));
    s.extend(var("env", &filters.env));
    s.extend(var("tree", &filters.tree));
    s.extend(var("index", &filters.index));
    s.extend(var("parent", &filters.parent));
    s.extend(var("msg", &filters.msg));
    s.extend(var("commit", &filters.commit));
    s.extend(var("tag", &filters.tag_name));
    s.extend_from_slice(
        br#"rgit_fb_reply () {
	printf '\037%s:%s\036' "$rgit_fb_token" "$1"
}
cd "$rgit_fb_work" || exit 1
eval "$rgit_fb_setup" </dev/null
rgit_fb_reply $?
while read -r rgit_fb_cmd rgit_fb_args
do
	cd "$rgit_fb_work" || exit 1
	case "$rgit_fb_cmd" in
	env)
		. "$rgit_fb_tmp/env"
		eval "$rgit_fb_env" </dev/null
		rgit_fb_reply $?
		;;
	tree)
		eval "$rgit_fb_tree" </dev/null
		rgit_fb_reply $?
		;;
	index)
		eval "$rgit_fb_index" </dev/null
		rgit_fb_reply $?
		;;
	parent)
		eval "$rgit_fb_parent" <"$rgit_fb_tmp/parents" >"$rgit_fb_tmp/parents-out"
		rgit_fb_reply $?
		;;
	msg)
		eval "$rgit_fb_msg" <"$rgit_fb_tmp/message" >"$rgit_fb_tmp/message-out"
		rgit_fb_reply $?
		;;
	commit)
		set -f
		set -- "$(cat "$rgit_fb_tmp/tree-id")" $rgit_fb_args
		set +f
		"$rgit_fb_sh" -c "$rgit_fb_functions$rgit_fb_commit" "git commit-tree" "$@" \
			<"$rgit_fb_tmp/message-out" >"$rgit_fb_tmp/commit-out"
		rgit_fb_reply $?
		set --
		;;
	ident)
		for rgit_fb_v in GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_AUTHOR_DATE \
			GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL GIT_COMMITTER_DATE
		do
			eval "test \"\${$rgit_fb_v+set}\" = set" &&
			eval "printf '%s=%s\\0' \"\$rgit_fb_v\" \"\$$rgit_fb_v\""
		done >"$rgit_fb_tmp/ident"
		rgit_fb_reply 0
		;;
	tag)
		eval "$rgit_fb_tag" <"$rgit_fb_tmp/tag" >"$rgit_fb_tmp/tag-out"
		rgit_fb_reply $?
		;;
	*)
		exit 0
		;;
	esac
done
exit 0
"#,
    );
    s
}

/// How a request ended.
pub enum Reply {
    /// The filter's exit status.
    Status(i32),
    /// The shell ended (a filter called `exit`): its exit status.
    Exited(i32),
}

/// The running shell.
pub struct Shell {
    child: Child,
    requests: Option<std::io::PipeWriter>,
    replies: std::io::PipeReader,
    /// Bytes read from the shell that may still be the start of a marker.
    pending: Vec<u8>,
    /// Start of every reply marker: US and the run's token.
    marker: Vec<u8>,
}

impl Shell {
    /// Start the shell in `workdir` with `env`, run `--setup`; the shell
    /// and the setup's status.
    pub fn start(
        filters: &Filters,
        tempdir: &Path,
        workdir: &Path,
        empty_tree: &str,
        env: &[(std::ffi::OsString, std::ffi::OsString)],
    ) -> Result<(Shell, Reply), Die> {
        let token = format!(
            "rgitfb{:x}{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let script = tempdir.join("driver.sh");
        std::fs::write(&script, driver(filters, tempdir, workdir, empty_tree, &token))
            .map_err(|e| Die::Fatal(e.to_string()))?;
        let (req_r, req_w) = std::io::pipe().map_err(|e| Die::Fatal(e.to_string()))?;
        let (rep_r, rep_w) = std::io::pipe().map_err(|e| Die::Fatal(e.to_string()))?;
        let _ = rgit_fs::stdio::stdout().flush();
        let mut cmd = Command::new(rgit_fs::spawn::shell_path());
        cmd.arg(&script)
            .current_dir(workdir)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::from(req_r))
            .stdout(Stdio::from(rep_w));
        let child = cmd.spawn().map_err(|e| Die::Fatal(e.to_string()))?;
        // `cmd` owned the child's ends of the pipes; drop it so that only
        // the child holds them and an exited shell shows as end of file.
        drop(cmd);
        let mut marker = vec![0x1f];
        marker.extend_from_slice(token.as_bytes());
        marker.push(b':');
        let mut shell = Shell {
            child,
            requests: Some(req_w),
            replies: rep_r,
            pending: Vec::new(),
            marker,
        };
        let reply = shell.read_reply()?;
        Ok((shell, reply))
    }

    /// Pass the shell's output on to our standard output.
    fn forward(bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut out = rgit_fs::stdio::stdout().lock();
        let _ = out.write_all(bytes);
        let _ = out.flush();
    }

    /// Read the shell's output up to the next marker; its status.
    fn read_reply(&mut self) -> Result<Reply, Die> {
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(at) = self
                .pending
                .windows(self.marker.len())
                .position(|w| w == self.marker.as_slice())
            {
                let from = at + self.marker.len();
                if let Some(end) = self.pending[from..].iter().position(|&b| b == 0x1e) {
                    let status = String::from_utf8_lossy(&self.pending[from..from + end])
                        .trim()
                        .parse()
                        .unwrap_or(1);
                    Self::forward(&self.pending[..at]);
                    self.pending.drain(..from + end + 1);
                    return Ok(Reply::Status(status));
                }
            } else if let Some(us) = self.pending.iter().rposition(|&b| b == 0x1f) {
                // Everything before a possible start of a marker is output.
                Self::forward(&self.pending[..us]);
                self.pending.drain(..us);
            } else {
                Self::forward(&self.pending);
                self.pending.clear();
            }
            let n = self
                .replies
                .read(&mut chunk)
                .map_err(|e| Die::Fatal(e.to_string()))?;
            if n == 0 {
                Self::forward(&self.pending);
                self.pending.clear();
                drop(self.requests.take());
                let status = self.child.wait().map_err(|e| Die::Fatal(e.to_string()))?;
                return Ok(Reply::Exited(status.code().unwrap_or(128)));
            }
            self.pending.extend_from_slice(&chunk[..n]);
        }
    }

    /// Send `request` and wait for its status.
    pub fn request(&mut self, request: &str) -> Result<Reply, Die> {
        let _ = rgit_fs::stdio::stdout().flush();
        let _ = std::io::stderr().flush();
        let Some(w) = self.requests.as_mut() else {
            return Ok(Reply::Exited(128));
        };
        if w.write_all(format!("{request}\n").as_bytes()).is_err() || w.flush().is_err() {
            // The shell is gone; collect its status.
            return self.read_reply();
        }
        self.read_reply()
    }

    /// End the shell.
    pub fn finish(mut self) {
        drop(self.requests.take());
        let mut chunk = [0u8; 8192];
        while let Ok(n) = self.replies.read(&mut chunk) {
            if n == 0 {
                break;
            }
            Self::forward(&chunk[..n]);
        }
        let _ = self.child.wait();
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if self.requests.take().is_some() {
            let _ = self.child.wait();
        }
    }
}
