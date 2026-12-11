// SPDX-License-Identifier: MIT
//! Bytes that are not UTF-8 in arguments, configuration values and the
//! environment, through common commands, against the reference git: output,
//! exit codes and the repository afterwards must be identical.

#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use rgit_difftest::Fixture;

fn os(b: &[u8]) -> OsString {
    OsStr::from_bytes(b).to_owned()
}

/// A repository with a commit, a tag, a branch, a note and files whose
/// names are not UTF-8.
fn base() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("a", "a\n")
        .write("d/c", "c\n")
        .write(OsStr::from_bytes(b"caf\xe9"), "latin\n")
        .write(OsStr::from_bytes(b"d/\xff\xfe"), "ff\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first line", "-m", "body"])
        .git(["tag", "v1"])
        .git(["branch", "side"])
        .tick()
        .write("a", "a2\n")
        .write("d/c", "c2\n")
        .write(OsStr::from_bytes(b"caf\xe9"), "latin2\n")
        .write("untracked", "u\n")
}

type Case = (&'static str, Vec<OsString>, Vec<(&'static str, OsString)>);

fn case(label: &'static str, args: Vec<OsString>) -> Case {
    (label, args, Vec::new())
}

fn a(parts: &[&[u8]]) -> Vec<OsString> {
    parts.iter().map(|p| os(p)).collect()
}

