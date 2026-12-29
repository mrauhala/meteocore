use ds_core::error::DataServerError;
use ds_core::feature::{Bbox, DatetimeInterval, SortDirection, SortKey, Sortable};

pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 1000;

/// The most property filters one `/items` request may give, repeated names
/// included; more is a 400. An engine that answers from memory tests every
/// candidate feature against each one on the request worker, so the count
/// bounds that work per feature. The request builder adds predicates one at
/// a time, and a collection's useful conjunctions are a few properties.
pub const MAX_PROPERTY_FILTERS: usize = 16;

/// The longest property filter value, in bytes once percent-decoded; longer
/// is a 400. Room for any exact string a feature property holds in practice,
/// or several hundred numeric alternatives. Matching cost per feature does not
/// grow with it: alternatives are parsed once per request.
pub const MAX_PROPERTY_FILTER_BYTES: usize = 4096;

#[derive(Debug, Default)]
pub struct ItemsQueryParams {
    pub f: Option<String>,
    pub bbox: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    /// Where a page starts on a collection that pages by cursor (#503): a
    /// `next` link's value, opaque here.
    pub cursor: Option<String>,
    pub datetime: Option<String>,
    pub sortby: Option<String>,
    /// Part 2 output CRS (a URI; parsed by [`crate::crs::FeatureCrs::parse`]).
    pub crs: Option<String>,
    /// Part 2 CRS of `bbox`.
    pub bbox_crs: Option<String>,
    pub property_filters: Vec<(String, String)>,
}

/// A rejected `/items` query parameter: the name the request gave it, which
/// the HTML data request form marks (#1132), and the 400's reason.
#[derive(Debug)]
pub struct ParameterError {
    pub parameter: String,
    pub error: DataServerError,
}

impl ParameterError {
    fn new(parameter: &str, message: String) -> Self {
        Self {
            parameter: parameter.to_owned(),
            error: DataServerError::InvalidParameter(message),
        }
    }
}

/// Reserved API controls cannot be shadowed by source property names.
pub fn is_reserved_parameter(name: &str) -> bool {
    matches!(
        name,
        "bbox"
            | "datetime"
            | "limit"
            | "offset"
            | "cursor"
            | "sortby"
            | "f"
            | "crs"
            | "bbox-crs"
            | "filter"
            | "filter-lang"
            | "filter-crs"
            | "properties"
    )
}

impl ItemsQueryParams {
    /// Axum decodes the form into pairs first so repeated property predicates
    /// survive. Repeating a control parameter is ambiguous and rejected.
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Result<Self, ParameterError> {
        let mut params = Self::default();
        let mut seen = std::collections::HashSet::new();
        for (name, value) in pairs {
            if is_reserved_parameter(&name) && !seen.insert(name.clone()) {
                return Err(ParameterError::new(
                    &name,
                    format!("duplicate parameter '{name}'"),
                ));
            }
            match name.as_str() {
                "f" => params.f = Some(value),
                "bbox" => params.bbox = Some(value),
                "datetime" => params.datetime = Some(value),
                "sortby" => params.sortby = Some(value),
                "crs" => params.crs = Some(value),
                "bbox-crs" => params.bbox_crs = Some(value),
                "cursor" => params.cursor = Some(value),
                "limit" | "offset" => {
                    let n = value.parse().map_err(|_| {
                        ParameterError::new(&name, format!("{name} must be a non-negative integer"))
                    })?;
                    if name == "limit" {
                        params.limit = Some(n);
                    } else {
                        params.offset = Some(n);
                    }
                }
                _ => {
                    if params.property_filters.len() == MAX_PROPERTY_FILTERS {
                        return Err(ParameterError::new(
                            &name,
                            format!(
                                "too many property filters: a request takes at most {MAX_PROPERTY_FILTERS}"
                            ),
                        ));
                    }
                    if value.len() > MAX_PROPERTY_FILTER_BYTES {
                        return Err(ParameterError::new(
                            &name,
                            format!(
                                "property filter '{name}' is too long: a value takes at most {MAX_PROPERTY_FILTER_BYTES} bytes"
                            ),
                        ));
                    }
                    params.property_filters.push((name, value))
                }
            }
        }
        Ok(params)
    }

