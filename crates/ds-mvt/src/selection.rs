//! What a set of selected features is and costs, known before it is encoded.

use std::hash::{DefaultHasher, Hash, Hasher};

use ds_core::feature::{Feature, Geometry, PropertyValue};

/// Hash of everything a tile encodes of `features`, in their order: ids,
/// geometries and properties. Ids alone would not do: a storm cell keeps its
/// id from one time slice to the next while its outline moves.
///
/// For in-process cache keys only: its algorithm may change with the
/// toolchain, so it must never reach a client.
pub fn selection_hash(features: &[Feature]) -> u64 {
    let mut state = DefaultHasher::new();
    features.len().hash(&mut state);
    for feature in features {
        feature.id.hash(&mut state);
        hash_geometry(&feature.geometry, &mut state);
        // The map's order differs between two equal maps, so its entries
        // are hashed apart and summed.
        let mut entries = 0u64;
        for (key, value) in feature.properties.iter() {
            let mut entry = DefaultHasher::new();
            key.hash(&mut entry);
            hash_value(value, &mut entry);
            entries = entries.wrapping_add(entry.finish());
        }
        (feature.properties.len(), entries).hash(&mut state);
    }
    state.finish()
}

fn hash_geometry(geometry: &Geometry, state: &mut impl Hasher) {
    std::mem::discriminant(geometry).hash(state);
    match geometry {
        Geometry::Null => {}
        Geometry::Point { x, y } => (x.to_bits(), y.to_bits()).hash(state),
        Geometry::Polygon { exterior, holes } => hash_polygon(exterior, holes, state),
        Geometry::MultiPolygon { polygons } => {
            polygons.len().hash(state);
            for (exterior, holes) in polygons {
                hash_polygon(exterior, holes, state);
            }
        }
    }
}

fn hash_polygon(exterior: &[[f64; 2]], holes: &[Vec<[f64; 2]>], state: &mut impl Hasher) {
    holes.len().hash(state);
    for ring in std::iter::once(exterior).chain(holes.iter().map(Vec::as_slice)) {
        ring.len().hash(state);
        for [x, y] in ring {
            state.write_u64(x.to_bits());
            state.write_u64(y.to_bits());
        }
    }
}

fn hash_value(value: &PropertyValue, state: &mut impl Hasher) {
    std::mem::discriminant(value).hash(state);
    match value {
        PropertyValue::String(s) => s.hash(state),
        PropertyValue::Float(f) => f.to_bits().hash(state),
        PropertyValue::Integer(i) => i.hash(state),
        PropertyValue::Bool(b) => b.hash(state),
        PropertyValue::Null => {}
        PropertyValue::List(items) => {
            items.len().hash(state);
            items.iter().for_each(|item| hash_value(item, state));
        }
        PropertyValue::Object(fields) => {
            fields.len().hash(state);
            for (key, value) in fields {
                key.hash(state);
                hash_value(value, state);
            }
        }
    }
}

/// Bytes per vertex held for the whole encode: two `u32`s of mvt's geometry
/// in a buffer that grew by doubling, then its bytes in the untagged and in
/// the final tile.
const VERTEX: u64 = 24;
/// Bytes per vertex of the one ring being clipped: its projected copy, the
/// clip's input and its output, `f64` pairs in buffers that grow by doubling.
const RING_VERTEX: u64 = 112;
/// Bytes per feature: its record in mvt's layer and in the tag list, both in
/// vectors that grow by doubling, and its framing in the encoded bytes.
const FEATURE: u64 = 384;
/// Bytes per property when no other feature shares its value: its tag, its
/// entry in the value table's hash map and its framing in the encoded bytes.
const PROPERTY: u64 = 176;

/// Estimated bytes [`crate::encode_tile`] holds at its peak encoding
/// `features`, the encoded tile included, without the features themselves:
/// their geometries and properties are the engine's, shared. An upper bound
/// for features wholly inside the tile with no value in common;
/// `tests/encode_memory.rs` holds it to what an encode allocates.
pub fn encode_memory(features: &[Feature]) -> u64 {
    let mut bytes = 0;
    let mut longest_ring = 0;
    for feature in features {
        bytes += FEATURE;
        for ring in rings(&feature.geometry) {
            bytes += VERTEX * ring as u64;
            longest_ring = longest_ring.max(ring as u64);
        }
        for (key, value) in feature.properties.iter() {
            // Written to the value table and to the tile, from buffers that
            // grow by doubling.
            bytes += PROPERTY + 4 * (key.len() as u64 + text(value));
        }
    }
    bytes + RING_VERTEX * longest_ring
}

/// The vertex counts of a geometry's rings.
fn rings(geometry: &Geometry) -> Vec<usize> {
    fn polygon<'a>(
        exterior: &'a [[f64; 2]],
        holes: &'a [Vec<[f64; 2]>],
    ) -> impl Iterator<Item = usize> + 'a {
        std::iter::once(exterior.len()).chain(holes.iter().map(Vec::len))
    }
    match geometry {
        Geometry::Null => Vec::new(),
        Geometry::Point { .. } => vec![1],
        Geometry::Polygon { exterior, holes } => polygon(exterior, holes).collect(),
        Geometry::MultiPolygon { polygons } => polygons
            .iter()
            .flat_map(|(exterior, holes)| polygon(exterior, holes))
            .collect(),
    }
}

/// The text a value is in the tile. A list is joined into one string from
/// its items' own, which counts it twice more.
fn text(value: &PropertyValue) -> u64 {
    match value {
        PropertyValue::String(s) => s.len() as u64,
        PropertyValue::List(items) => items.iter().map(|item| 48 + 3 * text(item)).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn feature(id: &str, x: f64, properties: &[(&str, PropertyValue)]) -> Feature {
        Feature {
            id: id.into(),
            geometry: Arc::new(Geometry::Polygon {
                exterior: vec![[x, 0.0], [x + 1.0, 0.0], [x, 1.0], [x, 0.0]],
                holes: Vec::new(),
            }),
            properties: Arc::new(
                properties
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            ),
            related: Vec::new(),
        }
    }

    /// Equal features hash alike whatever their maps' order; a moved
    /// outline or a changed property under the same id does not.
    #[test]
    fn the_hash_is_of_what_the_tile_encodes() {
        let properties: Vec<(String, PropertyValue)> = (0..40)
            .map(|i| (format!("p{i}"), PropertyValue::Integer(i)))
            .collect();
        let of = |x, last| {
            let mut own: Vec<(&str, PropertyValue)> = properties
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect();
            own.push(("severity", PropertyValue::String(last)));
            selection_hash(&[feature("cell-1", x, &own)])
        };
        let base = of(1.0, "weak".into());
        assert_eq!(base, of(1.0, "weak".into()));
        assert_ne!(base, of(1.1, "weak".into()));
        assert_ne!(base, of(1.0, "severe".into()));
        assert_ne!(base, selection_hash(&[]));
        let (a, b) = (feature("a", 1.0, &[]), feature("b", 1.0, &[]));
        assert_ne!(
            selection_hash(&[a.clone(), b.clone()]),
            selection_hash(&[b, a])
        );
    }
}
