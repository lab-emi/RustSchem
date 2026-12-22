# Simulators

RustSchem does not contain a SPICE or EM solver. It drives them through one `SimulationBus`
(`crates/rustschem-sim/src/bus.rs`):

- **Native engines.** Two RustEDA engines are wired in natively: **RustSpice** (circuits) and
  **RustEMS** (2.5D/3D electromagnetics).
- **Other simulators.** Any other simulator is a black-box executable described by a
  declarative, sandboxed `rustschem.simulator.v1` TOML manifest. No recompilation is needed.

## Native RustSpice

- **Invocation.** `rustschem sim` netlists the sheet (dialect `rustspice`) and runs:

  ```text
  rustspice run <deck> --raw <work>/<stem>.raw [--sp-json <stem>.sp.json [--sp-adjoint]]
            [--osdi <model.osdi>]... --device <dev> --threads <n> --format json
  ```

- **Analyses.**
  - `.op`, `.dc`, `.ac`, `.tran`, `.noise` and `.sp`. With an `.sp` card, the run also returns S
    matrices, Rollett *K* and *B1f*, MAG/MSG, NF / NF<sub>min</sub>, *R<sub>n</sub>* and
    Γ<sub>opt</sub>, through `--sp-json`.
  - `--analysis` restricts a run to analysis kinds or ids.
  - `--param KEY=VALUE` overrides netlist parameters, such as `R1.r=2k` or `VDD=1.8`.
- **Results.** `.raw` output is read by the RustSchem dataset reader: ASCII or binary, real or
  complex, with multiple plots. Operating-point node voltages and per-device OP data
  (*I<sub>D</sub>*, *g<sub>m</sub>*, *g<sub>m</sub>/I<sub>D</sub>*, region) come back in the
  envelope and feed the canvas back-annotation.
- **DC adjoint.** `rustschem adjoint --target 'v(out)'` runs
  `rustspice adjoint <deck> --target-node out`. It returns
  ∂V<sub>out</sub>/∂p for every device parameter in a single adjoint solve.
- **Library sweeps.** The library API also offers `run_sweep`, `run_corners` and
  `run_monte_carlo`. They run in parallel on Rayon, are capped at 100,000 points, and use a
  seeded SplitMix64 + Box–Muller generator for Monte Carlo.
- **Discovery.** RustSpice is found through `$RUSTSCHEM_RUSTSPICE`, then
  `.work/target/RustSpice/release/rustspice` in the working directory or its ancestors, then in
  the ancestors of the `rustschem` executable itself (so `rustschem sim` works from any directory,
  e.g. `/tmp`), then `$PATH`. `simulators probe` reports which rule matched (`via=exe:...`). The
  other companion tools (`rustems`, `rustsim`, `rustlvs`) use the same order.
- **Simulator roles.** `simulators list` / `probe` give each backend a `role`: `analog-sim`
  (`rustspice`, `ngspice`, `xyce`, `spectre`), `em-only` (`rustems`, `openems`, `palace`) or
  `digital-verilog` (`rustsim`), plus `sim_backend`. Only analog backends run `rustschem sim`;
  `--backend rustems` or `--backend rustsim` fails with a message that points at
  `em-extract` / `sim --with-em`, or at `netlist --dialect verilog` respectively.

