//! #1435: an EDR area query on a projected GeoTIFF answers a regular CRS84
//! grid whose every cell holds the value of the native pixel at its own
//! `(x[i], y[j])`, where a position query there reads. A geographic source
//! answers its native window, as before, and across the antimeridian the
//! columns the bbox holds in the raster's own frame (#1442).
//!
//! The fixtures are written here: small tiled float32 GeoTIFFs whose every
//! pixel holds its own index `row × width + col`, so a value names the
//! pixel it came from. The map tests (`map_read_tests`, #1540) write theirs
//! with the same writer ([`write_levels`]): byte samples, overview levels.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{Bbox, MAX_AREA_VALUES};
use ds_core::geo::{crs84_lon, Crs, Ellipsoid, GeoTransform};
use ds_core::model::{CoverageResponse, DomainDescription, QueryResult};

use crate::area::{lon_arc, AreaGrid, AreaPlan};
use crate::GeoTiffEngine;

/// Tile side of the written fixtures; their sizes are multiples of it.
pub(crate) const TILE: u32 = 64;
/// The interpolation budget of `ds_core::resample::ProjectionGrid`, in
/// source pixels: a cell centre nearer a pixel edge than this may take the
/// pixel across it.
const EDGE_PX: f64 = 0.2;

/// A temporary directory, removed on drop.
pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "meteocore_area_grid_{name}_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A TIFF field's values.
enum Field {
    Short(Vec<u16>),
    Long(Vec<u32>),
    Double(Vec<f64>),
    Ascii(&'static str),
}

impl Field {
    /// `(type, count, little-endian bytes)`.
    fn encode(&self) -> (u16, u32, Vec<u8>) {
        match self {
            Field::Short(v) => (
                3,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Field::Long(v) => (
                4,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Field::Double(v) => (
                12,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Field::Ascii(s) => {
                let mut bytes = s.as_bytes().to_vec();
                bytes.push(0);
                (2, bytes.len() as u32, bytes)
            }
        }
    }
}

/// A projected CRS as GeoKeys, and as ds-core's `Crs` to place a fixture.
pub(crate) struct Projection {
    pub(crate) crs: Crs,
    geokeys: Vec<u16>,
    doubles: Vec<f64>,
}

/// A projected CRS named only by its EPSG code, as the reader knows it.
fn epsg(code: u16, crs: Crs) -> Projection {
    Projection {
        crs,
        geokeys: vec![1, 1, 0, 3, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, code],
        doubles: Vec::new(),
    }
}

/// EPSG:3067, ETRS89 / TM35FIN.
pub(crate) fn tm35fin() -> Projection {
    epsg(
        3067,
        Crs::TransverseMercator {
            lat0: 0.0,
            lon0: 27.0_f64.to_radians(),
            k0: 0.9996,
            false_e: 500_000.0,
            false_n: 0.0,
            figure: Ellipsoid::WGS84,
        },
    )
}

/// EPSG:3035, ETRS89-extended / LAEA Europe.
pub(crate) fn laea_europe() -> Projection {
    epsg(
        3035,
        Crs::LambertAzimuthalEqualArea {
            lat0: 52.0_f64.to_radians(),
            lon0: 10.0_f64.to_radians(),
            false_e: 4_321_000.0,
            false_n: 3_210_000.0,
            figure: Ellipsoid::WGS84,
        },
    )
}

/// A UTM-like Transverse Mercator on WGS84 with its central meridian at
/// `lon0` degrees, from its parameter GeoKeys.
pub(crate) fn tm_at(lon0: f64) -> Projection {
    Projection {
        crs: Crs::TransverseMercator {
            lat0: 0.0,
            lon0: lon0.to_radians(),
            k0: 0.9996,
            false_e: 500_000.0,
            false_n: 0.0,
            figure: Ellipsoid::WGS84,
        },
        geokeys: vec![
            1, 1, 0, 9, //
            1024, 0, 1, 1, // projected
            1025, 0, 1, 1, // pixel is area
            3072, 0, 1, 32767, // user-defined
            3075, 0, 1, 1, // Transverse Mercator
            3080, 34736, 1, 0, // natural origin longitude
            3081, 34736, 1, 1, // natural origin latitude
            3082, 34736, 1, 2, // false easting
            3083, 34736, 1, 3, // false northing
            3092, 34736, 1, 4, // scale at natural origin
        ],
        doubles: vec![lon0, 0.0, 500_000.0, 0.0, 0.9996],
    }
}

/// EPSG:4326, a geographic raster.
pub(crate) fn geographic() -> Projection {
    Projection {
        crs: Crs::Wgs84,
        geokeys: vec![
            1, 1, 0, 3, //
            1024, 0, 1, 2, // geographic
            1025, 0, 1, 1, // pixel is area
            2048, 0, 1, 4326, // WGS 84
        ],
        doubles: Vec::new(),
    }
}

/// A Lambert conformal conic (2SP) on WGS84, from its parameter GeoKeys.
pub(crate) fn lcc(lat1: f64, lat2: f64, lat0: f64, lon0: f64) -> Projection {
    Projection {
        crs: Crs::LambertConformalConic {
            lat1: lat1.to_radians(),
            lat2: lat2.to_radians(),
            lat0: lat0.to_radians(),
            lon0: lon0.to_radians(),
            false_e: 0.0,
            false_n: 0.0,
            radius: None,
        },
        geokeys: vec![
            1, 1, 0, 8, //
            1024, 0, 1, 1, //
            1025, 0, 1, 1, //
            3072, 0, 1, 32767, //
            3075, 0, 1, 8, // Lambert conformal conic 2SP
            3078, 34736, 1, 0, // first standard parallel
            3079, 34736, 1, 1, // second standard parallel
            3084, 34736, 1, 2, // false origin longitude
            3085, 34736, 1, 3, // false origin latitude
        ],
        doubles: vec![lat1, lat2, lon0, lat0],
    }
}

/// Write a tiled, uncompressed float32 GeoTIFF of `width` × `height` pixels
/// of `pixel` metres, its top-left corner at `origin`, each pixel holding
/// `row × width + col`.
fn write_geotiff(
    path: &Path,
    projection: &Projection,
    origin: (f64, f64),
    pixel: f64,
    (width, height): (u32, u32),
) {
    let index = (0..width * height).map(|i| i as f32).collect();
    write_levels(
        path,
        projection,
        origin,
        pixel,
        &[Level {
            dims: (width, height),
            samples: Samples::F32(index),
        }],
    );
}

/// One image of a written fixture: its `(width, height)` and its row-major
/// samples. The first is full resolution, any after it an overview over
/// the same extent.
pub(crate) struct Level {
    pub(crate) dims: (u32, u32),
    pub(crate) samples: Samples,
}

/// A level's samples. Float32 writes nodata -9999, bytes 255: an integer
/// byte sentinel, so a local map render takes the u8 path (#206).
pub(crate) enum Samples {
    F32(Vec<f32>),
    U8(Vec<u8>),
}

impl Samples {
    /// `(BitsPerSample, SampleFormat, GDAL_NODATA)`.
    fn kind(&self) -> (u16, u16, &'static str) {
        match self {
            Samples::F32(_) => (32, 3, "-9999"),
            Samples::U8(_) => (8, 1, "255"),
        }
    }

    /// Sample `index`'s little-endian bytes.
    fn push(&self, index: usize, out: &mut Vec<u8>) {
        match self {
            Samples::F32(values) => out.extend_from_slice(&values[index].to_le_bytes()),
            Samples::U8(values) => out.push(values[index]),
        }
    }
}

/// Write a tiled, uncompressed GeoTIFF of `levels`, each an image of
/// `pixel`-metre pixels at full resolution, its top-left corner at
/// `origin`; the GeoKeys go in the first image's directory, as a COG's do.
pub(crate) fn write_levels(
    path: &Path,
    projection: &Projection,
    origin: (f64, f64),
    pixel: f64,
    levels: &[Level],
) {
    let mut tiff = b"II\x2a\x00\0\0\0\0".to_vec();
    // Where the previous directory's next-directory offset goes.
    let mut next_at = 4;
    for (level, Level { dims, samples }) in levels.iter().enumerate() {
        let (width, height) = *dims;
        assert!(width % TILE == 0 && height % TILE == 0);
        let (bits, format, nodata) = samples.kind();
        let (mut offsets, mut counts) = (Vec::new(), Vec::new());
        for tile_row in 0..height / TILE {
            for tile_col in 0..width / TILE {
                offsets.push(tiff.len() as u32);
                counts.push(TILE * TILE * u32::from(bits) / 8);
                for r in 0..TILE {
                    for c in 0..TILE {
                        let (row, col) = (tile_row * TILE + r, tile_col * TILE + c);
                        samples.push((row * width + col) as usize, &mut tiff);
                    }
                }
            }
        }
        let mut fields = Vec::new();
        if level > 0 {
            // NewSubfileType: a reduced-resolution image.
            fields.push((254, Field::Long(vec![1])));
        }
        fields.extend([
            (256, Field::Long(vec![width])),
            (257, Field::Long(vec![height])),
            (258, Field::Short(vec![bits])),
            (259, Field::Short(vec![1])),
            (262, Field::Short(vec![1])),
            (277, Field::Short(vec![1])),
            (284, Field::Short(vec![1])),
            (322, Field::Short(vec![TILE as u16])),
            (323, Field::Short(vec![TILE as u16])),
            (324, Field::Long(offsets)),
            (325, Field::Long(counts)),
            (339, Field::Short(vec![format])),
        ]);
        if level == 0 {
            fields.extend([
                (33550, Field::Double(vec![pixel, pixel, 0.0])),
                (
                    33922,
                    Field::Double(vec![0.0, 0.0, 0.0, origin.0, origin.1, 0.0]),
                ),
                (34735, Field::Short(projection.geokeys.clone())),
            ]);
            if !projection.doubles.is_empty() {
                fields.push((34736, Field::Double(projection.doubles.clone())));
            }
        }
        fields.push((42113, Field::Ascii(nodata)));

        // Out-of-line values, then the IFD.
        let mut entries = Vec::new();
        for (tag, field) in &fields {
            let (kind, count, bytes) = field.encode();
            let value = if bytes.len() <= 4 {
                let mut inline = bytes.clone();
                inline.resize(4, 0);
                inline
            } else {
                if tiff.len() % 2 == 1 {
                    tiff.push(0);
                }
                let offset = tiff.len() as u32;
                tiff.extend_from_slice(&bytes);
                offset.to_le_bytes().to_vec()
            };
            entries.push((*tag, kind, count, value));
        }
        if tiff.len() % 2 == 1 {
            tiff.push(0);
        }
        let ifd = tiff.len() as u32;
        tiff[next_at..next_at + 4].copy_from_slice(&ifd.to_le_bytes());
        tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            tiff.extend_from_slice(&u16::to_le_bytes(tag));
            tiff.extend_from_slice(&kind.to_le_bytes());
            tiff.extend_from_slice(&count.to_le_bytes());
            tiff.extend_from_slice(&value);
        }
        next_at = tiff.len();
        tiff.extend_from_slice(&0u32.to_le_bytes());
    }
    std::fs::write(path, tiff).unwrap();
}

/// A one-file collection on a `pixel`-metre grid of `projection` reaching
/// a few pixels past the lon/lat box `cover` (its east may lie past 180°).
pub(crate) struct Fixture {
    _dir: TempDir,
    pub(crate) engine: GeoTiffEngine,
}

impl Fixture {
    pub(crate) fn new(name: &str, projection: Projection, cover: [f64; 4], pixel: f64) -> Self {
        let [w, s, e, n] = cover;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for i in 0..=100 {
            for j in 0..=100 {
                let lon = w + (e - w) * f64::from(i) / 100.0;
                let lat = s + (n - s) * f64::from(j) / 100.0;
                let (x, y) = projection.crs.forward(lon, lat);
                (min_x, min_y) = (min_x.min(x), min_y.min(y));
                (max_x, max_y) = (max_x.max(x), max_y.max(y));
            }
        }
        let margin = 4.0 * pixel;
        let origin = (
            ((min_x - margin) / pixel).floor() * pixel,
            ((max_y + margin) / pixel).ceil() * pixel,
        );
        let size = |span: f64| ((span / pixel).ceil() as u32).div_ceil(TILE) * TILE;
        let dims = (
            size(max_x + margin - origin.0),
            size(origin.1 - (min_y - margin)),
        );
        Self::at(name, projection, origin, pixel, dims)
    }

    /// A one-file collection of `dims` pixels of `pixel` CRS units on
    /// `projection`, its top-left corner at `origin`.
    pub(crate) fn at(
        name: &str,
        projection: Projection,
        origin: (f64, f64),
        pixel: f64,
        dims: (u32, u32),
    ) -> Self {
        let dir = TempDir::new(name);
        write_geotiff(
            &dir.0.join("area_20261108T1200Z.tif"),
            &projection,
            origin,
            pixel,
            dims,
        );
        Self::load(name, dir, projection)
    }

    /// A one-file collection of `levels` ([`write_levels`]) on
    /// `projection`, `pixel` CRS units at full resolution, its top-left
    /// corner at `origin`.
    pub(crate) fn levels(
        name: &str,
        projection: Projection,
        origin: (f64, f64),
        pixel: f64,
        levels: &[Level],
    ) -> Self {
        let dir = TempDir::new(name);
        write_levels(
            &dir.0.join("area_20261108T1200Z.tif"),
            &projection,
            origin,
            pixel,
            levels,
        );
        Self::load(name, dir, projection)
    }

    /// The engine over the one file written to `dir`.
    fn load(name: &str, dir: TempDir, projection: Projection) -> Self {
        let config: ds_core::config::GeoTiffConfig = serde_json::from_value(serde_json::json!({
            "filename_template": "area_%Y%m%dT%H%MZ.tif", "parameter": "value", "unit": "1"
        }))
        .unwrap();
        let engine = GeoTiffEngine::new(name, Some(dir.0.to_str().unwrap()), &config)
            .expect("the written fixture loads");
        let fixture = Self { _dir: dir, engine };
        let crs = fixture.geo_transform().crs;
        assert_eq!(
            std::mem::discriminant(&crs),
            std::mem::discriminant(&projection.crs),
            "the reader parses the fixture's CRS: {crs:?}"
        );
        fixture
    }

    pub(crate) fn geo_transform(&self) -> GeoTransform {
        let catalog = self.engine.catalog.load();
        let entry = catalog.entries.values().next().unwrap();
        entry.metadata().unwrap().geo_transform.clone()
    }

    fn area(&self, coords: &str) -> Result<QueryResult, DataServerError> {
        match self.engine.query_area(coords, None, None, None, None)? {
            CoverageResponse::Single(result) => Ok(result),
            CoverageResponse::Collection(_) => panic!("expected one coverage"),
        }
    }

    /// The EDR position query's value at `(lon, lat)`; off the raster, the
    /// 404 of #809, `None`.
    pub(crate) fn position(&self, lon: f64, lat: f64) -> Option<f64> {
        match self.engine.query_point(lat, lon, None, None) {
            Ok(point) => point.ranges["value"].values[0],
            Err(DataServerError::LocationNotFound(_)) => None,
            Err(e) => panic!("({lon}, {lat}): {e}"),
        }
    }

    /// The values a cell centre at `(lon, lat)` may hold: its pixel's, or
    /// within [`EDGE_PX`] of a pixel edge also the pixel across it. Empty
    /// off the raster.
    fn pixel_values(&self, lon: f64, lat: f64) -> Vec<Option<f64>> {
        pixel_values(&self.geo_transform(), lon, lat)
    }
}

/// [`Fixture::pixel_values`] on the fixture's grid `gt`. A Lambert cone
/// takes the longitude within half a turn of its central meridian, where
/// its forward is meant to be evaluated (#1114).
fn pixel_values(gt: &GeoTransform, lon: f64, lat: f64) -> Vec<Option<f64>> {
    let lon = match gt.crs {
        Crs::LambertConformalConic { lon0, .. } => {
            let centre = lon0.to_degrees();
            centre + (lon - centre + 180.0).rem_euclid(360.0) - 180.0
        }
        _ => lon,
    };
    let (col, row) = gt.world_to_pixel_f64(lon, lat);
    let near = |v: f64| {
        let base = v.floor();
        let mut out = vec![base];
        if v - base < EDGE_PX {
            out.push(base - 1.0);
        }
        if base + 1.0 - v < EDGE_PX {
            out.push(base + 1.0);
        }
        out
    };
    let mut values = Vec::new();
    for c in near(col) {
        for r in near(row) {
            if c >= 0.0 && r >= 0.0 && c < f64::from(gt.width) && r < f64::from(gt.height) {
                values.push(Some(r * f64::from(gt.width) + c));
            }
        }
    }
    values
}

fn axes(result: &QueryResult) -> (&[f64], &[f64]) {
    let DomainDescription::Grid { x, y, .. } = &result.domain else {
        panic!("expected a Grid, got {:?}", result.domain);
    };
    (x, y)
}

fn values(result: &QueryResult) -> &[Option<f64>] {
    &result.ranges["value"].values
}

/// The plan of an area query over `bbox` on `gt`, one timestep.
fn plan(gt: &GeoTransform, [west, south, east, north]: [f64; 4]) -> AreaPlan {
    let bbox = Bbox {
        west,
        south,
        east,
        north,
    };
    AreaGrid::new(gt, &bbox)
        .unwrap()
        .plan(None, 1, "test")
        .unwrap()
}

/// The share of the native pixels whose centre lies in `lons` × `lats` that
/// some cell of `result` holds: nearest sampling at a step coarser than a
/// pixel skips some.
fn reached_share(
    fixture: &Fixture,
    result: &QueryResult,
    lons: std::ops::RangeInclusive<f64>,
    lats: std::ops::RangeInclusive<f64>,
) -> f64 {
    let gt = fixture.geo_transform();
    let reached: std::collections::HashSet<u64> =
        values(result).iter().flatten().map(|&v| v as u64).collect();
    let (mut inside, mut hit) = (0usize, 0usize);
    for row in 0..gt.height {
        for col in 0..gt.width {
            let (lon, lat) = gt.pixel_to_world(col, row);
            if lons.contains(&lon) && lats.contains(&lat) {
                inside += 1;
                hit += usize::from(reached.contains(&u64::from(row * gt.width + col)));
            }
        }
    }
    assert!(inside > 0);
    hit as f64 / inside as f64
}

/// Whether `(lon, lat)` lies on the raster farther than [`EDGE_PX`] from its
/// edge, where a cell must hold its pixel.
fn surely_on_raster(gt: &GeoTransform, lon: f64, lat: f64) -> bool {
    let (col, row) = gt.world_to_pixel_f64(lon, lat);
    col >= EDGE_PX
        && row >= EDGE_PX
        && col < f64::from(gt.width) - EDGE_PX
        && row < f64::from(gt.height) - EDGE_PX
}

/// Every cell of `result` whose centre lies on the raster holds its own
/// pixel's value, and every other cell is null; within [`EDGE_PX`] of the
/// raster's edge, either.
fn assert_cells_on_the_raster_are_filled(fixture: &Fixture, result: &QueryResult, what: &str) {
    let (x, y) = axes(result);
    let values = values(result);
    let gt = fixture.geo_transform();
    let mut wrong = 0;
    for (j, &lat) in y.iter().enumerate() {
        for (i, &lon) in x.iter().enumerate() {
            let value = values[j * x.len() + i];
            let right = pixel_values(&gt, lon, lat).contains(&value)
                || (value.is_none() && !surely_on_raster(&gt, lon, lat));
            wrong += usize::from(!right);
        }
    }
    assert_eq!(wrong, 0, "{what}: cells that do not hold their own pixel");
}

/// `axis` is evenly spaced; its step.
fn assert_regular(axis: &[f64], what: &str) -> f64 {
    assert!(axis.len() > 2, "{what}: {} cells", axis.len());
    let step = (axis[axis.len() - 1] - axis[0]) / (axis.len() - 1) as f64;
    for (i, pair) in axis.windows(2).enumerate() {
        assert!(
            (pair[1] - pair[0] - step).abs() < 1e-9,
            "{what}: step {i} is {} where the axis steps {step}",
            pair[1] - pair[0]
        );
    }
    step
}

/// Every cell of `result` holds the value of the native pixel at its own
/// `(x[i], y[j])`; the corner cells and a few inside it also match the
/// position query there.
fn assert_cells_are_where_the_axes_say(fixture: &Fixture, result: &QueryResult, what: &str) {
    let (x, y) = axes(result);
    let (nx, ny) = (x.len(), y.len());
    let values = values(result);
    assert_eq!(values.len(), nx * ny, "{what}: one timestep");
    let gt = fixture.geo_transform();
    for (j, &lat) in y.iter().enumerate() {
        for (i, &lon) in x.iter().enumerate() {
            let value = values[j * nx + i];
            let expected = pixel_values(&gt, lon, lat);
            assert!(
                value.is_some(),
                "{what}: cell ({i}, {j}) lies on the raster"
            );
            assert!(
                expected.contains(&value),
                "{what}: cell ({i}, {j}) at ({lon}, {lat}) holds {value:?}, its pixel {expected:?}"
            );
        }
    }
    let cells = [
        (0, 0),
        (nx - 1, 0),
        (0, ny - 1),
        (nx - 1, ny - 1),
        (nx / 3, ny / 4),
        (nx / 2, ny / 2),
        (2 * nx / 3, 3 * ny / 4),
    ];
    for (i, j) in cells {
        let (lon, lat) = (crs84_lon(x[i]), y[j]);
        let area = values[j * nx + i];
        let position = fixture.position(lon, lat);
        assert!(position.is_some(), "{what}: ({lon}, {lat}) on the raster");
        // Equal, unless the centre lies within the interpolation budget of
        // a pixel edge, where the area may take the pixel across it.
        assert!(
            area == position || fixture.pixel_values(lon, lat).len() > 1,
            "{what}: cell ({i}, {j}) at ({lon}, {lat}): area {area:?}, position {position:?}"
        );
    }
}

/// The issue's TM35FIN case: a 4° × 1.3° box at 68°N, 3 to 7 degrees west
/// of the central meridian, on a 250 m grid. Axes along the window's middle
/// row and column put its corner cells kilometres from their data; the
/// answer is a regular CRS84 grid over the box instead, every cell its own
/// pixel's, at about the native resolution.
#[test]
fn a_tm35fin_area_is_a_regular_crs84_grid_of_its_own_pixels() {
    let fixture = Fixture::new("tm35fin", tm35fin(), [20.0, 67.5, 24.0, 68.8], 250.0);
    let result = fixture.area("20,67.5,24,68.8").unwrap();
    let (x, y) = axes(&result);
    let dx = assert_regular(x, "x");
    let dy = assert_regular(y, "y");
    assert!(dx > 0.0 && dy < 0.0, "x ascends, y descends");
    // Cells over the box, edge to edge.
    assert!((x[0] - dx / 2.0 - 20.0).abs() < 1e-9);
    assert!((x[x.len() - 1] + dx / 2.0 - 24.0).abs() < 1e-9);
    assert!((y[0] - dy / 2.0 - 68.8).abs() < 1e-9);
    assert!((y[y.len() - 1] + dy / 2.0 - 67.5).abs() < 1e-9);
    // A native pixel's ground size, whatever the grid's rotation: 250 m is
    // 0.00225° of latitude, and 0.00588° of longitude at 67.5°N, the box's
    // edge nearest the equator, so no cell is wider than a pixel.
    let metres_per_degree = ds_core::geo::EARTH_RADIUS_M * std::f64::consts::PI / 180.0;
    let native_dy = 250.0 / metres_per_degree;
    let native_dx = native_dy / 67.5_f64.to_radians().cos();
    assert!((-dy / native_dy - 1.0).abs() < 0.01, "y step {dy}");
    assert!((dx / native_dx - 1.0).abs() < 0.01, "x step {dx}");
    let plan = plan(&fixture.geo_transform(), [20.0, 67.5, 24.0, 68.8]);
    let (window_nx, window_ny) = plan.window_dims();
    eprintln!(
        "4° × 1.3° at 68°N on 250 m TM35FIN: {} × {} = {} cells, native window {window_nx} × \
         {window_ny} = {} pixels, steps {dx:.5}° × {:.5}°",
        x.len(),
        y.len(),
        x.len() * y.len(),
        window_nx * window_ny,
        -dy
    );
    assert!(x.len() * y.len() <= window_nx * window_ny);
    assert_cells_are_where_the_axes_say(&fixture, &result, "TM35FIN");

    // Nearest sampling reaches every native pixel whose centre lies in the
    // box, but for a few where the rotated pixel rows cross the cell rows.
    let share = reached_share(&fixture, &result, 20.0..=24.0, 67.5..=68.8);
    eprintln!(
        "{:.2} % of the native pixels in the box reached",
        100.0 * share
    );
    assert!(share > 0.995, "{share}");
}

/// Review of #1435: the longitude step is taken at the grid's latitude
/// nearest the equator, not at its centre's. Over 60–70°N a step at 65°N
/// was a fifth wider than a pixel at 60°N, and nearest sampling reached
/// only 85.6 % of the pixels there; every band now reaches all but a few.
#[test]
fn no_cell_is_wider_than_a_native_pixel_anywhere_on_a_tall_area() {
    let fixture = Fixture::new("tall", tm35fin(), [20.0, 60.0, 30.0, 70.0], 1_000.0);
    let result = fixture.area("20,60,30,70").unwrap();
    let (x, y) = axes(&result);
    let dx = assert_regular(x, "x");
    let metres_per_degree = ds_core::geo::EARTH_RADIUS_M * std::f64::consts::PI / 180.0;
    let native_dx = 1_000.0 / metres_per_degree / 60.0_f64.to_radians().cos();
    assert!((dx / native_dx - 1.0).abs() < 0.01, "x step {dx}");
    eprintln!(
        "20,60,30,70 on 1 km TM35FIN: {} × {} cells",
        x.len(),
        y.len()
    );
    for lats in [60.0..=61.0, 65.0..=66.0, 69.0..=70.0] {
        let share = reached_share(&fixture, &result, 20.0..=30.0, lats.clone());
        eprintln!("{lats:?}: {:.2} % reached", 100.0 * share);
        assert!(share > 0.99, "{lats:?}: {share}");
    }
}

/// Review of #1435: a polar cap takes the same equatorward longitude step,
/// not its latitude step, which made a cap 1 / cos(edge latitude) times the
/// cells: on a 3 km polar LAEA grid -180,85,180,90 was 2.5 M cells, a 400,
/// where the native window was 141 k. Each cap now answers, its cells their
/// own pixels'.
#[test]
fn a_polar_cap_answers_at_the_native_step_of_its_edge() {
    let polar = Projection {
        crs: Crs::LambertAzimuthalEqualArea {
            lat0: 90.0_f64.to_radians(),
            lon0: 0.0,
            false_e: 0.0,
            false_n: 0.0,
            figure: Ellipsoid::WGS84,
        },
        geokeys: vec![
            1, 1, 0, 7, //
            1024, 0, 1, 1, //
            1025, 0, 1, 1, //
            3072, 0, 1, 32767, //
            3075, 0, 1, 10, // Lambert azimuthal equal area
            3080, 34736, 1, 0, // natural origin longitude
            3081, 34736, 1, 1, // natural origin latitude
        ],
        doubles: vec![0.0, 90.0],
    };
    let fixture = Fixture::new("polar", polar, [-180.0, 79.5, 180.0, 90.0], 3_000.0);
    let metres_per_degree = ds_core::geo::EARTH_RADIUS_M * std::f64::consts::PI / 180.0;
    let dlat = 3_000.0 / metres_per_degree;
    for (coords, [west, south, east, north]) in [
        ("-180,85,180,90", [-180.0, 85.0, 180.0, 90.0]),
        ("-180,80,180,90", [-180.0, 80.0, 180.0, 90.0]),
        ("0,85,90,90", [0.0, 85.0, 90.0, 90.0]),
    ] {
        let result = fixture.area(coords).unwrap();
        let (x, y) = axes(&result);
        let dlon = dlat / f64::to_radians(south).cos();
        let expected = ((east - west) / dlon).ceil() * ((north - south) / dlat).ceil();
        let cells = (x.len() * y.len()) as f64;
        eprintln!(
            "{coords} on 3 km polar LAEA: {} × {} cells",
            x.len(),
            y.len()
        );
        assert!(
            (cells / expected - 1.0).abs() < 0.02,
            "{coords}: {cells} cells, {expected}"
        );
        if coords == "-180,85,180,90" {
            assert_cells_are_where_the_axes_say(&fixture, &result, coords);
        }
    }
}

/// Review of #1435: the answer and its read window come from the cells'
/// own source positions, not from points sampled along the bbox's edges.
/// Those miss the bulge of a parallel at the central meridian between
/// samples: over a raster at 25.5–28.5°E, -10,62,60,70 answered 720 cells
/// on the raster as nulls, and -180,62,180,70 2656, its grid starting at
/// 62.279°N. -40,62,94,70 had a sample on 27°E.
#[test]
fn a_wide_bbox_answers_every_cell_on_the_raster() {
    let fixture = Fixture::new("wide", tm35fin(), [25.5, 61.8, 28.5, 62.8], 250.0);
    for coords in ["-10,62,60,70", "-180,62,180,70", "-40,62,94,70"] {
        let result = fixture.area(coords).unwrap();
        let (x, y) = axes(&result);
        let dy = assert_regular(y, coords);
        assert!(
            (y[y.len() - 1] + dy / 2.0 - 62.0).abs() < 1e-9,
            "{coords}: the grid reaches the bbox's south edge, {}",
            y[y.len() - 1]
        );
        assert!(values(&result).iter().any(Option::is_some), "{coords}");
        assert_cells_on_the_raster_are_filled(&fixture, &result, coords);
        eprintln!("{coords}: {} × {} cells", x.len(), y.len());
    }
}

/// The issue's LAEA case, an OPERA-like EPSG:3035 grid over 10–14°E,
/// 50–53°N, and a Lambert conformal conic grid: every cell is its own
/// pixel's, on regular axes.
#[test]
fn laea_and_lcc_areas_are_regular_crs84_grids_of_their_own_pixels() {
    for (what, projection, cover, coords) in [
        (
            "LAEA",
            laea_europe(),
            [10.0, 50.0, 14.0, 53.0],
            "10,50,14,53",
        ),
        (
            "LCC",
            lcc(63.3, 63.3, 63.3, 15.0),
            [18.0, 61.0, 24.0, 64.0],
            "18,61,24,64",
        ),
    ] {
        let fixture = Fixture::new(what, projection, cover, 2_000.0);
        let result = fixture.area(coords).unwrap();
        let (x, y) = axes(&result);
        assert_regular(x, what);
        assert_regular(y, what);
        assert_cells_are_where_the_axes_say(&fixture, &result, what);
    }
}

/// A WKT polygon and a radius take the shared mask over the regular grid:
/// a cell is filled when its centre is inside, with its own pixel's value.
#[test]
fn a_projected_polygon_masks_the_regular_grid_by_cell_centre() {
    let fixture = Fixture::new("mask", tm35fin(), [24.0, 60.0, 26.0, 61.0], 1_000.0);
    let triangle = "POLYGON((24 60, 26 60, 25 61, 24 60))";
    let polygon = ds_core::feature::parse_area_coords(triangle).unwrap();
    let result = fixture.area(triangle).unwrap();
    let (x, y) = axes(&result);
    assert_regular(x, "x");
    assert_regular(y, "y");
    let cells = values(&result);
    let mut inside = 0;
    for (j, &lat) in y.iter().enumerate() {
        for (i, &lon) in x.iter().enumerate() {
            let value = cells[j * x.len() + i];
            if polygon.contains(lon, lat) {
                inside += 1;
                assert!(
                    fixture.pixel_values(lon, lat).contains(&value),
                    "({lon}, {lat}) holds {value:?}"
                );
            } else {
                assert_eq!(value, None, "({lon}, {lat}) is outside the triangle");
            }
        }
    }
    assert!(inside > x.len() * y.len() / 3, "{inside} cells inside");

    let CoverageResponse::Single(circle) = fixture
        .engine
        .query_radius("POINT(25 60.5)", 20_000.0, None, None, None, None)
        .unwrap()
    else {
        panic!("expected one coverage");
    };
    let (x, y) = axes(&circle);
    assert_regular(x, "radius x");
    assert_regular(y, "radius y");
    assert!(values(&circle).iter().any(Option::is_some));
    // The bbox's corners lie outside the circle.
    assert_eq!(values(&circle)[0], None);
}

/// A bbox reaching past the raster answers the part the raster's window
/// covers, as the native window did, not a grid of nulls over the rest.
#[test]
fn a_bbox_past_the_raster_answers_the_window_it_covers() {
    let fixture = Fixture::new("past", tm35fin(), [24.0, 60.0, 26.0, 61.0], 1_000.0);
    let inside = fixture.area("24,60,26,61").unwrap();
    let past = fixture.area("10,50,40,70").unwrap();
    let (x, y) = axes(&past);
    assert_regular(x, "x");
    assert_regular(y, "y");
    let gt = fixture.geo_transform();
    let [w, s, e, n] = gt.bbox_with_poles();
    assert!(x[0] >= w && x[x.len() - 1] <= e && y[0] <= n && y[y.len() - 1] >= s);
    // About the raster's own pixels, its envelope at its native step, not
    // the 3.6 M cells the whole bbox would take at that step.
    assert!(x.len() * y.len() < 2 * (gt.width * gt.height) as usize);
    let (ix, iy) = axes(&inside);
    assert!(x.len() >= ix.len() && y.len() >= iy.len());
}

/// The answer's budgets count its own cells: an area within the response
/// budget answers, and one over it is the 400, before any file is read.
/// A projected source's native window is held to the budget too, with a
/// message naming its pixels: a long thin box far from the central
/// meridian, its window many times its answer.
#[test]
fn the_budgets_count_the_answer_and_the_native_window() {
    let gt = GeoTransform {
        origin_x: -500_000.0,
        origin_y: 8_000_000.0,
        pixel_width: 100.0,
        pixel_height: 100.0,
        width: 20_000,
        height: 20_000,
        crs: tm35fin().crs,
    };
    let bbox = |west, south, east, north| Bbox {
        west,
        south,
        east,
        north,
    };
    let thin = AreaGrid::new(&gt, &bbox(10.0, 62.0, 20.0, 62.01)).unwrap();
    let (nx, ny) = thin.dims();
    assert!(nx * ny <= MAX_AREA_VALUES, "{nx} × {ny}");
    match thin.plan(None, 1, "test") {
        Err(DataServerError::QueryTooLarge(msg)) => {
            assert!(msg.contains("source pixels"), "{msg}");
            assert!(msg.contains(&MAX_AREA_VALUES.to_string()), "{msg}");
        }
        Err(e) => panic!("expected QueryTooLarge, got {e:?}"),
        Ok(_) => panic!("expected QueryTooLarge, got a plan"),
    }

    let small = || AreaGrid::new(&gt, &bbox(24.0, 62.0, 25.0, 62.5)).unwrap();
    let (nx, ny) = small().dims();
    assert!(small().plan(None, 1, "test").is_ok());
    let over = MAX_AREA_VALUES / (nx * ny) + 1;
    match small().plan(None, over, "test") {
        Err(DataServerError::QueryTooLarge(msg)) => {
            assert!(
                msg.contains(&format!("{over} timesteps × {ny} × {nx} cells")),
                "{msg}"
            );
        }
        Err(e) => panic!("expected QueryTooLarge, got {e:?}"),
        Ok(_) => panic!("expected QueryTooLarge, got a plan"),
    }
}

/// Antimeridian: a source across it answers the bbox 170,10,-170,20 as one
/// grid through the seam, its cells their own pixels', the position query
/// agreeing on both sides. A source far from it is the 400 that any bbox
/// missing the raster is, without a panic; before #1435 its edges were
/// sampled the long way round, through the source, and the whole raster
/// answered as nulls.
#[test]
fn a_bbox_across_the_antimeridian_answers_one_grid_through_the_seam() {
    let fixture = Fixture::new("seam", tm_at(180.0), [170.0, 10.0, 190.0, 20.0], 10_000.0);
    let result = fixture.area("170,10,-170,20").unwrap();
    let (x, y) = axes(&result);
    // One ascending axis, on past 180° (#1679).
    let dx = assert_regular(x, "x through the seam");
    assert_regular(y, "y");
    assert!((x[0] - dx / 2.0 - 170.0).abs() < 1e-9, "{}", x[0]);
    assert!(
        (x[x.len() - 1] + dx / 2.0 - 190.0).abs() < 1e-9,
        "{}",
        x[x.len() - 1]
    );
    assert_cells_are_where_the_axes_say(&fixture, &result, "seam");
    // Either side of the seam.
    let values = values(&result);
    let east_of = x.iter().position(|&lon| lon > 180.0).unwrap();
    for i in [east_of - 1, east_of] {
        let (lon, lat) = (crs84_lon(x[i]), y[y.len() / 2]);
        let area = values[(y.len() / 2) * x.len() + i];
        assert!(
            area == fixture.position(lon, lat) || fixture.pixel_values(lon, lat).len() > 1,
            "({lon}, {lat})"
        );
    }

    let far = Fixture::new("seam-far", tm35fin(), [24.0, 60.0, 26.0, 61.0], 1_000.0);
    assert!(matches!(
        far.area("170,10,-170,20"),
        Err(DataServerError::LocationNotFound(_))
    ));
}

/// A geographic source answers as it always did: its native pixel window,
/// axes at the pixel centres, values as read, each masked by its centre.
#[test]
fn a_geographic_area_is_its_native_window_unchanged() {
    let config: ds_core::config::GeoTiffConfig = serde_json::from_value(serde_json::json!({
        "filename_template": "radar_%Y%m%dT%H%MZ.tif", "parameter": "value", "unit": "dBZ"
    }))
    .unwrap();
    let engine = GeoTiffEngine::new("radar", Some("../../testdata/radar"), &config).unwrap();
    let (t0, entry) = {
        let catalog = engine.catalog.load();
        let (t, e) = catalog.entries.iter().next().unwrap();
        (*t, e.clone())
    };
    let metadata = entry.metadata().unwrap();
    let gt = &metadata.geo_transform;
    assert!(matches!(gt.crs, Crs::Wgs84));
    let (west, south, east, north) = (24.5, 60.0, 25.0, 60.5);
    let (c0, r0, c1, r1) = gt.bbox_to_pixels(west, south, east, north).unwrap();
    let native = crate::reader::read_bbox(
        entry.source().unwrap(),
        metadata,
        c0,
        r0,
        c1,
        r1,
        None,
        &entry.path,
        engine.band_index,
    )
    .unwrap();
    let x_native: Vec<f64> = (c0..c1).map(|c| gt.pixel_to_world(c, r0).0).collect();
    let y_native: Vec<f64> = (r0..r1).map(|r| gt.pixel_to_world(c0, r).1).collect();

    let one = Some((t0, t0));
    let bbox = engine
        .query_bbox(west, south, east, north, one, None)
        .unwrap();
    assert_eq!(axes(&bbox), (&x_native[..], &y_native[..]));
    assert_eq!(values(&bbox), &native[..]);

    let polygon = format!(
        "POLYGON(({west} {south}, {east} {south}, {east} {north}, {west} {north}, {west} {south}))"
    );
    let CoverageResponse::Single(area) =
        engine.query_area(&polygon, one, None, None, None).unwrap()
    else {
        panic!("expected one coverage");
    };
    assert_eq!(axes(&area), (&x_native[..], &y_native[..]));
    let ring = ds_core::feature::parse_area_coords(&polygon).unwrap();
    let nx = x_native.len();
    let masked: Vec<Option<f64>> = native
        .iter()
        .enumerate()
        .map(|(k, v)| {
            let (lon, lat) = (x_native[k % nx], y_native[k / nx]);
            v.filter(|_| ring.contains(lon, lat))
        })
        .collect();
    assert_eq!(values(&area), &masked[..]);

    // Across the antimeridian, far from the raster: the 404 (#809).
    assert!(matches!(
        engine.query_area("170,10,-170,20", one, None, None, None),
        Err(DataServerError::LocationNotFound(_))
    ));
}

/// Re-review of #1435: a bbox inside the raster's CRS84 envelope but off
/// the rotated raster, in a corner of the envelope it leaves empty, has no
/// cell on the raster. It is the 404 of #809, from the plan before
/// any read, not a 200 grid of nulls.
#[test]
fn a_bbox_in_an_empty_corner_of_the_envelope_misses_the_raster() {
    let fixture = Fixture::new("corner", tm35fin(), [20.0, 67.5, 24.0, 68.8], 250.0);
    let gt = fixture.geo_transform();
    let [west, south, east, north] = gt.footprint_envelope().unwrap();
    let off_raster = |[w, s, e, n]: [f64; 4]| {
        [
            (w, s),
            (e, s),
            (e, n),
            (w, n),
            ((w + e) / 2.0, (s + n) / 2.0),
        ]
        .iter()
        .all(|&(lon, lat)| gt.world_to_pixel(lon, lat).is_none())
    };
    // A 0.05° × 0.02° box just inside each corner of the envelope.
    let corners = [
        [west + 0.005, south + 0.005, west + 0.055, south + 0.025],
        [east - 0.055, south + 0.005, east - 0.005, south + 0.025],
        [east - 0.055, north - 0.025, east - 0.005, north - 0.005],
        [west + 0.005, north - 0.025, west + 0.055, north - 0.005],
    ];
    let empty: Vec<[f64; 4]> = corners.into_iter().filter(|&b| off_raster(b)).collect();
    assert!(!empty.is_empty(), "a rotated raster leaves a corner empty");
    for [w, s, e, n] in empty {
        let coords = format!("{w},{s},{e},{n}");
        match fixture.area(&coords) {
            Err(DataServerError::LocationNotFound(msg)) => {
                assert!(msg.contains("outside the collection's area"), "{msg}");
            }
            Err(e) => panic!("{coords}: expected the 404, got {e:?}"),
            Ok(result) => panic!(
                "{coords}: expected the 404, got {} cells",
                values(&result).len()
            ),
        }
    }
}

/// Re-review of #1435: a bbox nearly a whole turn wide whose gap lies inside
/// the raster's envelope meets it in two pieces. The answer is the shorter
/// arc joining them, the envelope's side, not the arc round the bbox.
#[test]
fn two_pieces_join_on_the_envelope_side() {
    let close = |arc: Option<(f64, f64)>, (west, east): (f64, f64)| {
        let (w, e) = arc.unwrap_or_else(|| panic!("no arc, expected {west}..{east}"));
        assert!(
            (w - west).abs() < 1e-9 && (e - east).abs() < 1e-9,
            "{w}..{e}, expected {west}..{east}"
        );
    };
    // A raster at 170–190°E: the bbox's gap 179°E–179°W lies inside it.
    close(
        lon_arc((-179.0, 358.0), (170.0, 20.0), Some(180.0)),
        (170.0, 190.0),
    );
    // A bbox ending at the raster's west edge: that zero-width piece goes.
    close(
        lon_arc((-180.0, 350.0), (170.0, 20.0), Some(180.0)),
        (180.0, 190.0),
    );
    // TM35FIN, 25,60,24,61 over a raster at 23.9–26.1°E: the raster's
    // side, the gap 24–25°E inside it.
    close(
        lon_arc((25.0, 359.0), (23.9, 2.2), Some(27.0)),
        (23.9, 26.1),
    );
    // One piece, a bbox inside the envelope, and none.
    close(lon_arc((24.5, 1.0), (24.0, 2.0), Some(27.0)), (24.5, 25.5));
    assert_eq!(lon_arc((100.0, 10.0), (24.0, 2.0), Some(27.0)), None);

    // The same through the engine: the cells span the raster, not the bbox,
    // and those whose footprint lies wholly in the gap are null.
    let seam = Fixture::new(
        "two-pieces",
        tm_at(180.0),
        [170.0, 10.0, 190.0, 20.0],
        10_000.0,
    );
    let [w, _, e, _] = seam.geo_transform().footprint_envelope().unwrap();
    for (coords, gap) in [
        ("-179,10,179,20", (179.0, 181.0)),
        ("-180,10,170,20", (170.0, 180.0)),
    ] {
        let result = seam.area(coords).unwrap();
        let (x, y) = axes(&result);
        // About 21° of 0.09° cells, not the bbox's 350° or more.
        assert!(x.len() < 300, "{coords}: {} cells wide", x.len());
        assert_regular(x, coords);
        assert!(x[0] >= w && x[x.len() - 1] <= e, "{coords}");
        let values = values(&result);
        let half = (x[1] - x[0]) / 2.0;
        for (i, &lon) in x.iter().enumerate() {
            if lon - half > gap.0 && lon + half < gap.1 {
                assert!(
                    (0..y.len()).all(|j| values[j * x.len() + i].is_none()),
                    "{coords}: cells at {lon} lie in the bbox's gap"
                );
            }
        }
        assert!(values.iter().any(Option::is_some), "{coords}");
        eprintln!("{coords} over 170–190°E: {} × {} cells", x.len(), y.len());
    }

    let tm35 = Fixture::new(
        "two-pieces-tm35",
        tm35fin(),
        [24.0, 60.0, 26.0, 61.0],
        1_000.0,
    );
    let result = tm35.area("25,60,24,61").unwrap();
    let (x, y) = axes(&result);
    let values = values(&result);
    let gt = tm35.geo_transform();
    let [w, _, e, _] = gt.footprint_envelope().unwrap();
    assert!(
        x[0] >= w && x[x.len() - 1] <= e,
        "the cells span the raster"
    );
    for (j, &lat) in y.iter().enumerate() {
        for (i, &lon) in x.iter().enumerate() {
            let value = values[j * x.len() + i];
            let half = (x[1] - x[0]) / 2.0;
            if lon - half > 24.0 && lon + half < 25.0 {
                assert_eq!(value, None, "({lon}, {lat}) lies in the bbox's gap");
            } else {
                assert!(
                    pixel_values(&gt, lon, lat).contains(&value)
                        || (value.is_none() && !surely_on_raster(&gt, lon, lat)),
                    "({lon}, {lat}) holds {value:?}"
                );
            }
        }
    }
    eprintln!("25,60,24,61 over 24–26°E: {} × {} cells", x.len(), y.len());
}

/// The pixel of geographic raster `gt` at `(lon, lat)`, its columns counted
/// eastward from its western edge round the turn; `None` off it.
fn geographic_pixel(gt: &GeoTransform, lon: f64, lat: f64) -> Option<f64> {
    let col = ((lon - gt.origin_x).rem_euclid(360.0) / gt.pixel_width).floor();
    let row = ((gt.origin_y - lat) / gt.pixel_height).floor();
    (col < f64::from(gt.width) && row >= 0.0 && row < f64::from(gt.height))
        .then(|| row * f64::from(gt.width) + col)
}

/// #1442: a global geographic raster, in the CRS84 frame (from 180°W) and
/// in the 0–360° one, answers the seam bbox 170,10,-170,20 with the columns
/// either side of the antimeridian whose footprints meet it, 30 of them,
/// each cell its own pixel where its centre is inside the bbox. Before, the
/// bbox was swept from 170°E west through 0° to 170°W: 484 columns on the
/// first raster, all but the two edges masked to nulls, and none of the
/// western hemisphere on the second.
#[test]
fn a_global_geographic_area_answers_the_seam_bbox_on_both_sides() {
    let seam = ds_core::feature::parse_area_coords("170,10,-170,20")
        .unwrap()
        .bbox;
    for west in [-180.0, 0.0] {
        let what = format!("global raster from {west}°");
        let pixel = 360.0 / 512.0;
        let fixture = Fixture::at(
            &format!("global{}", west as i32),
            geographic(),
            (west, 90.0),
            pixel,
            (512, 256),
        );
        let gt = fixture.geo_transform();
        let result = fixture.area("170,10,-170,20").unwrap();
        let (x, y) = axes(&result);
        assert_eq!(x.len(), 30, "{what}: columns {x:?}");
        let dx = assert_regular(x, &what);
        assert!((dx - pixel).abs() < 1e-9, "{what}: step {dx}");
        // The first and last footprints hold the bbox's edges.
        assert!((x[0] - 170.0).abs() < pixel / 2.0, "{what}");
        assert!((x[29] - 190.0).abs() < pixel / 2.0, "{what}");
        let dy = assert_regular(y, &what);
        assert!(dy < 0.0 && (y[0] - 20.0).abs() < pixel / 2.0, "{what}");
        assert!((y[y.len() - 1] - 10.0).abs() < pixel / 2.0, "{what}");

        let values = values(&result);
        let mut filled = 0;
        for (j, &lat) in y.iter().enumerate() {
            for (i, &lon) in x.iter().enumerate() {
                let value = values[j * x.len() + i];
                if seam.contains(crs84_lon(lon), lat) {
                    assert_eq!(
                        value,
                        geographic_pixel(&gt, lon, lat),
                        "{what}: ({lon}, {lat})"
                    );
                    filled += 1;
                } else {
                    assert_eq!(value, None, "{what}: ({lon}, {lat}) lies outside the bbox");
                }
            }
        }
        // All but the edge columns and rows whose centres lie outside.
        let rows_in = y.iter().filter(|lat| (10.0..=20.0).contains(*lat)).count();
        assert!(rows_in + 2 >= y.len(), "{what}: {y:?}");
        assert_eq!(filled, 28 * rows_in, "{what}");

        // The position query agrees on either side of the seam.
        let east_of = x.iter().position(|&lon| lon > 180.0).unwrap();
        let (j, lat) = (y.len() / 2, y[y.len() / 2]);
        for i in [east_of - 1, east_of] {
            let lon = crs84_lon(x[i]);
            assert_eq!(
                fixture.position(lon, lat),
                values[j * x.len() + i],
                "{what}: ({lon}, {lat})"
            );
            assert!(values[j * x.len() + i].is_some(), "{what}");
        }
    }
}

/// #1442: a regional geographic raster answers the side of the seam bbox
/// it holds: all of it for one stored past 180° (170–202°E), the side east
/// or west of the antimeridian for one wholly there, and the 400 for one
/// the bbox misses. Before, the bbox's sweep through 0° made the first a
/// 400 and gave the others their other side, every cell masked to null.
#[test]
fn a_regional_geographic_area_answers_the_side_of_the_seam_it_holds() {
    let pixel = 0.25;
    let raster = |name: &str, west: f64, columns: u32| {
        Fixture::at(name, geographic(), (west, 24.0), pixel, (columns, 64))
    };
    for (what, west, columns, cells) in [
        ("170–202°E", 170.0, 128, (170.0, 190.0)),
        ("160–176°E", 160.0, 64, (170.0, 176.0)),
        // Wholly past the seam: within ±180°.
        ("176–160°W", -176.0, 64, (-176.0, -170.0)),
        ("184–200°E", 184.0, 64, (-176.0, -170.0)),
    ] {
        let fixture = raster(what, west, columns);
        let gt = fixture.geo_transform();
        let result = fixture.area("170,10,-170,20").unwrap();
        let (x, y) = axes(&result);
        assert_regular(x, what);
        assert_eq!(
            x.len(),
            ((cells.1 - cells.0) / pixel) as usize,
            "{what}: {x:?}"
        );
        assert!((x[0] - pixel / 2.0 - cells.0).abs() < 1e-9, "{what}");
        assert!(
            (x[x.len() - 1] + pixel / 2.0 - cells.1).abs() < 1e-9,
            "{what}"
        );
        assert_eq!(y.len(), 40, "{what}: 10–20°N");
        let values = values(&result);
        for (j, &lat) in y.iter().enumerate() {
            for (i, &lon) in x.iter().enumerate() {
                let value = values[j * x.len() + i];
                assert!(value.is_some(), "{what}: ({lon}, {lat})");
                assert_eq!(
                    value,
                    geographic_pixel(&gt, lon, lat),
                    "{what}: ({lon}, {lat})"
                );
            }
        }
        let (lon, lat) = (x[x.len() / 2], y[y.len() / 2]);
        assert_eq!(
            fixture.position(lon, lat),
            geographic_pixel(&gt, lon, lat),
            "{what}: position at ({lon}, {lat})"
        );
    }

    // A raster the bbox misses, by longitude or by latitude: the 404.
    let far = raster("0–16°E", 0.0, 64);
    let off = raster("170–202°E off", 170.0, 128);
    for (fixture, coords) in [(&far, "170,10,-170,20"), (&off, "170,30,-170,40")] {
        match fixture.area(coords) {
            Err(DataServerError::LocationNotFound(msg)) => {
                assert!(msg.contains("outside the collection's area"), "{msg}");
            }
            Err(e) => panic!("{coords}: expected the 404, got {e:?}"),
            Ok(result) => panic!("{coords}: expected the 404, got {:?}", axes(&result)),
        }
    }
}

/// #1442: the budgets count the seam bbox's own columns on a global
/// geographic raster, never the sweep through 0°. On a 1/64° grid the
/// bbox is 1280 × 640 cells, 819 200, within the 1 M budget; swept, it
/// was 21 760 columns wide, 13.9 M cells, a 400. Across the seam of the
/// raster's own frame the window is two, its last columns and its first:
/// the antimeridian on a raster from 180°W, the prime meridian on one
/// from 0°.
#[test]
fn the_seam_bbox_of_a_global_geographic_raster_counts_its_own_columns() {
    let pixel = 1.0 / 64.0;
    let raster = |west: f64| GeoTransform {
        origin_x: west,
        origin_y: 90.0,
        pixel_width: pixel,
        pixel_height: pixel,
        width: 360 * 64,
        height: 180 * 64,
        crs: Crs::Wgs84,
    };
    let bbox = |west, south, east, north| Bbox {
        west,
        south,
        east,
        north,
    };
    let rows = (4480, 5120);
    for (west, coords, windows) in [
        (
            -180.0,
            bbox(170.0, 10.0, -170.0, 20.0),
            vec![(22_400, 23_040), (0, 640)],
        ),
        (0.0, bbox(170.0, 10.0, -170.0, 20.0), vec![(10_880, 12_160)]),
        (
            0.0,
            bbox(-10.0, 10.0, 10.0, 20.0),
            vec![(22_400, 23_040), (0, 640)],
        ),
        (
            -180.0,
            bbox(-10.0, 10.0, 10.0, 20.0),
            vec![(10_880, 12_160)],
        ),
    ] {
        let gt = raster(west);
        let what = format!("{coords:?} on a raster from {west}°");
        let grid = AreaGrid::new(&gt, &coords).unwrap();
        assert_eq!(grid.dims(), (1280, 640), "{what}");
        let planned = grid.plan(None, 1, "test").unwrap();
        let expected: Vec<_> = windows
            .iter()
            .map(|&(start, end)| (start, rows.0, end, rows.1))
            .collect();
        assert_eq!(planned.windows(), &expected[..], "{what}");
        assert_eq!(planned.window_dims(), (1280, 640), "{what}");
        assert_regular(&planned.x, &what);
        assert_eq!(planned.x[0], coords.west + pixel / 2.0, "{what}");
        let east = coords.west + 20.0;
        assert_eq!(planned.x[1279], east - pixel / 2.0, "{what}");

        // Two timesteps of it are past the budget, counted on those cells.
        match AreaGrid::new(&gt, &coords).unwrap().plan(None, 2, "test") {
            Err(DataServerError::QueryTooLarge(msg)) => {
                assert!(
                    msg.contains("2 timesteps × 640 × 1280 cells"),
                    "{what}: {msg}"
                );
            }
            Err(e) => panic!("{what}: expected QueryTooLarge, got {e:?}"),
            Ok(_) => panic!("{what}: expected QueryTooLarge, got a plan"),
        }
    }
}

/// #1442: a Lambert conformal conic centred on 180° answers a position near
/// the antimeridian from the pixel there, on either side, and the area cell
/// holding the point agrees. The cone's forward is not periodic in
/// longitude (#1114): -179.9° given as is was a turn from the central
/// meridian, on the wrong side of the cone.
#[test]
fn a_position_near_the_antimeridian_on_a_lambert_cone_reads_its_own_pixel() {
    let fixture = Fixture::new(
        "lcc-seam",
        lcc(40.0, 50.0, 45.0, 180.0),
        [175.0, 40.0, 185.0, 50.0],
        10_000.0,
    );
    let gt = fixture.geo_transform();
    // A latitude where both points lie clear of a pixel edge, so each has
    // one pixel and the answers must equal it.
    let lat = (0..200)
        .map(|k| 44.0 + f64::from(k) * 0.01)
        .find(|&lat| {
            [179.9, -179.9]
                .iter()
                .all(|&lon| pixel_values(&gt, lon, lat).len() == 1)
        })
        .expect("a latitude clear of the pixel edges at ±179.9°");
    for lon in [179.9, -179.9] {
        let position = fixture.position(lon, lat);
        let pixels = pixel_values(&gt, lon, lat);
        assert_eq!(pixels.len(), 1, "({lon}, {lat})");
        assert!(position.is_some(), "({lon}, {lat}) lies on the raster");
        assert_eq!(vec![position], pixels, "({lon}, {lat}): position");
        // The one-cell area round the point: its cell is centred there.
        let coords = format!(
            "{},{},{},{}",
            lon - 0.01,
            lat - 0.01,
            lon + 0.01,
            lat + 0.01
        );
        let area = fixture.area(&coords).unwrap();
        let (x, y) = axes(&area);
        assert_eq!((x.len(), y.len()), (1, 1), "{coords}");
        assert!(
            (x[0] - lon).abs() < 1e-9 && (y[0] - lat).abs() < 1e-9,
            "{coords}"
        );
        assert_eq!(values(&area)[0], position, "{coords}: area and position");
    }

    // An area through the seam: every cell its own pixel's, the position
    // query agreeing at its corners and inside, east of 180° too.
    let result = fixture.area("178,42,-178,48").unwrap();
    let (x, _) = axes(&result);
    assert!(x.iter().any(|&lon| lon < 180.0) && x.iter().any(|&lon| lon > 180.0));
    assert_cells_are_where_the_axes_say(&fixture, &result, "LCC seam");
}

/// #1679: a box round the world on a regional raster across the
/// antimeridian answers the raster whole, one evenly spaced axis on past
/// 180°. A box meeting both its ends but not its middle answers the same
/// axis, the columns it leaves out null. On a raster from 0° to 360° a box
/// round the world has an axis within ±180°.
#[test]
fn a_box_round_the_world_answers_one_ascending_axis() {
    let fixture = Fixture::at("round", geographic(), (164.0, 24.0), 0.25, (128, 64));
    for (coords, gap) in [
        ("-180,10,180,20", None),
        ("-171,10,171,20", Some((171.0, 189.0))),
    ] {
        let result = fixture.area(coords).unwrap();
        let (x, y) = axes(&result);
        assert_regular(x, coords);
        assert_eq!((x[0], x[127]), (164.125, 195.875), "{coords}");
        assert_eq!((x.len(), y.len()), (128, 40), "{coords}");
        let gt = fixture.geo_transform();
        for (i, &value) in values(&result).iter().enumerate() {
            let (lon, lat) = (x[i % 128], y[i / 128]);
            let left_out = gap.is_some_and(|(from, to)| from < lon && lon < to);
            let expected = geographic_pixel(&gt, lon, lat).filter(|_| !left_out);
            assert_eq!(value, expected, "{coords}: ({lon}, {lat})");
        }
    }

    let global = Fixture::at("round-0", geographic(), (0.0, 90.0), 0.703125, (512, 256));
    let result = global.area("-180,10,180,20").unwrap();
    let (x, _) = axes(&result);
    assert_eq!(x.len(), 512);
    assert_regular(x, "from 0°");
    assert!(x[0] > -180.0 && x[511] < 180.0, "{}..{}", x[0], x[511]);

    // Its seam half a pixel off ±180°, asked for from just east of -180°
    // (#1542): the pixel on ±180° starts the axis as -180, and keeps its
    // value, since the box ends on that meridian.
    let pixel = 360.0 / 512.0;
    let origin = (-180.0 - pixel / 2.0, 90.0);
    let half = Fixture::at("round-half", geographic(), origin, pixel, (512, 256));
    let result = half.area("-179.9,-10,180,10").unwrap();
    let (x, _) = axes(&result);
    assert_eq!((x.len(), x[0]), (512, -180.0));
    assert_regular(x, "from -179.9°");
    let middle = 512 * (values(&result).len() / 1024);
    assert!(values(&result)[middle].is_some(), "the pixel on ±180°");

    // A quarter degree short of the whole turn, from 0° (#1542): the
    // raster's own columns, which reach round past 180°.
    let near = GeoTransform {
        origin_x: 0.0,
        origin_y: 90.0,
        pixel_width: 0.25,
        pixel_height: 0.25,
        width: 1439,
        height: 720,
        crs: Crs::Wgs84,
    };
    let x = plan(&near, [-180.0, -10.0, 180.0, 10.0]).x;
    assert_regular(&x, "near-global from 0°");
    assert_eq!((x[0], x[x.len() - 1]), (0.125, 359.625));
}

/// The windows, axis and cell count of an area over `bbox` on geographic
/// raster `gt`, checked: no column read twice, never more than the raster's
/// width, `x` stepping a pixel at a time eastward from the bbox's west, and
/// every pixel whose centre lies on the bbox's edge inside it.
fn checked_geographic_plan(gt: &GeoTransform, bbox: [f64; 4], what: &str) -> AreaPlan {
    let planned = plan(gt, bbox);
    let windows = planned.windows();
    let columns: Vec<u32> = windows
        .iter()
        .flat_map(|&(start, _, end, _)| start..end)
        .collect();
    let unique: std::collections::HashSet<u32> = columns.iter().copied().collect();
    assert_eq!(
        unique.len(),
        columns.len(),
        "{what}: a column read twice, {windows:?}"
    );
    assert!(
        columns.len() <= gt.width as usize,
        "{what}: {} columns",
        columns.len()
    );
    assert_eq!(planned.x.len(), columns.len(), "{what}");
    let [west, south, east, north] = bbox;
    if planned.x.len() > 2 {
        let step = assert_regular(&planned.x, what);
        assert!((step - gt.pixel_width).abs() < 1e-9, "{what}: step {step}");
    }
    let area = Bbox {
        west,
        south,
        east,
        north,
    };
    let lat = planned.y[planned.y.len() / 2];
    for lon in [planned.x[0], planned.x[planned.x.len() - 1]].map(crs84_lon) {
        let on_edge = [west, east].iter().any(|&edge| (lon - edge).abs() < 1e-9);
        if on_edge {
            assert!(
                area.contains(lon, lat),
                "{what}: the edge pixel at {lon} is masked"
            );
        }
    }
    planned
}

/// Review of #1442: a global raster whose seam lies half a pixel off ±180°,
/// as ERA5 and GFS lay theirs out (edges -180.5..179.5 at 1°) and the
/// mirror (-179.5..180.5). The pixel centred on ±180° meets both ends of a
/// whole-world arc: it is read once, and no answer has more columns than
/// the raster. A bbox with an edge on ±180° takes that pixel as the bbox
/// reaches it, 180° from the west, -180° from the east, so the axis steps on
/// and the mask keeps it, never a column of nulls after 179°.
#[test]
fn a_global_raster_half_a_pixel_off_the_antimeridian_reads_each_column_once() {
    let raster = |west: f64| GeoTransform {
        origin_x: west,
        origin_y: 90.0,
        pixel_width: 1.0,
        pixel_height: 1.0,
        width: 360,
        height: 180,
        crs: Crs::Wgs84,
    };
    // `(raster west edge, bbox, columns, first x, last x)`.
    for (origin, bbox, columns, first, last) in [
        (-180.5, [-180.0, -90.0, 180.0, 90.0], 360, -180.0, 179.0),
        (-180.5, [0.0, -10.0, 180.0, 10.0], 181, 0.0, 180.0),
        (-180.5, [-180.0, -10.0, 0.0, 10.0], 181, -180.0, 0.0),
        (-180.5, [170.0, 10.0, 180.0, 20.0], 11, 170.0, 180.0),
        (-180.5, [170.0, 10.0, -170.0, 20.0], 21, 170.0, 190.0),
        (-179.5, [-180.0, -90.0, 180.0, 90.0], 360, -180.0, 179.0),
        (-179.5, [0.0, -10.0, 180.0, 10.0], 181, 0.0, 180.0),
        (-179.5, [-180.0, -10.0, 0.0, 10.0], 181, -180.0, 0.0),
        (-179.5, [170.0, 10.0, -170.0, 20.0], 21, 170.0, 190.0),
    ] {
        let what = format!("{bbox:?} on a 1° raster from {origin}°");
        let planned = checked_geographic_plan(&raster(origin), bbox, &what);
        assert_eq!(planned.x.len(), columns, "{what}: {:?}", planned.x);
        assert_eq!(planned.x[0], first, "{what}");
        assert_eq!(planned.x[columns - 1], last, "{what}");
        // The whole world reads the raster once: as it lies from -180.5°,
        // and from -179.5° its last pixel, centred on ±180°, then the rest.
        if bbox[2] - bbox[0] == 360.0 {
            let windows: Vec<(u32, u32)> = planned
                .windows()
                .iter()
                .map(|&(start, _, end, _)| (start, end))
                .collect();
            let expected = if origin == -180.5 {
                vec![(0, 360)]
            } else {
                vec![(359, 360), (0, 359)]
            };
            assert_eq!(windows, expected, "{what}");
        }
    }
    // Every longitude at 0.25°, edges -180.125..179.875: 1440 columns once.
    let quarter = GeoTransform {
        origin_x: -180.125,
        pixel_width: 0.25,
        pixel_height: 0.25,
        width: 1440,
        height: 720,
        ..raster(0.0)
    };
    for (bbox, columns) in [
        ([-180.0, -10.0, 180.0, 10.0], 1440),
        ([0.0, -10.0, 180.0, 10.0], 721),
    ] {
        let what = format!("{bbox:?} at 0.25°");
        let planned = checked_geographic_plan(&quarter, bbox, &what);
        assert_eq!(planned.x.len(), columns, "{what}");
    }
}

/// Review of #1442: the same through the engine, on a written raster of
/// 0.703125° pixels from 180.3515625°W, the pixel of column 0 centred on
/// ±180°. Each answer holds that pixel's value where the bbox names it,
/// and the whole world reads its 512 columns once.
#[test]
fn a_raster_half_a_pixel_off_the_antimeridian_answers_its_seam_pixel_once() {
    let pixel = 360.0 / 512.0;
    let fixture = Fixture::at(
        "half-pixel-seam",
        geographic(),
        (-180.0 - pixel / 2.0, 90.0),
        pixel,
        (512, 256),
    );
    let gt = fixture.geo_transform();
    for (coords, seam_x) in [
        ("-180,-90,180,90", Some(-180.0)),
        ("0,-10,180,10", Some(180.0)),
        ("-180,-10,0,10", Some(-180.0)),
        ("170,10,-170,20", Some(180.0)),
        ("10,10,20,20", None),
    ] {
        let result = fixture.area(coords).unwrap();
        let (x, y) = axes(&result);
        let values = values(&result);
        assert!(x.len() <= 512, "{coords}: {} columns", x.len());
        let seams: Vec<usize> = (0..x.len()).filter(|&i| x[i].abs() == 180.0).collect();
        match seam_x {
            Some(seam_x) => {
                assert_eq!(seams.len(), 1, "{coords}: {x:?}");
                let i = seams[0];
                assert_eq!(x[i], seam_x, "{coords}");
                let j = y.len() / 2;
                let value = values[j * x.len() + i];
                assert!(value.is_some(), "{coords}: the seam pixel is masked");
                assert_eq!(value, geographic_pixel(&gt, x[i], y[j]), "{coords}");
                assert_eq!(
                    value,
                    Some(f64::from(gt.width) * ((gt.origin_y - y[j]) / pixel).floor())
                );
            }
            None => assert!(seams.is_empty(), "{coords}"),
        }
        if coords == "-180,-90,180,90" {
            assert_eq!(x.len(), 512, "{coords}");
        }
    }
}

/// Review of #1442: a raster a fraction of a pixel short of the whole turn
/// (1439 columns of 0.25° from 180°W, to 179.75°E) is split at its seam
/// too, so the seam bbox answers both sides: 170–179.75°E from its last
/// columns and 180–170°W from its first, the missing quarter degree none.
#[test]
fn a_near_global_raster_answers_both_sides_of_the_seam_bbox() {
    let gt = GeoTransform {
        origin_x: -180.0,
        origin_y: 90.0,
        pixel_width: 0.25,
        pixel_height: 0.25,
        width: 1439,
        height: 720,
        crs: Crs::Wgs84,
    };
    let planned = plan(&gt, [170.0, 10.0, -170.0, 20.0]);
    let rows = (280, 320);
    assert_eq!(
        planned.windows(),
        &[(1400, rows.0, 1439, rows.1), (0, rows.0, 40, rows.1)][..]
    );
    assert_eq!(planned.x.len(), 79);
    assert_eq!(planned.x[0], 170.125);
    assert_eq!(planned.x[38], 179.625);
    assert_eq!(planned.x[39], 180.125);
    assert_eq!(planned.x[78], 189.875);
    // Every longitude: the raster once, as it is.
    let whole = plan(&gt, [-180.0, -10.0, 180.0, 10.0]);
    assert_eq!(whole.windows(), &[(0, 320, 1439, 400)][..]);
}

/// #1437: a raw value configured as `undetect`, a radar's "no echo", is null
/// in an EDR position and area answer, as from engine-odim, and only it is;
/// maps draw it as before. The byte fixture has a scale and offset; the
/// float32 one names its raw by the shortest text of the float.
#[test]
fn an_undetect_raw_is_null_in_edr_and_drawn_on_maps() {
    use ds_core::map_engine::{MapEngine, OutputCrs};
    let engine = |dir: &str, template: &str, extra: serde_json::Value| {
        let mut config = serde_json::json!({
            "filename_template": template, "parameter": "value", "unit": "dBZ",
        });
        config
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let config: ds_core::config::GeoTiffConfig = serde_json::from_value(config).unwrap();
        GeoTiffEngine::new("radar", Some(&format!("../../testdata/{dir}")), &config)
    };
    for (dir, template, scaling, bbox) in [
        (
            "radar-tm35fin",
            "radar_tm35_%Y%m%dT%H%MZ.tif",
            serde_json::json!({"scale": 0.5, "offset": -32.0}),
            None,
        ),
        (
            "radar",
            "radar_%Y%m%dT%H%MZ.tif",
            serde_json::json!({}),
            Some([13.0, 68.5, 15.0, 69.5]),
        ),
    ] {
        let plain = engine(dir, template, scaling.clone()).unwrap();
        let info = plain.raster_info();
        // The small projected fixture whole.
        let bbox = bbox.or(info.spatial_extent).unwrap();
        let time = *info.times.last().unwrap();
        let area = |engine: &GeoTiffEngine| {
            engine
                .query_bbox(bbox[0], bbox[1], bbox[2], bbox[3], Some((time, time)), None)
                .unwrap()
        };
        let before = area(&plain);
        let floor = values(&before).iter().flatten().copied().next().unwrap();
        let raw = if dir == "radar" {
            (floor as f32).to_string().parse::<f64>().unwrap()
        } else {
            (floor + 32.0) / 0.5
        };
        let mut extra = scaling;
        extra["undetect"] = raw.into();
        let marked = engine(dir, template, extra).unwrap();

        let after = area(&marked);
        let expected: Vec<Option<f64>> = values(&before)
            .iter()
            .map(|v| v.filter(|&v| v != floor))
            .collect();
        assert_ne!(values(&before), &expected[..], "{dir}: holds no-echo cells");
        assert!(expected.iter().any(Option::is_some), "{dir}: holds echoes");
        assert_eq!(values(&after), &expected[..], "{dir}");

        let (x, y) = axes(&before);
        let cell = |wanted: &dyn Fn(f64) -> bool| {
            let k = values(&before)
                .iter()
                .position(|v| v.is_some_and(wanted))
                .unwrap();
            format!("POINT({} {})", x[k % x.len()], y[k / x.len()])
        };
        let at = |engine: &GeoTiffEngine, point: &str| {
            let CoverageResponse::Single(answer) = engine
                .query_position(point, Some((time, time)), None, None, None)
                .unwrap()
            else {
                panic!("expected one coverage");
            };
            values(&answer)[0]
        };
        let no_echo = cell(&|v| v == floor);
        assert_eq!(at(&plain, &no_echo), Some(floor), "{dir}");
        assert_eq!(at(&marked, &no_echo), None, "{dir}");
        let echo = cell(&|v| v != floor);
        assert_eq!(at(&marked, &echo), at(&plain, &echo), "{dir}");
        assert!(at(&marked, &echo).is_some(), "{dir}");

        let map = |engine: &GeoTiffEngine| {
            let tile = engine
                .get_raster_tile(
                    bbox,
                    64,
                    64,
                    Some(time),
                    &OutputCrs::Wgs84,
                    None,
                    None,
                    None,
                )
                .unwrap();
            (0..64 * 64)
                .map(|i| tile.values.value_at(i))
                .collect::<Vec<_>>()
        };
        assert_eq!(map(&marked), map(&plain), "{dir}: maps are unchanged");
    }

    // Not a value a sample can hold.
    let mut config: ds_core::config::GeoTiffConfig = serde_json::from_value(serde_json::json!({
        "filename_template": "radar_%Y%m%dT%H%MZ.tif", "parameter": "value", "unit": "dBZ",
    }))
    .unwrap();
    config.undetect = Some(f64::NAN);
    let error = GeoTiffEngine::new("radar", Some("../../testdata/radar"), &config)
        .err()
        .unwrap();
    assert!(error.to_string().contains("undetect"), "{error}");
}
