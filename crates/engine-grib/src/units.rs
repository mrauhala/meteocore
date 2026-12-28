//! WMO GRIB2 parameter → unit resolver.
//!
//! Identifies parameters by the (center, discipline, category, number) triple
//! encoded in every GRIB2 message, not by producer-specific short names. Source
//! units come from WMO Code Table 4.2; display conversions are mechanical by
//! source-unit class.
//!
//! The standard WMO table covers parameter numbers 0-191. Numbers 192-254 are
//! reserved for originating-center local extensions; those are looked up in a
//! per-center overlay first. ECMWF (center 98) is the only local overlay
//! currently populated.
//!
//! A message's statistical processing can change the quantity: a rate
//! accumulated over the product's time interval is an amount
//! ([`lookup_with_statistic`], #886).
//!
/// A canonical source unit as encoded in the GRIB2 message.
///
/// The variant names reflect the WMO unit string that appears in Code Table
/// 4.2. Anything we do not explicitly recognise lands in `Raw`, which carries
/// the original string for display without automatic conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceUnit {
    /// "K"
    Kelvin,
    /// A temperature difference in K, which has no Celsius zero-point offset.
    KelvinDifference,
    /// "C" (rare in WMO tables, but included for completeness)
    Celsius,
    /// "Pa"
    Pascal,
    /// "hPa"
    Hectopascal,
    /// "kg m-2" — precipitation depth; 1 kg m-2 ≈ 1 mm of water.
    KgPerM2,
    /// "kg m-2 s-1" — precipitation rate. Auto-displayed in mm/h (× 3600).
    KgPerM2PerS,
    /// "m s-1"
    MetresPerSecond,
    /// "m"
    Metres,
    /// "m" of water equivalent — ECMWF convention for precipitation depth,
    /// snow depth, snowfall. Auto-displayed in mm (× 1000).
    MetresOfWater,
    /// "mm"
    Millimetres,
    /// "m2 s-2" — geopotential.
    M2PerS2,
    /// "gpm" — geopotential metres.
    Gpm,
    /// "Proportion" or "(0 - 1)" — unitless fraction in [0, 1].
    Proportion,
    /// "%"
    Percent,
    /// "J kg-1" — specific energy (CAPE, CIN).
    JoulesPerKg,
    /// "J m-2" — areal energy density.
    JoulesPerM2,
    /// "W m-2" — areal power density (radiation flux).
    WattsPerM2,
    /// "kg kg-1" — mixing ratio.
    KgPerKg,
    /// "s-1" — inverse seconds (vorticity, divergence).
    InversePerSec,
    /// "Numeric" or empty — dimensionless scalar.
    Dimensionless,
    /// Anything else — carry the original unit string for display but skip
    /// automatic conversion.
    Raw(&'static str),
}

/// Parse a unit string (WMO Code Table 4.2 `UnitComments_en`) into a
/// [`SourceUnit`]. Spellings are read through
/// [`ds_core::units::canonical_unit`] (`kg/m^2`, `kg m**-2` and `kg.m-2` are
/// `kg m-2`; `degC` is `°C`), as [`ds_core::units::display_conversion`]
/// reads them; WMO's words (`Proportion`, `(0 - 1)`, `Numeric`) and GRIB's
/// `C` are matched as written. Anything unrecognised becomes
/// [`SourceUnit::Raw`] carrying the input verbatim (trimmed) — but because
/// we only call this with `&'static str` inputs, the `Raw` variant can hold
/// a static string safely.
///
/// The lookup tables name their variants directly, so today only the tests
/// call this: they check that each spelling it reads gets the same rule
/// from [`default_display`] as from `display_conversion`. The variants the
/// code tables assign from a parameter's meaning, [`SourceUnit::KelvinDifference`]
/// and [`SourceUnit::MetresOfWater`], have no spelling and no string-keyed
/// twin.
///
/// Returns [`SourceUnit::Raw`] for unknown inputs.
pub fn parse_source_unit(s: &'static str) -> SourceUnit {
    match ds_core::units::canonical_unit(s).as_ref() {
        "K" => SourceUnit::Kelvin,
        "C" | "°C" => SourceUnit::Celsius,
        "Pa" => SourceUnit::Pascal,
        "hPa" => SourceUnit::Hectopascal,
        "kg m-2" => SourceUnit::KgPerM2,
        "kg m-2 s-1" => SourceUnit::KgPerM2PerS,
        "m s-1" => SourceUnit::MetresPerSecond,
        "m" => SourceUnit::Metres,
        "mm" => SourceUnit::Millimetres,
        "m2 s-2" => SourceUnit::M2PerS2,
        "gpm" => SourceUnit::Gpm,
        "Proportion" | "(0 - 1)" | "proportion" => SourceUnit::Proportion,
        "%" => SourceUnit::Percent,
        "J kg-1" => SourceUnit::JoulesPerKg,
        "J m-2" => SourceUnit::JoulesPerM2,
        "W m-2" => SourceUnit::WattsPerM2,
        "kg kg-1" => SourceUnit::KgPerKg,
        "s-1" => SourceUnit::InversePerSec,
        "Numeric" | "" => SourceUnit::Dimensionless,
        _ => SourceUnit::Raw(s.trim()),
    }
}

/// Description of a parameter after resolution via [`lookup`].
#[derive(Debug, Clone)]
pub struct ParamInfo {
    /// Human-readable label from the WMO table (or local overlay).
    pub label: &'static str,
    /// Source unit as encoded in the GRIB2 message.
    pub source_unit: SourceUnit,
}

/// Code Table 4.10 code 1: accumulation.
pub const ACCUMULATION: u8 = 1;

/// Look up the parameter a message carries: its triple, read with the
/// message's statistical processing (Code Table 4.10, from product
/// definition template 4.8 or 4.11; `None` for an instantaneous product).
///
/// An accumulation of a rate is the amount it accumulates: ECMWF's AIFS
/// encodes `tp`, `cp` and `sf` as the WMO rates 0/1/52, 0/1/37 and 0/1/53
/// accumulated over the step's window, which eccodes defines as Total
/// precipitation, Convective precipitation and Snowfall water equivalent in
/// kg m-2 (paramIds 228228, 228143, 228144). Those triples resolve to the
/// amount here; every other message, and every other statistic, to
/// [`lookup`].
pub fn lookup_with_statistic(
    center: u16,
    discipline: u8,
    category: u8,
    number: u8,
    statistic: Option<u8>,
) -> Option<ParamInfo> {
    if statistic == Some(ACCUMULATION) {
        if let Some(info) = accumulated_lookup(discipline, category, number) {
            return Some(info);
        }
    }
    lookup(center, discipline, category, number)
}

