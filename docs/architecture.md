# Architecture

RustSchem is an 8-crate Cargo workspace. It uses edition 2024 and `resolver = "3"`, is pinned to
Rust 1.100.0, and sets `unsafe_code = "deny"` for the whole workspace. Each layer depends only on
the layers below it. The CLI and the desktop workbench are thin front-ends over the same core
database, so a human editing in the GUI and an AI agent driving `rustschem edit` operate on one
data model.

## Crate graph

```mermaid
flowchart LR
    cli["rustschem-cli<br/>(rustschem binary)"]
    app["rustschem-app<br/>winit + wgpu + egui_dock"]
    sim["rustschem-sim<br/>SimulationBus, RustSpice/RustEMS,<br/>TOML plugins, rustschem-expr"]
    render["rustschem-render<br/>SVG / PDF / CPU raster / wgpu SDF,<br/>scientific plots"]
    layout["rustschem-layout<br/>Razavi placer, A* router,<br/>rubber-band, diff"]
    formats["rustschem-formats<br/>.rschem/.rsym, netlisters,<br/>xschem / Qucs-S / SPICE, PDKs"]
    symbols["rustschem-symbols<br/>78 clean-room symbols,<br/>pack loader"]
    core["rustschem-core<br/>i64 mgu IR, arena DB, SHA-256 rev,<br/>EditOp tx, connectivity, ERC"]
    compute["rusteda-compute<br/>(RustEDA-Common)"]

    cli --> app
    cli --> sim
    cli --> render
    cli --> layout
    cli --> formats
    cli --> compute
    app --> sim
    app --> render
    app --> layout
    sim --> formats
    formats --> symbols
    layout --> symbols
    render --> symbols
    symbols --> core
    sim --> core
    formats --> core
    layout --> core
    render --> core
    app --> core
```

| Crate | Responsibility | Key modules |
| --- | --- | --- |
| `rustschem-core` | Integer-grid IR, generational-arena `SchematicDb`, canonical JSON with a SHA-256 `rev`, `EditOp` transactions, resource limits, SI parameter expressions, connectivity and 12-rule ERC | `geom.rs`, `arena.rs`, `db.rs`, `tx.rs`, `param_expr.rs`, `connectivity.rs`, `erc.rs`, `limits.rs`, `error.rs` |
| `rustschem-symbols` | 78 built-in clean-room symbols and the `pack.toml` attribution-enforcing loader | `analog_basic.rs`, `rf_ems.rs`, `pdks.rs`, `loader.rs` |
| `rustschem-layout` | Analog-aware auto-placement, Manhattan A* routing, rubber-band moves, auto-splice, label placement, structural diff | `placer.rs`, `router.rs`, `interactive.rs`, `labeler.rs`, `diff.rs` |
| `rustschem-formats` | `.rschem`/`.rsym` codecs, 6 netlist dialects, 3-PDK contexts, xschem / Qucs-S / SPICE / CDL import | `netlist.rs`, `pdk.rs`, `xschem.rs`, `qucs.rs`, `spice_import.rs` |
| `rustschem-sim` | `SimulationBus`, native RustSpice and RustEMS adapters, sandboxed TOML simulator plugins, datasets, `rustschem-expr` | `bus.rs`, `rustspice.rs`, `rustems.rs`, `plugin.rs`, `registry.rs`, `dataset.rs`, `expr.rs` |
| `rustschem-render` | Paper & Ink display list and 4 backends (SVG, PDF, Rayon CPU raster, `wgpu` SDF), plus the 13-mode scientific plotter | `display_list.rs`, `svg.rs`, `pdf.rs`, `cpu_raster.rs`, `gpu.rs`, `plot.rs`, `math_text.rs`, `vector_font.rs` |
| `rustschem-app` | Desktop workbench (`winit 0.30` + `wgpu 30` + `egui 0.37` + `egui_dock 0.22`), undo/redo, Interactive Tuner, cross-probing | `runner.rs`, `panels.rs`, `state.rs`, `tuner.rs`, `cross_probe.rs`, `plot_panel.rs` |
| `rustschem-cli` | The agent-first `rustschem` binary, which emits `rusteda.v1` JSON envelopes. The `gui` feature (on by default) links `rustschem-app` | `main.rs` |

Build with `--no-default-features` for a headless CLI. That build has no `winit` or `egui`, and
`rustschem view` returns exit code 2 with a clear diagnostic. `rustschem-render` never depends on
`winit` or `egui`, so headless CI can run every rendering and plotting test.

## Integer geometry (`CoordMgu`)

- **Unit.** `CoordMgu(pub i64)` is a *milli-grid unit* (`geom.rs`).
  - One grid step is `GRID_STEP_MGU = 10,000` mgu, which equals 10 pt of logical paper.
  - The sub-grid is `SUBGRID_MGU = 1,000` mgu, so 1 pt equals 1,000 mgu.
  - `+x` points right and `+y` points up.
