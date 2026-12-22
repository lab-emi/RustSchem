# Benchmarks: Apple M6 quiet-host campaign

Every number on this page comes from one run of
`benchmarks/run_campaign.py` on a single Apple M6 Mac. The run is recorded in
[`benchmarks/receipt.json`](benchmarks/receipt.json) (schema
`rustschem.benchmark-receipt.v1`, 29 KiB). Nothing is copied from earlier phase receipts.
Re-running the script regenerates the receipt on your own host. Your numbers will differ from
these.

!!! note "Compute column"
    Each stage is tagged from the `device.gpu_used` field of the `rusteda.v1` envelope that the
    measured command printed. **Only `rustschem bench` uses the GPU (Apple M6 Metal).** Every
    other stage, including CLI startup, netlisting, SVG/PDF/4K PNG rendering, plotting, the
    10M-point mipmap, the Tuner, ERC, auto-layout and the simulator comparisons, runs on the CPU
    with **0% GPU**.

## Host and toolchain

| Item | Value |
| --- | --- |
| CPU | Apple M6: 12 cores (2 Super + 4 Performance + 6 Efficiency), 32 GiB unified memory |
| OS | macOS 27.3 (26C62), arm64 |
| GPU (bench only) | Apple M6, `wgpu` Metal backend |
| Rust | Pinned LLVM `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`; `rust-toolchain.toml` pins `1.100.0` |
| Timed binary | `rustschem 0.1.0`, LLVM `cargo build --release` (opt-level 3, thin LTO, `codegen-units = 1`), 25,178,664 bytes, sha256 `52e37922…9cd94` |
| Companion engines | `rustspice 0.1.0` and `rustems 0.1.0`, both from `.work/target/<Module>/release` (built with `RustEDA-Common` lazy GPU probing) |
| Black-box references | `ngspice-47`; `qucs-s` `qucs s26.1.1 (b88d6fe)`; **`xschem`: not installed on this host** |
| Campaign | 2026-12-22, 0 compiler processes running at start |

## Methodology

- **Statistic.** Each timed cell runs **7 times**. The tables report the **median process wall
  time**, measured with `time.perf_counter_ns` around `subprocess.run`. It covers fork, exec,
  dynamic loading, the work itself and exit. Min, max and nearest-rank p95 are in the receipt.
- **Internal time.** Values in parentheses are the median `wall_ms` that `--timing` reports
  inside the process. That is the work alone, without process start-up.
- **Cold start.** `first_invocation_ms` is the first execution of the binary in the campaign.
  The OS file cache is not purged, because that needs root. It is therefore a warm-cache first
  run, not a cold run after reboot.
- **Isolation.**
  - `XDG_CONFIG_HOME` points to a throwaway directory, so no user TOML simulator plugins load.
  - All outputs go to a temporary directory.
  - The receipt is scrubbed. The script refuses to write it if any local absolute path
    remains.
- **Quiet host.** No compiler or other benchmark ran during the campaign. Background desktop
  applications were not stopped. The recorded load average includes the campaign's own
  processes: the GPU bench and the library test binaries.
- **Library benchmarks.**
  - The 10M-point mipmap and the Interactive Tuner loop are `#[test]` functions in the crates.
  - The script builds them with `cargo test --release --no-run` and runs each binary directly
    three times with `--exact --nocapture`, then parses the figures the test prints.
  - Every printed figure is also asserted by the test itself.

## 1. CLI startup (CPU, 0% GPU)

| Command | Median ms | Min ms | p95 ms | First invocation ms |
| --- | ---: | ---: | ---: | ---: |
| `rustschem --version` | 3.87 | 3.57 | 4.73 | 4.73 |
| `rustschem inspect fixtures/canonical/diff_amp.rschem --format json` | 4.21 | 3.98 | 4.75 | 4.75 |

These are times for the headless CLI process. The GUI workbench's time to its first interactive
frame is **not** measured by this campaign.

## 2. Headless multi-dialect netlist export (CPU, 0% GPU)

`rustschem netlist <sheet> --dialect <d> --out <file>`. Each cell shows the median process ms,
with the in-process `wall_ms` in parentheses.

| Sheet | `rustspice` | `ngspice` | `cdl` | `spectre` | `verilog` | Devices |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `diff_amp` | 8.71 (4.32) | 8.91 (4.46) | 8.02 (4.34) | 9.07 (4.49) | 8.99 (4.35) | 12 |
| `folded_cascode_ota` | 8.97 (4.54) | 8.99 (4.59) | 8.90 (4.34) | 8.75 (4.27) | 8.89 (4.53) | 22 |
| `lna_28ghz_em` | 8.95 (4.36) | 8.87 (4.56) | 8.90 (4.49) | 8.94 (4.62) | 8.85 (4.53) | 13 |
| `ring_osc` | 8.87 (4.49) | 8.95 (4.66) | 8.94 (4.54) | 9.07 (4.48) | 8.93 (4.58) | 9 |

