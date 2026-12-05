// SPDX-License-Identifier: MIT
//! `git push` (Documentation/git-push.adoc, config/push.adoc): update
//! remote refs over the `receive-pack` protocol v0 and send the objects
//! they need.
//!
//! Implemented: `[<repository> [<refspec>...]]` with remote names and URLs
//! (local paths, `file://`, SSH, smart HTTP), `remote.<name>.push`,
//! `remote.<name>.pushurl`, `push.default` (all modes) and
//! `push.autoSetupRemote`, `-u`, `-f`/`+<refspec>`, `-d`/`:<dst>`,
//! `tag <tag>`, `--all`/`--branches`, `--tags`, `-n`, `-q`, `-v`,
//! `--porcelain`, `--atomic`, `-o`, `--receive-pack`; the status table,
//! hints, exit codes and the update of remote-tracking refs.
//!
//! `--prune` deletes remote refs a pattern refspec covers whose local
//! source is gone; `--follow-tags` (`push.followTags`) adds the annotated
//! tags missing on the remote whose commit is in the pushed history.
//!
//! `--force-with-lease[=<refname>[:<expect>]]` forces refs whose remote
//! value is the expected one and rejects the others as `stale info`;
//! `--force-if-includes` (`push.useForceIfIncludes`) adds the reflog check.
//!
//! A remote group (`remotes.<group>`) pushes to each member in turn.
//!
//! `--signed[=if-asked]` (`push.gpgSign`) sends a signed push certificate.
//!
//! Not yet: `--recurse-submodules`, thin packs and local
//! progress output. The `pre-push` hook runs unless `--no-verify` is given
//! (#76).

use crate::argv::CommandArgs as _;
use std::io::IsTerminal;

use bstr::ByteSlice;

use rgit_config::{ConfigSet, SetRequest, SystemEnv, ValuePattern};
use rgit_hash::ObjectId;
use rgit_odb::ObjectDatabase;
use rgit_protocol::push::{Command, Request};
use rgit_remote::{BranchConfig, Direction, PushDefault, Refspec, RefspecSet, Remote, Remotes};
use rgit_protocol::push::{AdvertisedRef, Advertisement};
use rgit_transport::helper::{Helper, HelperContext, HelperSpec, OptionReply, Target};
use rgit_transport::{ConnectOptions, IpVersion, Service, Settings};

use crate::messages::push as msg;
use crate::prelude::*;
use crate::push::matching::{self, Local};
use crate::push::output::{self, Style, prettify};
use crate::push::send::{self, Outgoing};
use crate::push::submodules::Mode as SubMode;
use crate::push::{Objects, PushRef, Status, check_refs};
use crate::refs_support;
use crate::repo::{self, Mode};

fn fatal(e: impl std::fmt::Display) -> Die {
    Die::Fatal(e.to_string())
}

/// Options that matter after parsing.
struct Flags {
    /// `git send-pack`: no hints, no `failed to push` line.
    send_pack: bool,
    verbose: bool,
    /// The number of `-v` (smart HTTP reports POST sizes above 1).
    verbosity: i32,
    quiet: bool,
    porcelain: bool,
    dry_run: bool,
    force: bool,
    set_upstream: bool,
    atomic: bool,
    progress: bool,
    thin: bool,
    push_options: Vec<String>,
    receive_pack: Option<String>,
    ip: IpVersion,
    verify: bool,
    prune: bool,
    follow_tags: bool,
    /// `--force-with-lease=<refname>[:<expect>]`, in command-line order
    /// (the first entry naming a ref wins).
    leases: Vec<(String, Expect)>,
    /// `--force-with-lease` without a value: every ref not named above.
    lease_all: bool,
    /// `--force-if-includes` / `push.useForceIfIncludes`.
    if_includes: bool,
    /// `--signed` / `push.gpgSign`.
    signed: Signed,
    /// `--recurse-submodules` / `push.recurseSubmodules`.
    recurse: SubMode,
    /// The configured remote pushed to (for the submodules' pushes).
    sub_remote: Option<String>,
    /// The refspecs of the command line (for the submodules' pushes).
    sub_refspecs: Vec<String>,
}

/// Whether to send a push certificate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Signed {
    No,
    Yes,
    IfAsked,
}

impl Signed {
    /// `true`/`false` (git's boolean spellings) or `if-asked`.
    fn parse(value: &str) -> Option<Signed> {
        if value.eq_ignore_ascii_case("if-asked") {
            return Some(Signed::IfAsked);
        }
        rgit_config::value::parse_bool(Some(value.as_bytes()))
            .map(|b| if b { Signed::Yes } else { Signed::No })
    }

    /// `--signed[=<value>]` / `--no-signed` as given (`None`: neither),
    /// else `push.gpgSign` when `use_config` (send-pack only validates it).
    fn resolve(
        cli: Option<Option<String>>,
        config: &ConfigSet,
        use_config: bool,
    ) -> Result<Signed, Die> {
        let configured = match config.get("push.gpgsign") {
            Some(e) => {
                let v = e.value.as_ref().map(|v| v.to_string());
                match v {
                    None => Signed::Yes,
                    Some(v) => Signed::parse(&v)
                        .ok_or_else(|| crate::comment::bad_entry(e, msg::BAD_GPGSIGN))?,
                }
            }
            None => Signed::No,
        };
        match cli {
            None if use_config => Ok(configured),
            None => Ok(Signed::No),
            Some(None) => Ok(Signed::Yes),
            Some(Some(v)) => {
                Signed::parse(&v).ok_or_else(|| Die::Fatal(msg::bad_signed(&v)))
            }
        }
    }
}

/// `--force-with-lease` as given.
#[derive(Default)]
struct LeaseArgs {
    all: bool,
    refs: Vec<(String, Option<String>)>,
}

