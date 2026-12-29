//! ODIM_H5 polar-volume (PVOL) reader.
//!
//! Where [`crate::reader`] handles 2-D cartesian `COMP` composites,
//! this module reads **polar volumes**: multi-elevation, multi-moment
//! radar data in native spherical (range × azimuth) coordinates,
//! before any cartesian compositing.
//!
//! ## PVOL HDF5 layout
//!
//! - `/what` — `object` (string; FMI mislabels polar volumes as
//!   `"SCAN"` — accepted regardless), `date`/`time` (UTC stamp),
//!   `source` (comma-separated `TYP:VALUE` tokens — `NOD`/`PLC`/`WMO`
//!   extracted by [`parse_source`]).
//! - `/where` — `lon`/`lat`/`height` (radar antenna position).
//! - `/dataset1` .. `/datasetN` — one group per elevation sweep,
//!   enumerated by probing until `file.group()` errors.
//!   - `/datasetN/where` — `elangle`, `nbins`, `nrays`, `rscale`,
//!     `rstart` (default 0.0; kilometres before V2.4, see
//!     `rstart_metres`), `a1gate` (default 0).
//!   - `/datasetN/how`, else `/how` — `beamwH`, `beamwV`, `beamwidth`
//!     and `NI`, all optional ([`SweepHow`]).
//!   - `/datasetN/quality1` .. and `/datasetN/dataM/quality1` .. — who
//!     computed each quality field ([`QualityGroup`]); not its values.
//!   - `/datasetN/data1` .. `/datasetN/dataM` — one group per radar
//!     moment, enumerated by probing until it errors.
//!     - `/datasetN/dataM/what` — `quantity`, `gain`, `offset`,
//!       `nodata`, `undetect`. Missing scaling attributes fall back
//!       to `/datasetN/what` (producer variation).
//!     - `/datasetN/dataM/data` — raw array, shape `{nrays, nbins}`.
//!
//! Milestone 1 is reader + domain model only — nothing here is wired
//! into the engine, `MapEngine`, EDR, or the server.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use ds_core::heap::HeapSize;
use ds_storage::bytes::Bytes;
use hdf5_reader::{Attribute, Hdf5File};

use crate::reader::{open_bytes, open_storage, BytesStorage, RawPixels, ReadError};

/// Radar site metadata parsed from `/where` plus the `/what/source`
/// identifier string.
#[derive(Debug, Clone)]
pub struct RadarSite {
    /// Antenna longitude (degrees east).
    pub lon: f64,
    /// Antenna latitude (degrees north).
    pub lat: f64,
    /// Antenna height above sea level (metres).
    pub height: f64,
    /// ODIM node identifier (`NOD:` token of `/what/source`, e.g.
    /// `"fianj"`). `None` if the token is absent.
    pub nod: Option<String>,
    /// Place name (`PLC:` token, e.g. `"Anjalankoski"`).
    pub plc: Option<String>,
    /// WMO station number (`WMO:` token, e.g. `"02954"`).
    pub wmo: Option<String>,
}

/// A single radar moment (quantity) within one elevation sweep.
///
/// **Metadata only** — the bulky pixel array is *not* held here. A scan
/// parses every moment's scaling/identity attributes (cheap) but defers
/// the `/datasetN/dataM/data` array, which is read lazily on demand via
/// [`read_moment_pixels`] (keyed by [`Self::dataset_path`]) and cached by
/// the engine. This keeps a parsed [`PolarVolume`] at KB scale so a whole
/// radar network's catalog fits in memory; see issue #289.
#[derive(Debug, Clone)]
pub struct PolarMoment {
    /// ODIM quantity name, e.g. `"DBZH"`, `"VRADH"`, `"ZDR"`.
    pub quantity: String,
    /// Linear scale factor: `physical = raw * gain + offset`.
    pub gain: f64,
    /// Linear offset.
    pub offset: f64,
    /// Raw value indicating "no data" / out-of-coverage.
    pub nodata: f64,
    /// Raw value indicating "no echo detected".
    pub undetect: f64,
    /// HDF5 path of this moment's raw data array
    /// (`/datasetN/dataM/data`), for the lazy pixel read. The array is
    /// shape `(nrays, nbins)`, indexed `[ray, bin]`.
    pub dataset_path: String,
    /// Bytes one decoded cell of this moment holds in the pixel cache,
    /// from the dataset's HDF5 type (`reader::cell_bytes`): 1, 2 or 4, and
    /// 0 for a type the decoder refuses. What the pre-warm floor counts
    /// before any decode (#1309).
    pub cell_bytes: u8,
    /// The byte spans of the volume file the decode of this moment reads,
    /// recorded when a scan had the file's bytes (`crate::layout::probe`,
    /// #1047), so a cold miss fetches only these. `None` when not recorded
    /// or not followable: a miss then reads the whole file.
    pub(crate) spans: Option<Box<[crate::layout::Span]>>,
    /// The quality groups of this moment (`/datasetN/dataM/qualityK`).
    pub quality: Vec<QualityGroup>,
}

/// What the file's `how` groups state about one sweep. An attribute the file
/// does not carry, or carries as something other than one finite positive
/// number, is `None`: never a typical value, nor one computed from others.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SweepHow {
    /// Horizontal half-power beam width, degrees (`beamwH`, else the one
    /// `beamwidth`).
    pub beamwidth_h: Option<f64>,
    /// Vertical half-power beam width, degrees (`beamwV`, else the one
    /// `beamwidth`).
    pub beamwidth_v: Option<f64>,
    /// Nyquist velocity (`NI`), m/s: the largest radial velocity the sweep
    /// measures without folding.
    pub nyquist: Option<f64>,
}

