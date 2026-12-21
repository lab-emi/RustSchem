# RFIC Power Amplifier, Passive & Layout-EM Co-Simulation Flow

The RustEDA RFIC PA flow links **RustSchem**, **RustLayout**, **RustEMS**, **RustSpice**, **RustDRC**, **RustLVS**, **RustRCX**, and **`rusteda flow`** into a single clean-room, deterministic, differentiable pipeline for mmWave/RFIC power amplifiers (targeting **IHP SG13G2** as the primary open PDK, plus Sky130A and GF180MCU D via shared contracts).

All inter-tool boundaries are versioned JSON/GDSII/Touchstone/SPICE contracts with strict dependency isolation enforced by `scripts/check_dependency_direction.py` (for example, `RustLayout` never links `RustEMS` via Cargo and invokes it strictly as a black-box subprocess).

## Versioned Contracts (`rusteda-rf-contract`)

| Schema | Producer → Consumer | Purpose |
| --- | --- | --- |
| `rusteda.em-port.v1` | `RustLayout` → `RustEMS` / `rf-extract` | Deterministic integer-`nm` EM ports (edge, differential pair, co-calibrated internal) with optional complex `z0` and schematic pin binding |
| `rusteda.rf-partition.v1` | User / `rf-extract` → `RustSchem` | Partition spec and double-count receipt (`per_block` vs `coupled_passive_network`, `noMetFiller` status, LVS outcome, pin bijection) |
| `rusteda.rf-sweep.v1` | `RustSpice` → `RustSchem` (`plot`, `match`) | `.step`, `.loadpull`, and `.sourcepull` sweeps with converged metrics, SOA violations, and `optimum` (`Γ_opt` for PAE, Pout, Gain) |
| `rusteda.pcell-jacobian.v1` | `RustLayout` → `RustEMS` / `rf-opt` | Maps continuous RF PCell parameters (`w`, `s`, `d_out`, `gap`, `len`) to 1-based `RustEMS` `shape_ids` and `SemiAnalyticPerturb` entries (`turns`/`nx`/`ng` stay `discrete_only: true`) |
| `rustspice.hb.v1` / `rustspice.pss.v1` | `RustSpice` → `RustSchem` | Single- and two-tone harmonic-balance and shooting-Newton spectra, port waves `(a, b)`, PA summary metrics, and SOA reports |
| `rustspice.hb-adjoint.v1` | `RustSpice` → `RustSchem` / `rf-opt` | Reverse-mode HB adjoint sensitivities (`d_params` and real-coordinate `[∂Φ/∂Re Y, ∂Φ/∂Im Y]` per harmonic) in one shared LU factorization (`O(1)` solve cost) |
| `rustems.stitch.v1` | `RustEMS` (`rustems stitch`) | General wave-domain N-port Schur-complement / Redheffer Touchstone network stitcher |

## End-to-End 6-Stage Workflow

```text
1. Capture & Match   rustschem new/edit/match/erc/render   (ideal RF primitives, --from-sp / --from-loadpull)
         │
2. Large-Signal RF   rustspice run                         (.sp, .hb 1/2-tone, .pss, .loadpull, .step, SOA)
         │
3. RF PCell Layout   rustlayout new/edit/sdl/route/check   (inductor2/3, xfmr, cap_rfcmim, cpw, 45°/diff-pair, DRC)
         │
4. EM Extraction     rustlayout em export-ports/solve      (RustEMS PEEC / full-wave, AFS, DC-exact VF, multi-freq overlay)
         │
5. Co-Simulation     rusteda flow rf-extract               (per_block / coupled_passive_network, RustRCX --cut, RustLVS)
         │
6. Adjoint Re-Center rusteda flow rf-opt                   (projected L-BFGS + augmented Lagrangian, 5 nm snap, DRC guard)
```

## Key CLI Workflows

### 1. Matching Network Synthesis (`rustschem match`)

Supports nine topologies (`l_section`, `pi`, `tee`, `tline_single_stub`, `tline_double_stub`, `quarter_wave`, `transformer_l_cap`, `transformer_balun`, `harmonic_trap_2f0_3f0`) with finite-`Q` Nelder-Mead polishing and `auto` ranking:

```sh
# Synthesize from a real RustSpice --sp-json (conjugate-matched by default)
rustschem match --from-sp pa.sp.json --sp-port 1 --z-load 50 --f0 28G \
  --topology auto --pdk ihp-sg13g2 --format json

# Synthesize directly from a rusteda.rf-sweep.v1 load-pull optimum
rustschem match --from-loadpull pa_lp.json --lp-metric pae --z-load 50 \
  --topology auto --pdk ihp-sg13g2 \
  --out-schem-edit imn_sch.json --out-layout-edit imn_lay.json
```

