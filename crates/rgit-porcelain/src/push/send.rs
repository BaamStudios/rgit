// SPDX-License-Identifier: MIT
//! The `receive-pack` exchange over an `rgit-transport` connection: read
//! the advertisement, send the commands and the pack, read the status
//! report (through sideband channel 1 when `side-band-64k` is in use, with
//! channel 2 shown as `remote: ...`).
//!
//! On a stateful connection (local, SSH) the pack is written while another
//! thread reads the server's output, so progress messages cannot block
//! the server. On a stateless one (smart HTTP) the whole request is
//! buffered and sent as one POST.

use std::io::{BufWriter, Read, Write};

use rgit_hash::HashKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::write::{self as pw, ListedObject, Tip, WriteOptions, WriteProgress};
use rgit_progress::Meters;
use rgit_progress::callback::{Progress, Sink};
use rgit_protocol::push::{self, Advertisement, Command, Report, Request};
use rgit_protocol::{Error as PError, Reader, SidebandReader, Writer};
use rgit_transport::Connection;

use super::messages;

/// An open connection with its advertisement.
pub struct Session {
    /// The connection.
    pub conn: Box<dyn Connection>,
    /// What the server advertised (refs, capabilities, `.have`s).
    pub adv: Advertisement,
}

/// Read the advertisement from a fresh connection.
///
/// # Errors
///
/// The server hung up or sent something that is not an advertisement
/// ([`advertisement_error`] turns it into git's message).
pub fn start(mut conn: Box<dyn Connection>, hash: HashKind) -> Result<Session, PError> {
    let adv = {
        let mut reader = Reader::new(&mut conn, "push");
        push::read_advertisement(&mut reader, hash)?
    };
    rgit_protocol::session_id::note_server(&adv.caps);
    Ok(Session { conn, adv })
}

/// What to send.
pub struct Outgoing<'a> {
    /// The ref updates to send.
    pub commands: Vec<Command>,
    /// Atomic, quiet, push options.
    pub request: Request,
    /// Where the objects come from.
    pub odb: &'a ObjectDatabase,
    /// Their hash algorithm.
    pub hash: HashKind,
    /// From [`pack_objects`].
    pub objects: Vec<ListedObject>,
    /// The shallow commits of the local repository: sent as `shallow`
    /// lines, and their parents are not walked.
    pub shallow: Vec<rgit_hash::ObjectId>,
    /// Objects the server has, as delta bases for a thin pack (from
    /// [`pack_objects`]).
    pub bases: Vec<ListedObject>,
    /// Send a thin pack (`--thin`, the default) unless the server says
    /// `no-thin`.
    pub thin: bool,
    /// Pack settings (`pack.*` configuration).
    pub pack: WriteOptions,
    /// Show the local progress meters (`--progress`, or stderr is a
    /// terminal) and the `Total` line.
    pub progress: bool,
    /// Where the meters are drawn when [`progress`](Self::progress).
    pub meters: Meters,
    /// Where the `Total` line (info) and a failure to complete the pack
    /// after the server's report (fatal) go.
    pub sink: Sink,
    /// `push.useBitmaps` (default true); false is reported to trace2 as
    /// `--no-use-bitmap-index` of the pack-objects child.
    pub use_bitmaps: bool,
    /// A signed push certificate (payload and signature), sent in place
    /// of the command list (`--signed`).
    pub cert: Option<Vec<u8>>,
}