/// What a lease expects of a remote ref.
#[derive(Clone, Copy)]
enum Expect {
    /// The value of our remote-tracking ref for it (absent: none).
    Tracking,
    /// This value (`None`: the ref must not exist).
    Value(Option<ObjectId>),
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let verbose = Cell::new(0);
    let quiet = Cell::new(0);
    let repo_opt: RefCell<Option<String>> = RefCell::new(None);
    let all = Cell::new(false);
    let mirror = Cell::new(false);
    let delete = Cell::new(false);
    let tags = Cell::new(false);
    let dry_run = Cell::new(0);
    let porcelain = Cell::new(false);
    let force = Cell::new(0);
    let thin = Cell::new(true);
    let receive_pack: RefCell<Option<String>> = RefCell::new(None);
    let set_upstream = Cell::new(false);
    let progress = Cell::new(-1);
    let prune = Cell::new(false);
    let no_verify = Cell::new(false);
    let follow_tags = Cell::new(-1);
    let atomic = Cell::new(false);
    let push_options: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let ipv4 = Cell::new(false);
    let ipv6 = Cell::new(false);
    let leases: RefCell<LeaseArgs> = RefCell::new(LeaseArgs::default());
    let if_includes = Cell::new(-1);
    let signed_arg: RefCell<Option<Option<String>>> = RefCell::new(None);
    let recurse: Cell<Option<SubMode>> = Cell::new(None);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::verbose(&verbose, msg::H_VERBOSE),
            Opt::quiet(&quiet, msg::H_QUIET),
            Opt::string(None, "repo", &repo_opt, "repository", msg::H_REPO),
            Opt::flag(None, "all", &all, msg::H_ALL),
            Opt::alias(None, "branches", "all"),
            Opt::flag(None, "mirror", &mirror, msg::H_MIRROR),
            Opt::flag('d', "delete", &delete, msg::H_DELETE),
            Opt::flag(None, "tags", &tags, msg::H_TAGS),
            Opt::dry_run(&dry_run, msg::H_DRY_RUN),
            Opt::flag(None, "porcelain", &porcelain, msg::H_PORCELAIN),
            Opt::force(&force, msg::H_FORCE),
            Opt::callback(
                None,
                "force-with-lease",
                Some("<refname>:<expect>"),
                msg::H_FORCE_WITH_LEASE,
                |v, unset| {
                    let mut l = leases.borrow_mut();
                    match (unset, v) {
                        (true, _) => *l = LeaseArgs::default(),
                        (false, None) => l.all = true,
                        (false, Some(v)) => l.refs.push(match v.split_once(':') {
                            Some((r, e)) => (r.to_owned(), Some(e.to_owned())),
                            None => (v.to_owned(), None),
                        }),
                    }
                    Ok(())
                },
            )
            .literal_argh()
            .optional(None),
            Opt::bool(None, "force-if-includes", &if_includes, msg::H_FORCE_IF_INCLUDES),
            Opt::callback(
                None,
                "recurse-submodules",
                Some("(check|on-demand|no)"),
                msg::H_RECURSE_SUBMODULES,
                |v, unset| {
                    let m = if unset {
                        SubMode::No
                    } else {
                        crate::push::submodules::parse_cli(v.unwrap_or_default())
                            .map_err(CallbackError::Fatal)?
                    };
                    recurse.set(Some(m));
                    Ok(())
                },
            )
            .literal_argh(),
            Opt::flag(None, "thin", &thin, msg::H_THIN),
            Opt::string(None, "receive-pack", &receive_pack, "receive-pack", msg::H_RECEIVE_PACK),
            Opt::string(None, "exec", &receive_pack, "receive-pack", msg::H_RECEIVE_PACK),
            Opt::flag('u', "set-upstream", &set_upstream, msg::H_SET_UPSTREAM),
            Opt::bool(None, "progress", &progress, msg::H_PROGRESS),
            Opt::flag(None, "prune", &prune, msg::H_PRUNE),
            Opt::flag(None, "no-verify", &no_verify, msg::H_NO_VERIFY).noneg(),
            Opt::callback(None, "verify", None, msg::H_VERIFY, |_, _| {
                no_verify.set(false);
                Ok(())
            })
            .noarg()
            .noneg(),
            Opt::bool(None, "follow-tags", &follow_tags, msg::H_FOLLOW_TAGS),
            Opt::callback(
                None,
                "signed",
                Some("(yes|no|if-asked)"),
                msg::H_SIGNED,
                |v, unset| {
                    *signed_arg.borrow_mut() = Some(match (unset, v) {
                        (true, _) => Some("false".to_owned()),
                        (false, v) => v.map(str::to_owned),
                    });
                    Ok(())
                },
            )
            .literal_argh()
            .optional(None),
            Opt::flag(None, "atomic", &atomic, msg::H_ATOMIC),
            Opt::string_list(
                'o',
                "push-option",
                &push_options,
                "server-specific",
                msg::H_PUSH_OPTION,
            ),
            Opt::flag('4', "ipv4", &ipv4, msg::H_IPV4).noneg(),
            Opt::flag('6', "ipv6", &ipv6, msg::H_IPV6).noneg(),
        ],
    );
    let args = parser.parse(argv)?.args;
    if tags.get() && all.get() {
        return Err(Die::Fatal(msg::TAGS_WITH_ALL.into()));
    }
    if delete.get() && all.get() {
        return Err(Die::Fatal(msg::incompatible("--delete", "--all/--branches")));
    }

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = repo::config(ctx, &setup);
    rgit_protocol::sideband::set_remote_colors(crate::color::remote_colors(&config));
    crate::color::set_sideband_controls(&config, None);
    let advisor = ctx.advisor(&config)?.without_color_ui();
    advisor.check_env().map_err(Die::Fatal)?;
    let hash = setup.format.object_format;
    let odb = repo::odb_with_config(&setup, &config)?;
    let refs = crate::refs::Refs::new(&setup);
    let head = refs.head_target();
    let branch = head
        .as_deref()
        .and_then(|h| h.strip_prefix("refs/heads/"))
        .map(|b| BranchConfig::from_config(&config, &rgit_bstr::to_bytes(b)))
        .transpose()
        .map_err(fatal)?;
    let remotes = Remotes::from_config(&config).map_err(fatal)?;
    for w in remotes.warnings() {
        eprintln!("warning: {w}");
    }

    let (repo_arg, cli_specs): (Option<String>, &[String]) = match args.split_first() {
        Some((r, rest)) => (Some(r.clone()), rest),
        None => (repo_opt.borrow().clone(), &[]),
    };
    let remote_name = match &repo_arg {
        Some(r) => r.clone(),
        None => remotes
            .push_remote_name(
                branch.as_ref().and_then(|b| b.push_remote.as_ref()).map(|r| r.as_ref()),
                branch.as_ref().and_then(|b| b.remote.as_ref()).map(|r| r.as_ref()),
            )
            .to_string(),
    };
    if remote_name.is_empty() {
        return Err(Die::Fatal(msg::bad_repository("")));
    }
    let remote = remotes
        .get(remote_name.as_bytes(), Some(&setup.git_dir))
        .map_err(fatal)?;
    // A remote group (`remotes.<group>`): each member in turn, like
    // `git push <member> ...`; a failing member does not stop the others.
    if let (Some(name), false) = (&repo_arg, remote.is_configured()) {
        if let Some(members) = remote_group(&config, name) {
            if atomic.get() {
                return Err(Die::Fatal(msg::ATOMIC_ONE_REMOTE.into()));
            }
            let pos = argv
                .iter()
                .skip(1)
                .position(|a| a == name)
                .map(|p| p + 1);
            let mut code = 0;
            for m in &members {
                if quiet.get() == 0 {
                    println!("{}", msg::pushing_to(m));
                }
                let mut child = argv.to_vec();
                match pos {
                    Some(p) => child[p] = m.clone(),
                    None => child.push(m.clone()),
                }
                let rc = run(ctx, &child).unwrap_or_else(Die::emit);
                if rc != 0 {
                    eprintln!("error: {}", msg::could_not_push_to(m));
                    code = 1;
                }
            }
            return Ok(code);
        }
    }
    if let (Some(name), false) = (&repo_arg, remote.is_configured()) {
        looks_like_ref(name, &remotes, &setup.git_dir, &advisor)?;
    }
    for w in &remote.warnings {
        eprintln!("warning: {w}");
    }
    // A configured name (`branch.<name>.pushRemote`, `remote.pushDefault`,
    // `branch.<name>.remote`) need not name a remote: it is then a URL.
    // Only the implicit default must be configured.
    let named_in_config = branch
        .as_ref()
        .is_some_and(|b| b.push_remote.is_some() || b.remote.is_some())
        || remotes.push_default().is_some();
    if repo_arg.is_none() && !named_in_config && !remote.is_configured() {
        return Err(Die::Fatal(msg::NO_DESTINATION.into()));
    }

    // The refspecs, by precedence: command line (and --all/--tags),
    // remote.<name>.push, push.default.
    let mut set_up = set_upstream.get();
    let mut specs: Vec<String> = Vec::new();
    let mut i = 0;
    while i < cli_specs.len() {
        let a = &cli_specs[i];
        if a == "tag" {
            let Some(t) = cli_specs.get(i + 1) else {
                return Err(Die::Fatal("tag shorthand without <tag>".into()));
            };
            if delete.get() {
                specs.push(format!(":refs/tags/{t}"));
            } else {
                specs.push(format!("refs/tags/{t}:refs/tags/{t}"));
            }
            i += 2;
            continue;
        }
        if delete.get() && (a.is_empty() || a.contains(':')) {
            return Err(Die::Fatal(msg::DELETE_EMPTY.into()));
        }
        if delete.get() {
            specs.push(format!(":{a}"));
        } else {
            specs.push(a.clone());
        }
        i += 1;
    }
    if delete.get() && specs.is_empty() {
        return Err(Die::Fatal(msg::DELETE_WITHOUT_REFS.into()));
    }
    if all.get() {
        if !specs.is_empty() {
            return Err(Die::Fatal(msg::ALL_WITH_REFSPECS.into()));
        }
        specs.push("refs/heads/*".into());
    }
    if tags.get() {
        specs.push("refs/tags/*".into());
    }
    // `--mirror` (or `remote.<name>.mirror`): every ref, forced, and the
    // remote refs without a local one are deleted.
    let mirror_mode = mirror.get() || (remote.mirror && !all.get() && !tags.get());
    if mirror_mode {
        if all.get() {
            return Err(Die::Fatal(msg::incompatible("--all/--branches", "--mirror")));
        }
        if tags.get() {
            return Err(Die::Fatal(msg::incompatible("--tags", "--mirror")));
        }
        if !specs.is_empty() {
            return Err(Die::Fatal(msg::MIRROR_WITH_REFSPECS.into()));
        }
        specs.push("+refs/*:refs/*".into());
        prune.set(true);
    }
    let from_cli = !specs.is_empty();
    let refspecs = if from_cli {
        let mut set = RefspecSet::default();
        for s in &specs {
            let r = Refspec::parse_with_hash(s, Direction::Push, hash)
                .map_err(|_| Die::Fatal(msg::invalid_refspec(s)))?;
            set.items.push(r);
        }
        set
    } else if !remote.push.is_empty() {
        remote.push.clone()
    } else {
        let auto = config
            .bool("push.autosetupremote")
            .ok()
            .flatten()
            .unwrap_or(false);
        let mode = PushDefault::from_config(&config).map_err(fatal)?;
        let spec = default_refspec(
            mode,
            &remotes,
            &remote_name,
            branch.as_ref(),
            auto,
            &mut set_up,
        )?;
        RefspecSet::parse([spec], Direction::Push).map_err(fatal)?
    };

    let lease_args = leases.take();
    let mut lease_list = Vec::new();
    if !lease_args.refs.is_empty() {
        let revs = refs_support::Revs::new(ctx, &setup)?;
        for (name, expect) in lease_args.refs {
            let expect = match expect {
                None => Expect::Tracking,
                Some(e) if e.is_empty() => Expect::Value(None),
                Some(e) => match revs.resolve(&e) {
                    Some(oid) => Expect::Value(Some(oid)),
                    None => return Err(Die::Error(msg::cannot_parse_expected(&e), 129)),
                },
            };
            lease_list.push((name, expect));
        }
    }
    let flags = Flags {
        send_pack: false,
        leases: lease_list,
        lease_all: lease_args.all,
        if_includes: match if_includes.get() {
            -1 => config
                .bool("push.useforceifincludes")
                .ok()
                .flatten()
                .unwrap_or(false),
            v => v > 0,
        },
        verbose: verbose.get() > 0,
        verbosity: verbose.get(),
        quiet: quiet.get() > 0,
        porcelain: porcelain.get(),
        dry_run: dry_run.get() > 0,
        force: force.get() > 0,
        set_upstream: set_up,
        atomic: atomic.get(),
        progress: match progress.get() {
            -1 => quiet.get() == 0 && std::io::stderr().is_terminal(),
            p => p > 0,
        },
        thin: thin.get(),
        push_options: {
            let configured = configured_push_options(&config)?;
            let cli = push_options.borrow().clone();
            if cli.is_empty() { configured } else { cli }
        },
        receive_pack: receive_pack
            .borrow()
            .clone()
            .or_else(|| remote.receive_pack.as_ref().map(|r| r.to_string())),
        ip: if ipv4.get() {
            IpVersion::V4
        } else if ipv6.get() {
            IpVersion::V6
        } else {
            IpVersion::Any
        },
        verify: !no_verify.get(),
        prune: prune.get(),
        follow_tags: match follow_tags.get() {
            -1 => config
                .bool("push.followtags")
                .ok()
                .flatten()
                .unwrap_or(false),
            v => v > 0,
        },
        signed: Signed::resolve(signed_arg.take(), &config, true)?,
        recurse: crate::push::submodules::effective(recurse.get(), &config)?,
        sub_remote: remote.is_configured().then(|| remote_name.clone()),
        sub_refspecs: cli_specs.to_vec(),
    };
    let by_url = (!remote.is_configured())
        .then(|| remote_by_push_url(&remotes, &remote, &setup.git_dir))
        .flatten();
    let push = Push {
        ctx,
        setup: &setup,
        config: &config,
        advisor: &advisor,
        odb: &odb,
        refs: &refs,
        head: head.as_deref(),
        remote: &remote,
        tracking: if remote.is_configured() {
            Some(&remote)
        } else {
            by_url.as_ref()
        },
        refspecs: &refspecs,
        remote_push: (from_cli && !remote.push.is_empty()).then_some(&remote.push),
        flags: &flags,
    };
    let mut rc = 0;
    for url in &remote.push_url {
        rc = rc.max(push.to_url(&url.to_string())?);
    }
    Ok(rc)
}