- **Placements.** Every placement is one of the eight `TransformD4` elements: `R0`, `R90`, `R180`,
  `R270`, `MX`, `MXR90`, `MY` and `MYR90`. They are exact integer 2×2 matrices with `compose` and
  `inverse`. Their determinant gives mirroring.
- **Snapping.** `snap` uses `i128` internally and rounds ties away from zero.
- **Coordinate bounds.** `ResourceLimits::max_coord_abs_mgu` defaults to 10¹². Anything outside
  is rejected with `RSCHEM_COORD_OVERFLOW` and never wraps around.

Because geometry is exact, mirror symmetry is exact too. A diff pair placed with `R0`/`MY` about
x = 0 is symmetric to the last bit. Connectivity never depends on floating-point tolerances.

## Generational arena and canonical revisions

- **`SchematicDb` arenas.** `SchematicDb` keeps one generational arena each for instances, wires,
  junctions, labels, ports, analyses and annotations, plus a `BTreeMap` of subsheets.
  - Each `SlotId<Tag>` holds a `u32` index and a `u32` generation.
  - Removing an element bumps the generation of its slot, so stale handles can never alias a new
    element.
  - A slot whose generation would overflow is retired permanently.
- **Canonical form.** `to_canonical_doc` writes the sheet in a fixed order:
  - instances sorted by `refdes`;
  - wires normalised to `p0 ≤ p1`, then sorted;
  - junctions sorted and de-duplicated;
  - labels, ports and annotations in derived `Ord` order;
  - analyses sorted by `id`;
  - parameter maps as `BTreeMap`s.
- **Bytes and revision.** The canonical bytes are `serde_json::to_string_pretty` plus a trailing
  newline. The revision is `rev = "sha256:" + hex(SHA-256(bytes))`.
- **Round-trip.** Load → save is byte-identical for every golden fixture. Two agents that make
  the same edits therefore produce the same `rev`.
- **Limits.** `ResourceLimits` bound every input before allocation. Examples:
  - 64 MiB per file;
  - 100,000 instances and 500,000 wires;
  - hierarchy depth 32;
  - 50,000 edit ops per batch;
  - 4,096 parameter-evaluation steps;
  - 50,000,000 simulation points.

  Exceeding one returns `RSCHEM_RESOURCE_LIMIT` (exit 2).

## Transactions (`rustschem.edit.v1`)

`apply_batch` in `tx.rs` gives agents and the GUI all-or-nothing edits guarded by optimistic
concurrency:

1. Validate the schema and the op count.
2. Compute `prev_rev`. If `base_rev` is given and does not match, fail with
   `RSCHEM_REVISION_CONFLICT`.
3. Apply every op to a clone of the database. If any op fails, the original stays untouched.
4. Re-check the resource limits, then swap the clone in.
5. Push the previous state onto the undo stack and clear redo.
6. Return a `CommitReceipt` holding `prev_rev`, `new_rev` and `ops_applied`.

There are 17 op kinds:

- **Instances:** `place`, `remove_instance`, `move_instance`
- **Parameters:** `set_param`, `remove_param`, `set_sheet_param`, `set_em_block`
- **Nets:** `connect`, `rename_net`
- **Geometry:** `add_wire`, `remove_wire`, `add_junction`, `add_label`, `add_port`
- **Analyses:** `upsert_analysis`, `remove_analysis`
- **Annotations:** `add_annotation`

