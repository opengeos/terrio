// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/hdf5/hdf5dataset.cpp
//     frmts/hdf5/hdf5imagedataset.cpp
// No code is translated from these sources.

//! HDF5 rasters, read with the pure-Rust `hdf5-reader` crate as GDAL's HDF5 driver reads them.
//!
//! A file is a container of subdatasets: every two- or three-dimensional dataset of a numeric
//! type, named `HDF5:"file.h5"://group/dataset` (paths with GDAL's leading double slash, spaces
//! turned into underscores) and listed in the order GDAL lists them (groups walked depth first,
//! children by name). A file with one such dataset opens it directly; one with several opens the
//! first and lists them all as `SUBDATASET_N_NAME`/`SUBDATASET_N_DESC` metadata, with the
//! attributes of its groups and datasets as `group_subgroup_attribute` items, as `gdalinfo` shows
//! them.
//!
//! A subdataset's first dimension is its bands when it has three; `_FillValue` is its nodata
//! value; its attributes are reported as metadata. Georeferencing follows GDAL's generic case: the
//! CF `grid_mapping` variable of a two-dimensional dataset (with NISAR's `epsg_code`, and NISAR's
//! `xCoordinates`/`yCoordinates` for the geotransform). Product-specific georeferencing (HDF-EOS
//! grids and swaths, COSMO-SkyMed, ODIM, GCPs from latitude and longitude arrays) is not read.

use super::common::{self, Interleave, Layout};
#[cfg(any(unix, windows))]
use super::hdf5_contiguous::{Contiguous, SharedFile};
use super::hdfeos::{Eos, FieldKind};
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};
use hdf5_reader::messages::datatype::{Datatype, StringSize, VarLenKind};
use hdf5_reader::{Attribute, ByteOrder, Hdf5File};
use std::path::Path;

/// GDAL truncates long numeric metadata values (`MAX_METADATA_LEN`).
const MAX_METADATA_LEN: usize = 32768;

fn err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("{}: {e}", crate::vfs::shown_path(path)))
}

/// Parses GDAL's subdataset syntax, `HDF5:"file.h5"://path/dataset` (or with the file unquoted):
/// `(file, dataset path)`.
pub(crate) fn parse_subdataset(s: &str) -> Option<(String, String)> {
    let rest = s.get(..5).filter(|p| p.eq_ignore_ascii_case("HDF5:")).map(|_| &s[5..])?;
    if let Some(quoted) = rest.strip_prefix('"') {
        let (file, var) = quoted.split_once("\":")?;
        return Some((file.to_string(), var.to_string()));
    }
    // An unquoted name: the dataset path starts at the first `:/` (a Windows drive letter, `C:\`,
    // is followed by a backslash).
    let at = rest.find(":/")?;
    Some((rest[..at].to_string(), rest[at + 1..].to_string()))
}

/// The extensions of the formats whose drivers read a file even when it is HDF5 inside: GDAL's HDF5
/// driver leaves them to the others.
pub(crate) const OTHER_DRIVERS: &[&str] = &["nc", "cdf", "nc2", "nc3", "nc4", "grd", "gmac", "kea", "bag"];

/// Whether a file is HDF5 and, as GDAL decides between its drivers, not one for another: netCDF-4
/// files carry netCDF's extensions, and KEA and BAG files (HDF5 too) have drivers of their own.
pub(crate) fn is_hdf5(path: &Path) -> bool {
    let other_driver = path.extension().and_then(|e| e.to_str()).is_some_and(|e| OTHER_DRIVERS.iter().any(|n| e.eq_ignore_ascii_case(n)));
    !other_driver && has_signature(path)
}

/// Whether a file starts with the HDF5 signature (at offset 0, or 512, 1024, 2048... after a user
/// block).
pub(crate) fn has_signature(path: &Path) -> bool {
    signature_offset(path).is_some()
}

/// Where the HDF5 signature is: 0, or 512, 1024, 2048... after a user block.
fn signature_offset(path: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let mut offset = 0u64;
    for _ in 0..20 {
        let mut b = [0u8; 8];
        if f.seek(SeekFrom::Start(offset)).is_err() || f.read_exact(&mut b).is_err() {
            return None;
        }
        if b == *b"\x89HDF\r\n\x1a\n" {
            return Some(offset);
        }
        offset = if offset == 0 { 512 } else { offset * 2 };
    }
    None
}

/// Opens an HDF5 file. `hdf5-reader` (0.13.0, `Hdf5File::from_storage_impl`) locates the
/// superblock after any user block (as JPSS products have) and wraps the file handle in an
/// offset-aware storage (`OffsetStorage`) without copying the file.
/// On targets without positional file storage (such as WASI), user-block files fall back to
/// transferring the read file bytes into an owned buffer.
pub(crate) fn open_file(path: &Path) -> Result<Hdf5File> {
    #[cfg(not(any(unix, windows)))]
    if let Some(offset) = signature_offset(path)
        && offset > 0
    {
        let bytes = std::fs::read(path).map_err(|e| err(path, e))?;
        return Hdf5File::from_vec(bytes).map_err(|e| err(path, e));
    }
    Hdf5File::open(path).map_err(|e| err(path, e))
}

/// Opens an HDF5 file from an already-open storage handle without reopening `path`.
pub(crate) fn open_storage(storage: hdf5_reader::storage::DynStorage, path: &Path) -> Result<Hdf5File> {
    Hdf5File::from_storage(storage).map_err(|e| err(path, e))
}

/// A numeric HDF5 type, as GDAL maps the native type of a dataset.
#[derive(Debug, Clone, Copy, PartialEq)]
struct NumType {
    data_type: DataType,
    /// A 16-bit float, read as Float32.
    half: bool,
    little_endian: bool,
    /// For a complex type (a compound of a real and an imaginary member of the same type, as GDAL
    /// reads it): the byte offsets of the imaginary part, and the size of an element.
    complex: Option<(usize, usize)>,
}

impl NumType {
    /// The size in bytes of one element (or of one part of a complex element) in the file.
    fn part_size(self) -> usize {
        if self.half { 2 } else { self.data_type.size_bytes() }
    }

    /// The size in bytes of one element in the file.
    fn element_size(self) -> usize {
        self.complex.map_or(self.part_size(), |(_, size)| size)
    }
}

/// The type of a dataset's pixels: a numeric type, or a complex type as GDAL's `GetDataType()`
/// recognizes compounds (two members of the same type, named `r...` and `i...`: `CInt16`,
/// `CInt32`, `CFloat32` from 16- and 32-bit floats, `CFloat64`).
fn pixel_type(dt: &Datatype) -> Option<NumType> {
    let Datatype::Compound { size, fields } = dt else { return num_type(dt) };
    let [re, im] = fields.as_slice() else { return None };
    let first = |n: &str, c: char| n.chars().next().is_some_and(|f| f.eq_ignore_ascii_case(&c));
    if !first(&re.name, 'r') || !first(&im.name, 'i') || re.byte_offset != 0 {
        return None;
    }
    let t = num_type(&re.datatype)?;
    let part = t.part_size();
    // `hdf5-reader` misreads the members after the first of version 1 and 2 compound types (it
    // pads their names from the start of the message, not of the name): a second member at
    // offset 0 is such a misreading, of the second half of the element.
    let misread = im.byte_offset == 0 && *size as usize == 2 * part;
    if im.datatype != re.datatype && !misread {
        return None;
    }
    let im_offset = if misread { part } else { im.byte_offset as usize };
    let size = *size as usize;
    if part > size || im_offset.checked_add(part).is_none_or(|end| end > size) {
        return None;
    }
    let supported = t.half || matches!(t.data_type, DataType::I16 | DataType::I32 | DataType::F32 | DataType::F64);
    supported.then_some(NumType { complex: Some((im_offset, size)), ..t })
}

fn num_type(dt: &Datatype) -> Option<NumType> {
    let (data_type, half, order) = match dt {
        Datatype::FixedPoint { size, signed, byte_order } => {
            let t = match (size, signed) {
                (1, true) => DataType::I8,
                (1, false) => DataType::U8,
                (2, true) => DataType::I16,
                (2, false) => DataType::U16,
                (4, true) => DataType::I32,
                (4, false) => DataType::U32,
                (8, true) => DataType::I64,
                (8, false) => DataType::U64,
                _ => return None,
            };
            (t, false, *byte_order)
        }
        Datatype::FloatingPoint { size: 2, byte_order } => (DataType::F32, true, *byte_order),
        Datatype::FloatingPoint { size: 4, byte_order } => (DataType::F32, false, *byte_order),
        Datatype::FloatingPoint { size: 8, byte_order } => (DataType::F64, false, *byte_order),
        _ => return None,
    };
    Some(NumType { data_type, half, little_endian: order == ByteOrder::LittleEndian, complex: None })
}

/// GDAL's description of a type (`HDF5Dataset::GetDataTypeName()`, with C's `char` signed).
fn type_description(t: NumType) -> String {
    let base = base_type_description(t);
    if t.complex.is_some() { format!("complex, {base}") } else { base.to_string() }
}

fn base_type_description(t: NumType) -> &'static str {
    if t.half {
        return "16-bit floating-point";
    }
    match t.data_type {
        DataType::I8 => "8-bit character",
        DataType::U8 => "8-bit unsigned character",
        DataType::I16 => "16-bit integer",
        DataType::U16 => "16-bit unsigned integer",
        DataType::I32 => "32-bit integer",
        DataType::U32 => "32-bit unsigned integer",
        DataType::I64 => "64-bit integer",
        DataType::U64 => "64-bit unsigned integer",
        DataType::F32 => "32-bit floating-point",
        DataType::F64 => "64-bit floating-point",
    }
}

/// An attribute's value as GDAL's HDF5 driver writes it in metadata. `None` for variable-length
/// sequences, which GDAL skips; types it does not convert (compounds, enumerations, references)
/// are empty.
fn attr_value(a: &Attribute) -> Option<String> {
    match &a.datatype {
        Datatype::VarLen { kind: VarLenKind::String, .. } | Datatype::String { size: StringSize::Variable, .. } => {
            Some(a.read_strings().unwrap_or_default().join(" "))
        }
        Datatype::VarLen { .. } => None,
        Datatype::String { .. } => {
            // The whole storage read as one C string: up to the first NUL.
            let bytes = a.raw_data.split(|b| *b == 0).next().unwrap_or_default();
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        dt => {
            let Some(t) = num_type(dt) else { return Some(String::new()) };
            let size = t.data_type.size_bytes() / if t.half { 2 } else { 1 };
            let mut out = String::new();
            for (i, chunk) in a.raw_data.chunks_exact(size).enumerate() {
                if out.len() > MAX_METADATA_LEN {
                    break;
                }
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(&format_number(chunk, t));
            }
            Some(out)
        }
    }
}

/// One value, formatted as GDAL formats it (`%d`, `%u`, `%.8g` for floats, `%.15g` for doubles).
fn format_number(b: &[u8], t: NumType) -> String {
    macro_rules! get {
        ($t:ty) => {{
            let a = b.try_into().unwrap_or_default();
            if t.little_endian { <$t>::from_le_bytes(a) } else { <$t>::from_be_bytes(a) }
        }};
    }
    if t.half {
        return common::fmt_g(half_to_f32(get!(u16)) as f64, 8);
    }
    match t.data_type {
        DataType::I8 => get!(i8).to_string(),
        DataType::U8 => get!(u8).to_string(),
        DataType::I16 => get!(i16).to_string(),
        DataType::U16 => get!(u16).to_string(),
        DataType::I32 => get!(i32).to_string(),
        DataType::U32 => get!(u32).to_string(),
        DataType::I64 => get!(i64).to_string(),
        DataType::U64 => get!(u64).to_string(),
        DataType::F32 => common::fmt_g(get!(f32) as f64, 8),
        DataType::F64 => common::fmt_g(get!(f64), 15),
    }
}

/// A single-valued numeric attribute as a double (GDAL's `GH5_FetchAttribute()`).
fn attr_f64(attrs: &[Attribute], name: &str) -> Option<f64> {
    let a = attrs.iter().find(|a| a.name == name)?;
    if a.shape.iter().try_fold(1u64, |n, d| n.checked_mul(*d)) != Some(1) {
        return None;
    }
    value_f64(&a.raw_data, num_type(&a.datatype)?)
}

fn value_f64(b: &[u8], t: NumType) -> Option<f64> {
    macro_rules! get {
        ($t:ty) => {{
            let a = b.get(..size_of::<$t>())?.try_into().ok()?;
            (if t.little_endian { <$t>::from_le_bytes(a) } else { <$t>::from_be_bytes(a) }) as f64
        }};
    }
    if t.half {
        return Some(half_to_f32(get!(u16) as u16) as f64);
    }
    Some(match t.data_type {
        DataType::I8 => get!(i8),
        DataType::U8 => get!(u8),
        DataType::I16 => get!(i16),
        DataType::U16 => get!(u16),
        DataType::I32 => get!(i32),
        DataType::U32 => get!(u32),
        DataType::I64 => get!(i64),
        DataType::U64 => get!(u64),
        DataType::F32 => get!(f32),
        DataType::F64 => get!(f64),
    })
}

/// IEEE 754 half precision to single precision.
fn half_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let frac = (h & 0x3ff) as u32;
    let bits = match (exp, frac) {
        (0, 0) => sign,
        (0, mut f) => {
            // Subnormal: normalize.
            let mut e = 127 - 15 + 1;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((f & 0x3ff) << 13)
        }
        (0x1f, f) => sign | 0x7f80_0000 | (f << 13),
        (e, f) => sign | ((e + 127 - 15) << 23) | (f << 13),
    };
    f32::from_bits(bits)
}

/// A dataset found in the file.
struct Entry {
    /// The path as GDAL names it (`//group/dataset`, spaces turned into underscores).
    gdal_path: String,
    /// The path in the file (`/group/dataset`).
    path: String,
    shape: Vec<u64>,
    num_type: Option<NumType>,
}

