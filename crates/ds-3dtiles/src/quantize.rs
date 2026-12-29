//! Compact vertex attributes for the mesh encoders, as `KHR_mesh_quantization`
//! allows (#517): `POSITION` as normalized `SHORT`s with a node transform that
//! scales them back to metres, `NORMAL` as normalized `BYTE`s, and `u16` indices
//! where the vertex count permits. A vertex takes 12 bytes instead of 24.
//!
//! The extension is listed in `extensionsRequired`: a client that does not know
//! it must refuse the content, since core glTF has no `SHORT` positions.

use serde_json::{json, Value};

/// The extension name, for `extensionsUsed` and `extensionsRequired`.
pub(crate) const EXTENSION: &str = "KHR_mesh_quantization";

const COMPONENT_BYTE: u32 = 5120;
const COMPONENT_SHORT: u32 = 5122;
const COMPONENT_UNSIGNED_SHORT: u32 = 5123;
const COMPONENT_UNSIGNED_INT: u32 = 5125;
const TARGET_ARRAY_BUFFER: u32 = 34962;
const TARGET_ELEMENT_ARRAY_BUFFER: u32 = 34963;

/// A normalized `SHORT` spans −1..1 as −32767..32767.
const SHORT_MAX: f64 = 32_767.0;

/// Maps positions within a bounding box to normalized `SHORT`s and back.
///
/// One scale serves all three axes, half the box's longest side, so the node
/// transform turns no normal. A step is that scale / 32767: at most about 8 m for
/// a volume of 250 km radius, against range bins and height cells of hundreds of
/// metres.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PositionQuantizer {
    center: [f64; 3],
    scale: f64,
}

impl PositionQuantizer {
    /// A quantizer for positions within `min..=max`, both finite.
    pub(crate) fn new(min: [f32; 3], max: [f32; 3]) -> Self {
        let axis = |k: usize| (f64::from(min[k]), f64::from(max[k]));
        let center = [0, 1, 2].map(|k| (axis(k).0 + axis(k).1) / 2.0);
        let half = [0, 1, 2]
            .map(|k| (axis(k).1 - axis(k).0) / 2.0)
            .into_iter()
            .fold(0.0, f64::max);
        Self {
            center,
            // A single point has no extent, and a scale of 0 no inverse.
            scale: if half > 0.0 { half } else { 1.0 },
        }
    }

    pub(crate) fn quantize(&self, position: [f32; 3]) -> [i16; 3] {
        [0, 1, 2].map(|k| {
            let unit = (f64::from(position[k]) - self.center[k]) / self.scale;
            // The cast saturates, so rounding cannot wrap a corner of the box.
            (unit * SHORT_MAX).round() as i16
        })
    }

    /// The glTF node that draws mesh 0 at its true size and place.
    pub(crate) fn node(&self) -> Value {
        json!({ "mesh": 0, "translation": self.center, "scale": ([self.scale; 3]) })
    }
}

/// A unit normal as normalized `BYTE`s, within half a degree.
pub(crate) fn quantize_normal(normal: [f32; 3]) -> [i8; 3] {
    normal.map(|c| (c * 127.0).round() as i8)
}

/// The BIN chunk of a mesh `.glb` with its buffer views and accessors, whose
/// indices are what a primitive refers to. Every section starts on a multiple of
/// 4 bytes, and so does every vertex, as glTF requires.
#[derive(Default)]
pub(crate) struct MeshBuffer {
    pub(crate) bin: Vec<u8>,
    pub(crate) views: Vec<Value>,
    pub(crate) accessors: Vec<Value>,
}

impl MeshBuffer {
    fn push(
        &mut self,
        offset: usize,
        stride: Option<usize>,
        target: u32,
        accessor: Value,
    ) -> usize {
        let mut view = json!({
            "buffer": 0,
            "byteOffset": offset,
            "byteLength": self.bin.len() - offset,
            "target": target,
        });
        if let Some(stride) = stride {
            view["byteStride"] = json!(stride);
        }
        let mut accessor = accessor;
        accessor["bufferView"] = json!(self.views.len());
        self.views.push(view);
        self.accessors.push(accessor);
        self.accessors.len() - 1
    }