/// `git push origin/main`: a repository argument that is no remote, URL or
/// existing path but starts with `<remote>/` of a configured remote is
/// taken for a slip of `git push <remote> <branch>`.
fn looks_like_ref(
    name: &str,
    remotes: &Remotes,
    git_dir: &std::path::Path,
    advisor: &rgit_messages::Advisor,
) -> Result<(), Die> {
    let Some((prefix, rest)) = name.split_once('/') else {
        return Ok(());
    };
    if prefix.is_empty() || rest.is_empty() || prefix.contains(':') || name.contains("://") {
        return Ok(());
    }
    if std::path::Path::new(name).exists() {
        return Ok(());
    }
    let configured = remotes
        .get(prefix.as_bytes(), Some(git_dir))
        .is_ok_and(|r| r.is_configured());
    if !configured {
        return Ok(());
    }
    eprintln!("fatal: {}", msg::not_a_push_target(name));
    advisor
        .advise(Advice::PushRepoLooksLikeRef, &msg::did_you_mean_push(prefix, rest))
        .map_err(Die::Fatal)?;
    Err(Die::Exit(rgit_options::EXIT_FATAL))
}

/// The members of the remote group `remotes.<name>`, if there is one.
/// The one configured remote that pushes to the URL(s) `url_remote` (a
/// URL given as remote) pushes to, after URL rewriting; `None` when no
/// remote or several do.
fn remote_by_push_url(remotes: &Remotes, url_remote: &Remote, git_dir: &std::path::Path) -> Option<Remote> {
    let mut found: Option<Remote> = None;
    for name in remotes.names() {
        let Ok(r) = remotes.get(name, Some(git_dir)) else {
            continue;
        };
        if !r.push_url.iter().any(|u| url_remote.push_url.contains(u)) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(r);
    }
    found
}

fn remote_group(config: &ConfigSet, name: &str) -> Option<Vec<String>> {
    let key = format!("remotes.{name}");
    let mut found = false;
    let mut out = Vec::new();
    for e in config.get_all(key.as_bytes()) {
        found = true;
        if let Some(v) = &e.value {
            out.extend(
                String::from_utf8_lossy(v)
                    .split_ascii_whitespace()
                    .map(str::to_owned),
            );
        }
    }
    found.then_some(out)
}

/// The refspec `push.default` stands for when nothing else says what to
/// push.
fn default_refspec(
    mode: PushDefault,
    remotes: &Remotes,
    remote: &str,
    branch: Option<&BranchConfig>,
    auto_setup: bool,
    set_upstream: &mut bool,
) -> Result<String, Die> {
    if mode == PushDefault::Nothing {
        return Err(Die::Fatal(msg::PUSH_DEFAULT_NOTHING.into()));
    }
    if mode == PushDefault::Matching {
        return Ok(":".into());
    }
    let Some(b) = branch else {
        return Err(Die::Fatal(msg::detached(remote)));
    };
    let name = b.name.to_string();
    let current = format!("refs/heads/{name}:refs/heads/{name}");
    if mode == PushDefault::Current {
        return Ok(current);
    }
    let fetch_remote = remotes.default_remote_name(b.remote.as_ref().map(|r| r.as_ref()));
    let triangular = fetch_remote != remote;
    if triangular {
        return if mode == PushDefault::Upstream {
            Err(Die::Fatal(msg::not_upstream_remote(remote, &name)))
        } else {
            Ok(current)
        };
    }
    if b.merge.is_empty() || b.remote.is_none() {
        if auto_setup {
            *set_upstream = true;
            return Ok(current);
        }
        return Err(Die::Fatal(msg::no_upstream(&name, remote)));
    }
    if b.merge.len() > 1 {
        return Err(Die::Fatal(msg::multiple_upstreams(&name)));
    }
    let merge = b.merge[0].to_string();
    if mode == PushDefault::Simple && merge != format!("refs/heads/{name}") {
        let short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        return Err(Die::Fatal(msg::upstream_mismatch(remote, short)));
    }
    Ok(format!("refs/heads/{name}:{merge}"))
}

/// `--follow-tags`: annotated tags missing on the remote whose commit is
/// in the history being pushed go along.
fn follow_tags(
    list: &mut Vec<PushRef>,
    local_refs: &[(String, ObjectId)],
    remote: &[rgit_protocol::push::AdvertisedRef],
    odb: &ObjectDatabase,
    objects: &Objects<'_>,
) {
    let pushed: Vec<ObjectId> = list.iter().filter_map(|r| r.new).collect();
    if pushed.is_empty() {
        return;
    }
    for (name, oid) in local_refs {
        if !name.starts_with("refs/tags/")
            || objects.kind(oid) != Some(rgit_object::ObjectKind::Tag)
            || remote.iter().any(|r| r.name == *name)
            || list.iter().any(|r| r.dst == *name)
        {
            continue;
        }
        let Some(target) = rgit_fetch::graph::peel(odb, oid) else {
            continue;
        };
        if !pushed
            .iter()
            .any(|tip| rgit_fetch::graph::is_ancestor(odb, &target, tip))
        {
            continue;
        }
        list.push(PushRef {
            dst: name.clone(),
            old: None,
            new: Some(*oid),
            src: Some(name.clone()),
            force: false,
            status: Status::None,
            forced_update: false,
            lease_forced: false,
            remote_msg: None,
        });
    }
}

/// `push.pushOption` (config/push.adoc): the default push options, used
/// when none are given on the command line; an empty value clears the
/// list so far.
fn configured_push_options(config: &ConfigSet) -> Result<Vec<String>, Die> {
    let mut out = Vec::new();
    for e in config.get_all("push.pushoption") {
        match &e.value {
            None => return Err(crate::comment::bad_entry(e, &msg::missing_value("push.pushoption"))),
            Some(v) if v.is_empty() => out.clear(),
            Some(v) => out.push(v.to_string()),
        }
    }
    Ok(out)
}

/// `push.negotiate`: the commits `fetch --negotiate-only` finds in common
/// with the remote from the new values of `commands`. A failure is a
/// warning; the push goes on with what the advertisement says.
fn negotiate_common(ctx: &Context, url: &str, commands: &[Command], hash: rgit_hash::HashKind) -> Vec<ObjectId> {
    let mut args: Vec<String> = vec!["fetch".into(), "--negotiate-only".into()];
    for c in commands.iter().filter(|c| !c.new.is_null()) {
        args.push(format!("--negotiation-restrict={}", c.new));
    }
    if args.len() == 2 {
        return Vec::new();
    }
    args.push(url.to_owned());
    let output = rgit_fs::spawn::self_exe().and_then(|exe| {
        let mut cmd = std::process::Command::new(exe);
        cmd.raw_args(&args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit());
        for (k, v) in ctx.child_env() {
            cmd.env(k, v);
        }
        rgit_trace::trace2::output(
            &mut cmd,
            Default::default(),
            &rgit_trace::trace2::git_argv(&args),
        )
    });
    match output {
        Ok(o) if o.status.success() => o
            .stdout
            .split(|&b| b == b'\n')
            .filter_map(|l| ObjectId::from_hex(hash, l).ok())
            .collect(),
        _ => {
            eprintln!("warning: {}", msg::NEGOTIATION_FAILED);
            Vec::new()
        }
    }
}

