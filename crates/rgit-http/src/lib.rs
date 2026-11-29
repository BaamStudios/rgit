// SPDX-License-Identifier: MIT
//! Smart HTTP transport client for rgit.
//!
//! A pure Rust stack (decision on issue #162): a small blocking HTTP/1.1
//! and HTTP/2 client on `std::net` with TLS from rustls (ring provider)
//! and trust roots from the operating system (`rustls-native-certs`). No
//! libcurl. HTTP/2 (issue #509) is negotiated via ALPN or an `h2c`
//! upgrade (`http.version`); GSS-Negotiate goes through the system GSS-API
//! library loaded at run time ([`gss`], `http.emptyAuth`).
//!
//! - [`SmartHttp`]: discovery (`GET info/refs?service=...`) and stateless
//!   POSTs to `git-upload-pack` / `git-receive-pack`, with `Git-Protocol`,
//!   gzip request bodies, chunked transfer above `http.postBuffer`,
//!   redirects (`http.followRedirects`) and authentication through a
//!   [`CredentialProvider`].
//! - [`HttpOptions`]: `http.*` and `http.<url>.*` configuration and the
//!   environment overrides (`GIT_SSL_NO_VERIFY`, proxies, ...).
//! - `GIT_TRACE_CURL` / `GIT_CURL_VERBOSE` lines in libcurl's format, with
//!   `GIT_TRACE_REDACT` and `GIT_TRACE_CURL_NO_DATA`.
//!
//! Behaviour follows `Documentation/gitprotocol-http.adoc`,
//! `gitprotocol-v2.adoc` ("HTTP Transport"), `config/http.adoc` and
//! `git.adoc`, and observations of the git 2.56.0 binary against
//! `git http-backend`. A dumb server ([`Discovery::Dumb`]) is read file by
//! file with [`SmartHttp::get_raw`] (the walker lives in `rgit-fetch`);
//! [`HttpTransport`] hands such a session out through
//! [`rgit_transport::Transport::take_dumb`].

pub mod auth;
mod client;
mod cookies;
mod dumb;
mod error;
pub mod gss;
mod h2;
mod hpack;
mod hpack_huffman;
pub mod messages;
mod netrc;
pub mod options;
mod smart;
mod socks;
mod tls;
mod trace;
mod transport;
pub mod url;

pub use auth::{Credential, CredentialProvider};
pub use dumb::{DumbFile, DumbHttp};
pub use error::{Error, Result, Transport};
pub use options::{
    Delegation, EmptyAuth, FollowRedirects, HttpOptions, HttpVersion, ProactiveAuth, Proxy,
    ProxyAuthMethod, ProxyKind, SslVersion,
};
pub use smart::{Advertisement, Discovery, RawReply, RpcBody, RpcResponse, Service, SmartHttp};
pub use transport::{HttpTransport, download, download_stream, target_for, transport_for};
pub use url::{Scheme, Url};
