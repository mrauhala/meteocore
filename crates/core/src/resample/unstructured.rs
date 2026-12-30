//! Unstructured source grids: a latitude and longitude for every cell
//! centre and no order among the cells, as icosahedral models (ICON) store
//! their fields.
//!
//! Neither a formula nor an index neighbour takes a point to its cells, so
//! an [`UnstructuredGrid`] prepares the answer once per grid for the nodes
//! of a regular latitude/longitude lattice: for each node, the triangle of
//! cell centres around it and its barycentric weights. [`resample`] then
//! turns a field of cells into a field on the lattice, and everything
//! downstream (maps, meta-tiles, position and area queries) reads that one
//! regular grid, so all of them agree and none projects a pixel or searches
//! for a cell (Critical Rule 5).
//!
//! For a lattice node:
//!
//! 1. the [`NEAREST`] cell centres are found in a k-d tree over unit
//!    vectors, where the antimeridian and the poles are ordinary places;
//! 2. they are projected gnomonically onto the plane tangent to the Earth at
//!    the node, where great circles are straight lines;
//! 3. of the triangles of them that hold the node, the one is taken whose
//!    weighted sum of squared distances to the node is least. By the lifting
//!    map (a Delaunay triangulation is the lower hull of the points raised
//!    to their squared distance) that is the node's Delaunay triangle.
//!
//! Cells on one circle have several Delaunay triangulations, and an
//! icosahedral grid's six cells round a mesh vertex nearly are: which one is
//! taken there is a matter of rounding, and each is as good.
//!
//! A node outside every triangle takes the nearest cell's value within
//! [`EDGE`] of the grid's spacing, else it is off the grid (NaN). A triangle
//! never reaches farther than [`REACH`] spacings, so a hole in the grid
//! stays one.
//!
//! Choose a lattice step near the grid's own spacing: a coarser one skips
//! cells, a finer one only repeats what the triangles say.
//!
//! Memory: 20 bytes per lattice node, held as long as the grid (21 MB for
//! ICON-EU at 0.0625°). Building needs 17 bytes per cell more, and runs on
//! half the cores: about a second for those 1.07 million nodes on eight. A
//! field then takes 2 ms.
//!
//! [`resample`]: UnstructuredGrid::resample

use super::kdtree::KdTree;

/// The most cells, and the most lattice nodes, a grid may have: 16.8
/// million, a 335 MB table.
pub const MAX_NODES: usize = 1 << 24;

/// The cells a node's triangle is looked for among.
const NEAREST: usize = 14;

/// The farthest a triangle's corner lies from the node, in spacings.
pub const REACH: f64 = 4.0;

/// The farthest a node outside every triangle takes its nearest cell's
/// value from, in spacings: the half cell past the outer centres, and the
/// notches between them.
pub const EDGE: f64 = 1.5;

/// How far outside a triangle a node may lie and count as in it, in
/// barycentric units: rounding on a shared side.
const SIDE: f64 = 1e-9;

/// A corner index of a node off the grid.
const NONE: u32 = u32::MAX;

/// A regular latitude/longitude lattice of nodes, north row first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lattice {
    /// The first node's longitude and latitude.
    pub west: f64,
    pub north: f64,
    /// Degrees between nodes, both positive: eastward, southward.
    pub dx: f64,
    pub dy: f64,
    pub nx: usize,
    pub ny: usize,
}

/// What one lattice node reads: three cells, and the weights of the second
/// and third; the first has the rest, and is the heaviest.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stencil {
    cells: [u32; 3],
    weights: [f32; 2],
}

impl Stencil {
    const OFF_GRID: Self = Self::single(NONE);

    const fn single(cell: u32) -> Self {
        Self {
            cells: [cell; 3],
            weights: [0.0; 2],
        }
    }
}

/// An unstructured grid's cells on a regular lattice.
pub struct UnstructuredGrid {
    lattice: Lattice,
    cells: usize,
    stencils: Vec<Stencil>,
}

impl std::fmt::Debug for UnstructuredGrid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnstructuredGrid")
            .field("lattice", &self.lattice)
            .field("cells", &self.cells)
            .finish_non_exhaustive()
    }
}