/// One ODIM quality group (`qualityK`): what it describes, without its
/// values. Producers fill in either, both or neither.
#[derive(Debug, Clone, PartialEq)]
pub struct QualityGroup {
    /// The algorithm that computed it (`how/task`), e.g.
    /// `"se.smhi.detector.beamblockage"`.
    pub task: Option<String>,
    /// Its quantity (`what/quantity`), e.g. `"QIND"`.
    pub quantity: Option<String>,
}

/// One elevation sweep of a polar volume: all moments measured at a
/// single antenna elevation angle.
#[derive(Debug, Clone)]
pub struct Sweep {
    /// Antenna elevation angle (degrees above horizontal).
    pub elangle: f64,
    /// Number of range bins per ray.
    pub nbins: usize,
    /// Number of azimuth rays in the sweep.
    pub nrays: usize,
    /// Range-bin spacing (metres per bin).
    pub rscale: f64,
    /// Range to the start of the first bin (metres).
    pub rstart: f64,
    /// Index of the first radiated azimuth ray.
    pub a1gate: usize,
    /// Beam widths and Nyquist velocity, where the file states them.
    pub how: SweepHow,
    /// The quality groups of the whole sweep (`/datasetN/qualityK`).
    pub quality: Vec<QualityGroup>,
    /// Radar moments measured in this sweep.
    pub moments: Vec<PolarMoment>,
}

/// A parsed ODIM polar volume: the radar site plus every elevation
/// sweep, sorted by elevation angle ascending.
#[derive(Debug, Clone)]
pub struct PolarVolume {
    /// Radar antenna position + identifiers.
    pub site: RadarSite,
    /// Nominal acquisition time (UTC), from `/what/date` + `/what/time`.
    pub time: DateTime<Utc>,
    /// Raw `/what/object` value (e.g. `"PVOL"` or — for FMI — `"SCAN"`).
    /// Kept for diagnostics; never used to reject a file.
    pub object: String,
    /// Elevation sweeps, sorted by `elangle` ascending.
    pub sweeps: Vec<Sweep>,
    /// Length of the file the volume was read from, in bytes.
    pub(crate) file_len: u64,
    /// That file as the source listed it when a scan read it: what tells a
    /// later listing whether the volume, kept (#294) or left out of the
    /// catalog (#1398), is still that file, and part of its cache ids. `None` until a scan sets it, as parsing cannot know it.
    pub(crate) version: Option<ds_storage::ObjectVersion>,
    /// 0 for a file as this engine first read it; otherwise a value of the
    /// version that replaced it in place (#294), which the caches of rendered
    /// output key on.
    pub(crate) revision: u64,
}

impl HeapSize for RadarSite {
    fn heap_size(&self) -> usize {
        self.nod.heap_size() + self.plc.heap_size() + self.wmo.heap_size()
    }
}

impl HeapSize for PolarMoment {
    fn heap_size(&self) -> usize {
        self.quantity.heap_size()
            + self.dataset_path.heap_size()
            + self.spans.as_ref().map_or(0, |spans| {
                std::mem::size_of_val::<[crate::layout::Span]>(spans)
            })
            + self.quality.heap_size()
    }
}

impl HeapSize for QualityGroup {
    fn heap_size(&self) -> usize {
        self.task.heap_size() + self.quantity.heap_size()
    }
}

impl HeapSize for Sweep {
    fn heap_size(&self) -> usize {
        self.moments.heap_size() + self.quality.heap_size()
    }
}

impl HeapSize for PolarVolume {
    /// The parsed metadata a catalog keeps per volume (#1307): no pixels.
    fn heap_size(&self) -> usize {
        self.site.heap_size()
            + self.object.heap_size()
            + self.sweeps.heap_size()
            + self.version.as_ref().map_or(0, |v| v.e_tag.heap_size())
    }
}

/// Parse an ODIM `/what/source` string into `(NOD, PLC, WMO)`.
///
/// The source attribute is a comma-separated list of `TYP:VALUE`
/// tokens, e.g.
/// `"WIGOS:0-246-0-101234,WMO:02954,RAD:FI44,PLC:Anjalankoski,NOD:fianj"`.
/// Tokens whose type is not requested are ignored; a requested type
/// that is absent yields `None`. Surrounding whitespace and HDF5
/// NUL-padding are trimmed.
fn parse_source(source: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut nod = None;
    let mut plc = None;
    let mut wmo = None;
    for token in source.split(',') {
        let token = token.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        let Some((typ, value)) = token.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match typ.trim() {
            "NOD" => nod = Some(value.to_string()),
            "PLC" => plc = Some(value.to_string()),
            "WMO" => wmo = Some(value.to_string()),
            _ => {}
        }
    }
    (nod, plc, wmo)
}

