# CLI & Agents

`rustschem` is the single binary for both people and AI agents. Every subcommand can print one
`rusteda.v1` JSON envelope on stdout (`--format json`). Every failure maps to a stable
`RSCHEM_*` code and a fixed exit code. An agent can therefore drive the whole capture → layout →
ERC → simulate → measure → plot → LVS loop without a window or a shell.

```sh
# From modules/RustSchem inside the RustEDA superproject
CARGO_TARGET_DIR="$PWD/../../.work/target/RustSchem" cargo build --release --bin rustschem
RUSTSCHEM="$PWD/../../.work/target/RustSchem/release/rustschem"
# Headless build (no winit/egui; `view` is disabled):
cargo build --release --no-default-features --bin rustschem
```

## Global flags

Every subcommand accepts these flags:

| Flag | Meaning |
| --- | --- |
| `--format <text\|json>` | Human-readable text (default), or one `rusteda.v1` JSON envelope on stdout |
| `--device <auto\|cpu\|gpu\|metal\|cuda>` | Compute selector. Defaults to `$RUSTEDA_DEVICE` when it is set, else `auto`. The envelope's `device` block reports what was actually used |
| `--threads <N>` | Rayon worker threads; `0` (the default) means all logical cores |
| `--timing` | Fill `wall_ms`. Without it, `wall_ms` is `null`, so repeated runs give byte-identical JSON |
| `-q`, `--quiet` / `-v`, `--verbose` | Less human output on stdout, or more diagnostics on stderr |
| `-V`, `--version` | Print `rustschem 0.1.0` |

How the device is resolved:

- `bench` and `view` always use the GPU, through `wgpu`.
- A PNG output from `render`, `diff --out`, `export --to png` and the `--out-svg` of `lvs` and
  `spef-annotate` uses the GPU only when you ask for it with `--device gpu` or `--device metal`.
  With `auto`, these use the Rayon CPU rasteriser.
- `sim`, `adjoint` and `em-extract` pass the requested device through to RustSpice and RustEMS.
- Every other command is CPU-only. When you request a device that is not available, the envelope
  includes a `fallback_reason`.

## The `rusteda.v1` envelope

```json
{
  "schema": "rusteda.v1",
  "ok": true,
  "status": "ok",
  "command": "inspect",
  "device": { "requested": "auto", "selected": "cpu", "gpu_used": false },
  "wall_ms": null,
  "payload": { "name": "diff_amp", "pdk": "ihp-sg13g2", "rev": "sha256:f5033ea2…1b91", "instance_count": 11, "…": "…" },
  "diagnostic": null
}
```

When a command fails:

- `ok` is `false`, `payload` is `null`, and `diagnostic` holds the error, shaped as
  `{code, severity, message, sheet?, refdes?, pin?, net?, location?}`.
- In text mode, the error goes to stderr as `error [CODE]: message`.
- Domain failures set a more specific `status`: `erc_failed`, `diff_found` or `lvs_mismatch`.

## Exit codes

| Code | Meaning | Typical diagnostics |
| --- | --- | --- |
| `0` | Success | — |
| `1` | The input was valid, but an electrical or simulation verdict failed | ERC errors (`erc`, or warnings under `erc --strict`), `RSCHEM_SIM_FAILED`, `RSCHEM_UNRESOLVED_PARAM`, `diff` found differences, `lvs` mismatch |
| `2` | Invalid input or an unavailable resource, which the agent must fix before retrying | `RSCHEM_INVALID_JSON`, `RSCHEM_UNSUPPORTED_SCHEMA`, `RSCHEM_REVISION_CONFLICT`, `RSCHEM_RESOURCE_LIMIT`, `RSCHEM_COORD_OVERFLOW`, `RSCHEM_PARAM_CYCLE`, `RSCHEM_CYCLIC_HIERARCHY`, `RSCHEM_MISSING_ATTRIBUTION`, `RSCHEM_UNSUPPORTED_XSCHEM_TCL`, `RSCHEM_SIM_UNAVAILABLE`, `RSCHEM_INVALID_OP`, `RSCHEM_NOT_FOUND`, `RSCHEM_IO` |

