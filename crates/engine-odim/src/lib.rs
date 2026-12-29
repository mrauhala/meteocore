//! Native ODIM_H5 weather-radar engine.
//!
//! Reads ODIM_H5 radar data with a pure-Rust HDF5 parser — no `gdalwarp`
//! preprocessing, no `libhdf5` system dependency. Two engines share the
//! reader:
//!
//! - `OdimEngine` — 2-D `COMP` composites (FMI / DMI / SMHI / OPERA), one
//!   pre-projected reflectivity grid per timestep. Implements `MapEngine`
//!   (WMS / Maps / Tiles) and `EdrEngine` (position + area). Source: local
//!   directory or S3.
//! - `PolarVolumeEngine` — native polar volumes (PVOL). Owns the scan,
//!   parse cache, and poll loop for a whole radar *network* and
//!   auto-expands into one collection per radar site, each served by a
//!   cheap `PolarVolumeSiteView` (`MapEngine` + `EdrEngine`) whose
//!   parameters are the bare ODIM quantities. EDR covers position,
//!   locations, area, and trajectory vertical cross-sections; the vertical
//!   dimension is elevation angle. Source: local directory or S3.
//!
//! Composite projections (Stereographic / TM / LAEA / longlat) use the
//! minimal PROJ-string parser in `proj.rs`.

pub mod catalog;
pub mod cells;
pub mod edr;
pub mod engine;
mod layout;
pub mod pixel_cache;
pub mod proj;
pub mod pvol;
pub mod quantities;
pub mod read_budget;
pub mod reader;
mod scan_metrics;
mod sites;
pub mod volume_engine;
pub mod voxel_diagnostics;

pub use cells::{cell_set_cache_metrics, resize_cell_set_cache};
pub use engine::{composite_cache_metrics, resize_composite_cache, EngineError, OdimEngine};
pub use pixel_cache::PixelCache;
pub use scan_metrics::ScanMetrics;
pub use sites::SiteSlot;
pub use volume_engine::{
    pixel_cache_metrics, resize_pixel_cache, resize_voxel_grid_cache, voxel_grid_cache_metrics,
    AbortReason, PolarVolumeEngine, PolarVolumeSiteView,
};
