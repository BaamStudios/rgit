#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# Profile-guided release build of rgit (issue #594).
#
#   scripts/pgo-build.sh --repos DIR [options]
#
# 1. Builds an instrumented release binary (-Cprofile-generate) in its own
#    target directory.
# 2. Trains it: every scenario of bench/scenarios.sh runs once with that
#    binary on the bare repositories DIR/<repo>.git (default: gitea and git;
#    linux.git works but makes training slow). Setup and preparation steps run
#    with the reference git, like bench/run.sh does.
# 3. Merges the raw profiles with llvm-profdata and rebuilds with
#    -Cprofile-use. The result is copied to --out.
#
# Options:
#   --repos DIR        directory with the bare training repositories (required)
#   --repo-list LIST   comma-separated repositories (default: gitea,git)
#   --git PATH         reference git for setup and preparation (default: git in PATH)
#   --target-cpu CPU   also pass -Ctarget-cpu=CPU to both builds (e.g. x86-64-v3)
#   --work DIR         scratch space for clones and profiles (default:
#                      DIR/../pgo-work); must be on the file system of DIR,
#                      the repack/gc scenarios hard-link the repositories
#   --out FILE         where to copy the optimised binary (default: target/pgo/rgit)
#   --jobs N           cargo build jobs (default: 8)
#
# llvm-profdata must come from the LLVM release rustc uses (`rustc -vV`): the
# script takes $LLVM_PROFDATA, else the one of the rustup component
# `llvm-tools` (rustup component add llvm-tools), else llvm-profdata in PATH,
# and refuses a different LLVM major version. Extra flags in $RUSTFLAGS are
# kept. The default release build is not affected; the PGO builds use the
# target directories target/pgo-gen and target/pgo-use.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
bench_dir=$root/bench

die() {
    echo "pgo-build.sh: $*" >&2
    exit 1
}
log() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

repos='' repo_list=gitea,git git='' target_cpu='' work='' out=$root/target/pgo/rgit jobs=8
while (($#)); do
    case $1 in
    --repos) repos=$2 ;;
    --repo-list) repo_list=$2 ;;
    --git) git=$2 ;;
    --target-cpu) target_cpu=$2 ;;
    --work) work=$2 ;;
    --out) out=$2 ;;
    --jobs) jobs=$2 ;;
    -h | --help)
        sed -n '3,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'
        exit 0
        ;;
    *) die "unknown option '$1' (see --help)" ;;
    esac
    shift 2 || die "option '$1' needs a value"
done
[[ -n $repos ]] || die "--repos is required"
repos=$(cd "$repos" && pwd)
[[ -n $git ]] || git=$(command -v git) || die "no git in PATH (use --git)"
[[ -n $work ]] || work=$(dirname "$repos")/pgo-work
mkdir -p "$work" "$(dirname "$out")"
work=$(cd "$work" && pwd)

# ------------------------------------------------------------ llvm-profdata

llvm_major() { "$1" --version 2>/dev/null | sed -n 's/.*LLVM version \([0-9]*\).*/\1/p' | head -n 1; }
rustc_major=$(rustc -vV | sed -n 's/^LLVM version: \([0-9]*\).*/\1/p')
host=$(rustc -vV | sed -n 's/^host: //p')
profdata=''
for cand in "${LLVM_PROFDATA:-}" "$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata" \
    "$(command -v llvm-profdata || true)"; do
    [[ -n $cand && -x $cand ]] || continue
    if [[ $(llvm_major "$cand") == "$rustc_major" ]]; then
        profdata=$cand
        break
    fi
    log "skip $cand: LLVM $(llvm_major "$cand"), rustc uses LLVM $rustc_major"
done
[[ -n $profdata ]] || die "no llvm-profdata for LLVM $rustc_major (rustup component add llvm-tools)"
log "llvm-profdata: $profdata (LLVM $rustc_major)"

base_flags=${RUSTFLAGS:-}
# RGIT_NO_PIE=1 links a position-dependent executable: no dynamic relocations
# to apply at start (about 1 MB less resident memory in short commands) and
# no ASLR for the executable's own image. The flags then go to the target
# only (--target), as proc macros cannot be built that way.
tgt_args=() tgt_dir=release
if [[ ${RGIT_NO_PIE:-} == 1 ]]; then
    base_flags+=" -Crelocation-model=static -Clink-arg=-no-pie"
    host=$(rustc -vV | sed -n 's/^host: //p')
    tgt_args=(--target "$host") tgt_dir=$host/release
fi
[[ -n $target_cpu ]] && base_flags+=" -Ctarget-cpu=$target_cpu"
prof=$work/profiles
rm -rf "$prof"
mkdir -p "$prof"

# ------------------------------------------------------------ 1. instrumented

log "instrumented build (target/pgo-gen)"
(cd "$root" && RUSTFLAGS="$base_flags --cfg rgit_pgo -Cprofile-generate=$prof" \
    cargo build --release -j "$jobs" -p rgit-cli --target-dir target/pgo-gen "${tgt_args[@]}")
