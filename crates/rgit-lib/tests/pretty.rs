// SPDX-License-Identifier: MIT
//! Commits as text, notes and the text filters of `log` with mailmap and
//! output encoding (#728) against the reference `git`.

use rgit::{Error, LogOptions, NoteOptions, OpenOptions, Repository};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// Commits with trailers, a merge, a tag, a note, a mailmap and a commit
/// stored in ISO-8859-1.
fn history() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "one\n")
        .git(["add", "."])
        .git([
            "commit",
            "-q",
            "-m",
            "first commit",
            "-m",
            "Body line one\n\twith a tab",
            "-m",
            "Signed-off-by: A U Thor <author@example.com>\nReviewed-by: R <r@e>",
        ])
        .git(["tag", "-a", "-m", "release", "v1"])
        .tick()
        .git(["switch", "-q", "-c", "side"])
        .write("b.txt", "side\n")
        .git(["add", "b.txt"])
        .git(["commit", "-q", "-m", "side work"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "two\n")
        .git(["commit", "-q", "-am", "second commit"])
        .tick()
        .git(["merge", "-q", "--no-edit", "side"])
        .git(["notes", "add", "-m", "a note\nwith two lines", "side"])
        .git(["config", "user.name", "Nora Notes"])
        .git(["config", "user.email", "nora@example.com"])
        .write(
            ".mailmap",
            "Mapped Name <mapped@example.com> <ada@example.com>\n",
        )
        .git(["config", "i18n.commitEncoding", "ISO-8859-1"])
        .write("msg", b"caf\xe9 latin\n".as_slice())
        .git(["commit", "-q", "--allow-empty", "-F", "msg"])
        .git(["config", "--unset", "i18n.commitEncoding"])
}

const FORMATS: &[&str] = &[
    "oneline",
    "short",
    "medium",
    "full",
    "fuller",
    "raw",
    "email",
    "mboxrd",
    "reference",
    "%H %h %T %t %P %p",
    "%an <%ae> %aN <%aE> %al %aL",
    "%cn %ce %cN %cd %cD %cr %ct %ci %cI %cs",
    "%ad|%aD|%at|%ai|%aI|%as|%ah",
    "%s%n%b%n--%n%B",
    "%f %e",
    "%N",
    "%d|%D",
    "%(decorate:prefix=[,suffix=],separator=;)",
    "%(trailers)",
    "%(trailers:key=Signed-off-by,valueonly,separator=%x2C )",
    "%(trailers:only,unfold)",
    "%<(20)%s|%>(12,trunc)%an|%><(9)%h",
    "%w(20,2,4)%B",
    "format:%h%n%s",
    "tformat:%h",
    "%G?",
    "%(describe)",
    "%(describe:tags=1,abbrev=4)",
];

