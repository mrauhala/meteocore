//! Echo-Top-Height (ETH) draped-surface meshing of a
//! [`ds_core::volume::VoxelGrid`] into glTF 2.0 `.glb` content (#362).
//!
//! Unlike the isosurface ([`crate::isosurface`]), which extracts a closed shell
//! at one reflectivity value, the echo-top product collapses the volume to a
//! **2-D height field** — for each `(radius, azimuth)` ground column, the
//! highest altitude where reflectivity ≥ a threshold — and drapes it as a single
//! continuous surface, **per-vertex coloured by that height**. It answers "how
//! tall is each storm", the classic forecaster echo-top view, in 3-D.
//!
//! Two encoders off the same per-column echo-top height:
//! - [`encode_echo_top_columns_glb`] — **extruded bins**: one solid box per echo
//!   cell from the ground up to its echo top (walls, flat normals, coloured
//!   ground→top). The preferred 3-D look — grounded, no open edges, the blocky
//!   bins read as a bar field of storm depth.
//! - [`encode_echo_top_glb`] — the thin **draped surface**: a regular grid of
//!   cell-centre columns triangulated into quads (one triangle where only three
//!   corners have a top; clear air is a hole), smooth normals. The flat 2-D
//!   height-field product — cheaper, but floats at echo-top height with no sides.
//!
//! Both draw the same height field, its notches filled ([`echo_tops`], #384).
//!
//! Both reuse the isosurface's cell-index → ground/azimuth/height → ECEF →
//! glTF-Y-up mapping ([`crate::isosurface::index_to_gltf_pos`]) and pair with
//! [`crate::tileset_json_glb`] (antenna-ECEF tile transform).

use crate::isosurface::index_to_gltf_pos;
use crate::Tiles3dError;
use ds_core::geo::geodetic_to_ecef;
use ds_core::volume::VoxelGrid;
use ds_render::ColorMap;
use serde_json::json;

/// glTF component types / mode used here.
const COMPONENT_FLOAT: u32 = 5126; // FLOAT
const COMPONENT_U32: u32 = 5125; // UNSIGNED_INT (indices)
const COMPONENT_U8: u32 = 5121; // UNSIGNED_BYTE (normalized vertex colour)
const MODE_TRIANGLES: u32 = 4;
const TARGET_ARRAY_BUFFER: u32 = 34962;
const TARGET_ELEMENT_ARRAY_BUFFER: u32 = 34963;

/// Cap on emitted triangles — the surface is at most `(n_r-1)·(n_a-1)·2`
/// (≈90k at the default grid), so this is a generous backstop.
const MAX_TRIANGLES: usize = 4_000_000;

/// The fractional height *index* of the echo top in column `(i_r, i_a)`, or
/// `None` if the column has no cell `>= threshold`. The highest cell at/above
/// the threshold defines the top; if the cell *above* it is finite and below
/// the threshold, the crossing is interpolated for a smooth surface (otherwise
/// — top-of-grid or unmeasured above — the cell centre is used).
fn echo_top_index(grid: &VoxelGrid, threshold: f64, i_r: usize, i_a: usize) -> Option<f64> {
    let n_h = grid.dims[2];
    // Highest finite cell at/above the threshold.
    let mut top = None;
    for i_h in (0..n_h).rev() {
        let v = grid.values[grid.index(i_r, i_a, i_h)] as f64;
        if v.is_finite() && v >= threshold {
            top = Some(i_h);
            break;
        }
    }
    let top = top?;
    // Interpolate the threshold crossing toward the cell above, when that cell
    // is finite and below the threshold.
    if top + 1 < n_h {
        let v_top = grid.values[grid.index(i_r, i_a, top)] as f64;
        let v_above = grid.values[grid.index(i_r, i_a, top + 1)] as f64;
        if v_above.is_finite() && v_above < threshold {
            // `top` is the highest cell ≥ threshold, so v_top ≥ threshold >
            // v_above ⇒ the denominator (v_above − v_top) is strictly negative,
            // never zero (so no `v_top > v_above` runtime guard is needed).
            debug_assert!(v_top > v_above);
            let t = ((threshold - v_top) / (v_above - v_top)).clamp(0.0, 1.0);
            return Some(top as f64 + t);
        }
    }
    Some(top as f64)
}

