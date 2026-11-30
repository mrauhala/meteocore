//! Reader for the data section of BUFR files

use std::io::{Cursor, Read};

use bitstream_io::{BigEndian, BitRead, BitReader};

use crate::{
    Error, ResolvedDescriptor, Value, XY, resolve_descriptors,
    sections::{DataDescriptionSection, DataSectionHeader},
    tables::{TableBEntry, TableDEntry, Tables},
};

/// Every message's allowance of events and of decoded values on top of
/// what its data section earns, so a message with a short section 4 still
/// decodes. The largest real SYNOP message takes 456 events and 426 values.
pub const BASE_BUDGET: u64 = 1024;

/// Events [`DataReader::read_event`] may return per byte of section 4.
/// Replications and operators expand without reading data, so this keeps
/// the reader's work proportional to the message. Real SYNOP messages take
/// at most 1.31 events per byte; even 1-bit elements replicated one at a
/// time take about 24.
pub const EVENTS_PER_BYTE: u64 = 64;

/// Decoded values per byte of section 4. A compressed element yields one
/// value per subset from a few bits, so this keeps the values a message
/// decodes to, and whatever a caller builds from them, proportional to the
/// message. A string counts one value per eight bytes. Real SYNOP messages
/// decode to at most 0.93 values per byte; uncompressed data reaches 8 only
/// with 1-bit elements, and a compressed bulletin of mostly constant columns
/// an estimated 20. A caller bounds what a whole payload may decode to.
pub const VALUES_PER_BYTE: u64 = 64;

/// The most bits the open associated fields (`204YYY`) may add up to: the
/// widest field the reader reads in front of an element. Real messages
/// open one field of at most 18 bits.
pub const MAX_ASSOCIATED_FIELD_BITS: u32 = 64;

/// The most element references one subset may redefine with `203YYY`. A
/// redefinition of an element replaces its earlier one, so this bounds the
/// list every numeric element looks its reference up in. The real message
/// using 203 redefines 2.
pub const MAX_REDEFINED_REFERENCES: usize = 64;

/// The budgets of one message's data section: so many events and decoded
/// values per byte of the section, plus a base. [`Default`] is
/// [`BASE_BUDGET`], [`EVENTS_PER_BYTE`] and [`VALUES_PER_BYTE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub base: u64,
    pub events_per_byte: u64,
    pub values_per_byte: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            base: BASE_BUDGET,
            events_per_byte: EVENTS_PER_BYTE,
            values_per_byte: VALUES_PER_BYTE,
        }
    }
}

/// One budget of a message: what it allows and what has been used.
struct Allowance {
    limit: u64,
    used: u64,
}

impl Allowance {
    fn new(base: u64, per_byte: u64, bytes: u64) -> Self {
        Self {
            limit: base.saturating_add(per_byte.saturating_mul(bytes)),
            used: 0,
        }
    }

    fn take(&mut self, n: u64) -> bool {
        if n > self.limit - self.used {
            return false;
        }
        self.used += n;
        true
    }
}

/// The values a string of `bytes` bytes counts as: one per eight bytes.
fn string_values(bytes: u32) -> u64 {
    u64::from(bytes.div_ceil(8).max(1))
}

/// A reader for parsing BUFR data sections.
pub struct DataReader<'a, R: Read> {
    data_spec: &'a DataSpec<'a>,
    current_subset_index: u16,
    /// The underlying reader, past section 4.
    inner: R,
    /// Section 4, read whole: its budgets are earned by the bytes that are
    /// there, not by the length its header states.
    reader: BitReader<Cursor<Vec<u8>>, BigEndian>,
    data_bytes: u64,
    events: Allowance,
    values: Allowance,
    /// Stack for parsing nested data
    stack: smallvec::SmallVec<[StackEntry<'a>; 8]>,
    /// Current offset set by the "Change data width" operator
    width_offset: i8,
    /// Current offset set by the "Change scale" operator
    scale_offset: i8,
    character_width: Option<u32>,
    /// Widths pushed by "Add associated field" (`204YYY`); nested operators
    /// add up and `204000` cancels the most recent one.
    associated_widths: smallvec::SmallVec<[u8; 2]>,
    /// `203YYY` (YYY in 1..=254) is open: each following element descriptor
    /// reads a YYY-bit new reference value until `203255`.
    reference_definition_width: Option<u8>,
    /// Reference values redefined by `203YYY`, until `203000` cancels them:
    /// one per element, at most [`MAX_REDEFINED_REFERENCES`].
    new_references: smallvec::SmallVec<[(XY, i32); 4]>,
}

/// Data specification for reading BUFR data section.
#[derive(Debug)]
pub struct DataSpec<'a> {
    /// The number of subsets in the data section
    pub number_of_subsets: u16,
    /// Indicates if the data is stored in "compressed" format (column oriented) or not
    pub is_compressed: bool,
    /// The sequence of descriptors stored in the header
    pub root_descriptors: Vec<ResolvedDescriptor<'a>>,
}

impl<'a> DataSpec<'a> {
    pub fn from_data_description(
        dds: &'a DataDescriptionSection,
        tables: &'a Tables,
    ) -> Result<Self, Error> {
        Ok(Self {
            number_of_subsets: dds.number_of_subsets,
            is_compressed: dds.flags.is_compressed,
            root_descriptors: resolve_descriptors(tables, &dds.descriptors)?,
        })
    }
}

