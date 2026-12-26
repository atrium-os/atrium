# igpu-20261226T121021Z-htile

Branch `rdna2-instance-rows` at 10ea42a47: module 3f6e8532 (inject 0),
executor ad71854b (with the depth-test switches), driver dc58ef09, example
3ebc320b. Guest booted 12:07:44Z, down 12:10:22Z.

- `loader_graphics_instance_rows` with Ludus's scene depth (D32 cleared to
  0.0, GREATER, a wall at 0.0005 drawn first, then the rows at 0.00061):
  17 of 17 passes in every arm. The arms were HTILE on x3 (3 HTILEs made),
  HTILE off x3 (0 made), HiZ/HiS off x1, late Z x1, and no depth x1.
  The control with the rows behind the wall reports all 10,000 rows in
  every pass.
- Ludus's batch tests fail in every arm, 3 runs each, interleaved. Wrong
  pixels as 576 rows / 10,000 crates:
  - default: 779/1251, 1110/1176, 1099/1162;
  - HTILE off (0 HTILEs): 1104/1042, 1221/1208, 767 (after a row moved)/1366;
  - HiZ/HiS off (the warning logged): 1106/1093, 1633/1225, 499/1485;
  - late Z (the warning logged): 1616/1215, 1223/1325, 884/1478;
  - 32-bit exports: 1121/1143, 932/1030, 563/1558.
  So depth compression, the hierarchical test, early Z and the FP16
  exports are not the fault.
