v {xschem version=3.4.5 file_version=1.2}
G {}
K {}
V {}
S {}
E {}
L 4 -220 -300 260 -300 {dash=4}
T {RC low-pass: R1 = 1k, C1 = 1u, fc = 1/(2*pi*R1*C1) = 159.155 Hz} -220 -340 0 0 0.4 0.4 {}
N 0 -80 0 -40 {lab=in}
N 0 -80 40 -80 {lab=in}
N 120 -80 160 -80 {lab=out}
N 160 -80 160 -40 {lab=out}
N 0 40 0 80 {lab=GND}
N 0 80 200 80 {lab=GND}
N 160 40 160 80 {lab=GND}
C {devices/vsource.sym} 0 0 0 0 {name=V1 value="DC \{VIN\} AC 1" savecurrent=false}
C {devices/res.sym} 80 -80 1 0 {name=R1
value=1k
footprint=1206
device=resistor
m=1}
C {devices/capa.sym} 160 0 0 0 {name=C1
m=1
value=1u
footprint=1206
device="ceramic capacitor"}
C {devices/gnd.sym} 200 80 0 0 {name=l1 lab=GND}
C {devices/lab_pin.sym} 0 -80 0 0 {name=p1 sig_type=std_logic lab=in}
C {devices/lab_pin.sym} 160 -80 2 0 {name=p2 sig_type=std_logic lab=out}
C {devices/code_shown.sym} -220 -260 0 0 {name=s1 only_toplevel=false value="
.param VIN=1
.op
.ac dec 20 1 100k
.tran 1u 5m uic
"}
