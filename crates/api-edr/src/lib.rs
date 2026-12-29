pub mod caching;
pub(crate) mod csv;
mod datetime_list;
mod error_pages;
mod executor;
pub(crate) mod geojson;
pub mod handlers;
mod html;
pub mod items;
pub mod params;
pub(crate) mod plot_convert;
mod query_form;
pub mod response;
mod response_budget;

use api_common::errors::{format_only_get, get_accepting};
use axum::routing::get;
use axum::Router;

use handlers::AppState;

/// The EDR response memory budget's (reserved bytes, capacity bytes,
/// rejected responses), for `/metrics` (#1041).
pub use response_budget::metrics as response_budget_metrics;

/// The most instants of a `datetime` list answered at once (#1522).
pub use datetime_list::INSTANT_CONCURRENCY;

pub fn router(state: AppState) -> Router {
    // Reads the budget's environment at startup, where a retired variable
    // is reported.
    response_budget::init();
    let router = Router::new()
        // Every route below answers a query parameter it does not take with a
        // 400 naming it (#605). A handler whose query is a struct, or that
        // reads only `f`, is routed with its accepted names; `/collections`,
        // `/locations`, `/cube`, `/items` and `/instances` check their raw
        // pairs themselves.
        .route("/", format_only_get(handlers::landing_page))
        .route("/api", format_only_get(handlers::api_definition))
        .route("/api/docs", get(handlers::api_docs))
        .route("/api/docs/{asset}", get(handlers::api_docs_asset))
        .route("/conformance", format_only_get(handlers::conformance))
        .route("/collections", get(handlers::collections))
        .route("/collections/{id}", format_only_get(handlers::collection))
        .route("/collections/{id}/locations", get(handlers::locations))
        .route(
            "/collections/{id}/locations/{loc_id}",
            get_accepting(handlers::location_query, params::LOCATION_PARAMETERS),
        )
        .route(
            "/collections/{id}/position",
            get_accepting(handlers::position_query, params::POSITION_PARAMETERS),
        )
        .route(
            "/collections/{id}/area",
            get_accepting(handlers::area_query, params::AREA_PARAMETERS),
        )
        .route(
            "/collections/{id}/radius",
            get_accepting(handlers::radius_query, params::RADIUS_PARAMETERS),
        )
        .route("/collections/{id}/cube", get(handlers::cube_query))
        .route(
            "/collections/{id}/trajectory",
            get_accepting(handlers::trajectory_query, params::TRAJECTORY_PARAMETERS),
        )
        // Items (#928): the collection's FeatureEngine, where it has one.
        .route("/collections/{id}/items", get(items::items))
        .route("/collections/{id}/items/{item_id}", get(items::item))
        // OGC API - EDR instances (forecast model runs; #337). The `{instanceId}`
        // segment name matches the OpenAPI `api_definition()` path parameter.
        .route("/collections/{id}/instances", get(handlers::instances))
        .route(
            "/collections/{id}/instances/{instanceId}",
            format_only_get(handlers::instance),
        )
        .route(
            "/collections/{id}/instances/{instanceId}/position",
            get_accepting(
                handlers::instance_position_query,
                params::POSITION_PARAMETERS,
            ),
        )
        .route(
            "/collections/{id}/instances/{instanceId}/area",
            get_accepting(handlers::instance_area_query, params::AREA_PARAMETERS),
        )
        .route(
            "/collections/{id}/instances/{instanceId}/radius",
            get_accepting(handlers::instance_radius_query, params::RADIUS_PARAMETERS),
        )
        .route(
            "/collections/{id}/instances/{instanceId}/cube",
            get(handlers::instance_cube_query),
        )
        .route(
            "/collections/{id}/instances/{instanceId}/trajectory",
            get_accepting(
                handlers::instance_trajectory_query,
                params::TRAJECTORY_PARAMETERS,
            ),
        )
        // A data query asked for as HTML without its coordinates is
        // answered with its form (#1138), cached like any page.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            query_form::bare_query_form,
        ))
        // Cache-Control + ETag/If-None-Match on every 200 (#499).
        .layer(axum::middleware::from_fn(caching::conditional_get))
        // What an HTML error page adds for a data query (#1132).
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            error_pages::error_detail,
        ))
        .with_state(state.clone());
    // A request that asked for HTML gets its error as a page (#1132).
    error_pages::wrap(router, state, api_common::mounts::EDR)
}
