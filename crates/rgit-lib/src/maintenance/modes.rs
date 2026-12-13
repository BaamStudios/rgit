// SPDX-License-Identifier: MIT
//! The repacks besides the plain one: geometric repacks, `--filter`, the
//! `gc.recentObjectsHook` commands and the `incremental-repack` and
//! `geometric-repack` maintenance tasks.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use rgit_hash::ObjectId;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::maintenance as pm;

use super::{RepackOptions, RepackReport, check, maintenance, porcelain_error};
use crate::error::Diagnostic;
use crate::{Error, Repository, Result};

impl Repository {
    /// The objects the `gc.recentObjectsHook` commands name, each run
    /// through the shell with the handle's child environment, in the top
    /// of the work tree (else the repository directory). What a command
    /// prints to standard error becomes a warning.
    pub(super) fn recent_hook_objects(&self, odb: &ObjectDatabase) -> Result<Vec<ObjectId>> {
        let dir = self
            .setup
            .work_tree
            .clone()
            .unwrap_or_else(|| self.setup.git_dir.clone());
        let mut notes = Vec::new();
        let ids = pm::cruft::recent_objects_hook(&self.config, odb, &mut |cmd| {
            let mut c = rgit_fs::spawn::shell_command(cmd, cmd);
            c.current_dir(&dir).stdin(std::process::Stdio::null());
            self.repo.child_env.apply(&mut c);
            let out = c.output()?;
            notes.extend(
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .map(|l| Diagnostic::warning(l.to_owned())),
            );
            Ok(out)
        });
        self.push_diagnostics(notes);
        ids.map_err(maintenance)
    }

    /// `gc.recentObjectsHook` without the opt-in: refused, as the library
    /// runs no command unasked.
    pub(super) fn refuse_unasked_hook(&self, detail: &str) -> Result<()> {
        if self.config.get("gc.recentobjectshook").is_some() {
            return Err(Error::Unsupported {
                feature: "gc.recentObjectsHook without run_hooks",
                detail: detail.into(),
            });
        }
        Ok(())
    }

    /// The reachable objects a `--filter` keeps: what the walk from every
    /// reference, reflog entry and index entry lists with `specs`
    /// combined.
    pub(super) fn filter_keep(
        &self,
        odb: &ObjectDatabase,
        specs: &[String],
    ) -> Result<HashSet<ObjectId>> {
        let parse = |s: &str| {
            rgit_pack::write::ObjectFilter::parse(s).map_err(|e| Error::InvalidArgument {
                argument: s.to_owned(),
                message: e.to_string(),
            })
        };
        let filter = match specs {
            [one] => parse(one)?,
            many => rgit_pack::write::ObjectFilter::Combine(
                many.iter().map(|s| parse(s)).collect::<Result<_>>()?,
            ),
        };
        let sources = self.reach_sources();
        let roots = pm::reach::roots(&sources, odb).map_err(|e| match e {
            pm::reach::BadRef::Unparsable(n) | pm::reach::BadRef::Missing(n) => {
                maintenance(pm::messages::bad_object(&n))
            }
        })?;
        let ids: Vec<ObjectId> = roots
            .refs
            .iter()
            .map(|(_, id)| *id)
            .chain(roots.weak.iter().copied())
            .collect();
        // The blobs of the index are named one by one: the filter does
        // not apply to them, as it does to the objects of references and
        // reflogs (and to the trees of the index's cache tree).
        let named: HashSet<ObjectId> = pm::reach::all_index_objects(&sources)
            .into_iter()
            .filter(|id| {
                matches!(odb.header(id), Ok(Some(h)) if h.kind == rgit_object::ObjectKind::Blob)
            })
            .collect();
        let unnamed: Vec<ObjectId> = ids
            .iter()
            .copied()
            .filter(|id| !named.contains(id))
            .collect();
        let tips: Vec<rgit_pack::write::Tip> = ids
            .iter()
            .map(|&id| rgit_pack::write::Tip { id, exclude: false })
            .collect();
        let walk = rgit_pack::write::EnumerateOptions {
            filter: Some(&filter),
            unnamed_tips: &unnamed,
            ..Default::default()
        };
        let (listed, _) = rgit_pack::write::enumerate_with(odb, self.object_format(), &tips, &walk)
            .map_err(|e| maintenance(e.to_string()))?;
        Ok(listed.into_iter().map(|o| o.id).collect())
    }

