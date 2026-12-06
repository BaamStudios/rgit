// SPDX-License-Identifier: MIT
//! The `session-id` capability (`Documentation/gitprotocol-capabilities.adoc`,
//! `transfer.advertiseSID` in `Documentation/config/transfer.adoc`).
//!
//! A server advertises its session id; the client records it as the
//! trace2 value `transfer/server-sid` and, when `transfer.advertiseSID` is
//! set, sends its own session id back in its request. The setting belongs
//! to a connection: [`crate::v0::Client::set_advertise_sid`],
//! [`crate::v2::Client::set_advertise_sid`] and
//! [`crate::push::Request::advertise_sid`].

use rgit_trace::trace2;

use crate::capabilities::{Capabilities, ProtocolVersion};

/// The `session-id=<sid>` capability to request, if the server
/// advertised `session-id` and `advertise` (`transfer.advertiseSID`) is
/// on.
///
/// ```
/// use rgit_protocol::capabilities::Capabilities;
/// let server = Capabilities::parse_v0(b"agent=x session-id=abc");
/// assert_eq!(rgit_protocol::session_id::capability(&server, false), None);
/// assert!(rgit_protocol::session_id::capability(&server, true).is_some());
/// ```
pub fn capability(server: &Capabilities, advertise: bool) -> Option<String> {
    (advertise && server.contains("session-id"))
        .then(|| format!("session-id={}", trace2::session_id()))
}

/// Record the server's session id (trace2 `transfer/server-sid`).
pub fn note_server(server: &Capabilities) {
    if let Some(sid) = server.session_id() {
        trace2::data("transfer", "server-sid", sid, true);
    }
}

/// Record the protocol version the server answered with (trace2
/// `transfer/negotiated-version`).
pub fn note_version(version: ProtocolVersion) {
    let v = match version {
        ProtocolVersion::V0 => "0",
        ProtocolVersion::V1 => "1",
        ProtocolVersion::V2 => "2",
    };
    trace2::data("transfer", "negotiated-version", v, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_only_when_advertised_and_enabled() {
        let with = Capabilities::parse_v0(b"agent=x session-id=abc");
        let without = Capabilities::parse_v0(b"agent=x");
        assert_eq!(capability(&with, false), None);
        assert_eq!(capability(&without, true), None);
        let cap = capability(&with, true).expect("session-id requested");
        let sid = cap.strip_prefix("session-id=").expect("prefix");
        assert!(!sid.is_empty() && !sid.contains(char::is_whitespace));
        // Stable within the process.
        assert_eq!(capability(&with, true), Some(cap));
    }
}
