use chrono::{DateTime, Utc};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::map_engine::{default_request_time, CompositeDef, MapEngine, RasterInfo};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;

use crate::feature_info::{composite_is_queryable, layer_is_queryable};
use crate::params;
use ds_render::{CompositeSpec, StyleInfo};

/// The SLD namespace, which `GetLegendGraphic` belongs to: the WMS 1.3.0
/// schema's `<Request>` holds GetCapabilities, GetMap and GetFeatureInfo,
/// then only extended operations, and SLD 1.1.0 declares
/// `sld:GetLegendGraphic` as one.
const SLD_NAMESPACE: &str = "http://www.opengis.net/sld";

/// Each namespace the document uses with the schema that defines it, as the
/// root's `xsi:schemaLocation` pairs them, so a validator can find both:
/// WMS 1.3.0's capabilities schema, and SLD 1.1.0's, which declares
/// `sld:GetLegendGraphic`. Without the second pair the document is invalid.
const SCHEMA_LOCATION: &str = "http://www.opengis.net/wms \
     http://schemas.opengis.net/wms/1.3.0/capabilities_1_3_0.xsd \
     http://www.opengis.net/sld \
     http://schemas.opengis.net/sld/1.1.0/sld_capabilities.xsd";

/// Every format a request error comes in, for the `<Exception>` element:
/// `XML`, the ServiceExceptionReport. The `EXCEPTIONS` parameter is not
/// honoured, so `INIMAGE` and `BLANK` are not offered (#1027).
const EXCEPTION_FORMATS: &[&str] = &["XML"];

/// The image format every LegendURL links to and names in its `<Format>`.
const LEGEND_URL_FORMAT: &str = "image/png";

/// The root layer's extent, `[west, south, east, north]`: the whole globe,
/// which a layer whose collection has no extent yet inherits (#1480).
const ROOT_LAYER_EXTENT: [f64; 4] = [-180.0, -90.0, 180.0, 90.0];

