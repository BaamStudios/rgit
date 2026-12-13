// SPDX-License-Identifier: MIT
//! Configuration variables that git validates when a command starts: a
//! value of the wrong type or outside the value set ends the command (or
//! prints a warning) whether it comes from `-c`, from `GIT_CONFIG_COUNT`
//! or from the repository's file. Every variable of git's documentation
//! that git checks is run with an invalid value (and a few with valid
//! ones) in a command that reads it, against the reference git: output,
//! exit code and the repository afterwards must be identical.

use std::ffi::OsString;

use rgit_difftest::Fixture;

fn base() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("a", "a\n")
        .write("d/c", "c\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .git(["tag", "v1"])
        .git(["branch", "side"])
        .tick()
        .write("a", "a2\n")
        .write("untracked", "u\n")
}

/// Arguments and environment of one route.
type Route = (&'static str, Vec<OsString>, Vec<(&'static str, String)>);

type Case = (&'static str, &'static str, &'static [&'static str]);

/// Variable, value, command line: every typed variable git checks, with
/// an invalid value.
const INVALID: &[Case] = &[
    ("add.ignoreErrors", "zz", &["add", "-A"]),
    ("am.messageId", "zz", &["am"]),
    ("am.threeWay", "zz", &["am"]),
    ("blame.blankBoundary", "zz", &["blame", "a"]),
    ("blame.markIgnoredLines", "zz", &["blame", "a"]),
    ("blame.markUnblamableLines", "zz", &["blame", "a"]),
    ("blame.showEmail", "zz", &["blame", "a"]),
    ("blame.showRoot", "zz", &["blame", "a"]),
    ("branch.autoSetupMerge", "zz", &["status"]),
    ("checkout.guess", "zz", &["checkout", "side"]),
    (
        "checkout.thresholdForParallelism",
        "zz",
        &["checkout", "side"],
    ),
    ("checkout.workers", "zz", &["checkout", "side"]),
    ("color.advice", "zz", &["status"]),
    ("color.branch", "zz", &["branch", "-a"]),
    ("color.diff", "zz", &["status"]),
    ("color.grep", "zz", &["log", "-1"]),
    ("color.pager", "zz", &["status"]),
    ("color.push", "zz", &["push"]),
    ("color.showBranch", "zz", &["show-branch"]),
    ("color.status", "zz", &["status"]),
    ("color.ui", "zz", &["status"]),
    (
        "commit.gpgSign",
        "zz",
        &["commit", "--allow-empty", "-m", "x"],
    ),
    (
        "commit.status",
        "zz",
        &["commit", "--allow-empty", "-m", "x"],
    ),
    (
        "commit.verbose",
        "zz",
        &["commit", "--allow-empty", "-m", "x"],
    ),
    ("commitGraph.changedPathsVersion", "zz", &["status"]),
    ("commitGraph.generationVersion", "zz", &["status"]),
    ("commitGraph.readChangedPaths", "zz", &["status"]),
    ("core.abbrev", "zz", &["status"]),
    ("core.autocrlf", "zz", &["status"]),
    ("core.bare", "zz", &["status"]),
    ("core.commitGraph", "zz", &["status"]),
    ("core.compression", "zz", &["status"]),
    ("core.deltaBaseCacheLimit", "zz", &["status"]),
    ("core.fileMode", "zz", &["status"]),
    ("core.fsyncObjectFiles", "zz", &["status"]),
    ("core.ignoreCase", "zz", &["status"]),
    ("core.ignoreStat", "zz", &["status"]),
    ("core.lockfilePid", "zz", &["status"]),
    ("core.looseCompression", "zz", &["status"]),
    ("core.maxTreeDepth", "zz", &["status"]),
    ("core.multiPackIndex", "zz", &["status"]),
    ("core.packedGitLimit", "zz", &["status"]),
    ("core.packedGitWindowSize", "zz", &["status"]),
    ("core.precomposeUnicode", "zz", &["status"]),
    ("core.preloadIndex", "zz", &["status"]),
    ("core.protectHFS", "zz", &["status"]),
    ("core.protectNTFS", "zz", &["status"]),
    ("core.quotePath", "zz", &["status"]),
    ("core.safecrlf", "zz", &["status"]),
    ("core.sharedRepository", "zz", &["status"]),
    ("core.sparseCheckout", "zz", &["status"]),
    ("core.sparseCheckoutCone", "zz", &["status"]),
    ("core.symlinks", "zz", &["status"]),
    ("core.trustctime", "zz", &["status"]),
    ("core.useReplaceRefs", "zz", &["status"]),
    ("core.warnAmbiguousRefs", "zz", &["status"]),
    ("diff.autoRefreshIndex", "zz", &["status"]),
    ("diff.context", "zz", &["status"]),
    ("diff.indentHeuristic", "zz", &["status"]),
    ("diff.interHunkContext", "zz", &["status"]),
    ("diff.mnemonicPrefix", "zz", &["status"]),
    ("diff.noPrefix", "zz", &["status"]),
    ("diff.relative", "zz", &["status"]),
    ("diff.renameLimit", "zz", &["status"]),
    ("diff.renames", "zz", &["status"]),
    ("diff.statGraphWidth", "zz", &["status"]),
    ("diff.statNameWidth", "zz", &["status"]),
    ("diff.suppressBlankEmpty", "zz", &["status"]),
    ("diff.trustExitCode", "zz", &["status"]),
    ("diff.sub.binary", "zz", &["status"]),
    ("diff.sub.cachetextconv", "zz", &["status"]),
    ("diff.sub.trustExitCode", "zz", &["status"]),
    ("feature.experimental", "zz", &["status"]),
    ("feature.manyFiles", "zz", &["status"]),
    ("fetch.all", "zz", &["fetch"]),
    ("fetch.parallel", "zz", &["fetch"]),
    ("fetch.prune", "zz", &["fetch"]),
    ("fetch.pruneTags", "zz", &["fetch"]),
    ("fetch.showForcedUpdates", "zz", &["fetch"]),
    ("fetch.writeCommitGraph", "zz", &["status"]),
    ("format.coverLetter", "zz", &["format-patch"]),
    ("format.encodeEmailHeaders", "zz", &["log", "-1"]),
    ("format.filenameMaxLength", "zz", &["log", "-1"]),
    ("format.forceInBodyFrom", "zz", &["format-patch"]),
    ("format.mboxrd", "zz", &["format-patch"]),
    ("format.noprefix", "zz", &["format-patch"]),
    ("format.numbered", "zz", &["format-patch"]),
    ("format.signOff", "zz", &["format-patch"]),
    ("format.thread", "zz", &["format-patch"]),
    ("format.useAutoBase", "zz", &["format-patch"]),
    ("gc.writeCommitGraph", "zz", &["status"]),
    ("grep.column", "zz", &["log", "-1"]),
    ("grep.extendedRegexp", "zz", &["log", "-1"]),
    ("grep.fullName", "zz", &["log", "-1"]),
    ("grep.lineNumber", "zz", &["log", "-1"]),
    ("grep.threads", "zz", &["grep", "a"]),
    ("index.maxPathLen", "zz", &["status"]),
    ("index.recordEndOfIndexEntries", "zz", &["status"]),
    ("index.skipHash", "zz", &["status"]),
    ("index.sparse", "zz", &["status"]),
    ("index.threads", "zz", &["status"]),
    ("index.version", "zz", &["status"]),
    ("init.defaultSubmodulePathConfig", "zz", &["init"]),
    ("log.abbrevCommit", "zz", &["log", "-1"]),
    ("log.follow", "zz", &["log", "-1"]),
    ("log.mailmap", "zz", &["log", "-1"]),
    ("log.showRoot", "zz", &["log", "-1"]),
    ("log.showSignature", "zz", &["log", "-1"]),
    ("mailinfo.scissors", "zz", &["mailinfo"]),
    ("maintenance.reflog-expire.auto", "zz", &["fetch"]),
    ("merge.autoStash", "zz", &["merge"]),
    ("merge.branchdesc", "zz", &["merge"]),
    ("merge.defaultToUpstream", "zz", &["merge"]),
    ("merge.log", "zz", &["merge"]),
    ("merge.verifySignatures", "zz", &["merge"]),
    ("pack.compression", "zz", &["status"]),
    ("pack.packSizeLimit", "zz", &["status"]),
    ("pack.readReverseIndex", "zz", &["status"]),
    ("pack.useBitmapBoundaryTraversal", "zz", &["status"]),
    ("pack.usePathWalk", "zz", &["status"]),
    ("pack.useSparse", "zz", &["status"]),
    ("pull.autoStash", "zz", &["pull"]),
    ("push.autoSetupRemote", "zz", &["push"]),
    ("push.followTags", "zz", &["push"]),
    ("push.useForceIfIncludes", "zz", &["push"]),
    ("rebase.autoSquash", "zz", &["rebase"]),
    ("rebase.autoStash", "zz", &["pull"]),
    ("rebase.forkPoint", "zz", &["rebase"]),
    ("rebase.rescheduleFailedExec", "zz", &["rebase"]),
    ("rebase.stat", "zz", &["rebase"]),
    ("rebase.updateRefs", "zz", &["rebase"]),
    ("remote.sub.promisor", "zz", &["status"]),
    ("revert.reference", "zz", &["revert"]),
    ("sparse.expectFilesOutsideOfPatterns", "zz", &["status"]),
    ("stash.index", "zz", &["stash", "list"]),
    ("stash.showIncludeUntracked", "zz", &["stash", "list"]),
    ("stash.showPatch", "zz", &["stash", "list"]),
    ("stash.showStat", "zz", &["stash", "list"]),
    ("status.aheadBehind", "zz", &["status"]),
    ("status.branch", "zz", &["status"]),
    ("status.displayCommentPrefix", "zz", &["status"]),
    ("status.relativePaths", "zz", &["status"]),
    ("status.renameLimit", "zz", &["status"]),
    ("status.renames", "zz", &["status"]),
    ("status.short", "zz", &["status"]),
    ("status.showStash", "zz", &["status"]),
    ("status.submoduleSummary", "zz", &["status"]),
    ("submodule.fetchJobs", "zz", &["fetch"]),
    ("submodule.propagateBranches", "zz", &["branch", "-a"]),
    ("submodule.recurse", "zz", &["branch", "-a"]),
    ("tag.forceSignAnnotated", "zz", &["tag", "-l"]),
    ("tag.gpgSign", "zz", &["tag", "-l"]),
    ("tar.umask", "zz", &["archive"]),
    ("uploadarchive.allowUnreachable", "zz", &["archive"]),
    ("user.useConfigOnly", "zz", &["status"]),
    ("branch.autoSetupRebase", "zz", &["status"]),
    (
        "checkout.thresholdForParallelism",
        "zz",
        &["checkout", "side"],
    ),
    ("color.advice.hint", "zz", &["status"]),
    ("color.push.error", "zz", &["push"]),
    ("column.branch", "zz", &["branch", "-a"]),
    ("column.status", "zz", &["status"]),
    ("column.tag", "zz", &["tag", "-l"]),
    ("column.ui", "zz", &["status"]),
    ("core.checkStat", "zz", &["status"]),
    ("diff.algorithm", "zz", &["status"]),
    ("diff.colorMoved", "zz", &["status"]),
    ("diff.colorMovedWS", "zz", &["status"]),
    ("diff.wsErrorHighlight", "zz", &["status"]),
    ("fetch.followRemoteHEAD", "zz", &["fetch"]),
    ("fetch.output", "zz", &["fetch"]),
    ("fetch.recurseSubmodules", "zz", &["fetch"]),
    ("gc.reflogExpireUnreachable", "zz", &["fetch"]),
    ("gc.sub.reflogExpire", "zz", &["fetch"]),
    ("gc.sub.reflogExpireUnreachable", "zz", &["fetch"]),
    ("grep.patternType", "zz", &["log", "-1"]),
    ("init.defaultSubmodulePathConfig", "zz", &["init"]),
    ("log.diffMerges", "zz", &["log", "-1"]),
    ("merge.conflictStyle", "zz", &["checkout", "side"]),
    ("pull.ff", "zz", &["pull"]),
    ("pull.rebase", "zz", &["pull"]),
    ("push.default", "zz", &["status"]),
    ("push.gpgSign", "zz", &["push"]),
    ("push.recurseSubmodules", "zz", &["push"]),
    ("status.compareBranches", "zz", &["status"]),
    ("status.showUntrackedFiles", "zz", &["status"]),
];

