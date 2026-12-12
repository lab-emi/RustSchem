<!-- SPDX-License-Identifier: Apache-2.0 -->
<!-- SPDX-FileCopyrightText: 2026 RustEDA contributors -->

# Mixed-signal CLI

Run these examples from the RustEDA root with the RustSchem binary on PATH.
Use a fresh destination directory. The imports create a v2 sheet and sibling
symbols. Loading and saving a v1 sheet uses the existing v1 codec. Import
accepts a blank v1 sheet, but refuses to guess cell views for a populated v1
device hierarchy.

```sh
sar=benchmarks/mixed_signal/bench_b_sar_adc
rustschem import-module "$sar/rtl/sar_ctrl.sv" --top sar_ctrl \
  --sheet demo/adc.rschem --instance UCTRL --format json
rustschem import-va "$sar/va/sar_cmp.va" --spice "$sar/spice/sar_cmp_ihp.sp" \
  --sheet demo/adc.rschem --instance XCMP --format json
rustschem render demo/adc.rschem --out demo/adc.svg --strict-symbols
rustschem inspect demo/adc.rschem --format json
rustschem sync demo/adc.rschem --source rtl --dry-run --format json
rustschem sync demo/adc.rschem --source rtl --apply --format json
```

The example places two unconnected blocks. Add ports, wires and bridges for
your design before using it. Run `rustschem erc demo/adc.rschem --format json`
to check the wiring. Partition also reports ERC findings and can export an
incomplete design for inspection.

## Import and refresh

- RustSys accepts repeated `--param K=V`, `--define NAME[=VALUE]` and
  `-I DIR` options. The SAR controller in Benchmark B has fixed 8-bit outputs.
  Set `RUSTSYS_BIN` or `RUSTSIM_BIN` to override companion discovery.
- The RTL status fields record interface elaboration, a bounded RustSim
  elaboration and startup run, and a RustSys synthesis attempt with
  `RUSTSYS_LIB` or the installed IHP typical library. An unavailable probe
  gives a null status. Startup alone cannot establish functional correctness.
- `sync` previews by default. Pass the sheet revision reported by `inspect`
  as `--base-rev` to reject stale writes. Both embedded and sibling symbols
  carry user artwork. Conflicting edits to both copies stop the refresh.
  Review proposed port correspondences and dangling connections explicitly.
- `import-va` accepts a single model with electrical terminals. Set
  `OPENVAF_BIN` for the compiler and `OPENVAF_OSDI_ABI` if its ABI differs
  from 0.4. Use `--cache-dir` to share compiled libraries. Source hashing
  follows literal includes and rejects computed include paths. Built-in
  disciplines and constants are covered by the compiler digest. The
  qualification flag identifies event and stateful constructs for review.

## Connections

Wire and pin positions use signed integer milli-grid units. A packed pin's
left and right bounds are inclusive. `pin_nets` keys are stable port IDs.
Values can name whole signals, signed indices, slices or concatenations such
as `{a[3:0], b[0:3]}`. Drawn connections take precedence. An explicit
pin assignment inconsistent with the drawing produces ERC diagnostics.

An `analog_basic:bus_ripper` places BUS at local (0, 0) and BIT at
(10000, 10000). Attach BUS to a declared bundle and BIT to the break-out
net. Set its `params` to `{"from":"d[0]","to":"q"}` or use an entry in
`bus_taps` with that instance's UID and typed signal references.

```json
{
  "ripper_uid": "replace-with-instance-uid",
  "from": {"bit": {"name": "d", "index": 0}},
  "to": {"whole": "q"}
}
```

A tap without a ripper UID joins the two selections directly. The lane
budget is 65,535 bits per bundle and 1,048,576 lane operations per sheet.
The SPICE encoding prefixes lowercase hexadecimal UTF-8 bytes with `rs_`.
The reference node 0 remains the SPICE reference.

## View selection and handoff

```sh
rustschem partition demo/adc.rschem --config functional --out demo/functional
rustschem partition demo/adc.rschem --config transistor --out demo/transistor
```

| Config | Analog view | Digital view |
| --- | --- | --- |
| functional | verilog_a | rtl |
| transistor | spice | rtl |
| timed | spice | mapped and sdf |
| extracted | pex | mapped and sdf |

Artifact paths in `cells[id].views` are relative to the sheet. Use an
`edit.v2` batch with a `bind_view` operation to add an existing artifact.
Missing selected views fail resolution. The CLI also accepts a named
`view_configs` entry or a `rustschem.view-config.v1` file. The following
selects a specific comparator by path. Lower-priority rules are the
instance's own override, then cell, domain and default.

```json
{
  "schema": "rustschem.view-config.v1",
  "analog": "verilog_a",
  "digital": "rtl",
  "instances": {"adc/XCMP": "spice"},
  "cells": {},
  "domains": {}
}
```