/// Generate WMS 1.3.0 GetCapabilities XML.
///
/// `point_engines` are the collections whose engine answers position
/// queries ([`crate::handlers::WmsState::point_engines`]): their layers that
/// show a parameter's own values (#1064) and their RGB composites (#1100)
/// are `queryable="1"`, as are the layers that draw features their engine
/// picks (#1100).
///
/// Uses quick-xml Writer to ensure all text content is properly escaped.
/// Never builds XML via format!() or string concatenation (XML injection risk).
pub fn get_capabilities_xml(
    engines: &HashMap<String, Arc<dyn MapEngine>>,
    collections: &HashMap<String, CollectionConfig>,
    styles: &HashMap<String, HashMap<String, StyleInfo>>,
    point_engines: &HashMap<String, Arc<dyn EdrEngine>>,
    base_url: &str,
) -> Vec<u8> {
    let mut writer = Writer::new(Vec::new());

    // XML declaration
    let _ = writer.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)));

    // Root element
    let mut root = BytesStart::new("WMS_Capabilities");
    root.push_attribute(("version", "1.3.0"));
    root.push_attribute(("xmlns", "http://www.opengis.net/wms"));
    root.push_attribute(("xmlns:xlink", "http://www.w3.org/1999/xlink"));
    root.push_attribute(("xmlns:sld", SLD_NAMESPACE));
    root.push_attribute(("xmlns:xsi", "http://www.w3.org/2001/XMLSchema-instance"));
    root.push_attribute(("xsi:schemaLocation", SCHEMA_LOCATION));
    let _ = writer.write_event(Event::Start(root));

    // Service section
    write_service(&mut writer, base_url);

    // Capability section: Request, then Exception, then the layers, in the
    // order of the schema's `Capability` sequence.
    let _ = writer.write_event(Event::Start(BytesStart::new("Capability")));
    write_request(&mut writer, base_url);
    write_exception(&mut writer);

    // Root Layer (container for all layers)
    let _ = writer.write_event(Event::Start(BytesStart::new("Layer")));
    write_text_element(&mut writer, "Title", "MeteoCore - WMS");

    // Supported CRS
    for crs in params::supported_crs_list() {
        write_text_element(&mut writer, "CRS", crs);
    }

    // Every named layer has an EX_GeographicBoundingBox and a BoundingBox,
    // stated or inherited (WMS 1.3.0 §7.2.4.6.6, §7.2.4.6.8). A collection
    // whose engine reports no extent, before its first scan finds data or
    // while its source is empty, states neither, so the root states the
    // whole globe for it to inherit (#1480). A layer with an extent states
    // its own boxes, which replace these.
    write_bounding_boxes(&mut writer, ROOT_LAYER_EXTENT);

    // Individual layers (one per collection), in collection-id order, as the
    // OGC API `/collections` list. The registry is a HashMap, whose order
    // changes with every process: clients saw the layers reshuffled at each
    // restart, and the OGC test suite, which picks the first or last named
    // layer, picked a different one each run (#1102).
    let mut ordered: Vec<(&String, &CollectionConfig)> = collections.iter().collect();
    ordered.sort_unstable_by(|a, b| a.0.cmp(b.0));
    for (id, config) in ordered {
        if let Some(engine) = engines.get(id) {
            let info = engine.raster_info_shared();

            if has_child_layers(&info, &engine.composites()) {
                // Multi-parameter engine: parent layer (not requestable) with
                // nested child layers per parameter, then one per RGB
                // composite (#819). Each child resolves its own style map,
                // so pass the whole registry down.
                write_parent_layer(
                    &mut writer,
                    id,
                    config,
                    &info,
                    styles,
                    point_engines,
                    base_url,
                    engine.as_ref(),
                );
            } else {
                // Single-parameter engine: one requestable layer, drawing
                // its one parameter.
                let parameter = info
                    .parameters
                    .first()
                    .map(|p| p.name.as_str())
                    .or(Some(info.parameter.as_str()).filter(|p| !p.is_empty()));
                // The parameter GetMap settles for the layer's default style.
                let drawn =
                    ds_render::resolve_layer_style(styles, id, None, Some(&info), "default")
                        .ok()
                        .and_then(|resolved| resolved.parameter);
                write_layer(
                    &mut writer,
                    id,
                    config,
                    &info,
                    styles.get(id.as_str()),
                    base_url,
                    None,
                    &LayerAxes::of(engine.as_ref(), &info, drawn),
                    layer_is_queryable(point_engines, id, engine.as_ref(), parameter),
                );
            }
        }
    }

    let _ = writer.write_event(Event::End(BytesEnd::new("Layer"))); // root Layer
    let _ = writer.write_event(Event::End(BytesEnd::new("Capability")));
    let _ = writer.write_event(Event::End(BytesEnd::new("WMS_Capabilities")));

    writer.into_inner()
}

/// Whether GetCapabilities writes a collection as an unnamed parent layer
/// with a named child layer `{id}/{name}` per parameter, then per RGB
/// composite (#819), rather than as the one named layer `{id}`.
pub(crate) fn has_child_layers(info: &RasterInfo, composites: &[CompositeDef]) -> bool {
    info.parameters.len() > 1 || !composites.is_empty()
}

/// The `{name}`s of a collection's child layers `{id}/{name}`, in the order
/// GetCapabilities writes them, or `None` for a collection written as the
/// one layer `{id}` ([`has_child_layers`]). A `LayerNotDefined` hint names
/// these layers (#118), so it lists no layer GetCapabilities does not.
pub(crate) fn child_layer_names<'a>(
    info: &'a RasterInfo,
    composites: &'a [CompositeDef],
) -> Option<impl Iterator<Item = &'a str>> {
    has_child_layers(info, composites).then(|| {
        info.parameters
            .iter()
            .map(|parameter| parameter.name.as_str())
            .chain(composites.iter().map(|composite| composite.name.as_str()))
    })
}

/// Write the `<Service>` section in WMS 1.3.0 schema order: `Name`, `Title`,
/// `Abstract`, the mandatory `OnlineResource`, then the limits GetMap
/// enforces — `LayerLimit`, `MaxWidth`, `MaxHeight` — read from the same
/// constants as [`params::WmsQuery::validate_get_map`], so the advertised
/// limits cannot drift from the ones GetMap applies (#1012).
fn write_service(writer: &mut Writer<Vec<u8>>, base_url: &str) {
    let _ = writer.write_event(Event::Start(BytesStart::new("Service")));
    write_text_element(writer, "Name", "WMS");
    write_text_element(writer, "Title", "MeteoCore - WMS");
    write_text_element(writer, "Abstract", "Metocean Data Server — OGC WMS 1.3.0");

    let service_url = format!("{base_url}/wms");
    let mut or = BytesStart::new("OnlineResource");
    or.push_attribute(("xlink:type", "simple"));
    or.push_attribute(("xlink:href", service_url.as_str()));
    let _ = writer.write_event(Event::Empty(or));

    write_text_element(writer, "LayerLimit", &params::LAYER_LIMIT.to_string());
    let max_dimension = params::MAX_MAP_DIMENSION.to_string();
    write_text_element(writer, "MaxWidth", &max_dimension);
    write_text_element(writer, "MaxHeight", &max_dimension);
    let _ = writer.write_event(Event::End(BytesEnd::new("Service")));
}

