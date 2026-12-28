//! Object-based verification primitives (#541 V2.1): 2D cell segmentation,
//! forecast↔observed cell matching, and growth/decay classification.
//!
//! Modeled on the object-based framework of Ritvanen et al. (GMD 18,
//! 1851–1878, 2025): cells are threshold contours on the 2D composite
//! (default 35 dBZ), forecast and observed cells are matched per lead time
//! with a Hungarian assignment under a centroid-distance gate, and observed
//! cells are stratified into growing/decaying by the sign of their
//! volume-proxy derivative at forecast creation time — the stratification
//! that exposes how pure advection misses growth and decay.
//!
//! Like `motion`/`advect`/`skill`, this module is dependency-free pure
//! functions over [`Grid`]s; the 3D `ds_core::cells` machinery stays on the
//! PVOL side.

use crate::Grid;

/// One segmented 2D cell: a connected component of pixels ≥ threshold.
#[derive(Debug, Clone)]
pub struct CellBlob {
    /// Intensity-weighted centroid, pixel coordinates (x, y).
    pub centroid: (f32, f32),
    /// Pixel count.
    pub area: usize,
    /// Sum of member-pixel areas for physical segmentation; absent in pixel-only harnesses.
    pub physical_area_km2: Option<f64>,
    /// Sum of (value − threshold) over member pixels — the "volume rain
    /// rate" proxy used for growth/decay classification and ranking.
    pub volume: f32,
    /// Maximum value inside the cell.
    pub max_value: f32,
}

impl CellBlob {
    /// Physical area, or the centroid-scale estimate for pixel-only callers.
    pub fn area_km2(&self, scale: PixelScale) -> f64 {
        self.physical_area_km2
            .unwrap_or_else(|| self.area as f64 * scale.pixel_area(self.centroid.1))
    }
}

/// Segment `grid` into cells: 8-connected components of pixels with
/// `value ≥ threshold`, keeping components of at least `min_area` pixels.
pub fn segment_cells(grid: &Grid, threshold: f32, min_area: usize) -> Vec<CellBlob> {
    segment_cells_labeled(grid, threshold, min_area).0
}

/// Like [`segment_cells`], also returning a per-pixel label map: `0` =
/// no retained cell, `i+1` = member of the i-th returned blob. Used by the
/// per-cell tendency application (#546), which needs cell footprint
/// masks, not just centroids.
pub fn segment_cells_labeled(
    grid: &Grid,
    threshold: f32,
    min_area: usize,
) -> (Vec<CellBlob>, Vec<u32>) {
    segment_cells_impl(grid, threshold, min_area as f64, None, usize::MAX).0
}

/// Segment using the summed physical area of the component, in km².
/// Row areas are precomputed once; segmentation performs no per-pixel trig.
/// Labels have the same compact, 1-based contract as `segment_cells_labeled`.
pub fn segment_cells_physical(
    grid: &Grid,
    threshold: f32,
    min_area_km2: f64,
    scale: PixelScale,
) -> (Vec<CellBlob>, Vec<u32>) {
    segment_cells_impl(grid, threshold, min_area_km2, Some(scale), usize::MAX).0
}

/// [`segment_cells_physical`] keeping at most `max_cells` cells: the largest
/// by [`CellBlob::volume`], ties in scan order. The kept cells stay in scan
/// order, so a frame with no more than `max_cells` cells segments exactly as
/// [`segment_cells_physical`] does. A dropped component is labelled 0, like
/// one under the area floor. Also returns how many components were dropped.
pub fn segment_cells_physical_capped(
    grid: &Grid,
    threshold: f32,
    min_area_km2: f64,
    scale: PixelScale,
    max_cells: usize,
) -> (Vec<CellBlob>, Vec<u32>, usize) {
    let ((cells, labels), dropped) =
        segment_cells_impl(grid, threshold, min_area_km2, Some(scale), max_cells);
    (cells, labels, dropped)
}

