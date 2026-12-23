// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! 3-PDK (`ihp-sg13g2`, `sky130A`, `gf180mcuD`) corner, model library, and OSDI discovery
//! without hardcoded local machine paths.

#![deny(unsafe_code)]

use std::env;
use std::path::{Path, PathBuf};

use rustschem_core::{SchemError, SchemResult};
use serde::{Deserialize, Serialize};

/// Supported Open-PDK presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PdkKind {
    IhpSg13g2,
    Sky130A,
    Gf180mcuD,
}

impl PdkKind {
    /// Parse a PDK identifier string (`ihp-sg13g2`, `ihp`, `sky130A`, `sky130`, `gf180mcuD`, `gf180`).
    pub fn parse(s: &str) -> SchemResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ihp-sg13g2" | "ihp" | "sg13g2" => Ok(Self::IhpSg13g2),
            "sky130a" | "sky130" => Ok(Self::Sky130A),
            "gf180mcud" | "gf180mcu" | "gf180" => Ok(Self::Gf180mcuD),
            other => Err(SchemError::NotFound {
                kind: "pdk",
                name: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::IhpSg13g2 => "ihp-sg13g2",
            Self::Sky130A => "sky130A",
            Self::Gf180mcuD => "gf180mcuD",
        }
    }
}

/// Supported process corner selectors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessCorner {
    #[default]
    Tt,
    Ss,
    Ff,
    Sf,
    Fs,
}

impl ProcessCorner {
    pub fn parse(s: &str) -> SchemResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tt" | "typ" | "typical" => Ok(Self::Tt),
            "ss" | "slow" => Ok(Self::Ss),
            "ff" | "fast" => Ok(Self::Ff),
            "sf" => Ok(Self::Sf),
            "fs" => Ok(Self::Fs),
            other => Err(SchemError::NotFound {
                kind: "corner",
                name: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tt => "tt",
            Self::Ss => "ss",
            Self::Ff => "ff",
            Self::Sf => "sf",
            Self::Fs => "fs",
        }
    }
}

/// Resolved PDK model/OSDI context for netlist emission and simulation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPdkContext {
    pub pdk: Option<PdkKind>,
    pub corner: ProcessCorner,
    pub root_via: Option<String>,
    pub include_lines: Vec<String>,
    pub osdi_paths: Vec<PathBuf>,
    /// The single PDK install (`<root>/<pdk>`) that supplies every model card and the
    /// PDK-local compiled OSDI models of this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdk_root: Option<PathBuf>,
    /// Snapshot id of `pdk_root` in a content-addressed install store (`<pkg>/<hash>/root/..`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdk_snapshot: Option<String>,
    /// Explicit resolution warnings, e.g. an OSDI model that had to come from a different
    /// snapshot than the model cards (`RSCHEM_PDK_MIXED_SNAPSHOT`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Resolve PDK include lines and OSDI paths from environment variables or standard relative
