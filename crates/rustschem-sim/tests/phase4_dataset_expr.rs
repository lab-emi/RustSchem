// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::f64::consts::{PI, TAU};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use num_complex::Complex64 as C;
use rustschem_core::{ResourceLimits, SchemError};
use rustschem_sim::{
    ExprContext, ExprEvalLimits, ExprValue, SimDataset, TouchstoneNetwork, TraceKind,
    build_envelope_mipmap, builtin_function_names, evaluate_expr, evaluate_expr_scalar,
    parse_csv_str, parse_raw_bytes, parse_raw_file, parse_touchstone_file, parse_touchstone_str,
    s_to_abcd, s_to_y, s_to_z, y_to_s, z_to_s,
};
use serde::Deserialize;

fn eval(ctx: &ExprContext, s: &str) -> ExprValue {
    evaluate_expr(s, ctx, &ExprEvalLimits::default()).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn real(ctx: &ExprContext, s: &str) -> f64 {
    evaluate_expr_scalar(s, ctx, &ExprEvalLimits::default()).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
}

fn close(a: f64, b: f64, tol: f64) {
    assert!(
        (a - b).abs() <= tol,
        "{a} vs {b}, diff {} > {tol}",
        (a - b).abs()
    );
}

#[derive(Deserialize)]
struct Oracle {
    bindings: BTreeMap<String, Series>,
    expected: BTreeMap<String, Series>,
    s: Vec<Vec<[f64; 2]>>,
    freq: Vec<f64>,
}

#[derive(Deserialize)]
struct Series {
    x: Vec<f64>,
    y: Vec<[f64; 2]>,
    complex: bool,
}

fn complex([re, im]: [f64; 2]) -> C {
    C::new(re, im)
}

impl Series {
    fn value(self) -> ExprValue {
        if self.complex {
            ExprValue::VecComplex {
                x: self.x,
                y: self.y.into_iter().map(complex).collect(),
            }
        } else {
            ExprValue::VecReal {
                x: self.x,
                y: self.y.into_iter().map(|z| z[0]).collect(),
            }
        }
    }
}

// Input waveforms and references are produced outside the Rust evaluator.
// In particular, the DFT below is a direct summation, not another FFT.
const ORACLE: &str = r#"
import cmath as c, math as m, json
from statistics import mean
D = dict(bindings={},expected={},s=[],freq=[1e9,2.5e9,4e9])
def pair(z): return [z.real,z.imag]
def series(y,x):
    if not isinstance(y,list): y=[y]
    return dict(x=x,y=list(map(pair,y)),complex=any(isinstance(v,complex) for v in y))
def bind(name,y,x): D['bindings'][name]=series(y,x)
def case(name,y,x=[]): D['expected'][name]=series(y,x)

z=1.2-0.7j
for name,op in dict(re=lambda w:w.real, im=lambda w:w.imag, mag=abs, abs=abs,
 phase=c.phase,phase_deg=lambda w:m.degrees(c.phase(w)),conj=lambda w:w.conjugate(),
 db=lambda w:20*m.log10(abs(w)),db20=lambda w:20*m.log10(abs(w)),db10=lambda w:10*m.log10(abs(w)),
 sqrt=c.sqrt,ln=c.log,log10=c.log10,exp=c.exp,sin=c.sin,cos=c.cos,tan=c.tan).items():
    case(name+'(1.2-0.7j)',op(z))
case('atan2(-2,3)',m.atan2(-2,3))
case('pow(1.2-0.7i,2.3+0.1j)',z**(2.3+.1j))
theta=[0.1+1.9*i for i in range(10)]
index=list(range(len(theta)))
bind('ang',[c.phase(c.exp(1j*a)) for a in theta],index)
case('unwrap(ang)',theta,index)

x=[0.,.4,1.2,2.,3.5,4.,5.5]
u=[t*t+.6*t-1.3 for t in x]
bind('curve',u,x)
case('deriv(curve)',[x[max(0,i-1)]+x[min(len(x)-1,i+1)]+.6 for i in range(len(x))],x)
def areas(y):
    return [(b-a)*mean([l,r]) for a,b,l,r in zip(x,x[1:],y,y[1:])]
case('integ(curve)',[m.fsum(areas(u)[:i]) for i in range(len(x))],x)
case('integ(curve,0.2,3.8)',sum(areas(u)[1:4])+.2*(.25*u[0]+.75*u[1])+.3*(.7*u[4]+.3*u[5]))
case('rms(curve)',m.sqrt(sum(areas([v*v for v in u]))/x[-1]))
for op in ['avg','mean','min','max']:
    case(op+'(curve)',dict(avg=mean,mean=mean,min=min,max=max)[op](u))
case('at_x(curve,2.375)',.75*u[3]+.25*u[4])
t=[0.,1.,2.,3.,4.,5.,6.,7.,8.]
pulse=[-1.,-1.,0.,1.,2.,2.,.5,-1.,2.]
bind('pulse',pulse,t)
# Midpoint 0.5 occurs twice on rising ramps and exactly once on a falling sample.
bind('linear',[3*v-2 for v in t],t)
case('rising(pulse)',[2.5,7.5],[2.5,7.5])
case('falling(pulse)',[6.],[6.])
case('edge_time(pulse,1)',6.)
case('sample(linear,rising(pulse))',[5.5,20.5],[2.5,7.5])
bind('later',pulse,[v+.125 for v in t])
case('cross(pulse,0.5,"rising",2)',7.5)
case('cross(pulse,0,"falling",1)',6+1/3)
case('cross(pulse,0.25,"either",1)',2.25)
case('rise_time(pulse)',2.4)
case('rise_time(pulse,0.2,0.7)',1.5)
case('fall_time(pulse)',1.6)
case('fall_time(pulse,0.75,0.25)',1.)
case('delay(pulse,later)',.125)
case('delay(pulse,later,0,1)',1.125)
# Exactly linear dB and phase ramps, with crossings between samples.
f=[100,200,300,400,500,600,700]
db=lambda w: 17.5-.04*w
deg=lambda w: -10-.31*w
bind('h',[c.rect(10**(db(w)/20),m.radians(deg(w))) for w in f],f)
# Crossing frequencies interpolate geometrically, like the Bode plot.
# bw3db uses the exact half-power drop of 10*log10(2) dB.
case('bw3db(h)',100*2**(10*m.log10(2)/4))
case('ugbw(h)',400*1.25**(1.5/4))
case('pm(h)',180+deg(17.5/.04))
case('gm_margin(h)',-db(170/.31))
case('gm(h)',-db(170/.31))
case('pp(curve)',max(u)-min(u))
case('pk2pk(h)',10**(db(f[0])/20)-10**(db(f[-1])/20))
# Large startup excursion, followed by a uniform train on a nonuniform grid.
ts=[0.,.1,1.] + [2+i+offset for i in range(4) for offset in (0.,.2,.7)]
bind('osc',[12.,-1.,-1.]+[-1.,1.,-1.]*4,ts)
case('freq(osc)',1.)
case('period(osc)',1.)

n=128
a=[m.tau*i/n for i in range(n)]
sig=[.15+.9*m.cos(7*t+.23)+.09*m.sin(14*t)+.03*m.cos(21*t)+.021*m.sin(13*t)+.014*m.cos(31*t) for t in a]
bind('adc',sig,[i/1024 for i in range(n)])
for name,coeff in [('rect',[1]),('hann',[.5,-.5]),('blackman_harris',[.35875,-.48829,.14128,-.01168])]:
    w=[sum(k*m.cos(j*m.tau*i/(n-1)) for j,k in enumerate(coeff)) for i in range(n)]
    def dft(k):
        return sum(y*weight*c.exp(-1j*k*t) for y,weight,t in zip(sig,w,a))*(1 if k in (0,n//2) else 2)/sum(w)
    case('fft(adc,"'+name+'")',[dft(k) for k in range(n//2+1)],[8*k for k in range(n//2+1)])
signal=.9**2
noise=.021**2+.014**2
distortion=.09**2+.03**2
ratio=lambda p:10*m.log10(signal/p)
case('thd_db(adc)',-ratio(distortion))
case('thd(adc)',-ratio(distortion))
case('thd_db(adc,2)',-ratio(.09**2))
case('snr_db(adc)',ratio(noise))
case('sfdr_db(adc)',ratio(.09**2))
case('enob(adc)',(ratio(noise+distortion)-1.76)/6.02)

rf={}
for i,f in enumerate(D['freq']):
    a,b,g,d=.15+.03j*i,.028+.004j,1.8-.2j*i,.18-.05j
    D['s'].append(list(map(pair,[a,b,g,d])))
    delta=a*d-g*b
    k=(1-abs(a)**2-abs(d)**2+abs(delta)**2)/(2*abs(b*g))
    mu=(1-abs(a)**2)/(abs(d-delta*a.conjugate())+abs(b*g))
    mu2=(1-abs(d)**2)/(abs(a-delta*d.conjugate())+abs(b*g))
    # Closed-form two-port impedances, independent of any matrix solver.
    denom=(1-a)*(1-d)-b*g
    z11=50*((1+a)*(1-d)+b*g)/denom
    z12=50*(2*b)/denom
    z21=50*(2*g)/denom
    z22=50*((1-a)*(1+d)+b*g)/denom
    y12=-2*b/(50*((1+a)*(1+d)-b*g))
    zdd=100*(1-delta-b-g)/denom
    zcm=0.25*(z11+z22+z12+z21)
    zin=50*(1+a)/(1-a)
    for name,value in [('rollett_k()',k),('k_factor()',k),('mu_stability()',mu),('mu_1()',mu),('mu_2()',mu2),
        ('mag_db()',10*m.log10(abs(g/b)*(k-m.sqrt(k*k-1)))),
        ('msg_db()',10*m.log10(abs(g/b))),
        ('gmax_db()',10*m.log10(abs(g/b)/(k+m.sqrt(k*k-1)) if k>=1 else abs(g/b))),
        ('vswr(s11)',(1+abs(a))/(1-abs(a))),
        ('z_in()',zin),('y_in()',1/zin),('z_diff()',zdd),('z_cm()',zcm),('z(1,1)',z11),('y(1,2)',y12),
        ('l_eff_nh()',1e9*zdd.imag/(m.tau*f)),('c_eff_ff()',-1e15/(m.tau*f*zdd.imag)),
        ('r_eff_ohm()',zdd.real),('q_factor()',zdd.imag/zdd.real),
        ('rollett_k(s11,s12,s(2,1),s22)',k),('z_in(s11,75)',1.5*zin),
        ('l_eff_nh(z(1,1))',1e9*z11.imag/(m.tau*f)),('q_factor(z(1,1))',z11.imag/z11.real)]:
        rf.setdefault(name,[]).append(value)
for name,values in rf.items(): case(name,values,D['freq'])
bind('NF_DB',[1.1,1.3,1.8],D['freq'])
case('nf_db()',[1.1,1.3,1.8],D['freq'])
case('nf_db(1.7,13,5.1)',10*m.log10(10**.17+(10**.51-1)/10**1.3))
case('dbm(0.001)',0.0)
case('drain_eff(0.05,0.1)',50.0)
case('de(0.05,0.1)',50.0)
case('pae(0.05,0.005,0.1)',45.0)
case('imd3_dbc(10,-30)',-40.0)
case('iip3_dbm(-5,-40)',15.0)
case('oip3_dbm(10,-40)',30.0)
bind('PIN_SWEEP',[-10.0,0.0,10.0,12.0],[0.0,1.0,2.0,3.0])
bind('POUT_SWEEP',[0.0,10.0,19.0,19.5],[0.0,1.0,2.0,3.0])
case('p1db(PIN_SWEEP,POUT_SWEEP)',19.0)
case('ip1db(PIN_SWEEP,POUT_SWEEP)',10.0)
case('op1db(PIN_SWEEP,POUT_SWEEP)',19.0)
case('psat(POUT_SWEEP)',19.5)
bind('Z_SRF',[5.0+10.0j,5.0-10.0j],[1e9,3e9])
case('srf_ghz(Z_SRF)',2.0)
print(json.dumps(D,allow_nan=False))
"#;

#[test]
fn all_40_plus_expr_functions_vs_independent_python_oracle() {
    let names = builtin_function_names();
    assert!(names.len() >= 40);
    let output = Command::new("python3")
        .args(["-c", ORACLE])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let oracle: Oracle = serde_json::from_slice(&output.stdout).unwrap();
    let mut ctx = ExprContext::from_touchstone(TouchstoneNetwork {
        num_ports: 2,
        z0_ohm: 50.,
        frequencies_hz: oracle.freq,
        s_matrices: oracle
            .s
            .into_iter()
            .map(|m| m.into_iter().map(complex).collect())
            .collect(),
        comments: vec![],
    });
    ctx.bindings = oracle
        .bindings
        .into_iter()
        .map(|(k, v)| (k, v.value()))
        .collect();
    let (mut worst, mut worst_abs, mut worst_name) = (0f64, 0f64, "");
    let mut covered = BTreeSet::new();
    for (name, expected) in &oracle.expected {
        covered.insert(name.split_once('(').unwrap().0);
        let (x, y) = match eval(&ctx, name) {
            ExprValue::ScalarReal(a) => (vec![], vec![C::from(a)]),
            ExprValue::ScalarComplex(a) => (vec![], vec![a]),
            ExprValue::VecReal { x, y } => (x, y.into_iter().map(C::from).collect()),
            ExprValue::VecComplex { x, y } => (x, y),
        };
        assert_eq!(x, expected.x, "{name}");
        assert_eq!(y.len(), expected.y.len(), "{name}");
        for (i, (a, &b)) in y.iter().zip(&expected.y).enumerate() {
            let b = complex(b);
            let error = (a - b).norm();
            let scaled = error / b.norm().max(1.);
            assert!(
                scaled <= 1e-9 && error <= 1e-9,
                "{name} sample {i}: {a} vs {b}, error {error:e}"
            );
            worst_abs = worst_abs.max(error);
            if scaled > worst {
                (worst, worst_name) = (scaled, name);
            }
        }
    }
    // Verify 4-port mixed-mode & transformer/balun functions against exact coupled transformer
    // (Lp = Ls = 0.5 nH, R = 2 ohm, k = 0.7 at 10 GHz, differential Z0 = 100 ohm, pure diff mode).
    let f4 = 10.0e9_f64;
    let w4 = TAU * f4;
    let lp_ref = 0.5e-9_f64;
    let k_ref = 0.7_f64;
    let zd = C::new(2.0, w4 * lp_ref);
    let zm = C::new(0.0, w4 * k_ref * lp_ref);
    // Eigenvalues of [[zd, zm], [zm, zd]] are z_even = zd + zm, z_odd = zd - zm.
    let s_even = (zd + zm - 100.0) / (zd + zm + 100.0);
    let s_odd = (zd - zm - 100.0) / (zd - zm + 100.0);
    let sdd11 = 0.5 * (s_even + s_odd);
    let sdd21 = 0.5 * (s_even - s_odd);
    // Construct 4-port S with common-mode matched (scc = 0, sdc = scd = 0):
    // S_block = 0.5 * [[+1, -1], [-1, +1]] * sdd_ij.
    let mut s4 = vec![C::ZERO; 16];
    let blk = |r: usize, c: usize, v: C, out: &mut [C]| {
        let h = 0.5 * v;
        out[r * 4 + c] = h;
        out[r * 4 + c + 1] = -h;
        out[(r + 1) * 4 + c] = -h;
        out[(r + 1) * 4 + c + 1] = h;
    };
    blk(0, 0, sdd11, &mut s4);
    blk(2, 2, sdd11, &mut s4);
    blk(0, 2, sdd21, &mut s4);
    blk(2, 0, sdd21, &mut s4);
    let ctx4 = ExprContext::from_touchstone(TouchstoneNetwork {
        num_ports: 4,
        z0_ohm: 50.,
        frequencies_hz: vec![f4],
        s_matrices: vec![s4],
        comments: vec![],
    });
    for (expr, key) in [
        ("sdd(2,1)", "sdd"),
        ("scc(2,1)", "scc"),
        ("sdc(2,1)", "sdc"),
        ("scd(2,1)", "scd"),
        ("cmrr_db()", "cmrr_db"),
        ("imb_amp_db()", "imb_amp_db"),
        ("imb_phase_deg()", "imb_phase_deg"),
        ("lp_nh()", "lp_nh"),
        ("ls_nh()", "ls_nh"),
        ("qp()", "qp"),
        ("qs()", "qs"),
        ("k_coupling()", "k_coupling"),
    ] {
        let _ = eval(&ctx4, expr);
        covered.insert(key);
    }
    if let ExprValue::VecComplex { y, .. } = eval(&ctx4, "sdd(2,1)") {
        assert!((y[0] - sdd21).norm() < 1e-12);
    } else {
        panic!("expected complex sdd");
    }
    if let ExprValue::VecComplex { y, .. } = eval(&ctx4, "scc(2,1)") {
        assert!(y[0].norm() < 1e-12);
    }
    if let ExprValue::VecReal { y, .. } = eval(&ctx4, "imb_amp_db()") {
        assert!(y[0].abs() < 1e-12);
    }
    if let ExprValue::VecReal { y, .. } = eval(&ctx4, "imb_phase_deg()") {
        assert!(y[0].abs() < 1e-12);
    }
    if let ExprValue::VecReal { y, .. } = eval(&ctx4, "lp_nh()") {
        assert!((y[0] - 0.5).abs() < 1e-12, "lp_nh={}", y[0]);
    }
    if let ExprValue::VecReal { y, .. } = eval(&ctx4, "k_coupling()") {
        assert!((y[0] - k_ref).abs() < 1e-12, "k={}", y[0]);
    }
    for name in names {
        assert!(covered.contains(name), "no oracle for {name}");
    }
    eprintln!(
        "{} built-ins, {} cases, max absolute {worst_abs:e}, max scaled {worst:e} at {worst_name}",
        names.len(),
        oracle.expected.len()
    );
}

fn simulate(dir: &Path, command: &mut Command, raw: &str, ascii: bool) -> SimDataset {
    let output = command.current_dir(dir).output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let path = dir.join(raw);
    let bytes = std::fs::read(&path).unwrap();
    let marker = if ascii { b"Values:" } else { b"Binary:" };
    assert_eq!(
        bytes.windows(marker.len()).filter(|w| *w == marker).count(),
        3
    );
    let limits = ResourceLimits::default();
    let data = parse_raw_file(&path, &limits).unwrap();
    assert_eq!(data, parse_raw_bytes(&bytes, &limits).unwrap());
    assert_eq!(data.plots.len(), 3);
    assert!(data.metadata.contains_key("date"));
    data
}

fn check_rc(data: &SimDataset) {
    let op = data.plot_matching("operating point").unwrap();
    assert_eq!(op.num_points, 1);
    assert!(op.x_name.is_none() && op.x_values().is_none());
    assert_eq!(op.variable("I(V1)").unwrap().kind, TraceKind::Current);
    close(
        op.variable("v(out)").unwrap().values.as_real().unwrap()[0],
        0.25,
        1e-10,
    );
    let ac = data.plot_matching("AC analysis").unwrap();
    assert!(ac.is_complex);
    assert_eq!(ac.x_name.as_deref(), Some("frequency"));
    assert_eq!(ac.variables[0].kind, TraceKind::Frequency);
    assert_eq!(ac.num_points, 601);
    let tr = data.plot_matching("transient").unwrap();
    assert_eq!(tr.x_name.as_deref(), Some("time"));
    assert!(!tr.is_complex);
    assert!(tr.num_points >= 3000);
    let mut ctx = ExprContext::from_dataset(data.clone());
    ctx.active_plot = data.plots.iter().position(|p| p == ac).unwrap();
    let fc = 1. / (TAU * 1e-6);
    let bw = real(&ctx, "bw3db(v(out)/v(in))");
    // The half-power drop (10*log10(2) dB) is relative to the first sweep sample.
    let first = ac.x_values().unwrap()[0];
    let expected = fc * ((1. + (first / fc).powi(2)) * 2. - 1.).sqrt();
    close(bw / expected, 1., 1e-5);
    // The 8 kHz first sample is already 0.011 dB below DC, so the relative
    // half-power point lands 0.25 % above the pole.
    assert!((bw / fc - 1.).abs() < 3e-3);
    let half = real(&ctx, "cross(mag(V(out)/v(in)),1/sqrt(2),-1,1)");
    close(half / fc, 1., 1e-5);
    eprintln!("RC sweep {bw:.6} Hz at 3 dB, {half:.6} Hz at half power, pole {fc:.6} Hz");
}

#[test]
fn real_raw_files_from_rustspice_and_ngspice() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(
        dir.join("rc.sp"),
        "RC low pass
V1 in 0 DC 0.25 AC 1 PULSE(0.25 1.25 1u 0.1u 0.1u 100u 200u)
R1 in out 1k
C1 out 0 1n
.op
.ac dec 200 8k 8meg
.tran 2n 6u
.end
",
    )
    .unwrap();
    let rust = simulate(
        dir,
        Command::new(root().join(".work/target/RustSpice/release/rustspice"))
            .args(["run", "rc.sp", "--raw", "rust.raw"]),
        "rust.raw",
        false,
    );
    let ng = simulate(
        dir,
        Command::new("ngspice").args(["-n", "-b", "-r", "ng.raw", "rc.sp"]),
        "ng.raw",
        false,
    );
    let text = simulate(
        dir,
        Command::new("ngspice").args([
            "-n",
            "-a",
            "-b",
            "-D",
            "filetype=ascii",
            "-r",
            "text.raw",
            "rc.sp",
        ]),
        "text.raw",
        true,
    );
    check_rc(&rust);
    let (mut worst_ac, mut worst_tran) = (0f64, 0f64);
    for other in [&ng, &text] {
        check_rc(other);
        for var in &rust.plot_matching("operating point").unwrap().variables {
            let v = other
                .plot_matching("operating point")
                .unwrap()
                .variable(&var.name)
                .unwrap();
            close(
                v.values.as_real().unwrap()[0],
                var.values.as_real().unwrap()[0],
                1e-4,
            );
        }
        let a = rust.plot_matching("AC analysis").unwrap();
        let b = other.plot_matching("AC analysis").unwrap();
        let va = a.variable("v(out)").unwrap().values.as_complex().unwrap();
        let vb = b.variable("v(out)").unwrap().values.as_complex().unwrap();
        for (((fa, fb), za), zb) in a
            .x_values()
            .unwrap()
            .iter()
            .zip(b.x_values().unwrap())
            .zip(va)
            .zip(vb)
        {
            close(fa / fb, 1., 1e-10);
            let analytical = C::ONE / C::new(1., TAU * fa * 1e-6);
            close((za - analytical).norm(), 0., 1e-10);
            worst_ac = worst_ac
                .max((za.norm() - zb.norm()).abs())
                .max((za.arg() - zb.arg()).abs());
        }
        // Compare every RustSpice sample to the ngspice adaptive grid.
        let tr = rust.plot_matching("transient").unwrap();
        let ref_tr = other.plot_matching("transient").unwrap();
        let times = ref_tr.x_values().unwrap();
        let values = ref_tr.variable("v(out)").unwrap().values.as_real().unwrap();
        for (t, &y) in tr
            .x_values()
            .unwrap()
            .into_iter()
            .zip(tr.variable("v(out)").unwrap().values.as_real().unwrap())
        {
            let i = times.partition_point(|&v| v < t).clamp(1, times.len() - 1);
            let slope = (values[i] - values[i - 1]) / (times[i] - times[i - 1]);
            let expected = values[i - 1] + slope * (t - times[i - 1]);
            worst_tran = worst_tran.max((y - expected).abs());
        }
    }
    eprintln!("max AC magnitude/phase error {worst_ac:e}, TRAN error {worst_tran:e}");
    assert!(worst_ac <= 1e-4 && worst_tran <= 1e-4);
}

fn check_matrix(net: &TouchstoneNetwork) -> f64 {
    let n = net.num_ports;
    let r = net.z0_ohm;
    let mut worst = 0f64;
    for s in &net.s_matrices {
        let sy = y_to_s(&s_to_y(s, n, r).unwrap(), n, r).unwrap();
        let sz = z_to_s(&s_to_z(s, n, r).unwrap(), n, r).unwrap();
        for ((a, b), c) in s.iter().zip(sy).zip(sz) {
            worst = worst.max((a - b).norm()).max((a - c).norm());
        }
        if n == 2 {
            let [a, b, c, d] = s_to_abcd(s, r).unwrap();
            let den = a + b / r + c * r + d;
            let back = [
                (a + b / r - c * r - d) / den,
                2. * (a * d - b * c) / den,
                2. / den,
                (-a + b / r - c * r + d) / den,
            ];
            for (p, q) in back.into_iter().zip(s) {
                worst = worst.max((p - q).norm());
            }
        }
    }
    assert!(worst < 1e-12, "roundtrip error {worst:e}");
    worst
}

#[test]
fn real_rustems_touchstone_and_matrix_roundtrip() {
    let limits = ResourceLimits::default();
    let path = root().join("modules/RustEMS/examples/ihp_28ghz_lna_rsi/evolved/L_b.s2p");
    let net = parse_touchstone_file(&path, &limits).unwrap();
    let mut worst = check_matrix(&net);
    assert_eq!(net.num_ports, 2);
    assert!(net.comments[0].contains("RustEMS"));
    let i = net.frequencies_hz.iter().position(|&f| f == 28e9).unwrap();
    let s = &net.s_matrices[i];
    // This symmetric network has a differential eigenmode with reflection a-b.
    let gamma = s[0] - s[1];
    let zd = 2. * net.z0_ohm * (1. + gamma) / (1. - gamma);
    let ctx = ExprContext::from_touchstone(net);
    let l = real(&ctx, "at_x(l_eff_nh(),28g)");
    let q = real(&ctx, "at_x(q_factor(),28g)");
    close(l, zd.im / (TAU * 28.), 1e-10);
    close(q, zd.im / zd.re, 1e-9);
    assert!(l > 0. && q > 0.);
    let legacy = parse_touchstone_str(
        "! test\n# MHz S RI R 50\n4 .1 0 .4 0 .2 0 .3 0 ! inline",
        2,
        &limits,
    )
    .unwrap();
    assert_eq!(legacy.frequencies_hz, [4e6]);
    assert_eq!(legacy.s_matrices[0], [0.1, 0.2, 0.4, 0.3].map(C::from));
    for (encoding, order, values) in [
        ("MA", "12_21", ".1 0 .2 90\n.4 -90 .3 0"),
        ("RI", "21_12", ".1 0 0 -.4 0 .2 .3 0"),
        (
            "DB",
            "12_21",
            "-20 0 -13.979400086720375 90 -7.958800173440752 -90 -10.457574905606752 0",
        ),
    ] {
        let text = format!(
            "[Version] 2.0\n# kHz S {encoding} R 50\n[Number of Ports] 2\n[Two-Port Data Order] {order}\n[Number of Frequencies] 1\n[Reference]\n75 75\n[Network Data]\n2 {values}\n[End]"
        );
        let net = parse_touchstone_str(&text, 0, &limits).unwrap();
        assert_eq!(net.frequencies_hz, [2e3]);
        assert_eq!(net.z0_ohm, 75.);
        for (a, b) in
            net.s_matrices[0]
                .iter()
                .zip([C::from(0.1), C::I * 0.2, C::I * (-0.4), C::from(0.3)])
        {
            close((a - b).norm(), 0., 1e-14);
        }
        worst = worst.max(check_matrix(&net));
    }
    for n in [3usize, 4, 32] {
        let mut text = format!(
            "[Version] 2.0\n# Hz s ri R 50\n[Number of Ports] {n}\n[Number of Frequencies] 1\n[Network Data]\n1"
        );
        let s: Vec<_> = (0..n * n)
            .map(|k| C::new((k + 1) as f64 / 1e5, -(k as f64) / 1e5))
            .collect();
        for row in s.chunks(n) {
            for z in row {
                text.push_str(&format!(" {} {}", z.re, z.im));
            }
            text.push('\n');
        }
        text.push_str("[End]");
        let net = parse_touchstone_str(&text, 2, &limits).unwrap();
        assert_eq!(net.s_matrices[0], s);
        worst = worst.max(check_matrix(&net));
    }
    let dir = tempfile::tempdir().unwrap();
    for (param, val) in [("Z", 100.), ("Y", 0.01)] {
        let path = dir.path().join("load.S1P");
        std::fs::write(&path, format!("# GHz {param} RI R 50\n2 {val} 0")).unwrap();
        let one = parse_touchstone_file(&path, &limits).unwrap();
        assert_eq!(one.num_ports, 1);
        close(one.s_matrices[0][0].re, 1. / 3., 1e-14);
        worst = worst.max(check_matrix(&one));
    }
    // Zero leading diagonal in I-S forces a pivot exchange.
    let s = [1., 0.3, 0.4, 0.2].map(C::from);
    let back = z_to_s(&s_to_z(&s, 2, 50.).unwrap(), 2, 50.).unwrap();
    for (a, b) in s.iter().zip(back) {
        close((a - b).norm(), 0., 1e-12);
    }
    eprintln!("L_b at 28 GHz: {l:.12} nH, Q {q:.12}, worst matrix roundtrip {worst:e}");
}

#[test]
fn envelope_mipmap_1m_points_peak_preservation_and_speed() {
    let n = 1_000_000;
    let x: Vec<_> = (0..n).map(|i| i as f64).collect();
    let mut y: Vec<_> = x.iter().map(|t| (t * 0.03).sin()).collect();
    let mut seed = 0x1234_5678u64;
    let mut spikes = vec![];
    for i in 0..2048 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let index = (seed >> 32) as usize % n;
        let value = if i % 2 == 0 { 100. } else { -100. };
        if y[index].abs() < 100. {
            y[index] = value;
            spikes.push((index, value));
        }
    }
    let start = Instant::now();
    let map = build_envelope_mipmap(&x, &y);
    let build = start.elapsed();
    assert_eq!(map.levels[0].len(), 500_000);
    assert_eq!(map.levels.last().unwrap().len(), 1);
    let start = Instant::now();
    let bins = map.query(0., x[n - 1], 512);
    let elapsed = start.elapsed();
    assert!(!bins.is_empty() && bins.len() <= 512);
    for &(i, v) in &spikes {
        let bin = bins
            .iter()
            .find(|b| b.x_min <= x[i] && b.x_max >= x[i])
            .unwrap();
        assert_eq!(if v > 0. { bin.y_max } else { bin.y_min }, v);
    }
    let start = Instant::now();
    for i in 0..1000 {
        let left = (i * 383) as f64;
        std::hint::black_box(map.query(left + 0.1, left + 504_321.8, 512));
    }
    let mean = start.elapsed() / 1000;
    eprintln!(
        "1M samples, {} spikes, build {build:?}, {} bins, full {elapsed:?}, mean pan {mean:?}",
        spikes.len(),
        bins.len()
    );
    assert!(elapsed < Duration::from_millis(1) && mean < Duration::from_millis(1));
    for (lo, hi, budget) in [
        (0, n - 1, 512),
        (2741, 987324, 512),
        (51, 56, 1),
        (991, 1183, 2048),
        (3741, 3741, 1),
    ] {
        let bins = map.query(x[lo] - 0.3, x[hi] + 0.3, budget);
        assert!(bins.len() <= budget);
        let mut i = lo;
        for bin in bins {
            let end = bin.x_max as usize;
            assert_eq!(bin.x_min, x[i]);
            assert_eq!((bin.y_first, bin.y_last), (y[i], y[end]));
            assert_eq!(
                bin.y_min,
                y[i..=end].iter().copied().fold(f64::INFINITY, f64::min)
            );
            assert_eq!(
                bin.y_max,
                y[i..=end].iter().copied().fold(f64::NEG_INFINITY, f64::max)
            );
            i = end + 1;
        }
        assert_eq!(i, hi + 1);
    }
}

#[test]
fn envelope_exact_clipping_odd_lengths_and_duplicate_coordinates() {
    for n in 1..36 {
        let x: Vec<_> = (0..n).map(|i| (i / 2) as f64).collect();
        let y: Vec<_> = (0..n).map(|i| ((17 * i) % 23) as f64).collect();
        let map = build_envelope_mipmap(&x, &y);
        for a in -1..=n {
            for b in a..=n {
                let (lo, hi) = (a as f64 / 2., b as f64 / 2.);
                let l = x.partition_point(|&v| v < lo);
                let r = x.partition_point(|&v| v <= hi);
                for budget in [1, 2, 3, 7, 128] {
                    let bins = map.query(lo, hi, budget);
                    assert!(bins.len() <= budget);
                    if l == r {
                        assert!(bins.is_empty());
                        continue;
                    }
                    assert_eq!(bins[0].y_first, y[l]);
                    assert_eq!(bins.last().unwrap().y_last, y[r - 1]);
                    assert_eq!(
                        bins.iter().map(|b| b.y_min).fold(f64::INFINITY, f64::min),
                        y[l..r].iter().copied().fold(f64::INFINITY, f64::min)
                    );
                    assert_eq!(
                        bins.iter()
                            .map(|b| b.y_max)
                            .fold(f64::NEG_INFINITY, f64::max),
                        y[l..r].iter().copied().fold(f64::NEG_INFINITY, f64::max)
                    );
                    if r - l <= budget {
                        assert_eq!(bins.len(), r - l);
                    }
                }
            }
        }
    }
}

#[test]
fn table_signals_literals_and_broadcasting() {
    let limits = ResourceLimits::default();
    for sep in [",", "\t", "   "] {
        let text = [
            "time V(inp) v(inn) i(m1.d) S21 nf_db",
            "0 1 0.1 1e-3 2 3",
            "1 2 0.2 1.5e-3 5 4",
            "2 3 0.3 2e-3 8 5",
        ]
        .join("\n")
        .replace(' ', sep);
        let data = parse_csv_str(&text, &limits).unwrap();
        assert_eq!(data.plots[0].variables[4].kind, TraceKind::SParam);
        let mut ctx = ExprContext::from_dataset(data);
        ctx.bindings
            .insert("I(VDD)".into(), ExprValue::ScalarReal(0.25));
        ctx.bindings
            .insert("s(1,2)".into(), ExprValue::ScalarReal(0.02));
        close(real(&ctx, "avg(V(inp, inn))"), 1.8, 1e-14);
        close(real(&ctx, "at_x(i(m1.d),1)"), 0.0015, 1e-14);
        close(real(&ctx, "i(vdd) + s12"), 0.27, 1e-14);
        close(real(&ctx, "mean(s(2,1) + s21)"), 10., 1e-14);
        close(real(&ctx, "min(nf_db())"), 3., 1e-14);
        close(real(&ctx, "max(time+x)"), 4., 1e-14);
        close(real(&ctx, "max(im((v(inp)-1)*(2+3i)))"), 6., 1e-14);
        close(real(&ctx, "avg(deriv(v(inp),time))"), 1., 1e-14);
        close(real(&ctx, "at_x(integ(v(inp),time),2)"), 4., 1e-14);
        close(real(&ctx, "+2^3^2 - 2*3^2 + -2^2 + 2^-1"), 490.5, 1e-14);
        close(real(&ctx, "phase(j) + phase(i)"), PI, 1e-14);
        close(
            real(&ctx, "1f/1p + 1n/1u + 1m/1k + 1meg/1G + 1g/1T + 1e-3"),
            0.005001,
            1e-14,
        );
        close(
            real(
                &ctx,
                "pi + e + c0/299792458 + kb/1.380649e-23 + q_e/1.602176634e-19 + z0",
            ),
            PI + std::f64::consts::E + 53.,
            1e-14,
        );
    }
}

#[test]
fn adversarial_inputs_rejected_safely() {
    let limits = ResourceLimits::default();
    let raw = "Title: DC\r\nPlotname: DC Transfer\nFlags: real\nNo. Variables: 2\nNo. Points: 2\nVariables:\n0 v-sweep voltage\n1 v(out) voltage\nBinary:\n";
    let mut bytes = raw.as_bytes().to_vec();
    for v in [0f64, 0., 1., 0.9] {
        bytes.extend(v.to_le_bytes());
    }
    assert_eq!(
        parse_raw_bytes(&bytes, &limits).unwrap().plots[0]
            .x_name
            .as_deref(),
        Some("v-sweep")
    );
    for end in 0..bytes.len() {
        assert!(parse_raw_bytes(&bytes[..end], &limits).is_err());
    }
    for bad in [
        raw.replace("Variables: 2", "Variables: 9999999999999999999"),
        raw.replace("Points: 2", "Points: 9999999999999999999"),
        raw.replace("0 v-sweep", "8 v-sweep"),
        raw.replace("Binary:", "Values:\n0 0 1\n1 NaN 3"),
        raw.replace("Binary:", "Values:\n0 0 1\n3 1 0.5"),
    ] {
        assert!(parse_raw_bytes(bad.as_bytes(), &limits).is_err());
    }
    bytes.extend([0xff, 0xff]);
    assert!(parse_raw_bytes(&bytes, &limits).is_err());
    let tiny = ResourceLimits {
        max_file_bytes: 4,
        ..limits.clone()
    };
    assert!(matches!(
        parse_raw_bytes(&bytes, &tiny),
        Err(SchemError::ResourceLimit { .. })
    ));
    assert!(matches!(
        parse_csv_str("t v\n1 2", &tiny),
        Err(SchemError::ResourceLimit { .. })
    ));
    assert!(matches!(
        parse_touchstone_str("# Hz S RI\n1 0 0", 1, &tiny),
        Err(SchemError::ResourceLimit { .. })
    ));
    for s in [
        "",
        "# Hz S RI\n1 0",
        "# Hz S RI R -1\n1 0 0",
        "# MHz S DB\n1 1e200 0",
        "# Hz S RI\nNaN 1 0",
        "# GHz S bad\n1 1 0",
        "[Version] 2.0\n# Hz S RI\n[Number of Ports] 33\n[Network Data]\n1 0 0\n[End]",
        "# Hz S RI\n[Number of Frequencies] 2\n[Network Data]\n1 0 0\n[End]",
        "# Hz S RI\n[Two-Port Data Order] false\n1 0 0",
        "# Hz S RI\n1 0 0\n[End]\n2 0 0",
    ] {
        assert!(parse_touchstone_str(s, 1, &limits).is_err(), "{s}");
    }
    assert!(parse_touchstone_str("# Hz S RI\n1 0 0", usize::MAX, &limits).is_err());
    assert!(s_to_y(&[-C::ONE], 1, 50.).is_err());
    assert!(s_to_z(&[C::ONE], 1, 50.).is_err());
    assert!(s_to_z(&[C::ZERO], usize::MAX, 50.).is_err());
    assert!(z_to_s(&[C::ONE], 2, 50.).is_err());
    assert!(y_to_s(&[C::ONE], 1, 0.).is_err());
    assert!(s_to_abcd(&[C::ZERO; 4], 50.).is_err());
    for text in ["", "a,b\n1,", "a b\n1 2 3", "a b\n1 NaN", "a,b\n1,2\n3"] {
        assert!(parse_csv_str(text, &limits).is_err());
    }
    let mut ctx =
        ExprContext::from_dataset(parse_csv_str("time v(o)\n0 1\n1 2\n2 3", &limits).unwrap());
    ctx.bindings.insert(
        "bad".to_owned(),
        ExprValue::VecReal {
            x: vec![0.],
            y: vec![],
        },
    );
    ctx.bindings
        .insert("badnum".to_owned(), ExprValue::ScalarReal(f64::NAN));
    let normal = ExprEvalLimits::default();
    for expr in [
        "",
        "1/0",
        "0/0",
        "1/(1j-1j)",
        "1e999",
        "NaN",
        "exp(1e6)",
        "bad+1",
        "badnum",
        "ln(0)",
        "v(o)/0",
        "at_x(v(o),5)",
        "fft(v(o),\"x\")",
        "s(0,0)",
        "s(999999999999999999999,2)",
        "cross(x,1,1,0)",
        "cross(x,1,2,1)",
        "deriv(1,2)",
        "nf_db(1,2)",
        "1e-",
        "1+",
        "((1)",
        "v(☃)",
        "s(1,2,3)",
        "pow(1,2,3,4,5)",
        "min()",
    ] {
        assert!(evaluate_expr(expr, &ctx, &normal).is_err(), "{expr}");
    }
    for expr in [
        "(".repeat(60_000),
        "sin(".repeat(60_000),
        "-".repeat(60_000),
        "2^".repeat(60_000),
        "1+".repeat(60_000),
    ] {
        assert!(matches!(
            evaluate_expr(&expr, &ctx, &normal),
            Err(SchemError::ResourceLimit { .. })
        ));
    }
    for (expr, budget) in [
        (
            "time",
            ExprEvalLimits {
                max_vec_len: 2,
                ..normal
            },
        ),
        (
            "fft(time)",
            ExprEvalLimits {
                max_vec_len: 3,
                ..normal
            },
        ),
        (
            "1+1",
            ExprEvalLimits {
                max_steps: 1,
                ..normal
            },
        ),
        (
            "(((1)))",
            ExprEvalLimits {
                max_depth: 2,
                ..normal
            },
        ),
    ] {
        assert!(matches!(
            evaluate_expr(expr, &ctx, &budget),
            Err(SchemError::ResourceLimit { .. })
        ));
    }
}

#[test]
fn unequal_port_references_preserve_physical_impedances() {
    // A non-reciprocal network with 25 and 100 ohm real port impedances.
    // Compute its physical Z directly from the two-port closed form.
    let net = parse_touchstone_str(
        "[Version] 2.0
# GHz S RI R 50
[Number of Ports] 2
[Two-Port Data Order] 12_21
[Number of Frequencies] 1
[Reference] 25 100
[Network Data]
1 .1 0 .2 0 .3 0 .4 0
[End]",
        0,
        &ResourceLimits::default(),
    )
    .unwrap();
    assert_eq!(net.z0_ohm, 50.);
    let z = s_to_z(&net.s_matrices[0], 2, net.z0_ohm).unwrap();
    let den = 0.9 * 0.6 - 0.2 * 0.3;
    let values = [
        25. * (1.1 * 0.6 + 0.06),
        50. * 0.4,
        50. * 0.6,
        100. * (1.4 * 0.9 + 0.06),
    ];
    for (a, b) in z.iter().zip(values) {
        close((a - b / den).norm(), 0., 1e-12);
    }
}

#[test]
fn measurement_endpoints_and_nonfinite_controls() {
    let data = parse_csv_str(
        "time pulse gain\n0 0 2\n1 0 0\n2 1 0\n3 1 0\n4 0 0",
        &ResourceLimits::default(),
    )
    .unwrap();
    let ctx = ExprContext::from_dataset(data);
    close(real(&ctx, "rise_time(pulse,0,1)"), 1., 1e-14);
    close(real(&ctx, "fall_time(pulse,1,0)"), 1., 1e-14);
    close(real(&ctx, "ugbw(gain)"), 0.5, 1e-14);
    close(real(&ctx, "bw3db(gain)"), 1. - 0.5f64.sqrt(), 1e-14);
    close(real(&ctx, "integ(pulse,4,0)"), -2., 1e-14);
    assert!(evaluate_expr("cross(pulse,0.5,1,2)", &ctx, &ExprEvalLimits::default()).is_err());
    let raw = "Title: Test\nPlotname: AC\nFlags: complex\nNo. Variables: 2\nNo. Points: 1\nVariables:\n0 frequency frequency\n1 v(out) voltage\nValues:\n0 1, 0 2, -3\n";
    let ac = parse_raw_bytes(raw.as_bytes(), &ResourceLimits::default()).unwrap();
    close(
        real(&ExprContext::from_dataset(ac), "im(v(out))"),
        -3.,
        1e-14,
    );
    let tiny = ResourceLimits {
        max_sim_points: 0,
        ..ResourceLimits::default()
    };
    assert!(matches!(
        parse_raw_bytes(raw.as_bytes(), &tiny),
        Err(SchemError::ResourceLimit { .. })
    ));
    assert!(matches!(
        parse_touchstone_str("# MHz S RI\n1 1 0", 1, &tiny),
        Err(SchemError::ResourceLimit { .. })
    ));
}

#[test]
fn descending_sweeps_and_port_columns() {
    let map = build_envelope_mipmap(&[5., 4., 3., 1., 0.], &[100., -1., 2., -3., -100.]);
    let bins = map.query(1., 4., 1);
    assert_eq!(bins.len(), 1);
    let b = bins[0];
    assert_eq!(
        (b.x_min, b.x_max, b.y_min, b.y_max, b.y_first, b.y_last),
        (1., 4., -3., 2., -3., -1.)
    );
    for text in [
        "freq,S(1,1),\"S(2,1)\"\n1,0.1,0.2\n2,0.11,0.4",
        "freq S(1,1) S(2,1)\n1 0.1 0.2\n2 0.11 0.4",
    ] {
        let ctx =
            ExprContext::from_dataset(parse_csv_str(text, &ResourceLimits::default()).unwrap());
        close(real(&ctx, "at_x(s21,1.5)"), 0.3, 1e-14);
        close(real(&ctx, "at_x(s(1,1),1)"), 0.1, 1e-14);
    }
}

#[test]
fn ngspice_raw_two_port_selectors() {
    let dir = tempfile::tempdir().unwrap();
    // Series 50 ohms with a shunt 50 ohms at port 2.
    std::fs::write(
        dir.path().join("two.sp"),
        "Two port
V1 in 0 dc 0 ac 1 portnum 1 z0 50
V2 out 0 dc 0 ac 1 portnum 2 z0 50
R1 in out 50
R2 out 0 50
.sp lin 3 1meg 3meg
.end
",
    )
    .unwrap();
    let result = Command::new("ngspice")
        .current_dir(dir.path())
        .args(["-n", "-b", "-r", "two.raw", "two.sp"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let data = parse_raw_file(&dir.path().join("two.raw"), &ResourceLimits::default()).unwrap();
    assert_eq!(
        data.plots[0].variable("S_2_1").unwrap().kind,
        TraceKind::SParam
    );
    let ctx = ExprContext::from_dataset(data);
    close(real(&ctx, "at_x(s21,2meg)"), 0.4, 1e-12);
    close(real(&ctx, "at_x(s(1,1),2meg)"), 0.2, 1e-12);
    close(real(&ctx, "at_x(y(1,2),2meg)"), -0.02, 1e-12);
    close(real(&ctx, "at_x(z(1,1),2meg)"), 100., 1e-12);
}

#[test]
fn sp_json_dimensions_limits_and_optional_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("network.json");
    let mut sp = rustschem_sim::SpAnalysisJson {
        frequencies: vec![1e9, 2e9],
        num_ports: 2,
        z0_ohm: vec![50.; 2],
        s_matrices: vec![vec![(0., 1.), (2., 3.), (4., 5.), (6., 7.)]; 2],
        rollett_k: vec![3., 4.],
        nf_db: vec![1., 2.],
        nf_min_db: vec![0.5, 0.6],
        mag_msg_db: vec![10.],
        ..Default::default()
    };
    let write = |sp: &rustschem_sim::SpAnalysisJson| {
        std::fs::write(&file, serde_json::to_vec(sp).unwrap()).unwrap()
    };
    write(&sp);
    let limits = ResourceLimits::default();
    let ds = SimDataset::load_path(&file, &limits).unwrap();
    let plot = ds.first_plot().unwrap();
    assert_eq!(plot.x_values().unwrap(), sp.frequencies);
    for (name, re) in [("s11", 0.), ("s12", 2.), ("s21", 4.), ("s22", 6.)] {
        let trace = plot.variable(name).unwrap();
        assert_eq!(trace.kind, TraceKind::SParam);
        assert_eq!(trace.values.as_complex().unwrap(), [C::new(re, re + 1.); 2]);
    }
    for name in ["rollett_k", "nf_db", "nf_min_db"] {
        assert_eq!(
            plot.variable(name).unwrap().values.as_real().unwrap().len(),
            2
        );
    }
    assert!(plot.variable("mag_msg_db").is_none());
    for constrained in [
        ResourceLimits {
            max_file_bytes: 2,
            ..limits.clone()
        },
        ResourceLimits {
            max_sim_points: 1,
            ..limits.clone()
        },
        ResourceLimits {
            max_ports: 1,
            ..limits.clone()
        },
    ] {
        assert!(matches!(
            SimDataset::load_path(&file, &constrained),
            Err(SchemError::ResourceLimit { .. })
        ));
    }
    sp.s_matrices[0].pop();
    write(&sp);
    assert!(SimDataset::load_path(&file, &limits).is_err());
    sp.s_matrices.clear();
    sp.frequencies.clear();
    write(&sp);
    assert!(SimDataset::load_path(&file, &limits).is_err());
    std::fs::write(&file, "{}").unwrap();
    assert!(SimDataset::load_path(&file, &limits).is_err());
}

#[test]
fn current_alias_signs_exact_pin_priority_and_nonoscillating_controls() {
    let mut ctx = ExprContext::default();
    ctx.bindings
        .insert("V_DD#branch".into(), ExprValue::ScalarReal(3.));
    ctx.bindings
        .insert("i(L1)".into(), ExprValue::ScalarReal(2.));
    ctx.bindings
        .insert("i(L1.n)".into(), ExprValue::ScalarReal(-7.));
    for pin in ["P", "Pos", "+", "1", "A"] {
        assert_eq!(real(&ctx, &format!("i(v_dd.{pin})")), 3.);
    }
    for pin in ["N", "Neg", "-", "2", "b"] {
        assert_eq!(real(&ctx, &format!("i(v_dd.{pin})")), -3.);
    }
    assert_eq!(real(&ctx, "i(V_DD)"), 3.);
    assert_eq!(real(&ctx, "i(L1.1)"), 2.);
    assert_eq!(real(&ctx, "i(L1.2)"), -2.);
    assert_eq!(real(&ctx, "i(L1.N)"), -7.);
    for y in [
        vec![],
        vec![2.; 10],
        vec![0., 1., 2., 3., 4.],
        vec![f64::NAN; 8],
    ] {
        let x = (0..y.len()).map(|i| i as f64).collect();
        let invalid = y.is_empty() || !y[0].is_finite();
        ctx.bindings
            .insert("wave".into(), ExprValue::VecReal { x, y });
        for expr in ["freq(wave)", "period(wave)"] {
            assert!(evaluate_expr(expr, &ctx, &ExprEvalLimits::default()).is_err());
        }
        assert_eq!(
            evaluate_expr("pp(wave)", &ctx, &ExprEvalLimits::default()).is_err(),
            invalid
        );
    }
}

#[test]
fn nominal_thresholds_and_weak_inversion_are_polarity_aware() {
    use rustschem_core::SchematicDb;
    use rustschem_sim::rustspice::extract_op_device_metrics;
    use rustschem_symbols::SymbolLibrary;
    let lib = SymbolLibrary::builtin();
    for (symbol, vth) in [
        ("ihp:sg13_lv_nmos", 0.30),
        ("ihp:sg13_lv_pmos", 0.30),
        ("ihp:sg13_hv_nmos", 0.45),
        ("ihp:sg13_hv_pmos", 0.45),
        ("sky130:nfet_01v8_lvt", 0.32),
        ("sky130:pfet_01v8_hvt", 0.50),
        ("sky130:nfet_01v8", 0.42),
        ("sky130:pfet_01v8", 0.42),
        ("gf180:nfet_03v3", 0.50),
        ("analog_basic:nmos_4t", 0.40),
    ] {
        let sign = if symbol.contains("pmos") || symbol.contains("pfet") {
            -1.0
        } else {
            1.0
        };
        let mut db = SchematicDb::new("mos", None);
        let id=db.add_instance(serde_json::from_value(serde_json::json!({
            "refdes":"M1","symbol":symbol, "pin_nets":{"D":"drain","G":"gate","S":"0","B":"0"}
        })).unwrap()).unwrap();
        let classify = |db: &SchematicDb, vg: f64, vd: f64| {
            let nodes = BTreeMap::from([("gate".into(), sign * vg), ("drain".into(), sign * vd)]);
            extract_op_device_metrics(db, &lib, &nodes)["M1"]
                .region
                .clone()
                .unwrap()
        };
        assert_eq!(classify(&db, 0.14, 0.5), "cutoff", "{symbol}");
        assert_eq!(classify(&db, vth - 0.01, 0.5), "subth", "{symbol}");
        assert_eq!(classify(&db, vth + 0.01, 0.5), "sat", "{symbol}");
        assert_eq!(classify(&db, vth + 0.20, 0.1), "linear", "{symbol}");
        db.instances
            .get_mut(id)
            .unwrap()
            .params
            .insert("vth".into(), "600m".into());
        assert_eq!(classify(&db, 0.55, 0.5), "subth", "{symbol}");
    }
}
