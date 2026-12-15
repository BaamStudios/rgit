// SPDX-License-Identifier: MIT
//! The facade types that library hosts move into `spawn_blocking` must be
//! `Send` (rgit-cove #67, #69).

fn send<T: Send>() {}

#[test]
fn history_results_and_options_are_send() {
    send::<rgit::CommitRange>();
    send::<rgit::Divergence>();
    send::<rgit::LastCommitOptions>();
    send::<rgit::LastCommits>();
    send::<rgit::LastCommitEntry>();
}
