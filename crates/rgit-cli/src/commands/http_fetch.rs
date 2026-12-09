// SPDX-License-Identifier: MIT
//! `git http-fetch` (`Documentation/git-http-fetch.adoc`): download the
//! objects reachable from a commit of a dumb HTTP repository
//! ([`rgit_fetch::dumb`]), or (`--packfile`) one pack file, which is
//! handed to the `--index-pack-arg` command.
//!
//! Like git's, it is a program of its own: `git http-fetch` runs it as a
//! dashed child (see `crate::DASHED_ONLY`).

use std::io::{BufRead, Seek, SeekFrom, Write};
use std::path::PathBuf;

use rgit_config::SystemEnv;
use rgit_fetch::LocalRepo;
use rgit_fetch::dumb::DumbRemote;
use rgit_hash::ObjectId;
use rgit_http::{DumbFile, DumbHttp, Url};
use rgit_refs::{NoHooks, RefUpdate, Transaction};
use rgit_transport::{IpVersion, Settings};

use crate::prelude::*;
use crate::repo;

const USAGE: &str = crate::messages::dumb_http::HTTP_FETCH_USAGE;

#[derive(Default)]
struct Args {
    verbose: bool,
    recover: bool,
    write_ref: Option<String>,
    stdin: bool,
    packfile: Option<String>,
    index_pack_args: Vec<String>,
    commit: Option<String>,
    url: String,
}

fn usage() -> Die {
    Die::Output(rgit_options::Exit {
        code: 129,
        stdout: String::new(),
        stderr: format!("{USAGE}\n"),
    })
}

fn parse(argv: &[String]) -> Result<Args, Die> {
    let mut a = Args::default();
    let mut i = 1;
    while i < argv.len() && argv[i].starts_with('-') {
        let arg = argv[i].as_str();
        match arg {
            "-a" | "-c" | "-t" | "-d" => {}
            "-v" => a.verbose = true,
            "-w" => {
                i += 1;
                a.write_ref = Some(argv.get(i).ok_or_else(usage)?.clone());
            }
            "-h" => return Err(usage()),
            "--recover" => a.recover = true,
            "--stdin" => a.stdin = true,
            _ => {
                if let Some(v) = arg.strip_prefix("--packfile=") {
                    a.packfile = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--index-pack-arg=") {
                    a.index_pack_args.push(v.to_string());
                }
                // git ignores other options.
            }
        }
        i += 1;
    }
    let rest = &argv[i..];
    let commit_needed = !a.stdin && a.packfile.is_none();
    match (commit_needed, rest) {
        (true, [c, u]) => {
            a.commit = Some(c.clone());
            a.url = u.clone();
        }
        (false, [u]) => a.url = u.clone(),
        _ => return Err(usage()),
    }
    if a.packfile.is_some() && a.index_pack_args.is_empty() {
        return Err(Die::Fatal(
            "the option '--packfile' requires '--index-pack-args'".into(),
        ));
    }
    Ok(a)
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    // A repository first: git checks that before the arguments.
    let Some(setup) = repo::setup_gently(ctx)? else {
        return Err(Die::Fatal("not a git repository".into()));
    };
    let args = parse(argv)?;
    let config = repo::config(ctx, &setup);
    let repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| Die::Fatal(e.to_string()))?;
    let env = SystemEnv::default();
    let settings = Settings {
        env: &env,
        config: &repo.config,
        ip: IpVersion::Any,
        base_env: ctx.child_env(),
        sink: crate::callbacks::stderr_sink(),
        credentials: rgit_transport::credential::CredentialSource::Interactive,
    };
    let http = DumbHttp::connect(&args.url, &settings).map_err(|e| Die::Fatal(e.to_string()))?;
    if let Some(name) = &args.packfile {
        return fetch_single_pack(ctx, &repo, http, &args, name);
    }

    // The targets: `<commit>` or `<commit>[TAB<ref>]` lines.
    let mut targets: Vec<(String, Option<String>)> = Vec::new();
    if args.stdin {
        for line in std::io::stdin().lock().lines() {
            let line = line.map_err(|e| Die::Fatal(e.to_string()))?;
            if line.is_empty() {
                continue;
            }
            match line.split_once('\t') {
                Some((c, r)) => targets.push((c.to_string(), Some(r.to_string()))),
                None => targets.push((line, None)),
            }
        }
    } else if let Some(c) = &args.commit {
        targets.push((c.clone(), args.write_ref.clone()));
    }
    let mut remote = DumbRemote::new(http, crate::callbacks::stderr_sink());
    remote.set_object_format(repo.hash);
    remote.set_verbose(args.verbose);
    let mut wants = Vec::new();
    for (c, _) in &targets {
        wants.push(resolve(&mut remote, &repo, &args.url, c)?);
    }
    let walked = remote.walk(&repo, &wants, args.recover);
    let walked = match walked {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let store = &repo.refs;
    let mut tx = Transaction::new(store);
    for ((_, r), oid) in targets.iter().zip(&wants) {
        if let Some(r) = r {
            let mut u = RefUpdate::update(format!("refs/{r}"), *oid, None);
            u.message = "fetch from http".into();
            tx.push(u).map_err(|e| Die::Fatal(e.to_string()))?;
        }
    }
    let committed = tx.commit(&mut NoHooks);
    for k in &walked.keeps {
        let _ = std::fs::remove_file(k);
    }
    committed.map_err(|e| Die::Fatal(e.to_string()))?;
    Ok(0)
}

