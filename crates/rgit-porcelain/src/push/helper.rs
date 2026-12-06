// SPDX-License-Identifier: MIT
//! A push through a remote helper without `connect` (gitremote-helpers(7)):
//! the helper lists the remote's refs (`list for-push`) and sends the
//! updates itself (`push`, else `export` through `git fast-export`).
//!
//! [`advertisement`] turns the helper's list into the advertisement the
//! matching works on; [`send`] hands it the pending updates and sets
//! their status from its answer. The updates of the helper's private refs
//! that follow come back for the caller to write.
//!
//! ```no_run
//! # fn demo(mut h: rgit_transport::helper::Helper, list: &mut [rgit_porcelain::push::PushRef])
//! # -> Result<(), String> {
//! use rgit_porcelain::push::helper;
//! let sink = rgit_progress::callback::Sink::default();
//! let adv = helper::advertisement(&mut h, false, 0, rgit_hash::HashKind::Sha1, &sink)?;
//! let flags = helper::Flags::default();
//! match helper::send(&mut h, list, &adv.refs, &flags, &|_| None, None, rgit_hash::HashKind::Sha1)? {
//!     helper::Sent::Failed => eprintln!("the helper failed"),
//!     helper::Sent::Done(private) => println!("{} private refs to update", private.len()),
//! }
//! let _ = h.disconnect();
//! # Ok(())
//! # }
//! ```

use rgit_hash::{HashKind, ObjectId};
use rgit_progress::callback::Sink;
use rgit_protocol::push::{AdvertisedRef, Advertisement};
use rgit_refs::RefUpdate;
use rgit_transport::helper::{Helper, OptionReply};

use super::{PushRef, Status, messages};

/// The options a helper is asked for (`option dry-run`, `force`,
/// `atomic`, `push-option`).
#[derive(Debug, Clone, Default)]
pub struct Flags<'a> {
    /// `--dry-run`.
    pub dry_run: bool,
    /// `--force`.
    pub force: bool,
    /// `--atomic`.
    pub atomic: bool,
    /// `--push-option`s.
    pub push_options: &'a [String],
}

/// What [`send`] did.
#[derive(Debug)]
pub enum Sent {
    /// The helper failed (git then only reports the failed push).
    Failed,
    /// The statuses are set; these updates of the helper's private refs
    /// follow the successful pushes.
    Done(Vec<RefUpdate>),
}

/// The refs of a remote helper (`list for-push`) as an advertisement;
/// unknown values (`?`) are the null id. A helper that can neither
/// `push` nor `export` is still asked for its refs (a plain `list`, as
/// git sends it); [`send`] then fails. The warning about a missing
/// `refspec` capability goes to `sink`.
///
/// # Errors
///
/// The helper's failure, or an exporting helper without `refspec`.
pub fn advertisement(
    h: &mut Helper,
    progress: bool,
    verbosity: i32,
    hash: HashKind,
    sink: &Sink,
) -> Result<Advertisement, String> {
    let caps = h.capabilities().clone();
    if !caps.push && (caps.export || caps.import) && caps.refspecs.is_empty() {
        sink.warning(rgit_fetch::messages::HELPER_NEEDS_REFSPEC);
    }
    h.standard_options(progress, verbosity)
        .map_err(|e| e.to_string())?;
    // An exporting helper gets a plain `list` (as git sends it).
    let listed = h.list(caps.push).map_err(|e| e.to_string())?;
    if !caps.push && caps.export && caps.refspecs.is_empty() {
        return Err(messages::EXPORT_NEEDS_REFSPEC.into());
    }
    let null = ObjectId::null(hash);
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

/// Whether the helper can send anything at all (`push` or `export`).
#[must_use]
pub fn can_send(h: &Helper) -> bool {
    let caps = h.capabilities();
    caps.push || caps.export
}

/// Send the pending updates of `list` through the helper (`push`, else
/// `export` through `git fast-export`) and set their status from its
/// answer. `listed` are the refs of [`advertisement`], `resolve` reads a
/// local ref, `head` is the current branch (full name). The helper is
/// left connected; the caller disconnects it.
///
/// # Errors
///
/// An option the helper does not support, a failure of the helper other
/// than its abort; git's message.
pub fn send(
    h: &mut Helper,
    list: &mut [PushRef],
    listed: &[AdvertisedRef],
    flags: &Flags<'_>,
    resolve: &dyn Fn(&str) -> Option<ObjectId>,
    head: Option<&str>,
    hash: HashKind,
) -> Result<Sent, String> {
    let caps = h.capabilities().clone();
    let name = h.spec().name.clone();
    if !list.iter().any(|r| r.status == Status::None) {
        return Ok(Sent::Done(Vec::new()));
    }
    let set = |h: &mut Helper, key: &str, value: &str| {
        h.set_option(key, value).map_err(|e| e.to_string())
    };
    if flags.dry_run && set(h, "dry-run", "true")? != OptionReply::Ok {
        return Err(messages::helper_no_dry_run(&name));
    }
    if flags.force {
        set(h, "force", "true")?;
    }
    if flags.atomic && set(h, "atomic", "true")? != OptionReply::Ok {
        return Err(messages::helper_no_atomic(&name));
    }
    for o in flags.push_options {
        if set(h, "push-option", o)? != OptionReply::Ok {
            return Err(messages::helper_no_push_option(&name));
        }
    }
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
        // The value the helper's private ref holds is the old value as
        // far as we know.
        let mut args: Vec<String> = Vec::new();
        for r in listed {
            if let Some(p) = caps.private_ref(&r.name) {
                if resolve(&p).is_some() && !args.contains(&format!("^{p}")) {
                    args.push(format!("^{p}"));
                }
            }
        }
        for &i in &pending {
            let r = &mut list[i];
            if r.old.is_none() {
                r.old = caps.private_ref(&r.dst).and_then(|p| resolve(&p));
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
            let src_ref = match (src.as_str(), head) {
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
        Err(rgit_transport::Error::Other(m))
            if m.as_str() != rgit_transport::messages::helper_aborted(&name) =>
        {
            return Err(m);
        }
        Err(_) => return Ok(Sent::Failed),
    };
    let mut private_updates = Vec::new();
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
        if r.status != Status::Ok
            || flags.dry_run
            || caps.no_private_update
            || caps.refspecs.is_empty()
        {
            continue;
        }
        let Some(private) = caps.private_ref(&r.dst) else {
            continue;
        };
        let update = match r.new {
            Some(new) => RefUpdate::update(&private, new, None),
            None => RefUpdate::delete(&private, hash, None),
        }
        .message(messages::REFLOG_MESSAGE);
        private_updates.push(update);
    }
    Ok(Sent::Done(private_updates))
}

/// The connection of a push through a remote helper without `connect`:
/// there is no pack protocol, everything written is dropped. It stands
/// in for the connection of a [`send::Session`](super::send::Session)
/// whose advertisement comes from [`advertisement`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoConnection;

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

    fn split(
        &mut self,
    ) -> (
        &mut (dyn std::io::Read + Send),
        &mut dyn rgit_transport::WriteHalf,
    ) {
        unreachable!("no pack is sent through a remote helper without connect")
    }

    fn close(self: Box<Self>) -> rgit_transport::Result<()> {
        Ok(())
    }
}
