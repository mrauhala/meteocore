//! Auto-collection discovery (#411, phase 1).
//!
//! Turns a directory tree of data files into synthesized [`CollectionConfig`]s
//! for the `--auto-collections <DIR>` flag — no `config.toml` required. The
//! mapping is **per-subdirectory + loose files**: each immediate subdirectory
//! of a root becomes a collection (or, for the single-file formats, one per
//! file), and data files sitting loose in the root are grouped the same way
//! under the root's name.
//!
//! Phase 1 covers the **self-describing / directory-native** engines (time and
//! parameters come from inside the data or a directory listing, so no filename
//! templating is needed): `zarr`, `grib` (with index sidecars), `querydata`,
//! and the single-file `csv` / `geojson`. `geotiff` and `odim` encode time in
//! the filename and need template inference + (for ODIM) a COMP/PVOL probe —
//! deferred to phase 2; they are detected and skipped with a log here.
//!
//! The synthesized configs are appended to the live config and run through the
//! same [`ServerConfig::validate`](ds_core::config::ServerConfig::validate) as
//! TOML collections (so e.g. duplicate ids are rejected uniformly).
//!
//! **Temporary names are skipped** (#1055): a hidden folder, such as rsync
//! `--delay-updates`' `.~tmp~` staging folder, and a file
//! [`ds_core::temp_files::is_temporary`] names (a hidden `.name`, a `.tmp` or
//! `.part` upload). The root itself is never judged: it is the configured
//! location.
//!
//! **Symlinks are followed** (`is_dir`/`is_file` resolve them): a symlinked
//! subdirectory or data file is scanned like a real one — operators commonly
//! symlink data into a serving directory. This is the same trust model as
//! `collections_dir`: whoever can write the scan root already controls what the
//! server serves, so keep it writable only by trusted principals.

use ds_core::config::{CollectionConfig, GribConfig, QueryDataConfig, ZarrConfig};
use ds_core::redact::SourceUrl;
use ds_core::temp_files;
use std::path::Path;

/// Scan each root directory and return the synthesized collection configs.
///
/// Unrecognized directories, GRIB without index sidecars, and the phase-2
/// formats are skipped with a `warn!`/`info!` log rather than failing — one bad
/// directory should not sink the whole launch.
pub fn scan_roots(roots: &[String]) -> Vec<CollectionConfig> {
    let mut out = Vec::new();
    for root in roots {
        match scan_one_root(Path::new(root)) {
            Ok(mut cfgs) => {
                tracing::info!(
                    "--auto-collections: '{root}' yielded {} collection(s)",
                    cfgs.len()
                );
                out.append(&mut cfgs);
            }
            Err(e) => tracing::warn!("--auto-collections: skipping '{root}': {e}"),
        }
    }
    out
}

/// Scan one root: classify each immediate subdirectory, then the loose files.
fn scan_one_root(root: &Path) -> Result<Vec<CollectionConfig>, String> {
    if !root.is_dir() {
        return Err(format!("not a directory: {}", root.display()));
    }
    // The root may itself be a Zarr store (user pointed --auto-collections at the
    // store rather than its parent). Detect it before enumerating, so its chunk
    // subdirectories aren't each mis-scanned as candidate collections.
    if dir_is_zarr_store(root) {
        return Ok(mk_zarr(root).into_iter().collect());
    }
    let mut subdirs = Vec::new();
    let mut loose_files = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            if !temp_files::is_hidden(&file_name(&path)) {
                subdirs.push(path);
            }
        } else if path.is_file() && !is_temporary_file(&path) {
            loose_files.push(path);
        }
    }
    subdirs.sort();
    loose_files.sort();

    let mut out = Vec::new();
    // Each immediate subdirectory => its own collection(s).
    for subdir in &subdirs {
        let hint = file_name(subdir);
        out.extend(classify_dir(subdir, &hint));
    }
    // Loose data files in the root => collection(s) named after the root.
    let root_hint = file_name(root);
    out.extend(classify_files(&loose_files, root, &root_hint));
    Ok(out)
}

