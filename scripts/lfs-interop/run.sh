#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# Interoperability check with the real git-lfs binary (rgit #112): rgit is
# installed as `git`; a repository with LFS objects is pushed to a local
# LFS test server, cloned, modified and pushed again, and the file contents,
# the pointer files in the object database and the server store are checked.
#
# Usage: scripts/lfs-interop/run.sh RGIT_BINARY GIT_LFS_BINARY
set -euo pipefail

rgit=$(readlink -f "$1")
lfs=$(readlink -f "$2")
here=$(cd "$(dirname "$0")" && pwd)

work=$(mktemp -d)
srv_pid=
cleanup() {
    [ -n "$srv_pid" ] && kill "$srv_pid" 2>/dev/null || :
    rm -rf "$work"
}
trap cleanup EXIT

# rgit is `git` for everything below, including the git-lfs binary.
mkdir "$work/bin"
ln -s "$rgit" "$work/bin/git"
ln -s "$lfs" "$work/bin/git-lfs"
export PATH="$work/bin:$PATH"
export HOME="$work/home"
mkdir "$HOME"
export GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=T GIT_AUTHOR_EMAIL=t@example.com
export GIT_COMMITTER_NAME=T GIT_COMMITTER_EMAIL=t@example.com
export GIT_TERMINAL_PROMPT=0
export GIT_LFS_SKIP_SMUDGE=

test "$(command -v git)" = "$work/bin/git"
git version
git lfs version

python3 -I "$here/lfs_server.py" "$work/store" "$work/port" 2>"$work/server.log" &
srv_pid=$!
for _ in $(seq 100); do [ -s "$work/port" ] && break; sleep 0.1; done
url="http://127.0.0.1:$(cat "$work/port")"

fail() { echo "FAIL: $*" >&2; exit 1; }
check() { [ "$1" = "$2" ] || fail "$3: expected '$2', got '$1'"; }

git init -q --bare -b main "$work/origin.git"
# Filters and server for every repository, so that `git clone` can smudge.
git lfs install --skip-repo
git config --global lfs.url "$url"

# 1. First repository: track, add, commit, push.
git init -q -b main "$work/one"
cd "$work/one"
git lfs track '*.bin' >/dev/null
head -c 100000 /dev/urandom >big.bin
echo text >plain.txt
cp big.bin "$work/big.orig"
git add .gitattributes big.bin plain.txt
git commit -q -m one
pointer=$(git cat-file blob HEAD:big.bin)
case $pointer in
"version https://git-lfs.github.com/spec/v1"*"size 100000") ;;
*) fail "committed blob of big.bin is not a pointer: $pointer" ;;
esac
check "$(git ls-files --stage big.bin | cut -d' ' -f1)" 100644 "mode of big.bin"
git remote add origin "$work/origin.git"
git push -q origin main
oid=$(sha256sum "$work/big.orig" | cut -d' ' -f1)
cmp "$work/store/$oid" "$work/big.orig" || fail "first object missing on the server"
git lfs ls-files | grep -q big.bin || fail "git lfs ls-files does not list big.bin"
git status --porcelain | grep . && fail "status of the first repository is not clean" || :

# 2. Clone: the content comes back through the smudge filter.
git clone -q "$work/origin.git" "$work/two"
cd "$work/two"
cmp big.bin "$work/big.orig" || fail "cloned big.bin differs"
check "$(git cat-file blob HEAD:big.bin)" "$pointer" "pointer in the clone"
git status --porcelain | grep . && fail "status of the clone is not clean" || :

# 3. Modify, add, commit, push from the clone.
head -c 50000 /dev/urandom >big.bin
cp big.bin "$work/big2.orig"
git status --porcelain | grep -q '^ M big.bin' || fail "modified big.bin is not seen"
git add big.bin
git commit -q -m two
git push -q origin main
oid2=$(sha256sum "$work/big2.orig" | cut -d' ' -f1)
cmp "$work/store/$oid2" "$work/big2.orig" || fail "second object missing on the server"
check "$(git cat-file blob HEAD:big.bin | sed -n 's/^oid sha256://p')" "$oid2" "oid in the new pointer"

# 4. Back in the first repository: pull and check out the new content.
cd "$work/one"
git pull -q origin main
cmp big.bin "$work/big2.orig" || fail "pulled big.bin differs"

# 5. Check out the old revision again; the content is not in the clone's
# cache, so it is downloaded.
git checkout -q HEAD~1
cmp big.bin "$work/big.orig" || fail "old big.bin differs"
git checkout -q main
git lfs fsck >/dev/null || fail "git lfs fsck"

echo "lfs interop: ok"
