// Written to match the behavior of:
//   GDAL v3.13.3:
//     gcore/gdal_rat.cpp
//     apps/gdalinfo_lib.cpp
// No code is translated from these sources.

//! Raster attribute tables (RATs) of raster bands, matching GDAL's `GDALRasterAttributeTable`.

use crate::drivers::common::{parse_f64, xml_escape};
use crate::drivers::vector::xml::Element;
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

/// Maximum row index accepted when deserializing sparse `<Row index="...">` entries from XML,
/// preventing unbounded allocation on malformed inputs.
const MAX_XML_RAT_ROWS: usize = 1_000_000;

/// Maximum total memory (in bytes) allowed for a deserialized raster attribute table's storage
/// (also bounded by [`crate::dataset::fallible::usable_memory`]).
pub(crate) const MAX_RAT_BYTES: usize = 256 << 20;

/// Checks that a dense RAT grid of `rows x cols` plus `extra_bytes` (string payloads, color table)
/// fits within [`MAX_RAT_BYTES`] and the process's usable memory, returning
/// [`crate::Error::ResourceLimit`] before any allocation when it does not.
pub(crate) fn check_rat_storage(rows: usize, cols: usize, extra_bytes: usize, what: &str) -> crate::Result<usize> {
    let row_headers = rows.checked_mul(size_of::<Vec<RatValue>>());
    let cells = rows.checked_mul(cols).and_then(|n| n.checked_mul(size_of::<RatValue>()));
    let total = row_headers.and_then(|h| cells.and_then(|c| h.checked_add(c))).and_then(|b| b.checked_add(extra_bytes));
    let refusal = || format!("{what}: attribute table of {rows} x {cols} cells exceeds memory limit");
    if let Some(bytes) = total
        && bytes > MAX_RAT_BYTES
    {
        return Err(crate::Error::ResourceLimit(format!("{}: {bytes} bytes (limit {MAX_RAT_BYTES} bytes)", refusal())));
    }
    crate::dataset::fallible::check_usable(total, refusal).map_err(crate::Error::ResourceLimit)
}

/// The data type of a column in a [`RasterAttributeTable`], matching GDAL's `GDALRATFieldType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum RatFieldType {
    /// 32-bit signed integer (`GFT_Integer`, code `0`).
    Integer = 0,
    /// Double-precision floating point (`GFT_Real`, code `1`).
    Real = 1,
    /// UTF-8 string (`GFT_String`, code `2`).
    String = 2,
    /// Boolean (`GFT_Boolean`, code `3`).
    Boolean = 3,
    /// ISO-8601 date/time (`GFT_DateTime`, code `4`).
    DateTime = 4,
    /// Geometry (`GFT_WKBGeometry`, code `5`, serialized as WKT in XML and JSON).
    WkbGeometry = 5,
}

impl RatFieldType {
    /// GDAL's integer code for this field type (`GDALRATFieldType`).
    pub fn code(self) -> u32 {
        self as u32
    }

    /// Parses a GDAL `GDALRATFieldType` integer code.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Integer),
            1 => Some(Self::Real),
            2 => Some(Self::String),
            3 => Some(Self::Boolean),
            4 => Some(Self::DateTime),
            5 => Some(Self::WkbGeometry),
            _ => None,
        }
    }

    /// GDAL's XML `typeAsString` name for this field type.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Integer => "Integer",
            Self::Real => "Real",
            Self::String => "String",
            Self::Boolean => "Boolean",
            Self::DateTime => "DateTime",
            Self::WkbGeometry => "WKBGeometry",
        }
    }

    /// Parses a GDAL `typeAsString` field type name (case-insensitive).
    pub fn from_str_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "integer" => Some(Self::Integer),
            "real" => Some(Self::Real),
            "string" => Some(Self::String),
            "boolean" => Some(Self::Boolean),
            "datetime" => Some(Self::DateTime),
            "wkbgeometry" => Some(Self::WkbGeometry),
            _ => None,
        }
    }

    /// Default cell value for this column type.
    pub fn default_value(self) -> RatValue {
        match self {
            Self::Integer => RatValue::Integer(0),
            Self::Real => RatValue::Real(0.0),
            Self::String => RatValue::String(String::new()),
            Self::Boolean => RatValue::Boolean(false),
            Self::DateTime => RatValue::DateTime(None),
            Self::WkbGeometry => RatValue::WkbGeometry(None),
        }
    }
}