- All 20 cells were **byte-identical across their 7 runs**: the output SHA-256 was stable, and it
  matched the `sha256` field of the envelope.
- The median of the 20 medians is **8.92 ms**; the slowest cell's median is **9.07 ms**.
- The `rustspice`, `ngspice` and `spectre` netlists of `lna_28ghz_em` carry the
  `RSCHEM_EM_NOMINAL` diagnostic. Without `--with-em`, the three EM-backed spirals are netlisted
  as nominal placeholders and are not silently dropped.

## 3. Headless publication rendering (CPU, 0% GPU)

`rustschem render <sheet> --out <file> --device cpu`, Paper & Ink light theme. SVG and PDF use the
default 2400×1600 logical viewport. PNG is 3840×2160 (4K), rendered by the Rayon CPU anti-aliased
rasteriser.

| Sheet | Output | Median ms | p95 ms | In-process ms | Bytes | Byte-identical ×7 |
| --- | --- | ---: | ---: | ---: | ---: | :---: |
| `diff_amp` | Vector SVG | 5.28 | 5.77 | 1.25 | 255,686 | yes |
| `diff_amp` | Vector PDF | 4.98 | 5.66 | 1.44 | 605,740 | yes |
| `diff_amp` | 4K PNG | 10.82 | 11.10 | 6.41 | 912,353 | yes |
| `lna_28ghz_em` | Vector SVG | 4.53 | 5.32 | 1.10 | 279,797 | yes |
| `lna_28ghz_em` | Vector PDF | 4.73 | 4.98 | 1.37 | 649,099 | yes |
| `lna_28ghz_em` | 4K PNG | 10.59 | 15.74 | 6.43 | 955,512 | yes |

North-star goal G3 targets a headless CPU render under 40 ms. A 4K PNG takes about 10.8 ms
end to end.

## 4. Multi-scale Retina frame benchmark (Apple M6 Metal GPU)

The command was
`rustschem bench --devices 100,1000,10000,25000 --frames 600 --width 3024 --height 1964`.
The envelope reported `device.selected = "gpu"` and `gpu_used = true`, with adapter `Apple M6`
and backend `Metal`.

| Leaf devices | Instances | GPU primitives | CPU build ms | Upload ms | P50 ms | P95 ms | Mean ms | FPS at P50 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 103 | 8,110 | 3.9 | 0.39 | 0.343 | 0.814 | 0.467 | 2,913 |
| 1,000 | 1,009 | 87,559 | 46.8 | 0.88 | 0.516 | 0.577 | 0.528 | 1,940 |
| 10,000 | 10,027 | 960,835 | 537.9 | 10.43 | 0.683 | 0.739 | 0.709 | 1,463 |
| 25,000 | 25,043 | 2,487,679 | 1,406.3 | 30.30 | 1.304 | 2.358 | 1.524 | 767 |

How the benchmark is built:

- **Sheets.** Each generated sheet is a hierarchy of 8-device OTA cells with one block per row.
- **Frames.** Each of the 600 frames applies a scripted pan and zoom, then times `draw` plus a
  blocking `device.poll(Wait)`.
- **Percentiles.** P50 and P95 are nearest-rank, and there are no warm-up frames.
- **Build and upload.** *CPU build ms* is the one-off construction of the display list on the
  CPU. *Upload ms* is the one-off upload to GPU buffers.
- **Gates.** Goal G2 requires P50 ≤ 4.0 ms at 1k devices and P50 ≤ 8.3 ms at 25k devices. The
  measured values are 0.516 ms and 1.304 ms.

## 5. Scientific plotter and 10M-point waveform (CPU, 0% GPU)

### 5.1 `rustschem plot` from real engine datasets

Every figure is 1200×720 and uses the Paper & Ink theme.

- **Bode.** The input is a RustSpice `.raw` of an RC low-pass (R = 1 kΩ, C = 1 nF,
  200 points per decade) simulated by `rustschem sim` during the campaign.
- **Smith chart.** The input is RustEMS's `examples/ihp_28ghz_lna_rsi/evolved/L_b.s2p`, plotting
  S11 and S22 with 21 points per trace.

| Plot | Output | Median ms | p95 ms | In-process ms | Bytes |
| --- | --- | ---: | ---: | ---: | ---: |
| Bode (RustSpice) | SVG | 3.84 | 4.33 | 0.42 | 49,692 |
| Bode (RustSpice) | PDF | 3.62 | 3.86 | 0.42 | 82,243 |
| Bode (RustSpice) | PNG | 10.22 | 10.68 | 6.70 | 56,167 |
| Smith (RustEMS `L_b`) | SVG | 3.73 | 4.44 | 0.41 | 81,310 |
| Smith (RustEMS `L_b`) | PDF | 3.72 | 4.11 | 0.36 | 114,759 |
| Smith (RustEMS `L_b`) | PNG | 17.23 | 17.78 | 13.77 | 220,146 |

