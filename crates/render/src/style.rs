//! The single config→style resolution path.
//!
//! Everything that turns `[wms]` config (inline fields, `[[wms.styles]]`,
//! `[[wms.parameters]]`, style bundles) into render-ready [`StyleInfo`]
//! maps goes through [`StyleContext`], so the WMS/Maps/Tiles registries and
//! api-edr's `f=png` plots can never drift apart — they previously did:
//! the server and api-edr each carried their own copy of this logic.
//!
//! Engine-specific concerns stay out: the ODIM CELLS overlay wrap is
//! injected by the server through the `wrap` hook of
//! [`StyleContext::parameter_layer_styles`] (#410 will move it onto an
//! `OverlaySpec`).

use std::collections::HashMap;
use std::sync::Arc;

use ds_core::config::{CollectionConfig, StyleBundle, WmsParameterConfig};

use crate::colormap::{ColorMap, IntegerLutColorMap, LinearColorMap, LutColorMap};
use crate::palette::{ascending, Interpolation, Palette, PaletteRegistry};
use crate::{parse_hex_color, ColorStop, ContourStyle, StyleInfo};

/// The style-affecting fields of one config block — `[wms]` inline fields,
/// one `[[wms.styles]]` entry, a bundle default/extra, or one
/// `[[wms.parameters]]` entry — reduced to a common shape.
#[derive(Clone, Copy, Default)]
pub struct StyleSpec<'a> {
    pub colormap: Option<&'a str>,
    pub color_stops: &'a [ds_core::config::ColorStop],
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// A resolved named style with the parameter layers its `parameters` list
/// limits it to (empty when it has no list).
struct NamedStyle {
    info: StyleInfo,
    layers: Vec<String>,
}

/// A resolved colormap: the render-ready (possibly integer-LUT-wrapped)
/// colormap, the palette it was built from (stops for legends), and the
/// effective value range.
#[derive(Clone)]
pub struct ResolvedColormap {
    pub colormap: Arc<dyn ColorMap>,
    pub palette: Arc<Palette>,
    pub min: f64,
    pub max: f64,
}

/// Resolver for config-declared styles against a palette registry.
///
/// Built once per config load (and per reload) by the server; api-edr
/// consumes the resolved [`StyleInfo`] maps, never raw config.
pub struct StyleContext {
    registry: PaletteRegistry,
    defaults: crate::defaults::ParameterDefaults,
}

impl StyleContext {
    pub fn new(registry: PaletteRegistry) -> Self {
        Self {
            registry,
            defaults: crate::defaults::ParameterDefaults::default(),
        }
    }

    /// A context with only the built-in palettes (no user `[[colormaps]]`).
    pub fn with_builtins() -> Self {
        Self::new(PaletteRegistry::with_builtins())
    }

    /// Attach config `[[parameter_defaults]]` override rules (checked
    /// before the embedded table).
    pub fn with_defaults(mut self, defaults: crate::defaults::ParameterDefaults) -> Self {
        self.defaults = defaults;
        self
    }

    pub fn registry(&self) -> &PaletteRegistry {
        &self.registry
    }

    /// THE config→colormap path. Inline `color_stops` win; otherwise the
    /// named palette is resolved from the registry — an unknown name is an
    /// error (callers surface it at config load; a typo must not silently
    /// render viridis). No name at all falls back to viridis. `min`/`max`
    /// overrides default to the winning palette's first/last stop values.
    ///
    /// A range given high to low (`min > max`) draws the palette reversed
    /// over it (#872), as an RGB composite's channel range inverts its
    /// channel. The result's `min`/`max` are then the range low to high and
    /// its `palette` the reversed stops, so every legend and colour bar
    /// reads the reversal from the palette and samples the colormap over an
    /// ordinary range.
    pub fn build_colormap(&self, spec: &StyleSpec) -> Result<ResolvedColormap, String> {
        // Inline custom stops take priority.
        if !spec.color_stops.is_empty() {
            let stops: Vec<ColorStop> = spec
                .color_stops
                .iter()
                .filter_map(|s| {
                    parse_hex_color(&s.color).ok().map(|color| ColorStop {
                        value: s.value,
                        color,
                    })
                })
                .collect();
            if !stops.is_empty() {
                // Palette::new sorts ascending — config stops may be
                // authored highest-first (the natural radar-dBZ legend
                // order), which would otherwise break the bracket lookup.
                let palette = Arc::new(Palette::new("custom", stops, Interpolation::Linear));
                let (min, max) = range_for(&palette, spec.min, spec.max);
                // Inline stops follow the named-palette rule below (#823).
                let source = fitted_low_to_high(palette, min, max);
                let stops = source.stops.clone();
                let colormap: Arc<dyn ColorMap> = if max < min {
                    Arc::new(LinearColorMap::reversed_over(stops, max, min))
                } else {
                    Arc::new(LinearColorMap::new(stops))
                };
                return Ok(resolved(colormap, source, min, max));
            }
            // Every stop failed to hex-parse: fall through to the named /
            // default path (legacy behavior).
        }

        let name = spec.colormap.unwrap_or("viridis");
        let palette = self
            .registry
            .get(name)
            .ok_or_else(|| format!("unknown colormap '{name}'"))?;
        let (min, max) = range_for(&palette, spec.min, spec.max);
        // Sampled as physical values over a range its stops don't reach, a
        // palette clamps every value to one end, one colour (#823): a
        // normalized palette (viridis, grayscale: stops on 0..1) therefore
        // always spans the style's range, and a data-valued one is rescaled
        // only when the range lies entirely outside its stops. The fitted
        // palette, reversed for a range given high to low, is also what the
        // legend reads.
        let source = fitted_low_to_high(palette, min, max);
        // `min > max` draws the source reversed.
        let colormap: Arc<dyn ColorMap> = Arc::new(LutColorMap::from_palette(&source, min, max));
        Ok(resolved(colormap, source, min, max))
    }

    /// The collection-level default colormap: the inline `[wms]` fields
    /// merged slot-wise over the bundle default (bundles v2) — inline wins
    /// each slot it defines, so a collection can bind a shared bundle and
    /// override only e.g. `min`/`max`.
    pub fn collection_default(
        &self,
        collection: &CollectionConfig,
        bundle: Option<&StyleBundle>,
    ) -> Result<ResolvedColormap, String> {
        self.build_colormap(&self.collection_default_spec(collection, bundle))
    }