A `measure` or `plot` expression that cannot be evaluated is reported as `RSCHEM_INVALID_OP` and
exits with code `2`. For example, `pm(v(out))` on a response that never crosses 0 dB fails with
the message `requested crossing not found`. Plugin sandbox rejections and timeouts also exit
with code `2`; their message begins with `RSCHEM_PLUGIN_REJECTED` or `RSCHEM_PLUGIN_TIMEOUT`.

Hostile inputs never panic. For example, `fixtures/hostile/cyclic_params.rschem` produces this
envelope (captured from a real run):

```json
{"schema":"rusteda.v1","ok":false,"status":"error","command":"inspect",
 "device":{"requested":"auto","selected":"cpu","gpu_used":false},"wall_ms":null,"payload":null,
 "diagnostic":{"code":"RSCHEM_PARAM_CYCLE","severity":"error","message":"cyclic parameter dependency involving `A`"}}
```

It exits with code `2`.

## Optimistic concurrency (`--base-rev`)

Every sheet has a content address, `rev = sha256:<hex>`, computed over its canonical bytes.
`new`, `inspect`, `edit`, `auto-layout` and `import` all report it. An agent uses it as a
compare-and-swap token:

1. Read `payload.rev` from `inspect`, or keep `new_rev` from the last `edit`.
2. Send `edit --ops batch.json --base-rev <rev>`.
3. The outcome is one of three:
   - **The sheet has not changed.** The whole batch applies atomically, and the envelope returns
     `prev_rev`, `new_rev` and `ops_applied`.
   - **Someone else changed the sheet.** The edit fails with `RSCHEM_REVISION_CONFLICT` (exit 2)
     and **the file is left byte-for-byte untouched**. Re-read the sheet, rebase, retry.
   - **An op fails mid-batch.** Nothing is written, because the batch is all-or-nothing.

`--base-rev` overrides the batch's own `base_rev`. If both are present and they differ, the
command is rejected with `RSCHEM_INVALID_OP`.

## Command reference

### `new`

Create an empty canonical sheet.

```sh
rustschem new amp.rschem --pdk ihp-sg13g2 --format json   # refuses to overwrite without --force
```

Flags: `--name`, `--pdk <ihp-sg13g2|sky130A|gf180mcuD>`, `--force`.
Payload: `path`, `name`, `pdk`, `rev`.

### `inspect`

Return deterministic metadata: `rev`, `grid_mgu` and the `*_count` fields, plus
`evaluated_params`. Add `--hierarchy` for the subsheet summary and `--em` for EM-backed blocks.

```sh
rustschem inspect fixtures/canonical/lna_28ghz_em.rschem --em --hierarchy --format json
```

### `edit`

Apply an atomic `rustschem.edit.v1` batch to the sheet in place.

```sh
rustschem edit amp.rschem --ops ops.json --base-rev sha256:… [--auto-route] [--dry-run] --format json
```

Here is an example batch, `ops.json`. The JSON responses below are from real runs.

```json
{"schema": "rustschem.edit.v1",
 "ops": [
  {"op": "place", "refdes": "M1", "symbol": "ihp:sg13_lv_nmos", "params": {"w": "10u", "l": "0.5u"}},
  {"op": "place", "refdes": "R1", "symbol": "analog_basic:res", "params": {"r": "10k"}},
  {"op": "connect", "net": "out", "pins": ["M1.D", "R1.N"]},
  {"op": "connect", "net": "vdd", "pins": ["R1.P"]}
 ]}
```

The first run succeeds:

```json
{"schema":"rusteda.v1","ok":true,"status":"ok","command":"edit",
 "device":{"requested":"auto","selected":"cpu","gpu_used":false},"wall_ms":null,
 "payload":{"sheet":"amp.rschem","dry_run":false,"written":true,
            "prev_rev":"sha256:1c4ea7aa…5022f","new_rev":"sha256:08802b3c…5e1b9","ops_applied":4},
 "diagnostic":null}
```

Replaying the same `--base-rev` fails with exit 2, and the file is untouched:

```json
{"schema":"rusteda.v1","ok":false,"status":"error","command":"edit",
 "device":{"requested":"auto","selected":"cpu","gpu_used":false},"wall_ms":null,"payload":null,
 "diagnostic":{"code":"RSCHEM_REVISION_CONFLICT","severity":"error",
   "message":"expected base_rev `sha256:1c4ea7aa…`, current rev is `sha256:08802b3c…`"}}
```