impl<'a, R: Read> DataReader<'a, R> {
    pub fn new(reader: R, spec: &'a DataSpec<'a>) -> Result<DataReader<'a, R>, Error> {
        Self::with_limits(reader, spec, Limits::default())
    }

    /// [`Self::new`] with other budgets than the default [`Limits`].
    pub fn with_limits(
        mut reader: R,
        spec: &'a DataSpec<'a>,
        limits: Limits,
    ) -> Result<DataReader<'a, R>, Error> {
        let data_section_header = DataSectionHeader::read(&mut reader)?;
        let data_length = data_section_header
            .section_length
            .checked_sub(4)
            .ok_or_else(|| Error::Invalid("Data section is shorter than its header".into()))?;
        // A short section is read as far as it goes; reading past its end
        // fails as before.
        let mut data = Vec::new();
        reader
            .by_ref()
            .take(u64::from(data_length))
            .read_to_end(&mut data)?;
        let data_bytes = data.len() as u64;
        Ok(DataReader {
            data_spec: spec,
            current_subset_index: 0,
            inner: reader,
            reader: BitReader::endian(Cursor::new(data), BigEndian),
            data_bytes,
            events: Allowance::new(limits.base, limits.events_per_byte, data_bytes),
            values: Allowance::new(limits.base, limits.values_per_byte, data_bytes),
            stack: smallvec::SmallVec::new(),
            scale_offset: 0,
            width_offset: 0,
            character_width: None,
            associated_widths: smallvec::SmallVec::new(),
            reference_definition_width: None,
            new_references: smallvec::SmallVec::new(),
        })
    }

    /// Unwraps this `DataReader`, returning the underlying reader.
    pub fn into_inner(self) -> R {
        self.inner
    }

    fn count_event(&mut self) -> Result<(), Error> {
        if self.events.take(1) {
            return Ok(());
        }
        Err(Error::NotSupported(format!(
            "Data section of {} bytes expands to more than {} events",
            self.data_bytes, self.events.limit
        )))
    }

    /// Count `n` values against the budget before they are built.
    fn count_values(&mut self, n: u64) -> Result<(), Error> {
        if self.values.take(n) {
            return Ok(());
        }
        Err(Error::NotSupported(format!(
            "Data section of {} bytes decodes to more than {} values",
            self.data_bytes, self.values.limit
        )))
    }
}

struct StackEntry<'a> {
    ty: StackEntryType,
    descriptors: &'a [ResolvedDescriptor<'a>],
    next: u16,
}

enum StackEntryType {
    Sequence,
    Replication { remaining: u16, in_item: bool },
}

impl<'a> StackEntry<'a> {
    fn new_sequence(descriptors: &'a [ResolvedDescriptor<'a>]) -> Self {
        Self {
            ty: StackEntryType::Sequence,
            descriptors,
            next: 0,
        }
    }

    fn new_replication(descriptors: &'a [ResolvedDescriptor<'a>], count: u16) -> Self {
        Self {
            ty: StackEntryType::Replication {
                remaining: count,
                in_item: false,
            },
            descriptors,
            next: descriptors.len() as u16,
        }
    }
}

pub(crate) fn three_bytes_to_u32(bytes: [u8; 3]) -> u32 {
    (bytes[0] as u32) << 16 | (bytes[1] as u32) << 8 | (bytes[2] as u32)
}