`RustSchem` also auto-injects 10 passive, DC-isolated ideal RF `.subckt` primitives (`balun_ideal`, `ideal_xfmr`, `ideal_xfmr_ct`, `coupler_90_ideal`, `wilkinson_ideal`, `dc_block`, `rf_choke`, `bias_tee`, `harmonic_tuner`, `coupler_ideal`) whenever referenced and not overridden by user `.include` cards.

### 2. Large-Signal RF & Adjoint Simulation (`RustSpice` & `RustSchem`)

```sh
# Single-tone HB + SOA + reverse-mode adjoint (1 shared LU factorization)
rustspice run pa.sp --threads 4 --hb-gmres-threshold 8000 \
  --soa-pdk ihp-sg13g2 \
  --hb-json pa_hb.json \
  --hb-adjoint-json pa_hb_adj.json \
  --hb-adjoint-peak Xq2.vce \
  --adjoint-params Vb1.dc,Rbal.r,Lc.l,Xq1.Nx

# Schematic-level RF / HB adjoints directly from .rschem
rustschem adjoint pa.rschem --target pae_pct --adjoint-params Vb1.dc,Lc.l --format json
rustschem adjoint pa.rschem --target nf_db   --adjoint-params Vb1.dc,Lc.l --format json
rustschem adjoint pa.rschem --target rollett_k --with-em --em-params L1=params.json --format json
```

Supported `rustschem adjoint --target` selectors cover DC node voltages (`v(out)`), S-parameters (`s21`, `db(s21)`, `s11_db`, `s(2,1)`), 2-port stability/gain/noise (`rollett_k`, `mu_1`, `mu_2`, `msg_db`, `mag_msg_db`, `gmax_db`, `nf_db`), 4-port mixed-mode (`sdd21`, `scc21`, `sdc21`, `scd21`), balun balance (`cmrr_db`, `imb_amp_db`, `imb_phase_deg`), and HB PA metrics (`pae_pct`, `pout_dbm`, `pin_delivered_dbm`, `gain_db`, `gt_db`, `gp_db`, `de_pct`, `pdc_w`, `am_pm_deg`, `imd3_dbc`, `oip3_dbm`, `iip3_dbm`, `max_dt_k`, `vce_pk`, `vds_pk`, and per-instance `vce_pk:<dev>`).

> **Note on `rf_ems:rf_port` large-signal drive:** Set `pwr_dbm` and `freq` (plus optional `phase` and `vdc`) on `rf_ems:rf_port` to emit `type=sine freq=... dbm=... phase=...` during `.hb` / `.pss` netlisting.

### 3. Paper & Ink RF Plotting (`rustschem plot`)

Five RF plot modes join the existing eight scientific and mixed-signal modes (all deterministic across SVG, PDF, and PNG in `paper-light` and `signal-forge-dark`, and also available in the `RustSchem` GUI Plot dock):

- `load_pull_smith` — 64×64 IDW marching-squares PAE/Pout contours, `Γ_opt` / `Z_opt` callout card, SOA markers.
- `stability_circles` — Pozar source/load stability circles with radius-scaled instability ticks.
- `dynamic_load_line` — 1-RF-cycle `I(V)` trajectory with SOA box and `V·I = P_d` hyperbola (pass leading-minus expressions such as `--expr "-i(Vcc)"` freely).
- `pa_power_sweep` — stacked `Pout`/`Gain`, `PAE`/`DE`, and `AM-PM` with automatic `IP1dB`, `OP1dB`, `Psat`, and `PAE_peak` markers.
- `polar` — polar magnitude/phase plot for S-parameters and harmonic phasors.

### 4. Unified Layout+EM Co-Simulation (`rusteda flow rf-extract`)

```sh
rusteda flow rf-extract \
  --schematic pa.rschem \
  --layout pa.rlayout \
  --partition partition.json \
  --output build/rf-extract
```

- **`per_block` mode**: solves each passive `EmRegion` independently in `RustEMS` (content-addressed SHA-256 cache), runs `RustRCX extract-gds --cut <cells...> --exclusion-marker-layer <noMetFiller>`, verifies 0 overlapping shapes and exact pin-name/order bijection against `cut_report.instances[].pins`, and emits `rf_extracted_freq.sp` (exact `Y` Touchstone bindings for `.sp`/`.hb`) and `rf_extracted_tran.sp` (DC-exact passive Vector-Fit `X` subcircuits for `.tran`/`.pss`).
- **`coupled_passive_network` mode**: calls `rustlayout em export-coupled-gds` to extract all selected passive regions jointly into a single `<TOP>_PASSIVE.gds` with `{reg_id}_{port_name}` ports and rewrites individual active-PEX `X...` stubs into a single `X_PASSIVE ... <TOP>_PASSIVE` instance to capture full IMN↔OMN magnetic coupling.
- Simulate the extracted view via `rustschem sim pa.rschem --config rf_extracted --rf-extract-dir build/rf-extract --include tb_harness.sp` (the sheet needs a `.sp`/`.tran` analysis, and `tb_harness.sp` declares `Vss`, `P*`, and `XTOP ... <TOP>` because `rf_extracted_freq.sp` only defines `.subckt`s and `.include active_pex*.sp`) or by choosing `rf_extracted` in the `RustSchem` GUI toolbar.

