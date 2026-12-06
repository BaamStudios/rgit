// SPDX-License-Identifier: MIT
//! `~/.netrc` credentials: git lets libcurl read them when the URL holds
//! no password (`CURLOPT_NETRC` optional). The file is a list of
//! whitespace-separated tokens: `machine <host>` or `default` starts an
//! entry, `login <name>` and `password <secret>` fill it, `macdef`
//! bodies (up to an empty line) are skipped.

use std::path::Path;

/// The login and password the netrc file `file` (`~/.netrc`,
/// [`crate::HttpOptions::netrc_file`]) holds for `host`; with `user`,
/// only an entry with that login counts.
pub fn lookup(file: &Path, host: &str, user: Option<&str>) -> Option<(String, String)> {
    let text = std::fs::read_to_string(file).ok()?;
    find(&text, host, user)
}

fn find(text: &str, host: &str, user: Option<&str>) -> Option<(String, String)> {
    #[derive(Default)]
    struct Entry {
        machine: Option<String>,
        login: Option<String>,
        password: Option<String>,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let mut words = line.split_whitespace();
        while let Some(w) = words.next() {
            match w {
                "machine" => entries.push(Entry {
                    machine: words.next().map(str::to_string),
                    ..Entry::default()
                }),
                "default" => entries.push(Entry::default()),
                "login" => {
                    if let (Some(e), Some(v)) = (entries.last_mut(), words.next()) {
                        e.login = Some(v.to_string());
                    }
                }
                "password" => {
                    if let (Some(e), Some(v)) = (entries.last_mut(), words.next()) {
                        e.password = Some(v.to_string());
                    }
                }
                "account" => {
                    words.next();
                }
                "macdef" => {
                    for l in lines.by_ref() {
                        if l.trim().is_empty() {
                            break;
                        }
                    }
                    break;
                }
                _ => {}
            }
        }
    }
    entries
        .into_iter()
        .filter(|e| {
            e.machine
                .as_deref()
                .is_none_or(|m| m.eq_ignore_ascii_case(host))
        })
        .filter(|e| user.is_none_or(|u| e.login.as_deref() == Some(u)))
        .find_map(|e| Some((e.login?, e.password?)))
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn entries() {
        let t = "machine a login u password p\nmachine 127.0.0.1\n login user@host\n password pass@host\n";
        assert_eq!(
            find(t, "127.0.0.1", None),
            Some(("user@host".into(), "pass@host".into()))
        );
        assert_eq!(find(t, "a", Some("u")), Some(("u".into(), "p".into())));
        assert_eq!(find(t, "a", Some("x")), None);
        assert_eq!(find(t, "b", None), None);
        let d = "default login d password q";
        assert_eq!(find(d, "b", None), Some(("d".into(), "q".into())));
    }
}