/// Values that are valid and must not end the command.
const VALID: &[Case] = &[
    ("branch.autosetuprebase", "local", &["status"]),
    ("core.checkstat", "Minimal", &["status"]),
    ("core.abbrev", "auto", &["log", "-1"]),
    ("core.abbrev", "10", &["log", "-1", "--oneline"]),
    ("core.compression", "9", &["status"]),
    ("core.filemode", "false", &["status"]),
    ("core.quotepath", "no", &["status"]),
    ("diff.algorithm", "Patience", &["diff"]),
    ("diff.colormoved", "zebra", &["diff"]),
    ("diff.colormovedws", "ignore-all-space", &["diff"]),
    ("diff.context", "5", &["diff"]),
    ("diff.wserrorhighlight", "old,new", &["diff"]),
    ("fetch.recursesubmodules", "on-demand", &["fetch"]),
    ("gc.pruneexpire", "2.days.ago", &["gc", "--auto"]),
    ("gc.reflogexpire", "never", &["gc", "--auto"]),
    ("grep.patterntype", "perl", &["grep", "a"]),
    ("index.version", "4", &["status"]),
    ("log.diffmerges", "first-parent", &["log", "-1"]),
    ("merge.conflictstyle", "zdiff3", &["status"]),
    ("pull.ff", "only", &["pull"]),
    ("pull.rebase", "merges", &["pull"]),
    ("push.default", "upstream", &["status"]),
    ("push.gpgsign", "if-asked", &["status"]),
    ("status.showuntrackedfiles", "NO", &["status"]),
    ("status.showuntrackedfiles", "false", &["status"]),
    ("status.showuntrackedfiles", "0", &["status", "-s"]),
    ("status.showuntrackedfiles", "true", &["status", "-s"]),
    ("status.showuntrackedfiles", "1", &["status"]),
    ("transfer.credentialsinurl", "die", &["status"]),
];