    /// Append a `POSITION` section; its bounds are in quantized units, as the
    /// extension requires.
    pub(crate) fn positions(&mut self, positions: &[[i16; 3]]) -> usize {
        let offset = self.bin.len();
        let (mut min, mut max) = ([i16::MAX; 3], [i16::MIN; 3]);
        for p in positions {
            for k in 0..3 {
                min[k] = min[k].min(p[k]);
                max[k] = max[k].max(p[k]);
                self.bin.extend_from_slice(&p[k].to_le_bytes());
            }
            self.bin.extend_from_slice(&[0; 2]);
        }
        let accessor = json!({
            "componentType": COMPONENT_SHORT, "normalized": true, "count": positions.len(),
            "type": "VEC3", "min": min, "max": max,
        });
        self.push(offset, Some(8), TARGET_ARRAY_BUFFER, accessor)
    }

    /// Append a `NORMAL` section.
    pub(crate) fn normals(&mut self, normals: impl ExactSizeIterator<Item = [i8; 3]>) -> usize {
        let offset = self.bin.len();
        let count = normals.len();
        for [x, y, z] in normals {
            self.bin.extend_from_slice(&[x as u8, y as u8, z as u8, 0]);
        }
        let accessor = json!({
            "componentType": COMPONENT_BYTE, "normalized": true, "count": count, "type": "VEC3",
        });
        self.push(offset, Some(4), TARGET_ARRAY_BUFFER, accessor)
    }

    /// Append a `COLOR_0` section of normalized `UNSIGNED_BYTE` RGBA.
    pub(crate) fn colors(&mut self, colors: &[[u8; 4]]) -> usize {
        let offset = self.bin.len();
        self.bin.extend_from_slice(colors.as_flattened());
        let accessor = json!({
            "componentType": 5121, "normalized": true, "count": colors.len(), "type": "VEC4",
        });
        self.push(offset, None, TARGET_ARRAY_BUFFER, accessor)
    }

    /// Append the triangle indices of a primitive with `vertex_count` vertices,
    /// as `u16` when every index fits. 65535 is no index: it restarts a strip.
    pub(crate) fn indices(&mut self, indices: &[u32], vertex_count: usize) -> usize {
        let offset = self.bin.len();
        let component = if vertex_count <= usize::from(u16::MAX) {
            for &i in indices {
                self.bin.extend_from_slice(&(i as u16).to_le_bytes());
            }
            COMPONENT_UNSIGNED_SHORT
        } else {
            for &i in indices {
                self.bin.extend_from_slice(&i.to_le_bytes());
            }
            COMPONENT_UNSIGNED_INT
        };
        let accessor = json!({
            "componentType": component, "count": indices.len(), "type": "SCALAR",
        });
        let index = self.push(offset, None, TARGET_ELEMENT_ARRAY_BUFFER, accessor);
        // After the view, whose length excludes the padding.
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
        index
    }
}

/// Decoding of the quantized sections, for the encoders' tests.
#[cfg(test)]
pub(crate) mod test_util {
    use super::*;