Agreement with `ngspice-47` on the same host is measured in
[Benchmarks](benchmarks.md#81-vs-ngspice-47-cpu-0-gpu): 0 relative error at `.op`,
6.4 × 10⁻¹⁵ at `.ac` and 2.7 × 10⁻⁶ at `.tran`. With lazy GPU probing in `RustEDA-Common`,
RustSpice is faster on that small RC deck both directly (`4.84 ms` vs `13.12 ms`, **2.71×**) and
end to end through `rustschem sim` (`16.54 ms` vs `24.48 ms`, **1.48×**).

## Interactive Tuner

The workbench's Tuner panel (`crates/rustschem-app/src/tuner.rs`) builds one slider per numeric
parameter.

- **Ranges.** Each slider spans 0.25×–4× the current value, or ±0.5 V for voltages and
  zero-valued parameters. Resistances use a logarithmic scale.
- **Re-simulation.** Moving a slider re-runs RustSpice on a dedicated worker thread.
  - Bursts of slider moves are coalesced: the worker drains its queue every 5 ms and keeps only
    the newest request.
  - Each edit bumps a generation counter and cancels the in-flight run through an atomic flag.
  - Results from a stale generation are discarded.

Measured on this host:

- A full param → netlist → RustSpice OP → parse step takes **7.94 ms P50** (9.02 ms P95).
- Handing a run from the UI thread to the worker takes about 0.1 ms.

See [Benchmarks](benchmarks.md#6-interactive-tuner-20-step-loop-cpu-0-gpu-real-rustspice).

## Native RustEMS co-simulation

### EM-backed instances

An instance becomes EM-backed when it carries an `em_block`. The block names:

- the geometry `source` and an optional `ports` file;
- the stackup, tier, frequency sweep (`f_start_ghz`, `f_stop_ghz`, `points`) and geometry
  parameters;
- a `port_map` onto the symbol pins.

The `rf_ems` pack provides the symbols: `em_spiral_ind`, `em_xfmr`, `em_bondwire`,
`em_pcb_block`, `tline`, `coupler`, `balun`, `snp_nport` and `rf_port`. `fixtures/canonical/lna_28ghz_em.rschem` binds `L_g`, `L_s` and
`L_d` to the RustEMS 28 GHz example spirals.

`rustschem sim --with-em` and `rustschem em-extract` collect the EM blocks recursively through
subsheets and de-duplicate them by cache key. On a cache miss they run:

```text
rustems solve <source> [--stackup S] [--ports P] --tier T --f-start-ghz F0 --f-stop-ghz F1 --points N
              --out model.s2p [--out-spice macro.sp] [--out-overlay overlay.json] --device D --threads N --format json
```

How the model feeds the circuit simulation:

- **`.sp`.** The Touchstone model is spliced into the circuit.
- **`.tran`, or `--fit-passive-em`.** The passive Vector-Fit `.subckt` from
  `solve --out-spice` is used instead.
- **Mixed analyses.** A sheet that has both `.tran` and other analyses is split into a
  Touchstone deck and a `_tran` macromodel deck.

Diagnostics:

- If the solver's output does not include passivity and reciprocity invariants, RustSchem runs
  `rustems verify`.
- A non-passive block raises the warning `RSCHEM_EM_NOT_PASSIVE`.
- A non-identity `port_map` raises the warning `RSCHEM_EM_PORT_MAP_ORDER`.

### SHA-256 incremental EM cache

The cache lives at `.work/rustschem-cache/em/<sha256>/` (override it with `--cache-dir`). Each
entry holds `model.sNp`, the optional `macro.sp` and `overlay.json`, and `meta.json` (schema
`rustschem.emcache.v1`).

- **Atomic commit.** Results are staged in a `.staging-*` directory, and `meta.json` is written
  last as the commit marker. On lookup, an entry whose `meta.json` names a tampered file is
  rejected.
- **Cache key.** The key is a length-prefixed SHA-256. Each field is hashed as
  `tag ‖ 0x00 ‖ len(value) as u64 LE ‖ value`. In order, the fields are:
  - the schema tag;
  - the **bytes** of the geometry `source`;
  - the **bytes** of the `ports` file;
  - the stackup, or the bytes of the stackup file;
  - the normalised tier;
  - `f_start_ghz` and `f_stop_ghz` as IEEE-754 bit patterns, and `points`;
  - every geometry parameter, sorted by key;
  - flags for whether a passive subcircuit and an overlay were requested.
- **What does not invalidate the cache.** Device, thread count, timeout, refdes and `port_map`
  are not part of the key, so changing them does not force a re-solve.

The Phase 4 tests require a 100% cache hit rate on a second run. They also prove that a cache
hit spawns zero `rustems` processes.

## Chained EM + SPICE adjoint

`rustschem adjoint --with-em --em-params L_g=params.json --target 'db(s21)'` differentiates a
circuit RF figure of merit with respect to the **geometry and material parameters inside an EM
block**. It makes one RustEMS adjoint call per block and one RustSpice `.sp` adjoint run.
Notation: let *p* be a geometry parameter, *n* the port count of the EM block, and *f<sub>i</sub>*
the frequency points.

1. **EM side** (`rustems adjoint … --params P --out <refdes>.grad.json --out-touchstone <refdes>.adjoint.s2p`).
   For each *f<sub>i</sub>*, RustSchem converts the block's scattering matrix into admittance
   form:

    *Y*<sub>EM</sub> = (1/*z*<sub>0</sub>) (*I* − *S*)(*I* + *S*)<sup>−1</sup>,  
    ∂*Y*<sub>EM</sub>/∂*p* = −*Y*<sub>EM</sub> · (∂*Z*/∂*p*) · *Y*<sub>EM</sub>.

2. **Circuit side.** RustSpice runs the `.sp` analysis on the *same uniform* frequency grid with
   `sp_adjoint = true`. For each EM block `Y<refdes>` and each *f<sub>i</sub>*, it returns the
   exact sensitivity of every circuit S-parameter to every entry of that block's admittance:
   ∂*S*<sub>circ</sub>[*k*]/∂*Y*<sub>EM</sub>[*j*], for *k*, *j* ∈ 0…*n*²−1.

3. **Chain rule.** The two are contracted:

    d*S*<sub>circ</sub>[*k*]/d*p* = Σ<sub>*j*</sub> ∂*S*<sub>circ</sub>[*k*]/∂*Y*<sub>EM</sub>[*j*] · ∂*Y*<sub>EM</sub>[*j*]/∂*p*.

    The report lists d*S*<sub>11</sub>/d*p*, d*S*<sub>21</sub>/d*p* and the requested target
    entry per frequency. For a dB target it also gives

    d|*S*|<sub>dB</sub>/d*p* = (20 / ln 10) · Re( (d*S*/d*p*) / *S* ).

All blocks must share one uniform frequency grid, and the port counts must match; otherwise the
request is rejected. `phase4_sim_cosim.rs::chained_em_spice_adjoint_vs_central_fd` asserts that
both the dB gradient and the complex d*S*<sub>21</sub> agree with a central finite difference to
a relative error of **≤ 1 × 10⁻⁵**.

## PDK corners and OSDI models

| PDK (`--pdk`) | Root variable | Corner cards (`--corner tt\|ss\|ff\|sf\|fs`) |
| --- | --- | --- |
| `ihp-sg13g2` | `RUSTEDA_IHP_PDK_ROOT` | `.lib cornerMOSlv.lib mos_<corner>` and `cornerMOShv.lib`. HBT, resistor and capacitor libraries use `typ`, `wcs` or `bcs`. The PDK is recognised by its `models/cornerMOSlv.lib` |
| `sky130A` | `RUSTEDA_SKY130_ROOT` | `sky130.lib.spice <corner>` + `.options scale=1u` |
| `gf180mcuD` | `RUSTEDA_GF180_ROOT` | `design.ngspice` + `sm141064.ngspice` (`typical` or the corner name) |

- **Root discovery.** RustSchem tries the PDK variable, then `$PDK_ROOT`, then `./pdks`, then
  `$HOME/pdks`. It then looks for the model directory, `<root>/.../libs.tech/ngspice`.
- **Model cards.** `sim` and `adjoint` emit the model cards for the selected corner whenever the
  sheet (or `--pdk`) names a PDK; `--no-pdk-libs` turns that off, and `--include-pdk-libs` is
  still accepted. `netlist` emits them only with `--include-pdk-libs`.
- **OSDI.** Compact models are found in `$RUSTEDA_OSDI_DIR`, then in the nearest `.work/osdi`
  above the working directory or the `rustschem` executable, then in
  `<pdk>/libs.tech/ngspice/osdi` of any installed copy of the PDK. The files looked for are
  `psp103.osdi`, `psp103_nqs.osdi` (IHP MOS), `vbic_1p3.osdi`, `vbic_1p3_5t.osdi` (IHP
  `npn13G2` uses the 5-terminal self-heating VBIC), `bsim4.osdi` and `r3_cmc.osdi` (IHP
  `rhigh` / `rppd`). `--osdi <file>` adds more.
- **IHP device notes.**
  - `npn13G2`, `rhigh`, `rppd` and `rfcmim` carry an optional substrate pin `BN`. SPICE and
    Spectre decks pass it (an unconnected `BN` ties to `0`); CDL keeps the 3-terminal LVS form.
  - `npn13G2` scales with `Nx` (emitter count). A subcircuit `m=` is only a parameter in
    RustSpice, so it is not a reliable multiplier there.
  - `cmim` has no `m` parameter. RustSpice cannot yet parse the unbraced `l=l/sf` expressions
    inside the IHP `cap_cmim` subcircuit, so `fixtures/canonical/lna_28ghz_em.rschem` uses ideal
    MIM-variant capacitors sized from the cmim area and perimeter densities.
  - GF180 MOS devices are native binned `.model` cards, so they netlist with the `M` prefix.
- **No vendoring.** No PDK file is vendored, and no absolute path is compiled in.

## `rustschem-expr`: the measurement language

`measure` formulas and `plot --expr` traces are written in `rustschem-expr`
(`crates/rustschem-sim/src/expr.rs`). It is a typed expression engine. Each value is a real or
complex scalar, or a real or complex vector; scalars broadcast, and vectors that are combined
must share an identical x axis.

### The 93 built-in functions (51 core + 42 RF/mixed-signal)

Core measurement families (51 functions cross-checked in `phase4_dataset_expr.rs`, extended by 42 RF/PA/mixed-signal helpers to 93 total):

| Category | Functions |
| --- | --- |
| Complex and basic (11) | `re`, `im`, `mag`, `abs`, `phase`, `phase_deg`, `unwrap`, `db` (alias of `db20`), `db20`, `db10`, `conj` |
| Math (9) | `sqrt`, `ln`, `log10`, `exp`, `sin`, `cos`, `tan`, `atan2`, `pow` |
| Calculus and statistics (8) | `deriv`, `integ`, `rms`, `avg`, `mean`, `min`, `max`, `at_x` |
| Timing (4) | `cross`, `rise_time`, `fall_time`, `delay` |
| Frequency response (4) | `bw3db`, `ugbw`, `pm`, `gm_margin` |
| Spectral (5) | `fft` (`rect`, `hann` or `blackman_harris` window), `thd_db`, `snr_db`, `sfdr_db`, `enob` |
| RF (10) | `rollett_k`, `mu_stability`, `mag_db`, `msg_db`, `vswr`, `z_in`, `y_in`, `l_eff_nh`, `q_factor`, `nf_db` |

### Syntax and limits

- **Operators.** `+ − * /`, right-associative `^`, unary ±, and parentheses.
- **Literals.** SI suffixes `f p n u m k meg g t`, and `i` or `j` for imaginary values.
- **Constants.** `pi`, `e`, `c0`, `kb`, `q_e` and `z0`. The axis is available as `x`, `freq`,
  `frequency` or `time`.
- **Selectors.** `v(n)` and `v(a,b)`, `i(n)`, and `s(r,c)`, `y(r,c)` and `z(r,c)`, with
  shorthands such as `s21`. Y and Z are converted from Touchstone data with 1–32 ports.
- **Safety limits.**
  - Parse depth 64, with a hard cap of 96.
  - 50,000 evaluation steps.
  - Vectors of up to 16,777,216 points.
  - Expressions of up to 4 MiB.
  - At most 4 arguments per call.
  - Every result must be finite.

`phase4_dataset_expr.rs` checks the 51 core functions (of 93 total built-ins) against an independent Python reference: each
oracle case must agree to a relative error of **≤ 1 × 10⁻⁹**.

`bw3db` is the exact half-power bandwidth: the first fall of 10·log<sub>10</sub>2 ≈ 3.0103 dB
below the first sweep sample. Like `ugbw`, it interpolates the crossing frequency geometrically
between positive samples, which is exactly what `plot --kind bode` reports, so the two commands
print the same number for the same dataset.

## Custom simulators: `rustschem.simulator.v1` TOML plugins

### Where manifests come from

Manifests are loaded in three layers. A later layer overrides an earlier one with the same name.

1. **Built-in manifests**, mirrored in `assets/simulators/*.toml`: `ngspice`, `openems`, `palace`,
   `rustems`, `rustsim`, `rustspice`, `spectre`, `xyce`.
2. **User manifests:** `$XDG_CONFIG_HOME` (or `~/.config`) `/rustschem/simulators/*.toml`.
3. **Project manifests:** `<project>/.rustschem/simulators/*.toml`, where the project directory is
   `--project-dir`, or the working directory by default.

These rules apply to every manifest file:

- **File limits.** A manifest may be at most 256 KiB, and a directory may hold at most 256
  manifests.
- **Names.** The name must match `[A-Za-z0-9_.-]{1,64}`.
- **Unknown keys.** Unknown keys are rejected (`deny_unknown_fields`).

Here is the built-in `ngspice.toml`, verbatim:

```toml
schema = "rustschem.simulator.v1"
name = "ngspice"
display_name = "ngspice (Black-Box SPICE)"
kind = "circuit"
executable = "ngspice"
env_override = "RUSTSCHEM_NGSPICE"
netlist_dialect = "ngspice"
capabilities = ["op", "dc", "ac", "tran", "noise", "sp"]

[invocation]
args = ["-b", "-r", "{raw_out}", "-o", "{log_out}", "{netlist}"]
timeout_secs = 300
max_output_mib = 512

[output]
format = "spice_raw"
path = "{raw_out}"

[probe]
version_args = ["--version"]
version_regex = 'ngspice[- ]([0-9]+(?:\.[0-9]+)*)'
```

| Field | Type / default | Meaning |
| --- | --- | --- |
| `schema` | `"rustschem.simulator.v1"` | Required |
| `name`, `display_name` | string | `name` selects it via `sim --backend <name>` |
| `kind` | `circuit` \| `em` \| `digital` \| `mixed` | `em` manifests cannot be used as `sim` backends |
| `executable` | string | Bare executable name |
| `env_override` | optional string | If this environment variable is set, its value is the **only** place the executable is looked for. There is no fallback to `$PATH` |
| `work_target_rel` | optional string | A relative `.work/target/...` path, searched in the working directory and 4 ancestors |
| `netlist_dialect` | string | `rustspice`, `ngspice`, `xyce` or `spectre` (CDL and Verilog are refused for simulation) |
| `capabilities` | list | Analyses the tool supports |
| `[invocation] args` | argv template list | Placeholders: `{netlist}`, `{raw_out}`, `{log_out}`, `{work_dir}`, `{threads}`, `{device}`, `{osdi}`, `{sp_json}` |
| `[invocation] timeout_secs` | default 300, must be > 0 | Hard wall-clock limit for the process group |
| `[invocation] max_output_mib` | default 512 | Limit on stdout, stderr and the output file |
| `[output] format` / `path` | string | The parser is chosen from `format`: if it contains `touchstone`/`snp`, a Touchstone reader; if it contains `csv`, a CSV reader; otherwise SPICE raw. `path` must stay inside the run directory |
| `[probe] version_args` / `version_regex` | list / optional regex | Used by `simulators probe` (3 s timeout) |

The built-in `rustems`, `openems` and `palace` manifests are EM-kind. They describe executables
for `simulators probe` only. RustEMS is driven natively through `em-extract` and `sim --with-em`;
openEMS and Palace are not runnable `sim` backends.

### Security sandbox

The plugin runner (`crates/rustschem-sim/src/plugin.rs`) assumes manifests and sheet parameters
are untrusted.

- **No shell, ever.**
  - Each manifest argument is expanded on its own into an argv array and passed to
    `Command::new`.
  - Placeholder expansion is literal and never recursive. Unknown or unclosed placeholders are
    rejected.
  - An argument made only of placeholders that expand to nothing is dropped.
- **Shell executables are refused.** These 15 interpreter names are rejected, with or without a
  `.exe`, `.com`, `.bat` or `.cmd` suffix: `sh`, `bash`, `zsh`, `dash`, `ash`, `ksh`, `csh`,
  `tcsh`, `fish`, `nu`, `elvish`, `cmd`, `command`, `powershell` and `pwsh`.
  - So is an `env <shell>` trampoline.
  - The resolved and canonicalised binary is checked again after `$PATH` lookup.
- **Path confinement.**
  - NUL bytes are rejected.
  - `[output] path` may not contain `..` and may not be an absolute path.
  - After expansion, the output path must resolve to a location strictly inside the run directory.
- **Resource bounds.**
  - Each child runs in its own process group.
  - The child is killed when any of these happens: `timeout_secs` passes, the output exceeds
    `max_output_mib`, or (for RustSpice runs) the Tuner cancels.
  - Killing sends `SIGKILL` to the whole group (`kill -KILL -- -<pgid>`) and then kills the child
    itself, so grandchildren cannot linger. There is no gentler `SIGTERM` step first.
- **Coded failures.** Rejections carry the code `RSCHEM_PLUGIN_REJECTED` and timeouts
  `RSCHEM_PLUGIN_TIMEOUT`. Both are reported in the message of a `RSCHEM_INVALID_OP` diagnostic,
  with exit code `2`.

The Phase 4 tests run a custom TOML simulator end to end. They also verify three failures: a
deliberately hanging plugin is killed with a timeout, a shell trampoline is rejected, and a path
traversal attempt is rejected.
