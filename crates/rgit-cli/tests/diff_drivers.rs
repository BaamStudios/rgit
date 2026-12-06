// SPDX-License-Identifier: MIT
//! Differential tests of diff drivers against the reference git: the
//! `diff` attribute (`-diff`, `diff`, `diff=<driver>`), hunk headers from
//! `diff.<driver>.xfuncname` / `.funcname` and the built-in drivers,
//! textconv, external diff programs, blob diffs, `--output` and
//! `cat-file --textconv` / `--filters`.

use rgit_difftest::{Check, Fixture, Normalizer};

/// Numbered filler lines so that hunks start well below the header line.
fn filler(n: usize) -> String {
    (1..=n).map(|i| format!("    step({i});\n")).collect()
}

/// One small source file per language: a header line, a body, and the
/// line `CHANGE` that the test edits.
fn samples() -> Vec<(&'static str, String)> {
    let body = filler(6);
    vec![
        (
            "a.c",
            format!("int main(void)\n{{\n{body}    CHANGE;\n}}\n"),
        ),
        (
            "b.cpp",
            format!(
                "namespace ns {{\nclass Shape : public Base\n{{\npublic:\n{body}    CHANGE;\n}};\n}}\n"
            ),
        ),
        (
            "c.py",
            format!("class Thing:\n    def run(self, x):\n{body}        CHANGE\n"),
        ),
        (
            "d.rs",
            format!(
                "impl<T> Holder<T> {{\n    pub fn take(&mut self) -> T {{\n{body}        CHANGE\n    }}\n}}\n"
            ),
        ),
        ("e.sh", format!("setup_env() {{\n{body}    CHANGE\n}}\n")),
        (
            "f.go",
            format!("func (s *Server) Serve(addr string) error {{\n{body}    CHANGE\n}}\n"),
        ),
        (
            "g.java",
            format!(
                "public class Main {{\n    public static void go(String[] args) {{\n{body}        CHANGE;\n    }}\n}}\n"
            ),
        ),
        (
            "h.md",
            format!("# Title\n\nintro\n\n## Usage\n\n{body}CHANGE\n"),
        ),
        ("i.tex", format!("\\section{{Intro}}\n{body}CHANGE\n")),
        (
            "j.css",
            format!("div.box > p {{\n{body}    color: CHANGE;\n}}\n"),
        ),
        ("k.pl", format!("sub handler {{\n{body}    CHANGE;\n}}\n")),
        (
            "l.rb",
            format!("module Outer\n  def greet(name)\n{body}    CHANGE\n  end\nend\n"),
        ),
        ("m.ini", format!("[section \"one\"]\n{body}key = CHANGE\n")),
        (
            "n.php",
            format!(
                "class Foo {{\n    public function bar() {{\n{body}        CHANGE;\n    }}\n}}\n"
            ),
        ),
        ("o.scm", format!("(define (square x)\n{body}  CHANGE)\n")),
        (
            "p.cs",
            format!(
                "class Program\n{{\n    static void Main(string[] args)\n    {{\n{body}        CHANGE;\n    }}\n}}\n"
            ),
        ),
    ]
}

const ATTRIBUTES: &str = "*.c diff=cpp\n*.cpp diff=cpp\n*.py diff=python\n*.rs diff=rust\n\
*.sh diff=bash\n*.go diff=golang\n*.java diff=java\n*.md diff=markdown\n*.tex diff=tex\n\
*.css diff=css\n*.pl diff=perl\n*.rb diff=ruby\n*.ini diff=ini\n*.php diff=php\n\
*.scm diff=scheme\n*.cs diff=csharp\n";

fn fixture() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write(".gitattributes", ATTRIBUTES)
        .write("bin", b"one\n\0two\n".as_slice())
        .write("plain.txt", format!("first line\n{}", filler(8)))
        .write_executable("hex", "#!/bin/sh\ntr '\\000' 'Z' <\"$1\"\n")
        .write_executable("ext", "#!/bin/sh\necho \"$# $1 $3 $4 $6 $7 $8\"\n");
    for (name, text) in samples() {
        fx = fx.write(name, text);
    }
    let mut fx = fx
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("bin", b"one\n\0three\n".as_slice())
        .write(
            "plain.txt",
            format!(
                "first line\n{}",
                filler(8).replace("step(7)", "step(seven)")
            ),
        );
    for (name, text) in samples() {
        fx = fx.write(name, text.replace("CHANGE", "CHANGED"));
    }
    fx
}

