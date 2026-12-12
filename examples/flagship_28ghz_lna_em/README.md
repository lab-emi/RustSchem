# Flagship B · 28 GHz LNA with SG13G2 spirals and a KiCad filter

From the RustSchem workspace, run the standard-library Python 3.9+ script.

```sh
python3 examples/flagship_28ghz_lna_em/run_flagship_b.py
```

The default output is `../../.work/rustschem-gates/phase7-flagships/flagship_b`.
Pass `--out-dir DIR` or `--rustschem BIN` to override the defaults. Use a dedicated
output directory. Each invocation starts with a fresh temporary EM cache and
archives its models under `em_cache` after the solves.

The script looks for RustSchem, RustSpice and RustEMS under
`../../.work/target/<Module>/release` or on `PATH`. Set `RUSTSCHEM_BIN`,
`RUSTSCHEM_RUSTSPICE` or `RUSTSCHEM_RUSTEMS` to select specific binaries.
Install ngspice-47 on `PATH` or set `RUSTSCHEM_NGSPICE` or `NGSPICE`. Keep both
flagship folders together because they share CLI and raw-data helpers.

## What the simulation covers

The LNA uses a 70 mS small-signal transconductor with terminal capacitances, finite
output resistance and inductive degeneration. RustEMS extracts the SG13G2 gate
`L_b`, drain `L_c` and source `L_e` spirals from their GDS and port files in
`../RustEMS/examples/ihp_28ghz_lna_rsi/evolved`. The noise figure describes this
linear equivalent circuit. The ideal transconductor has no intrinsic transistor
noise, so the result cannot predict foundry-device noise performance.

The intentionally detuned board in `../RustEMS/examples/kicad_28ghz_bpf_rsi`
strongly attenuates transmission at 28 GHz. The schematic uses
`bpf_28ghz_detuned.kicad_pcb` with `bpf_28ghz.ports.json` as a 50 Ω terminated
shunt branch at the input. This loads the input in the filter passband. The reported
S21 is the forward gain of the LNA with this branch connected. The rapid PEEC
sweep is a co-simulation demonstration. Full-wave PCB qualification is outside its scope.

## Checks and artifacts

- Both the publication schematic and a separate automatic Razavi layout pass ERC.
  `sim --with-em --fit-passive-em` extracts all four blocks and runs a 17-point
  two-port sweep from 20 to 36 GHz. S11, S21, S22, Rollett K and NF are recorded
  across the sweep. The immediate second run must hit all four cache entries and
  reproduce the S-parameter JSON byte for byte.
- Each passive Touchstone matrix is checked for reciprocity and maximum singular
  value. Each fitted subcircuit must pass RustEMS's Hamiltonian passivity test.
  The driven 1 ns transient must stay bounded and settle to within 1% in the
  last two 100 ps windows.
- `adjoint --with-em --target 'db(s21)'` differentiates the entire circuit at
  28 GHz with respect to the TopMetal2 conductivity of `L_b`. A 2% step in the
  gradient direction changes an example-local stackup. The original GDS and PDK
  are unchanged. This is a material sensitivity experiment. The re-solved gain
  change must be positive and agree with the first-order prediction within 5%.
- The parity bench replaces the two voltage-source port probes with 50 Ω
  terminations. RustSpice runs the original Vector-Fit macros. For ngspice-47,
  scaling internal state voltages by 10⁹ avoids its minimum-resistance clamp
  while preserving the terminal response. The script compares complex AC data
  and time-aligned transient data at five nodes. Each trace must satisfy
  `max(abs(RustSpice - ngspice)) / max(abs(ngspice)) <= 0.005`.
  This comparison covers the fitted circuit. It does not measure EM extraction accuracy.

Read `flagship_b_receipt.json` for relative paths, the two sweeps, EM checks,
cache counts, gradient, realized change and parity errors. The final sheet
`lna.rschem`, network `lna.s2p`, parity decks and raw data are retained.
The `lna`, `smith` and `s21_s11` figures each have SVG, vector PDF and PNG versions.
