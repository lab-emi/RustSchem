# RustSchem

**RustSchem** is the analog/RF and mixed-signal schematic engine of the RustEDA suite. It is a clean-room,
pure-Rust (`#![deny(unsafe_code)]`), Apache-2.0 tool for engineers and AI agents. It covers:

- schematic capture with a light Paper & Ink theme and `schema_version: 2` mixed-signal IR (`elec_rev`, packed vector buses, multi-view `ViewConfig`);
- connectivity-aware editing and a 12-rule ERC (plus packed-bus width/slice/tap validation);
- Razavi-style auto-layout;
- live SystemVerilog RTL import (`rustsys inspect-interface`) and Verilog-A / OpenVAF `.osdi` cached import;
- publication SVG, PDF and 4K PNG output;
- native `RustSpice` simulation, `RustEMS` EM co-simulation with a chained adjoint, and lock-step `rusteda-ams` analog+digital co-simulation;
- a 13-mode scientific, mixed-signal & RF plotter (7 core + stacked mixed-signal + 5 RF modes);
- xschem, Qucs-S, SPICE, CDL, direct GDS LVS (`RustLVS`), Flow Status Ribbon, and `rusteda.focus.v1` cross-probing.

The `rustschem` CLI prints one `rusteda.v1` JSON envelope per command, so an agent can run the
whole loop headlessly. The `winit` + `wgpu` + `egui_dock` workbench gives a person the same
operations on a Retina canvas.