/// The amount a WMO Code Table 4.2 rate accumulates to, labelled and in the
/// unit eccodes gives the triple with `typeOfStatisticalProcessing = 1`.
fn accumulated_lookup(discipline: u8, category: u8, number: u8) -> Option<ParamInfo> {
    let label = match (discipline, category, number) {
        (0, 1, 37) => "Convective precipitation",
        (0, 1, 52) => "Total precipitation",
        (0, 1, 53) => "Snowfall water equivalent",
        _ => return None,
    };
    Some(ParamInfo {
        label,
        source_unit: SourceUnit::KgPerM2,
    })
}

/// Look up a parameter by its WMO triple (plus originating center for local
/// extensions in the 192-254 range).
///
/// Lookup order:
/// 1. If `number >= 192`, try the per-center local overlay first.
/// 2. Otherwise (or on miss), fall back to the standard WMO table.
///
/// Returns `None` if the triple is not in the curated subset.
pub fn lookup(center: u16, discipline: u8, category: u8, number: u8) -> Option<ParamInfo> {
    if number >= 192 {
        if let Some(info) = local_lookup(center, discipline, category, number) {
            return Some(info);
        }
    }
    standard_lookup(discipline, category, number)
}

/// Standard WMO Code Table 4.2 entries (discipline, category, number).
///
/// Curated subset — not exhaustive. Labels and units come verbatim from the
/// WMO CSV tables at <https://github.com/wmo-im/GRIB2>. Source units are
/// pre-classified into [`SourceUnit`] so call sites do not have to re-parse.
fn standard_lookup(discipline: u8, category: u8, number: u8) -> Option<ParamInfo> {
    let (label, source_unit) = match (discipline, category, number) {
        // ---- Discipline 0: Meteorological products ----

        // Category 0: temperature
        (0, 0, 0) => ("Temperature", SourceUnit::Kelvin),
        (0, 0, 2) => ("Potential temperature", SourceUnit::Kelvin),
        (0, 0, 4) => ("Maximum temperature", SourceUnit::Kelvin),
        (0, 0, 5) => ("Minimum temperature", SourceUnit::Kelvin),
        (0, 0, 6) => ("Dewpoint temperature", SourceUnit::Kelvin),
        (0, 0, 7) => (
            "Dewpoint depression (or deficit)",
            SourceUnit::KelvinDifference,
        ),
        (0, 0, 17) => ("Skin temperature", SourceUnit::Kelvin),

        // Category 1: moisture
        (0, 1, 0) => ("Specific humidity", SourceUnit::KgPerKg),
        (0, 1, 1) => ("Relative humidity", SourceUnit::Percent),
        (0, 1, 7) => ("Precipitation rate", SourceUnit::KgPerM2PerS),
        (0, 1, 8) => ("Total precipitation", SourceUnit::KgPerM2),
        (0, 1, 11) => ("Snow depth", SourceUnit::Metres),
        (0, 1, 13) => (
            "Water equivalent of accumulated snow depth",
            SourceUnit::KgPerM2,
        ),
        (0, 1, 37) => ("Convective precipitation rate", SourceUnit::KgPerM2PerS),
        // WMO: "Total column water (Vertically integrated total water
        // (vapour + cloud water/cloud ice))". ECMWF `tcw`.
        (0, 1, 51) => ("Total column water", SourceUnit::KgPerM2),
        (0, 1, 52) => ("Total precipitation rate", SourceUnit::KgPerM2PerS),
        (0, 1, 53) => (
            "Total snowfall rate water equivalent",
            SourceUnit::KgPerM2PerS,
        ),
        (0, 1, 64) => ("Total column integrated water vapour", SourceUnit::KgPerM2),

        // Category 2: momentum
        (0, 2, 0) => ("Wind direction (from which blowing)", SourceUnit::Raw("°")),
        (0, 2, 1) => ("Wind speed", SourceUnit::MetresPerSecond),
        (0, 2, 2) => ("u-component of wind", SourceUnit::MetresPerSecond),
        (0, 2, 3) => ("v-component of wind", SourceUnit::MetresPerSecond),
        (0, 2, 8) => ("Vertical velocity (pressure)", SourceUnit::Raw("Pa s-1")),
        (0, 2, 9) => ("Vertical velocity (geometric)", SourceUnit::MetresPerSecond),
        (0, 2, 10) => ("Absolute vorticity", SourceUnit::InversePerSec),
        (0, 2, 12) => ("Relative vorticity", SourceUnit::InversePerSec),
        (0, 2, 13) => ("Relative divergence", SourceUnit::InversePerSec),
        // WMO calls this "Wind speed (gust)" — there is no separate bare
        // "Wind speed" entry at parameter 22 in category 2.
        (0, 2, 22) => ("Wind speed (gust)", SourceUnit::MetresPerSecond),
        // NOTE: parameters 27/28 in WMO Code Table 4.2 are u/v storm motion,
        // not u/v component of gust. Shipping them under the WMO label; the
        // engine can still render them, just with the correct description.
        (0, 2, 27) => ("u-component storm motion", SourceUnit::MetresPerSecond),
        (0, 2, 28) => ("v-component storm motion", SourceUnit::MetresPerSecond),

        // Category 3: mass
        (0, 3, 0) => ("Pressure", SourceUnit::Pascal),
        (0, 3, 1) => ("Pressure reduced to MSL", SourceUnit::Pascal),
        (0, 3, 3) => (
            "ICAO Standard Atmosphere Reference Height",
            SourceUnit::Metres,
        ),
        (0, 3, 4) => ("Geopotential", SourceUnit::M2PerS2),
        (0, 3, 5) => ("Geopotential height", SourceUnit::Gpm),
        // WMO has "Geopotential height anomaly" at parameter 9 in category 3;
        // there is no "Geometric height" in that slot. Shipping the WMO entry.
        (0, 3, 9) => ("Geopotential height anomaly", SourceUnit::Gpm),

        // Category 4: short-wave radiation
        (0, 4, 7) => ("Downward short-wave radiation flux", SourceUnit::WattsPerM2),
        (0, 4, 8) => ("Upward short-wave radiation flux", SourceUnit::WattsPerM2),

        // Category 5: long-wave radiation
        (0, 5, 3) => ("Downward long-wave radiation flux", SourceUnit::WattsPerM2),
        (0, 5, 4) => ("Upward long-wave radiation flux", SourceUnit::WattsPerM2),

        // Category 6: cloud
        (0, 6, 1) => ("Total cloud cover", SourceUnit::Percent),
        (0, 6, 3) => ("Low cloud cover", SourceUnit::Percent),
        (0, 6, 4) => ("Medium cloud cover", SourceUnit::Percent),
        (0, 6, 5) => ("High cloud cover", SourceUnit::Percent),
        (0, 6, 6) => ("Cloud water", SourceUnit::KgPerM2),

        // Category 7: thermodynamic stability indices
        (0, 7, 6) => (
            "Convective available potential energy",
            SourceUnit::JoulesPerKg,
        ),
        (0, 7, 7) => ("Convective inhibition", SourceUnit::JoulesPerKg),

        // Category 14: trace gases
        (0, 14, 0) => ("Total ozone", SourceUnit::Raw("DU")),

        // Category 19: physical atmospheric properties
        (0, 19, 0) => ("Visibility", SourceUnit::Metres),

        // ---- Discipline 2: Land surface products ----

        // Category 0: vegetation/biomass
        (2, 0, 0) => ("Land cover (0 = sea, 1 = land)", SourceUnit::Proportion),
        // WMO marks (2, 0, 2) as Deprecated but centres still emit it.
        (2, 0, 2) => ("Soil temperature", SourceUnit::Kelvin),
        // NOTE: (2, 0, 5) in WMO is "Water runoff", not volumetric soil
        // moisture. The modern operational soil-moisture parameter is
        // (2, 0, 25) "Volumetric soil moisture" (m3 m-3). Shipping both.
        (2, 0, 5) => ("Water runoff", SourceUnit::KgPerM2),
        (2, 0, 25) => ("Volumetric soil moisture", SourceUnit::Raw("m3 m-3")),

        // ---- Discipline 10: Oceanographic products ----

        // Category 3: surface properties
        (10, 3, 0) => ("Water temperature", SourceUnit::Kelvin),
        (10, 3, 1) => ("Deviation of sea level from mean", SourceUnit::Metres),

        _ => return None,
    };

    Some(ParamInfo { label, source_unit })
}

