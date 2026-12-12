// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Live, read-only projection of the synchronization ledger and revision-bound
//! macro evidence. Only explicit Apply can change the open schematic.
use super::{WorkbenchState, atomic_write, read_text};
use rustschem_core::{
    ResourceLimits, SchemError, SchemResult, TransactionLog,
    v2::{self, invalid},
};
use rustschem_formats::abstract_view::MacroAbstract;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub enum FlowState {
    #[default]
    Grey,
    Green,
    Amber,
    Crimson,
}

#[derive(Debug, Default, Clone)]
pub struct FlowStatus {
    pub states: [FlowState; 4],
    pub tier: Option<u8>,
    pub changes: Vec<String>,
    pub batch: Option<PathBuf>,
    pub sync_rev: u64,
    pub conflicts: bool,
}
#[derive(Debug, Deserialize)]
struct Ledger {
    schema: String,
    sync_rev: u64,
    blocks: BTreeMap<String, Block>,
}
#[derive(Debug, Deserialize)]
struct Block {
    schem: Option<Value>,
    rtl: Option<Value>,
    layout: Option<Value>,
    #[serde(rename = "abstract")]
    physical: Option<Value>,
    pnr: Option<Value>,
    #[serde(default)]
    stale: Vec<String>,
    #[serde(default)]
    conflicts: Vec<String>,
}
fn slot(key: &str) -> usize {
    match key.split(['_', ':', ' ']).next().unwrap_or_default() {
        "pnr" | "road" => 3,
        "layout" | "drc" | "lvs" => 2,
        "abstract" | "pex" => 1,
        _ => 0,
    }
}
impl FlowStatus {
    pub fn labels(&self) -> [String; 4] {
        [
            "RTL/Sim".into(),
            self.tier
                .map_or_else(|| "Abstract".into(), |n| format!("Abstract: Tier {n}")),
            "Layout DRC/LVS".into(),
            "RustROAD P&R".into(),
        ]
    }
    fn mark(&mut self, i: usize, status: FlowState, detail: String) {
        self.states[i] = self.states[i].max(status);
        if !detail.is_empty() {
            self.changes.push(detail);
        }
    }
    pub fn read(sheet: &Path, block: &str, elec_rev: &str) -> SchemResult<Self> {
        use FlowState::*;
        let mut result = Self::default();
        let sheet = std::path::absolute(sheet).map_err(|e| SchemError::Io(e.to_string()))?;
        let Some(root) = sheet
            .ancestors()
            .skip(1)
            .find(|p| p.join(".rusteda/sync-lock.json").is_file())
        else {
            return Ok(result);
        };
        let dir = root.join(".rusteda");
        let limits = ResourceLimits {
            max_file_bytes: 16 << 20,
            ..Default::default()
        };
        let lock: Ledger = v2::parse(&read_text(&dir.join("sync-lock.json"), &limits)?)?;
        v2::check_schema(&lock.schema, "rusteda.sync.v1")?;
        result.sync_rev = lock.sync_rev;
        for (name, b) in lock.blocks {
            let active = name == block
                || b.schem
                    .as_ref()
                    .and_then(|s| s["path"].as_str())
                    .is_some_and(|p| root.join(p) == sheet);
            if let Some(rtl) = &b.rtl {
                let p = root.join(
                    rtl["path"]
                        .as_str()
                        .ok_or_else(|| invalid("missing RTL path"))?,
                );
                match read_text(&p, &limits) {
                    Ok(text) if rtl["rtl_sources_sha256"] == v2::digest(&text) => {
                        result.mark(0, Green, String::new())
                    }
                    Ok(_) => result.mark(0, Amber, format!("{name} · RTL has changed")),
                    Err(e) => result.mark(0, Crimson, format!("{name} · {e}")),
                }
            }
            let recorded = b.schem.as_ref().and_then(|v| v["elec_rev"].as_str());
            if active && recorded.is_some_and(|rev| rev != elec_rev) {
                result.mark(0, Amber, format!("{name} · schematic revision has changed"));
            }
            let expected = if active { Some(elec_rev) } else { recorded };
            let mut live = None;
            if let Some(a) = &b.physical {
                let p = root.join(
                    a["path"]
                        .as_str()
                        .ok_or_else(|| invalid("missing abstract path"))?,
                );
                match MacroAbstract::load(&p) {
                    Ok(doc) => {
                        result.tier = Some(result.tier.map_or(doc.tier, |n| n.min(doc.tier)));
                        let changed = a["interface_rev"] != doc.doc["revs"]["interface_rev"]
                            || a["body_rev"] != doc.doc["revs"]["body_rev"]
                            || a["tier"] != doc.tier;
                        if doc.doc["evidence"]["contract"]["status"] == "deviation" {
                            result.mark(
                                1,
                                Crimson,
                                format!("{name} · interface contract deviation"),
                            );
                        } else if changed {
                            result.mark(
                                1,
                                Amber,
                                format!("{name} · abstract updated to Tier {}", doc.tier),
                            );
                        } else {
                            result.mark(1, Green, String::new());
                        }
                        if doc.failing {
                            result.mark(2, Crimson, format!("{name} · verification failed"));
                        } else if doc.layout_clean {
                            let stale = expected
                                .is_some_and(|r| doc.doc["source"]["elec_rev"] != r)
                                || b.layout.as_ref().is_some_and(|l| {
                                    l["layout_rev"] != doc.doc["source"]["layout_rev"]
                                });
                            if stale {
                                result.mark(
                                    2,
                                    Amber,
                                    format!("{name} · verification covers an earlier revision"),
                                );
                            } else {
                                result.mark(2, Green, String::new());
                            }
                        } else if doc.tier >= 2 {
                            result.mark(2, Amber, format!("{name} · awaiting DRC/LVS"));
                        }
                        live = Some(doc);
                    }
                    Err(e) => result.mark(1, Crimson, format!("{name} · {e}")),
                }
            }
            if let Some(l) = &b.layout {
                if expected.is_some() && l["synced_elec_rev"].as_str() != expected {
                    result.mark(2, Amber, format!("{name} · layout behind schematic"));
                } else if live.is_none() {
                    result.mark(2, Amber, format!("{name} · no verification evidence"));
                }
            }
            if let Some(p) = &b.pnr {
                if live.as_ref().is_some_and(|d| {
                    ["interface_rev", "body_rev"].iter().all(|k| {
                        let rev = &d.doc["revs"][*k];
                        rev.is_string() && *rev == p[format!("consumed_{k}")]
                    })
                }) {
                    result.mark(3, Green, String::new());
                } else {
                    result.mark(3, Amber, format!("{name} · P&R needs current revisions"));
                }
            }
            for key in b.stale {
                result.mark(slot(&key), Amber, format!("{name} · {key} pending"));
            }
            for key in b.conflicts {
                result.conflicts = true;
                result.mark(slot(&key), Crimson, format!("{name} · conflict in {key}"));
            }
        }
        let mut files = vec![dir.join("pending.edit.json")];
        if Path::new(block)
            .file_name()
            .is_some_and(|file| file == block)
        {
            files.insert(0, dir.join(format!("{block}.edit.json")));
        }
        if let Some(path) = files.into_iter().find(|p| p.is_file()) {
            result.batch = Some(path);
        }
        Ok(result)
    }
}

