# Unsigned integers in signed types

A synthetic 4 × 3 grid for engine-netcdf's `_Unsigned` tests:
`unsigned.cdl`, written by `make_cdl.py > unsigned.cdl`, and its `ncgen`
output as NetCDF-4 (`-k nc4`, `unsigned_nc4.nc`) and as a classic file
(`-k classic`, `unsigned_classic.nc`), whose format has no unsigned type.

- `u_short`, `u_byte`, `u_int`: raw values over the whole unsigned range in
  a `short`, a `byte` and an `int` marked `_Unsigned = "true"`. The last
  cell is filled: `_FillValue` -1 (`missing_value` for `u_int`), the bits of
  the largest unsigned value.
- `s_short` and `f_short`: `u_short`'s bits without the attribute and with
  `_Unsigned = "false"`, which read signed.
- `lon` is packed the same way, 330° to 345° in a `short` with scale 0.01.
