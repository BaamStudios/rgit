// SPDX-License-Identifier: MIT
//! `git remote-http <remote> [<url>]` (`gitremote-helpers(7)`): the remote
//! helper of `http::<url>` (and `https::`, `ftp::`, `ftps::`) URLs. rgit
//! speaks smart HTTP in-process; this helper serves the dumb protocol
//! ([`rgit_fetch::dumb`]) with the `list` and `fetch` commands.
//!
//! Observed with git 2.56: an address without `<scheme>://` fails with
//! `url has no scheme` before any command is read.

use std::io::{BufRead, Read, Write};

use rgit_config::SystemEnv;
use rgit_fetch::dumb::DumbRemote;
use rgit_hash::ObjectId;
use rgit_http::DumbHttp;
use rgit_transport::{IpVersion, Settings};

use crate::commands::http_push;
use crate::prelude::*;
use crate::repo;

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let Some(remote) = argv.get(1) else {
        return Err(Die::Error(
            format!("remote-curl: usage: git {} <remote> [<url>]", argv[0]),
            1,
        ));
    };
    let url = argv.get(2).unwrap_or(remote).clone();
    if url.split_once("://").is_none_or(|(s, _)| s.is_empty()) {
        return Err(Die::Fatal(format!("url has no scheme: {url}")));
    }
    let setup = repo::setup_gently(ctx)?;
    let config = match &setup {
        Some(s) => repo::config(ctx, s),
        None => repo::config_outside_repository(ctx),
    };
    let env = SystemEnv::default();
    let settings = Settings {
        resolver: None,
        env: &env,
        config: &config,
        ip: IpVersion::Any,
        base_env: ctx.child_env(),
        sink: crate::callbacks::stderr_sink(),
        credentials: rgit_transport::credential::CredentialSource::Interactive,
    };
    let fatal = |e: &dyn std::fmt::Display| Die::Fatal(e.to_string());
    let mut session: Option<DumbRemote> = None;
    let mut object_format = false;
    let mut verbose = false;
    let mut dry_run = false;
    let mut force_all = false;
    let mut listed: Vec<(String, ObjectId)> = Vec::new();
    let stdin = std::io::stdin();
    let mut lines = stdin.lock();
    let mut out = rgit_fs::stdio::stdout().lock();
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line).map_err(|e| fatal(&e))? == 0 {
            return Ok(0);
        }
        let cmd = line.trim_end_matches('\n');
        if cmd.is_empty() {
            return Ok(0);
        }
        if cmd == "capabilities" {
            writeln!(out, "stateless-connect\nfetch\noption\npush\nget\nobject-format\n").map_err(|e| fatal(&e))?;
        } else if let Some(opt) = cmd.strip_prefix("option ") {
            let (name, value) = opt.split_once(' ').unwrap_or((opt, ""));
            let reply = match name {
                "verbosity" => {
                    verbose = value.parse::<i32>().unwrap_or(1) > 2;
                    "ok"
                }
                "progress" | "followtags" | "cloning" => "ok",
                "dry-run" => {
                    dry_run = value == "true";
                    "ok"
                }
                "force" => {
                    force_all = value == "true";
                    "ok"
                }
                "object-format" => {
                    object_format = value == "true";
                    "ok"
                }
                _ => "unsupported",
            };
            writeln!(out, "{reply}").map_err(|e| fatal(&e))?;
        } else if cmd == "list" || cmd == "list for-push" {
            let dumb = DumbHttp::connect(&url, &settings).map_err(|e| fatal(&e))?;
            let mut remote = DumbRemote::new(dumb, crate::callbacks::stderr_sink());
            remote.set_verbose(verbose);
            let refs = remote.refs().map_err(|e| fatal(&e))?;
            if object_format {
                writeln!(out, ":object-format {}", remote.object_format().name())
                    .map_err(|e| fatal(&e))?;
            }
            listed = refs
                .iter()
                .filter(|r| r.name.starts_with(b"refs/"))
                .filter_map(|r| Some((String::from_utf8_lossy(&r.name).into_owned(), r.oid?)))
                .collect();
            for r in &refs {
                let Some(oid) = r.oid else { continue };
                let name = String::from_utf8_lossy(&r.name);
                match &r.symref_target {
                    Some(t) => writeln!(out, "@{} {name}", String::from_utf8_lossy(t)),
                    None => writeln!(out, "{} {name}", oid.to_hex()),
                }
                .map_err(|e| fatal(&e))?;
            }
            writeln!(out).map_err(|e| fatal(&e))?;
            session = Some(remote);
        } else if let Some(service) = cmd.strip_prefix("stateless-connect ") {
            return stateless_connect(&url, &settings, service, &mut lines, &mut out);
        } else if let Some(args) = cmd.strip_prefix("get ") {
            // `get <url> <path>`: download a file (a bundle URI).
            let (file_url, path) = args.split_once(' ').unwrap_or((args, ""));
            let failed = || Die::Fatal(crate::messages::dumb_http::download_failed(file_url));
            let data = rgit_http::download(file_url, &settings).map_err(|_| failed())?;
            let tmp = format!("{path}.temp");
            std::fs::write(&tmp, &data).map_err(|_| failed())?;
            std::fs::rename(&tmp, path).map_err(|_| failed())?;
            writeln!(out).map_err(|e| fatal(&e))?;
        } else if cmd.starts_with("push ") {
            let mut specs = Vec::new();
            let mut next = cmd.to_string();
            loop {
                if let Some(rest) = next.strip_prefix("push ") {
                    specs.push(rest.to_string());
                }
                let mut l = String::new();
                if lines.read_line(&mut l).map_err(|e| fatal(&e))? == 0 {
                    break;
                }
                next = l.trim_end_matches('\n').to_string();
                if next.is_empty() {
                    break;
                }
            }
            let Some(setup) = &setup else {
                return Err(Die::Fatal("not a git repository".into()));
            };
            let repo = crate::odb_env::local_repo(setup, config.clone(), crate::callbacks::stderr_sink()).map_err(|e| fatal(&e))?;
            let http = match session.take() {
                Some(r) => r.into_http(),
                None => DumbHttp::connect(&url, &settings).map_err(|e| fatal(&e))?,
            };
            let mut updates = Vec::new();
            for spec in &specs {
                let force = spec.starts_with('+');
                let spec = spec.strip_prefix('+').unwrap_or(spec);
                let (src, dst) = spec.split_once(':').unwrap_or((spec, spec));
                let new = if src.is_empty() {
                    None
                } else {
                    Some(http_push::resolve(&repo, src).ok_or_else(|| {
                        Die::Fatal(format!("src refspec {src} does not match any"))
                    })?)
                };
                updates.push(http_push::Update {
                    new,
                    dst: dst.to_string(),
                    force: force || force_all,
                });
            }
            let mut pusher = http_push::Pusher::new(http, &repo);
            pusher.set_verbose(verbose);
            pusher.set_dry_run(dry_run);
            let results = pusher.push(&updates, &listed).map_err(Die::Fatal)?;
            for (u, r) in updates.iter().zip(results) {
                match r {
                    Ok(()) => writeln!(out, "ok {}", u.dst),
                    Err(e) => writeln!(
                        out,
                        "error {} {}",
                        u.dst,
                        rgit_transport::helper::c_quote(&e)
                    ),
                }
                .map_err(|e| fatal(&e))?;
            }
            writeln!(out).map_err(|e| fatal(&e))?;
        } else if cmd.starts_with("fetch ") {
            let mut wants = Vec::new();
            let mut next = cmd.to_string();
            loop {
                if let Some(rest) = next.strip_prefix("fetch ") {
                    let hex = rest.split(' ').next().unwrap_or("");
                    let oid = ObjectId::from_hex_any(hex.as_bytes()).map_err(|e| fatal(&e))?;
                    wants.push(oid);
                }
                let mut l = String::new();
                if lines.read_line(&mut l).map_err(|e| fatal(&e))? == 0 {
                    break;
                }
                next = l.trim_end_matches('\n').to_string();
                if next.is_empty() {
                    break;
                }
            }
            let Some(setup) = &setup else {
                return Err(Die::Fatal("not a git repository".into()));
            };
            let repo = crate::odb_env::local_repo(setup, config.clone(), crate::callbacks::stderr_sink()).map_err(|e| fatal(&e))?;
            let remote = match session.as_mut() {
                Some(r) => r,
                None => {
                    let dumb = DumbHttp::connect(&url, &settings).map_err(|e| fatal(&e))?;
                    let mut r = DumbRemote::new(dumb, crate::callbacks::stderr_sink());
                    r.set_object_format(repo.hash);
                    session.insert(r)
                }
            };
            remote.set_verbose(verbose);
            let walked = remote.walk(&repo, &wants, false).map_err(|e| fatal(&e))?;
            for k in &walked.keeps {
                writeln!(out, "lock {}", k.display()).map_err(|e| fatal(&e))?;
            }
            writeln!(out).map_err(|e| fatal(&e))?;
        } else {
            return Err(Die::Error(crate::messages::dumb_http::unknown_command(cmd), 1));
        }
        out.flush().map_err(|e| fatal(&e))?;
    }
}

