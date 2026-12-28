//! Parameterized SQL builders.
//!
//! Every emitted SELECT ends with a hard row cap (a caller-supplied
//! `LIMIT $N` bind for observations — see [`MAX_RESPONSE_VALUES`] for the
//! budget model — `[postgis] max_locations + 1` for locations,
//! [`MAX_STATIONS_IN_POLYGON`] for the stations-in-polygon prefilter,
//! `LIMIT 1` for the nearest-station position query). Every identifier goes through [`quote_ident`]; every
//! value is bound as `$1..$n`. The builders never interpolate request
//! data into SQL — only config-derived identifiers from the validated
//! [`PostgisEngineConfig`] are inlined, and those have already passed the
//! whitelist regex at config load.
//!
//! Builders return a [`BuiltQuery`] that carries the SQL text, the bound
//! parameters as a testable [`SqlParam`] enum, and an optional
//! `parameter` hint the caller uses to route per-query result streams
//! back into the right domain-model coverage ranges (important for the
//! `per_parameter` shape, where a single EDR location query fans out into
//! one DB query per requested parameter).

use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use thiserror::Error;

use crate::config::{PostgisEngineConfig, ValidatedParameter, ValueFilter};
use crate::schema::{
    EventsShape, LongShape, ObservationSchema, PerParameterShape, QualifiedTable, WideShape,
};
use crate::security::{quote_ident, QuoteError};

/// Per-query row cap for one station×parameter query inside an **area**
/// fan-out. Area queries run concurrently, so each in-flight query needs
/// its own bound to keep the transient row buffer small (worst case ≈
/// fan-out width × this). Single-station paths (position/location) are
/// NOT bound by this — their LIMIT comes from the remaining
/// [`MAX_RESPONSE_VALUES`] budget, which is what allows long time series
/// for one station.
pub const MAX_OBSERVATION_ROWS: usize = 10001;

/// Total response budget: observation values (station × parameter ×
/// timestep cells) one request may return, across all fan-out queries.
/// This is THE cap that matters — it scales each request dimension
/// against the others, so "many stations × one timestep" and "one
/// station × a year of 10-min data" both fit, while "everything ×
/// everything" is rejected with the numbers. ~500k values ≈ 20–35 MB of
/// CoverageJSON. Breach ⇒ `QueryTooLarge` ⇒ HTTP 400.
pub const MAX_RESPONSE_VALUES: usize = 500_000;

/// Most events one EDR area or radius answer of an events collection may
/// hold when each event carries `values_per_row` values: every event is a
/// `Point` coverage of its own, so the answer is bounded by events, `cap`
/// ([`ds_core::feature::MAX_AREA_POINT_COVERAGES`] for every request; the
/// database tests pass a smaller one), and by [`MAX_RESPONSE_VALUES`] where
/// that binds first. The statement's `LIMIT` is one more, so a larger
/// answer is refused after reading one row past it.
pub fn events_area_allowed(values_per_row: usize, cap: usize) -> usize {
    (MAX_RESPONSE_VALUES / values_per_row.max(1)).min(cap)
}

/// Rows the stations-in-polygon prefilter fetches, in SQL and in memory:
/// one past [`ds_core::feature::MAX_AREA_POINT_COVERAGES`] (100 000), so a
/// polygon matching more stations is refused before any observation is
/// read (`check_area_station_count`, #1501). An area answers a
/// `PointSeries` coverage per station with data, and an instant leaves each
/// one value, so [`MAX_RESPONSE_VALUES`] alone would not bound it: the
/// station count is bounded by coverages, as an events area is by its
/// events. Counting matched stations, data or not, refuses some answers
/// that would have fit, but reads nothing first. Before any row, a request
/// holds about 300 bytes a station: the prefilter's `Location` and, on the
/// set-based path, the id list, its index and a series slot, ≈ 30 MB at the
/// cap; the response then holds a coverage for each station with data, of
/// the order of a kilobyte each before serialisation. Well above any
/// station network (national networks hold thousands, global SYNOP about
/// 20 000). Area queries only: `/locations` is bounded by
/// `[postgis] max_locations` (default 200 000).
pub const MAX_STATIONS_IN_POLYGON: usize = ds_core::feature::MAX_AREA_POINT_COVERAGES + 1;

/// Ceiling on SQL queries one area **fan-out** may run (stations ×
/// requested parameters for the `per_parameter` shape; stations × 1 for
/// `long`/`wide`). Bounds the fan-out's round trips independently of row
/// counts. It applies to the fan-out path only: the set-based path runs one
/// statement per observation table whatever the station count, and an area
/// query the fan-out could not take runs set-based when it has a `datetime`
/// window (#1062), so the value budget decides.
pub const MAX_AREA_QUERIES: usize = 20_000;

/// Measured (#1062): an area query whose `datetime` window spans at most
/// this runs **set-based** — one statement per observation table for every
/// station in the polygon — instead of the per-station fan-out. That covers
/// an instant (`start == end`) and every instant of a `datetime` list, which
/// the API layer queries one at a time. Both paths pay per station (an index
/// probe in the set-based statement, a round trip in the fan-out), so what
/// decides between them is how many steps each station's series holds: few
/// steps favour one statement, long series favour the fan-out's parallel
/// `(station, time)` index scans. The engine does not know a collection's
/// cadence, so the window length stands in for the step count. On a
/// TimescaleDB hypertable with 10-minute steps, the database tests'
/// timing table measured set-based faster at every size: 18–25× at one
/// instant and 1.75× at 73 steps, 12 h, for 400 to 5 000 stations, on a
/// database next to the server. 12 h is the longest window measured, so
/// past it the fan-out keeps the long series it may still win. Re-run that
/// table before raising it.
pub const SET_BASED_MAX_WINDOW: TimeDelta = TimeDelta::hours(12);

/// Output name of the station id column set-based statements lead with.
/// Rows are decoded by position, so the name only has to differ from the
/// statement's other output names.
const STATION_ALIAS: &str = "mc_station";

/// The alias an observation table takes in every ordered statement, and the
/// one an events table takes (#1446). The order names its columns through
/// it: the select lists emit `... AS time`, for a naive column its converted
/// expression, and `<fk>::text AS id`, and PostgreSQL resolves a bare
/// `ORDER BY "time"` or `DISTINCT ON ("id")` to such an output column of the
/// same name. That is an order no index provides, so a statement sorts its
/// whole window before its `LIMIT`, and in a time zone's spring-forward gap
/// it is not the order the `WHERE` bounds read. The stations table is named
/// in full instead ([`build_locations`]): an operator's `where_clause` may
/// name it.
const OBS_ALIAS: &str = "mc_obs";
const EVENTS_ALIAS: &str = "mc_events";

/// `column` (quoted) named through `table`, an alias or a quoted table name.
fn qualified(table: &str, column: &str) -> String {
    format!("{table}.{column}")
}

/// Default search radius for nearest-station position queries (25 km).
pub const DEFAULT_POSITION_RADIUS_M: f64 = 25_000.0;

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("identifier error: {0}")]
    Identifier(#[from] QuoteError),
    #[error("unknown parameter '{0}' — not in the validated config parameter list")]
    UnknownParameter(String),
    #[error("polygon WKT must not be empty")]
    EmptyPolygonWkt,
    #[error("radius must be positive, got {0}")]
    InvalidRadius(f64),
    #[error("this query requires a stations table, but the collection has none")]
    NoStations,
    #[error("observations-derived locations require an observations geometry column")]
    NoObservationGeom,
}

/// Typed bind parameter. Kept as a small sum so unit tests can assert
/// value-level correctness without a live DB; converted to
/// `tokio_postgres::types::ToSql` at execution time by the engine layer.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlParam {
    Text(String),
    Float(f64),
    /// `LIMIT $N` binds (Postgres treats a bound LIMIT as bigint).
    Int(i64),
    Timestamp(DateTime<Utc>),
    TextArray(Vec<String>),
    /// A text array shared between statements: the set-based area path binds
    /// one station id list to every per-table statement (#1062).
    SharedTextArray(Arc<Vec<String>>),
    /// A parameter's `missing_values` (#1210), compared as `double precision`.
    FloatArray(Vec<f64>),
}

impl SqlParam {
    /// View the parameter as a tokio-postgres `ToSql` reference.
    /// Engine-layer callers collect these into a `Vec<&(dyn ToSql + Sync)>`
    /// for `client.query(&sql, &params)`.
    pub fn as_sql(&self) -> &(dyn tokio_postgres::types::ToSql + Sync) {
        match self {
            SqlParam::Text(s) => s,
            SqlParam::Float(f) => f,
            SqlParam::Int(i) => i,
            SqlParam::Timestamp(t) => t,
            SqlParam::TextArray(v) => v,
            SqlParam::SharedTextArray(v) => &**v,
            SqlParam::FloatArray(v) => v,
        }
    }
}

/// Convenience for the engine layer: turn `Vec<SqlParam>` into a slice of
/// `&(dyn ToSql + Sync)` refs suitable for `query(&sql, &params)`.
pub fn params_as_refs(params: &[SqlParam]) -> Vec<&(dyn tokio_postgres::types::ToSql + Sync)> {
    params.iter().map(|p| p.as_sql()).collect()
}

/// A finished, bind-safe query.
///
/// `parameter` is `Some` for per_parameter shape queries so the caller
/// can multiplex multiple queries' rows into the right coverage keys.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltQuery {
    pub sql: String,
    pub params: Vec<SqlParam>,
    pub parameter: Option<String>,
    /// Observation values one returned row contributes to the response
    /// budget: 1 for `long`/`per_parameter` (one value per row), the
    /// requested-parameter count for `wide` (one row carries a value per
    /// selected column).
    pub values_per_row: usize,
    /// Index into `params` of the `LIMIT $N` bind, when the query has a
    /// caller-adjustable row limit. The engine layer rewrites this bind to
    /// the remaining response budget before executing (sequential
    /// single-station paths), or leaves the builder's value (area fan-out).
    pub limit_param_idx: Option<usize>,
}

impl BuiltQuery {
    fn new(sql: String, params: Vec<SqlParam>) -> Self {
        Self {
            sql,
            params,
            parameter: None,
            values_per_row: 1,
            limit_param_idx: None,
        }
    }

    fn with_parameter(mut self, parameter: impl Into<String>) -> Self {
        self.parameter = Some(parameter.into());
        self
    }

    /// Record which bind is the LIMIT and how rows weigh against the
    /// response budget.
    fn with_row_limit(mut self, limit_param_idx: usize, values_per_row: usize) -> Self {
        self.limit_param_idx = Some(limit_param_idx);
        self.values_per_row = values_per_row;
        self
    }

    /// The LIMIT bind's current row value (`None` when the query has no
    /// adjustable limit).
    pub fn row_limit(&self) -> Option<usize> {
        let idx = self.limit_param_idx?;
        match self.params.get(idx) {
            Some(SqlParam::Int(v)) => Some(*v as usize),
            _ => None,
        }
    }

    /// Rewrite the LIMIT bind. No-op for queries without one.
    pub fn set_row_limit(&mut self, rows: usize) {
        if let Some(idx) = self.limit_param_idx {
            self.params[idx] = SqlParam::Int(rows as i64);
        }
    }
}

// ─── locations ──────────────────────────────────────────────────────────────

/// List all stations advertised by the collection.
///
/// No bind parameters: the optional `where_clause` is a config-time
/// constant in the grammar the config loader checked.
pub fn build_locations(cfg: &PostgisEngineConfig) -> Result<BuiltQuery, BuildError> {
    let s = cfg
        .location_source
        .stations()
        .ok_or(BuildError::NoStations)?;
    let id = quote_ident(&s.id_col)?;
    let label = quote_ident(&s.label_col)?;
    let geom = quote_ident(&s.geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let geometry_check = crate::validation::geometry_check(&geom);
    let table = fq_table(&s.table)?;

    let mut props = String::new();
    for col in &s.property_cols {
        props.push_str(", ");
        props.push_str(&quote_ident(col)?);
    }

    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{id}::text AS id, \
         {label} AS label, \
         {coordinates}{props}, {geometry_check} AS mc_geometry_valid \
         FROM {table}"
    ));
    // SAFETY: `where_clause` is inlined verbatim: it holds columns and
    // operators, which no `$N` can carry. Config load accepted it only in
    // the grammar of `ds_core::config::validate_stations_where_clause`
    // (comparisons of a column with a literal, IN, IS [NOT] NULL, AND/OR,
    // parentheses), so it holds no function call, subquery, comment or
    // second statement. `scripts/check_sql_safety.sh` does NOT see this
    // call site (`push_str(&format!(...))` with no verb in the template).
    // Any richer filter is a Postgres VIEW that `stations.table` names.
    if let Some(w) = s.where_clause.as_deref() {
        if !w.trim().is_empty() {
            sql.push_str(&format!(" WHERE {w}"));
        }
    }
    // The table's own `id_col`, not the `id` output column (#1446).
    sql.push_str(&format!(
        " ORDER BY {} LIMIT {}",
        qualified(&table, &id),
        location_fetch_rows(cfg)
    ));

    Ok(BuiltQuery::new(sql, vec![]))
}

/// Rows a location query fetches: `max_locations + 1`, so a list that does
/// not fit returns one row past the cap and the caller can tell "exactly the
/// cap" from "cut at the cap" (#1061).
///
/// Inlined as an integer literal, not a `$N` bind: it is a validated `usize`
/// from config (at most `POSTGIS_MAX_LOCATIONS_CEILING`), so it cannot carry
/// SQL, and Postgres plans a bound LIMIT in a generic plan as 10 % of the
/// rows. A cached prepared statement runs every refresh, so after five custom
/// plans that estimate would make the generic plan look ten times cheaper,
/// and the windowed `DISTINCT ON` scan could switch to a plan chosen for a
/// tenth of its rows: the kind of plan change that blows a read-only role's
/// `statement_timeout` (#435, #438).
pub fn location_fetch_rows(cfg: &PostgisEngineConfig) -> usize {
    cfg.max_locations.saturating_add(1)
}

/// Derive the location list from the observations table(s)' own geometry —
/// used when there is no stations table (mode A) or to fill orphan stations
/// (mode B). Returns **one query per observation table**, each yielding one row
/// per distinct `station_fk` with its coords; the caller runs them, dedups by id
/// across tables (first wins), and assembles `label = id` + empty properties
/// (orphans carry no station metadata).
///
/// One query per table — NOT a single `UNION` — is load-bearing: each per-table
/// `DISTINCT ON` scan is ~seconds over a large hypertable, and a read-only role
/// commonly caps `statement_timeout` (nexus `meteocore_ro` = 5s), which a 6-table
/// union blows in one statement. Splitting keeps every statement small; the
/// cross-table dedup the `UNION`'s outer `DISTINCT ON (id)` used to do now happens
/// in the caller (`fetch_observation_rows`).
///
/// `DISTINCT ON (<fk>)` picks one geometry per station — stations are assumed
/// spatially stable; if a station's geometry ever drifts, the first row by `<fk>`
/// wins. `WHERE <geom> IS NOT NULL` drops rows that cannot be placed. When
/// `since` is `Some`, an `AND <time_col> >= <since>` filter restricts each scan
/// to recent hypertable chunks (the default — keeps `DISTINCT ON` cheap on huge
/// tables and advertises only currently-reporting stations); `None` scans full
/// history (`observations.locations_window = "all"`). Either way rows after
/// `not_after`, the refresh's `now`, do not count: the advertised temporal
/// extent ends there ([`build_temporal_extent`]), so a station known only by
/// rows dated in the future would be listed without data in it (#1139). Each
/// query fetches [`location_fetch_rows`] rows at most.
pub fn build_locations_from_observations(
    cfg: &PostgisEngineConfig,
    since: Option<DateTime<Utc>>,
    not_after: DateTime<Utc>,
) -> Result<Vec<BuiltQuery>, BuildError> {
    let fetch_rows = location_fetch_rows(cfg);
    match &cfg.observations {
        ObservationSchema::Long(l) => Ok(vec![obs_locations_query(
            &l.table,
            &l.station_fk_col,
            l.geom_col.as_deref().ok_or(BuildError::NoObservationGeom)?,
            &l.time_col,
            l.time_col_tz.as_deref(),
            since,
            not_after,
            fetch_rows,
        )?]),
        ObservationSchema::Wide(w) => Ok(vec![obs_locations_query(
            &w.table,
            &w.station_fk_col,
            w.geom_col.as_deref().ok_or(BuildError::NoObservationGeom)?,
            &w.time_col,
            w.time_col_tz.as_deref(),
            since,
            not_after,
            fetch_rows,
        )?]),
        ObservationSchema::PerParameter(pp) => {
            let mut queries = Vec::with_capacity(pp.tables.len());
            for t in &pp.tables {
                let geom = t.geom_col.as_deref().ok_or(BuildError::NoObservationGeom)?;
                queries.push(obs_locations_query(
                    &t.table,
                    &t.station_fk_col,
                    geom,
                    &t.time_col,
                    t.time_col_tz.as_deref(),
                    since,
                    not_after,
                    fetch_rows,
                )?);
            }
            Ok(queries)
        }
        // Events have no station concept — nothing to derive.
        ObservationSchema::Events(_) => Err(BuildError::NoStations),
    }
}