#[test]
fn builtin_hunk_headers_match_git() {
    let mut fx = fixture();
    let mut failures = Vec::new();
    for (name, _) in samples() {
        for args in [&["diff", "-U1"][..], &["diff", "-U3"], &["diff", "-U0"]] {
            let mut argv = args.to_vec();
            argv.push(name);
            if let Err(m) = fx.compare(&argv).checks(Check::OUTPUT).try_run() {
                failures.push(format!("{argv:?}\n{}", m.report()));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn attributes_and_configured_patterns_match_git() {
    let mut fx = fixture();
    let mut failures = Vec::new();
    let cases: &[&[&str]] = &[
        &["diff"],
        &["diff", "--stat"],
        &["diff", "--numstat"],
        &["diff", "-a", "bin"],
        &["diff", "--text", "--stat", "bin"],
        &["-c", "diff.cpp.xfuncname=^(int) main", "diff", "a.c"],
        &["-c", "diff.cpp.funcname=^\\(int\\) main", "diff", "a.c"],
        &["-c", "diff.cpp.xfuncname=!^int\nstep", "diff", "a.c"],
        &["-c", "diff.cpp.xfuncname=(", "diff", "a.c"],
        &["-c", "diff.cpp.xfuncname=^int\n!main", "diff", "a.c"],
        &["-c", "diff.cpp.algorithm=patience", "diff", "a.c"],
        &["diff-files", "-p"],
        &["diff-index", "-p", "HEAD"],
        &["diff", "HEAD:a.c", "HEAD:c.py"],
        &["diff", "--stat", "HEAD:a.c", "HEAD:c.py"],
        &["diff", "-R", "HEAD:a.c", "HEAD:c.py"],
    ];
    for argv in cases {
        if let Err(m) = fx.compare(*argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn diff_attribute_values_match_git() {
    let mut failures = Vec::new();
    for attrs in [
        "plain.txt -diff\n",
        "bin diff\n",
        "plain.txt diff=nobody\n",
        "* binary\n",
    ] {
        let mut fx = fixture().write(".gitattributes", attrs);
        for argv in [&["diff"][..], &["diff", "--stat"], &["diff", "--numstat"]] {
            if let Err(m) = fx.compare(argv).checks(Check::OUTPUT).try_run() {
                failures.push(format!("{attrs:?} {argv:?}\n{}", m.report()));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn textconv_matches_git() {
    let mut fx = fixture().write(".gitattributes", "bin diff=hex\nplain.txt diff=up\n");
    let mut failures = Vec::new();
    let cases: &[&[&str]] = &[
        &["-c", "diff.hex.textconv=./hex", "diff"],
        &["-c", "diff.hex.textconv=./hex", "diff", "--stat"],
        &["-c", "diff.hex.textconv=./hex", "diff", "--no-textconv"],
        &[
            "-c",
            "diff.hex.textconv=./hex",
            "-c",
            "diff.hex.binary=true",
            "diff",
        ],
        &["-c", "diff.hex.textconv=./hex", "diff-files", "-p"],
        &[
            "-c",
            "diff.hex.textconv=./hex",
            "diff-files",
            "-p",
            "--textconv",
        ],
        &["-c", "diff.up.textconv=tr a-z A-Z <", "diff", "plain.txt"],
        &[
            "-c",
            "diff.up.textconv=sed s/seven/7/ <",
            "diff",
            "--exit-code",
            "plain.txt",
        ],
        &[
            "-c",
            "diff.up.textconv=sed s/seven/7/ <",
            "diff",
            "--quiet",
            "plain.txt",
        ],
        &["-c", "diff.hex.textconv=false", "diff"],
        &[
            "-c",
            "diff.hex.textconv=./hex",
            "cat-file",
            "--textconv",
            "HEAD:bin",
        ],
        &[
            "-c",
            "diff.hex.textconv=./hex",
            "cat-file",
            "--textconv",
            ":bin",
        ],
        &[
            "-c",
            "diff.hex.textconv=./hex",
            "cat-file",
            "--textconv",
            "HEAD:a.c",
        ],
        &["cat-file", "--textconv", "HEAD"],
        &["cat-file", "--textconv", "HEAD:nothere"],
        &["cat-file", "--filters", "HEAD:plain.txt"],
    ];
    for argv in cases {
        if let Err(m) = fx.compare(*argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Arguments and environment of one external-diff case.
type ExtCase<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)]);

#[test]
fn external_diff_matches_git() {
    let mut fx = fixture();
    let mut failures = Vec::new();
    // Temporary file names differ between the programs.
    let cases: &[ExtCase] = &[
        (&["diff"], &[("GIT_EXTERNAL_DIFF", "./ext")]),
        (
            &["diff", "--no-ext-diff", "plain.txt"],
            &[("GIT_EXTERNAL_DIFF", "./ext")],
        ),
        (
            &["diff-files", "-p", "plain.txt"],
            &[("GIT_EXTERNAL_DIFF", "./ext")],
        ),
        (
            &["diff-files", "-p", "--ext-diff"],
            &[("GIT_EXTERNAL_DIFF", "./ext")],
        ),
        (&["diff"], &[("GIT_EXTERNAL_DIFF", "false")]),
        (&["diff", "--quiet"], &[("GIT_EXTERNAL_DIFF", "false")]),
        (
            &["diff", "--quiet"],
            &[
                ("GIT_EXTERNAL_DIFF", "false"),
                ("GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE", "true"),
            ],
        ),
        (&["-c", "diff.external=./ext", "diff", "HEAD"], &[]),
        (&["-c", "diff.cpp.command=./ext", "diff"], &[]),
        (
            &["-c", "diff.cpp.command=./ext", "diff", "a.c"],
            &[("GIT_EXTERNAL_DIFF", "echo")],
        ),
    ];
    for (argv, env) in cases {
        let mut c = fx.compare(*argv).checks(Check::OUTPUT);
        for (k, v) in *env {
            c = c.env(k, v);
        }
        if let Err(m) = c.try_run() {
            failures.push(format!("{env:?} {argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn external_diff_of_rename() {
    fixture()
        .git(["mv", "plain.txt", "moved.txt"])
        .compare(["diff", "--cached", "-M"])
        .env("GIT_EXTERNAL_DIFF", "./ext")
        .checks(Check::OUTPUT)
        .run();
}

/// The program gets the work tree file as git names it: with
/// `--relative` the path from the top (it runs there), with `--no-index`
/// the files as given, plus the new name when the names differ.
#[test]
fn external_diff_file_names() {
    let fx = || {
        Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q"])
            .write("sub/f", "a\n")
            .write("top", "t\n")
            .write_executable("ext", "#!/bin/sh\necho \"$# $1 $5 $8\"\n")
            .write_executable("all", "#!/bin/sh\necho \"$*\"\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "one"])
            .write("sub/f", "b\n")
            .write("top", "u\n")
            .write("x", "same\n")
            .write_executable("y", "same\n")
    };
    for (dir, argv) in [
        ("", &["diff", "--relative=sub"][..]),
        ("sub", &["diff", "--relative"]),
        ("", &["diff", "--no-index", "x", "y"]),
    ] {
        // The program runs at the top of the work tree.
        let prog = if argv.contains(&"--no-index") {
            "./all"
        } else {
            "./ext"
        };
        fx().compare(argv)
            .in_dir(dir)
            .env("GIT_EXTERNAL_DIFF", prog)
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn output_option() {
    let mut fx = fixture();
    fx.compare(["diff", "--output=out.txt", "--stat"])
        .normalize_state(Normalizer::drop_lines("^index "))
        .run();
    fx.compare(["diff", "--output=out.txt"])
        .env("GIT_EXTERNAL_DIFF", "./ext")
        .run();
}

/// `diff.<driver>.cachetextconv` (t4042): the converted text of blobs is
/// kept in `refs/notes/textconv/<driver>`; a cache written by git is
/// used by rgit without running the filter, a changed command line
/// invalidates it, and work-tree files are not cached.
#[test]
fn textconv_cache_matches_git() {
    let helper = "#!/bin/sh\necho \"converted: $(cat \"$1\")\"\necho ran >>helper.out\n";
    let with = |cmd: &'static str, args: &[&'static str]| -> Vec<&'static str> {
        let mut v = vec!["-c", cmd, "-c", "diff.magic.cachetextconv=true"];
        v.extend_from_slice(args);
        v
    };
    let conv = "diff.magic.textconv=./helper";
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write_executable("helper", helper)
        .write("foo.bin", "foo content 1\n")
        .write("bar.bin", "bar content 1\n")
        .git(["add", "foo.bin", "bar.bin"])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("foo.bin", "foo content 2\n")
        .write("bar.bin", "bar content 2\n")
        .git(["commit", "-q", "-a", "-m", "two"])
        .write(".gitattributes", "*.bin diff=magic\n");
    // The first run fills the cache (the same notes commit as git's).
    fx = fx.same(with(conv, &["diff", "HEAD^", "HEAD"]));
    // A cache git wrote is used: the helper does not run again.
    fx = fx.same(with(conv, &["diff", "HEAD^", "HEAD"]));
    fx = fx.same(with(
        conv,
        &[
            "log",
            "--no-walk",
            "-p",
            "refs/notes/textconv/magic",
            "HEAD",
        ],
    ));
    // A work-tree file is converted but not cached.
    fx = fx.write("foo.bin", "foo content 3\n");
    fx = fx.same(with(conv, &["diff"]));
    // Another command line starts a new cache.
    let _ = fx.same(with(
        "diff.magic.textconv=sh ./helper",
        &["diff", "HEAD^", "HEAD"],
    ));
}

/// Outside a repository `diff --no-index` still applies diff drivers
/// from the global attributes file (t4042 "caching is silently ignored
/// outside repo").
#[test]
fn no_index_outside_repository_uses_global_attributes() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .write("attr", "* diff=test\n")
        .write("one", "one\n")
        .write("two", "two\n");
    let work = fx.work_dir();
    let attr = format!("core.attributesFile={}", work.join("attr").display());
    let ceiling = work.parent().expect("parent").to_path_buf();
    for extra in [&[][..], &["-c", "diff.test.cachetextconv=true"]] {
        let mut argv = vec!["-c", attr.as_str(), "-c", "diff.test.textconv=tr a-z A-Z <"];
        argv.extend_from_slice(extra);
        argv.extend(["diff", "--no-index", "one", "two"]);
        fx.compare(&argv)
            .checks(Check::OUTPUT)
            .env("GIT_CEILING_DIRECTORIES", &ceiling)
            .run();
    }
}

/// `log`, `show` and `diff <commit> <commit>` do not read the index, so
/// a `.gitattributes` file that is only in the index (deleted from the
/// work tree) does not count there; `diff <commit>` against the work
/// tree uses it.
#[test]
fn index_attributes_only_where_the_index_is_read() {
    let mut fx = fixture()
        .write(".gitattributes", "plain.txt diff=up\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "second"])
        .remove(".gitattributes");
    let mut failures = Vec::new();
    let cases: &[&[&str]] = &[
        &["log", "-p", "-1", "--", "plain.txt"],
        &["show", "HEAD", "--", "plain.txt"],
        &["diff", "HEAD^", "HEAD", "--", "plain.txt"],
        &["diff", "HEAD^", "--", "plain.txt"],
        &["diff-tree", "-p", "--textconv", "HEAD", "--", "plain.txt"],
    ];
    for case in cases {
        let mut argv = vec!["-c", "diff.up.textconv=tr a-z A-Z <"];
        argv.extend_from_slice(case);
        if let Err(m) = fx.compare(&argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The program gets the work tree file for a side with its contents only
/// where git read the index; between two commits, for blobs and in
/// `log`/`show` it gets temporary files. Its output in `log`, `show` and
/// `diff-tree` comes after the commit it belongs to.
#[test]
fn external_diff_files_and_order_per_command() {
    let fx = || {
        Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q"])
            .write_executable(
                "kind",
                "#!/bin/sh\nk() { case $1 in /dev/null) echo null;; /* | [A-Za-z]:*) echo tmp;; *) echo \"$1\";; esac; }\necho \"$1 $(k \"$2\") $(k \"$5\")\"\n",
            )
            .write("a", "one\n")
            .git(["add", "a"])
            .git(["commit", "-q", "-m", "one"])
            .tick()
            .write("a", "two\n")
            .write("b", "bee\n")
            .git(["add", "a", "b"])
            .git(["commit", "-q", "-m", "two"])
    };
    let mut failed = Vec::new();
    for argv in [
        &["diff", "HEAD~1", "HEAD"][..],
        &["diff", "HEAD~1..HEAD"],
        &["diff", "HEAD~1:a", "HEAD:a"],
        &["diff", "HEAD~1"],
        &["diff", "--cached", "HEAD~1"],
        &["diff-index", "-p", "--ext-diff", "HEAD~1"],
        &["diff-tree", "-p", "--ext-diff", "HEAD~1", "HEAD"],
        &["diff-tree", "-p", "--ext-diff", "HEAD"],
        &["diff-tree", "-p", "--ext-diff", "--root", "-r", "HEAD~1"],
        &["log", "-p", "--ext-diff", "--format=%s"],
        &["log", "-p", "--stat", "--ext-diff", "--format=%s"],
        &["show", "--ext-diff"],
    ] {
        if let Err(m) = fx()
            .compare(argv)
            .env("GIT_EXTERNAL_DIFF", "./kind")
            .checks(Check::OUTPUT)
            .try_run()
        {
            failed.push(m.to_string());
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

/// `format-patch --ext-diff` puts the program's output into the patch
/// (temporary files, as in git); `log --graph --ext-diff` draws no graph
/// beside it.
#[test]
fn external_diff_in_format_patch_and_graphs() {
    let fx = || {
        Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q", "-b", "main"])
            .write_executable(
                "kind",
                "#!/bin/sh\nk() { case $1 in /dev/null) echo null;; /* | [A-Za-z]:*) echo tmp;; *) echo \"$1\";; esac; }\necho \"$1 $(k \"$2\") $(k \"$5\")\"\nprintf 'no newline'\n",
            )
            .write("a", "one\n")
            .git(["add", "a"])
            .git(["commit", "-q", "-m", "one"])
            .tick()
            .git(["checkout", "-q", "-b", "side"])
            .write("b", "bee\n")
            .git(["add", "b"])
            .git(["commit", "-q", "-m", "side"])
            .tick()
            .git(["checkout", "-q", "main"])
            .write("a", "two\n")
            .git(["commit", "-q", "-a", "-m", "two"])
            .tick()
            .git(["merge", "-q", "--no-edit", "side"])
            .tick()
            .write("a", "three\n")
            .git(["commit", "-q", "-a", "-m", "three"])
    };
    let mut failed = Vec::new();
    for argv in [
        &[
            "format-patch",
            "--stdout",
            "--signature=s",
            "--ext-diff",
            "-2",
        ][..],
        &[
            "format-patch",
            "--stdout",
            "--signature=s",
            "--ext-diff",
            "--no-stat",
            "-1",
        ],
        &["format-patch", "--stdout", "--signature=s", "-1"],
        &["log", "--graph", "-p", "--ext-diff", "--format=%s"],
        &["log", "--graph", "-p", "--ext-diff", "--stat"],
        &["log", "--graph", "-p", "-m", "--ext-diff", "--oneline"],
        &["log", "--graph", "-p", "-m", "--ext-diff"],
        &["log", "--graph", "-p", "-c", "--ext-diff"],
        &[
            "log",
            "--graph",
            "-p",
            "--ext-diff",
            "--oneline",
            "--first-parent",
        ],
    ] {
        if let Err(m) = fx()
            .compare(argv)
            .env("GIT_EXTERNAL_DIFF", "./kind")
            .checks(Check::OUTPUT)
            .try_run()
        {
            failed.push(m.to_string());
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}