/// The objects reachable from the new values, minus everything reachable
/// from what the server has (that we have too), in pack order; and for a
/// thin pack the trees and blobs at the edge of what the server has.
/// Computed before anything is sent, so that a failure cannot leave the
/// server waiting for a pack.
///
/// # Errors
///
/// An object cannot be read (git's message).
pub fn pack_objects(
    out: &Outgoing<'_>,
    adv: &Advertisement,
) -> Result<(Vec<ListedObject>, Vec<ListedObject>), String> {
    let mut tips: Vec<Tip> = out
        .commands
        .iter()
        .filter(|c| !c.new.is_null())
        .map(|c| Tip {
            id: c.new,
            exclude: false,
        })
        .collect();
    if tips.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut seen = std::collections::HashSet::new();
    for id in adv
        .refs
        .iter()
        .map(|r| r.oid)
        .chain(adv.haves.iter().copied())
    {
        if seen.insert(id) && out.odb.contains(&id) {
            tips.push(Tip { id, exclude: true });
        }
    }
    let source = pw::ShallowSource {
        inner: out.odb,
        shallow: out.shallow.iter().copied().collect(),
    };
    let (listed, bases) = if out.thin && !adv.caps.contains("no-thin") {
        // A shallow repository builds its thin pack with the aggressive
        // edge (`rev-list --objects-edge-aggressive`).
        if out.shallow.is_empty() {
            pw::enumerate_with_edges(&source, out.hash, &tips, false)
        } else {
            pw::enumerate_with_edges_aggressive(&source, out.hash, &tips)
        }
        .map_err(|e| e.to_string())?
    } else {
        let listed = pw::enumerate(&source, out.hash, &tips).map_err(|e| e.to_string())?;
        (listed, Vec::new())
    };
    // A partial clone fetches the objects it is to send but lacks in one
    // batch, not one request per object while writing the pack.
    let ids: Vec<_> = listed.iter().map(|o| o.id).collect();
    out.odb.prefetch(&ids);
    if out.progress && !listed.is_empty() {
        show_enumerated(&listed, &bases, 0, &out.meters);
    }
    Ok((
        pw::pack_order(&listed, &pw::tag_targets(&source, &listed)),
        bases,
    ))
}

/// The trace2 data the `pack-objects` child reports for the pack it
/// wrote (t5516 counts the objects sent with and without negotiation).
fn trace_written(n: usize) {
    rgit_trace::trace2::data_int("pack-objects", "write_pack_file/wrote", n as i64, true);
}

fn write_pack(w: &mut dyn Write, out: &Outgoing<'_>, adv: &Advertisement) -> Result<(), String> {
    let packs = out.odb.packs().map(|p| p.set().packs()).unwrap_or_default();
    let opts = WriteOptions {
        ofs_delta: adv.caps.contains("ofs-delta"),
        progress: WriteProgress {
            meters: out.meters.clone(),
            compress: out.progress,
            write: out.progress,
            throughput: out.progress,
        },
        ..out.pack.clone()
    };
    let mut child_argv: Vec<&str> = vec!["pack-objects", "--revs", "--stdout"];
    if !out.bases.is_empty() || (out.thin && !adv.caps.contains("no-thin")) {
        child_argv.push("--thin");
    }
    if opts.ofs_delta {
        child_argv.push("--delta-base-offset");
    }
    if !out.use_bitmaps {
        child_argv.push("--no-use-bitmap-index");
    }
    child_argv.push(if out.progress {
        "--progress"
    } else {
        "--quiet"
    });
    // The pack is written in this process; trace2 shows it as git's
    // `pack-objects` child.
    let traced = rgit_trace::trace2::child_start(
        Default::default(),
        &rgit_trace::trace2::git_argv(&child_argv),
    );
    let (summary, mut bw) = pw::write_thin_pack(
        BufWriter::new(w),
        out.hash,
        &out.objects,
        &out.bases,
        out.odb,
        &packs,
        &opts,
    )
    .map_err(|e| e.to_string())?;
    bw.flush().map_err(|e| e.to_string())?;
    trace_written(summary.entries.len());
    if let Some(t) = traced {
        t.exit(i64::from(std::process::id()), 0);
    }
    if !out.progress {
        return Ok(());
    }
    out.sink.info(&messages::total(
        summary.entries.len(),
        summary.deltas,
        summary.reused,
        summary.reused_deltas,
    ));
    Ok(())
}

fn write_request(w: &mut dyn Write, out: &Outgoing<'_>, adv: &Advertisement) -> Result<(), String> {
    let caps = push::request_capabilities(&adv.caps, &out.request);
    let opts = caps
        .iter()
        .any(|c| c == "push-options")
        .then_some(out.request.push_options.as_slice());
    {
        let mut writer = Writer::new(&mut *w, "push");
        for id in &out.shallow {
            writer
                .write_data(format!("shallow {id}").as_bytes())
                .map_err(|e| e.to_string())?;
        }
        match &out.cert {
            Some(cert) => push::write_push_cert(&mut writer, cert, &caps, opts),
            None => push::write_commands(&mut writer, &out.commands, &caps, opts),
        }
        .map_err(|e| e.to_string())?;
    }
    if out.commands.iter().any(|c| !c.new.is_null()) {
        write_pack(w, out, adv)?;
    }
    w.flush().map_err(|e| e.to_string())
}