/// What a walk of the file collects.
#[derive(Default)]
struct Walk {
    datasets: Vec<Entry>,
    /// The metadata of the container (`gdalinfo file.h5`): every group's attributes and those of
    /// the datasets of a supported type.
    container_metadata: Vec<(String, String)>,
    /// The metadata of a subdataset: every group's attributes.
    group_metadata: Vec<(String, String)>,
    /// The addresses of the groups walked.
    visited: std::collections::HashSet<u64>,
}

/// Sets a metadata item, replacing an earlier one with the same key in place (`CSLSetNameValue`).
fn set_item(md: &mut Vec<(String, String)>, key: String, value: String) {
    match md.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key)) {
        Some(item) => item.1 = value,
        None => md.push((key, value)),
    }
}

/// The metadata key prefix of an object: its GDAL path's components joined with underscores.
fn key_prefix(gdal_path: &str) -> String {
    gdal_path.split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("_")
}

/// Adds an object's attributes as metadata items (`HDF5Dataset::CreateMetadata()`).
fn add_attributes(md: &mut Vec<(String, String)>, prefix: &str, attrs: &[Attribute]) {
    for a in attrs {
        let Some(value) = attr_value(a) else { continue };
        let mut key = prefix.to_string();
        for token in a.name.split(' ').filter(|s| !s.is_empty()) {
            if !key.is_empty() {
                key.push('_');
            }
            key.push_str(token);
        }
        set_item(md, key, value);
    }
}

/// GDAL's path of a child: `//a/b` (the root is `/`), with spaces turned into underscores.
fn gdal_child_path(parent: &str, name: &str) -> String {
    let path = format!("{}/{name}", if parent == "/" { "/" } else { parent });
    path.split(' ').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("_")
}

fn walk_group(g: &hdf5_reader::group::Group, path: &str, gdal_path: &str, w: &mut Walk, depth: usize) -> Result<()> {
    // Hard links can make groups their own descendants: each group is walked once, as GDAL skips
    // the groups it has seen.
    if depth > 64 || !w.visited.insert(g.address()) {
        return Ok(());
    }
    let leaf = |n: &str| n.rsplit('/').next().unwrap_or(n).to_string();
    let (groups, datasets) = g.members().map_err(|e| Error::InvalidData(e.to_string()))?;
    // Children by name, as `H5Giterate()` visits them.
    enum Child {
        Group(hdf5_reader::group::Group),
        Dataset(Box<hdf5_reader::Dataset>),
    }
    let mut children: Vec<(String, Child)> = groups.into_iter().map(|c| (leaf(c.name()), Child::Group(c))).collect();
    children.extend(datasets.into_iter().map(|d| (leaf(d.name()), Child::Dataset(Box::new(d)))));
    children.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, child) in children {
        let child_path = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
        let child_gdal = gdal_child_path(gdal_path, &name);
        match child {
            Child::Group(c) => walk_group(&c, &child_path, &child_gdal, w, depth + 1)?,
            Child::Dataset(d) => {
                let t = pixel_type(d.dtype());
                if t.is_some() {
                    add_attributes(&mut w.container_metadata, &key_prefix(&child_gdal), &d.attributes());
                }
                w.datasets.push(Entry { gdal_path: child_gdal, path: child_path, shape: d.shape().to_vec(), num_type: t });
            }
        }
    }
    let attrs = g.attributes().map_err(|e| Error::InvalidData(e.to_string()))?;
    let prefix = key_prefix(gdal_path);
    add_attributes(&mut w.container_metadata, &prefix, &attrs);
    add_attributes(&mut w.group_metadata, &prefix, &attrs);
    Ok(())
}

fn walk(f: &Hdf5File) -> Result<Walk> {
    let root = f.root_group().map_err(|e| Error::InvalidData(e.to_string()))?;
    let mut w = Walk::default();
    walk_group(&root, "/", "/", &mut w, 0)?;
    Ok(w)
}

/// The largest HDF-EOS5 structure text read, in bytes (`docs/formats.md`).
const EOS_STRUCT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// The HDF-EOS5 structure of a file (`HDFEOS INFORMATION/StructMetadata.0`), when it has one
/// that describes grids or swaths.
fn eos_structure(f: &Hdf5File, path: &Path) -> Result<Option<Eos>> {
    let Ok(d) = f.dataset("/HDFEOS INFORMATION/StructMetadata.0") else { return Ok(None) };
    let Datatype::String { size: StringSize::Fixed(size), .. } = d.dtype() else { return Ok(None) };
    if !d.shape().is_empty() {
        return Ok(None);
    }
    // Structure text is metadata, not raster data. Bound it even on systems where the
    // physical-memory limit is unavailable, before the reader expands a fill-only string.
    let within_limit = usize::try_from(*size).is_ok_and(|size| size <= EOS_STRUCT_MAX_BYTES);
    if !within_limit {
        return Err(Error::ResourceLimit(format!("{}: HDF-EOS5 structure text exceeds 16 MiB", crate::vfs::shown_path(path))));
    }
    let Ok(raw) = d.read_raw_bytes() else { return Ok(None) };
    let text = raw.split(|b| *b == 0).next().unwrap_or_default();
    Ok(Eos::parse(&String::from_utf8_lossy(text)))
}

/// The subdatasets of a file, `(name, description)`, as GDAL lists them: the datasets of two or
/// three dimensions of a numeric (or complex) type, swath fields described by their dimensions'
/// names.
fn subdatasets(w: &Walk, file: &str, eos: Option<&Eos>) -> Vec<(String, String)> {
    w.datasets
        .iter()
        .filter_map(|e| {
            let t = e.num_type?;
            if !(2..=3).contains(&e.shape.len()) || e.shape.iter().any(|d| *d > i32::MAX as u64) {
                return None;
            }
            let dims = eos
                .and_then(|eos| eos.field(&e.gdal_path, e.shape.len()))
                .and_then(|f| f.swath_description())
                .unwrap_or_else(|| e.shape.iter().map(u64::to_string).collect::<Vec<_>>().join("x"));
            Some((format!("HDF5:\"{file}\":{}", e.gdal_path), format!("[{dims}] {} ({})", e.gdal_path, type_description(t))))
        })
        .collect()
}

/// Reads an HDF5 dataset as a raster: the one named by `subdataset` (a GDAL path such as
/// `//group/dataset`), or the file's only subdataset, or its first one (listing them all).
/// `name` is the file as given, used to name the subdatasets.
pub(crate) fn read(path: &Path, name: &str, subdataset: Option<&str>) -> Result<RasterDataset> {
    read_file(&open_file(path)?, path, name, subdataset)
}

/// Where the HDF5 signature is in bytes: 0, or 512, 1024, 2048... after a user block.
pub(crate) fn signature_offset_in(b: &[u8]) -> Option<usize> {
    let mut offset = 0usize;
    for _ in 0..20 {
        if b.get(offset..offset + 8)? == b"\x89HDF\r\n\x1a\n" {
            return Some(offset);
        }
        offset = if offset == 0 { 512 } else { offset * 2 };
    }
    None
}

/// Opens an HDF5 file held in memory (after its user block, when it has one).
pub(crate) fn open_bytes(mut bytes: Vec<u8>, name: &str) -> Result<Hdf5File> {
    let offset = signature_offset_in(&bytes).ok_or_else(|| err(Path::new(name), "not an HDF5 file"))?;
    bytes.drain(..offset);
    Hdf5File::from_vec(bytes).map_err(|e| err(Path::new(name), e))
}

/// The root group's `File Type` attribute of an HDF5 file held in memory, when it has one (HEC-RAS
/// writes it): see [`root_file_type`]. Reads only the file's metadata, from a temporary copy of the
/// bytes.
#[cfg(feature = "hecras")]
pub(crate) fn root_file_type_in(bytes: &[u8]) -> Option<String> {
    root_file_type(&Hdf5File::from_bytes(&bytes[signature_offset_in(bytes)?..]).ok()?)
}

/// The largest root `File Type` attribute [`root_file_type`] decodes.
#[cfg(feature = "hecras")]
const FILE_TYPE_MAX_BYTES: usize = 4096;

/// The root group's `File Type` attribute, as h5py decodes it, when it is a single fixed-length
/// string of at most 4 KiB: a scalar, as HEC-RAS writes it, or a one-element array, which the
/// HEC-RAS engine accepts too. No other root attribute is decoded, and a `File Type` of any other
/// type, element count or size is `None`, so detection never decodes more than a few bytes of
/// metadata whatever the file stores.
#[cfg(feature = "hecras")]
pub(crate) fn root_file_type(f: &Hdf5File) -> Option<String> {
    use hdf5_reader::messages::datatype::StringPadding;
    let attributes = f.root_group().ok()?.raw_attributes().ok()?;
    let m = attributes.iter().find(|a| a.name() == "File Type")?.message();
    let Datatype::String { size: StringSize::Fixed(size), padding, .. } = &m.datatype else { return None };
    if m.raw_data.len() > FILE_TYPE_MAX_BYTES || m.raw_data.len() != usize::try_from(*size).ok()? {
        return None;
    }
    let mut bytes = m.raw_data.split(|b| *b == 0).next().unwrap_or_default();
    if *padding == StringPadding::SpacePad {
        bytes = bytes.trim_ascii_end();
    }
    String::from_utf8(bytes.to_vec()).ok()
}

/// The stored bytes of the root group's attribute values (a variable-length value counts its heap
/// reference), from the attribute messages, without decoding any of them. `path` names the file
/// in errors.
#[cfg(feature = "hecras")]
pub(crate) fn root_attribute_bytes(f: &Hdf5File, path: &Path) -> Result<usize> {
    let attributes = f.root_group().and_then(|g| g.raw_attributes()).map_err(|e| err(path, e))?;
    Ok(attributes.iter().fold(0usize, |n, a| n.saturating_add(a.message().raw_data.len())))
}

/// [`root_attribute_bytes`] of an HDF5 file held in memory. `name` names it in errors.
#[cfg(feature = "hecras")]
pub(crate) fn root_attribute_bytes_in(bytes: &[u8], name: &str) -> Result<usize> {
    let path = Path::new(name);
    let offset = signature_offset_in(bytes).ok_or_else(|| err(path, "not an HDF5 file"))?;
    root_attribute_bytes(&Hdf5File::from_bytes(&bytes[offset..]).map_err(|e| err(path, e))?, path)
}

/// Reads an HDF5 dataset held in memory as a raster: see [`read`]. `name` is the file name.
pub(crate) fn read_bytes(bytes: Vec<u8>, name: &str, subdataset: Option<&str>) -> Result<RasterDataset> {
    read_file(&open_bytes(bytes, name)?, Path::new(name), name, subdataset)
}

fn read_file(f: &Hdf5File, path: &Path, name: &str, subdataset: Option<&str>) -> Result<RasterDataset> {
    match read_selected(f, path, name, subdataset, false, false)? {
        Read::Whole(ds) | Read::Window(ds, _) => Ok(ds),
        Read::WholeFailed(e) => Err(e),
    }
}

/// What reading a dataset gives: the dataset whole, or without pixels and how to read them, or
/// the error of a native whole decode that already ran and failed during a lazy open.
enum Read {
    Whole(RasterDataset),
    Window(RasterDataset, Plan),
    WholeFailed(Error),
}

/// Where the pixels of a dataset are: the standard layout (columns last, rows before them, at
/// most one dimension of bands first) of a numeric type.
struct Plan {
    path: String,
    t: NumType,
    dimensions: usize,
    cols: usize,
    rows: usize,
    bands: usize,
    /// The bytes of the raw dataset and of its decoded pixels.
    whole_len: usize,
    output_len: usize,
}

/// A dataset of a local file opened to be read by window: see [`open_lazy`].
pub(crate) enum Opened {
    /// The dataset without pixels, and the reader of its windows.
    Window(Box<RasterDataset>, Box<Hdf5Window>),
    /// The dataset read whole: a layout the windows are not read from (complex or half-float
    /// values, geolocation arrays, an HDF-EOS field's own dimension order, more than three
    /// dimensions).
    Whole(Box<RasterDataset>),
    /// A dataset that could not be read by window already ran and failed its native whole decode.
    WholeFailed(Error),
}

/// Opens a dataset of a local file (by default the first) to be read by window: the pixels of a
/// window are read from the chunks (or the rows of a contiguous dataset) it covers alone. `keep`
/// is held as long as the reader, for the file a remote one was downloaded to.
pub(crate) fn open_lazy(path: &Path, name: &str, subdataset: Option<&str>, keep: Box<dyn Send + Sync>) -> Result<Opened> {
    // Read by window on Unix and Windows always; on targets without positional file storage (such
    // as WASI) only a file without a user block, since `open_file` copies a user-block file into
    // memory there: it is read whole so the copy is released after decoding instead of being
    // retained inside `Hdf5Window`.
    let by_window = cfg!(any(unix, windows)) || !signature_offset(path).is_some_and(|offset| offset > 0);
    #[cfg(any(unix, windows))]
    {
        // One open file for the metadata and the pixels, so that both are of the same file.
        let file = std::sync::Arc::new(std::fs::File::open(path).map_err(|e| err(path, hdf5_reader::error::Error::Io(e)))?);
        let storage = SharedFile::new(file.clone()).map_err(|e| err(path, hdf5_reader::error::Error::Io(e)))?;
        let f = open_storage(std::sync::Arc::new(storage), path)?;
        open_lazy_from(f, Some(file), path, name, subdataset, by_window, keep)
    }
    #[cfg(not(any(unix, windows)))]
    open_lazy_file(open_file(path)?, path, name, subdataset, by_window, keep)
}

/// [`open_lazy`] over an open file (a remote file's byte ranges, for one read in place). `path` only
/// names the file in messages.
pub(crate) fn open_lazy_file(
    f: Hdf5File,
    path: &Path,
    name: &str,
    subdataset: Option<&str>,
    by_window: bool,
    keep: Box<dyn Send + Sync>,
) -> Result<Opened> {
    open_lazy_from(f, None, path, name, subdataset, by_window, keep)
}

