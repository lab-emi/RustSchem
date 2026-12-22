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

## What it does

RustSchem represents a schematic as a document that engineers and programs can
inspect and edit. Create a sheet, place symbols, connect pins and export a netlist.
A revision guard helps collaborators detect stale edits. Keep the drawn view and
electrical connectivity together when reviewing a circuit change.

## Try it

From this repository, use the pinned Rust toolchain. This command builds the CLI and
shows the available inputs without installing a PDK.

```console
$ cargo run --locked --release --bin rustschem -- edit --help
```

Find the base revision and edit input arguments. Inspect an existing `.rschem` sheet
before preparing a batch. If another editor has changed the document, reload the new
revision and review the intended changes again before submitting them.

## Use it with other tools

Export SPICE for RustSpice or inspect the bindings of a digital module before
running a mixed-signal simulation. Check subcircuit pin order and model references.
Use the [compatibility guide](docs/compatibility.md) when exchanging symbols and
netlists. The [RF examples](docs/rfic-pa-flow.md) show how extracted networks enter
a circuit experiment.

## How it is checked

Run electrical rule checks after editing, then inspect the exported netlist for
disconnected pins or unexpected net merges. Render a sheet and check its labels at
the intended viewing scale. For a simple amplifier, compare the operating point
against hand estimates before trusting an automated sweep.

See the [CLI and agents](docs/cli-and-agents.md) for details.

## Results

<!-- facts:RustSchem -->
Check the imported pin locations, exported net names and electrical diagnostics before running a circuit. Symbol packs must identify their source and terms. A missing attribution field triggers `RSCHEM_MISSING_ATTRIBUTION`.
<!-- /facts:RustSchem -->

## Limits

A readable drawing can still encode an incorrect circuit. Model availability and
simulator support depend on the selected process. External OSDI libraries and device
models require separate setup. Check that the selected backend actually ran and keep
any unresolved bindings visible in the report.

## Acknowledgements

The [project notice](NOTICE) credits analog-canvas for inspiration, Qucs-S and xschem as interoperability targets, and Behzad Razavi, Allen and Holberg, Gray and coauthors and IEEE 315 for drafting conventions.

## Contribute and license

Include a small sheet, the edit batch, expected connectivity and any relevant symbol
attribution. Avoid attaching restricted models. Sign off contributions with `git
commit -s`. See the [Apache license](LICENSE), [project notice](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
