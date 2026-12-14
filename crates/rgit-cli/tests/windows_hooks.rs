// SPDX-License-Identifier: MIT
//! Starting programs on Windows (#682), compared with Git for Windows: a
//! hook file without a `#!` line cannot be started, an editor that does not
//! exist is reported as `cannot spawn`.
#![cfg(windows)]

use rgit_difftest::{Check, Fixture};

const OUT: [Check; 3] = [Check::ExitCode, Check::Stdout, Check::Stderr];

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("a", "a\n")
        .git(["add", "a"])
}

#[test]
fn hook_files_need_a_program_or_a_shebang() {
    for (name, body) in [
        ("plain", "echo RAN >&2\nexit 0\n"),
        ("sh", "#!/bin/sh\necho RAN >&2\nexit 0\n"),
        ("env", "#!/usr/bin/env sh\necho RAN >&2\nexit 3\n"),
        ("crlf", "#!/bin/sh\r\necho RAN >&2\r\n"),
    ] {
        let mut fx = fixture().write(".git/hooks/pre-commit", body);
        if fx.is_skipped() {
            return;
        }
        println!("hook {name}");
        fx.compare(["commit", "-q", "-m", "x"]).checks(OUT).run();
    }
}

#[test]
fn missing_editor_is_cannot_spawn() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    fx.compare(["commit", "-q"])
        .env("GIT_EDITOR", "no-such-editor-zz")
        .checks(OUT)
        .run();
}
