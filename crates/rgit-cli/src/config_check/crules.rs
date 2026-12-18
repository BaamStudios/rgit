// SPDX-License-Identifier: MIT
//! Generated from observations of the reference git (see mod.rs).

use super::Cmds;
use super::custom::{CRule, V};

static C0: Cmds = Cmds::Except(&[
    "bisect",
    "bugreport",
    "bundle",
    "check-ref-format",
    "cherry",
    "column",
    "config",
    "credential-cache",
    "credential-cache--daemon",
    "credential-store",
    "difftool",
    "fast-export",
    "fast-import",
    "fetch-pack",
    "for-each-repo",
    "format-rev",
    "fsmonitor--daemon",
    "get-tar-commit-id",
    "help",
    "history",
    "hook",
    "ls-remote",
    "mailsplit",
    "maintenance",
    "merge-index",
    "mktree",
    "pack-redundant",
    "prune",
    "prune-packed",
    "receive-pack",
    "refs",
    "remote",
    "remote-ext",
    "remote-fd",
    "replay",
    "repo",
    "show-index",
    "sparse-checkout",
    "stripspace",
    "submodule--helper",
    "unpack-file",
    "upload-archive",
    "upload-archive--writer",
    "upload-pack",
    "url-parse",
    "version",
]);
static C1: Cmds = Cmds::Only(&["push"]);
static C2: Cmds = Cmds::Only(&["branch"]);
static C3: Cmds = Cmds::Only(&["clean", "stash"]);
static C4: Cmds = Cmds::Only(&["commit", "status"]);
static C5: Cmds = Cmds::Only(&["tag"]);
static C6: Cmds = Cmds::Only(&[
    "branch", "clean", "column", "commit", "stash", "status", "tag",
]);
static C7: Cmds = Cmds::Only(&[
    "annotate",
    "blame",
    "commit",
    "diff",
    "format-patch",
    "log",
    "merge",
    "pickaxe",
    "range-diff",
    "reflog",
    "show",
    "status",
    "whatchanged",
]);
static C8: Cmds = Cmds::Only(&[
    "commit",
    "diff",
    "format-patch",
    "log",
    "merge",
    "range-diff",
    "reflog",
    "show",
    "status",
    "whatchanged",
]);
static C9: Cmds = Cmds::Only(&[
    "cherry-pick",
    "commit",
    "diff",
    "diff-files",
    "diff-index",
    "diff-pairs",
    "diff-tree",
    "format-patch",
    "log",
    "merge",
    "range-diff",
    "reflog",
    "revert",
    "show",
    "stash",
    "status",
    "whatchanged",
]);
static C10: Cmds = Cmds::Only(&["fetch", "pull"]);
static C11: Cmds = Cmds::Only(&["commit", "fetch", "gc", "pull"]);
static C12: Cmds = Cmds::Only(&["fetch", "gc", "pull"]);
static C13: Cmds = Cmds::Only(&[
    "format-patch",
    "grep",
    "log",
    "range-diff",
    "reflog",
    "show",
    "whatchanged",
]);
static C14: Cmds = Cmds::Only(&[
    "add",
    "am",
    "bugreport",
    "checkout",
    "cherry-pick",
    "commit",
    "fetch",
    "gc",
    "mv",
    "pack-refs",
    "pull",
    "read-tree",
    "rebase",
    "reset",
    "revert",
    "stash",
    "status",
    "write-tree",
]);
static C15: Cmds = Cmds::Only(&["format-patch", "log", "reflog", "show", "whatchanged"]);
static C16: Cmds = Cmds::Only(&[
    "apply",
    "checkout",
    "gc",
    "merge",
    "merge-file",
    "merge-recursive",
    "merge-recursive-ours",
    "merge-recursive-theirs",
    "merge-subtree",
    "merge-tree",
    "rerere",
    "restore",
    "switch",
]);
static C17: Cmds = Cmds::Only(&["gc", "pack-objects", "repack"]);
static C18: Cmds = Cmds::Only(&["pull"]);
static C19: Cmds = Cmds::Only(&["push", "send-pack"]);
static C20: Cmds = Cmds::Only(&["checkout", "commit", "fetch", "pull", "status", "switch"]);

