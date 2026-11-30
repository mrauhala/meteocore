//! Descriptors (FXY)

use std::fmt::Debug;
use std::io::Read;

use byteorder::{BigEndian, ReadBytesExt};

use crate::{
    Error,
    tables::{TableBEntry, TableDEntry, Tables},
};

/// Descriptor (FXY).
#[derive(Hash, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Descriptor {
    pub f: u8,
    pub x: u8,
    pub y: u8,
}

impl Descriptor {
    pub fn read<R: Read>(reader: &mut R) -> Result<Self, Error> {
        let val = reader.read_u16::<BigEndian>()?;
        Ok(Descriptor {
            f: (val >> 14) as u8,
            x: ((val >> 8) & 0x3f) as u8,
            y: (val & 0xff) as u8,
        })
    }
}

impl Debug for Descriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Descriptor {0:1}{1:02}{2:03}", self.f, self.x, self.y)
    }
}

impl Descriptor {
    pub fn xy(&self) -> XY {
        XY {
            x: self.x,
            y: self.y,
        }
    }
}

/// X and Y parts of a descriptor.
#[derive(Hash, Debug, Clone, Copy, Eq, PartialEq)]
pub struct XY {
    pub x: u8,
    pub y: u8,
}

/// A descriptor that has been resolved with table lookups.
#[derive(Debug)]
pub enum ResolvedDescriptor<'a> {
    Data(&'a TableBEntry),
    Replication {
        y: u8,
        delayed_bits: u8,
        descriptors: Vec<ResolvedDescriptor<'a>>,
    },
    Operator(XY),
    Sequence(&'a TableDEntry, Vec<ResolvedDescriptor<'a>>),
}

/// The most descriptors one message's description may resolve to: every
/// node of the expanded tree, that is each descriptor of section 3, each
/// element of a Table D sequence it names, and each replicated descriptor
/// once, since resolution does not repeat replications. The largest real
/// SYNOP message resolves to 226 and the largest WMO Table D sequence alone
/// to 256. It also keeps every sequence within the reader's `u16` cursor.
pub const MAX_RESOLVED_DESCRIPTORS: usize = 16_384;

/// The most replications and sequences that may enclose a descriptor.
/// Real SYNOP messages nest at most 5 deep and the deepest WMO Table D
/// sequence 9. Resolution recurses, and the reader stacks, once per level.
pub const MAX_NESTING_DEPTH: usize = 32;

const _: () = assert!(MAX_RESOLVED_DESCRIPTORS <= u16::MAX as usize);

/// What resolving one description has used so far.
#[derive(Default)]
struct Resolution {
    resolved: usize,
}

impl Resolution {
    fn count(&mut self) -> Result<(), Error> {
        self.resolved += 1;
        if self.resolved > MAX_RESOLVED_DESCRIPTORS {
            return Err(Error::NotSupported(format!(
                "Description resolves to more than {MAX_RESOLVED_DESCRIPTORS} descriptors"
            )));
        }
        Ok(())
    }
}

impl<'a> ResolvedDescriptor<'a> {
    pub fn from_descriptor(desc: &Descriptor, tables: &Tables) -> Result<Self, Error> {
        Self::resolve(desc, tables, &mut Resolution::default(), 0)
    }

    fn resolve(
        desc: &Descriptor,
        tables: &Tables,
        resolution: &mut Resolution,
        depth: usize,
    ) -> Result<Self, Error> {
        resolution.count()?;
        Ok(match desc.f {
            0 => {
                let Some(b) = tables.table_b.get(&desc.xy()) else {
                    return Err(Error::Table(format!(
                        "Table B entry not found for {desc:?}"
                    )));
                };
                ResolvedDescriptor::Data(b)
            }
            1 => unreachable!(),
            2 => ResolvedDescriptor::Operator(desc.xy()),
            3 => {
                let Some(d) = tables.table_d.get(&desc.xy()) else {
                    return Err(Error::Table(format!(
                        "Table D entry not found for {desc:?}"
                    )));
                };
                let resolved_elements = resolve_nested(tables, d.elements, resolution, depth + 1)?;
                ResolvedDescriptor::Sequence(d, resolved_elements)
            }
            _ => {
                return Err(Error::Table(format!("Invalid descriptor {desc:?}")));
            }
        })
    }
}

/// Resolve a message's description, bounded by [`MAX_RESOLVED_DESCRIPTORS`]
/// and [`MAX_NESTING_DEPTH`].
pub(crate) fn resolve_descriptors<'a>(
    tables: &Tables,
    descriptors: &'a [Descriptor],
) -> Result<Vec<ResolvedDescriptor<'a>>, Error> {
    resolve_nested(tables, descriptors, &mut Resolution::default(), 0)
}

