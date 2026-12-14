# Platforms

**Owner decision (2026-11-26, issue #183):** rgit targets **Linux, Windows and
macOS** with git-level compatibility. On each of them rgit behaves like the
reference git built for that platform (Git for Windows on Windows).

Linux has been the only tested platform up to M3. This page records what the
other two need, what is done and how it is checked.

## What CI checks

| Platform | Runner | Checked | Blocking |
|---|---|---|---|
| Linux | `ubuntu-latest` | `cargo fmt`, `cargo clippy -D warnings`, `cargo test --all`, MSRV, conformance suite | everything |
| macOS | `macos-latest` (APFS: case-insensitive, normalisation-insensitive) | `cargo clippy --all-targets -D warnings`, `cargo test --all` | build, clippy, and every test target that is not in the baseline |
| Windows | `windows-latest` (NTFS, MSVC toolchain, Git for Windows as reference) | the same | the same |

Pushes to `main` and `integration/**` run the Linux jobs only. The macOS and
Windows jobs (`platform` in `ci.yml`, `conformance-macos` and
`conformance-windows` in `conformance.yml`) run nightly on `main` and on a
manual run that names them in the `jobs` input, e.g.
`gh workflow run ci.yml --ref <branch> -f jobs=platform` (owner decision
2026-12-14). A manual run with `jobs` set runs only the named jobs, so a fix
is retested without the rest; an empty `jobs` runs every Linux job.

The job `platform` in `.github/workflows/ci.yml` runs the complete test suite
on macOS and Windows. `scripts/platform-tests.py` builds every test target,
runs each test executable on its own with a time limit (a test that hangs
fails its target instead of the whole job) and compares the targets that fail
with the recorded baseline of the platform:

- `ci/platform/macos.txt`, `ci/platform/windows.txt`: one test target per line
  as cargo names it (`-p rgit-cli --test add`), or `-p <crate>` for a whole
  crate, each with the number of the issue that tracks the failure. A line
  that starts with `skip` names a target that is not run at all (it hangs).
- A target that fails and is not listed fails the job. A listed target that
  passes produces a notice: remove the line.
- Nothing is skipped silently: a target is either green or listed with an
  issue.

Locally: `PLATFORM_TESTS_ONLY='rgit-index' scripts/platform-tests.py macos`
runs the targets whose name matches.

Tests that only make sense on a POSIX system (signals, pseudo terminals, Unix
sockets, file modes) are compiled with `#[cfg(unix)]` and do not exist on
Windows.

The conformance suite (git's own test scripts, `rgit-conformance`) runs on
Linux, macOS and Windows: the workflow `.github/workflows/conformance.yml` has
the jobs `conformance-macos` and `conformance-windows` next to the Linux ones
(#684). Each platform has its own baseline in rgit-conformance
(`baseline-macos.txt`, `baseline-windows.txt`; README there, "Platform
baselines"). Until a platform's baseline file exists the job only records one
(artifact `conformance-results-<platform>`: the baseline and a `STATUS-<platform>.md`),
without gating; once the file is committed, a case that passed and fails
again fails the job. The file-system scripts (`t0050`, `t6419`, `t7062`,
`t3910`) see their prerequisites (`CASE_INSENSITIVE_FS`, `UTF8_NFD_TO_NFC`,
`MINGW`) true on those runners. On Linux they can be run on a `casefold`
tmpfs (see below).

## File-system differences and the settings that describe them

rgit reads the same `core.*` settings as git (git-config(1)). `git init` and
`git clone` probe the file system and record what they find.

| Setting | Meaning | Default / probe | State in rgit |
|---|---|---|---|
| `core.ignoreCase` | names that differ only in case are one file | probed at `init` (`true` on APFS/HFS+, NTFS, FAT) | probe; case-insensitive index lookups in `add`, `status`, `ls-files -o`, `clean`, `mv`, checkout/merge/reset (untracked-file checks), collision warning of `clone` |
| `core.precomposeUnicode` | macOS only: file names read from disk and from the command line are converted from decomposed (NFD) to precomposed (NFC) form | probed at `init` on macOS | probe; work tree walks (`add`, `status`, `ls-files -o`/`-k`, `clean`, `grep`, `sparse-checkout`, `diff --no-index`, checkout checks), command-line arguments and the repository's own directories (`rev-parse --show-prefix`/`--show-toplevel`). Ref and worktree names are not read back converted: rgit writes them from precomposed arguments, and APFS keeps the form it was given. Ignored on other platforms, as in git |
| `core.protectNTFS` | refuse paths NTFS treats as `.git` (`git~1`, `.git.`, `.git ` , `.git::$INDEX_ALLOCATION`, backslash-separated) and symbolic links it treats as `.gitmodules` | `true` on every platform | every index writer (`add`, `update-index`, `mv`, `reset`, `apply`, ...), checkout paths and tree checks (`fsck`) |
| `core.protectHFS` | refuse `.git` with code points HFS+ ignores (zero-width joiners, direction marks, ...) | `true` on macOS | as `core.protectNTFS` |
| `core.symlinks` | `false`: symbolic links are checked out as small text files | probed at `init` (`false` on Windows without the privilege) | probe and checkout |
| `core.fileMode` | `false`: the executable bit of the work tree is not trusted | probed at `init` (`false` on Windows, FAT) | probe and stat comparison |
| `core.autocrlf`, `core.eol` | line ending conversion | unset; Git for Windows sets `core.autocrlf=true` in its *system* configuration, it is not a built-in default | conversion implemented (rgit-convert) |

Only ASCII letters fold for `core.ignoreCase`, as in git.

## Testing a case-insensitive file system on Linux

Linux 6.13 and later can mount a case-insensitive, normalisation-insensitive
tmpfs inside a user namespace, without root:

```sh
unshare -Urm sh -c '
  mount -t tmpfs -o casefold tmpfs /path/to/dir &&
  chattr +F /path/to/dir &&
  TMPDIR=/path/to/dir cargo test -p rgit-cli --test ignorecase'
```

The differential tests then run with the folding file system as their work
directory, and the conformance scripts see the `CASE_INSENSITIVE_FS`
prerequisite when `./run --out /path/to/dir/results` puts the trash
directories there.

`core.precomposeUnicode` is implemented by git on macOS only, so rgit ignores
it elsewhere too. For testing, `RGIT_TEST_PRECOMPOSE_UNICODE=1` makes rgit
honour the setting on any platform; on the casefold tmpfs (which does not
tell NFC and NFD names apart, like APFS) `t3910-mac-os-precompose.sh` then
runs against rgit. The variable is a test switch, not a feature.

## Windows: what is missing

rgit builds for Windows, and clippy is clean. The larger areas that are not
done have their own issues:

| Issue | Area |
|---|---|
| #679 | the test targets that fail on the Windows runner (`ci/platform/windows.txt`) |
| #681 | path handling (done: drive letters, UNC paths, backslashes, `\\?\` prefixes, reserved device names, `core.longpaths`; the differential tests are `windows_paths.rs`, `windows_longpaths.rs`, `protect_paths.rs`) |
| #682 | process handling (done, see below) |
| #683 | file modes, symbolic links, stat data (done; the symbolic link and hard link cases of the differential tests run on Windows when the process may create links, `rgit_difftest::symlinks_supported`) |
| #684 | the conformance suite on macOS and Windows runners |

Process handling on Windows follows Git for Windows:

- The pager (`core.pager`, `pager.<cmd>`, `GIT_PAGER`) is started when stdout
  is a console, through the `sh.exe` of Git for Windows when the command has
  shell syntax; stdout (and a console stderr) go into its input, and rgit
  waits for it at exit and when the console sends Ctrl+C or Ctrl+Break.
- Hooks, `!alias`, `core.editor`, `GIT_SSH_COMMAND`, filters, credential
  helpers and external drivers run through that `sh.exe` (`rgit_fs::spawn`),
  with the quoting rules of the MSYS runtime; hook scripts are run by the
  interpreter of their `#!` line.
- There are no signals: a child's exit status is its exit code. Lock, PID and
  temporary files (and a clone in progress) are removed by a console control
  handler on Ctrl+C, Ctrl+Break, closing the console, logoff and shutdown
  (`rgit-fs/src/registry.rs`); the process then ends with 0xC000013A as usual.
  A write to standard output that fails because the reader of the pipe is
  gone (`rgit log | head`) ends rgit quietly with status 141, as Git for
  Windows does (`rgit_fs::stdio::stdout`, and the panic of `print!`);
  `cat-file --batch` reports `Invalid argument` and exits 128, like
  Git for Windows. `rgit_fs::exit` replaces `std::process::exit`, which on
  Windows skips the `atexit` hook that removes lock files.
- `PATH` of hooks and other `sh` children starts with `<Git for Windows>/usr/bin`
  and `$HOME/bin`, also when rgit.exe is outside the installation (the
  installation that provides `sh.exe` is used). Programs are found by
  `.exe` only, as in Git for Windows: a `foo.cmd` on `PATH` is not found as
  `foo` (aliases, editors, helpers), only as `foo.cmd`.
- `credential-cache` uses an AF_UNIX socket (`~/.cache/git/credential/socket`),
  compatible with the client and daemon of Git for Windows in both
  directions. `rgit daemon` listens on Windows; each connection is served by
  a child process whose standard input and output are pipes, relayed to the
  connection by threads (sockets are not inherited on Windows).
- `HOME` defaults to `%HOMEDRIVE%%HOMEPATH%` (else `%USERPROFILE%`), and the
  system configuration file is `<Git for Windows>/etc/gitconfig`
  (`core.autocrlf=true`, `core.symlinks=false`, ...), found from the running
  program or a `git.exe` on `PATH`.

`git fsmonitor--daemon` runs on Linux (inotify, Unix socket) and on Windows
(`ReadDirectoryChangesW`, named pipe). Both share the token, the cookie files
and the pkt-line protocol; only the watcher and the transport differ. The pipe
is named as Git for Windows names it: `\\.\pipe\` followed by the absolute path of
`<git-dir>/fsmonitor--daemon.ipc` with the drive colon turned into `_` and
the slashes into backslashes. Its messages are pkt-line headers and payloads
sent as separate pipe messages (message-mode pipe). macOS has no daemon yet.

macOS: #680 lists the test targets that fail on the macOS runner
(`ci/platform/macos.txt`). The `core.ignoreCase` cases of #685 (refs, literal pathspec prefixes, grep,
untracked cache, collisions, sparse patterns, merge) are covered by
`crates/rgit-cli/tests/ignorecase.rs`; run it on the casefold tmpfs above to
see the cases that need a folding file system.

## Starting programs: one place for the platform rules

CreateProcess runs executables only, so a command string with shell syntax, a
hook that is a shell script and a name such as `git-upload-pack` do not work
as they do on Unix. Git for Windows closes the gap with the `sh.exe` of its
MSYS installation. rgit has these rules in one module, `rgit_fs::spawn`:

| Rule | Helper |
|---|---|
| The shell for `sh -c` is `/bin/sh` on Unix. On Windows it is the `sh.exe` of Git for Windows (MSYS2), looked up in this order: next to the running program (also `..\usr\bin`, `..\bin`, `..\..\usr\bin`); `sh.exe` on `PATH`; for every `PATH` directory that holds `git.exe` (`cmd`, `bin`, `mingw64\bin`) the `usr\bin\sh.exe` or `bin\sh.exe` of its installation; `%ProgramFiles%\Git`, `%ProgramW6432%\Git`, `%LOCALAPPDATA%\Programs\Git`. Without one, errors say "needs a POSIX shell; install Git for Windows" (`no_shell_hint`) | `shell_path`, `shell_command` (not `Command::new("sh")` or `"/bin/sh"`) |
| A program name is searched on `PATH` as `name.exe`, then as a file named exactly `name` | `command`, `command_in` (not `Command::new` for programs a user names: hooks, aliases, helpers, editors) |
| A file that is not an executable is started through its interpreter: the `#!` line (`/bin/sh`, `/usr/bin/perl -w`, `/usr/bin/env python`) names the interpreter by its last component, searched on `PATH` and next to `sh.exe`; `sh` is `shell_path`. Without `#!` the file is a shell script, as with `execvp`'s `ENOEXEC` fallback | same |
| A command string is run through the shell only if it contains shell syntax, as `sh -c '<cmd> "$@"'` with `$0` the command | `rgit_transport::command::Command::shell`, `rgit_ident::editor::shell_command` (all platforms) |
| The tools of Git for Windows (`usr\bin`, first; the MinGW `bin`, last) are in `PATH`, so `cat`, `sed` in an editor or hook snippet are found even when the caller's `PATH` has none. Git for Windows does the same for everything it starts | `add_git_tools_to_path` (called at startup) |
| A file or directory that another process holds is not retried by a timer. The command asks `Unlink of file 'PATH' failed. Should I try again?` (or `Deletion of directory 'PATH' failed. ...`), as often as the answer is yes: the program in `GIT_ASK_YESNO` is run with the question (exit 0 is yes); else a console gets `QUESTION (y/n) `; else the error stands. `PATH` is relative to the work tree. Other platforms do not ask | `remove_file_asking`, `remove_dir_asking` |
| A symbolic link made before its target is a file link, and a directory link when the target turns out to be a directory once the checkout is done | `symlink`, `finish_symlinks` |

The local transport, `ext::` remote helpers, credential helpers,
`core.editor`/`GIT_EDITOR`, external diff, hooks, aliases with `!`,
`filter.<driver>.*` and `submodule foreach` all start their programs this way.
On Unix the module is `Command::new` and `/bin/sh`, so nothing changes.
Everything that needs a POSIX shell or Unix tools is handed to the MSYS2
environment of Git for Windows; rgit does not bundle a shell. `push_arg`
quotes the `$0` of `sh -c` command strings for the MSYS command-line parser
(`"$EDITOR"` without a blank would take the next argument into itself);
`self_exe` gives `git.exe`/`rgit.exe` for starting `git` again when rgit runs
as `git-upload-pack.exe` or `scalar.exe`.

`filter-branch` still needs a POSIX system: its driver passes two inherited
pipes (file descriptors 3 and 4) to the shell.

## Paths and system messages: one place for the platform rules

git keeps paths in one form on every platform, and Git for Windows converts
what the system reports to that form. rgit has these rules in one module,
`rgit_fs::path`, instead of at each call:

| Rule | Helper |
|---|---|
| A path is absolute when it starts with `/`; on Windows also with `\` or a drive (`C:/x`, `C:x`) | `is_absolute`, `is_absolute_bytes` (not `Path::is_absolute`, which wants a drive and a root on Windows) |
| Components are joined with `/` on every platform | `join` (not `Path::join`, which inserts `\` on Windows) |
| The current directory and resolved paths have `/` and no `\\?\` prefix | `current_dir`, `canonicalize` (not `std::fs::canonicalize`, whose `\\?\C:\...` result switches off `/` and `..`), `to_slash`, `simplified` |
| What the user typed (environment, configuration, command line) stays as typed | no conversion; `HOME` and `GIT_CONFIG_SYSTEM` are the exceptions Git for Windows makes (`rgit_config::Environment::home`) |

The text of a failed system call is `rgit_fs::messages::strerror` everywhere
(the other crates' helpers call it). On Windows it gives the C library's words
for the `errno` value a system error code stands for ("No such file or
directory", not "The system cannot find the file specified."), as Git for
Windows prints them. `rgit_fs::set_modified` sets the time of a read-only
file (objects, packs) on every platform.

Texts that come from the C library and differ between platforms are chosen at
compile time where rgit words them itself: the `regerror` reasons
(`rgit-revwalk/src/walk/messages.rs`), the padded count of `wc -l` in the
progress of `subtree split` on macOS.

## Running the Windows unit tests on Linux

The unit tests of most crates run under Wine, without a Windows machine:

```sh
rustup target add x86_64-pc-windows-gnu          # needs x86_64-w64-mingw32-gcc
cargo test --target x86_64-pc-windows-gnu -p rgit-fs -p rgit-repo --lib --no-run
wine target/x86_64-pc-windows-gnu/debug/deps/rgit_repo-*.exe
cargo clippy --all-targets --target x86_64-pc-windows-gnu -- -D warnings
```

Differential tests need Git for Windows and a POSIX shell and return early
without them; they run on the Windows runner only. Wine is not Windows (it
words system errors differently, for one), so a test that passes there is a
hint, not proof.