# rgit dispatches on argv[0]: the training binary must be called `rgit`.
mkdir -p "$work/bin"
ln -sf "$root/target/pgo-gen/$tgt_dir/rgit" "$work/bin/rgit"
rgit=$work/bin/rgit

# ------------------------------------------------------------ 2. training

# One raw profile per process: scripts/pgo-order.py counts the processes
# that ran each function.
export RGIT_PROFILE_FILE="$prof/%p-%m"

# Same isolated environment as bench/run.sh. cargo/rustup keep their homes.
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup} CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export BENCH_GIT=$git
export HOME=$work/home XDG_CONFIG_HOME=$work/home/.config GIT_CONFIG_NOSYSTEM=1
export LC_ALL=C TZ=UTC PAGER=cat GIT_PAGER=cat GIT_TERMINAL_PROMPT=0
export GIT_AUTHOR_NAME=bench GIT_AUTHOR_EMAIL=bench@example.com
export GIT_COMMITTER_NAME=bench GIT_COMMITTER_EMAIL=bench@example.com
export GIT_AUTHOR_DATE='2026-01-01T00:00:00Z' GIT_COMMITTER_DATE='2026-01-01T00:00:00Z'
export PATH=$(dirname "$git"):$PATH
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_EXEC_PATH
mkdir -p "$HOME/.config"
# A global configuration of the kind people have (aliases, credential
# helpers, includes, colours, ...): it decides which configuration code a
# short command runs, and so the layout of that code.
mkdir -p "$HOME/.config/git"
cat >"$HOME/.gitconfig" <<'CONFIG'
[gc]
	auto = 0
[maintenance]
	auto = false
[core]
	pager = cat
	editor = vi
	autocrlf = input
	excludesFile = ~/.config/git/ignore
[advice]
	detachedHead = false
[init]
	defaultBranch = main
[user]
	name = bench
	email = bench@example.com
[include]
	path = ~/.gitconfig-extra
[includeIf "gitdir:~/work/"]
	path = ~/.gitconfig-work
[alias]
	st = status --short
	co = checkout
	lg = log --oneline --graph --decorate
	last = log -1 HEAD
[color]
	ui = auto
[diff]
	algorithm = histogram
	renames = true
[pull]
	rebase = true
[push]
	autoSetupRemote = true
[fetch]
	prune = true
[merge]
	conflictstyle = zdiff3
[rerere]
	enabled = true
[branch]
	sort = -committerdate
[credential]
	helper = cache
[credential "https://example.com"]
	username = bench
[filter "lfs"]
	clean = git-lfs clean -- %f
	smudge = git-lfs smudge -- %f
	required = true
CONFIG
printf '[url "https://example.org/"]\n\tinsteadOf = ex:\n' >"$HOME/.gitconfig-extra"
printf '[user]\n\temail = work@example.com\n' >"$HOME/.gitconfig-work"
printf '*.o\n*.tmp\nbuild/\n' >"$HOME/.config/git/ignore"

prep() { [[ -z $1 ]] || bash "$bench_dir/lib/prep.sh" $1 >/dev/null; }

# sc NAME [--prep A] [--cleanup A] [--input F] -- ARGS...: one training run.
sc() {
    local name=$1 p='' c='' in=/dev/null
    shift
    while [[ $1 != -- ]]; do
        case $1 in
        --prep) p=$2 ;;
        --cleanup) c=$2 ;;
        --input) in=$2 ;;
        esac
        shift 2
    done
    shift
    if ! prep "$p"; then
        log "  $name/$REPO: preparation failed, skipped"
        return 0
    fi
    local t0=$SECONDS ec=0
    "$rgit" "$@" <"$in" >/dev/null 2>"$work/last.err" || ec=$?
    prep "$c" || true
    log "  $name/$REPO: exit $ec, $((SECONDS - t0)) s"
}