impl UnstructuredGrid {
    /// The grid of cell centres at `lon`, `lat` (degrees), read on a lattice
    /// of `step` degrees over their extent, its nodes at multiples of the
    /// step. Runs for seconds on a grid of a million cells: call it where a
    /// poll may block, never for a request.
    pub fn new(lon: &[f32], lat: &[f32], step: f64) -> Result<Self, String> {
        let cells = lon.len();
        if cells != lat.len() {
            return Err(format!("{cells} longitudes but {} latitudes", lat.len()));
        }
        if !(3..=MAX_NODES).contains(&cells) {
            return Err(format!("{cells} cells, not 3 to {MAX_NODES}"));
        }
        if !(step.is_finite() && step > 0.0 && step <= 10.0) {
            return Err(format!("a lattice step of {step} degrees"));
        }
        let valid = |(&lon, &lat): (&f32, &f32)| lon.abs() <= 360.0 && lat.abs() <= 90.0;
        if !lon.iter().zip(lat).all(valid) {
            return Err("a cell centre is not a longitude and latitude in degrees".into());
        }
        let xyz: Vec<[f32; 3]> = lon
            .iter()
            .zip(lat)
            .map(|(&lon, &lat)| unit(f64::from(lon), f64::from(lat)).map(|c| c as f32))
            .collect();
        let tree = KdTree::new(&xyz);
        let spacing = spacing(&tree, &xyz);
        if spacing <= 0.0 {
            return Err("the cell centres coincide".into());
        }
        let lattice = lattice(lon, lat, step, spacing.to_degrees())?;
        let mut stencils = vec![Stencil::OFF_GRID; lattice.nx * lattice.ny];
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2));
        let rows = lattice.ny.div_ceil(threads);
        std::thread::scope(|scope| {
            for (part, chunk) in stencils.chunks_mut(rows * lattice.nx).enumerate() {
                let (tree, xyz) = (&tree, &xyz);
                scope.spawn(move || {
                    for (k, stencil) in chunk.iter_mut().enumerate() {
                        let row = part * rows + k / lattice.nx;
                        let lon = lattice.west + (k % lattice.nx) as f64 * lattice.dx;
                        let lat = lattice.north - row as f64 * lattice.dy;
                        *stencil = find(tree, xyz, lon, lat, spacing);
                    }
                });
            }
        });
        Ok(Self {
            lattice,
            cells,
            stencils,
        })
    }

    pub fn lattice(&self) -> &Lattice {
        &self.lattice
    }

    /// The number of cells a field has.
    pub fn cells(&self) -> usize {
        self.cells
    }

    /// The table's bytes on the heap.
    pub fn heap_bytes(&self) -> u64 {
        (self.stencils.capacity() * std::mem::size_of::<Stencil>()) as u64
    }

    /// `field`, one value per cell in the grid's order, on the lattice, row
    /// by row. NaN is no data: a node with such a corner takes its heaviest
    /// corner's value, so a gap is neither smeared nor widened. `None` when
    /// `field` is not this grid's.
    pub fn resample(&self, field: &[f32]) -> Option<Vec<f32>> {
        if field.len() != self.cells {
            return None;
        }
        let value = |stencil: &Stencil| {
            let [a, b, c] = stencil.cells;
            if a == NONE {
                return f32::NAN;
            }
            let [a, b, c] = [a, b, c].map(|cell| f64::from(field[cell as usize]));
            let [wb, wc] = stencil.weights.map(f64::from);
            // From the first corner, so equal corners give their value.
            let blended = a + wb * (b - a) + wc * (c - a);
            if blended.is_nan() {
                a as f32
            } else {
                blended as f32
            }
        };
        Some(self.stencils.iter().map(value).collect())
    }
}

fn unit(lon: f64, lat: f64) -> [f64; 3] {
    let (sin_lon, cos_lon) = lon.to_radians().sin_cos();
    let (sin_lat, cos_lat) = lat.to_radians().sin_cos();
    [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat]
}

/// The median distance from a cell to its nearest neighbour, in radians,
/// over at most a few thousand cells spread through the grid.
fn spacing(tree: &KdTree, xyz: &[[f32; 3]]) -> f64 {
    let every = xyz.len().div_ceil(4096);
    let mut nearest: Vec<f64> = xyz
        .iter()
        .step_by(every)
        .filter_map(|&cell| {
            let (found, n) = tree.nearest_n::<2>(xyz, cell.map(f64::from), 4.0);
            (n == 2).then(|| found[1].0.sqrt())
        })
        .collect();
    let middle = nearest.len() / 2;
    *nearest.select_nth_unstable_by(middle, f64::total_cmp).1
}