/// [`open_lazy_file`], with the local file `f` was opened from, when it is one.
fn open_lazy_from(
    f: Hdf5File,
    file: Option<std::sync::Arc<std::fs::File>>,
    path: &Path,
    name: &str,
    subdataset: Option<&str>,
    by_window: bool,
    keep: Box<dyn Send + Sync>,
) -> Result<Opened> {
    match read_selected(&f, path, name, subdataset, by_window, true)? {
        Read::Window(ds, plan) => {
            let dataset = f.dataset(&plan.path).map_err(|e| err(path, e))?;
            let inputs = vec![name.to_string()];
            #[cfg(any(unix, windows))]
            let contiguous = file
                // A plan can cover fewer values than the dataset (one band over a 3-D swath dataset).
                .filter(|_| {
                    dataset_bytes(&[plan.cols, plan.rows, plan.bands], Some(plan.t.element_size()), &plan.path).ok() == Some(plan.whole_len)
                })
                .and_then(|file| Contiguous::new(&f, &dataset, plan.whole_len, file));
            #[cfg(not(any(unix, windows)))]
            let _ = file;
            let mut window = Hdf5Window {
                inner: std::sync::Arc::new(Hdf5WindowInner {
                    dataset,
                    #[cfg(any(unix, windows))]
                    contiguous,
                    _file: f,
                    path: path.to_path_buf(),
                    plan,
                    _keep: keep,
                }),
                inputs,
            };
            // The first pixel, and (when that pixel fell in an unwritten fill-value chunk) the first
            // written chunk in chunk-index order, are decoded at open so unsupported filters fail
            // here where whole-read fallbacks apply, without decoding a large uncached first chunk
            // twice or walking the chunk index when the pixel read already decoded a written chunk.
            let before = window.inner.dataset.chunk_cache_stats();
            crate::cog::WindowSource::read(&mut window, 0, crate::Window { x: 0, y: 0, width: 1, height: 1 }, &[1])?;
            let after = window.inner.dataset.chunk_cache_stats();
            let decoded_written_chunk = after.misses > before.misses || after.hits > before.hits;
            match classify_chunk_probe(&window.inner.dataset) {
                ChunkProbe::NotChunked => {
                    // Probe the final stored sample of a non-chunked (contiguous) dataset so a
                    // truncated contiguous span fails at open, as the whole read fails, without
                    // reading the whole dataset or refusing an unallocated fill-only one.
                    let last_x = window.inner.plan.cols - 1;
                    let last_y = window.inner.plan.rows - 1;
                    let last_band = window.inner.plan.bands;
                    if (last_x, last_y, last_band) != (0, 0, 1) {
                        crate::cog::WindowSource::read(
                            &mut window,
                            0,
                            crate::Window { x: last_x, y: last_y, width: 1, height: 1 },
                            &[last_band],
                        )?;
                    }
                }
                ChunkProbe::FirstChunk if !decoded_written_chunk => {
                    probe_first_chunk(&window.inner.dataset, path)?;
                }
                ChunkProbe::FirstChunk | ChunkProbe::Skip => {}
            }
            Ok(Opened::Window(Box::new(ds), Box::new(window)))
        }
        Read::Whole(ds) => Ok(Opened::Whole(Box::new(ds))),
        Read::WholeFailed(e) => Ok(Opened::WholeFailed(e)),
    }
}

/// The most chunks of a dataset whose first written chunk in chunk-index order is decoded at open:
/// finding it walks the dataset's chunk index (about 4 ms for this many, 21 ms for 100,000 in a
/// many-chunk fixture), which a window read does not. A dataset with more chunks is checked by its
/// first pixel alone.
const MAX_PROBED_CHUNKS: u64 = 16_384;

/// How an HDF5 or netCDF-4 dataset should be probed at open after the first-pixel read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkProbe {
    /// Non-chunked (contiguous or compact) layout: check the final stored sample instead of chunks.
    NotChunked,
    /// Chunked dataset within [`MAX_PROBED_CHUNKS`]: probe the first written chunk if needed.
    FirstChunk,
    /// Chunked dataset above [`MAX_PROBED_CHUNKS`]: skip walking the chunk index at open.
    Skip,
}

/// Classifies `dataset` for open-time probing without decoding any chunk bytes.
fn classify_chunk_probe(dataset: &hdf5_reader::dataset::Dataset) -> ChunkProbe {
    let Some(chunk) = dataset.chunks() else {
        return ChunkProbe::NotChunked;
    };
    let count = dataset
        .shape()
        .iter()
        .zip(&chunk)
        .try_fold(1u64, |n, (&size, &chunk)| n.checked_mul(size.div_ceil(u64::from(chunk).max(1))))
        .unwrap_or(u64::MAX);
    if count <= MAX_PROBED_CHUNKS { ChunkProbe::FirstChunk } else { ChunkProbe::Skip }
}

/// Decodes the first written chunk in chunk-index order of a chunked dataset, so that a filter the
/// reader lacks is refused at open (a dataset whose first chunk holds its fill value passes a
/// first-pixel read). Contiguous datasets, and datasets of more than [`MAX_PROBED_CHUNKS`] chunks,
/// are not probed; any other failure, an unreadable chunk index included, is the open's.
fn probe_first_chunk(dataset: &hdf5_reader::dataset::Dataset, path: &Path) -> Result<()> {
    if classify_chunk_probe(dataset) != ChunkProbe::FirstChunk {
        return Ok(());
    }
    if let Some(first) = dataset.iter_chunks().map_err(|e| err(path, e))?.next() {
        first.map_err(|e| err(path, e))?;
    }
    Ok(())
}

/// Classifies dataset `/name` in an already-open HDF5/netCDF-4 storage handle for open-time
/// probing without decoding any chunk bytes or reopening `path`.
pub(crate) fn chunk_probe_in_storage(storage: hdf5_reader::storage::DynStorage, path: &Path, name: &str) -> Result<ChunkProbe> {
    let file = open_storage(storage, path)?;
    Ok(classify_chunk_probe(&file.dataset(&format!("/{name}")).map_err(|e| err(path, e))?))
}

fn read_selected(
    f: &Hdf5File,
    path: &Path,
    name: &str,
    subdataset: Option<&str>,
    by_window: bool,
    report_whole_failure: bool,
) -> Result<Read> {
    let w = walk(f)?;
    let eos = eos_structure(f, path)?;
    let subs = subdatasets(&w, name, eos.as_ref());
    let (entry, metadata) = match subdataset {
        Some(s) => {
            let e = w
                .datasets
                .iter()
                .find(|e| e.gdal_path.eq_ignore_ascii_case(s) || e.path == s)
                .ok_or_else(|| err(path, format!("no dataset '{s}'")))?;
            (e, None)
        }
        None => {
            let first = subs.first().ok_or_else(|| err(path, "no dataset of two or three dimensions"))?;
            let gdal_path = first.0.rsplit_once("\":").map(|(_, p)| p).unwrap_or_default();
            let e = w.datasets.iter().find(|e| e.gdal_path == gdal_path).ok_or_else(|| err(path, "dataset not found"))?;
            if subs.len() == 1 {
                (e, None)
            } else {
                let mut md = w.container_metadata.clone();
                for (i, (n, d)) in subs.iter().enumerate() {
                    md.push((format!("SUBDATASET_{}_NAME", i + 1), n.clone()));
                    md.push((format!("SUBDATASET_{}_DESC", i + 1), d.clone()));
                }
                (e, Some(md))
            }
        }
    };
    read_dataset(f, path, name, &w, eos.as_ref(), entry, metadata, by_window, report_whole_failure)
}

/// Whether `x`, `y` and `other` name distinct dimensions of `shape` (columns, rows and bands).
fn valid_layout(shape: &[usize], x: usize, y: Option<usize>, other: Option<usize>) -> bool {
    let nd = shape.len();
    x < nd && y.is_none_or(|y| y < nd && y != x) && other.is_none_or(|o| o < nd && o != x && Some(o) != y)
}

/// Reorders the elements of an array into bands, rows and columns: `x`, `y` and `other` are the
/// dimensions of the columns, rows and bands (rows of 1 without `y`, one band without `other`).
/// Refused (`InvalidData`) when they are not distinct dimensions of `shape` or `raw` is shorter
/// than it, and an `OutOfMemory` error when the reordered elements cannot be allocated.
fn to_bsq(raw: &[u8], shape: &[usize], element: usize, x: usize, y: Option<usize>, other: Option<usize>) -> Result<Vec<u8>> {
    let short = || Error::InvalidData("dataset shorter than its shape".into());
    if !valid_layout(shape, x, y, other) {
        return Err(Error::InvalidData("its dimensions do not name distinct columns, rows and bands".into()));
    }
    let nd = shape.len();
    let mut strides = vec![1usize; nd];
    let too_large = || Error::ResourceLimit(format!("an array of shape {shape:?} has too many elements"));
    for d in (0..nd.saturating_sub(1)).rev() {
        strides[d] = strides[d + 1].checked_mul(shape[d + 1]).ok_or_else(too_large)?;
    }
    if shape.iter().try_fold(element, |n, d| n.checked_mul(*d)).ok_or_else(too_large)? > raw.len() {
        return Err(short());
    }
    // Distinct dimensions: every element gathered lies within the shape, so within `raw`.
    let (cols, rows, bands) = (shape[x], y.map_or(1, |y| shape[y]), other.map_or(1, |o| shape[o]));
    let mut out = Vec::new();
    fallible::reserve(&mut out, cols * rows * bands * element, "an HDF5 array reordered into bands")?;
    for b in 0..bands {
        for r in 0..rows {
            let base = other.map_or(0, |o| b * strides[o]) + y.map_or(0, |y| r * strides[y]);
            if strides[x] == 1 {
                out.extend_from_slice(raw.get(base * element..(base + cols) * element).ok_or_else(short)?);
            } else {
                for c in 0..cols {
                    let i = (base + c * strides[x]) * element;
                    out.extend_from_slice(raw.get(i..i + element).ok_or_else(short)?);
                }
            }
        }
    }
    Ok(out)
}

/// Decodes elements of a numeric type laid out band by band.
fn decode_parts(raw: &[u8], t: NumType, cols: usize, rows: usize, bands: usize) -> Result<RasterData> {
    if t.half {
        let v: Vec<f32> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| half_to_f32(if t.little_endian { u16::from_le_bytes(*c) } else { u16::from_be_bytes(*c) }))
            .collect();
        return Ok(RasterData::F32(v));
    }
    let layout = Layout {
        cols,
        rows,
        bands,
        data_type: t.data_type,
        little_endian: t.little_endian,
        interleave: Interleave::Bsq,
        offset: 0,
        bottom_up: false,
    };
    common::decode(raw, &layout)
}

