// SPDX-License-Identifier: MIT
//! Credential helpers through the library, compared with `git credential`
//! of the reference git on the same repository.

use std::io::Write;
use std::process::{Command, Stdio};

use rgit::{Credential, Credentials, Error, OpenOptions};
use rgit_difftest::Fixture;

/// `git credential <action>` of the reference git with `input`, without
/// the user's configuration and without prompts: (stdout, stderr).
fn git_credential(fx: &Fixture, action: &str, input: &str) -> (String, String) {
    let mut child = Command::new(fx.reference_git())
        .args(["credential", action])
        .current_dir(fx.work_dir())
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run git credential");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

/// `username=` and `password=` of `git credential fill` output.
fn user_and_password(out: &str) -> (Option<String>, Option<String>) {
    let get = |key: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(key).map(str::to_owned))
    };
    (get("username="), get("password="))
}

fn text(v: &Option<rgit::BString>) -> Option<String> {
    v.as_ref().map(|v| v.to_string())
}

const HELPER: &str =
    "!f() { test \"$1\" = get && { echo username=alice; echo password=s3cret; }; }; f";

#[test]
fn fill_asks_the_configured_helper_like_git() {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .git(["config", "credential.helper", HELPER])
        .git(["config", "credential.https://other.example.username", "bob"]);
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    for url in [
        "https://git.example.com/project.git",
        "https://other.example/x",
        "https://carol@git.example.com/",
    ] {
        let cred = repo.fill_credential(url).unwrap();
        let (out, _) = git_credential(&fx, "fill", &format!("url={url}\n\n"));
        assert_eq!(
            (text(&cred.username), text(&cred.password)),
            user_and_password(&out),
            "{url}"
        );
    }
}

#[test]
fn without_a_helper_nothing_is_asked() {
    let fx = Fixture::new().git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let err = repo
        .fill_credential("https://example.com/repo.git")
        .unwrap_err();
    assert!(matches!(err, Error::Credential { .. }), "{err:?}");
    assert_eq!(err.exit_code(), 128);
    // git with prompts switched off says the same.
    let (_, stderr) = git_credential(&fx, "fill", "url=https://example.com/repo.git\n\n");
    assert_eq!(format!("fatal: {err}\n"), stderr);

    // The callback of the repository behaves the same.
    let mut helpers = repo.credential_helpers();
    let mut cred = Credential::new();
    cred.protocol = Some("https".into());
    cred.host = Some("example.com".into());
    assert_eq!(
        helpers.fill(&mut cred).unwrap_err().to_string(),
        err.to_string()
    );
}

#[test]
fn approve_and_reject_reach_the_helpers_like_git() {
    let fx = Fixture::new().git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    let log = fx.work_dir().join("helper.log");
    let helper = format!(
        "!f() {{ echo \"$1\" >>'{0}'; cat >>'{0}'; }}; f",
        log.display()
    );
    let fx = fx.git(["config", "credential.helper", &helper]);
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();

    let mut cred = Credential::new();
    cred.protocol = Some("https".into());
    cred.host = Some("example.com".into());
    cred.username = Some("alice".into());
    cred.password = Some("s3cret".into());
    repo.approve_credential(&cred).unwrap();
    repo.reject_credential(&cred).unwrap();
    let ours = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_file(&log).unwrap();

    let input = "protocol=https\nhost=example.com\nusername=alice\npassword=s3cret\n\n";
    git_credential(&fx, "approve", input);
    git_credential(&fx, "reject", input);
    let theirs = std::fs::read_to_string(&log).unwrap();
    assert_eq!(ours, theirs);
    assert!(ours.starts_with("store\n"), "{ours}");
    assert!(repo.take_diagnostics().is_empty());
}

#[test]
fn configuration_errors_come_with_the_diagnostic_of_git() {
    let fx = Fixture::new().git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    // `helper` without a value.
    let config = fx.work_dir().join(".git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("[credential]\n\thelper\n");
    std::fs::write(&config, text).unwrap();
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let err = repo.fill_credential("https://example.com/").unwrap_err();
    let diagnostics = repo.take_diagnostics();
    let (_, stderr) = git_credential(&fx, "fill", "url=https://example.com/\n\n");
    let ours: Vec<String> = diagnostics
        .iter()
        .map(ToString::to_string)
        .chain([format!("fatal: {err}")])
        .collect();
    // The library names the file with the path the repository was opened
    // with (absolute here), git with the one it found it under.
    let file = |l: &str| match (l.find(" in file '"), l.rfind("' at line ")) {
        (Some(a), Some(b)) => format!("{}{}", &l[..a], &l[b..]),
        _ => l.to_owned(),
    };
    let ours: Vec<String> = ours.iter().map(|l| file(l)).collect();
    let theirs: Vec<String> = stderr.lines().map(file).collect();
    assert_eq!(ours, theirs);
}