    /// The merged (inline-over-bundle) spec behind [`collection_default`].
    fn collection_default_spec<'a>(
        &self,
        collection: &'a CollectionConfig,
        bundle: Option<&'a StyleBundle>,
    ) -> StyleSpec<'a> {
        let wms = collection.wms.as_ref();
        let inline = StyleSpec {
            colormap: wms.and_then(|w| w.colormap.as_deref()),
            color_stops: wms.map(|w| &w.color_stops[..]).unwrap_or(&[]),
            min: wms.and_then(|w| w.min),
            max: wms.and_then(|w| w.max),
        };
        let Some(bundle) = bundle else { return inline };
        merge_specs(
            inline,
            StyleSpec {
                colormap: bundle.default.colormap.as_deref(),
                color_stops: &bundle.default.color_stops,
                min: bundle.default.min,
                max: bundle.default.max,
            },
        )
    }

    /// All styles for a collection's base layer: `default` plus named
    /// styles (bundle extras and inline `[[wms.styles]]`). A style limited
    /// to parameter layers by a `parameters` list is not offered here: the
    /// base layer has no single parameter to draw it on.
    pub fn collection_styles(
        &self,
        collection: &CollectionConfig,
        bundle: Option<&StyleBundle>,
    ) -> Result<HashMap<String, StyleInfo>, String> {
        let mut styles = HashMap::new();

        let default = self.collection_default(collection, bundle)?;
        styles.insert(
            "default".to_string(),
            StyleInfo {
                name: "default".to_string(),
                title: "Default".to_string(),
                colormap: default.colormap,
                palette: default.palette,
                min: default.min,
                max: default.max,
                parameter: None,
                contour: None,
            },
        );

        for (name, named) in self.named_styles(collection, bundle)? {
            if named.layers.is_empty() {
                styles.insert(name, named.info);
            }
        }

        Ok(styles)
    }

    /// The base layer's `default` style from the built-in parameter defaults
    /// (#320), for a layer that draws one parameter (`parameter`, in `unit`)
    /// when nothing configured its palette: no bundle default, no `[wms]`
    /// colormap or stops. [`collection_styles`](Self::collection_styles)
    /// gives such a layer the generic palette, because only the map engine
    /// knows the parameter it draws. `[wms]` `min`/`max` still win their
    /// slots, as they do over a configured palette.
    ///
    /// `None` when a palette is configured, `[wms] parameter_defaults =
    /// false`, or no rule matches the parameter.
    pub fn base_layer_default(
        &self,
        collection: &CollectionConfig,
        bundle: Option<&StyleBundle>,
        parameter: &str,
        unit: Option<&str>,
    ) -> Result<Option<StyleInfo>, String> {
        let configured = self.collection_default_spec(collection, bundle);
        if configured.colormap.is_some() || !configured.color_stops.is_empty() {
            return Ok(None);
        }
        let defaults_enabled = collection
            .wms
            .as_ref()
            .and_then(|w| w.parameter_defaults)
            .unwrap_or(true);
        let unit = unit.filter(|u| !u.is_empty());
        let Some(matched) = defaults_enabled
            .then(|| self.defaults.match_default(parameter, "", unit))
            .flatten()
        else {
            return Ok(None);
        };
        let r = self.build_colormap(&merge_specs(
            configured,
            StyleSpec {
                colormap: Some(&matched.palette),
                color_stops: &[],
                min: matched.range.map(|r| r.0),
                max: matched.range.map(|r| r.1),
            },
        ))?;
        Ok(Some(StyleInfo {
            name: "default".to_string(),
            title: "Default".to_string(),
            colormap: r.colormap,
            palette: r.palette,
            min: r.min,
            max: r.max,
            parameter: None,
            contour: None,
        }))
    }

    /// The built-in contour style ([`crate::CONTOUR_STYLE`], #1378) of a
    /// collection's own layer when it draws one parameter (`parameter`, in
    /// `unit`), as a parameter layer gets it from
    /// [`parameter_layer_styles`](Self::parameter_layer_styles). Offered
    /// whatever palette is configured, since the lines draw no fill.
    ///
    /// `None` when `[wms] parameter_defaults = false`, the collection
    /// already names a style `contours`, or no rule gives the parameter
    /// contours in that unit.
    pub fn base_layer_contours(
        &self,
        collection: &CollectionConfig,
        bundle: Option<&StyleBundle>,
        parameter: &str,
        unit: Option<&str>,
    ) -> Result<Option<StyleInfo>, String> {
        let wms = collection.wms.as_ref();
        if !wms.and_then(|w| w.parameter_defaults).unwrap_or(true) {
            return Ok(None);
        }
        let mut named = wms
            .into_iter()
            .flat_map(|w| w.styles.iter().filter_map(|s| s.effective_name()))
            .chain(
                bundle
                    .into_iter()
                    .flat_map(|b| b.extras.iter().filter_map(|e| e.effective_name())),
            );
        if named.any(|name| name == crate::CONTOUR_STYLE) {
            return Ok(None);
        }
        let unit = unit.filter(|u| !u.is_empty());
        let Some(contour) = self
            .defaults
            .match_default(parameter, "", unit)
            .and_then(|d| d.contour)
        else {
            return Ok(None);
        };
        let fill = self.collection_default(collection, bundle)?;
        default_contour_style(&contour, &fill, None).map(Some)
    }

    /// Named styles: the union of bundle extras and inline `[[wms.styles]]`
    /// (bundles v2), inline winning a name clash because it is inserted
    /// second into the same map. Each keeps its `parameters` list.
    fn named_styles(
        &self,
        collection: &CollectionConfig,
        bundle: Option<&StyleBundle>,
    ) -> Result<HashMap<String, NamedStyle>, String> {
        let mut styles = HashMap::new();
        if let Some(bundle) = bundle {
            for extra in &bundle.extras {
                // Name defaults to the colormap reference (validated to
                // exist); title falls back to the palette's own title, so a
                // pure palette reference needs only `colormap = "..."`.
                let Some(name) = extra.effective_name().map(str::to_string) else {
                    continue; // rejected by validation; defensive
                };
                let has_fill = extra.colormap.is_some() || !extra.color_stops.is_empty();
                let r = self.build_colormap(&StyleSpec {
                    colormap: extra.colormap.as_deref(),
                    color_stops: &extra.color_stops,
                    min: extra.min,
                    max: extra.max,
                })?;
                let contour = contour_style(extra.contour.as_ref(), has_fill)?;
                // Lines alone take no title from the palette they never draw.
                let title = extra
                    .title
                    .clone()
                    .or_else(|| r.palette.title.clone().filter(|_| has_fill))
                    .unwrap_or_else(|| name.clone());
                styles.insert(
                    name.clone(),
                    NamedStyle {
                        info: StyleInfo {
                            name,
                            title,
                            colormap: r.colormap,
                            palette: r.palette,
                            min: r.min,
                            max: r.max,
                            parameter: extra.parameter.clone(),
                            contour,
                        },
                        layers: extra.parameters.clone(),
                    },
                );
            }
        }
        if let Some(wms_config) = &collection.wms {
            for style_config in &wms_config.styles {
                let Some(name) = style_config.effective_name().map(str::to_string) else {
                    continue; // no name and no colormap to derive one from
                };
                let has_fill =
                    style_config.colormap.is_some() || !style_config.color_stops.is_empty();
                let r = self.build_colormap(&StyleSpec {
                    colormap: style_config.colormap.as_deref(),
                    color_stops: &style_config.color_stops,
                    min: style_config.min,
                    max: style_config.max,
                })?;
                let contour = contour_style(style_config.contour.as_ref(), has_fill)?;
                let title = style_config
                    .title
                    .clone()
                    .or_else(|| r.palette.title.clone().filter(|_| has_fill))
                    .unwrap_or_else(|| name.clone());
                styles.insert(
                    name.clone(),
                    NamedStyle {
                        info: StyleInfo {
                            name,
                            title,
                            colormap: r.colormap,
                            palette: r.palette,
                            min: r.min,
                            max: r.max,
                            parameter: style_config.parameter.clone(),
                            contour,
                        },
                        layers: style_config.parameters.clone(),
                    },
                );
            }
        }

        Ok(styles)
    }

    /// Per-parameter layer style maps (`"{collection}/{param}"` keys) for
    /// multi-parameter engines. Each parameter's default style uses its
    /// `[[wms.parameters]]` entry when configured, else its built-in default,
    /// else the collection default. The one parameter of a single-parameter
    /// collection takes the collection's configured palette before the
    /// built-in default (#1160). Named styles are shared, except styles tagged with a
    /// specific `parameter` or a `parameters` list, which are offered only
    /// on the layers they name.
    ///
    /// `wrap` lets the caller decorate a parameter's colormaps (the server
    /// wraps the ODIM CELLS overlay sentinel there — engine-specific logic
    /// that must not live in this crate; #410). It is called with the
    /// parameter short name and must return the (possibly wrapped) colormap.
    #[allow(clippy::type_complexity)]
    pub fn parameter_layer_styles(
        &self,
        collection: &CollectionConfig,
        bundle: Option<&StyleBundle>,
        param_names: &[ds_core::map_engine::ParameterInfo],
        wrap: &dyn Fn(&str, Arc<dyn ColorMap>) -> Arc<dyn ColorMap>,
    ) -> Result<HashMap<String, HashMap<String, StyleInfo>>, String> {
        let mut out = HashMap::new();

        let shared_named_styles = self.named_styles(collection, bundle)?;

        // Per-parameter chain (bundles v2 + parameter defaults #320), each
        // slot resolved independently, first level that defines it wins:
        //   1. inline [[wms.parameters]] entry
        //   2. bundle [[style_bundles.parameters]] entry
        //   3. built-in / [[parameter_defaults]] match (the match REPLACES
        //      levels 4-5 as one atomic base so a default palette can't
        //      pick up an unrelated collection-level min/max)
        //   4. inline [wms] collection fields
        //   5. bundle default
        // A collection with one parameter configures that parameter at
        // levels 4-5 (#1160): a palette there drops level 3, and without
        // one, a min/max there wins its slot over the match's, as in
        // `base_layer_default`.
        // A collection can opt out of level 3 with
        // `[wms] parameter_defaults = false`.
        let param_configs: HashMap<&str, &WmsParameterConfig> = collection
            .wms
            .as_ref()
            .map(|w| w.parameters.iter().map(|p| (p.name.as_str(), p)).collect())
            .unwrap_or_default();
        let bundle_params: HashMap<&str, &WmsParameterConfig> = bundle
            .map(|b| b.parameters.iter().map(|p| (p.name.as_str(), p)).collect())
            .unwrap_or_default();
        let defaults_enabled = collection
            .wms
            .as_ref()
            .and_then(|w| w.parameter_defaults)
            .unwrap_or(true);

        let collection_spec = self.collection_default_spec(collection, bundle);
        let fallback = self.build_colormap(&collection_spec)?;
        let single = param_names.len() == 1;
        let palette_configured =
            collection_spec.colormap.is_some() || !collection_spec.color_stops.is_empty();

        fn param_spec(pc: &WmsParameterConfig) -> StyleSpec<'_> {
            StyleSpec {
                colormap: pc.colormap.as_deref(),
                color_stops: &pc.color_stops,
                min: pc.min,
                max: pc.max,
            }
        }

        for parameter in param_names {
            let short_name = &parameter.name;
            let title = &parameter.title;
            let unit = (!parameter.unit.is_empty()).then_some(parameter.unit.as_str());
            let layer_key = format!("{}/{}", collection.id, short_name);
            let mut layer_styles = HashMap::new();

            let inline_pc = param_configs.get(short_name.as_str());
            let bundle_pc = bundle_params.get(short_name.as_str());
            let matched = if defaults_enabled {
                self.defaults.match_default(short_name, title, unit)
            } else {
                None
            };
            let r = if inline_pc.is_some() || bundle_pc.is_some() || matched.is_some() {
                let base = match &matched {
                    Some(_) if single && palette_configured => collection_spec,
                    Some(d) => {
                        let default = StyleSpec {
                            colormap: Some(&d.palette),
                            color_stops: &[],
                            min: d.range.map(|r| r.0),
                            max: d.range.map(|r| r.1),
                        };
                        if single {
                            merge_specs(collection_spec, default)
                        } else {
                            default
                        }
                    }
                    None => collection_spec,
                };
                let mut spec = base;
                if let Some(pc) = bundle_pc {
                    spec = merge_specs(param_spec(pc), spec);
                }
                if let Some(pc) = inline_pc {
                    spec = merge_specs(param_spec(pc), spec);
                }
                self.build_colormap(&spec)?
            } else {
                fallback.clone()
            };

            // The built-in contour lines for this quantity (#1378), next to
            // its default fill: a named style of the same name configured
            // below replaces them.
            if let Some(contour) = matched.as_ref().and_then(|d| d.contour.as_ref()) {
                layer_styles.insert(
                    crate::CONTOUR_STYLE.to_string(),
                    default_contour_style(contour, &r, Some(short_name.clone()))?,
                );
            }
            layer_styles.insert(
                "default".to_string(),
                StyleInfo {
                    name: "default".to_string(),
                    title: "Default".to_string(),
                    colormap: wrap(short_name, r.colormap),
                    palette: r.palette,
                    min: r.min,
                    max: r.max,
                    parameter: Some(short_name.clone()),
                    contour: None,
                },
            );

            for (name, named) in &shared_named_styles {
                if name == "default" {
                    continue; // rejected by validation; never replace the layer default
                }
                let style = &named.info;
                let offered = if named.layers.is_empty() {
                    style.parameter.as_deref().is_none_or(|p| p == short_name)
                } else {
                    named.layers.iter().any(|p| p == short_name)
                };
                if !offered {
                    continue;
                }
                layer_styles.insert(
                    name.clone(),
                    StyleInfo {
                        colormap: wrap(short_name, style.colormap.clone()),
                        parameter: style
                            .parameter
                            .clone()
                            .or_else(|| (!named.layers.is_empty()).then(|| short_name.clone())),
                        ..style.clone()
                    },
                );
            }

            out.insert(layer_key, layer_styles);
        }

        Ok(out)
    }
}

/// The render-ready contour of a style's `contour` table, drawn over the
/// style's colormap when it has a fill.
fn contour_style(
    config: Option<&ds_core::config::ContourConfig>,
    has_fill: bool,
) -> Result<Option<Arc<ContourStyle>>, String> {
    config
        .map(|c| {
            ContourStyle::new(c.interval, c.base, c.color.as_deref(), c.width, has_fill)
                .map(Arc::new)
        })
        .transpose()
}

/// The built-in contour style ([`crate::CONTOUR_STYLE`]) of a layer whose
/// default fill is `fill`: lines alone, so the fill only stands in where a
/// consumer of the style map reads a colormap (none draws it).
fn default_contour_style(
    contour: &crate::defaults::DefaultContour,
    fill: &ResolvedColormap,
    parameter: Option<String>,
) -> Result<StyleInfo, String> {
    Ok(StyleInfo {
        name: crate::CONTOUR_STYLE.to_string(),
        title: contour.title.clone(),
        colormap: fill.colormap.clone(),
        palette: fill.palette.clone(),
        min: fill.min,
        max: fill.max,
        parameter,
        contour: Some(Arc::new(ContourStyle::new(
            contour.interval,
            contour.base,
            contour.color.as_deref(),
            contour.width,
            false,
        )?)),
    })
}