#[allow(clippy::too_many_arguments)]
fn read_dataset(
    f: &Hdf5File,
    path: &Path,
    name: &str,
    w: &Walk,
    eos: Option<&Eos>,
    e: &Entry,
    metadata: Option<Vec<(String, String)>>,
    by_window: bool,
    report_whole_failure: bool,
) -> Result<Read> {
    let shown = crate::vfs::shown_path(path);
    let t = e.num_type.ok_or_else(|| Error::Unsupported(format!("{shown}: {}: unsupported HDF5 data type", e.path)))?;
    let ds = f.dataset(&e.path).map_err(|e| err(path, e))?;
    let element = t.element_size();
    // This must precede read_raw_bytes: a tiny fill-only file can declare terabytes.
    // Also bound the expanded output (Float16 and complex pixels can grow on decode).
    let output_element = t.data_type.size_bytes().checked_mul(if t.complex.is_some() { 2 } else { 1 });
    let dataset_name = format!("{shown}: {}", e.path);
    let shape: Vec<usize> = e
        .shape
        .iter()
        .map(|d| usize::try_from(*d))
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| Error::ResourceLimit(format!("{dataset_name}: dimensions exceed the address space")))?;
    // The sizes of the whole dataset, which only a whole read must hold: a window of a dataset larger
    // than the memory is read, and a whole read is refused (below, and in `Hdf5Window::read`).
    let whole_len = dataset_bytes(&shape, Some(element), &dataset_name)?;
    let output_len = dataset_bytes(&shape, output_element, &dataset_name)?;
    let nd = shape.len();
    if nd == 0 {
        return Err(err(path, format!("{} is a scalar", e.path)));
    }
    // GDAL's layout: the last two dimensions are the rows and columns, the first of three the
    // bands; HDF-EOS5 fields say which of their dimensions are which.
    let field = eos.and_then(|eos| eos.field(&e.gdal_path, nd));
    let (mut x, mut y, mut other) = (nd - 1, (nd >= 2).then(|| nd - 2), (nd == 3).then_some(0));
    let mut grid = None;
    let mut swath_geolocation = None;
    match field.map(|f| (f, &f.kind)) {
        Some((f, FieldKind::Grid(g))) => {
            if let Some(fx) = f.x {
                x = fx;
            }
            if f.y.is_some() {
                y = f.y;
            }
            if f.other.is_some() {
                other = f.other;
            }
            grid = Some(g);
        }
        Some((f, FieldKind::Swath(geolocation))) if f.x.is_some() && f.y.is_some() => {
            x = f.x.unwrap_or(x);
            y = f.y;
            other = f.other;
            swath_geolocation = geolocation.as_ref();
        }
        _ => {}
    }
    // COSMO-SkyMed single-look complex products (SCS): rows, columns, then the I and Q bands.
    let csk = csk_product(w).filter(|_| !e.gdal_path.contains("QLK") && !name.contains("QLK"));
    if field.is_none() && nd == 3 && csk.as_deref().is_some_and(|p| starts_with_ci(p, "SCS")) {
        (x, y, other) = (1, Some(0), Some(2));
    }
    // A field whose dimension list leaves its columns, rows or bands on the same dimension (no
    // `XDim`, say) is refused: its layout is unknown. GDAL 3.13.3 reports a `(Band, Foo, YDim)`
    // field of 1 x 1 x 10 values as 10 x 10 and reads zeros.
    if !valid_layout(&shape, x, y, other) {
        return Err(err(path, format!("{}: its dimensions do not name distinct columns, rows and bands", e.path)));
    }
    let (cols, rows, bands) = (shape[x], y.map_or(1, |y| shape[y]), other.map_or(1, |o| shape[o]));
    // What the dataset declares, before it is read (see `crate::declared`): a complex band is two
    // parts.
    let raster_bands = crate::declared::component_band_count(bands, t.complex.is_some())?;
    crate::declared::check(cols, rows, raster_bands, t.data_type, t.complex.is_some())?;
    let standard = x == nd - 1 && y == nd.checked_sub(2) && (other.is_none() || other == Some(0));
    // A dataset in the standard layout of a plain numeric type opened to be read by window is
    // read from the chunks (or rows) a window covers: nothing is read whole here.
    let window_plan = (by_window && standard && t.complex.is_none() && !t.half && swath_geolocation.is_none() && matches!(nd, 2 | 3))
        .then(|| Plan { path: e.path.clone(), t, dimensions: nd, cols, rows, bands, whole_len, output_len });
    let (data, raster_bands) = if window_plan.is_some() {
        (None, raster_bands)
    } else {
        let decode_whole = || -> Result<(RasterData, usize)> {
            // Bound every simultaneously live pixel buffer before the first whole read. Using the
            // whole shape for the selected output conservatively covers omitted dimensions too.
            checked_dataset_bytes(&shape, Some(element), &dataset_name)?;
            checked_dataset_bytes(&shape, output_element, &dataset_name)?;
            let reordered = if standard { 0 } else { whole_len };
            let parts = if t.complex.is_some() { checked_dataset_bytes(&shape, t.part_size().checked_mul(2), &dataset_name)? } else { 0 };
            checked_peak_bytes(&[whole_len, reordered, parts, output_len], fallible::usable_memory(), &dataset_name)?;
            let raw = ds.read_raw_bytes().map_err(|e| err(path, e))?;
            // The whole dataset: a layout other than GDAL's is gathered with the strides of its shape.
            let whole = raw.get(..whole_len).ok_or_else(|| err(path, "dataset shorter than its shape"))?;
            let n = fallible::len(&[cols, rows, bands], "an HDF5 raster")?;
            let ordered = if standard {
                // Columns, rows and bands are distinct dimensions: they hold at most the whole dataset.
                std::borrow::Cow::Borrowed(whole.get(..n * element).ok_or_else(|| err(path, "dataset shorter than its shape"))?)
            } else {
                // Refusals of the data name the file; allocation and resource refusals stay as they are.
                let ordered = to_bsq(whole, &shape, element, x, y, other).map_err(|failure| match failure {
                    Error::InvalidData(m) => err(path, format!("{}: {m}", e.path)),
                    failure => failure,
                })?;
                std::borrow::Cow::Owned(ordered)
            };
            match t.complex {
                // Complex elements: each band becomes its real parts then its imaginary parts.
                Some((im, size)) => {
                    let part = t.part_size();
                    let plane = cols * rows;
                    let mut parts = Vec::with_capacity(n * 2 * part);
                    for b in 0..bands {
                        for offset in [0, im] {
                            for i in 0..plane {
                                let at = (b * plane + i) * size + offset;
                                parts.extend_from_slice(&ordered[at..at + part]);
                            }
                        }
                    }
                    Ok((decode_parts(&parts, t, cols, rows, raster_bands)?, raster_bands))
                }
                None => Ok((decode_parts(&ordered, t, cols, rows, bands)?, bands)),
            }
        };
        match decode_whole() {
            Ok((pixels, count)) => (Some(pixels), count),
            Err(e) if report_whole_failure => return Ok(Read::WholeFailed(e)),
            Err(e) => return Err(e),
        }
    };
    let attrs = ds.attributes();
    let nodata = if t.complex.is_some() { None } else { attr_f64(&attrs, "_FillValue") };
    let (mut gt, mut crs) = (None, None);
    if let Some(g) = grid {
        gt = g.geo_transform();
        crs = g.crs();
    }
    if grid.is_none() && swath_geolocation.is_none() {
        (gt, crs) = match &csk {
            Some(level) => csk_georeferencing(f, w, &attrs, level),
            None => georeferencing(f, w, e, &attrs, nd),
        };
        if csk.is_none()
            && gt.is_none()
            && crs.is_none()
            && rows >= 100
            && cols >= 30
            && !w.datasets.iter().any(|d| d.path.ends_with("/Latitude"))
        {
            (gt, crs) = odim_georeferencing(w, cols, rows);
        }
    }
    let has_gt = gt.is_some();
    let (gt, crs) = (gt.unwrap_or(common::NO_GEOTRANSFORM), crs.unwrap_or_default());
    let mut raster = match data {
        Some(data) => common::make_raster(cols, rows, raster_bands, data, gt, crs, nodata)?,
        None => common::raster_header(cols, rows, raster_bands, t.data_type, gt, crs, nodata)?,
    };
    raster.metadata = match metadata {
        Some(md) => md,
        None => {
            // A subdataset: the groups' attributes, then its own (GDAL's band metadata).
            let mut md = w.group_metadata.clone();
            add_attributes(&mut md, "", &attrs);
            md
        }
    };
    let mut out = RasterDataset::with_driver(raster, RasterDriver::HDF5, nodata.is_some());
    out.geotransform_present = Some(has_gt);
    out.complex = t.complex.is_some();
    out.geolocation = swath_geolocation.map(|g| crate::Geolocation {
        srs: crate::drivers::common::WGS84_LAT_LONG_WKT.to_string(),
        x_dataset: format!("HDF5:\"{name}\":{}", g.longitude),
        x_band: 1,
        y_dataset: format!("HDF5:\"{name}\":{}", g.latitude),
        y_band: 1,
        pixel_offset: g.pixel_offset as f64,
        pixel_step: g.pixel_step as f64,
        line_offset: g.line_offset as f64,
        line_step: g.line_step as f64,
        pixel_center: true,
    });
    Ok(match window_plan {
        Some(plan) => Read::Window(out, plan),
        None => Read::Whole(out),
    })
}

struct Hdf5WindowInner {
    dataset: hdf5_reader::dataset::Dataset,
    /// The stored values, for a contiguous dataset of a local file.
    #[cfg(any(unix, windows))]
    contiguous: Option<Contiguous>,
    /// Keeps the file's metadata and chunk cache beside the dataset.
    _file: Hdf5File,
    path: std::path::PathBuf,
    plan: Plan,
    /// What the file is read from, for a copy of a remote one.
    _keep: Box<dyn Send + Sync>,
}

/// The reader of the windows of a dataset of a local file.
pub(crate) struct Hdf5Window {
    inner: std::sync::Arc<Hdf5WindowInner>,
    inputs: Vec<String>,
}

/// Yields contiguous or same-chunk strided band runs `(start_idx, end_idx, step)` on demand over
/// strictly ascending `src_bands` using O(1) planning memory.
fn plan_band_runs(src_bands: &[usize], has_band_dim: bool, band_chunk: usize) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i >= src_bands.len() {
            return None;
        }
        let start = i;
        let mut j = i + 1;
        let mut step = 1usize;
        if has_band_dim && j < src_bands.len() {
            let next_step = src_bands[j] - src_bands[i];
            if next_step == 1 {
                while j < src_bands.len() && src_bands[j] == src_bands[j - 1] + 1 {
                    j += 1;
                }
            } else if band_chunk > 1 && (src_bands[i] - 1) / band_chunk == (src_bands[j] - 1) / band_chunk {
                // Coalesce uniformly strided bands within the same multi-band chunk so the
                // chunk is decoded once rather than once per band.
                step = next_step;
                let chunk_idx = (src_bands[i] - 1) / band_chunk;
                j += 1;
                while j < src_bands.len() && src_bands[j] - src_bands[j - 1] == step && (src_bands[j] - 1) / band_chunk == chunk_idx {
                    j += 1;
                }
            }
        }
        i = j;
        Some((start, j, step))
    })
}

impl Hdf5Window {
    /// Adds an applied sidecar (such as a `.aux.xml` PAM file) to the window source's file list.
    pub(crate) fn add_input(&mut self, path: String) {
        self.inputs.push(path);
    }
    /// The samples of a window of some bands (numbered from 1), band after band.
    fn read_window(&self, w: crate::Window, bands: &[usize], cancel: Option<&crate::cancel::Cancellation>) -> Result<RasterData> {
        use hdf5_reader::dataset::{SliceInfo, SliceInfoElem::Slice};
        let p = &self.inner.plan;
        let range = |start: usize, count: usize| Slice { start: start as u64, end: (start + count) as u64, step: 1 };
        // When requested bands are strictly ascending, consecutive runs already match storage order
        // and the direct-buffer fast path applies; otherwise (reordered or repeated bands), sort
        // and deduplicate using O(unique bands) planning memory (storing only each distinct band's
        // first output position) so repeated bands do not allocate a position list proportional to
        // `bands.len()`.
        let in_slice_order = bands.windows(2).all(|w| w[0] < w[1]);
        let mut first_pos: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
        let unique: Vec<usize> = if in_slice_order {
            Vec::new()
        } else {
            for (pos, &b) in bands.iter().enumerate() {
                first_pos.entry(b).or_insert(pos);
            }
            first_pos.keys().copied().collect()
        };
        let band_slice = |first: usize, last: usize, step: usize| Slice { start: (first - 1) as u64, end: last as u64, step: step as u64 };
        let band_chunk =
            if p.has_band_dimension() { self.inner.dataset.chunks().and_then(|c| c.first().copied()).unwrap_or(1) as usize } else { 1 };
        let src_bands = if in_slice_order { bands } else { unique.as_slice() };
        let runs = || plan_band_runs(src_bands, p.has_band_dimension(), band_chunk);
        let single_run = {
            let mut it = runs();
            match (it.next(), it.next()) {
                (Some(run), None) => Some(run),
                _ => None,
            }
        };
        let plane_len = w.width * w.height;
        macro_rules! slices {
            ($t:ty) => {{
                let mut out: Vec<$t> = Vec::new();
                let n = fallible::len(&[w.width, w.height, bands.len()], "an HDF5 window")?;
                let raw_elem = p.t.element_size();
                let typed_elem = size_of::<$t>();
                if !in_slice_order {
                    if let Some((i, j, step)) = single_run
                        && unique.len() == bands.len()
                    {
                        // A permutation of a single contiguous/strided run: decode the run once
                        // into the output buffer (raw + typed buffers coexist inside `read_slice`)
                        // and permute its planes in place with no second output buffer.
                        let raw_bytes = dataset_bytes(&[n], Some(raw_elem), &p.path)?;
                        let typed_bytes = dataset_bytes(&[n], Some(typed_elem), &p.path)?;
                        checked_peak_bytes(&[raw_bytes, typed_bytes], fallible::usable_memory(), &p.path)?;
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        let mut selections = Vec::with_capacity(3);
                        if p.has_band_dimension() {
                            selections.push(band_slice(unique[i], unique[j - 1], step));
                        }
                        selections.push(range(w.y, w.height));
                        selections.push(range(w.x, w.width));
                        let a = self.inner.dataset.read_slice::<$t>(&SliceInfo { selections }).map_err(|e| err(&self.inner.path, e))?;
                        let (first, len) = (a.as_ptr(), a.len());
                        out = if a.is_standard_layout() {
                            let (values, _) = a.into_raw_vec_and_offset();
                            let at = (first as usize - values.as_ptr() as usize) / size_of::<$t>();
                            if at == 0 && values.len() == len { values } else { values[at..at + len].to_vec() }
                        } else {
                            a.iter().copied().collect()
                        };
                        let mut target: Vec<usize> = unique.iter().map(|b| first_pos[b]).collect();
                        for s in 0..target.len() {
                            while target[s] != s {
                                let d = target[s];
                                let (lo, hi) = if s < d { (s, d) } else { (d, s) };
                                let (left, right) = out.split_at_mut(hi * plane_len);
                                left[lo * plane_len..(lo + 1) * plane_len].swap_with_slice(&mut right[..plane_len]);
                                target.swap(s, d);
                            }
                        }
                    } else {
                        // Decode each distinct band once (coalescing consecutive or same-chunk
                        // strided bands into one slice) and copy its decoded plane into every
                        // requested position. The result buffer coexists with the decoder's raw
                        // and typed slice buffers.
                        let max_run = runs().map(|(i, j, _)| j - i).max().unwrap_or(0);
                        let output_bytes = dataset_bytes(&[n], Some(typed_elem), &p.path)?;
                        let slice_raw_bytes = dataset_bytes(&[max_run, plane_len], Some(raw_elem), &p.path)?;
                        let slice_typed_bytes = dataset_bytes(&[max_run, plane_len], Some(typed_elem), &p.path)?;
                        checked_peak_bytes(&[output_bytes, slice_raw_bytes, slice_typed_bytes], fallible::usable_memory(), &p.path)?;
                        fallible::reserve(&mut out, n, "an HDF5 window")?;
                        out.resize(n, 0 as $t);
                        for (i, j, step) in runs() {
                            if let Some(c) = cancel {
                                c.check()?;
                            }
                            let mut selections = Vec::with_capacity(3);
                            if p.has_band_dimension() {
                                selections.push(band_slice(unique[i], unique[j - 1], step));
                            }
                            selections.push(range(w.y, w.height));
                            selections.push(range(w.x, w.width));
                            let a = self.inner.dataset.read_slice::<$t>(&SliceInfo { selections }).map_err(|e| err(&self.inner.path, e))?;
                            let (first, len) = (a.as_ptr(), a.len());
                            let vals: Vec<$t> = if a.is_standard_layout() {
                                let (values, _) = a.into_raw_vec_and_offset();
                                let at = (first as usize - values.as_ptr() as usize) / size_of::<$t>();
                                if at == 0 && values.len() == len { values } else { values[at..at + len].to_vec() }
                            } else {
                                a.iter().copied().collect()
                            };
                            for (k, &band) in unique[i..j].iter().enumerate() {
                                let dst_pos = first_pos[&band];
                                out[dst_pos * plane_len..(dst_pos + 1) * plane_len]
                                    .copy_from_slice(&vals[k * plane_len..(k + 1) * plane_len]);
                            }
                        }
                        for (pos, &band) in bands.iter().enumerate() {
                            let src_pos = first_pos[&band];
                            if pos != src_pos {
                                let src_start = src_pos * plane_len;
                                out.copy_within(src_start..src_start + plane_len, pos * plane_len);
                            }
                        }
                    }
                } else {
                    // Account for the live output buffer (including reallocation overlap when the
                    // first run's buffer grows to full output size) alongside the decoder's raw
                    // and typed buffers for each coalesced run before decoding.
                    let usable = fallible::usable_memory();
                    let output_bytes = dataset_bytes(&[n], Some(typed_elem), &p.path)?;
                    let mut cap_bytes = 0usize;
                    for (idx, (i, j, _)) in runs().enumerate() {
                        let r = j - i;
                        let raw_bytes = dataset_bytes(&[r, plane_len], Some(raw_elem), &p.path)?;
                        let typed_bytes = dataset_bytes(&[r, plane_len], Some(typed_elem), &p.path)?;
                        checked_peak_bytes(&[cap_bytes, raw_bytes, typed_bytes], usable, &p.path)?;
                        if idx > 0 {
                            let old_out = if idx == 1 { cap_bytes } else { 0 };
                            checked_peak_bytes(&[old_out, output_bytes, typed_bytes], usable, &p.path)?;
                        }
                        cap_bytes = if idx == 0 { typed_bytes } else { output_bytes };
                    }
                    for (i, j, step) in runs() {
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        let mut selections = Vec::with_capacity(3);
                        if p.has_band_dimension() {
                            selections.push(band_slice(bands[i], bands[j - 1], step));
                        }
                        selections.push(range(w.y, w.height));
                        selections.push(range(w.x, w.width));
                        let a = self.inner.dataset.read_slice::<$t>(&SliceInfo { selections }).map_err(|e| err(&self.inner.path, e))?;
                        // The first slice's values are taken as they are, not copied, when they are all of the
                        // array's buffer (as `ndarray_ext`'s `into_buffer` checks, which needs the `ndarray` feature).
                        let (first, len) = (a.as_ptr(), a.len());
                        if out.is_empty() && a.is_standard_layout() {
                            let (values, _) = a.into_raw_vec_and_offset();
                            let at = (first as usize - values.as_ptr() as usize) / size_of::<$t>();
                            out = if at == 0 && values.len() == len { values } else { values[at..at + len].to_vec() };
                        } else {
                            // Room for the other slices, reserved once the first slice's buffer is
                            // held (or here, for a first slice that is copied): a window of one slice
                            // holds its values once besides what the reader decodes them from.
                            if out.capacity() < n {
                                let extra = n - out.len();
                                fallible::reserve(&mut out, extra, "an HDF5 window")?;
                            }
                            out.extend(a.iter().copied());
                        }
                    }
                }
                if let Some(c) = cancel {
                    c.check()?;
                }
                out
            }};
        }
        use crate::raster::DataType as D;
        Ok(match p.t.data_type {
            D::U8 => RasterData::U8(slices!(u8)),
            D::I8 => RasterData::I8(slices!(i8)),
            D::U16 => RasterData::U16(slices!(u16)),
            D::I16 => RasterData::I16(slices!(i16)),
            D::U32 => RasterData::U32(slices!(u32)),
            D::I32 => RasterData::I32(slices!(i32)),
            D::U64 => RasterData::U64(slices!(u64)),
            D::I64 => RasterData::I64(slices!(i64)),
            D::F32 => RasterData::F32(slices!(f32)),
            D::F64 => RasterData::F64(slices!(f64)),
        })
    }

