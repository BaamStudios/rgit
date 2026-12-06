// SPDX-License-Identifier: MIT
//! Clone a repository, then fetch from it with the server's messages
//! printed as `remote:` lines.
//!
//! `cargo run -p rgit-lib --example transfer -- <url> <directory>`

use std::sync::Arc;

struct Lines;

impl rgit::Messages for Lines {
    fn message(&self, _level: rgit::MessageLevel, text: &str) {
        println!("remote: {text}");
    }
}

fn main() -> rgit::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(url), Some(dir)) = (args.next(), args.next()) else {
        eprintln!("usage: transfer <url> <directory>");
        std::process::exit(2);
    };
    let repo = rgit::Repository::clone(
        &url,
        &dir,
        rgit::CloneOptions::new().remote_messages(Arc::new(Lines)),
    )?;
    let cancel = rgit::Cancel::new();
    let options = rgit::FetchOptions::new()
        .credentials(rgit::shared_credentials(repo.credential_helpers()))
        .remote_messages(Arc::new(Lines))
        .cancel(cancel);
    let outcome = repo.fetch("origin", options)?;
    for u in &outcome.updates {
        println!("{:?} {:?} -> {:?}", u.status, u.remote, u.local);
    }
    for remote in repo.remotes()? {
        println!("{} {:?}", remote.name, remote.urls);
    }
    Ok(())
}