fn cases() -> Vec<Case> {
    let mut v: Vec<Case> = Vec::new();
    let mut c = |label: &'static str, parts: &[&[u8]]| v.push(case(label, a(parts)));
    // Byte patterns.
    c("grep backslash", &[b"grep", b"-c", b"-e", b"\\\xe9"]);
    c(
        "grep class backslash",
        &[b"grep", b"-c", b"-e", b"[\\\xe9]"],
    );
    c("grep class neg", &[b"grep", b"-c", b"-e", b"[^\xe9]"]);
    c("grep -G cls", &[b"grep", b"-e", b"[\xe9\xff]"]);
    c("grep lit", &[b"grep", b"-n", b"-e", b"caf\xe9"]);
    c("grep -F", &[b"grep", b"-F", b"-e", b"\xff"]);
    c("grep -E alt", &[b"grep", b"-E", b"-e", b"(latin|\xe9)"]);
    c(
        "config set --value",
        &[b"config", b"set", b"--value=\xe9", b"k.v", b"x"],
    );
    c(
        "config get --value",
        &[b"config", b"get", b"--value=\xe9", b"core.bare"],
    );
    c(
        "config --fixed-value",
        &[
            b"config",
            b"set",
            b"--fixed-value",
            b"--value=\xe9",
            b"core.bare",
            b"x",
        ],
    );
    // Command-line configuration.
    c("-c name", &[b"-c", b"k\xff.v=x", b"config", b"-l"]);
    c("-c name ascii", &[b"-c", b"k zz.v=x", b"config", b"-l"]);
    c(
        "-c include.path",
        &[b"-c", b"include.path=\xff", b"config", b"-l"],
    );
    c(
        "-c include.path ascii",
        &[b"-c", b"include.path=zz", b"config", b"-l"],
    );
    c("grep -O", &[b"grep", b"-O\xff", b"-e", b"a"]);
    c("grep -O ascii", &[b"grep", b"-Ozz", b"-e", b"a"]);
    c("grep option after", &[b"grep", b"a", b"-n", b"-e", b"b"]);
    c("diff -O", &[b"diff", b"-O\xff"]);
    c("diff -O ascii", &[b"diff", b"-Ozz"]);
    c("diff --cached -O ascii", &[b"diff", b"--cached", b"-Ozz"]);
    c("am missing", &[b"am", b"zz"]);
    c("am missing ff", &[b"am", b"\xff"]);
    c("help missing", &[b"help", b"zz"]);
    c("help missing ff", &[b"help", b"\xff"]);
    c(
        "format-patch description",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--cover-letter",
            b"--description-file=zz",
        ],
    );
    c(
        "format-patch description ff",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--cover-letter",
            b"--description-file=\xff",
        ],
    );
    c("push plain", &[b"push", b"."]);
    c("push -o", &[b"push", b"-o", b"\xe9\xff", b"."]);
    c("push -o ascii", &[b"push", b"-o", b"zz", b"."]);
    c(
        "push --receive-pack",
        &[b"push", b"--receive-pack=\xe9", b"."],
    );
    c(
        "push --force-with-lease",
        &[b"push", b"--force-with-lease=\xff", b"."],
    );
    c("push --repo", &[b"push", b"--repo=\xe9"]);
    c(
        "push --push-option",
        &[b"push", b"--push-option=\xe9", b"--dry-run", b"."],
    );
    c("--work-tree missing", &[b"--work-tree=\xe9", b"status"]);
    c("--work-tree missing ascii", &[b"--work-tree=zz", b"status"]);
    c(
        "--work-tree missing add",
        &[b"--work-tree=zz", b"add", b"."],
    );
    c(
        "--work-tree missing stash",
        &[b"--work-tree=zz", b"stash", b"list"],
    );
    // Messages.
    c("commit -m", &[b"commit", b"-am", b"caf\xe9 \xff \x80 end"]);
    c("commit -m cont", &[b"commit", b"-am", b"\x80\x80\xbf"]);
    c("commit -m eucjp", &[b"commit", b"-am", b"\xa4\xa2\xa4\xa4"]);
    c("commit -m trunc", &[b"commit", b"-am", b"x \xe3\x81"]);
    c(
        "commit -m two",
        &[b"commit", b"-am", b"s\xe9", b"-m", b"b\xff"],
    );
    c(
        "commit -m latin1 file",
        &[b"commit", b"-m", b"\xe9", b"--", b"a"],
    );
    c(
        "commit --allow-empty",
        &[b"commit", b"--allow-empty", b"-m", b"\xe9"],
    );
    c(
        "commit --fixup=amend",
        &[
            b"commit",
            b"--allow-empty",
            b"--fixup=amend:HEAD",
            b"-m",
            b"\xe9",
        ],
    );
    c(
        "commit --author",
        &[b"commit", b"-am", b"x", b"--author=N\xe9 <n@x.org>"],
    );
    c(
        "commit --author ff",
        &[b"commit", b"-am", b"x", b"--author=\xff <n@x.org>"],
    );
    c(
        "commit --cleanup",
        &[b"commit", b"-am", b"  \xe9  \n\n\n#c", b"--cleanup=strip"],
    );
    c(
        "commit -c i18n",
        &[
            b"-c",
            b"i18n.commitencoding=ISO-8859-1",
            b"commit",
            b"-am",
            b"\xe9",
        ],
    );
    c(
        "commit --trailer",
        &[b"commit", b"-am", b"x", b"--trailer", b"Fix\xe9: v\xff"],
    );
    c(
        "commit --amend -m",
        &[b"commit", b"--amend", b"-m", b"\xe9\xff"],
    );
    c("commit --date", &[b"commit", b"-am", b"x", b"--date=\xff"]);
    c(
        "commit pathspec",
        &[b"commit", b"-m", b"x", b"--", b"caf\xe9"],
    );
    c(
        "commit pathspec ff",
        &[b"commit", b"-m", b"x", b"--", b"d/\xff\xfe"],
    );
    c(
        "commit-tree -m",
        &[b"commit-tree", b"-m", b"\xe9\xff", b"HEAD^{tree}"],
    );
    c(
        "commit-tree -F",
        &[
            b"commit-tree",
            b"-m",
            b"\xff",
            b"-p",
            b"HEAD",
            b"HEAD^{tree}",
        ],
    );
    c("tag -m", &[b"tag", b"-a", b"-m", b"t\xe9\xff", b"v2"]);
    c("tag -m cont", &[b"tag", b"-a", b"-m", b"\x80", b"v2"]);
    c("tag name", &[b"tag", b"v\xff"]);
    c("tag name -m", &[b"tag", b"-m", b"x", b"v\xe9"]);
    c("tag -l pattern", &[b"tag", b"-l", b"v\xff*"]);
    c("tag -d", &[b"tag", b"-d", b"v\xff"]);
    c("tag -f -m", &[b"tag", b"-f", b"-a", b"-m", b"\xe9", b"v1"]);
    c(
        "tag --cleanup",
        &[b"tag", b"-a", b"-m", b"\xe9 \n\n", b"v3"],
    );
    c("notes add -m", &[b"notes", b"add", b"-m", b"n\xe9\xff"]);
    c(
        "notes add -m two",
        &[b"notes", b"add", b"-m", b"\xe9", b"-m", b"\xff"],
    );
    c("notes append", &[b"notes", b"append", b"-m", b"\xe9\xff"]);
    c(
        "notes --ref",
        &[b"notes", b"--ref", b"r\xe9", b"add", b"-m", b"x"],
    );
    c("notes edit-less show", &[b"notes", b"--ref=\xff", b"list"]);
    // Names of refs.
    c("branch name", &[b"branch", b"b\xff"]);
    c("branch name e9", &[b"branch", b"caf\xe9"]);
    c("branch -m", &[b"branch", b"-m", b"side", b"s\xe9"]);
    c("branch -d missing", &[b"branch", b"-d", b"\xff"]);
    c("branch --list", &[b"branch", b"--list", b"\xff*"]);
    c("branch --contains", &[b"branch", b"--contains", b"\xff"]);
    c("checkout -b", &[b"checkout", b"-b", b"b\xe9"]);
    c("checkout missing", &[b"checkout", b"\xe9"]);
    c("switch -c", &[b"switch", b"-c", b"b\xff\xfe"]);
    c("switch -c cont", &[b"switch", b"-c", b"\x80"]);
    c("update-ref", &[b"update-ref", b"refs/heads/x\xff", b"HEAD"]);
    c(
        "update-ref -m",
        &[b"update-ref", b"-m", b"\xe9\xff", b"refs/heads/y", b"HEAD"],
    );
    c(
        "update-ref -m reflog",
        &[
            b"update-ref",
            b"--create-reflog",
            b"-m",
            b"\xe9",
            b"refs/heads/y",
            b"HEAD",
        ],
    );
    c(
        "symbolic-ref -m",
        &[
            b"symbolic-ref",
            b"-m",
            b"\xff",
            b"HEAD",
            b"refs/heads/n\xe9",
        ],
    );
    c(
        "symbolic-ref",
        &[b"symbolic-ref", b"refs/heads/\xff", b"refs/heads/side"],
    );
    c(
        "check-ref-format",
        &[b"check-ref-format", b"refs/heads/\xff\xfe"],
    );
    c(
        "check-ref-format branch",
        &[b"check-ref-format", b"--branch", b"\xe9"],
    );
    c("show-ref", &[b"show-ref", b"--verify", b"refs/heads/\xff"]);
    c("show-ref pattern", &[b"show-ref", b"\xff"]);
    c(
        "for-each-ref",
        &[
            b"for-each-ref",
            b"--format=\xe9%(refname)\xff",
            b"refs/heads",
        ],
    );
    c("for-each-ref pattern", &[b"for-each-ref", b"refs/\xff"]);
    c(
        "for-each-ref --contains",
        &[b"for-each-ref", b"--contains=\xff"],
    );
    c(
        "describe --match",
        &[b"describe", b"--tags", b"--match", b"v\xff*"],
    );
    c(
        "describe --abbrev",
        &[b"describe", b"--always", b"--dirty=-\xe9"],
    );
    c("name-rev", &[b"name-rev", b"--refs=\xff*", b"HEAD"]);
    c("rename remote", &[b"remote", b"rename", b"\xe9", b"\xff"]);
    c("remote add", &[b"remote", b"add", b"r\xe9", b"/p/\xff"]);
    c("remote add url", &[b"remote", b"add", b"o", b"/p/\xff"]);
    c("remote set-url", &[b"remote", b"set-url", b"\xe9", b"x"]);
    c("remote get-url", &[b"remote", b"get-url", b"\xff"]);
    c("fetch bad", &[b"fetch", b"/nonexistent/\xff"]);
    c("push bad", &[b"push", b"/nonexistent/\xe9", b"HEAD"]);
    c("ls-remote bad", &[b"ls-remote", b"/nonexistent/\xff"]);
    // Revisions.
    c("rev-parse verify", &[b"rev-parse", b"--verify", b"\xff"]);
    c(
        "rev-parse verify q",
        &[b"rev-parse", b"-q", b"--verify", b"\xe9^{commit}"],
    );
    c("rev-parse path", &[b"rev-parse", b"HEAD:caf\xe9"]);
    c("rev-parse path ff", &[b"rev-parse", b"HEAD:d/\xff\xfe"]);
    c("rev-parse path missing", &[b"rev-parse", b"HEAD:\xff"]);
    c("rev-parse --", &[b"rev-parse", b"--", b"\xff"]);
    c("rev-parse arg", &[b"rev-parse", b"\xff"]);
    c(
        "rev-parse --abbrev-ref",
        &[b"rev-parse", b"--abbrev-ref", b"\xff"],
    );
    c("rev-parse --short", &[b"rev-parse", b"--short", b"HEAD"]);
    c(
        "rev-parse --git-path",
        &[b"rev-parse", b"--git-path", b"x\xff"],
    );
    c(
        "rev-parse --default",
        &[b"rev-parse", b"--default", b"\xff"],
    );
    c(
        "rev-parse --prefix",
        &[b"rev-parse", b"--prefix", b"\xe9/", b"a"],
    );
    c(
        "rev-parse --parseopt",
        &[b"rev-parse", b"--sq-quote", b"\xe9", b"\xff'x"],
    );
    c("rev-list", &[b"rev-list", b"\xff"]);
    c("rev-list --grep", &[b"rev-list", b"--grep=\xe9", b"HEAD"]);
    c(
        "rev-list --author",
        &[b"rev-list", b"--author=\xe9", b"HEAD"],
    );
    c("rev-parse HEAD@{}", &[b"rev-parse", b"HEAD@{\xff}"]);
    c("rev-parse :/", &[b"rev-parse", b":/\xff"]);
    c("rev-parse :/ ok", &[b"rev-parse", b":/f\xe9"]);
    c("cat-file path", &[b"cat-file", b"-p", b"HEAD:caf\xe9"]);
    c("cat-file bad", &[b"cat-file", b"-t", b"\xff"]);
    c("ls-tree", &[b"ls-tree", b"HEAD", b"caf\xe9"]);
    c("ls-tree d/", &[b"ls-tree", b"-r", b"HEAD", b"d/"]);
    c(
        "ls-tree name-only",
        &[b"ls-tree", b"--name-only", b"-r", b"HEAD"],
    );
    c("ls-tree -z", &[b"ls-tree", b"-z", b"-r", b"HEAD"]);
    c("ls-files", &[b"ls-files", b"--", b"caf\xe9"]);
    c("ls-files all", &[b"ls-files", b"-o", b"-c"]);
    c("ls-files -z", &[b"ls-files", b"-z"]);
    c("ls-files -t", &[b"ls-files", b"-t", b"--", b"d/\xff\xfe"]);
    c("ls-files pathspec magic", &[b"ls-files", b":(glob)d/\xff*"]);
    c(
        "ls-files pathspec literal",
        &[b"ls-files", b":(literal)caf\xe9"],
    );
    c(
        "ls-files pathspec icase",
        &[b"ls-files", b":(icase)CAF\xe9"],
    );
    c(
        "ls-files pathspec attr",
        &[b"ls-files", b":(attr:\xff)caf\xe9"],
    );
    c(
        "ls-files pathspec exclude",
        &[b"ls-files", b".", b":!caf\xe9"],
    );
    c("ls-files pathspec glob", &[b"ls-files", b"caf?"]);
    c("ls-files pathspec glob2", &[b"ls-files", b"[\xe9]*"]);
    c("ls-files pathspec cls", &[b"ls-files", b"d/[\xff]*"]);
    c(
        "ls-files --error-unmatch",
        &[b"ls-files", b"--error-unmatch", b"\xe9"],
    );
    c(
        "ls-files --exclude",
        &[b"ls-files", b"-o", b"--exclude=\xff*"],
    );
    c("ls-files -x", &[b"ls-files", b"-o", b"-x", b"un\xff"]);
    c("ls-files --with-tree", &[b"ls-files", b"--with-tree=\xff"]);
    c("ls-files --format", &[b"ls-files", b"--format=%(path)\xff"]);
    c(
        "ls-files --deduplicate",
        &[b"ls-files", b"--deduplicate", b"-s"],
    );
    // Index and work tree.
    c("add", &[b"add", b"caf\xe9"]);
    c("add ff", &[b"add", b"d/\xff\xfe"]);
    c("add missing", &[b"add", b"\xff"]);
    c("add glob", &[b"add", b"caf*"]);
    c("add -n", &[b"add", b"-n", b"."]);
    c("add -v", &[b"add", b"-v", b"."]);
    c("add -A", &[b"add", b"-A"]);
    c(
        "add --pathspec-from-file",
        &[b"add", b"--pathspec-from-file=-"],
    );
    c("rm", &[b"rm", b"-f", b"caf\xe9"]);
    c("rm -n", &[b"rm", b"-n", b"d/\xff\xfe"]);
    c("rm missing", &[b"rm", b"\xff"]);
    c("mv", &[b"mv", b"caf\xe9", b"cafe\xff"]);
    c("mv dir", &[b"mv", b"d/\xff\xfe", b"d/\xe9\xe9"]);
    c("mv missing", &[b"mv", b"\xff", b"x"]);
    c("restore", &[b"restore", b"caf\xe9"]);
    c("restore -S", &[b"restore", b"-S", b"--", b"d/\xff\xfe"]);
    c("restore -s", &[b"restore", b"-s", b"\xff", b"a"]);
    c("checkout -- path", &[b"checkout", b"--", b"caf\xe9"]);
    c(
        "checkout HEAD path",
        &[b"checkout", b"HEAD", b"--", b"d/\xff\xfe"],
    );
    c("checkout bad path", &[b"checkout", b"--", b"\xe9"]);
    c(
        "checkout --pathspec-from-file",
        &[b"checkout", b"--pathspec-from-file=\xff"],
    );
    c("reset path", &[b"reset", b"--", b"caf\xe9"]);
    c("reset bad", &[b"reset", b"\xff"]);
    c("reset -- bad", &[b"reset", b"--", b"\xff"]);
    c("clean -e", &[b"clean", b"-n", b"-e", b"\xff"]);
    c("clean -n", &[b"clean", b"-n", b"-d"]);
    c("clean -n path", &[b"clean", b"-n", b"--", b"\xe9"]);
    c("status path", &[b"status", b"--short", b"--", b"caf\xe9"]);
    c("status", &[b"status", b"--short"]);
    c("status -z", &[b"status", b"-z", b"-uall"]);
    c("status long", &[b"status"]);
    c("status porcelain=2", &[b"status", b"--porcelain=2", b"-z"]);
    c(
        "status ignored",
        &[b"status", b"--ignored", b"--short", b"--", b"\xff"],
    );
    c("diff path", &[b"diff", b"--", b"caf\xe9"]);
    c("diff names", &[b"diff", b"--stat", b"--name-status"]);
    c("diff --stat", &[b"diff", b"--stat", b"HEAD"]);
    c("diff -z", &[b"diff", b"-z", b"--name-only", b"HEAD"]);
    c("diff --numstat", &[b"diff", b"--numstat", b"HEAD"]);
    c("diff --summary", &[b"diff", b"--summary", b"HEAD"]);
    c(
        "diff --src-prefix",
        &[b"diff", b"--src-prefix=\xe9/", b"--dst-prefix=\xff/"],
    );
    c("diff --line-prefix", &[b"diff", b"--line-prefix=\xe9"]);
    c("diff -S", &[b"diff", b"-S\xe9", b"HEAD"]);
    c("diff -G", &[b"diff", b"-Glat\xe9", b"HEAD"]);
    c("diff --relative", &[b"diff", b"--relative=\xff", b"HEAD"]);
    c("diff --output", &[b"diff", b"--output=\xff.out"]);
    c(
        "diff --word-diff-regex",
        &[b"diff", b"--word-diff-regex=\xe9"],
    );
    c("diff --ws", &[b"diff", b"--cached", b"--check"]);
    c(
        "diff --no-index",
        &[b"diff", b"--no-index", b"--", b"caf\xe9", b"a"],
    );
    c(
        "diff --no-index miss",
        &[b"diff", b"--no-index", b"--", b"\xff", b"a"],
    );
    c("diff --anchored", &[b"diff", b"--anchored=\xe9"]);
    c(
        "diff --color-moved-ws",
        &[b"diff", b"--color-moved-ws=\xe9"],
    );
    c(
        "diff-tree",
        &[
            b"diff-tree",
            b"--root",
            b"-r",
            b"--name-only",
            b"-z",
            b"HEAD",
        ],
    );
    c("diff-files", &[b"diff-files", b"--name-only", b"-z"]);
    c("diff-index", &[b"diff-index", b"--name-status", b"HEAD"]);
    c(
        "diff-index path",
        &[b"diff-index", b"HEAD", b"--", b"caf\xe9"],
    );
    c("show", &[b"show", b"--stat", b"--format=%an\xe9", b"HEAD"]);
    c("show path", &[b"show", b"HEAD:d/\xff\xfe"]);
    c(
        "show --name-only",
        &[b"show", b"--name-only", b"--format=", b"HEAD"],
    );
    c(
        "update-index --add",
        &[b"update-index", b"--add", b"caf\xe9"],
    );
    c(
        "update-index --cacheinfo",
        &[
            b"update-index",
            b"--add",
            b"--cacheinfo",
            b"100644,e69de29bb2d1d6434b8b29ae775ad8c2e48c5391,x\xff",
        ],
    );
    c(
        "update-index --index-info",
        &[b"update-index", b"--index-info"],
    );
    c(
        "update-index --assume",
        &[b"update-index", b"--assume-unchanged", b"caf\xe9"],
    );
    c(
        "update-index --remove",
        &[b"update-index", b"--remove", b"\xff"],
    );
    c(
        "update-index --chmod",
        &[b"update-index", b"--chmod=+x", b"d/\xff\xfe"],
    );
    c(
        "checkout-index",
        &[b"checkout-index", b"-f", b"--prefix=\xe9/", b"caf\xe9"],
    );
    c(
        "checkout-index -a",
        &[b"checkout-index", b"-a", b"--prefix=p\xff/"],
    );
    c("write-tree --prefix", &[b"write-tree", b"--prefix=\xe9"]);
    c(
        "read-tree --prefix",
        &[b"read-tree", b"--prefix=\xe9/", b"HEAD"],
    );
    c("hash-object -t", &[b"hash-object", b"-t", b"\xff", b"a"]);
    c(
        "hash-object --path",
        &[b"hash-object", b"--path=\xff", b"a"],
    );
    c("hash-object file", &[b"hash-object", b"caf\xe9"]);
    c("hash-object -w", &[b"hash-object", b"-w", b"d/\xff\xfe"]);
    c("mktree", &[b"mktree", b"--missing"]);
    c("check-attr", &[b"check-attr", b"-a", b"--", b"caf\xe9"]);
    c("check-attr name", &[b"check-attr", b"\xff", b"--", b"a"]);
    c("check-ignore", &[b"check-ignore", b"-v", b"--", b"\xff"]);
    c("check-ignore -z", &[b"check-ignore", b"-z", b"--stdin"]);
    c("blame", &[b"blame", b"HEAD", b"--", b"caf\xe9"]);
    c("blame ff", &[b"blame", b"-s", b"--", b"d/\xff\xfe"]);
    c("blame -L", &[b"blame", b"-L", b"/\xe9/", b"--", b"a"]);
    c("blame --contents", &[b"blame", b"--contents=\xff", b"a"]);
    c("blame missing", &[b"blame", b"--", b"\xff"]);
    c("annotate", &[b"annotate", b"HEAD", b"caf\xe9"]);
    c(
        "archive",
        &[b"archive", b"--prefix=\xe9/", b"-o", b"/dev/null", b"HEAD"],
    );
    c(
        "archive path",
        &[b"archive", b"--format=tar", b"HEAD", b"caf\xe9"],
    );
    c(
        "archive bad path",
        &[b"archive", b"--format=tar", b"HEAD", b"\xff"],
    );
    c(
        "archive --add-file",
        &[b"archive", b"--add-file=\xff", b"HEAD"],
    );
    // Log and searching.
    c("log --grep", &[b"log", b"--format=%s", b"--grep=\xe9"]);
    c("log --grep ff", &[b"log", b"--format=%s", b"--grep=\xff"]);
    c(
        "log --grep -i",
        &[b"log", b"--format=%s", b"-i", b"--grep=FIRST"],
    );
    c(
        "log --grep -F",
        &[b"log", b"--format=%s", b"-F", b"--grep=\xe9"],
    );
    c(
        "log --grep -E",
        &[b"log", b"--format=%s", b"-E", b"--grep=[\xe9]"],
    );
    c(
        "log --grep -P",
        &[b"log", b"--format=%s", b"-P", b"--grep=\\xff"],
    );
    c("log --author", &[b"log", b"--format=%an", b"--author=\xff"]);
    c(
        "log --committer",
        &[b"log", b"--format=%cn", b"--committer=\xe9"],
    );
    c("log -S", &[b"log", b"--format=%s", b"-S\xe9"]);
    c("log -S ok", &[b"log", b"--format=%s", b"-Slatin"]);
    c("log -G", &[b"log", b"--format=%s", b"-G\xe9"]);
    c("log --format literal", &[b"log", b"--format=\xe9%s\xff"]);
    c(
        "log --pretty=tformat",
        &[b"log", b"--pretty=tformat:\xe9%h"],
    );
    c("log --format %an", &[b"log", b"--format=%an|%ae|%cn|%s|%b"]);
    c("log --encoding", &[b"log", b"--encoding=\xff"]);
    c("log --encoding latin1", &[b"log", b"--encoding=ISO-8859-1"]);
    c("log path", &[b"log", b"--format=%h", b"--", b"caf\xe9"]);
    c(
        "log path ff",
        &[b"log", b"--format=%h", b"--", b"d/\xff\xfe"],
    );
    c(
        "log --follow",
        &[b"log", b"--follow", b"--format=%h", b"--", b"caf\xe9"],
    );
    c("log -L", &[b"log", b"-L1,1:caf\xe9", b"--format=%h"]);
    c("log -L regex", &[b"log", b"-L:\xe9:a", b"--format=%h"]);
    c("log --name-only", &[b"log", b"--name-only", b"--format="]);
    c("log --stat", &[b"log", b"--stat", b"--format="]);
    c(
        "log --stat-name-width",
        &[b"log", b"--stat=30", b"--format="],
    );
    c("log --notes", &[b"log", b"--notes=\xff", b"--format=%N"]);
    c("log --show-notes", &[b"log", b"--show-notes=\xe9"]);
    c("log --branches", &[b"log", b"--branches=\xff*"]);
    c("log --tags", &[b"log", b"--tags=\xff*", b"--format=%h"]);
    c(
        "log --exclude",
        &[b"log", b"--all", b"--exclude=\xff*", b"--format=%h"],
    );
    c("log --glob", &[b"log", b"--glob=\xe9*"]);
    c("log --since", &[b"log", b"--since=\xff"]);
    c(
        "log --date",
        &[b"log", b"--date=format:\xe9%Y", b"--format=%ad"],
    );
    c(
        "log --date=format ff",
        &[b"log", b"--date=format:%Y\xff", b"--format=%cd"],
    );
    c(
        "log --decorate-refs",
        &[b"log", b"--decorate-refs=\xff", b"--decorate"],
    );
    c("log --graph", &[b"log", b"--graph", b"--oneline"]);
    c("log --oneline", &[b"log", b"--oneline", b"--decorate"]);
    c("log -z", &[b"log", b"-z", b"--format=%s"]);
    c("log --reflog", &[b"log", b"-g", b"--format=%gs"]);
    c(
        "log --mailmap",
        &[b"log", b"--use-mailmap", b"--format=%aN"],
    );
    c("log --range", &[b"log", b"\xff..HEAD"]);
    c("log rev ff", &[b"log", b"\xff"]);
    c("log --", &[b"log", b"--", b"\xff"]);
    c("log --source", &[b"log", b"--source", b"--oneline"]);
    c(
        "log --ignore-missing",
        &[b"log", b"--ignore-missing", b"\xff"],
    );
    c("shortlog", &[b"shortlog", b"-sne", b"HEAD"]);
    c(
        "shortlog --group",
        &[b"shortlog", b"--group=trailer:\xff", b"HEAD"],
    );
    c(
        "shortlog --format",
        &[b"shortlog", b"--format=\xe9%s", b"HEAD"],
    );
    c("shortlog -w", &[b"shortlog", b"-w\xff", b"HEAD"]);
    c("whatchanged", &[b"whatchanged", b"--format=%s", b"-1"]);
    c("grep", &[b"grep", b"-e", b"lat\xe9"]);
    c("grep ff", &[b"grep", b"\xff"]);
    c("grep -F", &[b"grep", b"-F", b"-e", b"\xff\xfe"]);
    c("grep -i", &[b"grep", b"-i", b"-e", b"LAT\xe9"]);
    c("grep -P", &[b"grep", b"-P", b"-e", b"\\xe9"]);
    c("grep -P bytes", &[b"grep", b"-P", b"-e", b"lat\xe9"]);
    c("grep -E", &[b"grep", b"-E", b"-e", b"(\xe9|\xff)"]);
    c("grep -w", &[b"grep", b"-w", b"-e", b"\xe9"]);
    c(
        "grep -n pathspec",
        &[b"grep", b"-n", b"-e", b"a", b"--", b"caf\xe9"],
    );
    c("grep -l", &[b"grep", b"-l", b"-e", b"l", b"--"]);
    c("grep -c", &[b"grep", b"-c", b"-e", b"\xe9"]);
    c("grep -z", &[b"grep", b"-z", b"-e", b"a"]);
    c("grep --cached", &[b"grep", b"--cached", b"-e", b"\xe9"]);
    c("grep tree", &[b"grep", b"-e", b"a", b"HEAD", b"--", b"d/"]);
    c("grep tree ff", &[b"grep", b"-e", b"ff", b"HEAD"]);
    c(
        "grep tree path",
        &[
            b"grep",
            b"--heading",
            b"-e",
            b"l",
            b"HEAD",
            b"--",
            b"caf\xe9",
        ],
    );
    c("grep -f", &[b"grep", b"-f", b"caf\xe9"]);
    c(
        "grep --and",
        &[b"grep", b"-e", b"l", b"--and", b"-e", b"\xe9"],
    );
    c("grep --untracked", &[b"grep", b"--untracked", b"-e", b"u"]);
    c("grep --column", &[b"grep", b"--column", b"-e", b"\xe9"]);
    c("grep -o", &[b"grep", b"-o", b"-e", b"lat."]);
    c("grep -A", &[b"grep", b"-A1", b"-e", b"\xe9"]);
    c(
        "grep --max-depth",
        &[b"grep", b"--max-depth=0", b"-e", b"a"],
    );
    c("grep -h", &[b"grep", b"-h", b"-e", b"\xe9"]);
    c("grep -I", &[b"grep", b"-I", b"-e", b"\xe9"]);
    c("grep --function-context", &[b"grep", b"-W", b"-e", b"\xe9"]);
    // Configuration.
    c("config set", &[b"config", b"set", b"k.v", b"\xe9\xff"]);
    c("config set cont", &[b"config", b"set", b"k.v", b"\x80"]);
    c("config set sub", &[b"config", b"set", b"k.s\xff.v", b"x"]);
    c("config set sub e9", &[b"config", b"set", b"k.\xe9.v", b"x"]);
    c("config set name", &[b"config", b"set", b"k\xff.v", b"x"]);
    c("config set var", &[b"config", b"set", b"k.v\xff", b"x"]);
    c("config old set", &[b"config", b"k.v", b"\xe9\xff"]);
    c(
        "config set quote",
        &[b"config", b"set", b"k.v", b"a \"\xe9\" #\xff;"],
    );
    c("config set ws", &[b"config", b"set", b"k.v", b" \xe9 "]);
    c(
        "config set --comment",
        &[b"config", b"set", b"--comment", b"c\xe9", b"k.v", b"x"],
    );
    c(
        "config set --all",
        &[b"config", b"set", b"--all", b"k.v", b"\xe9"],
    );
    c(
        "config set --append",
        &[b"config", b"set", b"--append", b"k.v", b"\xff"],
    );
    c(
        "config set --file",
        &[b"config", b"set", b"--file", b"f\xe9", b"k.v", b"x"],
    );
    c(
        "config --file get",
        &[b"config", b"--file", b"\xff", b"k.v"],
    );
    c("config --add", &[b"config", b"--add", b"k.v", b"\xe9"]);
    c("config --type", &[b"config", b"--type=\xff", b"k.v"]);
    c("config get", &[b"config", b"get", b"k.\xff"]);
    c("config get missing", &[b"config", b"get", b"core.\xff"]);
    c(
        "config get --regexp",
        &[b"config", b"get", b"--regexp", b"\xe9"],
    );
    c(
        "config --get-regexp",
        &[b"config", b"--get-regexp", b"\xff"],
    );
    c(
        "config --get-regexp ok",
        &[b"config", b"--get-regexp", b"core\\..*"],
    );
    c(
        "config --get-color",
        &[b"config", b"--get-color", b"\xe9", b"\xff"],
    );
    c("config --unset", &[b"config", b"--unset", b"k\xff.v"]);
    c("config unset", &[b"config", b"unset", b"\xe9"]);
    c(
        "config --rename-section",
        &[b"config", b"--rename-section", b"core", b"\xe9"],
    );
    c(
        "config --remove-section",
        &[b"config", b"--remove-section", b"\xff"],
    );
    c(
        "config rename-section sub",
        &[
            b"config",
            b"--rename-section",
            b"remote.\xe9",
            b"remote.\xff",
        ],
    );
    c("config -f -l", &[b"config", b"-l", b"--name-only"]);
    c("config -l -z", &[b"config", b"-l", b"-z"]);
    c(
        "config --show-origin",
        &[b"config", b"--show-origin", b"-l"],
    );
    c(
        "config --default",
        &[b"config", b"--default", b"\xe9\xff", b"k.v"],
    );
    c(
        "config --default type",
        &[b"config", b"--type=bool", b"--default", b"\xe9", b"k.v"],
    );
    c(
        "config --type=path",
        &[b"config", b"--type=path", b"--default", b"~/\xff", b"k.v"],
    );
    c(
        "config --type=int",
        &[b"config", b"--type=int", b"--default", b"\xe9", b"k.v"],
    );
    c(
        "config --bool",
        &[b"config", b"--bool", b"--default", b"\xe9", b"k.v"],
    );
    c(
        "config --expiry-date",
        &[
            b"config",
            b"--type=expiry-date",
            b"--default",
            b"\xff",
            b"k.v",
        ],
    );
    c(
        "config edit-less",
        &[b"config", b"--worktree", b"k.v", b"\xe9"],
    );
    c(
        "-c key",
        &[b"-c", b"k.v=\xe9\xff", b"config", b"get", b"k.v"],
    );
    c(
        "-c sub",
        &[
            b"-c",
            b"k.\xff.v=x",
            b"config",
            b"get",
            b"--all",
            b"--show-names",
            b"--regexp",
            b"k",
        ],
    );
    c("-c alias", &[b"-c", b"alias.x=log --format=\xe9%s", b"x"]);
    c("alias bad 2", &[b"-c", b"alias.\xe9=status", b"\xe9"]);
    c(
        "--config-env",
        &[b"--config-env=k.v=\xff", b"config", b"get", b"k.v"],
    );
    c(
        "-c core.pager",
        &[b"-c", b"core.editor=\xe9", b"var", b"GIT_EDITOR"],
    );
    c(
        "-c user.name",
        &[
            b"-c",
            b"user.name=N\xe9 \xff",
            b"-c",
            b"user.email=e@x",
            b"commit",
            b"-am",
            b"x",
        ],
    );
    c(
        "-c user.name var",
        &[
            b"-c",
            b"user.name=N\xe9",
            b"-c",
            b"user.email=e@x",
            b"var",
            b"GIT_COMMITTER_IDENT",
        ],
    );
    c(
        "-c user.name only",
        &[
            b"-c",
            b"user.name=\xff",
            b"-c",
            b"user.email=\xe9@x",
            b"var",
            b"GIT_AUTHOR_IDENT",
        ],
    );
    c(
        "-c format.signoff",
        &[
            b"-c",
            b"format.subjectPrefix=\xe9",
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
        ],
    );
    c(
        "-c pretty alias",
        &[b"-c", b"pretty.x=format:\xe9%s", b"log", b"--pretty=x"],
    );
    c("-c log.date", &[b"-c", b"log.date=\xe9", b"log"]);
    c(
        "-c includeIf",
        &[b"-c", b"includeIf.gitdir:\xff.path=x", b"config", b"-l"],
    );
    c(
        "-c url.insteadOf",
        &[b"-c", b"url.\xe9.insteadOf=/p", b"ls-remote", b"/p"],
    );
    c(
        "-c credential",
        &[b"-c", b"credential.helper=\xe9", b"credential", b"fill"],
    );
    c("-C", &[b"-C", b"\xff", b"status"]);
    c("-C d", &[b"-C", b"d", b"status", b"--short", b"."]);
    c(
        "-C missing dir",
        &[b"-C", b"\xe9", b"rev-parse", b"--show-toplevel"],
    );
    c("--git-dir", &[b"--git-dir=\xff", b"status"]);
    c(
        "--namespace",
        &[b"--namespace=\xff", b"rev-parse", b"--git-dir"],
    );
    c(
        "--namespace show-ref",
        &[b"--namespace=\xe9", b"for-each-ref"],
    );
    c(
        "--super-prefix",
        &[
            b"--super-prefix=\xe9/",
            b"rev-parse",
            b"--show-superproject-working-tree",
        ],
    );
    c("bad option", &[b"status", b"--\xff"]);
    c("bad short option", &[b"status", b"-\xff"]);
    c("bad option log", &[b"log", b"--\xe9=x"]);
    c("bad option commit", &[b"commit", b"--\xff"]);
    c("bad option value", &[b"commit", b"--cleanup=\xff"]);
    c("bad option value 2", &[b"status", b"-u\xff"]);
    c(
        "bad option value 3",
        &[b"status", b"--untracked-files=\xff"],
    );
    c("bad option value 4", &[b"log", b"--pretty=\xff"]);
    c("bad option value 5", &[b"diff", b"--diff-algorithm=\xff"]);
    c("bad option value 6", &[b"diff", b"--color=\xe9"]);
    c("bad option value 7", &[b"branch", b"--sort=\xff"]);
    c("bad option value 8", &[b"merge", b"-s", b"\xff"]);
    c("bad option value 9", &[b"merge", b"-X", b"\xff", b"side"]);
    c("bad option value 10", &[b"pull", b"--rebase=\xff"]);
    c("bad option value 11", &[b"log", b"-n", b"\xff"]);
    c("bad option value 13", &[b"log", b"--max-count=\xe9"]);
    c("bad option value 14", &[b"log", b"--skip=\xe9"]);
    c("bad option value 15", &[b"log", b"--date=\xe9"]);
    c("bad option value 18", &[b"fsck", b"--\xe9"]);
    c("bad option value 19", &[b"count-objects", b"-\xe9"]);
    c("bad option value 20", &[b"cat-file", b"--\xe9"]);
    // Merge, cherry-pick, rebase, revert.
    c(
        "merge -m",
        &[b"merge", b"--no-ff", b"-m", b"m\xe9\xff", b"side"],
    );
    c("merge bad", &[b"merge", b"\xff"]);
    c(
        "merge --into-name",
        &[b"merge", b"--no-ff", b"--into-name", b"\xe9", b"side"],
    );
    c("merge --log", &[b"merge", b"--no-ff", b"--log", b"side"]);
    c("cherry-pick", &[b"cherry-pick", b"\xff"]);
    c(
        "cherry-pick -x",
        &[b"cherry-pick", b"-x", b"--allow-empty", b"v1"],
    );
    c(
        "revert -m",
        &[b"revert", b"--no-edit", b"-m", b"\xff", b"HEAD"],
    );
    c("revert", &[b"revert", b"--no-commit", b"HEAD"]);
    c("rebase", &[b"rebase", b"\xff"]);
    c("rebase --exec", &[b"rebase", b"--exec", b"\xe9", b"HEAD"]);
    c("rebase -s", &[b"rebase", b"-s", b"\xff", b"HEAD"]);
    c("rebase --onto", &[b"rebase", b"--onto", b"\xe9", b"HEAD"]);
    c("bisect start", &[b"bisect", b"start", b"\xff"]);
    c(
        "bisect --term",
        &[b"bisect", b"start", b"--term-new=\xe9", b"--term-old=\xff"],
    );
    c("reflog", &[b"reflog", b"show", b"\xff"]);
    c(
        "reflog expire",
        &[b"reflog", b"expire", b"--expire=\xe9", b"--all"],
    );
    c("reflog exists", &[b"reflog", b"exists", b"refs/heads/\xff"]);
    c("reflog delete", &[b"reflog", b"delete", b"\xe9@{0}"]);
    c("reflog write", &[b"reflog", b"-1", b"--format=%gs"]);
    c(
        "worktree add",
        &[b"worktree", b"add", b"../w\xff", b"-b", b"w\xe9"],
    );
    c(
        "worktree add path",
        &[b"worktree", b"add", b"--detach", b"../w\xe9"],
    );
    c(
        "worktree add -b",
        &[b"worktree", b"add", b"-b", b"\xff", b"../x"],
    );
    c(
        "worktree lock",
        &[b"worktree", b"lock", b"--reason", b"\xe9", b"."],
    );
    c("worktree list", &[b"worktree", b"list", b"--porcelain"]);
    c("worktree move", &[b"worktree", b"move", b"\xff", b"\xe9"]);
    c(
        "sparse-checkout",
        &[b"sparse-checkout", b"set", b"--no-cone", b"caf\xe9"],
    );
    c(
        "sparse-checkout cone",
        &[b"sparse-checkout", b"set", b"d/\xff\xfe"],
    );
    c(
        "sparse-checkout init",
        &[b"sparse-checkout", b"set", b"\xff"],
    );
    c("sparse-checkout list", &[b"sparse-checkout", b"list"]);
    c(
        "submodule add",
        &[b"submodule", b"add", b"/p/\xff", b"s\xe9"],
    );
    c(
        "submodule add 2",
        &[b"submodule", b"add", b"--name", b"\xe9", b"/p/q", b"s"],
    );
    c("submodule status", &[b"submodule", b"status", b"\xff"]);
    c(
        "submodule foreach",
        &[b"submodule", b"foreach", b"echo \xe9"],
    );
    c("submodule init", &[b"submodule", b"init", b"\xe9"]);
    c("clone", &[b"clone", b"/nonexistent/\xff", b"d\xe9"]);
    c("clone -b", &[b"clone", b"-b", b"\xff", b".", b"../c"]);
    c("clone dir", &[b"clone", b".", b"../c\xe9\xff"]);
    c("clone -o", &[b"clone", b"-o", b"\xe9", b".", b"../c"]);
    c(
        "clone --reference",
        &[b"clone", b"--reference", b"\xff", b".", b"../c"],
    );
    c(
        "clone --separate-git-dir",
        &[b"clone", b"--separate-git-dir=../g\xe9", b".", b"../c"],
    );
    c(
        "clone --config",
        &[b"clone", b"-c", b"k.v=\xe9", b".", b"../c"],
    );
    c(
        "clone --branch missing",
        &[b"clone", b"--branch=\xe9", b".", b"../c"],
    );
    c(
        "clone --origin",
        &[b"clone", b"--origin=\xff", b".", b"../c"],
    );
    c(
        "clone --bare",
        &[b"clone", b"--bare", b".", b"../c\xff.git"],
    );
    c("init", &[b"init", b"../i\xff"]);
    c("init -b", &[b"init", b"-b", b"\xe9", b"../i"]);
    c(
        "init --initial-branch",
        &[b"init", b"--initial-branch=\xff", b"../i"],
    );
    c("init --template", &[b"init", b"--template=\xff", b"../i"]);
    c(
        "init --separate-git-dir",
        &[b"init", b"--separate-git-dir=../s\xe9", b"../i"],
    );
    c(
        "init --object-format",
        &[b"init", b"--object-format=\xff", b"../i"],
    );
    c(
        "init --ref-format",
        &[b"init", b"--ref-format=\xe9", b"../i"],
    );
    c("init --shared", &[b"init", b"--shared=\xe9", b"../i"]);
    c("init existing", &[b"init", b"d\xe9"]);
    c("clean path", &[b"clean", b"-n", b"--", b"un\xff"]);
    c("mailmap", &[b"check-mailmap", b"N\xe9 <n@x>"]);
    c("check-mailmap", &[b"check-mailmap", b"<\xff@x>"]);
    c(
        "format-patch",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--subject-prefix=\xe9",
        ],
    );
    c(
        "format-patch --to",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--to=N\xe9 <n@x>",
        ],
    );
    c(
        "format-patch --cc",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--cc=\xff",
        ],
    );
    c(
        "format-patch --from",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--from=\xe9 <a@b>",
        ],
    );
    c(
        "format-patch --signature",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--signature=\xe9\xff",
        ],
    );
    c(
        "format-patch --add-header",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--add-header=X: \xe9",
        ],
    );
    c(
        "format-patch --attach",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--attach=\xff",
        ],
    );
    c(
        "format-patch --in-reply-to",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--in-reply-to=\xff",
        ],
    );
    c(
        "format-patch --base",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--base=\xe9",
        ],
    );
    c(
        "format-patch -o",
        &[b"format-patch", b"-1", b"--no-signature", b"-o", b"o\xe9"],
    );
    c(
        "format-patch --rfc",
        &[
            b"format-patch",
            b"-1",
            b"--stdout",
            b"--no-signature",
            b"--rfc",
            b"--subject-prefix=\xe9",
        ],
    );
    c("apply", &[b"apply", b"\xff"]);
    c(
        "apply --directory",
        &[b"apply", b"--directory=\xe9", b"--check", b"-"],
    );
    c("apply -p", &[b"apply", b"-p\xff", b"-"]);
    c(
        "apply --exclude",
        &[b"apply", b"--exclude=\xe9", b"--stat", b"-"],
    );
    c("mailinfo", &[b"mailinfo", b"\xff", b"\xe9"]);
    c(
        "mailinfo -u",
        &[b"mailinfo", b"--encoding=\xff", b"/dev/null", b"/dev/null"],
    );
    c(
        "interpret-trailers",
        &[b"interpret-trailers", b"--trailer", b"A\xe9: \xff"],
    );
    c(
        "interpret-trailers where",
        &[b"interpret-trailers", b"--where=\xe9"],
    );
    c(
        "interpret-trailers --parse",
        &[b"interpret-trailers", b"--parse", b"--trailer=\xff"],
    );
    c("column", &[b"column", b"--indent=\xe9", b"--mode=plain"]);
    c("stripspace", &[b"stripspace", b"-s"]);
    c("stripspace -c", &[b"stripspace", b"--comment-lines"]);
    c("var", &[b"var", b"\xff"]);
    c("var -l", &[b"var", b"-l"]);
    c("var GIT_EDITOR", &[b"var", b"GIT_EDITOR"]);
    c(
        "var GIT_PAGER",
        &[b"-c", b"core.pager=\xe9", b"var", b"GIT_PAGER"],
    );
    c(
        "var GIT_SEQUENCE_EDITOR",
        &[
            b"-c",
            b"sequence.editor=\xff",
            b"var",
            b"GIT_SEQUENCE_EDITOR",
        ],
    );
    c("var GIT_SHELL_PATH", &[b"var", b"GIT_SHELL_PATH"]);
    c(
        "var GIT_DEFAULT_BRANCH",
        &[
            b"-c",
            b"init.defaultBranch=\xe9",
            b"var",
            b"GIT_DEFAULT_BRANCH",
        ],
    );
    c("var GIT_AUTHOR_IDENT", &[b"var", b"GIT_AUTHOR_IDENT"]);
    c("var GIT_COMMITTER_IDENT", &[b"var", b"GIT_COMMITTER_IDENT"]);
    c("var GIT_ATTR_SYSTEM", &[b"var", b"GIT_ATTR_SYSTEM"]);
    c("var GIT_CONFIG_GLOBAL", &[b"var", b"GIT_CONFIG_GLOBAL"]);
    c("var -l -c", &[b"-c", b"user.name=\xe9", b"var", b"-l"]);
    c("fast-export", &[b"fast-export", b"--refspec=\xe9", b"HEAD"]);
    c(
        "fast-export anon",
        &[b"fast-export", b"--anonymize-map=\xe9", b"HEAD"],
    );
    c(
        "fast-export --export-marks",
        &[b"fast-export", b"--export-marks=\xff", b"HEAD"],
    );
    c(
        "fast-export --mark-tags",
        &[b"fast-export", b"--mark-tags", b"--all"],
    );
    c(
        "fast-export --reencode",
        &[b"fast-export", b"--reencode=\xe9", b"HEAD"],
    );
    c("fast-export", &[b"fast-export", b"--all"]);
    // The bundle's pack holds newly compressed objects, whose bytes follow
    // the zlib git was built with (rgit matches zlib-ng).
    if reference_uses_zlib_ng() {
        c("bundle create", &[b"bundle", b"create", b"b\xe9", b"HEAD"]);
    }
    c("bundle", &[b"bundle", b"verify", b"\xff"]);
    c("bundle create ref", &[b"bundle", b"create", b"-", b"\xff"]);
    c("pack-refs", &[b"pack-refs", b"--all", b"--include=\xff"]);
    c("pack-objects", &[b"pack-objects", b"--revs", b"\xe9"]);
    c("prune", &[b"prune", b"--expire", b"\xff"]);
    c("fsck", &[b"fsck", b"\xff"]);
    c("fsck", &[b"fsck", b"--connectivity-only", b"\xe9"]);
    c("unpack-file", &[b"unpack-file", b"\xff"]);
    c("rerere", &[b"rerere", b"forget", b"\xff"]);
    c("maintenance", &[b"maintenance", b"run", b"--task=\xff"]);
    c(
        "maintenance 2",
        &[b"maintenance", b"register", b"--config-file", b"\xe9"],
    );
    c("hook run", &[b"hook", b"run", b"\xff"]);
    c(
        "hook run --",
        &[b"hook", b"run", b"pre-commit", b"--", b"\xe9"],
    );
    c("diff-tree --stdin", &[b"diff-tree", b"--stdin"]);
    c("merge-base", &[b"merge-base", b"HEAD", b"\xff"]);
    c(
        "merge-base --is-ancestor",
        &[b"merge-base", b"--is-ancestor", b"\xe9", b"HEAD"],
    );
    c(
        "merge-file",
        &[
            b"merge-file",
            b"-L",
            b"\xe9",
            b"-L",
            b"\xff",
            b"-L",
            b"x",
            b"a",
            b"a",
            b"a",
        ],
    );
    c(
        "merge-file -p",
        &[
            b"merge-file",
            b"-p",
            b"--marker-size=\xff",
            b"a",
            b"a",
            b"a",
        ],
    );
    c(
        "merge-tree",
        &[b"merge-tree", b"--write-tree", b"-X\xff", b"HEAD", b"side"],
    );
    c(
        "merge-tree msg",
        &[
            b"merge-tree",
            b"--write-tree",
            b"-m",
            b"\xe9\xff",
            b"HEAD",
            b"side",
        ],
    );
    c(
        "merge-tree --merge-base",
        &[
            b"merge-tree",
            b"--write-tree",
            b"--merge-base=\xff",
            b"HEAD",
            b"side",
        ],
    );
    c("patch-id", &[b"patch-id", b"--verbatim"]);
    c("cherry", &[b"cherry", b"\xff"]);
    c("count-objects", &[b"count-objects", b"-v"]);
    c("ls-remote", &[b"ls-remote", b".", b"refs/heads/\xff"]);
    c(
        "ls-remote --exit",
        &[b"ls-remote", b"--exit-code", b".", b"\xe9"],
    );
    c(
        "ls-remote --upload-pack",
        &[b"ls-remote", b"--upload-pack=\xe9", b"."],
    );
    c("fetch refspec", &[b"fetch", b".", b"\xff:\xe9"]);
    c(
        "fetch refspec 2",
        &[b"fetch", b".", b"refs/heads/side:refs/heads/\xe9"],
    );
    c("fetch --depth", &[b"fetch", b"--depth=\xff", b"."]);
    c(
        "fetch --negotiation-tip",
        &[b"fetch", b"--negotiation-tip=\xe9", b"."],
    );
    c(
        "fetch --upload-pack",
        &[b"fetch", b"--upload-pack=\xe9", b"."],
    );
    c("fetch --filter", &[b"fetch", b"--filter=\xff", b"."]);
    c("fetch -o", &[b"fetch", b"-o", b"\xe9", b"."]);
    c("push refspec", &[b"push", b".", b"\xff:\xe9"]);
    c("push refspec ok", &[b"push", b".", b"HEAD:refs/heads/\xff"]);
    c("push --signed", &[b"push", b"--signed=\xff", b"."]);
    c("pull", &[b"pull", b"\xff"]);
    c("pull refspec", &[b"pull", b".", b"\xe9"]);
    c("pull -s", &[b"pull", b"-s", b"\xe9", b"."]);
    c(
        "pull --upload-pack",
        &[b"pull", b"--upload-pack=\xff", b"."],
    );
    c("send-pack", &[b"send-pack", b"\xff", b"\xe9"]);
    c("fetch-pack", &[b"fetch-pack", b"\xff", b"\xe9"]);
    c("upload-pack", &[b"upload-pack", b"\xff"]);
    c("receive-pack", &[b"receive-pack", b"\xe9"]);
    c("upload-archive", &[b"upload-archive", b"\xe9"]);
    c("http-fetch", &[b"http-fetch", b"\xe9"]);
    c("daemon", &[b"daemon", b"--base-path=\xe9", b"--inetd"]);
    c("credential", &[b"credential", b"\xff"]);
    c("credential fill", &[b"credential", b"approve"]);
    c("stash push -m", &[b"stash", b"push", b"-m", b"m\xe9\xff"]);
    c(
        "stash push -m cont",
        &[b"stash", b"push", b"-m", b"\x80\x80"],
    );
    c(
        "stash push -m path",
        &[b"stash", b"push", b"-m", b"\xe9", b"--", b"caf\xe9"],
    );
    c(
        "stash push -m eucjp",
        &[b"stash", b"push", b"-m", b"\xa4\xa2"],
    );
    c(
        "stash push -u",
        &[b"stash", b"push", b"-u", b"-m", b"\xff\xfe"],
    );
    c(
        "stash push pathspec",
        &[b"stash", b"push", b"--", b"d/\xff\xfe"],
    );
    c("stash push pathspec 2", &[b"stash", b"push", b"caf\xe9"]);
    c(
        "stash push pathspec bad",
        &[b"stash", b"push", b"--", b"\xff"],
    );
    c(
        "stash push pathspec bad2",
        &[b"stash", b"push", b"--", b"\xe9"],
    );
    c("stash push glob", &[b"stash", b"push", b"--", b"caf?"]);
    c(
        "stash push magic",
        &[b"stash", b"push", b"--", b":(literal)caf\xe9"],
    );
    c(
        "stash push --pathspec-from-file",
        &[b"stash", b"push", b"--pathspec-from-file=\xff"],
    );
    c("stash push -S", &[b"stash", b"push", b"-S", b"-m", b"\xe9"]);
    c("stash push -p", &[b"stash", b"push", b"-p", b"-m", b"\xe9"]);
    c("stash save", &[b"stash", b"save", b"s\xe9", b"\xff"]);
    c("stash save --", &[b"stash", b"save", b"--", b"zz"]);
    c("stash save -- ff", &[b"stash", b"save", b"--", b"\xe9"]);
    c("stash -m", &[b"stash", b"-m", b"\xe9\xff"]);
    c("stash create", &[b"stash", b"create", b"c\xe9\xff"]);
    c("stash create plain", &[b"stash", b"create"]);
    c(
        "stash store",
        &[b"stash", b"store", b"-m", b"\xe9\xff", b"HEAD"],
    );
    c("stash list", &[b"stash", b"list"]);
    c("stash show", &[b"stash", b"show", b"\xff"]);
    c("stash show 2", &[b"stash", b"show", b"stash@{\xe9}"]);
    c("stash drop", &[b"stash", b"drop", b"\xff"]);
    c("stash pop", &[b"stash", b"pop", b"\xe9"]);
    c("stash apply", &[b"stash", b"apply", b"\xff"]);
    c("stash branch", &[b"stash", b"branch", b"b\xe9"]);
    c("stash branch 2", &[b"stash", b"branch", b"\xff", b"\xe9"]);
    c(
        "stash export",
        &[b"stash", b"export", b"--to-ref", b"refs/\xff"],
    );
    c("stash export print", &[b"stash", b"export", b"--print"]);
    c("stash import", &[b"stash", b"import", b"\xe9"]);
    c("stash clear", &[b"stash", b"clear"]);
    c("stash bad sub", &[b"stash", b"\xff"]);
    c("stash bad sub2", &[b"stash", b"push", b"--\xff"]);
    // Environment is covered in `env_cases`.
    v
}

