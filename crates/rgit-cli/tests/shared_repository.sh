#!/bin/bash
# SPDX-License-Identifier: MIT
# Runs the commands that write into a repository with the umask UMASK and
# core.sharedRepository set to SETTING, and lists the modes of everything
# they created after each step into OUTDIR/snap.<step>.
# usage: shared_repository.sh GITBIN OUTDIR UMASK SETTING
G="$1"; OUT="$2"; UM="$3"; SET="$4"
export HOME=/nonexistent GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_DATE="2020-01-01T00:00:00Z" GIT_COMMITTER_DATE="2020-01-01T00:00:00Z"
export GIT_AUTHOR_NAME=A GIT_AUTHOR_EMAIL=a@x GIT_COMMITTER_NAME=A GIT_COMMITTER_EMAIL=a@x
export GIT_EDITOR=true
umask "$UM"
rm -rf "$OUT"; mkdir -p "$OUT"; cd "$OUT"; (umask 022; $G init -q --bare pushed >/dev/null)
# source repo for fetch, made without setting
mkdir src && (cd src && umask 022 && $G init -q -b main . && echo s>s && $G add s && $G commit -qm s)
mkdir r && cd r
snap() { # label
  ( find .git -printf '%y %m %p\n' ; find . -path ./.git -prune -o -printf '%y %m %p\n' ; find ../wt ../b.bundle ../pushed ../cl -printf '%y %m %p\n' 2>/dev/null ) | grep -v '^[fd] [0-9]* ./\.git$' | grep -v '/hooks\|/info\|/description\|/maintenance.lock\|/gc.pid\|/gc.log' \
   | sed -E 's/pack-[0-9a-f]{40,64}/pack-X/; s/multi-pack-index-[0-9a-f]{40,64}/multi-pack-index-X/' | LC_ALL=C sort -k3 > "$OUT/snap.$1" 2>/dev/null
}
step() { # label cmd...
  local l="$1"; shift
  ( "$@" ) >"$OUT/log.$l" 2>&1 ; echo "rc=$?" >> "$OUT/log.$l"
  snap "$l"
}
step init $G init -q -b main .
$G config core.sharedRepository "$SET"
echo a>a; mkdir d; echo b>d/b
step add $G add .
step commit $G commit -qm one
step branch $G branch feat/x
step notes $G notes add -m n
step reset $G reset -q
step resethard $G reset -q --hard
step readtree $G read-tree HEAD
step checkoutf $G checkout -q -f
echo m>>a
step stash $G stash -q
step stashpop $G stash pop -q
$G add a
step restorestaged $G restore --staged a
step checkoutindex $G checkout-index -u -a -f
step wtadd $G worktree add -q ../wt -b wtb
step repack $G repack -q -a -d
step midx $G multi-pack-index write
step bundle $G bundle create ../b.bundle --all
step gc $G gc -q
step packrefs $G pack-refs --all
step reflog $G reflog expire --expire=now --all
step fetch $G fetch -q ../src main:fetched
step fetch2 $G fetch -q ../src
(cd ../src && umask 022 && echo t>t && $G add t && $G commit -qm t2)
step fetchpack $G -c fetch.unpackLimit=1 fetch -q ../src main:fetched2
step tag $G tag -a -m t v1
step updref $G update-ref refs/heads/up/x HEAD
step symref $G symbolic-ref refs/heads/sym refs/heads/main
step cg $G commit-graph write --reachable
step usi $G update-server-info
step cfg $G config user.name x
step remote $G remote add o ../src
step bitmap $G repack -a -d -b -q
step midxbitmap $G multi-pack-index write --bitmap
$G checkout -q -b c1; echo c1>a; $G commit -qam c1; $G checkout -q main; echo c2>a; $G commit -qam c2
step mergeconf $G merge c1
step mergeabort $G merge --abort
step cherry $G cherry-pick c1
step cherryabort $G cherry-pick --abort
step revert $G revert --no-edit c1
step revertabort $G revert --abort
step rebase $G rebase main c1
step rebaseabort $G rebase --abort
step autostash $G merge --autostash c1
$G merge --abort >/dev/null 2>&1; $G reset -q --hard
(cd ../pushed && $G config core.sharedRepository "$SET")
step pushdir $G push -q ../pushed main
step bisect $G bisect start HEAD c1~1
step bisectreset $G bisect reset
step clonenew $G clone -q ../src ../cl
$G checkout -q -b cs1 main; echo s1>a; $G commit -qam s1; echo s2>a; $G commit -qam s2; $G checkout -q main; echo m3>a; $G commit -qam m3
step seqstop $G cherry-pick cs1~1 cs1
step seqabort $G cherry-pick --abort
step seqquit $G cherry-pick cs1~1 cs1
$G cherry-pick --quit >/dev/null 2>&1; $G reset -q --hard
mkdir subz && (cd subz && umask 022 && $G init -q -b main . && echo z>z && $G add z && $G commit -qm z)
step subembed $G add subz
step absorbfirst $G submodule absorbgitdirs
step subadd $G -c protocol.file.allow=always submodule add -q ../src sub
mkdir subx && (cd subx && umask 022 && $G init -q -b main . && echo q>q && $G add q && $G commit -qm q)
step subadd2 $G submodule add -q ./subx subx
step absorb $G submodule absorbgitdirs
step subupdate $G -c protocol.file.allow=always submodule update --init
step branchd $G branch -q -D feat/x
step updrefd $G update-ref -d refs/heads/up/x
step tagd $G tag -d v1
