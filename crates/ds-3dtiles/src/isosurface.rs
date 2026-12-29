//! Isosurface meshing of a [`ds_core::volume::VoxelGrid`] into glTF 2.0 binary
//! (`.glb`) triangle-mesh content for OGC 3D Tiles (#357).
//!
//! Unlike the draft `EXT_primitive_voxels` voxel path (#351 — experimental, in
//! flux, CesiumJS ≥1.127 only), an isosurface is a **plain glTF triangle mesh**:
//! it renders in *any* 3D Tiles 1.1 client, so it is the verifiable way to show
//! the 3-D structure of a radar volume (storm shells / echo tops at a chosen
//! reflectivity threshold).
//!
//! ## Why marching *tetrahedra*, not marching cubes
//!
//! Marching cubes needs a hand-transcribed 256-case edge/triangle table where a
//! single wrong entry yields holes or non-manifold junk that's only visible when
//! rendered. Marching *tetrahedra* needs **no table**: a tetrahedron is the
//! complete graph K4, so *every* pair of corners is an edge, and the iso-surface
//! crosses exactly `|inside| · |outside|` edges (3 → one triangle, 4 → a quad =
//! two triangles). The topology is correct by construction — the right property
//! when the output can't be eyeballed at encode time. Each cube is split into 6
//! tetrahedra by the Kuhn/Freudenthal decomposition along its main diagonal.
//!
//! ## Geometry
//!
//! The grid is cylindrical (radar-native): `radius` = ground range, `angle` =
//! azimuth, `height` = metres above the antenna. A surface vertex lands at a
//! fractional cell index, which maps to physical (ground, azimuth, height) with
//! the **same cell-centre convention the engine sampled with** — sample `i`
//! along an `n`-cell axis spanning `[lo, hi]` sits at `lo + (i + 0.5)(hi−lo)/n` —
//! then to a geographic point via [`ds_core::geo::destination_point`] and to
//! ECEF via [`ds_core::geo::geodetic_to_ecef`]. Positions are stored relative to
//! the antenna ECEF (the tile `transform`) and pre-rotated Z-up→Y-up, because a
//! 3D Tiles runtime applies the inverse Y-up→Z-up to glTF content (this is the
//! flip the `.pnts` path deliberately avoids; here the content *is* glTF).
//!
//! ## Clear air vs unmeasured (`NaN`)
//!
//! A radar volume stores `NaN` for both "the radar saw nothing" (clear air) and
//! "the radar couldn't see here" (cone of silence / beyond range) — they are
//! indistinguishable in the grid. The `background` parameter of
//! [`encode_isosurface_glb`] decides how `NaN` corners behave: `None` skips any
//! tetrahedron touching one (open surface — never fabricates), while `Some(bg)`
//! treats them as the below-threshold value `bg`, **sealing** the surface into
//! solid blobs by assuming absence of echo where unmeasured. Sealing is the
//! sensible default for a reflectivity shell (otherwise echo→clear-air
//! boundaries render as open vertical "curtains" instead of closed domes).

use crate::color::linear_factor;
use crate::quantize::{quantize_normal, MeshBuffer, PositionQuantizer, EXTENSION};
use crate::Tiles3dError;
use ds_core::geo::{destination_point, geodetic_to_ecef};
use ds_core::volume::VoxelGrid;
use ds_render::ColorMap;
use serde_json::json;

/// Cap on emitted triangles. The mesh is indexed (#382): 12 bytes of `u32`
/// indices per triangle (6 as `u16`) plus 12 bytes (`POSITION`+`NORMAL`, #517)
/// per unique vertex — marching-tet surfaces share each crossing vertex ~5–6
/// ways, so this bounds the encode buffer at roughly 55 MB typical, ~145 MB in
/// the no-sharing worst case. A radar reflectivity shell is far smaller; exceeding the cap means the
/// threshold is too low or the grid too fine — fail loudly rather than allocate
/// unbounded.
const MAX_TRIANGLES: usize = 3_000_000;

/// glTF primitive mode `TRIANGLES`.
const MODE_TRIANGLES: u32 = 4;

/// Cube-corner offsets `(Δradius, Δangle, Δheight)`, indexed by the standard
/// corner numbering `bit0=Δr, bit1=Δa, bit2=Δh`.
const CORNER: [[usize; 3]; 8] = [
    [0, 0, 0], // 0
    [1, 0, 0], // 1
    [0, 1, 0], // 2
    [1, 1, 0], // 3
    [0, 0, 1], // 4
    [1, 0, 1], // 5
    [0, 1, 1], // 6
    [1, 1, 1], // 7
];

/// Kuhn/Freudenthal split of the cube into 6 tetrahedra, all sharing the main
/// diagonal 0–7 (one tet per axis-permutation path from corner 0 to corner 7).
/// They partition the cube exactly, so the surface is watertight across cube
/// boundaries.
const TETS: [[usize; 4]; 6] = [
    [0, 1, 3, 7],
    [0, 1, 5, 7],
    [0, 2, 3, 7],
    [0, 2, 6, 7],
    [0, 4, 5, 7],
    [0, 4, 6, 7],
];

/// One nested isosurface shell: the iso-value to extract plus the RGBA the
/// shell's material gets. Alpha < 255 makes the material **alpha-blended**
/// (`alphaMode: "BLEND"`), so an opaque core shows through translucent outer
/// envelopes (#363). Build a conventional set with [`nested_shells`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IsoShell {
    /// Iso-value in the grid's physical units (e.g. dBZ).
    pub threshold: f64,
    /// Shell material colour `[r, g, b, a]`, 0–255.
    pub color: [u8; 4],
}

/// Build the conventional "onion-skin" shell set from `thresholds` (any order —
/// sorted internally): each shell is coloured by `colormap` at its threshold,
/// with alpha ramped from translucent (outermost / lowest threshold) to opaque
/// (innermost / highest), so the intense core glows through the weaker
/// envelope. The returned shells are in ascending-threshold order. A single
/// threshold yields one fully opaque shell — identical to
/// [`encode_isosurface_glb`]'s classic look. The one policy both the API layer
/// and the demo use, kept here so they can't drift.
pub fn nested_shells(thresholds: &[f64], colormap: &dyn ColorMap) -> Vec<IsoShell> {
    // The alpha ramp keys off ascending rank (outermost = lowest threshold),
    // so sort internally — self-enforcing, rather than a caller contract whose
    // violation would only show as quietly-inverted translucency. No caller
    // depends on positional correspondence with the input (the encoder
    // re-sorts shells for draw order anyway).
    let mut sorted = thresholds.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    sorted
        .into_iter()
        .enumerate()
        .map(|(i, threshold)| {
            let mut color = colormap.color(Some(threshold));
            // Outer 35% opacity → inner fully opaque (linear in shell index, not
            // threshold value, so the steps read evenly however the thresholds
            // are spaced). n == 1 stays opaque.
            color[3] = if n <= 1 {
                255
            } else {
                let frac = 0.35 + 0.65 * (i as f64) / ((n - 1) as f64);
                (frac * 255.0).round() as u8
            };
            IsoShell { threshold, color }
        })
        .collect()
}

/// Accumulates an **indexed** triangle mesh with **smooth vertex normals**
/// (#382): vertices are interned by exact position (the marching-tet topology
/// computes a shared edge crossing from the same corner values, so most shared
/// vertices are bit-identical), each accumulating the area-weighted outward face
/// normal of every triangle that touches it. [`MeshBuilder::quantized`] merges
/// the rest and normalizes, once `min`/`max` are known. Indexed +
/// smooth replaces the old non-indexed flat-shaded soup, killing the faceted
/// "crumpled paper" look and shrinking the `.glb` by the vertex-sharing factor.
struct MeshBuilder {
    positions: Vec<f32>,  // xyz per unique vertex
    normal_acc: Vec<f64>, // xyz accumulated area-weighted outward face normals
    indices: Vec<u32>,    // 3 per triangle, wound to match the outward normal
    /// Position bit-pattern → vertex index (exact match — see struct doc).
    vertex_ids: std::collections::HashMap<[u32; 3], u32>,
    min: [f32; 3],
    max: [f32; 3],
}

impl MeshBuilder {
    fn new() -> Self {
        Self {
            positions: Vec::new(),
            normal_acc: Vec::new(),
            indices: Vec::new(),
            vertex_ids: std::collections::HashMap::new(),
            min: [f32::INFINITY; 3],
            max: [f32::NEG_INFINITY; 3],
        }
    }