/// Classify a directory (a subdirectory of a root) into zero or more
/// collections. A Zarr store is recognized by the directory itself; everything
/// else is decided from the files directly inside it.
fn classify_dir(dir: &Path, id_hint: &str) -> Vec<CollectionConfig> {
    if dir_is_zarr_store(dir) {
        return match mk_zarr(dir) {
            Some(c) => vec![c],
            None => vec![],
        };
    }
    let mut files: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file() && !is_temporary_file(p))
            .collect(),
        Err(e) => {
            tracing::warn!("--auto-collections: cannot read {}: {e}", dir.display());
            return vec![];
        }
    };
    // `read_dir` order is OS/filesystem-dependent; sort so the per-file
    // single-file branch emits collections deterministically (matching the
    // sort `scan_one_root` already does for subdirs/loose files).
    files.sort();
    classify_files(&files, dir, id_hint)
}

/// Classify a set of files in `dir` (first match wins, per the detection order
/// in #411). `dir` is the data directory passed to directory-native engines;
/// `id_hint` names a directory-native collection (single-file formats are named
/// per file instead).
fn classify_files(
    files: &[std::path::PathBuf],
    dir: &Path,
    id_hint: &str,
) -> Vec<CollectionConfig> {
    if files.is_empty() {
        return vec![];
    }

    let has_grib_data = files
        .iter()
        .any(|f| has_ext(f, "grib2") || has_ext(f, "grb2"));
    // Co-located single-file formats that a directory-native winner displaces.
    let has_leaf = files
        .iter()
        .any(|f| has_ext(f, "geojson") || has_ext(f, "csv"));

    // 1. QueryData — a directory of .sqd (time + params read from the file).
    if files.iter().any(|f| has_ext(f, "sqd")) {
        if has_grib_data {
            tracing::warn!(
                "--auto-collections: {} has both .sqd and GRIB2 data — using querydata, \
                 ignoring the GRIB files",
                dir.display()
            );
        }
        if has_leaf {
            warn_ignored_leaf(dir, "querydata");
        }
        return mk_querydata(dir, id_hint).into_iter().collect();
    }

    // 2. GRIB — .grib2/.grb2 *with* index sidecars (the engine never builds them).
    let data_suffix = if files.iter().any(|f| has_ext(f, "grib2")) {
        Some(".grib2")
    } else if files.iter().any(|f| has_ext(f, "grb2")) {
        Some(".grb2")
    } else {
        None
    };
    if let Some(data_suffix) = data_suffix {
        // `.index` => ECMWF JSON-lines (engine default); `.idx` => wgrib2.
        let has_index = files.iter().any(|f| has_ext(f, "index"));
        let has_idx = files.iter().any(|f| has_ext(f, "idx"));
        if has_index && has_idx {
            tracing::warn!(
                "--auto-collections: {} has both .index and .idx sidecars — using .index \
                 (ecmwf-json)",
                dir.display()
            );
        }
        let index = if has_index {
            Some((".index", Some("ecmwf-json")))
        } else if has_idx {
            Some((".idx", Some("wgrib2")))
        } else {
            None
        };
        return match index {
            // The engine pairs index <-> data by basename (X.index <-> X.grib2),
            // so the chosen suffixes must actually share a basename. A directory
            // mixing suffixes (e.g. a.grib2 + b.grb2 + b.idx) picks .grib2 + .idx,
            // which never pair — skip with a clear warning rather than load a
            // silently-empty collection.
            Some((index_suffix, fmt)) => {
                if index_pairs_with_data(files, index_suffix, data_suffix) {
                    if has_leaf {
                        warn_ignored_leaf(dir, "grib");
                    }
                    mk_grib(dir, id_hint, index_suffix, data_suffix, fmt)
                        .into_iter()
                        .collect()
                } else {
                    tracing::warn!(
                        "--auto-collections: {} GRIB {data_suffix} data and {index_suffix} \
                         sidecars share no common basename (mixed/mismatched files) — skipping",
                        dir.display()
                    );
                    vec![]
                }
            }
            None => {
                tracing::warn!(
                    "--auto-collections: {} has GRIB2 data but no .index/.idx sidecars — \
                     GRIB needs prebuilt indexes; skipping",
                    dir.display()
                );
                vec![]
            }
        };
    }

    // 3. GeoTIFF — phase 2 (filename-template inference).
    if files
        .iter()
        .any(|f| has_ext(f, "tif") || has_ext(f, "tiff"))
    {
        tracing::info!(
            "--auto-collections: {} looks like GeoTIFF — auto-detection is phase 2 (#411); skipping",
            dir.display()
        );
        return vec![];
    }

    // 4. ODIM HDF5 — phase 2 (COMP/PVOL probe + template inference).
    if files.iter().any(|f| has_ext(f, "h5") || has_ext(f, "hdf5")) {
        tracing::info!(
            "--auto-collections: {} looks like ODIM HDF5 — auto-detection is phase 2 (#411); skipping",
            dir.display()
        );
        return vec![];
    }

    // 5 + 6. Single-file leaf formats — one collection per file. GeoJSON and
    // CSV don't conflict (unlike the directory-native formats above, which are
    // first-match-wins), so a directory holding both yields both.
    let mut single = Vec::new();
    single.extend(
        files
            .iter()
            .filter(|f| has_ext(f, "geojson"))
            .filter_map(|f| mk_geojson(f)),
    );
    single.extend(
        files
            .iter()
            .filter(|f| has_ext(f, "csv"))
            .filter_map(|f| mk_csv(f)),
    );
    if !single.is_empty() {
        return single;
    }

    // A directory the user explicitly pointed at that yielded nothing deserves
    // visible feedback (warn shows at the default level; info would be silent).
    tracing::warn!(
        "--auto-collections: no recognized data files in {}; skipping",
        dir.display()
    );
    vec![]
}

