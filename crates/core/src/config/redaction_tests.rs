//! No `Debug` output of a loaded config shows a URL's secrets (#1609).
//!
//! [`Planter`] is a deserializer that makes up a whole [`ServerConfig`]: it
//! visits every field serde knows, so a field added later is covered
//! without a change here. Each string is a URL with a secret of its own in
//! its userinfo and query, which names the field that printed it.
//!
//! Serde hides the field names of a table with a `flatten`ed member: the
//! `[wms]` tables and the style bundles' styles, which keep their unknown
//! keys. Those hold palettes and ranges only.

use std::cell::RefCell;
use std::collections::BTreeSet;

use serde::de::value::{Error, StrDeserializer};
use serde::de::{
    DeserializeSeed, Deserializer, EnumAccess, Error as _, IntoDeserializer, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use serde::Deserialize;

use super::ServerConfig;

/// Strings that are no location: ids, names, titles, durations, patterns
/// and object keys. They print as written, URLs in them too.
///
/// A new string setting fails the test until it is listed here or is a
/// [`crate::redact::SourceUrl`]. List it only if it can hold no URL, DSN,
/// password or token.
const NOT_LOCATIONS: &[&str] = &[
    "collections.apis",
    "collections.attribution.title",
    "collections.bufr.map.max_age",
    "collections.bufr.map.time_step",
    "collections.bufr.parameters.descriptors",
    "collections.bufr.parameters.label",
    "collections.bufr.parameters.name",
    "collections.bufr.parameters.observed_property",
    "collections.bufr.parameters.unit",
    "collections.bufr.retention",
    "collections.bufr.stale_after",
    "collections.bufr.wis2.client_id_prefix",
    "collections.bufr.wis2.dedup_window",
    "collections.bufr.wis2.topics",
    "collections.bufr.wis2.username",
    "collections.bufr.wis2.warmup",
    "collections.cap.default_ttl",
    "collections.cap.geocode_geometry",
    "collections.cap.geocode_property",
    "collections.cap.geocode_value_name",
    "collections.cap.language",
    "collections.cap.retention_grace",
    "collections.cap.status_filter",
    "collections.cap.wis2.client_id_prefix",
    "collections.cap.wis2.dedup_window",
    "collections.cap.wis2.topics",
    "collections.cap.wis2.username",
    "collections.cap.wis2.warmup",
    "collections.csv.map.max_age",
    "collections.csv.map.time_step",
    "collections.description",
    "collections.engine_type",
    "collections.expected_interval",
    "collections.geotiff.bucket",
    "collections.geotiff.exclude_patterns",
    "collections.geotiff.filename_pattern",
    "collections.geotiff.filename_template",
    "collections.geotiff.parameter",
    "collections.geotiff.prefix_pattern",
    "collections.geotiff.stac_asset_key",
    "collections.geotiff.time_window",
    "collections.geotiff.timestamp_format",
    "collections.geotiff.unit",
    "collections.grib.azure.account",
    "collections.grib.azure.container",
    "collections.grib.bucket",
    "collections.grib.data_suffix",
    "collections.grib.expected_steps.key",
    "collections.grib.fallback.azure.account",
    "collections.grib.fallback.azure.container",
    "collections.grib.fallback.bucket",
    "collections.grib.filename_contains",
    "collections.grib.files.filename_template",
    "collections.grib.files.leads",
    "collections.grib.files.mesh.latitude",
    "collections.grib.files.mesh.longitude",
    "collections.grib.files.min_age",
    "collections.grib.files.parameters.file",
    "collections.grib.files.parameters.leads",
    "collections.grib.files.parameters.name",
    "collections.grib.files.prefix_pattern",
    "collections.grib.files.run_grace",
    "collections.grib.files.run_window",
    "collections.grib.index_format",
    "collections.grib.index_suffix",
    "collections.grib.parameters",
    "collections.grib.prefix_pattern",
    "collections.grib.time_window",
    "collections.grib.wis2.client_id_prefix",
    "collections.grib.wis2.dedup_window",
    "collections.grib.wis2.stale_after",
    "collections.grib.wis2.topics",
    "collections.grib.wis2.username",
    "collections.id",
    "collections.keywords",
    "collections.license.title",
    "collections.license.type",
    "collections.netcdf.filename_template",
    "collections.netcdf.min_age",
    "collections.netcdf.prefix_pattern",
    "collections.netcdf.prewarm_variables",
    "collections.netcdf.run_grace",
    "collections.netcdf.time_window",
    "collections.netcdf.titles.key",
    "collections.netcdf.variables",
    "collections.nowcast.horizon",
    "collections.nowcast.impact_name_property",
    "collections.nowcast.impact_source",
    "collections.nowcast.impact_weight_property",
    "collections.nowcast.lightning_source",
    "collections.nowcast.radar_source",
    "collections.nowcast.source",
    "collections.nowcast.step",
    "collections.odim.bucket",
    "collections.odim.discovery",
    "collections.odim.filename_pattern",
    "collections.odim.filename_template",
    "collections.odim.forget_sites_after",
    "collections.odim.nod_key_pattern",
    "collections.odim.parameter",
    "collections.odim.prefix_pattern",
    "collections.odim.prewarm_quantities",
    "collections.odim.time_window",
    "collections.odim.timestamp_format",
    "collections.odim.unit",
    "collections.period.cadence",
    "collections.period.parameter",
    "collections.period.source",
    "collections.period.statistic",
    "collections.period.windows",
    "collections.postgis.map.max_age",
    "collections.postgis.map.time_step",
    "collections.postgis.observations.cloud_indicator_col",
    "collections.postgis.observations.columns.column",
    "collections.postgis.observations.columns.parameter",
    "collections.postgis.observations.default_datetime",
    "collections.postgis.observations.geom_col",
    "collections.postgis.observations.id_col",
    "collections.postgis.observations.locations_window",
    "collections.postgis.observations.param_col",
    "collections.postgis.observations.peak_current_col",
    "collections.postgis.observations.shape",
    "collections.postgis.observations.station_fk_col",
    "collections.postgis.observations.table",
    "collections.postgis.observations.tables.geom_col",
    "collections.postgis.observations.tables.parameter",
    "collections.postgis.observations.tables.station_fk_col",
    "collections.postgis.observations.tables.table",
    "collections.postgis.observations.tables.time_col",
    "collections.postgis.observations.tables.time_col_tz",
    "collections.postgis.observations.tables.value_col",
    "collections.postgis.observations.time_col",
    "collections.postgis.observations.time_col_tz",
    "collections.postgis.observations.value_col",
    "collections.postgis.parameters.label",
    "collections.postgis.parameters.name",
    "collections.postgis.parameters.observed_property",
    "collections.postgis.parameters.source_key",
    "collections.postgis.parameters.unit",
    "collections.postgis.pool_label",
    "collections.postgis.stations.geom_col",
    "collections.postgis.stations.id_col",
    "collections.postgis.stations.label_col",
    "collections.postgis.stations.property_cols",
    "collections.postgis.stations.table",
    "collections.postgis.stations.where",
    "collections.preview.time_window",
    "collections.querydata.wms_parameter",
    "collections.satellite.bucket",
    "collections.satellite.composites.blue.minus",
    "collections.satellite.composites.blue.parameter",
    "collections.satellite.composites.green.minus",
    "collections.satellite.composites.green.parameter",
    "collections.satellite.composites.name",
    "collections.satellite.composites.recipe",
    "collections.satellite.composites.red.minus",
    "collections.satellite.composites.red.parameter",
    "collections.satellite.composites.title",
    "collections.satellite.products.parameter",
    "collections.satellite.products.product",
    "collections.satellite.products.title",
    "collections.satellite.products.unit",
    "collections.satellite.products.variable",
    "collections.satellite.provider",
    "collections.satellite.time_window",
    "collections.station_grid.cadence",
    "collections.station_grid.elevation_parameter",
    "collections.station_grid.elevation_source",
    "collections.station_grid.grid.crs",
    "collections.station_grid.land_mask_parameter",
    "collections.station_grid.land_mask_source",
    "collections.station_grid.max_age",
    "collections.station_grid.method",
    "collections.station_grid.parameters",
    "collections.station_grid.source",
    "collections.title",
    "collections.zarr.bucket",
    "collections.zarr.icechunk.branch",
    "collections.zarr.icechunk.region",
    "collections.zarr.icechunk.snapshot",
    "collections.zarr.icechunk.tag",
    "collections.zarr.parameters",
    "collections.zarr.path",
    "colormaps.color_stops.color",
    "colormaps.interpolation",
    "colormaps.name",
    "colormaps.nodata_color",
    "colormaps.title",
    "mcp.allowed_hosts",
    "parameter_defaults.colormap",
    "parameter_defaults.contains",
    "parameter_defaults.contour_title",
    "parameter_defaults.contours.color",
    "parameter_defaults.contours.unit",
    "parameter_defaults.names",
    "parameter_defaults.unit_ranges.unit",
    "server.collections_dir",
    "server.colormaps_dir",
    "server.host",
    "server.ops_listen",
    "server.state_dir",
    "style_bundles.id",
];

/// What a field that rejects a planted string takes in its place.
enum Value {
    Text(&'static str),
    Number(u64),
    /// Left out: a table of its own form, which holds no location.
    Absent,
}

/// By path. A field that rejects both its plant and an entry here fails the
/// test, naming its path.
const VALUES: &[(&str, Value)] = &[
    ("server.trust_proxy_headers", Value::Text("forwarded")),
    (
        "discovery.catalogue",
        Value::Text("https://u:s3cret@gdc.example"),
    ),
    (
        "collections.discovery.wis2_topic",
        Value::Text("weather/prediction"),
    ),
    (
        "collections.discovery.wcmp2_record",
        Value::Text("urn:wmo:md:centre:record"),
    ),
    ("memory.caches.key", Value::Number(1)),
    ("collections.geotiff.tile_cache_mb", Value::Number(1)),
    ("collections.grib.grid_cache_mb", Value::Number(1)),
    ("collections.grib.message_cache_mb", Value::Number(1)),
    ("collections.grib.point_index_cache_mb", Value::Number(1)),
    ("collections.zarr.cache_mb", Value::Number(1)),
    (
        "collections.zarr.icechunk.decoded_cache_mb",
        Value::Number(1),
    ),
    ("collections.station_grid.exclude_where", Value::Absent),
    ("style_bundles.parameters", Value::Absent),
];

#[derive(Default)]
struct Planted {
    /// The path of each planted string: secret `n` belongs to `strings[n]`.
    strings: Vec<String>,
    /// Where deserializing failed first.
    failed: Option<String>,
}

#[derive(Clone)]
struct Planter<'a> {
    path: String,
    planted: &'a RefCell<Planted>,
}

impl<'a> Planter<'a> {
    fn at(&self, name: &str) -> Self {
        Self {
            path: format!("{}.{name}", self.path)
                .trim_start_matches('.')
                .into(),
            planted: self.planted,
        }
    }

    fn value(&self) -> Option<&'static Value> {
        VALUES
            .iter()
            .find(|(path, _)| *path == self.path)
            .map(|(_, value)| value)
    }

    /// Deserialize the value here, keeping where it failed.
    fn plant<'de, T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        let result = seed.deserialize(self.clone());
        if result.is_err() {
            let mut planted = self.planted.borrow_mut();
            planted.failed.get_or_insert(self.path);
        }
        result
    }

    fn text<'de, V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value() {
            Some(Value::Text(text)) => visitor.visit_str(text),
            Some(Value::Number(n)) => visitor.visit_u64(*n),
            _ => {
                let n = {
                    let strings = &mut self.planted.borrow_mut().strings;
                    strings.push(self.path);
                    strings.len() - 1
                };
                visitor.visit_string(format!("https://u:s3cret{n}_@h.example/a?sig=s3cret{n}_"))
            }
        }
    }
}