fn all_ones(bits: u32) -> u64 {
    if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

/// Event emitted by [`DataReader`].
#[derive(Debug)]
pub enum DataEvent {
    SubsetStart(u16),
    SubsetEnd,
    CompressedStart,
    ReplicationStart {
        idx: u16,
        count: u16,
    },
    ReplicationItemStart,
    ReplicationItemEnd,
    ReplicationEnd,
    SequenceStart {
        idx: u16,
        xy: XY,
    },
    SequenceEnd,
    OperatorHandled {
        idx: u16,
        x: u8,
        value: i32,
    },
    Data {
        idx: u16,
        xy: XY,
        value: Value,
    },
    CompressedData {
        idx: u16,
        xy: XY,
        values: Vec<Value>,
    },
    Eof,
}

impl<'a, R: Read> DataReader<'a, R> {
    /// Reads the next data event. Every call counts against the message's
    /// event budget, and the values an event carries against its value
    /// budget (see [`Limits`]); past either it is an error.
    pub fn read_event(&mut self) -> Result<DataEvent, Error> {
        self.count_event()?;
        if self.stack.is_empty() {
            if self.data_spec.is_compressed {
                if self.current_subset_index > 0 {
                    return Ok(DataEvent::Eof);
                }
            } else if self.current_subset_index == self.data_spec.number_of_subsets {
                return Ok(DataEvent::Eof);
            }

            self.width_offset = 0;
            self.scale_offset = 0;
            self.character_width = None;
            self.associated_widths.clear();
            self.reference_definition_width = None;
            self.new_references.clear();
            self.stack
                .push(StackEntry::new_sequence(&self.data_spec.root_descriptors));
            let subset_idx = self.current_subset_index;
            self.current_subset_index += 1;
            if self.data_spec.is_compressed {
                return Ok(DataEvent::CompressedStart);
            } else {
                return Ok(DataEvent::SubsetStart(subset_idx));
            }
        }
        self.process_next_descriptor()
    }

    fn process_next_descriptor(&mut self) -> Result<DataEvent, Error> {
        let top = self.stack.last_mut().expect("Stack should not be empty");
        if let StackEntryType::Replication { remaining, in_item } = &mut top.ty
            && top.next as usize >= top.descriptors.len()
        {
            if *in_item {
                *in_item = false;
                return Ok(DataEvent::ReplicationItemEnd);
            }
            if *remaining > 0 {
                *remaining -= 1;
                top.next = 0;
                *in_item = true;
                return Ok(DataEvent::ReplicationItemStart);
            } else {
                self.stack.pop();
                return Ok(DataEvent::ReplicationEnd);
            }
        };

        if top.next as usize >= top.descriptors.len() {
            self.stack.pop();
            return match (self.stack.last(), self.data_spec.is_compressed) {
                (Some(_), _) => Ok(DataEvent::SequenceEnd),
                (None, true) => Ok(DataEvent::Eof),
                (None, false) => Ok(DataEvent::SubsetEnd),
            };
        }

        let descriptors = &top.descriptors;
        let current_desc = &descriptors[top.next as usize];
        let idx = top.next;
        top.next += 1;
        match current_desc {
            ResolvedDescriptor::Data(b) => self.handle_data_descriptor(idx, b),
            ResolvedDescriptor::Replication {
                y,
                descriptors,
                delayed_bits,
            } => self.handle_replication_descriptor(idx, *y, descriptors, *delayed_bits),
            ResolvedDescriptor::Operator(xy) => self.handle_operator_descriptor(idx, *xy),
            ResolvedDescriptor::Sequence(d, elements) => {
                self.handle_sequence_descriptor(idx, d, elements)
            }
        }
    }

    // f = 0
    fn handle_data_descriptor(&mut self, idx: u16, b: &TableBEntry) -> Result<DataEvent, Error> {
        // Between `203YYY` and `203255` an element defines a reference value.
        if let Some(width) = self.reference_definition_width {
            return self.define_reference(idx, b, width);
        }
        // An associated field precedes every element except class 31 (the
        // `031021` significance right after `204YYY` included).
        if b.xy.x != 31 && !self.associated_widths.is_empty() {
            self.skip_associated_field()?;
        }
        if b.unit == "CCITT IA5" {
            let width = self.character_width.unwrap_or(u32::from(b.bits));
            if !width.is_multiple_of(8) {
                return Err(Error::Invalid(
                    "Character width is not a whole number of bytes".into(),
                ));
            }
            let reference = self.read_string((width / 8) as usize)?;
            if self.data_spec.is_compressed {
                // The six-bit field is a BYTE count for strings, not a numeric
                // increment width. Zero repeats the reference for every subset.
                let bytes = self.reader.read::<6, u8>()?;
                let each = if bytes == 0 {
                    width / 8
                } else {
                    u32::from(bytes)
                };
                self.count_values(
                    u64::from(self.data_spec.number_of_subsets) * string_values(each),
                )?;
                let values = if bytes == 0 {
                    vec![reference; usize::from(self.data_spec.number_of_subsets)]
                } else {
                    (0..self.data_spec.number_of_subsets)
                        .map(|_| self.read_string(usize::from(bytes)))
                        .collect::<Result<Vec<_>, _>>()?
                };
                return Ok(DataEvent::CompressedData {
                    idx,
                    xy: b.xy,
                    values,
                });
            }
            self.count_values(string_values(width / 8))?;
            return Ok(DataEvent::Data {
                idx,
                xy: b.xy,
                value: reference,
            });
        }
        // Width/scale operators do not apply to character, code or flag tables.
        let adjusted = !matches!(b.unit, "Code table" | "Flag table");
        let bit_width = i32::from(b.bits)
            + if adjusted {
                i32::from(self.width_offset)
            } else {
                0
            };
        if !(1..=64).contains(&bit_width) {
            return Err(Error::NotSupported(format!(
                "Numeric bit width {bit_width} is outside 1..=64"
            )));
        }
        let bit_width = bit_width as u32;
        let scale = i16::from(b.scale)
            + if adjusted {
                i16::from(self.scale_offset)
            } else {
                0
            };
        let reference_value = self
            .new_references
            .iter()
            .find(|(xy, _)| *xy == b.xy)
            .map_or(b.reference_value, |&(_, r)| r);
        let value = |raw: u128| {
            let mantissa = raw as i128 + i128::from(reference_value);
            if scale == 0 {
                Value::Integer(mantissa)
            } else {
                Value::Decimal(mantissa, -scale)
            }
        };
        let reference: u64 = self.reader.read_var(bit_width)?;
        if self.data_spec.is_compressed {
            let increment_width = self.reader.read::<6, u8>()?;
            self.count_values(u64::from(self.data_spec.number_of_subsets))?;
            let values = if increment_width == 0 {
                let v = if reference == all_ones(bit_width) {
                    Value::Missing
                } else {
                    value(u128::from(reference))
                };
                vec![v; usize::from(self.data_spec.number_of_subsets)]
            } else {
                (0..self.data_spec.number_of_subsets)
                    .map(|_| {
                        let inc: u64 = self.reader.read_var(u32::from(increment_width))?;
                        // Missing is encoded in the increment's width, not by
                        // comparing reference+increment against the element width.
                        Ok(if inc == all_ones(u32::from(increment_width)) {
                            Value::Missing
                        } else {
                            value(u128::from(reference) + u128::from(inc))
                        })
                    })
                    .collect::<Result<Vec<_>, std::io::Error>>()?
            };
            Ok(DataEvent::CompressedData {
                idx,
                xy: b.xy,
                values,
            })
        } else {
            self.count_values(1)?;
            let value = if reference == all_ones(bit_width) {
                Value::Missing
            } else {
                value(u128::from(reference))
            };
            Ok(DataEvent::Data {
                idx,
                xy: b.xy,
                value,
            })
        }
    }

    /// Inside `203YYY` … `203255` an element descriptor carries no data: it
    /// reads a YYY-bit new reference value for that element, negative when
    /// the leftmost bit is set (sign and magnitude, not two's complement).
    fn define_reference(
        &mut self,
        idx: u16,
        b: &TableBEntry,
        width: u8,
    ) -> Result<DataEvent, Error> {
        if self.data_spec.is_compressed {
            return Err(Error::NotSupported(
                "Operator 203 (change reference values) in compressed data".into(),
            ));
        }
        if width > 32 || matches!(b.unit, "CCITT IA5" | "Code table" | "Flag table") {
            return Err(Error::NotSupported(format!(
                "Operator 203 with a {width}-bit reference for a {} element",
                b.unit
            )));
        }
        let raw: u64 = self.reader.read_var(u32::from(width))?;
        let sign = 1u64 << (width - 1);
        let magnitude = (raw & (sign - 1)) as i64;
        let reference = if raw & sign != 0 {
            -magnitude
        } else {
            magnitude
        };
        let reference = i32::try_from(reference)
            .map_err(|_| Error::Invalid("Redefined reference value out of range".into()))?;
        // A later definition of the same element replaces the earlier one.
        let defined = self.new_references.iter().position(|(xy, _)| *xy == b.xy);
        match defined {
            Some(i) => self.new_references[i].1 = reference,
            None if self.new_references.len() >= MAX_REDEFINED_REFERENCES => {
                return Err(Error::NotSupported(format!(
                    "More than {MAX_REDEFINED_REFERENCES} reference values redefined"
                )));
            }
            None => self.new_references.push((b.xy, reference)),
        }
        Ok(DataEvent::OperatorHandled {
            idx,
            x: 3,
            value: reference,
        })
    }

    /// Consume the associated field (`204YYY`) in front of an element. Its
    /// value (typically a quality flag whose meaning `031021` gives) is not
    /// surfaced; reading it keeps the following element aligned. In
    /// compressed data it is compressed like a numeric element.
    fn skip_associated_field(&mut self) -> Result<(), Error> {
        let width: u32 = self.associated_widths.iter().map(|&w| u32::from(w)).sum();
        if width > MAX_ASSOCIATED_FIELD_BITS {
            return Err(Error::NotSupported(format!(
                "Associated field width {width} exceeds {MAX_ASSOCIATED_FIELD_BITS} bits"
            )));
        }
        let _reference: u64 = self.reader.read_var(width)?;
        if self.data_spec.is_compressed {
            let increment_width = self.reader.read::<6, u8>()?;
            if increment_width > 0 {
                for _ in 0..self.data_spec.number_of_subsets {
                    let _inc: u64 = self.reader.read_var(u32::from(increment_width))?;
                }
            }
        }
        Ok(())
    }

    fn read_string(&mut self, bytes: usize) -> Result<Value, Error> {
        let bytes = self.reader.read_to_vec(bytes)?;
        // Missing is all bits set. Some producers set only the bytes before
        // a NUL padding (kz-kazhydromet station names); ecCodes reads the
        // field as a C string and reports those missing too.
        let content = bytes.split(|&b| b == 0).next().unwrap_or_default();
        if bytes.iter().all(|&b| b == 0xff)
            || (!content.is_empty() && content.iter().all(|&b| b == 0xff))
        {
            return Ok(Value::Missing);
        }
        // CCITT IA5 is 7-bit ASCII, yet producers put national characters
        // in station names in unknown 8-bit encodings (cl-meteochile). One
        // such byte must not fail the whole message: it becomes U+FFFD.
        Ok(Value::String(match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }))
    }

    // f = 1
    fn handle_replication_descriptor(
        &mut self,
        idx: u16,
        y: u8,
        elements: &'a [ResolvedDescriptor<'_>],
        delayed_bits: u8,
    ) -> Result<DataEvent, Error> {
        let count = match y {
            0 => self.read_delayed_factor(u32::from(delayed_bits))?,
            _ => y as u16,
        };
        self.stack
            .push(StackEntry::new_replication(elements, count));
        Ok(DataEvent::ReplicationStart { idx, count })
    }

    /// The delayed replication factor (`031000`/`031001`/`031002`). In
    /// compressed data it is compressed like any element: the value, then
    /// a six-bit increment width, then one increment per subset. Every
    /// subset shares one replication structure, so the increments must
    /// all be zero (ecCodes rejects a non-constant factor the same way).
    fn read_delayed_factor(&mut self, bits: u32) -> Result<u16, Error> {
        let count = self.reader.read_var::<u16>(bits)?;
        if self.data_spec.is_compressed {
            let increment_width = self.reader.read::<6, u8>()?;
            if increment_width > 0 {
                for _ in 0..self.data_spec.number_of_subsets {
                    let inc: u64 = self.reader.read_var(u32::from(increment_width))?;
                    if inc != 0 {
                        return Err(Error::NotSupported(
                            "Compressed delayed replication factor differs between subsets".into(),
                        ));
                    }
                }
            }
        }
        Ok(count)
    }

    // f = 2
    fn handle_operator_descriptor(&mut self, idx: u16, xy: XY) -> Result<DataEvent, Error> {
        match (xy.x, xy.y) {
            // Change data width
            (1, 0) => self.width_offset = 0,
            (1, y) => self.width_offset = ((y as i16) - 128) as i8,
            // Change scale
            (2, 0) => self.scale_offset = 0,
            (2, y) => self.scale_offset = ((y as i16) - 128) as i8,
            // Change reference values: 203YYY opens a definition list,
            // 203255 closes it, 203000 cancels every redefinition.
            (3, 0) => {
                self.reference_definition_width = None;
                self.new_references.clear();
            }
            (3, 255) => self.reference_definition_width = None,
            (3, y) => self.reference_definition_width = Some(y),
            // Add associated field; zero cancels the most recent one. The
            // open fields add up, so their sum is bounded where they open.
            (4, 0) => {
                self.associated_widths.pop();
            }
            (4, y) => {
                let open: u32 = self.associated_widths.iter().map(|&w| u32::from(w)).sum();
                let width = open + u32::from(y);
                if width > MAX_ASSOCIATED_FIELD_BITS {
                    return Err(Error::NotSupported(format!(
                        "Associated field width {width} exceeds {MAX_ASSOCIATED_FIELD_BITS} bits"
                    )));
                }
                self.associated_widths.push(y);
            }
            // All local descriptors must already have resolved Table B entries.
            // Their widths come from those entries; 206 does not let this reader
            // skip unknown local descriptors (resolution rejects those first).
            (6, _) => {}
            // Change CCITT IA5 field width, in characters; zero cancels.
            (8, 0) => self.character_width = None,
            (8, y) => self.character_width = Some(u32::from(y) * 8),
            // Not supported
            _ => {
                return Err(Error::NotSupported(format!(
                    "Operator descriptor 2{:02}{:03} not supported",
                    xy.x, xy.y
                )));
            }
        }
        Ok(DataEvent::OperatorHandled {
            idx,
            x: xy.x,
            value: xy.y as i32,
        })
    }

    // f = 3
    fn handle_sequence_descriptor(
        &mut self,
        idx: u16,
        d: &TableDEntry,
        elements: &'a [ResolvedDescriptor<'_>],
    ) -> Result<DataEvent, Error> {
        self.stack.push(StackEntry::new_sequence(elements));
        Ok(DataEvent::SequenceStart { idx, xy: d.xy })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_value_fmt() {
        assert_eq!(format!("{:?}", Value::Missing), "Missing");
        assert_eq!(format!("{:?}", Value::Decimal(1234, -2)), "12.34");
        assert_eq!(format!("{:?}", Value::Decimal(1234, 2)), "123400");
        assert_eq!(format!("{:?}", Value::Integer(42)), "42");
        assert_eq!(
            format!("{:?}", Value::String("Hello".to_string())),
            "\"Hello\""
        );
    }
}

