v {xschem version=3.4.5 file_version=1.2}
G {}
K {}
V {}
S {}
E {}
N -120 20 -100 20 {lab=VSS}
N -140 -20 -140 -40 {lab=bias}
N -140 60 -140 80 {lab=VSS}
N -200 20 -220 20 {lab=bias}
N -300 -160 -300 -140 {lab=bias}
N -300 -240 -300 -260 {lab=VDD}
N -40 -140 -60 -140 {lab=inp}
N -40 -300 -60 -300 {lab=n1}
N -420 -160 -420 -140 {lab=VSS}
N -420 -240 -420 -260 {lab=VDD}
N -560 -160 -560 -140 {lab=VSS}
N -560 -240 -560 -260 {lab=inp}
N -700 -160 -700 -140 {lab=VSS}
N -700 -240 -700 -260 {lab=inn}
N 150 -20 150 -40 {lab=tail}
N 150 60 150 80 {lab=VSS}
N 170 20 190 20 {lab=VSS}
N 20 -100 20 -80 {lab=tail}
N 20 -180 20 -200 {lab=n1}
N 20 -260 20 -240 {lab=n1}
N 20 -340 20 -360 {lab=VDD}
N 220 -140 200 -140 {lab=VSS}
N 220 -300 200 -300 {lab=VDD}
N 240 -100 240 -80 {lab=tail}
N 240 -180 240 -200 {lab=out}
N 240 -260 240 -240 {lab=out}
N 240 -340 240 -360 {lab=VDD}
N 300 -140 320 -140 {lab=inn}
N 300 -300 320 -300 {lab=n1}
N 40 -140 60 -140 {lab=VSS}
N 40 -300 60 -300 {lab=VDD}
N 420 -100 420 -80 {lab=VSS}
N 420 -180 420 -200 {lab=out}
N 90 20 70 20 {lab=bias}
C {sg13g2_pr/sg13_lv_pmos.sym} 0 -300 0 0 {name=M3
l=0.5u
w=4u
ng=1
m=1
model=sg13_lv_pmos
spiceprefix=X
}
C {devices/lab_pin.sym} 20 -360 3 0 {name=l1 sig_type=std_logic lab=VDD}
C {devices/lab_pin.sym} 20 -240 1 0 {name=l2 sig_type=std_logic lab=n1}
C {devices/lab_pin.sym} -60 -300 2 0 {name=l3 sig_type=std_logic lab=n1}
C {devices/lab_pin.sym} 60 -300 0 0 {name=l4 sig_type=std_logic lab=VDD}
C {sg13g2_pr/sg13_lv_pmos.sym} 260 -300 0 1 {name=M4
l=0.5u
w=4u
ng=1
m=1
model=sg13_lv_pmos
spiceprefix=X
}
C {devices/lab_pin.sym} 240 -360 3 0 {name=l5 sig_type=std_logic lab=VDD}
C {devices/lab_pin.sym} 240 -240 1 0 {name=l6 sig_type=std_logic lab=out}
C {devices/lab_pin.sym} 320 -300 0 0 {name=l7 sig_type=std_logic lab=n1}
C {devices/lab_pin.sym} 200 -300 2 0 {name=l8 sig_type=std_logic lab=VDD}
C {sg13g2_pr/sg13_lv_nmos.sym} 0 -140 0 0 {name=M1
l=0.5u
w=2u
ng=1
m=1
model=sg13_lv_nmos
spiceprefix=X
}
C {devices/lab_pin.sym} 20 -200 3 0 {name=l9 sig_type=std_logic lab=n1}
C {devices/lab_pin.sym} -60 -140 2 0 {name=l10 sig_type=std_logic lab=inp}
C {devices/lab_pin.sym} 20 -80 1 0 {name=l11 sig_type=std_logic lab=tail}
C {devices/lab_pin.sym} 60 -140 0 0 {name=l12 sig_type=std_logic lab=VSS}
C {sg13g2_pr/sg13_lv_nmos.sym} 260 -140 0 1 {name=M2
l=0.5u
w=2u
ng=1
m=1
model=sg13_lv_nmos
spiceprefix=X
}
C {devices/lab_pin.sym} 240 -200 3 0 {name=l13 sig_type=std_logic lab=out}
C {devices/lab_pin.sym} 320 -140 0 0 {name=l14 sig_type=std_logic lab=inn}
C {devices/lab_pin.sym} 240 -80 1 0 {name=l15 sig_type=std_logic lab=tail}
C {devices/lab_pin.sym} 200 -140 2 0 {name=l16 sig_type=std_logic lab=VSS}
C {sg13g2_pr/sg13_lv_nmos.sym} 130 20 0 0 {name=M5
l=1u
w=4u
ng=1
m=1
model=sg13_lv_nmos
spiceprefix=X
}
C {devices/lab_pin.sym} 150 -40 3 0 {name=l17 sig_type=std_logic lab=tail}
C {devices/lab_pin.sym} 70 20 2 0 {name=l18 sig_type=std_logic lab=bias}
C {devices/lab_pin.sym} 150 80 1 0 {name=l19 sig_type=std_logic lab=VSS}
C {devices/lab_pin.sym} 190 20 0 0 {name=l20 sig_type=std_logic lab=VSS}
C {sg13g2_pr/sg13_lv_nmos.sym} -160 20 0 0 {name=M6
l=1u
w=4u
ng=1
m=1
model=sg13_lv_nmos
spiceprefix=X
}
C {devices/lab_pin.sym} -140 -40 3 0 {name=l21 sig_type=std_logic lab=bias}
C {devices/lab_pin.sym} -220 20 2 0 {name=l22 sig_type=std_logic lab=bias}
C {devices/lab_pin.sym} -140 80 1 0 {name=l23 sig_type=std_logic lab=VSS}
C {devices/lab_pin.sym} -100 20 0 0 {name=l24 sig_type=std_logic lab=VSS}
C {devices/vsource.sym} -420 -200 0 0 {name=V_DD value="DC 1.2" savecurrent=false}
C {devices/vdd.sym} -420 -260 0 0 {name=l20 lab=VDD}
C {devices/gnd.sym} -420 -140 0 0 {name=l21 lab=VSS}
C {devices/vsource.sym} -560 -200 0 0 {name=V_INP value="DC 0.6 AC 0.5" savecurrent=false}
C {devices/ipin.sym} -560 -260 0 0 {name=p1 lab=inp}
C {devices/lab_pin.sym} -560 -140 1 0 {name=l25 sig_type=std_logic lab=VSS}
C {devices/vsource.sym} -700 -200 0 0 {name=V_INN value="DC 0.6 AC 0.5 180" savecurrent=false}
C {devices/ipin.sym} -700 -260 0 0 {name=p2 lab=inn}
C {devices/lab_pin.sym} -700 -140 1 0 {name=l26 sig_type=std_logic lab=VSS}
C {devices/isource.sym} -300 -200 0 0 {name=I_BIAS value="DC 20u"}
C {devices/lab_pin.sym} -300 -260 3 0 {name=l27 sig_type=std_logic lab=VDD}
C {devices/lab_pin.sym} -300 -140 1 0 {name=l28 sig_type=std_logic lab=bias}
C {devices/capa.sym} 420 -140 0 0 {name=C_L m=1 value=50f footprint=1206 device="ceramic capacitor"}
C {devices/opin.sym} 420 -200 0 0 {name=p3 lab=out}
C {devices/lab_pin.sym} 420 -80 1 0 {name=l29 sig_type=std_logic lab=VSS}
C {devices/code_shown.sym} -700 -520 0 0 {name=s1 only_toplevel=false value="
.lib cornerMOSlv.lib mos_tt
.param VCM=0.6
.op
.ac dec 20 1 10G"}
T {IHP SG13G2 5-transistor OTA with diode-connected bias (clean-room fixture)} -700 -580 0 0 0.4 0.4 {}
B 4 -720 -480 -600 -470 {fill=true}