/// The semantic usage of a column in a [`RasterAttributeTable`], matching GDAL's
/// `GDALRATFieldUsage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum RatFieldUsage {
    /// General-purpose field (`GFU_Generic`, code `0`).
    #[default]
    Generic = 0,
    /// Histogram pixel count (`GFU_PixelCount`, code `1`).
    PixelCount = 1,
    /// Class name (`GFU_Name`, code `2`).
    Name = 2,
    /// Class range minimum (`GFU_Min`, code `3`).
    Min = 3,
    /// Class range maximum (`GFU_Max`, code `4`).
    Max = 4,
    /// Class value — both minimum and maximum (`GFU_MinMax`, code `5`).
    MinMax = 5,
    /// Red color component, `0..=255` (`GFU_Red`, code `6`).
    Red = 6,
    /// Green color component, `0..=255` (`GFU_Green`, code `7`).
    Green = 7,
    /// Blue color component, `0..=255` (`GFU_Blue`, code `8`).
    Blue = 8,
    /// Alpha/opacity component, `0..=255` (`GFU_Alpha`, code `9`).
    Alpha = 9,
    /// Red range minimum (`GFU_RedMin`, code `10`).
    RedMin = 10,
    /// Green range minimum (`GFU_GreenMin`, code `11`).
    GreenMin = 11,
    /// Blue range minimum (`GFU_BlueMin`, code `12`).
    BlueMin = 12,
    /// Alpha range minimum (`GFU_AlphaMin`, code `13`).
    AlphaMin = 13,
    /// Red range maximum (`GFU_RedMax`, code `14`).
    RedMax = 14,
    /// Green range maximum (`GFU_GreenMax`, code `15`).
    GreenMax = 15,
    /// Blue range maximum (`GFU_BlueMax`, code `16`).
    BlueMax = 16,
    /// Alpha range maximum (`GFU_AlphaMax`, code `17`).
    AlphaMax = 17,
    /// Maximum count (`GFU_MaxCount`, code `18`).
    MaxCount = 18,
}

impl RatFieldUsage {
    /// GDAL's integer code for this field usage (`GDALRATFieldUsage`).
    pub fn code(self) -> u32 {
        self as u32
    }

    /// Parses a GDAL `GDALRATFieldUsage` integer code.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Generic),
            1 => Some(Self::PixelCount),
            2 => Some(Self::Name),
            3 => Some(Self::Min),
            4 => Some(Self::Max),
            5 => Some(Self::MinMax),
            6 => Some(Self::Red),
            7 => Some(Self::Green),
            8 => Some(Self::Blue),
            9 => Some(Self::Alpha),
            10 => Some(Self::RedMin),
            11 => Some(Self::GreenMin),
            12 => Some(Self::BlueMin),
            13 => Some(Self::AlphaMin),
            14 => Some(Self::RedMax),
            15 => Some(Self::GreenMax),
            16 => Some(Self::BlueMax),
            17 => Some(Self::AlphaMax),
            18 => Some(Self::MaxCount),
            _ => None,
        }
    }

    /// GDAL's XML `usageAsString` name for this field usage.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Generic => "Generic",
            Self::PixelCount => "PixelCount",
            Self::Name => "Name",
            Self::Min => "Min",
            Self::Max => "Max",
            Self::MinMax => "MinMax",
            Self::Red => "Red",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Alpha => "Alpha",
            Self::RedMin => "RedMin",
            Self::GreenMin => "GreenMin",
            Self::BlueMin => "BlueMin",
            Self::AlphaMin => "AlphaMin",
            Self::RedMax => "RedMax",
            Self::GreenMax => "GreenMax",
            Self::BlueMax => "BlueMax",
            Self::AlphaMax => "AlphaMax",
            Self::MaxCount => "MaxCount",
        }
    }

    /// Parses a GDAL `usageAsString` field usage name (case-insensitive).
    pub fn from_str_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "generic" => Some(Self::Generic),
            "pixelcount" => Some(Self::PixelCount),
            "name" => Some(Self::Name),
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            "minmax" => Some(Self::MinMax),
            "red" => Some(Self::Red),
            "green" => Some(Self::Green),
            "blue" => Some(Self::Blue),
            "alpha" => Some(Self::Alpha),
            "redmin" => Some(Self::RedMin),
            "greenmin" => Some(Self::GreenMin),
            "bluemin" => Some(Self::BlueMin),
            "alphamin" => Some(Self::AlphaMin),
            "redmax" => Some(Self::RedMax),
            "greenmax" => Some(Self::GreenMax),
            "bluemax" => Some(Self::BlueMax),
            "alphamax" => Some(Self::AlphaMax),
            "maxcount" => Some(Self::MaxCount),
            _ => None,
        }
    }
}

