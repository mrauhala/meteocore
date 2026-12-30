# Directory listings of two web servers

Pages an HTTP server generates for a directory, as `ds_storage::discovery::autoindex`
reads them. Fetched on 2026-12-30.

| File | URL | Server | Cut |
|---|---|---|---|
| `msc-gdps-20261230T00Z-000.html`, `-168.html`, `-171.html` | `https://dd.weather.gc.ca/20261230/WXO-DD/model_gdps/15km/00/<000, 168 or 171>/` | Apache `mod_autoindex`: times to the minute, sizes rounded | of the lines naming a GRIB file, only those of `AirTemp_AGL-2m`, `AirTemp_IsbL-0400`, `AirTemp_IsbL-0500`, `ConvectivePrecip-Accum_Sfc` and `Pressure_MSL` |
| `dwd-icon-t_2m-20261230T00Z.html` | `https://opendata.dwd.de/weather/nwp/v1/m/icon/p/T_2M/r/2026-12-30T00%3A00/s/` | nginx `autoindex`: times to the second, sizes exact | of those lines, only steps 0 to 12 h |

`-171.html` has no `AirTemp_IsbL-0400`: past 168 h the producer publishes that
level every sixth hour only. The other lines are as served.

The tests state what a HEAD answered for some of the files the same day.

**Licences:** the MSC Datamart pages are Environment and Climate Change Canada
data, under its Data Services End-use Licence
(<https://eccc-msc.github.io/open-data/en/licence/>). The other is Deutscher
Wetterdienst data under CC BY 4.0 (<https://www.dwd.de/copyright>), shortened
as stated above.
