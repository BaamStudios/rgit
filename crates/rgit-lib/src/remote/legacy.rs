// SPDX-License-Identifier: MIT
//! Remotes of the legacy `remotes/` and `branches/` files: moving them
//! into the configuration (`git remote rename <name> <name>`).

use rgit_config::ConfigSet;

use super::no_such_remote;
use crate::{ConfigScope, Error, Repository, Result};

impl Repository {
    /// [`Repository::rename_remote`] of a remote that is not in the
    /// configuration: one of a legacy file is written as
    /// `remote.<old>.url`, `.push` and `.fetch` and the file removed;
    /// git refuses another name than `old`.
    pub(super) fn migrate_legacy_remote(
        &self,
        config: &ConfigSet,
        old: &str,
        new: &str,
    ) -> Result<()> {
        use rgit_porcelain::remote::{legacy_file, messages, valid_name};
        let file = legacy_file(self.common_dir(), old).ok_or_else(|| no_such_remote(old))?;
        let invalid = |message: String| Error::InvalidArgument {
            argument: new.to_owned(),
            message,
        };
        if old != new {
            // Like git: only the move under the same name is done.
            return Err(Error::Refused {
                message: messages::could_not_rename_section(old, new),
                diagnostics: Vec::new(),
            });
        }
        if !valid_name(new) {
            return Err(invalid(messages::invalid_name(new)));
        }
        let remote = self.core_remote(config, old)?;
        let editor = self.config_mut(ConfigScope::Local)?;
        let key = |k: &str| format!("remote.{old}.{k}");
        for url in &remote.url {
            editor.add(key("url"), url.to_string())?;
        }
        for spec in &remote.push.items {
            editor.add(key("push"), spec.as_bstr().to_string())?;
        }
        for spec in &remote.fetch.items {
            editor.add(key("fetch"), spec.as_bstr().to_string())?;
        }
        std::fs::remove_file(&file).map_err(|e| Error::io(&file, e))
    }
}