#[test]
fn formats_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let mut failed = Vec::new();
    for rev in ["HEAD", "HEAD~1", "HEAD~2", "side", "v1"] {
        let id = repo.rev_parse(format!("{rev}^{{commit}}")).unwrap();
        for format in FORMATS {
            let git = fx.git_stdout([
                "log",
                "-1",
                "--no-decorate",
                &format!("--pretty={format}"),
                &id.to_hex(),
            ]);
            let ours = repo.format_commit(&id, format).unwrap();
            if ours != git {
                failed.push(format!(
                    "{rev} {format}:\n  git:  {:?}\n  ours: {:?}",
                    String::from_utf8_lossy(&git),
                    ours
                ));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn format_options_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let id = repo.rev_parse("HEAD~1").unwrap();
    let cases: &[(&[&str], CommitFormatSetup)] = &[
        (&["--pretty=medium", "--date=iso"], |f| {
            f.date_format("iso").unwrap()
        }),
        (&["--pretty=medium", "--notes"], |f| f.notes(true)),
        (&["--pretty=medium", "--no-use-mailmap"], |f| {
            f.mailmap(false)
        }),
        (&["--pretty=medium", "--abbrev-commit"], |f| {
            f.abbrev_commit(true)
        }),
        (&["--format=%ad %s", "--date=relative"], |f| {
            f.date_format("relative").unwrap()
        }),
    ];
    for (args, setup) in cases {
        let mut git_args = vec!["log", "-1", "--no-decorate"];
        git_args.extend_from_slice(args);
        let hex = id.to_hex();
        git_args.push(&hex);
        let git = fx.git_stdout(&git_args);
        let format = args[0]
            .strip_prefix("--pretty=")
            .or_else(|| args[0].strip_prefix("--format="))
            .unwrap();
        let format = setup(repo.commit_format(format).unwrap());
        assert_eq!(format.format(&id).unwrap(), git, "{args:?}");
    }
}

type CommitFormatSetup = fn(rgit::CommitFormat<'_>) -> rgit::CommitFormat<'_>;

#[test]
fn encoding_is_converted() {
    let fx = history().git(["config", "i18n.logOutputEncoding", "UTF-8"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let head = repo.rev_parse("HEAD").unwrap();
    for format in ["%s", "medium"] {
        let git = fx.git_stdout(["log", "-1", &format!("--pretty={format}"), "HEAD"]);
        assert_eq!(repo.format_commit(&head, format).unwrap(), git);
    }
    let latin = repo
        .commit_format("%s")
        .unwrap()
        .encoding("ISO-8859-1")
        .format(&head)
        .unwrap();
    assert_eq!(latin, b"caf\xe9 latin\n".as_slice());
}

#[test]
fn bad_formats_are_errors() {
    let fx = history().git(["config", "pretty.loop", "loop"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    for format in ["no-such-format", "loop"] {
        let err = repo.commit_format(format).unwrap_err();
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
        let git = fx.git_output(["log", "-1", &format!("--pretty={format}")]);
        let stderr = String::from_utf8_lossy(&git.stderr);
        assert_eq!(stderr.trim_end(), format!("fatal: {err}"));
    }
}

#[test]
fn log_filters_use_mailmap_and_encoding() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let ids = |options: LogOptions| -> Vec<String> {
        repo.log(options)
            .unwrap()
            .map(|c| c.unwrap().id.to_hex())
            .collect()
    };
    let git_ids = |args: &[&str]| -> Vec<String> {
        let mut all = vec!["log", "--format=%H"];
        all.extend_from_slice(args);
        String::from_utf8(fx.git_stdout(&all))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        ids(LogOptions::new().author("Mapped")),
        git_ids(&["--author=Mapped"])
    );
    assert!(!ids(LogOptions::new().author("Mapped")).is_empty());
    assert_eq!(
        ids(LogOptions::new().author("Mapped").use_mailmap(false)),
        git_ids(&["--author=Mapped", "--no-use-mailmap"])
    );
    assert_eq!(
        ids(LogOptions::new().grep("café")),
        git_ids(&["--grep=café"])
    );
    assert!(!ids(LogOptions::new().grep("café")).is_empty());
}

#[test]
fn notes_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    assert_eq!(repo.notes_ref(), "refs/notes/commits");
    let listed: String = repo
        .notes(None)
        .unwrap()
        .iter()
        .map(|n| format!("{} {}\n", n.blob.to_hex(), n.object.to_hex()))
        .collect();
    assert_eq!(listed.as_bytes(), fx.git_stdout(["notes", "list"]));
    let side = repo.rev_parse("side").unwrap();
    assert_eq!(
        repo.note(&side).unwrap().unwrap(),
        fx.git_stdout(["notes", "show", "side"])
    );
    assert!(
        repo.note(&repo.rev_parse("HEAD").unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn note_changes_are_seen_by_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let head = repo.rev_parse("HEAD").unwrap();
    let head1 = repo.rev_parse("HEAD~1").unwrap();
    let opts = NoteOptions::new();
    repo.add_note(&head, "  library note  \n\n\n", &opts)
        .unwrap();
    assert_eq!(
        fx.git_stdout(["notes", "show", "HEAD"]),
        b"  library note\n".as_slice()
    );
    // An existing note needs `force`.
    let err = repo.add_note(&head, "again", &opts).unwrap_err();
    assert!(matches!(err, Error::Refused { .. }));
    assert!(err.to_string().starts_with("Cannot add notes."));
    repo.add_note(&head, "again", &opts.clone().force(true))
        .unwrap();
    assert_eq!(
        fx.git_stdout(["notes", "show", "HEAD"]),
        b"again\n".as_slice()
    );
    // Copy and remove, in another ref.
    let review = NoteOptions::new().notes_ref("review");
    repo.add_note(&head1, "looks good", &review).unwrap();
    repo.copy_note(&head1, &head, &review).unwrap();
    assert_eq!(
        fx.git_stdout(["notes", "--ref=review", "show", "HEAD"]),
        b"looks good\n".as_slice()
    );
    assert!(repo.remove_note(&head1, &review).unwrap());
    assert!(!repo.remove_note(&head1, &review).unwrap());
    let listed: String = repo
        .notes(Some("review"))
        .unwrap()
        .iter()
        .map(|n| format!("{} {}\n", n.blob.to_hex(), n.object.to_hex()))
        .collect();
    assert_eq!(
        listed.as_bytes(),
        fx.git_stdout(["notes", "--ref=review", "list"])
    );
    // The commits and reflog entries look like git's.
    let log = fx.git_stdout(["log", "--format=%s", "refs/notes/review"]);
    assert_eq!(
        log,
        b"Notes removed by 'git notes remove'\nNotes added by 'git notes copy'\nNotes added by 'git notes add'\n"
            .as_slice()
    );
}