IFS=, read -r -a repo_names <<<"$repo_list"
for REPO in "${repo_names[@]}"; do
    BARE=$repos/$REPO.git
    [[ -d $BARE ]] || die "$BARE does not exist"
    WT=$work/wt/$REPO DIRTY=$work/dirty/$REPO MUT=$work/mut/$REPO TMP=$work/tmp/$REPO
    OBJS=$work/input/$REPO.objects DIRTY_FILES=1000
    mkdir -p "$TMP" "$work/input"
    log "training on $REPO"
    for d in "$WT" "$DIRTY" "$MUT"; do
        [[ -d $d ]] || "$git" clone -q "$BARE" "$d"
    done
    BASE=$("$git" -C "$WT" rev-parse HEAD)
    prep "reset $WT $BASE"
    prep "reset $MUT $BASE"
    prep "dirty $DIRTY $BASE $DIRTY_FILES"
    [[ -s $OBJS ]] || "$git" -C "$BARE" rev-list --objects --all >"$OBJS"
    PACK=$(ls -S "$BARE"/objects/pack/*.pack | head -n 1)
    # The copies for repack/gc are hard links: keep the source read-only.
    find "$BARE" -type f -perm /222 -exec chmod a-w {} +
    # shellcheck source=bench/scenarios.sh
    source "$bench_dir/scenarios.sh"

    # Short commands and the commands that read a stream, which the
    # scenarios above do not cover: they decide how much of the program a
    # trivial run touches, and so the layout of its code.
    log "  small commands/$REPO"
    for _ in 1 2 3; do
        for c in "version" "rev-parse HEAD" "log -1" "cat-file -p HEAD" "ls-files -s" \
            "diff" "diff --cached" "show-ref" "status --short" "describe --always"; do
            # shellcheck disable=SC2086
            "$rgit" -C "$WT" $c >/dev/null 2>&1 || true
        done
    done
    # Dirty and untracked trees: status, diff and add -A with changed,
    # untracked and ignored files and nested .gitignore files.
    UNT=$TMP/untracked
    rm -rf "$UNT"
    if "$git" clone -q "$BARE" "$UNT" 2>/dev/null; then
        mkdir -p "$UNT/.untrk/deep/er" "$UNT/.untrk/build"
        for i in 1 2 3 4 5 6 7 8; do
            echo "file $i" >"$UNT/.untrk/f$i.txt"
            echo "obj $i" >"$UNT/.untrk/f$i.o"
            echo "deep $i" >"$UNT/.untrk/deep/er/g$i.txt"
            echo "out $i" >"$UNT/.untrk/build/h$i"
        done
        printf '*.log\n!keep.log\n/build/\n' >"$UNT/.untrk/.gitignore"
        printf 'deep/er/*.tmp\n' >"$UNT/.untrk/deep/.gitignore"
        echo t >"$UNT/.untrk/deep/er/x.tmp"
        echo t >"$UNT/.untrk/a.log"
        for c in "status --short" "status" "status --short --ignored" "status --porcelain=v2 -b" \
            "diff" "diff --stat" "ls-files -o --exclude-standard" "add -A" "status --short" \
            "diff --cached --stat"; do
            # shellcheck disable=SC2086
            "$rgit" -C "$UNT" $c >/dev/null 2>&1 || true
        done
        for c in "status --short" "diff" "add -A"; do
            # shellcheck disable=SC2086
            "$rgit" -C "$DIRTY" $c >/dev/null 2>&1 || true
        done
        rm -rf "$UNT"
    fi
    rm -rf "$TMP/stream"
    mkdir -p "$TMP/stream"
    printf 'HEAD\\n^HEAD~300\\n' | "$git" -C "$BARE" pack-objects --revs --delta-base-offset \
        --stdout >"$TMP/stream/t.pack" 2>/dev/null || true
    "$git" -C "$BARE" fast-export HEAD~20..HEAD >"$TMP/stream/t.fi" 2>/dev/null || true
    "$git" init -q "$TMP/stream/up"
    "$rgit" -C "$TMP/stream/up" unpack-objects -q <"$TMP/stream/t.pack" >/dev/null 2>&1 || true
    "$git" init -q "$TMP/stream/fi"
    "$rgit" -C "$TMP/stream/fi" fast-import --quiet <"$TMP/stream/t.fi" >/dev/null 2>&1 || true
    "$git" init -q "$TMP/stream/fi2"
    "$rgit" -C "$TMP/stream/fi2" -c fastimport.unpackLimit=1 fast-import --quiet \
        <"$TMP/stream/t.fi" >/dev/null 2>&1 || true
    rm -rf "$TMP/stream"
done

# ------------------------------------------------------------ 3. optimised

log "merging $(ls "$prof"/*.profraw | wc -l) raw profiles"
"$profdata" merge -o "$prof/rgit.profdata" "$prof"/*.profraw
use_flags=
if command -v ld.lld >/dev/null && [[ ${RGIT_NO_ORDER:-} != 1 ]]; then
    # Functions in the order of how many training processes ran them
    # (scripts/pgo-order.py): a short command touches fewer pages of text.
    "$root/scripts/pgo-order.py" "$profdata" "$work/symbol-order.txt" "$prof"/*.profraw
    use_flags="-Clink-arg=-fuse-ld=lld -Clink-arg=-Wl,--symbol-ordering-file=$work/symbol-order.txt -Clink-arg=-Wl,--no-warn-symbol-ordering"
    # Packed relative relocations (DT_RELR): 0.5 MB less to read at start,
    # still position-independent. Needs glibc 2.36 or newer at run time.
    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')
    if [[ ${RGIT_NO_RELR:-} != 1 && -n $glibc ]] &&
        [[ $(printf '%s\n2.36\n' "$glibc" | sort -V | head -1) == 2.36 ]]; then
        use_flags+=" -Clink-arg=-Wl,-z,pack-relative-relocs"
    fi
fi
log "optimised build (target/pgo-use)"
(cd "$root" && RUSTFLAGS="$base_flags $use_flags -Cprofile-use=$prof/rgit.profdata" \
    cargo build --release -j "$jobs" -p rgit-cli --target-dir target/pgo-use "${tgt_args[@]}")
cp "$root/target/pgo-use/$tgt_dir/rgit" "$out"
log "wrote $out (profile: $prof/rgit.profdata)"