/// The echo-top height field both encoders draw: one fractional height index per
/// column, `i_r · n_a + i_a`, `NaN` where the column has no echo top.
///
/// The raw field steps from cell to cell, which reads as coarse blocks and hard
/// colour edges. So each column is drawn at the **higher** of its measured top and
/// the field smoothed once over radius and azimuth (#384): notches between and
/// shoulders beside higher columns fill in, and no column is ever drawn below
/// what was measured, so peaks stay exact. (Smoothing alone keeps only a quarter
/// of a lone peak's height above its surroundings.)
///
/// Only columns with a top take part: a column without one stays without, so
/// clear air never gains a top.
fn echo_tops(grid: &VoxelGrid, threshold: f64) -> Vec<f32> {
    const SMOOTH_PASSES: usize = 1;
    let [n_r, n_a, _] = grid.dims;
    let mut tops = Vec::with_capacity(n_r * n_a);
    for i_r in 0..n_r {
        for i_a in 0..n_a {
            let top = echo_top_index(grid, threshold, i_r, i_a);
            tops.push(top.map_or(f32::NAN, |fh| fh as f32));
        }
    }
    let mut drawn =
        crate::smoothing::smooth_grid_nan_aware(tops.clone(), [n_r, n_a, 1], SMOOTH_PASSES);
    for (drawn, measured) in drawn.iter_mut().zip(tops) {
        // Both are `NaN` where there is no top, and `max` keeps that.
        *drawn = drawn.max(measured);
    }
    drawn
}

/// Physical height (metres above the origin) of fractional height index `fh`,
/// using the grid's cell-centre convention (matching the engine sampler).
fn height_at(grid: &VoxelGrid, fh: f64) -> f64 {
    let n_h = grid.dims[2] as f64;
    grid.height_range[0] + (fh + 0.5) * (grid.height_range[1] - grid.height_range[0]) / n_h
}

/// Encode a [`VoxelGrid`] as an **echo-top-height draped surface**: a glTF 2.0
/// `.glb` triangle mesh at the per-column echo-top height (highest cell with
/// reflectivity ≥ `threshold`, notches filled by [`echo_tops`]), with each vertex coloured by `height_colormap`
/// applied to its **height in metres** (e.g. a blue→red ramp over 0–15 km).
///
/// Returns [`Tiles3dError::Empty`] when no column reaches the threshold (caller
/// → 404), [`Tiles3dError::NonFinite`] for a non-finite `threshold`/origin, and
/// [`Tiles3dError::TooLarge`] past [`MAX_TRIANGLES`]. Pair with
/// [`crate::tileset_json_glb`] (the tile transform = the antenna ECEF).
pub fn encode_echo_top_glb(
    grid: &VoxelGrid,
    threshold: f64,
    height_colormap: &dyn ColorMap,
) -> Result<Vec<u8>, Tiles3dError> {
    if !threshold.is_finite() {
        return Err(Tiles3dError::NonFinite("threshold"));
    }
    let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
    if rtc.iter().any(|c| !c.is_finite()) {
        return Err(Tiles3dError::NonFinite("rtc_center"));
    }
    let [n_r, n_a, _n_h] = grid.dims;
    let tops = echo_tops(grid, threshold);
    // Geocentric up at the antenna ≈ local up — used to orient the surface
    // normals upward (the draped sheet faces the sky).
    let up = {
        let m = (rtc[0] * rtc[0] + rtc[1] * rtc[1] + rtc[2] * rtc[2]).sqrt();
        [
            (rtc[0] / m) as f32,
            (rtc[1] / m) as f32,
            (rtc[2] / m) as f32,
        ]
    };

    // Pass 1: one vertex per column that has an echo top.
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut colors: Vec<[u8; 4]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new(); // accumulated, normalized at the end
    let mut vidx = vec![u32::MAX; n_r * n_a]; // column → vertex index (MAX = none)
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for i_r in 0..n_r {
        for i_a in 0..n_a {
            let fh = f64::from(tops[i_r * n_a + i_a]);
            if !fh.is_finite() {
                continue;
            }
            let pos = index_to_gltf_pos(grid, rtc, i_r as f64, i_a as f64, fh);
            let color = height_colormap.color(Some(height_at(grid, fh)));
            vidx[i_r * n_a + i_a] = positions.len() as u32;
            for c in 0..3 {
                min[c] = min[c].min(pos[c]);
                max[c] = max[c].max(pos[c]);
            }
            positions.push(pos);
            colors.push(color);
            normals.push([0.0; 3]);
        }
    }
    if positions.is_empty() {
        return Err(Tiles3dError::Empty);
    }

    // Pass 2: triangulate the quads between neighbouring columns, accumulating
    // face normals into the corner vertices (smooth shading). One missing corner
    // leaves the triangle of the other three instead of a hole (#384); with two
    // missing there is no surface. The azimuth seam (i_a = n_a−1 → 0) is not
    // wrapped in v1 (one-column gap at azimuth 0 — acceptable for a draped
    // surface).
    let mut indices: Vec<u32> = Vec::new();
    let mut tris = 0usize;
    for i_r in 0..n_r.saturating_sub(1) {
        for i_a in 0..n_a.saturating_sub(1) {
            let a = vidx[i_r * n_a + i_a];
            let b = vidx[(i_r + 1) * n_a + i_a];
            let c = vidx[(i_r + 1) * n_a + (i_a + 1)];
            let d = vidx[i_r * n_a + (i_a + 1)];
            // The corners that have a top, in order around the quad:
            // counter-clockwise seen from above (azimuth runs clockwise), so the
            // front face is the one the normals point out of. A renderer flips
            // the normals of a back face, which would light the sheet from below.
            let mut corners = [u32::MAX; 4];
            let mut n = 0;
            for corner in [a, d, c, b] {
                if corner != u32::MAX {
                    corners[n] = corner;
                    n += 1;
                }
            }
            let [i0, i1, i2, i3] = corners;
            let triangles: &[(u32, u32, u32)] = match n {
                4 => &[(i0, i1, i2), (i0, i2, i3)],
                3 => &[(i0, i1, i2)],
                _ => &[],
            };
            for &(i0, i1, i2) in triangles {
                tris += 1;
                if tris > MAX_TRIANGLES {
                    return Err(Tiles3dError::TooLarge("echo-top triangles"));
                }
                indices.extend_from_slice(&[i0, i1, i2]);
                // Accumulate the face normal into its three vertices.
                let (p0, p1, p2) = (
                    positions[i0 as usize],
                    positions[i1 as usize],
                    positions[i2 as usize],
                );
                let u = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
                let v = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
                let fn_ = [
                    u[1] * v[2] - u[2] * v[1],
                    u[2] * v[0] - u[0] * v[2],
                    u[0] * v[1] - u[1] * v[0],
                ];
                for idx in [i0, i1, i2] {
                    let nrm = &mut normals[idx as usize];
                    nrm[0] += fn_[0];
                    nrm[1] += fn_[1];
                    nrm[2] += fn_[2];
                }
            }
        }
    }
    if indices.is_empty() {
        return Err(Tiles3dError::Empty);
    }

    // Normalize per-vertex normals and orient them upward (toward the sky). The
    // gltf-space up is the Z-up→Y-up flip of geocentric up: (x, z, −y).
    let up_gltf = [up[0], up[2], -up[1]];
    for nrm in &mut normals {
        let len = (nrm[0] * nrm[0] + nrm[1] * nrm[1] + nrm[2] * nrm[2]).sqrt();
        if len > 0.0 {
            *nrm = [nrm[0] / len, nrm[1] / len, nrm[2] / len];
            let dot = nrm[0] * up_gltf[0] + nrm[1] * up_gltf[1] + nrm[2] * up_gltf[2];
            if dot < 0.0 {
                *nrm = [-nrm[0], -nrm[1], -nrm[2]];
            }
        } else {
            *nrm = up_gltf; // degenerate — point up
        }
    }

    build_glb(&positions, &normals, &colors, &indices, min, max)
}