fn write_request(writer: &mut Writer<Vec<u8>>, base_url: &str) {
    let _ = writer.write_event(Event::Start(BytesStart::new("Request")));

    // GetCapabilities
    let _ = writer.write_event(Event::Start(BytesStart::new("GetCapabilities")));
    write_format(writer, "text/xml");
    write_dcp_type(writer, base_url);
    let _ = writer.write_event(Event::End(BytesEnd::new("GetCapabilities")));

    // GetMap and GetLegendGraphic accept the same image formats — iterate
    // `ImageFormat::MIME_TYPES` so the advertised list can't drift from what the
    // handlers actually serve. GetFeatureInfo answers in INFO_FORMATS, and
    // the schema's sequence puts it right after GetMap. GetLegendGraphic is
    // SLD's operation, written `sld:GetLegendGraphic` (see `SLD_NAMESPACE`)
    // after them; its children stay WMS elements, of the WMS schema's
    // `OperationType`.
    for (op, formats) in [
        ("GetMap", ds_render::ImageFormat::MIME_TYPES),
        ("GetFeatureInfo", params::INFO_FORMATS),
        ("sld:GetLegendGraphic", ds_render::ImageFormat::MIME_TYPES),
    ] {
        let _ = writer.write_event(Event::Start(BytesStart::new(op)));
        for format in formats {
            write_format(writer, format);
        }
        write_dcp_type(writer, base_url);
        let _ = writer.write_event(Event::End(BytesEnd::new(op)));
    }

    let _ = writer.write_event(Event::End(BytesEnd::new("Request")));
}

/// Write `<Exception>`: the formats request errors come in, which the WMS
/// 1.3.0 schema requires right after `<Request>`.
fn write_exception(writer: &mut Writer<Vec<u8>>) {
    let _ = writer.write_event(Event::Start(BytesStart::new("Exception")));
    for format in EXCEPTION_FORMATS {
        write_format(writer, format);
    }
    let _ = writer.write_event(Event::End(BytesEnd::new("Exception")));
}

fn write_format(writer: &mut Writer<Vec<u8>>, format: &str) {
    write_text_element(writer, "Format", format);
}

fn write_dcp_type(writer: &mut Writer<Vec<u8>>, base_url: &str) {
    let _ = writer.write_event(Event::Start(BytesStart::new("DCPType")));
    let _ = writer.write_event(Event::Start(BytesStart::new("HTTP")));
    let _ = writer.write_event(Event::Start(BytesStart::new("Get")));

    let wms_url = format!("{base_url}/wms?");
    let mut or = BytesStart::new("OnlineResource");
    or.push_attribute(("xlink:type", "simple"));
    or.push_attribute(("xlink:href", wms_url.as_str()));
    let _ = writer.write_event(Event::Empty(or));

    let _ = writer.write_event(Event::End(BytesEnd::new("Get")));
    let _ = writer.write_event(Event::End(BytesEnd::new("HTTP")));
    let _ = writer.write_event(Event::End(BytesEnd::new("DCPType")));
}