/// ECMWF (center 98) local-table overrides for parameter numbers in the
/// 192-254 range.
///
/// ECMWF ships cloud cover and the land-sea mask as unitless proportions in
/// [0, 1] under these local parameter numbers. The engine must distinguish
/// these from the standard WMO cloud-cover entries (which are already in %)
/// to avoid double-scaling on display.
fn local_lookup(center: u16, discipline: u8, category: u8, number: u8) -> Option<ParamInfo> {
    let (label, source_unit) = match (center, discipline, category, number) {
        // ECMWF (centre 98) local extensions — cloud cover as proportion.
        (98, 0, 6, 192) => ("Total cloud cover", SourceUnit::Proportion),
        (98, 0, 6, 193) => ("Low cloud cover", SourceUnit::Proportion),
        (98, 0, 6, 194) => ("Medium cloud cover", SourceUnit::Proportion),
        (98, 0, 6, 195) => ("High cloud cover", SourceUnit::Proportion),

        // ECMWF local precipitation and snow fields. ECMWF reports these
        // in metres of water equivalent; we auto-display in mm.
        (98, 0, 1, 193) => ("Total precipitation", SourceUnit::MetresOfWater),
        // IFS `cp`, accumulated like 193 and 198 (eccodes paramId 143).
        (98, 0, 1, 195) => ("Convective precipitation", SourceUnit::MetresOfWater),
        (98, 0, 1, 198) => ("Snowfall (water equivalent)", SourceUnit::MetresOfWater),
        (98, 0, 1, 254) => ("Snow depth", SourceUnit::MetresOfWater),

        (98, 2, 0, 192) => ("Land-sea mask", SourceUnit::Proportion),
        _ => return None,
    };

    Some(ParamInfo { label, source_unit })
}

/// Display conversion result: `display = raw * scale + offset`.
#[derive(Debug, Clone, Copy)]
pub struct DisplayConversion {
    /// Unit string suitable for display (e.g. `"°C"`, `"hPa"`, `"mm"`).
    pub display_unit: &'static str,
    /// Multiplicative scale factor.
    pub scale: f64,
    /// Additive offset applied after scaling.
    pub offset: f64,
}

impl DisplayConversion {
    /// Apply the conversion: `display = raw * scale + offset`.
    #[inline]
    pub fn convert(&self, raw: f64) -> f64 {
        raw * self.scale + self.offset
    }

    /// True if this is a non-identity conversion.
    pub fn has_conversion(&self) -> bool {
        (self.scale - 1.0).abs() > 1e-12 || self.offset.abs() > 1e-12
    }
}