/// Read a `RawPixels` array of declared shape `(nrays, nbins)` from a
/// `/datasetN/dataM/data` dataset, selecting the storage type from the
/// dataset's actual HDF5 datatype (u8/u16/i16/f64) — see
/// [`crate::reader::read_raw_pixels_2d`].
///
/// The dataset is resolved through its group, not with `Hdf5File::dataset`,
/// which keeps every dataset it resolves on the open file, with the chunk
/// index its read loads (#1316): a batch over a whole FMI volume held
/// 6.8 MiB of indexes until the file dropped. The same objects are read.
fn read_moment_array(
    file: &Hdf5File,
    path: &str,
    nrays: usize,
    nbins: usize,
) -> Result<RawPixels, ReadError> {
    let (group, name) = path.rsplit_once('/').unwrap_or(("", path));
    let ds = file
        .group(group)
        .and_then(|g| g.dataset(name))
        .map_err(|_| ReadError::MissingGroup(path.to_string()))?;
    crate::reader::read_raw_pixels_2d(&ds, nrays, nbins, path)
}

/// Parse an ODIM_H5 polar volume from its fetched bytes, opened without a
/// copy ([`open_bytes`]): the parse copies only the metadata it reads. The
/// whole file must fit in memory — typical PVOL files are 10–30 MB.
///
/// Sweeps are returned sorted by elevation angle ascending. A volume
/// with zero `/datasetN` groups, or a sweep with zero moments, is an
/// error ([`ReadError::NoSweeps`] / [`ReadError::NoMoments`]).
pub fn read_polar_volume(bytes: &Bytes) -> Result<PolarVolume, ReadError> {
    let file = open_bytes(bytes)?;

    // Closure-based attribute helpers — `Group` isn't pub-exported by
    // `hdf5-reader`, so each helper resolves the group by path.
    let fetch_attr = |group_path: &str, name: &str| -> Result<Attribute, ReadError> {
        let grp = file
            .group(group_path)
            .map_err(|_| ReadError::MissingGroup(group_path.to_string()))?;
        grp.attribute(name)
            .map_err(|_| ReadError::MissingAttribute {
                group: group_path.to_string(),
                name: name.to_string(),
            })
    };
    let read_string_attr = |group_path: &str, name: &str| -> Result<String, ReadError> {
        let attr = fetch_attr(group_path, name)?;
        attr.read_string()
            .map_err(|e| ReadError::AttributeRead(format!("{group_path}/{name}: {e}")))
    };
    let read_f64_attr = |group_path: &str, name: &str| -> Result<f64, ReadError> {
        let attr = fetch_attr(group_path, name)?;
        attr.read_as_f64()
            .map_err(|e| ReadError::AttributeRead(format!("{group_path}/{name}: {e}")))
    };

    // /what — object kind, timestamp, source identifier. The `object`
    // value is recorded but never used to reject the file: FMI ships
    // polar volumes labelled `"SCAN"` rather than `"PVOL"`.
    let object = read_string_attr("/what", "object")?
        .trim_end_matches('\0')
        .trim()
        .to_string();
    let date = read_string_attr("/what", "date")?;
    let time_str = read_string_attr("/what", "time")?;
    let time = parse_odim_timestamp(&date, &time_str)?;
    let source = read_string_attr("/what", "source").unwrap_or_default();
    let (nod, plc, wmo) = parse_source(&source);

    // /where — radar antenna position.
    let site = RadarSite {
        lon: read_f64_attr("/where", "lon")?,
        lat: read_f64_attr("/where", "lat")?,
        height: read_f64_attr("/where", "height")?,
        nod,
        plc,
        wmo,
    };

    // The version decides the unit of `rstart`.
    let conventions = read_string_attr("/", "Conventions").ok();
    let rstart_scale = rstart_metres(conventions.as_deref());

    // Enumerate /dataset1, /dataset2, … by probing until a group is
    // absent. ODIM numbers datasets contiguously from 1.
    let mut sweeps = Vec::new();
    let mut n = 1usize;
    loop {
        let ds_path = format!("/dataset{n}");
        if file.group(&ds_path).is_err() {
            break;
        }
        sweeps.push(read_sweep(
            &file,
            &ds_path,
            rstart_scale,
            &read_string_attr,
            &read_f64_attr,
        )?);
        n += 1;
    }
    if sweeps.is_empty() {
        return Err(ReadError::NoSweeps);
    }

    // Sort by elevation angle ascending. ODIM does not mandate that
    // /datasetN groups are stored in elevation order, so sort
    // explicitly. `total_cmp` keeps a stray NaN from poisoning the
    // ordering.
    sweeps.sort_by(|a, b| a.elangle.total_cmp(&b.elangle));

    Ok(PolarVolume {
        site,
        time,
        object,
        sweeps,
        file_len: bytes.len() as u64,
        version: None,
        revision: 0,
    })
}

/// Metres per unit of `where/rstart` in a volume whose root `Conventions`
/// attribute is `conventions`.
///
/// Table 4 of the ODIM_H5 specification changed the unit. V2.2 and V2.3:
/// "The range (km) of the start of the first range bin". V2.4: unit
/// "meters", "The range of the start of the first range bin". `rscale` is
/// in metres in all of them.
///
/// A missing or unrecognised value reads as kilometres: only a file that
/// declares V2.4 or later claims the metre definition. xradar and Py-ART
/// also fall back to kilometres for a version they do not recognise.
fn rstart_metres(conventions: Option<&str>) -> f64 {
    let version = conventions.and_then(|c| {
        let c = c.trim_end_matches('\0').trim();
        let mut parts = c.strip_prefix("ODIM_H5/V")?.split('_');
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = parts.next()?.parse().ok()?;
        Some((major, minor))
    });
    match version {
        Some(v) if v >= (2, 4) => 1.0,
        _ => 1000.0,
    }
}