/// Write a parent layer for a multi-parameter collection.
/// The parent is not directly requestable — child layers per parameter are.
///
/// `styles` is the whole registry, not one collection's map: each child layer
/// advertises the styles of its OWN `"{id}/{param}"` key when the collection
/// registers one. Reusing the collection map for every child advertised
/// parameter-scoped styles on layers that would reject them at GetMap time
/// (and hid the ones that layer really has).
#[allow(clippy::too_many_arguments)]
fn write_parent_layer(
    writer: &mut Writer<Vec<u8>>,
    id: &str,
    config: &CollectionConfig,
    info: &RasterInfo,
    styles: &HashMap<String, HashMap<String, StyleInfo>>,
    point_engines: &HashMap<String, Arc<dyn EdrEngine>>,
    base_url: &str,
    engine: &dyn MapEngine,
) {
    let axes = LayerAxes::of(engine, info, None);
    let _ = writer.write_event(Event::Start(BytesStart::new("Layer")));

    // Parent has no Name element — makes it non-requestable per WMS spec
    write_text_element(writer, "Title", &config.title);
    write_text_element(writer, "Abstract", &config.description);
    write_keyword_list(writer, &config.keywords);

    // CRS, bbox, time on parent — inherited by children
    write_layer_metadata(writer, info, &axes);

    // Attribution (provider, license) after Dimension, before nested child Layers.
    write_attribution(writer, config);

    // Child layers — one per parameter. When the collection carries a
    // `layer_subtitle` (e.g. a radar site place name), prepend it to the child
    // Title so WMS clients that render a flat layer list (ignoring this parent
    // tree) can still tell sibling collections apart — otherwise every site's
    // child layer is titled identically (just the parameter).
    for parameter in &info.parameters {
        let short_name = &parameter.name;
        let title = &parameter.title;
        let child_layer_name = format!("{id}/{short_name}");
        let child_title = match &info.layer_subtitle {
            Some(subtitle) => format!("{subtitle} — {title}"),
            None => title.clone(),
        };
        // The child's own style map when it has one (per-parameter defaults,
        // parameter-scoped bundle extras); the collection's otherwise — which
        // is what GetMap resolves for this LAYER.
        let child_styles = styles.get(&child_layer_name).or_else(|| styles.get(id));
        // A parameter with its own time axis, runs or default run
        // re-declares that dimension, replacing the parent's (WMS 1.3.0
        // Table 7: Dimension inheritance is "replace").
        let child_axes = LayerAxes::of(engine, info, Some(short_name)).replacing(&axes);
        write_layer(
            writer,
            &child_layer_name,
            config,
            info,
            child_styles,
            base_url,
            Some(&child_title),
            &child_axes,
            layer_is_queryable(point_engines, id, engine, Some(short_name)),
        );
    }

    // Child layers — one per RGB composite (#819), after the parameters. A
    // composite has its own time axis, the scans every band has, and one
    // style, `default`, whose legend is the channel list.
    for composite in engine.composites().iter() {
        let child_layer_name = format!("{id}/{}", composite.name);
        let child_title = match &info.layer_subtitle {
            Some(subtitle) => format!("{subtitle} — {}", composite.title),
            None => composite.title.clone(),
        };
        let child_axes = LayerAxes::of(engine, info, Some(&composite.name)).replacing(&axes);
        let spec = CompositeSpec::from(composite);
        let queryable = composite_is_queryable(point_engines, id, engine, &spec.parameters);
        write_composite_layer(
            writer,
            &child_layer_name,
            &child_title,
            &spec,
            base_url,
            &child_axes,
            queryable,
        );
    }

    let _ = writer.write_event(Event::End(BytesEnd::new("Layer")));
}

/// Write an RGB composite's child layer: its name and title, an abstract
/// naming what each channel reads, the dimensions it re-declares (`axes`,
/// as [`write_layer`]'s: its own `time`) and its one style, `default`, with a LegendURL to the channel-list legend.
/// `queryable`: GetFeatureInfo answers each band's value there
/// ([`composite_is_queryable`], #1100).
fn write_composite_layer(
    writer: &mut Writer<Vec<u8>>,
    layer_name: &str,
    title: &str,
    spec: &CompositeSpec,
    base_url: &str,
    axes: &LayerAxes<'_>,
    queryable: bool,
) {
    let mut layer = BytesStart::new("Layer");
    layer.push_attribute(("queryable", if queryable { "1" } else { "0" }));
    layer.push_attribute(("opaque", "1"));
    let _ = writer.write_event(Event::Start(layer));

    write_text_element(writer, "Name", layer_name);
    write_text_element(writer, "Title", title);
    let channels: Vec<String> = ["red", "green", "blue"]
        .iter()
        .enumerate()
        .map(|(i, channel)| format!("{channel} {}", spec.channel_label(i)))
        .collect();
    write_text_element(
        writer,
        "Abstract",
        &format!("RGB composite: {}", channels.join(", ")),
    );
    axes.write_time(writer);
    axes.write_reference_time(writer);
    write_style(
        writer,
        layer_name,
        ds_render::COMPOSITE_STYLE,
        "Default",
        base_url,
    );

    let _ = writer.write_event(Event::End(BytesEnd::new("Layer")));
}