#[cfg(test)]
mod format_regressions {
    use super::*;
    use bitstream_io::{BitWrite, BitWriter};

    const NUM: TableBEntry = TableBEntry {
        xy: XY { x: 10, y: 4 },
        class_name: "test",
        element_name: "number",
        unit: "Pa",
        scale: 0,
        reference_value: -10,
        bits: 64,
    };
    const STRING: TableBEntry = TableBEntry {
        xy: XY { x: 1, y: 15 },
        class_name: "test",
        element_name: "string",
        unit: "CCITT IA5",
        scale: 0,
        reference_value: 0,
        bits: 8,
    };
    const CODE: TableBEntry = TableBEntry {
        unit: "Code table",
        bits: 8,
        reference_value: 0,
        ..NUM
    };
    const FLAG: TableBEntry = TableBEntry {
        unit: "Flag table",
        ..CODE
    };

    fn section(write: impl FnOnce(&mut BitWriter<Vec<u8>, BigEndian>)) -> Vec<u8> {
        let mut writer = BitWriter::endian(Vec::new(), BigEndian);
        write(&mut writer);
        writer.byte_align().unwrap();
        let payload = writer.into_writer();
        let len = u32::try_from(payload.len() + 4).unwrap().to_be_bytes();
        let mut bytes = vec![len[1], len[2], len[3], 0];
        bytes.extend(payload);
        bytes
    }