/// What `/datasetN/how`, else the file's `/how`, states about the sweep at
/// `ds_path`. ODIM lets a lower level override a higher one, so the nearest
/// level that carries an attribute decides, and one level's own `beamwH` or
/// `beamwV` comes before its `beamwidth`.
fn read_how(file: &Hdf5File, ds_path: &str) -> SweepHow {
    let levels = [format!("{ds_path}/how"), "/how".to_string()];
    let groups: Vec<_> = levels.iter().filter_map(|p| file.group(p).ok()).collect();
    let stated = |names: &[&str]| {
        let attr = groups
            .iter()
            .find_map(|g| names.iter().find_map(|name| g.attribute(name).ok()))?;
        let one = attr.num_elements().is_ok_and(|n| n == 1);
        let value = one.then(|| attr.read_as_f64().ok()).flatten()?;
        (value.is_finite() && value > 0.0).then_some(value)
    };
    SweepHow {
        beamwidth_h: stated(&["beamwH", "beamwidth"]),
        beamwidth_v: stated(&["beamwV", "beamwidth"]),
        nyquist: stated(&["NI"]),
    }
}

/// The quality groups directly under `parent`, numbered contiguously from 1
/// as datasets are. Their arrays are not read.
fn read_quality(
    file: &Hdf5File,
    parent: &str,
    read_string_attr: &impl Fn(&str, &str) -> Result<String, ReadError>,
) -> Vec<QualityGroup> {
    let text = |group: String, name: &str| {
        let value = read_string_attr(&group, name).ok()?;
        let value = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        (!value.is_empty()).then(|| value.to_string())
    };
    (1usize..)
        .map(|k| format!("{parent}/quality{k}"))
        .take_while(|path| file.group(path).is_ok())
        .map(|path| QualityGroup {
            task: text(format!("{path}/how"), "task"),
            quantity: text(format!("{path}/what"), "quantity"),
        })
        .collect()
}

/// Read one `/datasetN` elevation sweep, including every moment group.
/// `rstart_scale` is the file's [`rstart_metres`].
fn read_sweep(
    file: &Hdf5File,
    ds_path: &str,
    rstart_scale: f64,
    read_string_attr: &impl Fn(&str, &str) -> Result<String, ReadError>,
    read_f64_attr: &impl Fn(&str, &str) -> Result<f64, ReadError>,
) -> Result<Sweep, ReadError> {
    let where_path = format!("{ds_path}/where");
    let elangle = read_f64_attr(&where_path, "elangle")?;
    let nbins = read_f64_attr(&where_path, "nbins")? as usize;
    let nrays = read_f64_attr(&where_path, "nrays")? as usize;
    let rscale = read_f64_attr(&where_path, "rscale")?;
    // rstart / a1gate are optional with documented defaults.
    // `Sweep::rstart` is in metres, as `rscale` is; the file's unit depends
    // on its version (`rstart_metres`).
    let rstart = read_f64_attr(&where_path, "rstart").unwrap_or(0.0) * rstart_scale;
    let a1gate = read_f64_attr(&where_path, "a1gate").unwrap_or(0.0) as usize;

    // Enumerate /datasetN/data1, /data2, … by probing.
    let mut moments = Vec::new();
    let mut m = 1usize;
    loop {
        let data_path = format!("{ds_path}/data{m}");
        if file.group(&data_path).is_err() {
            break;
        }
        moments.push(read_moment(
            file,
            ds_path,
            &data_path,
            nrays,
            nbins,
            read_string_attr,
            read_f64_attr,
        )?);
        m += 1;
    }
    if moments.is_empty() {
        return Err(ReadError::NoMoments {
            dataset: ds_path.to_string(),
        });
    }

    Ok(Sweep {
        elangle,
        nbins,
        nrays,
        rscale,
        rstart,
        a1gate,
        how: read_how(file, ds_path),
        quality: read_quality(file, ds_path, read_string_attr),
        moments,
    })
}