/// `scheme://user:pass@host/...` → `scheme://host/...` for messages.
fn anonymize(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

/// The connection of a push through a remote helper without `connect`:
/// there is no pack protocol, everything written is dropped.
struct NoConnection;

impl std::io::Read for NoConnection {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}

impl std::io::Write for NoConnection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl rgit_transport::Connection for NoConnection {
    fn is_stateless(&self) -> bool {
        false
    }

    fn end_request(&mut self) -> rgit_transport::Result<()> {
        Ok(())
    }

    fn split(&mut self) -> (&mut (dyn std::io::Read + Send), &mut dyn rgit_transport::WriteHalf) {
        unreachable!("no pack is sent through a remote helper without connect")
    }

    fn close(self: Box<Self>) -> rgit_transport::Result<()> {
        Ok(())
    }
}

/// Default colour of `color.push.error` and `color.transport.rejected`.
const RED: &str = "\x1b[31m";

struct Push<'a> {
    ctx: &'a Context,
    setup: &'a rgit_repo::Setup,
    config: &'a ConfigSet,
    advisor: &'a rgit_messages::Advisor,
    odb: &'a ObjectDatabase,
    refs: &'a crate::refs::Refs,
    head: Option<&'a str>,
    remote: &'a Remote,
    /// The remote whose remote-tracking refs follow the push: the remote
    /// pushed to, or for a URL the one configured remote pushing to that
    /// URL (none when several do).
    tracking: Option<&'a Remote>,
    refspecs: &'a RefspecSet,
    remote_push: Option<&'a RefspecSet>,
    flags: &'a Flags,
}