    fn values(bytes: &[u8], spec: &DataSpec<'_>) -> Result<Vec<Vec<Value>>, Error> {
        values_with(bytes, spec, Limits::default())
    }

    fn values_with(
        bytes: &[u8],
        spec: &DataSpec<'_>,
        limits: Limits,
    ) -> Result<Vec<Vec<Value>>, Error> {
        let mut reader = DataReader::with_limits(bytes, spec, limits)?;
        let mut out = Vec::new();
        loop {
            match reader.read_event()? {
                DataEvent::Data { value, .. } => out.push(vec![value]),
                DataEvent::CompressedData { values, .. } => out.push(values),
                DataEvent::Eof => return Ok(out),
                _ => {}
            }
        }
    }

    #[test]
    fn local_width_operator_requires_a_known_table_entry() {
        use crate::Descriptor;

        const LOCAL: TableBEntry = TableBEntry {
            xy: XY { x: 4, y: 214 },
            bits: 5,
            reference_value: 0,
            ..NUM
        };
        let descriptors = [
            Descriptor { f: 2, x: 6, y: 5 },
            Descriptor { f: 0, x: 4, y: 214 },
            Descriptor { f: 0, x: 10, y: 4 },
        ];
        let mut tables = Tables::default();
        tables.table_b.remove(&LOCAL.xy);
        assert!(matches!(
            resolve_descriptors(&tables, &descriptors),
            Err(Error::Table(_))
        ));
        tables.table_b.insert(LOCAL.xy, &LOCAL);
        tables.table_b.insert(NUM.xy, &NUM);
        let spec = DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: resolve_descriptors(&tables, &descriptors).unwrap(),
        };
        let bytes = section(|w| {
            w.write::<5, u8>(17).unwrap();
            w.write::<64, u64>(42).unwrap();
        });
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            vec![vec![Value::Integer(17)], vec![Value::Integer(32)]]
        );
    }

    #[test]
    fn full_u64_values_missing_and_wide_compressed_increments() {
        let mut spec = DataSpec {
            number_of_subsets: 2,
            is_compressed: false,
            root_descriptors: vec![ResolvedDescriptor::Data(&NUM)],
        };
        let bytes = section(|w| {
            w.write::<64, u64>(u64::MAX - 1).unwrap();
            w.write::<64, u64>(u64::MAX).unwrap();
        });
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            vec![
                vec![Value::Integer(i128::from(u64::MAX) - 11)],
                vec![Value::Missing]
            ]
        );
        spec.is_compressed = true;
        let bytes = section(|w| {
            w.write::<64, u64>(u64::MAX - 100).unwrap();
            w.write::<6, u8>(40).unwrap();
            w.write::<40, u64>(1 << 35).unwrap();
            w.write::<40, u64>((1 << 40) - 1).unwrap();
        });
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            vec![vec![
                Value::Integer(i128::from(u64::MAX) - 110 + (1i128 << 35)),
                Value::Missing
            ]]
        );
    }

    #[test]
    fn operator_width_cancellation_and_code_flag_exclusions() {
        let spec = DataSpec {
            number_of_subsets: 2,
            is_compressed: false,
            root_descriptors: vec![
                ResolvedDescriptor::Data(&STRING),
                ResolvedDescriptor::Operator(XY { x: 8, y: 3 }),
                ResolvedDescriptor::Data(&STRING),
                ResolvedDescriptor::Operator(XY { x: 8, y: 0 }),
                ResolvedDescriptor::Data(&STRING),
                ResolvedDescriptor::Operator(XY { x: 1, y: 160 }),
                ResolvedDescriptor::Operator(XY { x: 2, y: 130 }),
                ResolvedDescriptor::Data(&CODE),
                ResolvedDescriptor::Data(&FLAG),
                // No cancellation: state must reset for the next subset.
                ResolvedDescriptor::Operator(XY { x: 8, y: 7 }),
            ],
        };
        let bytes = section(|w| {
            for _ in 0..2 {
                w.write_bytes(b"AABCZ").unwrap();
                w.write::<8, u8>(7).unwrap();
                w.write::<8, u8>(8).unwrap();
            }
        });
        let row = vec![
            vec![Value::String("A".into())],
            vec![Value::String("ABC".into())],
            vec![Value::String("Z".into())],
            vec![Value::Integer(7)],
            vec![Value::Integer(8)],
        ];
        assert_eq!(values(&bytes, &spec).unwrap(), [row.clone(), row].concat());
    }

    #[test]
    fn compressed_missing_strings_consume_bytes_and_preserve_alignment() {
        let spec = DataSpec {
            number_of_subsets: 2,
            is_compressed: true,
            root_descriptors: vec![
                ResolvedDescriptor::Data(&STRING),
                ResolvedDescriptor::Data(&CODE),
            ],
        };
        for constant in [false, true] {
            let bytes = section(|w| {
                w.write::<8, u8>(255).unwrap();
                w.write::<6, u8>(if constant { 0 } else { 1 }).unwrap();
                if !constant {
                    w.write::<8, u8>(255).unwrap();
                    w.write::<8, u8>(b'B').unwrap();
                }
                w.write::<8, u8>(7).unwrap();
                w.write::<6, u8>(0).unwrap();
            });
            assert_eq!(
                values(&bytes, &spec).unwrap(),
                vec![
                    vec![
                        Value::Missing,
                        if constant {
                            Value::Missing
                        } else {
                            Value::String("B".into())
                        }
                    ],
                    vec![Value::Integer(7), Value::Integer(7)],
                ]
            );
        }
    }

    #[test]
    fn truncated_section_cannot_consume_end_marker_as_data() {
        let spec = DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: vec![ResolvedDescriptor::Data(&CODE)],
        };
        assert!(values(b"\0\0\x04\0\x37777", &spec).is_err());
        assert!(values(b"\0\0\x03\0", &spec).is_err());
    }

    // #1008: live WIS2 SYNOP layouts the decoder misread.

    const SIGNIFICANCE: TableBEntry = TableBEntry {
        xy: XY { x: 31, y: 21 },
        unit: "Code table",
        bits: 6,
        reference_value: 0,
        ..NUM
    };
    const HEIGHT: TableBEntry = TableBEntry {
        xy: XY { x: 7, y: 30 },
        unit: "m",
        bits: 8,
        reference_value: 0,
        ..NUM
    };

    fn delayed(descriptors: Vec<ResolvedDescriptor<'static>>) -> ResolvedDescriptor<'static> {
        ResolvedDescriptor::Replication {
            y: 0,
            delayed_bits: 8,
            descriptors,
        }
    }

    #[test]
    fn compressed_delayed_replication_factor_carries_an_increment_width() {
        // ru/kz/by/ca SYNOP: compressed data with delayed replication. The
        // factor is compressed too (value + six-bit width), so reading only
        // the value shifted everything after it by six bits.
        let spec = DataSpec {
            number_of_subsets: 2,
            is_compressed: true,
            root_descriptors: vec![
                delayed(vec![ResolvedDescriptor::Data(&CODE)]),
                ResolvedDescriptor::Data(&CODE),
            ],
        };
        for increments in [false, true] {
            let bytes = section(|w| {
                w.write::<8, u8>(2).unwrap();
                if increments {
                    // A non-zero width whose increments are all zero.
                    w.write::<6, u8>(3).unwrap();
                    w.write::<3, u8>(0).unwrap();
                    w.write::<3, u8>(0).unwrap();
                } else {
                    w.write::<6, u8>(0).unwrap();
                }
                for v in [7u8, 8, 9] {
                    w.write::<8, u8>(v).unwrap();
                    w.write::<6, u8>(0).unwrap();
                }
            });
            let ints = |v: i128| vec![Value::Integer(v), Value::Integer(v)];
            assert_eq!(
                values(&bytes, &spec).unwrap(),
                vec![ints(7), ints(8), ints(9)]
            );
        }
        // Subsets with different replication counts cannot share one
        // compressed layout.
        let bytes = section(|w| {
            w.write::<8, u8>(2).unwrap();
            w.write::<6, u8>(1).unwrap();
            w.write::<2, u8>(0b01).unwrap();
        });
        assert!(matches!(values(&bytes, &spec), Err(Error::NotSupported(_))));
    }

    #[test]
    fn associated_fields_precede_every_element_but_class_31() {
        // cy-dom 307092: 204018 031021 … 204000. The significance itself
        // and anything after the cancellation carry no associated field.
        let mut spec = DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: vec![
                ResolvedDescriptor::Operator(XY { x: 4, y: 2 }),
                ResolvedDescriptor::Data(&SIGNIFICANCE),
                ResolvedDescriptor::Data(&CODE),
                ResolvedDescriptor::Data(&STRING),
                ResolvedDescriptor::Operator(XY { x: 4, y: 0 }),
                ResolvedDescriptor::Data(&CODE),
            ],
        };
        let bytes = section(|w| {
            w.write::<6, u8>(21).unwrap();
            w.write::<2, u8>(3).unwrap();
            w.write::<8, u8>(7).unwrap();
            w.write::<2, u8>(1).unwrap();
            w.write::<8, u8>(b'A').unwrap();
            w.write::<8, u8>(8).unwrap();
        });
        let expected = vec![
            vec![Value::Integer(21)],
            vec![Value::Integer(7)],
            vec![Value::String("A".into())],
            vec![Value::Integer(8)],
        ];
        assert_eq!(values(&bytes, &spec).unwrap(), expected);

        // Compressed: the associated field is compressed like an element.
        spec.number_of_subsets = 2;
        spec.is_compressed = true;
        let bytes = section(|w| {
            w.write::<6, u8>(21).unwrap();
            w.write::<6, u8>(0).unwrap();
            w.write::<2, u8>(0).unwrap();
            w.write::<6, u8>(1).unwrap();
            w.write::<1, u8>(1).unwrap();
            w.write::<1, u8>(0).unwrap();
            w.write::<8, u8>(7).unwrap();
            w.write::<6, u8>(0).unwrap();
            w.write::<2, u8>(0).unwrap();
            w.write::<6, u8>(0).unwrap();
            w.write::<8, u8>(b'A').unwrap();
            w.write::<6, u8>(0).unwrap();
            w.write::<8, u8>(8).unwrap();
            w.write::<6, u8>(0).unwrap();
        });
        let twice = |v: Value| vec![v.clone(), v];
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            expected
                .into_iter()
                .map(|v| twice(v[0].clone()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn changed_reference_values_apply_until_cancelled() {
        // il-ims: 203014 007030 007031 203255 lowers the height references
        // for stations below sea level. Each definition is sign-magnitude.
        let mut spec = DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: vec![
                ResolvedDescriptor::Operator(XY { x: 3, y: 10 }),
                ResolvedDescriptor::Data(&HEIGHT),
                ResolvedDescriptor::Operator(XY { x: 3, y: 255 }),
                ResolvedDescriptor::Data(&HEIGHT),
                ResolvedDescriptor::Operator(XY { x: 3, y: 0 }),
                ResolvedDescriptor::Data(&HEIGHT),
            ],
        };
        let bytes = section(|w| {
            w.write::<10, u16>((1 << 9) | 100).unwrap();
            w.write::<8, u8>(50).unwrap();
            w.write::<8, u8>(50).unwrap();
        });
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            vec![vec![Value::Integer(-50)], vec![Value::Integer(50)]]
        );
        // Every subset reads its own definitions.
        spec.number_of_subsets = 2;
        spec.root_descriptors.drain(4..);
        let bytes = section(|w| {
            w.write::<10, u16>(20).unwrap();
            w.write::<8, u8>(1).unwrap();
            w.write::<10, u16>((1 << 9) | 20).unwrap();
            w.write::<8, u8>(1).unwrap();
        });
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            vec![vec![Value::Integer(21)], vec![Value::Integer(-19)]]
        );
        spec.is_compressed = true;
        assert!(matches!(values(&bytes, &spec), Err(Error::NotSupported(_))));
    }

    /// `203010`, a definition for each of `elements`, `203255`, a height.
    fn defining<'a>(elements: &[&'a TableBEntry]) -> DataSpec<'a> {
        let mut root = vec![ResolvedDescriptor::Operator(XY { x: 3, y: 10 })];
        root.extend(elements.iter().map(|&b| ResolvedDescriptor::Data(b)));
        root.push(ResolvedDescriptor::Operator(XY { x: 3, y: 255 }));
        root.push(ResolvedDescriptor::Data(&HEIGHT));
        DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: root,
        }
    }

    #[test]
    fn redefined_references_replace_earlier_ones_up_to_a_cap() {
        // References 0, 1, … for `definitions` elements, then a height of 50.
        let bytes = |definitions: usize| {
            section(|w| {
                for reference in 0..definitions {
                    w.write::<10, u16>(reference as u16).unwrap();
                }
                w.write::<8, u8>(50).unwrap();
            })
        };
        // One element redefined past the cap: the last definition holds.
        let n = MAX_REDEFINED_REFERENCES + 1;
        assert_eq!(
            values(&bytes(n), &defining(&vec![&HEIGHT; n])).unwrap(),
            vec![vec![Value::Integer(50 + MAX_REDEFINED_REFERENCES as i128)]]
        );
        // As many different elements as the cap allows, then one more.
        let others: Vec<TableBEntry> = (0..n)
            .map(|y| TableBEntry {
                xy: XY { x: 7, y: y as u8 },
                ..HEIGHT
            })
            .collect();
        let others: Vec<&TableBEntry> = others.iter().collect();
        let at_cap = defining(&others[..MAX_REDEFINED_REFERENCES]);
        assert!(values(&bytes(MAX_REDEFINED_REFERENCES), &at_cap).is_ok());
        assert!(matches!(
            values(&bytes(n), &defining(&others)),
            Err(Error::NotSupported(_))
        ));
    }

    #[test]
    fn nul_padded_missing_and_non_ascii_strings_decode() {
        const NAME: TableBEntry = TableBEntry { bits: 32, ..STRING };
        let spec = DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: vec![
                ResolvedDescriptor::Data(&NAME),
                ResolvedDescriptor::Data(&NAME),
                ResolvedDescriptor::Data(&NAME),
            ],
        };
        let bytes = section(|w| {
            // kz-kazhydromet: all-ones up to NUL padding is missing.
            w.write_bytes(&[0xff, 0xff, 0, 0]).unwrap();
            // cl-meteochile: one byte outside ASCII and UTF-8.
            w.write_bytes(b"agr\xdb").unwrap();
            // Plain NUL padding is still a (blank) string, as before.
            w.write_bytes(b"AB\0\0").unwrap();
        });
        assert_eq!(
            values(&bytes, &spec).unwrap(),
            vec![
                vec![Value::Missing],
                vec![Value::String("agr\u{fffd}".into())],
                vec![Value::String("AB\0\0".into())],
            ]
        );
    }

    // Decoding work and output are bounded by the size of section 4.

    /// `per_byte` events or values for each byte of section 4, no base.
    fn per_byte(events_per_byte: u64, values_per_byte: u64) -> Limits {
        Limits {
            base: 0,
            events_per_byte,
            values_per_byte,
        }
    }

    #[test]
    fn events_past_the_budget_are_refused() {
        // A fixed replication of an operator reads no data: only the event
        // budget bounds it. This subset takes 15 events with one data byte.
        let spec = DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: vec![
                ResolvedDescriptor::Replication {
                    y: 3,
                    delayed_bits: 0,
                    descriptors: vec![ResolvedDescriptor::Operator(XY { x: 1, y: 0 })],
                },
                ResolvedDescriptor::Data(&CODE),
            ],
        };
        let bytes = section(|w| w.write::<8, u8>(7).unwrap());
        assert_eq!(
            values_with(&bytes, &spec, per_byte(15, 1)).unwrap(),
            vec![vec![Value::Integer(7)]]
        );
        assert!(matches!(
            values_with(&bytes, &spec, per_byte(14, 1)),
            Err(Error::NotSupported(_))
        ));
        // The default budget allows a base on top of the per-byte one.
        let limits = Limits {
            base: 15,
            ..per_byte(0, 1)
        };
        assert!(values_with(&bytes, &spec, limits).is_ok());
    }

    #[test]
    fn compressed_values_past_the_budget_are_refused() {
        // One element constant over every subset: two data bytes decode to
        // one value per subset.
        let numbers = |subsets| DataSpec {
            number_of_subsets: subsets,
            is_compressed: true,
            root_descriptors: vec![ResolvedDescriptor::Data(&CODE)],
        };
        let bytes = section(|w| {
            w.write::<8, u8>(7).unwrap();
            w.write::<6, u8>(0).unwrap();
        });
        assert_eq!(
            values_with(&bytes, &numbers(8), per_byte(64, 4)).unwrap(),
            vec![vec![Value::Integer(7); 8]]
        );
        assert!(matches!(
            values_with(&bytes, &numbers(9), per_byte(64, 4)),
            Err(Error::NotSupported(_))
        ));

        // A string counts one value per eight bytes: 16 bytes count two.
        const WIDE: TableBEntry = TableBEntry {
            bits: 128,
            ..STRING
        };
        let strings = |subsets| DataSpec {
            number_of_subsets: subsets,
            is_compressed: true,
            root_descriptors: vec![ResolvedDescriptor::Data(&WIDE)],
        };
        let bytes = section(|w| {
            w.write_bytes(b"0123456789abcdef").unwrap();
            w.write::<6, u8>(0).unwrap();
        });
        let limits = Limits {
            base: 8,
            ..per_byte(64, 0)
        };
        let name = Value::String("0123456789abcdef".into());
        assert_eq!(
            values_with(&bytes, &strings(4), limits).unwrap(),
            vec![vec![name; 4]]
        );
        assert!(matches!(
            values_with(&bytes, &strings(5), limits),
            Err(Error::NotSupported(_))
        ));
    }

    #[test]
    fn associated_fields_wider_than_the_reader_reads_are_refused() {
        let opened = |widths: &[u8]| DataSpec {
            number_of_subsets: 1,
            is_compressed: false,
            root_descriptors: widths
                .iter()
                .map(|&y| ResolvedDescriptor::Operator(XY { x: 4, y }))
                .collect(),
        };
        let bytes = section(|_| {});
        assert!(values(&bytes, &opened(&[32, 32])).is_ok());
        // Cancelling one makes room for another.
        assert!(values(&bytes, &opened(&[32, 32, 0, 32])).is_ok());
        assert!(matches!(
            values(&bytes, &opened(&[32, 32, 1])),
            Err(Error::NotSupported(_))
        ));
    }
}