/// A layer's `time` and `reference_time` dimensions: their values and
/// defaults. An axis without values is not written.
///
/// The defaults are what a GetMap naming neither draws, so all of a layer's
/// advertised defaults, the elevation's included, draw together (#1528).
/// Not the latest run: the default time is the latest over every run, which
/// a shorter or still arriving latest run does not reach, and a named run is
/// drawn exactly (#1451).
struct LayerAxes<'a> {
    times: Cow<'a, [DateTime<Utc>]>,
    /// Whether `times` are the parameter's own (`MapEngine::parameter_times`).
    own_times: bool,
    default_time: Option<DateTime<Utc>>,
    /// The runs that have the layer, ascending: a run without a time step
    /// for it is `InvalidDimensionValue` when named.
    runs: Cow<'a, [DateTime<Utc>]>,
    default_run: Option<DateTime<Utc>>,
}

impl<'a> LayerAxes<'a> {
    /// The axes of the layer drawing `parameter` (or the composite of that
    /// name), `None` the engine's default, through the methods GetMap
    /// resolves a layer with (`api_common::subset::resolve_time_and_run`):
    /// snapshot reads, one per run.
    fn of(engine: &dyn MapEngine, info: &'a RasterInfo, parameter: Option<&str>) -> Self {
        let own = parameter.and_then(|p| engine.parameter_times(p));
        let own_times = own.is_some();
        let times = own.map_or(Cow::Borrowed(&info.times[..]), |own| {
            Cow::Owned(own.to_vec())
        });
        let default_time = default_request_time(engine, info, parameter);
        let has_layer = |run: &DateTime<Utc>| {
            !engine
                .run_times(parameter, *run)
                .is_some_and(|times| times.is_empty())
        };
        let every = &info.reference_times;
        let mut runs = Cow::Borrowed(&every[..]);
        if !every.iter().all(has_layer) {
            let own: Vec<_> = every.iter().copied().filter(has_layer).collect();
            // None of them: a catalog swapped since `info` was read.
            if !own.is_empty() {
                runs = Cow::Owned(own);
            }
        }
        let default_run = (!runs.is_empty())
            .then(|| engine.resolve_parameter_reference_time(parameter, default_time, None))
            .flatten()
            .filter(|run| runs.binary_search(run).is_ok())
            .or_else(|| runs.last().copied());
        Self {
            times,
            own_times,
            default_time,
            runs,
            default_run,
        }
    }

    /// The axes a child layer re-declares: its own times, and its runs and
    /// default run where they differ from its parent's. The others are
    /// emptied, so inherited.
    fn replacing(mut self, parent: &LayerAxes<'_>) -> Self {
        if !self.own_times {
            self.times = Cow::Borrowed(&[]);
        }
        if (&self.runs, self.default_run) == (&parent.runs, parent.default_run) {
            self.runs = Cow::Borrowed(&[]);
        }
        self
    }

    fn write_time(&self, writer: &mut Writer<Vec<u8>>) {
        write_time_axis(writer, "time", &self.times, self.default_time, true);
    }

    /// The model run dimension, beside `time`, the *valid* time axis: the
    /// de-facto ncWMS/THREDDS convention, requested as
    /// `DIM_REFERENCE_TIME`. No `nearestValue`: the run must match an
    /// advertised value exactly.
    fn write_reference_time(&self, writer: &mut Writer<Vec<u8>>) {
        write_time_axis(
            writer,
            "reference_time",
            &self.runs,
            self.default_run,
            false,
        );
    }
}