/// A commit id, or a file under `<url>/refs/` holding one.
fn resolve(
    remote: &mut DumbRemote,
    repo: &LocalRepo,
    url: &str,
    name: &str,
) -> Result<ObjectId, Die> {
    if let Ok(oid) = ObjectId::from_hex(repo.hash, name.as_bytes()) {
        return Ok(oid);
    }
    let base = Url::parse(url).map_err(|e| Die::Fatal(e.to_string()))?;
    let text = remote
        .get_file(&base.join(&format!("refs/{name}")))
        .map_err(|e| Die::Fatal(e.to_string()))?
        .ok_or_else(|| Die::Fatal(format!("couldn't find {name}")))?;
    ObjectId::from_hex(repo.hash, text.trim_ascii())
        .map_err(|_| Die::Fatal(format!("couldn't find {name}")))
}

/// `--packfile`: download `url` to `objects/pack/pack-<name>.pack.temp`
/// (resuming a partial download) and run the index-pack command on it.
fn fetch_single_pack(
    ctx: &Context,
    repo: &LocalRepo,
    mut http: DumbHttp,
    args: &Args,
    name: &str,
) -> CmdResult {
    let url = Url::parse(&args.url).map_err(|e| Die::Fatal(e.to_string()))?;
    let dir = repo.objects_dir().join("pack");
    std::fs::create_dir_all(&dir).map_err(|e| Die::Fatal(e.to_string()))?;
    let tmp: PathBuf = dir.join(format!("pack-{name}.pack.temp"));
    let fail = |e: &dyn std::fmt::Display| Die::Fatal(e.to_string());
    // The download goes to `pack-<name>.pack.temp`. When that exists (an
    // interrupted download, or one still running in another process), its
    // bytes are copied to a file of this process and the download resumes
    // there, so that two downloads never write the same file.
    let (mut file, private) = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&tmp)
    {
        Ok(f) => (f, None),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let mine = dir.join(format!("pack-{name}.pack.temp.{}", std::process::id()));
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&mine)
                .map_err(|e| fail(&e))?;
            if let Ok(mut old) = std::fs::File::open(&tmp) {
                std::io::copy(&mut old, &mut f).map_err(|e| fail(&e))?;
            }
            (f, Some(mine))
        }
        Err(e) => return Err(fail(&e)),
    };
    let have = file.metadata().map(|m| m.len()).unwrap_or(0);
    let from = (have > 0).then_some(have);
    let result = (|| -> Result<(), Die> {
        match http.get(&url, from).map_err(|e| fail(&e))? {
            DumbFile::Found { mut body, partial } => {
                if !partial {
                    file.set_len(0).map_err(|e| fail(&e))?;
                }
                file.seek(SeekFrom::End(0)).map_err(|e| fail(&e))?;
                std::io::copy(&mut body, &mut file).map_err(|e| fail(&e))?;
            }
            // Complete already.
            DumbFile::RangeNotSatisfiable => {}
            DumbFile::Missing => {
                return Err(Die::Fatal(format!(
                    "Unable to get pack file {}",
                    url.without_credentials()
                )));
            }
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| fail(&e))?;
        Ok(())
    })();
    let cleanup = |private: &Option<PathBuf>| {
        if let Some(p) = private {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(&tmp);
    };
    if let Err(e) = result {
        if let Some(p) = &private {
            let _ = std::fs::remove_file(p);
        }
        return Err(e);
    }
    let input = file;
    let git = rgit_transport::helper::git_program(&ctx.child_env());
    let mut cmd = rgit_fs::spawn::command(git);
    cmd.args(&args.index_pack_args)
        .stdin(input);
    for (k, v) in ctx.child_env() {
        cmd.env(k, v);
    }
    cmd.env("GIT_DIR", &repo.git_dir);
    let status = cmd.status().map_err(|e| fail(&e));
    cleanup(&private);
    let status = status?;
    if !status.success() {
        return Err(Die::Fatal("index-pack failed".into()));
    }
    let _ = rgit_fs::stdio::stdout().flush();
    Ok(0)
}