/// Slot-wise merge (bundles v2): `primary` wins every slot it defines. The
/// palette source — the (colormap name, color_stops) pair — is ONE slot: if
/// primary defines either, primary's whole pair is taken (mixing primary
/// stops with a fallback name would be incoherent); `min` and `max` merge
/// independently, so an override of just the range inherits the palette.
fn merge_specs<'a>(primary: StyleSpec<'a>, fallback: StyleSpec<'a>) -> StyleSpec<'a> {
    let primary_has_palette = primary.colormap.is_some() || !primary.color_stops.is_empty();
    let (colormap, color_stops) = if primary_has_palette {
        (primary.colormap, primary.color_stops)
    } else {
        (fallback.colormap, fallback.color_stops)
    };
    StyleSpec {
        colormap,
        color_stops,
        min: primary.min.or(fallback.min),
        max: primary.max.or(fallback.max),
    }
}

/// `min`/`max` overrides fall back to the palette's stop values — `max`
/// from the last stop, `min` from [`Palette::domain_min_stop`] (the first
/// stop, except a `.pal` display-threshold guard sitting one ULP below
/// the real threshold) — and to 0..1 when the palette somehow has no
/// stops.
fn range_for(
    palette: &Palette,
    min_override: Option<f64>,
    max_override: Option<f64>,
) -> (f64, f64) {
    // The derived minimum skips a .pal display-threshold guard stop (one
    // ULP below the real threshold) — see Palette::domain_min_stop.
    let min =
        min_override.unwrap_or_else(|| palette.domain_min_stop().map(|s| s.value).unwrap_or(0.0));
    let max = max_override.unwrap_or_else(|| palette.stops.last().map(|s| s.value).unwrap_or(1.0));
    (min, max)
}

/// The palette a style range samples, fitted as that range low to high
/// ([`Palette::fitted_to`]): the colormap draws it reversed when
/// `min > max`, and [`resolved`] reverses it for the legend.
fn fitted_low_to_high(palette: Arc<Palette>, min: f64, max: f64) -> Arc<Palette> {
    let (lo, hi) = ascending(min, max);
    match palette.fitted_to(lo, hi) {
        Some(fitted) => Arc::new(fitted),
        None => palette,
    }
}

/// A colormap drawn from `source` over the style range `min..max`, with
/// the palette its legend shows and the range low to high (#872).
fn resolved(
    colormap: Arc<dyn ColorMap>,
    source: Arc<Palette>,
    min: f64,
    max: f64,
) -> ResolvedColormap {
    let reversed = max < min;
    let (min, max) = ascending(min, max);
    ResolvedColormap {
        colormap: wrap_if_integer_lut_keeps(colormap, &source, min, max),
        palette: if reversed {
            Arc::new(source.reversed_over(min, max))
        } else {
            source
        },
        min,
        max,
    }
}

/// [`maybe_wrap_integer_lut`], for a palette whose structure a whole-unit
/// LUT keeps.
fn wrap_if_integer_lut_keeps(
    cmap: Arc<dyn ColorMap>,
    palette: &Palette,
    min: f64,
    max: f64,
) -> Arc<dyn ColorMap> {
    if integer_lut_keeps(palette) {
        maybe_wrap_integer_lut(cmap, min, max)
    } else {
        cmap
    }
}

/// Whether a whole-unit LUT keeps a palette's structure. The LUT rounds
/// every value to the nearest unit, which is harmless on a smooth ramp but
/// moves finer structure: a step palette's class boundaries shift by half a
/// class, and a hard edge between stops less than one unit apart, such as
/// `temperature`'s 0 °C, shifts by up to half a unit. Those palettes keep
/// the float LUT, which resolves 1/4096 of the range.
fn integer_lut_keeps(palette: &Palette) -> bool {
    palette.interpolation != Interpolation::Step
        && palette
            .stops
            .windows(2)
            .all(|w| w[1].value - w[0].value >= 1.0)
}

