//! An EDR position between stations that are equally near.

use super::*;

/// Two stations at one place, and one 0.01° east of it whose id sorts before
/// both. The id columns sort by a dictionary collation, where `b-` comes
/// before `C-`; byte order has them the other way round. Every station
/// reports `t2m` at `t0()`; the insertion order is the test's.
const COLOCATED: &str = "
DROP SCHEMA IF EXISTS __S__ CASCADE;
CREATE SCHEMA __S__;
CREATE TABLE __S__.stations (
    id text COLLATE \"en-x-icu\" PRIMARY KEY,
    name text NOT NULL,
    geom geometry(Point, 4326) NOT NULL
);
CREATE TABLE __S__.obs (
    station_id text COLLATE \"en-x-icu\" NOT NULL,
    obstime timestamptz NOT NULL,
    param text NOT NULL,
    value double precision,
    geom geometry(Point, 4326) NOT NULL
);
CREATE INDEX ON __S__.obs (station_id, obstime DESC);
";

/// Station id, longitude, `t2m` at `t0()`.
const STATIONS: [(&str, f64, f64); 3] = [
    ("b-lower", 25.0, 1.0),
    ("C-upper", 25.0, 2.0),
    ("A-farther", 25.01, 3.0),
];

/// Of two stations at one place, the first id in byte order answers a
/// position, in every location mode and whichever was inserted first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_position_between_colocated_stations_has_one_answer() {
    let Some(dsn) = dsn() else {
        return;
    };
    let schema = "mc_nearest_tie";
    let client = connect(&dsn).await;
    let long = |geom_col: Option<&str>| PostgisObservationsConfig {
        table: Some(format!("{schema}.obs")),
        station_fk_col: Some("station_id".into()),
        time_col: Some("obstime".into()),
        param_col: Some("param".into()),
        value_col: Some("value".into()),
        geom_col: geom_col.map(String::from),
        locations_window: geom_col.map(|_| "all".into()),
        ..observations("long")
    };
    let modes = [
        ("stations-only", config(Some(stations(schema)), long(None))),
        (
            "stations with observation geometry",
            config(Some(stations(schema)), long(Some("geom"))),
        ),
        (
            "observation geometry only",
            config(None, long(Some("geom"))),
        ),
    ];

    let mut wrong = Vec::new();
    for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0]] {
        {
            let _setup = SETUP.lock().await;
            exec(&client, schema, "CREATE EXTENSION IF NOT EXISTS postgis;").await;
            exec(&client, schema, COLOCATED).await;
        }
        let quoted = quote_ident(schema).unwrap();
        for (id, lon, value) in order.map(|i| STATIONS[i]) {
            let point = "ST_SetSRID(ST_MakePoint($2, 60), 4326)";
            let station = "INSERT INTO __S__.stations VALUES ($1, $1, __P__)";
            let row = "INSERT INTO __S__.obs VALUES ($1, $3, 't2m', $4, __P__)";
            let sql = |template: &str| template.replace("__S__", &quoted).replace("__P__", point);
            client
                .execute(sql(station).as_str(), &[&id, &lon])
                .await
                .expect("insert the station");
            client
                .execute(sql(row).as_str(), &[&id, &lon, &t0(), &value])
                .await
                .expect("insert its report");
        }
        for (mode, cfg) in &modes {
            let engine = engine(schema, cfg).await;
            for coords in ["POINT(25 60)", "POINT(24.99 60.01)"] {
                let answer = edr_query(&engine, move |e| {
                    let parameters = vec!["t2m".to_string()];
                    e.query_position(coords, Some((t0(), t0())), Some(&parameters), None, None)
                })
                .await
                .unwrap_or_else(|e| panic!("{mode}, {coords}: {e:?}"));
                let value = answer[0].ranges["t2m"].values[0];
                if value != Some(2.0) {
                    wrong.push(format!("{mode}, inserted {order:?}, {coords}: {value:?}"));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "C-upper (2.0) answers every request, got:\n{}",
        wrong.join("\n")
    );
    exec(&client, schema, "DROP SCHEMA __S__ CASCADE;").await;
}