    /// Intern a vertex position, returning its index (new vertices update
    /// `min`/`max` and get a zeroed normal accumulator).
    fn vertex(&mut self, p: [f32; 3]) -> u32 {
        let key = [p[0].to_bits(), p[1].to_bits(), p[2].to_bits()];
        if let Some(&i) = self.vertex_ids.get(&key) {
            return i;
        }
        let i = (self.positions.len() / 3) as u32;
        self.vertex_ids.insert(key, i);
        for (k, &c) in p.iter().enumerate() {
            self.positions.push(c);
            if c < self.min[k] {
                self.min[k] = c;
            }
            if c > self.max[k] {
                self.max[k] = c;
            }
        }
        self.normal_acc.extend_from_slice(&[0.0; 3]);
        i
    }

    /// Append one triangle, with its face normal oriented outward. `out_ref` is
    /// a point on the OUTSIDE of the surface (the tet's outside-corner centroid);
    /// the outward direction is `out_ref − triangle_centroid`. The marching-tet
    /// cases don't emit a consistent winding on their own, so without this ~half
    /// the faces would have inward normals and render with inverted lighting;
    /// here the winding is flipped to match outward, and the **unnormalized**
    /// (= area-weighted) outward face normal is accumulated onto each corner
    /// vertex for the smooth-shading pass. Skips degenerate (zero-area)
    /// triangles so no `NaN` reaches the accumulators. `budget` is
    /// the number of triangles the whole `.glb` may still take, shared by every
    /// shell of the encode; errors with [`Tiles3dError::TooLarge`] once spent.
    fn push(
        &mut self,
        budget: &mut usize,
        p0: [f32; 3],
        p1: [f32; 3],
        p2: [f32; 3],
        out_ref: [f32; 3],
    ) -> Result<(), Tiles3dError> {
        let u = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let v = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
        let mut n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        // NaN-safe degenerate check: a non-finite `len` fails `is_finite`, a
        // zero-area sliver fails `> 0.0` — both are dropped, so no `NaN`
        // reaches the accumulators.
        if !len.is_finite() || len <= 0.0 {
            return Ok(()); // degenerate sliver (zero area) — drop it
        }
        // Outward = from the triangle's own centroid toward the outside ref.
        let centroid = [
            (p0[0] + p1[0] + p2[0]) / 3.0,
            (p0[1] + p1[1] + p2[1]) / 3.0,
            (p0[2] + p1[2] + p2[2]) / 3.0,
        ];
        let outward = [
            out_ref[0] - centroid[0],
            out_ref[1] - centroid[1],
            out_ref[2] - centroid[2],
        ];
        // Orient outward: if the geometric normal points the wrong way, flip the
        // normal AND the winding (swap p1/p2) so both stay consistent.
        let dot = n[0] * outward[0] + n[1] * outward[1] + n[2] * outward[2];
        let (a, b, c) = if dot < 0.0 {
            n = [-n[0], -n[1], -n[2]];
            (p0, p2, p1)
        } else {
            (p0, p1, p2)
        };

        *budget = budget
            .checked_sub(1)
            .ok_or(Tiles3dError::TooLarge("isosurface triangles"))?;
        for p in [a, b, c] {
            let i = self.vertex(p);
            self.indices.push(i);
            // `n` is the unnormalized cross product (|n| = 2·area), so summing
            // it IS the area-weighted average — big faces steer the shared
            // vertex normal more than slivers, the standard smoothing weight.
            for (k, &nk) in n.iter().enumerate() {
                self.normal_acc[i as usize * 3 + k] += f64::from(nk);
            }
        }
        Ok(())
    }

    /// The mesh with its positions quantized and one smooth normal per vertex.
    ///
    /// Vertices that land on the same quantized position become one, their
    /// normals summed, and a triangle left with fewer than three distinct corners
    /// is dropped. So crossings that differ only in rounding are shared too.
    ///
    /// All face normals are outward-oriented, so they can only cancel at a
    /// non-manifold pinch (two blobs touching at a point) — such a vertex falls
    /// back to +Y rather than emitting a zero/NaN normal (invalid glTF).
    fn quantized(&self, quantizer: &PositionQuantizer) -> QuantizedMesh {
        let mut positions: Vec<[i16; 3]> = Vec::new();
        let mut normal_acc: Vec<[f64; 3]> = Vec::new();
        let mut ids = std::collections::HashMap::new();
        let vertices = self.positions.as_chunks::<3>().0.iter();
        let merged: Vec<u32> = vertices
            .zip(self.normal_acc.as_chunks::<3>().0)
            .map(|(&position, normal)| {
                let position = quantizer.quantize(position);
                let id = *ids.entry(position).or_insert_with(|| {
                    positions.push(position);
                    normal_acc.push([0.0; 3]);
                    positions.len() as u32 - 1
                });
                for (sum, c) in normal_acc[id as usize].iter_mut().zip(normal) {
                    *sum += c;
                }
                id
            })
            .collect();
        let triangles = self.indices.as_chunks::<3>().0.iter();
        let indices = triangles
            .map(|t| t.map(|i| merged[i as usize]))
            .filter(|[a, b, c]| a != b && b != c && a != c)
            .flatten()
            .collect();
        let normals = normal_acc
            .into_iter()
            .map(|n| {
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len > 0.0 {
                    n.map(|c| (c / len) as f32)
                } else {
                    [0.0, 1.0, 0.0]
                }
            })
            .collect();
        QuantizedMesh {
            positions,
            normals,
            indices,
        }
    }
}

