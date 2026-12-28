# ECMWF open-data index fixture

An index sidecar as published; tests do not download the GRIB file it
describes.

- `20261228000000-0h-oper-fc.index`: the analysis step of the 0.25° IFS run
  of 2026-12-28 00 UTC, from ECMWF's open data
  (`20261228/00z/ifs/0p25/oper/`), unmodified. It holds 192 lines of step
  `"0"` and two of step `"3"`, `mx2t3` and `mn2t3`, each a 224-byte
  placeholder: a 3-hour maximum or minimum does not exist at the analysis,
  and the real fields are in the 3 h file.
- **Licence:** Creative Commons Attribution 4.0 (CC-BY-4.0). Copyright
  ECMWF, [open data](https://www.ecmwf.int/en/forecasts/datasets/open-data).