    fn section<'a>(json: &Value, bin: &'a [u8], accessor: usize) -> (&'a [u8], usize, usize) {
        let accessor = &json["accessors"][accessor];
        let view = &json["bufferViews"][accessor["bufferView"].as_u64().unwrap() as usize];
        let offset = view["byteOffset"].as_u64().unwrap() as usize;
        let length = view["byteLength"].as_u64().unwrap() as usize;
        assert_eq!(offset % 4, 0, "section is 4-aligned");
        (
            &bin[offset..offset + length],
            view["byteStride"].as_u64().unwrap_or(0) as usize,
            accessor["count"].as_u64().unwrap() as usize,
        )
    }

    /// The `POSITION`s of `accessor` in the glTF scene, metres from the antenna.
    pub(crate) fn positions(json: &Value, bin: &[u8], accessor: usize) -> Vec<[f64; 3]> {
        for list in ["extensionsUsed", "extensionsRequired"] {
            assert_eq!(json[list], json!([EXTENSION]));
        }
        assert_eq!(
            json["accessors"][accessor]["componentType"],
            COMPONENT_SHORT
        );
        assert_eq!(json["accessors"][accessor]["normalized"], true);
        let (bytes, stride, count) = section(json, bin, accessor);
        assert_eq!(bytes.len(), stride * count);
        let node = &json["nodes"][0];
        bytes
            .chunks_exact(stride)
            .map(|v| {
                [0, 1, 2].map(|k| {
                    let raw = i16::from_le_bytes([v[2 * k], v[2 * k + 1]]);
                    f64::from(raw) / SHORT_MAX * node["scale"][k].as_f64().unwrap()
                        + node["translation"][k].as_f64().unwrap()
                })
            })
            .collect()
    }

    /// The `NORMAL`s of `accessor`.
    pub(crate) fn normals(json: &Value, bin: &[u8], accessor: usize) -> Vec<[f64; 3]> {
        assert_eq!(json["accessors"][accessor]["componentType"], COMPONENT_BYTE);
        let (bytes, stride, count) = section(json, bin, accessor);
        assert_eq!(bytes.len(), stride * count);
        bytes
            .chunks_exact(stride)
            .map(|v| [0, 1, 2].map(|k| f64::from(v[k] as i8) / 127.0))
            .collect()
    }

    /// The indices of `accessor`, whatever their width.
    pub(crate) fn indices(json: &Value, bin: &[u8], accessor: usize) -> Vec<u32> {
        let (bytes, _, count) = section(json, bin, accessor);
        let indices: Vec<u32> =
            if json["accessors"][accessor]["componentType"] == COMPONENT_UNSIGNED_SHORT {
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u32::from(u16::from_le_bytes(*b)))
                    .collect()
            } else {
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32::from_le_bytes(*b))
                    .collect()
            };
        assert_eq!(indices.len(), count);
        indices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_come_back_within_half_a_step() {
        // A flat, off-centre box, as a volume 250 km around an antenna gives.
        let (min, max) = ([-250_000.0, -40.5, 1_000.0], [250_000.0, 9_000.0, 1_003.0]);
        let quantizer = PositionQuantizer::new(min, max);
        let points = [min, max, [0.0; 3], [123_456.7, 0.3, 1_002.9]];
        let node = quantizer.node();
        for p in points {
            let q = quantizer.quantize(p);
            for k in 0..3 {
                let back = f64::from(q[k]) / SHORT_MAX * node["scale"][k].as_f64().unwrap()
                    + node["translation"][k].as_f64().unwrap();
                let error = (back - f64::from(p[k])).abs();
                assert!(
                    p == [0.0; 3] || error <= 250_000.0 / SHORT_MAX / 2.0 + 1e-6,
                    "{error} m"
                );
            }
        }
        assert_eq!(quantizer.quantize(max)[0], 32_767);
        assert_eq!(quantizer.quantize(min)[0], -32_767);
    }

    #[test]
    fn a_single_point_keeps_its_place() {
        let p = [5.0, -7.0, 9.0];
        let quantizer = PositionQuantizer::new(p, p);
        assert_eq!(quantizer.quantize(p), [0; 3]);
        assert_eq!(quantizer.node()["translation"], json!([5.0, -7.0, 9.0]));
        assert_eq!(quantizer.node()["scale"], json!([1.0, 1.0, 1.0]));
    }

    #[test]
    fn indices_widen_past_65535_vertices() {
        for (vertices, component, bytes) in [
            (65_535, COMPONENT_UNSIGNED_SHORT, 8),
            (65_536, COMPONENT_UNSIGNED_INT, 12),
        ] {
            let mut buffer = MeshBuffer::default();
            let last = vertices as u32 - 1;
            buffer.indices(&[0, 1, last], vertices);
            assert_eq!(buffer.accessors[0]["componentType"], component);
            assert_eq!(buffer.bin.len(), bytes, "padded to 4 bytes");
            let json = json!({ "accessors": buffer.accessors, "bufferViews": buffer.views });
            assert_eq!(test_util::indices(&json, &buffer.bin, 0), [0, 1, last]);
        }
    }
}
