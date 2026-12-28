# HRRR index fixtures

NOAA wgrib2 sidecars of HRRR's surface files, complete and unmodified. Only
the index parsing is tested: HRRR's Lambert grid is one the GRIB engine does
not decode, and the GRIB files are not here.

- `hrrr.t00z.wrfsfcf00.grib2.idx`: the analysis of the 2026-12-27 00 UTC run,
  from [NOAA's public HRRR bucket](https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20261227/conus/hrrr.t00z.wrfsfcf00.grib2.idx).
  Prints the windows that hold nothing yet as `0-0 day max fcst`.
- `hrrr.t00z.wrfsfcf06.grib2.idx`: the 6 h step of the same run, from
  [the same folder](https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20261227/conus/hrrr.t00z.wrfsfcf06.grib2.idx).
  Has accumulations over the last hour and over the whole run side by side.
- **Fetched:** 2026-12-28.
- **Licence:** public domain (NOAA / NWS).