/// The lattice of `step` over the cells' extent.
fn lattice(lon: &[f32], lat: &[f32], step: f64, spacing: f64) -> Result<Lattice, String> {
    let (south, north) = lat
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &lat| {
            (lo.min(lat), hi.max(lat))
        });
    // The cells' longitudes are the circle less its widest gap.
    let mut around: Vec<f64> = lon
        .iter()
        .map(|&lon| f64::from(lon).rem_euclid(360.0))
        .collect();
    around.sort_unstable_by(f64::total_cmp);
    let mut start = around[0];
    let mut gap = around[0] + 360.0 - around[around.len() - 1];
    for pair in around.windows(2) {
        if pair[1] - pair[0] > gap {
            (start, gap) = (pair[1], pair[1] - pair[0]);
        }
    }
    let circle = gap <= REACH * step.max(spacing);
    // Rounding in the source must not lose the outermost row.
    let within = 1e-3;
    let (west, dx, nx) = if circle {
        let nx = (360.0 / step).round();
        (-180.0, 360.0 / nx, nx as usize)
    } else {
        let start = if start >= 180.0 { start - 360.0 } else { start };
        let first = (start / step - within).ceil();
        let last = ((start + 360.0 - gap) / step + within).floor();
        (first * step, step, (last - first).max(-1.0) as usize + 1)
    };
    // A ring of cells round a pole holds it.
    let holds = |distance: f64| circle && distance <= REACH * spacing;
    let (south, north) = (f64::from(south), f64::from(north));
    let top = if holds(90.0 - north) { 90.0 } else { north };
    let bottom = if holds(south + 90.0) { -90.0 } else { south };
    let first = (top / step + within).floor();
    let last = (bottom / step - within).ceil();
    let ny = (first - last).max(-1.0) as usize + 1;
    if nx < 2 || ny < 2 || nx.saturating_mul(ny) > MAX_NODES {
        return Err(format!(
            "a lattice step of {step} degrees gives {nx} x {ny} nodes, not 2 x 2 to {MAX_NODES}"
        ));
    }
    Ok(Lattice {
        west,
        north: first * step,
        dx,
        dy: step,
        nx,
        ny,
    })
}

/// What the node at `lon`, `lat` reads.
fn find(tree: &KdTree, xyz: &[[f32; 3]], lon: f64, lat: f64, spacing: f64) -> Stencil {
    let node = unit(lon, lat);
    let reach = REACH * spacing;
    let (near, n) = tree.nearest_n::<NEAREST>(xyz, node, reach * reach);
    if n == 0 {
        return Stencil::OFF_GRID;
    }
    // The tangent plane's axes: east and north.
    let (sin_lon, cos_lon) = lon.to_radians().sin_cos();
    let (sin_lat, cos_lat) = lat.to_radians().sin_cos();
    let east = [-sin_lon, cos_lon, 0.0];
    let up = [-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat];
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let mut plane = [[0.0; 2]; NEAREST];
    for (point, &(_, cell)) in plane.iter_mut().zip(&near[..n]) {
        let v = xyz[cell as usize].map(f64::from);
        let depth = dot(v, node);
        *point = [dot(v, east) / depth, dot(v, up) / depth];
    }
    let mut best: Option<(f64, [usize; 3], [f64; 3])> = None;
    for i in 0..n {
        for j in i + 1..n {
            for k in j + 1..n {
                let [a, b, c] = [plane[i], plane[j], plane[k]];
                let cross = |p: [f64; 2], q: [f64; 2]| p[0] * q[1] - p[1] * q[0];
                // Twice the areas the node, at the origin, makes with the
                // sides; their sum is twice the triangle's.
                let parts = [cross(b, c), cross(c, a), cross(a, b)];
                let area = parts[0] + parts[1] + parts[2];
                if area.abs() < 1e-6 * spacing * spacing {
                    continue;
                }
                let weights = parts.map(|part| part / area);
                if weights.iter().any(|&weight| weight < -SIDE) {
                    continue;
                }
                let square = |p: [f64; 2]| p[0] * p[0] + p[1] * p[1];
                let lift = weights[0] * square(a) + weights[1] * square(b) + weights[2] * square(c);
                if best.is_none_or(|(least, ..)| lift < least) {
                    best = Some((lift, [i, j, k], weights));
                }
            }
        }
    }
    let Some((_, corners, weights)) = best else {
        let (d2, cell) = near[0];
        return if d2.sqrt() <= EDGE * spacing {
            Stencil::single(cell)
        } else {
            Stencil::OFF_GRID
        };
    };
    let mut corners: [(f64, u32); 3] =
        std::array::from_fn(|i| (weights[i].clamp(0.0, 1.0), near[corners[i]].1));
    corners.sort_by(|a, b| b.0.total_cmp(&a.0));
    Stencil {
        cells: corners.map(|(_, cell)| cell),
        weights: [corners[1].0 as f32, corners[2].0 as f32],
    }
}

#[cfg(test)]
mod tests;