impl Push<'_> {
    /// The signed push certificate for `out`'s commands. A failure to sign
    /// is fatal; the connection is dropped without a request.
    fn push_cert(
        &self,
        session: &send::Session,
        out: &Outgoing<'_>,
        nonce: &str,
        pushee: &str,
    ) -> Result<Vec<u8>, Die> {
        use rgit_ident::ident::{IdentConfig, Resolver, Role, Strictness};
        let icfg = IdentConfig::from_config(self.config).map_err(|p| {
            eprint!("{}", p.stderr_text());
            Die::Exit(rgit_options::EXIT_FATAL)
        })?;
        let env = SystemEnv::default();
        // The committer identity, stamped with the current time (git
        // ignores GIT_COMMITTER_DATE here).
        let (name, email) = Resolver::new(&icfg, &env)
            .name_email(Role::Committer, Strictness::Strict)
            .map_err(|e| {
                eprint!("{}", e.stderr_text());
                Die::Exit(rgit_options::EXIT_FATAL)
            })?;
        let (time, tz) = rgit_ident::ident::now();
        let pusher = rgit_ident::ident::Ident {
            name,
            email,
            time,
            tz,
        };
        let options: &[String] = if session.adv.caps.contains("push-options") {
            &out.request.push_options
        } else {
            &[]
        };
        let mut cert = rgit_protocol::push::push_cert_payload(
            &pusher.to_bstring(),
            pushee,
            nonce,
            options,
            &out.commands,
        );
        let settings = crate::signing::Settings::from_config(self.config)?;
        let ident = String::from_utf8_lossy(&pusher.name_email()).into_owned();
        let signed = crate::signing::signing_key(&settings, &crate::signing::Sign::Default, &ident)
            .and_then(|k| crate::signing::sign_buffer(&settings, &cert, &k));
        match signed {
            Ok(sig) => cert.extend_from_slice(&sig),
            Err(crate::signing::SignError::Die(d)) => return Err(d),
            Err(crate::signing::SignError::Failed) => {
                eprintln!("fatal: {}", msg::FAILED_TO_SIGN_CERT);
                return Err(Die::Exit(rgit_options::EXIT_FATAL));
            }
        }
        Ok(cert)
    }

    /// The refs of a remote helper (`list for-push`) as an advertisement;
    /// unknown values (`?`) are the null id. An exporting helper needs
    /// `refspec`. A helper that can neither `push` nor `export` is still
    /// asked for its refs (a plain `list`, as git sends it); the push
    /// then fails in [`Self::helper_send`].
    fn helper_advertisement(&self, h: &mut Helper) -> Result<Advertisement, Die> {
        let f = self.flags;
        let caps = h.capabilities().clone();
        if !caps.push && (caps.export || caps.import) && caps.refspecs.is_empty() {
            eprintln!("warning: {}", rgit_fetch::messages::HELPER_NEEDS_REFSPEC);
        }
        let verbosity = if f.quiet { 0 } else { 1 + f.verbosity };
        h.standard_options(f.progress, verbosity).map_err(fatal)?;
        // An exporting helper gets a plain `list` (as git sends it).
        let listed = h.list(caps.push).map_err(fatal)?;
        if !caps.push && caps.export && caps.refspecs.is_empty() {
            return Err(Die::Fatal(msg::EXPORT_NEEDS_REFSPEC.into()));
        }
        let null = ObjectId::null(self.setup.format.object_format);
        let refs = rgit_fetch::helper_refs(&listed)
            .into_iter()
            .map(|r| AdvertisedRef {
                name: rgit_bstr::from_bytes(&r.name).into_owned(),
                oid: r.oid.unwrap_or(null),
            })
            .collect();
        Ok(Advertisement {
            refs,
            ..Advertisement::default()
        })
    }

    /// Send the pending updates of `list` through a remote helper (`push`,
    /// else `export` through `git fast-export`) and set their status from
    /// its answer. `false` when the helper failed (git then only reports
    /// the failed push).
    fn helper_send(
        &self,
        mut h: Helper,
        list: &mut [PushRef],
        listed: &[AdvertisedRef],
    ) -> Result<bool, Die> {
        let f = self.flags;
        let caps = h.capabilities().clone();
        let name = h.spec().name.clone();
        if !list.iter().any(|r| r.status == Status::None) {
            let _ = h.disconnect();
            return Ok(true);
        }
        if f.dry_run && h.set_option("dry-run", "true").map_err(fatal)? != OptionReply::Ok {
            return Err(Die::Fatal(msg::helper_no_dry_run(&name)));
        }
        if f.force {
            h.set_option("force", "true").map_err(fatal)?;
        }
        if f.atomic && h.set_option("atomic", "true").map_err(fatal)? != OptionReply::Ok {
            return Err(Die::Fatal(msg::helper_no_atomic(&name)));
        }
        for o in &f.push_options {
            if h.set_option("push-option", o).map_err(fatal)? != OptionReply::Ok {
                return Err(Die::Fatal(msg::helper_no_push_option(&name)));
            }
        }
        // The value the helper's private ref holds is the old value as far
        // as rgit knows.
        let private_value = |dst: &str| caps.private_ref(dst).and_then(|p| self.refs.resolve(&p));
        let pending: Vec<usize> = (0..list.len())
            .filter(|&i| list[i].status == Status::None)
            .collect();
        let result = if caps.push {
            let commands: Vec<(bool, String, String)> = pending
                .iter()
                .map(|&i| {
                    let r = &list[i];
                    let src = match r.new {
                        Some(_) => r.src.clone().unwrap_or_default(),
                        None => String::new(),
                    };
                    (r.force && !r.lease_forced, src, r.dst.clone())
                })
                .collect();
            h.push(&commands)
        } else {
            let mut args: Vec<String> = Vec::new();
            for r in listed {
                if let Some(p) = caps.private_ref(&r.name) {
                    if self.refs.resolve(&p).is_some() && !args.contains(&format!("^{p}")) {
                        args.push(format!("^{p}"));
                    }
                }
            }
            for &i in &pending {
                let r = &mut list[i];
                if r.old.is_none() {
                    r.old = private_value(&r.dst);
                }
                // A deletion is the refspec `:<dst>` without a ref to export.
                if r.new.is_none() {
                    args.push("--refspec".into());
                    args.push(format!(":{}", r.dst));
                    continue;
                }
                let Some(src) = r.src.clone() else {
                    continue;
                };
                let src_ref = match (src.as_str(), self.head) {
                    ("HEAD", Some(head)) => head.to_owned(),
                    _ => src.clone(),
                };
                if src_ref != r.dst {
                    args.push("--refspec".into());
                    args.push(format!("{src_ref}:{}", r.dst));
                }
                args.push(src);
            }
            h.export(&args)
        };
        let statuses = match result {
            Ok(s) => s,
            Err(e) => {
                if let rgit_transport::Error::Other(m) = &e {
                    if m.as_str() != rgit_transport::messages::helper_aborted(&name) {
                        eprintln!("fatal: {m}");
                        return Err(Die::Exit(rgit_options::EXIT_FATAL));
                    }
                }
                return Ok(false);
            }
        };
        let store = refs_support::ref_store(self.setup, self.config);
        let objects = refs_support::Objects::open(self.setup);
        let mut hooks = refs_support::UpdateHooks::new(self.setup, self.config, &objects);
        let hash = self.setup.format.object_format;
        for &i in &pending {
            let r = &mut list[i];
            match statuses.iter().find(|s| s.name == r.dst) {
                None if caps.push => r.status = Status::RemoteFailure,
                // Nothing to export for it: the helper has it already.
                None => r.status = Status::UpToDate,
                Some(s) => match s.error.as_deref() {
                    None => r.status = Status::Ok,
                    Some("non-fast forward") => r.status = Status::RejectNonFf,
                    Some("already exists") => r.status = Status::RejectAlreadyExists,
                    Some("fetch first") => r.status = Status::RejectFetchFirst,
                    Some("needs force") => r.status = Status::RejectNeedsForce,
                    Some("stale info") => r.status = Status::RejectStale,
                    Some("forced update") => {
                        r.status = Status::Ok;
                        r.forced_update = true;
                    }
                    Some(why) => {
                        r.status = Status::RemoteReject;
                        r.remote_msg = (!why.is_empty()).then(|| why.to_owned());
                    }
                },
            }
            // The private ref follows a successful push.
            if r.status != Status::Ok || f.dry_run || caps.no_private_update || caps.refspecs.is_empty() {
                continue;
            }
            let Some(private) = caps.private_ref(&r.dst) else {
                continue;
            };
            let update = match r.new {
                Some(new) => rgit_refs::RefUpdate::update(&private, new, None),
                None => rgit_refs::RefUpdate::delete(&private, hash, None),
            }
            .message(msg::REFLOG_MESSAGE);
            let mut tx = rgit_refs::Transaction::new(&store);
            if let Err(e) = tx.push(update).and_then(|()| tx.commit(&mut hooks)) {
                eprintln!("error: {e}");
            }
        }
        let _ = h.disconnect();
        Ok(true)
    }

    /// `error: failed to push some refs to '<url>'`, in the colour of
    /// `color.push.error` (default red) when `color.push` says so. Like
    /// git, the reset follows the newline.
    fn failed_to_push(&self, display: &str) {
        let line = format!("error: {}\n", msg::failed_to_push(display));
        if crate::color::want_stderr(self.config, "color.push") {
            let c = crate::color::slot_or(self.config, "color.push.error", RED);
            eprint!("{c}{line}{}", crate::color::RESET);
        } else {
            eprint!("{line}");
        }
    }

    /// Push advice is shown without the "Disable this message" line.
    fn hint(&self, advice: Advice, text: &str) -> Result<(), Die> {
        self.advisor
            .advise_without_footer(advice, text)
            .map_err(Die::Fatal)
    }

    fn to_url(&self, url: &str) -> Result<i32, Die> {
        let f = self.flags;
        let hash = self.setup.format.object_format;
        let display = anonymize(url);
        if f.verbose && !f.send_pack {
            eprintln!("{}", msg::pushing_to(&display));
        }
        // Match.
        let objects = Objects {
            odb: self.odb,
            hash,
        };
        let mut local_refs = Vec::new();
        if let Some(h) = self.refs.resolve("HEAD") {
            local_refs.push(("HEAD".to_string(), h));
        }
        local_refs.extend(self.refs.list("refs/"));
        let revs = refs_support::Revs::new(self.ctx, self.setup)?;
        let resolve = |s: &str| revs.resolve(s);
        let kind = |id: &ObjectId| objects.kind(id);
        let upstream = |branch: &str| {
            let short = branch.strip_prefix("refs/heads/")?;
            let bc = BranchConfig::from_config(self.config, &rgit_bstr::to_bytes(short)).ok()?;
            bc.merge.first().map(|m| rgit_bstr::from_bytes(m).into_owned())
        };
        let upstream_mode = PushDefault::from_config(self.config).ok() == Some(PushDefault::Upstream);
        let local = Local {
            refs: &local_refs,
            head: self.head,
            resolve: &resolve,
            kind: &kind,
            upstream: upstream_mode.then_some(&upstream as &matching::Upstream<'_>),
        };
        // Sources that name nothing (or more than one ref) are reported
        // before the remote is contacted, like git.
        if !f.send_pack {
            let (_, errors) = matching::match_refs(&local, &[], self.refspecs, self.remote_push, false, false);
            let bad: Vec<_> = errors
                .iter()
                .filter(|e| e.error.starts_with("src refspec "))
                .collect();
            if !bad.is_empty() {
                for e in bad {
                    eprintln!("error: {}", e.error);
                }
                self.failed_to_push(&display);
                return Ok(1);
            }
        }
        let env = SystemEnv::default();
        let settings = Settings {
            env: &env,
            config: self.config,
            ip: f.ip,
            base_env: self.ctx.child_env(),
            sink: crate::callbacks::stderr_sink(),
            credentials: rgit_transport::credential::CredentialSource::Interactive,
        };
        let vcs = self.remote.vcs.as_ref().map(|v| v.to_str_lossy().into_owned());
        let helper_ctx = HelperContext {
            remote: self
                .remote
                .is_configured()
                .then(|| self.remote.name.to_str_lossy().into_owned()),
            vcs,
            git_dir: Some(self.setup.git_dir.clone()),
            sink: crate::callbacks::stderr_sink(),
        };
        if helper_ctx.vcs.is_some() || rgit_transport::helper::spec_for(url, &helper_ctx).is_some()
        {
            let protocol = helper_ctx
                .vcs
                .clone()
                .unwrap_or_else(|| rgit_fetch::protocol_name(url));
            rgit_remote::check_allowed(protocol.as_bytes(), self.config, &env).map_err(fatal)?;
        }
        // A remote helper without `connect` is driven with `list for-push`
        // and `push`/`export` instead of the pack protocol.
        let mut helper: Option<Helper> = None;
        let mut transport = match rgit_http::target_for(url, &settings, &helper_ctx).map_err(fatal)? {
            Some(Target::Transport(t)) => Some(t),
            Some(Target::Helper(h)) => {
                helper = Some(*h);
                None
            }
            None => return Err(Die::Fatal(msg::transport_not_supported(url))),
        };
        rgit_remote::check_allowed(
            rgit_fetch::protocol_name(url).as_bytes(),
            self.config,
            &env,
        )
        .map_err(fatal)?;
        let mut opts = ConnectOptions::new(Service::ReceivePack);
        opts.sink = crate::callbacks::stderr_sink();
        opts.program = f.receive_pack.clone();
        // There is no protocol v2 push: asking for 2 asks for nothing.
        opts.protocol_version = match rgit_fetch::protocol_version(self.config, &env)
            .map_err(fatal)?
        {
            rgit_protocol::ProtocolVersion::V1 => rgit_protocol::ProtocolVersion::V1,
            _ => rgit_protocol::ProtocolVersion::V0,
        };
        opts.trace_name = Some("push".into());
        opts.verbosity = f.verbosity;
        rgit_protocol::session_id::set_advertise(
            self.config
                .bool("transfer.advertiseSID")
                .ok()
                .flatten()
                .unwrap_or(false),
        );
        let mut connected = None;
        if helper.is_none() {
            if let Some(t) = transport.as_mut() {
                match t.connect(&opts) {
                    Ok(c) => connected = Some(c),
                    Err(e) => {
                        if t.take_dumb().is_none() {
                            return Err(fatal(e));
                        }
                        // A dumb server: the push goes through WebDAV, by
                        // `remote-http` as with git.
                        let spec = HelperSpec {
                            name: url
                                .split("://")
                                .next()
                                .unwrap_or("http")
                                .to_ascii_lowercase(),
                            remote: helper_ctx.remote.clone().unwrap_or_else(|| url.to_string()),
                            url: url.to_string(),
                        };
                        helper = Some(
                            Helper::start(spec, &helper_ctx, &settings.base_env).map_err(fatal)?,
                        );
                    }
                }
            }
        }
        let mut session = match (&mut helper, connected) {
            (Some(h), _) => send::Session {
                conn: Box::new(NoConnection),
                adv: self.helper_advertisement(h)?,
            },
            (None, Some(conn)) => {
                send::start(conn, hash).map_err(|e| Die::Fatal(send::advertisement_error(&e)))?
            }
            (None, None) => return Err(Die::Fatal(msg::transport_not_supported(url))),
        };
        // Printed before the connection is dropped (the server then
        // reports the hang-up), like git.
        // A helper is asked with `option atomic` / `option push-option`.
        if f.atomic && helper.is_none() && !session.adv.caps.contains("atomic") {
            eprintln!("fatal: {}", msg::NO_ATOMIC);
            return Err(Die::Exit(rgit_options::EXIT_FATAL));
        }
        if !f.push_options.is_empty()
            && helper.is_none()
            && !session.adv.caps.contains("push-options")
        {
            eprintln!("fatal: {}", msg::NO_PUSH_OPTIONS);
            return Err(Die::Exit(rgit_options::EXIT_FATAL));
        }

        let (mut list, mut errors) = matching::match_refs(
            &local,
            &session.adv.refs,
            self.refspecs,
            self.remote_push,
            f.force,
            f.prune,
        );
        // A helper's unknown values (`?`): the ref is taken as new, the
        // helper decides.
        if helper.is_some() {
            let null = ObjectId::null(hash);
            for r in list.iter_mut().filter(|r| r.old == Some(null)) {
                r.old = None;
            }
        }
        // send-pack leaves several updates of one ref to the server.
        if f.send_pack {
            errors.retain(|e| !list.iter().any(|r| e.error == msg::dst_multiple_src(&r.dst)));
        }
        if f.follow_tags {
            follow_tags(&mut list, &local_refs, &session.adv.refs, self.odb, &objects);
        }
        if !errors.is_empty() {
            for e in &errors {
                eprintln!("error: {}", e.error);
                if let Some(h) = &e.hint {
                    self.hint(Advice::PushUnqualifiedRefname, h)?;
                }
            }
            send::finish_empty(session);
            if f.send_pack {
                eprintln!("fatal: {}", msg::REMOTE_HUNG_UP);
                return Ok(255);
            }
            self.failed_to_push(&display);
            return Ok(1);
        }
        // `:` (matching) that matches nothing fails only when the remote
        // has no refs at all, as git does; a remote with refs (only other
        // branches, only tags, or a branch excluded by a negative refspec)
        // is "Everything up-to-date".
        if list.is_empty()
            && !f.send_pack
            && self.refspecs.positive().next().is_some()
            && self.refspecs.positive().all(|s| s.matching)
            && session.adv.refs.is_empty()
        {
            eprintln!("{}", msg::NO_REFS_IN_COMMON);
            send::finish_empty(session);
            self.failed_to_push(&display);
            return Ok(1);
        }
        // The nonce the server asks to be signed (`push-cert=<nonce>`).
        let nonce = match (f.signed, session.adv.caps.value("push-cert")) {
            (Signed::No, _) => None,
            (_, Some(n)) => Some(n.to_owned()),
            (Signed::Yes, None) => {
                // Before the connection is dropped (the server then
                // reports the hang-up), like git.
                eprintln!("fatal: {}", msg::NO_SIGNED);
                return Err(Die::Exit(rgit_options::EXIT_FATAL));
            }
            (Signed::IfAsked, None) => {
                eprintln!("warning: {}", msg::NO_SIGNED_IF_ASKED);
                None
            }
        };

        // `push.negotiate`: find more common commits with a
        // `fetch --negotiate-only` child.
        let negotiate = match self.config.bool("push.negotiate") {
            Ok(v) => v.unwrap_or(false),
            Err(e) => {
                eprintln!("fatal: {e}");
                return Err(Die::Exit(rgit_options::EXIT_FATAL));
            }
        };

        self.apply_leases(&mut list);
        check_refs(&mut list, &objects);
        if f.atomic {
            if let Some(bad) = list.iter().find(|r| r.status.is_error()) {
                eprintln!(
                    "error: {}",
                    msg::atomic_failed(&bad.dst, bad.status.code())
                );
                for r in list.iter_mut().filter(|r| r.status == Status::None) {
                    r.status = Status::AtomicFailed;
                }
            }
        }

        // Submodules first (`--recurse-submodules`).
        if f.recurse != SubMode::No {
            // Like git: every pushed value (up to date or not) against the
            // remote-tracking refs of a configured remote.
            let new: Vec<ObjectId> = list.iter().filter_map(|r| r.new).collect();
            let remote_has: Vec<ObjectId> = match &f.sub_remote {
                Some(name) => self
                    .refs
                    .list(&format!("refs/remotes/{name}/"))
                    .into_iter()
                    .map(|(_, id)| id)
                    .collect(),
                None => Vec::new(),
            };
            let repo = crate::repository::Repo::open(self.ctx, Mode::Required)?;
            let req = crate::push::submodules::Request {
                mode: f.recurse,
                dry_run: f.dry_run,
                remote: f.sub_remote.as_deref(),
                refspecs: &f.sub_refspecs,
                head: self.head,
                push_options: &f.push_options,
            };
            match crate::push::submodules::run(&repo, &req, &new, &remote_has) {
                Ok(true) => {}
                // `only`: the superproject is left as it is.
                Ok(false) => {
                    send::finish_empty(session);
                    if !f.quiet && !f.porcelain {
                        eprintln!("{}", msg::EVERYTHING_UP_TO_DATE);
                    }
                    return Ok(0);
                }
                // Dropped without a request after the message: the server
                // reports the hang-up, like git.
                Err(Die::Fatal(m)) => {
                    eprintln!("fatal: {m}");
                    drop(session);
                    return Err(Die::Exit(rgit_options::EXIT_FATAL));
                }
                Err(e) => return Err(e),
            }
        }

        let null = ObjectId::null(hash);
        if f.verify && !self.pre_push(url, &list, null)? {
            self.failed_to_push(&display);
            send::finish_empty(session);
            return Ok(1);
        }

        // Send.
        let commands: Vec<Command> = list
            .iter()
            .filter(|r| r.status == Status::None)
            .map(|r| Command {
                old: r.old.unwrap_or(null),
                new: r.new.unwrap_or(null),
                name: r.dst.clone(),
            })
            .collect();
        let mut transport_failed = false;
        if let Some(h) = helper {
            let listed = session.adv.refs.clone();
            send::finish_empty(session);
            // Neither `push` nor `export`: nothing can be sent, not even
            // when everything is up to date; git only reports the failed
            // push (before it lets the helper go).
            let caps = h.capabilities();
            if !caps.push && !caps.export {
                self.failed_to_push(&display);
                let _ = h.disconnect();
                return Ok(1);
            }
            if !self.helper_send(h, &mut list, &listed)? {
                self.failed_to_push(&display);
                return Ok(1);
            }
        } else if f.dry_run || commands.is_empty() {
            for r in list.iter_mut().filter(|r| r.status == Status::None) {
                r.status = Status::Ok;
            }
            transport_failed = !send::finish_empty(session);
        } else {
            let request = Request {
                quiet: !f.progress,
                atomic: f.atomic,
                push_options: f.push_options.clone(),
                push_options_requested: false,
            };
            let mut out = Outgoing {
                commands,
                request,
                odb: self.odb,
                hash,
                objects: Vec::new(),
                shallow: rgit_fetch::shallow::read(
                    &rgit_fetch::shallow::file_for(&self.setup.common_dir),
                    hash,
                ),
                bases: Vec::new(),
                thin: f.thin,
                pack: crate::commands::pack_objects::config_options(self.config)?,
                progress: f.progress,
                use_bitmaps: !matches!(self.config.bool("push.usebitmaps"), Ok(Some(false))),
                cert: None,
            };
            if let Some(nonce) = &nonce {
                out.cert = Some(self.push_cert(&session, &out, nonce, &display)?);
            }
            if negotiate {
                let common = negotiate_common(self.ctx, url, &out.commands, hash);
                session.adv.haves.extend(common);
            }
            (out.objects, out.bases) = match send::pack_objects(&out, &session.adv) {
                Ok(o) => o,
                Err(e) => {
                    send::finish_empty(session);
                    return Err(Die::Fatal(e));
                }
            };
            // `pack.usePathWalk`, as git's pack-objects child reads it.
            if !out.objects.is_empty() && crate::commands::pack_objects::use_path_walk(self.config)
            {
                match crate::commands::pack_objects::path_groups(
                    self.odb,
                    hash,
                    &out.objects,
                    &out.bases,
                ) {
                    Ok(g) => out.pack.path_groups = Some(g),
                    Err(e) => {
                        send::finish_empty(session);
                        return Err(e);
                    }
                }
            }
            let result = send::exchange(&mut session, &out);
            // A server that exits with an error after its report fails
            // the push as a whole (the report still stands), like git.
            transport_failed = session.conn.close().is_err() && result.is_ok();
            match result {
                Ok(Some(report)) => {
                    if let Some(e) = &report.unpack_error {
                        eprintln!("error: remote unpack failed: {e}");
                    }
                    apply_report(&mut list, &report.refs);
                }
                Ok(None) => {
                    for r in list.iter_mut().filter(|r| r.status == Status::None) {
                        r.status = Status::Ok;
                    }
                }
                Err(e) => {
                    eprintln!("fatal: {e}");
                    for r in list.iter_mut().filter(|r| r.status == Status::None) {
                        r.status = Status::RemoteFailure;
                    }
                }
            }
        }

        // Report.
        let abbrev = |id: &ObjectId| objects.abbrev(id);
        let rejected = crate::color::want_stderr(self.config, "color.transport").then(|| {
            (
                crate::color::slot_or(self.config, "color.transport.rejected", RED),
                crate::color::slot_or(self.config, "color.transport.reset", crate::color::RESET),
            )
        });
        let style = Style {
            url: &display,
            verbose: f.verbose,
            quiet: f.quiet,
            porcelain: f.porcelain,
            abbrev: &abbrev,
            rejected,
            done: !transport_failed,
        };
        let failed = output::print(&list, &style) || transport_failed;
        if !f.dry_run {
            self.update_tracking(&list)?;
        }
        if !failed
            && !f.porcelain
            && !f.quiet
            && list.iter().all(|r| r.status == Status::UpToDate)
        {
            eprintln!("{}", msg::EVERYTHING_UP_TO_DATE);
        }
        if f.set_upstream {
            self.set_upstreams(&list)?;
        }
        if failed {
            if !f.send_pack {
                self.failed_to_push(&display);
                self.rejection_hints(&list)?;
            }
            return Ok(1);
        }
        Ok(0)
    }

    /// The `pre-push` hook (githooks(5)): the remote's name (the URL for
    /// a remote given as a URL) and URL as arguments, one line per ref to
    /// be updated on its input. False when it refuses the push.
    fn pre_push(&self, url: &str, list: &[PushRef], null: ObjectId) -> Result<bool, Die> {
        let hooks = crate::hooks::for_repo(self.ctx, self.setup, self.config)?;
        let mut input = String::new();
        for r in list.iter().filter(|r| r.status == Status::None) {
            let src = match (&r.new, &r.src) {
                (None, _) => "(delete)",
                (Some(_), Some(s)) => s.as_str(),
                (Some(_), None) => r.dst.as_str(),
            };
            input.push_str(&format!(
                "{src} {} {} {}\n",
                r.new.unwrap_or(null).to_hex(),
                r.dst,
                r.old.unwrap_or(null).to_hex()
            ));
        }
        let name = if self.remote.is_configured() {
            self.remote.name.to_string()
        } else {
            url.to_owned()
        };
        let mut opts = rgit_hook::RunOptions::with_args([name, url.to_owned()])
            .stdin(rgit_hook::Input::Data(input.as_bytes()));
        opts.separate_stdout = true;
        Ok(crate::hooks::run(&hooks, "pre-push", &opts)?.ok())
    }

    /// `--force-with-lease`: a ref under a lease is forced when the server
    /// still has the expected value and rejected as stale otherwise;
    /// `--force-if-includes` also wants the remote-tracking tip a lease
    /// takes as expectation to be part of the local ref's history or of
    /// its reflog. `--force` and `+<refspec>` override leases, and refs
    /// that are up to date stay so.
    fn apply_leases(&self, list: &mut [PushRef]) {
        let f = self.flags;
        if f.leases.is_empty() && !f.lease_all {
            return;
        }
        for r in list.iter_mut() {
            if r.status != Status::None || (r.old.is_some() && r.old == r.new) {
                continue;
            }
            let named = f.leases.iter().find(|(name, _)| {
                !name.is_empty()
                    && rgit_remote::refspec::refname_match(name.as_bytes(), r.dst.as_bytes())
            });
            let expect = match named {
                Some((_, e)) => *e,
                None if f.lease_all => Expect::Tracking,
                None => continue,
            };
            // Forcing a ref under a lease is reported as a forced update
            // even when it fast-forwards.
            if r.force {
                r.forced_update = true;
                continue;
            }
            let (expected, tracking) = match expect {
                Expect::Value(v) => (v, false),
                Expect::Tracking => (self.tracking_value(&r.dst), true),
            };
            if r.old != expected {
                r.status = Status::RejectStale;
                continue;
            }
            if tracking && f.if_includes {
                if let (Some(tip), Some(new)) = (expected, r.new) {
                    if !self.integrated(r.src.as_deref(), new, &tip) {
                        r.status = Status::RejectRemoteUpdated;
                        continue;
                    }
                }
            }
            // A remote helper does not see the lease (git sends it as
            // `option cas`, which the HTTP helper does not take).
            r.lease_forced = !r.force;
            r.force = true;
        }
    }

    /// Our remote-tracking ref's value for the remote ref `dst`.
    fn tracking_value(&self, dst: &str) -> Option<ObjectId> {
        let tracking = self.remote.fetch.map_src(dst.as_bytes())?;
        self.refs.resolve(&tracking.to_string())
    }

    /// Whether `tip` is reachable from `new` or from an entry of the
    /// reflog of the local ref `src` stands for.
    fn integrated(&self, src: Option<&str>, new: ObjectId, tip: &ObjectId) -> bool {
        if rgit_fetch::graph::is_ancestor(self.odb, tip, &new) {
            return true;
        }
        let local = match src {
            Some("HEAD") => self.head,
            other => other,
        };
        let Some(entries) = local.and_then(|l| self.refs.reflog(l)) else {
            return false;
        };
        entries
            .iter()
            .rev()
            .any(|e| rgit_fetch::graph::is_ancestor(self.odb, tip, e))
    }

    fn rejection_hints(&self, list: &[PushRef]) -> Result<(), Die> {
        let has = |s: Status| list.iter().any(|r| r.status == s);
        let nonff_current = list
            .iter()
            .any(|r| r.status == Status::RejectNonFf && Some(r.dst.as_str()) == self.head);
        if nonff_current {
            self.hint(Advice::PushNonFfCurrent, msg::HINT_NON_FF_CURRENT)
        } else if has(Status::RejectNonFf) {
            self.hint(Advice::PushNonFfMatching, msg::HINT_NON_FF_MATCHING)
        } else if has(Status::RejectAlreadyExists) {
            self.hint(Advice::PushAlreadyExists, msg::HINT_ALREADY_EXISTS)
        } else if has(Status::RejectFetchFirst) {
            self.hint(Advice::PushFetchFirst, msg::HINT_FETCH_FIRST)
        } else if has(Status::RejectNeedsForce) {
            self.hint(Advice::PushNeedsForce, msg::HINT_NEEDS_FORCE)
        } else if has(Status::RejectRemoteUpdated) {
            self.hint(Advice::PushRefNeedsUpdate, msg::HINT_REF_NEEDS_UPDATE)
        } else {
            Ok(())
        }
    }

    /// Remote-tracking refs of a configured remote follow what the server
    /// now has.
    fn update_tracking(&self, list: &[PushRef]) -> Result<(), Die> {
        let Some(remote) = self.tracking else {
            return Ok(());
        };
        let store = refs_support::ref_store(self.setup, self.config);
        let objects = refs_support::Objects::open(self.setup);
        let mut hooks = refs_support::UpdateHooks::new(self.setup, self.config, &objects);
        let hash = self.setup.format.object_format;
        for r in list
            .iter()
            .filter(|r| matches!(r.status, Status::Ok | Status::UpToDate))
        {
            let Some(tracking) = remote.fetch.map_src(r.dst.as_bytes()) else {
                continue;
            };
            let tracking = tracking.to_string();
            if self.flags.verbose {
                eprintln!("{}", msg::updating_tracking(&tracking));
            }
            let update = match r.new {
                Some(new) => rgit_refs::RefUpdate::update(&tracking, new, None),
                None => {
                    if self.refs.resolve(&tracking).is_none() {
                        continue;
                    }
                    rgit_refs::RefUpdate::delete(&tracking, hash, None)
                }
            }
            .message(msg::REFLOG_MESSAGE);
            let mut tx = rgit_refs::Transaction::new(&store);
            if let Err(e) = tx.push(update).and_then(|()| tx.commit(&mut hooks)) {
                eprintln!("error: {e}");
            }
        }
        Ok(())
    }

    /// `-u`: make every pushed branch track its destination.
    fn set_upstreams(&self, list: &[PushRef]) -> Result<(), Die> {
        let remote = self.remote.name.to_string();
        let path = rgit_fs::path::join(&self.setup.common_dir, "config");
        for r in list
            .iter()
            .filter(|r| matches!(r.status, Status::Ok | Status::UpToDate) && r.new.is_some())
        {
            let src = match r.src.as_deref() {
                Some("HEAD") => self.head,
                other => other,
            };
            let (Some(branch), Some(dst)) = (
                src.and_then(|s| s.strip_prefix("refs/heads/")),
                r.dst.strip_prefix("refs/heads/"),
            ) else {
                continue;
            };
            if self.flags.dry_run {
                crate::argv::outln(&msg::would_set_upstream(branch, dst, &remote));
                continue;
            }
            for (key, value) in [
                (crate::tracking::branch_key(branch, "remote"), remote.as_str()),
                (crate::tracking::branch_key(branch, "merge"), r.dst.as_str()),
            ] {
                let value = rgit_bstr::to_bytes(value);
                let req = SetRequest {
                    key: &key,
                    value: Some(&value),
                    pattern: &ValuePattern::Any,
                    all: false,
                    comment: None,
                };
                rgit_config::write::set_in_file(&path, &rgit_fs::LockOptions::default(), &req)
                    .map_err(fatal)?;
            }
            if !self.flags.quiet {
                crate::argv::outln(&msg::upstream_set(branch, &remote, prettify(&r.dst)));
            }
        }
        Ok(())
    }
}

