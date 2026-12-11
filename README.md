# RustSchem

**Clean-room, pure-Rust, light-theme-first schematic capture, connectivity-aware editing, multi-simulator orchestration and EM co-simulation for analog/RF IC design, built for both engineers and AI agents.** RustSchem is a module of the [RustEDA](https://github.com/lab-emi/RustEDA) suite (`modules/RustSchem`), licensed Apache-2.0.

> **Status: Phase 0 (scaffolding) of `rustschem_development_plan.md`.** RustSchem cannot draw, netlist or simulate schematics yet. This README describes what exists today; everything else is listed under [Roadmap](#roadmap) and is not implemented.

## What exists in Phase 0

| Area | State |
| --- | --- |
| Workspace | 8-crate Cargo workspace (`edition = "2024"`, `resolver = "3"`, Rust `1.100.0`, `unsafe_code = "deny"`, Apache-2.0) |
| Core IR (`rustschem-core`) | Exact `i64` milli-grid coordinates (`mgu`), `D4` rotations/mirrors, generational-arena `SchematicDb`, canonical JSON with a SHA-256 `rev`, `ResourceLimits`, coded `RSCHEM_*` errors, SI parameter expressions, `EditOp` transaction log |
| Formats (`rustschem-formats`) | Canonical `.rschem` (`rustschem.sheet.v1`) and `.rsym` (`rustschem.symbol.v1`) read/write, external-symbol attribution enforcement |
| Simulators (`rustschem-sim`) | `rustschem.simulator.v1` manifest schema, 8 built-in manifests, black-box executable discovery and version probing (no simulation runs yet) |
| CLI (`rustschem`) | `new`, `inspect`, `simulators list`, `simulators probe`, with `rusteda.v1` JSON envelopes |
| Assets | 3 themes (`assets/themes/`), 8 simulator manifests (`assets/simulators/`) |
| Fixtures | 5 golden sheets (`fixtures/canonical/`), 6 hostile negative controls (`fixtures/hostile/`) |

`rustschem-symbols`, `rustschem-layout`, `rustschem-render` and `rustschem-app` are empty stubs for now.

## Clean room and acknowledgments

RustSchem is an independent clean-room implementation. It contains **no** code or assets from GPL/AGPL or competing tools. Those tools are only ever run as black-box binaries, and their file formats are only implemented from public format descriptions. See [`NOTICE`](NOTICE) for the full declaration.

- **[cascode-ai/analog-canvas](https://github.com/cascode-ai/analog-canvas)**: thanks for the inspiration on connectivity-aware analog schematic editing and Razavi-textbook-quality aesthetics. RustSchem is an independent Apache-2.0 clean-room implementation and contains **zero AGPL-3.0 code or assets** from analog-canvas.
- **[Qucs-S](https://github.com/ra3xdh/qucs_s)** and **[xschem](https://github.com/StefanSchippers/xschem)**: used only as black-box file-format interoperability targets and benchmark baselines.
- **Drafting conventions**: Behzad Razavi, *Design of Analog CMOS Integrated Circuits*; Allen & Holberg, *CMOS Analog Circuit Design*; Gray, Hurst, Lewis & Meyer, *Analysis and Design of Analog Integrated Circuits*; IEEE Std 315. Only the conventions are used. No figures were copied.
- **Third-party assets** (symbol packs, icons, fonts) must declare `source_repo`, `license_spdx`, `copyright` and `attribution_text`. If any of these is missing, loading fails with `RSCHEM_MISSING_ATTRIBUTION`.

## Architecture

```text
rustschem-cli ──► rustschem-sim ─────┐
      │         ► rustschem-formats ─┤
      │         ► rustschem-render ──┼──► rustschem-core   (i64 mgu IR, D4, arena DB, EditOp, limits, errors)
rustschem-app ──► rustschem-layout ──┤
                ► rustschem-symbols ─┘
```

| Crate | Responsibility (Phase 0 state) |
| --- | --- |
| `rustschem-core` | Integer-grid IR, `SchematicDb`, canonical schemas, parameter evaluation, transactions (**implemented**) |
| `rustschem-formats` | `.rschem` / `.rsym` codecs (**implemented**); xschem / Qucs-S / SPICE import and netlisters (planned) |
| `rustschem-sim` | Simulator manifests and probing (**implemented**); execution, datasets, `rustschem-expr` (planned) |
| `rustschem-symbols` | Clean-room Razavi-style symbol library (stub) |
| `rustschem-layout` | Analog-aware auto-placement and Manhattan A* routing (stub) |
| `rustschem-render` | Paper & Ink themes, SVG / PDF / PNG / `wgpu` renderers (stub) |
| `rustschem-app` | `winit` + `wgpu` + `egui_dock` desktop workbench (stub) |
| `rustschem-cli` | Agent-first `rustschem` binary (**implemented**: `new`, `inspect`, `simulators`) |

### Data model

- **Coordinates**: exact `i64` milli-grid units. `1G = 10,000 mgu = 10 pt` of logical paper, and `1 pt = 1,000 mgu`. `+x` points right and `+y` points up.
- **Transforms**: the eight `D4` placements, serialized as `R0`, `R90`, `R180`, `R270`, `MX`, `MXR90`, `MY`, `MYR90`.
- **Sheets** (`*.rschem`): deterministic pretty JSON with `schema = "rustschem.sheet.v1"`. Instances are sorted by `refdes`; wires, junctions, labels, ports and annotations are sorted, and maps have sorted keys. A load → save round-trip is byte-identical, and `rev` is `sha256:` over the canonical bytes.
- **Symbol ids**: `<pack>:<name>`, for example `ihp:sg13_lv_nmos`, `analog_basic:vdc`, `rf_ems:em_spiral_ind`. A hierarchical block that instantiates a subsheet uses `sheet:<subsheet-name>`.
- **Nets**: wires connect only at endpoints. A T-junction requires an explicit junction, and labels or ports name nets. A label of kind `supply` is a global rail. A label of kind `ground` is the simulator reference node. `pin_nets` records the intended pin-to-net mapping, which must match geometric connectivity (see [docs/visual-style.md](docs/visual-style.md#7-connectivity-drawing-rules-golden-fixtures)).

## CLI quickstart

Build the binary into the RustEDA superproject's shared target directory so other RustEDA tools can find it:

```sh
# From modules/RustSchem. Use `forge build --release` instead for faster iteration when forge is on PATH.
CARGO_TARGET_DIR="$PWD/../../.work/target/RustSchem" cargo build --release --bin rustschem
RUSTSCHEM="$PWD/../../.work/target/RustSchem/release/rustschem"

# Create a blank canonical sheet
"$RUSTSCHEM" new amp.rschem --pdk ihp-sg13g2 --format json

# Inspect a golden fixture (rev hash, counts, evaluated sheet parameters, hierarchy, EM blocks)
"$RUSTSCHEM" inspect fixtures/canonical/diff_amp.rschem
"$RUSTSCHEM" inspect fixtures/canonical/lna_28ghz_em.rschem --em --hierarchy --format json

# List built-in simulator manifests, then probe which ones are installed on this host
"$RUSTSCHEM" simulators list
"$RUSTSCHEM" simulators probe --format json

# Hostile inputs fail with a structured diagnostic and exit code 2 (never a panic)
"$RUSTSCHEM" inspect fixtures/hostile/cyclic_params.rschem --format json   # RSCHEM_PARAM_CYCLE
```

These global flags work with every subcommand: `--device <auto|cpu|gpu|metal|cuda>` (defaults to `$RUSTEDA_DEVICE`), `--threads <N>` (`0` means all cores), `--format <text|json>`, `--timing` (`wall_ms` is `null` by default for determinism), `-q`, `-v` and `-V`.

Exit codes:

- `0`: success.
- `1`: an electrical, simulation or measurement failure.
- `2`: invalid input, a revision conflict, an exceeded resource limit or an unavailable adapter.

Simulators are found through an environment variable (`$RUSTSCHEM_RUSTSPICE`, `$RUSTSCHEM_RUSTEMS`, `$RUSTSCHEM_NGSPICE`, …), then the relative `.work/target/<Module>/release/<bin>`, then `$PATH`. Never use absolute local paths. PDKs are located through `$RUSTEDA_IHP_ROOT`, `$RUSTEDA_SKY130_ROOT` and `$RUSTEDA_GF180_ROOT`.

## Fixtures

| Golden sheet (`fixtures/canonical/`) | Content |
| --- | --- |
| `diff_amp.rschem` | IHP SG13G2 NMOS pair, PMOS current-mirror load, tail mirror, `C_L`. Analyses: OP, AC, TRAN |
| `folded_cascode_ota.rschem` | Folded-cascode OTA with a bias mirror, a cascode mirror load and `C_L`. Analyses: OP, AC, NOISE |
| `bandgap.rschem` | Banba-style bandgap: `npn13G2` Q1/Q2 (1:N), ratioed `rhigh`, op-amp loop. Analyses: OP, DC temperature sweep, DC supply sweep |
| `ring_osc.rschem` | 5-stage ring built from 5 instances of the hierarchical subsheet `inv`. Analysis: TRAN |
| `lna_28ghz_em.rschem` | 28 GHz cascode LNA. `L_g`, `L_s` and `L_d` are RustEMS EM-backed spirals; `P1`/`P2` are 50 Ω ports. Analyses: SP 1–50 GHz, TRAN |

Every golden sheet has the following properties:

- It is already in canonical form, so load → save reproduces the file byte for byte.
- Its geometry is symmetric Razavi-style on the integer grid.
- Its wires, junctions, labels and ports produce exactly the connectivity declared in `pin_nets`.

Device sizing is illustrative and has **not** been verified in a simulator. The LNA's EM `source`/`ports` paths are relative to the RustSchem workspace root and point to the tracked RustEMS 28 GHz example spirals (`../RustEMS/examples/ihp_28ghz_lna_rsi/evolved/`).

| Hostile control (`fixtures/hostile/`) | Expected diagnostic |
| --- | --- |
| `malformed.rschem` (truncated JSON) | `RSCHEM_INVALID_JSON` |
| `unknown_schema.rschem` (`rustschem.sheet.v99`) | `RSCHEM_UNSUPPORTED_SCHEMA` |
| `cyclic_params.rschem` (`A = B + 1`, `B = A + 1`) | `RSCHEM_PARAM_CYCLE` |
| `coord_overflow.rschem` (origin `x = 9e18` mgu) | `RSCHEM_COORD_OVERFLOW` |
| `cyclic_hierarchy.rschem` (subsheet `inv` contains a subsheet named `inv`) | `RSCHEM_CYCLIC_HIERARCHY` |
| `missing_attribution.rsym` (`attribution: null`, loaded as external) | `RSCHEM_MISSING_ATTRIBUTION` |

## Simulators and themes

- `assets/simulators/*.toml` contains the built-in `rustschem.simulator.v1` manifests for `rustspice`, `rustems`, `ngspice`, `xyce`, `spectre`, `rustsim`, `palace` and `openems`. They mirror `builtin_simulator_manifests()` field for field. The plan's custom plugins go in `.rustschem/simulators/<name>.toml` (per project) or `~/.config/rustschem/simulators/<name>.toml` (per user); loading them is not implemented yet. Arguments are expanded as an argv array and never passed through a shell.
- `assets/themes/` contains `paper_light.toml` (the default Paper & Ink theme), `publication_bw.toml` and `signal_forge_dark.toml`. The visual specification is in [docs/visual-style.md](docs/visual-style.md).

## Roadmap

These phases come from `rustschem_development_plan.md`, and **none is implemented yet**:

1. Clean-room symbol library and the SVG / PDF / PNG / `wgpu` renderers.
2. Connectivity extraction, ERC, analog-aware auto-layout and routing, and the `edit`/`erc`/`auto-layout`/`diff` commands.
3. Netlisters and xschem / Qucs-S / SPICE / CDL interoperability.
4. Simulator execution, RustSpice and RustEMS co-simulation, and `rustschem-expr`.
5. The desktop workbench.
6. The plotting workbench and cross-probing.
7. Flagship end-to-end receipts.

## License

Apache-2.0. See [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
