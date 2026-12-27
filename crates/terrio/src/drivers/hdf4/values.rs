//! The types of numbers and the attributes of an HDF4 file, and how GDAL writes them.

use crate::raster::DataType;

/// The type of a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Type {
    UChar,
    Char,
    F32,
    F64,
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
}

impl Type {
    /// From HDF4's code for it (Reference Manual, "Number types").
    pub fn of(code: u32) -> Option<Self> {
        Some(match code & 0xfff {
            3 => Self::UChar,
            4 => Self::Char,
            5 => Self::F32,
            6 => Self::F64,
            20 => Self::I8,
            21 => Self::U8,
            22 => Self::I16,
            23 => Self::U16,
            24 => Self::I32,
            25 => Self::U32,
            26 => Self::I64,
            27 => Self::U64,
            _ => return None,
        })
    }

    /// The bytes it takes.
    pub fn size(self) -> usize {
        match self {
            Self::UChar | Self::Char | Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::I64 | Self::U64 | Self::F64 => 8,
        }
    }

    /// The type of the pixels.
    pub fn data_type(self) -> DataType {
        match self {
            Self::UChar | Self::Char | Self::U8 => DataType::U8,
            Self::I8 => DataType::I8,
            Self::I16 => DataType::I16,
            Self::U16 => DataType::U16,
            Self::I32 => DataType::I32,
            Self::U32 => DataType::U32,
            Self::I64 => DataType::I64,
            Self::U64 => DataType::U64,
            Self::F32 => DataType::F32,
            Self::F64 => DataType::F64,
        }
    }

    /// Its name in the description of a subdataset.
    pub fn words(self) -> &'static str {
        match self {
            Self::UChar => "8-bit unsigned character",
            Self::Char => "8-bit character",
            Self::I8 => "8-bit integer",
            Self::U8 => "8-bit unsigned integer",
            Self::I16 => "16-bit integer",
            Self::U16 => "16-bit unsigned integer",
            Self::I32 => "32-bit integer",
            Self::U32 => "32-bit unsigned integer",
            Self::I64 => "64-bit integer",
            Self::U64 => "64-bit unsigned integer",
            Self::F32 => "32-bit floating-point",
            Self::F64 => "64-bit floating-point",
        }
    }

    /// What the values that nobody wrote are, big-endian, when the file does not say: those of the
    /// unsigned types have the bits of the signed ones.
    pub fn default_fill(self) -> Vec<u8> {
        match self {
            Self::Char | Self::UChar => vec![0],
            Self::I8 | Self::U8 => vec![0x81],
            Self::I16 | Self::U16 => (-32767i16).to_be_bytes().to_vec(),
            Self::I32 | Self::U32 => (-2147483647i32).to_be_bytes().to_vec(),
            Self::I64 | Self::U64 => vec![0; 8],
            Self::F32 => 9.96921e36f32.to_be_bytes().to_vec(),
            Self::F64 => 9.969209968386869e36f64.to_be_bytes().to_vec(),
        }
    }

    /// One value, big-endian. Integers past 2^53 lose their last digits.
    fn number(self, b: &[u8]) -> Option<f64> {
        Some(match self {
            Self::UChar | Self::Char | Self::U8 => f64::from(*b.first()?),
            Self::I8 => f64::from(b.first()?.cast_signed()),
            Self::I16 => f64::from(i16::from_be_bytes(b.try_into().ok()?)),
            Self::U16 => f64::from(u16::from_be_bytes(b.try_into().ok()?)),
            Self::I32 => f64::from(i32::from_be_bytes(b.try_into().ok()?)),
            Self::U32 => f64::from(u32::from_be_bytes(b.try_into().ok()?)),
            Self::I64 => i64::from_be_bytes(b.try_into().ok()?) as f64,
            Self::U64 => u64::from_be_bytes(b.try_into().ok()?) as f64,
            Self::F32 => f64::from(f32::from_be_bytes(b.try_into().ok()?)),
            Self::F64 => f64::from_be_bytes(b.try_into().ok()?),
        })
    }
}

/// An attribute of the file, a group or a dataset.
#[derive(Debug, Clone)]
pub(super) struct Attribute {
    pub name: String,
    pub datatype: Type,
    /// Its values, big-endian.
    pub bytes: Vec<u8>,
}

impl Attribute {
    pub fn new(name: &str, datatype: Type, bytes: &[u8], big: bool) -> Self {
        let mut bytes = bytes.to_vec();
        if !big && datatype.size() > 1 {
            bytes.chunks_exact_mut(datatype.size()).for_each(<[u8]>::reverse);
        }
        Self { name: name.to_owned(), datatype, bytes }
    }

    pub fn text(name: &str, bytes: &[u8]) -> Self {
        Self { name: name.to_owned(), datatype: Type::Char, bytes: bytes.to_vec() }
    }

    fn is_text(&self) -> bool {
        matches!(self.datatype, Type::Char | Type::UChar)
    }

    /// Its values as GDAL lists them: text up to its first zero, 32-bit floating-point numbers with
    /// 10 digits and 64-bit ones with 15.
    pub fn listed(&self) -> String {
        if self.is_text() {
            return super::element::text(&self.bytes);
        }
        let mut out = String::new();
        for (n, value) in self.bytes.chunks_exact(self.datatype.size()).enumerate() {
            if n > 0 {
                out.push_str(", ");
            }
            out.push_str(&match self.datatype {
                Type::I64 => value.try_into().map(i64::from_be_bytes).unwrap_or_default().to_string(),
                Type::U64 => value.try_into().map(u64::from_be_bytes).unwrap_or_default().to_string(),
                Type::F32 => crate::drivers::common::fmt_g(self.datatype.number(value).unwrap_or(f64::NAN), 10),
                Type::F64 => crate::drivers::common::fmt_g(self.datatype.number(value).unwrap_or(f64::NAN), 15),
                _ => self.datatype.number(value).unwrap_or(f64::NAN).to_string(),
            });
        }
        out
    }

    /// Its first value; text is read as a number.
    pub fn number(&self) -> Option<f64> {
        if self.is_text() {
            return super::element::text(&self.bytes).trim().parse().ok();
        }
        self.datatype.number(self.bytes.get(..self.datatype.size())?)
    }
}