/// `descriptors` enclosed by `depth` replications and sequences.
fn resolve_nested<'a>(
    tables: &Tables,
    descriptors: &'a [Descriptor],
    resolution: &mut Resolution,
    depth: usize,
) -> Result<Vec<ResolvedDescriptor<'a>>, Error> {
    if depth > MAX_NESTING_DEPTH {
        return Err(Error::NotSupported(format!(
            "Replications and sequences nest more than {MAX_NESTING_DEPTH} deep"
        )));
    }
    let mut resolved = vec![];
    let mut pos = 0;
    while pos < descriptors.len() {
        match &descriptors[pos] {
            &Descriptor { f: 1, x, y } => {
                let delayed_bits = match y {
                    // delayed replication when YYY = 0
                    0 => {
                        pos += 1;
                        match *descriptors.get(pos).ok_or_else(|| {
                            Error::Invalid("Missing delayed replication factor".into())
                        })? {
                            Descriptor { f: 0, x: 31, y: 0 } => 1,
                            Descriptor { f: 0, x: 31, y: 1 } => 8,
                            Descriptor { f: 0, x: 31, y: 2 } => 16,
                            Descriptor { f: 0, x: 31, y: 3 } => 8, // Note: JMA-local?
                            desc => {
                                return Err(Error::NotSupported(format!(
                                    "Unsupported delayed descriptor replication factor: {desc:?}",
                                )));
                            }
                        }
                    }
                    _ => 0,
                };
                pos += 1;
                if pos + x as usize > descriptors.len() {
                    return Err(Error::Invalid(
                        "Replication range out of bounds".to_string(),
                    ));
                }
                resolution.count()?;
                resolved.push(ResolvedDescriptor::Replication {
                    y,
                    descriptors: resolve_nested(
                        tables,
                        &descriptors[pos..pos + x as usize],
                        resolution,
                        depth + 1,
                    )?,
                    delayed_bits,
                });
                pos += x as usize;
            }
            desc => {
                resolved.push(ResolvedDescriptor::resolve(
                    desc, tables, resolution, depth,
                )?);
                pos += 1;
            }
        }
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_delayed_replication_is_an_error() {
        let tables = Tables::default();
        assert!(matches!(
            resolve_descriptors(&tables, &[Descriptor { f: 1, x: 1, y: 0 }]),
            Err(Error::Invalid(_))
        ));
    }

    const CANCEL_WIDTH: Descriptor = Descriptor { f: 2, x: 1, y: 0 };

    #[test]
    fn nesting_deeper_than_the_limit_is_refused() {
        let tables = Tables::default();
        // `levels` replications, each of every descriptor after it, around
        // an operator.
        let nested = |levels: usize| {
            let mut descriptors: Vec<_> = (0..levels)
                .map(|level| Descriptor {
                    f: 1,
                    x: (levels - level) as u8,
                    y: 1,
                })
                .collect();
            descriptors.push(CANCEL_WIDTH);
            descriptors
        };
        assert!(resolve_descriptors(&tables, &nested(MAX_NESTING_DEPTH)).is_ok());
        assert!(matches!(
            resolve_descriptors(&tables, &nested(MAX_NESTING_DEPTH + 1)),
            Err(Error::NotSupported(_))
        ));
    }

    fn resolved(descriptors: &[ResolvedDescriptor<'_>]) -> usize {
        descriptors
            .iter()
            .map(|d| {
                1 + match d {
                    ResolvedDescriptor::Replication { descriptors, .. }
                    | ResolvedDescriptor::Sequence(_, descriptors) => resolved(descriptors),
                    _ => 0,
                }
            })
            .sum()
    }

    #[test]
    fn descriptions_resolving_past_the_limit_are_refused() {
        let tables = Tables::default();
        let operators = |n: usize| vec![CANCEL_WIDTH; n];
        assert!(resolve_descriptors(&tables, &operators(MAX_RESOLVED_DESCRIPTORS)).is_ok());
        assert!(matches!(
            resolve_descriptors(&tables, &operators(MAX_RESOLVED_DESCRIPTORS + 1)),
            Err(Error::NotSupported(_))
        ));
        // A Table D sequence counts every descriptor it resolves to.
        let synop = Descriptor { f: 3, x: 7, y: 80 };
        let each = resolved(&resolve_descriptors(&tables, &[synop]).unwrap());
        let fits = MAX_RESOLVED_DESCRIPTORS / each;
        assert!(resolve_descriptors(&tables, &vec![synop; fits]).is_ok());
        assert!(matches!(
            resolve_descriptors(&tables, &vec![synop; fits + 1]),
            Err(Error::NotSupported(_))
        ));
    }
}