/// The 8 corners of a cell column, indexed by bits `r<<0 | a<<1 | top<<2`
/// (r/a = high edge?, top = at the echo top vs the ground).
const CORNER_BITS: [(bool, bool, bool); 8] = [
    (false, false, false), // 0: r_lo a_lo ground
    (true, false, false),  // 1: r_hi a_lo ground
    (false, true, false),  // 2: r_lo a_hi ground
    (true, true, false),   // 3: r_hi a_hi ground
    (false, false, true),  // 4: r_lo a_lo top
    (true, false, true),   // 5: r_hi a_lo top
    (false, true, true),   // 6: r_lo a_hi top
    (true, true, true),    // 7: r_hi a_hi top
];

/// The 6 faces of a column, each 4 corner indices wound around the quad. The
/// outward orientation of normal and winding is enforced at emit time (vs the
/// box centre), so the order here only needs to form the quad.
const COLUMN_FACES: [[usize; 4]; 6] = [
    [4, 5, 7, 6], // top (at echo-top height)
    [0, 2, 3, 1], // bottom (on the ground)
    [0, 1, 5, 4], // wall a_lo
    [2, 6, 7, 3], // wall a_hi
    [0, 4, 6, 2], // wall r_lo
    [1, 3, 7, 5], // wall r_hi
];

