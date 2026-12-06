// SPDX-License-Identifier: MIT
//! `for-each-ref` with the library: the arguments are a format and
//! optional patterns; tags sort by version, newest first.
//!
//! ```text
//! cargo run -p rgit-lib --example ref_filter -- '%(refname:short) %(objectname:short)' refs/tags
//! ```

use rgit::{RefFilterOptions, Repository};

fn main() -> rgit::Result<()> {
    let mut args = std::env::args().skip(1);
    let format = args
        .next()
        .unwrap_or_else(|| "%(refname:short) %(objectname:short) %(contents:subject)".to_owned());
    let repo = Repository::discover(".")?;
    let mut options = RefFilterOptions::new()
        .format(format)
        .sort("-version:refname");
    for pattern in args {
        options = options.pattern(pattern);
    }
    for r in repo.for_each_ref(&options)? {
        println!("{}", r?.text);
    }
    for d in repo.take_diagnostics() {
        eprintln!("{d}");
    }
    Ok(())
}
