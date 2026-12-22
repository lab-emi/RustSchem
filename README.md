<p align="center">
  <img src="docs/assets/rustschem-wordmark.svg" width="360" alt="RustSchem wordmark">
</p>

<p align="center">
  <strong>Clean-room, pure-Rust analog/RF &amp; mixed-signal schematic capture for engineers and AI agents. It combines a Paper &amp; Ink publication renderer, connectivity-aware editing, Razavi-style auto-layout, 78 built-in symbols, live SystemVerilog RTL &amp; Verilog-A/OSDI import, native RustSpice / RustEMS / <code>rusteda-ams</code> co-simulation, a 13-mode scientific, mixed-signal &amp; RF plotter, an RFIC PA &amp; layout-EM flow, direct GDS LVS, and xschem, Qucs-S, SPICE &amp; CDL interoperability.</strong><br>
  Measured on one Apple M6 host (2026-12-22): 3.87–4.21 ms CLI startup · 10.8 ms 4K PNG on CPU · 1.30 ms P50 frame with 25k devices at 3024×1964 (Metal, 767 FPS) · 9.13 ms auto-layout · 112 ms warm RTL sync · 18.6 ms warm OSDI cache · RustSpice 2.71× faster than ngspice-47 directly (1.48× via <code>rustschem sim</code>) with 6.4e-15 AC parity<br><br>
  <a href="docs/index.md">Documentation</a> ·
  <a href="https://github.com/lab-emi/RustEDA">RustEDA Suite</a> ·
  <a href="crates/rustschem-cli/MIXED_SIGNAL.md">Mixed-Signal CLI</a> ·
  <a href="docs/rfic-pa-flow.md">RFIC PA Flow</a> ·
  <a href="docs/benchmarks.md">Benchmarks</a> ·
  <a href="docs/architecture.md">Architecture</a> ·
  <a href="docs/cli-and-agents.md">CLI &amp; Agents</a> ·
  <a href="LICENSE">Apache-2.0</a>
</p>

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustschem-banner.svg">
  <img src="docs/assets/rustschem-banner.gif" width="1200" alt="RustSchem Signal Forge v2 animated pipeline banner">
</picture>