// ---- engine-specific synthesizers -----------------------------------------
//
// `apis` is the full set relevant to each engine type (mirroring the
// `engine_type -> supported_apis` allowlist in `admin.rs`): raster/grid engines
// get edr + wms + maps + tiles, csv gets edr + features (its station-symbol map
// layers, #1204, stay opt-in), geojson gets features + tiles. WMS/Maps/Tiles load without a `[wms]` block — the render path falls
// back to a default colormap — so the data is browsable in `/preview` out of the
// box. The default colormap range is generic (viridis 0..1); a per-collection
// `[wms]` colormap/min-max gives correct colours for the data's domain (#320).

fn mk_zarr(dir: &Path) -> Option<CollectionConfig> {
    let path = path_str(dir)?;
    // Strip a trailing ".zarr" from the store directory name for the id —
    // case-insensitively, to match `dir_is_zarr_store`'s detection (else a dir
    // named `Era5.Zarr` is detected as a store but keeps `.zarr` in its id).
    let raw = file_name(dir);
    let stem = if raw.to_ascii_lowercase().ends_with(".zarr") {
        &raw[..raw.len() - ".zarr".len()]
    } else {
        &raw
    };
    let id = slug_id(stem, dir)?;
    Some(mk_collection(
        id,
        "zarr",
        vec!["edr".into(), "wms".into(), "maps".into(), "tiles".into()],
        None,
        Some(ZarrConfig::auto_local(path)),
        None,
        None,
        &file_name(dir),
    ))
}

fn mk_querydata(dir: &Path, id_hint: &str) -> Option<CollectionConfig> {
    let path = path_str(dir)?;
    Some(mk_collection(
        slug_id(id_hint, dir)?,
        "querydata",
        vec!["edr".into(), "wms".into(), "maps".into(), "tiles".into()],
        Some(path), // querydata reads collection.data_path
        None,
        None,
        Some(QueryDataConfig::auto_default()),
        &file_name(dir),
    ))
}

fn mk_grib(
    dir: &Path,
    id_hint: &str,
    index_suffix: &str,
    data_suffix: &str,
    index_format: Option<&str>,
) -> Option<CollectionConfig> {
    let path = path_str(dir)?;
    Some(mk_collection(
        slug_id(id_hint, dir)?,
        "grib",
        vec!["edr".into(), "wms".into(), "maps".into(), "tiles".into()],
        None, // grib reads GribConfig.data_path
        None,
        Some(GribConfig::auto_local(
            path,
            index_suffix.to_string(),
            data_suffix.to_string(),
            index_format.map(|s| s.to_string()),
        )),
        None,
        &file_name(dir),
    ))
}

fn mk_geojson(file: &Path) -> Option<CollectionConfig> {
    let path = path_str(file)?;
    let id = slug_id(&file_stem(file), file)?;
    Some(mk_collection(
        id,
        "geojson",
        vec!["features".into(), "tiles".into()],
        Some(path),
        None,
        None,
        None,
        &file_name(file),
    ))
}

fn mk_csv(file: &Path) -> Option<CollectionConfig> {
    let path = path_str(file)?;
    let id = slug_id(&file_stem(file), file)?;
    Some(mk_collection(
        id,
        "csv",
        vec!["edr".into(), "features".into()],
        Some(path),
        None,
        None,
        None,
        &file_name(file),
    ))
}