macro_rules! plant {
    ($($method:ident => $visit:ident($value:expr),)*) => {
        $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            visitor.$visit($value)
        })*
    };
}

impl<'de> Deserializer<'de> for Planter<'_> {
    type Error = Error;

    plant! {
        deserialize_bool => visit_bool(true),
        deserialize_i8 => visit_i8(1),
        deserialize_i16 => visit_i16(1),
        deserialize_i32 => visit_i32(1),
        deserialize_i64 => visit_i64(1),
        deserialize_u8 => visit_u8(1),
        deserialize_u16 => visit_u16(1),
        deserialize_u32 => visit_u32(1),
        deserialize_u64 => visit_u64(1),
        deserialize_f32 => visit_f32(1.0),
        deserialize_f64 => visit_f64(1.0),
        deserialize_char => visit_char('a'),
        deserialize_bytes => visit_bytes(b"a"),
        deserialize_byte_buf => visit_bytes(b"a"),
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.text(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.text(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.text(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_some(self)
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_seq(Items(self, 1))
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_seq(Items(self, len))
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_seq(Items(self, len))
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_map(Entries(self, &["key"]))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_map(Entries(self, fields))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_enum(FirstVariant(variants[0]))
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.text(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }
}

/// A list of so many planted elements, all under the list's own path.
struct Items<'a>(Planter<'a>, usize);

impl<'de> SeqAccess<'de> for Items<'_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        if self.1 == 0 {
            return Ok(None);
        }
        self.1 -= 1;
        self.0.clone().plant(seed).map(Some)
    }
}

