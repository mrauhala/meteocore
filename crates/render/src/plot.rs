//! Minimal dependency-free line-chart rasteriser.
//!
//! Renders EDR vertical-profile and time-series responses to PNG without a
//! charting or font crate — it draws into an RGBA buffer with a small
//! embedded 5×7 bitmap font and hands the buffer to [`crate::encode_png`].
//! All label text is upper-cased before drawing, so the font needs no
//! lower-case letters. It covers printable ASCII and the other characters
//! that units and titles use.
//!
//! One [`Panel`] is drawn per parameter (stacked vertically); within a panel
//! every [`Series`] is overlaid in a cycling colour with a legend.

use std::fmt;
use std::sync::Arc;

use chrono::DateTime;

use ds_core::error::DataServerError;
use ds_core::raster_paint::clip_segment;

use crate::colormap::ColorMap;
use crate::encode_png;

/// One labelled line within a panel. `points` are `(x, y)` in data
/// coordinates; a `None` in *either* coordinate breaks the line (a gap, not a
/// zero). Both ends are optional because the nullable coordinate differs by
/// plot kind: a time series has a null *value* (y), a vertical profile has a
/// null *value* on x with the level always present on y.
#[derive(Debug, Clone)]
pub struct Series {
    pub label: String,
    pub points: Vec<(Option<f64>, Option<f64>)>,
}

/// One stacked sub-plot (one parameter). The vertical axis carries the
/// domain coordinate (profile) or the value (time series); see the api-edr
/// `plot_convert` module for how domains map onto these fields.
#[derive(Debug, Clone)]
pub struct Panel {
    /// Centred title (the parameter label).
    pub title: String,
    /// Horizontal-axis caption.
    pub x_label: String,
    /// Vertical-axis caption.
    pub y_label: String,
    /// When true the y axis grows downward (pressure / model level): the
    /// largest value sits at the bottom.
    pub y_invert: bool,
    /// When true x values are epoch seconds and ticks are formatted as time.
    pub x_is_time: bool,
    pub series: Vec<Series>,
}

/// A polyline drawn over a [`Heatmap`]'s plot area in axis units — e.g.
/// the radar lowest-beam coverage floor (#514), a freezing level, a
/// tropopause. Segments are clipped to the plot frame, so points may
/// legitimately run below the axis floor or above its ceiling.
#[derive(Debug, Clone)]
pub struct OverlayLine {
    /// Small caption drawn near the line's right end (blank = none).
    pub label: String,
    /// Opaque line (and label) colour.
    pub color: [u8; 3],
    /// `(x, y)` vertices in the heatmap's axis units. A non-finite
    /// coordinate breaks the polyline (a gap), like a plot series.
    pub points: Vec<(f64, f64)>,
    /// When set, the region between the polyline and the bottom of the
    /// plot is hatched with this colour — a "not observed" texture that
    /// stays visually distinct from nodata-white cells without hiding
    /// any cell that does carry data. Assumes x-monotonic `points`.
    pub hatch_below: Option<[u8; 3]>,
}

/// A 2-D colour-mapped field for [`render_heatmap`] — the EDR `Section`
/// (radar cross-section) plot. `values` is row-major over the along-path
/// axis then the vertical axis: `values[node * z_len + level]`, matching
/// the CoverageJSON `Section` ndarray shape `[n_nodes, n_z]`. A `None`
/// cell renders with the colormap's nodata colour.
#[derive(Clone)]
pub struct Heatmap {
    /// Centred title (the parameter label).
    pub title: String,
    /// Horizontal-axis caption (e.g. "Distance (km)").
    pub x_label: String,
    /// Vertical-axis caption (e.g. "Height above antenna (m)").
    pub y_label: String,
    /// Caption for the colour bar (the value unit, e.g. "dBZ").
    pub value_label: String,
    /// Monotonic along-path coordinate per column (length `x_len`).
    pub x_values: Vec<f64>,
    /// Monotonic vertical coordinate per row (length `z_len`), ascending.
    pub y_values: Vec<f64>,
    /// Row-major `[node][level]` cell values; length `x_values.len() *
    /// y_values.len()`.
    pub values: Vec<Option<f64>>,
    /// Colours this panel's cells and colour bar. Each panel has its own,
    /// so stacked parameters each draw with their own palette (#1159).
    pub colormap: Arc<dyn ColorMap>,
    /// Colour-bar lower / upper bounds (the colormap's value range).
    pub value_min: f64,
    pub value_max: f64,
    /// Overlay polylines drawn on top of the cell fill.
    pub overlays: Vec<OverlayLine>,
}

impl fmt::Debug for Heatmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heatmap")
            .field("title", &self.title)
            .field("value_label", &self.value_label)
            .field("x_len", &self.x_values.len())
            .field("y_len", &self.y_values.len())
            .field("value_min", &self.value_min)
            .field("value_max", &self.value_max)
            .field("overlays", &self.overlays.len())
            .finish_non_exhaustive()
    }
}

/// One time of a [`TimeHeight`] panel: a vertical profile on its own levels.
#[derive(Debug, Clone)]
pub struct TimeHeightColumn {
    /// Epoch seconds.
    pub time: f64,
    /// The profile's levels, in any order. Empty when the panel's parameter
    /// has no profile at this time: the column stays blank.
    pub levels: Vec<f64>,
    /// One value per level.
    pub values: Vec<Option<f64>>,
}

/// A time-height section for [`render_time_height`]: time along x, the level
/// along y, the value as colour. Each column keeps the levels of its own
/// profile, so profiles on different vertical axes are drawn without
/// interpolation. A `None` value draws in the colormap's nodata colour.
#[derive(Clone)]
pub struct TimeHeight {
    /// Centred title (the parameter label).
    pub title: String,
    /// Vertical-axis caption.
    pub y_label: String,
    /// When true the y axis grows downward (pressure / model level).
    pub y_invert: bool,
    /// Caption for the colour bar (the value unit).
    pub value_label: String,
    /// The profiles, by ascending distinct time.
    pub columns: Vec<TimeHeightColumn>,
    /// Colours this panel's cells and colour bar.
    pub colormap: Arc<dyn ColorMap>,
    /// Colour-bar lower / upper bounds (the colormap's value range).
    pub value_min: f64,
    pub value_max: f64,
}

impl fmt::Debug for TimeHeight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimeHeight")
            .field("title", &self.title)
            .field("y_label", &self.y_label)
            .field("y_invert", &self.y_invert)
            .field("value_label", &self.value_label)
            .field("columns", &self.columns)
            .field("value_min", &self.value_min)
            .field("value_max", &self.value_max)
            .finish_non_exhaustive()
    }
}

const BLACK: [u8; 3] = [0x20, 0x20, 0x20];
const FRAME: [u8; 3] = [0x55, 0x55, 0x55];
const GRID: [u8; 3] = [0xe2, 0xe2, 0xe2];

/// Distinct, colour-blind-friendly series colours (cycled).
const SERIES_COLORS: [[u8; 3]; 8] = [
    [0x1f, 0x77, 0xb4],
    [0xd6, 0x27, 0x28],
    [0x2c, 0xa0, 0x2c],
    [0xff, 0x7f, 0x0e],
    [0x94, 0x67, 0xbd],
    [0x8c, 0x56, 0x4b],
    [0x17, 0xbe, 0xcf],
    [0xe3, 0x77, 0xc2],
];

/// A mutable RGBA canvas with primitive drawing ops.
struct Canvas {
    w: i32,
    h: i32,
    buf: Vec<u8>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Canvas {
            w: w as i32,
            h: h as i32,
            buf: vec![0xff; (w as usize) * (h as usize) * 4],
        }
    }

    #[inline]
    fn put(&mut self, x: i32, y: i32, c: [u8; 3]) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let i = ((y * self.w + x) as usize) * 4;
        self.buf[i] = c[0];
        self.buf[i + 1] = c[1];
        self.buf[i + 2] = c[2];
        self.buf[i + 3] = 0xff;
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: [u8; 3]) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.put(xx, yy, c);
            }
        }
    }

    fn hline(&mut self, x0: i32, x1: i32, y: i32, c: [u8; 3]) {
        for x in x0.min(x1)..=x0.max(x1) {
            self.put(x, y, c);
        }
    }

    fn vline(&mut self, x: i32, y0: i32, y1: i32, c: [u8; 3]) {
        for y in y0.min(y1)..=y0.max(y1) {
            self.put(x, y, c);
        }
    }

    /// Bresenham line.
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 3]) {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let (mut x, mut y) = (x0, y0);
        loop {
            self.put(x, y, c);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 3]) {
        self.hline(x0, x1, y0, c);
        self.hline(x0, x1, y1, c);
        self.vline(x0, y0, y1, c);
        self.vline(x1, y0, y1, c);
    }

    /// Draw upper-cased `text` with the top-left of the first glyph at
    /// `(x, y)`. Returns the x just past the text.
    fn text(&mut self, x: i32, y: i32, text: &str, c: [u8; 3], scale: i32) -> i32 {
        let mut cx = x;
        for ch in text.chars() {
            let glyph = glyph(ch.to_ascii_uppercase());
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..GLYPH_W {
                    if bits & (1 << (GLYPH_W - 1 - col)) != 0 {
                        self.fill_rect(
                            cx + col as i32 * scale,
                            y + row as i32 * scale,
                            scale,
                            scale,
                            c,
                        );
                    }
                }
            }
            cx += (GLYPH_W as i32 + 1) * scale;
        }
        cx
    }
}