/// A shell as its primitive stores it ([`MeshBuilder::quantized`]).
struct QuantizedMesh {
    positions: Vec<[i16; 3]>,
    normals: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

/// Map a fractional cell index `(fr, fa, fh)` to a glTF-space position (metres),
/// relative to `rtc` (the antenna ECEF) and pre-rotated Z-up→Y-up.
pub(crate) fn index_to_gltf_pos(
    grid: &VoxelGrid,
    rtc: [f64; 3],
    fr: f64,
    fa: f64,
    fh: f64,
) -> [f32; 3] {
    let [n_r, n_a, n_h] = grid.dims;
    // Same cell-centre convention as the engine's sampler: sample i sits at
    // lo + (i + 0.5)(hi − lo)/n. Fractional i interpolates linearly between
    // cell centres.
    let ground = grid.radius_range[0]
        + (fr + 0.5) * (grid.radius_range[1] - grid.radius_range[0]) / n_r as f64;
    let azimuth =
        grid.angle_range[0] + (fa + 0.5) * (grid.angle_range[1] - grid.angle_range[0]) / n_a as f64;
    let height = grid.height_range[0]
        + (fh + 0.5) * (grid.height_range[1] - grid.height_range[0]) / n_h as f64;

    let (lon, lat) = destination_point(
        grid.origin_lon,
        grid.origin_lat,
        ground,
        azimuth.to_degrees(),
    );
    let e = geodetic_to_ecef(lon, lat, grid.origin_height + height);
    let dx = (e[0] - rtc[0]) as f32;
    let dy = (e[1] - rtc[1]) as f32;
    let dz = (e[2] - rtc[2]) as f32;
    // Z-up (ECEF offset) → glTF Y-up: a runtime re-applies Y-up→Z-up, so
    // (x, y, z)_zup must be stored as (x, z, −y). Net effect: world = rtc + ECEF
    // offset. (The `.pnts` path stores ECEF-native and skips this because pnts
    // is not glTF.)
    [dx, dz, -dy]
}

/// Interpolated surface vertex on the edge between cube corners `a` and `b`
/// (each `0..8`, indexing `cvals`/`cidx`). The interpolation is symmetric in
/// `a`/`b`, so callers need only name the edge, not which end is inside.
fn crossing(
    grid: &VoxelGrid,
    rtc: [f64; 3],
    threshold: f64,
    cvals: &[f64; 8],
    cidx: &[[f64; 3]; 8],
    a: usize,
    b: usize,
) -> [f32; 3] {
    let (va, vb) = (cvals[a], cvals[b]);
    // One end is inside (>= threshold), the other outside (< threshold), so
    // va != vb and t ∈ [0, 1] (t = 1 only when threshold == vb exactly, placing
    // the vertex on corner b — geometrically valid).
    let t = ((threshold - va) / (vb - va)).clamp(0.0, 1.0);
    let fr = cidx[a][0] + t * (cidx[b][0] - cidx[a][0]);
    let fa = cidx[a][1] + t * (cidx[b][1] - cidx[a][1]);
    let fh = cidx[a][2] + t * (cidx[b][2] - cidx[a][2]);
    index_to_gltf_pos(grid, rtc, fr, fa, fh)
}

/// Mesh one tetrahedron (`tet` = 4 cube-corner indices) at the current isovalue,
/// pushing 0–2 triangles into `mesh`. Skips the tet if any corner is `NaN`.
#[allow(clippy::too_many_arguments)]
fn march_tet(
    mesh: &mut MeshBuilder,
    budget: &mut usize,
    grid: &VoxelGrid,
    rtc: [f64; 3],
    threshold: f64,
    cvals: &[f64; 8],
    cidx: &[[f64; 3]; 8],
    tet: [usize; 4],
) -> Result<(), Tiles3dError> {
    // Any nodata corner ⇒ skip (don't fabricate surface across a gap).
    if tet.iter().any(|&c| !cvals[c].is_finite()) {
        return Ok(());
    }
    // Local tet indices (0..4) split into inside / outside. Fixed-size arrays +
    // length counters, not `Vec`s — `march_tet` runs millions of times per
    // encode (≈ cubes × 6), so a per-call heap allocation would dominate.
    let mut inside = [0usize; 4];
    let mut outside = [0usize; 4];
    let (mut ni, mut no) = (0usize, 0usize);
    for (k, &c) in tet.iter().enumerate() {
        if cvals[c] >= threshold {
            inside[ni] = k;
            ni += 1;
        } else {
            outside[no] = k;
            no += 1;
        }
    }
    if ni == 0 || no == 0 {
        return Ok(()); // tet fully inside or outside — no surface
    }
    let cross = |a_local: usize, b_local: usize| {
        crossing(
            grid,
            rtc,
            threshold,
            cvals,
            cidx,
            tet[a_local],
            tet[b_local],
        )
    };
    // The marching-tet cases don't produce a consistent winding, so give
    // `MeshBuilder::push` a reference point on the OUTSIDE of the surface — the
    // outside-corner centroid, in glTF space — and it orients each face's normal
    // to point from the triangle toward it (outward, toward lower values). Only
    // ONE glTF projection per tet (the inside-centroid round-trip the earlier
    // version did was redundant: push already has the triangle's own centroid).
    let oc = {
        let mut s = [0.0_f64; 3];
        for &k in &outside[..no] {
            let p = cidx[tet[k]];
            for d in 0..3 {
                s[d] += p[d];
            }
        }
        [s[0] / no as f64, s[1] / no as f64, s[2] / no as f64]
    };
    let out_ref = index_to_gltf_pos(grid, rtc, oc[0], oc[1], oc[2]);

    match (ni, no) {
        (1, 3) | (3, 1) => {
            // One odd corner vs three: the surface is the triangle on the three
            // edges from the odd corner to the others.
            let (odd, rest) = if ni == 1 {
                (inside[0], &outside)
            } else {
                (outside[0], &inside)
            };
            mesh.push(
                budget,
                cross(odd, rest[0]),
                cross(odd, rest[1]),
                cross(odd, rest[2]),
                out_ref,
            )
        }
        (2, 2) => {
            // Two vs two: the surface is a quad on the four crossing edges.
            // Order its corners around the perimeter so the two triangles don't
            // self-intersect: (a–c, b–c, b–d, a–d) — consecutive edges share an
            // endpoint, forming a proper cycle. (We always fan from q0; picking
            // the shorter diagonal would give marginally better aspect ratios on
            // the mildly non-planar projected quad — a follow-up if vertex
            // sharing lands, negligible at radar grid scale.)
            let (a, b) = (inside[0], inside[1]);
            let (c, d) = (outside[0], outside[1]);
            let q0 = cross(a, c);
            let q1 = cross(b, c);
            let q2 = cross(b, d);
            let q3 = cross(a, d);
            mesh.push(budget, q0, q1, q2, out_ref)?;
            mesh.push(budget, q0, q2, q3, out_ref)
        }
        _ => unreachable!("a tetrahedron has exactly 4 corners"),
    }
}

/// The scalar field the shells are marched on: the grid's values sealed with
/// `background`, if any, and lightly smoothed (#381).
///
/// Radar echo is cellular (each cell a local reflectivity maximum), so a shell
/// extracted from the raw grid inherits the cell lattice as stair-steps along
/// the contour — worst at range, where 1° azimuth bins are km-wide. 2 passes
/// (sigma ≈ 1 cell) round the contour without erasing storm-core structure (the
/// voxel ray-march uses 4 — see `crate::smoothing` — but a mesh shows its
/// lattice less than a volume seen from inside).
///
/// `NaN` handling follows the sealing decision: with a `background` the field
/// is sealed FIRST and the dense blur runs over finite values only; without
/// one, the NaN-aware blur keeps unmeasured cells `NaN` (still skipped by the
/// march) and never bleeds them into real echo — the open-boundary semantics
/// (#360) survive the smoothing. One blur, shared by every shell.
fn smoothed_field(grid: &VoxelGrid, background: Option<f64>) -> Vec<f32> {
    const SMOOTH_PASSES: usize = 2;
    match background {
        Some(bg) => {
            let sealed = grid
                .values
                .iter()
                .map(|&v| if v.is_finite() { v } else { bg as f32 })
                .collect();
            crate::smoothing::smooth_grid(sealed, grid.dims, SMOOTH_PASSES)
        }
        None => {
            crate::smoothing::smooth_grid_nan_aware(grid.values.clone(), grid.dims, SMOOTH_PASSES)
        }
    }
}

/// The height cells of one column that reach `threshold`, as
/// `(lowest, highest)`, or `None` when none does. `NaN` never does.
fn cells_reaching(column: &[f32], threshold: f64) -> Option<(usize, usize)> {
    let reaches = |v: &f32| f64::from(*v) >= threshold;
    let lowest = column.iter().position(reaches)?;
    let highest = column.iter().rposition(reaches)?;
    Some((lowest, highest))
}

/// March every shell over `field` (the sealed or `NaN`-aware smoothed grid
/// values) in **one** traversal of the cubes (#516), one mesh per shell in
/// `shells` order.
///
/// The cubes a shell crosses are visited in the order a traversal of its own
/// would visit them, so its vertex and triangle order, and thus the `.glb`
/// bytes, do not depend on the other shells. `budget` bounds the triangles of
/// all shells together.
///
/// A surface needs a corner at or above the threshold, so the cubes between
/// four columns that all stay below the lowest threshold are never visited, nor
/// are those above or below the cells that reach it (#386). A typical shell
/// fills a small part of the cylinder, so this skips most of the grid.
fn march_shells(
    grid: &VoxelGrid,
    rtc: [f64; 3],
    field: &[f32],
    shells: &[IsoShell],
    mut budget: usize,
) -> Result<Vec<(MeshBuilder, [u8; 4])>, Tiles3dError> {
    let [n_r, n_a, n_h] = grid.dims;
    let mut meshes: Vec<(MeshBuilder, [u8; 4])> = shells
        .iter()
        .map(|s| (MeshBuilder::new(), s.color))
        .collect();
    if n_h < 2 {
        return Ok(meshes); // no cubes (and `chunks_exact` takes no zero)
    }
    let lowest_threshold = shells
        .iter()
        .map(|s| s.threshold)
        .fold(f64::INFINITY, f64::min);
    let reaching: Vec<Option<(usize, usize)>> = field
        .chunks_exact(n_h)
        .map(|column| cells_reaching(column, lowest_threshold))
        .collect();

    // The angular seam (i_a = n_a−1 → 0) is not wrapped in v1, so a
    // one-cell-wide gap remains at azimuth 0; acceptable for a visualisation
    // shell (a closed radar volume is rarely intersected exactly there).
    for i_r in 0..n_r.saturating_sub(1) {
        for i_a in 0..n_a.saturating_sub(1) {
            let column = i_r * n_a + i_a;
            let Some((low, high)) = [column, column + 1, column + n_a, column + n_a + 1]
                .iter()
                .filter_map(|&c| reaching[c])
                .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
            else {
                continue;
            };
            // Cube `i_h` has its corners in cells `i_h` and `i_h + 1`.
            for i_h in low.saturating_sub(1)..=high.min(n_h - 2) {
                let mut cvals = [0.0_f64; 8];
                let mut cidx = [[0.0_f64; 3]; 8];
                let (mut cube_min, mut cube_max) = (f64::INFINITY, f64::NEG_INFINITY);
                for (c, off) in CORNER.iter().enumerate() {
                    let (ir, ia, ih) = (i_r + off[0], i_a + off[1], i_h + off[2]);
                    // A `NaN` here means unmeasured with no seal: `min`/`max`
                    // ignore it, and `march_tet` skips the tets touching it.
                    let v = f64::from(field[grid.index(ir, ia, ih)]);
                    cube_min = cube_min.min(v);
                    cube_max = cube_max.max(v);
                    cvals[c] = v;
                    cidx[c] = [ir as f64, ia as f64, ih as f64];
                }
                for (shell, (mesh, _)) in shells.iter().zip(&mut meshes) {
                    let threshold = shell.threshold;
                    // Wholly inside or wholly outside this shell: no surface.
                    if cube_max < threshold || cube_min >= threshold {
                        continue;
                    }
                    for tet in TETS {
                        march_tet(mesh, &mut budget, grid, rtc, threshold, &cvals, &cidx, tet)?;
                    }
                }
            }
        }
    }
    Ok(meshes)
}

/// Encode a [`VoxelGrid`] as a 3D Tiles **isosurface** at `threshold` (in the
/// grid's physical units, e.g. dBZ), as a glTF 2.0 binary (`.glb`) triangle
/// mesh shaded a single `color` (`[r, g, b, a]`, 0–255) — typically the
/// colormap colour at `threshold`, i.e. "the 20 dBZ shell".
///
/// The scalar field is lightly smoothed before marching (#381 — see
/// `crate::smoothing`), so the shell follows the echo, not the cell lattice;
/// expect extracted values to deviate from the raw grid by up to the
/// cell-to-cell contrast near sharp gradients and clamped grid edges.
///
/// ## `background` — sealing the surface against clear air
///
/// A radar volume stores **`NaN` for both** "the radar looked and saw nothing"
/// (clear air, *undetect*) and "the radar couldn't see here" (cone of silence /
/// beyond range, *nodata*) — the engine can't tell them apart in the grid. With
/// `background = None`, any tetrahedron touching a `NaN` corner is skipped, so
/// the surface **does not close** where echo meets clear air → open vertical
/// walls/blades, not solid blobs.
///
/// `background = Some(bg)` (with `bg < threshold`) treats every `NaN` corner as
/// the value `bg`, i.e. **assumes absence of echo** wherever the radar didn't
/// report one. The surface then seals into closed blobs. This never *invents*
/// echo (it assumes the conservative direction — no reflectivity); its only
/// cost is that a surface also caps at the true coverage boundary (the narrow
/// cone of silence above the antenna and the max-range cylinder), which is the
/// standard "no echo where unmeasured" convention every radar 3-D view uses.
/// For a reflectivity shell pass e.g. `Some(-32.0)` (the dBZ floor).
/// Distinguishing *undetect* from *nodata* in the engine sampler (so only the
/// real cone of silence stays open) is a follow-up.
///
/// Returns [`Tiles3dError::Empty`] when no cell straddles the threshold (an
/// empty surface — caller maps to 404), [`Tiles3dError::NonFinite`] for a
/// non-finite `threshold`/origin/`background`, and [`Tiles3dError::TooLarge`]
/// past [`MAX_TRIANGLES`]. Pair with [`tileset_json_glb`], which carries the
/// antenna ECEF as the tile `transform`.
pub fn encode_isosurface_glb(
    grid: &VoxelGrid,
    threshold: f64,
    color: [u8; 4],
    background: Option<f64>,
) -> Result<Vec<u8>, Tiles3dError> {
    encode_isosurfaces_glb(grid, &[IsoShell { threshold, color }], background)
}

/// Encode **nested multi-threshold isosurfaces** (#363): one glTF primitive per
/// [`IsoShell`], all in a single `.glb`, each with its own material. A shell
/// whose alpha is < 255 gets `alphaMode: "BLEND"`, so e.g. an opaque 50 dBZ
/// storm core glows through translucent 35/20 dBZ envelopes — the "onion-skin"
/// of storm intensity. [`nested_shells`] builds the conventional shell set from
/// a threshold list + colormap.
///
/// Shells are emitted **innermost-first** (sorted by threshold, descending)
/// regardless of input order: glTF imposes no draw order, but when a renderer's
/// back-to-front translucency sort ties — and nested shells share nearly the
/// same bounding-sphere centre, so it does — primitive order is the tie-break,
/// and inner-before-outer blends correctly from outside (CesiumJS render-
/// verified). The scalar field is smoothed **once** and all shells are marched in
/// one traversal of the grid (#516), so an extra shell costs only its own
/// surface.
///
/// A shell whose threshold is above all data is **skipped** (a weak storm has
/// no 50 dBZ core — the outer shells still render); only when *every* shell is
/// empty does this return [`Tiles3dError::Empty`] (and an empty `shells` slice
/// is likewise `Empty`). `threshold`/`background` validation is per
/// [`encode_isosurface_glb`], with `background` required to sit strictly below
/// the *lowest* threshold. The [`MAX_TRIANGLES`] cap bounds the **sum** across
/// shells. Callers should de-duplicate thresholds (a duplicate yields two
/// identical primitives).
pub fn encode_isosurfaces_glb(
    grid: &VoxelGrid,
    shells: &[IsoShell],
    background: Option<f64>,
) -> Result<Vec<u8>, Tiles3dError> {
    if shells.is_empty() {
        return Err(Tiles3dError::Empty);
    }
    if shells.iter().any(|s| !s.threshold.is_finite()) {
        return Err(Tiles3dError::NonFinite("threshold"));
    }
    // Innermost (highest threshold) first — the translucency draw-order
    // tie-break (see the doc above). Total order is safe: all finite.
    let mut shells: Vec<IsoShell> = shells.to_vec();
    shells.sort_by(|a, b| b.threshold.total_cmp(&a.threshold));
    let min_threshold = shells.last().expect("non-empty").threshold;
    // A `Some` background must be finite (else it acts like `None` — a NaN fill
    // leaves the corner non-finite → tet skipped) AND representable as `f32`
    // (the seal narrows `bg as f32`; an out-of-range f64 would cast to ±inf and
    // propagate through the dense blur) AND strictly below every threshold
    // (else unmeasured cells would seal as *inside* that shell, inverting it).
    if let Some(bg) = background {
        if !bg.is_finite() || bg.abs() > f64::from(f32::MAX) {
            return Err(Tiles3dError::NonFinite("background"));
        }
        if bg >= min_threshold {
            return Err(Tiles3dError::BackgroundNotBelowThreshold {
                background: bg,
                threshold: min_threshold,
            });
        }
    }
    let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
    if rtc.iter().any(|c| !c.is_finite()) {
        return Err(Tiles3dError::NonFinite("rtc_center"));
    }
    let field = smoothed_field(grid, background);
    let mut meshes = march_shells(grid, rtc, &field, &shells, MAX_TRIANGLES)?;
    // A shell with no surface (threshold above all data) is skipped, not an
    // error — a weak storm has no 50 dBZ core but its 20/35 shells render.
    meshes.retain(|(mesh, _)| !mesh.indices.is_empty());
    if meshes.is_empty() {
        return Err(Tiles3dError::Empty);
    }
    build_glb(&meshes)
}

/// Assemble a `.glb` from one or more accumulated shells: a single mesh with
/// one **indexed** primitive + one material per shell (in slice order =
/// innermost-first), all sharing one BIN buffer. A shell colour with alpha
/// < 255 gets `alphaMode: "BLEND"` (the glTF default OPAQUE ignores alpha
/// entirely).
fn build_glb(meshes: &[(MeshBuilder, [u8; 4])]) -> Result<Vec<u8>, Tiles3dError> {
    // One quantization for all shells, since they share the mesh's node.
    let (mut min, mut max) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for (mesh, _) in meshes {
        for k in 0..3 {
            min[k] = min[k].min(mesh.min[k]);
            max[k] = max[k].max(mesh.max[k]);
        }
    }
    let quantizer = PositionQuantizer::new(min, max);

    // BIN buffer: per shell, POSITION, NORMAL, then indices.
    let mut buffer = MeshBuffer::default();
    let mut primitives = Vec::with_capacity(meshes.len());
    let mut materials = Vec::with_capacity(meshes.len());
    for (mesh, color) in meshes {
        let mesh = mesh.quantized(&quantizer);
        // A shell smaller than a quantization step has nothing left to draw.
        if mesh.indices.is_empty() {
            continue;
        }
        let position = buffer.positions(&mesh.positions);
        let normal = buffer.normals(mesh.normals.iter().map(|&n| quantize_normal(n)));
        let index = buffer.indices(&mesh.indices, mesh.positions.len());
        let mut material = json!({
            "pbrMetallicRoughness": {
                "baseColorFactor": linear_factor(*color),
                "metallicFactor": 0.0,
                "roughnessFactor": 1.0,
            },
            // Normals are oriented outward in `MeshBuilder::push`, so lighting
            // is correct from the front; `doubleSided` is belt-and-suspenders
            // for grazing/back views (and any residual ambiguous quad) — and
            // load-bearing for a translucent shell, whose back faces are
            // visible through the front by design.
            "doubleSided": true,
        });
        // Translucent shell → alpha-blend; the glTF default (OPAQUE) ignores
        // the baseColorFactor alpha entirely. Opaque shells stay OPAQUE so
        // they keep depth-writing (BLEND everywhere would make even the solid
        // core depth-sorted, for no benefit).
        if color[3] < 255 {
            material["alphaMode"] = json!("BLEND");
        }
        primitives.push(json!({
            "attributes": { "POSITION": position, "NORMAL": normal },
            "indices": index,
            "material": materials.len(),
            "mode": MODE_TRIANGLES,
        }));
        materials.push(material);
    }
    if primitives.is_empty() {
        return Err(Tiles3dError::Empty);
    }

    let gltf = json!({
        "asset": { "version": "2.0", "generator": "MeteoCore ds-3dtiles isosurface" },
        "extensionsUsed": [EXTENSION],
        "extensionsRequired": [EXTENSION],
        "scene": 0,
        "scenes": [ { "nodes": [0] } ],
        "nodes": [ quantizer.node() ],
        "meshes": [ { "primitives": primitives } ],
        "materials": materials,
        "accessors": buffer.accessors,
        "bufferViews": buffer.views,
        "buffers": [ { "byteLength": buffer.bin.len() } ],
    });

    // Shared GLB assembler: 4-byte chunk padding + `u32`-checked total length +
    // a serialize-error path instead of an `expect` panic. The BIN is already
    // 4-aligned, so the helper's padding is a no-op here.
    crate::assemble_glb(&gltf, buffer.bin)
}

/// Build the `tileset.json` for an isosurface `.glb`. Like
/// [`crate::tileset_json_for_region`] but for glTF content, which (unlike
/// `.pnts`) carries no embedded origin — so the antenna ECEF (`rtc_center`) is
/// the tile **`transform`** (a pure translation), placing the mesh's
/// antenna-relative positions at their true global location.
///
/// The `region` bounding volume stays geodetic (EPSG:4979) and is *not* affected
/// by the transform, per the 3D Tiles spec. Same `content_uri`/region/finite
/// validation and load-bearing non-zero `geometricError` as the `.pnts` tileset.
pub fn tileset_json_glb(
    region: [f64; 6],
    content_uri: &str,
    rtc_center: [f64; 3],
) -> Result<String, Tiles3dError> {
    // Reuse the shared content-URI + region validation, building on the tileset
    // `Value` directly (no serialize-then-reparse) and injecting the transform
    // (the only glTF-specific addition).
    if rtc_center.iter().any(|c| !c.is_finite()) {
        return Err(Tiles3dError::NonFinite("rtc_center"));
    }
    let mut tileset = crate::tileset_value_for_region(region, content_uri)?;
    let [cx, cy, cz] = rtc_center;
    // Column-major 4×4: identity rotation, translation = antenna ECEF.
    tileset["root"]["transform"] =
        json!([1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, cx, cy, cz, 1.0]);
    Ok(serde_json::to_string_pretty(&tileset).expect("tileset serializes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quantize::test_util;

    /// A small grid whose value is a function of height only, so a horizontal
    /// isosurface is a clean cylindrical sheet (predictable, easy to assert).
    /// `value(i_h) = i_h` so threshold 1.5 separates the lower two height layers
    /// from the upper ones.
    fn ramp_grid(n_r: usize, n_a: usize, n_h: usize) -> VoxelGrid {
        let mut values = vec![f32::NAN; n_r * n_a * n_h];
        let dims = [n_r, n_a, n_h];
        for i_r in 0..n_r {
            for i_a in 0..n_a {
                for i_h in 0..n_h {
                    values[VoxelGrid::index_of(dims, i_r, i_a, i_h)] = i_h as f32;
                }
            }
        }
        VoxelGrid {
            origin_lon: 24.5,
            origin_lat: 60.5,
            origin_height: 100.0,
            dims,
            radius_range: [0.0, 100_000.0],
            angle_range: [0.0, std::f64::consts::TAU],
            height_range: [0.0, 10_000.0],
            values,
            quantity: "DBZH".into(),
            unit: "dBZ".into(),
        }
    }

    /// Parse a `.glb`: returns (glTF JSON, BIN bytes) after validating the
    /// container structure.
    fn parse_glb(glb: &[u8]) -> (serde_json::Value, Vec<u8>) {
        assert_eq!(&glb[0..4], &0x46546C67u32.to_le_bytes(), "glTF magic");
        assert_eq!(
            u32::from_le_bytes(glb[4..8].try_into().unwrap()),
            2,
            "version"
        );
        let total = u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize;
        assert_eq!(total, glb.len(), "header length == actual length");

        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        assert_eq!(
            &glb[16..20],
            &0x4E4F534Au32.to_le_bytes(),
            "JSON chunk type"
        );
        let json_end = 20 + json_len;
        let json: serde_json::Value =
            serde_json::from_slice(&glb[20..json_end]).expect("glTF JSON parses");

        let bin_len = u32::from_le_bytes(glb[json_end..json_end + 4].try_into().unwrap()) as usize;
        assert_eq!(
            &glb[json_end + 4..json_end + 8],
            &0x004E4942u32.to_le_bytes(),
            "BIN chunk type"
        );
        let bin = glb[json_end + 8..json_end + 8 + bin_len].to_vec();
        assert_eq!(json_len % 4, 0, "JSON chunk 4-aligned");
        assert_eq!(bin_len % 4, 0, "BIN chunk 4-aligned");
        (json, bin)
    }

    #[test]
    fn isosurface_glb_is_wellformed() {
        let grid = ramp_grid(3, 8, 5);
        let glb = encode_isosurface_glb(&grid, 1.5, [255, 0, 0, 255], None).expect("encode");
        let (json, bin) = parse_glb(&glb);

        assert_eq!(json["asset"]["version"], "2.0");
        assert_eq!(json["meshes"][0]["primitives"][0]["mode"], MODE_TRIANGLES);
        assert!(json["materials"][0]["doubleSided"].as_bool().unwrap());

        // POSITION + NORMAL accessors, same non-zero count, POSITION has
        // min/max; the indexed (#382) mesh shares vertices, so the vertex count
        // is well BELOW 3·triangles while the index count is exactly that.
        let pos = &json["accessors"][0];
        let nrm = &json["accessors"][1];
        let idx = &json["accessors"][2];
        let count = pos["count"].as_u64().unwrap();
        assert!(count > 0);
        assert_eq!(nrm["count"].as_u64().unwrap(), count);
        assert_eq!(pos["min"].as_array().unwrap().len(), 3);
        assert_eq!(pos["max"].as_array().unwrap().len(), 3);
        let icount = idx["count"].as_u64().unwrap();
        assert!(icount > 0 && icount % 3 == 0, "indices {icount} = 3·tris");
        assert!(count < icount, "indexed mesh shares vertices");
        assert_eq!(idx["componentType"], 5123, "few vertices take u16 indices");
        assert_eq!(
            json["meshes"][0]["primitives"][0]["indices"]
                .as_u64()
                .unwrap(),
            2
        );

        // BIN holds exactly POSITION (8 B) + NORMAL (4 B) per vertex + the u16
        // indices, padded to 4 bytes.
        let index_bytes = (icount as usize * 2).next_multiple_of(4);
        assert_eq!(bin.len(), count as usize * 12 + index_bytes);
        // The buffer byteLength matches the BIN payload.
        assert_eq!(
            json["buffers"][0]["byteLength"].as_u64().unwrap(),
            bin.len() as u64
        );

        // Normals are unit length, the accessor bounds are the data's own, every
        // index points at a real vertex and no triangle collapsed.
        for n in test_util::normals(&json, &bin, 1) {
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            assert!((len - 1.0).abs() < 0.02, "normal length {len}");
        }
        assert_eq!(pos["min"].as_array().unwrap().len(), 3);
        for k in 0..3 {
            let (min, max) = (&pos["min"][k], &pos["max"][k]);
            assert!(min.as_i64().unwrap() >= -32_767 && max.as_i64().unwrap() <= 32_767);
        }
        for &[a, b, c] in test_util::indices(&json, &bin, 2).as_chunks::<3>().0 {
            assert!(u64::from(a.max(b).max(c)) < count);
            assert!(a != b && b != c && a != c);
        }
    }

    #[test]
    fn isosurface_sits_at_the_expected_height() {
        // value = i_h, threshold 4.5 → the surface is a sheet where the field
        // crosses 4.5, i.e. fractional height index 4.5. With height_range
        // [0,9000] over 9 cells (cell centres 500,1500,…), index 4.5 maps to
        // height (4.5+0.5)·1000 = 5000 m above the origin — and ONLY there,
        // since the field depends solely on height. The pre-march smoothing
        // (#381) preserves a linear ramp exactly except within `passes` (=2)
        // cells of the clamped height ends, so a crossing between cells 4 and 5
        // of 9 is untouched. Use a small 5 km disc so earth-curvature/
        // up-deflection over the span is negligible, then reconstruct each
        // vertex's height above the antenna and assert ≈5000 m.
        let mut grid = ramp_grid(4, 16, 9);
        grid.radius_range = [0.0, 5_000.0];
        grid.height_range = [0.0, 9_000.0];
        let glb = encode_isosurface_glb(&grid, 4.5, [0, 128, 255, 255], None).unwrap();
        let (json, bin) = parse_glb(&glb);

        let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
        let up = {
            let m = (rtc[0] * rtc[0] + rtc[1] * rtc[1] + rtc[2] * rtc[2]).sqrt();
            [rtc[0] / m, rtc[1] / m, rtc[2] / m] // geocentric up ≈ local up
        };
        let positions = test_util::positions(&json, &bin, 0);
        assert!(!positions.is_empty(), "surface has vertices");
        for v in positions {
            // Invert the stored Z-up→Y-up flip: glTF (x,y,z) → ECEF offset
            // (x,−z,y); height above antenna = offset · up.
            let offset = [v[0], -v[2], v[1]];
            let h = offset[0] * up[0] + offset[1] * up[1] + offset[2] * up[2];
            assert!((h - 5000.0).abs() < 50.0, "vertex height {h} ≉ 5000 m");
        }
    }

    #[test]
    fn isosurface_normals_point_outward() {
        // value = i_h increases with height, so inside (>= 1.5) is the UPPER
        // region and "outward" (toward lower values) is DOWNWARD. Every stored
        // face normal must therefore have a negative geocentric-up component —
        // this is the orientation fix (without it ~half would point up/inward).
        let mut grid = ramp_grid(4, 16, 5);
        grid.radius_range = [0.0, 5_000.0]; // small disc → up ≈ geocentric up
        let glb = encode_isosurface_glb(&grid, 1.5, [0, 128, 255, 255], None).unwrap();
        let (json, bin) = parse_glb(&glb);

        let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
        let m = (rtc[0] * rtc[0] + rtc[1] * rtc[1] + rtc[2] * rtc[2]).sqrt();
        let up = [rtc[0] / m, rtc[1] / m, rtc[2] / m];
        let normals = test_util::normals(&json, &bin, 1);
        assert!(!normals.is_empty(), "surface has normals");
        for n in normals {
            // Invert the Y-up flip: glTF normal (x,y,z) → ECEF (x,−z,y).
            let ne = [n[0], -n[2], n[1]];
            let up_comp = ne[0] * up[0] + ne[1] * up[1] + ne[2] * up[2];
            assert!(
                up_comp < 0.0,
                "normal must point outward (down): up={up_comp}"
            );
        }
    }

    #[test]
    fn empty_when_threshold_above_all_data() {
        let grid = ramp_grid(3, 8, 5); // values 0..4
        assert!(matches!(
            encode_isosurface_glb(&grid, 100.0, [255, 0, 0, 255], None),
            Err(Tiles3dError::Empty)
        ));
    }

    #[test]
    fn nodata_corners_do_not_fabricate_surface_without_background() {
        // With background = None, a grid that is all-NaN except a single isolated
        // finite cell can form no tetrahedron with all-finite corners → no surface
        // (NaN corners are skipped, not fabricated into a 1-cell blob).
        let mut grid = ramp_grid(3, 8, 5);
        grid.values.iter_mut().for_each(|v| *v = f32::NAN);
        let i = grid.index(1, 4, 2);
        grid.values[i] = 50.0;
        assert!(matches!(
            encode_isosurface_glb(&grid, 1.5, [255, 0, 0, 255], None),
            Err(Tiles3dError::Empty)
        ));
    }

    #[test]
    fn open_surface_meshes_crossings_inside_finite_region_only() {
        // background = None with a crossing entirely INSIDE the finite region:
        // a 40 dBZ core wrapped in a finite 0 dBZ shell, all surrounded by NaN.
        // The NaN-aware pre-smoothing must keep the finite 40↔0 crossing intact
        // (no erosion from the NaN surroundings) and the mesher must emit the
        // surface there while still skipping every NaN-touching tetrahedron —
        // closing the gap between the smoothing unit tests and the mesher.
        let mut grid = ramp_grid(10, 16, 10);
        grid.values.iter_mut().for_each(|v| *v = f32::NAN);
        // Finite shell (0 dBZ) spanning r/h 1..9, a 3..13…
        for ir in 1..9 {
            for ia in 3..13 {
                for ih in 1..9 {
                    let idx = grid.index(ir, ia, ih);
                    grid.values[idx] = 0.0;
                }
            }
        }
        // …with a 40 dBZ core in its middle. The 40↔0 crossing must sit
        // ≥ SMOOTH_PASSES (= 2) finite cells from any NaN: the NaN-aware blur
        // renormalizes over finite neighbours, so finite cells within `passes`
        // cells of the open boundary shift toward their finite neighbours — a
        // crossing closer than that could move or vanish. If SMOOTH_PASSES is
        // bumped, widen the shell margin here to match.
        for ir in 3..7 {
            for ia in 6..10 {
                for ih in 3..7 {
                    let idx = grid.index(ir, ia, ih);
                    grid.values[idx] = 40.0;
                }
            }
        }
        let glb = encode_isosurface_glb(&grid, 20.0, [0, 200, 0, 255], None)
            .expect("crossing inside the finite region must mesh without a background");
        let (json, _bin) = parse_glb(&glb);
        let count = json["accessors"][0]["count"].as_u64().unwrap();
        let icount = json["accessors"][2]["count"].as_u64().unwrap();
        assert!(count > 0, "open surface has vertices: {count}");
        assert!(
            icount > 0 && icount % 3 == 0,
            "open surface has triangles: {icount}"
        );
    }

    #[test]
    fn background_seals_echo_surrounded_by_clear_air() {
        // A compact echo core embedded in NaN (clear air). With background = None
        // the surface can't close (Empty). With background = Some(below-threshold),
        // the NaN corners are treated as no-echo and the surface seals into a
        // closed blob — exactly the fix for the "curtains" artifact.
        let mut grid = ramp_grid(8, 16, 8);
        grid.values.iter_mut().for_each(|v| *v = f32::NAN);
        // A 4×4×4 finite >threshold core in the interior, rest NaN. Big enough
        // that the pre-march smoothing (2 passes against the sealed −32 floor)
        // leaves its centre well above the 20 dBZ threshold (a 2×2×2 core would
        // smooth entirely below it — physical echoes span many cells).
        for ir in 2..6 {
            for ia in 6..10 {
                for ih in 2..6 {
                    let idx = grid.index(ir, ia, ih);
                    grid.values[idx] = 40.0;
                }
            }
        }
        // No finite-<threshold neighbours, so without a background it can't close.
        assert!(matches!(
            encode_isosurface_glb(&grid, 20.0, [0, 200, 0, 255], None),
            Err(Tiles3dError::Empty)
        ));
        // With a background floor below the threshold, it seals into a real mesh.
        let glb = encode_isosurface_glb(&grid, 20.0, [0, 200, 0, 255], Some(-32.0))
            .expect("sealed surface");
        let (json, _bin) = parse_glb(&glb);
        let count = json["accessors"][0]["count"].as_u64().unwrap();
        let icount = json["accessors"][2]["count"].as_u64().unwrap();
        assert!(count > 0, "sealed blob has vertices: {count}");
        assert!(
            icount > 0 && icount % 3 == 0,
            "sealed blob has triangles: {icount}"
        );
    }

    #[test]
    fn non_finite_threshold_or_background_is_rejected() {
        let grid = ramp_grid(3, 8, 5);
        assert!(matches!(
            encode_isosurface_glb(&grid, f64::NAN, [0, 0, 0, 255], None),
            Err(Tiles3dError::NonFinite("threshold"))
        ));
        // A Some(non-finite) background is rejected (would silently act like None).
        assert!(matches!(
            encode_isosurface_glb(&grid, 1.5, [0, 0, 0, 255], Some(f64::INFINITY)),
            Err(Tiles3dError::NonFinite("background"))
        ));
        // A finite f64 beyond f32 range is rejected too (the seal narrows to
        // f32, so 1e39 would cast to -inf and poison the dense blur).
        assert!(matches!(
            encode_isosurface_glb(&grid, 1.5, [0, 0, 0, 255], Some(-1e39)),
            Err(Tiles3dError::NonFinite("background"))
        ));
    }

    #[test]
    fn background_not_below_threshold_is_rejected() {
        // background >= threshold would seal NaN cells as INSIDE the surface,
        // inverting it — reject rather than return a meaningless mesh.
        let grid = ramp_grid(3, 8, 5);
        for bg in [20.0_f64, 25.0] {
            assert!(
                matches!(
                    encode_isosurface_glb(&grid, 20.0, [0, 0, 0, 255], Some(bg)),
                    Err(Tiles3dError::BackgroundNotBelowThreshold {
                        background,
                        threshold,
                    }) if background == bg && threshold == 20.0
                ),
                "background {bg} >= threshold 20 must be rejected"
            );
        }
        // Strictly below is accepted (the ramp has values 0..4, so 1.5 yields a
        // surface; background −32 < 1.5).
        assert!(encode_isosurface_glb(&grid, 1.5, [0, 0, 0, 255], Some(-32.0)).is_ok());
    }

    #[test]
    fn nested_shells_ramp_alpha_outer_translucent_inner_opaque() {
        use ds_render::{BuiltinColormap, LutColorMap};
        let cm = LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 95.0);
        // Single threshold → one fully opaque shell (the classic look).
        let one = nested_shells(&[20.0], &cm);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].color[3], 255);
        // Three thresholds → alpha strictly ascending, innermost opaque,
        // outermost at the 35% floor.
        let three = nested_shells(&[20.0, 35.0, 50.0], &cm);
        assert_eq!(three.len(), 3);
        assert_eq!(three[0].color[3], (0.35f64 * 255.0).round() as u8);
        assert!(three[0].color[3] < three[1].color[3]);
        assert!(three[1].color[3] < three[2].color[3]);
        assert_eq!(three[2].color[3], 255);
        // RGB comes from the colormap at each threshold.
        for s in &three {
            let c = cm.color(Some(s.threshold));
            assert_eq!(&s.color[..3], &c[..3]);
        }
        // Input order doesn't matter — sorted internally, so an unsorted list
        // can't quietly invert the translucency ramp.
        assert_eq!(nested_shells(&[50.0, 20.0, 35.0], &cm), three);
    }

