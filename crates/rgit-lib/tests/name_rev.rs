// SPDX-License-Identifier: MIT
//! `Repository::name_rev` (#728) against `git name-rev`.

use rgit::{NameRevOptions, OpenOptions};
use rgit_difftest::Fixture;

/// A merge of a side branch, an annotated and a lightweight tag.
fn history() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "one"])
        .tick()
        .git(["tag", "-a", "-m", "release", "v1"])
        .git(["switch", "-q", "-c", "side"])
        .git(["commit", "-q", "--allow-empty", "-m", "side one"])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-m", "side two"])
        .tick()
        .git(["switch", "-q", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "two"])
        .tick()
        .git(["merge", "-q", "--no-edit", "side"])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-m", "three"])
        .git(["tag", "light", "HEAD~1"])
        .git(["branch", "-D", "side"])
}

#[test]
fn names_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let revs = [
        "HEAD",
        "HEAD~1",
        "HEAD~2",
        "HEAD~1^2",
        "HEAD~1^2~1",
        "HEAD~3",
        "v1",
    ];
    let cases: Vec<(&[&str], NameRevOptions)> = vec![
        (&[], NameRevOptions::new()),
        (&["--tags"], NameRevOptions::new().tags(true)),
        (
            &["--tags", "--name-only"],
            NameRevOptions::new().tags(true).name_only(true),
        ),
        (&["--refs=main"], NameRevOptions::new().refs("main")),
        (&["--exclude=light"], NameRevOptions::new().exclude("light")),
    ];
    for (args, options) in cases {
        let ids: Vec<_> = revs.iter().map(|r| repo.rev_parse(r).unwrap()).collect();
        let ours = repo.name_revs(&ids, &options.name_only(true)).unwrap();
        for (id, ours) in ids.iter().zip(ours) {
            let mut git_args = vec!["name-rev", "--name-only", "--undefined"];
            git_args.extend_from_slice(args);
            let hex = id.to_hex();
            git_args.push(&hex);
            let git = String::from_utf8(fx.git_stdout(&git_args)).unwrap();
            let ours = ours.map_or_else(|| "undefined".to_owned(), |n| n.to_string());
            assert_eq!(ours, git.trim_end(), "{args:?} {hex}");
        }
    }
    let head = repo.rev_parse("HEAD~1").unwrap();
    assert_eq!(repo.name_rev(&head).unwrap().unwrap(), "tags/light");
}
