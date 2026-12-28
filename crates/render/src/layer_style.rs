//! The style a map request draws with, shared by WMS, Maps and Tiles so the
//! three cannot drift (#1133).
//!
//! The server registers one style map per style layer: the collection's own
//! under `"{collection}"`, and one per parameter under
//! `"{collection}/{parameter}"` for an engine that lists its parameters.
//! Only a parameter's map carries that parameter's colormap (from
//! `[[wms.parameters]]`, a bundle parameter entry, or a built-in parameter
//! default).

use std::collections::HashMap;
use std::fmt;

use ds_core::map_engine::RasterInfo;

use crate::StyleInfo;

/// A map request's style, as [`resolve_layer_style`] resolved it.
#[derive(Clone, Copy)]
pub struct LayerStyle<'a> {
    /// The style layer the style was found on, `"{collection}/{parameter}"`
    /// or `"{collection}"`. With the style's name it names the colormap, so
    /// the rendered and meta-tile caches key on it.
    pub layer: &'a str,
    /// The style.
    pub style: &'a StyleInfo,
    /// The parameter drawn: the one the request names, else the style's
    /// own, else the default parameter whose layer the style came from.
    /// `None` leaves it to the engine's default.
    pub parameter: Option<&'a str>,
}

impl fmt::Debug for LayerStyle<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayerStyle")
            .field("layer", &self.layer)
            .field("style", &self.style.name)
            .field("palette", &self.style.palette.name)
            .field("parameter", &self.parameter)
            .finish()
    }
}

/// Why [`resolve_layer_style`] found no style.
pub enum LayerStyleError<'a> {
    /// The collection has no style layer.
    UnknownLayer,
    /// The layer has no style by that name; these are the styles it has.
    UnknownStyle(&'a HashMap<String, StyleInfo>),
}

impl fmt::Debug for LayerStyleError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownLayer => f.write_str("UnknownLayer"),
            Self::UnknownStyle(offered) => {
                let mut names: Vec<&str> = offered.keys().map(String::as_str).collect();
                names.sort_unstable();
                f.debug_tuple("UnknownStyle").field(&names).finish()
            }
        }
    }
}

/// Resolve the style `style` of a map request on `collection_id`.
///
/// - A request naming `parameter` (Maps/Tiles `parameter-name`, a WMS
///   `collection/parameter` layer) is styled from that parameter's layer,
///   else from the collection's, which a collection without parameter
///   layers relies on.
/// - A request naming no parameter draws the engine's default parameter,
///   `info.parameter`. The collection's layer decides which styles it has.
///   Where `info.parameters` lists parameters, one or more, a style that
///   draws that default (one that names no parameter of its own) is taken
///   from the default parameter's layer when that layer has it. So the default parameter draws with its own
///   colormap, the one a request naming it gets, never the collection's: a
///   precipitation default on a temperature collection stays on the
///   precipitation palette.
///   So both forms of a request share one style, and one cache key.
/// - A single-parameter collection's one layer draws the operator's `[wms]`
///   palette, named or not (#1160): its parameter's layer takes it before
///   any built-in default (`StyleContext::parameter_layer_styles`). An
///   engine that lists no parameters has only the collection's layer; with
///   no palette configured, the loader gives that layer the drawn
///   parameter's built-in default (`StyleContext::base_layer_default`),
///   since only the engine names the parameter.
///
/// `info` is `None` when the collection has no map engine; the request is
/// then styled from the layer it names.
pub fn resolve_layer_style<'a>(
    styles: &'a HashMap<String, HashMap<String, StyleInfo>>,
    collection_id: &str,
    parameter: Option<&'a str>,
    info: Option<&'a RasterInfo>,
    style: &str,
) -> Result<LayerStyle<'a>, LayerStyleError<'a>> {
    let (layer, layer_styles) = parameter
        .and_then(|p| styles.get_key_value(format!("{collection_id}/{p}").as_str()))
        .or_else(|| styles.get_key_value(collection_id))
        .ok_or(LayerStyleError::UnknownLayer)?;
    let layer_style = layer_styles
        .get(style)
        .ok_or(LayerStyleError::UnknownStyle(layer_styles))?;

    let default_parameter = info
        .filter(|info| !info.parameters.is_empty())
        .map(|info| info.parameter.as_str())
        .filter(|p| !p.is_empty());
    if let (None, None, Some(default_parameter)) = (
        parameter,
        layer_style.parameter.as_deref(),
        default_parameter,
    ) {
        let default_layer = styles
            .get_key_value(format!("{collection_id}/{default_parameter}").as_str())
            .and_then(|(layer, layer_styles)| Some((layer, layer_styles.get(style)?)));
        if let Some((layer, style)) = default_layer {
            return Ok(LayerStyle {
                layer,
                style,
                parameter: Some(style.parameter.as_deref().unwrap_or(default_parameter)),
            });
        }
    }

    Ok(LayerStyle {
        layer,
        style: layer_style,
        parameter: parameter.or(layer_style.parameter.as_deref()),
    })
}