    #[test]
    fn multi_shell_glb_emits_one_blended_primitive_per_shell_innermost_first() {
        // value = i_h (0..4), so thresholds 1.5 and 3.5 each yield a horizontal
        // sheet. Pass the shells OUTERMOST-first to prove the encoder re-sorts
        // to innermost-first (the translucency draw-order tie-break).
        let grid = ramp_grid(3, 8, 5);
        let outer = IsoShell {
            threshold: 1.5,
            color: [0, 255, 0, 90],
        };
        let inner = IsoShell {
            threshold: 3.5,
            color: [255, 0, 0, 255],
        };
        let glb = encode_isosurfaces_glb(&grid, &[outer, inner], None).expect("encode");
        let (json, bin) = parse_glb(&glb);

        let prims = json["meshes"][0]["primitives"].as_array().unwrap();
        assert_eq!(prims.len(), 2, "one primitive per shell");
        let materials = json["materials"].as_array().unwrap();
        assert_eq!(materials.len(), 2, "one material per shell");

        // Primitive 0 = the INNER (3.5, opaque red) shell despite input order.
        let m0 = &materials[prims[0]["material"].as_u64().unwrap() as usize];
        let m1 = &materials[prims[1]["material"].as_u64().unwrap() as usize];
        let c0 = m0["pbrMetallicRoughness"]["baseColorFactor"]
            .as_array()
            .unwrap();
        assert_eq!(c0[0].as_f64().unwrap(), 1.0, "inner shell is red");
        assert_eq!(c0[3].as_f64().unwrap(), 1.0, "inner shell opaque");
        // Opaque shell: no alphaMode (glTF default OPAQUE keeps depth-writes).
        assert!(m0.get("alphaMode").is_none());
        // Outer shell: translucent → BLEND, alpha 90/255.
        assert_eq!(m1["alphaMode"], "BLEND");
        let c1 = m1["pbrMetallicRoughness"]["baseColorFactor"]
            .as_array()
            .unwrap();
        assert!((c1[3].as_f64().unwrap() - 90.0 / 255.0).abs() < 1e-9);
        assert!(m1["doubleSided"].as_bool().unwrap());

        // Per-shell accessors/bufferViews tile the BIN exactly:
        // POSITION+NORMAL+indices per shell (#382 — indexed), counts > 0,
        // total bytes == bin length.
        let accessors = json["accessors"].as_array().unwrap();
        assert_eq!(accessors.len(), 6);
        let mut total = 0usize;
        for p in prims {
            let pos = &accessors[p["attributes"]["POSITION"].as_u64().unwrap() as usize];
            let nrm = &accessors[p["attributes"]["NORMAL"].as_u64().unwrap() as usize];
            let idx = &accessors[p["indices"].as_u64().unwrap() as usize];
            let count = pos["count"].as_u64().unwrap();
            let icount = idx["count"].as_u64().unwrap();
            assert!(count > 0);
            assert!(icount > 0 && icount % 3 == 0);
            assert_eq!(nrm["count"].as_u64().unwrap(), count);
            // 8 B + 4 B per vertex, u16 indices padded to 4 bytes (#517).
            total += count as usize * 12 + (icount as usize * 2).next_multiple_of(4);
        }
        assert_eq!(total, bin.len(), "BIN holds exactly the shells' data");
    }