### 5. Differentiable Co-Optimization (`rusteda flow rf-opt`)

Runs bounded projected L-BFGS + Powell-Hestenes-Rockafellar augmented Lagrangian over continuous circuit and PCell parameters, supporting both an external `--input`/`--output` JSON oracle (`oracle_cmd`) and a built-in pure-Rust `native_spice` oracle that consumes `RustSpice` `--hb-adjoint-json` and `--sp-adjoint` directly, snaps accepted iterates to the `5 nm` DBU grid, optionally checks `rustlayout check --drc` per trial (`drc_guard`), and writes reviewable `base_rev`-guarded `rustschem.edit.v1` and `rustlayout.edit.v1` batches without mutating source files. *(Note: `rusteda flow` exposes `rf-extract` and `rf-opt`; load-pull and source-pull run directly via `rustspice run` `.loadpull`/`.sourcepull`, writing `rusteda.rf-sweep.v1` JSON for `rustschem plot` and `rustschem match --from-loadpull`.)*

## Engineering Caveats & Black-Box Referee Notes

- **MIM capacitors (`cap_cmim` / `cap_rfcmim`) stay in `RustRCX` + foundry `cornerCAP.lib`:** Sub-100 nm MIM dielectric full-wave EM extraction diverges significantly (`15.2 dB` vs AWS Palace 3D FEM); do not cut `cap_rfcmim` out for standalone `RustEMS` extraction.
- **Common-mode stability on differential neutralized PAs (PA-B):** Cross-coupled neutralization capacitors cancel `C_bc` differentially but *add* in common mode. Include center-tap RC common-mode dampers on both base and collector bias feeds and verify zero-RF transient stability alongside differential `K`.
- **HB GMRES threshold on multi-HBT / coupled-line decks:** Strongly compressed differential or 4-HBT Doherty decks with 5+ transmission lines or `nharm ≥ 11` can exceed the default `2000` real-unknown GMRES threshold where block-diagonal DC preconditioning stalls; pass `--hb-gmres-threshold 8000` (or `12000`) to use exact direct sparse LU.
- **SOA limits (`ihp-sg13g2.soa.toml`):** Built-in `vce_max`/`vce_error`/`vds_max`/`dt_max` limits are engineering screening thresholds (`npn13G2` `1.7 V` warn / `2.2 V` err; `npn13G2v` `3.7 V` warn / `4.5 V` err; `dt_max = 85 K`). Confirm against foundry reliability rules prior to tapeout.
- **PAE convention:** `RustSpice` reports IEEE operating `PAE = (P_out - P_in_delivered) / P_dc` alongside `pin_delivered_dbm` and `gt_db`/`gp_db`. When the input is matched (`|S11| ≤ -15 dB`), operating and transducer PAE agree closely; on unmatched testbenches compare against `P_in_delivered`.
- **Lossless DC loops in ideal SPICE decks:** `RustSpice` stamps `P` ports as `0 V` DC sources during `.sp` DC OP, so closed lossless `T`-line rings (such as a 4-line branch-line coupler) need a tiny series DC-breaker resistor (e.g. `1 mΩ`, already built into `coupler_90_ideal`). Ideal transformers/baluns (`balun_ideal`, `ideal_xfmr`, `ideal_xfmr_ct`) use a Tellegen two-gyrator cascade (`g = 0.02 S`, floating-`ref` invariant) so they stay lossless, reciprocal, and noiseless (`0.000043 dB` back-to-back NF, `-297 dB` `S11`) without noisy sense resistors.
- **Upstream IHP SG13G2 `+m=1` subcircuit parameter shadowing:** Older IHP Open-PDK snapshots (`sg13g2_hbt_mod.lib`; `0fb19305…`, `328118db…`, `e05636e2…`) declare `+m=1` inside a `.param` block inside `.subckt npn13G2`, not only on the `.subckt` header line, while passing `m=1` to the inner `Qnpn13G2` instance. This silently swallows SPICE instance multiplicity `m=N` in both `RustSpice` and `ngspice-47`. Both `rustschem-formats::pdk` and `flagship_pa_common/rf_pa_common.py` skip shadowing snapshots automatically. `rustschem-formats::pdk` also emits `RSCHEM_PDK_HBT_SHADOWS_M` when a shadowing snapshot is pinned explicitly, and discovers `mosvar.osdi`. All four flagship receipts record the non-shadowing `pdk_snapshot` `1c01d31c…`.
- **Unit-expanded HBT CDL:** a multi-finger `npn13G2v rf=1` instance is written to CDL as `m` parallel 4-terminal (`C B E BN`) `rf=1` tiles, each carrying `m=nx`. This matches what `RustRCX`/`RustLVS` extract from the tiled layout.
- **`rf_ems:tline` is omitted from CDL:** ideal schematic transmission lines have no layout device. LVS therefore checks the active core, and the EM blocks are bound through `em_block`/`cdl_master`.
- **`RustRCX --cut` needs TEXT pin labels:** each cut master needs `add_pin` with `purpose: 2` on its terminals. Each EM region must use a distinct master, with `region.id` equal to the instance name and `cdl_master` equal to the master cell. `rf-extract` runs `RustRCX --mode devices --cut` together with an `em_blackbox.cdl`. Pass absolute paths to `rusteda flow rf-extract`, because its child tools run in other working directories. The PA-D layout uses one `d_out=110 µm` master for both `Lcm` and `Lcp`, so its Stage-5 coupon gives `Lcp` `d_out=112 µm` to get a distinct cut master.
- **RustSpice testbenches of `rf_extracted_*.sp`** must declare `Vss VSS 0 dc 0` and `.global VSS`, and take the port order from the `.subckt <TOP>` line of `active_pex(_coupled).sp`. A Touchstone `Y` block holds `Y(f_max)` above its last frequency: for PA-C, HB harmonics 4–9 above 84 GHz see the 84 GHz value. The Vector-Fit macro used by `.tran`/`.pss` extrapolates its rational fit instead.
- **PCell grids and Jacobians (Wave 2B+4B):**
  - `rf-opt` snaps circuit iterates to 5 nm, but the inductor/xfmr generators snap `d_out`/`d_in` to **20 nm**. Stage-6 `d_out` proposals are therefore rounded to `0.02 µm`.
  - On `xfmr_stacked`, `w_p` uses `semi_analytic_perturb` (20 dbu) and `w_s` uses a backward scene pair; PA-B's 4-port transformer Jacobian was checked on `d_out` via a backward 20 nm scene pair (`140.00 → 139.98 µm`, independent FD `3.40e-5`).
  - The built-in `scene_pair` FD (`≤ 1e-11`) differences the same two scenes the Jacobian is built from. It confirms the chaining, not the physics. The flagship scripts therefore also run an independent direct-solve FD (`rustems solve` on each ±δ scene) and require `rel_err ≤ 1e-4` (with PA-A's 58 µm starting point also matching full-PA central FD to `≤ 4.08e-6` across all 5 metrics).
- **AWS Palace `metal_mode="3d"` (hollow SIBC) under-predicts series R by 22–27%** on `ind_1turn_oct` (`−24.85 / −26.61 / −22.00%` at 10/28/46 GHz) compared with `3d-solid` order 2. Only `3d-solid` O2 points are used as references for spiral/coupled inductors (the large-ground-plane `cpw_50ohm_tm2` and `xfmr_1to1_balun` baselines remain hollow `3d` O2).
  - Against `3d-solid` O2 at 28 GHz, `RustEMS` PEEC on `ind_1turn_oct` reads `R −10.58%` and `Q +12.06%`, with L within `+0.21%`.
  - Stage 4 does not re-run Palace. It reuses the reports and records them as skipped when they are absent.
- **Single-frequency PEEC of long lines can be non-passive:**
  - The unsegmented 1200 µm PA-D CPW solved alone at 28 GHz gives `max σ = 1.087` (`rustems solve` exits 1).
  - The same line solved broadband (7–84 GHz) is passive in PEEC (`0.9947`) and in full-wave (`0.9947`; `0.984` single-point).
  - The 300 µm sections (`0.9994`) and their `rustems stitch` cascade (`0.9975`) are passive.
  - PA-C's Stage-4 PEEC sweeps use 2–84 GHz with 42 points (on a 24-point grid the short GCPW stub fails the `RustEMS` causality invariant). PA-A and PA-B use 1–60 GHz 60-point PEEC sweeps for broadband VF plus explicit DC/28/56/84 GHz harmonic points for direct-`Y` HB.
- **PA-A/PA-B spiral PEEC vs full-wave divergence & 112 GHz non-passivity:** on compact placed spiral PCells at 28 GHz, PEEC and full-wave diverge substantially (`PA-A` `Lim` 55 µm: `S21 −0.50 dB` PEEC vs `−3.25 dB` FW, `max |ΔS| = 0.556`; `PA-B` `Lct_bias`: `−4.32 dB` vs `−7.61 dB`, `max |ΔS| = 0.749`), whereas `PA-A`'s `150 µm` CPW (`Lom`) agrees to `max |ΔS| = 0.0022`. At 112 GHz (4th harmonic), PEEC is slightly non-passive on spirals (`max σ = 1.0050` for `Lim`, `1.0113` for `Lct_bias`), so direct-`Y` HB/adjoint uses DC + 3 harmonics (28/56/84 GHz) while 9- and 11-harmonic HB and two-tone sweeps use passive VF rational fits (fitted 1–60 GHz, extrapolated above 60 GHz).
- **3-port CT pin-order mismatch in `rf-extract` (PA-B):** `RustRCX --cut` emits `(CT, P1, P2)` alphabetically while the EM contract uses `(P1, P2, CT)`. PA-B's Stage-5 coupon therefore pairs an adjacent 2-port inductor (`Ladj`) with the 4-port stacked winding instead of the 3-port CT (the standalone `Lct_bias` model is still extracted in Stage 4 and substituted into PA-B's circuit deck).
- **Stage-5 coupon scope & Stage-4/5 inductance delta:** Stage-5 `rf-extract` validates cut-cell PEX + EM stitching on dedicated adjacent-passive coupons (not full-chip routed PEX/LVS). PA-C and PA-D also show a `2.6–3.6%` 28 GHz inductance shift between single-point/Stage-5 and broadband Stage-4 sweeps (`Lc 169.1` vs `175.2 pH`, `Lcm 411.1` vs `422.0 pH`); the cause was not isolated in Wave 5.
- **PA-A & PA-B post-EM design limits:** `PA-A` post-EM achieves `21.04%` PAE and `−7.16 dB` `S22` at `−3 dBm` (below the illustrative `30%` / `−10 dB` targets). `PA-B` exceeds the `2.2 V` static `npn13G2` `Vce` error threshold at `0 dBm` (`~2.97 V` 3-harm / `~2.99 V` 11-harm; 14 drive-sweep and 71 load-pull SOA errors; highest error-free sampled output `12.18 dBm` at `−6 dBm`), and retains ideal Tellegen baluns + CM dampers while substituting `YLct_bias`.
- **PA-C SOA:** the sweep logs 5 SOA errors, all at high drive above +4 dBm (`vce_pk` up to `4.87 V` against the `4.5 V` `npn13G2v` error limit). The highest error-free output is `14.16 dBm`. The `15.16 dBm` Psat is a sampled estimate, not a rating.
- **PA-C GCPW harmonic stubs are not yet trap-equivalent:**
  - As laid out, `STUB_2F0` has its minimum `|S21|` at 2 GHz (`−25.6 dB`, a near-DC short) rather than at 56 GHz.
  - `STUB_3F0` has no in-band notch: its minimum is `−1.23 dB`, at 84 GHz.
  - The post-EM deck therefore keeps the ideal L–C traps and replaces only `Lc` and `Lom` with extracted blocks.