/// One style a collection offers, as the Maps and Tiles style lists name it.
pub struct StyleOffer<'a> {
    /// The style, on the collection's layer or its first parameter's.
    pub style: &'a StyleInfo,
    /// Its title, or its name when the layers offering it title it apart
    /// (the built-in `contours` are "Isobars" on pressure, "Isotherms" on
    /// temperature).
    pub title: &'a str,
    /// The parameters whose layers offer it, in `info.parameters` order;
    /// empty when the collection's own layer offers it, which every request
    /// may name.
    pub parameters: Vec<&'a str>,
}

/// The styles of `collection_id` for a style list: its own layer's
/// (`default` first, then by name), then those only some of its parameter
/// layers offer (by name), each with those parameters, so a request naming
/// one of them as `parameter-name` draws it. A parameter's built-in contour
/// lines (#1378) and a style scoped by a `parameters` list are such styles:
/// no other list names them.
///
/// Proportional to the collection's parameters, as the description listing
/// them is; nothing is resolved twice.
pub fn collection_style_offers<'a>(
    styles: &'a HashMap<String, HashMap<String, StyleInfo>>,
    collection_id: &str,
    info: Option<&'a RasterInfo>,
) -> Vec<StyleOffer<'a>> {
    let own = styles.get(collection_id);
    let mut offers: Vec<StyleOffer<'a>> = own
        .map(|layer| {
            let mut names: Vec<&String> = layer.keys().collect();
            names.sort_by_key(|name| (name.as_str() != "default", name.as_str()));
            names
                .into_iter()
                .map(|name| StyleOffer {
                    style: &layer[name],
                    title: &layer[name].title,
                    parameters: Vec::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    let mut scoped: Vec<StyleOffer<'a>> = Vec::new();
    for parameter in info.into_iter().flat_map(|info| &info.parameters) {
        let Some(layer) = styles.get(&format!("{collection_id}/{}", parameter.name)) else {
            continue;
        };
        for (name, style) in layer {
            if own.is_some_and(|own| own.contains_key(name)) {
                continue;
            }
            match scoped.iter_mut().find(|offer| offer.style.name == *name) {
                Some(offer) => {
                    if offer.title != style.title {
                        offer.title = &offer.style.name;
                    }
                    offer.parameters.push(&parameter.name);
                }
                None => scoped.push(StyleOffer {
                    style,
                    title: &style.title,
                    parameters: vec![&parameter.name],
                }),
            }
        }
    }
    scoped.sort_by(|a, b| a.style.name.cmp(&b.style.name));
    offers.extend(scoped);
    offers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StyleContext, StyleSpec};
    use ds_core::map_engine::ParameterInfo;

    fn style(name: &str, palette: &str, parameter: Option<&str>) -> StyleInfo {
        let resolved = StyleContext::with_builtins()
            .build_colormap(&StyleSpec {
                colormap: Some(palette),
                ..Default::default()
            })
            .unwrap();
        StyleInfo {
            name: name.to_string(),
            title: name.to_string(),
            colormap: resolved.colormap,
            palette: resolved.palette,
            min: resolved.min,
            max: resolved.max,
            parameter: parameter.map(str::to_string),
            contour: None,
        }
    }

    /// The engine metadata of a collection whose default parameter is
    /// `default` among `parameters`.
    fn info(default: &str, parameters: &[&str]) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".to_string(),
            spatial_extent: None,
            times: Vec::new(),
            parameter: default.to_string(),
            unit: String::new(),
            parameters: parameters
                .iter()
                .map(|name| ParameterInfo {
                    name: name.to_string(),
                    title: name.to_string(),
                    unit: String::new(),
                })
                .collect(),
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }

    /// A GRIB-like collection: a temperature colormap at collection level,
    /// `tp` and `2t` with layers of their own. `pinned` is a named style
    /// for `2t` only, `shared` one every layer has, `base_only` one the
    /// parameter layers lack.
    fn styles() -> HashMap<String, HashMap<String, StyleInfo>> {
        HashMap::from([
            (
                "nwp".to_string(),
                HashMap::from([
                    ("default".into(), style("default", "temperature", None)),
                    ("shared".into(), style("shared", "grayscale", None)),
                    ("pinned".into(), style("pinned", "viridis", Some("2t"))),
                    ("base_only".into(), style("base_only", "viridis", None)),
                ]),
            ),
            (
                "nwp/tp".to_string(),
                HashMap::from([
                    (
                        "default".into(),
                        style("default", "precipitation", Some("tp")),
                    ),
                    ("shared".into(), style("shared", "grayscale", None)),
                ]),
            ),
            (
                "nwp/2t".to_string(),
                HashMap::from([
                    (
                        "default".into(),
                        style("default", "temperature", Some("2t")),
                    ),
                    ("shared".into(), style("shared", "grayscale", None)),
                    ("pinned".into(), style("pinned", "viridis", Some("2t"))),
                ]),
            ),
        ])
    }

    fn resolve<'a>(
        styles: &'a HashMap<String, HashMap<String, StyleInfo>>,
        parameter: Option<&'a str>,
        info: &'a RasterInfo,
        style: &str,
    ) -> LayerStyle<'a> {
        resolve_layer_style(styles, "nwp", parameter, Some(info), style)
            .unwrap_or_else(|error| panic!("style {style} resolves for {parameter:?}: {error:?}"))
    }

    /// The bug: a request naming no parameter drew the default `tp` with
    /// the collection's temperature palette. It now resolves exactly as a
    /// request naming `tp`: the same layer, style and parameter, so both
    /// share their cache keys.
    #[test]
    fn default_parameter_draws_with_its_own_style() {
        let styles = styles();
        let info = info("tp", &["tp", "2t"]);
        let unnamed = resolve(&styles, None, &info, "default");
        let named = resolve(&styles, Some("tp"), &info, "default");
        assert_eq!(unnamed.layer, "nwp/tp");
        assert_eq!(unnamed.style.palette.name, "precipitation");
        assert_eq!(unnamed.parameter, Some("tp"));
        assert_eq!(
            (
                unnamed.layer,
                unnamed.style.palette.name.as_str(),
                unnamed.parameter
            ),
            (
                named.layer,
                named.style.palette.name.as_str(),
                named.parameter
            )
        );
    }

    /// A shared named style draws the default parameter too, from its
    /// layer, and names it.
    #[test]
    fn named_style_on_the_default_layer_names_the_default_parameter() {
        let styles = styles();
        let info = info("tp", &["tp", "2t"]);
        let unnamed = resolve(&styles, None, &info, "shared");
        assert_eq!(unnamed.layer, "nwp/tp");
        assert_eq!(unnamed.parameter, Some("tp"));
    }

    /// A style that names its own parameter keeps the collection layer and
    /// draws that parameter, as before.
    #[test]
    fn style_naming_a_parameter_stays_on_the_collection_layer() {
        let styles = styles();
        let info = info("tp", &["tp", "2t"]);
        let pinned = resolve(&styles, None, &info, "pinned");
        assert_eq!(pinned.layer, "nwp");
        assert_eq!(pinned.parameter, Some("2t"));
    }

    /// A style the default parameter's layer lacks still resolves on the
    /// collection layer: the styles a request naming no parameter can
    /// choose are the collection's.
    #[test]
    fn style_missing_from_the_default_layer_stays_on_the_collection() {
        let styles = styles();
        let info = info("tp", &["tp", "2t"]);
        let base = resolve(&styles, None, &info, "base_only");
        assert_eq!(base.layer, "nwp");
        assert_eq!(base.parameter, None);
        assert!(matches!(
            resolve_layer_style(&styles, "nwp", Some("tp"), Some(&info), "base_only"),
            Err(LayerStyleError::UnknownStyle(_))
        ));
    }

    /// A default parameter without a layer of its own (one the parameter
    /// defaults do not style), or a collection without engine metadata,
    /// keeps the collection's style and leaves the parameter to the engine.
    #[test]
    fn default_parameter_without_a_layer_keeps_the_collection_style() {
        let styles = styles();
        for info in [info("msl", &["msl", "tp"]), info("", &["tp", "2t"])] {
            let resolved = resolve(&styles, None, &info, "default");
            assert_eq!(resolved.layer, "nwp", "{:?}", info.parameter);
            assert_eq!(resolved.style.palette.name, "temperature");
            assert_eq!(resolved.parameter, None);
        }
        let resolved = resolve_layer_style(&styles, "nwp", None, None, "default").unwrap();
        assert_eq!(resolved.layer, "nwp");
        assert_eq!(resolved.parameter, None);
    }

    /// The style layers the server builds for a one-parameter `2t`
    /// collection in K with `wms` as its `[wms]` table.
    fn single_parameter(wms: &str) -> (HashMap<String, HashMap<String, StyleInfo>>, RasterInfo) {
        let ctx = StyleContext::with_builtins();
        let collection: ds_core::config::CollectionConfig = toml::from_str(&format!(
            "id = \"c1\"\ntitle = \"t\"\ndescription = \"d\"\n[wms]\n{wms}"
        ))
        .expect("test collection config parses");
        let mut info = info("2t", &["2t"]);
        // The temperature default is unit-gated.
        info.parameters[0].unit = "K".to_string();
        let mut styles = HashMap::from([(
            "c1".to_string(),
            ctx.collection_styles(&collection, None).unwrap(),
        )]);
        styles.extend(
            ctx.parameter_layer_styles(&collection, None, &info.parameters, &|_, cm| cm)
                .unwrap(),
        );
        (styles, info)
    }

    /// A single-parameter collection draws one style whether or not the
    /// request names its parameter, on one layer, so one cache key (#1160):
    /// the configured palette, never the built-in default over it; the
    /// built-in default with nothing configured, a configured range winning
    /// its slot; and the parameter's own entry before either.
    #[test]
    fn single_parameter_collection_draws_one_style_named_or_not() {
        for (wms, palette, range) in [
            ("colormap = \"viridis\"\n", "viridis", (0.0, 1.0)),
            (
                "colormap = \"viridis\"\nmin = 250.0\nmax = 300.0\n",
                "viridis",
                (250.0, 300.0),
            ),
            ("", "temperature", (183.15, 323.15)),
            ("min = 250.0\n", "temperature", (250.0, 323.15)),
            ("parameter_defaults = false\n", "viridis", (0.0, 1.0)),
            (
                "colormap = \"viridis\"\n[[wms.parameters]]\nname = \"2t\"\ncolormap = \"pressure\"\n",
                "pressure",
                (950.0, 1050.0),
            ),
        ] {
            let (styles, info) = single_parameter(wms);
            let drawn = |parameter| {
                let resolved =
                    resolve_layer_style(&styles, "c1", parameter, Some(&info), "default").unwrap();
                let style = resolved.style;
                assert_eq!(style.palette.name, palette, "{wms:?} {parameter:?}");
                assert_eq!((style.min, style.max), range, "{wms:?} {parameter:?}");
                (resolved.layer, resolved.parameter)
            };
            assert_eq!(drawn(None), drawn(Some("2t")), "{wms:?}");
        }
    }

    /// A named parameter without a layer falls back to the collection and
    /// is still drawn, as before.
    #[test]
    fn named_parameter_without_a_layer_falls_back_to_the_collection() {
        let styles = styles();
        let info = info("tp", &["tp", "2t", "msl"]);
        let resolved = resolve(&styles, Some("msl"), &info, "default");
        assert_eq!(resolved.layer, "nwp");
        assert_eq!(resolved.parameter, Some("msl"));
    }

    #[test]
    fn unknown_collection_and_style_are_errors() {
        let styles = styles();
        let info = info("tp", &["tp", "2t"]);
        assert!(matches!(
            resolve_layer_style(&styles, "other", None, Some(&info), "default"),
            Err(LayerStyleError::UnknownLayer)
        ));
        match resolve_layer_style(&styles, "nwp", None, Some(&info), "nope") {
            Err(LayerStyleError::UnknownStyle(offered)) => {
                assert!(offered.contains_key("base_only"), "the collection's styles");
            }
            other => panic!("an unknown style is an error, got {other:?}"),
        }
    }
}
