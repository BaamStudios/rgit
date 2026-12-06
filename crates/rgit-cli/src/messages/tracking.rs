// SPDX-License-Identifier: MIT
//! Messages about upstream tracking of new branches (`branch`, `switch`,
//! `checkout`), as printed by the reference git.

pub use rgit_porcelain::messages::tracking::{
    ambiguous_object_name, ambiguous_tracking, not_a_branch, refname_ambiguous, set_up_to_track,
    upstream_does_not_exist,
};

pub const HELP_TRACK: &str = "set branch tracking configuration";
pub const TRACK_ARGH: &str = "(direct|inherit)";
pub const TRACK_EXPECTS: &str = "option `--track' expects \"direct\" or \"inherit\"";

pub fn malformed_auto_setup_rebase() -> String {
    "malformed value for branch.autosetuprebase".to_owned()
}

/// Advice `setUpstreamFailure` (starts with an empty `hint:` line).
pub const HINT_SET_UPSTREAM_FAILURE: &str = "
If you are planning on basing your work on an upstream
branch that already exists at the remote, you may need to
run \"git fetch\" to retrieve it.

If you are planning to push out a new local branch that
will track its remote counterpart, you may want to use
\"git push -u\" to set the upstream config as you push.";

/// The hint after [`ambiguous_tracking`], one line per remote.
pub fn hint_ambiguous_tracking(full: &str, remotes: &[String]) -> String {
    let mut s = format!(
        "hint: There are multiple remotes whose fetch refspecs map to the remote\n\
         hint: tracking ref '{full}':\n"
    );
    for r in remotes {
        s.push_str(&format!("hint:   {r}\n"));
    }
    s.push_str(
        "hint:\n\
         hint: This is typically a configuration error.\n\
         hint:\n\
         hint: To support setting up tracking branches, ensure that\n\
         hint: different remotes' fetch refspecs map into different\n\
         hint: tracking namespaces.\n",
    );
    s
}

pub fn own_upstream(name: &str) -> String {
    format!("not setting branch '{name}' as its own upstream")
}

/// Advice `checkoutAmbiguousRemoteBranchName`: `switch`/`checkout <name>`
/// found `<name>` in several remotes (shown without the "Disable this
/// message" line).
pub fn hint_ambiguous_remote_branch(name: &str, remotes: &[String], command: &str) -> String {
    let mut s = format!("Branch name '{name}' appears in multiple remotes:\n");
    for r in remotes {
        s.push_str(&format!("  {r}\n"));
    }
    s.push_str(&format!(
        "If you meant to check out a remote tracking branch on <remote>,\n\
         you can do so by fully qualifying the name with the --track option:\n\
         \n\
         \x20   git {command} --track <remote>/{name}\n\
         \n\
         If you'd like to always have checkouts of an ambiguous name prefer\n\
         one remote, e.g. the 'origin' remote, consider setting\n\
         checkout.defaultRemote=origin in your config."
    ));
    s
}

pub fn matched_multiple_remotes(name: &str, n: usize) -> String {
    format!("'{name}' matched multiple ({n}) remote tracking branches")
}

pub fn missing_branch_name(create_option: &str) -> String {
    format!("missing branch name; try -{create_option}")
}

/// `switch`/`checkout` with `-t`/`--no-track` but no branch or start point.
pub const TRACK_NEEDS_NAME: &str = "--track needs a branch name";
