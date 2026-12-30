//! Fields on an unstructured grid, grid definition template 3.101: ICON's
//! triangular cells.
//!
//! Section 3 names the grid by a UUID and states nothing of where its cells
//! are. The producer publishes their centres as fields of their own on the
//! same grid (DWD: `CLON`, `CLAT`), which a `[grib.files]` source reads once
//! per grid, off the request path ([`crate::files`]). A decode then
//! interpolates the cells onto a regular lat/lon lattice
//! ([`UnstructuredGrid`]), so a [`crate::cache::DecodedGrid`] is a regular
//! grid whatever the message was, and maps and queries read one kind.
//!
//! A field is only ever placed by the grid of its own UUID: on another one,
//! or before its grid is loaded, it is undecodable.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use ds_core::resample::UnstructuredGrid;

use crate::metadata::GridGeometry;

/// Grid definition template 3.101, a general unstructured grid.
pub(crate) const TEMPLATE: u16 = 101;

/// Section 3 of the template, in octets.
pub(crate) const SECTION_LENGTH: usize = 35;

/// Which cells a message's values belong to: the grid's UUID and which of
/// its points (octet 19, the grid in reference: cell centres, corners or
/// edges).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MeshId {
    uuid: [u8; 16],
    points: u8,
}

impl MeshId {
    /// The grid `grid_def` names, when it is of template 3.101.
    pub(crate) fn of(grid_def: &grib::GridDefinition) -> Option<Self> {
        if grid_def.grid_tmpl_num() != TEMPLATE {
            return None;
        }
        // The payload starts after the section's first five octets.
        let payload = grid_def.iter().as_slice();
        Some(Self {
            points: *payload.get(13)?,
            uuid: payload.get(14..30)?.try_into().ok()?,
        })
    }
}

impl std::fmt::Display for MeshId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.uuid
            .iter()
            .try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// The unstructured grids a source has loaded.
#[derive(Debug, Default)]
pub(crate) struct Meshes(RwLock<BTreeMap<MeshId, Arc<UnstructuredGrid>>>);

impl Meshes {
    pub(crate) fn get(&self, id: MeshId) -> Option<Arc<UnstructuredGrid>> {
        let meshes = self.0.read().unwrap_or_else(|e| e.into_inner());
        meshes.get(&id).cloned()
    }

    pub(crate) fn insert(&self, id: MeshId, grid: UnstructuredGrid) {
        let mut meshes = self.0.write().unwrap_or_else(|e| e.into_inner());
        meshes.insert(id, Arc::new(grid));
    }

    /// Drop every grid but `used`.
    pub(crate) fn retain(&self, used: &BTreeSet<MeshId>) {
        let mut meshes = self.0.write().unwrap_or_else(|e| e.into_inner());
        meshes.retain(|id, _| used.contains(id));
    }

    /// The bounds and cells a decode of a field on `id` has.
    pub(crate) fn geometry(&self, id: MeshId) -> Option<GridGeometry> {
        let grid = self.get(id)?;
        let lattice = grid.lattice();
        GridGeometry::new(
            lattice.nx,
            lattice.ny,
            lattice.west,
            lattice.north,
            lattice.dx,
            -lattice.dy,
        )
    }

    /// The bytes the grids hold.
    pub(crate) fn heap_bytes(&self) -> u64 {
        let meshes = self.0.read().unwrap_or_else(|e| e.into_inner());
        meshes.values().map(|grid| grid.heap_bytes()).sum()
    }
}