The automatic Bode annotation reported a **−3 dB bandwidth of 159,158.778 Hz**. The analytic pole
1/(2πRC) is 159,154.943 Hz, a relative error of **2.41 × 10⁻⁵**. The reported DC gain was
−0.000171 dB.

### 5.2 10,000,000-point min/max mipmap

The source is `crates/rustschem-render/tests/phase6_plot_engine.rs`, test
`ten_million_point_waveform_first_frame_and_120fps_zoom`. It ran 3 times; the table shows the
median.

| Metric | Value | Gate |
| --- | ---: | ---: |
| Points | 10,000,000 (64 injected ±50 spikes) | — |
| Mipmap build | 18.87 ms | < 90 ms (asserted) |
| First frame (build + 1200-column query + full SVG) | **19.09 ms** | < 100 ms |
| Zoom/pan frame (query + SVG), median of 200 random frames | **0.173 ms (5,779 FPS)** | ≥ 120 FPS |
| Spike preservation | every injected spike present in every frame (asserted) | 100% |

## 6. Interactive Tuner 20-step loop (CPU, 0% GPU, real RustSpice)

| Path | P50 ms | P95 ms | Notes |
| --- | ---: | ---: | --- |
| Library `TunerSession::run_sync_step` (param edit → netlist → RustSpice OP → raw parse) | **7.94** | 9.02 | Median of 3 invocations of `phase5_state_tuner.rs::interactive_tuner_20_step_latency_under_50ms_and_cancel`. Gate P50 < 50 ms |
| Async UI submit / retrigger-and-cancel submit | 0.113 / 0.064 | — | Time for the UI thread to hand a run to the worker |
| CLI: 20 sequential `rustschem sim divider.rschem --param R2.r=… --analysis op` processes | **16.88** | 19.85 | Includes process spawn of `rustschem` and `rustspice` (cut from 39.7 ms after lazy GPU probing). The worst \|V(out) − analytic\| was 2.2 × 10⁻¹⁶ V |

## 7. Agent loop: ERC and auto-layout (CPU, 0% GPU)

| Command | Median ms | p95 ms | In-process ms | ERC errors |
| --- | ---: | ---: | ---: | ---: |
| `erc diff_amp` | 4.54 | 5.16 | 0.35 | 0 |
| `erc folded_cascode_ota` | 4.21 | 5.08 | 0.38 | 0 |
| `erc bandgap` | 4.37 | 6.90 | 0.34 | 0 |
| `erc ring_osc` | 4.29 | 4.50 | 0.29 | 0 |
| `erc lna_28ghz_em` | 3.90 | 4.45 | 0.30 | 0 |
| `auto-layout diff_amp` (Razavi placement + A* routing) | 9.13 | 10.05 | 5.11 | — |
| `auto-layout folded_cascode_ota` | 10.03 | 11.09 | 5.77 | — |

Goal G3 targets auto-layout under 30 ms.

## 8. Same-host black-box comparison

### 8.1 vs `ngspice-47` (CPU, 0% GPU)

The test circuit is the RC low-pass (R = 1 kΩ, C = 1 nF, 100 kHz sine) with three analyses:
`.op`, `.ac dec 200 1k 100meg` (1,001 points) and `.tran 10n 40u`. RustSpice produced 4,001
transient points and ngspice produced 4,008. The four rows were interleaved for 7 iterations.

| Path | Median ms | Min ms | p95 ms |
| --- | ---: | ---: | ---: |
| `rustschem sim --backend rustspice` | **16.54** | 15.20 | 18.52 |
| `rustschem sim --backend ngspice` (black-box TOML manifest) | 24.48 | 23.33 | 25.47 |
| Direct `ngspice -b -r out.raw deck.sp` | 13.12 | 12.96 | 15.91 |
| Direct `rustspice run deck.sp --raw out.raw` | **4.84** | 4.65 | 5.04 |

!!! note "Effect of lazy GPU probing (2026-12-22)"
    Earlier builds probed Metal eagerly during process startup (~23 ms), making direct `rustspice`
    slower than `ngspice-47` on this tiny RC deck (`27.46` vs `15.87 ms`). With lazy GPU probing
    in `RustEDA-Common`, **direct RustSpice is now 2.71× faster than `ngspice-47`** (`4.84` vs
    `13.12 ms`), and **`rustschem sim --backend rustspice` is 1.48× faster** than `--backend ngspice`
    (`16.54` vs `24.48 ms`). RustSchem's orchestration overhead is ~11.7 ms (RustSpice) and ~11.4 ms
    (ngspice) for netlisting, process spawn, and rawfile parsing.

