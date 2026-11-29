// SPDX-License-Identifier: MIT
//! `git remote-http <remote> [<url>]` (`gitremote-helpers(7)`): the remote
//! helper of `http::<url>` (and `https::`, `ftp::`, `ftps::`) URLs. rgit
//! speaks smart HTTP in-process; this helper serves the dumb protocol
//! ([`rgit_fetch::dumb`]) with the `list` and `fetch` commands.
//!
//! Observed with git 2.56: an address without `<scheme>://` fails with
//! `url has no scheme` before any command is read.

use std::io::{BufRead, Write};

use rgit_config::SystemEnv;
use rgit_fetch::LocalRepo;
use rgit_fetch::dumb::DumbRemote;
use rgit_hash::ObjectId;
use rgit_http::DumbHttp;
use rgit_transport::{IpVersion, Settings};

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
        env: &env,
        config: &config,
        ip: IpVersion::Any,
        base_env: ctx.child_env(),
    };
    let fatal = |e: &dyn std::fmt::Display| Die::Fatal(e.to_string());
    let mut session: Option<DumbRemote> = None;
    let mut object_format = false;
    let mut verbose = false;
    let stdin = std::io::stdin();
    let mut lines = stdin.lock();
    let mut out = std::io::stdout().lock();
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
            writeln!(out, "fetch\noption\nobject-format\n").map_err(|e| fatal(&e))?;
        } else if let Some(opt) = cmd.strip_prefix("option ") {
            let (name, value) = opt.split_once(' ').unwrap_or((opt, ""));
            let reply = match name {
                "verbosity" => {
                    verbose = value.parse::<i32>().unwrap_or(1) > 2;
                    "ok"
                }
                "progress" | "followtags" | "cloning" => "ok",
                "object-format" => {
                    object_format = value == "true";
                    "ok"
                }
                _ => "unsupported",
            };
            writeln!(out, "{reply}").map_err(|e| fatal(&e))?;
        } else if cmd == "list" || cmd == "list for-push" {
            let dumb = DumbHttp::connect(&url, &settings).map_err(|e| fatal(&e))?;
            let mut remote = DumbRemote::new(dumb);
            remote.set_verbose(verbose);
            let refs = remote.refs().map_err(|e| fatal(&e))?;
            if object_format {
                writeln!(out, ":object-format {}", remote.object_format().name())
                    .map_err(|e| fatal(&e))?;
            }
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
            let repo = LocalRepo::open(setup, config.clone()).map_err(|e| fatal(&e))?;
            let remote = match session.as_mut() {
                Some(r) => r,
                None => {
                    let dumb = DumbHttp::connect(&url, &settings).map_err(|e| fatal(&e))?;
                    let mut r = DumbRemote::new(dumb);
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
            return Err(Die::Error(format!("remote-curl: unknown command '{cmd}' from git"), 1));
        }
        out.flush().map_err(|e| fatal(&e))?;
    }
}