    /// The pack of what a `--filter` left out: the objects of the
    /// replaced packs (not kept, not promisor packs) that neither a new
    /// pack nor a staying pack has, under `prefix` (`<dir>/pack`) or in
    /// the pack directory.
    pub(super) fn write_left_out(
        &self,
        odb: &ObjectDatabase,
        (replaced, staying): (&[&pm::store::LocalPack], &[&pm::store::LocalPack]),
        written: &HashSet<ObjectId>,
        prefix: Option<&Path>,
        opts: &pm::store::PackOptions,
        size_limit: Option<u64>,
    ) -> Result<Vec<ObjectId>> {
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for p in replaced.iter().filter(|p| !p.pack.is_promisor()) {
            let index = p.pack.index();
            for pos in 0..index.len() {
                let id = index.id_at(pos);
                if written.contains(&id)
                    || staying.iter().any(|s| s.pack.contains(&id))
                    || !seen.insert(id)
                {
                    continue;
                }
                ids.push(id);
            }
        }
        let described = rgit_pack::write::describe(odb, self.object_format(), &ids)
            .map_err(|e| maintenance(e.to_string()))?;
        let ordered = rgit_pack::write::pack_order(
            &described,
            &rgit_pack::write::tag_targets(odb, &described),
        );
        let pack_dir = self.objects_dir().join("pack");
        let (dir, name) = match prefix {
            Some(p) => (
                p.parent()
                    .map_or_else(|| Path::new(".").to_path_buf(), Path::to_path_buf),
                p.file_name()
                    .map_or_else(|| "pack".to_owned(), |n| n.to_string_lossy().into_owned()),
            ),
            None => (pack_dir, "pack".to_owned()),
        };
        if prefix.is_some() {
            std::fs::create_dir_all(&dir).map_err(|e| Error::io(dir.clone(), e))?;
        }
        if ordered.is_empty() {
            // Nothing left out: an empty pack, as git writes.
            return pm::store::write_empty_pack_named(odb, &dir, &name, opts)
                .map(|id| vec![id])
                .map_err(porcelain_error);
        }
        pm::store::write_packs_named(odb, &dir, &name, &ordered, opts, size_limit)
            .map_err(porcelain_error)
    }

    /// `git repack --geometric=<factor>` (with `-d`, `-l`,
    /// `--write-midx` as `options` say).
    pub(super) fn repack_geometric(
        &self,
        odb: &ObjectDatabase,
        options: &RepackOptions,
        factor: u64,
        opts: &pm::store::PackOptions,
        pack_kept: bool,
        size_limit: Option<u64>,
    ) -> Result<RepackReport> {
        let kind = self.object_format();
        let objects_dir = self.objects_dir();
        let pack_dir = objects_dir.join("pack");
        let before: HashSet<String> = pm::store::local_packs(odb, &[])
            .iter()
            .map(|p| p.file_name.clone())
            .collect();
        let g = pm::geometric::Geometric {
            factor: factor.max(1),
            local: options.local,
            pack_kept,
            delete: options.delete,
            alternates: self.odb.object_dirs().resolve_alternates(&objects_dir),
            size_limit,
            fixed: HashSet::new(),
            keep_midx: false,
        };
        let outcome = g
            .run(odb, &pack_dir, &objects_dir, &options.keep_packs, opts, &[])
            .map_err(porcelain_error)?;
        check(options.cancel.as_ref())?;
        if let Some(packs) = odb.packs() {
            packs.set().rescan();
        }
        let after = pm::store::local_packs(odb, &[]);
        let mut report = RepackReport::default();
        for p in &after {
            let hex = p
                .file_name
                .trim_start_matches("pack-")
                .trim_end_matches(".pack");
            if !before.contains(&p.file_name)
                && let Ok(id) = ObjectId::from_hex(kind, hex.as_bytes())
            {
                report.packs.push(id);
            }
        }
        let names_after: HashSet<&str> = after.iter().map(|p| p.file_name.as_str()).collect();
        report.deleted_packs = before
            .iter()
            .filter(|n| !names_after.contains(n.as_str()))
            .count() as u64;
        if options.delete {
            pm::store::remove_pack_garbage(&pack_dir);
            let packs_now = pm::store::local_packs(odb, &options.keep_packs);
            pm::store::prune_packed(
                &objects_dir,
                &objects_dir,
                kind,
                &packs_now,
                false,
                &mut |_| {},
            )
            .map_err(porcelain_error)?;
        }
        if options.write_midx && !after.is_empty() {
            self.write_midx_dropping(outcome.preferred, outcome.redundant.into_iter().collect())?;
        }
        self.repack_server_info(odb, options, opts);
        self.repo.local_packs().rescan();
        Ok(report)
    }

    /// Write the multi-pack index of the local packs but `drop` (`.idx`
    /// names), preferring `preferred`.
    fn write_midx_dropping(&self, preferred: Option<String>, drop: BTreeSet<String>) -> Result<()> {
        let pack_dir = self.objects_dir().join("pack");
        let opts = rgit_pack::midx::write::WriteOptions {
            version: self.midx_version(),
            preferred,
            drop,
            ..Default::default()
        };
        let mut notes = Vec::new();
        let mut notice =
            |n: rgit_pack::Notice<'_>| notes.push(crate::maintenance::notice_diagnostic(&n));
        let out = rgit_pack::midx::write::write(
            &pack_dir,
            &pack_dir.display().to_string(),
            self.object_format(),
            &opts,
            self.repo.shared(),
            &mut notice,
        );
        self.push_diagnostics(notes);
        let out = out.map_err(|e| maintenance(e.to_string()))?;
        self.push_diagnostics(out.warnings.into_iter().map(Diagnostic::warning));
        Ok(())
    }