/// One standalone observations-derived `(id, lat, lon)` query for a single table,
/// ending at `not_after`, with an optional recent-window start, fetching at
/// most `fetch_rows` rows ([`location_fetch_rows`]).
#[allow(clippy::too_many_arguments)] // one table's columns and one window
fn obs_locations_query(
    table: &QualifiedTable,
    station_fk_col: &str,
    geom_col: &str,
    time_col: &str,
    time_col_tz: Option<&str>,
    since: Option<DateTime<Utc>>,
    not_after: DateTime<Utc>,
    fetch_rows: usize,
) -> Result<BuiltQuery, BuildError> {
    let table_fq = fq_table(table)?;
    let fk = quote_ident(station_fk_col)?;
    let geom = quote_ident(geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let geometry_check = crate::validation::geometry_check(&geom);
    let time = quote_ident(time_col)?;
    let end = time_filter_rhs("$1", time_col_tz);
    let mut params = vec![SqlParam::Timestamp(not_after)];
    // The table's `fk`, not the `id` output column, in `DISTINCT ON` and
    // `ORDER BY` alike (#1446).
    let key = qualified(OBS_ALIAS, &fk);
    // SELECT kept in a plain literal; the format! templates below interpolate
    // only already-quoted identifiers and contain no flagged SQL verb.
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "DISTINCT ON ({key}) {fk}::text AS id, \
         {coordinates}, {geometry_check} AS mc_geometry_valid \
         FROM {table_fq} AS {OBS_ALIAS} \
         WHERE {geom} IS NOT NULL AND {time} <= {end}"
    ));
    // Recent-window filter: only stations seen since `since`. Restricts the scan
    // to recent hypertable chunks (chunk exclusion) so the DISTINCT ON stays
    // cheap. We wrap the *bind* (not the column) for naive-UTC columns — see
    // `time_filter_rhs` — so the column index/chunk-pruning stays usable.
    if let Some(ts) = since {
        let start = time_filter_rhs("$2", time_col_tz);
        sql.push_str(&format!(" AND {time} >= {start}"));
        params.push(SqlParam::Timestamp(ts));
    }
    sql.push_str(&format!(" ORDER BY {key} LIMIT {fetch_rows}"));
    Ok(BuiltQuery::new(sql, params))
}

// ─── position (nearest station) ────────────────────────────────────────────

/// Nearest station within `radius_m` metres of `(lon, lat)`. Used to turn
/// an EDR position query into a station-keyed location query. Of equally near
/// stations the first id in byte order wins ([`id_byte_order`]), as in the
/// engine's in-memory selection: without it the database picks any.
pub fn build_position(
    cfg: &PostgisEngineConfig,
    lon: f64,
    lat: f64,
    radius_m: f64,
) -> Result<BuiltQuery, BuildError> {
    if !radius_m.is_finite() || radius_m <= 0.0 {
        return Err(BuildError::InvalidRadius(radius_m));
    }
    let s = cfg
        .location_source
        .stations()
        .ok_or(BuildError::NoStations)?;
    let id = quote_ident(&s.id_col)?;
    let label = quote_ident(&s.label_col)?;
    let geom = quote_ident(&s.geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let geometry_check = crate::validation::geometry_check(&geom);
    let table = fq_table(&s.table)?;

    let mut props = String::new();
    for col in &s.property_cols {
        props.push_str(", ");
        props.push_str(&quote_ident(col)?);
    }

    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{id}::text AS id, \
         {label} AS label, \
         {coordinates}{props}, \
         ST_Distance({geom}::geography, ST_SetSRID(ST_MakePoint($1, $2), 4326)::geography) AS dist_m, {geometry_check} AS mc_geometry_valid \
         FROM {table}"
    ));
    sql.push_str(&format!(
        " WHERE ST_DWithin({geom}::geography, ST_SetSRID(ST_MakePoint($1, $2), 4326)::geography, $3)"
    ));
    // SAFETY: see validate_stations_where_clause.
    if let Some(w) = s.where_clause.as_deref() {
        if !w.trim().is_empty() {
            sql.push_str(&format!(" AND ({w})"));
        }
    }
    // The table's own `id_col`, not the `id` output column (#1446).
    sql.push_str(&format!(
        " ORDER BY dist_m, {} LIMIT 1",
        id_byte_order(&qualified(&table, &id))
    ));

    Ok(BuiltQuery::new(
        sql,
        vec![
            SqlParam::Float(lon),
            SqlParam::Float(lat),
            SqlParam::Float(radius_m),
        ],
    ))
}

// ─── locations inside polygon (area prefilter) ─────────────────────────────

/// Prefilter stations by bbox + exact `ST_Within` (stations-only mode).
/// Returned stations become the area query's station set: the set-based
/// path binds their ids to one statement per observation table
/// ([`build_area_set`]); the fan-out runs one [`build_location`] per station.
/// Fetches at most [`MAX_STATIONS_IN_POLYGON`] rows, one past the coverage
/// cap, so the caller can tell a breach. The `LIMIT` is an integer literal
/// from that constant, never a bind or request data.
pub fn build_stations_in_polygon(
    cfg: &PostgisEngineConfig,
    polygon_wkt: &str,
) -> Result<BuiltQuery, BuildError> {
    if polygon_wkt.trim().is_empty() {
        return Err(BuildError::EmptyPolygonWkt);
    }
    let s = cfg
        .location_source
        .stations()
        .ok_or(BuildError::NoStations)?;
    let id = quote_ident(&s.id_col)?;
    let label = quote_ident(&s.label_col)?;
    let geom = quote_ident(&s.geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let geometry_check = crate::validation::geometry_check(&geom);
    let table = fq_table(&s.table)?;

    let mut props = String::new();
    for col in &s.property_cols {
        props.push_str(", ");
        props.push_str(&quote_ident(col)?);
    }

    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{id}::text AS id, \
         {label} AS label, \
         {coordinates}{props}, {geometry_check} AS mc_geometry_valid \
         FROM {table} \
         WHERE {geom} && ST_GeomFromText($1, 4326) \
         AND ST_Within({geom}, ST_GeomFromText($1, 4326))"
    ));
    // SAFETY: see validate_stations_where_clause.
    if let Some(w) = s.where_clause.as_deref() {
        if !w.trim().is_empty() {
            sql.push_str(&format!(" AND ({w})"));
        }
    }
    // The table's own `id_col`, not the `id` output column (#1446).
    sql.push_str(&format!(
        " ORDER BY {} LIMIT {MAX_STATIONS_IN_POLYGON}",
        qualified(&table, &id)
    ));

    Ok(BuiltQuery::new(
        sql,
        vec![SqlParam::Text(polygon_wkt.to_string())],
    ))
}

// ─── observation queries (shape-aware) ─────────────────────────────────────

/// Which stations one observation statement reads. The single-station and
/// fan-out paths read one (`<fk> = $1`); the set-based area path reads a set
/// (`<fk> = ANY($1)`, #1062), so its rows lead with the station id
/// ([`STATION_ALIAS`]) and come back ordered by station, then time. Apart
/// from that leading column, both select the same columns in the same order,
/// so one row decoder serves every path.
#[derive(Debug, Clone, Copy)]
enum StationSelect<'a> {
    One(&'a str),
    Set(&'a Arc<Vec<String>>),
}

impl StationSelect<'_> {
    /// The `$1` bind: the station id, or the shared id list.
    fn bind(self) -> SqlParam {
        match self {
            StationSelect::One(id) => SqlParam::Text(id.to_string()),
            StationSelect::Set(ids) => SqlParam::SharedTextArray(Arc::clone(ids)),
        }
    }

    /// The leading output column: the station id on a set-based statement,
    /// nothing on a single-station one. `fk` is already quoted.
    fn lead_column(self, fk: &str) -> String {
        match self {
            StationSelect::One(_) => String::new(),
            StationSelect::Set(_) => format!("{fk}::text AS {STATION_ALIAS}, "),
        }
    }

    /// The station predicate on `$1`. `fk` is already quoted.
    fn predicate(self, fk: &str) -> String {
        match self {
            StationSelect::One(_) => format!("{fk} = $1"),
            StationSelect::Set(_) => format!("{fk} = ANY($1)"),
        }
    }

    /// The `ORDER BY` list: quoted `fk` and `time` columns, named through
    /// [`OBS_ALIAS`] (#1446).
    fn order_by(self, fk: &str, time: &str) -> String {
        let time = qualified(OBS_ALIAS, time);
        match self {
            StationSelect::One(_) => time,
            StationSelect::Set(_) => format!("{}, {time}", qualified(OBS_ALIAS, fk)),
        }
    }
}

/// Column index of a row's first observation column (its time): set-based
/// rows lead with the station id (#1062), single-station rows do not.
pub(crate) fn first_observation_column(set_based: bool) -> usize {
    usize::from(set_based)
}

/// Build observation queries for a single station.
///
/// Returns `Vec<BuiltQuery>` because the `per_parameter` shape fans out
/// into one query per requested parameter. For `long` and `wide` shapes
/// the result is a single-element vector.
///
/// `source_keys` are the *engine-internal* source_keys (as resolved in
/// `PostgisEngineConfig::parameters`), not the advertised parameter names.
/// When empty, the caller wants all configured parameters — the builder
/// expands it to every parameter in the mapping.
///
/// `row_limit` is the initial `LIMIT $N` bind on every emitted query
/// (rows, not values). The engine layer picks it per path: area fan-out
/// queries keep [`MAX_OBSERVATION_ROWS`]; sequential single-station paths
/// rewrite the bind to the remaining [`MAX_RESPONSE_VALUES`] budget via
/// [`BuiltQuery::set_row_limit`] before each execution.
pub fn build_location(
    cfg: &PostgisEngineConfig,
    station_id: &str,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<Vec<BuiltQuery>, BuildError> {
    build_observations(
        cfg,
        StationSelect::One(station_id),
        time_range,
        source_keys,
        row_limit,
    )
}

/// Build the set-based area statements (#1062): one per observation table
/// (`long` and `wide` one, `per_parameter` one per requested parameter), each
/// reading every station in `station_ids` (`<fk> = ANY($1)`, the list shared
/// between the statements) over the window. Rows carry the same columns as
/// [`build_location`]'s, led by the station id, and come back ordered by
/// station, then time; `LIMIT $N` is a bind the engine rewrites to the
/// remaining response budget before each statement.
pub fn build_area_set(
    cfg: &PostgisEngineConfig,
    station_ids: &Arc<Vec<String>>,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<Vec<BuiltQuery>, BuildError> {
    build_observations(
        cfg,
        StationSelect::Set(station_ids),
        time_range,
        source_keys,
        row_limit,
    )
}

/// The station map layers' content fingerprint (#1063): per observation table
/// (`long` and `wide` one statement, `per_parameter` one per configured
/// parameter), the rows of the stations in `station_ids` from `since` on, as
/// one row of aggregates. `n` is the row count; every further column, all
/// `bigint`, is a sum of 32-bit hashes: of each row's station, time (and
/// `long` parameter), then one per value column. Integer sums are exact and
/// independent of row order, so the fingerprint moves when a row arrives
/// late, is deleted or has its time, station or value corrected, and holds
/// still otherwise. A swap of two rows' values would not move it.
///
/// The station predicate is the set-based area path's `<fk> = ANY($1)`, so
/// the `(<fk>, <time>)` index the README asks for answers it as one range
/// scan a station. `$2` is the lower time bound; there is no upper one.
pub fn build_frame_fingerprint(
    cfg: &PostgisEngineConfig,
    station_ids: &Arc<Vec<String>>,
    since: DateTime<Utc>,
) -> Result<Vec<BuiltQuery>, BuildError> {
    let keys: Vec<&str> = cfg
        .parameters
        .iter()
        .map(|p| p.source_key.as_str())
        .collect();
    let ids = || SqlParam::SharedTextArray(Arc::clone(station_ids));
    match &cfg.observations {
        ObservationSchema::Long(l) => {
            let param = quote_ident(&l.param_col)?;
            let mut q = fingerprint_query(
                &l.table,
                &l.station_fk_col,
                &l.time_col,
                l.time_col_tz.as_deref(),
                Some(&param),
                &[l.value_col.as_str()],
            )?;
            q.sql.push_str(&format!(" AND {param} = ANY($3)"));
            Ok(vec![BuiltQuery::new(
                q.sql,
                vec![
                    ids(),
                    SqlParam::Timestamp(since),
                    SqlParam::TextArray(keys.iter().map(|k| k.to_string()).collect()),
                ],
            )])
        }
        ObservationSchema::Wide(w) => {
            let mut columns = Vec::with_capacity(keys.len());
            for key in &keys {
                let column = w
                    .columns
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, c)| c.as_str())
                    .ok_or_else(|| BuildError::UnknownParameter((*key).to_string()))?;
                columns.push(column);
            }
            let q = fingerprint_query(
                &w.table,
                &w.station_fk_col,
                &w.time_col,
                w.time_col_tz.as_deref(),
                None,
                &columns,
            )?;
            Ok(vec![BuiltQuery::new(
                q.sql,
                vec![ids(), SqlParam::Timestamp(since)],
            )])
        }
        ObservationSchema::PerParameter(pp) => {
            let mut queries = Vec::with_capacity(keys.len());
            for key in &keys {
                let t = pp
                    .tables
                    .iter()
                    .find(|t| t.parameter == *key)
                    .ok_or_else(|| BuildError::UnknownParameter((*key).to_string()))?;
                let q = fingerprint_query(
                    &t.table,
                    &t.station_fk_col,
                    &t.time_col,
                    t.time_col_tz.as_deref(),
                    None,
                    &[t.value_col.as_str()],
                )?;
                queries.push(
                    BuiltQuery::new(q.sql, vec![ids(), SqlParam::Timestamp(since)])
                        .with_parameter(key.to_string()),
                );
            }
            Ok(queries)
        }
        ObservationSchema::Events(_) => Err(BuildError::NoStations),
    }
}

/// One table's fingerprint statement up to its `WHERE` station and time
/// predicates ([`build_frame_fingerprint`]). `param` is the quoted `long`
/// parameter column, hashed into each row's key.
fn fingerprint_query(
    table: &QualifiedTable,
    station_fk_col: &str,
    time_col: &str,
    time_col_tz: Option<&str>,
    param: Option<&str>,
    value_cols: &[&str],
) -> Result<BuiltQuery, BuildError> {
    let table = fq_table(table)?;
    let fk = quote_ident(station_fk_col)?;
    let time = quote_ident(time_col)?;
    let rhs = time_filter_rhs("$2", time_col_tz);
    let mut row_key =
        format!("hashtext({fk}::text) # hashfloat8(extract(epoch from {time})::double precision)");
    if let Some(param) = param {
        row_key.push_str(&format!(" # hashtext({param}::text)"));
    }
    let mut values = String::new();
    for column in value_cols {
        let column = quote_ident(column)?;
        values.push_str(&format!(", sum(hashfloat8({column}::double precision))"));
    }
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "count(*), sum({row_key}){values} \
         FROM {table} \
         WHERE {fk} = ANY($1) AND {time} >= {rhs}"
    ));
    Ok(BuiltQuery::new(sql, vec![]))
}

fn build_observations(
    cfg: &PostgisEngineConfig,
    stations: StationSelect<'_>,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<Vec<BuiltQuery>, BuildError> {
    let effective: Vec<&str> = if source_keys.is_empty() {
        cfg.parameters
            .iter()
            .map(|p| p.source_key.as_str())
            .collect()
    } else {
        source_keys.to_vec()
    };

    let parameters = &cfg.parameters;
    match &cfg.observations {
        ObservationSchema::Long(l) => {
            let q =
                build_location_long(l, parameters, stations, time_range, &effective, row_limit)?;
            Ok(vec![q])
        }
        ObservationSchema::Wide(w) => {
            let q =
                build_location_wide(w, parameters, stations, time_range, &effective, row_limit)?;
            Ok(vec![q])
        }
        ObservationSchema::PerParameter(pp) => build_location_per_parameter(
            pp, parameters, stations, time_range, &effective, row_limit,
        ),
        // Events have no stations; the engine layer rejects station-keyed
        // queries before reaching the builder.
        ObservationSchema::Events(_) => Err(BuildError::NoStations),
    }
}

// ─── events (non-station event tables) ─────────────────────────────────────

/// The `ORDER BY` list of the events area, pick and window statements:
/// newest first by the table's time column, ties by its id, both named
/// through [`EVENTS_ALIAS`] (#1446). `time_col` and `id` are quoted.
fn events_newest_first(time_col: &str, id: &str) -> String {
    format!(
        "{} DESC, {}",
        qualified(EVENTS_ALIAS, time_col),
        qualified(EVENTS_ALIAS, id)
    )
}

