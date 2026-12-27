//! The records of the file's directory: number types, tables of records ("Vdata") and groups
//! ("Vgroup").

use super::element::{Id, Record};
use super::source::Result;

/// Whether a table's numbers are little-endian, from the code of their type: as such, or in the
/// form of the machine that wrote them, which is taken for one of today's.
pub(super) fn is_little(code: u32) -> bool {
    code & 0x5000 != 0
}

/// The description of a table of records.
#[derive(Debug, Clone)]
pub(super) struct Vdata {
    pub reference: u16,
    pub name: String,
    pub class: String,
    /// Whether each field's values are together, not each record's.
    by_field: bool,
    pub count: u32,
    /// Bytes of a record.
    record: u16,
    pub fields: Vec<Field>,
    /// Attributes, with the field each is about; none for the table's own.
    pub attributes: Vec<(Option<usize>, Id)>,
}

#[derive(Debug, Clone)]
pub(super) struct Field {
    pub name: String,
    /// The code of its type.
    pub number: u32,
    /// Bytes in each record.
    pub size: usize,
    /// Where they start in a record.
    offset: u64,
}

impl Vdata {
    pub fn parse(bytes: &[u8], reference: u16) -> Result<Self> {
        let mut head = Record(bytes);
        let by_field = head.u16()? != 0;
        let count = head.u32()?;
        let record = head.u16()?;
        let len = usize::from(head.u16()?);
        let mut lists = Record(head.take(8 * len)?);
        let mut list = || (0..len).map(|_| lists.u16()).collect::<Result<Vec<u16>>>();
        let (numbers, sizes, offsets) = (list()?, list()?, list()?);
        // Values in each record: the sizes say as much.
        list()?;
        let mut fields = Vec::new();
        for ((number, size), offset) in numbers.into_iter().zip(sizes).zip(offsets) {
            fields.push(Field { name: head.text()?, number: number.into(), size: size.into(), offset: offset.into() });
        }
        let (name, class) = (head.text()?, head.text()?);
        let mut out = Self { reference, name, class, by_field, count, record, fields, attributes: Vec::new() };
        head.id()?;
        // Attributes came with version 4.
        let version = head.id()?.0;
        if version >= 4 && head.u32()? & 1 != 0 {
            for _ in 0..head.u32()? {
                let field = usize::try_from(head.u32()?.cast_signed()).ok();
                out.attributes.push((field, head.id()?));
            }
        }
        Ok(out)
    }

    /// Where a field's first value is, and the distance to the next record's.
    pub fn places(&self, field: &Field) -> (u64, u64) {
        if self.by_field { (field.offset.saturating_mul(self.count.into()), field.size as u64) } else { (field.offset, self.record.into()) }
    }
}

/// A group: a list of elements with a name and a class.
#[derive(Debug, Clone)]
pub(super) struct Vgroup {
    pub reference: u16,
    pub name: String,
    pub class: String,
    pub members: Vec<Id>,
    /// Tables that hold its attributes.
    pub attributes: Vec<Id>,
}

impl Vgroup {
    pub fn parse(bytes: &[u8], reference: u16) -> Result<Self> {
        let mut head = Record(bytes);
        let len = usize::from(head.u16()?);
        let mut lists = Record(head.take(4 * len)?);
        let mut list = || (0..len).map(|_| lists.u16()).collect::<Result<Vec<u16>>>();
        let members = list()?.into_iter().zip(list()?).collect();
        let mut out = Self { reference, name: head.text()?, class: head.text()?, members, attributes: Vec::new() };
        head.id()?;
        // The version is near the end, after what only version 4 has.
        let version = bytes.len().checked_sub(5).and_then(|at| bytes.get(at..)).map_or(Ok(0), |b| Record(b).u16())?;
        if version >= 4 && head.u32()? & 1 != 0 {
            for _ in 0..head.u32()? {
                out.attributes.push(head.id()?);
            }
        }
        Ok(out)
    }
}