/// A table with every one of its keys, but the absent ones.
struct Entries<'a>(Planter<'a>, &'static [&'static str]);

impl<'de> MapAccess<'de> for Entries<'_> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        while let Some(key) = self.1.first() {
            if !matches!(self.0.at(key).value(), Some(Value::Absent)) {
                let key: StrDeserializer<'_, Error> = (*key).into_deserializer();
                return seed.deserialize(key).map(Some);
            }
            self.1 = &self.1[1..];
        }
        Ok(None)
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, Error> {
        let (key, rest) = self.1.split_first().expect("a key precedes its value");
        self.1 = rest;
        self.0.at(key).plant(seed)
    }
}

struct FirstVariant(&'static str);

impl<'de> EnumAccess<'de> for FirstVariant {
    type Error = Error;
    type Variant = Self;

    fn variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<(T::Value, Self), Error> {
        let name: StrDeserializer<'_, Error> = self.0.into_deserializer();
        Ok((seed.deserialize(name)?, self))
    }
}

impl<'de> VariantAccess<'de> for FirstVariant {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        Ok(())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, _seed: T) -> Result<T::Value, Error> {
        Err(Error::custom("an enum with data needs a planted value"))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _: V) -> Result<V::Value, Error> {
        Err(Error::custom("an enum with data needs a planted value"))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Error> {
        Err(Error::custom("an enum with data needs a planted value"))
    }
}

#[test]
fn a_configs_debug_output_shows_no_urls_secret() {
    let planted = RefCell::default();
    let planter = Planter {
        path: String::new(),
        planted: &planted,
    };
    let config = ServerConfig::deserialize(planter);
    let planted = planted.into_inner();
    let config = config.unwrap_or_else(|e| {
        panic!(
            "`{}` takes no planted URL ({e}): give it a value in VALUES",
            planted.failed.unwrap_or_default()
        )
    });
    let shown = format!("{config:?}");
    assert!(!shown.contains("s3cret@"), "a planted value is printed");
    let covered = |path: &str| planted.strings.iter().any(|p| p == path);
    for path in [
        "server.admin_token",
        "collections.data_path",
        "collections.grib.fallback.azure.token_url",
        "collections.cap.wis2.password",
        "collections.postgis.dsn_env",
    ] {
        assert!(covered(path), "nothing is planted at {path}");
    }
    let printed: BTreeSet<&str> = planted
        .strings
        .iter()
        .enumerate()
        .filter(|(n, _)| shown.contains(&format!("s3cret{n}_")))
        .map(|(_, path)| path.as_str())
        .collect();
    let listed: BTreeSet<&str> = NOT_LOCATIONS.iter().copied().collect();
    let leaked: Vec<_> = printed.difference(&listed).collect();
    assert!(
        leaked.is_empty(),
        "`Debug` prints these as written: make each a `SourceUrl`, or list it in \
         NOT_LOCATIONS if it can hold no secret: {leaked:#?}"
    );
    let stale: Vec<_> = listed.difference(&printed).collect();
    assert!(stale.is_empty(), "no longer printed as written: {stale:#?}");
}
