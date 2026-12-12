# RustSchem Visual Style: Paper & Ink and Razavi Analog Geometry

This is the normative visual specification for the RustSchem symbol library (`assets/symbols/**/*.rsym`), the renderers (SVG, PDF, CPU PNG and `wgpu`) and the desktop workbench. The machine-readable tokens are in `assets/themes/*.toml` (`rustschem.theme.v1`). The Phase 0 golden fixtures (`fixtures/canonical/`) already follow the pin geometry and connectivity rules defined here.

> **Status (Phase 0):** this spec, the theme files and the fixtures are in place. The symbol library and renderers are Phase 1 work. Nothing is rendered yet.

## 1. Clean room and acknowledgments

RustSchem's visual language is original, clean-room work released under Apache-2.0. It is derived only from public academic and engineering drafting conventions:

- Behzad Razavi, *Design of Analog CMOS Integrated Circuits*.
- Allen & Holberg, *CMOS Analog Circuit Design*.
- Gray, Hurst, Lewis & Meyer, *Analysis and Design of Analog Integrated Circuits*.
- IEEE Std 315.

No figure, symbol, icon, font or stylesheet was copied from any of these sources or from any tool.

- **[cascode-ai/analog-canvas](https://github.com/cascode-ai/analog-canvas)**: thanks for the inspiration on connectivity-aware analog schematic editing and textbook-quality analog aesthetics. RustSchem is an independent Apache-2.0 clean-room implementation and contains **zero AGPL-3.0 code or assets** from analog-canvas. Its source and assets were never cloned, read or copied.
- **[Qucs-S](https://github.com/ra3xdh/qucs_s)** and **[xschem](https://github.com/StefanSchippers/xschem)**: used only as black-box format-interoperability targets and benchmark baselines.
- Any bundled third-party font or symbol pack must carry complete `attribution` metadata. Without it, loading fails with `RSCHEM_MISSING_ATTRIBUTION` (see [`NOTICE`](../NOTICE)). The font families named in §6 are preferences and are **not bundled** yet.

## 2. Units and coordinates

| Quantity | Value |
| --- | --- |
| World unit | `i64` milli-grid unit (`mgu`) |
| Major grid step `1G` | `10,000 mgu = 10 pt` of logical paper |
| Fine sub-grid | `1,000 mgu = 0.1G = 1 pt` |
| Axes | `+x` right, `+y` up (right-handed). Renderers flip y only at the output stage |
| Placement | `origin` (mgu) plus one of the 8 `D4` transforms. The transform is applied first, then the translation |

| Transform | `(x, y) →` | Typical use |
| --- | --- | --- |
| `R0` | `( x,  y)` | Default orientation |
| `R90` | `(-y,  x)` | Horizontal two-terminal device, with pin `P` on the left |
| `R180` | `(-x, -y)` | |
| `R270` | `( y, -x)` | Op-amp with inputs on top and output pointing down |
| `MX` | `( x, -y)` | Vertical flip |
| `MXR90` | `( y,  x)` | Op-amp with inputs at the bottom and output pointing up |
| `MY` | `(-x,  y)` | Mirror image for symmetric pairs (gate on the right) |
| `MYR90` | `(-y, -x)` | |

Text is never transformed. Under all 8 transforms the baseline stays horizontal and reads left to right.

## 3. Paper & Ink (default light theme)

These tokens come verbatim from plan §3.1 (`assets/themes/paper_light.toml`). "Measured" is the WCAG 2.x contrast ratio against `CanvasPaper` `#FCFBF8`, computed from the hex values. The plan quotes `15.8:1`, `8.5:1` and `6.1:1` for InkDevice, InkWire and InkTextParam; the measured values are slightly higher.

| Token | TOML key | Hex | Role | Measured contrast |
| --- | --- | --- | --- | --- |
| `CanvasPaper` | `canvas_paper` | `#FCFBF8` | Schematic canvas. Publication export may use `#FFFFFF` | — |
| `GridMinor` | `grid_minor` | `#E8E4DB` | 1× sub-grid dots; fades out at low zoom | 1.23:1 |
| `GridMajor` | `grid_major` | `#D5CFC3` | 5× major grid dots / faint crosshair | 1.50:1 |
| `ChromePanel` | `chrome_panel` | `#F4F1EA` | Dock panels, inspector, hierarchy tree | — |
| `ChromeToolbar` | `chrome_toolbar` | `#FFFFFF` | Toolbar, cards, command palette | — |
| `ChromeBorder` | `chrome_border` | `#DDD7CA` | 1 px separators and control borders | 1.39:1 |
| `InkDevice` | `ink_device` | `#181C24` | Symbol outlines (MOS, BJT, R, C, L, op-amp, supply) | 16.49:1 |
| `InkWire` | `ink_wire` | `#1C4B82` | Signal wires and junction dots | 8.53:1 |
| `InkBus` | `ink_bus` | `#0F3A68` | Multi-bit buses and 45° rippers | 11.12:1 |
| `InkTextPrimary` | `ink_text_primary` | `#181C24` | Refdes, port and net names | 16.49:1 |
| `InkTextParam` | `ink_text_param` | `#525E70` | Parameter text (`W/L = 10/0.13`, `m = 4`) | 6.35:1 |
| `AccentCopper` | `accent_copper` | `#C85A17` | Selection, active tool, probes | 4.12:1 ¹ |
| `AccentTeal` | `accent_teal` | `#0E7A68` | Verified OP back-annotation, EM cache hit, match pass | 5.07:1 |
| `AccentEmIndigo` | `accent_em_indigo` | `#4347A6` | EM-backed device accent, S-parameter port badges | 7.54:1 |
| `StatusError` | `status_error` | `#B42318` | ERC errors, shorts, truncation badges | 6.35:1 |
| `StatusWarn` | `status_warn` | `#B45309` | Triode/subthreshold warnings, parameter-bound notes | 4.85:1 |
| `SelectionWash` | `selection_wash` | `#C85A1722` | Marquee fill; the outline is a 1 px dashed `AccentCopper` line | — |

¹ `AccentCopper` meets the 3:1 contrast requirement for non-text UI, but not the 4.5:1 requirement for small text. Use it for strokes, outlines and fills only, never for text smaller than 9 pt.

### Other themes

- **Publication B&W** (`publication_bw.toml`) is an export theme. The canvas is `#FFFFFF` and the grid is hidden. Every ink and text token becomes `#181C24`, so the hierarchy comes from stroke width and font size instead of color (17.07:1 contrast). EM accents become dashed auxiliary outlines. Selection, ERC and OP overlays are left out of the export.
- **Signal Forge Dark** (`signal_forge_dark.toml`) is optional and matches the RustLayout Signal Forge v2 palette: canvas `#0B121B`, panel `#121D2A`, surface `#172536`, border `#273C4F`, text `#F5F2EA`, copper `#F08A4B`, mint `#4ADBC0`, slate `#9EB1C0`. Wire, bus, EM, error and warning colors are RustSchem additions, marked `derived` in the file. Their contrast against the canvas is between 6.75:1 and 11.18:1.

## 4. Stroke hierarchy

All widths are logical paper points (`1 pt = 1,000 mgu`). Caps and joins are round. Each `StrokeRole` in `.rsym` primitives maps to a color token and a weight through the theme's `[roles]` table.

| Element | Width | `StrokeRole` | Color |
| --- | --- | --- | --- |
| Device body outline | **1.60 pt** | `device` | `ink_device` |
| Gate plate, channel, capacitor plates | **1.90 pt** | `channel_heavy` | `ink_device` |
| Signal wire | **1.25 pt** | `wire` | `ink_wire` |
| Multi-bit bus | **2.30 pt** | (bus wires, `bus_width > 1`) | `ink_bus` |
| Auxiliary lines, bulk arrows, dashed coupling boxes | **1.00 pt** | `auxiliary` | `ink_device` |
| EM-backed accent outline / badge | 1.60 pt | `em_accent` | `accent_em_indigo` |
| Junction dot | **3.80 pt diameter**, filled | — | `ink_wire` |

- Wires (1.25 pt) are deliberately thinner than device bodies (1.60 pt). The eye then reads the topology backbone before the interconnect.
- A crossing without a junction is a **non-connection** and is drawn as a plain straight crossing, with no dot or gap. The optional `crossing = "bridge_hop"` style draws a half-circle hop over the crossing instead.
- Plan §3.1 gives `2.2 pt` for InkBus, but §3.2 specifies **2.30 pt**. The themes use 2.30 pt, the normative stroke-hierarchy value.

## 5. Razavi analog proportions and canonical pin geometry

All coordinates are local, in `R0` orientation, in `G` units (`1G = 10,000 mgu`). **Pin positions are normative**, because fixtures, auto-layout and netlisters depend on them. Interior artwork dimensions marked *(rec.)* are recommendations for the Phase 1 symbol library.

| Symbol class | Ids used by fixtures | Pins (R0) | Body bbox |
| --- | --- | --- | --- |
| NMOS (4T) | `ihp:sg13_lv_nmos`, `analog_basic:nmos_4t` | `G(-2,0)` `D(1,2)` `S(1,-2)` `B(2,0)` | `[-2,2]×[-2,2]` |
| PMOS (4T) | `ihp:sg13_lv_pmos`, `analog_basic:pmos_4t` | `G(-2,0)` **`S(1,2)`** **`D(1,-2)`** `B(2,0)` | `[-2,2]×[-2,2]` |
| NMOS / PMOS (3T) | `analog_basic:nmos_3t`, `analog_basic:pmos_3t` | Same as 4T, without `B` | `[-2,2]×[-2,2]` |
| NPN | `analog_basic:npn` | `B(-2,0)` `C(1,2)` `E(1,-2)` | `[-2,2]×[-2,2]` |
| IHP HBT (substrate pin) | `ihp:npn13G2` | `B(-2,0)` `C(1,2)` `E(1,-2)` plus optional bulk `BN(-1,-2)` | `[-2,2]×[-2,2]` |
| Two-terminal (R, C, L, sources, MIM) | `analog_basic:{res,cap,ind,vdc,vsin,idc}`, `ihp:cmim` | `P(0,2)` `N(0,-2)` | `[-1,1]×[-2,2]` |
| IHP substrate passives | `ihp:{rhigh,rppd,rfcmim}` | `P(0,2)` `N(0,-2)` plus optional bulk `BN(-1,0)` | `[-1,1]×[-2,2]` |
| EM-backed 2-port | `rf_ems:em_spiral_ind` | `P1(0,2)` `P2(0,-2)` | `[-1,1]×[-2,2]` |
| RF port | `rf_ems:rf_port` | `P(0,2)` (signal) `N(0,-2)` (reference) | `[-1,1]×[-2,2]` |
| Op-amp / OTA (3-pin, ideal supply) | `analog_basic:opamp` | `INP(-3,1)` `INN(-3,-1)` `OUT(3,0)` | `[-3,3]×[-2,2]` |
| Hierarchical block | `sheet:<name>` | `input` ports at `x=-3`, `output` ports at `x=+3`, power at `(0,3)`, ground at `(0,-3)`; 2G pitch per side | `[-2,2]×[-2,2]` |

### MOSFET (Razavi style)

- The pin envelope is `4G × 4G`. The gate is centered on the left, D and S are on the right-hand lead column (`x = 1G`), and the optional bulk is at `(2G, 0)`.
- The gap between the gate plate and the channel line is exactly **0.35G** (3,500 mgu), with equal clearance above and below. Both lines use the 1.90 pt `channel_heavy` stroke. *(rec.)* The gate plate is at `x = -0.60G` and spans `y ∈ [-1.0G, 1.0G]`; the channel is at `x = -0.25G` and spans `y ∈ [-1.2G, 1.2G]`; the D/S leads leave the channel at `y = ±1.0G`.
- **3T teaching style** (default for papers): the NMOS has an outward filled arrow on the source lead and the PMOS has an inward one. `pmos_bubble` is an alternative variant with a gate bubble.
- **4T IC style** (default for PDK/LVS devices): the `B` pin and the polarity arrow point at the channel. When the bulk is tied implicitly to its rail (a `supply` or `ground` label sits directly on `B`), the bulk lead and label are drawn faded at the `auxiliary` weight.
- **PMOS has its source on top.** This is a RustSchem convention: Razavi stacks naturally have VDD at the top, so PMOS devices need no `MX` flip.
- Symmetric pairs are placed as `R0` on the left and `MY` on the right, mirrored about a vertical axis. Mirror pairs can then share one horizontal gate line.

### Passives, sources, op-amps

- **Resistor**: US zigzag (default) with 3 peaks (6 segments) over the 2G body and an amplitude of *(rec.)* ±0.45G. The IEC rectangle variant is `iec`.
- **Capacitor**: two parallel heavy plates, **1.6G wide**, with a **0.32G gap**. The MIM variant draws a heavier bottom plate. Variable and polarized variants are also defined.
- **Inductor**: four equal-radius tangent semicircles. Transformers add filled dot markers on the same-polarity ends and a dashed double-line core.
- **Sources**: a circle *(rec.)* 0.8G in radius. DC shows `+`/`−`, sine shows `~`, and the current source shows an arrow from `P` to `N`, following SPICE's positive-current direction.
- **Op-amp**: a triangle from `x = -2G` to the apex at `x = +2G`, with 1G pin stubs. `INP` (+) is on top in `R0`.
- **Substrate pins (`BN`)**: the IHP model subcircuits take a substrate node, so SPICE/Spectre netlists pass `BN` while CDL keeps the 3-terminal LVS form. An unconnected `BN` ties to node `0` in SPICE. The fixtures tie it to `vss` with a ground label on the pin.
- **Supply and ground**: these are labels, not instances. A `supply` label draws a short horizontal bar *(rec.)* 1.2G wide, 0.6G above the anchor, with `V_DD` centered above it. A `ground` label draws three tapering bars or a small triangle. Neither should dominate the drawing.

### EM-backed RF devices

Next to the base glyph, an EM-backed device gets:

- an `EM` badge in `AccentEmIndigo`, placed beside a vertical body on the side away from the refdes (below a horizontal one) and never over the port indices,
- port indices `P1…PN`,
- a live status dot: `AccentTeal` when the cache is extracted, `StatusWarn` when the geometry changed and the device needs re-extraction.

`rf_port` instances also show a `Z0` badge, for example `50 Ω`.

### Placement conventions (used by every golden fixture)

- VDD at the top and VSS at the bottom. Signals flow left to right. Inputs and outputs are sheet ports on the outer edges.
- Differential pairs and mirrors are exactly mirror-symmetric on the integer grid, with equal x-offsets from the axis of symmetry.
- Cascode stacks share one vertical D/S lead column. Gate biases for current sources and cascodes use Razavi `V_b`-style net labels on the outer gates.
- Testbench sources (`V_*`, `I_*`) sit in a separate row or column and connect through labels.

## 6. Math typography and annotation

| Input | Rendered | Rule |
| --- | --- | --- |
| `M1`, `M12a` | *M*₁, *M*₁₂ₐ | Italic leading letter; the digit/letter tail becomes an upright subscript |
| `V_DD`, `V_out`, `I_bias`, `R_deg` | *V*<sub>DD</sub>, *V*<sub>out</sub>, *I*<sub>bias</sub>, *R*<sub>deg</sub> | `_` splits base and subscript. Multi-letter subscripts are upright roman |
| `C_L`, `g_m` | *C*<sub>*L*</sub>, *g*<sub>*m*</sub> | Single-letter subscripts are italic |
| `V_in+` | *V*<sub>in</sub><sup>+</sup> | A trailing `+` or `−` becomes a superscript |
| `10u` for `w`/`l` | `10 µm` | SI value, thin space, unit chosen from the parameter schema `unit` |
| `10u` for `c` | `10 µF` | |
| `10k` for `r` | `10 kΩ` | |
| `W/L = 10u/0.13u` | `W/L = 10/0.13` | µm is implied when both parts are lengths |

- The UI font stack is Inter, then IBM Plex Sans, then `system-ui`. The math font stack is STIX Two Math, then Latin Modern Math. Default sizes: refdes 7.5 pt, net labels 7.0 pt, parameters 6.5 pt, badges 6.0 pt, titles 10 pt.
- **Upright text** under all 8 `D4` transforms. **Collision-free labels**: each label scores 8 candidate quadrants, avoiding wires, device bodies and other text, and prefers the Razavi-conventional position. It is then nudged on the 0.1G sub-grid.
- **Live badges**: OP results appear as light pills (`0.842 V`). A device shows two compact rows (`Id=120µA · gm/Id=14.2 · SAT`). `TRIODE` and `CUTOFF` regions are shown in `StatusWarn`. Adjoint mode adds normalized sensitivity arrows (`∂UGBW/∂W: +4.2 MHz/µm`).

## 7. Connectivity drawing rules (golden fixtures)

These rules make sheets unambiguous. Every file in `fixtures/canonical/` satisfies them, and an independent checker has verified that each sheet's geometric connectivity matches its `pin_nets`.

1. Wires are orthogonal and have non-zero length.
2. Wires connect only at shared endpoints. A pin, label, port or junction connects whatever sits exactly at its position.
3. A T-junction is created by **splitting** the through-wire at the tee point. Pins, labels and ports never sit on a wire's interior.
4. A point where three or more wire ends and pins meet carries an explicit junction. No junction exists anywhere else.
5. Wires that cross interior-to-interior are **not** connected.
6. No wire passes through the interior of a device body bbox. No two device bodies overlap.
7. A net's name comes from its labels and ports (all must agree). If it has none, the name comes from the wires' `net_hint`. All `net_hint`s on one net must match that name.
8. Label kinds: `local` is scoped to the sheet; `supply` is a global rail; `ground` is the global simulator reference (`0`). In subsheets, pins tied to a port use `local` labels with the port's name, so a subsheet never creates an implicit global.

## 8. Theme file format (`rustschem.theme.v1`)

```toml
schema = "rustschem.theme.v1"
name = "paper-light"          # paper-light | publication-bw | signal-forge-dark | <custom>
display_name = "Paper & Ink - Editorial Analog"
base = "light"                # light | dark
default = true                # exactly one built-in theme is the default

[colors]      # the 17 tokens from §3, "#RRGGBB" or "#RRGGBBAA"
[strokes]     # *_pt widths from §4 (+ junction_dot_diameter_pt, selection_outline_pt)
[stroke_style]# cap/join = "round", crossing = "straight" | "bridge_hop"
[roles]       # StrokeRole -> { color = <colors key>, stroke = <strokes key>, dashed? }
[typography]  # font stacks and point sizes (§6)
[grid]        # minor_step_mgu = 10000, major_every = 5, show, dot sizes, fade_below_px
```

To create a custom theme, override any subset of keys. Unknown keys must produce a diagnostic and must never be silently ignored.
