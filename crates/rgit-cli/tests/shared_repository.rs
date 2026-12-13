// SPDX-License-Identifier: MIT
//! Differential test of `core.sharedRepository`: the modes of every file and
//! directory that git and rgit create (git directory, work tree, a linked
//! work tree, a bundle, a bare push target, a clone), after each of a long
//! list of commands, for four umasks and the settings `umask`, `group`,
//! `all`, `0600`, `0640` and `0660`. The work tree must stay untouched by
//! the setting.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

use rgit_difftest::Fixture;

const SCRIPT: &str = include_str!("shared_repository.sh");

/// Runs the script with `bin` in `out` and returns the step listings.
fn run(script: &Path, bin: &Path, out: &Path, umask: &str, setting: &str) -> Vec<(String, String)> {
    Command::new("bash")
        .arg(script)
        .arg(bin)
        .arg(out)
        .arg(umask)
        .arg(setting)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .expect("bash runs");
    let mut steps: Vec<(String, String)> = std::fs::read_dir(out)
        .expect("output directory")
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            let step = name.strip_prefix("snap.")?.to_owned();
            let text = std::fs::read_to_string(out.join(&name)).ok()?;
            Some((step, text))
        })
        .collect();
    steps.sort();
    steps
}

fn check(umask: &str) {
    let fx = Fixture::new().rgit(env!("CARGO_BIN_EXE_rgit"));
    if fx.is_skipped() {
        return;
    }
    let git = fx.reference_git().to_path_buf();
    let rgit = Path::new(env!("CARGO_BIN_EXE_rgit")).to_path_buf();
    let dir = fx.work_dir().join(format!("shared-{umask}"));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let script = dir.join("shared_repository.sh");
    std::fs::write(&script, SCRIPT).expect("script");
    let mut failures = Vec::new();
    for setting in ["false", "group", "all", "0600", "0640", "0660"] {
        let g = run(
            &script,
            &git,
            &dir.join(format!("g-{setting}")),
            umask,
            setting,
        );
        let r = run(
            &script,
            &rgit,
            &dir.join(format!("r-{setting}")),
            umask,
            setting,
        );
        assert!(!g.is_empty(), "git produced no listing");
        for ((step, want), (rstep, got)) in g.iter().zip(&r) {
            assert_eq!(step, rstep, "same steps");
            if want != got {
                let first = want
                    .lines()
                    .zip(got.lines())
                    .find(|(a, b)| a != b)
                    .map(|(a, b)| format!("git `{a}`, rgit `{b}`"))
                    .unwrap_or_else(|| "different lengths".to_owned());
                failures.push(format!(
                    "umask {umask} setting {setting} after {step}: {first}"
                ));
                // Later steps repeat the same difference.
                break;
            }
        }
        assert_eq!(g.len(), r.len(), "rgit stopped early with {setting}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn umask_002() {
    check("002");
}

#[test]
fn umask_022() {
    check("022");
}

#[test]
fn umask_027() {
    check("027");
}

#[test]
fn umask_077() {
    check("077");
}
