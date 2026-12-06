// SPDX-License-Identifier: MIT
//! The texts of the messages of a push, as git words them.

/// A server that hung up before its advertisement.
pub const COULD_NOT_READ: &str = "Could not read from remote repository.\n\n\
Please make sure you have the correct access rights\n\
and the repository exists.";

/// The reflog message of remote-tracking refs updated by a push.
pub const REFLOG_MESSAGE: &str = "update by push";

/// git: progress meter while listing the objects to send.
pub const PROGRESS_ENUMERATING: &str = "Enumerating objects";
/// git: progress meter while looking up the objects to send.
pub const PROGRESS_COUNTING: &str = "Counting objects";

/// `pack.compression` / `core.compression` out of range.
pub fn bad_compression(level: i64) -> String {
    format!("bad pack compression level {level}")
}

/// The `Total` line of a written pack.
pub fn total(objects: usize, deltas: u32, reused: u32, reused_deltas: u32) -> String {
    format!(
        "Total {objects} (delta {deltas}), reused {reused} (delta {reused_deltas}), \
         pack-reused 0 (from 0)"
    )
}

/// No transport can push to `url`.
pub fn transport_not_supported(url: &str) -> String {
    format!("rgit push: pushing to '{url}' is not supported yet")
}

/// The remote could not unpack the pack (`unpack <error>` in its report).
pub fn remote_unpack_failed(e: &str) -> String {
    format!("remote unpack failed: {e}")
}

/// A source of a refspec names nothing.
pub fn src_no_match(src: &str) -> String {
    format!("src refspec {src} does not match any")
}

/// A source of a refspec names more than one ref.
pub fn src_ambiguous(src: &str) -> String {
    format!("src refspec {src} matches more than one")
}

/// A destination matches more than one remote ref.
pub fn dst_ambiguous(dst: &str) -> String {
    format!("dst refspec {dst} matches more than one")
}

/// Two refspecs push to the same remote ref.
pub fn dst_multiple_src(dst: &str) -> String {
    format!("dst ref {dst} receives from more than one src")
}

/// A deletion of a remote ref that does not exist.
pub fn unable_to_delete(name: &str) -> String {
    format!("unable to delete '{name}': remote ref does not exist")
}

/// A destination that is not a full ref name and cannot be guessed.
pub fn unqualified_dst(dst: &str, src: &str) -> String {
    format!(
        "The destination you provided is not a full refname (i.e.,\n\
         starting with \"refs/\"). We tried to guess what you meant by:\n\
         \n\
         - Looking for a ref that matches '{dst}' on the remote side.\n\
         - Checking if the <src> being pushed ('{src}')\n  \
         is a ref in \"refs/{{heads,tags}}/\". If so we add a corresponding\n  \
         refs/{{heads,tags}}/ prefix on the remote side.\n\
         \n\
         Neither worked, so we gave up. You must fully qualify the ref."
    )
}

/// Advice after [`unqualified_dst`], by the type of the source object.
pub fn unqualified_dst_hint(kind: &str, src: &str, dst: &str) -> Option<String> {
    let (what, prefix) = match kind {
        "commit" => ("create a new branch", "refs/heads/"),
        "tag" => ("create a new tag", "refs/tags/"),
        "tree" => ("tag a new tree", "refs/tags/"),
        "blob" => ("tag a new blob", "refs/tags/"),
        _ => return None,
    };
    Some(format!(
        "The <src> part of the refspec is a {kind} object.\n\
         Did you mean to {what} by pushing to\n\
         '{src}:{prefix}{dst}'?"
    ))
}

/// `push.default=nothing` and no refspec.
pub const PUSH_DEFAULT_NOTHING: &str =
    "You didn't specify any refspecs to push, and push.default is \"nothing\".";

/// No refspec and `HEAD` is detached.
pub fn detached(remote: &str) -> String {
    format!(
        "You are not currently on a branch.\n\
         To push the history leading to the current (detached HEAD)\n\
         state now, use\n\
         \n    git push {remote} HEAD:<name-of-remote-branch>\n"
    )
}

/// `push.default=upstream` to a remote the branch does not fetch from.
pub fn not_upstream_remote(remote: &str, branch: &str) -> String {
    format!(
        "You are pushing to remote '{remote}', which is not the upstream of\n\
         your current branch '{branch}', without telling me what to push\n\
         to update which remote branch."
    )
}

/// The current branch has no upstream.
pub fn no_upstream(branch: &str, remote: &str) -> String {
    format!(
        "The current branch {branch} has no upstream branch.\n\
         To push the current branch and set the remote as upstream, use\n\
         \n    git push --set-upstream {remote} {branch}\n\n\
         To have this happen automatically for branches without a tracking\n\
         upstream, see 'push.autoSetupRemote' in 'git help config'.\n"
    )
}