fn run_stash_and_store(v: &mut Vec<Case>) {
    // Stash entries have to exist for list/show/pop/drop with these names.
    let mut c = |label: &'static str, parts: &[&[u8]]| v.push(case(label, a(parts)));
    c("stash -m then list", &[b"stash", b"push", b"-m", b"\xe9"]);
}

fn env_cases() -> Vec<Case> {
    let n = |name: &'static str, v: &[u8]| (name, os(v));
    let mut v: Vec<Case> = Vec::new();
    for (label, args) in [
        ("commit", a(&[b"commit", b"-am", b"x"])),
        ("var author", a(&[b"var", b"GIT_AUTHOR_IDENT"])),
        ("var committer", a(&[b"var", b"GIT_COMMITTER_IDENT"])),
        (
            "commit-tree",
            a(&[b"commit-tree", b"-m", b"x", b"HEAD^{tree}"]),
        ),
        ("tag -a", a(&[b"tag", b"-a", b"-m", b"x", b"v9"])),
        ("notes", a(&[b"notes", b"add", b"-m", b"x"])),
        ("merge", a(&[b"merge", b"--no-ff", b"-m", b"x", b"side"])),
        ("commit --amend", a(&[b"commit", b"--amend", b"-m", b"x"])),
        ("stash", a(&[b"stash", b"push", b"-m", b"x"])),
        ("reset", a(&[b"reset", b"--hard", b"HEAD"])),
        (
            "cherry-pick",
            a(&[b"cherry-pick", b"--allow-empty", b"HEAD"]),
        ),
        (
            "reflog",
            a(&[b"update-ref", b"-m", b"x", b"refs/heads/n", b"HEAD"]),
        ),
        (
            "format-patch",
            a(&[b"format-patch", b"-1", b"--stdout", b"--no-signature"]),
        ),
        ("log", a(&[b"log", b"--format=%an %ae %cn %ce"])),
    ] {
        for (k, val) in [
            ("GIT_AUTHOR_NAME", &b"N\xe9\xff"[..]),
            ("GIT_AUTHOR_NAME", b"\x80"),
            ("GIT_AUTHOR_EMAIL", b"\xe9@x.org"),
            ("GIT_COMMITTER_NAME", b"C\xff"),
            ("GIT_COMMITTER_EMAIL", b"\xff@x"),
            ("EMAIL", b"\xe9@x"),
            ("GIT_EDITOR", b"\xe9"),
            ("GIT_PAGER", b"\xff"),
            ("GIT_NAMESPACE", b"\xff"),
            ("GIT_DIR", b"\xe9"),
            ("GIT_OBJECT_DIRECTORY", b"\xff"),
            ("GIT_CONFIG_GLOBAL", b"\xe9"),
            ("GIT_CEILING_DIRECTORIES", b"\xff"),
            ("GIT_PREFIX", b"\xe9"),
            ("GIT_REFLOG_ACTION", b"\xe9\xff"),
            ("GIT_COMMITTER_NAME", b"\xe9 \xff"),
            ("GIT_CONFIG_COUNT", b"\xff"),
            ("GIT_EXEC_PATH", b"\xff"),
            ("GIT_TEMPLATE_DIR", b"\xe9"),
            ("GIT_DEFAULT_HASH", b"\xff"),
            ("GIT_SSH_COMMAND", b"\xff"),
            ("GIT_ASKPASS", b"\xff"),
            ("GIT_SEQUENCE_EDITOR", b"\xe9"),
            ("GIT_MERGE_AUTOEDIT", b"\xff"),
            ("GIT_NOTES_REF", b"\xe9"),
            ("GIT_NOTES_DISPLAY_REF", b"\xff"),
            ("GIT_SHALLOW_FILE", b"\xff"),
            ("GIT_TEST_DATE_NOW", b"\xff"),
            ("LC_ALL", b"\xff"),
            ("HOME", b"/\xff"),
            ("XDG_CONFIG_HOME", b"/\xe9"),
            ("TZ", b"\xe9"),
        ] {
            let _ = n;
            let val = if std::env::var_os("NONUTF8_TWIN").is_some() {
                b"zz"
            } else {
                val
            };
            v.push((label, args.clone(), vec![(k, os(val))]));
        }
    }
    v
}

