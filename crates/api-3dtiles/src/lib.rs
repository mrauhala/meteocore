//! OGC 3D Tiles HTTP API (#349).
//!
//! Serves volumetric weather data — radar polar volumes today — as OGC 3D
//! Tiles, from any collection implementing [`ds_core::volume::VolumeEngine`].
//! Like the other API crates, it depends only on `ds-core` + the encoder
//! (`ds-3dtiles`) and `ds-render` (for the colour ramp), never an engine crate;
//! the engine registry is keyed by collection id and swapped via `ArcSwap`.
//!
//! Routes (mounted under `/3dtiles` by the server):
//! - `GET /collections/{id}/tileset.json` (`?representation=points|isosurface`)
//! - `GET /collections/{id}/content.pnts` — point-cloud content
//! - `GET /collections/{id}/content.glb` — isosurface-mesh content
//! - `GET /` · `/collections` · `/collections/{id}` · `/viewer` (+ `/viewer.js`)

pub mod cache;
pub mod error;
pub mod handlers;
pub mod quantity;

pub use cache::{content_cache_metrics, resize_content_cache};
pub use error::Tiles3dError;
pub use handlers::{AppState, TilesState3d, CONTENT_SLOTS};
pub use quantity::{default_point_colormap, quantity_styles, QuantityStyle, QuantityStyles};

use error::get_accepting;
use handlers::{FORMAT_PARAMETERS, TILESET_PARAMETERS, VOXEL_PARAMETERS};

use axum::routing::get;
use axum::Router;

/// Build the 3D Tiles API router.
pub fn router(state: AppState) -> Router {
    Router::new()
        // A query parameter a data or metadata route does not take is a 400
        // naming it (`get_accepting`). The viewer page and its script are
        // static: the page's own script reads its query.
        .route(
            "/",
            get_accepting(handlers::landing_page, FORMAT_PARAMETERS),
        )
        .route("/viewer", get(handlers::get_viewer))
        .route("/viewer.js", get(handlers::get_viewer_js))
        .route("/viewer/viewer.js", get(handlers::get_viewer_js))
        .route(
            "/collections",
            get_accepting(handlers::collections, FORMAT_PARAMETERS),
        )
        .route(
            "/collections/{id}",
            get_accepting(handlers::collection, FORMAT_PARAMETERS),
        )
        .route(
            "/collections/{id}/tileset.json",
            get_accepting(handlers::get_tileset, TILESET_PARAMETERS),
        )
        .route(
            "/collections/{id}/content.pnts",
            get_accepting(handlers::get_content, TILESET_PARAMETERS),
        )
        .route(
            "/collections/{id}/content.glb",
            get_accepting(handlers::get_content_glb, TILESET_PARAMETERS),
        )
        // True-voxel tileset (#351): its own sub-path so the implicit-tiling
        // `{level}/{x}/{y}/{z}` content/subtree URIs resolve relatively.
        .route(
            "/collections/{id}/voxel/tileset.json",
            get_accepting(handlers::get_voxel_tileset, VOXEL_PARAMETERS),
        )
        .route(
            "/collections/{id}/voxel/subtrees/{*tile}",
            get_accepting(handlers::get_voxel_subtree, VOXEL_PARAMETERS),
        )
        .route(
            "/collections/{id}/voxel/content/{*tile}",
            get_accepting(handlers::get_voxel_content, VOXEL_PARAMETERS),
        )
        .with_state(state)
}
