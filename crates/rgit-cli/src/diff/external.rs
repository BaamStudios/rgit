// SPDX-License-Identifier: MIT
//! External diff programs of the command line: those of
//! `rgit_porcelain::diff::external`, with the process environment and
//! fatal errors.

pub use rgit_porcelain::diff::external::{Call, ExtSide, Output, Program, os};

use rgit_config::ConfigSet;

use crate::Die;

/// `GIT_EXTERNAL_DIFF` (with `GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE`), else
/// `diff.external` (with `diff.trustExitCode`).
pub fn global(config: Option<&ConfigSet>) -> Option<Program> {
    rgit_porcelain::diff::external::global(config, &rgit_config::SystemEnv::default())
}

/// Run `prog` for one pair in `cwd`, with `GIT_PREFIX` set to `prefix`
/// when given; returns whether the files differ. With `quiet` the output
/// is discarded; `capture` is where it is collected, else `stdout` where
/// it goes instead of our standard output.
pub fn run(
    prog: &Program,
    call: &Call<'_>,
    cwd: Option<&std::path::Path>,
    prefix: Option<std::ffi::OsString>,
    quiet: bool,
    stdout: Option<std::fs::File>,
    capture: Option<&mut Vec<u8>>,
) -> Result<bool, Die> {
    let output = match (quiet, stdout, capture) {
        (true, _, _) => Output::Null,
        (false, _, Some(c)) => Output::Capture(c),
        (false, Some(f), None) => Output::File(f),
        (false, None, None) => Output::Inherit,
    };
    rgit_porcelain::diff::external::run(
        prog,
        call,
        cwd,
        prefix,
        output,
        &std::env::temp_dir(),
        &rgit_config::ChildEnv::inherit(),
    )
    .map_err(|d| Die::Fatal(d.to_string()))
}