The 17 op kinds:

- **Instances**
  - `place {refdes, symbol, variant?, origin?, transform?, params?, em_block?}`
  - `remove_instance {refdes}`
  - `move_instance {refdes, origin, transform?}`
- **Parameters**
  - `set_param {refdes, key, value}`
  - `remove_param {refdes, key}`
  - `set_sheet_param {key, value}`
  - `set_em_block {refdes, em_block}`
- **Nets**
  - `connect {net, pins: ["REFDES.PIN", …]}`
  - `rename_net {old_name, new_name}`
- **Geometry**
  - `add_wire {p0, p1, net_hint?, bus_width?}`
  - `remove_wire {p0, p1}`
  - `add_junction {pos}`
  - `add_label {name, pos, kind?: local|global|supply|ground|bus, bus_width?}`
  - `add_port {name, direction?: input|output|in_out|power|passive, pos, bus_width?}`
- **Analyses**
  - `upsert_analysis {id, kind: op|dc|ac|tran|noise|sp|hb|pss|sweep|monte_carlo, enabled?, config?}`
  - `remove_analysis {id}`
- **Annotations**
  - `add_annotation {id, pos, text, style?}`

`connect` records *semantic* connectivity: the netlist `pin_nets` mapping. `--auto-route` (or
`"auto_layout"` in the batch) then runs Razavi placement and A* routing after the commit, which
turns semantic connections into drawn wires. Geometric connectivity is what ERC checks, so a
sheet edited only with `connect` reports unconnected pins until it is routed.

### `auto-layout`

Run analog-aware placement and Manhattan routing.

```sh
rustschem auto-layout amp.rschem --style razavi --symmetry auto --route astar --out amp_placed.rschem
```

Flags:

- `--style razavi` is the default. `--style textbook` selects the same placement rules and preserves the canonical style and revision.
- `--symmetry <auto|off>`: exact mirror placement of detected diff pairs and current mirrors.
- `--route <astar|none>`
- `--out`: may equal the input; the file is written atomically.

Payload: `prev_rev`, `new_rev`, and a placement and routing `report`.

### `erc`

Run the 12-rule electrical rule check.

```sh
rustschem erc amp_placed.rschem --strict --format json
```

Exits with code `1` on any error, or on any warning when `--strict` is set. The payload holds
`ok`, `error_count`, `warning_count`, `truncated`, and `diagnostics[]`. Each diagnostic carries a
code such as `ERC_UNCONNECTED_PIN` or `ERC_FLOATING_INPUT`, plus `refdes`, `pin`, `net` and an
integer `location`, so an agent can place a fix.

### `diff`

Compare two sheets structurally and electrically. Geometry is ignored, and SI-equivalent values
compare equal (`10u` equals `10e-6`).

```sh
rustschem diff amp.rschem amp_v2.rschem --out amp_diff.svg --format json
```

Exits with code `1` when differences are found. The payload holds `identical`, `added_instances`,
`removed_instances`, `modified_instances` (parameter and pin-net changes), `added_nets`,
`removed_nets` and `sheet_param_changes`. `--out` writes a visual diff overlay as `.svg`, `.pdf`
or `.png`. `--theme`, `--width` and `--height` style that overlay.

### `render`

Produce headless publication output. The file extension selects the backend.

```sh
rustschem render fixtures/canonical/diff_amp.rschem --out diff_amp.pdf --theme paper-light
rustschem render fixtures/canonical/diff_amp.rschem --out diff_amp_4k.png --width 3840 --height 2160
```

Flags:

- `--theme <paper-light|publication-bw|signal-forge-dark>`
- `--width` / `--height`: pixels for PNG, or the logical viewport for SVG and PDF; default 2400×1600.
- `--no-grid`, `--white-bg`, `--bridge-hops`
- `--strict-symbols`: exit 2 on an unknown symbol.
- `--annotate <op|erc|adjoint|all>` with `--results overlay.json`: draw OP, ERC or adjoint
  overlays.

Payload: `format`, `width`, `height`, the primitive counts (`capsules`, `circles`, `triangles`,
`texts`) and `unknown_symbols`.

### `symbols list`

