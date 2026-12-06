// SPDX-License-Identifier: MIT
//! Coloured patches and stats: shared with the library
//! ([`rgit_porcelain::diff::color`]), with the command line's error for a
//! bad colour.

use rgit_config::ConfigSet;

pub use rgit_porcelain::diff::color::*;

use crate::Die;

/// The slots from `color.diff.<slot>` with git's defaults; a bad value is
/// reported and fatal.
pub fn from_config(config: &ConfigSet) -> Result<DiffColors, Die> {
    DiffColors::from_config(config).map_err(|bad| match crate::color::slot(config, &bad.key, "") {
        Err(die) => die,
        Ok(_) => Die::Fatal(bad.value),
    })
}