/// Events-shape area query (#113): one statement fetching every event inside
/// the polygon × time window. Each returned row is one event —
/// `(time, lon, lat, <one column per requested source_key>)` — so
/// `values_per_row` is the requested-column count for the response budget.
/// `ORDER BY time DESC, <id>` keeps results deterministic (newest first, id
/// tiebreak on equal timestamps; [`events_newest_first`]); `LIMIT $4` is the
/// budget in rows.
///
/// The `::double precision` cast on every parameter column also normalises
/// `numeric`-typed columns (e.g. a `numeric(3,1)` accuracy radius) to `f64`
/// at the SQL layer. A value a parameter's [`ValueFilter`] rejects is NULL
/// (#1210); the filters' binds follow the `LIMIT`'s.
pub fn build_events_area(
    shape: &EventsShape,
    parameters: &[ValidatedParameter],
    polygon_wkt: &str,
    time_range: (DateTime<Utc>, DateTime<Utc>),
    source_keys: &[&str],
    row_limit: usize,
) -> Result<BuiltQuery, BuildError> {
    if polygon_wkt.trim().is_empty() {
        return Err(BuildError::EmptyPolygonWkt);
    }
    let table = fq_table(&shape.table)?;
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let geometry_check = crate::validation::geometry_check(&geom);
    let id = quote_ident(&shape.id_col)?;
    let time_select = time_select_expr(&time_col, shape.time_col_tz.as_deref());
    let tz = shape.time_col_tz.as_deref();
    let mut params = vec![
        SqlParam::Timestamp(time_range.0),
        SqlParam::Timestamp(time_range.1),
        SqlParam::Text(polygon_wkt.to_string()),
        SqlParam::Int(row_limit as i64),
    ];

    let mut projection = format!("{time_select} AS time, {coordinates}");
    for key in source_keys {
        // source_key == column name == row alias (identifier-validated at
        // config load and at engine resolve).
        let col = quote_ident(key)?;
        let value = filtered_value(&col, value_filter(parameters, key), &mut params);
        projection.push_str(&format!(", {value} AS {col}"));
    }

    projection.push_str(&format!(", {geometry_check} AS mc_geometry_valid"));
    let rhs_lo = time_filter_rhs("$1", tz);
    let rhs_hi = time_filter_rhs("$2", tz);
    let order = events_newest_first(&time_col, &id);
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{projection} \
         FROM {table} AS {EVENTS_ALIAS} \
         WHERE {time_col} >= {rhs_lo} AND {time_col} <= {rhs_hi} \
         AND {geom} && ST_GeomFromText($3, 4326) \
         AND ST_Intersects({geom}, ST_GeomFromText($3, 4326)) \
         ORDER BY {order} LIMIT $4"
    ));
    Ok(BuiltQuery::new(sql, params).with_row_limit(3, source_keys.len().max(1)))
}

/// Events-shape pick for WMS GetFeatureInfo on the lightning layer (#1100):
/// the events of the map's half-open window `(start, end]`, the window
/// [`build_events_window`] draws a frame from, inside one pixel's footprint
/// (`footprint_wkt`, a bind). Each row is one event: `time`, its
/// coordinates, its id as text (`mc_id`), one cast column per requested
/// source key (value filters applied, #1210; their binds follow the
/// `LIMIT`'s), the declared attribute columns as `mc_cloud_indicator` /
/// `mc_peak_current` (own aliases, so a parameter reading the same column
/// does not collide), and `mc_matched`, every event in the footprint,
/// counted before `LIMIT $4` keeps the newest.
pub fn build_events_pick(
    shape: &EventsShape,
    parameters: &[ValidatedParameter],
    footprint_wkt: &str,
    time_range: (DateTime<Utc>, DateTime<Utc>),
    source_keys: &[&str],
    row_limit: usize,
) -> Result<BuiltQuery, BuildError> {
    if footprint_wkt.trim().is_empty() {
        return Err(BuildError::EmptyPolygonWkt);
    }
    let table = fq_table(&shape.table)?;
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let geometry_check = crate::validation::geometry_check(&geom);
    let id = quote_ident(&shape.id_col)?;
    let tz = shape.time_col_tz.as_deref();
    let mut params = vec![
        SqlParam::Timestamp(time_range.0),
        SqlParam::Timestamp(time_range.1),
        SqlParam::Text(footprint_wkt.to_string()),
        SqlParam::Int(row_limit as i64),
    ];

    let mut projection = event_projection(shape, parameters, source_keys, &mut params)?;
    projection.push_str(&format!(
        ", count(*) OVER () AS mc_matched, {geometry_check} AS mc_geometry_valid"
    ));
    let rhs_lo = time_filter_rhs("$1", tz);
    let rhs_hi = time_filter_rhs("$2", tz);
    let order = events_newest_first(&time_col, &id);
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{projection} \
         FROM {table} AS {EVENTS_ALIAS} \
         WHERE {time_col} > {rhs_lo} AND {time_col} <= {rhs_hi} \
         AND {geom} && ST_GeomFromText($3, 4326) \
         AND ST_Intersects({geom}, ST_GeomFromText($3, 4326)) \
         ORDER BY {order} LIMIT $4"
    ));
    Ok(BuiltQuery::new(sql, params))
}

/// The columns one event row is read from (#1100, #503), shared by the
/// GetFeatureInfo pick and the Features statements so the event decoder
/// reads one layout: `time` as `timestamptz`, its coordinates, its id as
/// text (`mc_id`), one cast column per requested source key (value filters
/// applied, #1210, their binds appended to `params`), and the declared
/// attribute columns as `mc_cloud_indicator` / `mc_peak_current` (own
/// aliases, so a parameter reading the same column does not collide). The
/// caller appends anything else and the geometry check, last.
fn event_projection(
    shape: &EventsShape,
    parameters: &[ValidatedParameter],
    source_keys: &[&str],
    params: &mut Vec<SqlParam>,
) -> Result<String, BuildError> {
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let id = quote_ident(&shape.id_col)?;
    let time_select = time_select_expr(&time_col, shape.time_col_tz.as_deref());
    let mut projection = format!("{time_select} AS time, {coordinates}, {id}::text AS mc_id");
    for key in source_keys {
        let col = quote_ident(key)?;
        let value = filtered_value(&col, value_filter(parameters, key), params);
        projection.push_str(&format!(", {value} AS {col}"));
    }
    for (col, alias) in [
        (&shape.cloud_indicator_col, "mc_cloud_indicator"),
        (&shape.peak_current_col, "mc_peak_current"),
    ] {
        if let Some(name) = col {
            projection.push_str(&format!(
                ", {}::double precision AS {alias}",
                quote_ident(name)?
            ));
        }
    }
    Ok(projection)
}

/// Most events one Features page of an events collection reads (#503). The
/// Features API caps `limit` at 1 000; this bounds any other caller.
pub const MAX_EVENTS_PAGE: usize = 10_000;

/// What an events Features request selects (#503): the time bounds, both
/// ends included and `None` open; a CRS84 `[west, south, east, north]` box,
/// edges included, where `west > east` crosses the antimeridian; and the
/// event key `(time, id as text)` a page starts after, in the page order
/// `time DESC, id DESC`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EventsSelection<'a> {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub bbox: Option<[f64; 4]>,
    pub after: Option<(DateTime<Utc>, &'a str)>,
}

/// Append `value` to `params` and return its placeholder.
fn push_bind(params: &mut Vec<SqlParam>, value: SqlParam) -> String {
    params.push(value);
    format!("${}", params.len())
}

/// The `WHERE` clause of `selection` (empty for no condition), its binds
/// appended to `params`. Every predicate compares the bare column, the
/// bind converted ([`time_filter_rhs`]), so the time and GiST indexes stay
/// usable. The bbox is `&&` against `ST_MakeEnvelope` (edges included, as
/// Features' `bbox` is), split in two at ±180 when it crosses the
/// antimeridian. The page start is a keyset predicate on `(time, id)`: the
/// time bound alone is an index range, the `OR` resolves ties on one time.
fn events_where(
    shape: &EventsShape,
    selection: &EventsSelection<'_>,
    params: &mut Vec<SqlParam>,
) -> Result<String, BuildError> {
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let id = quote_ident(&shape.id_col)?;
    let tz = shape.time_col_tz.as_deref();
    let mut conditions = Vec::new();
    if let Some(start) = selection.start {
        let bind = push_bind(params, SqlParam::Timestamp(start));
        conditions.push(format!("{time_col} >= {}", time_filter_rhs(&bind, tz)));
    }
    if let Some(end) = selection.end {
        let bind = push_bind(params, SqlParam::Timestamp(end));
        conditions.push(format!("{time_col} <= {}", time_filter_rhs(&bind, tz)));
    }
    if let Some([west, south, east, north]) = selection.bbox {
        let crosses = west > east;
        let w = push_bind(params, SqlParam::Float(west));
        let s = push_bind(params, SqlParam::Float(south));
        let e = push_bind(params, SqlParam::Float(east));
        let n = push_bind(params, SqlParam::Float(north));
        conditions.push(if crosses {
            format!(
                "({geom} && ST_MakeEnvelope({w}, {s}, 180, {n}, 4326) \
                 OR {geom} && ST_MakeEnvelope(-180, {s}, {e}, {n}, 4326))"
            )
        } else {
            format!("{geom} && ST_MakeEnvelope({w}, {s}, {e}, {n}, 4326)")
        });
    }
    if let Some((time, key)) = selection.after {
        let bind = push_bind(params, SqlParam::Timestamp(time));
        let time = time_filter_rhs(&bind, tz);
        let key = push_bind(params, SqlParam::Text(key.to_string()));
        conditions.push(format!(
            "{time_col} <= {time} AND ({time_col} < {time} OR {} < {key})",
            id_byte_order(&id)
        ));
    }
    Ok(if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    })
}

/// An id as the Features event statements order and compare it (#503) and a
/// position breaks a tie by it: as text in byte order, whatever the column's
/// type or collation. A cursor carries it as text and every page orders it
/// the same way, and the order is the one Rust gives the decoded `String`s.
fn id_byte_order(id: &str) -> String {
    format!("{id}::text COLLATE \"C\"")
}

/// One Features page of an events collection (#503): the events of
/// `selection`, newest first, ties on one time by id, at most `row_limit`
/// rows (`LIMIT $N`, the last bind; the caller asks one more than the page
/// to know whether another follows). Rows are [`event_projection`]'s
/// layout, the geometry check last. The table is aliased, and the order
/// names its columns through the alias ([`EVENTS_ALIAS`]): a bare name
/// matching the `time` output column would order by the converted output
/// expression of a naive column, which no index provides.
pub fn build_events_features(
    shape: &EventsShape,
    parameters: &[ValidatedParameter],
    selection: &EventsSelection<'_>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<BuiltQuery, BuildError> {
    let table = fq_table(&shape.table)?;
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let geometry_check = crate::validation::geometry_check(&geom);
    let id = quote_ident(&shape.id_col)?;
    let mut params = Vec::new();
    let filter = events_where(shape, selection, &mut params)?;
    let projection = event_projection(shape, parameters, source_keys, &mut params)?;
    let limit = push_bind(&mut params, SqlParam::Int(row_limit as i64));
    let time = qualified(EVENTS_ALIAS, &time_col);
    let order = id_byte_order(&qualified(EVENTS_ALIAS, &id));
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{projection}, {geometry_check} AS mc_geometry_valid \
         FROM {table} AS {EVENTS_ALIAS}{filter} \
         ORDER BY {time} DESC, {order} DESC LIMIT {limit}"
    ));
    let limit_idx = params.len() - 1;
    Ok(BuiltQuery::new(sql, params).with_row_limit(limit_idx, source_keys.len().max(1)))
}

/// How `/items/{featureId}` compares an event key's id (#503).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventIdMatch {
    /// The bare column against `$2`, which PostgreSQL types as the column:
    /// with the time, an equality on the whole `(time, id)` key, which its
    /// primary-key index answers. The caller binds `$2` in that type.
    Column,
    /// The id as text, for a column type the caller cannot bind: the time
    /// equality is the index condition, the id a filter over the events at
    /// that instant.
    Text,
}

/// The event of key `(time, id)` (#503), for `/items/{featureId}`: an
/// equality on the time column and on the id ([`EventIdMatch`]), `$1` and
/// `$2`, the id bound as text until the caller rebinds it. At most one row,
/// in [`event_projection`]'s layout, the geometry check last.
pub fn build_events_feature(
    shape: &EventsShape,
    parameters: &[ValidatedParameter],
    source_keys: &[&str],
    (time, key): (DateTime<Utc>, &str),
    id_match: EventIdMatch,
) -> Result<BuiltQuery, BuildError> {
    let table = fq_table(&shape.table)?;
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let geometry_check = crate::validation::geometry_check(&geom);
    let id = quote_ident(&shape.id_col)?;
    let tz = shape.time_col_tz.as_deref();
    let mut params = Vec::new();
    let time = time_filter_rhs(&push_bind(&mut params, SqlParam::Timestamp(time)), tz);
    let key = push_bind(&mut params, SqlParam::Text(key.to_string()));
    let projection = event_projection(shape, parameters, source_keys, &mut params)?;
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{projection}, {geometry_check} AS mc_geometry_valid \
         FROM {table} \
         WHERE {time_col} = {time} AND {} = {key} LIMIT 1",
        match id_match {
            EventIdMatch::Column => id,
            EventIdMatch::Text => id_byte_order(&id),
        }
    ));
    Ok(BuiltQuery::new(sql, params))
}

/// Whether an events window selects the optional per-event attribute columns
/// (#616). Only the `EventSource` join reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowAttrs {
    Include,
    Omit,
}

/// Events-shape strike fetch for the map layer (#504): every event in the
/// half-open window `(start, end]` across the WHOLE table extent — the map
/// path caches one window per timestep and filters per tile in memory, so
/// there is no spatial predicate here. `ORDER BY time DESC, id` so a
/// truncated fetch keeps the NEWEST strikes (the map-relevant ones); the
/// caller reverses to ascending for paint order.
///
/// `attrs` decides whether the optional per-event attribute columns are
/// selected. The two callers want opposite things from the same window: the
/// map splat needs only time + coords (`Omit`), while the `EventSource` join
/// needs the attributes (`Include`). Sharing the builder without the switch
/// would make the per-frame map query pay for three columns it never reads.
pub fn build_events_window(
    shape: &EventsShape,
    time_range: (DateTime<Utc>, DateTime<Utc>),
    row_limit: usize,
    attrs: WindowAttrs,
) -> Result<BuiltQuery, BuildError> {
    let table = fq_table(&shape.table)?;
    let time_col = quote_ident(&shape.time_col)?;
    let geom = quote_ident(&shape.geom_col)?;
    let coordinates = crate::validation::coordinates(&geom);
    let geometry_check = crate::validation::geometry_check(&geom);
    let id = quote_ident(&shape.id_col)?;
    let time_select = time_select_expr(&time_col, shape.time_col_tz.as_deref());
    let tz = shape.time_col_tz.as_deref();

    let rhs_lo = time_filter_rhs("$1", tz);
    let rhs_hi = time_filter_rhs("$2", tz);
    // Optional attribute columns (#616). Aliased to fixed names so the
    // decoder never has to know the operator's column naming; every
    // identifier goes through quote_ident (Critical Rule 8).
    //
    // Cast to `double precision` for the same reason the EDR parameter path
    // does: these columns are `smallint` in one deployment and `numeric` or
    // `real` in the next. Without the cast a typed decode of the wrong width
    // returns None, and "this network doesn't report polarity" is exactly the
    // answer a misconfiguration would forge. One numeric type in, one decode.
    let mut attr_cols = String::new();
    if attrs == WindowAttrs::Include {
        for (col, alias) in [
            (&shape.cloud_indicator_col, "cloud_indicator"),
            (&shape.peak_current_col, "peak_current"),
        ] {
            if let Some(name) = col {
                attr_cols.push_str(&format!(
                    ", {}::double precision AS {alias}",
                    quote_ident(name)?
                ));
            }
        }
    }
    let order = events_newest_first(&time_col, &id);
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{time_select} AS time, {coordinates}{attr_cols}, {geometry_check} AS mc_geometry_valid \
         FROM {table} AS {EVENTS_ALIAS} \
         WHERE {time_col} > {rhs_lo} AND {time_col} <= {rhs_hi} \
         ORDER BY {order} LIMIT $3"
    ));
    let params = vec![
        SqlParam::Timestamp(time_range.0),
        SqlParam::Timestamp(time_range.1),
        SqlParam::Int(row_limit as i64),
    ];
    Ok(BuiltQuery::new(sql, params).with_row_limit(2, 1))
}

fn build_location_long(
    shape: &LongShape,
    parameters: &[ValidatedParameter],
    stations: StationSelect<'_>,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<BuiltQuery, BuildError> {
    let table = fq_table(&shape.table)?;
    let station_fk = quote_ident(&shape.station_fk_col)?;
    let time_col = quote_ident(&shape.time_col)?;
    let param_col = quote_ident(&shape.param_col)?;
    let value_col = quote_ident(&shape.value_col)?;
    let time_select = time_select_expr(&time_col, shape.time_col_tz.as_deref());
    let tz = shape.time_col_tz.as_deref();
    let lead = stations.lead_column(&station_fk);
    let station_pred = stations.predicate(&station_fk);

    let mut params: Vec<SqlParam> = vec![stations.bind()];
    let mut conditions = String::new();
    if let Some((t0, t1)) = time_range {
        let rhs_lo = time_filter_rhs("$2", tz);
        let rhs_hi = time_filter_rhs("$3", tz);
        conditions.push_str(&format!(
            " AND {time_col} >= {rhs_lo} AND {time_col} <= {rhs_hi}"
        ));
        params.push(SqlParam::Timestamp(t0));
        params.push(SqlParam::Timestamp(t1));
    }

    conditions.push_str(&format!(" AND {param_col} = ANY(${})", params.len() + 1));
    params.push(SqlParam::TextArray(
        source_keys.iter().map(|s| s.to_string()).collect(),
    ));
    // The value filters' binds follow the WHERE clause's (#1210).
    let value = long_value(&param_col, &value_col, parameters, source_keys, &mut params);

    let order = stations.order_by(&station_fk, &time_col);
    params.push(SqlParam::Int(row_limit as i64));
    let limit_idx = params.len() - 1;
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{lead}{time_select} AS time, \
         {param_col} AS parameter, \
         {value} AS value \
         FROM {table} AS {OBS_ALIAS} \
         WHERE {station_pred}{conditions} ORDER BY {order} LIMIT ${}",
        limit_idx + 1
    ));

    Ok(BuiltQuery::new(sql, params).with_row_limit(limit_idx, 1))
}