List the 78 built-in symbols: `analog_basic` (38), `rf_ems` (19), `ihp-sg13g2` (15), `sky130A`
(4) and `gf180mcuD` (2). Each entry has `id`, `category`, `display_name`, `refdes_prefix`, `pdk`,
`variants` and `pins`.

### `symbols show <id>`

Show one symbol: its pins (name, MGU offset from the origin in `R0`, direction, `optional_bulk`),
parameter defaults with units, variants, and the netlist template of every dialect. IDs match
case-insensitively; an unknown ID exits 2 with `RSCHEM_NOT_FOUND`.

```sh
rustschem symbols show ihp:npn13G2 --format json
```

### `simulators list` / `simulators probe`

- `list` prints the built-in manifests and any TOML plugins without running anything:
  `name`, `kind`, `role` (`analog-sim`, `em-only`, `digital-verilog`, `mixed-signal`),
  `sim_backend` (whether `rustschem sim --backend` accepts it), `netlist_dialect`,
  `capabilities`, `source` and `sandbox_ok`.
- `probe` resolves each executable through its environment variable, then `.work/target` above
  the working directory, then `.work/target` above the `rustschem` executable, then `$PATH`. It
  reports `available`, `resolved_via` (`workspace:…`, `exe:…`, `PATH`, …), `role` and `version`
  (3 s timeout per probe).

### `netlist`

Write a deterministic netlist.

```sh
rustschem netlist amp.rschem --dialect ngspice --out amp.cir --format json
```

Flags:

- `--dialect <rustspice|ngspice|xyce|spectre|cdl|verilog>`
- `--corner <tt|ss|ff|sf|fs>`, `--pdk`, `--include-pdk-libs`
- `--no-analyses`
- `--out`: without it, the netlist is inlined in the envelope.

Payload: `sha256`, `device_count`, `subcircuit_count` and `diagnostics`. For example,
`RSCHEM_EM_NOMINAL` reports an EM block netlisted without `--with-em`.

### `import`

Bring an existing design in.

```sh
rustschem import --from xschem amp.sch --out amp.rschem --format json
rustschem import --from spice amp.cir --out amp.rschem --auto-layout --format json
```

Flags:

- `--from <xschem|qucs|spice|cdl>`
- `--name`, `--force`
- `--auto-layout`: for coordinate-free netlists.

`import` never overwrites a file without `--force`, and refuses embedded xschem TCL
(`RSCHEM_UNSUPPORTED_XSCHEM_TCL`, exit 2). Everything else that is approximated or skipped comes
back as an `info` or `warning` diagnostic. See [Compatibility](compatibility.md).

### `export`

```sh
rustschem export amp.rschem --to xschem --out amp.sch --format json
```

Flags:

- `--to <xschem|spice|rustspice|ngspice|xyce|cdl|spectre|verilog|svg|pdf|png>`
- `--corner`
- `--theme`: for figures.

Payload: `bytes`, `sha256`, `device_count`, `diagnostics`.

### `sim`

Netlist a sheet and simulate it on native RustSpice (the default) or on any TOML simulator
plugin. RustEMS co-simulation is optional and cached.

```sh
rustschem sim rc.rschem --format json                                   # RustSpice
rustschem sim rc.rschem --backend ngspice --format json                 # black-box ngspice-47
rustschem sim fixtures/canonical/lna_28ghz_em.rschem --with-em --fit-passive-em --format json
rustschem sim divider.rschem --param R2.r=1.5k --analysis op --format json
```

Flags:

- **Backend and models:** `--backend`, `--corner`, `--pdk`, `--no-pdk-libs` (PDK model cards
  are emitted by default when the sheet names a PDK; `--include-pdk-libs` is still accepted),
  `--osdi <file>` (repeatable), `--include <file>` (repeatable)
- **What to run:** `--analysis op,dc,ac,tran,noise,sp` (or analysis ids),
  `--param KEY=VALUE` (repeatable)
- **EM co-simulation:** `--with-em`, `--fit-passive-em`, `--sp-adjoint`
- **Directories:**
  - `--out-dir`: default `.work/rustschem/sim/<sheet>`
  - `--cache-dir`: default `.work/rustschem-cache/em`
  - `--project-dir`: searched for `.rustschem/simulators/*.toml`
