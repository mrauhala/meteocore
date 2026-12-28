# HRRR sub-hourly index fixture

A NOAA wgrib2 sidecar as published; tests do not download the GRIB file it
describes.

- `hrrr.t00z.wrfsubhf01.grib2.idx`: the first hour of the HRRR CONUS run of
  2026-12-27 00 UTC at 15-minute output, downloaded unmodified on 2026-12-28
  from [NOAA's public HRRR bucket](https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20261227/conus/hrrr.t00z.wrfsubhf01.grib2.idx).
  196 records, 49 each at 15, 30, 45 and 60 minutes, in that order; per step
  41 instants (`15 min fcst`), three accumulations and two averages over
  15 minutes and three averages over 5. Ten records of each step are on
  levels the parser does not know: cloud base, cloud top, top of atmosphere
  and `5000-2000 m above ground`.
- **Licence:** NOAA data, a work of the US government in the public domain.
