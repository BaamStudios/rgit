# Connecting without `ssh`: connectors, proxy and TLS roots

A program that embeds the library often has its own way to reach a server:
an SSH client library, a tunnel, a connection pool, or, in tests, a
server in the same process. `fetch`, `pull`, `push`, `clone` and
`ls_remote` take a host-supplied `Connector` for `ssh://` and scp-like
locations (`host:path`, `user@host:path`) so that the library starts no
`ssh` child process and reads no `GIT_SSH*` setting for them
(rgit-cove #268). The HTTP proxy and the TLS roots are options too.

Without these options nothing changes: `ssh://` and scp-like URLs run
`ssh`, HTTP reads `http.*` and the environment of the handle, the
command line has no connector.

## Connector

```rust,no_run
use std::sync::Arc;

use rgit::{ConnectRequest, Connector, Streams};

/// Opens the stream of `git-upload-pack` / `git-receive-pack` on `host`.
struct Tunnel;

impl Connector for Tunnel {
    fn connect(&self, request: &ConnectRequest) -> std::io::Result<Streams> {
        // `request.remote_command()` is what `ssh` would run:
        // `git-upload-pack '/srv/project.git'`.
        let stream = std::net::TcpStream::connect((request.host.as_str(), request.port.unwrap_or(22)))?;
        // ... authenticate as `request.user`, run the command, then:
        Ok(Streams::new(stream.try_clone()?, stream))
    }
}

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
let options = rgit::FetchOptions::new().connector(Arc::new(Tunnel));
repo.fetch("origin", options)?;
# Ok(())
# }
```

A closure `Fn(&ConnectRequest) -> io::Result<Streams>` is a connector too.
`connector(Arc<dyn Connector>)` is on `FetchOptions`, `PushOptions`,
`PullOptions`, `CloneOptions`, `LsRemoteOptions` and
`SubmoduleUpdateOptions`.

The `ConnectRequest` (`#[non_exhaustive]`) tells the connector what `ssh`
would have been given:

| Field | Meaning |
|---|---|
| `host` | the host or address; no user, no brackets of an IPv6 address |
| `user` | the user of `user@host`, if there is one |
| `port` | the port of `ssh://host:port/...`, if there is one |
| `path` | the repository path, as the service receives it (`/srv/p.git` for `ssh://host/srv/p.git`, `srv/p.git` for `host:srv/p.git`) |
| `service` | `RemoteService::UploadPack` (fetch, clone, ls-remote) or `ReceivePack` (push) |
| `program` | the remote program: `git-upload-pack`, or what `--upload-pack` / `remote.<name>.uploadpack` (`receivepack`) says |
| `protocol_version` | 0, 1 or 2: what the client asks for |
| `git_protocol` | the value `ssh` would send as `GIT_PROTOCOL` (`version=2`), `None` for protocol v0 |

`Streams` holds the two halves of the connection: a `Read + Send` for what
the service writes and a `Write + Send` for what it reads. Dropping the
writer is end of file for the service; the library does that when it is
done, when it gives up and for a pack it cannot finish. The call blocks
until the stream can be used.

The service is the server of the other side of the pipe. Over an
in-memory pipe it can be the in-process server of `rgit::serve`:

```rust,no_run
use std::io;

use rgit::serve::{self, Protocol, UploadPackOptions};
use rgit::{Cancel, ConnectRequest, Repository, Streams};

fn pipe() -> (impl io::Read + Send + 'static, impl io::Write + Send + 'static) {
    // Any in-memory pipe: a channel-backed reader and writer.
    # (io::empty(), io::sink())
}

fn open(request: &ConnectRequest) -> io::Result<Streams> {
    let repo = Repository::open(format!("/srv/git/{}", request.path.trim_start_matches('/')))
        .map_err(io::Error::other)?;
    let protocol = Protocol::from_git_protocol(request.git_protocol.as_deref());
    let (client_in, server_out) = pipe();
    let (server_in, client_out) = pipe();
    std::thread::spawn(move || {
        let mut options = UploadPackOptions::default();
        options.protocol = protocol;
        let _ = serve::upload_pack(&repo, &options, server_in, server_out, &Cancel::new());
    });
    Ok(Streams::new(client_in, client_out))
}
```

`crates/rgit-lib/tests/connector.rs` has a complete version for fetch and
push.

### Errors

An error of `connect` is `Error::Network` with a message naming the host
and the reason (`the connector could not connect to 'host': tunnel
down`). A service that ends the stream early is `Error::Network` too (the
remote end hung up). The `Cancel` of the options is checked as for every
transfer: a cancelled transfer is `Error::Cancelled`.

Other URLs (`file://`, local paths, `git://`, HTTP) do not use the
connector. Reading the handle's environment (`GIT_SSH*`) for the `ssh`
settings is not skipped, but nothing from it is used with a connector.

## HTTP proxy and TLS roots

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
let options = rgit::FetchOptions::new()
    .http_proxy("http://user:secret@proxy.example.com:3128")
    .tls_roots("/etc/my-service/ca-bundle.pem");
repo.fetch("origin", options)?;
# Ok(())
# }
```

- `http_proxy(spec)`: the proxy for `http://` and `https://` remotes, in
  the syntax of `http.proxy`. It replaces the proxy of every other source:
  `http_proxy`, `https_proxy`, `all_proxy`, `no_proxy` (and the upper
  case spellings) of the handle's environment, `http.proxy`, the
  URL-specific `http.<url>.proxy` and `remote.<name>.proxy` are not
  consulted. An empty string means no proxy.
- `tls_roots(path)`: a file of PEM certificates the server's certificate
  is verified against. It replaces the roots of every other source: the
  system's roots (and with them `SSL_CERT_FILE` / `SSL_CERT_DIR`),
  `GIT_SSL_CAINFO`, `GIT_SSL_CAPATH`, `http.sslCAInfo` and
  `http.sslCAPath`.

Both are on the same option types as `connector`. They are not
process-wide: two concurrent transfers can use different proxies and
roots. A handle opened with `OpenOptions::isolated()` has no proxy
variables to begin with; the options are for hosts whose handles use
the process environment, or that need a proxy per transfer.

## Pinning the addresses of HTTP(S) connections

```rust,no_run
# fn main() -> rgit::Result<()> {
use std::net::SocketAddr;
let repo = rgit::Repository::open("/srv/checkout")?;
let resolver = rgit::Resolver::new(|host, port| {
    // Look the name up, check every address against the policy, and
    // return the ones that pass: the connection goes to those only.
    let addrs: Vec<SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))?
        .filter(|a| !a.ip().is_loopback())
        .collect();
    Ok(addrs)
});
repo.fetch("origin", rgit::FetchOptions::new().resolver(resolver))?;
# Ok(())
# }
```

`resolver(Resolver)` is on the same option types as `connector`. The
transport asks it for the addresses of `host` and `port` before every TCP
connection it opens: the repository, each redirect target, the proxy and
the downloads of bundle URIs and packfile URIs. It replaces the system
resolver and `http.curloptResolve`. TLS stays on top, so the server name
and the certificate are checked against the host name of the URL. An
error or an empty list is reported as a host that could not be resolved.

## Local repositories in process

`in_process_local(true)` on the options of `fetch`, `clone`, `pull` and
`ls_remote` serves a local path or `file://` URL with `rgit::serve`
on a thread of the same process, through in-memory pipes. No
`git-upload-pack` (or `--upload-pack` / `remote.<name>.uploadpack`
program) is started. Pushes to local paths still run `git-receive-pack`.
The command line is not affected.

## Alternates and pool repositories

`alternates()` lists the directories of `objects/info/alternates`,
`add_alternate(dir)` and `remove_alternate(dir)` edit the file.
`dissociate()` copies what the alternates supply into a pack of the
repository and removes the file, as `git clone --dissociate` does (it
repacks like `git repack -a -d`: objects that no reference reaches go with
the old packs). `move_objects_to_pool(&pool)` is for networks of forks:
every pack and loose object of the repository is hard-linked into the
pool (copied across file systems), the pool becomes an alternate and the
local copies are removed, so forks share one copy. A `Repository` opened
before the change keeps the old alternates; open it again.
