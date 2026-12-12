# Flagship A · SG13G2 folded-cascode OTA and Banba bandgap

Run from the RustSchem workspace with Python 3.9 or newer. The script uses the standard
library and invokes only the RustSchem CLI. All schematic changes go through revision-guarded
edits.

```sh
python3 examples/flagship_ihp_ota_bandgap/run_flagship_a.py
```

The default output is `../../.work/rustschem-gates/phase7-flagships/flagship_a`.
Pass `--out-dir DIR` to choose another directory and `--rustschem BIN` to select a build.
The runner finds release binaries under `../../.work/target/<Module>/release` or on
`PATH`. Overrides are `RUSTSCHEM_BIN`, `RUSTSCHEM_RUSTSPICE` and `RUSTLVS_BIN`.

## Model and experiment

Install the IHP open PDK with `libs.tech/ngspice/models/cornerMOSlv.lib` under the
SG13G2 root. RustSchem searches `RUSTEDA_IHP_PDK_ROOT`, `PDK_ROOT` and the standard
PDK packages under `$HOME/pdks`. Put the compiled `psp103.osdi` in
`../../.work/osdi` or set `RUSTEDA_OSDI_DIR`. The gate requires the actual TT library
and PSP103. A missing model or failed analysis stops the run.

1. The script constructs an 11-MOS OTA with an NMOS input pair, PMOS folding
   branches, cascoded NMOS mirror, 1.2 V supply and 1 pF load. It runs
   `edit --auto-route`, Razavi placement with automatic symmetry and A* routing,
   then ERC. The canonical Banba bandgap receives a separate ERC, CDL and render pass.
2. `sim --backend rustspice --include-pdk-libs` runs OP, a five-point DC input
   sweep, AC and noise from 10 Hz to 1 GHz, and a 12 µs transient with 100 µV
   peak excitation at 100 kHz. The AC drive is 1 V on the noninverting input.
   The Bode summary gives low-frequency gain, half-power bandwidth, unity-gain
   frequency and phase margin for unity feedback. Power is drawn from Vdd.
3. `adjoint --target out` uses the same TT models through a generated
   `pre_osdi` include. It differentiates the output voltage with respect to the
   pull-up trim resistor. Each Newton step changes the resistance by
   `(0.6 V - Vout) / (dVout/dRtrim)`, rounds to the nearest ohm and repeats all
   analyses. Each step must reduce the bias error. The final error must be below
   1 mV within three steps.
4. RustLVS compares the optimized CDL against an independently specified
   reference SPICE deck with separate device numbering. The comparison covers
   the 11 MOS devices, trim resistor and load capacitor. Testbench sources are
   excluded by CDL export. This checks connectivity and device equivalence.
   Physical extraction and DRC are outside this example.

## Outputs

Open `flagship_a_receipt.json` for hashes, sample counts, bias steps, before/after
metrics, ERC and LVS results. Paths are relative to the output directory.
The directory also holds `ota.rschem`, the edit batches, each run's SPICE deck and raw
data, `ota.cdl`, `layout.spice`, `bandgap.cdl` and the OP overlay. The OTA and its
Bode plot are available as SVG, vector PDF and PNG. The bandgap has SVG and vector PDF.

Run both live examples with `cargo test -p rustschem-cli --test phase7_flagships --release -- --nocapture`.