/// Build a `CollectionConfig` with the auto-discovery defaults (no keywords /
/// license / preview, the relevant engine sub-table set, the rest `None`). The
/// title is humanized from the id; the description records the source.
#[allow(clippy::too_many_arguments)]
fn mk_collection(
    id: String,
    engine_type: &str,
    apis: Vec<String>,
    data_path: Option<String>,
    zarr: Option<ZarrConfig>,
    grib: Option<GribConfig>,
    querydata: Option<QueryDataConfig>,
    source: &str,
) -> CollectionConfig {
    CollectionConfig {
        title: humanize(&id),
        description: format!("Auto-generated collection from {source}"),
        id,
        keywords: Vec::new(),
        license: None,
        attribution: None,
        data_path: data_path.map(SourceUrl::from),
        apis,
        engine_type: engine_type.to_string(),
        geotiff: None,
        querydata,
        grib,
        zarr,
        odim: None,
        cap: None,
        wms: None,
        postgis: None,
        nowcast: None,
        station_grid: None,
        period: None,
        bufr: None,
        satellite: None,
        netcdf: None,
        csv: None,
        preview: None,
        derive_wind: None,
        derive_geopotential_height: None,
        discovery: None,
        derive_humidity: None,
        allow_insecure_http: false,
        expected_interval: None,
    }
}

// ---- helpers ---------------------------------------------------------------

/// A directory is a Zarr store **root** if its name ends in `.zarr` or it holds
/// store-root metadata: `zarr.json` (V3 root) or `.zgroup` (V2 group root). We
/// deliberately do **not** match `.zarray` — that marks a V2 *array* node (a leaf
/// inside a store, or a chunk subdirectory), not a store the engine can open as a
/// root group; matching it would hand the engine an array dir that fails at load.
fn dir_is_zarr_store(dir: &Path) -> bool {
    file_name(dir).to_ascii_lowercase().ends_with(".zarr")
        || dir.join("zarr.json").exists()
        || dir.join(".zgroup").exists()
}

/// True if at least one `<base><index_suffix>` file has a sibling
/// `<base><data_suffix>` file — i.e. the chosen index/data suffixes actually pair
/// by basename, the way the GRIB engine matches them (X.index <-> X.grib2).
fn index_pairs_with_data(
    files: &[std::path::PathBuf],
    index_suffix: &str,
    data_suffix: &str,
) -> bool {
    let data_bases: std::collections::HashSet<&str> = files
        .iter()
        .filter_map(|f| f.file_name().and_then(|n| n.to_str()))
        .filter_map(|n| n.strip_suffix(data_suffix))
        .collect();
    files
        .iter()
        .filter_map(|f| f.file_name().and_then(|n| n.to_str()))
        .filter_map(|n| n.strip_suffix(index_suffix))
        .any(|base| data_bases.contains(base))
}

/// Warn that co-located `.geojson`/`.csv` files were ignored because a
/// directory-native engine claimed the directory (first-match-wins).
fn warn_ignored_leaf(dir: &Path, winner: &str) {
    tracing::warn!(
        "--auto-collections: {} has co-located .geojson/.csv files — ignored \
         ({winner} took the directory)",
        dir.display()
    );
}

/// Whether `path` names a file being written that the engines skip
/// ([`temp_files::is_temporary`]): a hidden `.name`, or a `.tmp` or `.part`
/// upload. Classifying it would make a collection of its own (a hidden
/// `.name.geojson`), or decide its folder's engine on a file the engine then
/// skips (a hidden `.run.sqd`).
fn is_temporary_file(path: &Path) -> bool {
    temp_files::is_temporary(&file_name(path))
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

fn path_str(path: &Path) -> Option<String> {
    match path.to_str() {
        Some(s) => Some(s.to_string()),
        None => {
            tracing::warn!(
                "--auto-collections: skipping non-UTF-8 path {}",
                path.display()
            );
            None
        }
    }
}

/// Slugify `name` into a collection id, or `None` (with a WARN naming the
/// source path) when it has no URL-safe characters to form an id from — e.g. a
/// directory named `---` or a file like `.gitkeep`. Returning `None` keeps the
/// module's skip-rather-than-fail contract instead of letting an `id = ""`
/// surface as a generic "empty id" `validate()` error.
fn slug_id(name: &str, source: &Path) -> Option<String> {
    let id = slugify(name);
    if id.is_empty() {
        tracing::warn!(
            "--auto-collections: skipping {} — its name has no URL-safe characters \
             for a collection id",
            source.display()
        );
        None
    } else {
        Some(id)
    }
}

/// Lowercase, map every run of non-`[a-z0-9]` to a single `-`, trim leading and
/// trailing `-`. Keeps ids URL-safe (aligns with #305).
fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_dash = false;
    for c in s.chars() {
        let lc = c.to_ascii_lowercase();
        if lc.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(lc);
        } else {
            pending_dash = true;
        }
    }
    out
}

