// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Built-in clean-room ideal RF SPICE `.subckt` primitives auto-injected into
//! `RustSpice`/`ngspice`/`Xyce` netlists whenever referenced and not already defined by
//! a user-supplied `.subckt` or `.include` file.
//!
//! Every definition is strictly passive (modulo `1 GΩ` DC-convergence bleeders on isolated
//! secondary nodes), deterministic, and valid across `.op`, `.ac`, `.sp`, `.hb`, and `.tran`.

use std::collections::BTreeSet;
use std::fs;

/// Default quarter-wave delay at 28 GHz (`1 / (4 * 28e9)` seconds).
const DEF_TD: &str = "8.928571428571429p";

const BUILTIN_MODELS: &[(&str, &str)] = &[
    (
        "balun_ideal",
        "* Ideal DC-isolated noiseless 1:n balun via Tellegen two-gyrator cascade (P1=unbal, P2=bal+, P3=bal-, REF)\n\
         .subckt balun_ideal p1 p2 p3 ref params: n=1.4142135623730951\n\
         Rbleed_in p1 ref 1e9\n\
         Rbleed_vm vm ref 1e9\n\
         Rm1 m1 ref 1e9\n\
         G1a p1 ref m1 ref {0.02*n*0.5}\n\
         G1b m1 ref p1 ref {-0.02*n*0.5}\n\
         G1c p2 vm m1 ref -0.02\n\
         G1d m1 ref p2 vm 0.02\n\
         Rm2 m2 ref 1e9\n\
         G2a p1 ref m2 ref {0.02*n*0.5}\n\
         G2b m2 ref p1 ref {-0.02*n*0.5}\n\
         G2c vm p3 m2 ref -0.02\n\
         G2d m2 ref vm p3 0.02\n\
         .ends balun_ideal\n",
    ),
    (
        "ideal_xfmr",
        "* Ideal DC-isolated noiseless 1:n 4-port transformer via Tellegen two-gyrator cascade (V_s = n*V_p, Z_in = Z_L/n^2)\n\
         .subckt ideal_xfmr p1 p2 s1 s2 ref params: n=1\n\
         Rbleed_p p2 ref 1e9\n\
         Rbleed_s s2 ref 1e9\n\
         Rm1 m1 ref 1e9\n\
         G1a p1 p2 m1 ref {0.02*n}\n\
         G1b m1 ref p1 p2 {-0.02*n}\n\
         G1c s1 s2 m1 ref -0.02\n\
         G1d m1 ref s1 s2 0.02\n\
         .ends ideal_xfmr\n",
    ),
    (
        "ideal_xfmr_ct",
        "* Ideal DC-isolated noiseless 1:n center-tapped transformer via Tellegen two-gyrator cascade (P1 P2 S1 S2 CT_S REF)\n\
         .subckt ideal_xfmr_ct p1 p2 s1 s2 ct_s ref params: n=1\n\
         Rbleed_p p2 ref 1e9\n\
         Rbleed_ct ct_s ref 1e9\n\
         Rm1 m1 ref 1e9\n\
         G1a p1 p2 m1 ref {0.02*n*0.5}\n\
         G1b m1 ref p1 p2 {-0.02*n*0.5}\n\
         G1c s1 ct_s m1 ref -0.02\n\
         G1d m1 ref s1 ct_s 0.02\n\
         Rm2 m2 ref 1e9\n\
         G2a p1 p2 m2 ref {0.02*n*0.5}\n\
         G2b m2 ref p1 p2 {-0.02*n*0.5}\n\
         G2c ct_s s2 m2 ref -0.02\n\
         G2d m2 ref ct_s s2 0.02\n\
         .ends ideal_xfmr_ct\n",
    ),
    (
        "coupler_90_ideal",
        "* Ideal lossless branch-line 90-deg quadrature hybrid (td = 1/(4*f0))\n\
         .subckt coupler_90_ideal p1 p2 p3 p4 ref params: z0=50 td=8.928571428571429p\n\
         Rdc1 p1 p1_a 5e-5\n\
         Rdc2 p4 p4_a 5e-5\n\
         T12 p1_a ref p2 ref Z0={z0*0.7071067811865476} TD={td}\n\
         T43 p4_a ref p3 ref Z0={z0*0.7071067811865476} TD={td}\n\
         T14 p1 ref p4 ref Z0={z0} TD={td}\n\
         T23 p2 ref p3 ref Z0={z0} TD={td}\n\
         .ends coupler_90_ideal\n",
    ),
    (
        "coupler_ideal",
        "* Ideal lossless 90-deg directional coupler alias (td = 1/(4*f0))\n\
         .subckt coupler_ideal p1 p2 p3 p4 ref params: z0=50 td=8.928571428571429p\n\
         Rdc1 p1 p1_a 5e-5\n\
         Rdc2 p4 p4_a 5e-5\n\
         T12 p1_a ref p2 ref Z0={z0*0.7071067811865476} TD={td}\n\
         T43 p4_a ref p3 ref Z0={z0*0.7071067811865476} TD={td}\n\
         T14 p1 ref p4 ref Z0={z0} TD={td}\n\
         T23 p2 ref p3 ref Z0={z0} TD={td}\n\
         .ends coupler_ideal\n",
    ),
    (
        "wilkinson_ideal",
        "* Ideal 2-way Wilkinson power divider/combiner (td = 1/(4*f0))\n\
         .subckt wilkinson_ideal p1 p2 p3 ref params: z0=50 td=8.928571428571429p\n\
         T1 p1 ref p2 ref Z0={z0*1.4142135623730951} TD={td}\n\
         T2 p1 ref p3 ref Z0={z0*1.4142135623730951} TD={td}\n\
         Riso p2 p3 {z0*2}\n\
         .ends wilkinson_ideal\n",
    ),
    (
        "dc_block",
        "* Ideal RF DC-blocking capacitor\n\
         .subckt dc_block p n params: c=1u\n\
         Cblk p n {c}\n\
         Rdc p n 1e12\n\
         .ends dc_block\n",
    ),
    (
        "rf_choke",
        "* Ideal RF-choke inductor with tiny series DC convergence resistance\n\
         .subckt rf_choke p n params: l=1u rser=1m\n\
         Lchk p mid {l}\n\
         Rchk mid n {rser}\n\
         .ends rf_choke\n",
    ),
    (
        "bias_tee",
        "* Ideal bias tee (RF, DC, RF_DC)\n\
         .subckt bias_tee rf dc rf_dc params: c=1u l=1u rser=1m\n\
         Cblk rf rf_dc {c}\n\
         Lchk dc mid {l}\n\
         Rchk mid rf_dc {rser}\n\
         .ends bias_tee\n",
    ),
    (
        "harmonic_tuner",
        "* Ideal 2f0/3f0 shunt open-stub harmonic short trap (td = 1/(4*f0))\n\
         .subckt harmonic_tuner p ref params: z0=50 td=8.928571428571429p\n\
         T2 p ref o2 ref Z0={z0} TD={td*0.5}\n\
         Ro2 o2 ref 1e9\n\
         T3 p ref o3 ref Z0={z0} TD={td/3}\n\
         Ro3 o3 ref 1e9\n\
         .ends harmonic_tuner\n",
    ),
];