fn segment_cells_impl(
    grid: &Grid,
    threshold: f32,
    min_area: f64,
    scale: Option<PixelScale>,
    max_cells: usize,
) -> ((Vec<CellBlob>, Vec<u32>), usize) {
    let (w, h) = (grid.width, grid.height);
    let row_area: Vec<f64> = (0..h)
        .map(|y| scale.map_or(1.0, |s| s.pixel_area(y as f32 + 0.5)))
        .collect();
    let mut labels = vec![0u32; w * h];
    let mut cells: Vec<CellBlob> = Vec::new();
    let mut retained: Vec<u32> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut next_label = 0u32;

    for start in 0..w * h {
        let v = grid.data[start];
        if labels[start] != 0 || !(v.is_finite() && v >= threshold) {
            continue;
        }
        next_label += 1;
        labels[start] = next_label;
        stack.push(start);
        let (mut area, mut volume, mut max_value) = (0usize, 0f32, f32::MIN);
        let mut physical_area = 0.0;
        let (mut wx, mut wy, mut wsum) = (0f64, 0f64, 0f64);

        while let Some(i) = stack.pop() {
            let val = grid.data[i];
            area += 1;
            volume += val - threshold;
            max_value = max_value.max(val);
            let (x, y) = (i % w, i / w);
            physical_area += row_area[y];
            // Weight the centroid by exceedance so the core dominates.
            let wgt = (val - threshold).max(0.0) as f64 + 1e-6;
            wx += (x as f64 + 0.5) * wgt;
            wy += (y as f64 + 0.5) * wgt;
            wsum += wgt;

            let x0 = x.saturating_sub(1);
            let y0 = y.saturating_sub(1);
            for ny in y0..(y + 2).min(h) {
                for nx in x0..(x + 2).min(w) {
                    let j = ny * w + nx;
                    if labels[j] == 0 {
                        let nv = grid.data[j];
                        if nv.is_finite() && nv >= threshold {
                            labels[j] = next_label;
                            stack.push(j);
                        }
                    }
                }
            }
        }

        if physical_area >= min_area {
            cells.push(CellBlob {
                centroid: ((wx / wsum) as f32, (wy / wsum) as f32),
                area,
                physical_area_km2: scale.map(|_| physical_area),
                volume,
                max_value,
            });
            retained.push(next_label);
        }
    }
    let dropped = cells.len().saturating_sub(max_cells);
    if dropped > 0 {
        // Keep the `max_cells` largest by volume, ties in scan order, and
        // leave them in scan order.
        let mut order: Vec<usize> = (0..cells.len()).collect();
        order.select_nth_unstable_by(max_cells, |&a, &b| {
            cells[b].volume.total_cmp(&cells[a].volume).then(a.cmp(&b))
        });
        let mut keep = vec![false; cells.len()];
        for &i in &order[..max_cells] {
            keep[i] = true;
        }
        (cells, retained) = cells
            .into_iter()
            .zip(retained)
            .zip(keep)
            .filter_map(|(cell, kept)| kept.then_some(cell))
            .unzip();
    }
    // Compact retained raw labels to 1-based blob indices; drop the rest.
    let mut remap = vec![0u32; next_label as usize + 1];
    for (i, &raw) in retained.iter().enumerate() {
        remap[raw as usize] = i as u32 + 1;
    }
    for l in labels.iter_mut() {
        *l = remap[*l as usize];
    }
    ((cells, labels), dropped)
}

/// Local ground scale for a regular grid. Geographic grids use the latitude
/// of the row; uniform grids (including verification fixtures) retain fixed units.
#[derive(Debug, Clone, Copy)]
pub struct PixelScale {
    equatorial_x: f64,
    pub y: f32,
    latitude: Option<(f64, f64)>, // north edge, degrees per row
}

impl PixelScale {
    pub const UNIT: Self = Self::uniform(1.0, 1.0);

    pub const fn uniform(x: f32, y: f32) -> Self {
        Self {
            equatorial_x: x as f64,
            y,
            latitude: None,
        }
    }

    /// `extent = [west, south, east, north]`, with rows increasing southward.
    pub fn lonlat(extent: [f64; 4], width: u32, height: u32) -> Self {
        let dy = (extent[3] - extent[1]) / f64::from(height.max(1));
        Self {
            equatorial_x: (extent[2] - extent[0]) * crate::KM_PER_DEG / f64::from(width.max(1)),
            y: (dy * crate::KM_PER_DEG) as f32,
            latitude: Some((extent[3], dy)),
        }
    }

    pub fn x_at(self, row: f32) -> f32 {
        let cos = self.latitude.map_or(1.0, |(north, dy)| {
            (north - f64::from(row) * dy)
                .clamp(-90.0, 90.0)
                .to_radians()
                .cos()
                .max(1e-6)
        });
        (self.equatorial_x * cos) as f32
    }

    pub fn pixel_area(self, row: f32) -> f64 {
        f64::from(self.x_at(row)) * f64::from(self.y)
    }

    /// Signed local displacement from a to b, in grid axes (east, south).
    /// Evaluating longitude scale halfway between the rows makes it symmetric.
    pub(crate) fn delta(self, a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
        (
            (b.0 - a.0) * self.x_at((a.1 + b.1) * 0.5),
            (b.1 - a.1) * self.y,
        )
    }

    pub(crate) fn distance(self, a: (f32, f32), b: (f32, f32)) -> f32 {
        let (dx, dy) = self.delta(a, b);
        dx.hypot(dy)
    }

    /// Conservative pixel rectangle around the latitude-dependent distance gate.
    pub(crate) fn radius_pixels(self, row: f32, radius: f32) -> (f32, f32) {
        let ry = radius / self.y;
        let min_x = self.x_at(row - ry).min(self.x_at(row + ry));
        (radius / min_x, ry)
    }
}

