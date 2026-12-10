// SPDX-License-Identifier: MIT
//! `git shortlog` (Documentation/git-shortlog.adoc): commits grouped by
//! author (or committer, trailer values, a format), counted or listed with
//! their subjects. Without revisions and with standard input not being a
//! terminal, the output of `git log` is read from standard input instead.
//!
//! Details determined with the reference `git`: groups are sorted by
//! name byte-wise (`-n`: by count, then name); each group lists its
//! commits oldest first; a description is the first paragraph of the
//! subject (or of the `--format` expansion) on one line, `<none>` when it
//! is empty, and a subject starting with `[PATCH...]` loses that prefix.

use std::io::{IsTerminal, Read, Write};

use crate::history::mailmap::Mailmap;
use crate::messages::shortlog as msg;
use crate::prelude::*;

use rgit_porcelain::shortlog::{
    CommitText,
    Group, Groups, Settings, Wrap, description, ident_key, keys, parse_group, parse_wrap, strip_patch,
};

/// A revision argument among the arguments left for the walk.
fn has_revisions(args: &[String]) -> bool {
    for a in args {
        if a == "--" {
            return false;
        }
        let pseudo = ["--all", "--branches", "--tags", "--remotes", "--glob"]
            .iter()
            .any(|p| a == p || a.starts_with(&format!("{p}=")));
        if pseudo || !a.starts_with('-') {
            return true;
        }
    }
    false
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let committer = Cell::new(false);
    let numbered = Cell::new(false);
    let summary = Cell::new(false);
    let email = Cell::new(false);
    let wrap: Cell<Option<Wrap>> = Cell::new(None);
    let groups: RefCell<Vec<Group>> = RefCell::new(Vec::new());
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::callback('c', "committer", None, msg::HELP_COMMITTER, |_, unset| {
                committer.set(!unset);
                Ok(())
            })
            .noarg(),
            Opt::flag('n', "numbered", &numbered, msg::HELP_NUMBERED),
            Opt::flag('s', "summary", &summary, msg::HELP_SUMMARY),
            Opt::flag('e', "email", &email, msg::HELP_EMAIL),
            Opt::callback('w', None, Some(msg::ARGH_WRAP), msg::HELP_WRAP, |v, unset| {
                if unset {
                    wrap.set(None);
                    return Ok(());
                }
                match parse_wrap(v) {
                    Some(w) => {
                        wrap.set(Some(w));
                        Ok(())
                    }
                    None => Err(CallbackError::Error(msg::BAD_WRAP.to_owned())),
                }
            })
            .optional(None)
            .literal_argh(),
            Opt::callback(None, "group", Some("field"), msg::HELP_GROUP, |v, unset| {
                if unset {
                    groups.borrow_mut().clear();
                    return Ok(());
                }
                let g = parse_group(v.unwrap_or_default()).map_err(CallbackError::Error)?;
                groups.borrow_mut().push(g);
                Ok(())
            }),
        ],
    )
    .flags(rgit_options::ParseFlags {
        keep_unknown_opt: true,
        keep_dashdash: true,
        ..Default::default()
    });
    let rest = parser.parse(argv)?.args;
    // git's shortlog takes `--glob` only as `--glob=<pattern>`: the
    // detached form is an unknown option there (t6018, a known breakage);
    // rgit.correctness=strict accepts it (docs/modes/correctness.md).
    if rest.iter().take_while(|a| *a != "--").any(|a| a == "--glob")
        && !crate::modes::strict_outside(ctx)
    {
        return Err(Die::Output(parser.error_with_usage("unknown option `--glob'")));
    }
    let mut groups = groups.take();
    if committer.get() {
        groups.push(Group::Committer);
    }
    if groups.is_empty() {
        groups.push(Group::Author);
    }
    let settings = Settings {
        numbered: numbered.get(),
        summary: summary.get(),
        email: email.get(),
        wrap: wrap.get(),
    };
    // Options of our own among the walk arguments.
    let mut format: Option<String> = None;
    let mut output: Option<String> = None;
    let mut walk_args = Vec::new();
    let mut seen_dashdash = false;
    for a in rest {
        if !seen_dashdash {
            if let Some(f) = a
                .strip_prefix("--format=")
                .or_else(|| a.strip_prefix("--pretty="))
            {
                format = Some(f.to_owned());
                continue;
            }
            if let Some(o) = a.strip_prefix("--output=") {
                output = Some(o.to_owned());
                continue;
            }
            if a == "--oneline" || a == "--pretty" {
                continue;
            }
            seen_dashdash = a == "--";
        }
        walk_args.push(a);
    }
    let setup = crate::repo::setup_gently_quiet(ctx)?;
    let from_stdin = match &setup {
        None => {
            if walk_args.iter().any(|a| !a.starts_with('-')) {
                return Err(parser.error_with_usage(msg::TOO_MANY_ARGUMENTS).into());
            }
            true
        }
        Some(_) => {
            !has_revisions(&walk_args)
                && (!std::io::stdin().is_terminal() || no_current_branch(ctx))
        }
    };
    crate::pager::setup(ctx, "shortlog", true)?;
    let out = if from_stdin {
        if groups.len() > 1 {
            return Err(Die::Fatal(msg::STDIN_MULTIPLE.to_owned()));
        }
        match &groups[0] {
            Group::Trailer(_) => return Err(Die::Fatal(msg::STDIN_TRAILER.to_owned())),
            Group::Format(_) => return Err(Die::Fatal(msg::STDIN_FORMAT.to_owned())),
            _ => {}
        }
        let mailmap = match &setup {
            Some(_) => crate::history::mailmap::Mailmap::load_for(ctx)?,
            None => {
                let mut mm = Mailmap::default();
                if let Ok(text) = std::fs::read(".mailmap") {
                    mm.add(&text);
                }
                mm
            }
        };
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut input);
        let mut collected = Groups::default();
        read_log(
            &input,
            groups[0] == Group::Committer,
            &mailmap,
            &settings,
            &mut collected,
        );
        collected.output(&settings)
    } else {
        walk(ctx, &walk_args, format.as_deref(), &groups, &settings).map_err(|e| {
            // An option neither shortlog nor the walk knows.
            let unknown = walk_args
                .iter()
                .find(|a| matches!(&e, Die::Fatal(m) if *m == crate::messages::rev_list::unrecognized_argument(a)));
            match unknown {
                Some(a) => parser.error_with_usage(&msg::unknown_option(a)).into(),
                None => e,
            }
        })?
    };
    match output {
        Some(path) => {
            std::fs::write(&path, &out).map_err(|e| Die::Fatal(crate::global::strerror(&e)))?;
        }
        None => {
            let mut stdout = rgit_fs::stdio::stdout().lock();
            let _ = stdout.write_all(&out);
            let _ = stdout.flush();
        }
    }
    Ok(0)
}

