// SPDX-License-Identifier: MIT
//! The shell libraries that scripts source from the exec path:
//! `. "$(git --exec-path)/git-sh-setup"` and `git-sh-i18n`
//! (Documentation/git-sh-setup.adoc, git-sh-i18n.adoc).
//!
//! rgit's own versions live in `crates/rgit-cli/sh/` and are built into
//! the binary. `rgit --install-shell-libs[=<dir>]` writes them into `<dir>`
//! (default: the exec path), so an installation needs no extra files from
//! the source tree. The files are not executable: they are sourced, not
//! run, and do not show up as `git sh-setup` commands.

use std::path::Path;

use crate::Die;
use crate::global::strerror;
use crate::messages as msg;

/// File name and contents of each library.
pub const LIBS: &[(&str, &str)] = &[
    ("git-sh-i18n", include_str!("../sh/git-sh-i18n")),
    ("git-sh-setup", include_str!("../sh/git-sh-setup")),
];

/// Write the libraries into `dir` (mode 0644), replacing older copies.
pub fn install(dir: &Path) -> Result<(), Die> {
    for (name, text) in LIBS {
        let path = dir.join(name);
        if std::fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
            continue;
        }
        let tmp = dir.join(format!(".{name}.rgit-tmp"));
        let shown = path.display().to_string();
        let fail = |e: std::io::Error| Die::Fatal(msg::could_not_write(&shown, &strerror(&e)));
        std::fs::write(&tmp, text).map_err(fail)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).map_err(fail)?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            fail(e)
        })?;
    }
    Ok(())
}