/// Assignment cost for [`match_cells_with`]: centroid distance (gated)
/// plus TITAN-style similarity penalties, all in the units of the
/// `PixelScale` (km on a real grid).
///
/// Distance alone cannot tell two echoes apart when the geometry is
/// symmetric. Two stationary echoes `d` apart along a uniform flow `f ≥ d`
/// cost exactly the same crossed (`(f−d) + (f+d)`) as straight (`2f`), so
/// the assignment is a coin toss per frame and the ids ping-pong — observed
/// on the Kristiinankaupunki wind-farm cluster (#639), with 11–12 m/s
/// jump-frame speeds, a spurious `deviant_mover`, and a clutter flag that
/// flapped because every clutter gate reads the manufactured motion.
/// Size and intensity break the tie: fixed echoes differ in both, and a
/// real cell keeps roughly its own size and peak from one frame to the next.
///
/// The penalties are deliberately smaller than `BASE_GATE_KM` (3 km): a
/// cell that doubles in area costs ~1.4 km, a 10 dB peak change 1.5 km. So
/// a lone evolving cell still matches its successor (the gate is on
/// distance only), and similarity only decides between competitors.
#[derive(Debug, Clone, Copy)]
pub struct MatchCost {
    /// Hard distance gate; pairs further apart than this never match.
    pub gate: f32,
    /// Penalty per e-fold of area ratio (`|ln(area_b / area_a)|`).
    pub area_per_efold: f32,
    /// Penalty per dB of `max_value` difference.
    pub per_db: f32,
}

/// Distance penalty per e-fold of area ratio, km.
pub const AREA_MISMATCH_KM_PER_EFOLD: f32 = 2.0;
/// Distance penalty per dB of peak-intensity difference, km.
pub const DBZ_MISMATCH_KM_PER_DB: f32 = 0.15;

impl MatchCost {
    /// Centroid distance only — the verification harness's matcher
    /// (Ritvanen-style centroid matching), unchanged by #639.
    pub const fn distance_only(gate: f32) -> Self {
        MatchCost {
            gate,
            area_per_efold: 0.0,
            per_db: 0.0,
        }
    }

    /// Distance plus the default similarity penalties — what the tracker
    /// uses.
    pub const fn with_similarity(gate: f32) -> Self {
        MatchCost {
            gate,
            area_per_efold: AREA_MISMATCH_KM_PER_EFOLD,
            per_db: DBZ_MISMATCH_KM_PER_DB,
        }
    }

    /// Cost of pairing `a` with `b`, or `None` when the distance gate
    /// rejects the pair. A distance that is not a number is outside it, and
    /// a returned cost is always finite.
    pub fn cost(&self, scale: PixelScale, a: &CellBlob, b: &CellBlob) -> Option<f32> {
        let d = scale.distance(a.centroid, b.centroid);
        if d.is_nan() || d > self.gate {
            return None;
        }
        let area_ratio = (b.area_km2(scale).max(f64::EPSILON) / a.area_km2(scale).max(f64::EPSILON))
            .ln()
            .abs() as f32;
        let ddb = (b.max_value - a.max_value).abs();
        let cost = d + self.area_per_efold * area_ratio + self.per_db * ddb;
        cost.is_finite().then_some(cost)
    }
}

/// Match two cell sets by centroid distance with a hard gate (in the units
/// of `scale` — km for a real grid), minimizing total matched distance
/// (Hungarian assignment). Returns `(index_a, index_b)` pairs; unmatched
/// cells in either set are simply absent from the result.
pub fn match_cells(
    a: &[CellBlob],
    b: &[CellBlob],
    scale: PixelScale,
    gate: f32,
) -> Vec<(usize, usize)> {
    match_cells_with(a, b, scale, &MatchCost::distance_only(gate))
}

/// [`match_cells`] with an explicit [`MatchCost`] (similarity-aware
/// matching for the tracker). Memory is quadratic and time cubic in the
/// larger of the two sets, so callers bound them: the tracker segments
/// through [`segment_cells_physical_capped`].
pub fn match_cells_with(
    a: &[CellBlob],
    b: &[CellBlob],
    scale: PixelScale,
    costs: &MatchCost,
) -> Vec<(usize, usize)> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    // Square cost matrix padded with the forbidden cost; assignments at or
    // above `forbidden` are dropped afterwards, which is how the gate and
    // the padding both work. Note the padding is a finite constant far
    // above any admissible cost, so the optimiser maximises the NUMBER of
    // in-gate matches before it minimises cost — a gate-edge pairing
    // still beats a birth plus a death. Making "unmatched" a priced option
    // is the follow-up scoped in #639.
    let n = a.len().max(b.len());
    let forbidden = costs.gate * 10.0 + 1e6;
    let mut cost = vec![forbidden; n * n];
    for (i, ca) in a.iter().enumerate() {
        for (j, cb) in b.iter().enumerate() {
            if let Some(c) = costs.cost(scale, ca, cb) {
                cost[i * n + j] = c;
            }
        }
    }
    hungarian(&cost, n)
        .into_iter()
        .enumerate()
        .filter(|&(row, col)| row < a.len() && col < b.len() && cost[row * n + col] < forbidden)
        .collect()
}