fn config_env_cases() -> Vec<Case> {
    let mut v = Vec::new();
    for (label, key, val) in [
        ("user.name", "user.name", &b"N\xe9\xff"[..]),
        ("user.email", "user.email", b"\xe9@x"),
        ("core.editor", "core.editor", b"\xff"),
        ("commit.cleanup", "commit.cleanup", b"\xff"),
        ("i18n.commitEncoding", "i18n.commitEncoding", b"\xe9"),
        ("i18n.logOutputEncoding", "i18n.logOutputEncoding", b"\xff"),
        ("core.excludesFile", "core.excludesFile", b"\xff"),
        ("core.attributesFile", "core.attributesFile", b"/\xe9"),
        ("core.hooksPath", "core.hooksPath", b"\xff"),
        ("core.worktree", "core.worktree", b"\xe9"),
        ("core.commentChar", "core.commentChar", b"\xff"),
        ("core.commentString", "core.commentString", b"\xe9"),
        ("core.sshCommand", "core.sshCommand", b"\xff"),
        ("core.askPass", "core.askPass", b"\xe9"),
        (
            "core.alternateRefsCommand",
            "core.alternateRefsCommand",
            b"\xe9",
        ),
        ("core.whitespace", "core.whitespace", b"\xff"),
        ("core.eol", "core.eol", b"\xe9"),
        ("core.compression", "core.compression", b"\xff"),
        ("core.untrackedCache", "core.untrackedCache", b"\xe9"),
        ("core.pager", "core.pager", b"\xff"),
        ("diff.external", "diff.external", b"\xff"),
        ("diff.wordRegex", "diff.wordRegex", b"\xff"),
        ("color.branch", "color.branch", b"\xe9"),
        ("format.from", "format.from", b"\xe9"),
        ("format.to", "format.to", b"\xff"),
        ("format.headers", "format.headers", b"X-\xe9: \xff"),
        ("format.signature", "format.signature", b"\xe9\xff"),
        ("format.numbered", "format.numbered", b"\xe9"),
        ("format.suffix", "format.suffix", b"\xff"),
        ("format.coverLetter", "format.coverLetter", b"\xe9"),
        ("format.thread", "format.thread", b"\xff"),
        ("log.date", "log.date", b"\xff"),
        ("log.decorate", "log.decorate", b"\xe9"),
        ("commit.template", "commit.template", b"\xe9"),
        ("merge.ff", "merge.ff", b"\xe9"),
        ("merge.log", "merge.log", b"\xff"),
        ("merge.conflictStyle", "merge.conflictStyle", b"\xe9"),
        ("merge.tool", "merge.tool", b"\xff"),
        ("merge.renames", "merge.renames", b"\xe9"),
        ("merge.directoryRenames", "merge.directoryRenames", b"\xff"),
        ("pull.rebase", "pull.rebase", b"\xe9"),
        ("pull.ff", "pull.ff", b"\xff"),
        ("push.followTags", "push.followTags", b"\xff"),
        ("init.defaultBranch", "init.defaultBranch", b"\xe9"),
        ("branch.sort", "branch.sort", b"\xff"),
        ("tag.sort", "tag.sort", b"\xff"),
        ("tag.gpgSign", "tag.gpgSign", b"\xe9"),
        ("tag.forceSignAnnotated", "tag.forceSignAnnotated", b"\xff"),
        ("rebase.autoSquash", "rebase.autoSquash", b"\xe9"),
        ("rebase.backend", "rebase.backend", b"\xff"),
        (
            "rebase.instructionFormat",
            "rebase.instructionFormat",
            b"\xe9",
        ),
        (
            "receive.denyCurrentBranch",
            "receive.denyCurrentBranch",
            b"\xff",
        ),
        ("transfer.fsckObjects", "transfer.fsckObjects", b"\xe9"),
        ("fetch.prune", "fetch.prune", b"\xff"),
        ("fetch.parallel", "fetch.parallel", b"\xe9"),
        ("pack.threads", "pack.threads", b"\xff"),
        ("pack.window", "pack.window", b"\xe9"),
        ("user.signingKey", "user.signingKey", b"\xff"),
        ("gpg.program", "gpg.program", b"\xff"),
        ("gpg.format", "gpg.format", b"\xe9"),
        ("sendemail.smtpServer", "sendemail.smtpServer", b"\xff"),
        ("notes.rewriteRef", "notes.rewriteRef", b"\xe9"),
        ("notes.displayRef", "notes.displayRef", b"\xff"),
        ("help.format", "help.format", b"\xe9"),
        ("alias.x", "alias.x", b"\xff"),
        ("pretty.x", "pretty.x", b"\xe9"),
        ("url.x.insteadOf", "url.\u{e9}.insteadof", b"\xff"),
        ("remote.origin.url", "remote.origin.url", b"\xff"),
        ("remote.origin.fetch", "remote.origin.fetch", b"\xe9"),
        ("remote.origin.pushurl", "remote.origin.pushurl", b"\xff"),
        ("branch.master.remote", "branch.master.remote", b"\xe9"),
        ("branch.master.merge", "branch.master.merge", b"\xff"),
        (
            "branch.master.description",
            "branch.master.description",
            b"\xe9\xff",
        ),
        ("submodule.s.url", "submodule.s.url", b"\xff"),
        ("worktree.guessRemote", "worktree.guessRemote", b"\xe9"),
        ("include.path", "include.path", b"\xe9"),
        ("credential.helper", "credential.helper", b"\xff"),
        ("trailer.where", "trailer.where", b"\xe9"),
        ("trailer.sign.key", "trailer.sign.key", b"\xff"),
        ("interactive.diffFilter", "interactive.diffFilter", b"\xe9"),
        ("rerere.enabled", "rerere.enabled", b"\xff"),
        ("mailmap.file", "mailmap.file", b"\xe9"),
        ("blame.coloring", "blame.coloring", b"\xff"),
        ("blame.date", "blame.date", b"\xe9"),
        ("blame.ignoreRevsFile", "blame.ignoreRevsFile", b"\xff"),
        ("fsck.skipList", "fsck.skipList", b"\xe9"),
        ("fsck.badTimezone", "fsck.badTimezone", b"\xff"),
        ("protocol.version", "protocol.version", b"\xe9"),
        (
            "uploadpack.packObjectsHook",
            "uploadpack.packObjectsHook",
            b"\xff",
        ),
        ("safe.directory", "safe.directory", b"\xe9"),
        ("maintenance.strategy", "maintenance.strategy", b"\xff"),
        ("advice.x", "advice.\u{e9}", b"\xe9"),
        ("revert.reference", "revert.reference", b"\xff"),
        ("web.browser", "web.browser", b"\xe9"),
        ("man.viewer", "man.viewer", b"\xff"),
        ("instaweb.httpd", "instaweb.httpd", b"\xe9"),
        ("filter.x.clean", "filter.x.clean", b"\xff"),
        ("diff.x.textconv", "diff.x.textconv", b"\xe9"),
        ("difftool.prompt", "difftool.prompt", b"\xff"),
        ("mergetool.keepBackup", "mergetool.keepBackup", b"\xe9"),
    ] {
        for args in [
            a(&[b"status", b"--short"]),
            a(&[b"commit", b"-am", b"x"]),
            a(&[b"log", b"--format=%s", b"-1"]),
            a(&[b"diff", b"--stat"]),
            a(&[b"stash", b"push", b"-m", b"x"]),
        ] {
            let val = if std::env::var_os("NONUTF8_TWIN").is_some() {
                b"zz"
            } else {
                val
            };
            v.push((
                label,
                args,
                vec![
                    ("GIT_CONFIG_COUNT", os(b"1")),
                    ("GIT_CONFIG_KEY_0", os(key.as_bytes())),
                    ("GIT_CONFIG_VALUE_0", os(val)),
                ],
            ));
        }
    }
    v
}