/// Write a single requestable layer.
/// If `param_title` is Some, this is a child of a multi-param parent and we
/// skip inherited metadata (CRS, bbox, dimensions) since the parent already
/// has it, and `axes` are only those that replace the inherited ones
/// ([`LayerAxes::replacing`]). `queryable`: GetFeatureInfo answers for the
/// layer ([`layer_is_queryable`]).
#[allow(clippy::too_many_arguments)]
fn write_layer(
    writer: &mut Writer<Vec<u8>>,
    layer_name: &str,
    config: &CollectionConfig,
    info: &RasterInfo,
    layer_styles: Option<&HashMap<String, StyleInfo>>,
    base_url: &str,
    param_title: Option<&str>,
    axes: &LayerAxes<'_>,
    queryable: bool,
) {
    let mut layer = BytesStart::new("Layer");
    layer.push_attribute(("queryable", if queryable { "1" } else { "0" }));
    layer.push_attribute(("opaque", "1"));
    let _ = writer.write_event(Event::Start(layer));

    write_text_element(writer, "Name", layer_name);

    if let Some(title) = param_title {
        write_text_element(writer, "Title", title);
    } else {
        write_text_element(writer, "Title", &config.title);
        write_text_element(writer, "Abstract", &config.description);
        // Keywords belong on the collection's own layer; child layers of a
        // multi-param parent inherit none (the parent carries them).
        write_keyword_list(writer, &config.keywords);
    }

    // For top-level (non-nested) layers, write full metadata.
    // For nested child layers, parent already has CRS/bbox/time.
    if param_title.is_none() {
        write_layer_metadata(writer, info, axes);
        // Attribution (provider, license) after Dimension, before Style.
        write_attribution(writer, config);
    } else {
        axes.write_time(writer);
        axes.write_reference_time(writer);
    }

    // Styles
    write_layer_styles(writer, layer_name, layer_styles, base_url);

    let _ = writer.write_event(Event::End(BytesEnd::new("Layer")));
}

/// Write the dimension `name` of the instants `times` (nothing when empty),
/// with `default` as its default value. A long axis is written as Annex C
/// ranges ([`ds_core::time_axis::wms_extent`], #1006), every value of which
/// is one of `times`; a short one stays the list.
fn write_time_axis(
    writer: &mut Writer<Vec<u8>>,
    name: &str,
    times: &[DateTime<Utc>],
    default: Option<DateTime<Utc>>,
    nearest: bool,
) {
    if times.is_empty() {
        return;
    }
    let mut dim = BytesStart::new("Dimension");
    dim.push_attribute(("name", name));
    dim.push_attribute(("units", "ISO8601"));
    if let Some(default) = default {
        dim.push_attribute(("default", default.to_rfc3339().as_str()));
    }
    if nearest {
        dim.push_attribute(("nearestValue", "1"));
    }
    let _ = writer.write_event(Event::Start(dim));
    let extent = ds_core::time_axis::wms_extent(times);
    let _ = writer.write_event(Event::Text(BytesText::new(&extent)));
    let _ = writer.write_event(Event::End(BytesEnd::new("Dimension")));
}

/// Write CRS, bbox and the dimensions for a layer.
fn write_layer_metadata(writer: &mut Writer<Vec<u8>>, info: &RasterInfo, axes: &LayerAxes<'_>) {
    // CRS
    for crs in params::supported_crs_list() {
        write_text_element(writer, "CRS", crs);
    }

    // Geographic bounding box, normalised to the CRS84 domain the schema's
    // longitude/latitude types allow: a global grid's cell edges reach past
    // ±180°/±90°, and an extent that never saw a point is no extent. Without
    // one the layer inherits the root layer's.
    if let Some(extent) = info.spatial_extent.and_then(ds_core::geo::crs84_extent) {
        write_bounding_boxes(writer, extent);
    }

    axes.write_time(writer);

    // Elevation dimension — advertised only for layers with a vertical axis.
    if let Some(vertical) = &info.vertical {
        if !vertical.levels.is_empty() {
            let mut dim = BytesStart::new("Dimension");
            dim.push_attribute(("name", "elevation"));
            dim.push_attribute(("units", vertical.unit()));
            let default = format!("{}", vertical.levels[0]);
            dim.push_attribute(("default", default.as_str()));
            dim.push_attribute(("nearestValue", "1"));
            let _ = writer.write_event(Event::Start(dim));

            let level_values: Vec<String> = vertical.levels.iter().map(|v| v.to_string()).collect();
            let _ = writer.write_event(Event::Text(BytesText::new(&level_values.join(","))));

            let _ = writer.write_event(Event::End(BytesEnd::new("Dimension")));
        }
    }

    axes.write_reference_time(writer);
}