!!! note "Project status (2026-12-22)"
    Phases 0–7, Mixed-Signal v2, and the 6-stage RFIC PA & Layout-EM flow are **complete**, each backed by machine-readable receipts and
    release integration tests. Every Phase 0–7 timing number on this site comes either from
    [`benchmarks/receipt.json`](benchmarks/receipt.json), re-verified on one Apple M6 host (`macOS 27.3`, LLVM `rustc 1.100.0`),
    or from a named release test (`phase7_flagships.rs`, `ams_flow.rs`, `mixed_native.rs`) that
    asserts it. The [goal table](#north-star-goals-verified-status) below shows which source backs
    each claim and what remains partial.

## Paper & Ink gallery

Every image below was produced by the release `rustschem` binary in the Phase 7 campaign
(`--theme paper-light`, CPU rasteriser) and then losslessly recompressed. They are not
screenshots, and nothing was redrawn by hand.

![IHP SG13G2 differential amplifier rendered in the Paper & Ink light theme](assets/diff_amp_paper_light.png)

*`fixtures/canonical/diff_amp.rschem`, titled "Differential amplifier with current-mirror load
(IHP SG13G2)" and drawn in the Razavi textbook style. Its sizing is illustrative; `rustschem sim`
runs it on RustSpice with the IHP models (A<sub>0</sub> 24.6 dB, UGBW 97 MHz). The image was
rendered before the sheet gained its `V_SS` reference source.*

![28 GHz LNA with RustEMS EM-backed spiral inductors in the Paper & Ink light theme](assets/lna_28ghz_em_paper_light.png)

*`fixtures/canonical/lna_28ghz_em.rschem`: a 28 GHz cascode LNA on IHP SG13G2. The `L_g`, `L_s`
and `L_d` spirals are EM-backed instances (marked with the EM badge) that RustEMS solves and
caches. The sheet's own note says its MOS sizing is illustrative.*

![Bode plot of a RustSpice RC low-pass filter](assets/bode_paper_light.png)

*`rustschem plot --kind bode` over a real RustSpice AC sweep of an RC low-pass (R = 1 kΩ,
C = 1 nF). The measured −3 dB corner is 159,158.778 Hz; the analytic value is 159,154.943 Hz
(relative error 2.41e-5).*

![Smith chart of the RustEMS-extracted L_b spiral](assets/smith_28ghz_paper_light.png)

*`rustschem plot --kind smith` of the `L_b.s2p` Touchstone file that RustEMS extracted for the
IHP SG13G2 28 GHz LNA, from 1 to 61 GHz. The chart has Z and Y grids, VSWR circles (1.5, 2, 3)
and constant-Q circles (1, 2, 5). S11 and S22 overlap almost exactly.*

## North-Star goals: verified status

The development plan defines RustSchem as *done* only when all eight goals G1–G8 have
machine-readable receipts. The table gives each goal's status on 2026-12-12.

- **Receipt** means a number from [`benchmarks/receipt.json`](benchmarks/receipt.json).
- **Test** means a Rust integration test that asserts the threshold on every `cargo test` run.

| Goal | Target (from the plan) | Evidence | Status |
| --- | --- | --- | --- |
| **G1** Publication-grade Paper & Ink aesthetics | 64+ clean-room symbols (now 78); one-command SVG, PDF and 4K PNG; GPU vs CPU IoU ≥ 99.0% | **Receipt:** `diff_amp` SVG 5.28 ms, PDF 4.98 ms, 4K PNG 10.82 ms (median wall time); output bytes stable across all 7 runs. **Test:** `crates/rustschem-render/tests/phase1_render.rs` asserts IoU ≥ 0.990 against the GPU; `crates/rustschem-symbols/tests/phase1_symbols.rs` checks all built-in symbols (78 total) | **Verified** |
| **G2** Lightweight desktop GUI | 1k devices P50 ≤ 4.0 ms; 25k devices P50 ≤ 8.3 ms at 3024×1964; idle uses `ControlFlow::Wait`; inline ERC < 2 ms; cold start to first interactive frame < 80 ms | **Receipt (Apple M6 Metal, 600 frames):** 1k P50 0.516 ms, 25k P50 1.304 ms (`767 FPS`). **Test:** `phase2_layout.rs` (`thousand_device_incremental_erc`) asserts incremental ERC on 1,000 devices < 2 ms in release builds; `phase5_workbench_bench.rs` asserts the `ControlFlow::Wait` discipline and that a frame without input never re-arms a redraw | **Partial.** Frame-time gates were re-measured. GUI cold start to first frame and live idle CPU were *not* re-measured in Phase 7; the campaign measures only CLI startup (median 3.87–4.21 ms) |
| **G3** Agent-first CLI and auto-layout | `auto-layout` < 30 ms; CPU render < 40 ms; 12 topologies, each re-netlisted to an equivalent of its input | **Receipt:** `auto-layout` median wall time 9.13 ms (`diff_amp`) and 10.03 ms (`folded_cascode_ota`); 4K PNG 10.82 ms. **Test:** `phase2_cli.rs` (`auto_layout_cross_verifies_twelve_analog_rf_topologies`) and `phase3_netlist_lvs.rs` (`spice_import_auto_layout_cdl_roundtrip_10_circuits`, checked with RustLVS) | **Verified.** The render timing was measured without `--annotate` overlays |
| **G4** Native RustSpice + RustEMS, and any simulator | Agrees with `ngspice-47`; Tuner < 50 ms; chained EM+SPICE adjoint within ≤ 1e-5 of finite differences; TOML plugins | **Receipt:** maximum normalised difference vs `ngspice-47` is 6.42e-15 (AC) and 2.673e-6 (transient); direct RustSpice is **2.71× faster** than `ngspice-47` (`4.84` vs `13.12 ms`, **1.48×** via `rustschem sim`); Tuner P50 7.94 ms (library) and 16.88 ms (full CLI process). **Test:** `phase4_sim_cosim.rs` asserts the chained adjoint is within ≤ 1e-5 of central finite differences, the DC adjoint within 1e-9 of the closed form, and the plugin sandbox's timeout and rejection behaviour | **Verified core.** RustSchem calls `rustems solve` only, never `rustems fit` or `cascade`. The `openems` and `palace` manifests are probe-only (see [Benchmarks](benchmarks.md#81-vs-ngspice-47-cpu-0-gpu)) |
| **G5** Plotter and `rustschem-expr` | Bode, Smith, FFT, eye and Monte Carlo plots (now 13 modes incl. mixed + RF); 40+ functions (now 93) within ≤ 1e-9 of a NumPy/SciPy oracle | **Receipt:** 10,000,000-point waveform mipmap built in 18.87 ms, first frame 19.09 ms, zoom 0.173 ms (`5,779 FPS`); Bode −3 dB within 2.41e-5 of analytic. **Test:** `crates/rustschem-sim/tests/phase4_dataset_expr.rs` checks the built-in functions (93 total) against a Python oracle at 1e-9 | **Verified** |
| **G6** xschem, Qucs-S, SPICE, CDL and the RustEDA ecosystem | Electrical topology and key parameters match 100%; LVS-clean CDL; `--watch-focus` cross-probing | **Receipt:** for `qucs-s` s26.1.1, the element set (C1, R1, V1, V2) and the R and C values match. **Test:** `phase3_cli_interop.rs` (xschem round-trip, revision-exact, and rejection of hostile TCL); `phase3_netlist_lvs.rs` (`rustlvs_real_binary_cdl_verification`, 0 mismatches); `phase5_workbench_bench.rs` (`watch_focus_poll_detects_changes`) | **Partial.** The Qucs-S importer drops the large-signal `SIN(...)` part of a `Vac` source and warns about it (`V2` becomes `DC 0 AC 1 0`). xschem is not installed on the benchmark host, so there is no black-box xschem comparison |
| **G7** Two flagship human + agent closed loops | IHP OTA + bandgap; 28 GHz LNA + RustEMS + PCB | **Test:** `crates/rustschem-cli/tests/phase7_flagships.rs` (`examples/flagship_a_ihp_ota_bandgap` & `examples/flagship_b_28ghz_lna_pcb`). Flagship A runs real IHP SG13G2 PSP103 OP/DC/AC/TRAN/NOISE + 3 adjoint updates (`48.33 dB` DC gain, `26.41 MHz` UGBW, `82.93°` PM, `13`-device RustLVS `0` mismatches). Flagship B solves 4 real RustEMS blocks (`100%` warm cache hits, passive/reciprocal) + KiCad BPF (`S21 = 16.03 dB`, `K = 1.98`, `6.81e-13%` AC vs `ngspice-47`, TopMetal2 conductivity adjoint verified) | **Verified** *(Flagship B uses a small-signal transconductor equivalent model for the active stage)* |
| **G8** Engineering discipline | `deny(unsafe_code)`; Rust 1.100.0; fmt, clippy, deny; 1T == NT determinism; no local paths | **Test:** `phase3_netlist_lvs.rs` (`determinism_1t_4t_12t_across_15_circuits`, byte-identical). **CI:** `.github/workflows/ci.yml` runs fmt, clippy (with and without the GUI feature), tests on Mesa Lavapipe, `cargo doc -D warnings` and `cargo deny` | **Enforced locally.** The CI workflow is new in Phase 7 and has not yet run on GitHub |

## Quickstart

Build the release binary from `modules/RustSchem` inside the RustEDA superproject:

```sh
CARGO_TARGET_DIR="$PWD/../../.work/target/RustSchem" cargo build --release --bin rustschem
export PATH="$PWD/../../.work/target/RustSchem/release:$PATH"
# Headless servers and CI: no winit/egui; `view` is disabled
cargo build --release --no-default-features --bin rustschem
```

Then run the agent loop on a golden sheet:

```sh
S=fixtures/canonical/diff_amp.rschem
rustschem inspect "$S" --format json                       # rev, instances, nets
rustschem erc "$S" --strict --format json                  # 12 rules, exit 1 on errors
rustschem auto-layout "$S" --style razavi --symmetry auto --route astar --out /tmp/amp.rschem
rustschem render /tmp/amp.rschem --out amp.pdf --theme paper-light
rustschem netlist /tmp/amp.rschem --dialect cdl --out amp.cdl --format json
rustschem view "$S"                                        # desktop workbench (GPU)

# With your own sheet `rc.rschem` and RustSpice on PATH (or $RUSTSCHEM_RUSTSPICE):
RAW=$(rustschem sim rc.rschem --analysis op,ac --out-dir run --format json | jq -r .payload.raw_path)
rustschem plot "$RAW" --kind bode --expr 'v(out)' --out rc_bode.svg --format json
```

Each command prints one `rusteda.v1` envelope with `--format json`. The exit code is `0` on
success, `1` for a domain failure (ERC, simulation, LVS mismatch, diff found) and `2` for any
other error. See [CLI & Agents](cli-and-agents.md) for every flag and payload.

## Mixed-Signal v2 Integration

RustSchem v2 (`schema_version: 2`) extends the schematic capture engine into the front-end of the [RustEDA Mixed-Signal Analog + Digital Flow](https://lab-emi.github.io/RustEDA/mixed-signal/) while remaining 100% backward-compatible with frozen v1 sheets (`5/5` byte-identical):

- **Coordinate-invariant electrical digest (`elec_rev`)**: Separates electrical identity from visual layout (`revision_sha256`), enabling zero-churn ECO sync across `RustSchem`, `RustLayout`, and `RustROAD`.
- **Packed vector buses & live RTL/Verilog-A import**: `rustschem import-module` queries `rustsys inspect-interface` (verified on `200` positive / `100` negative SV-2017 interfaces; `112 ms` P95 warm re-sync preserving user geometry and custom pin offsets), and `rustschem import-va` parses Verilog-A ports with content-addressed OpenVAF `.osdi` caching (`18.6 ms` warm hit).
- **Multi-view partitioning, `rusteda-ams` co-sim & stacked Mixed Plot**: Partitioning honors `ViewConfig` (`functional` / `transistor` / `timed` / `extracted`, hard-locking `extracted` without Tier 3 PEX evidence), executes native lock-step SPICE + HDL co-simulation via `--backend rusteda-ams`, and renders stacked analog + 4-state digital (`0/1/X/Z`) + packed-bus Mixed Plots in SVG, PDF, and PNG.
- **Direct GDS LVS, Flow Status Ribbon & semantic focus**: Supports direct `rustschem lvs --layout chip.gds` (via `RustLVS`), displays live Tier 0–3 abstract/sync status in the workbench Flow Status Ribbon, and exchanges semantic `rusteda.focus.v1` messages with `RustLayout` and `RustEDA Studio`. See the [Mixed-Signal CLI Guide](../crates/rustschem-cli/MIXED_SIGNAL.md).

## RFIC PA & Layout-EM Flow

RustSchem is the capture and analysis front end of the 6-stage mmWave PA flow, which also covers layout, EM extraction and re-centering. The flow runs from capture to adjoint re-centering on IHP SG13G2:

- **Matching synthesis:** `rustschem match` synthesizes nine topologies (L/π/T, single and double stub, λ/4, transformer, balun, 2f₀/3f₀ trap). It works from a RustSpice `--sp-json` or straight from a load-pull optimum, and writes reviewable `rustschem.edit.v1` / `rustlayout.edit.v1` batches.
- **Large-signal RF:** RustSpice provides `.hb` (1 and 2 tones), shooting `.pss`, `.loadpull`/`.sourcepull`, and SOA screening. `rustschem adjoint` exposes the HB metrics (`pae_pct`, `pout_dbm`, `vce_pk:<dev>`, …).
- **RF plotting:** five RF plot modes (`load_pull_smith`, `stability_circles`, `dynamic_load_line`, `pa_power_sweep`, `polar`) bring the plotter to 13 modes.
- **Extracted view:** an `rf_extracted` simulation view binds the `rusteda flow rf-extract` output. It uses exact Touchstone `Y` blocks for `.sp`/`.hb` and passive Vector-Fit macros for `.tran`/`.pss`, in either `per_block` or `coupled_passive_network` mode.
- **Flagships:** four 28 GHz flagships (cascode, differential neutralized, Class-F, Doherty) check every stage against `ngspice-47`, KLayout and AWS Palace receipts. All four flagships run all six stages (`stages_pending: []`), including post-EM `rf-opt` and PCell Jacobians (with live chained `RustLayout → RustEMS → RustSpice` adjoint optimization on the cascode PA).

See [RFIC PA Flow](rfic-pa-flow.md) for the contracts, the G1–G8 verification snapshot, the 4-flagship summary and the referee caveats.

## Documentation

| Page | Contents |
| --- | --- |
| [Architecture](architecture.md) | The 8-crate graph, integer `CoordMgu` geometry, the arena, canonical revisions, transactions, connectivity and ERC, the placer and router, the 4-backend renderer, the SimulationBus, the plotter |
| [CLI & Agents](cli-and-agents.md) | The `rusteda.v1` envelope, exit codes, `--base-rev` concurrency, and every subcommand with examples |
| [Simulators](simulators.md) | RustSpice, the Interactive Tuner, the RustEMS EM cache, the chained adjoint, PDK corners, `rustschem-expr`, TOML plugins and their sandbox |
| [RFIC PA Flow](rfic-pa-flow.md) | End-to-end 6-stage RFIC PA & Layout-EM co-simulation: `rustschem match`, `.hb`/`.pss`/load-pull/SOA, 5 RF plot modes, `rf-extract`, `rf-opt`, and referee caveats |
| [Compatibility](compatibility.md) | xschem, Qucs-S, SPICE, CDL, RustLVS, SPEF and RustLayout cross-probing |
| [Visual Style](visual-style.md) | The Paper & Ink drafting standard and connectivity drawing rules |
| [Benchmarks](benchmarks.md) | The Phase 7 Apple M6 campaign: CPU (0% GPU) stages, Metal GPU stages, and the `ngspice`, `qucs-s` and `xschem` comparisons |

## Acknowledgments & Clean-Room Statement

RustSchem is an independent clean-room implementation, licensed Apache-2.0. It contains **no**
code, symbols, fonts or other assets copied from GPL or AGPL projects, or from any competing
tool:

- External tools are only ever run as **black-box binaries**, in separate processes.
- External file formats are implemented only from **public format descriptions** and from files
  we wrote ourselves.

The full declaration is in the module's `NOTICE` file.

- **[analog-canvas](https://github.com/cascode-ai/analog-canvas)** (cascode-ai): thank you for
  the inspiration on connectivity-aware analog schematic editing and Razavi-textbook-quality
  drafting aesthetics. RustSchem is an independent Apache-2.0 clean-room implementation and
  contains **zero AGPL-3.0 code or assets** from analog-canvas. No source was read, translated
  or copied.
- **[Qucs-S](https://github.com/ra3xdh/qucs_s)**: thank you for a long-standing open RF/analog
  schematic environment. It is used only as a black-box `.sch` interoperability target and as a
  same-host benchmark baseline (`qucs-s -n` and `-p`).
- **[xschem](https://github.com/StefanSchippers/xschem)**: thank you for the de facto open
  analog schematic format of the SKY130, GF180 and IHP communities. RustSchem implements
  `file_version` 1.0–1.3 `.sch`/`.sym` from the public format description and never runs TCL.
- **Drafting conventions**, used for conventions only, with no figures copied:
  - Behzad Razavi, *Design of Analog CMOS Integrated Circuits*;
  - Phillip E. Allen and Douglas R. Holberg, *CMOS Analog Circuit Design*;
  - Paul R. Gray, Paul J. Hurst, Stephen H. Lewis and Robert G. Meyer, *Analysis and Design of
    Analog Integrated Circuits*;
  - IEEE Std 315 and IEC 60617 graphic symbols.
- **Third-party symbol packs, icons and fonts** must declare `source_repo`, `license_spdx`,
  `copyright` and `attribution_text`. If any of these is missing, loading fails with
  `RSCHEM_MISSING_ATTRIBUTION`.
- **Simulators** are black-box executables, driven only through `rustschem.simulator.v1`
  manifests: [ngspice](https://ngspice.sourceforge.io/), Xyce, Spectre, openEMS and Palace.
