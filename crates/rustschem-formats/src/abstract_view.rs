// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Read the same revision-bound evidence as the RustEDA macro contract.
//! The displayed tier in a sync ledger is never signoff authority.
use rustschem_core::{
    SchemError, SchemResult,
    v2::{digest, invalid},
};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct MacroAbstract {
    pub doc: Value,
    pub tier: u8,
    pub failing: bool,
    pub layout_clean: bool,
}
impl MacroAbstract {
    pub fn load(path: &Path) -> SchemResult<Self> {
        let doc: Value = serde_json::from_slice(&super::partition::read(path)?)
            .map_err(|e| SchemError::InvalidJson(e.to_string()))?;
        if doc["schema"] != "rusteda.macro-abstract.v1" {
            return Err(invalid("expected rusteda.macro-abstract.v1"));
        }
        let evidence = &doc["evidence"];
        let source = &doc["source"];
        let layout = &source["layout_rev"];
        let elec = &source["elec_rev"];
        let contract = &evidence["contract"];
        let current = |check: &str, status: &str| {
            layout.as_str().is_some_and(|s| !s.is_empty())
                && evidence[check]["status"] == status
                && evidence[check]["layout_rev"] == *layout
        };
        let layout_clean = current("drc", "clean")
            && current("lvs", "pass")
            && elec.as_str().is_some_and(|s| !s.is_empty())
            && evidence["lvs"]["elec_rev"] == *elec;
        let failing = ["drc", "lvs", "pex"]
            .iter()
            .any(|key| evidence[*key]["status"] == "failing")
            || contract["status"] == "deviation";
        let gds = doc["views"]["gds_real"].is_object();
        let locked = || {
            let interface = json!({
                "master": doc["master"], "pdk": doc["pdk"],
                "dbu_per_um": doc["dbu_per_um"].as_u64().unwrap_or(1000),
                "interface": doc["interface"], "timing": doc["timing"]
            });
            contract["status"] == "locked"
                && contract["interface_rev"] == doc["revs"]["interface_rev"]
                && doc["interface"]["pins"]
                    .as_array()
                    .is_some_and(|pins| pins.iter().all(|p| p["locked"] == true))
                && contract["interface_rev"] == digest(interface.to_string())
        };
        let tier = if gds && layout_clean && current("pex", "verified") && !failing {
            3
        } else if gds && layout.is_string() {
            2
        } else if !gds && locked() {
            1
        } else {
            0
        };
        Ok(Self {
            doc,
            tier,
            failing,
            layout_clean,
        })
    }

    pub fn extracted(&self, manifest: &Path) -> SchemResult<(std::path::PathBuf, Vec<u8>)> {
        let locked =
            |reason: &str| SchemError::ExtractedLocked(format!("{}: {reason}", manifest.display()));
        if self.tier != 3 {
            return Err(locked(
                "requires Tier3Signoff with current DRC, LVS and PEX evidence",
            ));
        }
        let view = &self.doc["views"]["pex_spice"];
        let path = view["path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| locked("missing views.pex_spice"))?;
        let path = manifest.with_file_name(path);
        let hash = view["sha256"]
            .as_str()
            .ok_or_else(|| locked("missing PEX digest"))?;
        let bytes = super::partition::read(&path).map_err(|e| locked(&e.to_string()))?;
        if digest(&bytes).strip_prefix("sha256:") != Some(hash.trim_start_matches("sha256:")) {
            return Err(locked("PEX digest mismatch"));
        }
        // Bind exactly the bytes whose digest was verified, even if a publisher replaces the file.
        Ok((path, bytes))
    }
}