/// Read the report (if one was asked for) and the rest of the server's
/// output.
fn read_response(
    r: &mut dyn Read,
    sideband: bool,
    report: bool,
    progress: &mut dyn Progress,
) -> Result<Option<Report>, PError> {
    if !sideband {
        if !report {
            return Ok(None);
        }
        let mut reader = Reader::new(r, "push");
        return push::read_report(&mut reader).map(Some);
    }
    let mut sb = SidebandReader::new(Reader::new(r, "push"), progress);
    let result = if report {
        let mut inner = Reader::new(&mut sb, "push");
        let rep = push::read_report(&mut inner);
        drop(inner);
        rep.map(Some)
    } else {
        Ok(None)
    };
    if let Err(e) = &result {
        if let Some(inner) = sb.take_error() {
            return Err(inner);
        }
        if !matches!(e, PError::Io(_)) {
            return result;
        }
    }
    // Remaining progress (post-receive hooks) until the end of the stream.
    loop {
        match sb.next_data() {
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(e) => {
                if result.is_ok() {
                    return Err(e);
                }
                break;
            }
        }
    }
    result
}

/// Send `out` and return the server's report (`None` without
/// `report-status`). The server's messages (sideband channel 2, shown as
/// `remote: ...` by git) go to `progress`.
///
/// # Errors
///
/// The request, the pack or the report failed (git's message).
pub fn exchange(
    session: &mut Session,
    out: &Outgoing<'_>,
    progress: &mut dyn Progress,
) -> Result<Option<Report>, String> {
    let adv = &session.adv;
    let sideband = adv.caps.contains("side-band-64k");
    let report = adv.caps.contains("report-status-v2") || adv.caps.contains("report-status");
    let conn = &mut session.conn;
    if conn.is_stateless() {
        write_request(conn, out, adv)?;
        conn.end_request().map_err(|e| e.to_string())?;
        return read_response(conn, sideband, report, progress).map_err(|e| e.to_string());
    }
    let (r, w) = conn.split();
    std::thread::scope(|s| {
        let reader = s.spawn(move || read_response(r, sideband, report, progress));
        let written = write_request(w, out, adv);
        if written.is_err() {
            // The pack could not be completed (an object that cannot be
            // read): end the server's input so that it answers instead of
            // waiting for the rest.
            w.close_write();
        }
        let read = reader
            .join()
            .unwrap_or_else(|_| Err(PError::Unexpected("reader thread".into())));
        match (written, read) {
            (Ok(()), read) => read.map_err(|e| e.to_string()),
            // Like git: the failure of the local pack, then the server's
            // report (which rejects the refs).
            (Err(e), Ok(Some(report))) => {
                out.sink.fatal(&e);
                Ok(Some(report))
            }
            (Err(e), _) => Err(e),
        }
    })
}

/// End a session without updates: a flush packet, then close. False
/// when the server ended in an error (e.g. a failing `receive-pack`).
pub fn finish_empty(mut session: Session) -> bool {
    let _ = session.conn.write_all(b"0000");
    let _ = session.conn.end_request();
    session.conn.close().is_ok()
}

/// Turn a protocol error while reading the advertisement into git's
/// message.
pub fn advertisement_error(e: &PError) -> String {
    match e {
        PError::HungUp => messages::COULD_NOT_READ.to_owned(),
        other => other.to_string(),
    }
}

/// The meters `Enumerating objects` and `Counting objects` of git's
/// `pack-objects` for the objects to send (`listed`, and the `bases` at
/// the edge whose paths are among them); `reused` objects sent verbatim
/// from a bitmapped pack are not counted.
pub fn show_enumerated(
    listed: &[ListedObject],
    bases: &[ListedObject],
    reused: usize,
    meters: &Meters,
) {
    use rgit_object::ObjectKind;
    let paths: std::collections::HashSet<u32> = listed
        .iter()
        .filter(|o| matches!(o.kind, ObjectKind::Tree | ObjectKind::Blob))
        .map(|o| o.name_hash)
        .collect();
    let n = (listed.len()
        + bases
            .iter()
            .filter(|b| paths.contains(&b.name_hash))
            .count()) as u64;
    let mut meter = rgit_progress::Progress::start(messages::PROGRESS_ENUMERATING, 0, meters);
    meter.set(n);
    meter.stop();
    let counted = n.saturating_sub(reused as u64);
    let mut meter = rgit_progress::Progress::start(messages::PROGRESS_COUNTING, counted, meters);
    for i in 1..=counted {
        meter.set(i);
    }
    meter.stop();
}