/// Whether a [`RasterAttributeTable`] describes discrete thematic classes or continuous athematic
/// bins, matching GDAL's `GDALRATTableType`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RatTableType {
    /// Discrete thematic classes (`GRTT_THEMATIC`, `"thematic"`).
    #[default]
    Thematic,
    /// Continuous athematic data (`GRTT_ATHEMATIC`, `"athematic"`).
    Athematic,
}

impl RatTableType {
    /// GDAL's string name (`"thematic"` or `"athematic"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thematic => "thematic",
            Self::Athematic => "athematic",
        }
    }

    /// Parses `"thematic"` or `"athematic"` (case-insensitive).
    pub fn from_str_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "thematic" => Some(Self::Thematic),
            "athematic" => Some(Self::Athematic),
            _ => None,
        }
    }
}

/// Linear mapping from row indices to pixel values (`value = row0_min + row * bin_size`), matching
/// GDAL's `GetLinearBinning`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RatLinearBinning {
    /// Pixel value corresponding to row 0 (`row0Min`).
    pub row0_min: f64,
    /// Width of each bin (`binSize`).
    pub bin_size: f64,
}

/// Definition of one column in a [`RasterAttributeTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatColumn {
    /// Column name.
    pub name: String,
    /// Value data type.
    pub field_type: RatFieldType,
    /// Semantic usage.
    pub usage: RatFieldUsage,
}

/// A single cell value in a [`RasterAttributeTable`].
#[derive(Debug, Clone, PartialEq)]
pub enum RatValue {
    /// 32-bit signed integer (`RatFieldType::Integer`).
    Integer(i32),
    /// Double-precision floating point (`RatFieldType::Real`).
    Real(f64),
    /// UTF-8 string (`RatFieldType::String`).
    String(String),
    /// Boolean (`RatFieldType::Boolean`).
    Boolean(bool),
    /// Optional ISO-8601 date/time (`RatFieldType::DateTime`; `None` for empty/unset).
    DateTime(Option<String>),
    /// Optional geometry WKT (`RatFieldType::WkbGeometry`; `None` for empty/unset).
    WkbGeometry(Option<String>),
}

impl Serialize for RatValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Integer(v) => serializer.serialize_i32(*v),
            Self::Real(v) => {
                if v.is_nan() {
                    serializer.serialize_str("NaN")
                } else if v.is_infinite() {
                    serializer.serialize_str(if *v > 0.0 { "Infinity" } else { "-Infinity" })
                } else {
                    serializer.serialize_f64(*v)
                }
            }
            Self::String(v) => serializer.serialize_str(v),
            Self::Boolean(v) => serializer.serialize_bool(*v),
            Self::DateTime(Some(v)) | Self::WkbGeometry(Some(v)) => serializer.serialize_str(v),
            Self::DateTime(None) | Self::WkbGeometry(None) => serializer.serialize_none(),
        }
    }
}