/// `git send-pack` (Documentation/git-send-pack.adoc): the named refs (or
/// the matching branches, `--all` branches, `--mirror` everything) to a
/// repository given as a URL or path, with push's matching, checks and
/// status table, without remote configuration, hooks, hints or
/// remote-tracking updates.
pub fn run_send_pack(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let verbose = Cell::new(0);
    let quiet = Cell::new(0);
    let receive_pack: RefCell<Option<String>> = RefCell::new(None);
    let remote_opt: RefCell<Option<String>> = RefCell::new(None);
    let all = Cell::new(false);
    let dry_run = Cell::new(0);
    let mirror = Cell::new(false);
    let force = Cell::new(0);
    let progress = Cell::new(-1);
    let thin = Cell::new(true);
    let atomic = Cell::new(false);
    let stdin = Cell::new(false);
    let push_options: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let leases: RefCell<LeaseArgs> = RefCell::new(LeaseArgs::default());
    let if_includes = Cell::new(-1);
    let signed_arg: RefCell<Option<Option<String>>> = RefCell::new(None);
    let unsupported: RefCell<Option<String>> = RefCell::new(None);
    let reject = |name: &'static str| {
        let unsupported = &unsupported;
        move |_: Option<&str>, unset: bool| -> Result<(), CallbackError> {
            if !unset {
                unsupported
                    .borrow_mut()
                    .get_or_insert_with(|| format!("--{name}"));
            }
            Ok(())
        }
    };
    let mut parser = Parser::new(
        msg::SEND_PACK_USAGE,
        vec![
            Opt::verbose(&verbose, msg::H_VERBOSE),
            Opt::quiet(&quiet, msg::H_QUIET),
            Opt::string(None, "receive-pack", &receive_pack, "receive-pack", msg::H_RECEIVE_PACK),
            Opt::string(None, "exec", &receive_pack, "receive-pack", msg::H_RECEIVE_PACK),
            Opt::string(None, "remote", &remote_opt, "remote", msg::H_SP_REMOTE),
            Opt::flag(None, "all", &all, msg::H_SP_ALL),
            Opt::dry_run(&dry_run, msg::H_DRY_RUN),
            Opt::flag(None, "mirror", &mirror, msg::H_MIRROR),
            Opt::force(&force, msg::H_FORCE),
            Opt::callback(
                None,
                "signed",
                Some("(yes|no|if-asked)"),
                msg::H_SIGNED,
                |v, unset| {
                    *signed_arg.borrow_mut() = Some(match (unset, v) {
                        (true, _) => Some("false".to_owned()),
                        (false, v) => v.map(str::to_owned),
                    });
                    Ok(())
                },
            )
            .literal_argh()
            .optional(None),
            Opt::string_list(
                None,
                "push-option",
                &push_options,
                "server-specific",
                msg::H_PUSH_OPTION,
            ),
            Opt::bool(None, "progress", &progress, msg::H_PROGRESS),
            Opt::flag(None, "thin", &thin, msg::H_THIN),
            Opt::flag(None, "atomic", &atomic, msg::H_ATOMIC),
            Opt::callback(
                None,
                "stateless-rpc",
                None,
                msg::H_SP_STATELESS_RPC,
                reject("stateless-rpc"),
            )
            .noarg(),
            Opt::flag(None, "stdin", &stdin, msg::H_SP_STDIN),
            Opt::callback(
                None,
                "helper-status",
                None,
                msg::H_SP_HELPER_STATUS,
                reject("helper-status"),
            )
            .noarg(),
            Opt::callback(
                None,
                "force-with-lease",
                Some("<refname>:<expect>"),
                msg::H_FORCE_WITH_LEASE,
                |v, unset| {
                    let mut l = leases.borrow_mut();
                    match (unset, v) {
                        (true, _) => *l = LeaseArgs::default(),
                        (false, None) => l.all = true,
                        (false, Some(v)) => l.refs.push(match v.split_once(':') {
                            Some((r, e)) => (r.to_owned(), Some(e.to_owned())),
                            None => (v.to_owned(), None),
                        }),
                    }
                    Ok(())
                },
            )
            .literal_argh()
            .optional(None),
            Opt::bool(None, "force-if-includes", &if_includes, msg::H_FORCE_IF_INCLUDES),
        ],
    );
    let args = parser.parse(argv)?.args;
    if let Some(opt) = unsupported.borrow().clone() {
        return Err(Die::Fatal(msg::not_supported(&opt)));
    }
    let Some((dest, cli_refs)) = args.split_first() else {
        return Err(parser.usage_error().into());
    };
    let mut specs: Vec<String> = cli_refs.to_vec();
    if stdin.get() {
        for line in std::io::stdin().lines() {
            let line = line.map_err(fatal)?;
            let line = line.trim();
            if !line.is_empty() {
                specs.push(line.to_owned());
            }
        }
    }
    if (all.get() || mirror.get()) && !specs.is_empty() {
        return Err(parser.usage_error().into());
    }

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = repo::config(ctx, &setup);
    rgit_protocol::sideband::set_remote_colors(crate::color::remote_colors(&config));
    let advisor = ctx.advisor(&config)?.without_color_ui();
    let hash = setup.format.object_format;
    let odb = repo::odb_with_config(&setup, &config)?;
    let refs = crate::refs::Refs::new(&setup);
    let head = refs.head_target();
    // The destination is a URL or path, never a configured remote.
    let remote = Remotes::from_config(&ConfigSet::default())
        .and_then(|r| r.get(dest.as_bytes(), None))
        .map_err(fatal)?;

    let specs = if mirror.get() {
        vec!["+refs/*:refs/*".to_owned()]
    } else if all.get() {
        vec!["refs/heads/*".to_owned()]
    } else if specs.is_empty() {
        vec![":".to_owned()]
    } else {
        specs
    };
    let mut refspecs = RefspecSet::default();
    for s in &specs {
        let r = Refspec::parse_with_hash(s, Direction::Push, hash)
            .map_err(|_| Die::Fatal(msg::invalid_refspec(s)))?;
        refspecs.items.push(r);
    }
    let lease_args = leases.take();
    let mut lease_list = Vec::new();
    if !lease_args.refs.is_empty() {
        let revs = refs_support::Revs::new(ctx, &setup)?;
        for (name, expect) in lease_args.refs {
            let expect = match expect {
                None => Expect::Tracking,
                Some(e) if e.is_empty() => Expect::Value(None),
                Some(e) => match revs.resolve(&e) {
                    Some(oid) => Expect::Value(Some(oid)),
                    None => return Err(Die::Error(msg::cannot_parse_expected(&e), 129)),
                },
            };
            lease_list.push((name, expect));
        }
    }
    let flags = Flags {
        send_pack: true,
        verbose: verbose.get() > 0,
        verbosity: verbose.get(),
        thin: thin.get(),
        quiet: quiet.get() > 0,
        porcelain: false,
        dry_run: dry_run.get() > 0,
        force: force.get() > 0,
        set_upstream: false,
        atomic: atomic.get(),
        progress: match progress.get() {
            -1 => quiet.get() == 0 && std::io::stderr().is_terminal(),
            p => p > 0,
        },
        push_options: push_options.borrow().clone(),
        receive_pack: receive_pack.borrow().clone(),
        ip: IpVersion::Any,
        verify: false,
        prune: mirror.get(),
        follow_tags: false,
        leases: lease_list,
        lease_all: lease_args.all,
        if_includes: if_includes.get() > 0,
        signed: Signed::resolve(signed_arg.take(), &config, false)?,
        recurse: SubMode::No,
        sub_remote: None,
        sub_refspecs: Vec::new(),
    };
    let push = Push {
        ctx,
        setup: &setup,
        config: &config,
        advisor: &advisor,
        odb: &odb,
        refs: &refs,
        head: head.as_deref(),
        remote: &remote,
        tracking: None,
        refspecs: &refspecs,
        remote_push: None,
        flags: &flags,
    };
    push.to_url(dest)
}