#[derive(Debug, Clone)]
pub struct EcoReview {
    pub title: String,
    pub changes: Vec<String>,
    pub details: String,
    pub error: Option<String>,
    // Store exactly the bytes reviewed and both revisions. A watcher refresh
    // must not silently replace the proposal while a reviewer is reading it.
    batch: Option<(PathBuf, String)>,
    revision: String,
    sync_rev: u64,
}
impl EcoReview {
    pub fn can_apply(&self) -> bool {
        self.error.is_none() && self.batch.is_some()
    }
}

impl WorkbenchState {
    fn source_revision(&self) -> SchemResult<String> {
        match &self.mixed_sheet {
            Some(d) => d.revision_sha256(),
            None => self.db.revision_sha256(),
        }
    }
    pub fn refresh_flow_status(&mut self) {
        use FlowState::*;
        self.flow_checked = Some(Instant::now());
        let Some(path) = self.current_file.as_ref() else {
            self.flow = FlowStatus::default();
            return;
        };
        let rev = if std::path::absolute(path).is_ok_and(|p| {
            p.ancestors()
                .skip(1)
                .any(|p| p.join(".rusteda/sync-lock.json").is_file())
        }) {
            self.electrical_revision()
        } else {
            String::new()
        };
        self.flow = FlowStatus::read(path, &self.db.name, &rev).unwrap_or_else(|e| FlowStatus {
            states: [Crimson; 4],
            changes: vec![e.to_string()],
            conflicts: true,
            ..Default::default()
        });
        if let Some(batch) = self.flow.batch.take() {
            let already_applied = self.applied_eco.as_ref().is_some_and(|(hash, rev)| {
                self.source_revision().is_ok_and(|r| r == *rev)
                    && read_text(&batch, &ResourceLimits::default())
                        .is_ok_and(|s| v2::digest(s) == *hash)
            });
            if !already_applied {
                self.flow
                    .mark(0, Amber, format!("Review {}", batch.display()));
                self.flow.batch = Some(batch);
            }
        }
        if self.last_dataset.is_some() {
            self.flow.states[0] = self.flow.states[0].max(Green);
        }
        if self.tuner.status == crate::tuner::TunerStatus::Error || self.ams_failed {
            self.flow.mark(0, Crimson, "Simulation failed".into());
        }
    }
    pub fn review_eco(&mut self, slot: usize) {
        if slot >= 4 || self.flow.states[slot] != FlowState::Amber {
            return;
        }
        self.eco_review = Some(EcoReview {
            title: self.flow.labels()[slot].clone(),
            changes: self.flow.changes.clone(),
            details: String::new(),
            error: None,
            batch: None,
            revision: self.source_revision().unwrap_or_default(),
            sync_rev: self.flow.sync_rev,
        });
        if let Some(path) = self.flow.batch.clone() {
            self.preview_eco(&path);
        }
    }
    pub fn preview_eco(&mut self, path: &Path) {
        let Some(mut review) = self.eco_review.take() else {
            return;
        };
        review.batch = None;
        review.details.clear();
        let preview = || -> SchemResult<(String, String)> {
            if self.flow.conflicts {
                return Err(invalid("resolve synchronization conflicts before applying"));
            }
            let limits = ResourceLimits::default();
            let text = read_text(path, &limits)?;
            let (after, symbols) = if let Some(source) = &self.mixed_sheet {
                let batch: v2::EditBatch = v2::parse(&text)?;
                let mut next = source.clone();
                batch.apply(&mut next, &limits)?;
                rustschem_symbols::mixed::for_render(&next, &limits)?
            } else {
                let mut next = self.db.clone();
                TransactionLog::new(1).apply_batch(&mut next, &v2::parse(&text)?, &limits)?;
                (next, self.symbols.clone())
            };
            let diff = rustschem_layout::diff_schematics(&self.db, &after, &symbols)?;
            let details = format!(
                "Added {:?}    Removed {:?}\nChanged {:?}\n{}",
                diff.added_instances,
                diff.removed_instances,
                diff.changed_refdes(),
                text
            );
            Ok((text, details))
        };
        match preview() {
            Ok((text, details)) => {
                review.batch = Some((path.into(), text));
                review.details = details;
                review.error = None;
            }
            Err(e) => review.error = Some(e.to_string()),
        }
        self.eco_review = Some(review);
    }
    pub fn apply_reviewed_eco(&mut self) -> SchemResult<()> {
        let review = self
            .eco_review
            .clone()
            .ok_or_else(|| invalid("no active review"))?;
        let (file, text) = review
            .batch
            .ok_or_else(|| invalid("no schematic edit batch selected"))?;
        let limits = ResourceLimits::default();
        self.refresh_flow_status();
        if self.flow.conflicts
            || self.flow.sync_rev != review.sync_rev
            || self.source_revision()? != review.revision
            || read_text(&file, &limits)? != text
        {
            return Err(invalid(
                "ECO, sheet or sync ledger changed during review. Reopen review.",
            ));
        }
        if let Some(source) = &self.mixed_sheet {
            let path = self
                .current_file
                .clone()
                .ok_or_else(|| invalid("missing source path"))?;
            let mut next = source.clone();
            let batch: v2::EditBatch = v2::parse(&text)?;
            batch.apply(&mut next, &limits)?;
            let json = v2::canonical(&next)?;
            let disk = v2::SheetDoc::from_json_str(&read_text(&path, &limits)?, &limits)?;
            disk.check_rev(Some(&review.revision))?;
            atomic_write(&path, |tmp| {
                fs::write(tmp, &json).map_err(|e| SchemError::Io(e.to_string()))
            })?;
            self.load_file(&path)?;
        } else {
            self.tx_log
                .apply_batch(&mut self.db, &v2::parse(&text)?, &limits)?;
            self.dirty = true;
            self.after_edit();
        }
        self.eco_review = None;
        self.applied_eco = Some((v2::digest(text), self.source_revision()?));
        self.status_banner = "ECO applied".into();
        self.refresh_flow_status();
        Ok(())
    }
}
