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
}

/// Resolve PDK include lines and OSDI paths from environment variables or standard relative locations.
#[must_use]
pub fn resolve_pdk_context(pdk: Option<PdkKind>, corner: ProcessCorner) -> ResolvedPdkContext {
    let mut context = ResolvedPdkContext {
        pdk,
        corner,
        ..Default::default()
    };
    let mut pdk_osdi_dirs = Vec::new();
    if let Some(kind) = pdk {
        let installs = discover_model_dirs(kind);
        if let Some((dir, via)) = installs.first() {
            context.root_via = Some(via.clone());
            context.include_lines = model_lines(dir, kind, corner);
        }
        // The selected install supplies the model cards. Compiled OSDI models are
        // version-agnostic CMC binaries, so any installed copy of the same PDK
        // (e.g. a second hash under `~/pdks`) may provide a missing one.
        pdk_osdi_dirs = installs
            .into_iter()
            .map(|(dir, _)| dir.join("osdi"))
            .collect();
    }
    context.osdi_paths = discover_osdi(pdk_osdi_dirs);
    context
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
    for start in env::current_dir()
        .into_iter()
        .chain(exe_dir)
        .chain([PathBuf::from(env!("CARGO_MANIFEST_DIR"))])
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
/// BSIM4, and R3-CMC (IHP `rhigh` / `rppd` / `rsil` three-terminal resistors).
const OSDI_FILES: [&str; 6] = [
    "psp103.osdi",
    "psp103_nqs.osdi",
    "vbic_1p3.osdi",
    "vbic_1p3_5t.osdi",
    "bsim4.osdi",
    "r3_cmc.osdi",
];

fn discover_osdi(pdk_osdi_dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let dirs: Vec<_> = env_path("RUSTEDA_OSDI_DIR")
        .into_iter()
        .chain(ancestor_dirs(".work/osdi"))
        // Open-PDK installs that ran `make` keep compiled models in `libs.tech/ngspice/osdi`.
        .chain(pdk_osdi_dirs.into_iter().filter(|d| d.is_dir()))
        .collect();
    OSDI_FILES
        .into_iter()
        .filter_map(|file| dirs.iter().map(|d| d.join(file)).find(|p| p.is_file()))
        .collect()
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
    let (key, prefix) = match kind {
        PdkKind::IhpSg13g2 => ("RUSTEDA_IHP_PDK_ROOT", "ihp"),
        PdkKind::Sky130A => ("RUSTEDA_SKY130_ROOT", "sky130"),
        PdkKind::Gf180mcuD => ("RUSTEDA_GF180_ROOT", "gf180"),
    };
    let roots = [key, "PDK_ROOT"]
        .into_iter()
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