/// Rendered width of `text` at `scale`, in pixels.
fn text_width(text: &str, scale: i32) -> i32 {
    text.chars().count() as i32 * (GLYPH_W as i32 + 1) * scale
}

/// The space above and below a line panel's plot frame.
const CHART_MARGIN_TOP: i32 = 26;
const CHART_MARGIN_BOTTOM: i32 = 30;

/// The smallest height, in pixels, of one stacked [`render_chart`] panel:
/// its margins plus the lowest frame it draws a line in. Lower than
/// [`HEATMAP_MIN_PANEL_PX`], since charts this low have always been drawn.
pub const CHART_MIN_PANEL_PX: u32 = (CHART_MARGIN_TOP + CHART_MARGIN_BOTTOM) as u32 + 5;

/// Render `panels` (stacked vertically) to PNG bytes. An image without
/// [`CHART_MIN_PANEL_PX`] for each panel is an error, never a blank image.
pub fn render_chart(panels: &[Panel], width: u32, height: u32) -> Result<Vec<u8>, DataServerError> {
    if panels.is_empty() {
        return Err(DataServerError::Render("no panels to plot".into()));
    }
    // Bound the worst-case canvas: this runs synchronously on the request
    // worker, so cap the buffer well below the WMS raster sizes.
    let width = width.clamp(160, 2000);
    let height = height.clamp(120, HEATMAP_MAX_HEIGHT_PX);
    check_panel_height(panels.len(), height, CHART_MIN_PANEL_PX)?;
    let mut cv = Canvas::new(width, height);

    let n = panels.len() as i32;
    let panel_h = cv.h / n;
    for (i, panel) in panels.iter().enumerate() {
        let top = i as i32 * panel_h;
        draw_panel(&mut cv, panel, top, panel_h);
    }

    encode_png(&cv.buf, width, height)
}

/// The smallest height, in pixels, of one stacked [`render_heatmap`]
/// panel: its top and bottom margins plus a few plot rows. A caller that
/// sizes the image picks at least `panels ×` this, within the 2000 px
/// height clamp, or [`render_heatmap`] fails.
pub const HEATMAP_MIN_PANEL_PX: u32 = 64;

/// The largest image height [`render_heatmap`] and [`render_chart`] draw; a
/// taller request is clamped to it.
pub const HEATMAP_MAX_HEIGHT_PX: u32 = 2000;

/// An error when an image `height` px high has less than `min_panel` px for
/// each of `panels` stacked panels: a lower panel would silently skip
/// drawing and leave an all-white PNG.
fn check_panel_height(panels: usize, height: u32, min_panel: u32) -> Result<(), DataServerError> {
    let need = panels as u64 * u64::from(min_panel);
    if u64::from(height) < need {
        return Err(DataServerError::Render(format!(
            "image height {height}px is too small for {panels} stacked panel(s) \
             (need ≥ {need}px); raise `height` or filter to one parameter with \
             `parameter-name`"
        )));
    }
    Ok(())
}