    pub fn validate_filters(
        &self,
        names: &std::collections::BTreeSet<String>,
    ) -> Result<(), ParameterError> {
        for (name, _) in &self.property_filters {
            if is_reserved_parameter(name) || !names.contains(name) {
                let valid = names
                    .iter()
                    .filter(|n| !is_reserved_parameter(n))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ParameterError::new(
                    name,
                    format!(
                        "unsupported parameter '{name}' (valid property filters: {})",
                        if valid.is_empty() { "none" } else { &valid }
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// The query of `/items/{featureId}`: `f` and `crs` (Part 2), each at most
/// once, nothing else.
#[derive(Debug, Default)]
pub struct ItemQueryParams {
    pub f: Option<String>,
    pub crs: Option<String>,
}

impl ItemQueryParams {
    /// Any other parameter is an `InvalidParameter` naming it (#681).
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Result<Self, ParameterError> {
        let mut params = Self::default();
        for (name, value) in pairs {
            let slot = match name.as_str() {
                "f" => &mut params.f,
                "crs" => &mut params.crs,
                _ => {
                    return Err(ParameterError::new(
                        &name,
                        format!(
                            "unsupported parameter '{name}' on a single feature; only 'f' and 'crs' are accepted"
                        ),
                    ))
                }
            };
            if slot.replace(value).is_some() {
                return Err(ParameterError::new(
                    &name,
                    format!("duplicate parameter '{name}'"),
                ));
            }
        }
        Ok(params)
    }
}

/// Parse an OGC API – Features Part 8 `sortby` value.
///
/// Comma-separated `[+|-]?<property>`; `+` (or no prefix) is ascending, `-` is
/// descending. Validated against the collection's advertised `sortables`, so an
/// unknown or unsupported property is a 400 rather than a silently ignored
/// parameter — which is the behaviour this replaces.
///
/// **A literal `+` in a query string decodes to a space**, so `sortby=+id`
/// arrives here as `" id"`. A leading space is therefore treated as the
/// ascending marker it actually is; clients that percent-encode it as `%2B`
/// (as the spec's own example does) land on the same result.
///
/// Spaces around a name are outside Part 8's schema, whose
/// `/req/sorting/sortby-response` B wants a 400 for them. They are accepted
/// on purpose (#683): rejecting them would break requests that work today.
pub fn parse_sortby(s: &str, sortables: &[Sortable]) -> Result<Vec<SortKey>, DataServerError> {
    let invalid = |msg: String| DataServerError::InvalidParameter(msg);
    let valid_list = || {
        let names: Vec<&str> = sortables.iter().map(|s| s.name).collect();
        names.join(", ")
    };

    let mut keys: Vec<SortKey> = Vec::new();
    for raw in s.split(',') {
        // Trim BEFORE reading the direction marker. A decoded `+` arrives as
        // a leading space, but so does cosmetic whitespace after a comma
        // (`sortby=score, -size`, or `%20` from a client that encodes it) —
        // reading the marker first would see the space, take the ascending
        // branch, and then reject the legitimate `-size` as a malformed
        // property name. Trimming first makes both cases fall out: with the
        // space gone, a bare property is ascending by default anyway.
        let trimmed = raw.trim();
        let (direction, rest) = match trimmed.strip_prefix('-') {
            Some(rest) => (SortDirection::Descending, rest),
            None => (
                SortDirection::Ascending,
                trimmed.strip_prefix('+').unwrap_or(trimmed),
            ),
        };
        let property = rest.trim();
        if property.is_empty() {
            return Err(invalid(format!(
                "sortby: empty sort term in '{s}' (expected [+|-]<property>, comma-separated)"
            )));
        }
        // Every sortable's name starts so; Part 8's own pattern
        // `^[+-]?[^+\-\s,][^\s,]*$` is wider.
        if !property
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            return Err(invalid(format!(
                "sortby: property '{property}' must start with a letter or underscore"
            )));
        }
        if !sortables.iter().any(|s| s.name == property) {
            return Err(invalid(if sortables.is_empty() {
                "sortby: this collection does not support sorting".to_string()
            } else {
                format!(
                    "sortby: unknown sort property '{property}' (valid: {})",
                    valid_list()
                )
            }));
        }
        // Part 8's schema allows a property twice. The first occurrence
        // decides: features equal in it are equal in the later one too.
        if keys.iter().any(|k| k.property == property) {
            continue;
        }
        keys.push(SortKey {
            property: property.to_string(),
            direction,
        });
    }
    if keys.is_empty() {
        return Err(invalid(
            "sortby: at least one sort property is required".into(),
        ));
    }
    Ok(keys)
}

/// Parse a CRS84 `bbox`.
pub fn parse_bbox(s: &str) -> Result<Bbox, DataServerError> {
    crate::crs::FeatureCrs::Crs84.bbox_to_crs84(parse_bbox_values(s)?)
}

/// The four horizontal values of a `bbox` in request order, whatever its CRS:
/// lower corner then upper corner, each in the CRS's axis order.
pub fn parse_bbox_values(s: &str) -> Result<[f64; 4], DataServerError> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 4 && parts.len() != 6 {
        return Err(DataServerError::InvalidBbox(
            "bbox must have 4 values (2D) or 6 values (3D): west,south,east,north[,min-height,max-height]".into(),
        ));
    }

    let values: Vec<f64> = parts
        .iter()
        .map(|p| {
            p.trim()
                .parse::<f64>()
                .map_err(|e| DataServerError::InvalidBbox(format!("invalid number: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;

    // A 6-value bbox is axis 1, axis 2, min height, axis 1, axis 2, max
    // height; the heights are ignored.
    Ok(if values.len() == 6 {
        [values[0], values[1], values[3], values[4]]
    } else {
        [values[0], values[1], values[2], values[3]]
    })
}

/// The `datetime` of an `/items` request, Features' and EDR's: absent or
/// blank is no filter, as a form submits an empty field (#1500), and
/// anything else is [`parse_datetime`]'s.
pub fn parse_datetime_param(
    raw: Option<&str>,
) -> Result<Option<DatetimeInterval>, DataServerError> {
    raw.filter(|raw| !raw.trim().is_empty())
        .map(parse_datetime)
        .transpose()
}

/// Parse an OGC datetime parameter value.
/// Supports: instant ("2024-01-01T00:00:00Z"), interval ("start/end"),
/// and open intervals ("../end", "start/..", "../.."), a half-bounded one's
/// open side also empty ("/end", "start/"), as
/// [`ds_core::datetime::parse_interval_bounds`] reads them.
pub fn parse_datetime(s: &str) -> Result<DatetimeInterval, DataServerError> {
    if let Some((start_str, end_str)) = s.split_once('/') {
        let (start, end) = ds_core::datetime::parse_interval_bounds(start_str, end_str)?;
        let interval = DatetimeInterval { start, end };
        if let (Some(start), Some(end)) = (interval.start, interval.end) {
            if start > end {
                return Err(DataServerError::InvalidDatetime(format!(
                    "{s}: interval ends before it starts"
                )));
            }
        }
        Ok(interval)
    } else {
        let instant = s
            .parse()
            .map_err(|e| DataServerError::InvalidDatetime(format!("{s}: {e}")))?;
        Ok(DatetimeInterval {
            start: Some(instant),
            end: Some(instant),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_bbox() {
        let bbox = parse_bbox("24.0,60.0,25.0,61.0").unwrap();
        assert!((bbox.west - 24.0).abs() < f64::EPSILON);
        assert!((bbox.north - 61.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_bbox_with_spaces() {
        let bbox = parse_bbox("24.0, 60.0, 25.0, 61.0").unwrap();
        assert!((bbox.west - 24.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_bbox_6_values() {
        let bbox = parse_bbox("24.0,60.0,0.0,25.0,61.0,100.0").unwrap();
        assert!((bbox.west - 24.0).abs() < f64::EPSILON);
        assert!((bbox.east - 25.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_bbox_wrong_count() {
        assert!(parse_bbox("24.0,60.0,25.0").is_err());
        assert!(parse_bbox("24.0,60.0,25.0,61.0,70.0").is_err()); // 5 values invalid
    }

    #[test]
    fn parse_bbox_nan() {
        assert!(parse_bbox("NaN,60.0,25.0,61.0").is_err());
    }

    #[test]
    fn parse_bbox_not_a_number() {
        assert!(parse_bbox("abc,60.0,25.0,61.0").is_err());
    }

    #[test]
    fn parse_bbox_antimeridian() {
        // west > east is valid — indicates antimeridian-crossing bbox
        let bbox = parse_bbox("170.0,-10.0,-170.0,10.0").unwrap();
        assert!(bbox.crosses_antimeridian());
    }

    #[test]
    fn parse_bbox_reversed_lat() {
        // south > north is still invalid
        assert!(parse_bbox("24.0,61.0,25.0,60.0").is_err());
    }

    #[test]
    fn parse_datetime_instant() {
        let dt = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        assert!(dt.start.is_some());
        assert_eq!(dt.start, dt.end);
    }

    #[test]
    fn parse_datetime_interval() {
        let dt = parse_datetime("2024-01-01T00:00:00Z/2024-01-02T00:00:00Z").unwrap();
        assert!(dt.start.is_some());
        assert!(dt.end.is_some());
        assert!(dt.start.unwrap() < dt.end.unwrap());
    }

    #[test]
    fn parse_datetime_rejects_a_reversed_interval() {
        assert!(matches!(
            parse_datetime("2024-01-02T00:00:00Z/2024-01-01T00:00:00Z"),
            Err(DataServerError::InvalidDatetime(_))
        ));
    }

    #[test]
    fn parse_datetime_open_start() {
        let dt = parse_datetime("../2024-01-01T00:00:00Z").unwrap();
        assert!(dt.start.is_none());
        assert!(dt.end.is_some());
    }

    #[test]
    fn parse_datetime_open_end() {
        let dt = parse_datetime("2024-01-01T00:00:00Z/..").unwrap();
        assert!(dt.start.is_some());
        assert!(dt.end.is_none());
    }

    #[test]
    fn parse_datetime_fully_open() {
        let dt = parse_datetime("../..").unwrap();
        assert!(dt.start.is_none());
        assert!(dt.end.is_none());
    }

    #[test]
    fn parse_datetime_empty_side_is_open() {
        const T: &str = "2024-01-01T00:00:00Z";
        for (empty, dots) in [
            (format!("/{T}"), format!("../{T}")),
            (format!("{T}/"), format!("{T}/..")),
        ] {
            assert_eq!(
                parse_datetime(&empty).unwrap(),
                parse_datetime(&dots).unwrap(),
                "{empty}"
            );
        }
        for bad in ["/", "../", "/.."] {
            assert!(parse_datetime(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_datetime_invalid() {
        assert!(parse_datetime("not-a-date").is_err());
    }

    fn filters(n: usize, value: &str) -> Vec<(String, String)> {
        (0..n)
            .map(|i| (format!("p{}", i % 3), value.to_owned()))
            .collect()
    }

    /// Up to [`MAX_PROPERTY_FILTERS`] property filters, repeated names
    /// included, are taken; one more is a 400 naming the filter and the
    /// limit. Control parameters do not count.
    #[test]
    fn property_filters_are_capped_per_request() {
        let mut pairs = filters(MAX_PROPERTY_FILTERS, "1");
        pairs.push(("limit".into(), "5".into()));
        pairs.push(("sortby".into(), "p0".into()));
        let params = ItemsQueryParams::from_pairs(pairs.clone()).unwrap();
        assert_eq!(params.property_filters.len(), MAX_PROPERTY_FILTERS);
        assert_eq!(params.limit, Some(5));

        pairs.push(("extra".into(), "1".into()));
        let error = ItemsQueryParams::from_pairs(pairs).unwrap_err();
        assert_eq!(error.parameter, "extra");
        assert!(matches!(error.error, DataServerError::InvalidParameter(_)));
        let message = error.error.to_string();
        assert!(
            message.contains(&format!("at most {MAX_PROPERTY_FILTERS}")),
            "{message}"
        );
    }

    /// A value of [`MAX_PROPERTY_FILTER_BYTES`] bytes once decoded is
    /// taken, numeric alternatives or text; one byte more is a 400 naming
    /// the filter and the limit.
    #[test]
    fn a_property_filter_value_is_capped_in_bytes() {
        let at_limit = format!("{}12", "1,".repeat(MAX_PROPERTY_FILTER_BYTES / 2 - 1));
        // Bytes, not characters: 'ä' is two.
        let text = "ä".repeat(MAX_PROPERTY_FILTER_BYTES / 2);
        assert_eq!(at_limit.len(), MAX_PROPERTY_FILTER_BYTES);
        assert_eq!(text.len(), MAX_PROPERTY_FILTER_BYTES);
        for value in [&at_limit, &text] {
            let params =
                ItemsQueryParams::from_pairs(vec![("code".into(), value.clone())]).unwrap();
            assert_eq!(
                params.property_filters,
                [("code".to_owned(), value.clone())]
            );
        }

        for value in [format!("{at_limit}9"), format!("{text}a")] {
            let error = ItemsQueryParams::from_pairs(vec![("code".into(), value)]).unwrap_err();
            assert_eq!(error.parameter, "code");
            let message = error.error.to_string();
            assert!(
                message.contains(&format!("at most {MAX_PROPERTY_FILTER_BYTES} bytes")),
                "{message}"
            );
        }
    }

    /// A blank `datetime` is no filter (#1500); any other value is
    /// [`parse_datetime`]'s, its errors included.
    #[test]
    fn a_blank_datetime_param_is_absent() {
        assert_eq!(parse_datetime_param(None).unwrap(), None);
        assert_eq!(parse_datetime_param(Some("")).unwrap(), None);
        assert_eq!(parse_datetime_param(Some(" ")).unwrap(), None);
        assert_eq!(
            parse_datetime_param(Some("2024-01-01T00:00:00Z")).unwrap(),
            Some(parse_datetime("2024-01-01T00:00:00Z").unwrap())
        );
        assert!(parse_datetime_param(Some("not-a-date")).is_err());
    }
}