- **Output and limits:** `--out`, `--timeout-secs` (default 300)

Payload:

- **Deck:** `backend`, `netlist_path(s)`, `netlist_sha256`
- **Results:** `raw_path(s)`, `plots[]` (name, points, variables), `op_nodes`, `op_devices`
- **EM (with `--with-em`):** `em{blocks, cache_hits, cache_misses, cache_hit_rate, artifacts}`
- **S-parameters (for `.sp`):** `sp{num_ports, f_start_hz, f_stop_hz, max_abs_s, s21_db_max, …}`
- **Other:** `elapsed_ms`, `diagnostics`

### `em-extract`

Extract RustEMS models for the EM-backed instances, or fetch them from the SHA-256 cache.

```sh
rustschem em-extract fixtures/canonical/lna_28ghz_em.rschem --refdes L_g --fit-spice --overlay --format json
```

Flags: `--refdes`, `--fit-spice` (passive Vector-Fit `.subckt`), `--overlay` (current-density
JSON), `--cache-dir`, `--timeout-secs` (default 900), `--out`.

### `adjoint`

Compute sensitivities. There are two kinds:

- **DC node-voltage adjoint:** `--target 'v(out)'`
- **Chained EM + circuit S-parameter adjoint:** `--target 'db(s21)'` with `--with-em` and
  `--em-params REFDES=params.json` (a `rustems.params.v1` file)

```sh
rustschem adjoint lna.rschem --target 'db(s21)' --with-em --em-params L_g=params.json --format json
```