/// Render one or more [`Heatmap`]s (stacked vertically) to PNG bytes —
/// the EDR cross-section (`Section`) plot. Each heatmap is colour-mapped
/// with its own `colormap`, over its own `value_min`/`value_max`.
pub fn render_heatmap(
    heatmaps: &[Heatmap],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, DataServerError> {
    render_stacked(heatmaps, width, height, draw_heatmap_panel)
}

/// Render one or more [`TimeHeight`] sections (stacked vertically) to PNG
/// bytes, sized as [`render_heatmap`] sizes its panels.
pub fn render_time_height(
    sections: &[TimeHeight],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, DataServerError> {
    render_stacked(sections, width, height, draw_time_height_panel)
}

/// Stack one colour-mapped panel per item, each drawn by
/// `draw(canvas, item, top, panel height)`.
fn render_stacked<T>(
    panels: &[T],
    width: u32,
    height: u32,
    draw: impl Fn(&mut Canvas, &T, i32, i32),
) -> Result<Vec<u8>, DataServerError> {
    if panels.is_empty() {
        return Err(DataServerError::Render("no heatmaps to plot".into()));
    }
    let width = width.clamp(160, 2000);
    let height = height.clamp(120, HEATMAP_MAX_HEIGHT_PX);
    check_panel_height(panels.len(), height, HEATMAP_MIN_PANEL_PX)?;
    let mut cv = Canvas::new(width, height);

    let n = panels.len() as i32;
    let panel_h = cv.h / n;
    for (i, panel) in panels.iter().enumerate() {
        let top = i as i32 * panel_h;
        draw(&mut cv, panel, top, panel_h);
    }
    encode_png(&cv.buf, width, height)
}

/// Composite an RGBA colormap sample over the white canvas background and
/// return the opaque RGB to store. Nodata (alpha 0) becomes white.
fn over_white(c: [u8; 4]) -> [u8; 3] {
    let a = c[3] as u32;
    if a == 255 {
        return [c[0], c[1], c[2]];
    }
    let blend = |ch: u8| -> u8 { ((ch as u32 * a + 255 * (255 - a)) / 255) as u8 };
    [blend(c[0]), blend(c[1]), blend(c[2])]
}

fn draw_heatmap_panel(cv: &mut Canvas, hm: &Heatmap, top: i32, panel_h: i32) {
    // Margins: extra room on the right for the colour bar.
    let m_left = 58;
    let m_right = 64;
    let m_top = 26;
    let m_bottom = 30;

    let x0 = m_left;
    let x1 = cv.w - m_right;
    let y0 = top + m_top;
    let y1 = top + panel_h - m_bottom;
    if x1 <= x0 + 4 || y1 <= y0 + 4 {
        return;
    }

    draw_title(cv, &hm.title, top);

    let nx = hm.x_values.len();
    let nz = hm.y_values.len();
    if nx == 0 || nz == 0 || hm.values.len() != nx * nz {
        cv.rect(x0, y0, x1, y1, FRAME);
        let msg = "NO DATA";
        let w = text_width(msg, 2);
        cv.text((x0 + x1) / 2 - w / 2, (y0 + y1) / 2 - 7, msg, FRAME, 2);
        draw_captions(cv, &hm.x_label, &hm.y_label, x0, x1, y1, top);
        return;
    }

    let (ymin, ymax) = (hm.y_values[0], hm.y_values[nz - 1]);
    let (xmin, xmax) = (hm.x_values[0], hm.x_values[nx - 1]);

    // Fill the plot area. Each output pixel maps to a (node, level) cell:
    // the column is index-linear in node, the row is *value-linear* in the
    // vertical coordinate — the pixel's height value is found, then its
    // nearest level by value. Value-linear matches the y-tick placement
    // below (`py`), so labels line up even when the z levels are not
    // uniformly spaced (a caller passing irregular `y_values`).
    let pw = x1 - x0;
    let ph = y1 - y0;
    let nearest_level = |h: f64| -> usize {
        // y_values is ascending; pick the index minimising |value − h|.
        let mut best = 0usize;
        let mut best_d = f64::INFINITY;
        for (i, &yv) in hm.y_values.iter().enumerate() {
            let d = (yv - h).abs();
            if d < best_d {
                best_d = d;
                best = i;
            }
        }
        best
    };
    let span = (ymax - ymin).max(f64::EPSILON);
    for sy in 0..ph {
        // Screen y grows downward; the top row is the max height value.
        let frac_y = (sy as f64 + 0.5) / ph as f64;
        let h = ymax - frac_y * span;
        let level = nearest_level(h);
        for sx in 0..pw {
            let frac_x = (sx as f64 + 0.5) / pw as f64;
            let node = ((frac_x * nx as f64) as usize).min(nx - 1);
            let v = hm.values[node * nz + level];
            let rgb = over_white(hm.colormap.color(v));
            cv.put(x0 + sx, y0 + sy, rgb);
        }
    }
    draw_heatmap_overlays(
        cv,
        &hm.overlays,
        (x0, x1, y0, y1),
        (xmin, xmax),
        (ymin, ymax),
    );
    cv.rect(x0, y0, x1, y1, FRAME);

    // Y ticks (height) — value grows up, so the top is the max.
    let py = |y: f64| -> i32 {
        let frac = (y - ymin) / (ymax - ymin).max(f64::EPSILON);
        y1 - (frac * (y1 - y0) as f64).round() as i32
    };
    for (t, label) in value_ticks(ymin, ymax) {
        let yy = py(t);
        cv.hline(x0 - 3, x0, yy, FRAME);
        let lw = text_width(&label, 1);
        cv.text(x0 - 6 - lw, yy - 3, &label, BLACK, 1);
    }

    // X ticks (distance).
    let px = |x: f64| -> i32 {
        let frac = (x - xmin) / (xmax - xmin).max(f64::EPSILON);
        x0 + (frac * (x1 - x0) as f64).round() as i32
    };
    for (t, label) in value_ticks(xmin, xmax) {
        let xx = px(t);
        cv.vline(xx, y1, y1 + 3, FRAME);
        let lw = text_width(&label, 1);
        cv.text(xx - lw / 2, y1 + 6, &label, BLACK, 1);
    }

    let bar = ColorBar {
        colormap: hm.colormap.as_ref(),
        min: hm.value_min,
        max: hm.value_max,
        label: &hm.value_label,
    };
    draw_colorbar(cv, &bar, x1, y0, y1);
    draw_captions(cv, &hm.x_label, &hm.y_label, x0, x1, y1, top);
}

/// The edges of the cells around the ascending `centres`: midway between
/// neighbours, and each outer cell as deep outwards as inwards. A lone cell
/// reaches `lone_half` either side.
fn cell_edges(centres: &[f64], lone_half: f64) -> Vec<f64> {
    let n = centres.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![centres[0] - lone_half, centres[0] + lone_half];
    }
    let mut edges = Vec::with_capacity(n + 1);
    edges.push(centres[0] - (centres[1] - centres[0]) / 2.0);
    edges.extend(centres.windows(2).map(|w| (w[0] + w[1]) / 2.0));
    edges.push(centres[n - 1] + (centres[n - 1] - centres[n - 2]) / 2.0);
    edges
}

/// The cell of ascending `edges` holding `v`; `None` outside them all.
fn cell_at(edges: &[f64], v: f64) -> Option<usize> {
    let above = edges.partition_point(|&e| e <= v);
    (above > 0 && above < edges.len()).then(|| above - 1)
}

/// Round UTC times over `[min, max]`, at the closest spacing that leaves
/// `label_px` between them on an axis `axis_px` long.
fn round_time_ticks(min: f64, max: f64, axis_px: i32, label_px: i32) -> Vec<f64> {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const STEPS: [i64; 16] = [
        MINUTE,
        2 * MINUTE,
        5 * MINUTE,
        10 * MINUTE,
        15 * MINUTE,
        30 * MINUTE,
        HOUR,
        2 * HOUR,
        3 * HOUR,
        6 * HOUR,
        12 * HOUR,
        DAY,
        2 * DAY,
        5 * DAY,
        10 * DAY,
        30 * DAY,
    ];
    if !(min.is_finite() && max.is_finite()) || max <= min || axis_px <= 0 {
        return vec![];
    }
    let seconds_per_label = (max - min) * f64::from(label_px) / f64::from(axis_px);
    let step = STEPS
        .iter()
        .map(|&s| s as f64)
        .find(|&s| s >= seconds_per_label)
        // Past a month per label: whole months of 30 days.
        .unwrap_or_else(|| {
            let month = (30 * DAY) as f64;
            (seconds_per_label / month).ceil() * month
        });
    let first = (min / step).ceil();
    let last = (max / step).floor();
    // No more ticks than labels fit, so the axis length bounds them.
    (0..=(last - first).max(-1.0) as i64)
        .map(|i| (first + i as f64) * step)
        .filter(|t| (min..=max).contains(t))
        .collect()
}

fn draw_time_height_panel(cv: &mut Canvas, th: &TimeHeight, top: i32, panel_h: i32) {
    // The margins of `draw_heatmap_panel`, the colour bar's on the right.
    let x0 = 58;
    let x1 = cv.w - 64;
    let y0 = top + 26;
    let y1 = top + panel_h - 30;
    if x1 <= x0 + 4 || y1 <= y0 + 4 {
        return;
    }
    draw_title(cv, &th.title, top);
    draw_captions(cv, "Time (UTC)", &th.y_label, x0, x1, y1, top);

    // The y axis runs over every profile's levels, as `render_heatmap`'s
    // does over its one axis: the outermost cells end at their level.
    let (lo, hi) = th
        .columns
        .iter()
        .flat_map(|c| &c.levels)
        .filter(|l| l.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &l| {
            (lo.min(l), hi.max(l))
        });
    let times: Vec<f64> = th.columns.iter().map(|c| c.time).collect();
    let time_edges = cell_edges(&times, 1800.0);
    if lo >= hi || times.iter().any(|t| !t.is_finite()) {
        cv.rect(x0, y0, x1, y1, FRAME);
        let msg = "NO DATA";
        let w = text_width(msg, 2);
        cv.text((x0 + x1) / 2 - w / 2, (y0 + y1) / 2 - 7, msg, FRAME, 2);
        return;
    }
    let (tmin, tmax) = (time_edges[0], time_edges[time_edges.len() - 1]);
    let most_levels = th.columns.iter().map(|c| c.levels.len()).max();
    let lone_half = (hi - lo) / (2.0 * most_levels.unwrap_or(1).max(1) as f64);

    let (pw, ph) = (x1 - x0, y1 - y0);
    // The pixels of the column last drawn, top row first.
    let mut drawn: Option<(usize, Vec<[u8; 3]>)> = None;
    for sx in 0..pw {
        let t = tmin + (sx as f64 + 0.5) / pw as f64 * (tmax - tmin);
        let Some(i) = cell_at(&time_edges, t) else {
            continue;
        };
        if drawn.as_ref().is_none_or(|(j, _)| *j != i) {
            let column = &th.columns[i];
            let mut cells: Vec<(f64, Option<f64>)> = column
                .levels
                .iter()
                .copied()
                .zip(column.values.iter().copied())
                .filter(|(level, _)| level.is_finite())
                .collect();
            cells.sort_by(|a, b| a.0.total_cmp(&b.0));
            let levels: Vec<f64> = cells.iter().map(|&(level, _)| level).collect();
            let level_edges = cell_edges(&levels, lone_half);
            let colours: Vec<[u8; 3]> = cells
                .iter()
                .map(|&(_, v)| over_white(th.colormap.color(v)))
                .collect();
            let pixels = (0..ph)
                .map(|sy| {
                    let frac = (sy as f64 + 0.5) / ph as f64;
                    let level = if th.y_invert {
                        lo + frac * (hi - lo)
                    } else {
                        hi - frac * (hi - lo)
                    };
                    // Beyond the profile's own levels nothing is drawn.
                    cell_at(&level_edges, level).map_or([0xff; 3], |k| colours[k])
                })
                .collect();
            drawn = Some((i, pixels));
        }
        if let Some((_, pixels)) = &drawn {
            for (sy, &rgb) in pixels.iter().enumerate() {
                cv.put(x0 + sx, y0 + sy as i32, rgb);
            }
        }
    }
    cv.rect(x0, y0, x1, y1, FRAME);

    for (l, label) in value_ticks(lo, hi) {
        let down = (l - lo) / (hi - lo) * ph as f64;
        let yy = if th.y_invert {
            y0 + down.round() as i32
        } else {
            y1 - down.round() as i32
        };
        cv.hline(x0 - 3, x0, yy, FRAME);
        let lw = text_width(&label, 1);
        cv.text(x0 - 6 - lw, yy - 3, &label, BLACK, 1);
    }

    // Bare times are ambiguous once the profiles span two UTC days.
    let day = |t: f64| (t / 86_400.0).floor();
    let with_date = day(times[0]) != day(times[times.len() - 1]);
    let label_px = text_width(&format_time(tmin, with_date), 1) + 8;
    for t in round_time_ticks(tmin, tmax, pw, label_px) {
        let xx = x0 + ((t - tmin) / (tmax - tmin) * pw as f64).round() as i32;
        cv.vline(xx, y1, y1 + 3, FRAME);
        let label = format_time(t, with_date);
        let lw = text_width(&label, 1);
        cv.text(xx - lw / 2, y1 + 6, &label, BLACK, 1);
    }

    let bar = ColorBar {
        colormap: th.colormap.as_ref(),
        min: th.value_min,
        max: th.value_max,
        label: &th.value_label,
    };
    draw_colorbar(cv, &bar, x1, y0, y1);
}

/// Draw a heatmap's [`OverlayLine`]s over the plot area `(x0..x1, y0..y1)`
/// — hatch-below first, then the polyline (2 px, clipped), then the
/// label — mapping axis units to screen with the same value-linear
/// transform the tick placement uses.
fn draw_heatmap_overlays(
    cv: &mut Canvas,
    overlays: &[OverlayLine],
    (x0, x1, y0, y1): (i32, i32, i32, i32),
    (xmin, xmax): (f64, f64),
    (ymin, ymax): (f64, f64),
) {
    let xspan = (xmax - xmin).max(f64::EPSILON);
    let yspan = (ymax - ymin).max(f64::EPSILON);
    let pxf = |x: f64| x0 as f64 + (x - xmin) / xspan * (x1 - x0) as f64;
    let pyf = |y: f64| y1 as f64 - (y - ymin) / yspan * (y1 - y0) as f64;

    for ov in overlays {
        // Screen-space vertices; a non-finite coordinate breaks the line.
        let pts: Vec<Option<(f64, f64)>> = ov
            .points
            .iter()
            .map(|&(x, y)| (x.is_finite() && y.is_finite()).then(|| (pxf(x), pyf(y))))
            .collect();

        if let Some(hatch) = ov.hatch_below {
            // Diagonal hatch between the line and the plot floor. Per
            // screen column the line height is interpolated between the
            // adjacent vertices; a line above the plot ceiling hatches
            // the whole column, one below the floor hatches nothing.
            for w in pts.windows(2) {
                let (Some(a), Some(b)) = (w[0], w[1]) else {
                    continue;
                };
                let (a, b) = if a.0 <= b.0 { (a, b) } else { (b, a) };
                let sx_lo = (a.0.max(x0 as f64)).ceil() as i32;
                let sx_hi = (b.0.min(x1 as f64)).floor() as i32;
                for sx in sx_lo..=sx_hi {
                    let t = if b.0 > a.0 {
                        (sx as f64 - a.0) / (b.0 - a.0)
                    } else {
                        0.0
                    };
                    let line_y = a.1 + t * (b.1 - a.1);
                    let from = (line_y.max(y0 as f64) as i32 + 1).max(y0 + 1);
                    for sy in from..y1 {
                        if (sx + sy) % 4 == 0 {
                            cv.put(sx, sy, hatch);
                        }
                    }
                }
            }
        }

        for w in pts.windows(2) {
            let (Some(a), Some(b)) = (w[0], w[1]) else {
                continue;
            };
            if let Some((c, d)) = clip_segment(a, b, (x0 as f64, y0 as f64), (x1 as f64, y1 as f64))
            {
                let (ax, ay) = (c.0.round() as i32, c.1.round() as i32);
                let (bx, by) = (d.0.round() as i32, d.1.round() as i32);
                cv.line(ax, ay, bx, by, ov.color);
                // Second pass one row down: a 2 px stroke reads over the
                // cell fill where 1 px vanishes.
                cv.line(ax, ay + 1, bx, by + 1, ov.color);
            }
        }

        if !ov.label.is_empty() {
            // Anchor at the last vertex that sits inside the plot frame.
            let inside = pts.iter().rev().flatten().find(|(px, py)| {
                *px >= x0 as f64 && *px <= x1 as f64 && *py >= y0 as f64 && *py <= y1 as f64
            });
            if let Some(&(lx, ly)) = inside {
                let label = ov.label.to_ascii_uppercase();
                let tw = text_width(&label, 1);
                // Skip the label when the plot can't fit it — the clamp
                // bounds below invert on a too-small plot and
                // `i32::clamp` panics on `min > max` (a client picking a
                // small width/height or many stacked panels must never
                // panic the render path).
                if x1 - x0 >= tw + 4 && y1 - y0 >= 10 {
                    let tx = (lx as i32 - tw - 4).clamp(x0 + 2, x1 - tw - 2);
                    let ty = (ly as i32 - 10).clamp(y0 + 2, y1 - 8);
                    cv.text(tx, ty, &label, ov.color, 1);
                }
            }
        }
    }
}

/// What a panel's colour bar shows: its colormap over `min..max`, and the
/// value unit as its caption.
struct ColorBar<'a> {
    colormap: &'a dyn ColorMap,
    min: f64,
    max: f64,
    label: &'a str,
}

