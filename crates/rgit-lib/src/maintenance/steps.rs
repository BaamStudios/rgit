// SPDX-License-Identifier: MIT
//! The steps of `git gc` besides packing (reflogs, work trees, `rerere`
//! records, the `pre-auto-gc` hook) and the maintenance tasks that are no
//! gc step (`loose-objects`, `prefetch`).

use std::time::{Duration, UNIX_EPOCH};

use rgit_hash::ObjectId;
use rgit_porcelain::maintenance as pm;

use super::maintenance;
use crate::{Error, Repository, Result};

impl Repository {
    /// `git reflog expire --all` with the configured expiries.
    pub(super) fn gc_expire_reflogs(&self) -> Result<crate::ReflogExpireReport> {
        self.expire_reflogs(&crate::ReflogExpireOptions::new().all(true))
    }

    /// `git worktree prune --expire <expire>` (`gc.worktreePruneExpire`,
    /// `never` prunes nothing). Returns the ids pruned.
    pub(super) fn gc_prune_worktrees(&self, expire: &str) -> Result<Vec<String>> {
        if expire == "never" {
            return Ok(Vec::new());
        }
        let date = self.date_context();
        let secs = rgit_date::parse_expiry_date(expire, &date).map_err(|_| Error::Config {
            message: pm::messages::invalid_config("gc.worktreepruneexpire", expire),
        })?;
        let time = time_of(secs);
        let common = self.setup.absolute_common_dir();
        Ok(rgit_porcelain::worktrees::prune(&common, Some(time))
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// `git rerere gc` (`gc.rerereResolved`, `gc.rerereUnresolved`).
    pub(super) fn gc_rerere(&self) -> Result<()> {
        let date = self.date_context();
        let now = u64::try_from(date.now.max(0)).unwrap_or(0);
        pm::gc::rerere_gc(
            &self.setup.absolute_common_dir(),
            &self.config,
            self.object_format(),
            now,
            &date,
        )
        .map_err(|message| Error::Config { message })
    }

    /// The `pre-auto-gc` hook: whether the automatic gc may run.
    pub(super) fn pre_auto_gc(&self) -> Result<bool> {
        let Some(hooks) = self.ref_hooks(true)? else {
            return Ok(true);
        };
        hooks.run_check("pre-auto-gc").map_err(maintenance)
    }

    /// The `loose-objects` task: delete loose objects that a pack has,
    /// then pack up to `maintenance.loose-objects.batchSize` (50000; 0
    /// for no limit) loose objects into a `loose-*.pack`. Returns the new
    /// pack, if any.
    pub(super) fn loose_objects_task(&self) -> Result<Option<ObjectId>> {
        let odb = self.maintenance_odb()?;
        let objects = self.objects_dir();
        let kind = self.object_format();
        let packs = pm::store::local_packs(&odb, &[]);
        pm::store::prune_packed(&objects, &objects, kind, &packs, false, &mut |_| {})
            .map_err(super::porcelain_error)?;
        let batch = self
            .config
            .int("maintenance.loose-objects.batchsize")
            .map_err(Error::config)?
            .unwrap_or(50_000);
        let mut listed = Vec::new();
        'fans: for fan in 0..=255u8 {
            for e in pm::store::fan_entries(&objects, fan, kind) {
                let Some(id) = e.id else { continue };
                if batch > 0 && listed.len() as i64 >= batch {
                    break 'fans;
                }
                if let Ok(Some(h)) = odb.header(&id) {
                    listed.push(rgit_pack::write::ListedObject::new(id, h.kind));
                }
            }
        }
        if listed.is_empty() {
            return Ok(None);
        }
        let opts =
            pm::store::PackOptions::from_config(&self.config).map_err(super::porcelain_error)?;
        let ordered =
            rgit_pack::write::pack_order(&listed, &rgit_pack::write::tag_targets(&odb, &listed));
        let written = pm::store::write_packs_named(
            &odb,
            &objects.join("pack"),
            "loose",
            &ordered,
            &opts,
            None,
        )
        .map_err(super::porcelain_error)?;
        self.repo.local_packs().rescan();
        Ok(written.into_iter().next())
    }

    /// The `prefetch` task: fetch every remote (not
    /// `remote.<name>.skipFetchAll`) into `refs/prefetch/`, pruning, without
    /// tags and `FETCH_HEAD`. A failing remote does not stop the others;
    /// the first error is returned at the end.
    pub(super) fn prefetch_task(&self) -> Result<()> {
        let config = self.fresh_config()?;
        let remotes = rgit_remote::Remotes::from_config(&config).map_err(Error::config)?;
        let names: Vec<String> = remotes
            .names()
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .collect();
        let mut first_error = None;
        for name in names {
            let skip = remotes
                .get(name.as_bytes(), None)
                .is_ok_and(|r| r.skip_fetch_all);
            if skip {
                continue;
            }
            let options = crate::FetchOptions::new()
                .prefetch(true)
                .prune(true)
                .tags(crate::TagFetch::None)
                .write_fetch_head(false);
            if let Err(e) = self.fetch(&name, options) {
                first_error.get_or_insert(e);
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// Seconds since the epoch as a time; one past the range (git's `now`
/// is `u64::MAX`) is far in the future.
pub(super) fn time_of(secs: u64) -> std::time::SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(secs))
        .or_else(|| {
            // Windows' range ends in the year 30828.
            [i64::MAX as u64 / 2, 1 << 39]
                .into_iter()
                .find_map(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)))
        })
        .unwrap_or(UNIX_EPOCH)
}