/// Compute the default display conversion for a given source unit.
///
/// Mechanical rules:
/// - `Kelvin` → `°C` (scale 1, offset -273.15)
/// - `Pascal` → `hPa` (scale 0.01, offset 0)
/// - `KgPerM2` → `mm` (scale 1, offset 0) — water-depth equivalent
/// - `KgPerM2PerS` → `mm/h` (scale 3600, offset 0) — a precipitation rate
/// - `Proportion` → `%` (scale 100, offset 0)
/// - Everything else → identity with a canonical source-unit string.
///
/// Geopotential (`M2PerS2`) keeps its unit: divided by g₀ it would be
/// geopotential height, another quantity, which `ds_core::geopotential`
/// derives as a parameter of its own (#948).
pub fn default_display(source: SourceUnit) -> DisplayConversion {
    match source {
        SourceUnit::KelvinDifference => DisplayConversion {
            display_unit: "K",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Kelvin => DisplayConversion {
            display_unit: "°C",
            scale: 1.0,
            offset: -273.15,
        },
        SourceUnit::Celsius => DisplayConversion {
            display_unit: "°C",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Pascal => DisplayConversion {
            display_unit: "hPa",
            scale: 0.01,
            offset: 0.0,
        },
        SourceUnit::Hectopascal => DisplayConversion {
            display_unit: "hPa",
            scale: 1.0,
            offset: 0.0,
        },
        // 1 kg m-2 of water ≈ 1 mm depth. Display as mm without scaling.
        SourceUnit::KgPerM2 => DisplayConversion {
            display_unit: "mm",
            scale: 1.0,
            offset: 0.0,
        },
        // A precipitation rate (PRATE, ECMWF `tprate`): 1 kg m-2 s-1 of
        // water is 1 mm s-1, displayed per hour.
        SourceUnit::KgPerM2PerS => DisplayConversion {
            display_unit: "mm/h",
            scale: 3600.0,
            offset: 0.0,
        },
        SourceUnit::MetresPerSecond => DisplayConversion {
            display_unit: "m s-1",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Metres => DisplayConversion {
            display_unit: "m",
            scale: 1.0,
            offset: 0.0,
        },
        // ECMWF encodes precipitation/snow fields in metres of water
        // equivalent; auto-display in millimetres so WMS colormap ranges
        // are in the same units as the WMO kg m-2 convention used elsewhere.
        SourceUnit::MetresOfWater => DisplayConversion {
            display_unit: "mm",
            scale: 1000.0,
            offset: 0.0,
        },
        SourceUnit::Millimetres => DisplayConversion {
            display_unit: "mm",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::M2PerS2 => DisplayConversion {
            display_unit: "m2 s-2",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Gpm => DisplayConversion {
            display_unit: "gpm",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Proportion => DisplayConversion {
            display_unit: "%",
            scale: 100.0,
            offset: 0.0,
        },
        SourceUnit::Percent => DisplayConversion {
            display_unit: "%",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::JoulesPerKg => DisplayConversion {
            display_unit: "J kg-1",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::JoulesPerM2 => DisplayConversion {
            display_unit: "J m-2",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::WattsPerM2 => DisplayConversion {
            display_unit: "W m-2",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::KgPerKg => DisplayConversion {
            display_unit: "kg kg-1",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::InversePerSec => DisplayConversion {
            display_unit: "s-1",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Dimensionless => DisplayConversion {
            display_unit: "",
            scale: 1.0,
            offset: 0.0,
        },
        SourceUnit::Raw(s) => DisplayConversion {
            display_unit: s,
            scale: 1.0,
            offset: 0.0,
        },
    }
}

/// Build a short, human-readable level qualifier from a GRIB2
/// [Code Table 4.5](https://www.nco.ncep.noaa.gov/pmb/docs/grib2/grib2_doc/grib2_table4-5.shtml)
/// `(surface_type, scaled_value)` pair. Returns `None` when the surface type
/// carries no disambiguating information (e.g., type 255 = missing).
///
/// Examples:
/// - `(1, None)` → `Some("surface")`
/// - `(100, Some(50000))` → `Some("500 hPa")`
/// - `(101, None)` → `Some("mean sea level")`
/// - `(103, Some(2))` → `Some("2 m above ground")`
/// - `(106, Some(0.1))` → `Some("0.1 m below ground")`
/// - `(200, None)` → `Some("entire atmosphere")`
///
/// The function is intentionally forgiving: unknown surface types return
/// `Some("surface type {n}")` so they at least disambiguate; `255` returns
/// `None` so labels are not cluttered when no surface info is available.
pub fn format_level_qualifier(surface_type: u8, value: Option<f64>) -> Option<String> {
    // 255 = Missing (per WMO Code Table 4.5). Nothing to say.
    if surface_type == 255 {
        return None;
    }

    // Helpers for formatting numeric levels in a way that round-trips
    // integers nicely (no trailing ".0") while still allowing floats.
    fn fmt_num(v: f64) -> String {
        if v.fract() == 0.0 && v.abs() < 1e15 {
            format!("{}", v as i64)
        } else {
            format!("{v}")
        }
    }

    let q = match (surface_type, value) {
        (1, _) => "surface".to_string(),
        (2, _) => "cloud base".to_string(),
        (3, _) => "cloud top".to_string(),
        (4, _) => "0°C isotherm".to_string(),
        (5, _) => "LCL (adiabatic condensation level)".to_string(),
        (6, _) => "max wind level".to_string(),
        (7, _) => "tropopause".to_string(),
        (8, _) => "top of atmosphere".to_string(),
        (9, _) => "sea bottom".to_string(),
        (10, _) => "entire atmosphere".to_string(),
        (11, Some(v)) => format!("{} m below cumulonimbus base", fmt_num(v)),
        (20, Some(v)) => format!("{} K isothermal", fmt_num(v)),
        // Isobaric surface → value is in Pa, show in hPa for readability.
        (100, Some(pa)) => format!("{} hPa", fmt_num(pa / 100.0)),
        (100, None) => "pressure level".to_string(),
        (101, _) => "mean sea level".to_string(),
        (102, Some(v)) => format!("{} m above MSL", fmt_num(v)),
        (102, None) => "above MSL".to_string(),
        (103, Some(v)) => format!("{} m above ground", fmt_num(v)),
        (103, None) => "above ground".to_string(),
        (104, Some(v)) => format!("sigma {}", fmt_num(v)),
        (104, None) => "sigma level".to_string(),
        (105, Some(v)) => format!("hybrid level {}", fmt_num(v)),
        (105, None) => "hybrid level".to_string(),
        (106, Some(v)) => format!("{} m below ground", fmt_num(v)),
        (106, None) => "below ground".to_string(),
        (107, Some(v)) => format!("{} K isentropic", fmt_num(v)),
        (107, None) => "isentropic level".to_string(),
        (108, Some(v)) => format!("{} Pa above ground", fmt_num(v)),
        (108, None) => "pressure level above ground".to_string(),
        (109, Some(v)) => format!("{} K m² kg⁻¹ s⁻¹ PV surface", fmt_num(v)),
        (109, None) => "potential vorticity surface".to_string(),
        (160, Some(v)) => format!("{} m below sea level", fmt_num(v)),
        (160, None) => "below sea level".to_string(),
        (200, _) => "entire atmosphere".to_string(),
        (201, _) => "entire ocean".to_string(),
        (204, _) => "highest tropospheric freezing level".to_string(),
        (211, _) => "boundary layer cloud layer".to_string(),
        (212, _) => "low cloud bottom".to_string(),
        (213, _) => "low cloud top".to_string(),
        (214, _) => "low cloud layer".to_string(),
        (215, _) => "cloud ceiling".to_string(),
        (220, _) => "planetary boundary layer".to_string(),
        (222, _) => "middle cloud bottom".to_string(),
        (223, _) => "middle cloud top".to_string(),
        (224, _) => "middle cloud layer".to_string(),
        (232, _) => "high cloud bottom".to_string(),
        (233, _) => "high cloud top".to_string(),
        (234, _) => "high cloud layer".to_string(),
        (235, Some(v)) => format!("{} K ocean isothermal", fmt_num(v)),
        (242, _) => "convective cloud bottom".to_string(),
        (243, _) => "convective cloud top".to_string(),
        (244, _) => "convective cloud layer".to_string(),
        (245, _) => "lowest level of wet bulb zero".to_string(),
        (246, _) => "maximum equivalent potential temperature level".to_string(),
        (247, _) => "equilibrium level".to_string(),
        (248, _) => "shallow convective cloud bottom".to_string(),
        (249, _) => "shallow convective cloud top".to_string(),
        (251, _) => "deep convective cloud bottom".to_string(),
        (252, _) => "deep convective cloud top".to_string(),
        // Fallback: disambiguate by the raw code so users can still tell
        // different levels apart even if we don't have a name for the type.
        (n, Some(v)) => format!("surface type {n} @ {}", fmt_num(v)),
        (n, None) => format!("surface type {n}"),
    };

    Some(q)
}

/// Compose a final display label from a base WMO parameter label and an
/// optional level qualifier. If the base label already contains the
/// qualifier (case-insensitive substring match), the qualifier is not
/// appended, so "Pressure reduced to MSL" + "mean sea level" stays just
/// "Pressure reduced to MSL".
pub fn compose_label(base: &str, qualifier: Option<&str>) -> String {
    match qualifier {
        None => base.to_string(),
        Some(q) => {
            let base_lower = base.to_ascii_lowercase();
            let q_lower = q.to_ascii_lowercase();
            // Skip composition if the qualifier is already embedded in the
            // base label. Check both the full qualifier and a short form
            // (e.g. "MSL" in "Pressure reduced to MSL").
            if base_lower.contains(&q_lower) {
                return base.to_string();
            }
            if q_lower == "mean sea level" && base_lower.contains("msl") {
                return base.to_string();
            }
            format!("{base} ({q})")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- lookup() ----

    #[test]
    fn lookup_temperature() {
        let info = lookup(0, 0, 0, 0).expect("temperature must resolve");
        assert_eq!(info.label, "Temperature");
        assert_eq!(info.source_unit, SourceUnit::Kelvin);
    }

    #[test]
    fn lookup_pressure_reduced_msl_center_agnostic() {
        // Number < 192 so the center argument is irrelevant. NCEP (7), WMO (0)
        // and ECMWF (98) must all resolve to the same standard entry.
        for center in [0u16, 7, 98] {
            let info = lookup(center, 0, 3, 1).expect("MSLP must resolve");
            assert_eq!(info.label, "Pressure reduced to MSL");
            assert_eq!(info.source_unit, SourceUnit::Pascal);
        }
    }

    #[test]
    fn lookup_gfs_tcdc_is_percent() {
        // GFS ships total cloud cover under the standard WMO triple with unit %.
        let info = lookup(7, 0, 6, 1).expect("GFS TCDC must resolve");
        assert_eq!(info.label, "Total cloud cover");
        assert_eq!(info.source_unit, SourceUnit::Percent);
    }

    #[test]
    fn lookup_ecmwf_tcc_is_proportion() {
        // ECMWF ships tcc under a local parameter number with unit proportion.
        let info = lookup(98, 0, 6, 192).expect("ECMWF tcc must resolve");
        assert_eq!(info.label, "Total cloud cover");
        assert_eq!(info.source_unit, SourceUnit::Proportion);
    }

    #[test]
    fn lookup_total_precipitation() {
        let info = lookup(0, 0, 1, 8).expect("total precipitation must resolve");
        assert_eq!(info.label, "Total precipitation");
        assert_eq!(info.source_unit, SourceUnit::KgPerM2);
    }

    // ---- #886: tcw and cp, as ECMWF open data encodes them ----
    //
    // Checked against the live 2026-10-24 00Z run, step 6, by reading only
    // the headers (sections 0-4) of each message. IFS (master tables 32):
    // `tcw` is 0/1/51 in template 4.0, ground to the top of the atmosphere,
    // no local table; `cp` is ECMWF local 0/1/195 (local tables 1) in
    // template 4.8, accumulated over 0-6 h. AIFS (master tables 36, no
    // local tables): `tcw` the same 0/1/51; `cp` WMO 0/1/37, Convective
    // precipitation rate, in template 4.8 with Code Table 4.10 type 1,
    // accumulation, over 0-6 h, which eccodes 2.47 reads as paramId 228143,
    // Convective precipitation in kg m-2. AIFS `tp` (0/1/52) and `sf`
    // (0/1/53) are encoded the same way.

    /// Total column water, ECMWF `tcw` (eccodes paramId 136): kg m-2,
    /// served in mm. A WMO number, so every centre reads it alike.
    #[test]
    fn lookup_total_column_water() {
        for center in [98u16, 7, 0] {
            let info = lookup(center, 0, 1, 51).expect("tcw must resolve");
            assert_eq!(info.label, "Total column water");
            assert_eq!(info.source_unit, SourceUnit::KgPerM2);
            let display = default_display(info.source_unit);
            assert_eq!(display.display_unit, "mm");
            assert!(!display.has_conversion());
            // An instantaneous field: no statistic changes it.
            let same = lookup_with_statistic(center, 0, 1, 51, None).unwrap();
            assert_eq!(
                (same.label, same.source_unit),
                (info.label, info.source_unit)
            );
        }
    }

    /// WMO 0/1/37 as published, an instantaneous rate (eccodes `cpr`),
    /// is served in mm/h like every other kg m-2 s-1 rate (#1213), and so
    /// is its average or maximum over a window.
    #[test]
    fn lookup_convective_precipitation_rate() {
        for statistic in [None, Some(0), Some(2)] {
            let info = lookup_with_statistic(98, 0, 1, 37, statistic).unwrap();
            assert_eq!(info.label, "Convective precipitation rate", "{statistic:?}");
            assert_eq!(info.source_unit, SourceUnit::KgPerM2PerS);
            let display = default_display(info.source_unit);
            assert_eq!(display.display_unit, "mm/h");
            assert!((display.convert(2.5e-4) - 0.9).abs() < 1e-12);
        }
    }

    /// AIFS `cp`: the rate 0/1/37 accumulated over the step's window is
    /// the amount, Convective precipitation in kg m-2 (eccodes paramId
    /// 228143), served in mm unscaled — never the rate's × 3600 mm/h.
    #[test]
    fn accumulated_convective_precipitation_rate_is_an_amount() {
        for center in [98u16, 7] {
            let info = lookup_with_statistic(center, 0, 1, 37, Some(ACCUMULATION)).unwrap();
            assert_eq!(info.label, "Convective precipitation");
            assert_eq!(info.source_unit, SourceUnit::KgPerM2);
            let display = default_display(info.source_unit);
            assert_eq!(display.display_unit, "mm");
            assert_eq!(display.convert(3.5), 3.5);
        }
    }

    /// IFS `cp`: ECMWF local 0/1/195 (eccodes paramId 143), always an
    /// accumulation, in metres of water: × 1000 to mm, like `tp` (193).
    #[test]
    fn ifs_convective_precipitation_is_metres_of_water() {
        for statistic in [Some(ACCUMULATION), None] {
            let info = lookup_with_statistic(98, 0, 1, 195, statistic).unwrap();
            assert_eq!(info.label, "Convective precipitation");
            assert_eq!(info.source_unit, SourceUnit::MetresOfWater);
            let display = default_display(info.source_unit);
            assert_eq!(display.display_unit, "mm");
            assert!((display.convert(0.0035) - 3.5).abs() < 1e-12);
        }
        // Another centre's 195 is its own local number.
        assert!(lookup_with_statistic(7, 0, 1, 195, Some(ACCUMULATION)).is_none());
    }

    /// AIFS `tp` and `sf` share `cp`'s encoding: accumulated rates 0/1/52
    /// and 0/1/53 are the amounts eccodes names (paramIds 228228, 228144),
    /// in mm. Instantaneous, 0/1/52 stays IFS `tprate` in mm/h.
    #[test]
    fn accumulated_precipitation_and_snowfall_rates_are_amounts() {
        for (number, rate, amount) in [
            (52, "Total precipitation rate", "Total precipitation"),
            (
                53,
                "Total snowfall rate water equivalent",
                "Snowfall water equivalent",
            ),
        ] {
            let info = lookup_with_statistic(98, 0, 1, number, Some(ACCUMULATION)).unwrap();
            assert_eq!(
                (info.label, info.source_unit),
                (amount, SourceUnit::KgPerM2)
            );
            assert_eq!(default_display(info.source_unit).display_unit, "mm");
            let info = lookup_with_statistic(98, 0, 1, number, None).unwrap();
            assert_eq!(
                (info.label, info.source_unit),
                (rate, SourceUnit::KgPerM2PerS)
            );
            assert_eq!(default_display(info.source_unit).display_unit, "mm/h");
        }
        // An amount accumulated is still that amount, and an ECMWF local
        // accumulation keeps its own entry.
        let tp = lookup_with_statistic(7, 0, 1, 8, Some(ACCUMULATION)).unwrap();
        assert_eq!(
            (tp.label, tp.source_unit),
            ("Total precipitation", SourceUnit::KgPerM2)
        );
        let tp = lookup_with_statistic(98, 0, 1, 193, Some(ACCUMULATION)).unwrap();
        assert_eq!(tp.source_unit, SourceUnit::MetresOfWater);
    }

    #[test]
    fn lookup_geopotential() {
        let info = lookup(0, 0, 3, 4).expect("geopotential must resolve");
        assert_eq!(info.label, "Geopotential");
        assert_eq!(info.source_unit, SourceUnit::M2PerS2);
    }

    #[test]
    fn lookup_geopotential_height() {
        let info = lookup(0, 0, 3, 5).expect("geopotential height must resolve");
        assert_eq!(info.label, "Geopotential height");
        assert_eq!(info.source_unit, SourceUnit::Gpm);
    }

    #[test]
    fn lookup_u_component_of_wind() {
        let info = lookup(0, 0, 2, 2).expect("u-component must resolve");
        assert_eq!(info.label, "u-component of wind");
        assert_eq!(info.source_unit, SourceUnit::MetresPerSecond);
    }

    #[test]
    fn lookup_unknown_returns_none() {
        assert!(lookup(0, 99, 99, 99).is_none());
    }

    #[test]
    fn local_overlay_falls_through_to_standard() {
        // An ECMWF local number (>=192) that we have not mapped locally must
        // fall back to the standard table — which is also a miss here, so
        // the overall lookup returns None.
        assert!(lookup(98, 0, 99, 200).is_none());
    }

    // ---- default_display() ----

    #[test]
    fn display_kelvin_to_celsius() {
        let d = default_display(SourceUnit::Kelvin);
        assert_eq!(d.display_unit, "°C");
        assert_eq!(d.scale, 1.0);
        assert_eq!(d.offset, -273.15);
        assert!(d.has_conversion());
        assert!((d.convert(273.15) - 0.0).abs() < 1e-10);
        assert!((d.convert(293.15) - 20.0).abs() < 1e-10);
    }

    #[test]
    fn dewpoint_depression_preserves_temperature_difference() {
        let deficit = lookup(7, 0, 0, 7).unwrap();
        let display = default_display(deficit.source_unit);
        assert_eq!(display.display_unit, "K");
        assert_eq!(display.convert(5.0), 5.0);
        assert!(!display.has_conversion());
        let absolute = default_display(lookup(7, 0, 0, 6).unwrap().source_unit);
        assert!((absolute.convert(280.0) - 6.85).abs() < 1e-9);
    }

    #[test]
    fn display_pascal_to_hpa() {
        let d = default_display(SourceUnit::Pascal);
        assert_eq!(d.display_unit, "hPa");
        assert_eq!(d.scale, 0.01);
        assert_eq!(d.offset, 0.0);
        assert!((d.convert(101325.0) - 1013.25).abs() < 1e-10);
    }

    #[test]
    fn display_kg_per_m2_is_mm_identity() {
        let d = default_display(SourceUnit::KgPerM2);
        assert_eq!(d.display_unit, "mm");
        assert_eq!(d.scale, 1.0);
        assert_eq!(d.offset, 0.0);
        assert!(!d.has_conversion());
        assert!((d.convert(5.0) - 5.0).abs() < 1e-12);
    }

    /// Geopotential is served as geopotential, in m² s⁻² (#948); its
    /// height is a derived parameter, never a display unit.
    #[test]
    fn display_geopotential_keeps_its_unit() {
        let d = default_display(SourceUnit::M2PerS2);
        assert_eq!(d.display_unit, "m2 s-2");
        assert!(!d.has_conversion());
        assert_eq!(d.convert(57_600.0), 57_600.0);
        // Geopotential height is already in gpm.
        let h = default_display(lookup(0, 0, 3, 5).unwrap().source_unit);
        assert_eq!((h.display_unit, h.has_conversion()), ("gpm", false));
    }

    #[test]
    fn display_proportion_to_percent() {
        let d = default_display(SourceUnit::Proportion);
        assert_eq!(d.display_unit, "%");
        assert_eq!(d.scale, 100.0);
        assert_eq!(d.offset, 0.0);
        assert!((d.convert(0.75) - 75.0).abs() < 1e-10);
    }

    #[test]
    fn display_m_s_is_identity() {
        let d = default_display(SourceUnit::MetresPerSecond);
        assert_eq!(d.display_unit, "m s-1");
        assert_eq!(d.scale, 1.0);
        assert_eq!(d.offset, 0.0);
        assert!(!d.has_conversion());
    }

    // ---- Cloud cover regression ----

    #[test]
    fn gfs_cloud_cover_value_is_not_double_scaled() {
        // GFS reports 75% cloud cover as 75.0. Resolving via the standard
        // table must produce an identity display conversion so the number
        // stays 75.0 (not 7500.0).
        let info = lookup(7, 0, 6, 1).expect("GFS TCDC must resolve");
        let display = default_display(info.source_unit);
        assert_eq!(display.display_unit, "%");
        assert!(!display.has_conversion());
        assert!((display.convert(75.0) - 75.0).abs() < 1e-12);
    }

    #[test]
    fn ecmwf_cloud_cover_value_is_scaled_to_percent() {
        // ECMWF reports 75% cloud cover as 0.75 under local parameter 192.
        // The resolver must apply the Proportion → Percent conversion.
        let info = lookup(98, 0, 6, 192).expect("ECMWF tcc must resolve");
        let display = default_display(info.source_unit);
        assert_eq!(display.display_unit, "%");
        assert!(display.has_conversion());
        assert!((display.convert(0.75) - 75.0).abs() < 1e-10);
    }

    // ---- parse_source_unit() sanity ----

    #[test]
    fn parse_known_units() {
        assert_eq!(parse_source_unit("K"), SourceUnit::Kelvin);
        assert_eq!(parse_source_unit("Pa"), SourceUnit::Pascal);
        assert_eq!(parse_source_unit("kg m-2"), SourceUnit::KgPerM2);
        assert_eq!(parse_source_unit("kg m-2 s-1"), SourceUnit::KgPerM2PerS);
        assert_eq!(parse_source_unit("m s-1"), SourceUnit::MetresPerSecond);
        assert_eq!(parse_source_unit("gpm"), SourceUnit::Gpm);
        assert_eq!(parse_source_unit("Proportion"), SourceUnit::Proportion);
        assert_eq!(parse_source_unit("%"), SourceUnit::Percent);
        assert_eq!(parse_source_unit("Numeric"), SourceUnit::Dimensionless);
    }

    /// Every spelling the old literal table listed still parses to its unit,
    /// and so do the other spellings of the same unit.
    #[test]
    fn parse_reads_every_spelling() {
        for (spellings, unit) in [
            (
                &["kg m-2", "kg/m2", "kg/m²", "kg/m^2", "kg m**-2", "kg.m-2"][..],
                SourceUnit::KgPerM2,
            ),
            (
                &["kg m-2 s-1", "kg/(m2 s)", "kg m⁻² s⁻¹", "kg/m2/s"][..],
                SourceUnit::KgPerM2PerS,
            ),
            (
                &["m s-1", "m/s", "m s**-1"][..],
                SourceUnit::MetresPerSecond,
            ),
            (&["m2 s-2", "m² s⁻²", "m^2/s^2"][..], SourceUnit::M2PerS2),
            (&["J kg-1", "J/kg"][..], SourceUnit::JoulesPerKg),
            (&["J m-2", "J/m2"][..], SourceUnit::JoulesPerM2),
            (&["W m-2", "W/m2"][..], SourceUnit::WattsPerM2),
            (&["kg kg-1", "kg/kg"][..], SourceUnit::KgPerKg),
            (&["s-1", "/s", "1/s"][..], SourceUnit::InversePerSec),
            (&["C", "°C", "degC"][..], SourceUnit::Celsius),
            (&["K", "kelvin"][..], SourceUnit::Kelvin),
            (
                &["Proportion", "(0 - 1)", "proportion"][..],
                SourceUnit::Proportion,
            ),
            (&["Numeric", "", " "][..], SourceUnit::Dimensionless),
        ] {
            for spelling in spellings {
                assert_eq!(parse_source_unit(spelling), unit, "{spelling:?}");
            }
        }
    }

    /// `ds_core::units::display_conversion` is this table's string-keyed
    /// twin (engine-bufr's): for every spelling `parse_source_unit` reads,
    /// the two give the same display unit and rule, and where ds_core has no
    /// rule GRIB's display is an identity.
    #[test]
    fn display_rules_agree_with_ds_core_for_every_spelling() {
        for spelling in [
            "K",
            "kelvin",
            "Pa",
            "kg m-2",
            "kg/m^2",
            "kg m**-2",
            "kg.m-2",
            "kg/m2",
            "kg/m²",
            "kg m-2 s-1",
            "kg/(m2 s)",
            "kg m⁻² s⁻¹",
            "kg/m2/s",
            "Proportion",
            "proportion",
            "(0 - 1)",
        ] {
            let core = ds_core::units::display_conversion(spelling).unwrap();
            let grib = default_display(parse_source_unit(spelling));
            assert_eq!(
                (grib.display_unit, grib.scale, grib.offset),
                (core.unit, core.scale, core.offset),
                "{spelling}"
            );
        }
        for spelling in [
            "m s-1",
            "m/s",
            "%",
            "J/kg",
            "W m-2",
            "kg kg-1",
            "s-1",
            "/s",
            "degC",
            "°C",
            "hPa",
            "mm",
            "m",
            "gpm",
            "Numeric",
            "1",
            "m2 s-2",
            "m**2 s**-2",
            "m^2/s^2",
            "m² s⁻²",
        ] {
            assert_eq!(ds_core::units::display_conversion(spelling), None);
            assert!(
                !default_display(parse_source_unit(spelling)).has_conversion(),
                "{spelling}"
            );
        }
    }

    /// The WMO spelling of a variant, or `None` for the two the code tables
    /// assign from a parameter's meaning: no unit string tells a temperature
    /// difference from a temperature, or metres of water from metres.
    /// Exhaustive, so a new variant must say how it is spelled.
    fn wmo_spelling(unit: SourceUnit) -> Option<&'static str> {
        Some(match unit {
            SourceUnit::Kelvin => "K",
            SourceUnit::KelvinDifference | SourceUnit::MetresOfWater => return None,
            SourceUnit::Celsius => "C",
            SourceUnit::Pascal => "Pa",
            SourceUnit::Hectopascal => "hPa",
            SourceUnit::KgPerM2 => "kg m-2",
            SourceUnit::KgPerM2PerS => "kg m-2 s-1",
            SourceUnit::MetresPerSecond => "m s-1",
            SourceUnit::Metres => "m",
            SourceUnit::Millimetres => "mm",
            SourceUnit::M2PerS2 => "m2 s-2",
            SourceUnit::Gpm => "gpm",
            SourceUnit::Proportion => "Proportion",
            SourceUnit::Percent => "%",
            SourceUnit::JoulesPerKg => "J kg-1",
            SourceUnit::JoulesPerM2 => "J m-2",
            SourceUnit::WattsPerM2 => "W m-2",
            SourceUnit::KgPerKg => "kg kg-1",
            SourceUnit::InversePerSec => "s-1",
            SourceUnit::Dimensionless => "Numeric",
            SourceUnit::Raw(s) => s,
        })
    }

    /// The table the lookups use, variant by variant: `default_display` of
    /// every spelled `SourceUnit`, including the `Raw` units the tables
    /// carry, gives ds_core's rule for its WMO spelling, or an identity
    /// where ds_core has none. The two unspelled variants are GRIB-only.
    #[test]
    fn every_spelled_variant_has_ds_core_rule() {
        let mut checked = 0;
        for unit in [
            SourceUnit::Kelvin,
            SourceUnit::KelvinDifference,
            SourceUnit::Celsius,
            SourceUnit::Pascal,
            SourceUnit::Hectopascal,
            SourceUnit::KgPerM2,
            SourceUnit::KgPerM2PerS,
            SourceUnit::MetresPerSecond,
            SourceUnit::Metres,
            SourceUnit::MetresOfWater,
            SourceUnit::Millimetres,
            SourceUnit::M2PerS2,
            SourceUnit::Gpm,
            SourceUnit::Proportion,
            SourceUnit::Percent,
            SourceUnit::JoulesPerKg,
            SourceUnit::JoulesPerM2,
            SourceUnit::WattsPerM2,
            SourceUnit::KgPerKg,
            SourceUnit::InversePerSec,
            SourceUnit::Dimensionless,
            SourceUnit::Raw("°"),
            SourceUnit::Raw("Pa s-1"),
            SourceUnit::Raw("DU"),
            SourceUnit::Raw("m3 m-3"),
        ] {
            let grib = default_display(unit);
            let Some(spelling) = wmo_spelling(unit) else {
                assert!(
                    matches!(
                        unit,
                        SourceUnit::KelvinDifference | SourceUnit::MetresOfWater
                    ),
                    "{unit:?}"
                );
                continue;
            };
            assert_eq!(parse_source_unit(spelling), unit, "{spelling:?}");
            match ds_core::units::display_conversion(spelling) {
                Some(core) => assert_eq!(
                    (grib.display_unit, grib.scale, grib.offset),
                    (core.unit, core.scale, core.offset),
                    "{unit:?}"
                ),
                None => assert!(!grib.has_conversion(), "{unit:?}"),
            }
            checked += 1;
        }
        assert_eq!(checked, 23);
    }

    #[test]
    fn parse_unknown_unit_is_raw() {
        let u = parse_source_unit("furlongs per fortnight");
        match u {
            SourceUnit::Raw(s) => assert_eq!(s, "furlongs per fortnight"),
            other => panic!("expected Raw, got {other:?}"),
        }
    }

    // ---- format_level_qualifier() ----

    #[test]
    fn qualifier_surface() {
        assert_eq!(format_level_qualifier(1, None), Some("surface".to_string()));
    }

    #[test]
    fn qualifier_msl() {
        assert_eq!(
            format_level_qualifier(101, None),
            Some("mean sea level".to_string())
        );
    }

    #[test]
    fn qualifier_hag_2m_integer_formatted() {
        assert_eq!(
            format_level_qualifier(103, Some(2.0)),
            Some("2 m above ground".to_string())
        );
    }

    #[test]
    fn qualifier_hag_10m() {
        assert_eq!(
            format_level_qualifier(103, Some(10.0)),
            Some("10 m above ground".to_string())
        );
    }

    #[test]
    fn qualifier_pressure_level_converts_pa_to_hpa() {
        // 50000 Pa = 500 hPa
        assert_eq!(
            format_level_qualifier(100, Some(50000.0)),
            Some("500 hPa".to_string())
        );
    }

    #[test]
    fn qualifier_soil_depth_fractional() {
        assert_eq!(
            format_level_qualifier(106, Some(0.1)),
            Some("0.1 m below ground".to_string())
        );
    }

    #[test]
    fn qualifier_missing_surface_type_is_none() {
        assert_eq!(format_level_qualifier(255, None), None);
    }

    /// NCEP's local cloud surfaces, as wgrib2's `src/Level.c` names them.
    #[test]
    fn qualifier_names_the_cloud_layers() {
        for (code, name) in [
            (214, "low cloud layer"),
            (215, "cloud ceiling"),
            (223, "middle cloud top"),
            (234, "high cloud layer"),
        ] {
            assert_eq!(format_level_qualifier(code, None).as_deref(), Some(name));
        }
    }

    #[test]
    fn qualifier_unknown_surface_type_is_disambiguated() {
        // Unknown type 230 (as of this writing) — still disambiguated with
        // the raw code so different levels remain distinguishable.
        let q = format_level_qualifier(230, None).unwrap();
        assert!(q.contains("230"));
    }

    // ---- compose_label() ----

    #[test]
    fn compose_label_appends_qualifier() {
        assert_eq!(
            compose_label("Pressure", Some("surface")),
            "Pressure (surface)"
        );
        assert_eq!(
            compose_label("Pressure", Some("mean sea level")),
            "Pressure (mean sea level)"
        );
        assert_eq!(
            compose_label("Temperature", Some("2 m above ground")),
            "Temperature (2 m above ground)"
        );
    }

    #[test]
    fn compose_label_skips_when_qualifier_already_in_base() {
        // GFS PRMSL has base label "Pressure reduced to MSL" — no need to
        // append "(mean sea level)".
        assert_eq!(
            compose_label("Pressure reduced to MSL", Some("mean sea level")),
            "Pressure reduced to MSL"
        );
        // And the case-insensitive exact-substring fallback works too.
        assert_eq!(
            compose_label("Total cloud cover", Some("entire atmosphere")),
            "Total cloud cover (entire atmosphere)"
        );
    }

    #[test]
    fn compose_label_no_qualifier() {
        assert_eq!(compose_label("Temperature", None), "Temperature");
    }

    /// The user-reported regression: ECMWF ships `msl` and `sp` under the
    /// same WMO triple (0, 3, 0) but distinguishes them via Code Table 4.5
    /// surface types. Without a level-aware label, both end up called
    /// "Pressure". With the fix they are distinct.
    #[test]
    fn ecmwf_pressure_disambiguation() {
        // Both resolve to the same WMO parameter…
        let sp_info = lookup(98, 0, 3, 0).unwrap();
        let msl_info = lookup(98, 0, 3, 0).unwrap();
        assert_eq!(sp_info.label, msl_info.label);
        assert_eq!(sp_info.label, "Pressure");

        // …but their Table 4.5 surface types are different.
        let sp_label = compose_label(sp_info.label, format_level_qualifier(1, None).as_deref());
        let msl_label = compose_label(msl_info.label, format_level_qualifier(101, None).as_deref());

        assert_eq!(sp_label, "Pressure (surface)");
        assert_eq!(msl_label, "Pressure (mean sea level)");
        assert_ne!(sp_label, msl_label, "sp and msl must be distinguishable");
    }
}