/// Take the server's report into the list. A report line answers the
/// first command for its ref (several updates of one ref: the later ones
/// get none). With `report-status-v2` one command can get several `ok`
/// lines whose options name what was really updated (a `proc-receive`
/// hook rewriting `refs/for/<branch>`): each becomes its own entry, in
/// report order after the command, with the reported name and values.
fn apply_report(list: &mut Vec<PushRef>, reports: &[rgit_protocol::push::RefReport]) {
    let mut answered: Vec<String> = Vec::new();
    let mut out = Vec::with_capacity(list.len());
    for mut r in list.drain(..) {
        if r.status != Status::None {
            out.push(r);
            continue;
        }
        let first = !answered.contains(&r.dst);
        answered.push(r.dst.clone());
        let lines: Vec<_> = if first {
            reports.iter().filter(|x| x.name == r.dst).collect()
        } else {
            Vec::new()
        };
        let Some((head, rest)) = lines.split_first() else {
            r.status = Status::RemoteFailure;
            out.push(r);
            continue;
        };
        let template = r.clone();
        apply_report_line(&mut r, head);
        out.push(r);
        for x in rest {
            let mut extra = template.clone();
            apply_report_line(&mut extra, x);
            out.push(extra);
        }
    }
    *list = out;
}

/// One report line for `r`: its status and the `report-status-v2`
/// options. With options the summary shows the reported values; the
/// update counts as forced only when the server says so.
fn apply_report_line(r: &mut PushRef, x: &rgit_protocol::push::RefReport) {
    if let Some(e) = &x.error {
        r.status = Status::RemoteReject;
        r.remote_msg = Some(e.clone()).filter(|m| !m.is_empty());
        return;
    }
    r.status = Status::Ok;
    let o = &x.options;
    if !o.any() {
        return;
    }
    if let Some(name) = &o.refname {
        r.dst = name.clone();
    }
    if let Some(old) = o.old_oid {
        r.old = Some(old).filter(|id| !id.is_null());
    }
    if let Some(new) = o.new_oid {
        r.new = Some(new).filter(|id| !id.is_null());
    }
    r.forced_update = o.forced_update;
}
