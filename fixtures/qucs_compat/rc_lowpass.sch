<Qucs Schematic 26.1.1>
<Properties>
  <View=0,0,800,600,1,0,0>
  <Grid=10,10,1>
  <DataSet=rc_lowpass.dat>
  <DataDisplay=rc_lowpass.dpl>
  <OpenDisplay=1>
  <showFrame=0>
</Properties>
<Symbol>
</Symbol>
<Components>
  <Vdc V1 1 100 300 18 -26 0 1 "1 V" 1>
  <Vac V2 1 100 200 18 -26 0 1 "1 V" 1 "1 kHz" 0 "0" 0 "0" 0>
  <R R1 1 200 140 -26 15 0 0 "1 kOhm" 1 "26.85" 0 "0.0" 0 "0.0" 0 "26.85" 0 "european" 0>
  <C C1 1 300 230 17 -26 0 1 "1 uF" 1 "" 0 "neutral" 0>
  <GND * 1 100 360 0 0 0 0>
  <GND * 1 300 290 0 0 0 0>
  <.DC DC1 1 460 100 0 39 0 0 "26.85" 0 "0.001" 0 "1 pA" 0 "1 uV" 0 "no" 0 "150" 0 "no" 0 "none" 0 "CroutLU" 0>
  <.AC AC1 1 460 200 0 39 0 0 "log" 1 "1 Hz" 1 "100 kHz" 1 "101" 1 "no" 0>
  <.TR TR1 1 460 320 0 63 0 0 "lin" 1 "0" 1 "5 ms" 1 "5001" 0 "Trapezoidal" 0 "2" 0 "1 ns" 0 "1e-16" 0 "150" 0 "0.001" 0 "1 pA" 0 "1 uV" 0 "26.85" 0 "1e-3" 0 "1e-6" 0 "1" 0 "CroutLU" 0 "no" 0 "no" 0 "0" 0>
  <Eqn Eqn1 1 460 480 -28 15 0 0 "Rval=1k" 1 "Cval=1u" 1 "fc=1/(6.283185307179586*Rval*Cval)" 1 "yes" 0>
</Components>
<Wires>
  <100 230 100 270 "" 0 0 0 "">
  <100 140 100 170 "in" 80 110 10 "">
  <100 140 170 140 "" 0 0 0 "">
  <230 140 300 140 "out" 260 110 20 "">
  <300 140 300 200 "" 0 0 0 "">
  <100 330 100 360 "" 0 0 0 "">
  <300 260 300 290 "" 0 0 0 "">
</Wires>
<Diagrams>
</Diagrams>
<Paintings>
  <Text 460 560 12 #000000 0 "RC low-pass: fc = 159.155 Hz">
</Paintings>