/// Write a layer's `EX_GeographicBoundingBox` and its `CRS:84`
/// `BoundingBox` for `[west, south, east, north]`, a CRS84 extent, in the
/// schema's order: after the `CRS` elements, before the `Dimension`s.
fn write_bounding_boxes(writer: &mut Writer<Vec<u8>>, [west, south, east, north]: [f64; 4]) {
    let _ = writer.write_event(Event::Start(BytesStart::new("EX_GeographicBoundingBox")));
    write_text_element(writer, "westBoundLongitude", &format!("{west:.6}"));
    write_text_element(writer, "eastBoundLongitude", &format!("{east:.6}"));
    write_text_element(writer, "southBoundLatitude", &format!("{south:.6}"));
    write_text_element(writer, "northBoundLatitude", &format!("{north:.6}"));
    let _ = writer.write_event(Event::End(BytesEnd::new("EX_GeographicBoundingBox")));

    // `EX_GeographicBoundingBox` is an ISO 19115 box: west > east crosses
    // the antimeridian (GOES-West, Himawari). A CRS `BoundingBox` is a
    // min/max envelope with no wrap, so a crossing extent spans every
    // longitude there.
    let (min_x, max_x) = if west > east {
        (-180.0, 180.0)
    } else {
        (west, east)
    };
    let mut bb = BytesStart::new("BoundingBox");
    bb.push_attribute(("CRS", "CRS:84"));
    bb.push_attribute(("minx", format!("{min_x:.6}").as_str()));
    bb.push_attribute(("miny", format!("{south:.6}").as_str()));
    bb.push_attribute(("maxx", format!("{max_x:.6}").as_str()));
    bb.push_attribute(("maxy", format!("{north:.6}").as_str()));
    let _ = writer.write_event(Event::Empty(bb));
}

/// Write style elements for a layer.
fn write_layer_styles(
    writer: &mut Writer<Vec<u8>>,
    layer_name: &str,
    layer_styles: Option<&HashMap<String, StyleInfo>>,
    base_url: &str,
) {
    if let Some(styles) = layer_styles {
        let mut style_names: Vec<&String> = styles.keys().collect();
        style_names.sort_by(|a, b| {
            if a.as_str() == "default" {
                std::cmp::Ordering::Less
            } else if b.as_str() == "default" {
                std::cmp::Ordering::Greater
            } else {
                a.cmp(b)
            }
        });
        for name in style_names {
            if let Some(style) = styles.get(name) {
                write_style(writer, layer_name, &style.name, &style.title, base_url);
            }
        }
    } else {
        let _ = writer.write_event(Event::Start(BytesStart::new("Style")));
        write_text_element(writer, "Name", "default");
        write_text_element(writer, "Title", "Default");
        let _ = writer.write_event(Event::End(BytesEnd::new("Style")));
    }
}

/// Write one `<Style>` with its LegendURL.
fn write_style(
    writer: &mut Writer<Vec<u8>>,
    layer_name: &str,
    name: &str,
    title: &str,
    base_url: &str,
) {
    let _ = writer.write_event(Event::Start(BytesStart::new("Style")));
    write_text_element(writer, "Name", name);
    write_text_element(writer, "Title", title);

    // LegendURL — the FULL layer name, including any "/param" segment.
    // GetLegendGraphic resolves that key to the same per-parameter style this
    // layer advertises; using the bare collection id would hand back the
    // collection default's legend for a parameter layer rendered with its own
    // palette.
    //
    // The schema's LegendURL is a `<Format>` then the `<OnlineResource>`,
    // with `width` and `height` attributes for the image size. The link names
    // no WIDTH or HEIGHT, so it returns the size `params::legend_size` gives
    // for none: the same function GetLegendGraphic reads.
    let (width, height) = params::legend_size(None, None);
    let mut legend = BytesStart::new("LegendURL");
    legend.push_attribute(("width", width.to_string().as_str()));
    legend.push_attribute(("height", height.to_string().as_str()));
    let _ = writer.write_event(Event::Start(legend));
    write_format(writer, LEGEND_URL_FORMAT);
    let legend_url = legend_url(base_url, layer_name, name);
    let mut or = BytesStart::new("OnlineResource");
    or.push_attribute(("xlink:type", "simple"));
    or.push_attribute(("xlink:href", legend_url.as_str()));
    let _ = writer.write_event(Event::Empty(or));
    let _ = writer.write_event(Event::End(BytesEnd::new("LegendURL")));

    let _ = writer.write_event(Event::End(BytesEnd::new("Style")));
}