/// Title-case a slug for the collection title (e.g. `radar-fmi` -> `Radar Fmi`).
/// Falls back to the slug if it has no word characters.
fn humanize(slug: &str) -> String {
    let title = slug
        .split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        slug.to_string()
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn touch(dir: &Path, name: &str) {
        fs::write(dir.join(name), b"").unwrap();
    }

    fn ids(cfgs: &[CollectionConfig]) -> Vec<(String, String)> {
        cfgs.iter()
            .map(|c| (c.id.clone(), c.engine_type.clone()))
            .collect()
    }

    #[test]
    fn slugify_and_humanize() {
        assert_eq!(slugify("Radar_FMI 2"), "radar-fmi-2");
        assert_eq!(slugify("era5.zarr"), "era5-zarr");
        assert_eq!(slugify("--weird__name--"), "weird-name");
        assert_eq!(humanize("radar-fmi"), "Radar Fmi");
    }

    #[test]
    fn classifies_subdirs_per_format() {
        let root = TempDir::new().unwrap();
        let r = root.path();

        // querydata subdir
        let qd = r.join("meps");
        fs::create_dir(&qd).unwrap();
        touch(&qd, "20260405T180000Z_meps.sqd");

        // grib subdir with index sidecars
        let grib = r.join("ecmwf");
        fs::create_dir(&grib).unwrap();
        touch(&grib, "run.grib2");
        touch(&grib, "run.index");

        // grib subdir WITHOUT index -> skipped
        let bad = r.join("noidx");
        fs::create_dir(&bad).unwrap();
        touch(&bad, "x.grib2");

        // zarr store (V3 marker)
        let zarr = r.join("era5.zarr");
        fs::create_dir(&zarr).unwrap();
        touch(&zarr, "zarr.json");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        let got = ids(&cfgs);
        assert!(
            got.contains(&("meps".into(), "querydata".into())),
            "{got:?}"
        );
        assert!(got.contains(&("ecmwf".into(), "grib".into())), "{got:?}");
        assert!(got.contains(&("era5".into(), "zarr".into())), "{got:?}");
        // grib-without-index produced nothing
        assert!(!got.iter().any(|(id, _)| id == "noidx"), "{got:?}");

        // Raster/grid engines enable the full relevant API set so they render
        // and surface a parameter selector in /preview (not EDR-only).
        let meps = cfgs.iter().find(|c| c.id == "meps").unwrap();
        assert_eq!(meps.apis, vec!["edr", "wms", "maps", "tiles"]);
    }

    #[test]
    fn grib_index_format_inferred_from_suffix() {
        let root = TempDir::new().unwrap();
        let gfs = root.path().join("gfs");
        fs::create_dir(&gfs).unwrap();
        touch(&gfs, "f006.grib2");
        touch(&gfs, "f006.idx");

        let cfgs = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        let grib = cfgs.iter().find(|c| c.engine_type == "grib").unwrap();
        let g = grib.grib.as_ref().unwrap();
        assert_eq!(g.index_format.as_deref(), Some("wgrib2"));
        assert_eq!(g.index_suffix.as_deref(), Some(".idx"));
        assert_eq!(g.data_suffix.as_deref(), Some(".grib2"));
        assert!(g.data_path.is_some());
    }

    #[test]
    fn grib_with_mismatched_suffixes_is_skipped() {
        // a.grib2 has no index; b uses .grb2 + .idx. The chosen suffixes
        // (.grib2 + .idx) never share a basename, so don't load an empty grib.
        let root = TempDir::new().unwrap();
        let d = root.path().join("mix");
        fs::create_dir(&d).unwrap();
        touch(&d, "a.grib2");
        touch(&d, "b.grb2");
        touch(&d, "b.idx");

        let cfgs = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        assert!(
            !cfgs.iter().any(|c| c.engine_type == "grib"),
            "mismatched grib suffixes must skip, not load empty: {:?}",
            ids(&cfgs)
        );
    }

    #[test]
    fn grib_wins_over_colocated_csv() {
        // A directory-native winner (grib) claims the dir; a stray .csv is
        // dropped (warned), not turned into its own collection.
        let root = TempDir::new().unwrap();
        let d = root.path().join("ec");
        fs::create_dir(&d).unwrap();
        touch(&d, "run.grib2");
        touch(&d, "run.index");
        touch(&d, "stray.csv");

        let cfgs = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        let got = ids(&cfgs);
        assert!(got.contains(&("ec".into(), "grib".into())), "{got:?}");
        assert!(!got.iter().any(|(_, e)| e == "csv"), "{got:?}");
    }

    #[test]
    fn zarr_suffix_stripped_case_insensitively() {
        // `Era5.Zarr` is detected as a store (case-insensitive) and its id must
        // drop the suffix the same way → "era5", not "era5-zarr".
        let root = TempDir::new().unwrap();
        let store = root.path().join("Era5.Zarr");
        fs::create_dir(&store).unwrap();
        touch(&store, ".zgroup");

        let cfgs = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        let z = cfgs.iter().find(|c| c.engine_type == "zarr").unwrap();
        assert_eq!(z.id, "era5", "id was {:?}", z.id);
    }

    #[test]
    fn loose_single_files_are_one_collection_each() {
        let root = TempDir::new().unwrap();
        let r = root.path();
        touch(r, "weather.csv");
        touch(r, "stations.csv");
        touch(r, "regions.geojson");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        let got = ids(&cfgs);
        // GeoJSON and CSV are independent single-file formats: a directory with
        // both yields one collection per file of each.
        assert!(
            got.contains(&("regions".into(), "geojson".into())),
            "{got:?}"
        );
        assert!(got.contains(&("weather".into(), "csv".into())), "{got:?}");
        assert!(got.contains(&("stations".into(), "csv".into())), "{got:?}");
        assert_eq!(got.len(), 3, "{got:?}");
    }

    #[test]
    fn loose_csv_only_emits_per_file() {
        let root = TempDir::new().unwrap();
        let r = root.path();
        touch(r, "weather.csv");
        touch(r, "stations.csv");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        let mut got = ids(&cfgs);
        got.sort();
        assert_eq!(
            got,
            vec![
                ("stations".to_string(), "csv".to_string()),
                ("weather".to_string(), "csv".to_string()),
            ]
        );
        // csv enables both EDR and Features
        let csv = cfgs.iter().find(|c| c.id == "weather").unwrap();
        assert_eq!(csv.apis, vec!["edr".to_string(), "features".to_string()]);
        assert!(csv.data_path.as_deref().unwrap().ends_with("weather.csv"));
    }

    /// #1055: hidden folders and the files a publisher writes before
    /// renaming them into place are not data. A hidden `.name.geojson`
    /// would make a collection whose id clashes with `name.geojson`'s, and
    /// a hidden `.run.sqd` would make its folder a QueryData collection
    /// whose engine skips that file.
    #[test]
    fn hidden_folders_and_temporary_files_are_skipped() {
        let root = TempDir::new().unwrap();
        let r = root.path();
        // rsync --delay-updates' staging folder, holding a whole transfer.
        let staging = r.join(".~tmp~");
        fs::create_dir(&staging).unwrap();
        touch(&staging, "regions.geojson");
        touch(&staging, "20260405T180000Z_meps.sqd");
        touch(r, "regions.geojson");
        touch(r, ".regions.geojson");
        touch(r, ".stations.csv");
        touch(r, "weather.csv.tmp");
        touch(r, "weather.csv");
        // A folder whose only QueryData file is still being written.
        let obs = r.join("obs");
        fs::create_dir(&obs).unwrap();
        touch(&obs, ".20260405T180000Z_meps.sqd");
        touch(&obs, "synop.csv");
        touch(&obs, ".synop.csv");
        touch(&obs, "metar.csv.part");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        let mut got = ids(&cfgs);
        got.sort();
        assert_eq!(
            got,
            vec![
                ("regions".to_string(), "geojson".to_string()),
                ("synop".to_string(), "csv".to_string()),
                ("weather".to_string(), "csv".to_string()),
            ]
        );
    }

    #[test]
    fn empty_and_unknown_dirs_yield_nothing() {
        let root = TempDir::new().unwrap();
        let r = root.path();
        let empty = r.join("empty");
        fs::create_dir(&empty).unwrap();
        let junk = r.join("junk");
        fs::create_dir(&junk).unwrap();
        touch(&junk, "readme.txt");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        assert!(cfgs.is_empty(), "{:?}", ids(&cfgs));
    }

    #[test]
    fn geotiff_and_odim_are_deferred_to_phase2() {
        let root = TempDir::new().unwrap();
        let r = root.path();
        let tif = r.join("radar-tif");
        fs::create_dir(&tif).unwrap();
        touch(&tif, "radar_20260101T0000Z.tif");
        let h5 = r.join("radar-h5");
        fs::create_dir(&h5).unwrap();
        touch(&h5, "202601011200_radar.h5");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        assert!(
            cfgs.is_empty(),
            "phase-2 formats must be skipped: {:?}",
            ids(&cfgs)
        );
    }

    #[test]
    fn name_with_no_url_safe_chars_is_skipped() {
        let root = TempDir::new().unwrap();
        // A directory whose name slugifies to "" must be skipped, not yield an
        // empty-id collection that fails validate() with a generic error.
        let weird = root.path().join("---");
        fs::create_dir(&weird).unwrap();
        touch(&weird, "run.sqd");

        let cfgs = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        assert!(cfgs.is_empty(), "{:?}", ids(&cfgs));
    }

    #[test]
    fn duplicate_ids_rejected_by_validate() {
        use ds_core::config::ServerConfig;
        let root = TempDir::new().unwrap();
        let r = root.path();
        // Two subdirs that slugify to the same id ("radar-fmi").
        for name in ["radar-fmi", "radar_fmi"] {
            let d = r.join(name);
            fs::create_dir(&d).unwrap();
            touch(&d, "run.sqd");
        }
        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        assert_eq!(
            cfgs.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["radar-fmi", "radar-fmi"],
            "both names must collapse to the same slug",
        );

        // The merged set goes through the same validate() as TOML collections,
        // which rejects duplicate ids — the path that also covers config + auto.
        let mut config = ServerConfig::default_for_auto();
        config.collections = cfgs;
        assert!(
            config.validate().is_err(),
            "duplicate collection ids must fail validate()",
        );
    }

    #[test]
    fn root_that_is_itself_a_zarr_store() {
        // Pointing --auto-collections directly at a Zarr store (marker file, name
        // not ending in .zarr) yields one zarr collection and does NOT descend
        // into chunk subdirectories.
        let root = TempDir::new().unwrap();
        let r = root.path();
        touch(r, "zarr.json");
        let chunk = r.join("c");
        fs::create_dir(&chunk).unwrap();
        touch(&chunk, "0.0.0");

        let cfgs = scan_roots(&[r.to_str().unwrap().to_string()]);
        assert_eq!(cfgs.len(), 1, "{:?}", ids(&cfgs));
        assert_eq!(cfgs[0].engine_type, "zarr");
        assert!(cfgs[0].zarr.is_some());
    }

    #[test]
    fn bare_zarray_dir_is_not_a_store() {
        // `.zarray` marks a V2 array node (a leaf inside a store / a chunk dir),
        // not a store root — it must NOT be handed to the engine as a store.
        let root = TempDir::new().unwrap();
        let arr = root.path().join("some-array");
        fs::create_dir(&arr).unwrap();
        touch(&arr, ".zarray");

        let cfgs = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        assert!(
            !cfgs.iter().any(|c| c.engine_type == "zarr"),
            "a bare .zarray dir must not be detected as a zarr store: {:?}",
            ids(&cfgs)
        );
    }

    #[test]
    fn config_plus_auto_duplicate_id_rejected() {
        use ds_core::config::ServerConfig;
        let root = TempDir::new().unwrap();
        touch(root.path(), "weather.csv");
        let auto = scan_roots(&[root.path().to_str().unwrap().to_string()]);
        assert_eq!(auto.len(), 1, "{:?}", ids(&auto));

        // A pre-existing (config-file) collection with the same id as an
        // auto-discovered one is rejected by the shared validate().
        let mut config = ServerConfig::default_for_auto();
        config.collections.push(auto[0].clone());
        config.collections.extend(auto);
        assert!(
            config.validate().is_err(),
            "config + auto duplicate id must fail validate()",
        );
    }
}
