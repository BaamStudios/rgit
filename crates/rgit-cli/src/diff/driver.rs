// SPDX-License-Identifier: MIT
//! Diff drivers (gitattributes(5), "Generating diff text"): the shared
//! reading of the `diff` attribute and the `diff.<driver>.*` settings
//! ([`rgit_porcelain::diff::driver`]) with the command line's errors, and
//! the temporary files of external diff programs.

use rgit_attr::State;
use rgit_config::ConfigSet;
use rgit_porcelain::diff::driver as shared;

pub use shared::{DiffAttr, Driver};

use crate::Die;

fn die(e: rgit_porcelain::diff::DiffError) -> Die {
    Die::Fatal(e.to_string())
}

/// Read the settings of driver `name`.
pub fn load(config: &ConfigSet, name: &str) -> Result<Driver, Die> {
    shared::load(config, name).map_err(die)
}

/// The drivers of one command, each read once.
#[derive(Default)]
pub struct Drivers(shared::Drivers);

impl Drivers {
    /// The meaning of a `diff` attribute state.
    pub fn resolve(&self, config: &ConfigSet, state: &State) -> Result<DiffAttr, Die> {
        self.0.resolve(config, state).map_err(die)
    }
}

/// Run textconv program `cmd` on `data` (written to a temporary file
/// whose name is the program's argument).
pub fn run_textconv(cmd: &str, data: &[u8]) -> Result<Vec<u8>, ()> {
    shared::run_textconv(cmd, data, &std::env::temp_dir()).map_err(|_| ())
}

/// A temporary file for an external diff program, named like the last
/// component of `path` inside a new temporary directory.
pub fn temp_file(data: &[u8], path: &[u8]) -> std::io::Result<shared::BlobFile> {
    shared::BlobFile::new(data, path, &std::env::temp_dir())
}
