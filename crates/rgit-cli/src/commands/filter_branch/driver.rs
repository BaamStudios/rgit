// SPDX-License-Identifier: MIT
//! The shell the filters run in.
//!
//! The documentation promises that filters are evaluated with `eval` in one
//! shell: what `--setup` defines (functions, variables) is visible to the
//! later filters, and shell state carries over from one commit to the
//! next. The commit filter is the exception, it runs in a shell of its
//! own (as `"git commit-tree"`) that only gets the convenience functions.
//!
//! So one `sh` lives for the whole run. rgit drives it over two pipes: it
//! writes a request line to the shell's file descriptor 3 (`env`, `tree`,
//! `index`, `parent`, `msg`, `commit <parent args>`, `tag`,
//! `ident`) and reads the exit
//! status of the evaluated filter back from file descriptor 4. Data goes
//! through files in the temporary directory. The filters see neither
//! descriptor. A filter that ends the shell (`exit`) ends the run with the
//! shell's exit status, as with git.

use std::io::{BufRead, BufReader, Write};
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
fn driver(filters: &Filters, tempdir: &Path, workdir: &Path, empty_tree: &str) -> Vec<u8> {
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
	printf '%s\n' "$1" >&4
}
cd "$rgit_fb_work" || exit 1
eval "$rgit_fb_setup" 3<&- 4>&-
rgit_fb_reply $?
while read -r rgit_fb_cmd rgit_fb_args <&3
do
	cd "$rgit_fb_work" || exit 1
	case "$rgit_fb_cmd" in
	env)
		. "$rgit_fb_tmp/env"
		eval "$rgit_fb_env" 3<&- 4>&-
		rgit_fb_reply $?
		;;
	tree)
		eval "$rgit_fb_tree" 3<&- 4>&-
		rgit_fb_reply $?
		;;
	index)
		eval "$rgit_fb_index" 3<&- 4>&-
		rgit_fb_reply $?
		;;
	parent)
		eval "$rgit_fb_parent" <"$rgit_fb_tmp/parents" >"$rgit_fb_tmp/parents-out" 3<&- 4>&-
		rgit_fb_reply $?
		;;
	msg)
		eval "$rgit_fb_msg" <"$rgit_fb_tmp/message" >"$rgit_fb_tmp/message-out" 3<&- 4>&-
		rgit_fb_reply $?
		;;
	commit)
		set -f
		set -- "$(cat "$rgit_fb_tmp/tree-id")" $rgit_fb_args
		set +f
		"$rgit_fb_sh" -c "$rgit_fb_functions$rgit_fb_commit" "git commit-tree" "$@" \
			<"$rgit_fb_tmp/message-out" >"$rgit_fb_tmp/commit-out" 3<&- 4>&-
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
		eval "$rgit_fb_tag" <"$rgit_fb_tmp/tag" >"$rgit_fb_tmp/tag-out" 3<&- 4>&-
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
    replies: BufReader<std::io::PipeReader>,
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
        let script = tempdir.join("driver.sh");
        std::fs::write(&script, driver(filters, tempdir, workdir, empty_tree))
            .map_err(|e| Die::Fatal(e.to_string()))?;
        let (req_r, req_w) = std::io::pipe().map_err(|e| Die::Fatal(e.to_string()))?;
        let (rep_r, rep_w) = std::io::pipe().map_err(|e| Die::Fatal(e.to_string()))?;
        let _ = std::io::stdout().flush();
        let mut cmd = Command::new(rgit_fs::spawn::shell_path());
        cmd.arg(&script)
            .current_dir(workdir)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::inherit());
        pass_fds(&mut cmd, &req_r, &rep_w);
        let child = cmd.spawn().map_err(|e| Die::Fatal(e.to_string()))?;
        drop(req_r);
        drop(rep_w);
        let mut shell = Shell {
            child,
            requests: Some(req_w),
            replies: BufReader::new(rep_r),
        };
        let reply = shell.read_reply()?;
        Ok((shell, reply))
    }

    fn read_reply(&mut self) -> Result<Reply, Die> {
        let mut line = String::new();
        let n = self
            .replies
            .read_line(&mut line)
            .map_err(|e| Die::Fatal(e.to_string()))?;
        if n == 0 {
            drop(self.requests.take());
            let status = self.child.wait().map_err(|e| Die::Fatal(e.to_string()))?;
            return Ok(Reply::Exited(status.code().unwrap_or(128)));
        }
        Ok(Reply::Status(line.trim().parse().unwrap_or(1)))
    }

    /// Send `request` and wait for its status.
    pub fn request(&mut self, request: &str) -> Result<Reply, Die> {
        let _ = std::io::stdout().flush();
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

/// Make `requests` the child's descriptor 3 and `replies` its descriptor 4.
#[cfg(unix)]
fn pass_fds(cmd: &mut Command, requests: &std::io::PipeReader, replies: &std::io::PipeWriter) {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let r = requests.as_raw_fd();
    let w = replies.as_raw_fd();
    // SAFETY: only fcntl(2) and dup2(2), which are async-signal-safe, run
    // between fork and exec; they touch descriptors of the child only.
    unsafe {
        cmd.pre_exec(move || {
            // Move both out of the way first: either may be 3 or 4.
            let r2 = libc::fcntl(r, libc::F_DUPFD, 10);
            let w2 = libc::fcntl(w, libc::F_DUPFD, 10);
            if r2 < 0 || w2 < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(r2, 3) < 0 || libc::dup2(w2, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(r2);
            libc::close(w2);
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn pass_fds(_: &mut Command, _: &std::io::PipeReader, _: &std::io::PipeWriter) {}