/// locations, pinned to one PDK snapshot.
///
/// Install roots are searched in priority order (`RUSTEDA_<PDK>_ROOT`, `IHP_PDK_ROOT` for IHP,
/// `PDK_ROOT`, `./pdks`, `$HOME/pdks`). Among the snapshots of the highest-priority root, the
/// first (lexicographic) snapshot that ships compiled OSDI models is selected, else the first
/// snapshot. Model cards and PDK-local OSDI then both come from that snapshot; OSDI models are
/// searched in `$RUSTEDA_OSDI_DIR`, the workspace `.work/osdi`, and the snapshot's own
/// `libs.tech/ngspice/osdi`. A model found only in another snapshot is still used, with an
/// explicit `RSCHEM_PDK_MIXED_SNAPSHOT` warning naming both snapshots.
#[must_use]
pub fn resolve_pdk_context(pdk: Option<PdkKind>, corner: ProcessCorner) -> ResolvedPdkContext {
    let mut context = ResolvedPdkContext {
        pdk,
        corner,
        ..Default::default()
    };
    let mut selected_osdi = None;
    let mut fallback_osdi = Vec::new();
    if let Some(kind) = pdk {
        let installs = discover_model_dirs(kind);
        if let Some(index) = select_install(&installs, kind) {
            let (dir, via) = &installs[index];
            context.root_via = Some(via.clone());
            context.include_lines = model_lines(dir, kind, corner);
            context.pdk_root = dir.ancestors().nth(2).map(Path::to_path_buf);
            context.pdk_snapshot = snapshot_of(dir);
            if kind == PdkKind::IhpSg13g2 && hbt_subckt_shadows_m(dir) {
                context.warnings.push(format!(
                    "RSCHEM_PDK_HBT_SHADOWS_M: selected IHP snapshot `{}` declares a formal or \
                     `.param` `m=` inside `.subckt npn13G2`, which shadows SPICE instance \
                     multiplicity `m=N`",
                    context.pdk_snapshot.as_deref().unwrap_or("<unversioned>"),
                ));
            }
            selected_osdi = Some(dir.join("osdi"));
            fallback_osdi = installs
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .map(|(_, (d, _))| (d.join("osdi"), snapshot_of(d)))
                .collect();
        }
    }
    let (osdi, warnings) = discover_osdi(
        selected_osdi,
        context.pdk_snapshot.as_deref(),
        &fallback_osdi,
    );
    context.osdi_paths = osdi;
    context.warnings.extend(warnings);
    context
}

/// The install whose models a run uses: within the highest-priority root, prefer snapshots
/// without IHP's `+m=1` formal-parameter shadowing on `.subckt npn13G2`, then snapshots carrying
/// compiled OSDI models, else the first snapshot in deterministic lexicographic order.
fn select_install(installs: &[(PathBuf, String)], kind: PdkKind) -> Option<usize> {
    let (_, via) = installs.first()?;
    installs
        .iter()
        .enumerate()
        .filter(|(_, (_, v))| v == via)
        .min_by_key(|(idx, (dir, _))| {
            let shadows_m = kind == PdkKind::IhpSg13g2 && hbt_subckt_shadows_m(dir);
            (shadows_m, !has_osdi(&dir.join("osdi")), *idx)
        })
        .map(|(idx, _)| idx)
}

/// Returns `true` when `models/sg13g2_hbt_mod.lib` declares a formal or `.param` `m=` inside
/// `.subckt npn13G2` (which shadows SPICE instance multiplicity `m=N` on `X` cards without
/// matching `m=1` on inner `Q`/`N` device lines).
fn hbt_subckt_shadows_m(ngspice_dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(ngspice_dir.join("models/sg13g2_hbt_mod.lib")) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut in_subckt = false;
    let mut in_decl = false;
    let assigns_m = |line: &str| {
        let mut iter = line.split_whitespace().peekable();
        while let Some(tok) = iter.next() {
            let lower = tok.trim_start_matches('+').to_ascii_lowercase();
            if lower.starts_with("m=")
                || (lower == "m" && iter.peek().is_some_and(|n| n.starts_with('=')))
            {
                return true;
            }
        }
        false
    };
    for raw_line in text.lines() {
        let stripped = raw_line.trim();
        if stripped.is_empty() || stripped.starts_with('*') {
            continue;
        }
        if let Some(cont) = stripped.strip_prefix('+') {
            if in_decl && assigns_m(cont) {
                return true;
            }
            continue;
        }
        let mut parts = stripped.split_whitespace();
        let Some(kw) = parts.next() else {
            in_decl = false;
            continue;
        };
        if !in_subckt {
            if kw.eq_ignore_ascii_case(".subckt")
                && parts
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case("npn13g2"))
            {
                in_subckt = true;
                in_decl = true;
                if assigns_m(stripped) {
                    return true;
                }
            }
            continue;
        }
        if kw.eq_ignore_ascii_case(".ends") {
            break;
        }
        if kw.eq_ignore_ascii_case(".param") || kw.eq_ignore_ascii_case(".params") {
            in_decl = true;
            if assigns_m(stripped) {
                return true;
            }
        } else {
            in_decl = false;
        }
    }
    false
}

fn has_osdi(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.path()
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("osdi"))
        })
}

