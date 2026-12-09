// SPDX-License-Identifier: MIT
//! Removing a file or directory that another process holds, asking whether
//! to try again, as Git for Windows does.
//!
//! Observed with Git for Windows 2.56.1: an `unlink` or `rmdir` that the
//! system refuses (another process has the file open, a process runs in
//! the directory) is not retried by itself. Instead it asks `Unlink of
//! file 'PATH' failed. Should I try again?` or `Deletion of directory
//! 'PATH' failed. Should I try again?`, as often as the answer is yes. The
//! program named by `GIT_ASK_YESNO` is run with the question as its only
//! argument (exit status 0 is yes); without it a terminal on standard
//! input and error gets `QUESTION (y/n) ` and a line of answer (`y` is
//! yes). Without either the error stands at once. `PATH` is the path as
//! the command knows it, relative to where it runs. Other platforms do
//! not ask: the functions are `remove_file` and `std::fs::remove_dir`.

use std::io;
use std::path::Path;

/// [`crate::remove_file`], asking before giving up on a file in use.
/// `shown` gives the path as the question names it (called only to ask).
///
/// # Errors
/// If the file cannot be removed, or the answer is no.
pub fn remove_file_asking(path: impl AsRef<Path>, shown: impl Fn() -> Vec<u8>) -> io::Result<()> {
    let path = path.as_ref();
    #[cfg(windows)]
    {
        retry_asking(
            yes,
            || {
                format!(
                    "Unlink of file '{}' failed. Should I try again?",
                    String::from_utf8_lossy(&shown())
                )
            },
            || crate::remove_file(path),
        )
        // Git for Windows words a file in use (sharing violation) as
        // "Invalid argument" when it cannot be unlinked.
        .map_err(|e| match e.raw_os_error() {
            Some(32) => io::Error::from_raw_os_error(87),
            _ => e,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = shown;
        crate::remove_file(path)
    }
}

/// `std::fs::remove_dir`, asking before giving up on a directory in use.
/// `shown` gives the path as the question names it (called only to ask).
///
/// # Errors
/// If the directory cannot be removed, or the answer is no.
pub fn remove_dir_asking(path: impl AsRef<Path>, shown: impl Fn() -> Vec<u8>) -> io::Result<()> {
    let path = path.as_ref();
    #[cfg(windows)]
    {
        retry_asking(
            yes,
            || {
                format!(
                    "Deletion of directory '{}' failed. Should I try again?",
                    String::from_utf8_lossy(&shown())
                )
            },
            || std::fs::remove_dir(path),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = shown;
        std::fs::remove_dir(path)
    }
}

/// Runs `op` again for as long as it fails because the object is in use
/// and the answer to `question` is yes.
#[cfg(windows)]
fn retry_asking(
    mut yes: impl FnMut(&str) -> bool,
    question: impl Fn() -> String,
    mut op: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    loop {
        match op() {
            // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION,
            // ERROR_LOCK_VIOLATION: in use or not allowed; not "not found"
            // or "directory not empty", which no waiting cures.
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                if !yes(&question()) {
                    return Err(e);
                }
            }
            r => return r,
        }
    }
}

#[cfg(windows)]
fn yes(question: &str) -> bool {
    use std::io::{BufRead, IsTerminal, Write};
    if let Some(program) = std::env::var_os("GIT_ASK_YESNO").filter(|p| !p.is_empty()) {
        return std::process::Command::new(program)
            .arg(question)
            .status()
            .is_ok_and(|s| s.success());
    }
    if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        return false;
    }
    let mut err = io::stderr();
    let _ = write!(err, "{question} (y/n) ");
    let _ = err.flush();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).is_ok_and(|n| n > 0)
        && line.trim_start().starts_with(['y', 'Y'])
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_file_in_use_is_asked_about_until_the_answer_is_no() {
        let dir = std::env::temp_dir().join(format!("rgit-fs-ask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("held");
        std::fs::write(&file, "x").unwrap();
        // Open without sharing delete: removing it fails while held.
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1 | 2)
                .open(&file)
                .unwrap()
        };
        let mut asked = Vec::new();
        let mut answers = [true, true, false].into_iter();
        let r = retry_asking(
            |q| {
                asked.push(q.to_string());
                answers.next().unwrap()
            },
            || "Unlink?".to_string(),
            || std::fs::remove_file(&file),
        );
        assert!(r.is_err());
        assert_eq!(asked, ["Unlink?"; 3]);
        drop(held);
        remove_file_asking(&file, || b"held".to_vec()).unwrap();
        // Not in use: nothing is asked, a missing file is `NotFound`.
        let e = remove_file_asking(&file, || b"held".to_vec()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