fn run(all: Vec<Case>, name: &str) {
    let mut failed = Vec::new();
    let mut no_pcre = None;
    for (label, args, env) in all {
        let mut fx = base();
        if fx.is_skipped() {
            return;
        }
        // `-P` dies in a git built without PCRE: nothing to compare.
        if args.iter().any(|x| x == "-P")
            && *no_pcre.get_or_insert_with(|| reference_lacks_pcre(&fx))
        {
            continue;
        }
        let mut cmp = fx.compare(args.clone());
        for (k, val) in &env {
            cmp = cmp.env(k, val);
        }
        if let Err(m) = cmp.try_run() {
            // APFS refuses file and ref names that are not UTF-8: git then
            // fails with the platform's text (EILSEQ), or, in Homebrew's
            // build, dies of a signal. Nothing there is portable to compare.
            if cfg!(target_os = "macos") {
                let report = m.report();
                if report.contains("Illegal byte sequence")
                    || report.contains("terminated by a signal")
                {
                    continue;
                }
            }
            let shown: Vec<String> = args
                .iter()
                .map(|x| format!("{:?}", x.as_bytes().escape_ascii().to_string()))
                .collect();
            failed.push(format!(
                "--- {label}: {} env={:?}\n{}",
                shown.join(" "),
                env,
                m.report()
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{name}: {} cases differ\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// Whether the reference git was built without PCRE (`-P` then dies with
/// "cannot use Perl-compatible regexes when not compiled with USE_LIBPCRE").
fn reference_lacks_pcre(fx: &Fixture) -> bool {
    // A pattern with regex syntax: a plain string is searched without
    // compiling it, so it would not reveal a missing PCRE.
    let out = fx.git_output(["grep", "-P", "-q", "-e", r"(x)\1"]);
    String::from_utf8_lossy(&out.stderr).contains("USE_LIBPCRE")
}

/// Whether file names that are not UTF-8 can be created (APFS refuses
/// them; git's own tests skip such cases there).
fn non_utf8_names_work() -> bool {
    cfg!(not(target_os = "macos"))
}

/// Whether the reference git was built with zlib-ng.
fn reference_uses_zlib_ng() -> bool {
    rgit_difftest::env::reference_git().is_some_and(|git| {
        std::process::Command::new(git)
            .args(["version", "--build-options"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("zlib-ng"))
    })
}

#[test]
fn arguments() {
    let mut v = cases();
    run_stash_and_store(&mut v);
    run(v, "arguments");
}

#[test]
fn environment() {
    run(env_cases(), "environment");
}

#[test]
fn config_environment() {
    run(config_env_cases(), "config environment");
}

/// `for-each-repo` with repository paths from configuration that are not
/// UTF-8.
#[test]
fn for_each_repo_paths() {
    if !non_utf8_names_work() {
        return;
    }
    for (label, dir) in [("latin1", &b"r\xe9"[..]), ("ff", &b"\xff\xfe"[..])] {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q"])
            .git(["init", "-q"])
            .write("a", "a\n");
        if fx.is_skipped() {
            return;
        }
        let dir = os(dir);
        fx = fx.git([OsString::from("init"), OsString::from("-q"), dir.clone()]);
        let value = {
            let mut v = OsString::from("repo.list=");
            v.push(&dir);
            v
        };
        for sub in [
            &["rev-parse", "--is-inside-work-tree"][..],
            &["config", "core.bare"],
        ] {
            let mut args: Vec<OsString> = vec![
                "-c".into(),
                value.clone(),
                "for-each-repo".into(),
                "--config=repo.list".into(),
            ];
            args.extend(sub.iter().map(OsString::from));
            if let Err(m) = fx.compare(args).try_run() {
                panic!("{label} {sub:?}\n{}", m.report());
            }
        }
    }
}

/// Cloning a branch whose name is not UTF-8 (default refspec with raw bytes).
#[test]
fn clone_branch_bytes() {
    if !non_utf8_names_work() {
        return;
    }
    for extra in [&["--single-branch"][..], &[], &["--mirror"]] {
        let mut fx = base()
            .git([OsString::from("branch"), os(b"b\xe9")])
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "x"]);
        if fx.is_skipped() {
            return;
        }
        let mut args: Vec<OsString> = vec!["clone".into(), "-q".into()];
        args.extend(extra.iter().map(OsString::from));
        let mut b = OsString::from("--branch=");
        b.push(os(b"b\xe9"));
        if !extra.contains(&"--mirror") {
            args.push(b);
        }
        args.push(".".into());
        args.push("../clone".into());
        if let Err(m) = fx.compare(args).try_run() {
            panic!("{extra:?}\n{}", m.report());
        }
        // What the clone holds: refs and configuration.
        for sub in [
            &["for-each-ref"][..],
            &["config", "--local", "-l"],
            &["config", "--local", "--get-regexp", "^remote"],
        ] {
            let mut args: Vec<OsString> = vec!["-C".into(), "../clone".into()];
            args.extend(sub.iter().map(OsString::from));
            if let Err(m) = fx.compare(args).try_run() {
                panic!("{extra:?} {sub:?}\n{}", m.report());
            }
        }
    }
}
