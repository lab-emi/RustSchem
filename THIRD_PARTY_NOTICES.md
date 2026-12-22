# RustSchem third-party notices

Project code is covered by the [Apache License 2.0](LICENSES/Apache-2.0.txt).
Retain [NOTICE](NOTICE) and all applicable upstream notices with copies.
Dependencies and external inputs keep their own terms.

## Symbols and external formats

The repository includes project symbol definitions, themes, format fixtures
and simulator manifests. External packs require origin, copyright,
license and attribution. [The negative fixture](fixtures/hostile/missing_attribution.rsym)
deliberately lacks attribution. The [import test](crates/rustschem-formats/tests/phase0_formats.rs)
expects `RSCHEM_MISSING_ATTRIBUTION`.

IEEE 315 and the circuit-design texts by Behzad Razavi, Phillip Allen and
Douglas Holberg, and Paul Gray, Paul Hurst, Stephen Lewis and Robert Meyer
provide background for drawing conventions. Qucs-S, xschem and KiCad are
interoperability targets. See the [compatibility notes](docs/compatibility.md).
The [analog-canvas project](https://github.com/cascode-ai/analog-canvas)
informed the interaction design. These acknowledgements grant no rights
to upstream assets. Simulator executables and process models are supplied
separately.

## GUI fonts

The locked [epaint_default_fonts 0.37.0](https://crates.io/crates/epaint_default_fonts/0.37.0)
package provides the GUI fonts. Retain the [original notices](third-party/epaint_default_fonts)
with GUI distributions. Check the [notice hashes](third-party/epaint_default_fonts/SHA256SUMS)
and [font hashes](third-party/epaint_default_fonts/FONT-SHA256SUMS) against
the package when preparing a binary.

| Font | Attribution and terms |
| --- | --- |
| Hack Regular | Source Foundry Authors, 2018. Bitstream, Inc., 2003. [Hack, DejaVu and Bitstream notices](LICENSES/LicenseRef-Hack.txt) |
| Noto Emoji | Copyright 2013 Google Inc. [SIL Open Font License 1.1](LICENSES/OFL-1.1.txt) |
| Ubuntu Light | Copyright 2011 Canonical Ltd. [Ubuntu Font Licence 1.0](LICENSES/Ubuntu-font-1.0.txt) |
| Emoji Icon Font and egui icon subset | Copyright 2014 John Slegers. [MIT license](LICENSES/MIT.txt) and [subset notes](third-party/epaint_default_fonts/egui-icons.txt) |