    /// A window of a contiguous dataset of a local file whose stored bytes are already the pixels
    /// (the host's byte order and size), read straight into them. `None` for any other dataset.
    #[cfg(any(unix, windows))]
    fn read_stored(&self, w: crate::Window, bands: &[usize], cancel: Option<&crate::cancel::Cancellation>) -> Result<Option<RasterData>> {
        use hdf5_reader::H5Type;
        let p = &self.inner.plan;
        let Some(contiguous) = &self.inner.contiguous else { return Ok(None) };
        let n = fallible::len(&[w.width, w.height, bands.len()], "an HDF5 window")?;
        macro_rules! stored {
            ($t:ty, $variant:ident) => {{
                if size_of::<$t>() != p.t.element_size() || !<$t as H5Type>::native_copy_compatible(self.inner.dataset.dtype()) {
                    return Ok(None);
                }
                checked_peak_bytes(&[dataset_bytes(&[n], Some(size_of::<$t>()), &p.path)?], fallible::usable_memory(), &p.path)?;
                let mut out: Vec<$t> = fallible::filled(n, 0 as $t, "an HDF5 window")?;
                contiguous.read((p.cols, p.rows), w, bands, &mut out, cancel).map_err(|e| match e {
                    Error::Io(e) => err(&self.inner.path, e),
                    e => e,
                })?;
                RasterData::$variant(out)
            }};
        }
        use crate::raster::DataType as D;
        Ok(Some(match p.t.data_type {
            D::U8 => stored!(u8, U8),
            D::I8 => stored!(i8, I8),
            D::U16 => stored!(u16, U16),
            D::I16 => stored!(i16, I16),
            D::U32 => stored!(u32, U32),
            D::I32 => stored!(i32, I32),
            D::U64 => stored!(u64, U64),
            D::I64 => stored!(i64, I64),
            D::F32 => stored!(f32, F32),
            D::F64 => stored!(f64, F64),
        }))
    }

    /// The whole of a non-chunked dataset whose stored bytes are already the pixels (the host's
    /// byte order and size), read straight into them: no raw buffer, and no sample-by-sample copy
    /// of it into a second one (`decode_parts`).
    /// `None` for any other type or byte order; the caller reads and decodes those as before.
    fn read_whole_into_pixels(&self) -> Result<Option<RasterData>> {
        use hdf5_reader::H5Type;
        let (p, dataset) = (&self.inner.plan, &self.inner.dataset);
        let n = fallible::len(&[p.cols, p.rows, p.bands], "an HDF5 raster")?;
        // `read_into` needs the dataset's every element; a plan can cover fewer (one band over a 3-D
        // swath dataset), which the whole read cuts from its first elements.
        if n.checked_mul(p.t.element_size()) != Some(p.whole_len) {
            return Ok(None);
        }
        macro_rules! into {
            ($t:ty, $variant:ident) => {{
                if size_of::<$t>() != p.t.element_size() || !<$t as H5Type>::native_copy_compatible(dataset.dtype()) {
                    return Ok(None);
                }
                let mut out: Vec<$t> = fallible::filled(n, 0 as $t, "an HDF5 raster")?;
                dataset.read_into(&mut out).map_err(|e| err(&self.inner.path, e))?;
                RasterData::$variant(out)
            }};
        }
        use crate::raster::DataType as D;
        Ok(Some(match p.t.data_type {
            D::U8 => into!(u8, U8),
            D::I8 => into!(i8, I8),
            D::U16 => into!(u16, U16),
            D::I16 => into!(i16, I16),
            D::U32 => into!(u32, U32),
            D::I32 => into!(i32, I32),
            D::U64 => into!(u64, U64),
            D::I64 => into!(i64, I64),
            D::F32 => into!(f32, F32),
            D::F64 => into!(f64, F64),
        }))
    }
}

impl Plan {
    /// Whether the dataset has a dimension of bands (before the rows).
    fn has_band_dimension(&self) -> bool {
        self.dimensions == 3
    }
}

impl crate::cog::WindowSource for Hdf5Window {
    fn shared_clone(&self) -> Option<Box<dyn crate::cog::WindowSource>> {
        Some(Box::new(Self { inner: std::sync::Arc::clone(&self.inner), inputs: self.inputs.clone() }))
    }

    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.inputs.clone())
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_with_cancel(level, window, bands, None)
    }

    fn keeps_whole_write(&self) -> bool {
        true
    }

    fn clones_pin_open_file(&self) -> bool {
        true
    }

    fn read_with_cancel(
        &mut self,
        level: usize,
        window: crate::Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if level != 0 {
            return Err(Error::InvalidArgument("HDF5 datasets have no overviews".into()));
        }
        if let Some(c) = cancel {
            c.check()?;
        }
        let p = &self.inner.plan;
        window.check(p.cols, p.rows)?;
        let bands_of_dataset = p.bands;
        let bands = crate::cog::read_bands(bands, bands_of_dataset)?;
        fallible::check_raster_buffer("a window", window.width, window.height, bands.len(), p.t.data_type)?;
        #[cfg(any(unix, windows))]
        if let Some(data) = self.read_stored(window, &bands, cancel)? {
            return Ok(data);
        }
        if window == crate::Window::full(p.cols, p.rows) && bands.iter().copied().eq(1..=bands_of_dataset) {
            // The whole dataset. A non-chunked one of a host-order type is read straight into the
            // pixels (`read_whole_into_pixels`). Any other is read as the whole read reads it: its
            // raw bytes, decoded; the raw and decoded buffers coexist.
            checked_peak_bytes(&[p.whole_len, p.output_len], fallible::usable_memory(), &p.path)?;
            if self.inner.dataset.chunks().is_none()
                && let Some(data) = self.read_whole_into_pixels()?
            {
                if let Some(c) = cancel {
                    c.check()?;
                }
                return Ok(data);
            }
            let raw = self.inner.dataset.read_raw_bytes().map_err(|e| err(&self.inner.path, e))?;
            let n = fallible::len(&[p.cols, p.rows, bands_of_dataset], "an HDF5 raster")?;
            let used = raw.get(..n * p.t.element_size()).ok_or_else(|| err(&self.inner.path, "dataset shorter than its shape"))?;
            let data = decode_parts(used, p.t, p.cols, p.rows, bands_of_dataset)?;
            if let Some(c) = cancel {
                c.check()?;
            }
            return Ok(data);
        }
        self.read_window(window, &bands, cancel)
    }

    /// The same read, whose own checks and kernel-independent pixels serve resampling too.
    fn read_for_resampling_with_cancel(
        &mut self,
        level: usize,
        window: crate::Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        self.read_with_cancel(level, window, bands, cancel)
    }
}

/// The bytes of a whole raw or decoded pixel buffer, refused when they exceed the address space.
fn dataset_bytes(shape: &[usize], element: Option<usize>, name: &str) -> Result<usize> {
    let bytes = element.and_then(|element| shape.iter().try_fold(element, |n, d| n.checked_mul(*d)));
    bytes.ok_or_else(|| {
        Error::ResourceLimit(format!("HDF5 dataset {name}: pixel buffer is too large: more bytes than the address space holds"))
    })
}

/// Checks a whole raw or decoded pixel buffer before asking the HDF5 reader to allocate it.
fn checked_dataset_bytes(shape: &[usize], element: Option<usize>, name: &str) -> Result<usize> {
    let bytes = element.and_then(|element| shape.iter().try_fold(element, |n, d| n.checked_mul(*d)));
    fallible::check_usable(bytes, || format!("HDF5 dataset {name}: pixel buffer is too large")).map_err(Error::ResourceLimit)
}

/// Limits coexisting pixel buffers; hosts without memory discovery use a 512 MiB budget.
fn checked_peak_bytes(buffers: &[usize], usable: Option<u64>, name: &str) -> Result<()> {
    const FALLBACK_BUDGET: u64 = 512 * 1024 * 1024;
    let most = usable.unwrap_or(FALLBACK_BUDGET);
    let peak = buffers.iter().try_fold(0usize, |sum, bytes| sum.checked_add(*bytes));
    match peak {
        Some(bytes) if (bytes as u64) <= most => Ok(()),
        _ => {
            let needed = peak.map_or_else(|| "more bytes than the address space holds".to_string(), |bytes| format!("{bytes} bytes"));
            Err(Error::ResourceLimit(format!(
                "HDF5 dataset {name}: peak pixel buffers need {needed}, exceeding the {most}-byte memory budget"
            )))
        }
    }
}

/// Whether `s` starts with `prefix`, ignoring case.
fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// A metadata item of the file's groups (root attributes such as `Mission_ID`).
fn group_item<'a>(w: &'a Walk, key: &str) -> Option<&'a str> {
    w.group_metadata.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

/// The product type (`SCS_B`, `DGM_B`, `GEC_B`...) of a COSMO-SkyMed, KOMPSAT-5 or COSMO-SkyMed
/// Second Generation file, as GDAL identifies them by their `Mission ID`.
fn csk_product(w: &Walk) -> Option<String> {
    let mission = group_item(w, "Mission_ID")?;
    ["CSK", "KMPS", "CSG"]
        .iter()
        .any(|m| mission.eq_ignore_ascii_case(m))
        .then(|| group_item(w, "Product_Type").unwrap_or_default().to_string())
}

/// The values of a numeric attribute, as doubles.
fn attr_f64s(attrs: &[Attribute], name: &str) -> Option<Vec<f64>> {
    let a = attrs.iter().find(|a| a.name == name)?;
    let t = num_type(&a.datatype)?;
    a.raw_data.chunks_exact(t.part_size()).map(|c| value_f64(c, t)).collect()
}