    #[test]
    fn empty_shell_is_skipped_but_others_render() {
        // 100 is above all data (values 0..4) → that shell is skipped, the 1.5
        // shell still renders: a weak storm without a 50 dBZ core must still
        // show its outer envelope.
        let grid = ramp_grid(3, 8, 5);
        let shells = [
            IsoShell {
                threshold: 1.5,
                color: [0, 255, 0, 90],
            },
            IsoShell {
                threshold: 100.0,
                color: [255, 0, 0, 255],
            },
        ];
        let glb = encode_isosurfaces_glb(&grid, &shells, None).expect("encode");
        let (json, _bin) = parse_glb(&glb);
        assert_eq!(json["meshes"][0]["primitives"].as_array().unwrap().len(), 1);
        // All shells empty → Empty (and so is an empty shell list).
        assert!(matches!(
            encode_isosurfaces_glb(
                &grid,
                &[IsoShell {
                    threshold: 100.0,
                    color: [0, 0, 0, 255]
                }],
                None
            ),
            Err(Tiles3dError::Empty)
        ));
        assert!(matches!(
            encode_isosurfaces_glb(&grid, &[], None),
            Err(Tiles3dError::Empty)
        ));
    }

    #[test]
    fn multi_shell_background_must_be_below_lowest_threshold() {
        let grid = ramp_grid(3, 8, 5);
        let shells = [
            IsoShell {
                threshold: 1.5,
                color: [0, 255, 0, 90],
            },
            IsoShell {
                threshold: 3.5,
                color: [255, 0, 0, 255],
            },
        ];
        // bg = 2.0 sits below the inner threshold but NOT below the outer one —
        // rejected against the lowest.
        assert!(matches!(
            encode_isosurfaces_glb(&grid, &shells, Some(2.0)),
            Err(Tiles3dError::BackgroundNotBelowThreshold { threshold, .. }) if threshold == 1.5
        ));
        assert!(encode_isosurfaces_glb(&grid, &shells, Some(-32.0)).is_ok());
    }