/// Read one `/datasetN/dataM` moment group. `nrays`/`nbins` come from
/// the parent sweep's `/where` and the data array is validated against
/// them.
#[allow(clippy::too_many_arguments)]
fn read_moment(
    file: &Hdf5File,
    ds_path: &str,
    data_path: &str,
    nrays: usize,
    nbins: usize,
    read_string_attr: &impl Fn(&str, &str) -> Result<String, ReadError>,
    read_f64_attr: &impl Fn(&str, &str) -> Result<f64, ReadError>,
) -> Result<PolarMoment, ReadError> {
    let what_path = format!("{data_path}/what");
    let ds_what = format!("{ds_path}/what");

    let quantity = read_string_attr(&what_path, "quantity")
        .map(|q| q.trim_end_matches('\0').trim().to_string())
        .map_err(|_| ReadError::MissingAttribute {
            group: what_path.clone(),
            name: "quantity".into(),
        })?;

    // gain/offset/nodata/undetect: prefer the per-moment what group,
    // fall back to the sweep-level /datasetN/what (producer variation,
    // mirroring read_composite's scaling-attribute fallback).
    let read_scaling = |name: &str, default: Option<f64>| -> Result<f64, ReadError> {
        if let Ok(v) = read_f64_attr(&what_path, name) {
            return Ok(v);
        }
        if let Ok(v) = read_f64_attr(&ds_what, name) {
            return Ok(v);
        }
        default.ok_or_else(|| ReadError::MissingAttribute {
            group: format!("{what_path} | {ds_what}"),
            name: name.to_string(),
        })
    };
    let gain = read_scaling("gain", Some(1.0))?;
    let offset = read_scaling("offset", Some(0.0))?;
    let nodata = read_scaling("nodata", None)?;
    let undetect = read_scaling("undetect", None)?;

    // Validate the data array exists, is no larger than an ODIM grid may be
    // (`grid_shape`) and matches the sweep's declared `(nrays, nbins)` at
    // scan time — cheap (a shape/metadata check, not a decode), so a
    // malformed file is rejected up front rather than only on first render.
    // The array bytes are read lazily via `read_moment_pixels`.
    let dataset_path = format!("{data_path}/data");
    let ds = file
        .dataset(&dataset_path)
        .map_err(|_| ReadError::MissingGroup(dataset_path.clone()))?;
    let shape = crate::reader::grid_shape(&ds, &dataset_path)?;
    if shape != (nrays, nbins) {
        return Err(ReadError::DatasetRead(format!(
            "{dataset_path}: array shape {shape:?} doesn't match sweep metadata {nrays}x{nbins}"
        )));
    }

    let cell_bytes = crate::reader::cell_bytes(ds.dtype());
    Ok(PolarMoment {
        quantity,
        gain,
        offset,
        nodata,
        undetect,
        dataset_path,
        cell_bytes,
        spans: None,
        quality: read_quality(file, data_path, read_string_attr),
    })
}

/// Read one moment's raw pixel array on demand from the volume's bytes.
///
/// The lazy companion to [`read_polar_volume`]: re-parse the HDF5 file
/// (cheap — structure only) and decode just the single
/// `/datasetN/dataM/data` dataset named by [`PolarMoment::dataset_path`].
/// `nrays`/`nbins` come from the owning sweep. Used by the engine's
/// bounded pixel cache so the full sweep stack is never resident.
pub fn read_moment_pixels(
    bytes: &Bytes,
    dataset_path: &str,
    nrays: usize,
    nbins: usize,
) -> Result<RawPixels, ReadError> {
    let file = open_bytes(bytes)?;
    read_moment_array(&file, dataset_path, nrays, nbins)
}

/// Decode several moments from one in-memory volume in a **single** HDF5 open.
///
/// The batch companion to [`read_moment_pixels`], for the engine's poll-time
/// pixel pre-warm: priming N moments of a freshly-downloaded volume with one
/// structure parse instead of N. Each request is
/// `(dataset_path, nrays, nbins)`; the returned vec has one
/// `(dataset_path, RawPixels)` entry per **successfully** decoded request, in
/// input order. A moment that fails to decode is skipped — logged at `debug!`
/// (a single undecodable sweep shouldn't sink the batch, and a real request
/// for it still surfaces the failure via the lazy path's `warn!` + known-bad
/// mark) — so it's diagnosable without flooding production logs. Only a failure
/// to open the file at all is an error (it would fail every moment identically).
pub fn read_moments_pixels<'a>(
    bytes: &Bytes,
    requests: impl IntoIterator<Item = (&'a str, usize, usize)>,
) -> Result<Vec<(String, RawPixels)>, ReadError> {
    read_moments_pixels_in(BytesStorage::new(bytes), requests)
}

/// [`read_moments_pixels`] over a random-access `storage`: the whole file in
/// memory ([`BytesStorage`]), or the byte ranges a cold miss fetched (#1047).
pub(crate) fn read_moments_pixels_in<'a>(
    storage: hdf5_reader::storage::DynStorage,
    requests: impl IntoIterator<Item = (&'a str, usize, usize)>,
) -> Result<Vec<(String, RawPixels)>, ReadError> {
    let mut out = Vec::new();
    visit_moments_pixels_in(storage, requests, |path, result| match result {
        Ok(px) => out.push((path.to_string(), px)),
        Err(e) => tracing::debug!("read_moments_pixels: skipping moment `{path}`: {e}"),
    })?;
    Ok(out)
}

/// Stream decoded moments from one HDF5 open, retaining at most one decode
/// outside the caller's bounded cache. A corrupt optional sibling does not
/// prevent the requested moment from being returned.
pub fn visit_moments_pixels<'a>(
    bytes: &Bytes,
    requests: impl IntoIterator<Item = (&'a str, usize, usize)>,
    visit: impl FnMut(&str, Result<RawPixels, ReadError>),
) -> Result<(), ReadError> {
    visit_moments_pixels_in(BytesStorage::new(bytes), requests, visit)
}

/// [`visit_moments_pixels`] over a random-access `storage`: the whole file
/// in memory ([`BytesStorage`]), or the byte ranges a cold miss fetched
/// (#1047).
pub(crate) fn visit_moments_pixels_in<'a>(
    storage: hdf5_reader::storage::DynStorage,
    requests: impl IntoIterator<Item = (&'a str, usize, usize)>,
    mut visit: impl FnMut(&str, Result<RawPixels, ReadError>),
) -> Result<(), ReadError> {
    let file = open_storage(storage)?;
    for (path, nrays, nbins) in requests {
        visit(path, read_moment_array(&file, path, nrays, nbins));
    }
    Ok(())
}