The export contains `bindings.json`, `ams_design.json` and `handoff/`.
The implementation graph excludes testbench-only instances. Compile
`digital.sv` together with the selected digital sources and `analog_stubs.sv`.
Include `analog.sp` in a simulator deck supplying stimuli, PDK libraries and
the selected OSDI libraries. For an input named clk the SDC fragment uses
the caller's `clock_period_ns` variable. The exporter supplies no default
timing budget.

## Native mixed-signal simulation and plots

```sh
rustschem sim "$sar/cosim_functional.json" --backend rusteda-ams --out demo/sar
rustschem plot demo/sar/run.json --kind mixed --trace 'v(vin)' --trace 'v(vdac)' \
  --digital clk --digital eoc --bus dout --bus-format hex \
  --x1 100n --x2 400n --out demo/sar.svg
rustschem measure demo/sar/mixed_dataset.json \
  --expr 'edge_time(clk, 1)' --expr 'sample(v(vdac), rising(clk))' --format json
```

The AMS run directory contains `run.json`, `mixed_dataset.json` and
`analog.raw`. Keep them together. Both JSON paths load the same transient
data in the CLI and Plot dock. Choose `.svg`, `.pdf` or `.png` by extension.
Repeat `--trace`, `--digital` and `--bus` to choose signals. Use `--expanded`
for individual bits and `--bus-format hex|binary|signed|unsigned` to choose
the packed representation. Cursors share one time axis across all panes.

`rising(sig)` and `falling(sig)` return seconds at digital 0→1 and 1→0
transitions or at interpolated analog midrange crossings. X and Z break
digital edge pairs. `edge_time(sig, n)` uses a zero-based index and counts
both polarities. Use `edge_time(falling(sig), 0)` for the first falling edge.
An absent edge or out-of-range index gives an expression error.
`sample(v(node), events)` returns values interpolated between recorded
analog rows at those times. Bridge events may resolve finer timing than
the recording interval.

For a connected v2 sheet, run `rustschem sim adc.rschem --config transistor
--out demo/transistor-run`. The default backend detects electrical and
digital instances. Set `RUSTEDA_AMS_BIN` to override workspace and PATH
discovery. Simulation retains testbench devices. It writes the view bindings,
partition, and native `ams_run.json` into the run directory. The active
transient analysis accepts `stop_time_fs`, `tstep_s`, `tmax_s`, `clock`,
`clocks`, `stimulus`, `libs`, `sdf_scope`, `sdf_corner` and `record_signals`.
Use the native AMS schema for clock and stimulus records. Library paths
are relative to the sheet. For a single digital instance with no sheet
logic ports, bridge signals refer to the module ports. For a composed
digital top, expose the bridge ports on the sheet.

To use `--config extracted`, bind each implementation analog cell's
`views.abstract` to its `abstract.json`. RustSchem derives Tier 3 from
current DRC, LVS and PEX evidence and checks `views.pex_spice.sha256`
against the file relative to the manifest. A locked view reports
`RSCHEM_EXTRACTED_LOCKED`. A standalone native AMS configuration already
specifies its netlist and cannot establish the extracted-view evidence.

## Physical verification and cross-probing

```sh
rustschem lvs inv.rschem --layout inv.gds.gz --pdk ihp-sg13g2 --top inv \
  --cell-cdl stdcells.cdl --cell-cdl macros.cdl --out-overlay demo/lvs.json \
  --out-svg demo/lvs.svg --format json
```

The layout may be GDSII, gzip-compressed GDSII, SPICE or CDL. The command
retains the RustLVS physical overlay in the work directory. Its schematic
overlay marks the corresponding components and nets. Exit codes are 0 for
a match, 1 for a mismatch, and 2 for invalid inputs or missing tools.

The workbench reads the nearest `.rusteda/sync-lock.json` and refreshes the
four status pills once a second. Click an amber pill to inspect pending
changes. Place a proposal in `.rusteda/<block>.edit.json` or
`.rusteda/pending.edit.json`, or choose **Load edit batch** in the review.
**Apply** records a v1 undo transaction or atomically writes a reviewed v2
sheet. **Dismiss** leaves the sheet and proposal unchanged. Changes to the
proposal, revision or synchronization ledger require a fresh review.

## Reproducing the live gates

The live tests require the parent RustEDA benchmark tree, RustSys, RustSim,
RustSpice, OpenVAF, the IHP SG13G2 PDK and PSP103 OSDI. From RustSchem run

```sh
cargo test --release -p rustschem-cli --test ams_flow -- --nocapture --test-threads=1
cargo test --release --workspace --test mixed_native --test mixed_measure --test live_flow -- --nocapture
cargo test --release -p rustschem-sim --lib osdi_warm_cache -- --nocapture
cargo test --release -p rustschem-layout --test packed_bus
cargo test --release -p rustschem-core --test frozen_v1
```

The comparator test sweeps 0.59–0.61 V at a 0.600 V reference and 1.2 V
supply. It measures the input at the 0.600 V output crossing by linear
interpolation during DC and during rising and falling 20 mV/µs ramps.
The two views must agree within 0.5 mV. Slew rate and common mode affect
the measured transient thresholds.