fn build_location_wide(
    shape: &WideShape,
    parameters: &[ValidatedParameter],
    stations: StationSelect<'_>,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<BuiltQuery, BuildError> {
    let table = fq_table(&shape.table)?;
    let station_fk = quote_ident(&shape.station_fk_col)?;
    let time_col = quote_ident(&shape.time_col)?;
    let time_select = time_select_expr(&time_col, shape.time_col_tz.as_deref());
    let tz = shape.time_col_tz.as_deref();
    let lead = stations.lead_column(&station_fk);
    let station_pred = stations.predicate(&station_fk);

    let mut params: Vec<SqlParam> = vec![stations.bind()];
    let mut conditions = String::new();
    if let Some((t0, t1)) = time_range {
        let rhs_lo = time_filter_rhs("$2", tz);
        let rhs_hi = time_filter_rhs("$3", tz);
        conditions.push_str(&format!(
            " AND {time_col} >= {rhs_lo} AND {time_col} <= {rhs_hi}"
        ));
        params.push(SqlParam::Timestamp(t0));
        params.push(SqlParam::Timestamp(t1));
    }

    // Build the projection list from source_keys by looking up columns; the
    // value filters' binds follow the WHERE clause's (#1210).
    let mut projection = format!("{lead}{time_select} AS time");
    for key in source_keys {
        let column = shape
            .columns
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, c)| c.as_str())
            .ok_or_else(|| BuildError::UnknownParameter((*key).to_string()))?;
        let col_quoted = quote_ident(column)?;
        let alias = quote_ident(key)?;
        let value = filtered_value(&col_quoted, value_filter(parameters, key), &mut params);
        projection.push_str(&format!(", {value} AS {alias}"));
    }

    let order = stations.order_by(&station_fk, &time_col);
    params.push(SqlParam::Int(row_limit as i64));
    let limit_idx = params.len() - 1;
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{projection} \
         FROM {table} AS {OBS_ALIAS} \
         WHERE {station_pred}{conditions} ORDER BY {order} LIMIT ${}",
        limit_idx + 1
    ));

    // One wide row carries a value per selected column — weigh it so
    // against the response budget.
    Ok(BuiltQuery::new(sql, params).with_row_limit(limit_idx, source_keys.len().max(1)))
}

fn build_location_per_parameter(
    shape: &PerParameterShape,
    parameters: &[ValidatedParameter],
    stations: StationSelect<'_>,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
    row_limit: usize,
) -> Result<Vec<BuiltQuery>, BuildError> {
    let mut queries = Vec::with_capacity(source_keys.len());

    for key in source_keys {
        let table = shape
            .tables
            .iter()
            .find(|t| t.parameter == *key)
            .ok_or_else(|| BuildError::UnknownParameter((*key).to_string()))?;

        let table_fq = fq_table(&table.table)?;
        let station_fk = quote_ident(&table.station_fk_col)?;
        let time_col = quote_ident(&table.time_col)?;
        let value_col = quote_ident(&table.value_col)?;
        let time_select = time_select_expr(&time_col, table.time_col_tz.as_deref());
        let tz = table.time_col_tz.as_deref();
        let lead = stations.lead_column(&station_fk);
        let station_pred = stations.predicate(&station_fk);

        let mut params: Vec<SqlParam> = vec![stations.bind()];
        let mut conditions = String::new();
        if let Some((t0, t1)) = time_range {
            let rhs_lo = time_filter_rhs("$2", tz);
            let rhs_hi = time_filter_rhs("$3", tz);
            conditions.push_str(&format!(
                " AND {time_col} >= {rhs_lo} AND {time_col} <= {rhs_hi}"
            ));
            params.push(SqlParam::Timestamp(t0));
            params.push(SqlParam::Timestamp(t1));
        }
        // The value filter's binds follow the WHERE clause's (#1210).
        let value = filtered_value(&value_col, value_filter(parameters, key), &mut params);
        let order = stations.order_by(&station_fk, &time_col);
        params.push(SqlParam::Int(row_limit as i64));
        let limit_idx = params.len() - 1;
        let mut sql = String::from("SELECT ");
        sql.push_str(&format!(
            "{lead}{time_select} AS time, \
             {value} AS value \
             FROM {table_fq} AS {OBS_ALIAS} \
             WHERE {station_pred}{conditions} ORDER BY {order} LIMIT ${}",
            limit_idx + 1
        ));
        queries.push(
            BuiltQuery::new(sql, params)
                .with_parameter(key.to_string())
                .with_row_limit(limit_idx, 1),
        );
    }

    Ok(queries)
}

// ─── value filters (#1210) ─────────────────────────────────────────────────

/// The value filter of the parameter mapped to `source_key`, unless it is
/// empty. The first parameter with that key, the one its coverage range is
/// named after.
fn value_filter<'a>(
    parameters: &'a [ValidatedParameter],
    source_key: &str,
) -> Option<&'a ValueFilter> {
    parameters
        .iter()
        .find(|p| p.source_key == source_key)
        .map(|p| &p.filter)
        .filter(|f| !f.is_empty())
}

/// The test a non-empty `filter` puts to `value`, a `double precision`
/// expression: inside the range, both ends included, and none of the missing
/// values (`<> ALL`). Every bound and the sentinel array are binds appended
/// to `params`. NULL fails it, so a NULL stays NULL, and so does NaN against
/// a range: PostgreSQL orders NaN above every number.
fn observation_test(value: &str, filter: &ValueFilter, params: &mut Vec<SqlParam>) -> String {
    let mut test = String::new();
    if let Some((min, max)) = filter.range {
        params.push(SqlParam::Float(min));
        params.push(SqlParam::Float(max));
        let max_bind = params.len();
        test.push_str(&format!(
            "{value} >= ${} AND {value} <= ${max_bind}",
            max_bind - 1
        ));
    }
    if !filter.missing.is_empty() {
        params.push(SqlParam::FloatArray(filter.missing.clone()));
        let and = if test.is_empty() { "" } else { " AND " };
        test.push_str(&format!("{and}{value} <> ALL(${})", params.len()));
    }
    test
}

/// `column` (quoted) as `double precision`, NULL where `filter` rejects it:
/// a series keeps the row's time with a null, as for a NULL value, and every
/// latest-value read passes over it. Without a filter the plain cast, so the
/// statement is the one it was before #1210.
fn filtered_value(
    column: &str,
    filter: Option<&ValueFilter>,
    params: &mut Vec<SqlParam>,
) -> String {
    let value = format!("{column}::double precision");
    match filter {
        None => value,
        Some(filter) => {
            let test = observation_test(&value, filter, params);
            format!("CASE WHEN {test} THEN {value} END")
        }
    }
}

/// `long`: one value column holds every parameter, so each requested key
/// with a filter gets a branch on the parameter column
/// (`WHEN <param> = $k THEN CASE WHEN <test> THEN <value> END`), and every
/// other key keeps its value. `param_col` and `value_col` are quoted.
fn long_value(
    param_col: &str,
    value_col: &str,
    parameters: &[ValidatedParameter],
    source_keys: &[&str],
    params: &mut Vec<SqlParam>,
) -> String {
    let value = format!("{value_col}::double precision");
    let mut branches = String::new();
    for key in source_keys {
        let Some(filter) = value_filter(parameters, key) else {
            continue;
        };
        params.push(SqlParam::Text((*key).to_string()));
        let key_bind = params.len();
        let test = observation_test(&value, filter, params);
        branches.push_str(&format!(
            " WHEN {param_col} = ${key_bind} THEN CASE WHEN {test} THEN {value} END"
        ));
    }
    if branches.is_empty() {
        value
    } else {
        format!("CASE{branches} ELSE {value} END")
    }
}

// ─── temporal extent ───────────────────────────────────────────────────────

/// The advertised temporal extent's read: `MIN` and `MAX` of the time column
/// as `timestamptz`, named `lo` and `hi`, over the single observation table,
/// the first `per_parameter` table or the events table.
///
/// With `not_after`, only rows at or before it count (#1139). The metadata
/// refresh reads without a bound first, and again bounded at its own `now`
/// when that `hi` lies after it, so the extent ends at the latest row the
/// bound admits.
///
/// Both reads leave the column bare, so PostgreSQL can answer each aggregate
/// from a btree index led by the time column instead of a scan. A naive
/// `time_col_tz` column converts the aggregate's result, not every row:
/// `(MAX(col) AT TIME ZONE tz)`. The two agree because the conversion never
/// reorders the local times real instants produce. The bound compares the
/// column against the converted bind ([`time_filter_rhs`]) in the column's
/// own local time, so in a zone's repeated autumn hour it admits rows that
/// read back up to an hour after `not_after`.
///
/// `None` for a `per_parameter` mapping without tables, which config
/// validation rejects.
pub fn build_temporal_extent(
    cfg: &PostgisEngineConfig,
    not_after: Option<DateTime<Utc>>,
) -> Result<Option<BuiltQuery>, BuildError> {
    let (table, time_col, tz) = match &cfg.observations {
        ObservationSchema::Long(l) => (&l.table, l.time_col.as_str(), l.time_col_tz.as_deref()),
        ObservationSchema::Wide(w) => (&w.table, w.time_col.as_str(), w.time_col_tz.as_deref()),
        ObservationSchema::PerParameter(pp) => {
            let Some(first) = pp.tables.first() else {
                return Ok(None);
            };
            (
                &first.table,
                first.time_col.as_str(),
                first.time_col_tz.as_deref(),
            )
        }
        // MIN/MAX over the event time column: index-only on any table with
        // a leading-time btree, the documented deployment shape.
        ObservationSchema::Events(ev) => {
            (&ev.table, ev.time_col.as_str(), ev.time_col_tz.as_deref())
        }
    };
    let table_fq = fq_table(table)?;
    let time = quote_ident(time_col)?;
    // The aggregate over the bare column, converted afterwards.
    let lo = time_select_expr(&format!("MIN({time})"), tz);
    let hi = time_select_expr(&format!("MAX({time})"), tz);
    let mut params = Vec::new();
    // SELECT kept in a plain literal; the format! templates below interpolate
    // only already-quoted identifiers and contain no flagged SQL verb.
    let mut sql = String::from("SELECT ");
    sql.push_str(&format!(
        "{lo}::timestamptz AS lo, {hi}::timestamptz AS hi FROM {table_fq}"
    ));
    if let Some(bound) = not_after {
        let rhs = time_filter_rhs("$1", tz);
        sql.push_str(&format!(" WHERE {time} <= {rhs}"));
        params.push(SqlParam::Timestamp(bound));
    }
    Ok(Some(BuiltQuery::new(sql, params)))
}

// ─── helpers ───────────────────────────────────────────────────────────────

fn fq_table(t: &QualifiedTable) -> Result<String, BuildError> {
    Ok(format!(
        "{}.{}",
        quote_ident(&t.schema)?,
        quote_ident(&t.table)?
    ))
}

/// Expression used in SELECT list to emit a `timestamptz`-typed value
/// regardless of the underlying column type.
///
/// - `timestamptz` column (tz=None): returns the column unchanged
/// - `timestamp without time zone` (tz=Some("UTC")): `col AT TIME ZONE 'UTC'`
///   — anchors the naive timestamp to UTC, yielding a timestamptz
fn time_select_expr(time_col: &str, tz: Option<&str>) -> String {
    match tz {
        None => time_col.to_string(),
        Some(tz) => format!("({time_col} AT TIME ZONE '{}')", escape_sql_literal(tz)),
    }
}

/// Wrap a bind placeholder for use against a `time_col` in a WHERE clause.
///
/// - `timestamptz` column (tz=None): returns the bind placeholder unchanged;
///   `DateTime<Utc>` ⇄ timestamptz pairs up cleanly.
/// - `timestamp without time zone` (tz=Some("UTC")): wraps as
///   `($N AT TIME ZONE '<tz>')`. The bind stays `DateTime<Utc>` (timestamptz);
///   Postgres converts it to `timestamp` at query time, so comparisons are
///   `timestamp >= timestamp` and the underlying btree/BRIN index on the
///   column is preserved (wrapping the column instead would disable it).
fn time_filter_rhs(bind: &str, tz: Option<&str>) -> String {
    match tz {
        None => bind.to_string(),
        Some(tz) => format!("({bind} AT TIME ZONE '{}')", escape_sql_literal(tz)),
    }
}