/// Vertical colour bar just right of the plot frame, with min/mid/max
/// value ticks.
fn draw_colorbar(cv: &mut Canvas, bar: &ColorBar<'_>, x1: i32, y0: i32, y1: i32) {
    let bar_x = x1 + 10;
    let bar_w = 12;
    let h = y1 - y0;
    if h <= 1 {
        return;
    }
    for sy in 0..h {
        // Top = max value.
        let frac = 1.0 - (sy as f64 + 0.5) / h as f64;
        let v = bar.min + frac * (bar.max - bar.min);
        let rgb = over_white(bar.colormap.color(Some(v)));
        for bx in 0..bar_w {
            cv.put(bar_x + bx, y0 + sy, rgb);
        }
    }
    cv.rect(bar_x, y0, bar_x + bar_w, y1, FRAME);

    // Three labels: max (top), mid, min (bottom).
    let label_at = |cv: &mut Canvas, frac: f64, v: f64| {
        let yy = y1 - (frac * h as f64).round() as i32;
        let label = format_value(v, (bar.max - bar.min) / 10.0);
        cv.hline(bar_x + bar_w, bar_x + bar_w + 3, yy, FRAME);
        cv.text(bar_x + bar_w + 5, yy - 3, &label, BLACK, 1);
    };
    let mid = (bar.min + bar.max) / 2.0;
    label_at(cv, 1.0, bar.max);
    label_at(cv, 0.5, mid);
    label_at(cv, 0.0, bar.min);

    // Colour-bar caption (the unit) just above the bar.
    if !bar.label.is_empty() {
        let cap = bar.label.to_ascii_uppercase();
        cv.text(bar_x, y0 - 9, &cap, BLACK, 1);
    }
}

fn draw_panel(cv: &mut Canvas, panel: &Panel, top: i32, panel_h: i32) {
    // Margins carve the plot frame out of the panel's slice.
    let mut x0 = 58;
    let m_right = 12;
    let m_top = CHART_MARGIN_TOP;
    let m_bottom = CHART_MARGIN_BOTTOM;

    let x1 = cv.w - m_right;
    let y0 = top + m_top;
    let y1 = top + panel_h - m_bottom;
    if x1 <= x0 + 4 || y1 <= y0 + 4 {
        return; // panel too small to draw anything meaningful
    }

    draw_title(cv, &panel.title, top);

    // Collect finite data bounds across every series.
    let mut xmin = f64::INFINITY;
    let mut xmax = f64::NEG_INFINITY;
    let mut ymin = f64::INFINITY;
    let mut ymax = f64::NEG_INFINITY;
    for s in &panel.series {
        for &(x, y) in &s.points {
            let (Some(x), Some(y)) = (x, y) else { continue };
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            xmin = xmin.min(x);
            xmax = xmax.max(x);
            ymin = ymin.min(y);
            ymax = ymax.max(y);
        }
    }

    let has_data = xmin.is_finite() && ymin.is_finite();
    let (ymin, ymax) = pad_range(ymin, ymax);
    let y_ticks = if has_data {
        value_ticks(ymin, ymax)
    } else {
        vec![]
    };
    // A narrow range far from zero needs long labels, and the room for them.
    let widest = y_ticks.iter().map(|(_, label)| text_width(label, 1)).max();
    x0 = x0.max(widest.unwrap_or(0) + 8).min(x1 - 5);
    cv.rect(x0, y0, x1, y1, FRAME);

    if !has_data {
        let msg = "NO DATA";
        let w = text_width(msg, 2);
        cv.text((x0 + x1) / 2 - w / 2, (y0 + y1) / 2 - 7, msg, FRAME, 2);
        // Still label the axes so the empty plot is self-describing.
        draw_captions(cv, &panel.x_label, &panel.y_label, x0, x1, y1, top);
        return;
    }

    let (xmin, xmax) = if panel.x_is_time {
        pad_times(xmin, xmax)
    } else {
        pad_range(xmin, xmax)
    };

    let px =
        |x: f64| -> i32 { x0 + (((x - xmin) / (xmax - xmin)) * (x1 - x0) as f64).round() as i32 };
    let py = |y: f64| -> i32 {
        let frac = (y - ymin) / (ymax - ymin);
        // Screen y grows downward: an "up" axis puts ymax at the top (y0);
        // an inverted ("down") axis puts ymax at the bottom (y1).
        if panel.y_invert {
            y0 + (frac * (y1 - y0) as f64).round() as i32
        } else {
            y1 - (frac * (y1 - y0) as f64).round() as i32
        }
    };

    // Y ticks + gridlines + labels.
    for (t, label) in &y_ticks {
        let yy = py(*t);
        cv.hline(x0 + 1, x1 - 1, yy, GRID);
        cv.hline(x0 - 3, x0, yy, FRAME);
        let lw = text_width(label, 1);
        cv.text(x0 - 6 - lw, yy - 3, label, BLACK, 1);
    }

    // X ticks + gridlines + labels. A time axis spanning more than a day
    // needs the date too, else both ends can read "00:00".
    let x_ticks = if panel.x_is_time {
        let multiday = (xmax - xmin) > 86_400.0;
        time_ticks(xmin, xmax, 5)
            .into_iter()
            .map(|t| (t, format_time(t, multiday)))
            .collect()
    } else {
        value_ticks(xmin, xmax)
    };
    for (t, label) in x_ticks {
        let xx = px(t);
        cv.vline(xx, y0 + 1, y1 - 1, GRID);
        cv.vline(xx, y1, y1 + 3, FRAME);
        let lw = text_width(&label, 1);
        // The last time's label is wider than the right margin: it ends at
        // the image's edge instead of past it.
        cv.text((xx - lw / 2).min(cv.w - lw), y1 + 6, &label, BLACK, 1);
    }

    // Series polylines + point markers.
    for (i, s) in panel.series.iter().enumerate() {
        let color = SERIES_COLORS[i % SERIES_COLORS.len()];
        let mut prev: Option<(i32, i32)> = None;
        for &(x, y) in &s.points {
            match (x, y) {
                (Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
                    let p = (px(x), py(y));
                    if let Some(q) = prev {
                        cv.line(q.0, q.1, p.0, p.1, color);
                    }
                    cv.fill_rect(p.0 - 1, p.1 - 1, 3, 3, color);
                    prev = Some(p);
                }
                _ => prev = None, // gap
            }
        }
    }

    draw_legend(cv, panel, x0, y0);
    draw_captions(cv, &panel.x_label, &panel.y_label, x0, x1, y1, top);
}

