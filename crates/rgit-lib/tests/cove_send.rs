// SPDX-License-Identifier: MIT
//! The facade types that library hosts move into `spawn_blocking` must be
//! `Send` (rgit-cove #66-#72, #268).

fn send<T: Send>() {}

#[test]
fn history_results_and_options_are_send() {
    send::<rgit::CommitRange>();
    send::<rgit::Divergence>();
    send::<rgit::LastCommitOptions>();
    send::<rgit::LastCommits>();
    send::<rgit::LastCommitEntry>();
}

#[test]
fn forge_primitive_types_are_send() {
    // rgit-cove #66
    send::<rgit::NewCommit>();
    // rgit-cove #68
    send::<rgit::ArchiveOptions>();
    send::<rgit::ArchiveSummary>();
    send::<rgit::ArchiveFilter>();
    // rgit-cove #70
    send::<rgit::SignedPayload>();
    // rgit-cove #71
    send::<rgit::PickTreeOptions>();
    send::<rgit::PickTree>();
    send::<rgit::ReplayOptions>();
    send::<rgit::ReplaySigner>();
    send::<rgit::ReplayOutcome>();
    // rgit-cove #72
    send::<rgit::TreeApplyOutcome>();
    // rgit-cove #268
    send::<rgit::ConnectRequest>();
    send::<rgit::Streams>();
    send::<std::sync::Arc<dyn rgit::Connector>>();
    // rgit-cove #994
    send::<rgit::Resolver>();
    send::<rgit::PoolMove>();
}

#[test]
fn proc_receive_types_are_send() {
    send::<rgit::serve::ProcReceiveOutcome>();
    send::<rgit::serve::ProcReceiveOk>();
}

#[test]
fn text_diff_types_are_send() {
    send::<rgit::TextDiffOptions>();
    send::<rgit::TextDiff>();
}

#[test]
fn quarantine_and_object_walk_types_are_send() {
    send::<rgit::ListedObject>();
    send::<rgit::LfsPointer>();
    send::<rgit::RevListObjects<'static>>();
    send::<rgit::LfsPointers<'static>>();
    send::<rgit::serve::NewObject>();
    send::<rgit::serve::NewObjects<'static>>();
    send::<rgit::serve::QuarantineView<'static>>();
}