/// Combine ODIM's split `/what/date` (`YYYYMMDD`) and `/what/time`
/// (`HHMMSS`) into a UTC timestamp.
fn parse_odim_timestamp(date: &str, time: &str) -> Result<DateTime<Utc>, ReadError> {
    let date = date.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let time = time.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let parsed_date =
        NaiveDate::parse_from_str(date, "%Y%m%d").map_err(|e| ReadError::InvalidTimestamp {
            date: date.into(),
            time: time.into(),
            reason: format!("date: {e}"),
        })?;
    let parsed_time =
        NaiveTime::parse_from_str(time, "%H%M%S").map_err(|e| ReadError::InvalidTimestamp {
            date: date.into(),
            time: time.into(),
            reason: format!("time: {e}"),
        })?;
    Ok(parsed_date.and_time(parsed_time).and_utc())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The committed polar volume (`testdata/make_pvol_cold_batch.py`).
    pub(crate) const COLD_BATCH: &[u8] = include_bytes!("../../../testdata/pvol-cold-batch.h5");

    #[test]
    fn batch_continues_after_bad_sibling() {
        let bytes = Bytes::from_static(COLD_BATCH);
        let requests = [
            ("/dataset1/data1/data", 4, 8),
            ("/missing", 4, 8),
            ("/dataset2/data2/data", 4, 8),
        ];
        let mut results = Vec::new();
        visit_moments_pixels(&bytes, requests, |path, result| {
            results.push((path.to_owned(), result.is_ok()));
        })
        .unwrap();
        assert_eq!(
            results.iter().map(|(_, ok)| *ok).collect::<Vec<_>>(),
            vec![true, false, true]
        );
    }

    /// A sweep whose moments' dataspaces, and its `nrays` and `nbins`,
    /// all declare more cells than an ODIM grid may hold is refused when
    /// the volume is parsed, before any moment is decoded: the fixture with
    /// every 4 × 8 shape made 20 000 × 20 000.
    #[test]
    fn a_sweep_past_the_grid_caps_is_refused_at_parse() {
        use crate::reader::tests::{dims, replace_all};
        let mut bytes = COLD_BATCH.to_vec();
        // Every moment's dataspace: its size and maximum size.
        assert_eq!(
            replace_all(&mut bytes, &dims(4, 8), &dims(20_000, 20_000)),
            8
        );
        // Each sweep's `nrays` and `nbins`, `i64` attributes whose value
        // follows the name within the attribute message.
        for (name, old) in [(&b"nrays\0\0\0"[..], 4i64), (b"nbins\0\0\0", 8)] {
            let mut at = 0;
            let mut found = 0;
            while let Some(i) = bytes[at..].windows(name.len()).position(|w| w == name) {
                let message = at + i..at + i + 48;
                assert_eq!(
                    replace_all(
                        &mut bytes[message.clone()],
                        &old.to_le_bytes(),
                        &20_000i64.to_le_bytes()
                    ),
                    1
                );
                at = message.end;
                found += 1;
            }
            assert_eq!(found, 2);
        }
        match read_polar_volume(&Bytes::from(bytes)) {
            Err(ReadError::GridTooLarge(_)) => {}
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("parsed"),
        }
    }

    /// #1309: a moment's `cell_bytes`, read from its HDF5 type at parse
    /// time, is the size of a decoded cell: the decode of each moment of
    /// the fixture (`u8`) holds exactly rays × bins × it.
    #[test]
    fn cell_bytes_are_the_decoded_size_of_a_cell() {
        let bytes = Bytes::from_static(COLD_BATCH);
        let volume = read_polar_volume(&bytes).unwrap();
        let mut moments = 0;
        for sweep in &volume.sweeps {
            for moment in &sweep.moments {
                assert_eq!(moment.cell_bytes, 1, "{}", moment.dataset_path);
                let pixels =
                    read_moment_pixels(&bytes, &moment.dataset_path, sweep.nrays, sweep.nbins)
                        .unwrap();
                assert_eq!(
                    pixels.size_bytes(),
                    sweep.nrays * sweep.nbins * usize::from(moment.cell_bytes)
                );
                moments += 1;
            }
        }
        assert_eq!(moments, 4);
    }

    /// The canonical FMI `/what/source` string carries all three
    /// identifiers we care about, plus `WIGOS` and `RAD` tokens we
    /// deliberately ignore.
    #[test]
    fn parse_source_extracts_nod_plc_wmo() {
        let src = "WIGOS:0-246-0-101234,WMO:02954,RAD:FI44,PLC:Anjalankoski,NOD:fianj";
        let (nod, plc, wmo) = parse_source(src);
        assert_eq!(nod.as_deref(), Some("fianj"));
        assert_eq!(plc.as_deref(), Some("Anjalankoski"));
        assert_eq!(wmo.as_deref(), Some("02954"));
    }

    /// Tokens that are absent yield `None` rather than an empty string
    /// or an error.
    #[test]
    fn parse_source_missing_tokens_are_none() {
        let (nod, plc, wmo) = parse_source("RAD:FI44,PLC:Korpo");
        assert_eq!(nod, None);
        assert_eq!(plc.as_deref(), Some("Korpo"));
        assert_eq!(wmo, None);
    }

    /// An empty / absent source string yields all `None`.
    #[test]
    fn parse_source_empty_is_all_none() {
        let (nod, plc, wmo) = parse_source("");
        assert!(nod.is_none() && plc.is_none() && wmo.is_none());
    }

    /// HDF5 NUL-padding and stray whitespace around tokens and values
    /// must not leak into the parsed identifiers.
    #[test]
    fn parse_source_trims_padding_and_whitespace() {
        let (nod, plc, wmo) = parse_source(" NOD:fikor , WMO:02949 ,PLC:Korpo\0");
        assert_eq!(nod.as_deref(), Some("fikor"));
        assert_eq!(wmo.as_deref(), Some("02949"));
        assert_eq!(plc.as_deref(), Some("Korpo"));
    }

    /// A token with no `:` separator, or an empty value, is skipped
    /// without poisoning the rest of the parse.
    #[test]
    fn parse_source_skips_malformed_tokens() {
        let (nod, plc, wmo) = parse_source("garbage,NOD:,WMO:02954,PLC:Vimpeli");
        assert_eq!(nod, None, "empty NOD value must yield None");
        assert_eq!(wmo.as_deref(), Some("02954"));
        assert_eq!(plc.as_deref(), Some("Vimpeli"));
    }

    /// End-to-end read of the committed polar volume: the metadata a scan
    /// parses and every moment's array, each `n * 10 + m` for `/datasetN/dataM`.
    /// The real FMI, SMHI and DMI volumes are not committed: when present,
    /// `fixture_volumes_decode_identically_from_their_byte_ranges` decodes
    /// every moment of each.
    #[test]
    fn reads_the_committed_pvol_fixture() {
        use chrono::TimeZone;
        let bytes = Bytes::from_static(COLD_BATCH);
        let vol = read_polar_volume(&bytes).expect("parse the committed PVOL fixture");
        assert_eq!(vol.object, "PVOL");
        assert_eq!(
            vol.time,
            Utc.with_ymd_and_hms(2026, 9, 16, 12, 0, 0).unwrap()
        );
        assert_eq!(vol.site.nod.as_deref(), Some("test"));
        assert_eq!(
            (vol.site.plc.as_deref(), vol.site.wmo.as_deref()),
            (None, None)
        );
        assert_eq!(
            (vol.site.lon, vol.site.lat, vol.site.height),
            (24.5, 60.3, 100.0)
        );
        assert_eq!(vol.file_len, COLD_BATCH.len() as u64);
        let elangles: Vec<f64> = vol.sweeps.iter().map(|s| s.elangle).collect();
        assert_eq!(elangles, [0.5, 1.0]);
        for (n, sweep) in (1u8..).zip(&vol.sweeps) {
            assert_eq!(
                (
                    sweep.nrays,
                    sweep.nbins,
                    sweep.rscale,
                    sweep.rstart,
                    sweep.a1gate
                ),
                (4, 8, 1000.0, 0.0, 0)
            );
            let quantities: Vec<&str> = sweep.moments.iter().map(|m| m.quantity.as_str()).collect();
            assert_eq!(quantities, ["DBZH", "VRAD"]);
            for (m, moment) in (1u8..).zip(&sweep.moments) {
                let path = format!("/dataset{n}/data{m}/data");
                assert_eq!(moment.dataset_path, path);
                assert_eq!(
                    (moment.gain, moment.offset, moment.nodata, moment.undetect),
                    (0.5, -32.0, 255.0, 0.0)
                );
                let px = read_moment_pixels(&bytes, &path, sweep.nrays, sweep.nbins).unwrap();
                let RawPixels::U8(px) = px else {
                    panic!("{path}: u8 storage expected");
                };
                assert_eq!(px.dim(), (4, 8), "{path}");
                assert!(px.iter().all(|&v| v == n * 10 + m), "{path}: {px:?}");
            }
        }
    }

    /// The committed volume with `how` attributes and quality groups at each
    /// level (`testdata/make_pvol_how_quality.py`).
    pub(crate) const HOW_QUALITY: &[u8] = include_bytes!("../../../testdata/pvol-how-quality.h5");

    /// #653: the nearest level that carries an attribute decides, and what
    /// is absent or not a positive number is `None`, not a typical value.
    #[test]
    fn how_attributes_come_from_the_nearest_level_that_states_them() {
        let hows = |bytes: &'static [u8]| -> Vec<SweepHow> {
            let volume = read_polar_volume(&Bytes::from_static(bytes)).unwrap();
            volume.sweeps.iter().map(|s| s.how).collect()
        };
        let how = |beamwidth_h, beamwidth_v, nyquist| SweepHow {
            beamwidth_h,
            beamwidth_v,
            nyquist,
        };
        assert_eq!(
            hows(HOW_QUALITY),
            [
                // The root's `beamwidth` and its own `beamwV`.
                how(Some(1.1), Some(0.9), Some(24.0)),
                // The sweep's one `beamwidth` overrides the root's `beamwV`.
                how(Some(0.8), Some(0.8), Some(40.125)),
                // Its zeros say unknown, and override the root's values.
                how(None, Some(0.9), None),
            ]
        );
        for bytes in [COLD_BATCH, RSTART] {
            assert_eq!(hows(bytes), [SweepHow::default(); 2], "states nothing");
        }
    }

    /// #653: quality groups under a sweep and under a moment, each with
    /// what its producer wrote.
    #[test]
    fn quality_groups_name_their_task_and_quantity() {
        let volume = read_polar_volume(&Bytes::from_static(HOW_QUALITY)).unwrap();
        let group = |task: Option<&str>, quantity: Option<&str>| QualityGroup {
            task: task.map(String::from),
            quantity: quantity.map(String::from),
        };
        assert_eq!(
            volume.sweeps[0].quality,
            [
                group(Some("pl.imgw.quality.qi_total"), None),
                group(Some("se.smhi.detector.beamblockage"), None),
            ]
        );
        assert_eq!(
            volume.sweeps[0].moments[0].quality,
            [
                group(
                    Some("fi.fmi.rack.AnDRe.Detector.OverallQuality"),
                    Some("QIND")
                ),
                group(None, Some("CLASS")),
            ]
        );
        for sweep in &volume.sweeps[1..] {
            assert!(sweep.quality.is_empty() && sweep.moments[0].quality.is_empty());
        }
    }

    /// The committed V2_3 volume with `rstart` 0.0 and 1.5
    /// (`testdata/make_pvol_rstart.py`).
    const RSTART: &[u8] = include_bytes!("../../../testdata/pvol-rstart.h5");

    /// Each sweep's `rstart` in the [`RSTART`] volume with the one
    /// occurrence of `from` in the file replaced by `to`.
    fn rstarts_with(from: &[u8], to: &[u8]) -> Vec<f64> {
        let mut bytes = RSTART.to_vec();
        assert_eq!(crate::reader::tests::replace_all(&mut bytes, from, to), 1);
        let volume = read_polar_volume(&Bytes::from(bytes)).unwrap();
        volume.sweeps.iter().map(|s| s.rstart).collect()
    }

    /// `where/rstart` is in kilometres up to V2.3 and in metres from V2.4
    /// (Table 4 of each specification), and in kilometres in a file that
    /// names no known version. Zero is zero in all of them.
    #[test]
    fn rstart_unit_follows_the_file_version() {
        const V: &[u8] = b"ODIM_H5/V2_3";
        for km in [&b"ODIM_H5/V2_0"[..], b"ODIM_H5/V2_2", V, b"ODIM_H5/Vx_4"] {
            assert_eq!(rstarts_with(V, km), [0.0, 1500.0], "{km:?}");
        }
        for m in [b"ODIM_H5/V2_4", b"ODIM_H5/V3_0"] {
            assert_eq!(rstarts_with(V, m), [0.0, 1.5], "{m:?}");
        }
        // The attribute under another name: missing.
        assert_eq!(rstarts_with(b"Conventions", b"Xonventions"), [0.0, 1500.0]);
    }

    #[test]
    fn rstart_metres_parses_the_version() {
        for (conventions, scale) in [
            (Some("ODIM_H5/V2_3"), 1000.0),
            (Some("ODIM_H5/V2_4"), 1.0),
            (Some("ODIM_H5/V2_4\0"), 1.0),
            (Some("ODIM_H5/V2_4_1"), 1.0),
            (Some("ODIM_H5/V2_10"), 1.0),
            (Some("CF-1.7"), 1000.0),
            (Some(""), 1000.0),
            (None, 1000.0),
        ] {
            assert_eq!(rstart_metres(conventions), scale, "{conventions:?}");
        }
    }

    /// #1261: a file opened from shared bytes ([`BytesStorage`]) decodes as
    /// the copying `Hdf5File::from_bytes_with_options` open does, every
    /// moment of the committed volume and the chunked composite alike, and
    /// the reader is handed only what it reads: decoding the composite's one
    /// dataset from a 4 MiB file copies less than its 36 kB of HDF5.
    #[test]
    fn shared_bytes_decode_as_a_copy_and_copy_only_what_is_read() {
        use crate::layout::tests::{one_moment_volume, padded, same_pixels, COMP, COMP_DATA};
        let bytes = Bytes::from_static(COLD_BATCH);
        let open_copy = |bytes: &Bytes| {
            Hdf5File::from_bytes_with_options(bytes, crate::reader::open_options()).unwrap()
        };
        let copied = open_copy(&bytes);
        let vol = read_polar_volume(&bytes).unwrap();
        for sweep in &vol.sweeps {
            for moment in &sweep.moments {
                let path = moment.dataset_path.as_str();
                let shared = read_moment_pixels(&bytes, path, sweep.nrays, sweep.nbins).unwrap();
                let copy = read_moment_array(&copied, path, sweep.nrays, sweep.nbins).unwrap();
                assert!(same_pixels(&shared, &copy), "{path}");
            }
        }

        let bytes = padded(COMP, 4 << 20);
        let volume = one_moment_volume(&bytes, COMP_DATA);
        let (nrays, nbins) = (volume.sweeps[0].nrays, volume.sweeps[0].nbins);
        let copy = read_moment_array(&open_copy(&bytes), COMP_DATA, nrays, nbins).unwrap();
        let storage = BytesStorage::new(&bytes);
        let mut shared = None;
        visit_moments_pixels_in(storage.clone(), [(COMP_DATA, nrays, nbins)], |_, r| {
            shared = Some(r)
        })
        .unwrap();
        assert!(same_pixels(&shared.unwrap().unwrap(), &copy));
        let served = storage.served.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            served > 0 && served < COMP.len() as u64,
            "{served} of {} bytes handed to the reader",
            bytes.len()
        );
    }
}