/// Encode a [`VoxelGrid`] as **extruded echo-top columns**: one solid box per
/// `(radius, azimuth)` cell that has an echo, from the **ground** up to that
/// cell's echo-top height (highest cell ≥ `threshold`), vertices coloured by
/// height (`height_colormap`, metres) so each bar runs from the ground colour
/// up to its top colour. Notches between higher columns are filled, never a
/// column lowered ([`echo_tops`]). Unlike [`encode_echo_top_glb`] (a thin draped sheet),
/// the columns have side walls and sit on the ground — no open edges, nothing
/// floating. Flat-shaded (per-face normals) for crisp blocky bars.
///
/// Errors as [`encode_echo_top_glb`]. Pair with [`crate::tileset_json_glb`].
pub fn encode_echo_top_columns_glb(
    grid: &VoxelGrid,
    threshold: f64,
    height_colormap: &dyn ColorMap,
) -> Result<Vec<u8>, Tiles3dError> {
    if !threshold.is_finite() {
        return Err(Tiles3dError::NonFinite("threshold"));
    }
    let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
    if rtc.iter().any(|c| !c.is_finite()) {
        return Err(Tiles3dError::NonFinite("rtc_center"));
    }
    let [n_r, n_a, _n_h] = grid.dims;
    let tops = echo_tops(grid, threshold);
    // glTF-space up (geocentric up, Z-up→Y-up flipped) — the fallback normal for
    // a degenerate (zero-area) triangle, so no `[0,0,0]` normal reaches the
    // buffer (invalid per the glTF spec).
    let up_gltf = {
        let m = (rtc[0] * rtc[0] + rtc[1] * rtc[1] + rtc[2] * rtc[2]).sqrt();
        [
            (rtc[0] / m) as f32,
            (rtc[2] / m) as f32,
            -((rtc[1] / m) as f32),
        ]
    };

    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut colors: Vec<[u8; 4]> = Vec::new();
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    let mut tris = 0usize;

    for i_r in 0..n_r {
        for i_a in 0..n_a {
            let fh_top = f64::from(tops[i_r * n_a + i_a]);
            if !fh_top.is_finite() {
                continue;
            }
            // The 8 corners (position + the colour for their height). The cell
            // spans index ±0.5 around its centre; the ground is `fh = -0.5`
            // (height 0 above the antenna ≈ the surface).
            let mut corner_pos = [[0.0f32; 3]; 8];
            let mut corner_col = [[0u8; 4]; 8];
            let mut center = [0.0f32; 3];
            for (c, &(rh, ah, top)) in CORNER_BITS.iter().enumerate() {
                let fr = i_r as f64 + if rh { 0.5 } else { -0.5 };
                let fa = i_a as f64 + if ah { 0.5 } else { -0.5 };
                let fh = if top { fh_top } else { -0.5 };
                let p = index_to_gltf_pos(grid, rtc, fr, fa, fh);
                let h = if top { height_at(grid, fh_top) } else { 0.0 };
                corner_pos[c] = p;
                corner_col[c] = height_colormap.color(Some(h));
                for k in 0..3 {
                    center[k] += p[k] / 8.0;
                }
            }
            // Emit the 6 faces, each as 2 outward-wound flat-shaded triangles.
            for face in COLUMN_FACES {
                let [q0, q1, q2, q3] = face;
                let fc = [
                    (corner_pos[q0][0] + corner_pos[q1][0] + corner_pos[q2][0] + corner_pos[q3][0])
                        / 4.0,
                    (corner_pos[q0][1] + corner_pos[q1][1] + corner_pos[q2][1] + corner_pos[q3][1])
                        / 4.0,
                    (corner_pos[q0][2] + corner_pos[q1][2] + corner_pos[q2][2] + corner_pos[q3][2])
                        / 4.0,
                ];
                // Outward direction = face centre − box centre.
                let out = [fc[0] - center[0], fc[1] - center[1], fc[2] - center[2]];
                for &(a, b, cc) in &[(q0, q1, q2), (q0, q2, q3)] {
                    tris += 1;
                    if tris > MAX_TRIANGLES {
                        return Err(Tiles3dError::TooLarge("echo-top column triangles"));
                    }
                    let (p0, p1, p2) = (corner_pos[a], corner_pos[b], corner_pos[cc]);
                    let u = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
                    let v = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
                    // Outward in winding as well as normal: a renderer flips the
                    // normals of a back face, lighting it from the wrong side.
                    let mut corners = [a, b, cc];
                    let mut nrm = [
                        u[1] * v[2] - u[2] * v[1],
                        u[2] * v[0] - u[0] * v[2],
                        u[0] * v[1] - u[1] * v[0],
                    ];
                    let len = (nrm[0] * nrm[0] + nrm[1] * nrm[1] + nrm[2] * nrm[2]).sqrt();
                    if len > 0.0 {
                        nrm = [nrm[0] / len, nrm[1] / len, nrm[2] / len];
                        if nrm[0] * out[0] + nrm[1] * out[1] + nrm[2] * out[2] < 0.0 {
                            nrm = [-nrm[0], -nrm[1], -nrm[2]];
                            corners = [a, cc, b];
                        }
                    } else {
                        nrm = up_gltf; // degenerate triangle — no zero normal
                    }
                    for ci in corners {
                        let p = corner_pos[ci];
                        positions.push(p);
                        normals.push(nrm);
                        colors.push(corner_col[ci]);
                        for k in 0..3 {
                            min[k] = min[k].min(p[k]);
                            max[k] = max[k].max(p[k]);
                        }
                    }
                }
            }
        }
    }
    if positions.is_empty() {
        return Err(Tiles3dError::Empty);
    }
    // Non-indexed (flat shading needs per-face vertices), so indices are trivial.
    let indices: Vec<u32> = (0..positions.len() as u32).collect();
    build_glb(&positions, &normals, &colors, &indices, min, max)
}