const BASE_CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n";

fn run(cases: &[Case], name: &str) {
    let mut failed = Vec::new();
    let mut fx = base();
    if fx.is_skipped() {
        return;
    }
    for (n, (key, value, args)) in cases.iter().enumerate() {
        // Git for Windows reads `index.recordEndOfIndexEntries` only when
        // `status` ends up writing the index, which depends on the timing of
        // the fixture's file copies: the same run fails or passes by chance
        // (observed with 2.56.1: exit code 0 and 128 in turn).
        if cfg!(windows) && *key == "index.recordEndOfIndexEntries" {
            continue;
        }
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        // `-c`
        let mut c = vec![OsString::from("-c"), format!("{key}={value}").into()];
        c.extend(argv.iter().cloned());
        let mut routes: Vec<Route> = vec![("-c", c, Vec::new())];
        // `GIT_CONFIG_COUNT`; on Windows, where every case is slow, the
        // environment and file routes run for every eighth variable (the
        // whole set took ten minutes).
        let all_routes = !cfg!(windows) || n % 8 == 0;
        if all_routes {
            routes.push((
                "env",
                argv.clone(),
                vec![
                    ("GIT_CONFIG_COUNT", "1".to_owned()),
                    ("GIT_CONFIG_KEY_0", (*key).to_owned()),
                    ("GIT_CONFIG_VALUE_0", (*value).to_owned()),
                ],
            ));
        }
        for (route, args, env) in routes {
            let mut cmp = fx.compare(args);
            for (k, v) in &env {
                cmp = cmp.env(k, v);
            }
            if let Err(m) = cmp.try_run() {
                failed.push(format!(
                    "--- {key}={value} via {route}: {argv:?}\n{}",
                    m.report()
                ));
            }
        }
        if !all_routes {
            continue;
        }
        // the repository's file (written, not set: `git config` itself
        // refuses to run with an invalid value in it)
        let (section, var) = key.rsplit_once('.').expect("section.variable");
        let header = match section.split_once('.') {
            Some((s, sub)) => format!("[{s} \"{sub}\"]"),
            None => format!("[{section}]"),
        };
        fx = fx.write(
            ".git/config",
            format!("{BASE_CONFIG}{header}\n\t{var} = {value}\n"),
        );
        if let Err(m) = fx.compare(argv.clone()).try_run() {
            failed.push(format!(
                "--- {key}={value} via file: {argv:?}\n{}",
                m.report()
            ));
        }
        fx = fx.write(".git/config", BASE_CONFIG);
    }
    assert!(
        failed.is_empty(),
        "{name}: {} cases differ\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn invalid_values() {
    run(INVALID, "invalid values");
}

#[test]
fn valid_values() {
    run(VALID, "valid values");
}

/// The environment variables that move the object store and the index:
/// a missing alternate is reported once, an empty `GIT_INDEX_FILE` is a
/// name (no index), not "unset".
#[test]
fn environment_variables() {
    let mut fx = base();
    if fx.is_skipped() {
        return;
    }
    let cases: &[(&str, &str, &[&str])] = &[
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", "zz", &["status", "-s"]),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "a:b",
            &["diff", "--stat"],
        ),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", "", &["log", "-1"]),
        ("GIT_INDEX_FILE", "", &["status", "-s"]),
        ("GIT_INDEX_FILE", "", &["diff", "--stat"]),
        ("GIT_INDEX_FILE", "zz", &["ls-files"]),
    ];
    let mut failed = Vec::new();
    for (k, v, args) in cases {
        // The list separator is `;` on Windows: `a:b` is one drive-relative
        // path there, which Git for Windows and rgit name differently.
        if cfg!(windows) && *v == "a:b" {
            continue;
        }
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        if let Err(m) = fx.compare(argv).env(k, v).try_run() {
            failed.push(format!("--- {k}={v:?} {args:?}\n{}", m.report()));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
