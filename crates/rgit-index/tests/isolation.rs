// SPDX-License-Identifier: MIT

//! Path checks are options of the call, not of the process (#724): two
//! indexes with different settings in one process each behave by their own.

use rgit_hash::HashKind;
use rgit_index::{AddOptions, Index, Mode, PathOptions};

#[test]
fn path_options_are_per_call() {
    let kind = HashKind::Sha1;
    let blob = kind.empty_blob();
    let short = AddOptions {
        paths: PathOptions {
            max_len: 4,
            ..PathOptions::default()
        },
        ..AddOptions::default()
    };
    let mut a = Index::new(kind);
    let mut b = Index::new(kind);
    assert!(a.add_path("dir/file", Mode::FILE, blob, short).is_err());
    assert!(
        b.add_path("dir/file", Mode::FILE, blob, AddOptions::default())
            .is_ok()
    );
    assert!(a.add_path("file", Mode::FILE, blob, short).is_ok());
}