/// Classic O(n³) Hungarian algorithm (Kuhn–Munkres, potentials + augmenting
/// paths). Returns `assignment[row] = col`. Small n (cells per frame; the
/// tracker caps it at `cells2d::MAX_TRACKED_CELLS`), so clarity beats
/// cleverness. Costs must be finite; over any other it may assign nothing,
/// but it always ends (#1616).
fn hungarian(cost: &[f32], n: usize) -> Vec<usize> {
    // 1-indexed potentials formulation (standard competitive-programming
    // form, adapted from e2e-verified references).
    debug_assert!(cost.iter().all(|c| c.is_finite()));
    let inf = f32::INFINITY;
    let mut u = vec![0f32; n + 1];
    let mut v = vec![0f32; n + 1];
    let mut p = vec![0usize; n + 1]; // p[col] = row matched to col
    let mut way = vec![0usize; n + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![inf; n + 1];
        let mut used = vec![false; n + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = inf;
            let mut j1 = 0usize;
            for j in 1..=n {
                if used[j] {
                    continue;
                }
                let cur = cost[(i0 - 1) * n + (j - 1)] - u[i0] - v[j];
                if cur < minv[j] {
                    minv[j] = cur;
                    way[j] = j0;
                }
                if minv[j] < delta {
                    delta = minv[j];
                    j1 = j;
                }
            }
            if j1 == 0 {
                // No column has a cost below infinity: without finite costs
                // the search would go round this row forever.
                return vec![usize::MAX; n];
            }
            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut assignment = vec![usize::MAX; n];
    for j in 1..=n {
        if p[j] != 0 {
            assignment[p[j] - 1] = j - 1;
        }
    }
    assignment
}

/// Growth/decay class of an observed cell at forecast creation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrowthClass {
    Growing,
    Decaying,
    /// No matched predecessor in the previous frame (newborn or fast mover).
    Unknown,
}

/// Classify `current` cells as growing/decaying from the sign of the
/// volume-proxy change against their matched predecessor in `previous`
/// (Ritvanen et al. 2025 use the volume-rain-rate derivative at creation
/// time). Returns one class per `current` cell.
///
/// This is the offline verifier's label: it sorts observed cells into the
/// growing and decaying strata of [`score_objects`], in `skill_spike`. It
/// compares two frames, keeps no memory and has no deadband. Equal volumes
/// count as growing, and a cell without a predecessor is
/// [`GrowthClass::Unknown`].
///
/// **Independent of the live label by contract (#654).** The tracker's
/// verdict, `volume_trend` in [`crate::cells2d`], served as the cell property
/// of that name, holds its answer inside a deadband around an anchor volume.
/// The two may disagree on the same cell, and that is intended: a verifier
/// must not depend on the logic it scores, or a change to the tracker would
/// also move the strata it is judged by, and scores from before and after it
/// would not compare. Do not share code between them. Pinned by
/// `verifier_and_live_growth_labels_differ_by_contract` in `cells2d`.
///
/// It is the paper's idea, not its exact rule: the paper estimates the
/// derivative from three to five values around the creation time, also calls
/// a track that ends at the next step decaying, and gives no rule for a zero
/// derivative.
pub fn classify_growth(
    previous: &[CellBlob],
    current: &[CellBlob],
    scale: PixelScale,
    gate: f32,
) -> Vec<GrowthClass> {
    let mut classes = vec![GrowthClass::Unknown; current.len()];
    for (pi, ci) in match_cells(previous, current, scale, gate) {
        classes[ci] = if current[ci].volume >= previous[pi].volume {
            GrowthClass::Growing
        } else {
            GrowthClass::Decaying
        };
    }
    classes
}

/// Object-level contingency for one (lead, stratum): forecast cells matched
/// to observed cells are hits; unmatched forecast cells are false alarms;
/// unmatched observed cells are misses.
#[derive(Debug, Clone, Copy, Default)]
pub struct ObjectScores {
    pub hits: u64,
    pub misses: u64,
    pub false_alarms: u64,
    /// Sum of matched centroid distances, in the units of the
    /// [`PixelScale`] used for matching (km for a real grid) — divide by
    /// `hits` for the mean location error.
    pub centroid_error: f64,
}

impl ObjectScores {
    pub fn pod(&self) -> Option<f64> {
        let den = self.hits + self.misses;
        (den > 0).then_some(self.hits as f64 / den as f64)
    }

    pub fn far(&self) -> Option<f64> {
        let den = self.hits + self.false_alarms;
        (den > 0).then_some(self.false_alarms as f64 / den as f64)
    }

    pub fn csi(&self) -> Option<f64> {
        let den = self.hits + self.misses + self.false_alarms;
        (den > 0).then_some(self.hits as f64 / den as f64)
    }

    pub fn mean_centroid_error(&self) -> Option<f64> {
        (self.hits > 0).then_some(self.centroid_error / self.hits as f64)
    }

    pub fn merge(&mut self, other: &ObjectScores) {
        self.hits += other.hits;
        self.misses += other.misses;
        self.false_alarms += other.false_alarms;
        self.centroid_error += other.centroid_error;
    }
}

/// Score forecast cells against observed cells (one lead time). When
/// `observed_classes` is given (from [`classify_growth`] on the observation
/// side at forecast creation), misses and hits are attributed to the
/// returned per-class scores as well.
///
/// **Metric caveat**: false alarms only enter the overall score — a
/// spurious forecast cell has no observed class to attribute to — so the
/// per-class scores carry hits and misses only. Report them as
/// [`ObjectScores::pod`]; their `csi()` would numerically equal POD and
/// must not be presented next to the overall CSI as the same metric.
pub fn score_objects(
    forecast: &[CellBlob],
    observed: &[CellBlob],
    observed_classes: Option<&[GrowthClass]>,
    scale: PixelScale,
    gate: f32,
) -> (ObjectScores, ObjectScores, ObjectScores) {
    let matches = match_cells(forecast, observed, scale, gate);
    let mut overall = ObjectScores::default();
    let mut growing = ObjectScores::default();
    let mut decaying = ObjectScores::default();

    let mut observed_hit = vec![false; observed.len()];
    for &(fi, oi) in &matches {
        observed_hit[oi] = true;
        let err = scale.distance(forecast[fi].centroid, observed[oi].centroid) as f64;
        overall.hits += 1;
        overall.centroid_error += err;
        if let Some(classes) = observed_classes {
            match classes[oi] {
                GrowthClass::Growing => {
                    growing.hits += 1;
                    growing.centroid_error += err;
                }
                GrowthClass::Decaying => {
                    decaying.hits += 1;
                    decaying.centroid_error += err;
                }
                GrowthClass::Unknown => {}
            }
        }
    }
    overall.false_alarms += (forecast.len() - matches.len()) as u64;
    for (oi, hit) in observed_hit.iter().enumerate() {
        if !hit {
            overall.misses += 1;
            if let Some(classes) = observed_classes {
                match classes[oi] {
                    GrowthClass::Growing => growing.misses += 1,
                    GrowthClass::Decaying => decaying.misses += 1,
                    GrowthClass::Unknown => {}
                }
            }
        }
    }
    (overall, growing, decaying)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_with_discs(w: usize, h: usize, discs: &[(f32, f32, f32, f32)]) -> Grid {
        // discs: (cx, cy, r, value)
        let mut data = vec![0.0f32; w * h];
        for (i, cell) in data.iter_mut().enumerate() {
            let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
            for &(cx, cy, r, v) in discs {
                if (x - cx).powi(2) + (y - cy).powi(2) <= r * r {
                    *cell = (*cell).max(v);
                }
            }
        }
        Grid::new(w, h, data)
    }

    #[test]
    fn physical_floor_is_independent_of_resolution_and_labels_stay_compact() {
        for (pixels, resolution) in [(1, 2.0), (4, 1.0), (16, 0.5)] {
            let scale = PixelScale::uniform(resolution, resolution);
            let grid = Grid::new(pixels, 1, vec![40.0; pixels]);
            let (cells, labels) = segment_cells_physical(&grid, 35.0, 2.5, scale);
            assert_eq!(cells.len(), 1);
            assert!((cells[0].area_km2(scale) - 4.0).abs() < 1e-6);
            assert!(labels.iter().all(|&v| v == 1));
            assert!(segment_cells_physical(&grid, 35.0, 4.1, scale).0.is_empty());
        }
        // Equal pixel counts at opposite ends of the Nordic grid have different
        // areas. The discarded northern component must not leave a label hole.
        let scale = PixelScale::lonlat([6.7, 56.0, 43.0, 72.0], 1240, 1829);
        let mut grid = Grid::filled_nodata(1240, 1829);
        for x in 1..3 {
            grid.data[x] = 40.0;
            grid.data[1828 * 1240 + x] = 40.0;
        }
        let (cells, labels) = segment_cells_physical(&grid, 35.0, 2.5, scale);
        assert_eq!(cells.len(), 1);
        assert_eq!(labels[1], 0);
        assert_eq!(labels[1828 * 1240 + 1], 1);
        assert!(cells[0].centroid.1 > 1828.0);
    }

    #[test]
    fn capped_segmentation_keeps_the_largest_cells_in_scan_order() {
        let scale = PixelScale::UNIT;
        // Scan order A, B, C, D; B has the smallest volume.
        let grid = grid_with_discs(
            120,
            120,
            &[
                (25.0, 25.0, 6.0, 45.0),
                (90.0, 25.0, 3.0, 40.0),
                (25.0, 90.0, 5.0, 50.0),
                (90.0, 90.0, 4.0, 45.0),
            ],
        );
        let (all, all_labels) = segment_cells_physical(&grid, 35.0, 2.5, scale);
        assert_eq!(all.len(), 4);
        let smallest = (0..4)
            .min_by(|&a, &b| all[a].volume.total_cmp(&all[b].volume))
            .unwrap();
        assert_eq!(smallest, 1, "B is the weakest disc");

        let (kept, labels, dropped) = segment_cells_physical_capped(&grid, 35.0, 2.5, scale, 3);
        assert_eq!((kept.len(), dropped), (3, 1));
        let survivors = [0, 2, 3];
        for (cell, &i) in kept.iter().zip(&survivors) {
            assert_eq!(cell.centroid, all[i].centroid);
            assert_eq!(cell.volume, all[i].volume);
        }
        // The dropped component is background; the rest are renumbered in
        // scan order, compact from 1.
        for (&capped, &full) in labels.iter().zip(&all_labels) {
            let expected = match full {
                0 | 2 => 0,
                1 => 1,
                3 => 2,
                4 => 3,
                _ => unreachable!(),
            };
            assert_eq!(capped, expected);
        }

        // At or above the cell count, the cap changes nothing.
        for cap in [4, usize::MAX] {
            let (same, same_labels, none) =
                segment_cells_physical_capped(&grid, 35.0, 2.5, scale, cap);
            assert_eq!(none, 0);
            assert_eq!(same_labels, all_labels);
            assert_eq!(
                same.iter().map(|c| c.centroid).collect::<Vec<_>>(),
                all.iter().map(|c| c.centroid).collect::<Vec<_>>()
            );
        }

        // Equal volumes keep the first in scan order; a cap of 0 keeps none.
        let twins = grid_with_discs(60, 20, &[(10.0, 10.0, 4.0, 45.0), (45.0, 10.0, 4.0, 45.0)]);
        let (one, one_labels, dropped) = segment_cells_physical_capped(&twins, 35.0, 2.5, scale, 1);
        assert_eq!((one.len(), dropped), (1, 1));
        assert!(one[0].centroid.0 < 30.0);
        assert!(one_labels.iter().all(|&l| l <= 1));
        let (none, none_labels, dropped) =
            segment_cells_physical_capped(&twins, 35.0, 2.5, scale, 0);
        assert_eq!((none.len(), dropped), (0, 2));
        assert!(none_labels.iter().all(|&l| l == 0));
    }

    #[test]
    fn physical_area_sums_rows_instead_of_using_intensity_centroid() {
        let scale = PixelScale::lonlat([20.0, 56.0, 21.0, 72.0], 1, 2);
        let grid = Grid::new(1, 2, vec![60.0, 35.0]);
        let (cells, _) = segment_cells_physical(&grid, 35.0, 0.0, scale);
        let expected =
            crate::KM_PER_DEG.powi(2) * 8.0 * (68f64.to_radians().cos() + 60f64.to_radians().cos());
        assert!((cells[0].area_km2(scale) / expected - 1.0).abs() < 1e-6);
        assert!(
            (cells[0].area_km2(scale) / (2.0 * scale.pixel_area(cells[0].centroid.1)) - 1.0).abs()
                > 0.1
        );
    }

    #[test]
    fn row_distances_agree_with_great_circle_and_are_symmetric() {
        let extent = [6.7, 56.0, 43.0, 72.0];
        let scale = PixelScale::lonlat(extent, 1240, 1829);
        for row in [0.5, 914.5, 1828.5] {
            let lat = 72.0 - f64::from(row) / 1829.0 * 16.0;
            let expected =
                ds_core::geo::great_circle_distance_m(20.0, lat, 20.0 + 10.0 * 36.3 / 1240.0, lat)
                    / 1000.0;
            let a = (400.0, row);
            let b = (410.0, row);
            let actual = f64::from(scale.distance(a, b));
            assert!((actual / expected - 1.0).abs() < 0.002);
            assert_eq!(scale.distance(a, b), scale.distance(b, a));
            let (rx, ry) = scale.radius_pixels(row, 5.0);
            assert!(rx * scale.x_at(row) >= 5.0 - 1e-5);
            assert!((ry * scale.y - 5.0).abs() < 1e-5);
        }
    }

    #[test]
    fn segments_distinct_cells_with_centroids_and_min_area() {
        let g = grid_with_discs(
            200,
            120,
            &[(40.0, 40.0, 10.0, 45.0), (150.0, 80.0, 6.0, 40.0)],
        );
        let cells = segment_cells(&g, 35.0, 5);
        assert_eq!(cells.len(), 2);
        let mut byx = cells.clone();
        byx.sort_by(|a, b| a.centroid.0.total_cmp(&b.centroid.0));
        assert!((byx[0].centroid.0 - 40.0).abs() < 1.5);
        assert!((byx[0].centroid.1 - 40.0).abs() < 1.5);
        assert!((byx[1].centroid.0 - 150.0).abs() < 1.5);
        assert!(byx[0].area > byx[1].area);

        // A speck below min_area disappears.
        let speck = grid_with_discs(64, 64, &[(30.0, 30.0, 1.0, 50.0)]);
        assert!(segment_cells(&speck, 35.0, 8).is_empty());
    }

    #[test]
    fn label_map_is_one_based_compacted_and_drops_specks() {
        // The label-map contract is load-bearing for the growth/decay
        // tendency application (label k ⇔ blobs[k-1]): raw component labels
        // are compacted to 1-based retained-blob indices in creation
        // (row-major first-encounter) order; background and sub-min_area
        // components are 0. An off-by-one here silently applies one cell's
        // tendency to another's pixels.
        let g = grid_with_discs(
            60,
            30,
            &[
                (10.0, 10.0, 4.0, 45.0), // blob 1 (encountered first)
                (40.0, 20.0, 3.0, 40.0), // blob 2
                (55.0, 5.0, 0.8, 50.0),  // speck, dropped by min_area
            ],
        );
        let (blobs, labels) = segment_cells_labeled(&g, 35.0, 5);
        assert_eq!(blobs.len(), 2);
        assert_eq!(labels.len(), 60 * 30);
        // Every pixel of blobs[k] carries label k+1; the speck and the
        // background are 0.
        for (i, &l) in labels.iter().enumerate() {
            let (x, y) = ((i % 60) as f32 + 0.5, (i / 60) as f32 + 0.5);
            let expect = if (x - 10.0).powi(2) + (y - 10.0).powi(2) <= 16.0 {
                1
            } else if (x - 40.0).powi(2) + (y - 20.0).powi(2) <= 9.0 {
                2
            } else {
                0 // background AND the dropped speck
            };
            assert_eq!(l, expect, "pixel ({x}, {y})");
        }
        // Consistency with the blob list: label areas match blob areas and
        // blobs come back in creation order.
        assert!(blobs[0].centroid.0 < blobs[1].centroid.0);
        for (k, b) in blobs.iter().enumerate() {
            let count = labels.iter().filter(|&&l| l == (k + 1) as u32).count();
            assert_eq!(count, b.area);
        }
    }

    #[test]
    fn matching_respects_gate_and_prefers_nearest() {
        let a = grid_with_discs(200, 100, &[(50.0, 50.0, 8.0, 45.0)]);
        let b = grid_with_discs(
            200,
            100,
            &[(58.0, 50.0, 8.0, 45.0), (150.0, 50.0, 8.0, 45.0)],
        );
        let ca = segment_cells(&a, 35.0, 5);
        let cb = segment_cells(&b, 35.0, 5);
        let m = match_cells(&ca, &cb, PixelScale::UNIT, 20.0);
        assert_eq!(m.len(), 1, "only the near cell is inside the gate");
        let (_, bi) = m[0];
        assert!((cb[bi].centroid.0 - 58.0).abs() < 1.5);
    }

    #[test]
    fn anisotropic_scale_gates_the_y_axis_correctly() {
        // Two cells 10 px apart in y. With y = 2 km/px that is 20 km: inside
        // a 25 km gate, outside a 15 km gate — an isotropic 1 km/px scale
        // would wrongly accept the latter.
        let a = grid_with_discs(100, 100, &[(50.0, 40.0, 6.0, 45.0)]);
        let b = grid_with_discs(100, 100, &[(50.0, 50.0, 6.0, 45.0)]);
        let ca = segment_cells(&a, 35.0, 5);
        let cb = segment_cells(&b, 35.0, 5);
        let scale = PixelScale::uniform(1.0, 2.0);
        assert_eq!(match_cells(&ca, &cb, scale, 25.0).len(), 1);
        assert_eq!(match_cells(&ca, &cb, scale, 15.0).len(), 0);
        assert_eq!(match_cells(&ca, &cb, PixelScale::UNIT, 15.0).len(), 1);
    }

    #[test]
    fn hungarian_finds_globally_optimal_pairing() {
        // The classic greedy-fails swap, on a vertical line (gate 15 px):
        //   f0 (60,50): 5 px from o0 (60,45), 6 px from o1 (60,56)
        //   f1 (60,38.5): 6.5 px from o0, 17.5 px (gated out) from o1
        // Greedy nearest-first pairs f0–o0 and strands f1; the optimal
        // assignment pairs f0–o1 and f1–o0, matching both.
        let f = grid_with_discs(
            120,
            100,
            &[(60.0, 50.0, 3.0, 45.0), (60.0, 38.5, 3.0, 45.0)],
        );
        let o = grid_with_discs(
            120,
            100,
            &[(60.0, 45.0, 3.0, 45.0), (60.0, 56.0, 3.0, 45.0)],
        );
        let cf = segment_cells(&f, 35.0, 5);
        let co = segment_cells(&o, 35.0, 5);
        assert_eq!((cf.len(), co.len()), (2, 2), "discs must not merge");
        let m = match_cells(&cf, &co, PixelScale::UNIT, 15.0);
        assert_eq!(m.len(), 2, "optimal assignment matches both");
    }

    #[test]
    fn growth_classification_by_volume_change() {
        let prev = grid_with_discs(
            200,
            100,
            &[(50.0, 50.0, 6.0, 40.0), (150.0, 50.0, 10.0, 50.0)],
        );
        let cur = grid_with_discs(
            200,
            100,
            &[(54.0, 50.0, 9.0, 46.0), (154.0, 50.0, 6.0, 42.0)],
        );
        let cp = segment_cells(&prev, 35.0, 5);
        let cc = segment_cells(&cur, 35.0, 5);
        let classes = classify_growth(&cp, &cc, PixelScale::UNIT, 20.0);
        let mut by_x: Vec<(f32, GrowthClass)> = cc
            .iter()
            .zip(&classes)
            .map(|(c, k)| (c.centroid.0, *k))
            .collect();
        by_x.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(by_x[0].1, GrowthClass::Growing);
        assert_eq!(by_x[1].1, GrowthClass::Decaying);
    }

    #[test]
    fn object_scores_attribute_hits_misses_and_false_alarms() {
        let observed = grid_with_discs(
            300,
            100,
            &[(50.0, 50.0, 8.0, 45.0), (150.0, 50.0, 8.0, 45.0)],
        );
        // Forecast: hits the first cell 6 px off, misses the second, and
        // invents a third far away.
        let forecast = grid_with_discs(
            300,
            100,
            &[(56.0, 50.0, 8.0, 45.0), (250.0, 50.0, 8.0, 45.0)],
        );
        let co = segment_cells(&observed, 35.0, 5);
        let cf = segment_cells(&forecast, 35.0, 5);
        let classes = vec![GrowthClass::Growing, GrowthClass::Decaying];
        let (overall, growing, decaying) =
            score_objects(&cf, &co, Some(&classes), PixelScale::UNIT, 20.0);
        assert_eq!(
            (overall.hits, overall.misses, overall.false_alarms),
            (1, 1, 1)
        );
        assert_eq!(overall.csi(), Some(1.0 / 3.0));
        let err = overall.mean_centroid_error().unwrap();
        assert!((err - 6.0).abs() < 1.5, "centroid error ~6 px, got {err}");
        assert_eq!((growing.hits, growing.misses), (1, 0));
        assert_eq!((decaying.hits, decaying.misses), (0, 1));
    }

    #[test]
    fn similarity_breaks_a_distance_tie_that_pure_distance_gets_wrong() {
        // Two cells swap places between frames in a way that makes the
        // CROSSED pairing cheaper on distance: small at x=0 and large at
        // x=4 become large at x=1 and small at x=3. Crossed costs 1+1,
        // straight costs 3+3. A cell does not turn from 10 px into 400 px
        // and back in five minutes; the similarity term must prefer
        // straight even at 2 km extra distance per pair.
        let mk = |x: f32, area: usize, max: f32| CellBlob {
            centroid: (x, 0.0),
            area,
            physical_area_km2: None,
            volume: area as f32 * 8.0,
            max_value: max,
        };
        let a = vec![mk(0.0, 10, 40.0), mk(4.0, 400, 52.0)];
        let b = vec![mk(1.0, 400, 52.0), mk(3.0, 10, 40.0)];
        let mut plain = match_cells(&a, &b, PixelScale::UNIT, 20.0);
        plain.sort_unstable();
        assert_eq!(
            plain,
            vec![(0, 0), (1, 1)],
            "distance alone picks the crossed pairing"
        );
        let mut sim = match_cells_with(&a, &b, PixelScale::UNIT, &MatchCost::with_similarity(20.0));
        sim.sort_unstable();
        assert_eq!(sim, vec![(0, 1), (1, 0)], "similarity keeps like with like");
    }

    #[test]
    fn similarity_penalties_stay_below_the_jitter_allowance() {
        // A lone cell that doubles in area and gains 10 dB must still cost
        // less than BASE_GATE_KM (3 km) of extra distance, so an evolving
        // cell with no competitor never loses its own successor.
        let a = CellBlob {
            centroid: (0.0, 0.0),
            area: 20,
            physical_area_km2: None,
            volume: 160.0,
            max_value: 42.0,
        };
        let b = CellBlob {
            centroid: (0.0, 0.0),
            area: 40,
            physical_area_km2: None,
            volume: 400.0,
            max_value: 52.0,
        };
        let c = MatchCost::with_similarity(20.0)
            .cost(PixelScale::UNIT, &a, &b)
            .unwrap();
        assert!(
            c < 3.0,
            "doubling + 10 dB costs {c} km, must stay under the 3 km base gate"
        );
        assert!(
            MatchCost::with_similarity(1.0)
                .cost(
                    PixelScale::UNIT,
                    &a,
                    &CellBlob {
                        centroid: (2.0, 0.0),
                        ..b.clone()
                    }
                )
                .is_none(),
            "the gate is on distance only"
        );
    }

    /// A NaN distance, from a zero pixel scale say, is outside the gate: a
    /// row of NaN costs once had the assignment look for a minimum forever
    /// (#1616).
    #[test]
    fn a_nan_distance_never_matches_and_the_assignment_ends() {
        let blob = |x: f32, y: f32| CellBlob {
            centroid: (x, y),
            area: 20,
            physical_area_km2: Some(20.0),
            volume: 100.0,
            max_value: 45.0,
        };
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let lost = [blob(f32::NAN, 1.0), blob(f32::NAN, f32::NAN)];
            let seen = [blob(1.0, 1.0), blob(9.0, 9.0)];
            let none = match_cells(&lost, &seen, PixelScale::UNIT, 5.0);
            // One lost cell leaves the others' matches alone.
            let mixed = [blob(f32::NAN, 1.0), blob(8.0, 9.0)];
            let one = match_cells(&mixed, &seen, PixelScale::UNIT, 5.0);
            done.send((none, one)).unwrap();
        });
        let (none, one) = wait
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the assignment ends");
        assert_eq!(none, []);
        assert_eq!(one, [(1, 1)]);
    }
}
