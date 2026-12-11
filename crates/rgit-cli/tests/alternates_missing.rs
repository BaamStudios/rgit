// SPDX-License-Identifier: MIT
//! An alternate object directory that is not there is reported as git
//! reports it, once, and the command goes on (#681).

use rgit_difftest::{Check, Fixture};

#[test]
fn missing_alternate_directories_are_reported() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .git(["commit", "-q", "--allow-empty", "-m", "one"]);
    if fx.is_skipped() {
        return;
    }
    let there = fx.work_dir().join("nope");
    let beyond = fx.work_dir().join("no-such-parent").join("nope");
    for dirs in [there.clone().into_os_string(), beyond.into_os_string()] {
        fx.compare(["log", "--oneline"])
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", dirs)
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
    }
    // The file `objects/info/alternates`, relative to the directory.
    fx = fx.write(
        ".git/objects/info/alternates",
        "../gone\n../../no-parent/x\n",
    );
    fx.compare(["rev-parse", "HEAD"])
        .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
        .run();
}