/// `stateless-connect <service>`: protocol v2 over smart HTTP, request by
/// request; each response is followed by a response-end packet. A server
/// that does not speak v2 (or a dumb one) gets `fallback`.
fn stateless_connect(
    url: &str,
    settings: &Settings<'_>,
    service: &str,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> CmdResult {
    use rgit_transport::{ConnectOptions, Service};
    let fatal = |e: &dyn std::fmt::Display| Die::Fatal(e.to_string());
    let service = match service {
        "git-upload-pack" => Service::UploadPack,
        "git-upload-archive" => Service::UploadArchive,
        _ => {
            writeln!(out, "fallback").map_err(|e| fatal(&e))?;
            return Ok(0);
        }
    };
    let Some(mut transport) = rgit_http::transport_for(url, settings).map_err(|e| fatal(&e))?
    else {
        return Err(Die::Fatal(format!("unsupported URL {url}")));
    };
    let mut options = ConnectOptions::new(service);
    options.sink = crate::callbacks::stderr_sink();
    options.protocol_version = rgit_protocol::ProtocolVersion::V2;
    let mut conn = match transport.connect(&options) {
        Ok(c) => c,
        Err(_) if transport.take_dumb().is_some() => {
            writeln!(out, "fallback").map_err(|e| fatal(&e))?;
            out.flush().map_err(|e| fatal(&e))?;
            return Ok(0);
        }
        Err(e) => return Err(fatal(&e)),
    };
    let mut adv = Vec::new();
    if service == Service::UploadPack {
        conn.read_to_end(&mut adv).map_err(|e| fatal(&e))?;
        if !adv.starts_with(b"000eversion 2\n") {
            writeln!(out, "fallback").map_err(|e| fatal(&e))?;
            out.flush().map_err(|e| fatal(&e))?;
            return Ok(0);
        }
    }
    out.write_all(b"\n").map_err(|e| fatal(&e))?;
    out.write_all(&adv).map_err(|e| fatal(&e))?;
    out.flush().map_err(|e| fatal(&e))?;
    loop {
        // One request: packets up to a flush packet.
        let mut request = Vec::new();
        loop {
            let mut head = [0u8; 4];
            match input.read_exact(&mut head) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && request.is_empty() => {
                    return Ok(0);
                }
                Err(e) => return Err(fatal(&e)),
            }
            request.extend_from_slice(&head);
            let len = std::str::from_utf8(&head)
                .ok()
                .and_then(|h| usize::from_str_radix(h, 16).ok())
                .ok_or_else(|| Die::Fatal("bad packet in request".into()))?;
            if len == 0 {
                break;
            }
            if len > 4 {
                let at = request.len();
                request.resize(at + len - 4, 0);
                input
                    .read_exact(&mut request[at..])
                    .map_err(|e| fatal(&e))?;
            }
        }
        conn.write_all(&request).map_err(|e| fatal(&e))?;
        conn.end_request().map_err(|e| fatal(&e))?;
        std::io::copy(&mut conn, out).map_err(|e| fatal(&e))?;
        out.write_all(b"0002").map_err(|e| fatal(&e))?;
        out.flush().map_err(|e| fatal(&e))?;
    }
}