/// COSMO-SkyMed georeferencing, as GDAL's `CreateProjections()` reads it: for geocoded products
/// (GEC, GTC) the geotransform from the image's `Top Left East-North`, `Line Spacing` and
/// `Column Spacing`, and the UTM or UPS projection of the root's `Map Projection` attributes;
/// WGS 84 for the others (whose corners GDAL gives as GCPs, which terrio does not model).
fn csk_georeferencing(f: &Hdf5File, w: &Walk, attrs: &[Attribute], level: &str) -> (Option<[f64; 6]>, Option<crate::raster::CrsInfo>) {
    let wgs84 = crate::raster::CrsInfo::from_epsg(4326);
    if !(starts_with_ci(level, "GEC") || starts_with_ci(level, "GTC")) {
        return (None, Some(wgs84));
    }
    let first = |name: &str| attr_f64s(attrs, name).filter(|v| !v.is_empty());
    let gt = match (first("Top Left East-North"), first("Line Spacing"), first("Column Spacing")) {
        (Some(ul), Some(dx), Some(dy)) if ul.len() >= 2 => Some([ul[0], dx[0], 0.0, ul[1], 0.0, -dy[0]]),
        _ => None,
    };
    let root = f.root_group().ok().and_then(|g| g.attributes().ok()).unwrap_or_default();
    let get = |name: &str| attr_f64s(&root, name).filter(|v| !v.is_empty());
    let crs = match (
        get("Map Projection False East-North"),
        get("Map Projection Scale Factor"),
        get("Map Projection Centre"),
        group_item(w, "Projection_ID"),
    ) {
        (Some(fe), Some(k), Some(c), Some(id)) if fe.len() >= 2 && c.len() >= 2 => {
            let (x0, y0) = (fe[0], fe[1]);
            // A UTM zone on WGS 84 is identified as its EPSG code, as GDAL's `AutoIdentifyEPSG()`.
            let zone = ((c[1] + 183.0) / 6.0).round();
            let utm = c[0] == 0.0
                && k[0] == 0.9996
                && x0 == 500_000.0
                && (y0 == 0.0 || y0 == 10_000_000.0)
                && (1.0..=60.0).contains(&zone)
                && (zone * 6.0 - 183.0 - c[1]).abs() < 1e-9;
            if id.eq_ignore_ascii_case("UTM") && utm {
                return (gt, Some(crate::raster::CrsInfo::from_epsg(if y0 == 0.0 { 32600 } else { 32700 } + zone as u32)));
            }
            let proj = if id.eq_ignore_ascii_case("UTM") {
                Some(format!("+proj=tmerc +lat_0={} +lon_0={} +k={} +x_0={x0} +y_0={y0} +datum=WGS84 +units=m +no_defs", c[0], c[1], k[0]))
            } else if id.eq_ignore_ascii_case("UPS") {
                let pole = if c[0] < 0.0 { -90.0 } else { 90.0 };
                Some(format!("+proj=stere +lat_0={pole} +lon_0={} +k={} +x_0={x0} +y_0={y0} +datum=WGS84 +units=m +no_defs", c[1], k[0]))
            } else {
                None
            };
            match proj {
                Some(p) => crate::crs::SpatialRef::from_proj4(&p).ok().map(|s| s.to_crs_info()),
                None => Some(wgs84),
            }
        }
        // Malformed: GDAL clears the CRS.
        _ => None,
    };
    (gt, crs)
}

/// The georeferencing of an ODIM HDF5 radar composite (`where` group): its PROJ definition, and
/// the geotransform of its lower left and upper right corners (longitudes and latitudes),
/// projected, as GDAL's `CreateODIMH5Projection()`.
fn odim_georeferencing(w: &Walk, cols: usize, rows: usize) -> (Option<[f64; 6]>, Option<crate::raster::CrsInfo>) {
    let get = |k: &str| group_item(w, k);
    let num = |k: &str| get(k).and_then(|v| v.trim().parse::<f64>().ok());
    let (Some(projdef), Some(ll_lon), Some(ll_lat), Some(ur_lon), Some(ur_lat)) =
        (get("where_projdef"), num("where_LL_lon"), num("where_LL_lat"), num("where_UR_lon"), num("where_UR_lat"))
    else {
        return (None, None);
    };
    let Ok(srs) = crate::crs::SpatialRef::from_proj4(projdef.trim()) else { return (None, None) };
    let Ok(wgs84) = crate::crs::SpatialRef::from_epsg(4326) else { return (None, None) };
    let Ok(t) = crate::crs::Transformer::new(&wgs84, &srs) else { return (None, None) };
    let (Ok((llx, lly)), Ok((urx, ury))) = (t.transform(ll_lon, ll_lat), t.transform(ur_lon, ur_lat)) else {
        return (None, Some(srs.to_crs_info()));
    };
    let (dx, dy) = ((urx - llx) / cols as f64, (ury - lly) / rows as f64);
    (Some([llx, dx, 0.0, ury, 0.0, -dy]), Some(srs.to_crs_info()))
}