Payload: `mode` (`dc` or `em_chained_sp`), `dc_gradients` and `chained_em_gradients`, the latter
giving `dS11`, `dS21`, the target derivative and the dB gradient per frequency. See
[Simulators](simulators.md#chained-em--spice-adjoint) for the maths.

### `measure`

Evaluate `rustschem-expr` formulas on a `.raw`, Touchstone `.sNp` or CSV dataset.

```sh
rustschem measure out.raw --plot ac --expr 'bw3db(v(out))' --expr 'max(db20(v(out)))' --format json
```

Each result is `{expr, kind, value}` for a scalar, `{re, im}` for a complex scalar, or a trace
summary (`len`, `x_first`, `x_last`, `y_min`, `y_max`, up to 1,024 values). `--plot` selects a
plot by index or by a case-insensitive name substring.

### `plot`

Make publication scientific plots.

```sh
rustschem plot rc.raw --kind bode --expr 'v(out)' --out rc_bode.pdf --format json
rustschem plot L_b.s2p --kind smith --expr s11 --expr s22 --out smith.png --format json
rustschem plot tran.raw --kind waveform --expr 'v(out)' --x1 10u --x2 20u --out cursors.png
```

Flags:

- `--kind <waveform|bode|smith|fft|eye|sweep|histogram>`
- `--expr` (repeatable), `--plot`, `--title`
- `--theme <paper_light|publication_bw|signal_forge_dark>`
- `--width` / `--height`: default 1200×720.
- Mode-specific: `--x1` / `--x2` (dual cursors), `--ui` (eye unit interval), `--bins`,
  `--spec-low` / `--spec-high` (yield and Cpk), `--no-admittance`.

The payload `summary` carries the automatic annotations:

- **Bode:** DC gain, `bw_3db_hz`, UGBW, PM, GM.
- **Cursors:** Δx, 1/Δx, average, RMS, min, max.
- **FFT:** SNR, SFDR, THD, ENOB.

### `lvs`

Netlist the sheet to CDL, run RustLVS against an extracted layout netlist, and back-annotate any
mismatches.

```sh
rustschem lvs ota.rschem --layout ota_layout.spice --pdk ihp-sg13g2 --out-svg ota_lvs.svg --format json
```

Exits with code `1` on a mismatch. The payload holds `verdict`, `mismatch_count`, `mismatches`
and `markers`; each marker is coded `LVS_<kind>` and placed at the instance's integer location.
`--out-overlay` writes the markers in a format that `render --results` accepts. RustLVS is found
through `$RUSTLVS_BIN`, then `.work/target/RustLVS/release/rustlvs`, then `$PATH`.

### `spef-annotate`

Read an IEEE 1481 SPEF file (for example from RustRCX) and annotate per-net parasitic C and R.

```sh
rustschem spef-annotate ota.rschem --spef ota.spef --out-svg ota_rc.svg --out-rc ota_rc.inc --format json
```

`--out-rc` writes a SPICE snippet with lumped `C_par_<net>` capacitors to include in a
post-layout re-simulation. Series `R_par` values are recorded as comments.

### `view`

Launch the Paper & Ink desktop workbench.

```sh
rustschem view fixtures/canonical/diff_amp.rschem --theme paper-light --watch-focus focus.json
```

Flags:

- `--theme <paper-light|publication-bw|signal-forge-dark|light|dark>` (`_` spellings are also accepted)
- `--keymap <modern|xschem|virtuoso>`
- `--watch-focus`: a RustLayout-compatible `focus.json`, polled every 150 ms.

The workbench opens `.rschem` files directly. It imports xschem or Qucs-S `.sch` files and SPICE
decks on open.

The dock tabs are Canvas, Symbols, Inspector, Hierarchy, ERC, Tuner, Console and Plot. When idle,
the event loop waits with `ControlFlow::Wait` and draws nothing.

Editing on the canvas (Modern keymap; toolbar buttons show the active keymap's bindings):

- **Select.** Click to select; Shift+click adds or removes an instance; Shift+drag on empty
  canvas box-selects every instance whose body lies inside the box. Plain drag on empty canvas
  pans.
- **Group edits.** Del, Cmd/Ctrl+C and dragging a selected instance act on the whole selection.
  Each is a single undo step.
- **Rotate and flip.** `R` / `F` reroute the selected instance's wires onto its new pin
  positions. If rerouting would split or merge a connected net, the edit is refused and the sheet
  is left unchanged.
- **Copy, paste and duplicate.** Cmd/Ctrl+C puts the selection on the system clipboard as
  `rustschem.clipboard.v1` JSON. Cmd/Ctrl+V pastes at the cursor, or 2 grid steps down-right when
  the cursor is off the canvas. Cmd/Ctrl+D duplicates. Pasted instances get fresh reference
  designators, keep parameters, variant, orientation and EM block, and start unconnected.
- **Simulation setup.** With nothing selected, the Inspector shows:
  - **PDK:** none, IHP SG13G2, SKY130A or GF180MCU-D.
  - **Corner:** TT/SS/FF/SF/FS, used by Run Sim and Run Adjoint.
  - **One card per analysis:** enable it, edit its settings, add a setting, or remove the
    analysis.
  - **`+ Add analysis`:** OP, DC, AC, TRAN, NOISE or SP, with editable starter settings.

  Sheet changes here are undoable.

This command needs the default `gui` feature. In a `--no-default-features` build it exits with
code `2`.

### `bench`

Run a headless GPU frame benchmark over generated hierarchical analog sheets.

```sh
rustschem bench --devices 100,1000,10000,25000 --frames 600 --width 3024 --height 1964 --format json
```

`--device cpu` is rejected. Each result reports `primitives_count`, `build_ms`, `upload_ms`,
`p50_ms`, `p95_ms`, `mean_ms` and `fps_p50`, together with the adapter and backend. Measured
values are in [Benchmarks](benchmarks.md#4-multi-scale-retina-frame-benchmark-apple-m6-metal-gpu).

## A complete agent loop

```sh
set -e
S=amp.rschem
rustschem new "$S" --pdk ihp-sg13g2 --format json
REV=$(rustschem inspect "$S" --format json | jq -r .payload.rev)
rustschem edit "$S" --ops topology.json --base-rev "$REV" --auto-route --format json
rustschem erc "$S" --strict --format json                     # exit 1: read diagnostics, emit fix ops
rustschem sim "$S" --analysis op,ac --out-dir run --format json
rustschem measure run/amp.raw --plot ac --expr 'ugbw(v(out))' --expr 'pm(v(out))' --format json
rustschem adjoint "$S" --target 'v(out)' --format json         # DC sensitivities → next sizing step
rustschem render "$S" --out amp.pdf --theme paper-light --format json
rustschem netlist "$S" --dialect cdl --out amp.cdl --format json
```

At each step the agent branches on the exit code (`0`, `1` or `2`) and on `diagnostic.code`.
It never needs to parse human-readable text.