The raw files from the two backends were compared point by point:

| Quantity | Max relative error | Tolerance |
| --- | ---: | ---: |
| `.op` v(in), v(out) | 0 | 1 × 10⁻⁴ |
| `.ac` frequency grid | 6.2 × 10⁻¹⁵ | 1 × 10⁻⁴ |
| `.ac` complex v(out), RustSpice vs ngspice | 6.4 × 10⁻¹⁵ | 1 × 10⁻⁴ |
| `.ac` complex v(out), RustSpice vs analytic 1/(1 + j2πfRC) | 5.2 × 10⁻¹⁶ | — |
| `.tran` v(in), v(out): max\|Δ\| / max\|ref\| after interpolating onto the RustSpice grid | 2.7 × 10⁻⁶ | 1 × 10⁻⁴ |

### 8.2 vs `qucs-s` s26.1.1 (CPU, 0% GPU)

The input is the Qucs-S 26.1.1 schematic `fixtures/qucs_compat/rc_lowpass.sch`.

- **Headless operation.** `qucs-s` has headless `-n` (netlist) and `-p` (print) modes, and both
  ran without opening a window. This macOS build ships no Qt `offscreen` platform plugin, so
  `QT_QPA_PLATFORM=offscreen` cannot be used.
- **CLI features.** `qucs-s --help` mentions none of the words `json`, `layout`, `adjoint` or
  `erc`. It has no machine-readable envelope, no transactional edit and no auto-layout, ERC or
  adjoint command.

| Task | `qucs-s` median ms | RustSchem median ms | Ratio |
| --- | ---: | ---: | ---: |
| `.sch` → ngspice netlist | 118.61 (`qucs-s -n -i … -o … --ngspice`) | 19.31 (`import --from qucs` 10.25 + `netlist --dialect ngspice` 9.06, two processes) | 6.1× |
| Print to SVG | 115.94 (`-p`) | 5.26 (`render`) | 22.1× |
| Print to PNG | 125.04 (`-p`, 567×478 px at 96 dpi) | 7.62 (`render`, 2400×1600 px) | 16.4× |
| Print to PDF | 142.54 (`-p`) | 5.14 (`render`) | 27.7× |

The two netlists were cross-checked element by element:

- **Elements.** Both netlists contain the same element set: `C1`, `R1`, `V1` and `V2`.
- **Values.** The values of `R1` (1 kΩ) and `C1` (1 µF) are equal.
- **Difference in `V2`.** qucs-s writes `V2 … DC 0 SIN(0 1 1K 0 0 0) AC 1`, but RustSchem writes
  `V2 … DC 0 AC 1 0`. The importer does not carry over the Qucs `Vac` large-signal frequency. It
  says so in an `info` diagnostic, `RSCHEM_QUCS_PROPERTY_IGNORED: … V2.f (large-signal
  frequency)`, rather than dropping the value silently. `.op` and `.ac` are unaffected, but a
  `.tran` of the imported sheet would see a DC source instead of a 1 kHz sine.

### 8.3 vs `xschem`

**`xschem` is not installed on this host**, so the receipt records `installed: false` and
`not_installed_on_host`, and makes no performance comparison. RustSchem's clean-room xschem
v1.3 import and export is covered by fixture tests (see [Compatibility](compatibility.md)), not
by a same-host benchmark.

## Paper & Ink showcase assets

At the end of the campaign, the same binary renders the four PNGs in `docs/assets/` that README
and these docs embed:

| Asset | Pixels | Bytes |
| --- | --- | ---: |
| `diff_amp_paper_light.png` | 1800×1125 | 134,786 |
| `lna_28ghz_em_paper_light.png` | 1800×1125 | 148,334 |
| `bode_paper_light.png` | 1200×720 | 46,612 |
| `smith_28ghz_paper_light.png` | 1200×720 | 157,965 |

The script then re-encodes each PNG losslessly: the alpha channel was fully opaque, so RGBA
becomes RGB, compressed at zlib level 9. A decode round-trip verifies that every pixel is
identical to the renderer's output.

## Reproduce

```sh
# From modules/RustSchem, inside the RustEDA superproject
CARGO_TARGET_DIR="$PWD/../../.work/target/RustSchem" cargo build --release --bin rustschem
python3 benchmarks/run_campaign.py            # 7 runs per cell, refreshes docs/assets/*.png
python3 benchmarks/run_campaign.py --runs 3 --no-assets --out /tmp/receipt.json   # quick smoke run
```

The script uses only the Python standard library. It finds binaries through `$RUSTSCHEM_BIN`,
`$RUSTSCHEM_RUSTSPICE` and `$RUSTSCHEM_NGSPICE`, then the relative `.work/target/<Module>/release`
directories, then `$PATH`.