> **Status (2026-12-22): Phases 0–7, Mixed-Signal v2, and the 6-stage RFIC PA & Layout-EM flow are complete.** Every Phase 0–7 benchmark
> number in this README comes from [`docs/benchmarks/receipt.json`](docs/benchmarks/receipt.json),
> re-verified on one Apple M6 host (`macOS 27.3`, LLVM `rustc 1.100.0`) by [`benchmarks/run_campaign.py`](benchmarks/run_campaign.py),
> and the Phase 7 flagships, v2 mixed-signal flow, and four 28 GHz IHP SG13G2 PA flagships are verified by release integration tests
> (`phase7_flagships.rs`, `ams_flow.rs`, `mixed_native.rs`, `examples/flagship_pa_*`, and the RustEDA suite
> [Mixed-Signal Flow receipt](https://lab-emi.github.io/RustEDA/mixed-signal/)). Each number is
> labelled **CPU (0% GPU)** or **Apple M6 Metal GPU**. See the
> [goal table](docs/index.md#north-star-goals-verified-status) for full evidence and honest scope.

## Why RustSchem

RustSchem is built for two users at once: a designer who wants textbook-quality figures, and an
AI agent that needs a structured, scriptable interface with no GUI.

- **Publication output.** It renders sheets that look like the figures in Razavi, Allen & Holberg
  or Gray–Hurst–Lewis–Meyer, using 78 clean-room symbols (64 Phase 1 core + 14 RFIC/mixed-signal) and exact integer geometry. It writes
  SVG, vector PDF (no embedded fonts) and 4K PNG with no redrawing in Visio or Inkscape.
- **An agent-first CLI.** With `--format json`, every command, including `edit`, `erc`, `sim`
  and `adjoint`, prints one `rusteda.v1` JSON envelope; failures carry a stable `RSCHEM_*` code. An agent can therefore build,
  check, simulate and size a circuit with no GUI.
- **Native simulation & mixed-signal co-simulation.** Runs `RustSpice` and `RustEMS` natively,
  drives lock-step SPICE + HDL co-simulation via `rusteda-ams` (with stacked analog + digital +
  packed-bus Mixed Plot), runs direct GDS LVS via `RustLVS`, and supports any external simulator
  through sandboxed TOML plugins.
- **Live RTL & Verilog-A/OSDI mixed-signal v2 (`schema_version: 2`).** Imports SystemVerilog/Verilog
  modules directly via `rustsys inspect-interface` (`import-module` / `sync --source rtl`, preserving
  user artwork and custom pin offsets at `112 ms` P95 warm re-sync), compiles Verilog-A models into a
  content-addressed OpenVAF `.osdi` cache (`18.6 ms` warm hit), maintains coordinate-invariant
  electrical hashes (`elec_rev`), and links `RustSchem`, `RustLayout`, and `RustEDA Studio` over
  bi-directional `rusteda.focus.v1` cross-probing.
- **RFIC PA & layout-EM flow.** `rustschem match` synthesizes matching networks from S-parameters or
  load-pull. RustSpice `.hb`/`.pss`/load-pull/SOA results feed five RF plot modes, and an
  `rf_extracted` view simulates the `rusteda flow rf-extract` output. Four 28 GHz IHP SG13G2
  flagship PAs are checked against `ngspice-47`, KLayout and AWS Palace; all four flagships run
  all six stages, through post-EM `rf-opt` and PCell Jacobians (including chained
  `RustLayout → RustEMS → RustSpice` adjoint optimization on the cascode PA). See the
  [RFIC PA Flow](docs/rfic-pa-flow.md).

## Paper & Ink gallery

These images were rendered by the release binary during the benchmark campaign, then
losslessly recompressed. They are not screenshots.

<table>
  <tr>
    <td width="50%"><img src="docs/assets/diff_amp_paper_light.png" alt="IHP SG13G2 differential amplifier with current-mirror load in the Paper &amp; Ink light theme"></td>
    <td width="50%"><img src="docs/assets/lna_28ghz_em_paper_light.png" alt="28 GHz cascode LNA with RustEMS EM-backed spiral inductors in the Paper &amp; Ink light theme"></td>
  </tr>
  <tr>
    <td><em>Differential amplifier with a current-mirror load (IHP SG13G2). The sheet notes that its sizing is illustrative.</em></td>
    <td><em>28 GHz cascode LNA. <code>L_g</code>, <code>L_s</code> and <code>L_d</code> are RustEMS EM-backed spirals.</em></td>
  </tr>
  <tr>
    <td><img src="docs/assets/bode_paper_light.png" alt="Bode plot of a RustSpice AC sweep of an RC low-pass"></td>
    <td><img src="docs/assets/smith_28ghz_paper_light.png" alt="Smith chart of the RustEMS-extracted L_b spiral from 1 to 61 GHz"></td>
  </tr>
  <tr>
    <td><em>Bode plot of a real RustSpice AC sweep. The measured −3 dB point is 159,158.778 Hz; the analytic value is 159,154.943 Hz (relative error 2.41e-5).</em></td>
    <td><em>Smith chart of the <code>L_b.s2p</code> file that RustEMS extracted, 1–61 GHz, with Z/Y grids, VSWR circles and Q circles.</em></td>
  </tr>
</table>

The 28 GHz PA plots below come from Stage 2 (schematic level) of the flagship scripts in `examples/flagship_pa_*`. Each one is
a `rustschem plot` of a real RustSpice HB, load-pull or shooting result (see the
[RFIC PA Flow](docs/rfic-pa-flow.md#4-flagship-28-ghz-pa-summary)).

<table>
  <tr>
    <td width="50%"><img src="docs/assets/pa_a_load_pull.png" alt="PA-A 28 GHz cascode PA load-pull Smith chart with PAE and Pout contours"><br><em>PA-A cascode: load-pull PAE/Pout contours at −3 dBm (37/37 points converged, 25.11% peak PAE at Γ<sub>opt</sub>).</em></td>
    <td width="50%"><img src="docs/assets/pa_b_power_sweep.png" alt="PA-B 28 GHz differential neutralized PA power sweep"><br><em>PA-B differential neutralized: Pout/gain, PAE/DE and AM-PM power sweep.</em></td>
  </tr>
  <tr>
    <td><img src="docs/assets/pa_c_load_line.png" alt="PA-C 28 GHz Class-F collector dynamic load line at +4 dBm"><br><em>PA-C Class-F: collector dynamic load line at +4 dBm (<code>V</code> peak 4.363 V).</em></td>
    <td><img src="docs/assets/pa_d_power_sweep.png" alt="PA-D 28 GHz symmetric Doherty power sweep"><br><em>PA-D Doherty: power sweep (Psat 16.66 dBm, 25.38% peak PAE, 25.31% PAE at 6 dB OBO).</em></td>
  </tr>
</table>

## Measured highlights (Apple M6, 2026-12-22)

The host is an Apple M6 (12 cores: 2 Super, 4 Performance, 6 Efficiency) with 32 GiB of memory,
running macOS 27.3. The binary is `rustschem` 0.1.0, built with `cargo build --release` on
pinned LLVM rustc 1.100.0. Each CLI stage is the median of 7 runs of the whole process, including spawn time.
Full tables and the method are in [docs/benchmarks.md](docs/benchmarks.md).

| Stage | Compute | Result |
| --- | --- | --- |
| CLI startup (`--version`, `inspect`) | CPU (0% GPU) | 3.87 ms / 4.21 ms median |
| Netlist export: 4 sheets × 5 dialects (RustSpice, ngspice, CDL, Spectre, Verilog) | CPU (0% GPU) | 8.92 ms median of the 20 per-cell medians; 9.07 ms is the slowest median. All 20 outputs have the same SHA-256 on every run |
| Publication render of `diff_amp`: SVG / PDF / 4K PNG (3840×2160) | CPU (0% GPU) | 5.28 / 4.98 / 10.82 ms |
| Frame benchmark: 600 frames at 3024×1964 with 1k / 10k / 25k devices | **Apple M6 Metal GPU** | P50 0.516 / 0.683 / 1.304 ms (1,940 / 1,463 / 767 FPS). The targets are ≤ 4.0 ms at 1k and ≤ 8.3 ms at 25k |
| 10,000,000-point waveform (min/max mipmap) | CPU (0% GPU) | 18.87 ms build, 19.09 ms first frame, 0.173 ms per zoom step (5,779 FPS) |
| Interactive Tuner: 20 steps on real RustSpice | CPU (0% GPU) | In-process P50 7.94 ms; as a separate CLI process per step, P50 16.88 ms |
| ERC (12 rules) on 5 golden sheets | CPU (0% GPU) | 3.90–4.54 ms median wall time (0.29–0.38 ms inside the process); 0 errors |
| `auto-layout` of `diff_amp` / `folded_cascode_ota` | CPU (0% GPU) | 9.13 / 10.03 ms median wall time |

### Same-host black-box comparisons (all CPU, 0% GPU)

**`ngspice-47`** on an RC low-pass (`.op`, `.ac` with 1,001 points, `.tran` with about 4,000
points):

- RustSpice and ngspice agree to 6.42e-15 on the complex AC `v(out)`, to 0 at the operating
  point, and to 2.673e-6 on the transient (normalised to the reference maximum).
- **After lazy GPU probing in `RustEDA-Common`, RustSpice is faster than `ngspice-47` even on this tiny deck:** 4.84 ms vs 13.12 ms when each is run directly (**2.71×** faster). Through `rustschem sim` the figures are **16.54 ms** (RustSpice) vs **24.48 ms** (ngspice, **1.48×** faster).

**`qucs-s` s26.1.1**, using `qucs-s -n` and `-p` on the same `.sch` file:

| Step | qucs-s | RustSchem | Speed-up |
| --- | --- | --- | --- |
| Netlist (RustSchem also imports the `.sch`) | 118.61 ms | 19.31 ms | 6.1× |
| Print to SVG | 115.94 ms | 5.26 ms | 22.1× |
| Print to PDF | 142.54 ms | 5.14 ms | 27.7× |
| Print to PNG | 125.04 ms | 7.62 ms | 16.4× |

The PNG sizes differ: qucs-s writes 567×478 and RustSchem writes 2400×1600. Both netlists have
the same element set and the same R and C values. There is one known gap: the importer drops the
large-signal `SIN(...)` part of the `Vac` source and reports it with a diagnostic.

**`xschem`** is `not_installed_on_host`, so no comparison was made.

## Capabilities by phase

| Phase | What it delivered | Gate |
| --- | --- | --- |
| 0 | 8-crate workspace; `i64` milli-grid IR (`CoordMgu`); D4 transforms; generational-arena `SchematicDb`; canonical JSON with a SHA-256 `rev`; `ResourceLimits`; 18 `RSCHEM_*` codes; SI parameter expressions | Done |
| 1 | 64 clean-room symbols (analog, RF/EM, IHP, SKY130, GF180); Paper & Ink 4-backend renderer: SVG, PDF 1.7, Rayon CPU SDF raster and `wgpu` SDF | Done |
| 2 | Union-find connectivity; 12-rule ERC; analog-aware placer (diff pair, current mirror, cascode, inverter, follower, RC, LC); A* router; 17-op transactions with `--base-rev` CAS | Done |
| 3 | Netlisting to RustSpice, ngspice, Xyce, Spectre, CDL and Verilog; xschem `.sch`/`.sym` import and export; Qucs-S and SPICE import; IHP, SKY130 and GF180 corners; RustLVS-clean CDL | Done |
| 4 | SimulationBus; native RustSpice; RustEMS EM blocks with a SHA-256 cache; chained EM + SPICE adjoint; `rustschem.simulator.v1` TOML plugins with a sandbox; `rustschem-expr` (51 functions) | Done |
| 5 | `winit` + `wgpu` + `egui_dock` workbench (Canvas, Symbols, Inspector, Hierarchy, ERC, Tuner, Console and Plot docks); Interactive Tuner; `rustschem bench` | Done |
| 6 | Plotter with 7 modes (waveform, Bode, Smith, FFT, eye, sweep, histogram); 10M-point mipmap; RustLVS back-annotation; SPEF annotation; RustLayout `--watch-focus` cross-probing | Done |
| 7 | Dual flagship human + agent closed loops (IHP PSP103 OTA + bandgap: `48.33 dB` DC gain, `26.41 MHz` UGBW, `82.93°` PM, `0` RustLVS mismatches; 28 GHz LNA + 4 RustEMS blocks + KiCad BPF: `S21 = 16.03 dB`, `K = 1.98`, `100%` warm EM cache hits, `6.81e-13%` AC vs `ngspice-47`); quiet-host benchmarks; docs; CI | Done |
| MS v2 | Mixed-Signal v2 (`schema_version: 2`, coordinate-invariant `elec_rev`, packed vector buses + 8/8 mutant ERC, `import-module` via `RustSys`, `import-va` + OSDI cache, multi-view `ViewConfig`, `rusteda-ams` co-sim backend, stacked Mixed Plot SVG/PDF/PNG, direct GDS LVS, Flow Status Ribbon, `rusteda.focus.v1`) | Done |

## Quickstart

```sh
# From modules/RustSchem inside the RustEDA superproject
CARGO_TARGET_DIR="$PWD/../../.work/target/RustSchem" cargo build --release --bin rustschem
export PATH="$PWD/../../.work/target/RustSchem/release:$PATH"

S=fixtures/canonical/diff_amp.rschem
rustschem inspect "$S" --format json                       # rev, counts, nets
rustschem erc "$S" --strict --format json                  # exit 1 when there are errors
rustschem auto-layout "$S" --style razavi --symmetry auto --route astar --out /tmp/amp.rschem
rustschem render /tmp/amp.rschem --out amp.pdf --theme paper-light
rustschem netlist /tmp/amp.rschem --dialect cdl --out amp.cdl --format json
rustschem view "$S"                                        # desktop workbench (GPU)

# Mixed-signal v2: import RTL + Verilog-A, run lock-step rusteda-ams co-sim, render Mixed Plot
rustschem import-module sar_ctrl.sv --top sar_ctrl --sheet adc.rschem --instance UCTRL
rustschem import-va sar_cmp.va --spice sar_cmp_ihp.sp --sheet adc.rschem --instance XCMP
rustschem sim adc.rschem --backend rusteda-ams --out-dir run_ams --format json
rustschem plot run_ams/run.json --kind mixed --trace 'v(vin)' --digital clk --bus dout --out adc.svg
```

- **Headless builds:** `cargo build --release --no-default-features --bin rustschem` builds
  without `winit` or `egui`.
- **Simulators:** RustSpice and RustEMS are found through `$RUSTSCHEM_RUSTSPICE` /
  `$RUSTSCHEM_RUSTEMS`, the superproject's `.work/target/<Module>/release` directory, or `PATH`.
- **PDKs:** set `$RUSTEDA_IHP_PDK_ROOT`, `$RUSTEDA_SKY130_ROOT` or `$RUSTEDA_GF180_ROOT`;
  otherwise RustSchem looks in `$PDK_ROOT`, `./pdks` and `~/pdks`.

See [CLI & Agents](docs/cli-and-agents.md) for every command, payload and exit code.

## Architecture

```text
rustschem-cli ─┬─► rustschem-app (feature "gui", default) ─► all six library crates below
               ├─► rustschem-sim ─────► rustschem-formats ─┐
               ├─► rustschem-render ───────────────────────┤
               ├─► rustschem-layout ───────────────────────┴─► rustschem-symbols ─► rustschem-core
               └─► rusteda-compute (shared RustEDA device selection)
```

| Crate | Responsibility |
| --- | --- |
| `rustschem-core` | `CoordMgu` integer geometry, D4 transforms, arena `SchematicDb`, canonical revisions, transactions, union-find connectivity, the 12-rule ERC, limits and errors (no runtime dependencies) |
| `rustschem-symbols` | 78 clean-room `.rsym` symbols (64 Phase 1 core + 14 RFIC/mixed-signal) and pack attribution enforcement |
| `rustschem-layout` | Analog-aware placer, A* router, rubber-band moves, auto-splice, label placement and structural diff |
| `rustschem-formats` | `.rschem`, xschem, Qucs-S and SPICE import; netlisters for 6 dialects; PDK corners |
| `rustschem-render` | Paper & Ink display list; SVG, PDF, CPU and `wgpu` backends; the scientific plotter |
| `rustschem-sim` | SimulationBus, RustSpice and RustEMS drivers, TOML plugins, datasets and `rustschem-expr` |
| `rustschem-app` | Desktop workbench, Interactive Tuner and cross-probing |
| `rustschem-cli` | The `rustschem` binary (the `gui` feature is on by default) |

See [Architecture](docs/architecture.md) for the full design.

## Documentation

- [Overview and goal status](docs/index.md)
- [Architecture](docs/architecture.md)
- [CLI & Agents](docs/cli-and-agents.md) and [Mixed-Signal v2 CLI Guide](crates/rustschem-cli/MIXED_SIGNAL.md)
- [Simulators](docs/simulators.md)
- [Compatibility](docs/compatibility.md)
- [Visual Style](docs/visual-style.md)
- [Benchmarks](docs/benchmarks.md) and the [receipt](docs/benchmarks/receipt.json)

## Acknowledgments & Clean-Room Statement

RustSchem is an independent clean-room implementation, licensed Apache-2.0. It contains **no**
code, symbols, fonts or other assets copied from GPL or AGPL projects, or from any competing
tool:

- External tools are only ever run as **black-box binaries**, in separate processes.
- External file formats are implemented only from **public format descriptions** and from files
  we wrote ourselves.

The full declaration is in [`NOTICE`](NOTICE).

- **[analog-canvas](https://github.com/cascode-ai/analog-canvas)** (cascode-ai): thank you for
  the inspiration on connectivity-aware analog schematic editing and Razavi-textbook-quality
  drafting aesthetics. RustSchem is an independent Apache-2.0 clean-room implementation and
  contains **zero AGPL-3.0 code or assets** from analog-canvas. No source was read, translated
  or copied.
- **[Qucs-S](https://github.com/ra3xdh/qucs_s)**: thank you for a long-standing open RF/analog
  schematic environment. It is used only as a black-box `.sch` interoperability target and as a
  same-host benchmark baseline.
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

## License

RustSchem is licensed under Apache-2.0; see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
Contributions follow the RustEDA rules: clean-room only, honest status reporting, deterministic
integer units, `#![deny(unsafe_code)]`, and DCO-signed commits.
