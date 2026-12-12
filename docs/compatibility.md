# Compatibility & interoperability

RustSchem reads and writes the formats analog designers already have. All of it is a
**clean-room implementation built from public format descriptions** and synthetic test files.
No xschem, Qucs-S or KiCad source code was read, translated or copied, and those tools only ever
run as black-box binaries (see the Acknowledgments in [Overview](index.md#acknowledgments-clean-room-statement)).

The one rule behind every importer is **no silent loss**. Anything that cannot be represented
exactly comes back as a coded diagnostic in the `rusteda.v1` envelope:

| Severity | Meaning | Exit code |
| --- | --- | --- |
| `info` | Dropped content with no electrical meaning: view settings, graphics, already-known embedded symbols | 0 |
| `warning` | Something electrically relevant was approximated or skipped | 0 |
| `error` | Input that cannot be translated safely, such as embedded TCL | 2 (no file written) |

## Interoperability matrix

| Format / tool | Import | Export | Scope | Verified by |
| --- | :---: | :---: | --- | --- |
| RustSchem `.rschem` (`rustschem.sheet.v1`) / `.rsym` (`rustschem.symbol.v1`) | ✅ | ✅ | Canonical, byte-identical round-trip | `phase0_formats.rs` |
| xschem `.sch` (file_version 1.0–1.3) | ✅ | ✅ (single sheet) | Wires, components, labels, text, properties; writes `v {xschem version=3.4.5 file_version=1.3}` | `phase3_cli_interop.rs` |
| Qucs-S `.sch` | ✅ | — | Components, wires, equations, analyses (`.DC/.AC/.SP/.TR/.SW`) | `phase3_cli_interop.rs`, same-host `qucs-s` cross-check in [Benchmarks](benchmarks.md#82-vs-qucs-s-s2611-cpu-0-gpu) |
| SPICE / CDL netlists | ✅ (`--auto-layout` for coordinate-free netlists) | ✅ | `.subckt` hierarchy, `X M Q D R C L V I E G F H`, `dc/ac/SIN/PULSE/PWL` sources, `.param`, analysis cards | `phase3_netlist_lvs.rs` |
| Netlist dialects | — | ✅ | `rustspice`, `ngspice`, `xyce`, `spectre`, `cdl` (LVS), `verilog` | Byte-identical across 1, 4 and 12 threads (`phase3_netlist_lvs.rs`) |
| RustLVS | — | ✅ CDL | `rustschem lvs` runs `rustlvs compare` and back-annotates mismatches | `phase3_netlist_lvs.rs`, `phase6_plot_crossprobe.rs` |
| RustRCX / IEEE 1481 SPEF | ✅ | ✅ RC snippet | Per-net C/R badges and a post-layout `C_par_<net>` include | `phase6_plot_crossprobe.rs` |
| RustLayout `--watch-focus` | ✅ | ✅ | Two-way cross-probe through `focus.json` | `phase6_plot_crossprobe.rs`, `phase5_state_tuner.rs` |
| Touchstone `.sNp` (v1.0, 1.1, 2.0) | ✅ (`measure` / `plot`) | via RustEMS | Hz/kHz/MHz/GHz units; S/Y/Z; RI/MA/DB; up to 32 ports | `phase4_dataset_expr.rs` |
| SPICE `.raw` (ASCII + binary) / CSV | ✅ (`measure` / `plot`) | — | Multiple plots per file, real and complex; `fastaccess` is rejected | `phase4_dataset_expr.rs` |

## xschem (clean-room, file_version 1.3)

- **Units.** 20 xschem units equal 1 RustSchem grid step (1G), and the y axis is flipped, since
  RustSchem's `+y` points up.
- **Records parsed.**
  - `v` (version), `G` and `S` (global properties), `N` (wires), `C` (components) and `T` (text).
  - `L`, `B`, `A` and `P` (graphics) are counted, then skipped with an info diagnostic.
  - `K`, `V`, `E` and `F` are ignored with an info diagnostic.
  - Embedded `[...]` symbol bodies are skipped.
- **Embedded TCL policy.** Any case-insensitive occurrence of `tcleval(` anywhere in the file is
  a hard error, **`RSCHEM_UNSUPPORTED_XSCHEM_TCL`** (exit 2). Nothing is written.
  - RustSchem never evaluates TCL, and it never guesses what a TCL-generated value would have
    been.
  - To migrate such a schematic, replace the `tcleval(...)` property with its literal value, or
    move the computation into a RustSchem sheet parameter (`set_sheet_param`). Then import again.
  - `fixtures/xschem_compat/hostile_tcleval.sch` is the negative control.
- **Other diagnostics**, which never block an import:
  - *Warnings:* `RSCHEM_XSCHEM_UNKNOWN_RECORD`, `…_VERSION`, `…_DUPLICATE_NAME`,
    `…_EMPTY_LABEL`, `…_UNKNOWN_SYMBOL`, `…_PROPERTY_APPROXIMATED`, `…_SOURCE_SPEC` and
    `…_UNSUPPORTED_DIRECTIVE`.
  - *Info:* `…_SECTION_IGNORED`, `…_GRAPHICS_SKIPPED`, `…_EMBEDDED_SYMBOL`, `…_PIN_STUB` and
    `…_DIRECTIVE_IGNORED`.
  - `…_PROPERTY_IGNORED` and `…_SIDECAR_STALE` are info or warning depending on what was lost.
  - When the diagnostic list itself is truncated, `RSCHEM_DIAGNOSTICS_TRUNCATED` says so.
- **SPICE directives** in code blocks: `.param`, `.op`, `.ac`, `.sp`, `.noise`, `.tran` and `.dc`
  are imported as analyses. `.control` blocks and simulator-only cards produce info
  diagnostics.
- **Round-trip guarantee.** The four single-sheet golden fixtures (`bandgap`, `diff_amp`,
  `folded_cascode_ota` and `lna_28ghz_em`) survive `export --to xschem` → `import --from xschem`
  **revision-exactly**: the same SHA-256 `rev`, and `diff` reports `identical: true`.
  Hierarchical sheets such as `ring_osc` are refused by the single-sheet exporter with
  `RSCHEM_INVALID_OP` (exit 2), not flattened silently.

## Qucs-S

- **Header.** The header must be `<Qucs Schematic VERSION>`. Any version is accepted; an empty
  one raises a `RSCHEM_QUCS_VERSION` warning. Fixtures use 26.1.1.
- **Units.** 10 Qucs units equal 1G. Qucs's ±30-unit two-terminal pin pitch is bridged with
  collinear stubs, reported as `RSCHEM_QUCS_PIN_ADAPTED` (info).
- **Component mapping.**

  | Qucs-S | RustSchem |
  | --- | --- |
  | `R` / `C` / `L` | `analog_basic:res` / `cap` / `ind` |
  | `Vdc` / `Idc` / `Vac` / `Vpulse` | `vdc` / `idc` / `vac` / `vpulse` |
  | `Pac` | `rf_ems:rf_port` |
  | `Diode`, `BJT`/`_BJT` | `diode`, `npn` / `pnp` |
  | `MOSFET`, `_MOSFET`, `MOSFET_sub` | `{n,p}mos_{3t,4t}` |
  | `OpAmp` | `opamp` |
  | `GND` | ground label |
  | `Port` | `port_inout` |
  | `Eqn` | sheet parameters |
  | `.DC` / `.AC` / `.SP` / `.TR` / `.SW` | `op` / `ac` / `sp` / `tran` / `dc` |

- **Diagnostics.**
  - *Warnings:* `RSCHEM_QUCS_DUPLICATE_NAME` (renamed), `…_PROPERTY_APPROXIMATED`,
    `…_MODEL_PARAMS_IGNORED` (inline models dropped), `…_UNKNOWN_COMPONENT` (skipped),
    `…_EQUATION_IGNORED`, `…_UNSUPPORTED_ANALYSIS`, `…_VERSION`, `…_UNKNOWN_SECTION` and
    `…_UNKNOWN_RECORD`.
  - *Info:* `…_PULSE_MAPPED` (a single pulse becomes a periodic source with period 1000× its end
    time), `…_INACTIVE_COMPONENT` (imported with `spice_ignore`), `…_SWEEP_ROUNDED`,
    `…_PIN_ADAPTED`, `…_PROPERTY_IGNORED`, `…_PIN_STUB` and `…_SECTION_SKIPPED`.
- **Known gap, measured.** Importing `fixtures/qucs_compat/rc_lowpass.sch` does **not** carry
  over the large-signal frequency of a Qucs `Vac` source.
  - qucs-s's own netlist writes `SIN(0 1 1K 0 0 0)`.
  - RustSchem writes a DC + AC source, and reports
    `RSCHEM_QUCS_PROPERTY_IGNORED: … V2.f (large-signal frequency)`.
  - `.op` and `.ac` are unaffected, but `.tran` is not. The receipt records both cards
    ([Benchmarks §8.2](benchmarks.md#82-vs-qucs-s-s2611-cpu-0-gpu)).

## SPICE and CDL netlists

- **Parsing.** `import --from spice|cdl` resolves netlists in two passes, so `X` calls can
  reference `.subckt` definitions that appear later.
  - Comment styles: `*`, `;` and `$`. A line starting with `+` continues the previous one.
  - CDL syntax: the `params:` keyword and the `/` separator are handled.
- **PDK inference.** 17 PDK model names map onto the PDK symbol presets (`ihp:*`, `sky130:*`,
  `gf180:*`), and the sheet's PDK is inferred from them.
- **Unsupported cards** raise `RSCHEM_SPICE_UNSUPPORTED_CARD` (warning).
- **Coordinates.** Netlists have none, so `--auto-layout` runs the Razavi placer and A* router
  straight after import.
- **Verified round trip.** SPICE import → auto-layout → CDL export → `rustlvs compare` gives zero
  mismatches on the Phase 3 suite, across the IHP SG13G2, SKY130A and GF180MCU D circuits.

## RustLVS back-annotation

`rustschem lvs sheet.rschem --layout extracted.spice --pdk ihp-sg13g2` works in three steps:

1. Netlists the sheet to CDL.
2. Runs `rustlvs compare --layout … --schematic <top>.cdl --pdk … --top … --format json`.
3. Maps every mismatch to an `LVS_<kind>` marker in crimson (`#C62828`) at the instance's integer
   location.

The result is `matched` only when all three hold: `rustlvs` exits 0, the verdict is `pass`, and
the mismatch list is empty. A mismatch exits with code 1. Phase 6 tests apply two mutations to
the extracted layout of a 5-transistor IHP OTA, and each must exit with code 1:

- `M1` drawn 22 µm wide must produce an `LVS_PropertyMismatch` marker at `M1`'s origin.
- `M2`'s gate rewired must produce `LVS_Net…` markers at `M2`'s origin on pin `G`.

`--out-overlay` and `--out-svg` export the markers.

## SPEF (IEEE 1481) and RustRCX

`spef-annotate` reads these SPEF sections and keywords:

- `*SPEF`, `*DESIGN`, `*C_UNIT` and `*R_UNIT`;
- `*NAME_MAP`, `*D_NET` and `*R_NET`;
- `*CONN`, `*CAP`, `*RES` and `*END`.

It also handles `min:typ:max` triplets (using the typical value), escaped names and `//`
comments. Capacitance units run from F to FF; resistance units are OHM, KOHM and MOHM.

The command draws per-net C and R badges and can write a post-layout include of lumped
`C_par_<net>` capacitors. A Phase 6 test re-simulates an RC low-pass with that include and
checks the predicted bandwidth drop against the analytic value.

## RustLayout cross-probing (`--watch-focus`)

The workbench and RustLayout exchange a small, RustLayout-compatible focus file. It works in
both directions:

- **Schematic → layout.** *Focus Layout* on a selected device or net atomically writes a focus
  payload. By default it goes to `.work/rustschem/cross_probe/layout_focus.json` next to the sheet;
  set `$RUSTSCHEM_LAYOUT_FOCUS` to choose another path. Point `rustlayout --watch-focus` at that file.
- **Layout → schematic.** `rustschem view --watch-focus focus.json` polls the file every 150 ms,
  keyed on modification time and size. On a change it zooms to the bounding box and draws the
  highlights.

An example payload (the values are illustrative):

```json
{
  "bbox_dbu": [-60000, -20000, 60000, 20000],
  "layers": ["Metal1", "Metal2"],
  "highlights": [{ "bbox_dbu": [-62000, -2000, -58000, 2000], "label": "M1", "color": "#C62828" }],
  "message": "LVS_PropertyMismatch at M1"
}
```

`bbox_dbu` and `message` are optional at the top level, and `color` is optional per highlight.
If `bbox_dbu` is absent, the view zooms to the union of the highlight boxes. Phase 6 tests check
that the schema matches RustLayout's `--watch-focus` format one to one.