The wire format is documented in [CLI & Agents](cli-and-agents.md#edit). The workbench keeps up to
512 undo snapshots (`HISTORY_DEPTH`).

## Connectivity and the 12-rule ERC

- **Connectivity (`connectivity.rs`).** Nets are a union-find with path halving and union by
  size.
  - **Labels and ports.** Same-named labels and ports join across the sheet.
  - **Taps.** Only pins, labels, ports and *explicit* junction dots tap the interior of a wire.
    A bare wire end touching the middle of another wire does **not** connect, which keeps
    T-junctions unambiguous.
  - **Net names.** Names follow a priority order: rail label, then port, then other label, then
    wire hint. Unnamed nets become `net_0001`, `net_0002` and so on.
  - **`pin_nets`.** A sheet's semantic `pin_nets` are deliberately not used for connectivity.
    ERC and the tests check that geometry reproduces them.
- **ERC (`erc.rs`).** There are 12 rules, all reported as errors:
  - `FLOATING_INPUT`
  - `UNCONNECTED_PIN`
  - `MISSING_BULK`
  - `SUPPLY_SHORT`
  - `CONFLICTING_NET_NAMES`
  - `BUS_WIDTH_MISMATCH`
  - `DANGLING_WIRE`
  - `UNRESOLVED_PARAM`
  - `DUPLICATE_REFDES`
  - `UNKNOWN_MODEL`
  - `EM_PORT_MISMATCH`
  - `CYCLIC_HIERARCHY`

  With `--strict`, warnings also fail the check. A full `rustschem erc` takes 0.29–0.38 ms in
  process on the five golden sheets (see [Benchmarks](benchmarks.md#7-agent-loop-erc-and-auto-layout-cpu-0-gpu)).

## Razavi auto-layout and A* routing

- **Recognised primitives.** `placer.rs` recognises seven analog primitives:
  - `DiffPair`: two same-type devices on a shared non-rail source, with different gates.
  - `CurrentMirror`: a shared gate with a diode-connected reference.
  - `CascodeStack`, `InverterPair`, `SourceFollower`, `RcBranch` and `LcTank`.
- **Placement rules.** The placer follows Razavi's textbook conventions:
  - PMOS sits above NMOS, and tail devices sit below.
  - Matched pairs are mirrored exactly about x = 0, with `R0` on the left and `MY` on the right.
  - Supplies sit at the sides, inputs on the left and outputs on the right.
  - The device pitch is at least 12 grid steps.
- **Routing.** `router.rs` is an integer Manhattan A* on the 1G grid.
  - Each step costs 10 and each bend adds 3. The heuristic is the Manhattan distance.
  - Device bodies, pins and already-routed trees are hard obstacles, not soft costs.
  - Supply and ground nets get rail labels instead of long wires.
  - If a connection cannot be routed, each island gets a net label, so the circuit stays
    connected.
  - Routing runs on a clone. It fails, and leaves the sheet untouched, if any wire would cross a
    device body.
- **Interactive edits.** `interactive.rs` provides:
  - `rubber_band_move`, which reroutes only the nets attached to a moved instance;
  - `auto_splice_instance`, which drops a 2-pin part onto a wire and splits the wire.
- **Labels.** `labeler.rs` places labels in 8 directions around obstacles.

The test suite auto-lays out 12 analog and RF topologies and verifies that the netlist after
layout is topologically equivalent to the input (`phase2_cli.rs`). Sheet-level timings are in
[Benchmarks](benchmarks.md#7-agent-loop-erc-and-auto-layout-cpu-0-gpu).

## Paper & Ink renderer (4 backends)

- **Display list.** `build_display_list` lowers a sheet into a backend-neutral display list with
  four primitive kinds:
  - capsules, which cover strokes;
  - circles, which cover junctions and pin dots;
  - triangles, which cover arrows and fills;
  - text runs.

  The list is split into 6 layer groups, and overlay channels carry OP voltages, device OP data,
  ERC markers, adjoint badges and EM-cache hits.
- **Backends.**

  | Backend | Entry point | Notes |
  | --- | --- | --- |
  | Vector SVG | `render_svg_string`, `write_svg_file` | Deterministic, layered `<g>` groups |
  | Vector PDF | `render_pdf_bytes`, `write_pdf_file` | Pure Rust (`pdf-writer`); text is drawn as vector strokes, so no font files are embedded |
  | CPU raster | `render_cpu_rgba` | Rayon anti-aliased SDF coverage, `clamp(0.5 − d, 0, 1)`, the same formula as the GPU shaders |
  | GPU | `GpuRenderer` (`wgpu 30`) | Instanced SDF capsules, circles and triangles. Runs headless (`GpuContext::new_headless`) or in the workbench |

- **Parity.** CPU and GPU agree on foreground IoU **≥ 0.990**, an assertion in
  `phase1_render.rs`.
- **Level of detail.** In the GPU backend, a text batch whose largest cap height falls below
  `TEXT_LOD_MIN_PX = 4.5` px is culled. The dot grid fades out below the theme's `fade_below_px`,
  which is 6 px in all three themes. This keeps 25k-device sheets readable when zoomed out.
- **Text.** Typography uses a clean-room geometric vector stroke font (`vector_font.rs`), so no
  font files are shipped. `math_text.rs` renders `V_DD` → V<sub>DD</sub> and `M1` →
  *M*<sub>1</sub>, and turns a trailing `+`/`−` into a superscript.
- **Themes.** `paper-light` is the default; `publication-bw` and `signal-forge-dark` are also
  available. The full visual specification is in [Visual Style](visual-style.md).

## SimulationBus and the chained EM + SPICE adjoint

- **Bus.** `SimulationBus` (`bus.rs`) is a stateless dispatcher with three methods: `run_sim`,
  `extract_em` and `run_adjoint`.
  - If the backend name is `rustspice`, it runs natively through `RustSpiceAdapter`.
  - Any other name is looked up among the simulator manifests (built-in, then user, then
    project) and run through the sandboxed plugin runner.
  - EM-kind manifests cannot be used as circuit backends, and the CDL and Verilog dialects are
    refused.
- **EM blocks.** EM-backed instances are collected recursively, de-duplicated by cache key and
  solved in parallel. Any cache miss runs `rustems solve`.
  - The `.sp` analysis uses the Touchstone `.sNp`.
  - `.tran`, or `--fit-passive-em`, uses a passive Vector-Fit `.subckt` (`solve --out-spice`).
  - A sheet that has both `.tran` and other analyses is split into two decks.
- **Chained adjoint.** `rustschem adjoint --with-em` (`bus.rs`) differentiates an RF figure of
  merit with respect to EM geometry and material parameters:
  1. For each EM block, `rustems adjoint` returns `S(p)` and `dS/dp` on a uniform frequency grid.
     RustSchem converts them to admittance form, `Y = (1/z₀)(I − S)(I + S)⁻¹`, and
     `dY_EM/dp = −Y · (dZ/dp) · Y`.
  2. RustSpice runs the circuit `.sp` analysis on the same uniform grid with `sp_adjoint = true`
     and returns, per frequency, the exact circuit sensitivity `∂S_circ/∂Y_EM` of each EM block.
  3. The chain rule contracts the two:
     `dS_circ[k]/dp = Σ_j ∂S_circ[k]/∂Y_EM[j] · dY_EM[j]/dp`, summed over the n×n entries of
     the block admittance.
  4. For dB targets, `d|S|_dB/dp = (20/ln 10) · Re(dS/dp / S)`.

  `phase4_sim_cosim.rs` asserts that this chained gradient agrees with a central finite
  difference to a relative error of **≤ 1 × 10⁻⁵**, for both the dB gradient and the complex
  `dS21`. The DC node-voltage adjoint (`rustspice adjoint`) is checked against closed-form
  divider sensitivities to 1 × 10⁻⁹.

Details are in [Simulators](simulators.md).

## Scientific plotter and the 10M-point mipmap

- **Modes.** `plot.rs` renders 13 modes, each to SVG, PDF or PNG: waveform, Bode, Smith, FFT, eye,
  sweep, histogram, mixed-signal, plus RF polar, load-pull, stability, noise figure, and Monte Carlo views.
- **Bode.** Annotates DC gain, the −3 dB point (exactly −10·log₁₀2 dB), UGBW, phase margin and
  gain margin.
- **Smith.** Draws Z and Y grids at 0.2, 0.5, 1, 2 and 5, VSWR circles at 1.5, 2 and 3, and Q
  circles at 1, 2 and 5. Z₀ is 50 Ω by default.
- **FFT.** Uses a periodic Hann window and reports SNR, SFDR, THD and ENOB.
- **Eye.** Reports eye height and width in UI.
- **Histogram.** Reports yield and Cpk.
- **Mipmap (`PlotMipMap`).** Long waveforms are drawn from a min/max mipmap.
  - **Structure.** Leaves are sample pairs, and each level up has a fan-out of 8.
  - **Bin contents.** Every bin stores `x_min`, `x_max`, `y_min`, `y_max`, `y_first` and `y_last`,
    so a spike can never disappear between pixels.
  - **Query cost.** A viewport query is two binary searches plus a walk that is linear in the
    output, **O(log N + max_bins)**. It returns at most `max_bins` bins, one per pixel column.
    The work per frame and the vertex count are therefore bounded by the viewport width, not by
    N.
  - **Raw traces.** A trace with more than twice the plot-area width in samples is binned per
    pixel column, with at most 4 vertices per column.
  - **Measured.** A 10,000,000-point trace builds in 18.87 ms. Its first frame takes 19.09 ms,
    and a zoom/pan frame takes 0.173 ms
    ([Benchmarks](benchmarks.md#52-10000000-point-minmax-mipmap)).

## Determinism and safety

- `#![deny(unsafe_code)]` applies to the whole workspace.
- **Byte-identical outputs.** Netlists, renders and canonical sheets stay byte-identical across
  repeated runs, and across 1, 4 and 12 threads (Phase 3 determinism tests).
- **`wall_ms`.** It is `null` unless `--timing` is given, so JSON output can be compared byte for
  byte.
- **No shell.** External tools run from an argv array, never through a shell.
- **Process groups.** Every child gets its own process group with a hard timeout and an output
  cap. On timeout, overflow or cancellation the whole group gets `SIGKILL` (see
  [Simulators](simulators.md#security-sandbox)).
- **No absolute paths.** Binaries and PDKs are found through environment variables, then the
  relative `.work/target/<Module>/release`, then `$PATH`. No absolute local path is ever compiled
  in.
