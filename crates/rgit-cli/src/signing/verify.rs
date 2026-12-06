// SPDX-License-Identifier: MIT
//! Verifying signatures (#51): the checks live in
//! [`rgit_porcelain::signature`]; this module prints what they report.

use rgit_hash::HashKind;

pub(crate) use rgit_porcelain::signature::{Check, commit_signature, tag_signature};

use super::{IgnoreSigpipe, Settings, Trust, print_diagnostics};
use crate::messages::signing as msg;

/// Checks `signature` over `payload` and prints the messages of the
/// check (standard error), like git does while checking.
pub(crate) fn check(settings: &Settings, payload: &[u8], signature: &[u8]) -> Check {
    // A program that exits without reading its input must not kill us
    // with SIGPIPE.
    let _sigpipe = IgnoreSigpipe::new();
    let mut c = rgit_porcelain::signature::check(
        settings,
        &rgit_date::DateContext::from_env(),
        payload,
        signature,
    );
    print_diagnostics(&std::mem::take(&mut c.diagnostics));
    c
}

/// `merge --verify-signatures` for one merged commit (raw object `raw`,
/// named `abbrev`): fatal unless it has a good signature with at least
/// `marginal` trust (`gpg.minTrustLevel`); the good signature is reported
/// unless `quiet`.
pub(crate) fn verify_merge_signature(
    settings: &Settings,
    hash: HashKind,
    raw: &[u8],
    abbrev: &str,
    quiet: bool,
) -> Result<(), crate::Die> {
    let c = match commit_signature(hash, raw) {
        Some((payload, sig)) => check(settings, &payload, &sig),
        None => Check::default(),
    };
    let signer = c.signer.clone().unwrap_or_default();
    let die = |m: String| Err(crate::Die::Fatal(m));
    match c.result {
        b'N' => return die(msg::no_gpg_signature(abbrev)),
        b'G' | b'U' => {}
        _ => return die(msg::bad_gpg_signature(abbrev, &signer)),
    }
    if c.trust < settings.min_trust_or(Trust::Marginal) {
        return die(msg::untrusted_gpg_signature(abbrev, &signer));
    }
    if !quiet {
        println!("{}", msg::good_gpg_signature(abbrev, &signer));
    }
    Ok(())
}

/// The lines of `output` for `--show-signature`, each in `color` (when
/// colouring) and ending with a newline.
pub(crate) fn show_lines(output: &[u8], color: Option<&str>, out: &mut Vec<u8>) {
    for line in output.split_inclusive(|&b| b == b'\n') {
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(c) = color {
            out.extend_from_slice(c.as_bytes());
            out.extend_from_slice(text);
            out.extend_from_slice(crate::color::RESET.as_bytes());
        } else {
            out.extend_from_slice(text);
        }
        out.push(b'\n');
    }
}