/// A band's raster attribute table (RAT), matching GDAL's `GDALRasterAttributeTable` and
/// serializing to `gdalinfo -json`'s `rat` format.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RasterAttributeTable {
    /// Whether the table describes thematic classes or athematic bins (`tableType`).
    pub table_type: RatTableType,
    /// Optional linear binning (`row0Min`, `binSize`).
    pub linear_binning: Option<RatLinearBinning>,
    /// Column definitions, in column index order.
    pub columns: Vec<RatColumn>,
    /// Table rows, each holding one [`RatValue`] per column.
    pub rows: Vec<Vec<RatValue>>,
}

impl RasterAttributeTable {
    /// Whether the table has neither columns nor rows.
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.rows.is_empty()
    }

    /// Number of columns.
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// Number of rows.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Index of the first column with the given semantic usage, if any.
    pub fn column_of_usage(&self, usage: RatFieldUsage) -> Option<usize> {
        self.columns.iter().position(|c| c.usage == usage)
    }

    /// Value at `(row, col)`, if in bounds.
    pub fn value(&self, row: usize, col: usize) -> Option<&RatValue> {
        self.rows.get(row)?.get(col)
    }
}

impl Serialize for RasterAttributeTable {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct FieldDefn<'a> {
            index: usize,
            name: &'a str,
            #[serde(rename = "type")]
            field_type: u32,
            usage: u32,
        }
        #[derive(Serialize)]
        struct RowEntry<'a> {
            index: usize,
            f: &'a [RatValue],
        }
        let field_count = 3 + if self.linear_binning.is_some() { 2 } else { 0 };
        let mut s = serializer.serialize_struct("RasterAttributeTable", field_count)?;
        if let Some(lin) = self.linear_binning {
            s.serialize_field("row0Min", &lin.row0_min)?;
            s.serialize_field("binSize", &lin.bin_size)?;
        }
        s.serialize_field("tableType", self.table_type.as_str())?;
        let fields: Vec<FieldDefn<'_>> = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, c)| FieldDefn { index, name: &c.name, field_type: c.field_type.code(), usage: c.usage.code() })
            .collect();
        s.serialize_field("fieldDefn", &fields)?;
        let rows: Vec<RowEntry<'_>> = self.rows.iter().enumerate().map(|(index, f)| RowEntry { index, f }).collect();
        s.serialize_field("row", &rows)?;
        s.end()
    }
}