/// `HEAD` does not point to a branch with commits.
fn no_current_branch(ctx: &Context) -> bool {
    match crate::repository::Repo::open(ctx, crate::repo::Mode::Required) {
        Ok(mut repo) => repo.resolve("HEAD").is_none(),
        Err(_) => true,
    }
}

/// Group the commits of a walk.
fn walk(
    ctx: &Context,
    args: &[String],
    format: Option<&str>,
    groups: &[Group],
    s: &Settings,
) -> Result<Vec<u8>, Die> {
    let mut formats: Vec<Vec<u8>> = Vec::new();
    if let Some(f) = format {
        formats.push(crate::argv::bytes(f));
    }
    for g in groups {
        if let Group::Format(f) = g {
            formats.push(crate::argv::bytes(f));
        }
    }
    let (items, mailmap) = crate::history::walk_formatted(ctx, args, &formats)?;
    let mut collected = Groups::default();
    let group_texts_start = usize::from(format.is_some());
    for item in &items {
        let desc = description(
            item.commit.message(),
            format.map(|_| item.expanded[0].as_slice()),
        );
        let formatted = &item.expanded[group_texts_start..];
        for k in keys(CommitText::of(&item.commit), groups, formatted, &mailmap, s.email) {
            collected.add(k, desc.clone());
        }
    }
    Ok(collected.output(s))
}

/// Group the commits of `git log` output: each `Author:` (`Commit:` for
/// committers; `author`/`committer` in the raw format) line names the
/// identity, the line after the next empty line is the description.
fn read_log(input: &[u8], committer: bool, mailmap: &Mailmap, s: &Settings, out: &mut Groups) {
    let (pretty, raw): (&[u8], &[u8]) = if committer {
        (b"Commit: ", b"committer ")
    } else {
        (b"Author: ", b"author ")
    };
    let mut lines = input.split(|&b| b == b'\n').peekable();
    while let Some(line) = lines.next() {
        let ident = if let Some(rest) = line.strip_prefix(pretty) {
            rest
        } else if let Some(rest) = line.strip_prefix(raw) {
            // Without the date after the email.
            match rest.iter().rposition(|&b| b == b'>') {
                Some(i) => &rest[..=i],
                None => rest,
            }
        } else {
            continue;
        };
        // An identity without an email is not counted.
        let Some(lt) = ident.iter().position(|&b| b == b'<') else {
            continue;
        };
        let end = ident[lt..]
            .iter()
            .position(|&b| b == b'>')
            .map_or(ident.len(), |i| lt + i);
        let (name, email) = (ident[..lt].trim_ascii_end(), &ident[lt + 1..end]);
        let key = ident_key(mailmap, name, email, s.email);
        // The description: the line after the empty line that ends the
        // header.
        let mut desc = Vec::new();
        let mut body = false;
        for next in lines.by_ref() {
            if body {
                desc = strip_patch(next.trim_ascii()).to_vec();
                break;
            }
            body = next.is_empty();
        }
        out.add(key, desc);
    }
}