    #[test]
    fn tileset_glb_carries_translation_transform_and_region() {
        let region = [0.42, 1.05, 0.44, 1.07, 100.0, 12_000.0];
        let rtc = [3_000_000.0, 1_000_000.0, 5_000_000.0];
        let s = tileset_json_glb(region, "content.glb", rtc).expect("tileset");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert!(v["geometricError"].as_f64().unwrap() > 0.0, "load-bearing");
        assert_eq!(v["root"]["content"]["uri"], "content.glb");
        let t = v["root"]["transform"].as_array().unwrap();
        assert_eq!(t.len(), 16);
        // Translation is the last column (indices 12,13,14) in column-major.
        assert_eq!(t[12].as_f64().unwrap(), 3_000_000.0);
        assert_eq!(t[13].as_f64().unwrap(), 1_000_000.0);
        assert_eq!(t[14].as_f64().unwrap(), 5_000_000.0);
        // Region passes straight through, unaffected by the transform.
        assert_eq!(
            v["root"]["boundingVolume"]["region"][0].as_f64().unwrap(),
            0.42
        );
    }

    #[test]
    fn tileset_glb_rejects_unsafe_uri_and_bad_region() {
        let rtc = [1.0, 2.0, 3.0];
        assert!(matches!(
            tileset_json_glb([0.0, 0.0, 0.1, 0.1, 0.0, 1.0], "../x.glb", rtc),
            Err(Tiles3dError::InvalidUri(_))
        ));
        // south > north is inverted.
        assert!(matches!(
            tileset_json_glb([0.0, 0.2, 0.1, 0.1, 0.0, 1.0], "content.glb", rtc),
            Err(Tiles3dError::InvalidRegion(_))
        ));
        // Non-finite rtc is rejected.
        assert!(matches!(
            tileset_json_glb(
                [0.0, 0.0, 0.1, 0.1, 0.0, 1.0],
                "content.glb",
                [f64::NAN, 0.0, 0.0]
            ),
            Err(Tiles3dError::NonFinite("rtc_center"))
        ));
    }