/// Parses a `<GDALRasterAttributeTable>` XML element from PAM `.aux.xml` or GeoTIFF
/// `GDAL_METADATA` (`<Item role="rat">`). Refuses tables whose dense `rows x cols` storage
/// exceeds [`MAX_RAT_BYTES`] or usable memory with [`crate::Error::ResourceLimit`].
pub(crate) fn parse_rat_xml(el: &Element) -> crate::Result<Option<RasterAttributeTable>> {
    if el.name != "GDALRasterAttributeTable" {
        return Ok(None);
    }
    let table_type = el.attr("tableType").and_then(RatTableType::from_str_name).unwrap_or(RatTableType::Thematic);
    let linear_binning = match (
        el.attr("Row0Min").and_then(parse_f64).filter(|v| v.is_finite()),
        el.attr("BinSize").and_then(parse_f64).filter(|v| v.is_finite()),
    ) {
        (Some(row0_min), Some(bin_size)) => Some(RatLinearBinning { row0_min, bin_size }),
        _ => None,
    };

    let mut indexed_cols: Vec<(usize, RatColumn)> = Vec::new();
    for (pos, field) in el.children_named("FieldDefn").enumerate() {
        let index = field.attr("index").and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(pos);
        let name = field.child("Name").map(|c| c.text.clone()).unwrap_or_default();
        let field_type = field
            .child("Type")
            .and_then(|c| {
                c.text
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .and_then(RatFieldType::from_code)
                    .or_else(|| c.attr("typeAsString").and_then(RatFieldType::from_str_name))
            })
            .unwrap_or(RatFieldType::String);
        let usage = field
            .child("Usage")
            .and_then(|c| {
                c.text
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .and_then(RatFieldUsage::from_code)
                    .or_else(|| c.attr("usageAsString").and_then(RatFieldUsage::from_str_name))
            })
            .unwrap_or(RatFieldUsage::Generic);
        indexed_cols.push((index, RatColumn { name, field_type, usage }));
    }
    indexed_cols.sort_by_key(|(idx, _)| *idx);
    let columns: Vec<RatColumn> = indexed_cols.into_iter().map(|(_, c)| c).collect();

    let row_index = |pos: usize, row_el: &Element| row_el.attr("index").and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(pos);
    let mut row_count = 0usize;
    for (pos, row_el) in el.children_named("Row").enumerate() {
        let index = row_index(pos, row_el);
        if index >= MAX_XML_RAT_ROWS {
            return Err(crate::Error::ResourceLimit(format!("XML RAT row index {index} exceeds limit {MAX_XML_RAT_ROWS}")));
        }
        row_count = row_count.max(index + 1);
    }

    let mut rows: Vec<Vec<RatValue>> = Vec::new();
    if row_count > 0 {
        check_rat_storage(row_count, columns.len(), 0, "XML RAT")?;
        crate::dataset::fallible::reserve(&mut rows, row_count, "XML RAT rows").map_err(|e| crate::Error::ResourceLimit(e.to_string()))?;
        rows.resize_with(row_count, Vec::new);
        for (pos, row_el) in el.children_named("Row").enumerate() {
            let index = row_index(pos, row_el);
            let cells = &mut rows[index];
            cells.clear();
            if cells.capacity() < columns.len() {
                crate::dataset::fallible::reserve(cells, columns.len(), "XML RAT row")
                    .map_err(|e| crate::Error::ResourceLimit(e.to_string()))?;
            }
            let mut field_iter = row_el.children_named("F");
            for col in &columns {
                let text = field_iter.next().map(|f| f.text.as_str()).unwrap_or("");
                cells.push(parse_cell(col.field_type, text));
            }
        }
        if !columns.is_empty() {
            for row in &mut rows {
                if row.is_empty() {
                    crate::dataset::fallible::reserve(row, columns.len(), "XML RAT row")
                        .map_err(|e| crate::Error::ResourceLimit(e.to_string()))?;
                    for col in &columns {
                        row.push(col.field_type.default_value());
                    }
                }
            }
        }
    }

    let rat = RasterAttributeTable { table_type, linear_binning, columns, rows };
    Ok((!rat.is_empty()).then_some(rat))
}