/// GDAL's generic georeferencing of a two-dimensional dataset (`CreateProjections()`): the CRS of
/// its CF grid mapping (NISAR's `epsg_code`), and for NISAR products the geotransform of the
/// `xCoordinates` and `yCoordinates` next to it.
fn georeferencing(f: &Hdf5File, w: &Walk, e: &Entry, attrs: &[Attribute], nd: usize) -> (Option<[f64; 6]>, Option<crate::raster::CrsInfo>) {
    if nd != 2 {
        return (None, None);
    }
    let dir = e.path.rsplit_once('/').map(|(d, _)| d).unwrap_or_default();
    let string_attr = |attrs: &[Attribute], name: &str| attrs.iter().find(|a| a.name == name).and_then(attr_value);
    let mut crs = None;
    if let Some(gm) = string_attr(attrs, "grid_mapping")
        && let Ok(g) = f.dataset(&format!("{dir}/{gm}"))
    {
        let gattrs = g.attributes();
        let epsg = string_attr(&gattrs, "epsg_code").and_then(|s| s.trim().parse::<u32>().ok()).filter(|c| *c > 0);
        crs = match epsg {
            Some(code) => Some(crate::raster::CrsInfo::from_epsg(code)),
            None => super::cf::cf_crs(
                |k| string_attr(&gattrs, k),
                |k| {
                    let a = gattrs.iter().find(|a| a.name == k)?;
                    let t = num_type(&a.datatype)?;
                    let size = if t.half { 2 } else { t.data_type.size_bytes() };
                    a.raw_data.chunks_exact(size).map(|c| value_f64(c, t)).collect()
                },
            ),
        };
    }
    let mut gt = None;
    let nisar = w.group_metadata.iter().any(|(k, v)| k.eq_ignore_ascii_case("mission_name") && v.eq_ignore_ascii_case("NISAR"));
    if nisar {
        let coords = |name: &str, n: u64| -> Option<Vec<f64>> {
            let d = f.dataset(&format!("{dir}/{name}")).ok()?;
            let ok = d.shape() == [n] && matches!(d.dtype(), Datatype::FloatingPoint { size: 8, .. });
            ok.then(|| d.read_array::<f64>().ok().map(|a| a.iter().copied().collect())).flatten()
        };
        let spacing = |v: &[f64]| -> Option<f64> {
            if v.len() < 3 {
                return None;
            }
            let s = v[1] - v[0];
            v.windows(2).skip(1).all(|p| ((p[1] - p[0]) - s).abs() <= 1e-3 * s.abs()).then_some(s)
        };
        if let (Some(x), Some(y)) = (coords("xCoordinates", e.shape[1]), coords("yCoordinates", e.shape[0]))
            && let (Some(dx), Some(dy)) = (spacing(&x), spacing(&y))
        {
            gt = Some([x[0] - dx / 2.0, dx, 0.0, y[0] - dy / 2.0, 0.0, dy]);
        }
    }
    (gt, crs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window source refuses bands the variable does not have, and a window of more samples
    /// than the process can hold, before it allocates or indexes anything.
    #[test]
    fn a_window_refuses_bands_that_do_not_exist_and_buffers_that_cannot_be_held() {
        use crate::cog::WindowSource;
        use crate::raster::{CrsInfo, DataType, RasterData};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.nc");
        let (cols, rows, bands) = (40, 30, 3);
        let data = RasterData::from_f64_vec(DataType::F32, (0..cols * rows * bands).map(|i| (i % 100) as f64).collect());
        let r =
            common::make_raster(cols, rows, bands, data, [10.0, 0.5, 0.0, 50.0, 0.0, -0.25], CrsInfo::from_epsg(4326), Some(-1.0)).unwrap();
        super::super::netcdf_write::write(
            &r,
            None,
            None,
            &path,
            &super::super::netcdf_write::Options { format: Some("NC4"), ..Default::default() },
        )
        .unwrap();
        let Opened::Window(_, mut source) = open_lazy(&path, "a.nc", None, Box::new(())).unwrap() else { panic!("not read by window") };
        let window = crate::Window { x: 0, y: 0, width: 4, height: 4 };
        for bad in [vec![0], vec![4], vec![1, 0]] {
            assert!(matches!(source.read(0, window, &bad), Err(Error::InvalidArgument(_))), "bands {bad:?}");
        }
        assert_eq!(source.read(0, window, &[3, 1]).unwrap().len(), 32);
        // A cancelled read stops, and an uncancelled one reads.
        let cancelled = crate::cancel::Cancellation::cancelled();
        assert!(source.read_with_cancel(0, window, &[1], Some(&cancelled)).is_err());
        assert!(source.read_with_cancel(0, window, &[1], Some(&crate::cancel::Cancellation::new())).is_ok());
        assert!(source.read_for_resampling_with_cancel(0, window, &[1], Some(&cancelled)).is_err());
        assert!(source.read_for_resampling_with_cancel(0, window, &[1], Some(&crate::cancel::Cancellation::new())).is_ok());
        // An already-cancelled token stops a whole-dataset read at entry with `Error::Cancelled`.
        let whole = crate::Window::full(cols, rows);
        let cancelled_whole = crate::cancel::Cancellation::cancelled();
        assert!(matches!(source.read_with_cancel(0, whole, &[1, 2, 3], Some(&cancelled_whole)), Err(Error::Cancelled)));
        let ceiling = 24 * 1024 * 1024;
        let repeats = ceiling / (cols * rows * 4) + 2;
        let many = vec![1; repeats];
        let full = crate::Window::full(cols, rows);
        crate::dataset::fallible::with_usable_memory(Some(ceiling as u64), || {
            assert!(matches!(source.read(0, full, &many), Err(Error::ResourceLimit(_))));
        });
    }

    #[test]
    fn refuses_fill_only_datasets_before_decoding() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fill-only.h5");
        for (name, dtype, shape) in [
            ("grid", H5Type::Float { size: 8 }, Some(vec![1 << 30, 1 << 30])),
            ("HDFEOS INFORMATION/StructMetadata.0", H5Type::Str { len: 32 * 1024 * 1024 }, None),
        ] {
            let file = File {
                datasets: vec![Dataset {
                    name: name.into(),
                    dtype,
                    shape,
                    max_shape: None,
                    data: vec![],
                    fill: vec![],
                    storage: Storage::default(),
                    attrs: vec![],
                }],
                ..File::default()
            };
            let bytes = super::super::hdf5_write::encode(&file);
            assert!(bytes.len() < 4096);
            std::fs::write(&path, &bytes).unwrap();
            assert!(matches!(read(&path, "fill-only.h5", Some("//grid")), Err(Error::ResourceLimit(_))));
            assert!(matches!(read_bytes(bytes, "fill-only.h5", Some("//grid")), Err(Error::ResourceLimit(_))));
        }
        assert!(matches!(checked_dataset_bytes(&[usize::MAX, 2], Some(8), "grid"), Err(Error::ResourceLimit(_))));
    }

    /// h5py-generated 1,400-byte file: 2^40 Float64 elements, 16 x 16 chunks, none allocated.
    #[test]
    fn refuses_unallocated_chunked_datasets_before_decoding() {
        if fallible::usable_memory().is_some_and(|bytes| bytes >= 8 * (1u64 << 40)) {
            // A host that can hold the fixture checks its declared address-space outcome
            // without attempting the read. Unknown limits use the fallback budget below.
            let declared = checked_dataset_bytes(&[1 << 20, 1 << 20], Some(8), "grid");
            assert_eq!(declared.is_ok(), usize::BITS == 64);
            return;
        }
        let bytes = include_bytes!("../../tests/data/hdf5_fill_only.h5");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fill-only.h5");
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(read(&path, "fill-only.h5", None), Err(Error::ResourceLimit(_))));
        assert!(matches!(read_bytes(bytes.to_vec(), "fill-only.h5", None), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn bounds_coexisting_pixel_buffers() {
        assert!(checked_peak_bytes(&[6, 6, 6], Some(18), "grid").is_ok());
        assert!(matches!(checked_peak_bytes(&[6, 6, 6], Some(17), "grid"), Err(Error::ResourceLimit(_))));
        assert!(matches!(checked_peak_bytes(&[usize::MAX, 1], Some(u64::MAX), "grid"), Err(Error::ResourceLimit(_))));
        assert!(matches!(checked_peak_bytes(&[300 * 1024 * 1024; 2], None, "grid"), Err(Error::ResourceLimit(_))));
        assert!(checked_peak_bytes(&[1024], None, "grid").is_ok());
        let error = checked_peak_bytes(&[6, 6, 6], Some(17), "grid").unwrap_err().to_string();
        assert!(error.contains("need 18 bytes"), "{error}");
        let error = checked_peak_bytes(&[usize::MAX, 1], Some(u64::MAX), "grid").unwrap_err().to_string();
        assert!(error.contains("more bytes than the address space holds"), "{error}");
    }

    #[test]
    fn parses_subdataset_names() {
        assert_eq!(parse_subdataset("HDF5:\"/data/a b.h5\"://All_Data/x"), Some(("/data/a b.h5".into(), "//All_Data/x".into())));
        assert_eq!(parse_subdataset("hdf5:f.h5://g/d"), Some(("f.h5".into(), "//g/d".into())));
        assert_eq!(parse_subdataset("f.h5"), None);
    }

    #[test]
    fn converts_half_floats() {
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0xc000), -2.0);
        assert_eq!(half_to_f32(0x0001), 2f32.powi(-24));
        assert!(half_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn names_paths_as_gdal() {
        assert_eq!(gdal_child_path("/", "All Data"), "//All_Data");
        assert_eq!(gdal_child_path("//All_Data", "x"), "//All_Data/x");
        assert_eq!(key_prefix("//All_Data/ATMS"), "All_Data_ATMS");
        assert_eq!(key_prefix("/"), "");
    }

    /// An ODIM HDF5 radar composite (DWD's `composite_hx`, at a tenth of its resolution): the
    /// corners of `where` projected with its PROJ definition, as GDAL computes the geotransform
    /// (GDAL 3.12 reads `[-124.99999993981328, 250.00000000001472, 0, 125.00000000139698, 0,
    /// -249.99999999991724]` for the full 4400 x 4800 composite).
    #[test]
    fn reads_odim_georeferencing() {
        use super::super::hdf5_write::{Attr, Dataset, File, H5Type, Storage};
        let num = |name: &str, v: f64| Attr::numbers(name, H5Type::Float { size: 8 }, 1, v.to_le_bytes().to_vec());
        let projdef = "+proj=stere +lat_ts=60 +lat_0=90 +lon_0=10 +x_0=543571.83521776402 +y_0=3622213.8619310022 +units=m +a=6378137 +b=6356752.3142451802 +no_defs";
        let (cols, rows) = (440usize, 480usize);
        let f = File {
            attrs: vec![],
            datatypes: Vec::new(),
            group_attrs: vec![(
                "where".into(),
                vec![
                    Attr::text("projdef", projdef),
                    num("LL_lat", 45.6964253773901),
                    num("LL_lon", 3.56699463500789),
                    num("UR_lat", 55.8454385632558),
                    num("UR_lon", 18.7316164546675),
                ],
            )],
            datasets: vec![Dataset {
                name: "dataset1/data1/data".into(),
                dtype: H5Type::Int { size: 1, signed: false },
                shape: Some(vec![rows as u64, cols as u64]),
                max_shape: None,
                data: vec![7; cols * rows],
                fill: vec![0],
                storage: Storage::default(),
                attrs: vec![],
            }],
        };
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("odim.h5");
        std::fs::write(&p, super::super::hdf5_write::encode(&f)).unwrap();
        let r = read(&p, "odim.h5", None).unwrap();
        let gt = r.geo_transform();
        let expected = [-124.99999993981328, 2500.0000000001472, 0.0, 125.00000000139698, 0.0, -2499.9999999991724];
        for (a, b) in gt.iter().zip(expected) {
            assert!((a - b).abs() < 1e-4, "{gt:?} != {expected:?}");
        }
        assert!(r.crs().proj4.unwrap_or_default().contains("+proj=stere"));
    }

    /// An HDF-EOS5 grid field whose dimension list has no `XDim` (`Band`, `Foo`, `YDim`): its
    /// columns and rows would both be its last dimension, gathering 10 x 10 values from a field
    /// of 10. It is refused (GDAL 3.13.3 reports 10 x 10 zeros).
    #[test]
    fn a_grid_field_without_an_x_dimension_is_refused() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let meta = "GROUP=SwathStructure\nEND_GROUP=SwathStructure\nGROUP=GridStructure\n\tGROUP=GRID_1\n\t\tGridName=\"G\"\n\t\tXDim=10\n\t\tYDim=1\n\t\tGROUP=Dimension\n\t\t\tOBJECT=Dimension_1\n\t\t\t\tDimensionName=\"Band\"\n\t\t\t\tSize=1\n\t\t\tEND_OBJECT=Dimension_1\n\t\t\tOBJECT=Dimension_2\n\t\t\t\tDimensionName=\"Foo\"\n\t\t\t\tSize=1\n\t\t\tEND_OBJECT=Dimension_2\n\t\t\tOBJECT=Dimension_3\n\t\t\t\tDimensionName=\"YDim\"\n\t\t\t\tSize=10\n\t\t\tEND_OBJECT=Dimension_3\n\t\tEND_GROUP=Dimension\n\t\tGROUP=DataField\n\t\t\tOBJECT=DataField_1\n\t\t\t\tDataFieldName=\"F\"\n\t\t\t\tDataType=H5T_NATIVE_FLOAT\n\t\t\t\tDimList=(\"Band\",\"Foo\",\"YDim\")\n\t\t\tEND_OBJECT=DataField_1\n\t\tEND_GROUP=DataField\n\tEND_GROUP=GRID_1\nEND_GROUP=GridStructure\nEND\n";
        let ds = |name: &str, dtype: H5Type, shape: Option<Vec<u64>>, data: Vec<u8>| Dataset {
            name: name.into(),
            fill: vec![0; 4],
            dtype,
            shape,
            max_shape: None,
            data,
            storage: Storage::default(),
            attrs: vec![],
        };
        let mut text = meta.as_bytes().to_vec();
        text.push(0);
        let values: Vec<u8> = (0..10).flat_map(|v| (v as f32).to_le_bytes()).collect();
        let f = File {
            attrs: vec![],
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![
                ds("HDFEOS INFORMATION/StructMetadata.0", H5Type::Str { len: text.len() as u32 }, None, text),
                ds("HDFEOS/GRIDS/G/Data Fields/F", H5Type::Float { size: 4 }, Some(vec![1, 1, 10]), values),
            ],
        };
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("eos.h5");
        std::fs::write(&p, super::super::hdf5_write::encode(&f)).unwrap();
        let e = read(&p, "eos.h5", None).unwrap_err();
        assert!(e.to_string().contains("do not name distinct columns, rows and bands"), "{e}");
    }

    #[test]
    fn gathers_only_distinct_dimensions_within_the_data() {
        let raw: Vec<u8> = (0..6).collect();
        // A 2 x 3 array transposed: columns on dimension 0, rows on dimension 1.
        assert_eq!(to_bsq(&raw, &[2, 3], 1, 0, Some(1), None).unwrap(), vec![0, 3, 1, 4, 2, 5]);
        let message = |r: Result<Vec<u8>>| r.unwrap_err().to_string();
        let layout = "its dimensions do not name distinct columns, rows and bands";
        assert_eq!(message(to_bsq(&raw, &[2, 3], 1, 1, Some(1), None)), layout);
        assert_eq!(message(to_bsq(&raw, &[2, 3], 1, 2, Some(1), None)), layout);
        assert_eq!(message(to_bsq(&raw[..5], &[2, 3], 1, 0, Some(1), None)), "dataset shorter than its shape");
        // A shape whose elements overflow a count: a resource refusal, not a short dataset.
        assert!(to_bsq(&raw, &[usize::MAX, 2], 1, 0, Some(1), None).unwrap_err().is_resource_refusal());
    }

    /// A single-valued attribute: one element. A shape whose element count overflows (to 1, were
    /// it wrapped) holds no single value.
    #[test]
    fn reads_only_single_valued_attributes() {
        let attr = |shape: Vec<u64>| Attribute {
            name: "_FillValue".into(),
            datatype: Datatype::FixedPoint { size: 1, signed: false, byte_order: ByteOrder::LittleEndian },
            shape,
            raw_data: vec![7],
            decoded_strings: None,
        };
        assert_eq!(attr_f64(&[attr(vec![1])], "_FillValue"), Some(7.0));
        assert_eq!(attr_f64(&[attr(vec![u64::MAX, u64::MAX])], "_FillValue"), None);
        assert_eq!(attr_f64(&[attr(vec![2])], "_FillValue"), None);
    }

    /// A NISAR-like file (GDAL's `fake_NISAR_L2_epsg_code.h5`): its CRS from the grid mapping's
    /// `epsg_code`, its geotransform from the coordinates, as GDAL 3.13 reads them.
    #[test]
    fn reads_nisar_georeferencing() {
        use super::super::hdf5_write::{Attr, Dataset, File, H5Type, Storage};
        let doubles = |v: &[f64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let ds = |name: &str, dtype: H5Type, shape: Option<Vec<u64>>, data: Vec<u8>, attrs: Vec<Attr>| Dataset {
            name: name.into(),
            fill: vec![0; 8],
            dtype,
            shape,
            max_shape: None,
            data,
            storage: Storage::default(),
            attrs,
        };
        let f = File {
            attrs: vec![Attr::text("mission_name", "NISAR")],
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![
                ds(
                    "test",
                    H5Type::Int { size: 1, signed: false },
                    Some(vec![5, 4]),
                    (0..20).collect(),
                    vec![Attr::text("grid_mapping", "projection")],
                ),
                ds("projection", H5Type::Int { size: 1, signed: false }, None, vec![0], vec![Attr::text("epsg_code", "32611")]),
                ds("xCoordinates", H5Type::Float { size: 8 }, Some(vec![4]), doubles(&[10.0, 20.0, 30.0, 40.0]), vec![]),
                ds("yCoordinates", H5Type::Float { size: 8 }, Some(vec![5]), doubles(&[500.0, 400.0, 300.0, 200.0, 100.0]), vec![]),
            ],
        };
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nisar.h5");
        std::fs::write(&p, super::super::hdf5_write::encode(&f)).unwrap();
        let r = read(&p, "nisar.h5", None).unwrap();
        assert_eq!((r.raster.cols, r.raster.rows), (4, 5));
        assert_eq!(r.geo_transform(), [5.0, 10.0, 0.0, 550.0, 0.0, -100.0]);
        assert_eq!(r.crs().epsg, Some(32611));
        assert_eq!(r.raster.data.to_f64_vec(), (0..20).map(f64::from).collect::<Vec<_>>());
        // The only two-dimensional dataset opens directly: no subdatasets listed.
        assert!(!r.raster.metadata.iter().any(|(k, _)| k.starts_with("SUBDATASET_")));
        assert!(r.raster.metadata.contains(&("mission_name".into(), "NISAR".into())));
    }

    #[test]
    fn window_open_includes_applied_pam_sidecar_in_file_list() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pam_window.h5");
        let f = File {
            attrs: Vec::new(),
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![Dataset {
                name: "grid".into(),
                fill: vec![0; 4],
                dtype: H5Type::Float { size: 4 },
                shape: Some(vec![4, 4]),
                max_shape: None,
                data: (0..16u32).flat_map(|v| (v as f32).to_le_bytes()).collect(),
                storage: Storage::default(),
                attrs: Vec::new(),
            }],
        };
        std::fs::write(&path, super::super::hdf5_write::encode(&f)).unwrap();
        let path_str = path.to_str().unwrap();
        let plain = crate::LazyRaster::open(path_str).unwrap();
        assert_eq!(plain.file_list().unwrap(), vec![path_str.to_string()]);
        let aux = dir.path().join("pam_window.h5.aux.xml");
        std::fs::write(&aux, "<PAMDataset><PAMRasterBand band=\"1\"><NoDataValue>-999</NoDataValue></PAMRasterBand></PAMDataset>").unwrap();
        let with_pam = crate::LazyRaster::open(path_str).unwrap();
        assert_eq!(with_pam.nodata(), Some(-999.0));
        assert_eq!(with_pam.file_list().unwrap(), vec![path_str.to_string(), aux.to_str().unwrap().to_string()]);
    }

    #[test]
    fn user_block_hdf5_opens_by_window_and_probes_first_chunk() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user_block.h5");
        let f = File {
            attrs: Vec::new(),
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![Dataset {
                name: "grid".into(),
                fill: vec![0; 4],
                dtype: H5Type::Float { size: 4 },
                shape: Some(vec![4, 4]),
                max_shape: None,
                data: (0..16u32).flat_map(|v| (v as f32).to_le_bytes()).collect(),
                storage: Storage::default(),
                attrs: Vec::new(),
            }],
        };
        let mut bytes = vec![0u8; 512];
        bytes.extend_from_slice(&super::super::hdf5_write::encode(&f));
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(signature_offset(&path), Some(512));
        match open_lazy(&path, path.to_str().unwrap(), None, Box::new(())).unwrap() {
            Opened::Window(_, mut source) if cfg!(any(unix, windows)) => {
                let data =
                    crate::cog::WindowSource::read(&mut *source, 0, crate::Window { x: 1, y: 2, width: 2, height: 1 }, &[1]).unwrap();
                assert_eq!(data.to_f64_vec(), vec![9.0, 10.0]);
                let storage: hdf5_reader::storage::DynStorage =
                    std::sync::Arc::new(hdf5_reader::storage::FileStorage::open(&path).unwrap());
                assert_eq!(chunk_probe_in_storage(storage, &path, "grid").unwrap(), ChunkProbe::NotChunked);
            }
            Opened::Whole(ds) if !cfg!(any(unix, windows)) => {
                let vals = ds.raster.data.to_f64_vec();
                assert_eq!(&vals[2 * 4 + 1..2 * 4 + 3], &[9.0, 10.0]);
            }
            Opened::Window(..) => panic!("only positional-storage targets open user-block HDF5 lazily"),
            Opened::Whole(..) => panic!("Unix/Windows must open user-block HDF5 by window"),
            Opened::WholeFailed(e) => panic!("unexpected whole-read failure: {e}"),
        }
    }

    /// The whole-dataset read straight into the pixels (`read_whole_into_pixels`) gives the whole
    /// read's values for the layouts that reach it: written, never written (a fill value of 7.5 or
    /// -3, not 0) and compact datasets of `<f4` and `<i2`, written by libhdf5 (h5py 3.16). A
    /// big-endian dataset is not read that way: it is decoded. Read through `read_with_cancel` over
    /// the full window and all bands, every case, chunked ones included, gives the whole read's
    /// values. (No plan is made for an enumeration or a string, which have no pixel type, nor for a
    /// complex compound, so none reaches this read.)
    #[test]
    fn whole_dataset_read_into_pixels_equals_the_whole_read() {
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        // The window source of a dataset, with `bands` bands in its plan when given, and the whole read.
        let window = |file: &str, dataset: &str, bands: Option<usize>| {
            let path = data.join(file);
            let f = open_file(&path).unwrap();
            let sub = format!("//{dataset}");
            let Read::Window(_, mut plan) = read_selected(&f, &path, file, Some(&sub), true, true).unwrap() else {
                panic!("{dataset}: not by window")
            };
            plan.bands = bands.unwrap_or(plan.bands);
            let dataset = f.dataset(&plan.path).unwrap();
            let inner = Hdf5WindowInner {
                dataset,
                #[cfg(any(unix, windows))]
                contiguous: None,
                _file: f,
                path: path.clone(),
                plan,
                _keep: Box::new(()),
            };
            (Hdf5Window { inner: std::sync::Arc::new(inner), inputs: Vec::new() }, read(&path, file, Some(&sub)).unwrap())
        };
        let full_read = |source: &mut Hdf5Window| {
            let p = &source.inner.plan;
            let (window, bands) = (crate::Window::full(p.cols, p.rows), (1..=p.bands).collect::<Vec<_>>());
            crate::cog::WindowSource::read_with_cancel(source, 0, window, &bands, None).unwrap()
        };
        let cases = [
            ("hdf5_layouts.h5", "written_f4", Some(true)),
            ("hdf5_layouts.h5", "written_i2", Some(true)),
            ("hdf5_layouts.h5", "fill_f4", Some(true)),
            ("hdf5_layouts.h5", "fill_i2", Some(true)),
            ("hdf5_layouts.h5", "compact_f4", Some(true)),
            ("hdf5_layouts.h5", "compact_i2", Some(true)),
            ("hdf5_big_endian.h5", "f4_contiguous", Some(false)),
            ("hdf5_big_endian.h5", "i2_contiguous", Some(false)),
            ("hdf5_user_block.h5", "d", Some(true)),
            // Chunked datasets are not read that way, whatever their type: `into` is not asked.
            ("hdf5_big_endian.h5", "f4_chunked", None),
            ("hdf5_big_endian.h5", "u2_chunked", None),
            ("hdf5_user_block.h5", "chunked", None),
        ];
        for (file, dataset, into) in cases {
            let (mut source, whole) = window(file, dataset, None);
            // The gate on a chunked dataset is the caller's: only the others are asked.
            if source.inner.dataset.chunks().is_none() {
                let got = source.read_whole_into_pixels().unwrap();
                assert_eq!(got.is_some(), into == Some(true), "{dataset}");
                if let Some(got) = got {
                    assert_eq!(got.to_f64_vec(), whole.raster.data.to_f64_vec(), "{dataset}");
                    assert_eq!(got.data_type(), whole.raster.data.data_type(), "{dataset}");
                }
            }
            let read = full_read(&mut source);
            assert_eq!(read.to_f64_vec(), whole.raster.data.to_f64_vec(), "{dataset}: the full window");
            assert_eq!(read.data_type(), whole.raster.data.data_type(), "{dataset}");
        }
        // The values themselves, not only agreement: the fill value fills and the written ones are
        // `3 i - 20`.
        let fill = window("hdf5_layouts.h5", "fill_f4", None).0.read_whole_into_pixels().unwrap().unwrap().to_f64_vec();
        assert_eq!(fill, vec![7.5; 24]);
        let compact = window("hdf5_layouts.h5", "compact_i2", None).0.read_whole_into_pixels().unwrap().unwrap().to_f64_vec();
        assert_eq!(compact, (0..24).map(|i| (i * 3 - 20) as f64).collect::<Vec<_>>());
    }

    /// A plan of fewer bands than the dataset has layers (a swath field with no band dimension, on a
    /// 3-D dataset) reads its first layer, as the whole read does: the read straight into the pixels,
    /// which needs the dataset's every element, is not made.
    #[test]
    fn a_plan_of_one_band_over_a_three_dimensional_dataset_reads_its_first_layer() {
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let path = data.join("hdf5_layouts.h5");
        for dataset in ["written_f4", "compact_i2"] {
            let f = open_file(&path).unwrap();
            let Read::Window(_, mut plan) = read_selected(&f, &path, "hdf5_layouts.h5", Some(&format!("//{dataset}")), true, true).unwrap()
            else {
                panic!("{dataset}: not by window")
            };
            assert_eq!(plan.bands, 2);
            plan.bands = 1;
            let layer = plan.cols * plan.rows;
            let dataset_in_file = f.dataset(&plan.path).unwrap();
            let inner = Hdf5WindowInner {
                dataset: dataset_in_file,
                #[cfg(any(unix, windows))]
                contiguous: None,
                _file: f,
                path: path.clone(),
                plan,
                _keep: Box::new(()),
            };
            let mut source = Hdf5Window { inner: std::sync::Arc::new(inner), inputs: Vec::new() };
            assert!(source.read_whole_into_pixels().unwrap().is_none(), "{dataset}");
            let window = crate::Window::full(source.inner.plan.cols, source.inner.plan.rows);
            let got = crate::cog::WindowSource::read_with_cancel(&mut source, 0, window, &[1], None).unwrap().to_f64_vec();
            assert_eq!(got, (0..layer).map(|i| (i * 3) as f64 - 20.0).collect::<Vec<_>>(), "{dataset}");
        }
    }

    #[test]
    fn truncated_contiguous_hdf5_is_refused_at_open() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trunc.h5");
        let f = File {
            attrs: Vec::new(),
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![Dataset {
                name: "grid".into(),
                fill: vec![0; 2],
                dtype: H5Type::Int { size: 2, signed: false },
                shape: Some(vec![2, 2]),
                max_shape: None,
                data: [10u16, 20, 30, 40].into_iter().flat_map(u16::to_le_bytes).collect(),
                storage: Storage::default(),
                attrs: Vec::new(),
            }],
        };
        let full = super::super::hdf5_write::encode(&f);
        // Drop the last row (4 bytes) so headers and the first row remain intact.
        std::fs::write(&path, &full[..full.len() - 4]).unwrap();
        assert!(open_lazy(&path, path.to_str().unwrap(), None, Box::new(())).is_err());
    }

    /// Windows of contiguous datasets of a local file are read from it straight into the pixels, with
    /// the values of the reads through `hdf5-reader`: any window and order of bands, after a user
    /// block too. A big-endian, compact, chunked or never written dataset is not read that way.
    #[cfg(any(unix, windows))]
    #[test]
    fn windows_of_contiguous_datasets_are_read_into_the_pixels() {
        use crate::cog::WindowSource;
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let cases = [
            ("hdf5_layouts.h5", "written_f4", true),
            ("hdf5_layouts.h5", "written_i2", true),
            ("hdf5_user_block.h5", "d", true),
            ("hdf5_layouts.h5", "fill_f4", false),
            ("hdf5_layouts.h5", "compact_i2", false),
            ("hdf5_big_endian.h5", "f4_contiguous", false),
            ("hdf5_big_endian.h5", "f4_chunked", false),
            ("hdf5_user_block.h5", "chunked", false),
        ];
        for (file, dataset, stored) in cases {
            let path = data.join(file);
            let sub = format!("//{dataset}");
            let source = |lazy: Option<std::sync::Arc<std::fs::File>>| {
                let f = open_file(&path).unwrap();
                let Read::Window(_, plan) = read_selected(&f, &path, file, Some(&sub), true, true).unwrap() else {
                    panic!("{dataset}: not by window")
                };
                let dataset = f.dataset(&plan.path).unwrap();
                let contiguous = lazy.and_then(|file| Contiguous::new(&f, &dataset, plan.whole_len, file));
                let inner = Hdf5WindowInner { dataset, contiguous, _file: f, path: path.clone(), plan, _keep: Box::new(()) };
                Hdf5Window { inner: std::sync::Arc::new(inner), inputs: Vec::new() }
            };
            let mut by_library = source(None);
            let mut direct = source(Some(std::sync::Arc::new(std::fs::File::open(&path).unwrap())));
            let (cols, rows, bands) = (direct.inner.plan.cols, direct.inner.plan.rows, direct.inner.plan.bands);
            let full = crate::Window::full(cols, rows);
            assert_eq!(direct.read_stored(full, &[1], None).unwrap().is_some(), stored, "{dataset}");
            for y in 0..rows {
                for x in 0..cols {
                    for (width, height) in [(1, 1), (cols - x, 1), (1, rows - y), (cols - x, rows - y)] {
                        let w = crate::Window { x, y, width, height };
                        for order in [(1..=bands).collect::<Vec<_>>(), (1..=bands).rev().collect(), vec![bands, 1, bands]] {
                            let expected = by_library.read(0, w, &order).unwrap();
                            assert_eq!(direct.read(0, w, &order).unwrap().to_f64_vec(), expected.to_f64_vec(), "{dataset} {w:?} {order:?}");
                        }
                    }
                }
            }
            assert!(direct.read(0, crate::Window { x: 1, ..full }, &[1]).is_err());
            assert!(direct.read(0, full, &[bands + 1]).is_err());
        }
    }

    /// A contiguous dataset large enough for several threads, opened as a user opens it.
    #[test]
    fn a_large_contiguous_dataset_reads_its_values() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.h5");
        let (bands, rows, cols) = (3, 700, 1100);
        let value = |b: usize, y: usize, x: usize| ((b * rows + y) * cols + x) as f32;
        let values = (0..bands * rows * cols).flat_map(|v| (v as f32).to_le_bytes()).collect();
        let dataset = Dataset {
            name: "cube".into(),
            fill: vec![0; 4],
            dtype: H5Type::Float { size: 4 },
            shape: Some(vec![bands as u64, rows as u64, cols as u64]),
            max_shape: None,
            data: values,
            storage: Storage::default(),
            attrs: Vec::new(),
        };
        let f = File { attrs: Vec::new(), group_attrs: Vec::new(), datatypes: Vec::new(), datasets: vec![dataset] };
        std::fs::write(&path, super::super::hdf5_write::encode(&f)).unwrap();
        let Opened::Window(_, mut source) = open_lazy(&path, path.to_str().unwrap(), None, Box::new(())).unwrap() else {
            panic!("not by window")
        };
        for w in [crate::Window::full(cols, rows), crate::Window { x: 13, y: 7, width: 1000, height: 650 }] {
            let got = crate::cog::WindowSource::read(&mut *source, 0, w, &[2, 3, 1]).unwrap();
            let RasterData::F32(got) = got else { panic!("not f32") };
            let expected = [1, 2, 0]
                .into_iter()
                .flat_map(|b| (w.y..w.y + w.height).flat_map(move |y| (w.x..w.x + w.width).map(move |x| value(b, y, x))));
            assert!(got.into_iter().eq(expected), "{w:?}");
        }
    }

    #[test]
    fn repeated_bands_preserve_order_and_reuse_decoded_samples() {
        use super::super::hdf5_write::{Dataset, File, H5Type, Storage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bands.h5");
        let values: Vec<f32> = (0..3 * 4 * 4).map(|v| v as f32).collect();
        let f = File {
            attrs: Vec::new(),
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![Dataset {
                name: "cube".into(),
                fill: vec![0; 4],
                dtype: H5Type::Float { size: 4 },
                shape: Some(vec![3, 4, 4]),
                max_shape: None,
                data: values.iter().flat_map(|v| v.to_le_bytes()).collect(),
                storage: Storage { chunks: Some(vec![1, 4, 4]), deflate: Some(1) },
                attrs: Vec::new(),
            }],
        };
        std::fs::write(&path, super::super::hdf5_write::encode(&f)).unwrap();
        let Opened::Window(_, mut source) = open_lazy(&path, path.to_str().unwrap(), None, Box::new(())).unwrap() else {
            panic!("expected chunked HDF5 file to open by window");
        };
        let w = crate::Window { x: 1, y: 1, width: 2, height: 2 };
        let req = [3, 1, 2, 3, 1, 1];
        let got = crate::cog::WindowSource::read(&mut *source, 0, w, &req).unwrap().to_f64_vec();
        let expected: Vec<f64> =
            req.iter().flat_map(|&b| (1..3).flat_map(move |y| (1..3).map(move |x| ((b - 1) * 16 + y * 4 + x) as f64))).collect();
        assert_eq!(got, expected);
        // Descending order without duplicates reuses the single coalesced buffer in place:
        // raw (48 B) + typed (48 B) = 96 B.
        let rev = [3, 2, 1];
        let got_rev =
            fallible::with_usable_memory(Some(96), || crate::cog::WindowSource::read(&mut *source, 0, w, &rev)).unwrap().to_f64_vec();
        let expected_rev: Vec<f64> =
            rev.iter().flat_map(|&b| (1..3).flat_map(move |y| (1..3).map(move |x| ((b - 1) * 16 + y * 4 + x) as f64))).collect();
        assert_eq!(got_rev, expected_rev);
        // Ascending multi-run [1, 3] (32 B output, 16 B per plane) can hold 16 B old output +
        // 32 B grown output + 16 B second slice = 64 B when the output buffer reallocates.
        assert!(matches!(
            fallible::with_usable_memory(Some(63), || crate::cog::WindowSource::read(&mut *source, 0, w, &[1, 3])),
            Err(Error::ResourceLimit(_))
        ));
        assert!(fallible::with_usable_memory(Some(64), || crate::cog::WindowSource::read(&mut *source, 0, w, &[1, 3])).is_ok());
        // Scattering [3, 1] preallocates 32 B output + 16 B raw + 16 B typed = 64 B.
        assert!(matches!(
            fallible::with_usable_memory(Some(63), || crate::cog::WindowSource::read(&mut *source, 0, w, &[3, 1])),
            Err(Error::ResourceLimit(_))
        ));
        assert!(fallible::with_usable_memory(Some(64), || crate::cog::WindowSource::read(&mut *source, 0, w, &[3, 1])).is_ok());

        // Non-consecutive strided bands inside a single multi-band chunk coalesce into one slice.
        let path_multi = dir.path().join("multi_band_chunk.h5");
        let vals4: Vec<f32> = (0..(4 * 4 * 4)).map(|i| i as f32).collect();
        let f_multi = File {
            attrs: Vec::new(),
            group_attrs: Vec::new(),
            datatypes: Vec::new(),
            datasets: vec![Dataset {
                name: "cube".into(),
                fill: vec![0; 4],
                dtype: H5Type::Float { size: 4 },
                shape: Some(vec![4, 4, 4]),
                max_shape: None,
                data: vals4.iter().flat_map(|v| v.to_le_bytes()).collect(),
                storage: Storage { chunks: Some(vec![4, 4, 4]), deflate: Some(1) },
                attrs: Vec::new(),
            }],
        };
        std::fs::write(&path_multi, super::super::hdf5_write::encode(&f_multi)).unwrap();
        let Opened::Window(_, mut multi_src) = open_lazy(&path_multi, path_multi.to_str().unwrap(), None, Box::new(())).unwrap() else {
            panic!("expected multi-band chunked HDF5 file to open by window");
        };
        // Assert the planner emits one strided run (step 2) within the 4-band chunk, and splits
        // into two runs when bands sit in separate 1-band chunks.
        assert_eq!(plan_band_runs(&[1, 3], true, 4).collect::<Vec<_>>(), vec![(0, 2, 2)]);
        assert_eq!(plan_band_runs(&[1, 3], true, 1).collect::<Vec<_>>(), vec![(0, 1, 1), (1, 2, 1)]);
        // With single-slice coalescing, [1, 3] needs only 32 B raw + 32 B typed = 64 B (and
        // never triggers the multi-run grow peak).
        let got_odd =
            fallible::with_usable_memory(Some(64), || crate::cog::WindowSource::read(&mut *multi_src, 0, w, &[1, 3])).unwrap().to_f64_vec();
        let expected_odd: Vec<f64> =
            [1usize, 3].iter().flat_map(|&b| (1..3).flat_map(move |y| (1..3).map(move |x| ((b - 1) * 16 + y * 4 + x) as f64))).collect();
        assert_eq!(got_odd, expected_odd);
    }
}