fn collect_defined_subckts(text: &str, out: &mut BTreeSet<String>) {
    for raw in text.lines() {
        let mut it = raw.split_whitespace();
        if let (Some(kw), Some(name)) = (it.next(), it.next())
            && kw.eq_ignore_ascii_case(".subckt")
        {
            out.insert(name.to_ascii_lowercase());
        }
    }
}

/// Returns a deterministic block of built-in ideal RF `.subckt` definitions for every model
/// instantiated by an `X` card in `netlist_text` that is not already defined in `netlist_text`
/// or readable files listed in `extra_includes`.
#[must_use]
pub fn auto_inject_rf_subckts(netlist_text: &str, extra_includes: &[String]) -> String {
    let _ = DEF_TD;
    let mut defined = BTreeSet::new();
    collect_defined_subckts(netlist_text, &mut defined);
    for inc in extra_includes {
        if let Ok(body) = fs::read_to_string(inc) {
            collect_defined_subckts(&body, &mut defined);
        }
    }

    let mut referenced = BTreeSet::new();
    for raw in netlist_text.lines() {
        let trimmed = raw.trim();
        if !(trimmed.starts_with('X') || trimmed.starts_with('x')) {
            continue;
        }
        if let Some(master) = trimmed
            .split_whitespace()
            .take_while(|tok| !tok.contains('=') && !tok.eq_ignore_ascii_case("params:"))
            .last()
        {
            referenced.insert(master.to_ascii_lowercase());
        }
    }

    let mut out = String::new();
    for &(name, body) in BUILTIN_MODELS {
        if referenced.contains(name) && !defined.contains(name) {
            if out.is_empty() {
                out.push_str("\n* Auto-injected RustSchem built-in ideal RF subcircuits\n");
            }
            out.push_str(body);
        }
    }
    out
}