/// Escape a single-quoted SQL literal value. Only used for timezone
/// strings (which have already passed an IANA-like regex at config load);
/// values never come from user requests.
fn escape_sql_literal(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ValidatedParameter;
    use crate::schema::{
        LocationSource, LongShape, ObservationSchema, PerParameterShape, PerParameterTable,
        QualifiedTable, StationsMapping, WideShape,
    };
    use chrono::TimeZone;

    fn t(y: i32, mo: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, 0, 0).unwrap()
    }

    // Test helpers build [`PostgisEngineConfig`] directly instead of going
    // through `resolve()` — that path (env var resolution, MC_ALLOW_INLINE
    // opt-in, parameter cross-refs) is exercised in `config::tests` with
    // an `EnvGuard` serialization mutex. Avoiding env-var mutation here
    // prevents a race with config::tests when cargo runs tests in
    // parallel within one binary.

    fn public(t_name: &str) -> QualifiedTable {
        QualifiedTable {
            schema: "public".into(),
            table: t_name.into(),
        }
    }

    fn param(
        name: &str,
        label: &str,
        unit: &str,
        observed: &str,
        source: &str,
    ) -> ValidatedParameter {
        ValidatedParameter {
            name: name.into(),
            label: label.into(),
            unit: unit.into(),
            observed_property: observed.into(),
            source_key: source.into(),
            filter: Default::default(),
        }
    }

    fn mk_cfg(
        stations: StationsMapping,
        observations: ObservationSchema,
        parameters: Vec<ValidatedParameter>,
    ) -> PostgisEngineConfig {
        PostgisEngineConfig {
            dsn: "postgres://test@localhost/x".into(),
            dsn_was_literal: false,
            pool_size: 4,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: LocationSource::Stations(stations),
            observations,
            parameters,
            locations_window: None,
            events_default_window: None,
            events_extent_bbox: None,
            station_map: Default::default(),
        }
    }

    /// A config with no stations table (`LocationSource::Observations`, mode A).
    fn mk_cfg_obs_only(observations: ObservationSchema) -> PostgisEngineConfig {
        PostgisEngineConfig {
            dsn: "postgres://test@localhost/x".into(),
            dsn_was_literal: false,
            pool_size: 4,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: LocationSource::Observations,
            observations,
            parameters: vec![param("t2m", "t", "°C", "t2m", "t2m")],
            locations_window: None,
            events_default_window: None,
            events_extent_bbox: None,
            station_map: Default::default(),
        }
    }

    fn nexus_per_parameter_cfg() -> PostgisEngineConfig {
        mk_cfg(
            StationsMapping {
                table: public("stations"),
                id_col: "wigos_id".into(),
                label_col: "name".into(),
                geom_col: "the_geom".into(),
                property_cols: vec!["territory".into()],
                where_clause: None,
            },
            ObservationSchema::PerParameter(PerParameterShape {
                tables: vec![
                    PerParameterTable {
                        parameter: "air_temperature".into(),
                        table: public("airtemperature"),
                        station_fk_col: "wigos_id".into(),
                        time_col: "time".into(),
                        time_col_tz: Some("UTC".into()),
                        value_col: "value".into(),
                        geom_col: Some("the_geom".into()),
                    },
                    PerParameterTable {
                        parameter: "wind_speed".into(),
                        table: public("wind_speed"),
                        station_fk_col: "wigos_id".into(),
                        time_col: "time".into(),
                        time_col_tz: Some("UTC".into()),
                        value_col: "value".into(),
                        geom_col: Some("the_geom".into()),
                    },
                ],
            }),
            vec![
                param(
                    "air_temperature",
                    "2 m air temperature",
                    "°C",
                    "air_temperature",
                    "air_temperature",
                ),
                param(
                    "wind_speed",
                    "10 m wind speed",
                    "m/s",
                    "wind_speed",
                    "wind_speed",
                ),
            ],
        )
    }

    fn long_cfg() -> PostgisEngineConfig {
        mk_cfg(
            StationsMapping {
                table: public("stations"),
                id_col: "fmisid".into(),
                label_col: "name".into(),
                geom_col: "geom".into(),
                property_cols: vec![],
                where_clause: Some("active = true".into()),
            },
            ObservationSchema::Long(LongShape {
                table: public("observations"),
                station_fk_col: "fmisid".into(),
                time_col: "obstime".into(),
                time_col_tz: None,
                param_col: "param_name".into(),
                value_col: "value".into(),
                geom_col: None,
            }),
            vec![param("t2m", "temp", "°C", "t2m", "t2m")],
        )
    }

    fn wide_cfg() -> PostgisEngineConfig {
        mk_cfg(
            StationsMapping {
                table: public("stations"),
                id_col: "station_id".into(),
                label_col: "name".into(),
                geom_col: "geom".into(),
                property_cols: vec![],
                where_clause: None,
            },
            ObservationSchema::Wide(WideShape {
                table: public("synop"),
                station_fk_col: "station_id".into(),
                time_col: "valid_time".into(),
                time_col_tz: None,
                geom_col: None,
                columns: vec![
                    ("t2m".into(), "temp_celsius".into()),
                    ("rh".into(), "humidity_pct".into()),
                ],
            }),
            vec![
                param("t2m", "temp", "°C", "t2m", "t2m"),
                param("rh", "rh", "%", "rh", "rh"),
            ],
        )
    }

    #[test]
    fn locations_sql_quotes_identifiers_and_caps_rows() {
        let cfg = nexus_per_parameter_cfg();
        let q = build_locations(&cfg).unwrap();
        assert!(q.params.is_empty());
        assert!(q.sql.contains("\"wigos_id\""));
        assert!(q.sql.contains("\"territory\""));
        assert!(q.sql.contains("ST_Y(\"the_geom\")"));
        assert!(q.sql.contains("FROM \"public\".\"stations\""));
        assert!(q.sql.contains(&format!("LIMIT {}", cfg.max_locations + 1)));
        assert!(!q.sql.contains(" WHERE ")); // no where_clause in this cfg
    }

    /// #1061: every location query fetches `max_locations + 1` rows, so the
    /// row past the cap tells "exactly the cap" from "cut at the cap".
    #[test]
    fn location_queries_fetch_one_row_past_max_locations() {
        let mut cfg = nexus_per_parameter_cfg();
        cfg.max_locations = 3;
        assert_eq!(location_fetch_rows(&cfg), 4);

        let q = build_locations(&cfg).unwrap();
        assert!(
            q.sql
                .ends_with("ORDER BY \"public\".\"stations\".\"wigos_id\" LIMIT 4"),
            "{}",
            q.sql
        );
        assert!(q.params.is_empty());

        let qs =
            build_locations_from_observations(&cfg, Some(t(2026, 6, 15, 0)), t(2026, 6, 15, 12))
                .unwrap();
        assert_eq!(qs.len(), 2);
        for q in &qs {
            assert!(
                q.sql.ends_with("ORDER BY mc_obs.\"wigos_id\" LIMIT 4"),
                "{}",
                q.sql
            );
        }
    }

    #[test]
    fn locations_sql_inlines_where_when_set() {
        let cfg = long_cfg();
        let q = build_locations(&cfg).unwrap();
        assert!(q.sql.contains(" WHERE active = true"));
    }

    #[test]
    fn obs_locations_per_parameter_one_query_per_table() {
        let cfg = nexus_per_parameter_cfg(); // both tables carry geom_col
        let qs = build_locations_from_observations(&cfg, None, t(2026, 6, 15, 12)).unwrap();
        // One standalone query per table — NOT a single UNION (a UNION of N
        // multi-second per-table scans blows a read-only role's statement_timeout).
        assert_eq!(qs.len(), 2);
        for q in &qs {
            assert_eq!(q.params, vec![SqlParam::Timestamp(t(2026, 6, 15, 12))]);
            assert!(q
                .sql
                .starts_with("SELECT DISTINCT ON (mc_obs.\"wigos_id\")"));
            assert!(q.sql.contains("ST_Y(\"the_geom\")"));
            assert!(q.sql.contains("ST_X(\"the_geom\")"));
            assert!(q.sql.contains("WHERE \"the_geom\" IS NOT NULL"));
            assert!(q.sql.contains(&format!("LIMIT {}", cfg.max_locations + 1)));
            assert!(!q.sql.contains("UNION")); // no cross-table union in SQL
                                               // Orphans carry no station metadata columns.
            assert!(!q.sql.contains("\"territory\""));
            assert!(!q.sql.contains("AS label"));
        }
        assert!(qs[0].sql.contains("FROM \"public\".\"airtemperature\""));
        assert!(qs[1].sql.contains("FROM \"public\".\"wind_speed\""));
    }

    #[test]
    fn obs_locations_recent_window_filter() {
        let cfg = nexus_per_parameter_cfg(); // tables are time_col_tz = "UTC"
        let since = t(2026, 6, 15, 0);
        let now = t(2026, 6, 15, 12);
        let qs = build_locations_from_observations(&cfg, Some(since), now).unwrap();
        for q in &qs {
            // Recent-window filter present; the bind (not the column) is wrapped
            // for the naive-UTC column so the index/chunk-pruning stays usable.
            // Rows after now make no station a reporter (#1139).
            assert!(q.sql.contains(
                "AND \"time\" <= ($1 AT TIME ZONE 'UTC') AND \"time\" >= ($2 AT TIME ZONE 'UTC')"
            ));
            assert!(q.sql.contains(&format!(
                "ORDER BY mc_obs.\"wigos_id\" LIMIT {}",
                cfg.max_locations + 1
            )));
            assert_eq!(
                q.params,
                vec![SqlParam::Timestamp(now), SqlParam::Timestamp(since)]
            );
        }
        // None ⇒ full history, still ending at now (#1139).
        let qs_all = build_locations_from_observations(&cfg, None, now).unwrap();
        for q in &qs_all {
            assert!(q.sql.contains(
                "WHERE \"the_geom\" IS NOT NULL AND \"time\" <= ($1 AT TIME ZONE 'UTC') ORDER BY"
            ));
            assert_eq!(q.params, vec![SqlParam::Timestamp(now)]);
        }
    }

    #[test]
    fn obs_locations_recent_window_long_and_wide() {
        let since = t(2026, 6, 15, 0);
        let now = t(2026, 6, 15, 12);
        // Long, naive-UTC column ⇒ bind wrapped with AT TIME ZONE.
        let long = mk_cfg(
            StationsMapping {
                table: public("stations"),
                id_col: "wigos_id".into(),
                label_col: "name".into(),
                geom_col: "the_geom".into(),
                property_cols: vec![],
                where_clause: None,
            },
            ObservationSchema::Long(LongShape {
                table: public("obs"),
                station_fk_col: "wigos_id".into(),
                time_col: "obstime".into(),
                time_col_tz: Some("UTC".into()),
                param_col: "param".into(),
                value_col: "value".into(),
                geom_col: Some("the_geom".into()),
            }),
            vec![param("t2m", "t", "°C", "t2m", "t2m")],
        );
        let ql = build_locations_from_observations(&long, Some(since), now).unwrap();
        assert_eq!(ql.len(), 1);
        assert!(ql[0].sql.contains(
            "AND \"obstime\" <= ($1 AT TIME ZONE 'UTC') AND \"obstime\" >= ($2 AT TIME ZONE 'UTC')"
        ));
        assert_eq!(
            ql[0].params,
            vec![SqlParam::Timestamp(now), SqlParam::Timestamp(since)]
        );

        // Wide, timestamptz column (tz = None) ⇒ bind used bare, no AT TIME ZONE.
        let wide = mk_cfg(
            StationsMapping {
                table: public("stations"),
                id_col: "station_id".into(),
                label_col: "name".into(),
                geom_col: "geom".into(),
                property_cols: vec![],
                where_clause: None,
            },
            ObservationSchema::Wide(WideShape {
                table: public("synop"),
                station_fk_col: "station_id".into(),
                time_col: "valid_time".into(),
                time_col_tz: None,
                geom_col: Some("the_geom".into()),
                columns: vec![("t2m".into(), "temp_celsius".into())],
            }),
            vec![param("t2m", "t", "°C", "t2m", "t2m")],
        );
        let qw = build_locations_from_observations(&wide, Some(since), now).unwrap();
        assert_eq!(qw.len(), 1);
        assert!(qw[0]
            .sql
            .contains("AND \"valid_time\" <= $1 AND \"valid_time\" >= $2"));
        assert!(!qw[0].sql.contains("AT TIME ZONE"));
        assert_eq!(
            qw[0].params,
            vec![SqlParam::Timestamp(now), SqlParam::Timestamp(since)]
        );
    }

    #[test]
    fn obs_locations_per_parameter_inherits_shared_geom_col() {
        // A per_parameter table with NO own geom_col must inherit the shared
        // `observations.geom_col` (the nexus fmi-obs pattern). Exercise the full
        // lowering path (ObservationSchema::from_config) → SQL builder, not a
        // pre-populated shape, so the inheritance is actually under test.
        use ds_core::config::{PostgisObservationTable, PostgisObservationsConfig};
        let raw = PostgisObservationsConfig {
            shape: "per_parameter".into(),
            table: None,
            station_fk_col: Some("wigos_id".into()),
            time_col: Some("time".into()),
            time_col_tz: Some("UTC".into()),
            param_col: None,
            value_col: Some("value".into()),
            geom_col: Some("the_geom".into()), // shared default
            locations_window: None,
            id_col: None,
            cloud_indicator_col: None,
            peak_current_col: None,
            default_datetime: None,
            extent_bbox: None,
            coverage_bbox: None,
            columns: vec![],
            tables: vec![PostgisObservationTable {
                parameter: "t2m".into(),
                table: "public.airtemperature".into(),
                station_fk_col: None,
                time_col: None,
                time_col_tz: None,
                value_col: None,
                geom_col: None, // <-- no own geom; must inherit the default
            }],
        };
        let observations = ObservationSchema::from_config(&raw).unwrap();
        let cfg = mk_cfg_obs_only(observations);
        let qs = build_locations_from_observations(&cfg, None, t(2026, 6, 15, 12)).unwrap();
        assert_eq!(qs.len(), 1);
        assert!(qs[0].sql.contains("ST_Y(\"the_geom\")"));
        assert!(qs[0].sql.contains("WHERE \"the_geom\" IS NOT NULL"));
    }

    #[test]
    fn obs_locations_long_distinct_on_fk_quotes_and_caps() {
        let cfg = mk_cfg(
            StationsMapping {
                table: public("stations"),
                id_col: "wigos_id".into(),
                label_col: "name".into(),
                geom_col: "the_geom".into(),
                property_cols: vec![],
                where_clause: None,
            },
            ObservationSchema::Long(LongShape {
                table: public("obs"),
                station_fk_col: "wigos_id".into(),
                time_col: "time".into(),
                time_col_tz: None,
                param_col: "param".into(),
                value_col: "value".into(),
                geom_col: Some("the_geom".into()),
            }),
            vec![param("t2m", "t", "°C", "t2m", "t2m")],
        );
        let qs = build_locations_from_observations(&cfg, None, t(2026, 6, 15, 12)).unwrap();
        assert_eq!(qs.len(), 1);
        let q = &qs[0];
        assert!(q
            .sql
            .starts_with("SELECT DISTINCT ON (mc_obs.\"wigos_id\")"));
        assert!(q.sql.contains("\"wigos_id\"::text AS id"));
        assert!(q.sql.contains("WHERE \"the_geom\" IS NOT NULL"));
        assert!(q.sql.contains(&format!(
            "ORDER BY mc_obs.\"wigos_id\" LIMIT {}",
            cfg.max_locations + 1
        )));
        assert!(!q.sql.contains(" UNION "));
    }

    #[test]
    fn obs_locations_errors_without_geom() {
        let cfg = long_cfg(); // LongShape.geom_col == None
        let err = build_locations_from_observations(&cfg, None, t(2026, 6, 15, 12)).unwrap_err();
        assert!(matches!(err, BuildError::NoObservationGeom));
    }

    #[test]
    fn station_builders_error_without_stations_table() {
        // A LocationSource::Observations cfg has no stations mapping — the
        // station-only builders must surface NoStations rather than panic.
        let cfg = mk_cfg_obs_only(ObservationSchema::Long(LongShape {
            table: public("obs"),
            station_fk_col: "wigos_id".into(),
            time_col: "time".into(),
            time_col_tz: None,
            param_col: "param".into(),
            value_col: "value".into(),
            geom_col: Some("the_geom".into()),
        }));
        assert!(matches!(
            build_locations(&cfg).unwrap_err(),
            BuildError::NoStations
        ));
        assert!(matches!(
            build_position(&cfg, 24.9, 60.2, 5000.0).unwrap_err(),
            BuildError::NoStations
        ));
        assert!(matches!(
            build_stations_in_polygon(&cfg, "POLYGON((0 0,1 0,1 1,0 1,0 0))").unwrap_err(),
            BuildError::NoStations
        ));
        // ...but the observations-derived builder works in this mode.
        assert!(build_locations_from_observations(&cfg, None, t(2026, 6, 15, 12)).is_ok());
    }

    #[test]
    fn position_binds_lon_lat_radius_and_limits_to_one() {
        let cfg = long_cfg();
        let q = build_position(&cfg, 24.9, 60.2, 5000.0).unwrap();
        assert_eq!(
            q.params,
            vec![
                SqlParam::Float(24.9),
                SqlParam::Float(60.2),
                SqlParam::Float(5000.0),
            ]
        );
        assert!(q.sql.contains("ST_DWithin("));
        assert!(q.sql.contains("ST_MakePoint($1, $2)"));
        assert!(q.sql.contains("$3)"));
        assert!(q.sql.contains("AND (active = true)"));
        // Equally near stations by id in byte order, the in-memory tie-break.
        assert!(
            q.sql.ends_with(
                " ORDER BY dist_m, \"public\".\"stations\".\"fmisid\"::text COLLATE \"C\" LIMIT 1"
            ),
            "{}",
            q.sql
        );
    }

    #[test]
    fn position_rejects_non_positive_radius() {
        let cfg = long_cfg();
        assert!(matches!(
            build_position(&cfg, 0.0, 0.0, 0.0),
            Err(BuildError::InvalidRadius(_))
        ));
        assert!(matches!(
            build_position(&cfg, 0.0, 0.0, -1.0),
            Err(BuildError::InvalidRadius(_))
        ));
    }

    #[test]
    fn stations_in_polygon_binds_wkt_once_and_caps_501() {
        let cfg = nexus_per_parameter_cfg();
        let q = build_stations_in_polygon(&cfg, "POLYGON((0 0,10 0,10 10,0 10,0 0))").unwrap();
        assert_eq!(
            q.params,
            vec![SqlParam::Text("POLYGON((0 0,10 0,10 10,0 10,0 0))".into())]
        );
        // WKT bind is reused (same $1 in bbox prefilter and ST_Within).
        assert_eq!(q.sql.matches("$1").count(), 2);
        assert!(q.sql.contains(&format!("LIMIT {MAX_STATIONS_IN_POLYGON}")));
    }

    #[test]
    fn stations_in_polygon_rejects_empty_wkt() {
        let cfg = nexus_per_parameter_cfg();
        assert!(matches!(
            build_stations_in_polygon(&cfg, "   "),
            Err(BuildError::EmptyPolygonWkt)
        ));
    }

    #[test]
    fn location_long_with_time_range_has_three_binds() {
        let cfg = long_cfg();
        let q = build_location(
            &cfg,
            "1001",
            Some((t(2026, 4, 1, 0), t(2026, 4, 1, 12))),
            &["t2m"],
            MAX_OBSERVATION_ROWS,
        )
        .unwrap();
        assert_eq!(q.len(), 1);
        let q = &q[0];
        assert_eq!(
            q.params,
            vec![
                SqlParam::Text("1001".into()),
                SqlParam::Timestamp(t(2026, 4, 1, 0)),
                SqlParam::Timestamp(t(2026, 4, 1, 12)),
                SqlParam::TextArray(vec!["t2m".into()]),
                SqlParam::Int(MAX_OBSERVATION_ROWS as i64),
            ]
        );
        assert!(q.sql.contains("\"param_name\" = ANY($4)"));
        // The row cap is a bind, not a literal — the engine can rewrite it
        // to the remaining response budget.
        assert!(q.sql.contains("LIMIT $5"));
        assert_eq!(q.limit_param_idx, Some(4));
        assert_eq!(q.row_limit(), Some(MAX_OBSERVATION_ROWS));
        assert_eq!(q.values_per_row, 1);
    }

    #[test]
    fn location_long_without_time_range_drops_time_binds() {
        let cfg = long_cfg();
        let q = build_location(&cfg, "1001", None, &["t2m"], MAX_OBSERVATION_ROWS).unwrap();
        let q = &q[0];
        assert_eq!(
            q.params,
            vec![
                SqlParam::Text("1001".into()),
                SqlParam::TextArray(vec!["t2m".into()]),
                SqlParam::Int(MAX_OBSERVATION_ROWS as i64),
            ]
        );
        assert!(q.sql.contains("\"param_name\" = ANY($2)"));
        assert!(!q.sql.contains(">= $"));
    }

    #[test]
    fn location_wide_projects_only_requested_columns() {
        let cfg = wide_cfg();
        let q = build_location(&cfg, "s1", None, &["t2m"], MAX_OBSERVATION_ROWS).unwrap();
        let q = &q[0];
        assert!(q
            .sql
            .contains("\"temp_celsius\"::double precision AS \"t2m\""));
        assert!(!q.sql.contains("humidity_pct"));
    }

    #[test]
    fn location_wide_weighs_rows_by_selected_column_count() {
        // One wide row carries a value per selected column, so it must
        // charge the response budget accordingly.
        let cfg = wide_cfg();
        let q = build_location(&cfg, "s1", None, &["t2m", "rh"], MAX_OBSERVATION_ROWS).unwrap();
        assert_eq!(q[0].values_per_row, 2);
    }

    #[test]
    fn set_row_limit_rewrites_the_limit_bind_only() {
        let cfg = long_cfg();
        let mut q = build_location(&cfg, "1001", None, &["t2m"], MAX_OBSERVATION_ROWS)
            .unwrap()
            .remove(0);
        let n_params = q.params.len();
        q.set_row_limit(42);
        assert_eq!(q.row_limit(), Some(42));
        assert_eq!(q.params.len(), n_params);
        // Non-limit binds untouched.
        assert_eq!(q.params[0], SqlParam::Text("1001".into()));
    }

    #[test]
    fn location_wide_unknown_parameter_errors() {
        let cfg = wide_cfg();
        let err = build_location(&cfg, "s1", None, &["does_not_exist"], MAX_OBSERVATION_ROWS)
            .unwrap_err();
        assert!(matches!(err, BuildError::UnknownParameter(_)));
    }

    #[test]
    fn location_per_parameter_fans_out_one_query_per_param() {
        let cfg = nexus_per_parameter_cfg();
        let qs = build_location(
            &cfg,
            "0-146-0-1001",
            None,
            &["air_temperature", "wind_speed"],
            MAX_OBSERVATION_ROWS,
        )
        .unwrap();
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].parameter.as_deref(), Some("air_temperature"));
        assert_eq!(qs[1].parameter.as_deref(), Some("wind_speed"));
        assert!(qs[0].sql.contains("FROM \"public\".\"airtemperature\""));
        assert!(qs[1].sql.contains("FROM \"public\".\"wind_speed\""));
    }

    #[test]
    fn location_per_parameter_emits_time_tz_conversion_when_set() {
        // nexus time_col_tz = "UTC" → SELECT list wraps in AT TIME ZONE 'UTC'.
        let cfg = nexus_per_parameter_cfg();
        let qs =
            build_location(&cfg, "s", None, &["air_temperature"], MAX_OBSERVATION_ROWS).unwrap();
        assert!(qs[0].sql.contains("(\"time\" AT TIME ZONE 'UTC') AS time"));
    }

    #[test]
    fn location_long_without_tz_emits_bare_column() {
        let cfg = long_cfg();
        let q = build_location(&cfg, "s", None, &["t2m"], MAX_OBSERVATION_ROWS).unwrap();
        assert!(q[0].sql.contains("\"obstime\" AS time"));
        assert!(!q[0].sql.contains("AT TIME ZONE"));
    }

    #[test]
    fn empty_source_keys_expands_to_all_configured_parameters() {
        let cfg = nexus_per_parameter_cfg();
        let qs = build_location(&cfg, "s", None, &[], MAX_OBSERVATION_ROWS).unwrap();
        assert_eq!(qs.len(), 2); // both air_temperature and wind_speed
    }

    #[test]
    fn per_parameter_unknown_parameter_errors() {
        let cfg = nexus_per_parameter_cfg();
        let err = build_location(&cfg, "s", None, &["not_a_real_param"], MAX_OBSERVATION_ROWS)
            .unwrap_err();
        assert!(matches!(err, BuildError::UnknownParameter(_)));
    }

    // ---- set-based area statements (#1062) ---------------------------------

    fn ids(list: &[&str]) -> Arc<Vec<String>> {
        Arc::new(list.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn area_set_long_binds_the_id_list_and_orders_by_station_then_time() {
        let cfg = long_cfg();
        let stations = ids(&["1001", "1002", "1003"]);
        let qs = build_area_set(
            &cfg,
            &stations,
            Some((t(2026, 4, 1, 6), t(2026, 4, 1, 6))),
            &["t2m"],
            MAX_RESPONSE_VALUES,
        )
        .unwrap();
        assert_eq!(qs.len(), 1, "one statement for the whole station set");
        let q = &qs[0];
        assert!(
            q.sql.starts_with(
                "SELECT \"fmisid\"::text AS mc_station, \"obstime\" AS time, \
                 \"param_name\" AS parameter, \"value\"::double precision AS value \
                 FROM \"public\".\"observations\" AS mc_obs WHERE \"fmisid\" = ANY($1)"
            ),
            "{}",
            q.sql
        );
        assert!(q.sql.contains("\"param_name\" = ANY($4)"));
        assert!(
            q.sql
                .ends_with("ORDER BY mc_obs.\"fmisid\", mc_obs.\"obstime\" LIMIT $5"),
            "{}",
            q.sql
        );
        // The id list is ONE bind, shared, never inlined.
        assert_eq!(q.params[0], SqlParam::SharedTextArray(stations.clone()));
        assert!(!q.sql.contains("1001"));
        assert_eq!(q.params[1], SqlParam::Timestamp(t(2026, 4, 1, 6)));
        assert_eq!(q.params[2], SqlParam::Timestamp(t(2026, 4, 1, 6)));
        assert_eq!(q.params[3], SqlParam::TextArray(vec!["t2m".into()]));
        assert_eq!(q.row_limit(), Some(MAX_RESPONSE_VALUES));
        assert_eq!(q.limit_param_idx, Some(4));
        assert_eq!(q.values_per_row, 1);
    }

    /// The set-based statement is the single-station one with the station id
    /// in front, `= ANY` for `=` and the station leading the order, so one
    /// row decoder reads both (offset by [`first_observation_column`]).
    #[test]
    fn area_set_selects_the_single_station_columns_behind_the_station_id() {
        for cfg in [long_cfg(), wide_cfg(), nexus_per_parameter_cfg()] {
            let keys: Vec<&str> = cfg
                .parameters
                .iter()
                .map(|p| p.source_key.as_str())
                .collect();
            let window = Some((t(2026, 4, 1, 0), t(2026, 4, 1, 12)));
            let one = build_location(&cfg, "s1", window, &keys, 7).unwrap();
            let set = build_area_set(&cfg, &ids(&["s1", "s2"]), window, &keys, 7).unwrap();
            assert_eq!(one.len(), set.len());
            for (o, s) in one.iter().zip(&set) {
                let (o_cols, _) = o.sql.split_once(" FROM ").unwrap();
                let (s_cols, _) = s.sql.split_once(" FROM ").unwrap();
                // Both start with the same keyword; past it the set-based
                // list is the station id, then the single-station list.
                let lead_end = s_cols.find(" AS mc_station, ").unwrap() + " AS mc_station, ".len();
                let o_list = o_cols.split_once(' ').unwrap().1;
                assert_eq!(
                    &s_cols[lead_end..],
                    o_list,
                    "same observation columns, same order"
                );
                assert_eq!(s.parameter, o.parameter);
                assert_eq!(s.values_per_row, o.values_per_row);
                assert_eq!(s.limit_param_idx, o.limit_param_idx);
                assert_eq!(s.params.len(), o.params.len());
                // Every bind but the station one is identical.
                assert_eq!(s.params[1..], o.params[1..]);
                assert!(s.sql.contains(" = ANY($1)"), "{}", s.sql);
                assert!(!o.sql.contains("ANY($1)"), "{}", o.sql);
            }
        }
        assert_eq!(first_observation_column(false), 0);
        assert_eq!(first_observation_column(true), 1);
    }

    #[test]
    fn area_set_wide_is_one_statement_weighed_by_selected_columns() {
        let cfg = wide_cfg();
        let qs = build_area_set(&cfg, &ids(&["a", "b"]), None, &["t2m", "rh"], 11).unwrap();
        assert_eq!(qs.len(), 1);
        let q = &qs[0];
        assert!(q
            .sql
            .contains("\"temp_celsius\"::double precision AS \"t2m\""));
        assert!(q
            .sql
            .contains("\"humidity_pct\"::double precision AS \"rh\""));
        // No window: no time binds, the whole history of every station.
        assert!(!q.sql.contains(">= $"), "{}", q.sql);
        assert!(
            q.sql
                .ends_with("ORDER BY mc_obs.\"station_id\", mc_obs.\"valid_time\" LIMIT $2"),
            "{}",
            q.sql
        );
        assert_eq!(q.values_per_row, 2);
        assert_eq!(q.row_limit(), Some(11));
    }

    #[test]
    fn area_set_per_parameter_is_one_statement_per_table_sharing_the_ids() {
        let cfg = nexus_per_parameter_cfg();
        let stations = ids(&["0-246-0-1", "0-246-0-2"]);
        let qs = build_area_set(
            &cfg,
            &stations,
            Some((t(2026, 6, 15, 0), t(2026, 6, 15, 0))),
            &["air_temperature", "wind_speed"],
            MAX_RESPONSE_VALUES,
        )
        .unwrap();
        assert_eq!(qs.len(), 2, "one statement per parameter table");
        assert_eq!(qs[0].parameter.as_deref(), Some("air_temperature"));
        assert_eq!(qs[1].parameter.as_deref(), Some("wind_speed"));
        assert!(qs[0].sql.contains("FROM \"public\".\"airtemperature\""));
        assert!(qs[1].sql.contains("FROM \"public\".\"wind_speed\""));
        for q in &qs {
            // Both share the one id list rather than copying it.
            match &q.params[0] {
                SqlParam::SharedTextArray(list) => assert!(Arc::ptr_eq(list, &stations)),
                other => panic!("expected the shared id list, got {other:?}"),
            }
            assert!(q.sql.contains("\"time\" >= ($2 AT TIME ZONE 'UTC')"));
            assert!(
                q.sql
                    .ends_with("ORDER BY mc_obs.\"wigos_id\", mc_obs.\"time\" LIMIT $4"),
                "{}",
                q.sql
            );
        }
    }

    #[test]
    fn area_set_quotes_identifiers_and_rejects_unknown_parameters() {
        let mut cfg = long_cfg();
        if let ObservationSchema::Long(l) = &mut cfg.observations {
            l.station_fk_col = "bad\"; DROP TABLE x --".into();
        }
        let q = build_area_set(&cfg, &ids(&["1"]), None, &["t2m"], 10)
            .unwrap()
            .remove(0);
        assert!(
            q.sql.contains("\"bad\"\"; DROP TABLE x --\" = ANY($1)"),
            "{}",
            q.sql
        );
        assert_eq!(q.sql.matches("SELECT").count(), 1);

        let err = build_area_set(&wide_cfg(), &ids(&["1"]), None, &["nope"], 10).unwrap_err();
        assert!(matches!(err, BuildError::UnknownParameter(_)));
        let err = build_area_set(
            &nexus_per_parameter_cfg(),
            &ids(&["1"]),
            None,
            &["nope"],
            10,
        )
        .unwrap_err();
        assert!(matches!(err, BuildError::UnknownParameter(_)));
    }

    /// #1063: the station map fingerprint is one aggregate row per
    /// observation table over every configured parameter, on the set-based
    /// path's `<fk> = ANY($1)` from `$2` on: a count, the row-key hash sum
    /// and a hash sum per value column, every identifier quoted.
    #[test]
    fn frame_fingerprint_aggregates_each_table_from_since() {
        let since = t(2026, 10, 18, 5);
        let station_ids = ids(&["a", "b"]);

        let q = build_frame_fingerprint(&long_cfg(), &station_ids, since)
            .unwrap()
            .remove(0);
        assert!(q.sql.starts_with("SELECT count(*), sum("), "{}", q.sql);
        assert!(
            q.sql.contains("hashtext(\"fmisid\"::text) # hashfloat8(extract(epoch from \"obstime\")::double precision) # hashtext(\"param_name\"::text)"),
            "{}",
            q.sql
        );
        assert!(q
            .sql
            .contains("sum(hashfloat8(\"value\"::double precision))"));
        assert!(q.sql.contains(
            "FROM \"public\".\"observations\" WHERE \"fmisid\" = ANY($1) AND \"obstime\" >= $2 AND \"param_name\" = ANY($3)"
        ));
        assert_eq!(
            q.params,
            vec![
                SqlParam::SharedTextArray(Arc::clone(&station_ids)),
                SqlParam::Timestamp(since),
                SqlParam::TextArray(vec!["t2m".into()]),
            ]
        );

        // `wide`: one value hash per configured parameter's column.
        let q = build_frame_fingerprint(&wide_cfg(), &station_ids, since)
            .unwrap()
            .remove(0);
        assert!(q.sql.contains(
            "sum(hashfloat8(\"temp_celsius\"::double precision)), sum(hashfloat8(\"humidity_pct\"::double precision))"
        ));
        assert_eq!(q.params.len(), 2);

        // `per_parameter`: one statement per table, a naive time column
        // compared against the converted bind.
        let queries =
            build_frame_fingerprint(&nexus_per_parameter_cfg(), &station_ids, since).unwrap();
        assert_eq!(queries.len(), 2);
        assert!(queries[1].sql.contains("FROM \"public\".\"wind_speed\""));
        assert!(queries[1]
            .sql
            .contains("\"time\" >= ($2 AT TIME ZONE 'UTC')"));
        assert_eq!(queries[1].parameter.as_deref(), Some("wind_speed"));
        for q in &queries {
            assert_eq!(q.sql.matches("SELECT").count(), 1);
        }

        let events = mk_cfg_obs_only(ObservationSchema::Events(lightning_shape()));
        assert!(matches!(
            build_frame_fingerprint(&events, &station_ids, since),
            Err(BuildError::NoStations)
        ));
    }

    #[test]
    fn stations_in_polygon_fetches_one_past_the_coverage_cap() {
        // #1501: an area answers a coverage per station, so the prefilter
        // stops one past `MAX_AREA_POINT_COVERAGES`, as the events
        // statement does; no longer #1062's 200 000-station memory guard.
        assert_eq!(MAX_STATIONS_IN_POLYGON, 100_001);
        assert_eq!(
            MAX_STATIONS_IN_POLYGON,
            ds_core::feature::MAX_AREA_POINT_COVERAGES + 1
        );
        let q = build_stations_in_polygon(&long_cfg(), "POLYGON((0 0,1 0,1 1,0 1,0 0))").unwrap();
        // An integer literal, not a bind: the polygon is the only parameter.
        assert!(q.sql.ends_with(" LIMIT 100001"), "{}", q.sql);
        assert_eq!(q.params.len(), 1);
        assert!(!q.sql.contains("$2"), "{}", q.sql);
    }

    // ---- value filters (#1210) ---------------------------------------------

    /// `t2m`/`air_temperature` keep `[-80, 60]` without `-32766`;
    /// `rh`/`wind_speed` drop `999` only; anything else has no filter.
    fn with_filters(mut cfg: PostgisEngineConfig) -> PostgisEngineConfig {
        for p in &mut cfg.parameters {
            p.filter = match p.source_key.as_str() {
                "t2m" | "air_temperature" => ValueFilter {
                    range: Some((-80.0, 60.0)),
                    missing: vec![-32766.0],
                },
                "rh" | "wind_speed" => ValueFilter {
                    range: None,
                    missing: vec![999.0],
                },
                _ => ValueFilter::default(),
            };
        }
        cfg
    }

    /// `long`: one branch per requested key with a filter, on the parameter
    /// column, every bound and sentinel a bind after the WHERE clause's and
    /// before the LIMIT; a key without a filter keeps its value.
    #[test]
    fn long_value_filters_branch_on_the_parameter_with_binds() {
        let mut cfg = with_filters(long_cfg());
        cfg.parameters
            .push(param("ws", "wind", "m/s", "wind_speed", "ws"));
        let window = Some((t(2026, 4, 1, 0), t(2026, 4, 1, 12)));
        let q = build_location(&cfg, "1001", window, &["t2m", "ws"], 77)
            .unwrap()
            .remove(0);
        let v = "\"value\"::double precision";
        assert!(
            q.sql.contains(&format!(
                "\"param_name\" AS parameter, CASE WHEN \"param_name\" = $5 THEN CASE WHEN \
                 {v} >= $6 AND {v} <= $7 AND {v} <> ALL($8) THEN {v} END ELSE {v} END AS value \
                 FROM"
            )),
            "{}",
            q.sql
        );
        assert!(q.sql.contains("\"param_name\" = ANY($4)"), "{}", q.sql);
        assert!(
            q.sql.ends_with("ORDER BY mc_obs.\"obstime\" LIMIT $9"),
            "{}",
            q.sql
        );
        assert_eq!(
            q.params,
            vec![
                SqlParam::Text("1001".into()),
                SqlParam::Timestamp(t(2026, 4, 1, 0)),
                SqlParam::Timestamp(t(2026, 4, 1, 12)),
                SqlParam::TextArray(vec!["t2m".into(), "ws".into()]),
                SqlParam::Text("t2m".into()),
                SqlParam::Float(-80.0),
                SqlParam::Float(60.0),
                SqlParam::FloatArray(vec![-32766.0]),
                SqlParam::Int(77),
            ]
        );
        assert_eq!(q.limit_param_idx, Some(8));
        assert_eq!(q.row_limit(), Some(77));
        // No bound or sentinel is inlined.
        assert!(
            !q.sql.contains("32766") && !q.sql.contains("80"),
            "{}",
            q.sql
        );

        // A sentinel-only filter is one `<> ALL` test, and only the requested
        // keys get a branch: without a window the binds start at $3.
        let q = build_location(&cfg, "1001", None, &["ws", "t2m"], 5)
            .unwrap()
            .remove(0);
        assert!(q.sql.contains("\"param_name\" = $3 THEN"), "{}", q.sql);
        assert_eq!(q.params[2], SqlParam::Text("t2m".into()));
        let mut rh = with_filters(wide_cfg());
        rh.observations = long_cfg().observations;
        let q = build_location(&rh, "1001", None, &["rh"], 5)
            .unwrap()
            .remove(0);
        assert!(
            q.sql.contains(&format!(
                "CASE WHEN \"param_name\" = $3 THEN CASE WHEN {v} <> ALL($4) THEN {v} END \
                 ELSE {v} END AS value"
            )),
            "{}",
            q.sql
        );
        assert_eq!(
            q.params[1..],
            [
                SqlParam::TextArray(vec!["rh".into()]),
                SqlParam::Text("rh".into()),
                SqlParam::FloatArray(vec![999.0]),
                SqlParam::Int(5),
            ]
        );
        assert!(q.sql.ends_with("LIMIT $5"), "{}", q.sql);
        assert_eq!(q.limit_param_idx, Some(4));
    }

    /// Without any filter a statement is the one it was before #1210.
    #[test]
    fn value_filters_leave_unfiltered_statements_unchanged() {
        for cfg in [long_cfg(), wide_cfg(), nexus_per_parameter_cfg()] {
            let keys: Vec<&str> = cfg
                .parameters
                .iter()
                .map(|p| p.source_key.as_str())
                .collect();
            for q in build_location(&cfg, "s", None, &keys, 3).unwrap() {
                assert!(!q.sql.contains("CASE WHEN"), "{}", q.sql);
                assert!(
                    q.params
                        .iter()
                        .all(|p| !matches!(p, SqlParam::Float(_) | SqlParam::FloatArray(_))),
                    "{:?}",
                    q.params
                );
            }
        }
    }

    /// `wide`: a filtered column's value is a CASE in the projection, its
    /// binds after the window's; each column has its own parameter's filter.
    #[test]
    fn wide_value_filters_wrap_each_column() {
        let cfg = with_filters(wide_cfg());
        let window = Some((t(2026, 4, 1, 0), t(2026, 4, 1, 12)));
        let q = build_area_set(&cfg, &ids(&["a", "b"]), window, &["t2m", "rh"], 11)
            .unwrap()
            .remove(0);
        let t2m = "\"temp_celsius\"::double precision";
        let rh = "\"humidity_pct\"::double precision";
        assert!(
            q.sql.contains(&format!(
                "CASE WHEN {t2m} >= $4 AND {t2m} <= $5 AND {t2m} <> ALL($6) THEN {t2m} END AS \"t2m\", \
                 CASE WHEN {rh} <> ALL($7) THEN {rh} END AS \"rh\" FROM"
            )),
            "{}",
            q.sql
        );
        assert!(
            q.sql
                .ends_with("ORDER BY mc_obs.\"station_id\", mc_obs.\"valid_time\" LIMIT $8"),
            "{}",
            q.sql
        );
        assert_eq!(
            q.params[3..],
            [
                SqlParam::Float(-80.0),
                SqlParam::Float(60.0),
                SqlParam::FloatArray(vec![-32766.0]),
                SqlParam::FloatArray(vec![999.0]),
                SqlParam::Int(11),
            ]
        );
        assert_eq!(q.limit_param_idx, Some(7));
        assert_eq!(q.values_per_row, 2);
    }

    /// `per_parameter`: each table's statement carries its own parameter's
    /// filter, numbered after its own window binds.
    #[test]
    fn per_parameter_value_filters_are_per_table() {
        let cfg = with_filters(nexus_per_parameter_cfg());
        let window = Some((t(2026, 6, 15, 0), t(2026, 6, 15, 1)));
        let qs = build_location(&cfg, "s", window, &["air_temperature", "wind_speed"], 9).unwrap();
        let v = "\"value\"::double precision";
        assert!(
            qs[0].sql.contains(&format!(
                "CASE WHEN {v} >= $4 AND {v} <= $5 AND {v} <> ALL($6) THEN {v} END AS value FROM"
            )),
            "{}",
            qs[0].sql
        );
        assert_eq!(
            qs[0].params[3..],
            [
                SqlParam::Float(-80.0),
                SqlParam::Float(60.0),
                SqlParam::FloatArray(vec![-32766.0]),
                SqlParam::Int(9),
            ]
        );
        assert!(qs[0].sql.ends_with("LIMIT $7"), "{}", qs[0].sql);
        assert!(
            qs[1].sql.contains(&format!(
                "CASE WHEN {v} <> ALL($4) THEN {v} END AS value FROM"
            )),
            "{}",
            qs[1].sql
        );
        assert_eq!(
            qs[1].params[3..],
            [SqlParam::FloatArray(vec![999.0]), SqlParam::Int(9)]
        );
        assert_eq!(qs[1].limit_param_idx, Some(4));
    }

    /// With filters the set-based statement is still the single-station one
    /// behind the station id: same value expressions, every bind but the
    /// station one identical.
    #[test]
    fn value_filters_read_the_same_on_every_path() {
        for cfg in [
            with_filters(long_cfg()),
            with_filters(wide_cfg()),
            with_filters(nexus_per_parameter_cfg()),
        ] {
            let keys: Vec<&str> = cfg
                .parameters
                .iter()
                .map(|p| p.source_key.as_str())
                .collect();
            let window = Some((t(2026, 4, 1, 0), t(2026, 4, 1, 12)));
            let one = build_location(&cfg, "s1", window, &keys, 7).unwrap();
            let set = build_area_set(&cfg, &ids(&["s1", "s2"]), window, &keys, 7).unwrap();
            assert_eq!(one.len(), set.len());
            for (o, s) in one.iter().zip(&set) {
                assert!(o.sql.contains("CASE WHEN"), "{}", o.sql);
                let (o_cols, _) = o.sql.split_once(" FROM ").unwrap();
                let (s_cols, _) = s.sql.split_once(" FROM ").unwrap();
                let o_list = o_cols.split_once(' ').unwrap().1;
                assert!(
                    s_cols.ends_with(&format!(" AS mc_station, {o_list}")),
                    "{s_cols}"
                );
                assert_eq!(s.params[1..], o.params[1..]);
                assert_eq!(s.limit_param_idx, o.limit_param_idx);
            }
        }
    }

    /// The filter of the first parameter mapped to a source key; an empty
    /// filter or an unknown key is none.
    #[test]
    fn value_filter_lookup_by_source_key() {
        let cfg = with_filters(wide_cfg());
        assert_eq!(
            value_filter(&cfg.parameters, "rh").map(|f| f.missing.clone()),
            Some(vec![999.0])
        );
        assert!(value_filter(&cfg.parameters, "nope").is_none());
        assert!(value_filter(&wide_cfg().parameters, "t2m").is_none());
    }

    // ---- events ------------------------------------------------------------

    fn lightning_shape() -> EventsShape {
        lightning_shape_with(None, None)
    }

    /// A shape with the optional attribute columns declared, so the SQL
    /// builder's behaviour with and without them is both testable.
    fn lightning_shape_with(cloud: Option<&str>, current: Option<&str>) -> EventsShape {
        EventsShape {
            coverage_bbox: None,
            cloud_indicator_col: cloud.map(str::to_string),
            peak_current_col: current.map(str::to_string),
            table: QualifiedTable {
                schema: "public".into(),
                table: "lightning".into(),
            },
            time_col: "time".into(),
            time_col_tz: Some("UTC".into()),
            geom_col: "the_geom".into(),
            id_col: "id".into(),
        }
    }

    #[test]
    fn events_area_sql_shape_and_binds() {
        let q = build_events_area(
            &lightning_shape(),
            &[],
            "POLYGON((21 59,29 59,29 66,21 66,21 59))",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &["peak_current", "multiplicity"],
            125_001,
        )
        .unwrap();

        // Projection: timestamptz time + coords + one cast column per key.
        assert!(q.sql.contains("(\"time\" AT TIME ZONE 'UTC') AS time"));
        assert!(q.sql.contains("ST_X(\"the_geom\") END AS lon"));
        assert!(q.sql.contains("ST_Y(\"the_geom\") END AS lat"));
        assert!(q
            .sql
            .contains("\"peak_current\"::double precision AS \"peak_current\""));
        assert!(q
            .sql
            .contains("\"multiplicity\"::double precision AS \"multiplicity\""));
        // Time filter wraps the BINDS (index-preserving), not the column.
        assert!(q.sql.contains("\"time\" >= ($1 AT TIME ZONE 'UTC')"));
        assert!(q.sql.contains("\"time\" <= ($2 AT TIME ZONE 'UTC')"));
        // Polygon test: bbox operator prefilter + exact intersects, one bind.
        assert!(q.sql.contains("\"the_geom\" && ST_GeomFromText($3, 4326)"));
        assert!(q
            .sql
            .contains("ST_Intersects(\"the_geom\", ST_GeomFromText($3, 4326))"));
        // Deterministic newest-first ordering with id tiebreak; bound LIMIT.
        assert!(q
            .sql
            .contains("FROM \"public\".\"lightning\" AS mc_events WHERE "));
        assert!(q
            .sql
            .contains("ORDER BY mc_events.\"time\" DESC, mc_events.\"id\" LIMIT $4"));

        assert_eq!(q.params.len(), 4);
        assert_eq!(
            q.params[2],
            SqlParam::Text("POLYGON((21 59,29 59,29 66,21 66,21 59))".into())
        );
        assert_eq!(q.params[3], SqlParam::Int(125_001));
        assert_eq!(q.limit_param_idx, Some(3));
        assert_eq!(q.values_per_row, 2);
    }

    /// An events answer is bounded by events, each a `Point` coverage, and
    /// by the value budget only where an event carries so many parameters
    /// that it binds first.
    #[test]
    fn events_area_answers_are_bounded_by_events() {
        use ds_core::feature::MAX_AREA_POINT_COVERAGES as CAP;
        // One parameter an event never makes the value budget bind.
        const { assert!(MAX_RESPONSE_VALUES / CAP >= 1) };
        let narrow = MAX_RESPONSE_VALUES / CAP;
        for values_per_row in 0..=narrow {
            assert_eq!(events_area_allowed(values_per_row, CAP), CAP);
        }
        let wide = narrow + 1;
        assert_eq!(events_area_allowed(wide, CAP), MAX_RESPONSE_VALUES / wide);
        assert!(events_area_allowed(wide, CAP) < CAP);
        // A smaller cap, as the database tests pass, bounds the same way.
        assert_eq!(events_area_allowed(1, 100), 100);
    }

    /// #1210: an event's filtered value is a CASE whose binds follow the
    /// `LIMIT $4`, which keeps its index; an unfiltered key is the plain cast.
    #[test]
    fn events_area_value_filter_binds_follow_the_limit() {
        let mut current = param("peak_current", "Peak current", "kA", "pc", "peak_current");
        current.filter = ValueFilter {
            range: Some((-300.0, 300.0)),
            missing: vec![-999.0, 0.0],
        };
        let parameters = vec![
            param("multiplicity", "Multiplicity", "1", "m", "multiplicity"),
            current,
        ];
        let q = build_events_area(
            &lightning_shape(),
            &parameters,
            "POLYGON((0 0,1 0,1 1,0 1,0 0))",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &["multiplicity", "peak_current"],
            10,
        )
        .unwrap();
        let v = "\"peak_current\"::double precision";
        assert!(
            q.sql.contains(&format!(
                ", \"multiplicity\"::double precision AS \"multiplicity\", \
                 CASE WHEN {v} >= $5 AND {v} <= $6 AND {v} <> ALL($7) THEN {v} END \
                 AS \"peak_current\","
            )),
            "{}",
            q.sql
        );
        assert!(q.sql.ends_with("LIMIT $4"), "{}", q.sql);
        assert_eq!(q.limit_param_idx, Some(3));
        assert_eq!(q.row_limit(), Some(10));
        assert_eq!(
            q.params[4..],
            [
                SqlParam::Float(-300.0),
                SqlParam::Float(300.0),
                SqlParam::FloatArray(vec![-999.0, 0.0]),
            ]
        );
    }

    #[test]
    fn events_area_without_tz_uses_bare_binds() {
        let mut shape = lightning_shape();
        shape.time_col_tz = None;
        let q = build_events_area(
            &shape,
            &[],
            "POLYGON((0 0,1 0,1 1,0 1,0 0))",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &["peak_current"],
            10,
        )
        .unwrap();
        assert!(q.sql.contains("\"time\" >= $1 AND \"time\" <= $2"));
        assert!(!q.sql.contains("AT TIME ZONE"));
        assert_eq!(q.values_per_row, 1);
    }

    #[test]
    fn events_area_rejects_empty_wkt() {
        let err = build_events_area(
            &lightning_shape(),
            &[],
            "  ",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &["peak_current"],
            10,
        )
        .unwrap_err();
        assert!(matches!(err, BuildError::EmptyPolygonWkt));
    }

    /// #1100: the GetFeatureInfo pick reads the map's half-open window inside
    /// the footprint, newest first, with every event counted before the
    /// `LIMIT`, the id as text, the parameters (filters after the `LIMIT`)
    /// and the attribute columns under aliases of their own.
    #[test]
    fn events_pick_reads_the_map_window_inside_the_footprint() {
        let mut current = param("peak_current", "Peak current", "kA", "pc", "peak_current");
        current.filter = ValueFilter {
            range: Some((-300.0, 300.0)),
            missing: Vec::new(),
        };
        let q = build_events_pick(
            &lightning_shape_with(Some("cloud_indicator"), Some("peak_current")),
            &[current],
            "POLYGON((24 60,25 60,25 59,24 59,24 60))",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &["peak_current"],
            6,
        )
        .unwrap();
        // The map's window: start excluded, end included.
        assert!(
            q.sql.contains("\"time\" > ($1 AT TIME ZONE 'UTC')"),
            "{}",
            q.sql
        );
        assert!(
            q.sql.contains("\"time\" <= ($2 AT TIME ZONE 'UTC')"),
            "{}",
            q.sql
        );
        assert!(q.sql.contains("\"the_geom\" && ST_GeomFromText($3, 4326)"));
        assert!(q
            .sql
            .contains("ST_Intersects(\"the_geom\", ST_GeomFromText($3, 4326))"));
        assert!(q.sql.contains("\"id\"::text AS mc_id"), "{}", q.sql);
        assert!(q.sql.contains(
            "CASE WHEN \"peak_current\"::double precision >= $5 AND \"peak_current\"::double precision <= $6 THEN \"peak_current\"::double precision END AS \"peak_current\""
        ), "{}", q.sql);
        assert!(q
            .sql
            .contains("\"cloud_indicator\"::double precision AS mc_cloud_indicator"));
        assert!(q
            .sql
            .contains("\"peak_current\"::double precision AS mc_peak_current"));
        assert!(
            q.sql.contains("count(*) OVER () AS mc_matched"),
            "{}",
            q.sql
        );
        assert!(
            q.sql
                .ends_with("ORDER BY mc_events.\"time\" DESC, mc_events.\"id\" LIMIT $4"),
            "{}",
            q.sql
        );
        assert_eq!(
            q.params[..4],
            [
                SqlParam::Timestamp(t(2026, 7, 11, 17)),
                SqlParam::Timestamp(t(2026, 7, 11, 18)),
                SqlParam::Text("POLYGON((24 60,25 60,25 59,24 59,24 60))".into()),
                SqlParam::Int(6),
            ]
        );
        assert_eq!(
            q.params[4..],
            [SqlParam::Float(-300.0), SqlParam::Float(300.0)]
        );
        assert_eq!(q.sql.matches("SELECT").count(), 1);

        // No attribute columns declared: none selected.
        let bare = build_events_pick(
            &lightning_shape(),
            &[],
            "POLYGON((24 60,25 60,25 59,24 59,24 60))",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &[],
            6,
        )
        .unwrap();
        assert!(!bare.sql.contains("mc_cloud_indicator"));
        assert!(!bare.sql.contains("mc_peak_current"));
        assert!(matches!(
            build_events_pick(
                &lightning_shape(),
                &[],
                " ",
                (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
                &[],
                6,
            ),
            Err(BuildError::EmptyPolygonWkt)
        ));
    }

    /// #503: a Features page reads the pick's columns, the selection's
    /// conditions on the bare columns (binds converted), newest first with
    /// ties by id as text in byte order, the time named through the table
    /// alias, and the `LIMIT` as the last bind.
    #[test]
    fn events_features_page_sql_and_binds() {
        let mut current = param("peak_current", "Peak current", "kA", "pc", "peak_current");
        current.filter = ValueFilter {
            range: Some((-300.0, 300.0)),
            missing: Vec::new(),
        };
        let start = t(2026, 7, 11, 17);
        let end = t(2026, 7, 11, 18);
        let after = t(2026, 7, 11, 17) + TimeDelta::minutes(30);
        let selection = EventsSelection {
            start: Some(start),
            end: Some(end),
            bbox: Some([21.0, 59.0, 29.0, 66.0]),
            after: Some((after, "4711")),
        };
        let q = build_events_features(
            &lightning_shape_with(Some("cloud_indicator"), None),
            &[current],
            &selection,
            &["peak_current"],
            101,
        )
        .unwrap();
        let sql = &q.sql;
        assert!(
            sql.starts_with(
                "SELECT (\"time\" AT TIME ZONE 'UTC') AS time, CASE WHEN ST_GeometryType(\"the_geom\")"
            ),
            "{sql}"
        );
        assert!(sql.contains("\"id\"::text AS mc_id"), "{sql}");
        assert!(sql.contains(
            "CASE WHEN \"peak_current\"::double precision >= $9 AND \"peak_current\"::double precision <= $10 THEN \"peak_current\"::double precision END AS \"peak_current\""
        ), "{sql}");
        assert!(sql.contains("\"cloud_indicator\"::double precision AS mc_cloud_indicator"));
        assert!(
            sql.contains("AS mc_geometry_valid FROM \"public\".\"lightning\" AS mc_events WHERE "),
            "{sql}"
        );
        assert!(sql.contains("\"time\" >= ($1 AT TIME ZONE 'UTC')"), "{sql}");
        assert!(sql.contains("\"time\" <= ($2 AT TIME ZONE 'UTC')"), "{sql}");
        assert!(
            sql.contains("\"the_geom\" && ST_MakeEnvelope($3, $4, $5, $6, 4326)"),
            "{sql}"
        );
        assert!(
            sql.contains(
                "\"time\" <= ($7 AT TIME ZONE 'UTC') AND (\"time\" < ($7 AT TIME ZONE 'UTC') OR \"id\"::text COLLATE \"C\" < $8)"
            ),
            "{sql}"
        );
        assert!(
            sql.ends_with(
                "ORDER BY mc_events.\"time\" DESC, mc_events.\"id\"::text COLLATE \"C\" DESC LIMIT $11"
            ),
            "{sql}"
        );
        assert_eq!(sql.matches("SELECT").count(), 1);
        assert_eq!(
            q.params,
            [
                SqlParam::Timestamp(start),
                SqlParam::Timestamp(end),
                SqlParam::Float(21.0),
                SqlParam::Float(59.0),
                SqlParam::Float(29.0),
                SqlParam::Float(66.0),
                SqlParam::Timestamp(after),
                SqlParam::Text("4711".into()),
                // The filter's binds, then the LIMIT.
                SqlParam::Float(-300.0),
                SqlParam::Float(300.0),
                SqlParam::Int(101),
            ]
        );
        assert_eq!(q.row_limit(), Some(101));
        assert_eq!(q.values_per_row, 1);
    }

    /// #503: open bounds and no bbox leave their conditions out; nothing at
    /// all leaves no `WHERE`. A timestamptz column compares the binds bare.
    #[test]
    fn events_features_open_selection_has_no_condition() {
        let mut shape = lightning_shape();
        shape.time_col_tz = None;
        let q = build_events_features(
            &shape,
            &[],
            &EventsSelection::default(),
            &["peak_current"],
            11,
        )
        .unwrap();
        assert!(!q.sql.contains("WHERE"), "{}", q.sql);
        assert!(!q.sql.contains("AT TIME ZONE"), "{}", q.sql);
        assert!(
            q.sql.contains(
                "FROM \"public\".\"lightning\" AS mc_events ORDER BY mc_events.\"time\" DESC"
            ),
            "{}",
            q.sql
        );
        assert_eq!(q.params, [SqlParam::Int(11)]);

        let since = EventsSelection {
            start: Some(t(2026, 7, 11, 17)),
            ..Default::default()
        };
        let q = build_events_features(&shape, &[], &since, &[], 11).unwrap();
        assert!(
            q.sql.contains(" WHERE \"time\" >= $1 ORDER BY "),
            "{}",
            q.sql
        );
    }

    /// #503, seam test: a bbox whose west edge is east of its east edge
    /// (170, 10, -170, 20) is two envelopes, 170..180 and -180..-170, so an
    /// event stored on either side of the antimeridian is in it.
    #[test]
    fn events_features_bbox_across_the_antimeridian_is_two_envelopes() {
        let selection = EventsSelection {
            bbox: Some([170.0, 10.0, -170.0, 20.0]),
            ..Default::default()
        };
        let q = build_events_features(&lightning_shape(), &[], &selection, &[], 5).unwrap();
        assert!(
            q.sql.contains(
                " WHERE (\"the_geom\" && ST_MakeEnvelope($1, $2, 180, $4, 4326) \
                 OR \"the_geom\" && ST_MakeEnvelope(-180, $2, $3, $4, 4326)) ORDER BY "
            ),
            "{}",
            q.sql
        );
        assert_eq!(
            q.params[..4],
            [
                SqlParam::Float(170.0),
                SqlParam::Float(10.0),
                SqlParam::Float(-170.0),
                SqlParam::Float(20.0),
            ]
        );
    }

    /// #503: `/items/{featureId}` is an equality on the `(time, id)` key:
    /// the bare id column where the caller binds the column's type, so the
    /// primary-key index answers both; the id as text otherwise. The id is
    /// the second bind either way, never SQL text.
    #[test]
    fn events_feature_by_key() {
        let at = t(2026, 7, 11, 17);
        let by = |id_match| {
            build_events_feature(
                &lightning_shape(),
                &[],
                &["peak_current"],
                (at, "a'b"),
                id_match,
            )
            .unwrap()
        };
        let column = by(EventIdMatch::Column);
        assert!(
            column
                .sql
                .ends_with("WHERE \"time\" = ($1 AT TIME ZONE 'UTC') AND \"id\" = $2 LIMIT 1"),
            "{}",
            column.sql
        );
        let text = by(EventIdMatch::Text);
        assert!(
            text.sql.ends_with(
                "WHERE \"time\" = ($1 AT TIME ZONE 'UTC') AND \"id\"::text COLLATE \"C\" = $2 LIMIT 1"
            ),
            "{}",
            text.sql
        );
        for q in [&column, &text] {
            assert!(q.sql.contains("\"id\"::text AS mc_id"));
            assert!(q
                .sql
                .contains("AS mc_geometry_valid FROM \"public\".\"lightning\""));
            assert_eq!(
                q.params,
                [SqlParam::Timestamp(at), SqlParam::Text("a'b".into())]
            );
        }
    }

    /// The pick reads the same column layout the Features statements do: one
    /// projection builder, so the shared decoder cannot drift from either.
    #[test]
    fn events_pick_and_features_share_the_projection() {
        let shape = lightning_shape_with(Some("cloud"), Some("current"));
        let pick = build_events_pick(
            &shape,
            &[],
            "POLYGON((0 0,1 0,1 1,0 1,0 0))",
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            &["peak_current"],
            6,
        )
        .unwrap();
        let page = build_events_features(
            &shape,
            &[],
            &EventsSelection::default(),
            &["peak_current"],
            6,
        )
        .unwrap();
        let columns = |sql: &str| {
            sql.split_once(", count(*) OVER ()")
                .map(|(c, _)| c.to_string())
        };
        let pick_columns = columns(&pick.sql).unwrap();
        let (page_columns, _) = page.sql.split_once(", (\"the_geom\" IS NULL").unwrap();
        assert_eq!(pick_columns, page_columns);
    }

    #[test]
    fn events_station_builders_reject_events_shape() {
        let cfg = mk_cfg_obs_only(ObservationSchema::Events(lightning_shape()));
        let err = build_location(&cfg, "s", None, &["peak_current"], 10).unwrap_err();
        assert!(matches!(err, BuildError::NoStations));
        let err = build_locations_from_observations(&cfg, None, t(2026, 6, 15, 12)).unwrap_err();
        assert!(matches!(err, BuildError::NoStations));
    }

    #[test]
    fn events_window_selects_declared_attribute_columns_cast() {
        let shape = lightning_shape_with(Some("cloud_indicator"), Some("peak_current"));
        let q = build_events_window(
            &shape,
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            1000,
            WindowAttrs::Include,
        )
        .unwrap();

        // Cast, not a bare column: the source may be smallint, numeric or
        // real, and only the cast makes one decode cover all three.
        assert!(q
            .sql
            .contains("\"cloud_indicator\"::double precision AS cloud_indicator"));
        assert!(q
            .sql
            .contains("\"peak_current\"::double precision AS peak_current"));
        // An undeclared column is absent entirely, not selected as NULL.
        let partial = build_events_window(
            &lightning_shape_with(Some("cloud_indicator"), None),
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            1000,
            WindowAttrs::Include,
        )
        .unwrap();
        assert!(partial.sql.contains("cloud_indicator"));
        assert!(!partial.sql.contains("peak_current"));
        // Half-open window and newest-first truncation are unchanged.
        assert!(q.sql.contains("\"time\" > ($1 AT TIME ZONE 'UTC')"));
        assert!(q
            .sql
            .contains("ORDER BY mc_events.\"time\" DESC, mc_events.\"id\" LIMIT $3"));
    }

    #[test]
    fn events_window_for_the_map_omits_attributes_even_when_declared() {
        // The map splat shares this builder but reads none of them; selecting
        // three unread columns per strike on a per-frame query is pure cost.
        let shape = lightning_shape_with(Some("cloud_indicator"), Some("peak_current"));
        let q = build_events_window(
            &shape,
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            1000,
            WindowAttrs::Omit,
        )
        .unwrap();
        assert!(!q.sql.contains("cloud_indicator"));
        assert!(!q.sql.contains("peak_current"));
        assert!(q.sql.contains("ST_X(\"the_geom\") END AS lon"));
    }

    #[test]
    fn events_window_neutralizes_an_injecting_attribute_identifier() {
        // Names are rejected at config load (`check_identifier`), so this can
        // only be reached by constructing an EventsShape directly. Even then
        // `quote_ident` escapes rather than concatenates: the payload becomes
        // ONE quoted identifier that the DB rejects as unknown, never a second
        // statement. Defense in depth, per Critical Rule 8.
        let shape = lightning_shape_with(Some("bad\"; DROP TABLE x --"), None);
        let q = build_events_window(
            &shape,
            (t(2026, 7, 11, 17), t(2026, 7, 11, 18)),
            1000,
            WindowAttrs::Include,
        )
        .unwrap();
        assert!(
            q.sql.contains("\"bad\"\"; DROP TABLE x --\""),
            "the embedded quote must be doubled, not closed: {}",
            q.sql
        );
        // The statement still ends at the single LIMIT bind — nothing escaped.
        assert_eq!(q.sql.matches("SELECT").count(), 1);
    }

    /// The `ORDER BY` list of `sql`, and its `DISTINCT ON` list if it has one.
    fn order_lists(sql: &str) -> Vec<&str> {
        let mut lists = Vec::new();
        if let Some((_, rest)) = sql.split_once("DISTINCT ON (") {
            lists.push(rest.split_once(')').unwrap().0);
        }
        let (_, order) = sql.rsplit_once(" ORDER BY ").expect("an ordered statement");
        lists.push(order.split_once(" LIMIT ").map_or(order, |(list, _)| list));
        lists
    }

    /// #1446: every ordered statement names its order's columns through the
    /// table, never by a bare name an output column captures. The select
    /// lists emit `... AS time`, for a naive column its converted expression,
    /// and `<id>::text AS id`; PostgreSQL resolves a bare `ORDER BY "time"` or
    /// `"id"` (and `DISTINCT ON`) to those output columns, an order no index
    /// provides and that need not be the order the `WHERE` bounds read.
    #[test]
    fn ordered_statements_name_their_columns_through_the_table() {
        let window = (t(2026, 7, 11, 17), t(2026, 7, 11, 18));
        let wkt = "POLYGON((0 0,1 0,1 1,0 1,0 0))";
        let mut statements = Vec::new();

        // Events: a naive `time` column, an `id` column.
        let shape = lightning_shape();
        let events = [
            build_events_area(&shape, &[], wkt, window, &["peak_current"], 10).unwrap(),
            build_events_pick(&shape, &[], wkt, window, &["peak_current"], 10).unwrap(),
            build_events_window(&shape, window, 10, WindowAttrs::Include).unwrap(),
        ];
        for q in &events {
            assert!(
                q.sql
                    .contains(" FROM \"public\".\"lightning\" AS mc_events WHERE "),
                "{}",
                q.sql
            );
            assert_eq!(
                order_lists(&q.sql),
                ["mc_events.\"time\" DESC, mc_events.\"id\""],
                "{}",
                q.sql
            );
        }
        statements.extend(events);

        // Station observations: per-parameter tables with a naive `time`
        // column, for one station and for a set.
        let cfg = nexus_per_parameter_cfg();
        let one = build_location(&cfg, "s", Some(window), &[], 10).unwrap();
        let set = build_area_set(&cfg, &ids(&["s", "t"]), Some(window), &[], 10).unwrap();
        for (q, table) in one.iter().zip(["airtemperature", "wind_speed"]) {
            assert!(
                q.sql
                    .contains(&format!(" FROM \"public\".\"{table}\" AS mc_obs WHERE ")),
                "{}",
                q.sql
            );
            assert_eq!(order_lists(&q.sql), ["mc_obs.\"time\""], "{}", q.sql);
        }
        for q in &set {
            assert_eq!(
                order_lists(&q.sql),
                ["mc_obs.\"wigos_id\", mc_obs.\"time\""],
                "{}",
                q.sql
            );
        }
        statements.extend(one);
        statements.extend(set);
        for cfg in [long_cfg(), wide_cfg()] {
            statements.extend(build_location(&cfg, "s", Some(window), &[], 10).unwrap());
            statements.extend(build_area_set(&cfg, &ids(&["s"]), None, &[], 10).unwrap());
        }

        // Location lists beside `<id>::text AS id`: a stations table and an
        // observation table whose key column is named `id`. The stations
        // table keeps its own name (an operator's `where_clause` may name
        // it); an observation table has no clause and takes the alias.
        let mut cfg = nexus_per_parameter_cfg();
        let LocationSource::Stations(stations) = &mut cfg.location_source else {
            unreachable!()
        };
        stations.id_col = "id".into();
        stations.where_clause = Some("stations.active = true".into());
        if let ObservationSchema::PerParameter(pp) = &mut cfg.observations {
            for table in &mut pp.tables {
                table.station_fk_col = "id".into();
            }
        }
        let registry = [
            build_locations(&cfg).unwrap(),
            build_stations_in_polygon(&cfg, wkt).unwrap(),
        ];
        for q in &registry {
            assert!(q.sql.contains("\"id\"::text AS id"), "{}", q.sql);
            assert!(
                q.sql.contains(" FROM \"public\".\"stations\" WHERE "),
                "no alias hides the table from the clause: {}",
                q.sql
            );
            assert!(q.sql.contains("stations.active"), "{}", q.sql);
            assert_eq!(
                order_lists(&q.sql),
                ["\"public\".\"stations\".\"id\""],
                "{}",
                q.sql
            );
        }
        statements.extend(registry);
        let derived =
            build_locations_from_observations(&cfg, Some(window.0), t(2026, 6, 15, 12)).unwrap();
        for q in &derived {
            assert!(q.sql.contains(" AS mc_obs WHERE "), "{}", q.sql);
            assert_eq!(
                order_lists(&q.sql),
                ["mc_obs.\"id\"", "mc_obs.\"id\""],
                "{}",
                q.sql
            );
        }
        statements.extend(derived);

        // Whatever the shape, no order sorts by a converted or cast output.
        for q in &statements {
            for list in order_lists(&q.sql) {
                assert!(
                    !list.contains("AT TIME ZONE") && !list.contains("::"),
                    "{}",
                    q.sql
                );
            }
        }
    }

    // ---- temporal extent ---------------------------------------------------

    /// #1139: the unbounded read is the extent statement as it always was;
    /// the bounded one adds the `now` bind against the bare column.
    #[test]
    fn temporal_extent_sql_unbounded_and_bounded_at_now() {
        let now = t(2026, 10, 18, 12);
        let cfg = long_cfg(); // timestamptz column
        let all = build_temporal_extent(&cfg, None).unwrap().unwrap();
        assert_eq!(
            all.sql,
            "SELECT MIN(\"obstime\")::timestamptz AS lo, MAX(\"obstime\")::timestamptz AS hi \
             FROM \"public\".\"observations\""
        );
        assert!(all.params.is_empty());

        let bounded = build_temporal_extent(&cfg, Some(now)).unwrap().unwrap();
        assert_eq!(bounded.sql, format!("{} WHERE \"obstime\" <= $1", all.sql));
        assert_eq!(bounded.params, vec![SqlParam::Timestamp(now)]);
    }

    /// A naive column (`time_col_tz`) aggregates the bare column and converts
    /// the result to `timestamptz`, and bounds the bare column with the
    /// converted bind, as every observation window does: a time index serves
    /// both reads. `per_parameter` reads its first table.
    #[test]
    fn temporal_extent_sql_naive_column_aggregates_the_bare_column() {
        let now = t(2026, 10, 18, 12);
        let cfg = nexus_per_parameter_cfg(); // time_col_tz = "UTC"
        let all = build_temporal_extent(&cfg, None).unwrap().unwrap();
        assert_eq!(
            all.sql,
            "SELECT (MIN(\"time\") AT TIME ZONE 'UTC')::timestamptz AS lo, \
             (MAX(\"time\") AT TIME ZONE 'UTC')::timestamptz AS hi \
             FROM \"public\".\"airtemperature\""
        );
        let bounded = build_temporal_extent(&cfg, Some(now)).unwrap().unwrap();
        assert_eq!(
            bounded.sql,
            format!("{} WHERE \"time\" <= ($1 AT TIME ZONE 'UTC')", all.sql)
        );
        assert_eq!(bounded.params, vec![SqlParam::Timestamp(now)]);
    }

    #[test]
    fn temporal_extent_sql_events_table_and_no_table() {
        let now = t(2026, 10, 18, 12);
        let events = mk_cfg_obs_only(ObservationSchema::Events(lightning_shape()));
        let bounded = build_temporal_extent(&events, Some(now)).unwrap().unwrap();
        assert!(bounded
            .sql
            .starts_with("SELECT (MIN(\"time\") AT TIME ZONE 'UTC')::timestamptz AS lo"));
        assert!(bounded.sql.contains("FROM \"public\".\"lightning\""));
        assert!(bounded
            .sql
            .ends_with("WHERE \"time\" <= ($1 AT TIME ZONE 'UTC')"));

        let no_tables = mk_cfg_obs_only(ObservationSchema::PerParameter(PerParameterShape {
            tables: vec![],
        }));
        assert_eq!(build_temporal_extent(&no_tables, None).unwrap(), None);
        assert_eq!(build_temporal_extent(&no_tables, Some(now)).unwrap(), None);
    }
}