fn parse_cell(field_type: RatFieldType, text: &str) -> RatValue {
    match field_type {
        RatFieldType::Integer => {
            let trimmed = text.trim();
            let v = trimmed.parse::<i32>().ok().or_else(|| parse_f64(trimmed).filter(|x| x.is_finite()).map(|x| x as i32)).unwrap_or(0);
            RatValue::Integer(v)
        }
        RatFieldType::Real => RatValue::Real(parse_f64(text).unwrap_or(0.0)),
        RatFieldType::String => RatValue::String(text.to_string()),
        RatFieldType::Boolean => RatValue::Boolean(matches!(text.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
        RatFieldType::DateTime => {
            let t = text.trim();
            RatValue::DateTime((!t.is_empty()).then(|| t.to_string()))
        }
        RatFieldType::WkbGeometry => {
            let t = text.trim();
            RatValue::WkbGeometry((!t.is_empty()).then(|| t.to_string()))
        }
    }
}

/// Formats a [`RasterAttributeTable`] as a GDAL `<GDALRasterAttributeTable>` XML block with
/// `indent` spaces before the outer tag.
pub(crate) fn format_rat_xml(rat: &RasterAttributeTable, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let pad2 = " ".repeat(indent + 2);
    let pad4 = " ".repeat(indent + 4);
    let mut xml = String::new();
    xml.push_str(&pad);
    xml.push_str("<GDALRasterAttributeTable");
    if let Some(lin) = rat.linear_binning {
        xml.push_str(&format!(" Row0Min=\"{}\" BinSize=\"{}\"", format_rat_f64(lin.row0_min), format_rat_f64(lin.bin_size)));
    }
    xml.push_str(&format!(" tableType=\"{}\">\n", rat.table_type.as_str()));
    for (i, col) in rat.columns.iter().enumerate() {
        xml.push_str(&format!("{pad2}<FieldDefn index=\"{i}\">\n"));
        xml.push_str(&format!("{pad4}<Name>{}</Name>\n", xml_escape(&col.name)));
        xml.push_str(&format!("{pad4}<Type typeAsString=\"{}\">{}</Type>\n", col.field_type.as_str(), col.field_type.code()));
        xml.push_str(&format!("{pad4}<Usage usageAsString=\"{}\">{}</Usage>\n", col.usage.as_str(), col.usage.code()));
        xml.push_str(&format!("{pad2}</FieldDefn>\n"));
    }
    for (i, row) in rat.rows.iter().enumerate() {
        xml.push_str(&format!("{pad2}<Row index=\"{i}\">\n"));
        for cell in row {
            xml.push_str(&format!("{pad4}<F>{}</F>\n", format_cell_xml(cell)));
        }
        xml.push_str(&format!("{pad2}</Row>\n"));
    }
    xml.push_str(&format!("{pad}</GDALRasterAttributeTable>\n"));
    xml
}

fn format_rat_f64(v: f64) -> String {
    if v.is_nan() {
        "nan".into()
    } else if v.is_infinite() {
        if v > 0.0 { "inf".into() } else { "-inf".into() }
    } else {
        format!("{v}")
    }
}

fn format_cell_xml(cell: &RatValue) -> String {
    match cell {
        RatValue::Integer(v) => v.to_string(),
        RatValue::Real(v) => format_rat_f64(*v),
        RatValue::String(s) => xml_escape(s),
        RatValue::Boolean(b) => if *b { "true" } else { "false" }.into(),
        RatValue::DateTime(Some(s)) | RatValue::WkbGeometry(Some(s)) => xml_escape(s),
        RatValue::DateTime(None) | RatValue::WkbGeometry(None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_xml_rat_respects_storage_limit_and_fills_small_gaps() {
        // 1,000 columns with <Row index="999999"> would allocate 1e9 cells (~32 GiB):
        // refused cleanly with ResourceLimit before allocating.
        let mut huge = String::from("<GDALRasterAttributeTable tableType=\"thematic\">");
        for i in 0..1_000 {
            huge.push_str(&format!("<FieldDefn index=\"{i}\"><Name>C{i}</Name><Type>0</Type><Usage>0</Usage></FieldDefn>"));
        }
        huge.push_str("<Row index=\"999999\"><F>1</F></Row></GDALRasterAttributeTable>");
        let root = crate::drivers::vector::xml::parse(&huge).unwrap();
        let err = parse_rat_xml(&root).unwrap_err();
        assert!(matches!(err, crate::Error::ResourceLimit(_)), "{err:?}");

        // Row index at or above MAX_XML_RAT_ROWS is refused with ResourceLimit too.
        let over_rows = format!(
            "<GDALRasterAttributeTable><FieldDefn index=\"0\"><Name>V</Name><Type>0</Type><Usage>0</Usage></FieldDefn><Row index=\"{MAX_XML_RAT_ROWS}\"><F>1</F></Row></GDALRasterAttributeTable>"
        );
        let root = crate::drivers::vector::xml::parse(&over_rows).unwrap();
        assert!(matches!(parse_rat_xml(&root).unwrap_err(), crate::Error::ResourceLimit(_)));

        // Small sparse gap fills intervening rows with column defaults.
        let sparse = "<GDALRasterAttributeTable tableType=\"thematic\">\
            <FieldDefn index=\"0\"><Name>V</Name><Type>0</Type><Usage>5</Usage></FieldDefn>\
            <FieldDefn index=\"1\"><Name>Name</Name><Type>2</Type><Usage>2</Usage></FieldDefn>\
            <Row index=\"2\"><F>7</F><F>forest</F></Row>\
        </GDALRasterAttributeTable>";
        let root = crate::drivers::vector::xml::parse(sparse).unwrap();
        let rat = parse_rat_xml(&root).unwrap().unwrap();
        assert_eq!(rat.row_count(), 3);
        assert_eq!(rat.rows[0], vec![RatValue::Integer(0), RatValue::String(String::new())]);
        assert_eq!(rat.rows[1], vec![RatValue::Integer(0), RatValue::String(String::new())]);
        assert_eq!(rat.rows[2], vec![RatValue::Integer(7), RatValue::String("forest".into())]);
    }

    #[test]
    fn xml_rat_handles_out_of_order_duplicate_and_dense_rows() {
        let xml = "<GDALRasterAttributeTable tableType=\"thematic\">\
            <FieldDefn index=\"0\"><Name>V</Name><Type>0</Type><Usage>5</Usage></FieldDefn>\
            <FieldDefn index=\"1\"><Name>Area</Name><Type>1</Type><Usage>0</Usage></FieldDefn>\
            <FieldDefn index=\"2\"><Name>Name</Name><Type>2</Type><Usage>2</Usage></FieldDefn>\
            <FieldDefn index=\"3\"><Name>Valid</Name><Type>3</Type><Usage>0</Usage></FieldDefn>\
            <Row index=\"3\"><F>30</F><F>3.5</F><F>water</F><F>true</F></Row>\
            <Row index=\"1\"><F>10</F><F>1.0</F><F>old</F><F>false</F></Row>\
            <Row index=\"1\"><F>11</F><F>1.5</F><F>urban</F><F>true</F></Row>\
        </GDALRasterAttributeTable>";
        let root = crate::drivers::vector::xml::parse(xml).unwrap();
        let rat = parse_rat_xml(&root).unwrap().unwrap();
        assert_eq!(rat.row_count(), 4);
        assert_eq!(rat.rows[0], vec![RatValue::Integer(0), RatValue::Real(0.0), RatValue::String(String::new()), RatValue::Boolean(false)]);
        assert_eq!(
            rat.rows[1],
            vec![RatValue::Integer(11), RatValue::Real(1.5), RatValue::String("urban".into()), RatValue::Boolean(true)]
        );
        assert_eq!(rat.rows[2], vec![RatValue::Integer(0), RatValue::Real(0.0), RatValue::String(String::new()), RatValue::Boolean(false)]);
        assert_eq!(
            rat.rows[3],
            vec![RatValue::Integer(30), RatValue::Real(3.5), RatValue::String("water".into()), RatValue::Boolean(true)]
        );

        // A valid dense table with thousands of consecutive rows parses cleanly with a single
        // pre-allocation and budget check.
        let mut dense = String::from(
            "<GDALRasterAttributeTable tableType=\"thematic\">\
             <FieldDefn index=\"0\"><Name>V</Name><Type>0</Type><Usage>5</Usage></FieldDefn>\
             <FieldDefn index=\"1\"><Name>C</Name><Type>0</Type><Usage>1</Usage></FieldDefn>",
        );
        for i in 0..4_000usize {
            dense.push_str(&format!("<Row index=\"{i}\"><F>{i}</F><F>{}</F></Row>", i * 2));
        }
        dense.push_str("</GDALRasterAttributeTable>");
        let root = crate::drivers::vector::xml::parse(&dense).unwrap();
        let rat = parse_rat_xml(&root).unwrap().unwrap();
        assert_eq!(rat.row_count(), 4_000);
        assert_eq!(rat.rows[0], vec![RatValue::Integer(0), RatValue::Integer(0)]);
        assert_eq!(rat.rows[3_999], vec![RatValue::Integer(3_999), RatValue::Integer(7_998)]);
    }
}