/// The current branch has several upstreams.
pub fn multiple_upstreams(branch: &str) -> String {
    format!("The current branch {branch} has multiple upstream branches, refusing to push.")
}

/// `push.default=simple` and the upstream has another name.
pub fn upstream_mismatch(remote: &str, upstream_short: &str) -> String {
    format!(
        "The upstream branch of your current branch does not match\n\
         the name of your current branch.  To push to the upstream branch\n\
         on the remote, use\n\
         \n    git push {remote} HEAD:{upstream_short}\n\n\
         To push to the branch of the same name on the remote, use\n\
         \n    git push {remote} HEAD\n\n\
         To choose either option permanently, see push.default in 'git help config'.\n\n\
         To avoid automatically configuring an upstream branch when its name\n\
         won't match the local branch, see option 'simple' of branch.autoSetupMerge\n\
         in 'git help config'.\n"
    )
}

/// `fatal:` for an exporting remote helper without `refspec` capability.
pub const EXPORT_NEEDS_REFSPEC: &str = "remote-helper doesn't support push; refspec needed";

/// `fatal:` for `--dry-run` through a helper without the option.
pub fn helper_no_dry_run(name: &str) -> String {
    format!("helper {name} does not support dry-run")
}

/// `fatal:` for `--atomic` through a helper without the option.
pub fn helper_no_atomic(name: &str) -> String {
    format!("helper {name} does not support --atomic")
}

/// `fatal:` for `--push-option` through a helper without the option.
pub fn helper_no_push_option(name: &str) -> String {
    format!("helper {name} does not support 'push-option'")
}

/// `fatal:` for `--signed` to a server without `push-cert`.
pub const NO_SIGNED: &str = "the receiving end does not support --signed push";
/// `warning:` for `--signed=if-asked` to a server without `push-cert`.
pub const NO_SIGNED_IF_ASKED: &str =
    "not sending a push certificate since the receiving end does not support --signed push";
/// `warning:` when `push.negotiate` failed.
pub const NEGOTIATION_FAILED: &str = "push negotiation failed; proceeding anyway with push";
/// `fatal:` when the push certificate could not be signed.
pub const FAILED_TO_SIGN_CERT: &str = "failed to sign the push certificate";

/// `check`: the head of the list of submodules with unpushed commits.
pub const UNPUSHED_HEAD: &str =
    "The following submodule paths contain changes that can\nnot be found on any remote:\n";
/// `check`: the end of that list.
pub const UNPUSHED_TAIL: &str = "\nPlease try\n\n\tgit push --recurse-submodules=on-demand\n\nor cd to the path and use\n\n\tgit push\n\nto push them to a remote.\n\n";
/// `fatal:` after that list.
pub const ABORTING: &str = "Aborting.";
/// `on-demand`: before a submodule is pushed.
pub fn pushing_submodule(path: &str) -> String {
    format!("Pushing submodule '{path}'")
}
/// `on-demand`: a submodule push failed.
pub fn unable_to_push_submodule(path: &str) -> String {
    format!("Unable to push submodule '{path}'")
}
/// `fatal:` when submodules could not be pushed.
pub const FAILED_SUBMODULES: &str = "failed to push all needed submodules";
/// `fatal:` for a gitlink naming a tag.
pub fn submodule_entry_is_tag(path: &str, id: &str) -> String {
    format!("submodule entry '{path}' ({id}) is a tag, not a commit")
}
/// `fatal:` when the checks of a submodule failed.
pub fn process_failed(path: &str) -> String {
    format!("process for submodule '{path}' failed")
}

/// A bad `push.recurseSubmodules`.
pub fn bad_push_recurse_submodules(value: &str) -> String {
    format!("bad push.recursesubmodules argument: {value}")
}

/// `warning:` for `only` configured in a submodule pushed on demand.
pub const ONLY_IS_ON_DEMAND: &str =
    "recursing into submodule with push.recurseSubmodules=only; using on-demand instead";

/// A submodule without the remote pushed to.
pub fn remote_not_configured(remote: &str) -> String {
    format!("remote '{remote}' not configured")
}

/// A submodule whose `HEAD` is not on the superproject's branch.
pub const HEAD_MISMATCH: &str = "HEAD does not match the named branch in the superproject";

/// A refspec source that names no ref of a submodule.
pub fn src_must_name_ref(src: &str) -> String {
    format!("src refspec '{src}' must name a ref")
}

/// `error:` when some refs could not be pushed.
pub fn failed_to_push(url: &str) -> String {
    format!("failed to push some refs to '{url}'")
}