    /// Smooth blobs of several strengths over clear air, with unmeasured gaps:
    /// a cone of silence, a missing sector and single cells inside the echo.
    fn storm_grid() -> VoxelGrid {
        let mut grid = ramp_grid(24, 36, 14);
        let blobs = [
            (6.0, 8.0, 3.0, 62.0, 4.0),
            (15.0, 20.0, 6.0, 48.0, 5.0),
            (20.0, 33.0, 12.0, 38.0, 3.0), // reaches the top of the grid
            (10.0, 28.0, 0.0, 30.0, 2.5),  // sits on its floor
        ];
        for i_r in 0..24 {
            for i_a in 0..36 {
                for i_h in 0..14 {
                    let (r, a, h) = (i_r as f64, i_a as f64, i_h as f64);
                    let echo = blobs
                        .iter()
                        .map(|&(br, ba, bh, peak, size)| {
                            let d2 = (r - br).powi(2) + (a - ba).powi(2) + (h - bh).powi(2);
                            (peak + 32.0) * (-d2 / (2.0 * size * size)).exp() - 32.0
                        })
                        .fold(-32.0, f64::max);
                    let unmeasured = h > 3.0 * r + 4.0
                        || (i_a == 18 && i_r > 12)
                        || (i_r * 7 + i_a * 5 + i_h) % 97 == 0;
                    let cell = VoxelGrid::index_of([24, 36, 14], i_r, i_a, i_h);
                    grid.values[cell] = if unmeasured { f32::NAN } else { echo as f32 };
                }
            }
        }
        grid
    }