/// Centred panel title, in rows of its own above the y-axis caption's: a
/// caption that repeats a long parameter name reaches under it.
fn draw_title(cv: &mut Canvas, title: &str, top: i32) {
    let title = title.to_ascii_uppercase();
    let tw = text_width(&title, 2);
    cv.text((cv.w - tw) / 2, top + 1, &title, BLACK, 2);
}

/// Y-axis caption (horizontal, top-left above the frame) and centred X-axis
/// caption (below the frame).
fn draw_captions(
    cv: &mut Canvas,
    x_label: &str,
    y_label: &str,
    x0: i32,
    x1: i32,
    y1: i32,
    top: i32,
) {
    let y_cap = y_label.to_ascii_uppercase();
    cv.text(4, top + 16, &y_cap, BLACK, 1);

    let x_cap = x_label.to_ascii_uppercase();
    let w = text_width(&x_cap, 1);
    cv.text((x0 + x1) / 2 - w / 2, y1 + 16, &x_cap, BLACK, 1);
}

/// Top-right legend: a colour swatch + label per series.
fn draw_legend(cv: &mut Canvas, panel: &Panel, x0: i32, y0: i32) {
    let any_labeled = panel.series.iter().any(|s| !s.label.is_empty());
    if panel.series.len() < 2 && !any_labeled {
        return; // a single unlabelled series needs no legend
    }
    let mut ly = y0 + 4;
    for (i, s) in panel.series.iter().enumerate() {
        let color = SERIES_COLORS[i % SERIES_COLORS.len()];
        let label = s.label.to_ascii_uppercase();
        let lw = text_width(&label, 1);
        let lx = x0 + 8;
        // Right-aligned block: swatch (8px) + gap (3px) + text.
        let block_w = 8 + 3 + lw;
        let bx = (cv.w - 14 - block_w).max(lx);
        cv.fill_rect(bx, ly + 1, 8, 5, color);
        cv.text(bx + 11, ly, &label, BLACK, 1);
        ly += 9;
    }
}

/// Expand a data range by 5%, widening a constant one to ±1 (or ±10 %). A
/// spread under a millionth of the values is rounding noise of `f32` data,
/// and counts as constant.
fn pad_range(min: f64, max: f64) -> (f64, f64) {
    if max - min <= 1e-6 * min.abs().max(max.abs()) {
        let d = if min.abs() > 1.0 {
            min.abs() * 0.1
        } else {
            1.0
        };
        return (min - d, max + d);
    }
    let pad = (max - min) * 0.05;
    (min - pad, max + pad)
}

/// [`pad_range`] for epoch seconds, which are far from zero however short
/// the series: a single time gets half an hour either side.
fn pad_times(min: f64, max: f64) -> (f64, f64) {
    let pad = if max > min {
        (max - min) * 0.05
    } else {
        1800.0
    };
    (min - pad, max + pad)
}

/// ~`n` round tick values spanning `[min, max]` (1/2/5 × 10^k steps).
///
/// Shared with the WMS legend ([`crate::render_legend`]) so the colorbar and the
/// chart axes pick ticks the same way; the legend additionally clips the result
/// to its exact value range (a colorbar tick must land on the gradient).
pub(crate) fn nice_ticks(min: f64, max: f64, n: usize) -> Vec<f64> {
    if !(min.is_finite() && max.is_finite()) || max <= min || n == 0 {
        return vec![];
    }
    let range = max - min;
    let raw = range / n as f64;
    let mag = 10f64.powf(raw.log10().floor());
    let norm = raw / mag;
    let step = if norm < 1.5 {
        mag
    } else if norm < 3.0 {
        2.0 * mag
    } else if norm < 7.0 {
        5.0 * mag
    } else {
        10.0 * mag
    };
    let mut t = (min / step).ceil() * step;
    let mut out = Vec::new();
    while t <= max + step * 0.5 && out.len() < 64 {
        // Snap values that are integers-in-disguise (e.g. 1.9999999).
        out.push((t / step).round() * step);
        t += step;
    }
    out
}

/// `n + 1` evenly spaced times from `min` to `max`.
fn time_ticks(min: f64, max: f64, n: usize) -> Vec<f64> {
    if max <= min {
        return vec![min];
    }
    (0..=n)
        .map(|i| min + (max - min) * i as f64 / n as f64)
        .collect()
}

/// About five round ticks within `[min, max]`, labelled so that neighbours
/// differ.
fn value_ticks(min: f64, max: f64) -> Vec<(f64, String)> {
    let ticks = nice_ticks(min, max, 5);
    let step = match ticks[..] {
        [a, b, ..] => b - a,
        _ => max - min,
    };
    ticks
        .into_iter()
        .filter(|t| (min..=max).contains(t))
        .map(|t| (t, format_value(t, step)))
        .collect()
}

/// Format a value on a scale where a difference of `resolution` must show:
/// at least one decimal, trailing zeros dropped, and scientific notation for
/// what would be a long run of zeros.
fn format_value(v: f64, resolution: f64) -> String {
    // The power of ten of `x`; a hair more keeps 0.001 out of 10⁻⁴.
    let exponent = |x: f64| (x.abs().log10() + 1e-9).floor() as i32;
    let trim = |s: &str| match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => s.to_string(),
    };
    let finest = if resolution.is_finite() && resolution > 0.0 {
        exponent(resolution)
    } else {
        0
    };
    let decimals = (-finest).clamp(1, 300) as usize;
    let size = v.abs();
    if size >= 1e7 || (decimals > 5 && size > 0.0 && size < 1e-4) {
        let digits = (exponent(v) - finest).clamp(0, 8) as usize;
        let text = format!("{v:.digits$e}");
        let (mantissa, power) = text.split_once('e').unwrap_or((&text, "0"));
        return format!("{}e{power}", trim(mantissa));
    }
    match trim(&format!("{v:.decimals$}")) {
        zero if zero == "-0" => "0".to_string(),
        text => text,
    }
}

/// Format epoch seconds as `HH:MM` (UTC), or `MM-DD HH:MM` when the axis
/// spans more than a day and bare times would be ambiguous.
fn format_time(epoch_secs: f64, with_date: bool) -> String {
    match DateTime::from_timestamp(epoch_secs.round() as i64, 0) {
        Some(dt) if with_date => dt.format("%m-%d %H:%M").to_string(),
        Some(dt) => dt.format("%H:%M").to_string(),
        None => String::new(),
    }
}

const GLYPH_W: usize = 5;

/// What [`glyph`] draws for a character it lacks: a hollow box.
const BOX: [u8; 7] = [
    0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111,
];