- **PA-D broadside `coupler_90` is a ~12 dB coupler at 28 GHz, not a 3 dB hybrid:** `S21 −0.60 dB`, `S31 −12.07 dB`, quadrature `−86.9°`. The post-EM deck keeps the ideal hybrid and the ideal 60 Ω inverter, and replaces only `Lcm`/`Lcp`. PA-D's Stage-6 bias optimum is box-limited (all three biases end on bounds) and retains 1 post-EM SOA error.

## Verification Snapshot (G1–G8)

*Note: All objectives G1–G8 are verified below. All four 28 GHz IHP SG13G2 flagship PAs have completed all six stages (`stages_pending: []`) with `--require-referees`.*

| Check | Result |
| --- | --- |
| Phase 0 (G1) B1–B12 + KLayout 0.30.13 HV DRC | **10/10 PASS**, 0 DRC violations |
| Phase 1 (G2) 18 RF PCell families + RF routing + SDL (`RustLayout`) | **83/83 PASS**: 0 RustDRC, 0 KLayout 0.30.13 DRC; `160 passed, 0 failed, 1 ignored` at Phase 1. The 11-PCell combined sheet (incl. `npn13G2v rf=1`) has 0 RustDRC / 0 KLayout violations |
| Workspace test suites (LLVM `rustc 1.100.0` `--release`, passed / failed / ignored) | `RustLayout` **180/0/1** · `RustSchem` **317/0/0** (+ headless **59/0/0**) · `RustSpice` **491/0/17** · `RustRCX` **99/0/5** · `RustEMS` **81/0/1** · `apps` (`rusteda-flow` + `rusteda-rf-contract`) **102/0/2** · `rusteda-cli` **33/0/2** (**1,270/0/26** across the 6 workspaces + 33 `rusteda-cli` + 59 headless `rustschem-cli`) |
| Wave 5 coupled gate: G3 `em solve`/overlay/`export-ports`/`export-coupled-gds`, G6 coupled, G7 PCell Jacobian | **9/9 PASS** (`coupled_receipt.json`): 6 overlay frames; an active `Q1` export fails closed (exit 2); coupled `\|S31\|` `−36.66 dB` vs per-block 0; freq vs VF `1.29e-3`; pin-swap negative control exits 1; independent direct-solve FD `9.26e-7`–`7.05e-6` |
| AWS Palace **3d-solid O2** vs RustEMS PEEC @ 28 GHz | `ind_1turn_oct` (Palace `0.2424 nH`, `2.046 Ω`, `Q 20.84`): `ΔL +0.21%`, `ΔR −10.58%`, `ΔQ +12.06%` · `spiral_plus_feedline_tm2`: `ΔIL +0.0071 dB`, `ΔL +0.81%`, `ΔQ +7.23%` (meets all 3 G8 targets) · `coupled_2spiral`: `S31 −45.04 dB`, PEEC `ΔIL +0.006 dB`, `ΔL +1.08%`, `ΔQ +10.22%`, `ΔS31 +0.25 dB` / `−1.24°` (`FW ΔR −3.35%`, `ΔS31 +0.057 dB`) |
| AWS Palace hollow `metal_mode="3d"` O2 vs RustEMS (`ind_1turn_oct` @ 28 GHz) | `0.0327 dB` (`+0.357% L`). This reference under-predicts R by 22–27%, so use the `3d-solid` row for loss and Q |
| AWS Palace hollow `3d` vs RustEMS (`cpw_50ohm_tm2` @ 40 GHz) | `0.0386 dB` PEEC / `0.0591 dB` FW |
| AWS Palace hollow `3d` vs RustEMS (`xfmr_1to1_balun` @ 28 GHz) | `ΔSdd21 −0.0508 dB` FW (`CMRR 42.11` vs `41.37 dB`) · `−0.1538 dB` PEEC (`CMRR 43.16` vs `41.37 dB`) |
| Phase 3 (G4) HB 1/2-tone, PSS, 275-pt load-pull, SOA | **7/7 PASS**, 2-tone HB `102.91×` speedup vs `.tran`, `275/275` load-pull in `1.467 s` |
| 4 flagship PAs vs `ngspice-47` `.tran` (zero-RF + RF) | Schematic: PA-A `ΔPout 0.019 dB` @ −3 dBm, PA-B `0.012 dB` @ 0 dBm (`ΔdT 0.016 K`), PA-C `0.047 dB` @ +4 dBm, PA-D `0.0056 dB` @ 0 dBm. Post-EM VF: PA-A `0.00958 dB` (full PA, re-centered), PA-B `0.00675 dB` (full PA, re-centered), PA-C `0.00029 dB` (`Lc` macro), PA-D `0.00056 dB` (`Lcm` macro). All zero-RF runs are stable |
| Phase 4 (G5) `rustschem-rf-synth`, 78 symbols, 93 expr fns, 5 RF plots | **PASS** (100/100 random `(Z_s, Z_L)` `≤ −80 dB` lossless / `≤ −25 dB` finite-Q; 13 plot modes, byte-identical SVG/PDF/PNG, max expr scaled err `8.43e-15`) |
| Phase 5 (G6 `per_block` live 6-engine `rf-extract`) | **4/4 PASS** (cold `770.3 ms`, warm `286.4 ms`, `overlapping_shapes=0`, `lvs_clean=true`, `max |ΔS|=0.001178`, swap negative control exit `1`) |
| Phase 6 (G7 EM shape adjoint + `scene_pair`) | **PASS** (octagon 28 GHz `18.76% → 4.46e-11`, segmented 196 GHz `12.69% → 2.02e-10`, octrect 167.9 GHz `84.22% → 1.30e-10`, simultaneous `scene_pair` `4.83e-11`, 3 nominal LU factors for 0/1/3 params; chained `RustEMS → RustSpice` octagon `S21` `2.95e-8`, `PAE` `6.53e-8`, 96/96 pairs `≤ 5.65e-5`) |
| Phase 6 (G7 circuit adjoints `--sp-adjoint` / `--hb-adjoint`) | **PASS** (969 non-invariant FD pairs `≤ 7.22e-6`; LU vs GMRES `6.80e-10`; 20 params = 1 LU factor; PA-A `m=8` `Xq1.Nx` `4.39e-8` after parallel-copy filter fix) |
| Phase 7 (G7 flagship PCell Jacobians & chained adjoint, post-EM) | **PA-A** chained full-PA `RustLayout → RustEMS → RustSpice` `d_out` FD: 5/5 metrics `2.45e-9`–`4.08e-6` @ 58 µm (`4.15e-4`–`7.19e-4` @ 55 µm, 10/10 signs match); **PA-B** 4-port `xfmr_stacked` backward 20 nm scene pair independent FD `3.40e-5`; **PA-C** `Lom` worst independent FD `8.61e-6`; **PA-D** `Lcm` `1.10e-5`. All guarded `set_pcell_params` dry runs leave `.rlayout` unchanged; stale `--base-rev` exits 2 |
| Phase 7 (G8) four 28 GHz flagships × 6 stages | **4/4 PASS — 6/6 stages each** (`stages_pending: []`; `--require-referees` exits 0: PA-A `145.9 s`, PA-B `105.0 s`, PA-C `129.3 s`, PA-D `62.2 s`) |

