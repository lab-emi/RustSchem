---
title: RustSchem
description: "Edit schematics, run electrical checks and export netlists."
---

# RustSchem

Edit schematics, run electrical checks and export netlists. Check symbol pin mapping and device models before simulation.

## Scope

<!-- facts:RustSchem -->
Check the imported pin locations, exported net names and electrical diagnostics before running a circuit. Symbol packs must identify their source and terms. A missing attribution field triggers `RSCHEM_MISSING_ATTRIBUTION`.
<!-- /facts:RustSchem -->

## Read the guides

- [CLI and agents](cli-and-agents.md)
- [Compatibility](compatibility.md)
- [Visual style](visual-style.md)
- [RF power amplifiers](rfic-pa-flow.md)

## Acknowledgments

The [project notice](../NOTICE) credits analog-canvas for inspiration, Qucs-S and xschem as interoperability targets, and Behzad Razavi, Allen and Holberg, Gray and coauthors and IEEE 315 for drafting conventions.

## Paper & Ink gallery

Every image below was produced by the release `rustschem` binary in the Phase 7 campaign
(`--theme paper-light`, CPU rasteriser) and then losslessly recompressed. They are not
screenshots, and nothing was redrawn by hand.

![IHP SG13G2 differential amplifier rendered in the Paper & Ink light theme](assets/diff_amp_paper_light.png)

*`fixtures/canonical/diff_amp.rschem`, titled "Differential amplifier with current-mirror load
(IHP SG13G2)" and drawn in the Razavi textbook style. Its sizing is illustrative; `rustschem sim`
runs it on RustSpice with the IHP models (A<sub>0</sub> 24.6 dB, UGBW 97 MHz). The image was
rendered before the sheet gained its `V_SS` reference source.*

![28 GHz LNA with RustEMS EM-backed spiral inductors in the Paper & Ink light theme](assets/lna_28ghz_em_paper_light.png)

*`fixtures/canonical/lna_28ghz_em.rschem`: a 28 GHz cascode LNA on IHP SG13G2. The `L_g`, `L_s`
and `L_d` spirals are EM-backed instances (marked with the EM badge) that RustEMS solves and
caches. The sheet's own note says its MOS sizing is illustrative.*

![Bode plot of a RustSpice RC low-pass filter](assets/bode_paper_light.png)

*`rustschem plot --kind bode` over a real RustSpice AC sweep of an RC low-pass (R = 1 kΩ,
C = 1 nF). The measured −3 dB corner is 159,158.778 Hz; the analytic value is 159,154.943 Hz
(relative error 2.41e-5).*

![Smith chart of the RustEMS-extracted L_b spiral](assets/smith_28ghz_paper_light.png)

*`rustschem plot --kind smith` of the `L_b.s2p` Touchstone file that RustEMS extracted for the
IHP SG13G2 28 GHz LNA, from 1 to 61 GHz. The chart has Z and Y grids, VSWR circles (1.5, 2, 3)
and constant-Q circles (1, 2, 5). S11 and S22 overlap almost exactly.*