    /// The marcher before #516: a full traversal per shell, nothing skipped.
    fn march_each_shell_alone(
        grid: &VoxelGrid,
        field: &[f32],
        shells: &[IsoShell],
    ) -> Vec<(MeshBuilder, [u8; 4])> {
        let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
        let [n_r, n_a, n_h] = grid.dims;
        let mut budget = usize::MAX;
        let mut meshes = Vec::new();
        for shell in shells {
            let mut mesh = MeshBuilder::new();
            for i_r in 0..n_r - 1 {
                for i_a in 0..n_a - 1 {
                    for i_h in 0..n_h - 1 {
                        let corners = CORNER.map(|[r, a, h]| [i_r + r, i_a + a, i_h + h]);
                        let cvals = corners.map(|[r, a, h]| f64::from(field[grid.index(r, a, h)]));
                        let cidx = corners.map(|corner| corner.map(|i| i as f64));
                        for tet in TETS {
                            let t = shell.threshold;
                            march_tet(&mut mesh, &mut budget, grid, rtc, t, &cvals, &cidx, tet)
                                .expect("unbounded budget");
                        }
                    }
                }
            }
            meshes.push((mesh, shell.color));
        }
        meshes
    }

    fn shells_at(thresholds: &[f64]) -> Vec<IsoShell> {
        thresholds
            .iter()
            .map(|&threshold| IsoShell {
                threshold,
                color: [threshold as u8, 0, 0, 200],
            })
            .collect()
    }

    /// The content cache's ETags hash these bytes, so the single traversal and
    /// its skipped cubes must give exactly what marching each shell over the
    /// whole grid gave (#516, #386).
    #[test]
    fn one_traversal_gives_the_bytes_of_one_per_shell() {
        let grid = storm_grid();
        for background in [Some(-32.0), None] {
            let field = smoothed_field(&grid, background);
            for thresholds in [
                &[20.0][..],
                &[50.0, 35.0, 20.0],
                &[45.0, 35.0, 20.0, 5.0, -20.0],
            ] {
                let shells = shells_at(thresholds);
                let expected = march_each_shell_alone(&grid, &field, &shells);
                for (mesh, _) in &expected {
                    assert!(!mesh.indices.is_empty(), "every shell has a surface");
                }
                let glb = encode_isosurfaces_glb(&grid, &shells, background).expect("encode");
                assert!(
                    glb == build_glb(&expected).expect("build"),
                    "{thresholds:?} with background {background:?}"
                );
            }
        }
    }

    /// The triangle cap bounds all shells together, whichever spends it.
    #[test]
    fn triangle_budget_is_shared_by_the_shells() {
        let grid = storm_grid();
        let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
        let field = smoothed_field(&grid, Some(-32.0));
        let shells = shells_at(&[35.0, 20.0]);
        let total: usize = march_each_shell_alone(&grid, &field, &shells)
            .iter()
            .map(|(mesh, _)| mesh.indices.len() / 3)
            .sum();
        assert!(march_shells(&grid, rtc, &field, &shells, total).is_ok());
        assert!(matches!(
            march_shells(&grid, rtc, &field, &shells, total - 1),
            Err(Tiles3dError::TooLarge(_))
        ));
    }

    /// A grid one cell thick along any axis has no cubes, so no surface.
    #[test]
    fn a_grid_without_cubes_is_empty() {
        for (n_r, n_a, n_h) in [(1, 8, 5), (4, 1, 5), (4, 8, 1), (4, 8, 0)] {
            let grid = ramp_grid(n_r, n_a, n_h);
            assert!(matches!(
                encode_isosurface_glb(&grid, 0.5, [255; 4], None),
                Err(Tiles3dError::Empty)
            ));
        }
    }

    /// Crossings that differ by less than a quantization step become one vertex
    /// with their summed normal, and the sliver between them goes.
    #[test]
    fn vertices_on_one_quantized_position_merge() {
        let mut mesh = MeshBuilder::new();
        let mut budget = usize::MAX;
        let (a, b, c) = (
            [0.0, 0.0, 0.0],
            [100_000.0, 0.0, 0.0],
            [0.0, 0.0, 100_000.0],
        );
        let near_a = [0.01, 0.0, 0.0];
        let above = [0.0, 1.0, 0.0];
        for [p, q, r] in [[a, b, c], [near_a, c, b], [a, near_a, c]] {
            mesh.push(&mut budget, p, q, r, above).unwrap();
        }
        assert_eq!(mesh.positions.len() / 3, 4);
        let merged = mesh.quantized(&PositionQuantizer::new(mesh.min, mesh.max));
        assert_eq!(merged.positions.len(), 3);
        assert_eq!(merged.indices.len(), 6, "the sliver is dropped");
        assert_eq!(merged.normals, [[0.0, 1.0, 0.0]; 3]);
    }

    /// `baseColorFactor` is linear in glTF, the palette colour sRGB.
    #[test]
    fn shell_colour_is_written_as_linear_light() {
        let glb = encode_isosurface_glb(&ramp_grid(3, 8, 5), 1.5, [0, 128, 255, 128], None);
        let (json, _) = parse_glb(&glb.unwrap());
        let factor = &json["materials"][0]["pbrMetallicRoughness"]["baseColorFactor"];
        for (k, expected) in [0.0, 0.215_861, 1.0, 128.0 / 255.0].into_iter().enumerate() {
            assert!(
                (factor[k].as_f64().unwrap() - expected).abs() < 1e-6,
                "{factor}"
            );
        }
    }
}