/// The GetLegendGraphic URL of `layer_name` in style `style`, each query
/// value percent-encoded (#1481): a `+` in a name would be read back as a
/// space, an `&` would split the parameter, and a space or a `#` is no URL.
/// Unreserved characters, `/`, `:` and `,` stay as they are, as RFC 3986
/// allows in a query, so a `collection/parameter` name reads as before.
/// The XML writer then escapes the URL as an attribute value.
fn legend_url(base_url: &str, layer_name: &str, style: &str) -> String {
    use ds_core::collection_search::encode_query_value as encode;
    format!(
        "{base_url}/wms?SERVICE=WMS&REQUEST=GetLegendGraphic&LAYER={}&STYLE={}&FORMAT={}",
        encode(layer_name),
        encode(style),
        encode(LEGEND_URL_FORMAT),
    )
}

/// Write a simple text element using quick-xml (auto-escapes content).
fn write_text_element(writer: &mut Writer<Vec<u8>>, tag: &str, text: &str) {
    let _ = writer.write_event(Event::Start(BytesStart::new(tag)));
    let _ = writer.write_event(Event::Text(BytesText::new(text)));
    let _ = writer.write_event(Event::End(BytesEnd::new(tag)));
}

/// Write a `<KeywordList>` for the collection's configured keywords (nothing when
/// empty). Per the WMS 1.3.0 schema this belongs after `<Abstract>` and before
/// `<CRS>` in a `<Layer>`.
fn write_keyword_list(writer: &mut Writer<Vec<u8>>, keywords: &[String]) {
    if keywords.is_empty() {
        return;
    }
    let _ = writer.write_event(Event::Start(BytesStart::new("KeywordList")));
    for kw in keywords {
        write_text_element(writer, "Keyword", kw);
    }
    let _ = writer.write_event(Event::End(BytesEnd::new("KeywordList")));
}

/// Write an `<Attribution>` crediting the collection's data provider (#325)
/// and naming its license, nothing when it has neither. Per the WMS 1.3.0
/// schema this belongs after the `<Dimension>` elements and before `<Style>`
/// in a `<Layer>`. WMS has no element for a license, so the `<Title>` carries
/// both, `provider — license`; the one `<OnlineResource>` is the provider's
/// page, else the license's.
fn write_attribution(writer: &mut Writer<Vec<u8>>, config: &CollectionConfig) {
    let (attribution, license) = (config.attribution.as_ref(), config.license.as_ref());
    let title = match (attribution, license) {
        (Some(provider), Some(license)) => format!("{} — {}", provider.title, license.title),
        (Some(provider), None) => provider.title.clone(),
        (None, Some(license)) => license.title.clone(),
        (None, None) => return,
    };
    let _ = writer.write_event(Event::Start(BytesStart::new("Attribution")));
    write_text_element(writer, "Title", &title);
    let url = attribution
        .and_then(|provider| provider.url.as_deref().map(str::to_string))
        .or_else(|| license.and_then(|license| license.resolved_url()));
    if let Some(url) = url {
        let mut or = BytesStart::new("OnlineResource");
        or.push_attribute(("xlink:type", "simple"));
        or.push_attribute(("xlink:href", url.as_str()));
        let _ = writer.write_event(Event::Empty(or));
    }
    let _ = writer.write_event(Event::End(BytesEnd::new("Attribution")));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name of unreserved characters, `/`, `:` and `,` keeps the href it
    /// had before #1481, byte for byte; every other character is
    /// percent-encoded, as UTF-8 bytes.
    #[test]
    fn legend_url_encodes_only_what_a_query_value_must() {
        assert_eq!(
            legend_url(
                "https://example.test/prefix",
                "radar-1.a_b~c/DBZH:x",
                "default"
            ),
            "https://example.test/prefix/wms?SERVICE=WMS&REQUEST=GetLegendGraphic\
             &LAYER=radar-1.a_b~c/DBZH:x&STYLE=default&FORMAT=image/png"
        );
        assert_eq!(
            legend_url("", "radar/a b", "fmi+dbz&x=1#y%z°"),
            "/wms?SERVICE=WMS&REQUEST=GetLegendGraphic&LAYER=radar/a%20b\
             &STYLE=fmi%2Bdbz%26x%3D1%23y%25z%C2%B0&FORMAT=image/png"
        );
    }
}
