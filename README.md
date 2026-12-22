<p align="center">
  <img src="docs/assets/rustschem-wordmark.svg" width="360" alt="RustSchem">
</p>

# RustSchem

Schematic capture, implemented in Rust. Edit schematics, run electrical checks and export netlists.

[Documentation](docs/index.md) · [RustEDA](https://github.com/lab-emi/RustEDA) · [License](LICENSE)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustschem-banner.svg">
  <img src="docs/assets/rustschem-banner.gif" alt="RustSchem workflow for schematic capture" width="1200">
</picture>

## Scope

<!-- facts:RustSchem -->
Check the imported pin locations, exported net names and electrical diagnostics before running a circuit. Symbol packs must identify their source and terms. A missing attribution field triggers `RSCHEM_MISSING_ATTRIBUTION`.
<!-- /facts:RustSchem -->

Check symbol pin mapping and device models before simulation.

## Quick start

Build the command-line tool from a recursive checkout and inspect its
supported options before selecting a backend or process.

```sh
cargo build --locked --release --bin rustschem
target/release/rustschem --help
```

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

## Documentation

- [CLI and agents](docs/cli-and-agents.md)
- [Compatibility](docs/compatibility.md)
- [Visual style](docs/visual-style.md)
- [RF power amplifiers](docs/rfic-pa-flow.md)

## Acknowledgments

The [project notice](NOTICE) credits analog-canvas for inspiration, Qucs-S and xschem as interoperability targets, and Behzad Razavi, Allen and Holberg, Gray and coauthors and IEEE 315 for drafting conventions.

## License

See the [Apache license](LICENSE), [project notice](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