## 4-Flagship 28 GHz PA Summary

The four flagships use IHP SG13G2 HBTs (PA-A: `npn13G2` + `npn13G2v` cascode; PA-B: `npn13G2` differential pair; PA-C: `npn13G2v`; PA-D: `npn13G2` + `npn13G2v` cascode) and PDK snapshot `1c01d31c…`. Every number below comes from the flagship receipts under `.work/rustschem-gates/phase7-rfpa/<flagship>/`. Each receipt is rebuilt by running `examples/flagship_pa_*/run_pa_*.py --require-referees`.

| Stage | PA-A cascode | PA-B differential neutralized | PA-C Class-F | PA-D symmetric Doherty |
| --- | --- | --- | --- | --- |
| 1. Capture & ERC | 0 errors / 0 warnings | 0 / 0 | 0 / 0 | 0 / 0 |
| 2. Small signal @ 28 GHz | `S21 15.09 dB`, `S11 −15.47 dB`, `K 1.194` (min `K 0.535` @ 16.5 GHz in 1–60 GHz), `NF 3.62 dB` | `S21 19.80 dB`, `S11 −16.05 dB`, `K 1.514`, `NF 3.40 dB` | `S21 −9.46 dB` (low-bias Class-F, gain expands with drive), `K 1.168` (min `1.162`, 1–90 GHz) | `S21 6.81 dB`, `S11 −13.00 dB`, `K 13.6` (min `5.68`, 1–60 GHz) |
| 2. Large signal (HB) | `Psat 16.05 dBm`, `OP1dB 15.70 dBm`, `PAE_peak 24.90%` (50 Ω sweep; `25.11%` load-pull `Γ_opt` @ −3 dBm); load-pull 37/37; `OIP3 14.22 dBm`; ngspice `ΔPout 0.019 dB` | `Psat 19.80 dBm`, `OP1dB 17.68 dBm`, `PAE_peak 52.92%`; load-pull 37/37; `OIP3 29.68 dBm`; ngspice `ΔPout 0.012 dB` | `Psat 15.16 dBm` (sampled), `PAE_peak 27.73%`, error-free max `14.16 dBm` (5 SOA errors above +4 dBm); PSS vs HB `≤ 0.020 pp`; ngspice `ΔPout 0.047 dB` | `Psat 16.66 dBm`, `PAE_peak 25.38%`, `PAE @ 6 dB OBO 25.31%` (`+7.53 pp` over Class-AB); ngspice `ΔPout 0.0056 dB` |
| 3. Layout, DRC, LVS | `1083 × 405 µm`, 16 instances, 12 RF passives, 0 RustDRC / 0 KLayout, LVS 16/16 devices | `1237 × 486 µm`, 19 instances, 14 RF passives, 0 / 0, LVS 8/8 | `1164 × 738 µm`, 16 instances, 14 RF passives, 0 / 0, LVS 4/4 | `2455 × 631 µm`, 24 instances, 19 RF passives, 0 / 0, LVS 16/16 |
| 4. RustEMS + Palace | `Lim`/`Lc` (55 µm): PEEC `S21 −0.50 dB`, VF `−61.58 dB`, 9 frames (FW `−3.25 dB`, `max \|ΔS\| 0.556`); `Lom` (150 µm CPW): `−0.11 dB`, VF `−66.69 dB`, 6 frames (FW `−0.09 dB`, `max \|ΔS\| 0.0022`) | `Lct_bias` (3-port): `−4.32 dB`, VF `−64.12 dB`, 4 frames (FW `−7.61 dB`); stacked winding (4-port, 140 µm): `−4.52 dB`, VF `−64.31 dB`, 8 frames; `ihp_xfmr_1to1_balun` FW AFS: VF **`−73.83 dB`**, DC leakage **`1.86e-17 A/V`** | STUB_2F0, STUB_3F0, Lc, Lom: all passive (`σ ≤ 0.99996`), reciprocal, VF `≤ −61.3 dB`; `Lc 175.2 pH`, `Q 13.1`; `Lom 263.4 pH`; 9 overlay frames each | Hyb `S21 −0.60 / S31 −12.07 dB`; `Lcm 422.0 pH`, `Q 21.9`; stitched 4 × 300 µm `−1.354 dB ∠−79.49°` vs full-wave 1200 µm `−1.312 dB ∠−79.86°` |
| 5. `rf-extract` + post-EM sim | 128 excluded shapes, 0 overlap, LVS clean; coupled `\|S31\| 0.01458` (per-block 0, VF `0.01410`); `rustschem sim --config rf_extracted` `max \|ΔS\| 0.0`. Post-EM nominal @ −3 dBm: `S21 12.33 dB`, `K 2.724`, `Pout 12.67 dBm`, `PAE 19.78%` (0 SOA errors in 17/17 sweep, 37/37 LP); ngspice VF `ΔPout 0.0121 dB` (nom) / `0.00958 dB` (opt) | 277 excluded shapes, 0 overlap, LVS clean; coupled `\|S31\| 0.00734` (per-block 0, VF `0.00728`); `rustschem sim` `max \|ΔS\| 0.0`. Post-EM nominal @ 0 dBm: `S21 18.92 dB`, `S12 −36.19 dB`, `K 2.137`, `Pout 17.85 dBm`, `PAE 38.88%` (14 sweep / 71 LP SOA errors; `Vce` `~2.97 V` > 2.2 V); ngspice VF `ΔPout 0.0207 dB` (nom) / `0.00675 dB` (opt) | 129 excluded shapes, 0 overlap, LVS clean; coupled `\|S31\| −38.90 dB` (per-block 0); post-EM `S21 −10.49 dB`. At +4 dBm, `Pout 13.86 → 12.07 dBm` and `PAE 26.99 → 21.80%`. At 0 dBm, `11.89 → 1.95 dBm`: gain-expansion knee, reproduced by lumped EM-equivalent. HB vs PSS `ΔPAE 0.030 pp`; ngspice VF `ΔPout 0.0003 dB` | 148 excluded shapes, 0 overlap, LVS clean; coupled `\|S31\| −37.90 dB`; post-EM `S21 5.95 dB`, `Psat 16.11 dBm`, `PAE_peak 21.65%`, `PAE @ 6 dB OBO 21.54%` (`−3.77 pp`); ngspice VF `ΔPout 0.0006 dB` |
| 6. Post-EM `rf-opt` + PCell Jacobian | Live `oracle_cmd` chained adjoint: 23 evals, **23/23 DRC guard pass**, `max_violation 0`. `S21 11.90 → 15.43 dB`, `S11 −10.01 → −14.76 dB`, `K 2.77 → 1.934`, `Pout 12.24 → 13.28 dBm`, `PAE 19.05 → 21.04%`. `d_out 58 → 55.16 µm` (dry run); full-PA FD `2.45e-9`–`4.08e-6` @ 58 µm | `native_spice` w/ `YLct_bias`: 51 evals, `max_violation 0`. `S21 18.25 → 23.50 dB`, `S11 −15.06 → −12.06 dB`, `S12 −22.25 → −32.31 dB`, `K 0.884 → 1.200`, `Pout 17.30 → 18.52 dBm`, `PAE 35.23 → 47.79%`. Separate 4-port `xfmr_stacked` FD `3.40e-5` (`140.00 → 139.98 µm`, dry run) | 101 evaluations, `max_violation 4.6e-4`. At +4 dBm, `S11 −1.00 → −10.10 dB`, `Pout 12.07 → 11.38 dBm`, `PAE 21.80 → 21.12%`, `Vce_pk 4.02 → 3.90 V`. `Lom` FD `8.61e-6`; `d_out 75 → 74.84 µm` (dry run) | 5 evaluations, `max_violation 0`; all three biases end on box bounds. `PAE @ 6 dB OBO 21.54 → 22.25%`, `Psat 16.33 dBm`. `Lcm` FD `1.10e-5`; `d_out 110 → 106.88 µm` (dry run) |

<table>
  <tr>
    <td align="center"><img src="assets/pa_a_load_pull.png" alt="PA-A cascode load-pull Smith chart at 28 GHz" width="420"><br><sub>PA-A cascode (Stage 2 schematic): load-pull PAE/Pout contours</sub></td>
    <td align="center"><img src="assets/pa_b_power_sweep.png" alt="PA-B differential neutralized PA power sweep" width="420"><br><sub>PA-B differential neutralized (Stage 2 schematic): power sweep</sub></td>
  </tr>
  <tr>
    <td align="center"><img src="assets/pa_c_load_line.png" alt="PA-C Class-F dynamic load line at +4 dBm" width="420"><br><sub>PA-C Class-F (Stage 2 schematic): dynamic load line at +4 dBm</sub></td>
    <td align="center"><img src="assets/pa_d_power_sweep.png" alt="PA-D Doherty power sweep" width="420"><br><sub>PA-D Doherty (Stage 2 schematic): power sweep</sub></td>
  </tr>
</table>