/// Wrap `cmap` in [`IntegerLutColorMap`] when the value range fits a small
/// precomputed LUT (#207). Skipped for non-finite/inverted bounds, spans
/// below 16 integer steps (≥1-unit-per-stop is too coarse for sub-unit
/// gradients like viridis 0..1), or spans over the 65 536-entry cap.
fn maybe_wrap_integer_lut(cmap: Arc<dyn ColorMap>, min: f64, max: f64) -> Arc<dyn ColorMap> {
    if !min.is_finite() || !max.is_finite() {
        return cmap;
    }
    let lo = min.floor() as i64;
    let hi = max.ceil() as i64;
    match hi.checked_sub(lo) {
        Some(s) if (16..65_536).contains(&s) => {}
        _ => return cmap,
    }
    match IntegerLutColorMap::from_colormap(cmap.as_ref(), lo, hi) {
        Some(lut) => Arc::new(lut),
        // Unreachable given the (16..65_536) gate above (max span 65 535 →
        // range 65 536, which `from_colormap` accepts since its check is
        // `range > MAX_INTEGER_LUT_SIZE`). Kept as a safe fallback for the
        // day either bound is loosened.
        None => cmap,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_core::config::ColorStop as ConfigColorStop;

    fn spec_named(name: &str) -> StyleSpec<'_> {
        StyleSpec {
            colormap: Some(name),
            ..Default::default()
        }
    }

    #[test]
    fn named_builtin_resolves_with_stop_range() {
        let ctx = StyleContext::with_builtins();
        let r = ctx.build_colormap(&spec_named("radar_dbz")).unwrap();
        assert_eq!((r.min, r.max), (0.0, 70.0));
        assert_eq!(r.palette.name, "radar_dbz");
        // 0..70 spans ≥16 integer steps → integer-LUT wrapped, still
        // colours like the raw palette at integer values.
        assert_eq!(r.colormap.color(Some(35.0)), [255, 255, 0, 255]);
    }

    #[test]
    fn no_name_defaults_to_viridis_0_1() {
        let ctx = StyleContext::with_builtins();
        let r = ctx.build_colormap(&StyleSpec::default()).unwrap();
        assert_eq!(r.palette.name, "viridis");
        assert_eq!((r.min, r.max), (0.0, 1.0));
    }

    #[test]
    fn unknown_name_is_an_error() {
        let ctx = StyleContext::with_builtins();
        let Err(err) = ctx.build_colormap(&spec_named("virids")) else {
            panic!("typo'd colormap name must not resolve");
        };
        assert!(err.contains("virids"), "error names the typo: {err}");
    }

    #[test]
    fn inline_stops_win_over_name_and_sort_descending_input() {
        let ctx = StyleContext::with_builtins();
        let stops = vec![
            ConfigColorStop {
                value: 50.0,
                color: "#FF0000".into(),
            },
            ConfigColorStop {
                value: 0.0,
                color: "#000000".into(),
            },
        ];
        let r = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("radar_dbz"),
                color_stops: &stops,
                min: None,
                max: None,
            })
            .unwrap();
        // Sorted ascending: range comes out 0..50, not 50..0.
        assert_eq!((r.min, r.max), (0.0, 50.0));
        assert_eq!(r.palette.stops[0].value, 0.0);
        assert_eq!(r.colormap.color(Some(50.0)), [255, 0, 0, 255]);
    }

    #[test]
    fn min_max_overrides_apply() {
        let ctx = StyleContext::with_builtins();
        let r = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("viridis"),
                color_stops: &[],
                min: Some(200.0),
                max: Some(300.0),
            })
            .unwrap();
        assert_eq!((r.min, r.max), (200.0, 300.0));
    }

    /// A normalized palette spans an explicit range (#823): viridis over
    /// 0..100 renders the colours viridis has at 0.1, 0.5 and 0.9, not
    /// yellow three times, and its legend stops are in data units.
    #[test]
    fn normalized_palette_spans_an_explicit_range() {
        let ctx = StyleContext::with_builtins();
        let r = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("viridis"),
                color_stops: &[],
                min: Some(0.0),
                max: Some(100.0),
            })
            .unwrap();
        let viridis = ctx.registry.get("viridis").unwrap();
        for (value, t) in [(10.0, 0.1), (50.0, 0.5), (90.0, 0.9)] {
            let got = r.colormap.color(Some(value));
            let want = viridis.sample(t);
            let close = got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 2);
            assert!(close, "{value}: {got:?} vs viridis({t}) {want:?}");
        }
        assert_ne!(r.colormap.color(Some(10.0)), r.colormap.color(Some(90.0)));
        let stops = &r.palette.stops;
        assert_eq!(stops.first().unwrap().value, 0.0);
        assert_eq!(stops.last().unwrap().value, 100.0);
        assert!(!r.palette.normalized);
    }

    fn close(got: [u8; 4], want: [u8; 4]) -> bool {
        got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 2)
    }

    /// A range entirely outside a data-valued palette's stops is rescaled
    /// onto them (#823): the °C `temperature` palette over the #320 kelvin
    /// range, the same −90…50 span, paints each temperature in its own
    /// colour, not all one colour.
    #[test]
    fn disjoint_range_rescales_a_data_valued_palette() {
        let ctx = StyleContext::with_builtins();
        let r = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("temperature"),
                color_stops: &[],
                min: Some(183.15),
                max: Some(323.15),
            })
            .unwrap();
        let celsius = ctx.registry.get("temperature").unwrap();
        // The 0 °C hard edge keeps this palette on the float LUT, so kelvin
        // and °C sample the same stops; `close` absorbs one LUT step.
        for kelvin in [200.0, 240.0, 283.0, 300.0] {
            let (got, want) = (
                r.colormap.color(Some(kelvin)),
                celsius.sample(kelvin - 273.15),
            );
            assert!(close(got, want), "{kelvin} K: {got:?} vs {want:?}");
        }
        assert_ne!(r.colormap.color(Some(240.0)), r.colormap.color(Some(300.0)));
        // The legend reads the rescaled stops, in the data's unit.
        let stops = &r.palette.stops;
        assert!((stops.first().unwrap().value - 183.15).abs() < 1e-9);
        assert!((stops.last().unwrap().value - 323.15).abs() < 1e-9);
    }

    /// A range overlapping a data-valued palette keeps its physical colours:
    /// 20 °C on `temperature` over 0..40 is the palette's own 20 °C, and a
    /// range merely touching the stops still counts as overlapping.
    #[test]
    fn overlapping_range_keeps_physical_colours() {
        let ctx = StyleContext::with_builtins();
        let celsius = ctx.registry.get("temperature").unwrap();
        for (min, max) in [(0.0, 40.0), (50.0, 100.0), (-60.0, -40.0)] {
            let r = ctx
                .build_colormap(&StyleSpec {
                    colormap: Some("temperature"),
                    color_stops: &[],
                    min: Some(min),
                    max: Some(max),
                })
                .unwrap();
            assert_eq!(r.palette.stops, celsius.stops, "{min}..{max}");
            let mid = (min + max) / 2.0;
            let (got, want) = (r.colormap.color(Some(mid)), celsius.sample(mid));
            assert!(close(got, want), "{mid}: {got:?} vs {want:?}");
        }
    }

    /// Inline `color_stops` follow the same rule as named palettes.
    #[test]
    fn inline_stops_rescale_only_onto_a_disjoint_range() {
        let ctx = StyleContext::with_builtins();
        let stops = [
            ds_core::config::ColorStop {
                value: 0.0,
                color: "#000000".into(),
            },
            ds_core::config::ColorStop {
                value: 10.0,
                color: "#FFFFFF".into(),
            },
        ];
        let resolve = |min, max| {
            ctx.build_colormap(&StyleSpec {
                colormap: None,
                color_stops: &stops,
                min: Some(min),
                max: Some(max),
            })
            .unwrap()
        };
        let disjoint = resolve(100.0, 200.0);
        assert_eq!(disjoint.palette.stops.first().unwrap().value, 100.0);
        assert_eq!(disjoint.palette.stops.last().unwrap().value, 200.0);
        assert!(close(
            disjoint.colormap.color(Some(150.0)),
            [128, 128, 128, 255]
        ));
        let overlapping = resolve(5.0, 50.0);
        assert_eq!(overlapping.palette.stops.last().unwrap().value, 10.0);
    }

    /// A style over `min..max` built from a named palette or inline stops.
    fn styled(ctx: &StyleContext, spec: StyleSpec, min: f64, max: f64) -> ResolvedColormap {
        ctx.build_colormap(&StyleSpec {
            min: Some(min),
            max: Some(max),
            ..spec
        })
        .unwrap()
    }

    /// A style range given high to low draws its palette reversed (#872),
    /// whatever fit #823 gives the range low to high: a normalized palette
    /// stretched, a data-valued one overlapping its stops sampled as is,
    /// one entirely outside them rescaled, and inline stops either way.
    /// Each value takes the colour the upright style gives its mirror
    /// image; the result's range is low to high and its palette, the one the
    /// legend shows, reversed. One colour for the whole layer was the bug.
    #[test]
    fn inverted_ranges_draw_the_palette_reversed() {
        let ctx = StyleContext::with_builtins();
        let inline = [
            ConfigColorStop {
                value: 0.0,
                color: "#000000".into(),
            },
            ConfigColorStop {
                value: 10.0,
                color: "#FFFFFF".into(),
            },
        ];
        let inline = StyleSpec {
            color_stops: &inline,
            ..StyleSpec::default()
        };
        let named = |name| StyleSpec {
            colormap: Some(name),
            ..StyleSpec::default()
        };
        let cases = [
            (named("viridis"), 0.0, 100.0),
            (named("temperature"), 0.0, 40.0),
            (named("temperature"), 183.15, 323.15),
            (named("wind_speed"), 0.0, 50.0),
            (named("radar_dbz"), -10.0, 60.0),
            (inline, 2.0, 8.0),
            (inline, 100.0, 200.0),
        ];
        for (spec, lo, hi) in cases {
            let upright = styled(&ctx, spec, lo, hi);
            let inverted = styled(&ctx, spec, hi, lo);
            let what = format!("{:?} {hi}..{lo}", spec.colormap);
            assert_eq!((inverted.min, inverted.max), (lo, hi), "{what}");
            let mut distinct = std::collections::HashSet::new();
            // Off the half units, where a whole-unit LUT rounds a value and
            // its mirror image to neighbouring entries.
            for i in -4..=44 {
                let v = lo + (hi - lo) * (i as f64 + 0.37) / 40.0;
                let got = inverted.colormap.color(Some(v));
                let want = upright.colormap.color(Some(lo + hi - v));
                assert!(close(got, want), "{what} at {v}: {got:?} vs {want:?}");
                distinct.insert(got);
            }
            assert!(distinct.len() > 5, "{what}: {distinct:?}");
            // The legend's stops: ascending, the upright ends swapped.
            let (up, down) = (
                upright.palette.domain_stops(),
                inverted.palette.domain_stops(),
            );
            assert!(down.windows(2).all(|w| w[0].value <= w[1].value), "{what}");
            assert_eq!(down[0].color, up[up.len() - 1].color, "{what}");
            assert_eq!(down[down.len() - 1].color, up[0].color, "{what}");
            assert!((down[0].value - (lo + hi - up[up.len() - 1].value)).abs() < 1e-9);
        }
    }

    /// A `.pal` display-threshold guard under a range given high to low
    /// (#872): over the palette's own range and over a range entirely
    /// outside it (#823's rescale), the threshold's colour ends the range at
    /// its top, the values past it vanish, and the legend's stops leave the
    /// guard out.
    #[test]
    fn inverted_pal_ranges_keep_the_display_threshold_at_its_stop() {
        let mut reg = PaletteRegistry::with_builtins();
        reg.insert(crate::parse_pal("x", "Color: 10 1 2 3\nColor: 50 4 5 6\n").unwrap())
            .unwrap();
        let ctx = StyleContext::new(reg);
        let spec = StyleSpec {
            colormap: Some("x"),
            ..StyleSpec::default()
        };
        for (lo, hi) in [(10.0, 50.0), (100.0, 200.0)] {
            let r = styled(&ctx, spec, hi, lo);
            assert_eq!((r.min, r.max), (lo, hi));
            assert_eq!(r.colormap.color(Some(hi)), [1, 2, 3, 255], "{hi}");
            assert_eq!(r.colormap.color(Some(hi + 0.3)), [0, 0, 0, 0], "{hi}");
            assert_eq!(r.colormap.color(Some(lo)), [4, 5, 6, 255], "{lo}");
            assert_eq!(r.colormap.color(Some(lo - 5.0)), [4, 5, 6, 255], "{lo}");
            assert_ne!(r.colormap.color(Some((lo + hi) / 2.0))[3], 0);
            let stops = &r.palette.stops;
            assert_eq!(stops.last().unwrap().value, hi.next_up());
            assert_eq!(stops.last().unwrap().color, [0, 0, 0, 0]);
            let domain = r.palette.domain_stops();
            assert_eq!(domain.len(), 2);
            assert_eq!((domain[0].value, domain[0].color), (lo, [4, 5, 6, 255]));
            assert_eq!((domain[1].value, domain[1].color), (hi, [1, 2, 3, 255]));
        }
    }

    /// A step palette under a range given high to low keeps its classes on
    /// their mirrored bounds through the float LUT.
    #[test]
    fn inverted_step_classes_mirror_through_build_colormap() {
        let mut reg = PaletteRegistry::with_builtins();
        let classes: Vec<ColorStop> = (-20..=20)
            .map(|v| ColorStop {
                value: v as f64,
                color: [(v + 100) as u8, 0, 0, 255],
            })
            .collect();
        reg.insert(Palette::new("classes", classes, Interpolation::Step))
            .unwrap();
        let ctx = StyleContext::new(reg);
        let spec = StyleSpec {
            colormap: Some("classes"),
            ..StyleSpec::default()
        };
        let r = styled(&ctx, spec, 20.0, -20.0);
        // 0.6 mirrors to -0.6, in the -1…0 class; -7.5 to 7.5, class 7.
        for (value, class) in [(0.6, -1), (-0.4, 0), (5.9, -6), (-7.5, 7)] {
            let got = r.colormap.color(Some(value))[0];
            assert_eq!(got, (class + 100) as u8, "{value} is in class {class}");
        }
        assert_eq!(r.palette.interpolation, Interpolation::Step);
        assert_eq!(r.palette.stops[0].color[0], 120, "the top class first");
    }

    // CollectionConfig is deserialized from TOML in production (per-file
    // collection configs use exactly this shape); build test instances the
    // same way rather than via a giant struct literal.
    fn coll(wms_toml: &str) -> CollectionConfig {
        let mut src = String::from("id = \"c1\"\ntitle = \"t\"\ndescription = \"d\"\n[wms]\n");
        src.push_str(wms_toml);
        toml::from_str(&src).expect("test collection config parses")
    }

    #[test]
    fn collection_styles_default_and_named() {
        let ctx = StyleContext::with_builtins();
        let c = coll(
            r#"
            colormap = "radar_dbz"
            [[wms.styles]]
            name = "gray"
            title = "Grayscale"
            colormap = "grayscale"
            min = 0.0
            max = 70.0
            "#,
        );
        let styles = ctx.collection_styles(&c, None).unwrap();
        assert_eq!(styles.len(), 2);
        assert_eq!(styles["default"].palette.name, "radar_dbz");
        assert_eq!(styles["gray"].title, "Grayscale");
        assert_eq!((styles["gray"].min, styles["gray"].max), (0.0, 70.0));
    }

    // --- maybe_wrap_integer_lut (#207) — moved here with the function from
    // the server's admin.rs when style resolution was consolidated. ---

    #[test]
    fn integer_lut_wraps_when_range_fits_and_is_wide_enough() {
        let src: Arc<dyn ColorMap> = Arc::new(LutColorMap::from_builtin(
            crate::BuiltinColormap::RadarDbz,
            -32.0,
            95.0,
        ));
        let wrapped = maybe_wrap_integer_lut(src.clone(), -32.0, 95.0);
        // It was replaced (no longer the same Arc).
        assert!(
            !Arc::ptr_eq(&src, &wrapped),
            "expected wrap on the radar_dbz -32..95 range"
        );
        // Colour at integer values matches the source — the LUT just precomputes.
        for v in [-32i64, -16, 0, 25, 50, 95] {
            assert_eq!(
                wrapped.color(Some(v as f64)),
                src.color(Some(v as f64)),
                "colour mismatch at v={v}"
            );
        }
        // Out-of-range saturates to the boundary entry (not transparent),
        // matching the float path's clamp — at integer endpoints we CAN
        // compare to src by construction.
        assert_eq!(wrapped.color(Some(-100.0)), src.color(Some(-32.0)));
        assert_eq!(wrapped.color(Some(200.0)), src.color(Some(95.0)));
        // (The non-integer rounding direction — round-nearest, not toward
        // zero — is pinned in the IntegerLutColorMap tests where the
        // colormap has distinct colours per integer. radar_dbz's low end is
        // transparent so it can't distinguish the directions here.)
    }

    #[test]
    fn integer_lut_skips_narrow_range() {
        // viridis 0..1 → only 2 integer entries → truncation would collapse the
        // gradient. Must NOT wrap.
        let src: Arc<dyn ColorMap> = Arc::new(LutColorMap::from_builtin(
            crate::BuiltinColormap::Viridis,
            0.0,
            1.0,
        ));
        let wrapped = maybe_wrap_integer_lut(src.clone(), 0.0, 1.0);
        assert!(
            Arc::ptr_eq(&src, &wrapped),
            "expected no wrap for a narrow (<16-entry) range"
        );
    }

    #[test]
    fn integer_lut_skips_huge_range() {
        // > 65 535 entries can't fit the integer LUT; fall back to the source.
        let src: Arc<dyn ColorMap> = Arc::new(LutColorMap::from_builtin(
            crate::BuiltinColormap::Viridis,
            -100_000.0,
            100_000.0,
        ));
        let wrapped = maybe_wrap_integer_lut(src.clone(), -100_000.0, 100_000.0);
        assert!(
            Arc::ptr_eq(&src, &wrapped),
            "expected no wrap for an over-cap range"
        );
    }

    #[test]
    fn integer_lut_skips_non_finite_bounds() {
        let src: Arc<dyn ColorMap> = Arc::new(LutColorMap::from_builtin(
            crate::BuiltinColormap::Viridis,
            0.0,
            1.0,
        ));
        assert!(Arc::ptr_eq(
            &src,
            &maybe_wrap_integer_lut(src.clone(), f64::NAN, 1.0)
        ));
        assert!(Arc::ptr_eq(
            &src,
            &maybe_wrap_integer_lut(src.clone(), 0.0, f64::INFINITY)
        ));
    }

    /// Smooth ramps keep the whole-unit LUT; step classes and hard edges,
    /// which it would move by up to half a unit, do not. `radar_dbz`'s
    /// 5.0 → 5.1 dBZ display threshold is such an edge: rounding put it at
    /// 5.5 dBZ.
    #[test]
    fn integer_lut_only_for_palettes_it_keeps() {
        let reg = PaletteRegistry::with_builtins();
        assert!(integer_lut_keeps(&reg.get("temperature_classic").unwrap()));
        assert!(integer_lut_keeps(&reg.get("wind_speed").unwrap()));
        assert!(!integer_lut_keeps(&reg.get("temperature").unwrap()));
        assert!(!integer_lut_keeps(&reg.get("radar_dbz").unwrap()));
        let step = Palette::new(
            "classes",
            vec![
                ColorStop {
                    value: -1.0,
                    color: [0, 0, 255, 255],
                },
                ColorStop {
                    value: 0.0,
                    color: [0, 255, 0, 255],
                },
                ColorStop {
                    value: 1.0,
                    color: [255, 0, 0, 255],
                },
            ],
            Interpolation::Step,
        );
        assert!(!integer_lut_keeps(&step));
    }

    /// A step palette's classes are `[lo, hi)` for float data too: 0.6 is in
    /// the 0…1 class and −0.4 in the −1…0 class, where whole-unit rounding
    /// would put them one class up.
    #[test]
    fn step_classes_hold_their_boundaries_through_build_colormap() {
        let mut reg = PaletteRegistry::with_builtins();
        let classes: Vec<ColorStop> = (-20..=20)
            .map(|v| ColorStop {
                value: v as f64,
                color: [(v + 100) as u8, 0, 0, 255],
            })
            .collect();
        reg.insert(Palette::new("classes", classes, Interpolation::Step))
            .unwrap();
        let ctx = StyleContext::new(reg);
        let r = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("classes"),
                color_stops: &[],
                min: Some(-20.0),
                max: Some(20.0),
            })
            .unwrap();
        for (value, class) in [(0.6, 0), (-0.4, -1), (5.9, 5), (-7.5, -8)] {
            let got = r.colormap.color(Some(value))[0];
            assert_eq!(got, (class + 100) as u8, "{value} is in class {class}");
        }
    }

    fn bundle(toml_src: &str) -> StyleBundle {
        toml::from_str(toml_src).expect("test bundle parses")
    }

    /// Bundles v2: a bundle carries per-parameter defaults; collections
    /// inherit them with zero inline config (the nexus radar-volume case
    /// that previously required ~525 copy-pasted lines per file).
    #[test]
    fn bundle_parameters_shared_across_collections() {
        let ctx = StyleContext::with_builtins();
        let b = bundle(
            r#"
            id = "radar_volume"
            [default]
            colormap = "radar_dbz"
            [[parameters]]
            name = "VRADH"
            colormap = "radial_velocity"
            min = -48.0
            max = 48.0
            [[extras]]
            name = "gray"
            colormap = "grayscale"
            min = 0.0
            max = 70.0
            "#,
        );
        let params = vec![
            ds_core::map_engine::ParameterInfo {
                name: "DBZH".to_string(),
                title: "Z".to_string(),
                unit: "dBZ".into(),
            },
            ds_core::map_engine::ParameterInfo {
                name: "VRADH".to_string(),
                title: "V".to_string(),
                unit: "m/s".into(),
            },
        ];
        for id in ["c1", "c2"] {
            let mut c = coll("style_bundle = \"radar_volume\"\n");
            c.id = id.to_string();
            let maps = ctx
                .parameter_layer_styles(&c, Some(&b), &params, &|_, cm| cm)
                .unwrap();
            let dbzh = &maps[&format!("{id}/DBZH")]["default"];
            assert_eq!(dbzh.palette.name, "radar_dbz");
            let vradh = &maps[&format!("{id}/VRADH")]["default"];
            assert_eq!(vradh.palette.name, "radial_velocity");
            assert_eq!((vradh.min, vradh.max), (-48.0, 48.0));
            // Bundle extras present on parameter layers too.
            assert!(maps[&format!("{id}/VRADH")].contains_key("gray"));
        }
    }

    /// Slot-wise merge: inline defines only min/max → palette inherited
    /// from the bundle; an inline parameter entry overrides the bundle's
    /// parameter entry per slot.
    #[test]
    fn slot_wise_merge_inline_over_bundle() {
        let ctx = StyleContext::with_builtins();
        let b = bundle(
            r#"
            id = "vol"
            [default]
            colormap = "radar_dbz"
            [[parameters]]
            name = "VRADH"
            colormap = "radial_velocity"
            min = -48.0
            max = 48.0
            "#,
        );
        // Collection overrides ONLY the range of the default style…
        let c = coll(
            r#"
            style_bundle = "vol"
            min = -10.0
            max = 80.0
            [[wms.parameters]]
            name = "VRADH"
            min = -24.0
            max = 24.0
            "#,
        );
        let default = ctx.collection_default(&c, Some(&b)).unwrap();
        // …palette slot inherited from the bundle, range from inline.
        assert_eq!(default.palette.name, "radar_dbz");
        assert_eq!((default.min, default.max), (-10.0, 80.0));

        let params = vec![ds_core::map_engine::ParameterInfo {
            name: "VRADH".to_string(),
            title: "V".to_string(),
            unit: "m/s".into(),
        }];
        let maps = ctx
            .parameter_layer_styles(&c, Some(&b), &params, &|_, cm| cm)
            .unwrap();
        let vradh = &maps["c1/VRADH"]["default"];
        // Inline param defines only min/max → narrows the range, inherits
        // the bundle parameter's palette.
        assert_eq!(vradh.palette.name, "radial_velocity");
        assert_eq!((vradh.min, vradh.max), (-24.0, 24.0));
    }

    /// The review-identified regression path: a guarded .pal palette used
    /// as a NAMED colormap must paint below-threshold values transparent
    /// through the built (and integer-LUT-wrapped — span 40 ≥ 16) render
    /// colormap, while reporting min at the real threshold.
    #[test]
    fn named_pal_palette_paints_below_threshold_transparent() {
        let mut reg = PaletteRegistry::with_builtins();
        reg.insert(crate::parse_pal("x", "Color: 10 1 2 3\nColor: 50 4 5 6\n").unwrap())
            .unwrap();
        let ctx = StyleContext::new(reg);
        let r = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("x"),
                color_stops: &[],
                min: None,
                max: None,
            })
            .unwrap();
        assert_eq!((r.min, r.max), (10.0, 50.0));
        // Below the threshold: invisible — including fractional values
        // that would round UP to the threshold in the integer LUT.
        assert_eq!(r.colormap.color(Some(5.0)), [0, 0, 0, 0]);
        assert_eq!(r.colormap.color(Some(9.7)), [0, 0, 0, 0]);
        // The threshold itself and above: visible.
        assert_eq!(r.colormap.color(Some(10.0)), [1, 2, 3, 255]);
        assert_ne!(r.colormap.color(Some(30.0))[3], 0);
    }

    /// A pure palette reference needs only `colormap = "..."`: the style
    /// name defaults to the colormap name, the title to the palette's title.
    #[test]
    fn one_line_extra_defaults_name_and_title_from_palette() {
        let ctx = StyleContext::with_builtins();
        let b = bundle(
            r#"
            id = "b"
            [default]
            colormap = "radar_bookbinder"
            [[extras]]
            colormap = "radar_dbz"
            [[extras]]
            title = "House gray"
            colormap = "grayscale"
            "#,
        );
        let c = coll("style_bundle = \"b\"\n");
        let styles = ctx.collection_styles(&c, Some(&b)).unwrap();
        let dbz = &styles["radar_dbz"];
        assert_eq!(dbz.name, "radar_dbz");
        assert_eq!(dbz.title, "Radar reflectivity (dBZ)"); // palette title
                                                           // Explicit title still wins over the palette's.
        assert_eq!(styles["grayscale"].title, "House gray");

        // Inline [[wms.styles]] one-liner behaves identically.
        let c = coll("colormap = \"viridis\"\n[[wms.styles]]\ncolormap = \"temperature\"\n");
        let styles = ctx.collection_styles(&c, None).unwrap();
        assert_eq!(styles["temperature"].title, "Temperature (°C)");
    }

    /// Named styles are the union of bundle extras and inline styles;
    /// inline wins a name clash.
    #[test]
    fn named_styles_union_inline_wins() {
        let ctx = StyleContext::with_builtins();
        let b = bundle(
            r#"
            id = "vol"
            [default]
            colormap = "radar_dbz"
            [[extras]]
            name = "gray"
            colormap = "grayscale"
            min = 0.0
            max = 1.0
            [[extras]]
            name = "fmi"
            colormap = "radar_fmi"
            "#,
        );
        let c = coll(
            r#"
            style_bundle = "vol"
            [[wms.styles]]
            name = "gray"
            title = "Wide gray"
            colormap = "grayscale"
            min = -32.0
            max = 95.0
            [[wms.styles]]
            name = "local_extra"
            colormap = "viridis"
            "#,
        );
        let styles = ctx.collection_styles(&c, Some(&b)).unwrap();
        assert_eq!(styles.len(), 4); // default + gray + fmi + local_extra
        assert_eq!((styles["gray"].min, styles["gray"].max), (-32.0, 95.0));
        assert_eq!(styles["gray"].title, "Wide gray");
        assert!(styles.contains_key("fmi"));
        assert!(styles.contains_key("local_extra"));
    }

    /// #320: parameters of a multi-parameter collection match built-in
    /// defaults BEFORE the collection-level colormap (the meps-surface fix).
    #[test]
    fn parameter_defaults_beat_collection_colormap_on_multi_param() {
        let ctx = StyleContext::with_builtins();
        let c = coll("colormap = \"viridis\"\n");
        let params = [
            ("t2m", "2 m temperature", "°C"),
            ("msl", "Mean sea-level pressure", "hPa"),
            ("ws", "Wind speed", "m/s"),
            ("tmp", "Temperature", "K"),
            ("pres", "Pressure", "Pa"),
            ("t", "Temperature", ""),
            ("zzz", "Mystery", ""),
        ]
        .map(|(name, title, unit)| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: title.into(),
            unit: unit.into(),
        });
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        for (name, palette, range) in [
            ("t2m", "temperature", (-90.0, 50.0)),
            ("msl", "pressure", (950.0, 1050.0)),
            ("ws", "wind_speed", (0.0, 40.0)),
            ("tmp", "temperature", (183.15, 323.15)),
            ("pres", "pressure", (95000.0, 105000.0)),
        ] {
            let style = &maps[&format!("c1/{name}")]["default"];
            assert_eq!(style.palette.name, palette, "{name}");
            assert_eq!((style.min, style.max), range, "{name}");
        }
        // Unknown units never borrow the neighbouring temperature's unit:
        // unit-gated rules fall back to the explicitly configured collection.
        let fallback = ctx.collection_styles(&c, None).unwrap();
        for name in ["t", "zzz"] {
            let style = &maps[&format!("c1/{name}")]["default"];
            assert_eq!(
                (style.min, style.max),
                (fallback["default"].min, fallback["default"].max)
            );
        }
    }

    /// The default temperature style is one scale for every level and unit:
    /// a kelvin layer and a °C layer paint the same temperature in the same
    /// colour, from the stratosphere to the desert, and 0 °C is a hard edge
    /// from ice white to green.
    #[test]
    fn default_temperature_colours_agree_across_units_and_levels() {
        let ctx = StyleContext::with_builtins();
        let c = coll("colormap = \"viridis\"\n");
        let params = [("t", "Temperature", "K"), ("2t", "2 m temperature", "°C")].map(
            |(name, title, unit)| ds_core::map_engine::ParameterInfo {
                name: name.into(),
                title: title.into(),
                unit: unit.into(),
            },
        );
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        let kelvin = &maps["c1/t"]["default"].colormap;
        let celsius = &maps["c1/2t"]["default"].colormap;
        // Within one LUT step: the +273.15 offset can round to the
        // neighbouring entry.
        for c in [-85.0, -55.0, -20.0, -1.0, 1.0, 15.0, 35.0] {
            let (k, c_) = (kelvin.color(Some(c + 273.15)), celsius.color(Some(c)));
            assert!(close(k, c_), "{c} °C: {k:?} vs {c_:?}");
        }
        let [r, g, b, _] = celsius.color(Some(-0.2));
        assert!(
            r > 200 && g > 200 && b > 200,
            "just below 0 °C is ice white"
        );
        let [r, g, b, _] = celsius.color(Some(0.2));
        assert!(g > r + 60 && g > b, "just above 0 °C is green");
        // Upper-air levels are no longer clamped to one colour.
        assert_ne!(celsius.color(Some(-60.0)), celsius.color(Some(-45.0)));
    }

    /// #763 through the shared resolver whose per-parameter maps the server
    /// hands to WMS, Maps and Tiles alike: over a temperature collection
    /// colormap (the ECMWF collections' fallback), each GRIB field gets its
    /// own palette and range, representative values render distinct colours
    /// and the legend spans the range in data units. A clipped or uniform
    /// layer would still be a 200, so the colours are what is checked.
    #[test]
    fn grib_parameter_defaults_render_representative_values() {
        let ctx = StyleContext::with_builtins();
        let c = coll("colormap = \"temperature\"\n[[wms.parameters]]\nname = \"10u\"\ncolormap = \"wind_speed\"\n");
        let params = [
            ("u", "u-component of wind", "m s-1"),
            ("10u", "u-component of wind (10 m above ground)", "m s-1"),
            ("10v", "v-component of wind (10 m above ground)", "m s-1"),
            ("w", "Vertical velocity (pressure)", "Pa s-1"),
            ("gh", "Geopotential height", "gpm"),
            ("q", "Specific humidity", "kg kg-1"),
            ("sp", "Pressure (surface)", "hPa"),
            ("msl", "Pressure (mean sea level)", "hPa"),
            ("r", "Relative humidity", "%"),
        ]
        .map(|(name, title, unit)| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: title.into(),
            unit: unit.into(),
        });
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        let style = |name: &str| &maps[&format!("c1/{name}")]["default"];

        // (parameter, palette, range, representative values)
        type Case = (&'static str, &'static str, (f64, f64), &'static [f64]);
        let cases: [Case; 8] = [
            (
                "u",
                "diverging",
                (-40.0, 40.0),
                &[-25.0, -8.0, 0.0, 8.0, 25.0],
            ),
            ("10v", "diverging", (-40.0, 40.0), &[-8.0, -2.0, 2.0, 8.0]),
            ("w", "diverging", (-2.0, 2.0), &[-1.0, -0.2, 0.0, 0.2, 1.0]),
            (
                "gh",
                "viridis",
                (0.0, 21_000.0),
                &[1_500.0, 5_500.0, 10_500.0, 20_500.0],
            ),
            ("q", "viridis", (0.0, 0.02), &[0.001, 0.005, 0.01, 0.015]),
            (
                "sp",
                "viridis",
                (500.0, 1050.0),
                &[550.0, 700.0, 850.0, 1000.0],
            ),
            ("msl", "pressure", (950.0, 1050.0), &[970.0, 1013.0, 1040.0]),
            ("r", "humidity", (0.0, 100.0), &[10.0, 50.0, 90.0]),
        ];
        for (name, palette, (min, max), values) in cases {
            let s = style(name);
            assert_eq!(s.palette.name, palette, "{name}");
            assert_eq!((s.min, s.max), (min, max), "{name}");
            let colors: Vec<[u8; 4]> = values.iter().map(|v| s.colormap.color(Some(*v))).collect();
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b, "{name}: {values:?} rendered {colors:?}");
                }
            }
            let legend = crate::legend_json(s, Some(name), None);
            assert_eq!(legend["min"].as_f64(), Some(min), "{name} legend min");
            assert_eq!(legend["max"].as_f64(), Some(max), "{name} legend max");
            let stops = legend["stops"].as_array().unwrap();
            assert_eq!(stops[0]["value"].as_f64(), Some(min), "{name} first stop");
            assert_eq!(
                stops[stops.len() - 1]["value"].as_f64(),
                Some(max),
                "{name} last stop"
            );
        }

        // Signed fields: zero on the near-white midpoint, negatives blue,
        // positives red.
        for name in ["u", "w"] {
            let s = style(name);
            let zero = s.colormap.color(Some(0.0));
            assert!(zero[..3].iter().all(|&c| c >= 240), "{name} zero {zero:?}");
            let neg = s.colormap.color(Some(s.min / 2.0));
            let pos = s.colormap.color(Some(s.max / 2.0));
            assert!(neg[2] > neg[0], "{name} negative {neg:?}");
            assert!(pos[0] > pos[2], "{name} positive {pos:?}");
        }

        // An explicit [[wms.parameters]] entry still wins over the default.
        assert_eq!(style("10u").palette.name, "wind_speed");
    }

    /// #872's fraction defaults, fixed by #1145: relative humidity and cloud
    /// cover served as a fraction, in unit 1 or GRIB's `(0 - 1)`, take the
    /// fraction twins of the percent palettes over 0..1. The percent
    /// palettes would clip a 0..1 range to their bottom 1 %, nearly one
    /// colour; the twins spread it, each fraction drawing the colour its
    /// percentage draws on the percent palette.
    #[test]
    fn fraction_humidity_and_cloud_cover_render_with_spread() {
        let ctx = StyleContext::with_builtins();
        let c = coll("colormap = \"temperature\"\n");
        let params = [
            ("r", "Relative humidity", "1"),
            ("2r", "2 metre relative humidity", "(0 - 1)"),
            ("tcc", "Total cloud cover", "(0 - 1)"),
            ("clct", "Total cloud cover", "1"),
            ("rh_percent", "Relative humidity", "%"),
            ("cloud_percent", "Total cloud cover", "%"),
        ]
        .map(|(name, title, unit)| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: title.into(),
            unit: unit.into(),
        });
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        let style = |name: &str| &maps[&format!("c1/{name}")]["default"];
        for (name, palette, percent) in [
            ("r", "humidity_fraction", "rh_percent"),
            ("2r", "humidity_fraction", "rh_percent"),
            ("tcc", "cloud_cover_fraction", "cloud_percent"),
            ("clct", "cloud_cover_fraction", "cloud_percent"),
        ] {
            let (s, p) = (style(name), style(percent));
            assert_eq!(s.palette.name, palette, "{name}");
            assert_eq!((s.min, s.max), (0.0, 1.0), "{name}");
            assert_eq!((p.min, p.max), (0.0, 100.0), "{percent}");
            let fractions = [0.05, 0.3, 0.55, 0.8, 1.0];
            let colors: Vec<[u8; 4]> = fractions
                .iter()
                .map(|f| s.colormap.color(Some(*f)))
                .collect();
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b, "{name}: {fractions:?} rendered {colors:?}");
                }
            }
            for (f, got) in fractions.iter().zip(&colors) {
                let want = p.colormap.color(Some(f * 100.0));
                assert!(close(*got, want), "{name} at {f}: {got:?} vs {want:?}");
            }
        }
    }

    /// #1067 PR 6: a NetCDF MEPS collection's layers, with the names,
    /// titles and units engine-netcdf reports from testdata/meps-netcdf (the
    /// display units of #1209: °C, hPa, mm, and % for the CF fractions
    /// whose standard name is `relative_humidity` or `cloud_area_fraction`)
    /// and only a collection-level colormap, as the shipped example has.
    /// Every layer gets its own default, and representative values render
    /// distinct colours: relative humidity and cloud cover on the percent
    /// palettes over 0..100, and the run-start accumulation still separates
    /// 100 from 200 mm.
    #[test]
    fn meps_netcdf_parameters_render_their_defaults() {
        let ctx = StyleContext::with_builtins();
        let c = coll("colormap = \"temperature\"\n");
        let params = [
            ("air_temperature_2m", "Screen level temperature (T2M)", "°C"),
            (
                "relative_humidity_2m",
                "Screen level relative humidity (RH2M)",
                "%",
            ),
            ("x_wind_10m", "10 m wind along the grid's x axis", "m/s"),
            ("y_wind_10m", "10 m wind along the grid's y axis", "m/s"),
            ("wind_speed_of_gust", "Wind gust", "m/s"),
            (
                "air_pressure_at_sea_level",
                "Mean Sea Level Pressure (MSLP)",
                "hPa",
            ),
            (
                "precipitation_amount_acc",
                "Precipitation accumulated since run start",
                "mm",
            ),
            ("cloud_area_fraction", "Total cloud cover (TCC)", "%"),
        ]
        .map(|(name, title, unit)| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: title.into(),
            unit: unit.into(),
        });
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        let style = |name: &str| &maps[&format!("c1/{name}")]["default"];
        type Case = (&'static str, &'static str, (f64, f64), &'static [f64]);
        let cases: [Case; 8] = [
            (
                "air_temperature_2m",
                "temperature",
                (-90.0, 50.0),
                &[-20.0, -1.0, 1.0, 20.0],
            ),
            (
                "relative_humidity_2m",
                "humidity",
                (0.0, 100.0),
                &[10.0, 50.0, 90.0],
            ),
            (
                "x_wind_10m",
                "diverging",
                (-40.0, 40.0),
                &[-10.0, 0.0, 10.0],
            ),
            (
                "y_wind_10m",
                "diverging",
                (-40.0, 40.0),
                &[-10.0, 0.0, 10.0],
            ),
            (
                "wind_speed_of_gust",
                "wind_speed",
                (0.0, 40.0),
                &[5.0, 15.0, 30.0],
            ),
            (
                "air_pressure_at_sea_level",
                "pressure",
                (950.0, 1050.0),
                &[970.0, 1013.0, 1040.0],
            ),
            (
                "precipitation_amount_acc",
                "precipitation_accumulation",
                (0.0, 200.0),
                &[1.0, 10.0, 50.0, 100.0, 150.0],
            ),
            (
                "cloud_area_fraction",
                "cloud_cover",
                (0.0, 100.0),
                &[0.0, 25.0, 50.0, 100.0],
            ),
        ];
        for (name, palette, (min, max), values) in cases {
            let s = style(name);
            assert_eq!(s.palette.name, palette, "{name}");
            assert_eq!((s.min, s.max), (min, max), "{name}");
            let colors: Vec<[u8; 4]> = values.iter().map(|v| s.colormap.color(Some(*v))).collect();
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b, "{name}: {values:?} rendered {colors:?}");
                }
            }
        }
        // A percentage draws the colour its fraction draws on the fraction
        // palette, which a CF fraction without a fraction standard name
        // still takes, and clear sky stays transparent.
        let fraction = ctx
            .build_colormap(&StyleSpec {
                colormap: Some("cloud_cover_fraction"),
                ..StyleSpec::default()
            })
            .unwrap();
        let cloud = style("cloud_area_fraction");
        for f in [0.1, 0.4, 0.8] {
            assert!(
                close(
                    cloud.colormap.color(Some(f * 100.0)),
                    fraction.colormap.color(Some(f))
                ),
                "{f}"
            );
        }
        assert_eq!(cloud.colormap.color(Some(0.0))[3], 0);
        assert_eq!(cloud.colormap.color(Some(100.0))[3], 255);
    }

    /// #1067 PR 8: MEPS's pressure-level layers, as engine-netcdf reports
    /// them with the speed and the geopotential height `ds_core::derive`
    /// adds (geopotential as stored in m^2/s^2, the height in gpm, #948):
    /// the jet's 50–70 m/s components and speeds draw colours of their own,
    /// which the surface scale's ±40 / 0–40 m/s would merge into its end
    /// colour, and one level draws one colour as geopotential and as height.
    #[test]
    fn meps_pressure_level_winds_resolve_the_jet() {
        let ctx = StyleContext::with_builtins();
        let c = coll("colormap = \"temperature\"\n");
        let params = [
            (
                "x_wind_pl",
                "Wind along x-coordinate on pressure levels",
                "m/s",
            ),
            (
                "y_wind_pl",
                "Wind along y-coordinate on pressure levels",
                "m/s",
            ),
            ("wind_speed_pl", "Wind speed", "m/s"),
            ("geopotential_pl", "Geopotential pressure levels", "m^2/s^2"),
            ("geopotential_height_pl", "Geopotential height", "gpm"),
        ]
        .map(|(name, title, unit)| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: title.into(),
            unit: unit.into(),
        });
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        let style = |name: &str| &maps[&format!("c1/{name}")]["default"];
        type Case = (&'static str, &'static str, (f64, f64), &'static [f64]);
        const G0: f64 = ds_core::geopotential::STANDARD_GRAVITY;
        let cases: [Case; 5] = [
            (
                "x_wind_pl",
                "diverging",
                (-80.0, 80.0),
                &[-70.0, -50.0, -10.0, 0.0, 10.0, 50.0, 70.0],
            ),
            (
                "y_wind_pl",
                "diverging",
                (-80.0, 80.0),
                &[-50.0, 0.0, 50.0, 70.0],
            ),
            (
                "wind_speed_pl",
                "wind_speed",
                (0.0, 80.0),
                &[10.0, 30.0, 45.0],
            ),
            (
                "geopotential_pl",
                "viridis",
                (0.0, 21_000.0 * G0),
                &[100.0 * G0, 1_500.0 * G0, 5_500.0 * G0, 9_200.0 * G0],
            ),
            (
                "geopotential_height_pl",
                "viridis",
                (0.0, 21_000.0),
                &[100.0, 1_500.0, 5_500.0, 9_200.0],
            ),
        ];
        for (name, palette, (min, max), values) in cases {
            let s = style(name);
            assert_eq!(s.palette.name, palette, "{name}");
            assert_eq!((s.min, s.max), (min, max), "{name}");
            let colors: Vec<[u8; 4]> = values.iter().map(|v| s.colormap.color(Some(*v))).collect();
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b, "{name}: {values:?} rendered {colors:?}");
                }
            }
        }
    }

    #[test]
    fn parameter_defaults_opt_out_and_inline_override() {
        let ctx = StyleContext::with_builtins();
        let params = vec![ds_core::map_engine::ParameterInfo {
            name: "msl".to_string(),
            title: "MSLP".to_string(),
            unit: "hPa".into(),
        }];

        // Opt-out: collection colormap paints everything, as before.
        let c = coll("colormap = \"temperature\"\nparameter_defaults = false\n");
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        assert_eq!(maps["c1/msl"]["default"].palette.name, "temperature");

        // Inline [[wms.parameters]] beats the default.
        let c = coll(
            "colormap = \"temperature\"\n[[wms.parameters]]\nname = \"msl\"\ncolormap = \"viridis\"\nmin = 980.0\nmax = 1040.0\n",
        );
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        assert_eq!(maps["c1/msl"]["default"].palette.name, "viridis");
        assert_eq!(
            (maps["c1/msl"]["default"].min, maps["c1/msl"]["default"].max),
            (980.0, 1040.0)
        );

        // Inline param with only a range narrows the DEFAULT palette.
        let c = coll("[[wms.parameters]]\nname = \"msl\"\nmin = 990.0\nmax = 1030.0\n");
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        let msl = &maps["c1/msl"]["default"];
        assert_eq!(msl.palette.name, "pressure");
        assert_eq!((msl.min, msl.max), (990.0, 1030.0));
    }

    /// Zero-config (#320): a multi-parameter collection with NO [wms] block
    /// still gets sensibly-styled parameter layers.
    #[test]
    fn no_wms_block_multi_param_gets_default_layers() {
        let ctx = StyleContext::with_builtins();
        let c: CollectionConfig =
            toml::from_str("id = \"c1\"\ntitle = \"t\"\ndescription = \"d\"\n").unwrap();
        let params = vec![ds_core::map_engine::ParameterInfo {
            name: "DBZH".to_string(),
            title: "Reflectivity".to_string(),
            unit: "dBZ".into(),
        }];
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|_, cm| cm)
            .unwrap();
        assert_eq!(maps["c1/DBZH"]["default"].palette.name, "radar_dbz");
        assert_eq!(
            (
                maps["c1/DBZH"]["default"].min,
                maps["c1/DBZH"]["default"].max
            ),
            (0.0, 70.0)
        );
    }

    #[test]
    fn parameter_layer_styles_use_param_config_and_wrap_hook() {
        let ctx = StyleContext::with_builtins();
        let c = coll(
            r#"
            colormap = "radar_dbz"
            [[wms.parameters]]
            name = "VRADH"
            colormap = "radial_velocity"
            "#,
        );
        let params = vec![
            ds_core::map_engine::ParameterInfo {
                name: "DBZH".to_string(),
                title: "Reflectivity".to_string(),
                unit: "dBZ".into(),
            },
            ds_core::map_engine::ParameterInfo {
                name: "VRADH".to_string(),
                title: "Radial velocity".to_string(),
                unit: "m/s".into(),
            },
        ];
        let wrapped_for: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let maps = ctx
            .parameter_layer_styles(&c, None, &params, &|short, cmap| {
                wrapped_for.borrow_mut().push(short.to_string());
                cmap
            })
            .unwrap();
        let wrapped_for = wrapped_for.into_inner();
        assert_eq!(maps.len(), 2);
        assert_eq!(maps["c1/DBZH"]["default"].palette.name, "radar_dbz");
        assert_eq!(maps["c1/VRADH"]["default"].palette.name, "radial_velocity");
        assert_eq!(
            maps["c1/VRADH"]["default"].parameter.as_deref(),
            Some("VRADH")
        );
        assert!(wrapped_for.contains(&"DBZH".to_string()));
        assert!(wrapped_for.contains(&"VRADH".to_string()));
    }

    fn params(names: &[&str]) -> Vec<ds_core::map_engine::ParameterInfo> {
        names
            .iter()
            .map(|n| ds_core::map_engine::ParameterInfo {
                name: n.to_string(),
                title: n.to_string(),
                unit: String::new(),
            })
            .collect()
    }

    fn style_names(styles: &HashMap<String, StyleInfo>) -> Vec<&str> {
        let mut names: Vec<&str> = styles.keys().map(String::as_str).collect();
        names.sort();
        names
    }

    /// A `parameters` list offers one named style on several parameter
    /// layers (one temperature palette on `t` and `2t`) and on no other
    /// layer. It stays off the base layer, which has no single parameter to
    /// draw; a `parameter` tag and an untagged style keep their scopes.
    #[test]
    fn style_parameters_list_offers_one_style_on_several_layers() {
        let ctx = StyleContext::with_builtins();
        let c = coll(
            r#"
            colormap = "viridis"
            [[wms.styles]]
            name = "warm"
            colormap = "temperature"
            min = -40.0
            max = 50.0
            parameters = ["t", "2t"]
            [[wms.styles]]
            name = "gray-msl"
            colormap = "grayscale"
            parameter = "msl"
            [[wms.styles]]
            name = "shared"
            colormap = "viridis"
            "#,
        );
        let maps = ctx
            .parameter_layer_styles(&c, None, &params(&["t", "2t", "msl"]), &|_, cm| cm)
            .unwrap();
        assert_eq!(style_names(&maps["c1/t"]), ["default", "shared", "warm"]);
        assert_eq!(style_names(&maps["c1/2t"]), ["default", "shared", "warm"]);
        assert_eq!(
            style_names(&maps["c1/msl"]),
            ["default", "gray-msl", "shared"]
        );
        let warm = &maps["c1/2t"]["warm"];
        assert_eq!(warm.palette.name, "temperature");
        assert_eq!((warm.min, warm.max), (-40.0, 50.0));
        assert_eq!(warm.parameter.as_deref(), Some("2t"));
        assert_eq!(maps["c1/t"]["warm"].parameter.as_deref(), Some("t"));

        let base = ctx.collection_styles(&c, None).unwrap();
        assert_eq!(style_names(&base), ["default", "gray-msl", "shared"]);
    }

    /// The point of the list: one bundle carries a style for every model's
    /// temperature names, and a collection attaching it gets the style on
    /// whichever of those layers it has. An inline style of the same name
    /// replaces the extra, scope included.
    #[test]
    fn bundle_extra_parameters_list_reaches_each_named_layer() {
        let ctx = StyleContext::with_builtins();
        let b = bundle(
            r#"
            id = "temperature"
            [default]
            colormap = "temperature"
            [[extras]]
            name = "fmi"
            colormap = "grayscale"
            parameters = ["t", "2t", "TMP"]
            "#,
        );
        let gfs = coll(r#"style_bundle = "temperature""#);
        let maps = ctx
            .parameter_layer_styles(&gfs, Some(&b), &params(&["TMP", "PRMSL"]), &|_, cm| cm)
            .unwrap();
        assert_eq!(style_names(&maps["c1/TMP"]), ["default", "fmi"]);
        assert_eq!(style_names(&maps["c1/PRMSL"]), ["default"]);

        let overridden = coll(
            r#"
            style_bundle = "temperature"
            [[wms.styles]]
            name = "fmi"
            colormap = "viridis"
            "#,
        );
        let maps = ctx
            .parameter_layer_styles(
                &overridden,
                Some(&b),
                &params(&["TMP", "PRMSL"]),
                &|_, cm| cm,
            )
            .unwrap();
        assert_eq!(maps["c1/PRMSL"]["fmi"].palette.name, "viridis");
        assert_eq!(maps["c1/TMP"]["fmi"].palette.name, "viridis");
    }

    /// The base layer of a collection whose engine draws one parameter takes
    /// that parameter's built-in default when nothing configured a palette:
    /// the events shape's strike-age layer (#504) no longer draws viridis
    /// 0..1. A configured palette, `parameter_defaults = false` and a
    /// parameter with no rule leave the generic fallback in place.
    #[test]
    fn base_layer_default_styles_an_unconfigured_single_parameter_layer() {
        let ctx = StyleContext::with_builtins();
        let bare: CollectionConfig =
            toml::from_str("id = \"c1\"\ntitle = \"t\"\ndescription = \"d\"\n").unwrap();
        assert!(bare.wms.is_none());
        let age = |c: &CollectionConfig| {
            ctx.base_layer_default(c, None, "lightning_age", Some("min"))
                .unwrap()
        };

        for c in [&bare, &coll("")] {
            let style = age(c).expect("lightning_age default");
            assert_eq!(style.name, "default");
            assert_eq!(style.palette.name, "lightning_age");
            assert_eq!((style.min, style.max), (0.0, 60.0));
            assert_eq!(style.parameter, None);
        }
        // `[wms]` min/max still win their slots over the default's range.
        let short_window = age(&coll("max = 30.0\n")).unwrap();
        assert_eq!(short_window.palette.name, "lightning_age");
        assert_eq!((short_window.min, short_window.max), (0.0, 30.0));

        // A configured palette, a deliberate viridis included, is kept.
        assert!(age(&coll("colormap = \"viridis\"\n")).is_none());
        let stops = "color_stops = [{value = 0.0, color = \"#000000\"}, \
                     {value = 1.0, color = \"#ffffff\"}]\n";
        assert!(age(&coll(stops)).is_none());
        // Opted out.
        assert!(age(&coll("parameter_defaults = false\n")).is_none());
        // No rule for the parameter, or a unit-gated rule without its unit.
        assert!(ctx
            .base_layer_default(&bare, None, "foo", Some("min"))
            .unwrap()
            .is_none());
        assert!(ctx
            .base_layer_default(&bare, None, "lightning_age", Some(""))
            .unwrap()
            .is_none());
        // A data-valued palette without a gate keeps its own stop range.
        let radar = ctx
            .base_layer_default(&bare, None, "reflectivity", Some("dBZ"))
            .unwrap()
            .unwrap();
        assert_eq!(radar.palette.name, "radar_dbz");
    }

    /// Contour styles from config (#1378): lines alone or over a fill, in
    /// `[[wms.styles]]` and bundle extras, render-ready with the defaults
    /// for an unset colour and width.
    #[test]
    fn configured_contour_styles_resolve() {
        let ctx = StyleContext::with_builtins();
        let b = bundle(
            r##"
            id = "b"
            [default]
            colormap = "pressure"
            [[extras]]
            name = "isobars_2"
            contour = { interval = 2.0, color = "#0000ff" }
            "##,
        );
        let c = coll(
            r#"
            colormap = "pressure"
            [[wms.styles]]
            name = "isobars"
            contour = { interval = 4.0, width = 2.0 }
            [[wms.styles]]
            name = "filled"
            colormap = "temperature"
            contour = { interval = 2.0, base = 273.15 }
            "#,
        );
        let styles = ctx.collection_styles(&c, Some(&b)).unwrap();
        let lines = styles["isobars"].contour.as_deref().unwrap();
        assert_eq!(
            (
                lines.interval,
                lines.base,
                lines.width,
                lines.fill,
                lines.color
            ),
            (4.0, 0.0, 2.0, false, [0, 0, 0, 255])
        );
        assert_eq!(
            styles["isobars"].title, "isobars",
            "lines take no palette title"
        );
        let filled = styles["filled"].contour.as_deref().unwrap();
        assert!(filled.fill);
        assert_eq!(styles["filled"].palette.name, "temperature");
        let bundled = styles["isobars_2"].contour.as_deref().unwrap();
        assert_eq!((bundled.interval, bundled.color), (2.0, [0, 0, 255, 255]));
        assert!(styles["default"].contour.is_none());
    }

    /// The built-in contours (#1378): every parameter layer whose quantity
    /// has them offers `contours` next to its unchanged default fill, in its
    /// own unit; others offer none; `parameter_defaults = false` opts out;
    /// a configured style named `contours` replaces them.
    #[test]
    fn parameter_layers_offer_default_contours() {
        let ctx = StyleContext::with_builtins();
        let params = [
            ("msl", "Mean sea level pressure", "Pa"),
            ("prmsl", "Pressure reduced to MSL", "hPa"),
            ("2t", "2 metre temperature", "K"),
            ("gh", "Geopotential height", "gpm"),
            ("10si", "10 metre wind speed", "m/s"),
        ]
        .map(|(name, title, unit)| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: title.into(),
            unit: unit.into(),
        });
        let maps = ctx
            .parameter_layer_styles(&coll(""), None, &params, &|_, cm| cm)
            .unwrap();
        let lines = |name: &str| {
            maps[&format!("c1/{name}")]
                .get(crate::CONTOUR_STYLE)
                .map(|s| {
                    let c = s.contour.as_deref().unwrap();
                    (s.title.as_str(), c.interval, c.base, c.fill)
                })
        };
        assert_eq!(lines("msl"), Some(("Isobars", 400.0, 0.0, false)));
        assert_eq!(lines("prmsl"), Some(("Isobars", 4.0, 0.0, false)));
        assert_eq!(lines("2t"), Some(("Isotherms", 2.0, 273.15, false)));
        assert_eq!(lines("gh"), Some(("Height contours", 60.0, 0.0, false)));
        assert_eq!(lines("10si"), None);
        // The default fill is unchanged.
        let msl = &maps["c1/msl"];
        assert!(msl["default"].contour.is_none());
        assert_eq!(msl["default"].palette.name, "pressure");
        assert_eq!(msl[crate::CONTOUR_STYLE].parameter.as_deref(), Some("msl"));

        let opted_out = ctx
            .parameter_layer_styles(
                &coll(
                    "parameter_defaults = false
",
                ),
                None,
                &params,
                &|_, cm| cm,
            )
            .unwrap();
        assert!(opted_out
            .values()
            .all(|layer| !layer.contains_key(crate::CONTOUR_STYLE)));

        let own = coll(
            "[[wms.styles]]
name = \"contours\"
parameter = \"msl\"
             contour = { interval = 200.0 }
",
        );
        let maps = ctx
            .parameter_layer_styles(&own, None, &params, &|_, cm| cm)
            .unwrap();
        assert_eq!(
            maps["c1/msl"][crate::CONTOUR_STYLE]
                .contour
                .as_deref()
                .unwrap()
                .interval,
            200.0
        );
        // Another layer keeps its built-in lines.
        assert_eq!(
            maps["c1/prmsl"][crate::CONTOUR_STYLE]
                .contour
                .as_deref()
                .unwrap()
                .interval,
            4.0
        );
    }

    /// A collection's own layer drawing one parameter offers its built-in
    /// contours too, whatever palette it configures, unless it opts out or
    /// names a style `contours` itself.
    #[test]
    fn base_layer_contours_follow_the_drawn_parameter() {
        let ctx = StyleContext::with_builtins();
        let lines = |c: &CollectionConfig, parameter: &str, unit: &str| {
            ctx.base_layer_contours(c, None, parameter, Some(unit))
                .unwrap()
                .map(|s| (s.name, s.contour.unwrap().interval))
        };
        let configured = coll(
            "colormap = \"viridis\"
",
        );
        assert_eq!(
            lines(&configured, "msl", "hPa"),
            Some(("contours".to_string(), 4.0))
        );
        assert_eq!(lines(&configured, "reflectivity", "dBZ"), None);
        assert_eq!(
            lines(
                &coll(
                    "parameter_defaults = false
"
                ),
                "msl",
                "hPa"
            ),
            None
        );
        let named = coll(
            "[[wms.styles]]
name = \"contours\"
contour = { interval = 1.0 }
",
        );
        assert_eq!(lines(&named, "msl", "hPa"), None);
    }
}