/// Snapshot id of an install in a content-addressed store: the directory above `root`
/// (`<pkg>/<snapshot>/root/<pdk>/libs.tech/ngspice`) or below `versions` (ciel/volare).
fn snapshot_of(dir: &Path) -> Option<String> {
    dir.ancestors().find_map(|a| {
        let name = a.file_name()?.to_str()?;
        let parent = a.parent()?;
        if parent.file_name().is_some_and(|p| p == "versions") {
            return Some(name.to_owned());
        }
        (name == "root")
            .then(|| parent.file_name()?.to_str().map(str::to_owned))
            .flatten()
    })
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn ancestor_dirs(relative: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // The running executable's location makes discovery independent of the CWD
    // (e.g. `<root>/.work/target/RustSchem/release/rustschem` finds `<root>/.work/osdi`).
    let exe_dir = env::current_exe()
        .ok()
        .map(|p| p.canonicalize().unwrap_or(p))
        .and_then(|p| p.parent().map(Path::to_path_buf));
    // Keep the developer fallback for external Cargo target directories. A
    // portable binary searches runtime locations only.
    let build_dir = (option_env!("RUSTEDA_PORTABLE_BUILD") != Some("1"))
        .then(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    for start in env::current_dir()
        .into_iter()
        .chain(exe_dir)
        .chain(build_dir)
    {
        for parent in start.ancestors() {
            let path = parent.join(relative);
            if path.is_dir() && !dirs.contains(&path) {
                dirs.push(path);
            }
        }
    }
    dirs
}

/// OpenVAF compact models used by the supported PDK model cards: PSP103 (IHP MOS),
/// VBIC 1.3 4-/5-terminal (IHP `npn13G2` uses the 5-terminal self-heating `c b e s t` form),
/// BSIM4, R3-CMC (IHP `rhigh` / `rppd` / `rsil` three-terminal resistors), and MOSVAR
/// (IHP `sg13_hv_svaricap` accumulation varactor).
const OSDI_FILES: [&str; 7] = [
    "psp103.osdi",
    "psp103_nqs.osdi",
    "vbic_1p3.osdi",
    "vbic_1p3_5t.osdi",
    "bsim4.osdi",
    "r3_cmc.osdi",
    "mosvar.osdi",
];

fn discover_osdi(
    selected: Option<PathBuf>,
    snapshot: Option<&str>,
    fallback: &[(PathBuf, Option<String>)],
) -> (Vec<PathBuf>, Vec<String>) {
    let dirs: Vec<_> = env_path("RUSTEDA_OSDI_DIR")
        .into_iter()
        .chain(ancestor_dirs(".work/osdi"))
        // Open-PDK installs that ran `make` keep compiled models in `libs.tech/ngspice/osdi`.
        .chain(selected.into_iter().filter(|d| d.is_dir()))
        .collect();
    let mut paths = Vec::new();
    let mut warnings = Vec::new();
    for file in OSDI_FILES {
        if let Some(p) = dirs.iter().map(|d| d.join(file)).find(|p| p.is_file()) {
            paths.push(p);
        } else if let Some((p, other)) = fallback
            .iter()
            .map(|(d, snap)| (d.join(file), snap))
            .find(|(p, _)| p.is_file())
        {
            warnings.push(format!(
                "RSCHEM_PDK_MIXED_SNAPSHOT: {file} is not in the selected PDK snapshot `{}` or \
                 a workspace OSDI directory; using {} from snapshot `{}`",
                snapshot.unwrap_or("<unversioned>"),
                p.display(),
                other.as_deref().unwrap_or("<unversioned>"),
            ));
            paths.push(p);
        }
    }
    (paths, warnings)
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
        .collect();
    paths.sort_unstable();
    paths
}

/// Every installed copy of `kind`'s `libs.tech/ngspice` directory, in priority order.
fn discover_model_dirs(kind: PdkKind) -> Vec<(PathBuf, String)> {
    let (keys, prefix): (&[&str], _) = match kind {
        PdkKind::IhpSg13g2 => (&["RUSTEDA_IHP_PDK_ROOT", "IHP_PDK_ROOT"], "ihp"),
        PdkKind::Sky130A => (&["RUSTEDA_SKY130_ROOT"], "sky130"),
        PdkKind::Gf180mcuD => (&["RUSTEDA_GF180_ROOT"], "gf180"),
    };
    let roots = keys
        .iter()
        .copied()
        .chain(["PDK_ROOT"])
        .filter_map(|k| env_path(k).map(|p| (p, k)))
        .chain(env::current_dir().ok().map(|p| (p.join("pdks"), "pdks")))
        .chain(env_path("HOME").map(|p| (p.join("pdks"), "$HOME/pdks")));
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    let mut push = |dir: PathBuf, via: &str| {
        if !found.iter().any(|(d, _)| *d == dir) {
            found.push((dir, via.to_owned()));
        }
    };
    for (base, via) in roots {
        if let Some(dir) = models_under(&base, kind) {
            push(dir, via);
        }
        // Only visit known package layouts, never walk an entire PDK recursively.
        for package in children(&base) {
            let package_name = package
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            if package_name.starts_with(prefix) {
                for version in std::iter::once(package.clone()).chain(children(&package)) {
                    if let Some(dir) = models_under(&version, kind) {
                        push(dir, via);
                    }
                }
            } else if package.join("root").is_dir()
                && let Some(dir) = models_under(&package, kind)
            {
                push(dir, via);
            }
        }
    }
    found
}

fn models_under(base: &Path, kind: PdkKind) -> Option<PathBuf> {
    let name = kind.canonical_name();
    let mut roots = vec![
        base.to_owned(),
        base.join(name),
        base.join("root").join(name),
    ];
    match kind {
        PdkKind::IhpSg13g2 => {}
        PdkKind::Gf180mcuD => {
            roots.push(base.join("share/pdk").join(name));
            roots.push(base.join("root/share/pdk").join(name));
        }
        PdkKind::Sky130A => {
            for dir in ["ciel/sky130/versions", "root/ciel/sky130/versions"] {
                roots.extend(children(&base.join(dir)).iter().map(|p| p.join(name)));
            }
        }
    }
    roots
        .into_iter()
        .map(|p| p.join("libs.tech/ngspice"))
        .find(|dir| match kind {
            PdkKind::IhpSg13g2 => dir.join("models/cornerMOSlv.lib").is_file(),
            PdkKind::Sky130A => dir.join("sky130.lib.spice").is_file(),
            PdkKind::Gf180mcuD => {
                dir.join("sm141064.spice").is_file() || dir.join("sm141064.ngspice").is_file()
            }
        })
}

fn model_lines(dir: &Path, kind: PdkKind, corner: ProcessCorner) -> Vec<String> {
    let mut lines = Vec::new();
    let code = corner.as_str();
    match kind {
        PdkKind::IhpSg13g2 => {
            let other = match corner {
                ProcessCorner::Ss => "wcs",
                ProcessCorner::Ff => "bcs",
                _ => "typ",
            };
            for (file, section, suffix) in [
                ("MOSlv", "mos", code),
                ("MOShv", "mos", code),
                ("HBT", "hbt", other),
                ("RES", "res", other),
                ("CAP", "cap", other),
            ] {
                let path = dir.join(format!("models/corner{file}.lib"));
                if path.is_file() {
                    lines.push(format!(".lib '{}' {section}_{suffix}", path.display()));
                }
            }
        }
        PdkKind::Sky130A => {
            lines.push(format!(
                ".lib '{}' {code}",
                dir.join("sky130.lib.spice").display()
            ));
            lines.push(".options scale=1u".into());
        }
        PdkKind::Gf180mcuD => {
            let model = |base: &str| {
                ["spice", "ngspice"]
                    .into_iter()
                    .map(|ext| dir.join(format!("{base}.{ext}")))
                    .find(|p| p.is_file())
            };
            if let Some(design) = model("design") {
                lines.push(format!(".include '{}'", design.display()));
            }
            if let Some(lib) = model("sm141064") {
                let section = if corner == ProcessCorner::Tt {
                    "typical"
                } else {
                    code
                };
                lines.push(format!(".lib '{}' {section}", lib.display()));
            }
        }
    }
    lines
}