/// Assemble an indexed `.glb` with POSITION + NORMAL + COLOR_0 (per-vertex
/// height colour) + u32 indices.
fn build_glb(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    colors: &[[u8; 4]],
    indices: &[u32],
    min: [f32; 3],
    max: [f32; 3],
) -> Result<Vec<u8>, Tiles3dError> {
    let vcount = positions.len();
    let icount = indices.len();
    // BIN layout (each section 4-aligned): POSITION f32×3, NORMAL f32×3,
    // COLOR_0 u8×4 (normalized), INDICES u32.
    let pos_len = vcount * 12;
    let nrm_off = pos_len;
    let nrm_len = vcount * 12;
    let col_off = nrm_off + nrm_len;
    let col_len = vcount * 4;
    let idx_off = col_off + col_len; // col_len is vcount*4 → 4-aligned
    let idx_len = icount * 4;

    let mut bin = Vec::with_capacity(idx_off + idx_len);
    for p in positions {
        for f in p {
            bin.extend_from_slice(&f.to_le_bytes());
        }
    }
    for n in normals {
        for f in n {
            bin.extend_from_slice(&f.to_le_bytes());
        }
    }
    for c in colors {
        bin.extend_from_slice(c);
    }
    for i in indices {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let gltf = json!({
        "asset": { "version": "2.0", "generator": "MeteoCore ds-3dtiles echo-top" },
        "scene": 0,
        "scenes": [ { "nodes": [0] } ],
        "nodes": [ { "mesh": 0 } ],
        "meshes": [ {
            "primitives": [ {
                "attributes": { "POSITION": 0, "NORMAL": 1, "COLOR_0": 2 },
                "indices": 3,
                "material": 0,
                "mode": MODE_TRIANGLES,
            } ]
        } ],
        "materials": [ {
            // White base × per-vertex COLOR_0 = the height colour; lit so the
            // dome/peak shape reads. doubleSided for grazing/underside views.
            "pbrMetallicRoughness": {
                "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
                "metallicFactor": 0.0,
                "roughnessFactor": 1.0,
            },
            "doubleSided": true,
        } ],
        "accessors": [
            { "bufferView": 0, "componentType": COMPONENT_FLOAT, "count": vcount, "type": "VEC3", "min": min, "max": max },
            { "bufferView": 1, "componentType": COMPONENT_FLOAT, "count": vcount, "type": "VEC3" },
            { "bufferView": 2, "componentType": COMPONENT_U8, "normalized": true, "count": vcount, "type": "VEC4" },
            { "bufferView": 3, "componentType": COMPONENT_U32, "count": icount, "type": "SCALAR" },
        ],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": pos_len, "target": TARGET_ARRAY_BUFFER },
            { "buffer": 0, "byteOffset": nrm_off, "byteLength": nrm_len, "target": TARGET_ARRAY_BUFFER },
            { "buffer": 0, "byteOffset": col_off, "byteLength": col_len, "target": TARGET_ARRAY_BUFFER },
            { "buffer": 0, "byteOffset": idx_off, "byteLength": idx_len, "target": TARGET_ELEMENT_ARRAY_BUFFER },
        ],
        "buffers": [ { "byteLength": bin.len() } ],
    });

    // Shared GLB assembler (4-byte chunk padding + `u32`-checked total +
    // serialize-error path). The BIN above is f32/u8×4/u32 — always 4-aligned —
    // so the helper's padding is a no-op here.
    crate::assemble_glb(&gltf, bin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_render::{ColorStop, LutColorMap};

    /// A grid where reflectivity is 40 dBZ below a per-column "top" height and
    /// NaN above — so the echo-top height is a known, controllable surface.
    /// `top_index(i_r)` rises with radius, giving a sloped surface.
    fn ramp_top_grid(n_r: usize, n_a: usize, n_h: usize) -> VoxelGrid {
        let dims = [n_r, n_a, n_h];
        let mut values = vec![f32::NAN; n_r * n_a * n_h];
        for i_r in 0..n_r {
            // Echo fills heights 0..=top; clear air (well below threshold) just
            // above so the crossing interpolates; NaN higher still.
            let top = (i_r % n_h).min(n_h - 2);
            for i_a in 0..n_a {
                for i_h in 0..=top {
                    values[VoxelGrid::index_of(dims, i_r, i_a, i_h)] = 40.0;
                }
                values[VoxelGrid::index_of(dims, i_r, i_a, top + 1)] = -10.0; // below threshold
            }
        }
        VoxelGrid {
            origin_lon: 24.5,
            origin_lat: 60.5,
            origin_height: 100.0,
            dims,
            radius_range: [0.0, 100_000.0],
            angle_range: [0.0, std::f64::consts::TAU],
            height_range: [0.0, 12_000.0],
            values,
            quantity: "DBZH".into(),
            unit: "dBZ".into(),
        }
    }

    /// A height ramp with stops AT height values (blue → red over 0–12 km). A
    /// *builtin* colormap's stops are in its own units (e.g. Temperature's °C),
    /// so it collapses when stretched over a height range — build it explicitly.
    fn height_map() -> LutColorMap {
        let stops = [
            (0.0_f64, [40u8, 70, 200, 255]),
            (6_000.0, [40, 200, 80, 255]),
            (12_000.0, [220, 40, 40, 255]),
        ]
        .map(|(value, color)| ColorStop { value, color });
        LutColorMap::from_stops(&stops, 0.0, 12_000.0)
    }

    fn parse_glb(glb: &[u8]) -> serde_json::Value {
        assert_eq!(&glb[0..4], &0x4654_6C67u32.to_le_bytes(), "glTF magic");
        assert_eq!(
            u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize,
            glb.len(),
            "header length"
        );
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        serde_json::from_slice(&glb[20..20 + json_len]).expect("glTF JSON parses")
    }

    #[test]
    fn echo_top_glb_is_wellformed() {
        let grid = ramp_top_grid(6, 12, 8);
        let glb = encode_echo_top_glb(&grid, 20.0, &height_map()).expect("encode");
        let json = parse_glb(&glb);
        assert_eq!(json["asset"]["version"], "2.0");
        let prim = &json["meshes"][0]["primitives"][0];
        assert_eq!(prim["mode"], MODE_TRIANGLES);
        assert!(
            prim["attributes"]["COLOR_0"].is_number(),
            "has vertex colours"
        );
        assert!(prim["indices"].is_number(), "indexed mesh");
        let vcount = json["accessors"][0]["count"].as_u64().unwrap();
        assert!(vcount > 0, "has vertices");
        // COLOR_0 accessor is normalized u8 VEC4.
        assert_eq!(json["accessors"][2]["componentType"], COMPONENT_U8);
        assert_eq!(json["accessors"][2]["normalized"], true);
        assert_eq!(json["accessors"][2]["type"], "VEC4");
        // POSITION has min/max.
        assert_eq!(json["accessors"][0]["min"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn echo_top_height_tracks_the_fill() {
        // Flat-top grid: echo fills 0..=3, clear air at 4, so the echo top is the
        // crossing between index 3 and 4 → a single flat sheet. Use a small disc
        // so geocentric-up ≈ local up; check every vertex is at the same height.
        let dims = [4, 16, 8];
        let mut values = vec![f32::NAN; 4 * 16 * 8];
        for i_r in 0..4 {
            for i_a in 0..16 {
                for i_h in 0..=3 {
                    values[VoxelGrid::index_of(dims, i_r, i_a, i_h)] = 40.0;
                }
                values[VoxelGrid::index_of(dims, i_r, i_a, 4)] = 0.0; // below 20
            }
        }
        let grid = VoxelGrid {
            origin_lon: 24.5,
            origin_lat: 60.5,
            origin_height: 100.0,
            dims,
            radius_range: [0.0, 5_000.0],
            angle_range: [0.0, std::f64::consts::TAU],
            height_range: [0.0, 8_000.0],
            values,
            quantity: "DBZH".into(),
            unit: "dBZ".into(),
        };
        // Crossing: v_top(=40) at idx 3, v_above(=0) at idx 4, threshold 20 →
        // t = (20-40)/(0-40) = 0.5 → fh = 3.5 → height = (3.5+0.5)*8000/8 = 4000 m.
        let fh = echo_top_index(&grid, 20.0, 0, 0).unwrap();
        assert!((fh - 3.5).abs() < 1e-9, "fractional top index {fh}");
        assert!((height_at(&grid, fh) - 4000.0).abs() < 1e-9);

        // Reconstruct heights from the encoded positions: all ≈ 4000 m.
        let glb = encode_echo_top_glb(&grid, 20.0, &height_map()).unwrap();
        let json = parse_glb(&glb);
        let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
        let m = (rtc[0] * rtc[0] + rtc[1] * rtc[1] + rtc[2] * rtc[2]).sqrt();
        let up = [rtc[0] / m, rtc[1] / m, rtc[2] / m];
        let pos_len = json["bufferViews"][0]["byteLength"].as_u64().unwrap() as usize;
        let bin_start = {
            let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
            20 + json_len + 8
        };
        let floats: Vec<f32> = glb[bin_start..bin_start + pos_len]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| f32::from_le_bytes(*w))
            .collect();
        for v in floats.as_chunks::<3>().0 {
            // Invert the Y-up flip: glTF (x,y,z) → ECEF offset (x,−z,y).
            let off = [v[0] as f64, -(v[2] as f64), v[1] as f64];
            let h = off[0] * up[0] + off[1] * up[1] + off[2] * up[2];
            assert!((h - 4000.0).abs() < 30.0, "vertex height {h} ≉ 4000 m");
        }
    }

    #[test]
    fn echo_top_columns_glb_is_wellformed_and_grounded() {
        let grid = ramp_top_grid(6, 12, 8);
        let glb = encode_echo_top_columns_glb(&grid, 20.0, &height_map()).expect("encode");
        let json = parse_glb(&glb);
        let prim = &json["meshes"][0]["primitives"][0];
        assert!(prim["attributes"]["COLOR_0"].is_number());
        let vcount = json["accessors"][0]["count"].as_u64().unwrap();
        // Per-face vertices (36 per box) → a multiple of 3, non-empty.
        assert!(
            vcount > 0 && vcount.is_multiple_of(3),
            "triangle-list vertices: {vcount}"
        );

        // Every column reaches the ground: reconstruct height-above-antenna and
        // assert the minimum is ≈ 0 (the bottom face), not floating.
        let rtc = geodetic_to_ecef(grid.origin_lon, grid.origin_lat, grid.origin_height);
        let m = (rtc[0] * rtc[0] + rtc[1] * rtc[1] + rtc[2] * rtc[2]).sqrt();
        let up = [rtc[0] / m, rtc[1] / m, rtc[2] / m];
        let pos_len = json["bufferViews"][0]["byteLength"].as_u64().unwrap() as usize;
        let bin_start = {
            let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
            20 + json_len + 8
        };
        let mut min_h = f64::INFINITY;
        for w in glb[bin_start..bin_start + pos_len].as_chunks::<12>().0 {
            let v = [
                f32::from_le_bytes(w[0..4].try_into().unwrap()),
                f32::from_le_bytes(w[4..8].try_into().unwrap()),
                f32::from_le_bytes(w[8..12].try_into().unwrap()),
            ];
            // small-disc grid (ramp_top_grid radius 100 km) — curvature keeps it
            // modest; the ground vertices land near 0.
            let off = [v[0] as f64, -(v[2] as f64), v[1] as f64];
            min_h = min_h.min(off[0] * up[0] + off[1] * up[1] + off[2] * up[2]);
        }
        assert!(
            min_h.abs() < 1500.0,
            "columns reach the ground, min height {min_h}"
        );
    }

    #[test]
    fn empty_when_no_column_reaches_threshold() {
        let grid = ramp_top_grid(6, 12, 8); // echo is 40 dBZ
        assert!(matches!(
            encode_echo_top_glb(&grid, 60.0, &height_map()),
            Err(Tiles3dError::Empty)
        ));
        assert!(matches!(
            encode_echo_top_columns_glb(&grid, 60.0, &height_map()),
            Err(Tiles3dError::Empty)
        ));
    }

    #[test]
    fn non_finite_threshold_is_rejected() {
        let grid = ramp_top_grid(4, 8, 6);
        assert!(matches!(
            encode_echo_top_glb(&grid, f64::NAN, &height_map()),
            Err(Tiles3dError::NonFinite("threshold"))
        ));
        assert!(matches!(
            encode_echo_top_columns_glb(&grid, f64::NAN, &height_map()),
            Err(Tiles3dError::NonFinite("threshold"))
        ));
    }

    /// A grid whose column `(i_r, i_a)` is filled up to height cell
    /// `top(i_r, i_a)`, or holds no echo for `None`.
    fn grid_with_tops(dims: [usize; 3], top: impl Fn(usize, usize) -> Option<usize>) -> VoxelGrid {
        let mut grid = ramp_top_grid(dims[0], dims[1], dims[2]);
        grid.values.fill(-32.0);
        for i_r in 0..dims[0] {
            for i_a in 0..dims[1] {
                for i_h in 0..top(i_r, i_a).map_or(0, |t| t + 1) {
                    grid.values[VoxelGrid::index_of(dims, i_r, i_a, i_h)] = 40.0;
                }
            }
        }
        grid
    }

    #[test]
    fn notches_fill_no_column_sinks_and_clear_air_gains_no_top() {
        // A 2/8 checkerboard with one bare column and a bare outer ring.
        let dims = [6, 12, 12];
        let bare = |i_r: usize, i_a: usize| i_r == 5 || (i_r, i_a) == (2, 6);
        let grid = grid_with_tops(dims, |i_r, i_a| match (i_r + i_a) % 2 {
            _ if bare(i_r, i_a) => None,
            0 => Some(8),
            _ => Some(2),
        });
        let tops = echo_tops(&grid, 20.0);
        let raw = |i_r, i_a| echo_top_index(&grid, 20.0, i_r, i_a);
        let (low, high) = (raw(0, 1).unwrap() as f32, raw(0, 0).unwrap() as f32);
        for i_r in 0..6 {
            for i_a in 0..12 {
                let top = tops[i_r * 12 + i_a];
                assert_eq!(top.is_nan(), bare(i_r, i_a), "column ({i_r}, {i_a})");
                if !top.is_nan() {
                    // Clear air is not averaged in as a height of zero.
                    let measured = raw(i_r, i_a).unwrap() as f32;
                    assert!(top >= measured && top <= high, "({i_r}, {i_a}): {top}");
                }
            }
        }
        let step = (tops[12 + 1] - tops[12 + 2]).abs();
        assert!(step < 0.55 * (high - low), "step still {step} cells");
    }

    #[test]
    fn a_lone_peak_keeps_its_height_and_raises_its_shoulders() {
        let grid = grid_with_tops([7, 12, 12], |i_r, i_a| {
            Some(if (i_r, i_a) == (3, 6) { 10 } else { 2 })
        });
        let raw = |i_r, i_a| echo_top_index(&grid, 20.0, i_r, i_a).unwrap() as f32;
        let (peak, around) = (raw(3, 6), raw(0, 0));
        let tops = echo_tops(&grid, 20.0);
        let share = |i_r: usize, i_a: usize| (tops[i_r * 12 + i_a] - around) / (peak - around);
        assert_eq!(tops[3 * 12 + 6], peak);
        // One pass: an eighth of the peak on each side, a sixteenth diagonally.
        for (i_r, i_a, expected) in [(2, 6, 0.125), (3, 7, 0.125), (4, 5, 0.0625), (1, 6, 0.0)] {
            assert!((share(i_r, i_a) - expected).abs() < 1e-5, "({i_r}, {i_a})");
        }
    }

    #[test]
    fn a_flat_echo_top_keeps_its_height() {
        let grid = grid_with_tops([5, 8, 10], |i_r, _| (i_r < 4).then_some(6));
        let raw = echo_top_index(&grid, 20.0, 0, 0).unwrap() as f32;
        for &top in &echo_tops(&grid, 20.0)[..4 * 8] {
            assert!((top - raw).abs() < 1e-5, "{top} vs {raw}");
        }
    }

    #[test]
    fn draped_surface_keeps_the_triangle_of_three_corners() {
        // 3 × 4 columns span 2 × 3 quads, 12 triangles when all have a top.
        let triangles = |missing: &[(usize, usize)]| {
            let grid = grid_with_tops([3, 4, 8], |i_r, i_a| {
                (!missing.contains(&(i_r, i_a))).then_some(3)
            });
            let json = parse_glb(&encode_echo_top_glb(&grid, 20.0, &height_map()).unwrap());
            json["accessors"][3]["count"].as_u64().unwrap() / 3
        };
        assert_eq!(triangles(&[]), 12);
        // Every corner of a quad in turn: the quad keeps one triangle of two.
        for corner in [(0, 0), (2, 0), (2, 3), (0, 3)] {
            assert_eq!(triangles(&[corner]), 11, "missing {corner:?}");
        }
        // An inner column is a corner of four quads.
        assert_eq!(triangles(&[(1, 1)]), 8);
        // A quad missing two corners is gone, its neighbour keeps one triangle.
        assert_eq!(triangles(&[(0, 0), (1, 0)]), 9);
    }

    /// A renderer flips the normals of a double-sided material's back faces, so a
    /// triangle wound against its normals is lit from the wrong side.
    #[test]
    fn triangles_wind_the_way_their_normals_point() {
        let grid = ramp_top_grid(6, 12, 8);
        for glb in [
            encode_echo_top_glb(&grid, 20.0, &height_map()).unwrap(),
            encode_echo_top_columns_glb(&grid, 20.0, &height_map()).unwrap(),
        ] {
            let json = parse_glb(&glb);
            let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
            let bin = &glb[20 + json_len + 8..];
            let words = |view: usize| {
                let view = &json["bufferViews"][view];
                let offset = view["byteOffset"].as_u64().unwrap() as usize;
                let length = view["byteLength"].as_u64().unwrap() as usize;
                bin[offset..offset + length].as_chunks::<4>().0
            };
            let vec3s = |view: usize| -> Vec<[f32; 3]> {
                let floats = words(view).iter().map(|w| f32::from_le_bytes(*w));
                floats.collect::<Vec<_>>().as_chunks::<3>().0.to_vec()
            };
            let (positions, normals) = (vec3s(0), vec3s(1));
            let indices: Vec<usize> = words(3)
                .iter()
                .map(|w| u32::from_le_bytes(*w) as usize)
                .collect();
            let mut checked = 0;
            for &[i, j, k] in indices.as_chunks::<3>().0 {
                let [p, q, r] = [i, j, k].map(|v| positions[v]);
                let u = [q[0] - p[0], q[1] - p[1], q[2] - p[2]];
                let v = [r[0] - p[0], r[1] - p[1], r[2] - p[2]];
                let face = [
                    u[1] * v[2] - u[2] * v[1],
                    u[2] * v[0] - u[0] * v[2],
                    u[0] * v[1] - u[1] * v[0],
                ];
                if face == [0.0; 3] {
                    continue; // the inner wall of a column at the antenna
                }
                let n = normals[i];
                let dot = face[0] * n[0] + face[1] * n[1] + face[2] * n[2];
                assert!(dot > 0.0, "triangle ({i}, {j}, {k}) faces away");
                checked += 1;
            }
            assert!(checked > 50);
        }
    }
}