/// 5×7 glyph (7 rows, low 5 bits each, MSB = leftmost column) of an
/// ASCII-upper-cased character; one the font lacks is a [`BOX`].
fn glyph(c: char) -> [u8; 7] {
    match c {
        ' ' => [0; 7],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        '3' => [
            0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110, 0b01100,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        ':' => [
            0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000,
        ],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        '%' => [
            0b11001, 0b11010, 0b00100, 0b01000, 0b10011, 0b00011, 0b00000,
        ],
        // The rest of printable ASCII, then what units, titles and place
        // names use beyond it.
        '!' => [
            0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
        '"' => [
            0b01010, 0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        '#' => [
            0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010,
        ],
        '$' => [
            0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100,
        ],
        '&' => [
            0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101,
        ],
        '\'' | '´' | '’' => [
            0b00100, 0b00100, 0b01000, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        '*' => [
            0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000,
        ],
        ';' => [
            0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b11000,
        ],
        '<' => [
            0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010,
        ],
        '=' => [
            0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000,
        ],
        '>' => [
            0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000,
        ],
        '?' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100,
        ],
        '@' => [
            0b01110, 0b10001, 0b10111, 0b10101, 0b10110, 0b10000, 0b01110,
        ],
        '[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        '\\' => [
            0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001,
        ],
        ']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        '^' => [
            0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        '_' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
        ],
        '`' => [
            0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        '{' => [
            0b00010, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00010,
        ],
        '|' => [
            0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        '}' => [
            0b01000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b01000,
        ],
        '~' => [
            0b00000, 0b00000, 0b01000, 0b10101, 0b00010, 0b00000, 0b00000,
        ],
        '°' => [
            0b01100, 0b10010, 0b10010, 0b01100, 0b00000, 0b00000, 0b00000,
        ],
        '¹' => [
            0b00100, 0b01100, 0b00100, 0b01110, 0b00000, 0b00000, 0b00000,
        ],
        '²' => [
            0b01100, 0b00010, 0b00100, 0b01110, 0b00000, 0b00000, 0b00000,
        ],
        '³' => [
            0b01100, 0b00100, 0b00010, 0b01100, 0b00000, 0b00000, 0b00000,
        ],
        '⁻' => [
            0b00000, 0b00000, 0b01110, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        'µ' | 'μ' => [
            0b00000, 0b10010, 0b10010, 0b10010, 0b11101, 0b10000, 0b10000,
        ],
        '·' => [
            0b00000, 0b00000, 0b00000, 0b00110, 0b00110, 0b00000, 0b00000,
        ],
        '×' => [
            0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b00000,
        ],
        '±' => [
            0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000, 0b11111,
        ],
        'Ä' | 'ä' => [
            0b01010, 0b00000, 0b01110, 0b10001, 0b11111, 0b10001, 0b10001,
        ],
        'Å' | 'å' => [
            0b00100, 0b01010, 0b00100, 0b01110, 0b10001, 0b11111, 0b10001,
        ],
        'Ö' | 'ö' => [
            0b01010, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'É' | 'é' => [
            0b00010, 0b00100, 0b11111, 0b10000, 0b11110, 0b10000, 0b11111,
        ],
        '℃' => [
            0b11000, 0b11000, 0b00111, 0b01000, 0b01000, 0b01000, 0b00111,
        ],
        '−' | '–' | '—' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        _ => BOX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_dims(png: &[u8]) -> (u32, u32) {
        // PNG IHDR width/height are big-endian u32 at bytes 16..24.
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n", "PNG signature");
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        (w, h)
    }

    /// The `(x, y)` → RGB lookup of a decoded PNG.
    fn decode_pixels(png: &[u8]) -> impl Fn(u32, u32) -> [u8; 3] {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        let channels = frame.color_type.samples();
        move |x, y| {
            let i = (y * frame.width + x) as usize * channels;
            [buf[i], buf[i + 1], buf[i + 2]]
        }
    }

    fn sample_panel() -> Panel {
        Panel {
            title: "DBZH".into(),
            x_label: "Reflectivity (dBZ)".into(),
            y_label: "Elevation angle (deg)".into(),
            y_invert: false,
            x_is_time: false,
            series: vec![Series {
                label: "00:00".into(),
                points: vec![
                    (Some(5.0), Some(0.5)),
                    (Some(12.0), Some(2.0)),
                    (Some(8.0), Some(5.0)),
                    (Some(3.0), Some(9.0)),
                ],
            }],
        }
    }

    #[test]
    fn renders_valid_png_of_requested_size() {
        let png = render_chart(&[sample_panel()], 800, 600).unwrap();
        assert_eq!(decode_dims(&png), (800, 600));
    }

    #[test]
    fn render_is_deterministic() {
        let a = render_chart(&[sample_panel()], 640, 480).unwrap();
        let b = render_chart(&[sample_panel()], 640, 480).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn all_null_series_still_renders() {
        let panel = Panel {
            title: "VRADH".into(),
            x_label: "x".into(),
            y_label: "y".into(),
            y_invert: false,
            x_is_time: false,
            series: vec![Series {
                label: "s".into(),
                points: vec![(Some(1.0), None), (Some(2.0), None)],
            }],
        };
        let png = render_chart(&[panel], 400, 300).unwrap();
        assert_eq!(decode_dims(&png), (400, 300));
    }

    #[test]
    fn multi_panel_stacks() {
        let png = render_chart(&[sample_panel(), sample_panel()], 500, 600).unwrap();
        assert_eq!(decode_dims(&png), (500, 600));
    }

    /// Ten or more panels in the default 600 px were an all-white image:
    /// every panel skipped itself. Each panel now draws its line, or the
    /// chart is an error.
    #[test]
    fn every_stacked_panel_draws_its_line_or_the_chart_is_an_error() {
        const LINE: [u8; 3] = SERIES_COLORS[0];
        for (n, height) in [(1, 120), (9, 600), (9, 549), (12, 732), (32, 2000)] {
            let panels = vec![sample_panel(); n as usize];
            let png = render_chart(&panels, 800, height).unwrap();
            assert_eq!(decode_dims(&png), (800, height));
            let at = decode_pixels(&png);
            let band = height / n;
            for panel in 0..n {
                let drawn = (panel * band..(panel + 1) * band)
                    // Left of the legend, whose swatch has the line's colour.
                    .flat_map(|y| (59..700).map(move |x| (x, y)))
                    .any(|(x, y)| at(x, y) == LINE);
                assert!(drawn, "panel {panel} of {n} at {height}px");
            }
        }
        for (n, height) in [(10, 600), (9, 548), (12, 731), (33, 2000), (33, 9999)] {
            let panels = vec![sample_panel(); n];
            let err = render_chart(&panels, 800, height).unwrap_err().to_string();
            assert!(err.contains("too small"), "{n} at {height}px: {err}");
        }
    }

    #[test]
    fn dimensions_are_clamped() {
        let png = render_chart(&[sample_panel()], 10, 10).unwrap();
        // Clamped up to the 160×120 floor.
        assert_eq!(decode_dims(&png), (160, 120));
    }

    #[test]
    fn empty_panels_is_error() {
        assert!(render_chart(&[], 100, 100).is_err());
    }

    #[test]
    fn nice_ticks_are_round() {
        let t = nice_ticks(0.0, 10.0, 5);
        assert!(t.contains(&0.0) || t.contains(&2.0));
        assert!(t.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn time_axis_ticks_are_evenly_spaced() {
        let t = time_ticks(0.0, 3600.0, 4);
        assert_eq!(t, [0.0, 900.0, 1800.0, 2700.0, 3600.0]);
    }

    #[test]
    fn format_value_drops_trailing_zero() {
        assert_eq!(format_value(2.0, 1.0), "2");
        assert_eq!(format_value(2.5, 0.5), "2.5");
        assert_eq!(format_value(-12.34, 5.0), "-12.3");
        assert_eq!(format_value(-0.0, 0.2), "0");
        assert_eq!(format_value(0.0, 0.0), "0");
    }

    /// Ticks of a range under about 0.5 all read "0" or "-0.2".
    #[test]
    fn ticks_of_a_small_range_have_labels_of_their_own() {
        let labels = |min, max| -> Vec<String> {
            value_ticks(min, max).into_iter().map(|(_, l)| l).collect()
        };
        assert_eq!(labels(0.0, 10.0), ["0", "2", "4", "6", "8", "10"]);
        assert_eq!(
            labels(-0.21, 0.31),
            ["-0.2", "-0.1", "0", "0.1", "0.2", "0.3"]
        );
        assert_eq!(
            labels(-0.0041, 0.0061),
            ["-0.004", "-0.002", "0", "0.002", "0.004", "0.006"]
        );
        assert_eq!(
            labels(-0.2151, -0.1949),
            ["-0.215", "-0.21", "-0.205", "-0.2", "-0.195"]
        );
        assert_eq!(
            labels(0.0, 5.1e-8),
            ["0", "1e-8", "2e-8", "3e-8", "4e-8", "5e-8"]
        );
        assert_eq!(labels(1e7, 1.4e7)[1], "1.1e7");
        for (min, max) in [(101_325.0, 101_325.3), (0.5, 0.500_002), (3e-7, 3.1e-7)] {
            let mut all = labels(min, max);
            let n = all.len();
            assert!(n >= 4, "{all:?}");
            all.dedup();
            assert_eq!(all.len(), n, "{all:?}");
        }
    }

    #[test]
    fn a_range_of_rounding_noise_is_constant() {
        assert_eq!(pad_range(0.5, 0.5), (-0.5, 1.5));
        let (min, max) = pad_range(280.0, 280.000_03);
        assert!(min < 253.0 && max > 307.0, "{min} {max}");
        // Small values are not noise, and neither is a short time series.
        assert!(pad_range(0.0, 1e-18).1 < 2e-18);
        assert_eq!(pad_times(1.8e9, 1.8e9), (1.8e9 - 1800.0, 1.8e9 + 1800.0));
        assert_eq!(pad_times(1.8e9, 1.8e9 + 600.0).1, 1.8e9 + 630.0);
    }

    #[test]
    fn format_time_is_hh_mm() {
        let ts = chrono::DateTime::parse_from_rfc3339("2026-05-15T13:45:00Z")
            .unwrap()
            .timestamp() as f64;
        assert_eq!(format_time(ts, false), "13:45");
        assert_eq!(format_time(ts, true), "05-15 13:45");
    }

    fn viridis(min: f64, max: f64) -> Arc<dyn ColorMap> {
        Arc::new(crate::colormap::LutColorMap::from_builtin(
            crate::colormap::BuiltinColormap::Viridis,
            min,
            max,
        ))
    }

    fn sample_heatmap() -> Heatmap {
        // 4 nodes × 3 levels, row-major [node][level].
        let values = vec![
            Some(10.0),
            Some(20.0),
            Some(30.0), // node 0
            Some(15.0),
            None,
            Some(35.0), // node 1 (one nodata cell)
            Some(5.0),
            Some(25.0),
            Some(40.0), // node 2
            Some(0.0),
            Some(12.0),
            Some(28.0), // node 3
        ];
        Heatmap {
            title: "DBZH".into(),
            x_label: "Distance (km)".into(),
            y_label: "Height (m)".into(),
            value_label: "dBZ".into(),
            x_values: vec![0.0, 10.0, 20.0, 30.0],
            y_values: vec![0.0, 1000.0, 2000.0],
            values,
            colormap: viridis(0.0, 40.0),
            value_min: 0.0,
            value_max: 40.0,
            overlays: vec![],
        }
    }

    #[test]
    fn heatmap_renders_valid_png_of_requested_size() {
        let png = render_heatmap(&[sample_heatmap()], 800, 400).unwrap();
        assert_eq!(decode_dims(&png), (800, 400));
    }

    #[test]
    fn heatmap_render_is_deterministic() {
        let mut hm = sample_heatmap();
        hm.colormap = Arc::new(crate::colormap::LutColorMap::from_builtin(
            crate::colormap::BuiltinColormap::RadarDbz,
            -32.0,
            95.0,
        ));
        let a = render_heatmap(std::slice::from_ref(&hm), 400, 300).unwrap();
        let b = render_heatmap(&[hm], 400, 300).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn heatmap_empty_is_error() {
        assert!(render_heatmap(&[], 100, 100).is_err());
    }

    #[test]
    fn heatmap_mismatched_values_renders_no_data() {
        // values length != nx*nz → "NO DATA" panel, but still a valid PNG.
        let bad = Heatmap {
            title: "T".into(),
            x_label: "x".into(),
            y_label: "y".into(),
            value_label: "u".into(),
            x_values: vec![0.0, 1.0],
            y_values: vec![0.0, 1.0],
            values: vec![Some(1.0)], // should be 4
            colormap: viridis(0.0, 1.0),
            value_min: 0.0,
            value_max: 1.0,
            overlays: vec![],
        };
        let png = render_heatmap(&[bad], 300, 200).unwrap();
        assert_eq!(decode_dims(&png), (300, 200));
    }

    #[test]
    fn over_white_blends_transparent_to_white() {
        assert_eq!(over_white([0, 0, 0, 0]), [255, 255, 255]);
        assert_eq!(over_white([10, 20, 30, 255]), [10, 20, 30]);
        // 50% black over white ≈ mid grey.
        let g = over_white([0, 0, 0, 128]);
        assert!(g[0] > 120 && g[0] < 135);
    }

    #[test]
    fn heatmap_too_small_for_panel_count_errors() {
        // 3 panels in a 120px-tall image → 40px each, below the drawable
        // minimum: a clear error, not a silent all-white PNG.
        let three = vec![sample_heatmap(), sample_heatmap(), sample_heatmap()];
        assert!(render_heatmap(&three, 600, 120).is_err());
        // The same three panels in a tall-enough image render fine.
        assert!(render_heatmap(&three, 600, 600).is_ok());
    }

    #[test]
    fn heatmap_handles_non_uniform_z_levels() {
        // Strongly non-uniform z levels (0, 100, 9000 m). Value-linear
        // cell-fill + tick placement must agree, and the result is a
        // valid PNG of the requested size. Before the fix the bottom two
        // bands (0 and 100 m) each occupied a third of the height while
        // ticks were placed by value — labels floated off their bands.
        let hm = Heatmap {
            title: "DBZH".into(),
            x_label: "Distance (km)".into(),
            y_label: "Height (m)".into(),
            value_label: "dBZ".into(),
            x_values: vec![0.0, 10.0, 20.0],
            y_values: vec![0.0, 100.0, 9000.0],
            values: vec![
                Some(5.0),
                Some(10.0),
                Some(15.0),
                Some(20.0),
                Some(25.0),
                Some(30.0),
            ],
            colormap: viridis(0.0, 30.0),
            value_min: 0.0,
            value_max: 30.0,
            overlays: vec![],
        };
        let png = render_heatmap(&[hm], 600, 400).unwrap();
        assert_eq!(decode_dims(&png), (600, 400));
    }

    /// An overlay polyline changes rendered pixels, is deterministic, and
    /// out-of-range vertices are clipped rather than panicking or drawing
    /// outside the frame (#514: the coverage floor may dip below the axis
    /// near the radar and pierce the ceiling far out).
    #[test]
    fn heatmap_overlay_draws_and_clips() {
        let plain = render_heatmap(&[sample_heatmap()], 400, 300).unwrap();

        let mut hm = sample_heatmap();
        hm.overlays.push(OverlayLine {
            label: "lowest beam".into(),
            color: [0x20, 0x20, 0x20],
            // Runs from below the axis floor to above its ceiling.
            points: vec![(0.0, -500.0), (10.0, 400.0), (20.0, 1500.0), (30.0, 3000.0)],
            hatch_below: Some([0xb0, 0xb0, 0xb0]),
        });
        let with = render_heatmap(&[hm.clone()], 400, 300).unwrap();
        assert_eq!(decode_dims(&with), (400, 300));
        assert_ne!(plain, with, "overlay must change rendered pixels");
        let again = render_heatmap(&[hm], 400, 300).unwrap();
        assert_eq!(with, again, "overlay render is deterministic");

        // A fully-outside overlay must not disturb the plot.
        let mut out = sample_heatmap();
        out.overlays.push(OverlayLine {
            label: String::new(),
            color: [0xff, 0x00, 0x00],
            points: vec![(0.0, 90_000.0), (30.0, 95_000.0)],
            hatch_below: None,
        });
        let clipped = render_heatmap(&[out], 400, 300).unwrap();
        assert_eq!(clipped, plain, "fully-outside line clips away entirely");
    }

    /// A labelled overlay on a plot too small to fit the label must skip
    /// the label, not panic: `i32::clamp` asserts `min <= max`, and both
    /// clamp bounds invert on tiny plots (claude-review on PR #581).
    /// Exercises the two failure axes separately: minimum-height stacked
    /// panels (y bound inverts) and minimum width (x bound inverts —
    /// 160px minus margins leaves 38px, narrower than the label).
    #[test]
    fn heatmap_overlay_label_on_tiny_plot_does_not_panic() {
        let mut hm = sample_heatmap();
        hm.overlays.push(OverlayLine {
            label: "lowest beam".into(),
            color: [0x20, 0x20, 0x20],
            points: vec![(0.0, 100.0), (30.0, 1500.0)],
            hatch_below: Some([0xb0, 0xb0, 0xb0]),
        });
        // 3 stacked panels at the 64px-per-panel minimum height.
        let three = vec![hm.clone(), hm.clone(), hm.clone()];
        assert!(render_heatmap(&three, 600, 192).is_ok());
        // Minimum-width canvas.
        assert!(render_heatmap(&[hm], 160, 300).is_ok());
    }

    /// A colormap painting every value one opaque colour.
    struct Solid([u8; 3]);
    impl ColorMap for Solid {
        fn color(&self, value: Option<f64>) -> [u8; 4] {
            let [r, g, b] = self.0;
            value.map_or([0, 0, 0, 0], |_| [r, g, b, 255])
        }
    }

    /// Each stacked panel draws its cells and colour bar with its own
    /// colormap (#1159): a red panel above a blue one, and neither colour
    /// reaches the other's half.
    #[test]
    fn heatmap_panels_draw_with_their_own_colormaps() {
        const RED: [u8; 3] = [0xff, 0, 0];
        const BLUE: [u8; 3] = [0, 0, 0xff];
        let mut top = sample_heatmap();
        top.colormap = Arc::new(Solid(RED));
        let mut bottom = sample_heatmap();
        bottom.colormap = Arc::new(Solid(BLUE));
        let (w, h) = (400u32, 400u32);
        let png = render_heatmap(&[top, bottom], w, h).unwrap();

        let pixel = decode_pixels(&png);
        let count = |rows: std::ops::Range<u32>, rgb: [u8; 3]| {
            rows.flat_map(|y| (0..w).map(move |x| (x, y)))
                .filter(|&(x, y)| pixel(x, y) == rgb)
                .count()
        };
        assert!(count(0..h / 2, RED) > 1000, "the top panel is red");
        assert_eq!(count(0..h / 2, BLUE), 0, "no blue in the top panel");
        assert!(count(h / 2..h, BLUE) > 1000, "the bottom panel is blue");
        assert_eq!(count(h / 2..h, RED), 0, "no red in the bottom panel");
    }

    /// Paints a value as its own red level, and nodata as `NODATA`.
    struct ValueAsRed;
    const NODATA: [u8; 3] = [0, 0, 9];
    const WHITE: [u8; 3] = [0xff; 3];
    impl ColorMap for ValueAsRed {
        fn color(&self, value: Option<f64>) -> [u8; 4] {
            value.map_or([0, 0, 9, 255], |v| [v as u8, 0, 0, 255])
        }
    }
    const fn red(v: u8) -> [u8; 3] {
        [v, 0, 0]
    }

    fn column(hour: f64, cells: &[(f64, Option<f64>)]) -> TimeHeightColumn {
        let (levels, values) = cells.iter().copied().unzip();
        TimeHeightColumn {
            time: hour * 3600.0,
            levels,
            values,
        }
    }

    fn time_height(y_invert: bool, columns: Vec<TimeHeightColumn>) -> TimeHeight {
        TimeHeight {
            title: "T".into(),
            y_label: "Level".into(),
            y_invert,
            value_label: "K".into(),
            columns,
            colormap: Arc::new(ValueAsRed),
            value_min: 0.0,
            value_max: 255.0,
        }
    }

    /// The pixel row of a level at `frac` of the way down a 400 × 300 image's
    /// plot area (y 26..270), and the column at `frac` along it (x 58..336).
    fn row(frac: f64) -> u32 {
        (26.0 + 244.0 * frac) as u32
    }
    fn col(frac: f64) -> u32 {
        (58.0 + 278.0 * frac) as u32
    }

    /// Three hourly profiles on axes of their own over 500..1000: two
    /// levels, three levels, and none. Each cell reaches midway to its own
    /// neighbours, whatever the other columns hold, and the last column is
    /// blank. The same profiles flip with the axis.
    #[test]
    fn time_height_draws_each_profile_on_its_own_levels() {
        let columns = vec![
            // Edge at 750, half-way down.
            column(0.0, &[(1000.0, Some(100.0)), (500.0, Some(50.0))]),
            // Edges at 600 and 850, a fifth and seven tenths down.
            column(
                1.0,
                &[(1000.0, Some(101.0)), (700.0, None), (500.0, Some(51.0))],
            ),
            column(2.0, &[]),
        ];
        let down = render_time_height(&[time_height(true, columns.clone())], 400, 300).unwrap();
        assert_eq!(decode_dims(&down), (400, 300));
        let up = render_time_height(&[time_height(false, columns)], 400, 300).unwrap();
        let (down, up) = (decode_pixels(&down), decode_pixels(&up));
        let first = col(1.0 / 6.0);
        let second = col(0.5);
        for (x, frac, want) in [
            (first, 0.02, red(50)),
            (first, 0.48, red(50)),
            (first, 0.52, red(100)),
            (first, 0.98, red(100)),
            (second, 0.18, red(51)),
            (second, 0.22, NODATA),
            (second, 0.68, NODATA),
            (second, 0.72, red(101)),
            (col(5.0 / 6.0), 0.5, WHITE),
        ] {
            assert_eq!(down(x, row(frac)), want, "down, x {x}, {frac} from the top");
            assert_eq!(up(x, row(1.0 - frac)), want, "up, x {x}, {frac} from below");
        }
    }

    /// Outside its own outermost cells a shorter profile leaves the plot
    /// blank, instead of stretching over the taller one's levels.
    #[test]
    fn time_height_leaves_levels_beyond_a_profile_blank() {
        let png = render_time_height(
            &[time_height(
                false,
                vec![
                    column(0.0, &[(0.0, Some(10.0)), (10.0, Some(20.0))]),
                    // Cells 3..5 and 5..7.
                    column(1.0, &[(4.0, Some(30.0)), (6.0, Some(40.0))]),
                ],
            )],
            400,
            300,
        )
        .unwrap();
        let pixel = decode_pixels(&png);
        for (level, want) in [
            (2.8, WHITE),
            (3.2, red(30)),
            (4.8, red(30)),
            (5.2, red(40)),
            (6.8, red(40)),
            (7.2, WHITE),
        ] {
            assert_eq!(pixel(col(0.75), row(1.0 - level / 10.0)), want, "{level}");
        }
    }

    /// Time runs linearly along x: a cell reaches midway to its neighbours in
    /// time, so uneven steps give uneven widths. Times 0, 1 and 4 h span
    /// -0.5..5.5 h, with edges at 0.5 and 2.5 h.
    #[test]
    fn time_height_columns_are_as_wide_as_their_time_steps() {
        let level = |v| [(0.0, Some(v)), (1.0, Some(v))];
        let png = render_time_height(
            &[time_height(
                false,
                vec![
                    column(0.0, &level(10.0)),
                    column(1.0, &level(20.0)),
                    column(4.0, &level(30.0)),
                ],
            )],
            400,
            300,
        )
        .unwrap();
        let pixel = decode_pixels(&png);
        for (hour, want) in [(0.4, 10), (0.6, 20), (2.4, 20), (2.6, 30), (5.4, 30)] {
            assert_eq!(
                pixel(col((hour + 0.5) / 6.0), row(0.5)),
                red(want),
                "{hour} h"
            );
        }
    }

    #[test]
    fn time_height_without_a_drawable_axis_says_no_data() {
        for columns in [
            vec![],
            vec![column(0.0, &[]), column(1.0, &[])],
            vec![column(0.0, &[(500.0, Some(1.0))])],
            vec![column(0.0, &[(f64::NAN, Some(1.0)), (500.0, Some(1.0))])],
        ] {
            let png = render_time_height(&[time_height(true, columns)], 160, 120).unwrap();
            assert_eq!(decode_dims(&png), (160, 120));
        }
        assert!(render_time_height(&[], 400, 300).is_err());
    }

    #[test]
    fn time_ticks_are_round_and_leave_room_for_labels() {
        const H: f64 = 3600.0;
        // 65 hourly steps over 678 px: 74 px a label is 7.1 h, so 12 h.
        let ticks = round_time_ticks(-0.5 * H, 64.5 * H, 678, 74);
        assert_eq!(
            ticks,
            (0..=5).map(|i| f64::from(i) * 12.0 * H).collect::<Vec<_>>()
        );
        // Five-minute scans over an hour.
        let ticks = round_time_ticks(-150.0, H + 150.0, 678, 38);
        assert_eq!(ticks.len(), 13);
        // A century on the narrowest image: few ticks, none crowded.
        assert!(round_time_ticks(0.0, 36_500.0 * 24.0 * H, 38, 74).len() <= 1);
        assert!(round_time_ticks(5.0, 5.0, 678, 38).is_empty());
    }

    /// Units and titles hold these; each was a hollow box.
    #[test]
    fn font_covers_the_characters_of_units_and_titles() {
        let ascii = (' '..='~').map(|c| c.to_ascii_uppercase());
        for c in ascii.chain("°¹²³⁻µμ·×±−–—’äöåÄÖÅé℃".chars()) {
            assert_ne!(glyph(c), BOX, "{c}");
            assert_eq!(glyph(c) == [0; 7], c == ' ', "{c} is blank");
        }
        assert_eq!(glyph('番'), BOX);
    }

    /// The caption of a time series repeats the parameter's name, so a long
    /// one reaches under the title, and used to run through it.
    #[test]
    fn a_long_y_caption_and_the_title_have_rows_of_their_own() {
        let long = "Precipitation amount accumulated over one hour (mm)";
        let mut panel = sample_panel();
        panel.title = long.into();
        panel.y_label = long.into();
        let at = decode_pixels(&render_chart(&[panel], 800, 120).unwrap());
        let ink = |y: u32| (0..800).any(|x| at(x, y) == BLACK);
        assert!(ink(1) && ink(14), "title rows");
        assert!(!ink(15), "a clear row between them");
        assert!(ink(16) && ink(22), "caption rows");
    }

    /// Dates make a long series' last time label wider than the right
    /// margin; its last digits were cut off.
    #[test]
    fn the_last_time_label_ends_inside_the_image() {
        let mut panel = sample_panel();
        panel.x_is_time = true;
        panel.series[0].points = vec![(Some(0.0), Some(1.0)), (Some(864_000.0), Some(2.0))];
        let at = decode_pixels(&render_chart(&[panel], 800, 200).unwrap());
        // 01-11 12:00, whose last glyph is a whole '0' at the edge.
        let y = 200 - 30 + 6;
        let zero = glyph('0');
        for row in 0..7u32 {
            for col in 0..5u32 {
                let lit = zero[row as usize] & (1 << (4 - col)) != 0;
                assert_eq!(at(794 + col, y + row) == BLACK, lit, "{col},{row}");
            }
        }
    }

    /// Labels longer than the default margin move the frame, not their
    /// first digits off the image.
    #[test]
    fn long_tick_labels_get_the_room_they_need() {
        let mut panel = sample_panel();
        panel.y_label.clear();
        let row_with_ink_at_left = |points: Vec<(Option<f64>, Option<f64>)>| {
            let mut panel = panel.clone();
            panel.series[0].points = points;
            let at = decode_pixels(&render_chart(&[panel], 800, 200).unwrap());
            (0..200).any(|y| (0..2).any(|x| at(x, y) != WHITE))
        };
        let wide = |a, b| vec![(Some(0.0), Some(a)), (Some(1.0), Some(b))];
        assert!(!row_with_ink_at_left(wide(-0.500_002, -0.5)));
        assert!(!row_with_ink_at_left(wide(0.0, 1.0)));
        // The narrowest image still draws.
        let mut narrow = sample_panel();
        narrow.series[0].points = wide(-0.500_002, -0.5);
        assert!(render_chart(&[narrow], 160, 120).is_ok());
    }

    #[test]
    fn font_draws_known_pixels() {
        // 'I' (0x0E top row 01110) should set the middle columns of a glyph.
        let mut cv = Canvas::new(20, 20);
        cv.text(2, 2, "I", BLACK, 1);
        // top row of 'I' spans cols 1..4 (bits 01110) at y=2.
        let lit = |x: i32, y: i32| -> bool {
            let i = ((y * cv.w + x) as usize) * 4;
            cv.buf[i] != 0xff
        };
        assert!(lit(3, 2), "I top bar pixel set");
        assert!(!lit(2, 2), "I top-left corner clear");
    }
}
