use super::*;

/// A deterministic number in 0..1 per call.
fn scatter(seed: u64) -> impl FnMut() -> f64 {
    let mut state = seed;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Cells about `spacing` degrees apart over a box, as ICON's: a honeycomb,
/// the centres of a triangular mesh, each moved a little so no four lie on
/// one circle.
fn honeycomb(west: f64, south: f64, width: f64, height: f64, spacing: f64) -> Cells {
    let mut random = scatter(0x2545_f491_4f6c_dd1d);
    let mut cells = (Vec::new(), Vec::new());
    let mut lat = south;
    let mut row = 0;
    while lat <= south + height {
        let dx = spacing * 3f64.sqrt() / lat.to_radians().cos();
        let mut lon = west + if row % 4 < 2 { 0.0 } else { dx / 2.0 };
        while lon <= west + width {
            let (a, b) = (random() - 0.5, random() - 0.5);
            cells.0.push((lon + 0.2 * spacing * a) as f32);
            cells.1.push((lat + 0.2 * spacing * b) as f32);
            lon += dx;
        }
        lat += if row % 2 == 0 { spacing / 2.0 } else { spacing };
        row += 1;
    }
    cells
}

type Cells = (Vec<f32>, Vec<f32>);

/// Cells evenly over the sphere: a Fibonacci spiral.
fn sphere(n: usize) -> Cells {
    let golden = 180.0 * (3.0 - 5f64.sqrt());
    (0..n)
        .map(|k| {
            let z = 1.0 - (2 * k + 1) as f64 / n as f64;
            let lon = (k as f64 * golden).rem_euclid(360.0);
            (lon as f32, z.asin().to_degrees() as f32)
        })
        .unzip()
}

fn node(lattice: &Lattice, k: usize) -> (f64, f64) {
    (
        lattice.west + (k % lattice.nx) as f64 * lattice.dx,
        lattice.north - (k / lattice.nx) as f64 * lattice.dy,
    )
}

/// A smooth field: a linear function of the position in space.
fn smooth(lon: f64, lat: f64) -> f64 {
    let [x, y, z] = unit(lon, lat);
    280.0 + 20.0 * x - 7.0 * y + 11.0 * z
}

fn field((lon, lat): &Cells) -> Vec<f32> {
    lon.iter()
        .zip(lat)
        .map(|(&lon, &lat)| smooth(f64::from(lon), f64::from(lat)) as f32)
        .collect()
}

/// A node reads the corners of the one triangle round it whose circle holds
/// no other cell: the Delaunay triangle by its definition, searched for
/// among every cell in reach.
#[test]
fn a_node_reads_its_delaunay_triangle() {
    let cells = honeycomb(10.0, 58.0, 6.0, 3.0, 0.1);
    let grid = UnstructuredGrid::new(&cells.0, &cells.1, 0.1).unwrap();
    let lattice = *grid.lattice();
    let mut checked = 0;
    for k in (0..grid.stencils.len()).step_by(7) {
        let (lon, lat) = node(&lattice, k);
        // Away from the edge, where no triangle need exist.
        if !(10.5..=15.5).contains(&lon) || !(58.3..=60.7).contains(&lat) {
            continue;
        }
        // The gnomonic projection, by its textbook formula, in degrees.
        let (sin0, cos0) = lat.to_radians().sin_cos();
        let near: Vec<(u32, f64, f64)> = (0..cells.0.len())
            .map(|c| {
                let (sin_d, cos_d) = (f64::from(cells.0[c]) - lon).to_radians().sin_cos();
                let (sin, cos) = f64::from(cells.1[c]).to_radians().sin_cos();
                let depth = sin0 * sin + cos0 * cos * cos_d;
                let x = cos * sin_d / depth;
                let y = (cos0 * sin - sin0 * cos * cos_d) / depth;
                (c as u32, x.to_degrees(), y.to_degrees())
            })
            .filter(|(_, x, y)| x.hypot(*y) < 0.3)
            .collect();
        let mut found = Vec::new();
        for (i, a) in near.iter().enumerate() {
            for (j, b) in near.iter().enumerate().skip(i + 1) {
                for c in &near[j + 1..] {
                    let side = |p: &(u32, f64, f64), q: &(u32, f64, f64)| p.1 * q.2 - p.2 * q.1;
                    let turns = [side(a, b), side(b, c), side(c, a)];
                    if !(turns.iter().all(|t| *t > 0.0) || turns.iter().all(|t| *t < 0.0)) {
                        continue;
                    }
                    // The circle through the three corners.
                    let d = 2.0 * (a.1 * (b.2 - c.2) + b.1 * (c.2 - a.2) + c.1 * (a.2 - b.2));
                    let s = |p: &(u32, f64, f64)| p.1 * p.1 + p.2 * p.2;
                    let x = (s(a) * (b.2 - c.2) + s(b) * (c.2 - a.2) + s(c) * (a.2 - b.2)) / d;
                    let y = (s(a) * (c.1 - b.1) + s(b) * (a.1 - c.1) + s(c) * (b.1 - a.1)) / d;
                    let radius = (a.1 - x).hypot(a.2 - y);
                    let empty = near.iter().all(|p| {
                        [a.0, b.0, c.0].contains(&p.0) || (p.1 - x).hypot(p.2 - y) > radius
                    });
                    if empty {
                        found.push([a.0, b.0, c.0]);
                    }
                }
            }
        }
        let [expected] = found[..] else {
            panic!("{} triangles round {lon} {lat}", found.len());
        };
        let mut read = grid.stencils[k].cells;
        read.sort_unstable();
        assert_eq!(read, expected, "at {lon} {lat}");
        checked += 1;
    }
    assert!(checked > 100, "{checked}");
}

/// A smooth field comes back at every node inside, to the curvature the
/// triangles leave out; a constant one exactly.
#[test]
fn fields_are_interpolated_between_the_cells() {
    let cells = honeycomb(-3.0, 40.0, 6.0, 4.0, 0.1);
    let grid = UnstructuredGrid::new(&cells.0, &cells.1, 0.0625).unwrap();
    let lattice = *grid.lattice();
    assert_eq!((lattice.dx, lattice.dy), (0.0625, 0.0625));
    assert_eq!((lattice.west / 0.0625).fract(), 0.0);
    let values = grid.resample(&field(&cells)).unwrap();
    assert_eq!(values.len(), lattice.nx * lattice.ny);
    let mut inside = 0;
    for (k, &value) in values.iter().enumerate() {
        let (lon, lat) = node(&lattice, k);
        if (-2.8..=2.8).contains(&lon) && (40.2..=43.8).contains(&lat) {
            // 0.1 degrees is 1.7e-3 rad: 20 * (1.7e-3)^2 / 2, and f32's
            // rounding of 300.
            let error = (f64::from(value) - smooth(lon, lat)).abs();
            assert!(error < 1e-4, "{error} at {lon} {lat}");
            inside += 1;
        }
    }
    assert!(inside > 4000, "{inside}");
    let flat = grid.resample(&vec![273.15; grid.cells()]).unwrap();
    assert!(flat.iter().all(|v| v.is_nan() || *v == 273.15));
    assert_eq!(grid.resample(&[1.0, 2.0]), None);
    assert_eq!(grid.heap_bytes(), 20 * flat.len() as u64);
}

/// A cell without a value leaves its own surroundings empty and no more, and
/// a hole wider than the cells' spacing is not bridged.
#[test]
fn gaps_stay_gaps() {
    let cells = honeycomb(10.0, 50.0, 4.0, 3.0, 0.1);
    let grid = UnstructuredGrid::new(&cells.0, &cells.1, 0.05).unwrap();
    let mut values = vec![1.0; grid.cells()];
    let gap = grid.cells() / 2;
    values[gap] = f32::NAN;
    let lattice = *grid.lattice();
    let distance = |k: usize, cell: usize| {
        let (lon, lat) = node(&lattice, k);
        let (x, y) = (f64::from(cells.0[cell]), f64::from(cells.1[cell]));
        ((lon - x) * lat.to_radians().cos()).hypot(lat - y)
    };
    let drawn = grid.resample(&values).unwrap();
    let empty: Vec<usize> = (0..drawn.len())
        .filter(|&k| drawn[k].is_nan() && grid.stencils[k] != Stencil::OFF_GRID)
        .collect();
    assert!(!empty.is_empty());
    assert!(empty.iter().all(|&k| distance(k, gap) < 0.12));

    let (cx, cy) = (12.0, 51.5);
    let hole = |lon: f32, lat: f32| ((f64::from(lon) - cx) * 0.62).hypot(f64::from(lat) - cy) < 0.6;
    let (lon, lat): Cells = (cells.0.iter().zip(&cells.1))
        .filter(|&(&lon, &lat)| !hole(lon, lat))
        .unzip();
    let grid = UnstructuredGrid::new(&lon, &lat, 0.05).unwrap();
    let lattice = *grid.lattice();
    let centre = ((lattice.north - cy) / 0.05).round() as usize * lattice.nx
        + ((cx - lattice.west) / 0.05).round() as usize;
    assert_eq!(grid.stencils[centre], Stencil::OFF_GRID);
}

/// A global grid covers the circle and both poles without a seam, and one
/// across the antimeridian is as narrow as its cells.
#[test]
fn the_antimeridian_and_the_poles_are_ordinary_places() {
    let cells = sphere(40_000);
    let grid = UnstructuredGrid::new(&cells.0, &cells.1, 1.0).unwrap();
    let lattice = *grid.lattice();
    assert_eq!((lattice.nx, lattice.ny), (360, 181));
    assert_eq!((lattice.west, lattice.north), (-180.0, 90.0));
    let values = grid.resample(&field(&cells)).unwrap();
    for (k, &value) in values.iter().enumerate() {
        let (lon, lat) = node(&lattice, k);
        let error = (f64::from(value) - smooth(lon, lat)).abs();
        assert!(error < 5e-3, "{error} at {lon} {lat}");
    }

    let (lon, lat) = honeycomb(175.0, -20.0, 10.0, 5.0, 0.25);
    for wrap in [false, true] {
        let turned = |&lon: &f32| {
            if wrap && lon > 180.0 {
                lon - 360.0
            } else {
                lon
            }
        };
        let lon: Vec<f32> = lon.iter().map(turned).collect();
        let grid = UnstructuredGrid::new(&lon, &lat, 0.25).unwrap();
        let lattice = grid.lattice();
        assert_eq!((lattice.west, lattice.nx), (175.0, 41), "wrapped: {wrap}");
        // Only on its ragged edge is a node past every cell.
        let (nx, ny) = (lattice.nx, lattice.ny);
        for (k, stencil) in grid.stencils.iter().enumerate() {
            let edge = [0, nx - 1].contains(&(k % nx)) || [0, ny - 1].contains(&(k / nx));
            assert!(
                edge || *stencil != Stencil::OFF_GRID,
                "{:?}",
                node(lattice, k)
            );
        }
    }
}

/// Coordinates that are not a grid, and a step that is not one, are errors.
#[test]
fn unusable_grids_are_refused() {
    let new = UnstructuredGrid::new;
    let (lon, lat) = honeycomb(10.0, 50.0, 2.0, 2.0, 0.1);
    assert!(new(&lon, &lat[1..], 0.1).is_err());
    assert!(new(&lon[..2], &lat[..2], 0.1).is_err());
    assert!(new(&[5.0; 9], &[5.0; 9], 0.1).is_err());
    for bad in [f32::NAN, 91.0] {
        let mut lat = lat.clone();
        lat[7] = bad;
        assert!(new(&lon, &lat, 0.1).is_err(), "{bad}");
    }
    for step in [0.0, -1.0, f64::NAN, 11.0, 1e-5, 5.0] {
        assert!(new(&lon, &lat, step).is_err(), "{step}");
    }
}