pub static CRULES: &[CRule] = &[
    CRule {
        key: "branch.autosetuprebase",
        cmds: &C0,
        v: V::AutoSetupRebase,
    },
    CRule {
        key: "color.advice.hint",
        cmds: &C0,
        v: V::Color,
    },
    CRule {
        key: "color.push.error",
        cmds: &C1,
        v: V::Color,
    },
    CRule {
        key: "column.branch",
        cmds: &C2,
        v: V::Column,
    },
    CRule {
        key: "column.clean",
        cmds: &C3,
        v: V::Column,
    },
    CRule {
        key: "column.status",
        cmds: &C4,
        v: V::Column,
    },
    CRule {
        key: "column.tag",
        cmds: &C5,
        v: V::Column,
    },
    CRule {
        key: "column.ui",
        cmds: &C6,
        v: V::Column,
    },
    CRule {
        key: "core.checkstat",
        cmds: &C0,
        v: V::CheckStat,
    },
    CRule {
        key: "diff.algorithm",
        cmds: &C7,
        v: V::DiffAlgorithm,
    },
    CRule {
        key: "diff.colormoved",
        cmds: &C8,
        v: V::ColorMoved,
    },
    CRule {
        key: "diff.colormovedws",
        cmds: &C8,
        v: V::ColorMovedWs,
    },
    CRule {
        key: "diff.wserrorhighlight",
        cmds: &C9,
        v: V::WsErrorHighlight,
    },
    CRule {
        key: "fetch.output",
        cmds: &C10,
        v: V::FetchOutput,
    },
    CRule {
        key: "fetch.recursesubmodules",
        cmds: &C10,
        v: V::FetchRecurse,
    },
    CRule {
        key: "gc.logexpiry",
        cmds: &C11,
        v: V::GcExpire,
    },
    CRule {
        key: "gc.pruneexpire",
        cmds: &C11,
        v: V::GcExpire,
    },
    CRule {
        key: "gc.reflogexpire",
        cmds: &C11,
        v: V::ReflogFatal,
    },
    CRule {
        key: "gc.reflogexpireunreachable",
        cmds: &C12,
        v: V::ReflogError,
    },
    CRule {
        key: "gc.worktreepruneexpire",
        cmds: &C11,
        v: V::GcExpire,
    },
    CRule {
        key: "gc.x.reflogexpire",
        cmds: &C12,
        v: V::ReflogError,
    },
    CRule {
        key: "gc.x.reflogexpireunreachable",
        cmds: &C12,
        v: V::ReflogError,
    },
    CRule {
        key: "grep.patterntype",
        cmds: &C13,
        v: V::PatternType,
    },
    CRule {
        key: "hook.x.event",
        cmds: &C14,
        v: V::HookEvent,
    },
    CRule {
        key: "log.diffmerges",
        cmds: &C15,
        v: V::DiffMerges,
    },
    CRule {
        key: "merge.conflictstyle",
        cmds: &C16,
        v: V::ConflictStyle,
    },
    CRule {
        key: "pack.allowpackreuse",
        cmds: &C17,
        v: V::PackReuse,
    },
    CRule {
        key: "pull.ff",
        cmds: &C18,
        v: V::PullFf,
    },
    CRule {
        key: "pull.rebase",
        cmds: &C18,
        v: V::PullRebase,
    },
    CRule {
        key: "push.default",
        cmds: &C0,
        v: V::PushDefault,
    },
    CRule {
        key: "push.gpgsign",
        cmds: &C19,
        v: V::PushGpgSign,
    },
    CRule {
        key: "push.recursesubmodules",
        cmds: &C1,
        v: V::PushRecurse,
    },
    CRule {
        key: "status.showuntrackedfiles",
        cmds: &C4,
        v: V::ShowUntracked,
    },
    CRule {
        key: "transfer.credentialsinurl",
        cmds: &C20,
        v: V::CredentialsInUrl,
    },
];

/// Every command set above once: `applies` looks at these instead of
/// at every rule.
pub static CSETS: &[&Cmds] = &[
    &C0, &C1, &C2, &C3, &C4, &C5, &C6, &C7, &C8, &C9, &C10, &C11, &C12, &C13, &C14, &C15, &C16,
    &C17, &C18, &C19, &C20,
];