    fn midx_version(&self) -> u8 {
        match self.config.int("midx.version").ok().flatten() {
            Some(2) => 2,
            _ => 1,
        }
    }

    fn multi_pack_index_enabled(&self) -> bool {
        self.config.bool("core.multipackindex").ok().flatten() != Some(false)
    }

    /// The `incremental-repack` maintenance task: write the multi-pack
    /// index, expire the packs it takes nothing from, and repack the
    /// small packs into one (`--batch-size` one more than the
    /// second-largest pack), then write the index again.
    pub(super) fn incremental_repack_task(&self) -> Result<()> {
        if !self.multi_pack_index_enabled() {
            return Ok(());
        }
        self.multi_pack_index_write(&super::MultiPackIndexOptions::new())?;
        let kind = self.object_format();
        let pack_dir = self.objects_dir().join("pack");
        let display = pack_dir.display().to_string();
        let meters = rgit_progress::Meters::hidden();
        let open = || -> Result<Option<rgit_pack::midx::MidxChain>> {
            let mut errors = Vec::new();
            let chain = rgit_pack::midx::MidxChain::open(&pack_dir, kind, &mut errors);
            self.push_diagnostics(
                errors
                    .into_iter()
                    .map(|e| Diagnostic::warning(e.to_string())),
            );
            let chain = chain.map_err(|e| maintenance(e.0))?;
            Ok(chain.filter(|c| !c.is_incremental()))
        };
        let mut notes = Vec::new();
        if let Some(chain) = open()? {
            let mut notice =
                |n: rgit_pack::Notice<'_>| notes.push(crate::maintenance::notice_diagnostic(&n));
            let r = pm::midx::expire(
                &pack_dir,
                &display,
                kind,
                chain.tip(),
                self.repo.shared(),
                &meters,
                &mut notice,
            );
            r.map_err(|e| maintenance(e.to_string()))?;
        }
        self.push_diagnostics(std::mem::take(&mut notes));
        let odb = self.maintenance_odb()?;
        let Some(chain) = open()? else {
            return Ok(());
        };
        let m = chain.tip();
        let pack_kept = self
            .config
            .bool("repack.packkeptobjects")
            .ok()
            .flatten()
            .unwrap_or(false);
        let batch = pm::midx::repack_batch_size(&pack_dir);
        let Some(ids) = pm::midx::repack_selection(m, &pack_dir, kind, pack_kept, batch)
            .map_err(maintenance)?
        else {
            return Ok(());
        };
        let pack_opts =
            pm::store::PackOptions::from_config(&self.config).map_err(porcelain_error)?;
        pm::midx::write_repack(&odb, &pack_dir, kind, &ids, &pack_opts).map_err(porcelain_error)?;
        let opts = rgit_pack::midx::write::WriteOptions {
            version: m.version(),
            ..Default::default()
        };
        let mut notice =
            |n: rgit_pack::Notice<'_>| notes.push(crate::maintenance::notice_diagnostic(&n));
        let r = rgit_pack::midx::write::write(
            &pack_dir,
            &display,
            kind,
            &opts,
            self.repo.shared(),
            &mut notice,
        );
        self.push_diagnostics(notes);
        r.map_err(|e| maintenance(e.to_string()))?;
        self.repo.local_packs().rescan();
        Ok(())
    }

    /// The `geometric-repack` maintenance task: with
    /// `maintenance.geometric-repack.splitFactor` (default 2) a geometric
    /// repack, or, when every pack would be rolled up, a cruft repack
    /// (`gc.pruneExpire`, default two weeks); both write a multi-pack
    /// index.
    pub(super) fn geometric_repack_task(&self, run_hooks: bool) -> Result<()> {
        let factor = self
            .config
            .int64("maintenance.geometric-repack.splitfactor")
            .ok()
            .flatten()
            .filter(|f| *f > 0)
            .unwrap_or(2) as u64;
        let odb = self.maintenance_odb()?;
        let g = pm::geometric::geometry(&pm::store::local_packs(&odb, &[]), factor);
        drop(odb);
        let mut options = RepackOptions::new()
            .delete(true)
            .local(true)
            .write_midx(true)
            .run_hooks(run_hooks);
        if g.all_into_one {
            options = options.cruft(true);
            let expire = self
                .config
                .string("gc.pruneexpire")
                .ok()
                .flatten()
                .map_or_else(|| "2.weeks.ago".to_owned(), |v| v.to_string());
            if expire != "never" {
                let secs =
                    rgit_date::parse_expiry_date(&expire, &self.date_context()).map_err(|_| {
                        Error::Config {
                            message: pm::messages::invalid_config("gc.pruneexpire", &expire),
                        }
                    })?;
                options = options.cruft_expiration(super::steps::time_of(secs));
            }
        } else {
            options = options.geometric(factor);
        }
        self.repack(&options)?;
        Ok(())
    }
}
