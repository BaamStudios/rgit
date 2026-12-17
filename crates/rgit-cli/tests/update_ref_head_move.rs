// SPDX-License-Identifier: MIT
//! `rgit update-ref --stdin` moving `HEAD` and deleting its old branch in
//! one transaction fails as git's does ("multiple updates ..."): the
//! library's looser transaction (`Repository::transaction`) is not
//! reachable from the command line.

use rgit_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "init"])
        .git(["branch", "new"])
}

#[test]
fn head_move_with_branch_delete_fails_like_git() {
    for input in [
        "start\nsymref-update HEAD refs/heads/new\noption no-deref\ndelete refs/heads/main\nprepare\ncommit\n",
        "start\ndelete refs/heads/main\nsymref-update HEAD refs/heads/new\noption no-deref\nprepare\ncommit\n",
    ] {
        let mut fx = fixture();
        fx.compare(["update-ref", "--stdin"])
            .stdin(input)
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
            .run();
        // And the repository is untouched.
        let head = String::from_utf8(fx.git_stdout(["symbolic-ref", "HEAD"])).unwrap();
        assert_eq!(head.trim(), "refs/heads/main");
    }
}
