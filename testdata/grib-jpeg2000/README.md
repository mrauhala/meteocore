# JPEG 2000 GRIB2 fixture

- `synthetic.grib2`: one GRIB2 message with JPEG 2000 packing (data
  representation template 5.40, 16 bits), 24 × 13 nodes at 1°, 60°N to 48°N
  and 5°E to 28°E, rows north to south. Written on 2026-12-30 with ecCodes'
  Python bindings (`regular_ll_sfc_grib2` sample, `packingType = grid_jpeg`).
  The value at row `r`, column `c` is `270 + 0.5 c - 0.25 r`, plus 3 where
  `24 r + c` is a multiple of 7, which the packing holds exactly.
- **Licence:** made for this repository, no source data.
