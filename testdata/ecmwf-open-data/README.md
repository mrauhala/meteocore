# ECMWF open-data index fixtures

Index sidecars as published; tests do not download the GRIB files they
describe. Every file is complete and unmodified except the two marked
*reduced*. `crates/engine-grib/src/real_index_tests.rs` holds what each must
parse to.

- **Licence:** Creative Commons Attribution 4.0 (CC-BY-4.0). Copyright
  ECMWF, [open data](https://www.ecmwf.int/en/forecasts/datasets/open-data).
  The two reduced files are changed as described below.
- **Fetched:** 2026-12-28, from ECMWF's public mirror on Azure
  (`https://ai4edataeuwest.blob.core.windows.net/ecmwf/<path>`, read with the
  token anyone can get from
  `https://planetarycomputer.microsoft.com/api/sas/v1/token/ai4edataeuwest/ecmwf`).
  The same paths are at `https://data.ecmwf.int/forecasts/<path>` for a few
  days, and at `https://ecmwf-forecasts.s3.eu-central-1.amazonaws.com/<path>`.

`<path>` is the folder below, then the file's name:

| File | Folder | What it shows |
|---|---|---|
| `20261228000000-0h-oper-fc.index` | `20261228/00z/ifs/0p25/oper/` | The analysis: 192 lines of step `"0"` and two of step `"3"`, `mx2t3` and `mn2t3` |
| `20261228000000-3h-oper-fc.index`, `…-6h-…` | same | 191 lines each, with the real `mx2t3` and `mn2t3` |
| `20261228000000-144h-oper-fc.index` | same | The gust is `10fg3` |
| `20261228000000-240h-oper-fc.index` | same | Six-hour extremes, `mx2t6` and `mn2t6`; the gust is `10fg` again |
| `ifs-0p1/20261228000000-{0,3}h-oper-fc-{sfc,pl}.index` | `20261228/00z/ifs/0p1/oper/` | Two files per step: surface and soil, and pressure levels |
| `aifs-single/20261228000000-{0,6}h-oper-fc.index` | `20261228/00z/aifs-single/0p25/oper/` | Named like the IFS files; lines carry a `model` key |
| `20260405060000-{0,3}h-scda-fc.index` | `20260405/06z/ifs/0p25/scda/` | The stream of the 06 and 18 UTC runs until 2026; on 2026-12-27 the 06 UTC run was under `oper` |
| `20261228000000-3h-wave-fc.index` | `20261228/00z/ifs/0p25/wave/` | Wave model, 13 lines |
| `20261228000000-6h-enfo-ef.index`, *reduced* | `20261228/00z/ifs/0p25/enfo/` | Ensemble members at one step; lines carry a `number` key |
| `20261228000000-240h-enfo-ep.index`, *reduced* | same | Ensemble means and probabilities of every step up to 240 h; must be refused |
| `20261228000000-240h-waef-ep.index` | `20261228/00z/ifs/0p25/waef/` | The wave ensemble's probabilities of 20 steps; must be refused |

The 224-byte lines of a 0 h file are placeholders: in the 0.25° IFS file, read
on 2026-12-28, each is a constant field of zero, `10fg` included.
A maximum or minimum over the time before the step does not exist at the
analysis, and the real `mx2t3` and `mn2t3` are in the 3 h file; the parser
leaves the three out. The accumulations (`tp`, `ssrd`, …) are kept: over no
time they are 0.

Reduced files keep whole lines, unchanged and in order:

- `20261228000000-6h-enfo-ef.index`: the lines whose `number` is `"1"` or
  `"2"`, 354 of 8850 lines. Published size 2 069 809 bytes.
- `20261228000000-240h-enfo-ep.index`: lines 1, 5, 9 and so on, every
  fourth, 370 of 1480 lines. Published size 327 323 bytes.
