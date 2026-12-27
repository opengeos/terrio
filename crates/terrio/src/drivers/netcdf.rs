// SPDX-FileCopyrightText: Copyright (c) 2004, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2016, Even Rouault <even.rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2010, Kyle Shannon <kyle at pobox dot com>
// SPDX-FileCopyrightText: Copyright (c) 2021, CLS
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     frmts/netcdf/netcdfdataset.cpp

//! NetCDF (classic CDF-1/2/5 and netCDF-4/HDF5), read with the pure-Rust `netcdf-reader` crate
//! and interpreted as GDAL's netCDF driver does: one variable at a time (a file with several
//! opens its first; `NETCDF:"file.nc":var` selects one), its last two dimensions as rows and
//! columns and any others as bands (a 3-D variable whose last dimension is `bands` or `band`, as
//! EMIT's radiance and reflectance, has it as bands and its first two as rows and columns), the
//! geotransform from the coordinate variables (south-up grids turned north-up), the CRS from the
//! CF grid mapping, `_FillValue` as nodata, and `scale_factor`/`add_offset` reported as metadata
//! (the values stay packed).

use super::common;
use crate::formats::RasterDriver;
use crate::raster::CrsInfo;
use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};
use hdf5_reader::messages::HdfMessage;
use hdf5_reader::object_header::ObjectHeader;
use netcdf_reader::{NcAttrValue, NcAttribute, NcFile, NcFormat, NcGroup, NcType, NcVariable};
use std::path::Path;

fn err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("{}: {e}", crate::vfs::shown_path(path)))
}

/// Parses GDAL's subdataset syntax, `NETCDF:"file.nc":var` (or unquoted): `(file, variable)`.
pub(crate) fn parse_subdataset(s: &str) -> Option<(String, String)> {
    let rest = s.get(..7).filter(|p| p.eq_ignore_ascii_case("NETCDF:")).map(|_| &s[7..])?;
    if let Some(quoted) = rest.strip_prefix('"') {
        let (file, var) = quoted.split_once("\":")?;
        return Some((file.to_string(), var.to_string()));
    }
    let (file, var) = rest.rsplit_once(':')?;
    Some((file.to_string(), var.to_string()))
}

/// netCDF's extensions: an HDF5 file named with one of them is a netCDF-4 file.
pub(crate) const EXTENSIONS: &[&str] = &["nc", "cdf", "nc2", "nc3", "nc4", "gmac"];

/// Whether a file is a netCDF file: a classic one, or an HDF5 one with one of netCDF's extensions
/// (GDAL's HDF5 driver reads the others).
pub(crate) fn is_netcdf(path: &Path) -> bool {
    let mut b = [0u8; 8];
    if std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_err() {
        return false;
    }
    let netcdf_ext = path.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|n| e.eq_ignore_ascii_case(n)));
    b.starts_with(b"CDF") || (netcdf_ext && super::hdf5::has_signature(path))
}

/// Whether a `GDAL` global attribute names GDAL 1.9 or later, the netCDF driver that writes
/// CF-conformant files (`NCDFIsGDALVersionGTE(version, 1900)`): `GDAL 3.12.1, released ...`.
fn gdal_attribute_marks_cf_netcdf(version: &str) -> bool {
    let Some(rest) = version.get(..5).filter(|p| p.eq_ignore_ascii_case("GDAL ")).map(|_| &version[5..]) else {
        return false;
    };
    // 2.0dev of 2011/12/29 was renamed 1.10dev.
    if version.eq_ignore_ascii_case("GDAL 2.0dev, released 2011/12/29") {
        return true;
    }
    let starts = |p: &str| rest.get(..p.len()).is_some_and(|r| r.eq_ignore_ascii_case(p));
    if starts("1.9dev") {
        return true;
    }
    if starts("1.8dev") {
        return false;
    }
    // C's `atoi` of each of the first four `.`-separated tokens, clamped to 0..=99.
    let atoi = |t: &str| {
        let t = t.trim_start();
        let (sign, digits) = match t.as_bytes().first() {
            Some(b'-') => (-1i64, &t[1..]),
            Some(b'+') => (1, &t[1..]),
            _ => (1, t),
        };
        let n: i64 = digits.bytes().take_while(u8::is_ascii_digit).fold(0, |n, d| (n * 10 + i64::from(d - b'0')).min(1000));
        (sign * n).clamp(0, 99)
    };
    let mut v = [0i64; 4];
    for (slot, token) in v.iter_mut().zip(rest.split('.')) {
        *slot = atoi(token);
    }
    let version =
        if v[0] > 1 || v[1] >= 10 { v[0] * 1_000_000 + v[1] * 10_000 + v[2] * 100 } else { v[0] * 1000 + v[1] * 100 + v[2] * 10 + v[3] };
    version >= 1900
}

fn attr<'a>(v: &'a NcVariable, name: &str) -> Option<&'a NcAttrValue> {
    v.attributes().iter().find(|a| a.name == name).map(|a| &a.value)
}

fn attr_str(v: &NcVariable, name: &str) -> Option<String> {
    attr(v, name).and_then(NcAttrValue::as_string)
}

fn attr_f64(v: &NcVariable, name: &str) -> Option<f64> {
    attr(v, name).and_then(NcAttrValue::as_f64)
}

fn attr_fill(v: &NcVariable, name: &str) -> Option<(f64, Option<i128>)> {
    match attr(v, name)? {
        NcAttrValue::Bytes(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::Shorts(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::Ints(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::Int64s(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::UBytes(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::UShorts(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::UInts(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::UInt64s(x) => x.first().map(|&n| (n as f64, Some(i128::from(n)))),
        NcAttrValue::Floats(x) => x.first().map(|&n| (f64::from(n), None)),
        NcAttrValue::Doubles(x) => x.first().map(|&n| (n, None)),
        NcAttrValue::Chars(_) | NcAttrValue::Strings(_) | NcAttrValue::UserDefined { .. } => None,
    }
}

/// An attribute's value as GDAL's netCDF driver writes it in metadata: text as it is, numbers
/// as C formats them (`%.8g` for floats, `%.16g` for doubles), several in braces (`{0,255}`).
/// A compound, opaque or non-string vlen attribute is empty, as GDAL 3.13 leaves it.
fn attr_text(a: &NcAttribute) -> String {
    let list = |parts: Vec<String>| if parts.len() == 1 { parts[0].clone() } else { format!("{{{}}}", parts.join(",")) };
    match &a.value {
        NcAttrValue::Chars(s) => s.clone(),
        NcAttrValue::Strings(v) => v.join(","),
        NcAttrValue::Bytes(v) => list(v.iter().map(i8::to_string).collect()),
        NcAttrValue::UBytes(v) => list(v.iter().map(u8::to_string).collect()),
        NcAttrValue::Shorts(v) => list(v.iter().map(i16::to_string).collect()),
        NcAttrValue::UShorts(v) => list(v.iter().map(u16::to_string).collect()),
        NcAttrValue::Ints(v) => list(v.iter().map(i32::to_string).collect()),
        NcAttrValue::UInts(v) => list(v.iter().map(u32::to_string).collect()),
        NcAttrValue::Int64s(v) => list(v.iter().map(i64::to_string).collect()),
        NcAttrValue::UInt64s(v) => list(v.iter().map(u64::to_string).collect()),
        NcAttrValue::Floats(v) => list(v.iter().map(|x| format_g(f64::from(*x), 8)).collect()),
        NcAttrValue::Doubles(v) => list(v.iter().map(|x| format_g(*x, 16)).collect()),
        NcAttrValue::UserDefined { .. } => String::new(),
    }
}

/// A number as C's `printf("%.{precision}g")` writes it.
fn format_g(x: f64, precision: usize) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let p = precision.max(1);
    let sci = format!("{:.*e}", p - 1, x);
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exponent.parse().unwrap_or(0);
    let trim =
        |s: &str| -> String { if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() } };
    if exp < -4 || exp >= p as i32 {
        format!("{}e{}{:02}", trim(mantissa), if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        trim(&format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, x))
    }
}

/// A coordinate value as GDAL writes it in `NETCDF_DIM_*` metadata: by the variable's type.
fn coordinate_text(v: f64, t: &NcType) -> String {
    match t {
        NcType::Float => format_g(v, 8),
        NcType::Double => format_g(v, 16),
        // Integers, as integers when they are (values were read as doubles).
        _ if v.fract() == 0.0 && v.abs() < 9.007_199_254_740_992e15 => format!("{}", v as i64),
        _ => format_g(v, 16),
    }
}

/// The netCDF type code of a type (`NC_SHORT` is 3), as GDAL's `NETCDF_DIM_<dim>_DEF` gives it.
fn type_code(t: &NcType) -> u8 {
    match t {
        NcType::Byte => 1,
        NcType::Char => 2,
        NcType::Short => 3,
        NcType::Int => 4,
        NcType::Float => 5,
        NcType::Double => 6,
        NcType::UByte => 7,
        NcType::UShort => 8,
        NcType::UInt => 9,
        NcType::Int64 => 10,
        NcType::UInt64 => 11,
        _ => 0,
    }
}

/// The value of a signed type's bits read as unsigned (`_Unsigned = "true"`): negative values
/// of `Byte`, `Short` and `Int` wrap around, others are kept, as GDAL 3.12.2 reads them.
fn as_unsigned(v: f64, t: &NcType) -> f64 {
    let bits = match t {
        NcType::Byte => 8,
        NcType::Short => 16,
        NcType::Int => 32,
        _ => return v,
    };
    if v < 0.0 { v + 2f64.powi(bits) } else { v }
}

/// Replaces the values outside `[lo, hi]` with the nodata value, as GDAL's netCDF driver applies
/// a variable's `valid_range` (or `valid_min` and `valid_max`).
fn mask_outside(data: &mut RasterData, lo: f64, hi: f64, nodata: f64, integer_nodata: Option<i128>) {
    match (&mut *data, integer_nodata) {
        (RasterData::I64(values), Some(nd)) => {
            if let Ok(fill) = i64::try_from(nd) {
                for x in values.iter_mut() {
                    let f = *x as f64;
                    if f < lo || f > hi {
                        *x = fill;
                    }
                }
                return;
            }
        }
        (RasterData::U64(values), Some(nd)) => {
            if let Ok(fill) = u64::try_from(nd) {
                for x in values.iter_mut() {
                    let f = *x as f64;
                    if f < lo || f > hi {
                        *x = fill;
                    }
                }
                return;
            }
        }
        _ => {}
    }
    macro_rules! mask {
        ($($variant:ident),*) => {
            match data {
                $(RasterData::$variant(values) => {
                    for x in values.iter_mut() {
                        let f = *x as f64;
                        if f < lo || f > hi {
                            *x = nodata as _;
                        }
                    }
                })*
            }
        };
    }
    mask!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64)
}

/// A variable and the groups it is in (the root first).
struct VarRef<'a> {
    groups: Vec<&'a NcGroup>,
    v: &'a NcVariable,
    /// Its full name as GDAL names it: `var` in the root group, `/group/var` below it.
    full: String,
}

impl VarRef<'_> {
    /// The path `netcdf-reader` reads it by: `group/subgroup/var`.
    fn read_path(&self) -> String {
        self.full.trim_start_matches('/').to_string()
    }

    /// The full name GDAL gives a variable visible from this one's group: `lon` in the root
    /// group, `/group/lon` below it.
    fn full_name(&self, name: &str) -> Option<String> {
        let (path, _) = self.lookup(name)?;
        Some(if path.contains('/') { format!("/{path}") } else { path })
    }

    /// A variable named `name` visible from this one's group (its group, then the enclosing
    /// ones), or by its absolute path (`/group/var`), with its read path.
    fn lookup(&self, name: &str) -> Option<(String, &NcVariable)> {
        if let Some(abs) = name.strip_prefix('/') {
            let mut parts: Vec<&str> = abs.split('/').filter(|p| !p.is_empty()).collect();
            let leaf = parts.pop()?;
            let mut g = *self.groups.first()?;
            for p in &parts {
                g = g.groups.iter().find(|c| c.name == *p)?;
            }
            let v = g.variables.iter().find(|v| v.name == leaf)?;
            return Some((abs.trim_matches('/').to_string(), v));
        }
        self.lookup_relative(name)
    }

    fn lookup_relative(&self, name: &str) -> Option<(String, &NcVariable)> {
        for depth in (0..self.groups.len()).rev() {
            if let Some(v) = self.groups[depth].variables.iter().find(|v| v.name == name) {
                let prefix: Vec<&str> = self.groups[1..=depth].iter().map(|g| g.name.as_str()).collect();
                let path = if prefix.is_empty() { name.to_string() } else { format!("{}/{name}", prefix.join("/")) };
                return Some((path, v));
            }
        }
        None
    }
}

/// Opens the auxiliary HDF5 handle at most once per NetCDF read, reusing it across
/// variable ordering and `_NoFill` inspection.
struct LazyHdf5<'a> {
    cell: std::cell::OnceCell<Option<hdf5_reader::Hdf5File>>,
    open: &'a dyn Fn() -> Option<hdf5_reader::Hdf5File>,
}

impl<'a> LazyHdf5<'a> {
    fn new(open: &'a dyn Fn() -> Option<hdf5_reader::Hdf5File>) -> Self {
        Self { cell: std::cell::OnceCell::new(), open }
    }

    fn get(&self) -> Option<&hdf5_reader::Hdf5File> {
        self.cell.get_or_init(self.open).as_ref()
    }
}

/// Every variable, in GDAL 3.13.3's order: the root group's in definition order, then each subgroup's
/// (in definition order, recursively). A group that does not track creation order is listed by name.
fn all_variables<'a>(f: &'a NcFile, path: &Path, h5: &LazyHdf5<'_>, ordered: bool) -> Result<Vec<VarRef<'a>>> {
    let root = f.root_group().map_err(|e| err(path, e))?;
    let classic = matches!(f.format(), NcFormat::Classic | NcFormat::Offset64 | NcFormat::Cdf5);
    // NetCDF-4 groups and variables come in the creation order of their HDF5 links when the group
    // tracks it, as netCDF-4 groups do: their definition order. netCDF lists the links of a group
    // that does not track it by name. The file is opened at most once via `h5`.
    let sort_by_name = |group_path: &str| -> bool {
        // Explicit variable lookup needs no ordering. In memory this also avoids copying the
        // entire input into the auxiliary HDF5 reader; classic files need no HDF5 reader either.
        if !ordered || classic {
            return false;
        }
        let header = || {
            let h = h5.get()?;
            let mut g = h.root_group().ok()?;
            for part in group_path.split('/').filter(|p| !p.is_empty()) {
                g = g.group(part).ok()?;
            }
            ObjectHeader::parse_at_storage(g.storage(), g.address(), g.offset_size(), g.length_size()).ok()
        };
        // No Link Info message means untracked links, sorted by name. If reopening or
        // parsing the header fails, retain the reader's order rather than guessing.
        header().is_some_and(|h| !h.messages.iter().any(|m| matches!(m, HdfMessage::LinkInfo(li) if li.creation_order_tracked)))
    };
    fn visit<'a>(chain: Vec<&'a NcGroup>, prefix: &str, sort_by_name: &dyn Fn(&str) -> bool, out: &mut Vec<VarRef<'a>>) {
        let g = *chain.last().unwrap_or(&chain[0]);
        let mut vars: Vec<&NcVariable> = g.variables.iter().collect();
        let mut groups: Vec<&NcGroup> = g.groups.iter().collect();
        if (vars.len() > 1 || groups.len() > 1) && sort_by_name(prefix) {
            vars.sort_by(|a, b| a.name.cmp(&b.name));
            groups.sort_by(|a, b| a.name.cmp(&b.name));
        }
        for v in vars {
            let full = if prefix.is_empty() { v.name.clone() } else { format!("{prefix}/{}", v.name) };
            out.push(VarRef { groups: chain.clone(), v, full });
        }
        for c in groups {
            let mut next = chain.clone();
            next.push(c);
            visit(next, &format!("{prefix}/{}", c.name), sort_by_name, out);
        }
    }
    let mut out = Vec::new();
    visit(vec![root], "", &sort_by_name, &mut out);
    Ok(out)
}

/// The raster variables: two or more dimensions of a numeric type, and not a coordinate or bounds
/// variable.
fn data_variables<'a>(vars: &'a [VarRef<'a>]) -> Vec<&'a VarRef<'a>> {
    let bounds: Vec<String> = vars.iter().filter_map(|r| attr_str(r.v, "bounds")).collect();
    vars.iter()
        .filter(|r| r.v.ndim() >= 2 && !r.v.is_coordinate_variable() && !bounds.contains(&r.v.name) && r.v.dtype().is_primitive())
        .collect()
}

/// GDAL's name of a netCDF type in subdataset descriptions.
fn type_description(t: &NcType) -> &'static str {
    match t {
        NcType::Byte => "8-bit integer",
        NcType::Char => "8-bit character",
        NcType::Short => "16-bit integer",
        NcType::Int => "32-bit integer",
        NcType::Float => "32-bit floating-point",
        NcType::Double => "64-bit floating-point",
        NcType::UByte => "8-bit unsigned integer",
        NcType::UShort => "16-bit unsigned integer",
        NcType::UInt => "32-bit unsigned integer",
        NcType::Int64 => "64-bit integer",
        NcType::UInt64 => "64-bit unsigned integer",
        _ => "",
    }
}

/// The subdatasets of a file, `(name, description)`, as GDAL lists them
/// (`netCDFDataset::CreateSubDatasetList()`): every variable of two or more dimensions.
fn subdatasets(vars: &[VarRef], file: &str) -> Vec<(String, String)> {
    vars.iter()
        .filter(|r| r.v.ndim() >= 2)
        .map(|r| {
            let name = if r.full.contains([' ', ':']) {
                format!("NETCDF:\"{file}\":\"{}\"", r.full)
            } else {
                format!("NETCDF:\"{file}\":{}", r.full)
            };
            let dims: Vec<String> = r.v.dimensions().iter().map(|d| d.size.to_string()).collect();
            let label = attr_str(r.v, "standard_name").unwrap_or_else(|| r.full.clone());
            (name, format!("[{}] {label} ({})", dims.join("x"), type_description(r.v.dtype())))
        })
        .collect()
}

/// The paths of a file's raster variables (`Band1`, `/group/Band1`), as [`read`] names them.
pub(crate) fn data_variable_paths(path: &Path) -> Result<Vec<String>> {
    let f = NcFile::open(path).map_err(|e| err(path, e))?;
    let open = || super::hdf5::open_file(path).ok();
    let h5 = LazyHdf5::new(&open);
    let vars = all_variables(&f, path, &h5, true)?;
    Ok(data_variables(&vars).iter().map(|r| r.full.clone()).collect())
}

use crate::info::INTERNAL;

/// GDAL's metadata of a variable read as a raster: the attributes of the variable and of its
/// coordinate variables (`var#attr`), its other dimensions (`NETCDF_DIM_EXTRA`, `_DEF`,
/// `_VALUES`), and each band's (`BAND_<n>#NETCDF_VARNAME`, the variable's attributes, and the
/// band's value along each other dimension, `BAND_<n>#NETCDF_DIM_<dim>`), the bands numbered with
/// the last dimension varying fastest. Bands interleaved or complex get the attributes only.
fn gdal_variable_metadata(f: &NcFile, var_ref: &VarRef, (y_dim, x_dim): (usize, usize), plain: bool, out: &mut Vec<(String, String)>) {
    let var = var_ref.v;
    let dims = var.dimensions();
    // Variables are named by their full names (`/group/var` below the root), as GDAL names them.
    for d in dims {
        if let Some((_, c)) = var_ref.lookup(&d.name).filter(|(_, c)| c.ndim() == 1) {
            let name = var_ref.full_name(&d.name).unwrap_or_else(|| d.name.clone());
            out.extend(c.attributes().iter().map(|a| (format!("{name}#{}", a.name), attr_text(a))));
        }
    }
    out.extend(var.attributes().iter().map(|a| (format!("{}#{}", var_ref.full, a.name), attr_text(a))));
    // The grid mapping variable's too.
    if let Some(gm) = attr_str(var, "grid_mapping").and_then(|g| g.split_whitespace().next().map(str::to_string))
        && let Some((_, g)) = var_ref.lookup(&gm)
    {
        let name = var_ref.full_name(&gm).unwrap_or(gm);
        out.extend(g.attributes().iter().map(|a| (format!("{name}#{}", a.name), attr_text(a))));
    }
    let extra: Vec<usize> = (0..dims.len()).filter(|&i| i != x_dim && i != y_dim).collect();
    // Each other dimension's coordinate values, as text.
    let mut values: Vec<Vec<String>> = Vec::new();
    if !plain && !extra.is_empty() {
        let names: Vec<&str> = extra.iter().map(|&i| dims[i].name.as_str()).collect();
        out.push(("NETCDF_DIM_EXTRA".into(), format!("{{{}}}", names.join(","))));
        for &i in &extra {
            let d = &dims[i];
            let coord = var_ref.lookup(&d.name).filter(|(_, c)| c.ndim() == 1);
            let t = coord.as_ref().map_or(NcType::Int, |(_, c)| c.dtype().clone());
            let vals: Vec<String> = match coord.and_then(|(p, _)| f.read_variable_as_f64(&p).ok()) {
                Some(a) => a.iter().map(|v| coordinate_text(*v, &t)).collect(),
                None => (0..d.size).map(|k| k.to_string()).collect(),
            };
            out.push((format!("NETCDF_DIM_{}_DEF", d.name), format!("{{{},{}}}", d.size, type_code(&t))));
            let joined = if vals.len() == 1 { vals[0].clone() } else { format!("{{{}}}", vals.join(",")) };
            out.push((format!("NETCDF_DIM_{}_VALUES", d.name), joined));
            values.push(vals);
        }
    }
    let sizes: Vec<usize> = if plain { Vec::new() } else { extra.iter().map(|&i| dims[i].size as usize).collect() };
    let bands: usize = sizes.iter().product::<usize>().max(1);
    // The packing's exact values, for the bands' scales and offsets (GDAL's band scale and
    // offset), as internal items: `TERRIO#BAND_<n>_SCALE`, `TERRIO#BAND_<n>_OFFSET`.
    let packing = [("SCALE", attr_f64(var, "scale_factor")), ("OFFSET", attr_f64(var, "add_offset"))];
    for b in 0..bands {
        let n = b + 1;
        for (what, value) in packing {
            if let Some(v) = value {
                out.push((format!("{INTERNAL}BAND_{n}_{what}"), format!("{v:?}")));
            }
        }
        out.push((format!("BAND_{n}#NETCDF_VARNAME"), var.name.clone()));
        out.extend(var.attributes().iter().map(|a| (format!("BAND_{n}#{}", a.name), attr_text(a))));
        let mut rest = b;
        let mut index = vec![0; sizes.len()];
        for k in (0..sizes.len()).rev() {
            index[k] = rest % sizes[k].max(1);
            rest /= sizes[k].max(1);
        }
        for (k, &i) in extra.iter().enumerate().take(sizes.len()) {
            if let Some(v) = values.get(k).and_then(|v| v.get(index[k])) {
                out.push((format!("BAND_{n}#NETCDF_DIM_{}", dims[i].name), v.clone()));
            }
        }
    }
}

/// Reads a NetCDF variable (by default the first data variable) as a raster. Variables below the
/// root group are named by their path, `/group/var`.
pub(crate) fn read(path: &Path, variable: Option<&str>) -> Result<RasterDataset> {
    let f = NcFile::open(path).map_err(|e| err(path, e))?;
    read_file(&f, path, &|| super::hdf5::open_file(path).ok(), variable)
}

/// Reads a NetCDF variable of a file held in memory: see [`read`]. `name` is the file name.
pub(crate) fn read_bytes(bytes: &[u8], name: &str, variable: Option<&str>) -> Result<RasterDataset> {
    let path = Path::new(name);
    let f = NcFile::from_bytes(bytes).map_err(|e| err(path, e))?;
    read_file(&f, path, &|| super::hdf5::open_bytes(bytes.to_vec(), name).ok(), variable)
}

fn read_file(f: &NcFile, path: &Path, hdf5: &dyn Fn() -> Option<hdf5_reader::Hdf5File>, variable: Option<&str>) -> Result<RasterDataset> {
    with_parsed(f, path, hdf5, variable, |mut ds, plan, add_metadata| {
        set_pixels(&mut ds, plan.read(f, path, None, None)?)?;
        add_metadata(&mut ds);
        Ok(ds)
    })
}

/// Gives a header its pixels, as [`common::make_raster`] checks them: `cols x rows x bands`
/// samples of the header's type.
fn set_pixels(ds: &mut RasterDataset, data: RasterData) -> Result<()> {
    let r = &ds.raster;
    if r.cols.checked_mul(r.rows).and_then(|n| n.checked_mul(r.bands)) != Some(data.len()) || data.data_type() != r.data_type {
        return Err(Error::InvalidData(format!(
            "{} samples of {:?} for {} x {} pixels in {} band(s) of {:?}",
            data.len(),
            data.data_type(),
            r.cols,
            r.rows,
            r.bands,
            r.data_type
        )));
    }
    ds.raster.data = data;
    Ok(())
}

/// A variable of a local file opened to be read by window: see [`open_lazy`].
pub(crate) enum Opened {
    /// The dataset without pixels, and the reader of the windows of its variable.
    Window(Box<RasterDataset>, Box<NcWindow>),
    /// The dataset read whole: a variable that cannot be read by window (complex values, pixel-
    /// interleaved bands, fewer than two dimensions, geolocation arrays).
    Whole(Box<RasterDataset>),
    /// A variable that could not be read by window already ran and failed its native whole decode.
    WholeFailed(Error),
}

#[derive(Default)]
struct ReadAheadState {
    window: Option<(u64, std::sync::Arc<Vec<u8>>)>,
    last_end: Option<u64>,
    /// Remaining bytes the active window selection expects to read, capping read-ahead so short
    /// packed windows do not fetch up to 64 KiB past the selected rows.
    remaining_bytes: Option<usize>,
    /// Maximum forward gap (in bytes) between consecutive range requests treated as adjacent.
    /// Zero except when the read plan establishes that consecutive full records of the sole
    /// classic record variable may be separated by 4-byte record padding (`1..=3` bytes).
    max_gap: u64,
}

/// Positional file storage with a clearable 64 KiB read-ahead window for small sequential range
/// reads (such as packed classic netCDF record variables, which `netcdf-reader` 0.13.0 reads one
/// record per range request). Non-adjacent sparse reads (such as a single column across many rows
/// of a wide classic variable) issue exact range reads so read-ahead does not amplify bytes read.
/// Cleared after open and around each window read so idle readers hold no cache and in-place file
/// truncation surfaces as an I/O error on the next read.
struct ReadAheadStorage {
    inner: hdf5_reader::storage::DynStorage,
    enabled: std::sync::atomic::AtomicBool,
    state: std::sync::Mutex<ReadAheadState>,
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    bytes_read: std::sync::atomic::AtomicU64,
}

impl ReadAheadStorage {
    const WINDOW_BYTES: usize = 64 * 1024;

    fn new(inner: hdf5_reader::storage::DynStorage) -> Self {
        Self {
            inner,
            enabled: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(ReadAheadState::default()),
            #[cfg(test)]
            reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            bytes_read: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn enable(&self) {
        self.enabled.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn clear(&self) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.window = None;
        guard.last_end = None;
        guard.remaining_bytes = None;
        guard.max_gap = 0;
    }

    fn set_window_policy(&self, bytes: Option<usize>, max_gap: u64) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remaining_bytes = bytes;
        guard.max_gap = max_gap;
    }

    #[cfg(test)]
    fn read_count(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    fn bytes_read_count(&self) -> u64 {
        self.bytes_read.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    fn reset_read_count(&self) {
        self.reads.store(0, std::sync::atomic::Ordering::Relaxed);
        self.bytes_read.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

impl hdf5_reader::storage::Storage for ReadAheadStorage {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_range(&self, offset: u64, len: usize) -> hdf5_reader::error::Result<hdf5_reader::storage::StorageBuffer> {
        use hdf5_reader::storage::StorageBuffer;
        if !self.enabled.load(std::sync::atomic::Ordering::Relaxed) || len == 0 || len > Self::WINDOW_BYTES {
            #[cfg(test)]
            self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let raw = self.inner.read_range(offset, len)?;
            #[cfg(test)]
            self.bytes_read.fetch_add(raw.len() as u64, std::sync::atomic::Ordering::Relaxed);
            return Ok(raw);
        }
        let req_end = offset.saturating_add(len as u64);
        let (adjacent, cap_bytes) = {
            let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((start, buf)) = guard.window.as_ref()
                && offset >= *start
                && let Some(rel) = (offset - *start).try_into().ok()
                && let Some(end) = usize::checked_add(rel, len)
                && end <= buf.len()
            {
                let buf = buf.clone();
                let advance = guard
                    .last_end
                    .filter(|&prev| offset >= prev)
                    .map_or(len, |prev| usize::try_from(req_end.saturating_sub(prev)).unwrap_or(usize::MAX));
                guard.last_end = Some(req_end);
                if let Some(rem) = guard.remaining_bytes.as_mut() {
                    *rem = rem.saturating_sub(advance);
                }
                return StorageBuffer::from_shared_owner(buf, rel, len);
            }
            let gap = guard.last_end.and_then(|prev| offset.checked_sub(prev));
            let adjacent = gap.is_some_and(|g| g <= guard.max_gap);
            let cap = guard.remaining_bytes.map_or(Self::WINDOW_BYTES, |rem| {
                let adj = gap.and_then(|g| usize::try_from(g).ok()).unwrap_or(0);
                rem.saturating_sub(adj).min(Self::WINDOW_BYTES)
            });
            (adjacent, cap)
        };
        if !adjacent {
            #[cfg(test)]
            self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let raw = self.inner.read_range(offset, len)?;
            #[cfg(test)]
            self.bytes_read.fetch_add(raw.len() as u64, std::sync::atomic::Ordering::Relaxed);
            let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.window = None;
            guard.last_end = Some(req_end);
            if let Some(rem) = guard.remaining_bytes.as_mut() {
                *rem = rem.saturating_sub(len);
            }
            return Ok(raw);
        }
        let avail = self.inner.len().saturating_sub(offset).min(cap_bytes as u64) as usize;
        let fetch = avail.max(len);
        #[cfg(test)]
        self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let raw = match self.inner.read_range(offset, fetch) {
            Ok(b) => b,
            Err(_) if fetch > len => {
                #[cfg(test)]
                self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let exact = self.inner.read_range(offset, len)?;
                #[cfg(test)]
                self.bytes_read.fetch_add(exact.len() as u64, std::sync::atomic::Ordering::Relaxed);
                let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.window = None;
                guard.last_end = Some(req_end);
                if let Some(rem) = guard.remaining_bytes.as_mut() {
                    *rem = rem.saturating_sub(len);
                }
                return Ok(exact);
            }
            Err(e) => return Err(e),
        };
        #[cfg(test)]
        self.bytes_read.fetch_add(raw.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let buf = std::sync::Arc::new(raw.as_ref().to_vec());
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let advance = guard
            .last_end
            .filter(|&prev| offset >= prev)
            .map_or(len, |prev| usize::try_from(req_end.saturating_sub(prev)).unwrap_or(usize::MAX));
        guard.window = Some((offset, buf.clone()));
        guard.last_end = Some(req_end);
        if let Some(rem) = guard.remaining_bytes.as_mut() {
            *rem = rem.saturating_sub(advance);
        }
        StorageBuffer::from_shared_owner(buf, 0, len)
    }
}

/// Opens a variable of a local file (by default the first data variable) to be read by window: the
/// dataset's header is read, and the pixels of a window are read from the chunks (or the rows of
/// a contiguous variable) it covers alone. `name` is the file as it was named (a URL, for a copy
/// downloaded to `path`), which the reader lists as its input; `keep` is held as long as the
/// reader, for that copy.
pub(crate) fn open_lazy(path: &Path, name: &str, variable: Option<&str>, keep: Box<dyn Send + Sync>) -> Result<Opened> {
    // One positional `FileStorage` handle: classic files stay range-backed instead of retaining a
    // memory map across caller operations (avoiding SIGBUS if the file is truncated in place), and
    // atomic path replacements cannot cause a mismatched reopen.
    let raw = std::fs::File::open(path).map_err(|e| err(path, e))?;
    let raw_storage: hdf5_reader::storage::DynStorage =
        std::sync::Arc::new(hdf5_reader::storage::FileStorage::from_file(raw).map_err(|e| err(path, e))?);
    open_lazy_storage(raw_storage, path, name, variable, keep)
}

/// [`open_lazy`] over a storage handle (a file's, or a remote file's byte ranges), shared by the
/// reader, its auxiliary HDF5 metadata reads and its open-time layout classification. `path` only
/// names the file in messages.
pub(crate) fn open_lazy_storage(
    raw_storage: hdf5_reader::storage::DynStorage,
    path: &Path,
    name: &str,
    variable: Option<&str>,
    keep: Box<dyn Send + Sync>,
) -> Result<Opened> {
    enum Pending {
        Window(Box<RasterDataset>, Plan),
        Whole(Box<RasterDataset>),
        WholeFailed(Error),
    }
    // Classic (CDF-1/2/5) files are wrapped in clearable 64 KiB read-ahead for small sequential
    // record reads; NetCDF-4 shares the handle across `NcFile`, auxiliary HDF5 metadata reads and
    // open-time layout classification.
    let (read_ahead, storage, f) = {
        let read_ahead = std::sync::Arc::new(ReadAheadStorage::new(std::sync::Arc::clone(&raw_storage)));
        let storage: hdf5_reader::storage::DynStorage = read_ahead.clone();
        let f = NcFile::from_storage(storage.clone()).map_err(|e| err(path, e))?;
        (read_ahead, Some(storage), f)
    };
    let pending = with_parsed(
        &f,
        path,
        &|| storage.as_ref().and_then(|s| super::hdf5::open_storage(s.clone(), path).ok()),
        variable,
        |mut ds, plan, add_metadata| {
            // Geolocation arrays are kept by a raster read whole, which the windows of a source do not
            // carry.
            if !plan.by_window() || ds.geolocation.is_some() {
                return Ok(
                    match plan.read(&f, path, None, None).and_then(|data| {
                        set_pixels(&mut ds, data)?;
                        add_metadata(&mut ds);
                        Ok(ds)
                    }) {
                        Ok(ds) => Pending::Whole(Box::new(ds)),
                        Err(e) => Pending::WholeFailed(e),
                    },
                );
            }
            // The first pixel, and (when that pixel fell in an unwritten fill-value chunk) the first
            // written chunk in chunk-index order, are decoded through `f` before building per-band
            // metadata so unsupported filters fail fast where whole-read fallbacks apply, without
            // decoding a written first chunk twice or allocating metadata for failed opens.
            let before = f.chunk_cache_stats();
            let selection = if plan.cols == 1 && plan.rows == 1 && plan.bands == 1 {
                None
            } else {
                Some((crate::Window { x: 0, y: 0, width: 1, height: 1 }, &[1][..]))
            };
            plan.read(&f, path, selection, None)?;
            let after = f.chunk_cache_stats();
            let decoded_written_chunk = before.zip(after).is_some_and(|(b, a)| a.misses > b.misses || a.hits > b.hits);
            let probe_last_contiguous = |plan: &Plan| -> Result<()> {
                // In C-order `[leading..., rows, cols]`, the final stored sample sits at the last
                // leading index, last file row (raster row 0 when south-up, `rows - 1` otherwise) and
                // last column. Probing that sample refuses truncated contiguous spans at open without
                // reading the whole variable or refusing an unallocated fill-only one.
                let last_x = plan.cols - 1;
                let last_y = if plan.south_up { 0 } else { plan.rows - 1 };
                let last_band = plan.bands;
                if (last_x, last_y, last_band) != (0, 0, 1) {
                    plan.read(&f, path, Some((crate::Window { x: last_x, y: last_y, width: 1, height: 1 }, &[last_band][..])), None)?;
                }
                Ok(())
            };
            if matches!(f.format(), NcFormat::Classic | NcFormat::Offset64 | NcFormat::Cdf5) {
                probe_last_contiguous(&plan)?;
            } else if !decoded_written_chunk && let Some(storage) = &storage {
                match super::hdf5::chunk_probe_in_storage(storage.clone(), path, &plan.name)? {
                    super::hdf5::ChunkProbe::NotChunked => probe_last_contiguous(&plan)?,
                    super::hdf5::ChunkProbe::FirstChunk => {
                        if let Some(first) = f.iter_variable_chunks(&plan.name).map_err(|e| err(path, e))?.next() {
                            first.map_err(|e| err(path, e))?;
                        }
                    }
                    super::hdf5::ChunkProbe::Skip => {}
                }
            }
            add_metadata(&mut ds);
            Ok(Pending::Window(Box::new(ds), plan))
        },
    )?;
    read_ahead.clear();
    let classic_read_ahead = matches!(f.format(), NcFormat::Classic | NcFormat::Offset64 | NcFormat::Cdf5);
    if classic_read_ahead {
        read_ahead.enable();
    }
    Ok(match pending {
        Pending::Window(ds, plan) => {
            let window = NcWindow {
                file: std::sync::Arc::new(f),
                raw_storage,
                read_ahead,
                classic_read_ahead,
                path: path.to_path_buf(),
                plan: std::sync::Arc::new(plan),
                inputs: vec![name.to_string()],
                keep: std::sync::Arc::from(keep),
            };
            Opened::Window(ds, Box::new(window))
        }
        Pending::Whole(ds) => Opened::Whole(ds),
        Pending::WholeFailed(e) => Opened::WholeFailed(e),
    })
}

/// How the pixels of a variable are read and what is done to them: the dataset's header says the
/// rest.
struct Plan {
    /// The path `netcdf-reader` reads the variable by.
    name: String,
    dtype: NcType,
    /// A signed type flagged `_Unsigned`, which keeps its bits.
    unsigned: bool,
    /// Pixel-interleaved bands (a trailing `bands` dimension).
    interleaved: bool,
    /// The type of the parts of a complex variable.
    complex: Option<crate::raster::DataType>,
    dimensions: usize,
    cols: usize,
    rows: usize,
    /// The bands of the variable (a complex band is two bands of the raster).
    bands: usize,
    /// The sizes of the dimensions before the rows and columns (of a variable that has no
    /// trailing `bands`): their product is the number of bands.
    leading: Vec<usize>,
    /// A character variable of a netCDF-4 file (an HDF5 string), which the HDF5 reader refuses as
    /// bytes: it is left to the whole read, which refuses it at open.
    hdf5_char: bool,
    /// Whether the file's rows are south-up, read bottom row first.
    south_up: bool,
    /// Exact 64-bit integer nodata when declared by an integer attribute or implicit 64-bit default.
    integer_nodata: Option<i128>,
    /// The values outside `[lo, hi]` become the third/fourth value.
    valid: Option<(f64, f64, f64, Option<i128>)>,
    /// Maximum classic 4-byte record-alignment padding (`0..=3` bytes) between consecutive full
    /// records when this variable is the sole classic record variable; zero otherwise.
    record_pad: u64,
}

fn with_parsed<T>(
    f: &NcFile,
    path: &Path,
    hdf5: &dyn Fn() -> Option<hdf5_reader::Hdf5File>,
    variable: Option<&str>,
    finish: impl FnOnce(RasterDataset, Plan, &mut dyn FnMut(&mut RasterDataset)) -> Result<T>,
) -> Result<T> {
    let h5 = LazyHdf5::new(hdf5);
    let vars = all_variables(f, path, &h5, variable.is_none())?;
    let candidates = data_variables(&vars);
    let var = match variable {
        Some(name) => {
            let name = name.trim_matches('"');
            let wanted = name.trim_start_matches('/');
            vars.iter()
                .find(|r| r.full.trim_start_matches('/') == wanted)
                .filter(|r| r.v.ndim() >= 1)
                .ok_or_else(|| err(path, format!("no raster variable '{name}'")))?
        }
        // The first data variable that no other names in its CF `coordinates` attribute (a
        // geolocation array), as GDAL's netCDF driver ignores those to pick the raster; they stay
        // subdatasets.
        None => {
            let geolocation: Vec<String> = vars
                .iter()
                .filter_map(|r| attr_str(r.v, "coordinates"))
                .flat_map(|c| c.split_whitespace().map(str::to_string).collect::<Vec<_>>())
                .collect();
            *candidates
                .iter()
                .find(|r| !geolocation.contains(&r.v.name))
                .or(candidates.first())
                .ok_or_else(|| err(path, "no variable with two or more dimensions"))?
        }
    };
    let read_path = var.read_path();
    let (var_ref, var) = (var, var.v);
    let dims = var.dimensions();
    let nd = dims.len();
    // The dimensions of the rows and columns: the last two, or the first two before a trailing
    // `bands` dimension (whose values are then pixel-interleaved).
    let interleaved = trailing_bands(var);
    let (y_dim, x_dim) = if interleaved { (0, 1) } else { (nd.saturating_sub(2), nd - 1) };
    let dim_usize = |size: u64| usize::try_from(size).map_err(|_| err(path, "variable dimensions overflow"));
    let cols = dim_usize(dims[x_dim].size)?;
    let rows = if nd >= 2 { dim_usize(dims[y_dim].size)? } else { 1 };
    let bands: usize = if interleaved {
        dim_usize(dims[2].size)?
    } else if nd > 2 {
        dims[..nd - 2]
            .iter()
            .try_fold(1usize, |acc, d| acc.checked_mul(usize::try_from(d.size).ok()?))
            .ok_or_else(|| err(path, "variable dimensions overflow"))?
    } else {
        1
    };
    if cols == 0 || rows == 0 || bands == 0 {
        return Err(err(path, format!("variable '{}' has an empty dimension", var.name)));
    }
    // `_Unsigned` marks the signed types of netCDF-3; GDAL ignores it on `Int64`, which netCDF-4
    // pairs with `UInt64`.
    let unsigned = matches!(var.dtype(), NcType::Byte | NcType::Short | NcType::Int)
        && attr_str(var, "_Unsigned").is_some_and(|s| s.eq_ignore_ascii_case("true"));
    let name = read_path;
    // A compound of two members of the same numeric type: GDAL's complex bands (`CInt16`,
    // `CInt32`, `CFloat32`, `CFloat64`), read as pairs of real and imaginary bands.
    let complex = complex_part(var.dtype());
    let raster_bands = crate::declared::component_band_count(bands, complex.is_some())?;
    // What the variable declares, before its values are read (see `crate::declared`).
    match complex {
        Some(part) => crate::declared::check(cols, rows, raster_bands, part, true)?,
        None => {
            let size = match var.dtype() {
                NcType::Byte | NcType::UByte | NcType::Char => 1,
                NcType::Short | NcType::UShort => 2,
                NcType::Int | NcType::UInt | NcType::Float => 4,
                _ => 8,
            };
            crate::declared::check_bytes(cols, rows, bands, size, false)?;
        }
    }
    let fill_attribute = attr_fill(var, "_FillValue").or_else(|| attr_fill(var, "missing_value"));
    // netCDF-4 variables written without fill values (`_NoFill`): HDF5 datasets whose fill value
    // is undefined, as the netCDF library reads them. Looked for only without a fill value
    // attribute, as netCDF-4 files are opened again for it, and before the values are read: the
    // auxiliary HDF5 handle (in memory, a copy of the input) is released first.
    let no_fill = || {
        attr_str(var, "_NoFill").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || (!matches!(f.format(), NcFormat::Classic | NcFormat::Offset64 | NcFormat::Cdf5)
                && h5
                    .get()
                    .and_then(|h| h.dataset(&format!("/{}", var_ref.read_path())).ok())
                    .is_some_and(|d| d.fill_value().is_none_or(|fv| !fv.defined)))
    };
    let default_fill = fill_attribute.is_none() && !unsigned && complex.is_none() && !no_fill();
    drop(h5);
    let data_type = match complex {
        Some(part) => part,
        None => pixel_type(var.dtype(), unsigned).ok_or_else(|| {
            Error::Unsupported(format!("{}: NetCDF type {:?} is not supported", crate::vfs::shown_path(path), var.dtype()))
        })?,
    };

    // Coordinates: the variables named after the dimensions of the rows and columns.
    // GDAL ignores coordinates not named or marked as spatial ones, unless the file comes from GMT
    // or the variable has `res` and `transform` attributes.
    let ignore_axis_checks = (attr(var, "res").is_some() && attr(var, "transform").is_some())
        || f.global_attributes().is_ok_and(|a| a.iter().any(|a| a.name == "GMT_version"));
    // The axis values, and whether they are stored as floats (spacing is checked more loosely).
    let coord = |d: &str, expected: usize| -> Option<(Vec<f64>, bool, bool)> {
        let (p, v) = var_ref.lookup(d)?;
        let spatial = ignore_axis_checks || is_spatial_axis(v);
        let matches_len = v.ndim() == 1 && v.dimensions().first().is_some_and(|dim| dim.size == expected as u64);
        let values: Vec<f64> =
            (matches_len && spatial).then(|| f.read_variable_as_f64(&p).ok().map(|a| a.iter().copied().collect())).flatten()?;
        (values.len() == expected).then_some((values, matches!(v.dtype(), NcType::Float), is_longitude(v)))
    };
    let (xs, ys) = if nd >= 2 { (coord(&dims[x_dim].name, cols), coord(&dims[y_dim].name, rows)) } else { (None, None) };
    let grid_mapping =
        attr_str(var, "grid_mapping").and_then(|g| var_ref.lookup(g.split_whitespace().next().unwrap_or_default())).map(|(_, v)| v);
    let projected = grid_mapping.and_then(|g| attr_str(g, "grid_mapping_name")).is_some_and(|n| n != "latitude_longitude");
    let xs = xs.map(|(mut x, float, longitude)| {
        if longitude {
            unwrap_longitudes(&mut x);
        }
        (x, float)
    });
    let ys = ys.map(|(y, float, _)| (y, float));
    let mut gt = None;
    let mut south_up = false;
    if let (Some((x, x_float)), Some((y, y_float))) = (&xs, &ys)
        && cols > 1
        && rows > 1
        && evenly_spaced(x, *x_float, false)
        && evenly_spaced(y, *y_float, !projected)
    {
        let dx = (x[cols - 1] - x[0]) / (cols - 1) as f64;
        let dy = (y[rows - 1] - y[0]) / (rows - 1) as f64;
        south_up = dy > 0.0;
        let top = if south_up { y[rows - 1] + dy / 2.0 } else { y[0] - dy / 2.0 };
        gt = Some([x[0] - dx / 2.0, dx, 0.0, top, 0.0, -dy.abs()]);
    }
    let from_coordinates = gt.is_some();
    // GDAL 3.13 also reads the grid mapping's `GeoTransform` when the coordinates give one: an
    // agreeing attribute (made north-up) is kept, and the row order of an axis-aligned grid is
    // then that of a file written by GDAL 1.9 or later (south-up) or not (north-up); a
    // disagreeing one is ignored, with a warning (`netCDFDataset::SetProjectionFromVar`).
    if let Some(coordinate_gt) = gt
        && crate::ops::warp::KernelVersion::configured() == crate::ops::warp::KernelVersion::Gdal313
        && let Some(mut attribute) = grid_mapping.and_then(|g| attr_str(g, "GeoTransform")).and_then(|s| {
            let v: Vec<f64> = s.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            <[f64; 6]>::try_from(v).ok().filter(|g| g.iter().all(|x| x.is_finite()))
        })
    {
        let axis_aligned = |g: &[f64; 6]| g[2] == 0.0 && g[4] == 0.0;
        if attribute[5] > 0.0 && axis_aligned(&attribute) {
            attribute[3] += rows as f64 * attribute[5];
            attribute[5] = -attribute[5];
        }
        // Relative to each attribute element, as GDAL compares them (a zero is compared exactly).
        let max_error = coordinate_gt
            .iter()
            .zip(&attribute)
            .filter_map(|(c, a)| {
                let e = (c - a).abs();
                (e > (a * 1e-6).abs()).then_some(e)
            })
            .fold(0.0, f64::max);
        if max_error > 0.0 {
            crate::warnings::warn(format!(
                "GeoTransform read from attribute of {} variable differs from value calculated from dimension variables (max diff = {max_error}). Using value calculated from dimension variables.",
                attr_str(var, "grid_mapping").unwrap_or_default()
            ));
        } else {
            if axis_aligned(&attribute) {
                let gdal_cf = f.global_attributes().is_ok_and(|a| {
                    a.iter().any(|a| a.name == "GDAL" && a.value.as_string().is_some_and(|v| gdal_attribute_marks_cf_netcdf(&v)))
                });
                south_up = gdal_cf;
            }
            gt = Some(attribute);
        }
    }
    if gt.is_none() {
        gt = grid_mapping.and_then(|g| attr_str(g, "GeoTransform")).and_then(|s| {
            let v: Vec<f64> = s.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            <[f64; 6]>::try_from(v).ok()
        });
        // Without georeferencing, GDAL reads rows bottom-up (netCDF's convention).
        if gt.is_none() && !from_coordinates && rows > 1 {
            south_up = true;
        }
    }
    // GDAL takes the CRS from the grid mapping only: longitude and latitude axes alone leave the
    // raster without one.
    let crs = grid_mapping.and_then(grid_mapping_crs);
    // Geolocation arrays: the CF `coordinates` (or 2D `lon` and `lat` on the variable's
    // dimensions), NASA's ocean color and EMIT layouts, or irregular longitude and latitude axes.
    let file = path.display().to_string();
    let mut geolocation = None;
    if nd >= 2 {
        match cf_geolocation(f, var_ref, var) {
            Some((x, y)) => {
                // The geotransform of coordinate axes that are not these arrays goes, unless the
                // CRS is known.
                let axes_are_arrays =
                    Some(&x) == var_ref.full_name(&dims[x_dim].name).as_ref() && Some(&y) == var_ref.full_name(&dims[y_dim].name).as_ref();
                if !axes_are_arrays && crs.is_none() && from_coordinates {
                    gt = None;
                }
                geolocation = Some((x, y));
            }
            None if gt.is_none() => {
                let axis = |d: &str, test: fn(&NcVariable) -> bool| var_ref.lookup(d).is_some_and(|(_, v)| v.ndim() == 1 && test(v));
                // By the axes' names from the root, which may be in the variable's group.
                if axis(&dims[x_dim].name, is_longitude)
                    && axis(&dims[y_dim].name, is_latitude)
                    && let (Some(x), Some(y)) = (var_ref.full_name(&dims[x_dim].name), var_ref.full_name(&dims[y_dim].name))
                {
                    geolocation = Some((x, y));
                }
            }
            None => {}
        }
    }
    let (mut nodata, mut integer_nodata) = match fill_attribute {
        Some((f, int)) => (Some(f), int),
        None => (None, None),
    };
    // Without one, netCDF's default fill value of the type (not for bytes), as GDAL reports it,
    // unless the variable is written without fill values (`default_fill`, above).
    if default_fill {
        (nodata, integer_nodata) = match var.dtype() {
            NcType::Short => (Some(-32767.0), None),
            NcType::Int => (Some(-2147483647.0), None),
            NcType::Float => (Some(9.969_209_968_386_869e36), None),
            NcType::Double => (Some(9.969_209_968_386_869e36), None),
            NcType::UShort => (Some(65535.0), None),
            NcType::UInt => (Some(4294967295.0), None),
            NcType::Int64 => (Some(-9223372036854775806.0), Some(-9_223_372_036_854_775_806i128)),
            NcType::UInt64 => (Some(18446744073709551614.0), Some(18_446_744_073_709_551_614i128)),
            _ => (None, None),
        };
    }
    // A signed type read as unsigned keeps its fill value's bits.
    if unsigned {
        nodata = nodata.map(|nd| as_unsigned(nd, var.dtype()));
        integer_nodata = None;
    }
    if complex.is_some() {
        nodata = None;
        integer_nodata = None;
    }
    if !matches!(data_type, crate::raster::DataType::I64 | crate::raster::DataType::U64) {
        integer_nodata = None;
    }
    // Values outside the variable's valid range are nodata, as GDAL reads them.
    let mut valid = None;
    if let (Some(nd), None) = (nodata, complex) {
        let range = match attr(var, "valid_range").and_then(|v| v.as_f64_vec()) {
            Some(r) if r.len() == 2 => Some((r[0], r[1])),
            _ => match (attr_f64(var, "valid_min"), attr_f64(var, "valid_max")) {
                (None, None) => None,
                (lo, hi) => Some((lo.unwrap_or(f64::NEG_INFINITY), hi.unwrap_or(f64::INFINITY))),
            },
        };
        if let Some((lo, hi)) = range {
            // The range is in the variable's type: unsigned too when `_Unsigned`, as GDAL reads it.
            let (lo, hi) = if unsigned { (as_unsigned(lo, var.dtype()), as_unsigned(hi, var.dtype())) } else { (lo, hi) };
            // GDAL ignores an inverted range.
            if lo <= hi {
                valid = Some((lo, hi, nd, integer_nodata));
            }
        }
    }
    let has_gt = gt.is_some();
    let mut raster =
        common::raster_header(cols, rows, raster_bands, data_type, gt.unwrap_or(common::NO_GEOTRANSFORM), crs.unwrap_or_default(), nodata)?;
    for a in f.global_attributes().map_err(|e| err(path, e))? {
        raster.metadata.push((format!("NC_GLOBAL#{}", a.name), attr_text(a)));
    }
    // A file of several variables opened without naming one is GDAL's container: its own
    // metadata only (the global attributes and the subdatasets), not the variable's.
    let container = variable.is_none() && candidates.len() > 1;
    if container {
        for (i, (n, d)) in subdatasets(&vars, &file).into_iter().enumerate() {
            raster.metadata.push((format!("SUBDATASET_{}_NAME", i + 1), n));
            raster.metadata.push((format!("SUBDATASET_{}_DESC", i + 1), d));
        }
    }
    let mut out = RasterDataset::with_driver(raster, RasterDriver::NetCDF, nodata.is_some());
    if let Some(int_nd) = integer_nodata {
        out.set_integer_nodata(Some(int_nd));
    }
    out.geotransform_present = Some(has_gt);
    out.complex = complex.is_some();
    // The arrays' CRS: the geographic CRS of the raster's (WGS 84 without one), as GDAL.
    let geographic = out.crs().geographic_wkt();
    out.geolocation = geolocation.map(|(x, y)| crate::Geolocation {
        srs: geographic.unwrap_or_else(|| common::WGS84_LAT_LONG_WKT.to_string()),
        x_dataset: format!("NETCDF:\"{file}\":{x}"),
        x_band: 1,
        y_dataset: format!("NETCDF:\"{file}\":{y}"),
        y_band: 1,
        pixel_offset: 0.0,
        pixel_step: 1.0,
        line_offset: 0.0,
        line_step: 1.0,
        pixel_center: true,
    });
    let leading = if interleaved || nd < 2 { Vec::new() } else { dims[..nd - 2].iter().map(|d| d.size as usize).collect() };
    let is_classic = matches!(f.format(), NcFormat::Classic | NcFormat::Offset64 | NcFormat::Cdf5);
    let record_pad = if is_classic && dims.first().is_some_and(|d| d.is_unlimited) {
        let sole_record_var = vars.iter().filter(|r| r.v.dimensions().first().is_some_and(|d| d.is_unlimited)).count() == 1;
        if sole_record_var {
            nc_disk_elem(var.dtype())
                .and_then(|elem| dims[1..].iter().try_fold(elem as u64, |acc, d| acc.checked_mul(d.size)))
                .map_or(0, |rec_bytes| (4 - (rec_bytes % 4)) % 4)
        } else {
            0
        }
    } else {
        0
    };
    let plan = Plan {
        name,
        dtype: var.dtype().clone(),
        unsigned,
        interleaved,
        complex,
        dimensions: nd,
        cols,
        rows,
        bands,
        leading,
        hdf5_char: matches!(var.dtype(), NcType::Char) && !is_classic,
        south_up,
        integer_nodata,
        valid,
        record_pad,
    };
    let plain = interleaved || complex.is_some();
    let mut add_metadata = |ds: &mut RasterDataset| {
        if !container {
            gdal_variable_metadata(f, var_ref, (y_dim, x_dim), plain, &mut ds.raster.metadata);
            // Each band's items on the band too, as GDAL's netCDF driver gives them.
            ds.band_metadata.resize_with(ds.band_count(), Default::default);
            for (k, v) in &ds.raster.metadata {
                if let Some((band, key)) = crate::ops::compare::band_item(k)
                    && let Some(meta) = ds.band_metadata.get_mut(band.wrapping_sub(1))
                {
                    meta.items.push((key.to_string(), v.clone()));
                }
            }
        }
    };
    finish(out, plan, &mut add_metadata)
}

/// The type of the pixels of a numeric variable.
fn pixel_type(t: &NcType, unsigned: bool) -> Option<crate::raster::DataType> {
    use crate::raster::DataType as D;
    Some(match (t, unsigned) {
        (NcType::Byte, false) => D::I8,
        (NcType::Byte, true) | (NcType::UByte, _) | (NcType::Char, _) => D::U8,
        (NcType::Short, false) => D::I16,
        (NcType::Short, true) | (NcType::UShort, _) => D::U16,
        (NcType::Int, false) => D::I32,
        (NcType::Int, true) | (NcType::UInt, _) => D::U32,
        (NcType::Int64, _) => D::I64,
        (NcType::UInt64, _) => D::U64,
        (NcType::Float, _) => D::F32,
        (NcType::Double, _) => D::F64,
        _ => return None,
    })
}

impl Plan {
    /// Whether windows are read from the variable's chunks or rows: not pixel-interleaved or
    /// complex variables, nor those of fewer than two dimensions.
    fn by_window(&self) -> bool {
        !self.interleaved && self.complex.is_none() && self.dimensions >= 2 && !self.hdf5_char
    }

    /// The samples of the variable (`None`) or of a window of some bands (numbered from 1), band
    /// after band, row 0 at the top.
    fn read(
        &self,
        f: &NcFile,
        path: &Path,
        window: Option<(crate::Window, &[usize])>,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        let (mut data, width, height) = match window {
            None => (self.read_whole(f, path)?, self.cols, self.rows),
            Some((w, bands)) => (self.read_window(f, path, w, bands, cancel)?, w.width, w.height),
        };
        if let Some((lo, hi, nodata, integer_nodata)) = self.valid {
            mask_outside(&mut data, lo, hi, nodata, integer_nodata);
        }
        if self.south_up {
            flip_rows(&mut data, width, height);
        }
        Ok(data)
    }

    fn read_whole(&self, f: &NcFile, path: &Path) -> Result<RasterData> {
        let name = &self.name;
        // The values band by band: pixel-interleaved ones are read through their bands axis first.
        macro_rules! values {
            ($t:ty) => {{
                let a = f.read_variable::<$t>(name).map_err(|e| err(path, e))?;
                if self.interleaved { a.permuted_axes(vec![2, 0, 1]) } else { a }
            }};
        }
        macro_rules! typed {
            ($t:ty, $variant:ident) => {
                RasterData::$variant(values!($t).iter().copied().collect())
            };
        }
        // Signed types flagged `_Unsigned` keep their bits.
        macro_rules! reinterpret {
            ($t:ty, $u:ty, $variant:ident) => {
                RasterData::$variant(values!($t).iter().map(|v| *v as $u).collect())
            };
        }
        Ok(match (&self.dtype, self.unsigned) {
            _ if self.complex.is_some() => {
                let part = self.complex.unwrap_or(crate::raster::DataType::F32);
                let raw = f.read_variable_native_bytes(name).map_err(|e| err(path, e))?;
                complex_bands(&raw, part, self.cols * self.rows, self.bands, self.interleaved)?
            }
            (NcType::Byte, false) => typed!(i8, I8),
            (NcType::Byte, true) => reinterpret!(i8, u8, U8),
            (NcType::UByte, _) | (NcType::Char, _) => typed!(u8, U8),
            (NcType::Short, false) => typed!(i16, I16),
            (NcType::Short, true) => reinterpret!(i16, u16, U16),
            (NcType::UShort, _) => typed!(u16, U16),
            (NcType::Int, false) => typed!(i32, I32),
            (NcType::Int, true) => reinterpret!(i32, u32, U32),
            (NcType::UInt, _) => typed!(u32, U32),
            (NcType::Int64, _) => typed!(i64, I64),
            (NcType::UInt64, _) => typed!(u64, U64),
            (NcType::Float, _) => typed!(f32, F32),
            (NcType::Double, _) => typed!(f64, F64),
            (t, _) => return Err(Error::Unsupported(format!("{}: NetCDF type {t:?} is not supported", crate::vfs::shown_path(path)))),
        })
    }
}

impl Plan {
    /// A window of some bands (numbered from 1), band after band, in the file's row order
    /// within the window: each run of bands that follow one another in a variable of one leading
    /// dimension is one slice, so that a chunk holding several of them is decoded once.
    fn read_window(
        &self,
        f: &NcFile,
        path: &Path,
        w: crate::Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        macro_rules! slices {
            ($t:ty) => {
                self.slices::<$t>(f, path, w, bands, cancel)?
            };
        }
        // Signed types flagged `_Unsigned` keep their bits.
        macro_rules! reinterpret {
            ($t:ty, $u:ty, $variant:ident) => {
                RasterData::$variant(slices!($t).into_iter().map(|v| v as $u).collect())
            };
        }
        Ok(match (&self.dtype, self.unsigned) {
            (NcType::Byte, false) => RasterData::I8(slices!(i8)),
            (NcType::Byte, true) => reinterpret!(i8, u8, U8),
            (NcType::UByte, _) | (NcType::Char, _) => RasterData::U8(slices!(u8)),
            (NcType::Short, false) => RasterData::I16(slices!(i16)),
            (NcType::Short, true) => reinterpret!(i16, u16, U16),
            (NcType::UShort, _) => RasterData::U16(slices!(u16)),
            (NcType::Int, false) => RasterData::I32(slices!(i32)),
            (NcType::Int, true) => reinterpret!(i32, u32, U32),
            (NcType::UInt, _) => RasterData::U32(slices!(u32)),
            (NcType::Int64, _) => RasterData::I64(slices!(i64)),
            (NcType::UInt64, _) => RasterData::U64(slices!(u64)),
            (NcType::Float, _) => RasterData::F32(slices!(f32)),
            (NcType::Double, _) => RasterData::F64(slices!(f64)),
            (t, _) => return Err(Error::Unsupported(format!("{}: NetCDF type {t:?} is not supported", crate::vfs::shown_path(path)))),
        })
    }

    fn slices<T: netcdf_reader::NcReadable + Copy + Default>(
        &self,
        f: &NcFile,
        path: &Path,
        w: crate::Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Vec<T>> {
        use netcdf_reader::{NcSliceInfo, NcSliceInfoElem::Slice};
        let first_row = if self.south_up { self.rows - w.y - w.height } else { w.y };
        let range = |start: usize, count: usize| Slice { start: start as u64, end: (start + count) as u64, step: 1 };
        let mut out = Vec::new();
        let n = crate::dataset::fallible::len(&[w.width, w.height, bands.len()], "a netCDF window")?;
        // For classic netCDF, `netcdf-reader` builds one span record per non-adjacent row; batch
        // large non-contiguous selections so the span plan stays bounded alongside the pixel buffers.
        const CLASSIC_ROW_BATCH: usize = 8192;
        let is_classic = !matches!(f.format(), netcdf_reader::NcFormat::Nc4 | netcdf_reader::NcFormat::Nc4Classic);
        let classic_spans = if is_classic {
            if w.width < self.cols {
                bands.len().saturating_mul(w.height)
            } else if w.height < self.rows {
                bands.len()
            } else {
                1
            }
        } else {
            0
        };
        if classic_spans > CLASSIC_ROW_BATCH {
            let batch_rows = CLASSIC_ROW_BATCH.min(w.height);
            let output_bytes = n.checked_mul(size_of::<T>());
            let batch_decoder_bytes =
                batch_rows.checked_mul(w.width).and_then(|v| v.checked_mul(size_of::<T>())).and_then(|b| b.checked_mul(2));
            let span_bytes = batch_rows.checked_mul(32);
            let peak = output_bytes
                .and_then(|o| batch_decoder_bytes.and_then(|d| o.checked_add(d)))
                .and_then(|s| span_bytes.and_then(|sp| s.checked_add(sp)));
            crate::dataset::fallible::check_usable(peak, || format!("netCDF variable {}: window slice", self.name))
                .map_err(Error::ResourceLimit)?;
            crate::dataset::fallible::reserve(&mut out, n, "a netCDF window")?;
            let plane_len = w.width * w.height;
            let mut seen: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
            for (pos, &band) in bands.iter().enumerate() {
                if let Some(&prev_pos) = seen.get(&band) {
                    let start = prev_pos * plane_len;
                    out.extend_from_within(start..start + plane_len);
                    continue;
                }
                seen.insert(band, pos);
                let mut rest = band - 1;
                let mut at = vec![0; self.leading.len()];
                for (k, size) in self.leading.iter().enumerate().rev() {
                    at[k] = rest % size;
                    rest /= size;
                }
                for row_off in (0..w.height).step_by(batch_rows) {
                    if let Some(c) = cancel {
                        c.check()?;
                    }
                    let bh = (w.height - row_off).min(batch_rows);
                    let mut selections: Vec<_> = at.iter().map(|&a| range(a, 1)).collect();
                    selections.push(range(first_row + row_off, bh));
                    selections.push(range(w.x, w.width));
                    let a = f.read_variable_slice::<T>(&self.name, &NcSliceInfo { selections }).map_err(|e| err(path, e))?;
                    out.extend(a.iter().copied());
                }
            }
            if let Some(c) = cancel {
                c.check()?;
            }
            return Ok(out);
        }
        let in_slice_order = bands.windows(2).all(|w| w[0] < w[1]);
        if !in_slice_order {
            // Sort and deduplicate reordered or repeated bands using O(unique bands) planning
            // memory (storing only each distinct band's first output position) so repeated bands
            // do not allocate a position list proportional to `bands.len()`.
            let mut first_pos: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
            for (pos, &b) in bands.iter().enumerate() {
                first_pos.entry(b).or_insert(pos);
            }
            let unique: Vec<usize> = first_pos.keys().copied().collect();
            let mut unique_runs: Vec<(usize, usize)> = Vec::new();
            let mut i = 0;
            while i < unique.len() {
                let mut j = i + 1;
                if self.leading.len() == 1 {
                    while j < unique.len() && unique[j] == unique[j - 1] + 1 {
                        j += 1;
                    }
                }
                unique_runs.push((i, j));
                i = j;
            }
            let plane_len = w.width * w.height;
            let read_run = |i: usize, j: usize| -> Result<Vec<T>> {
                let mut rest = unique[i] - 1;
                let mut at = vec![0; self.leading.len()];
                for (k, size) in self.leading.iter().enumerate().rev() {
                    at[k] = rest % size;
                    rest /= size;
                }
                let mut selections: Vec<_> = at.iter().enumerate().map(|(k, &a)| range(a, if k == 0 { j - i } else { 1 })).collect();
                selections.push(range(first_row, w.height));
                selections.push(range(w.x, w.width));
                let a = f.read_variable_slice::<T>(&self.name, &NcSliceInfo { selections }).map_err(|e| err(path, e))?;
                let (first, len) = (a.as_ptr(), a.len());
                Ok(if a.is_standard_layout() {
                    let (values, _) = a.into_raw_vec_and_offset();
                    let at = (first as usize - values.as_ptr() as usize) / size_of::<T>();
                    if at == 0 && values.len() == len { values } else { values[at..at + len].to_vec() }
                } else {
                    a.iter().copied().collect()
                })
            };
            if unique_runs.len() == 1 && unique.len() == bands.len() {
                // A permutation of a single contiguous run: decode the run once (raw + typed
                // buffers coexist inside `read_variable_slice`) and permute its planes in place
                // with no second output buffer.
                let peak = n.checked_mul(size_of::<T>()).and_then(|b| b.checked_mul(2));
                crate::dataset::fallible::check_usable(peak, || format!("netCDF variable {}: window slice", self.name))
                    .map_err(Error::ResourceLimit)?;
                if let Some(c) = cancel {
                    c.check()?;
                }
                let (i, j) = unique_runs[0];
                out = read_run(i, j)?;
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
                // The preallocated result buffer coexists with the decoder's raw and typed slice
                // buffers (`2 * max_run` planes) while scattering.
                let max_run = unique_runs.iter().map(|&(i, j)| j - i).max().unwrap_or(0);
                let output_bytes = n.checked_mul(size_of::<T>());
                let decoder_bytes =
                    max_run.checked_mul(plane_len).and_then(|v| v.checked_mul(size_of::<T>())).and_then(|b| b.checked_mul(2));
                let peak = output_bytes.and_then(|o| decoder_bytes.and_then(|d| o.checked_add(d)));
                crate::dataset::fallible::check_usable(peak, || format!("netCDF variable {}: window band scatter", self.name))
                    .map_err(Error::ResourceLimit)?;
                crate::dataset::fallible::reserve(&mut out, n, "a netCDF window")?;
                out.resize(n, T::default());
                for &(i, j) in &unique_runs {
                    if let Some(c) = cancel {
                        c.check()?;
                    }
                    let vals = read_run(i, j)?;
                    for (k, &band) in unique[i..j].iter().enumerate() {
                        let dst_pos = first_pos[&band];
                        out[dst_pos * plane_len..(dst_pos + 1) * plane_len].copy_from_slice(&vals[k * plane_len..(k + 1) * plane_len]);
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
            if let Some(c) = cancel {
                c.check()?;
            }
            return Ok(out);
        }
        let plane_len = w.width * w.height;
        let single_leading = self.leading.len() == 1;
        // Generate coalesced adjacent runs on demand (O(1) planner memory) so sparse ascending
        // band lists cannot allocate an unbudgeted run vector before the peak checks.
        let runs = || {
            let mut i = 0;
            std::iter::from_fn(move || {
                if i >= bands.len() {
                    return None;
                }
                let start = i;
                let mut j = i + 1;
                if single_leading {
                    while j < bands.len() && bands[j] == bands[j - 1] + 1 {
                        j += 1;
                    }
                }
                i = j;
                Some((start, j))
            })
        };
        // Account for the live output buffer alongside the decoder's raw and typed buffers for
        // each coalesced run before decoding, checking the maximum peak once against usable memory.
        let output_bytes = n.checked_mul(size_of::<T>());
        let mut cap_bytes: Option<usize> = Some(0);
        let mut max_peak: Option<usize> = Some(0);
        for (idx, (i, j)) in runs().enumerate() {
            let typed_bytes = (j - i).checked_mul(plane_len).and_then(|v| v.checked_mul(size_of::<T>()));
            let decoder_bytes = typed_bytes.and_then(|b| b.checked_mul(2));
            let decode_peak = cap_bytes.and_then(|c| decoder_bytes.and_then(|d| c.checked_add(d)));
            max_peak = max_peak.zip(decode_peak).map(|(a, b)| a.max(b));
            if idx > 0 {
                let old_out = if idx == 1 { cap_bytes } else { Some(0) };
                let extend_peak = old_out
                    .and_then(|old| output_bytes.and_then(|o| old.checked_add(o)))
                    .and_then(|s| typed_bytes.and_then(|t| s.checked_add(t)));
                max_peak = max_peak.zip(extend_peak).map(|(a, b)| a.max(b));
            }
            cap_bytes = if idx == 0 { typed_bytes } else { output_bytes };
        }
        crate::dataset::fallible::check_usable(max_peak, || format!("netCDF variable {}: window slice", self.name))
            .map_err(Error::ResourceLimit)?;
        for (i, j) in runs() {
            if let Some(c) = cancel {
                c.check()?;
            }
            // The indices of band `bands[i]` along the leading dimensions.
            let mut rest = bands[i] - 1;
            let mut at = vec![0; self.leading.len()];
            for (k, size) in self.leading.iter().enumerate().rev() {
                at[k] = rest % size;
                rest /= size;
            }
            let mut selections: Vec<_> = at.iter().enumerate().map(|(k, &a)| range(a, if k == 0 { j - i } else { 1 })).collect();
            selections.push(range(first_row, w.height));
            selections.push(range(w.x, w.width));
            let a = f.read_variable_slice::<T>(&self.name, &NcSliceInfo { selections }).map_err(|e| err(path, e))?;
            // The first slice's values are taken as they are, not copied, when they are all of the
            // array's buffer (as `ndarray_ext`'s `into_buffer` checks, which needs the `ndarray` feature).
            let (first, len) = (a.as_ptr(), a.len());
            if out.is_empty() && a.is_standard_layout() {
                let (values, _) = a.into_raw_vec_and_offset();
                let at = (first as usize - values.as_ptr() as usize) / size_of::<T>();
                out = if at == 0 && values.len() == len { values } else { values[at..at + len].to_vec() };
            } else {
                // Room for the other slices, reserved once the first slice's buffer is held (or
                // here, for a first slice that is copied): a window of one slice holds its values
                // once besides what the reader decodes them from.
                if out.capacity() < n {
                    let extra = n - out.len();
                    crate::dataset::fallible::reserve(&mut out, extra, "a netCDF window")?;
                }
                out.extend(a.iter().copied());
            }
        }
        if let Some(c) = cancel {
            c.check()?;
        }
        Ok(out)
    }
}

/// On-disk byte width of a scalar netCDF type, for read-ahead window byte bounds.
fn nc_disk_elem(dtype: &NcType) -> Option<usize> {
    match dtype {
        NcType::Byte | NcType::UByte | NcType::Char => Some(1),
        NcType::Short | NcType::UShort => Some(2),
        NcType::Int | NcType::UInt | NcType::Float => Some(4),
        NcType::Int64 | NcType::UInt64 | NcType::Double => Some(8),
        _ => None,
    }
}

/// The reader of the windows of a variable of a local file.
pub(crate) struct NcWindow {
    file: std::sync::Arc<NcFile>,
    raw_storage: hdf5_reader::storage::DynStorage,
    read_ahead: std::sync::Arc<ReadAheadStorage>,
    classic_read_ahead: bool,
    path: std::path::PathBuf,
    plan: std::sync::Arc<Plan>,
    inputs: Vec<String>,
    /// What the file is read from, for a copy of a remote one.
    keep: std::sync::Arc<dyn Send + Sync>,
}

impl NcWindow {
    /// Adds an applied sidecar (such as a `.aux.xml` PAM file) to the window source's file list.
    pub(crate) fn add_input(&mut self, path: String) {
        self.inputs.push(path);
    }
}

impl crate::cog::WindowSource for NcWindow {
    fn shared_clone(&self) -> Option<Box<dyn crate::cog::WindowSource>> {
        if !self.classic_read_ahead {
            // NetCDF-4 leaves read-ahead disabled (pass-through on the open `FileStorage`), so
            // clones share `NcFile` and its chunk cache directly without reopening the path.
            return Some(Box::new(Self {
                file: std::sync::Arc::clone(&self.file),
                raw_storage: std::sync::Arc::clone(&self.raw_storage),
                read_ahead: std::sync::Arc::clone(&self.read_ahead),
                classic_read_ahead: false,
                path: self.path.clone(),
                plan: std::sync::Arc::clone(&self.plan),
                inputs: self.inputs.clone(),
                keep: std::sync::Arc::clone(&self.keep),
            }));
        }
        // Classic formats use a per-reader read-ahead buffer over the same open `FileStorage`
        // file descriptor so concurrent threads do not contend on or clear each other's buffer
        // and never reopen the filesystem path by name.
        let read_ahead = std::sync::Arc::new(ReadAheadStorage::new(std::sync::Arc::clone(&self.raw_storage)));
        let storage: hdf5_reader::storage::DynStorage = read_ahead.clone();
        let file = NcFile::from_storage(storage).ok()?;
        read_ahead.clear();
        read_ahead.enable();
        Some(Box::new(Self {
            file: std::sync::Arc::new(file),
            raw_storage: std::sync::Arc::clone(&self.raw_storage),
            read_ahead,
            classic_read_ahead: true,
            path: self.path.clone(),
            plan: std::sync::Arc::clone(&self.plan),
            inputs: self.inputs.clone(),
            keep: std::sync::Arc::clone(&self.keep),
        }))
    }

    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }

    fn band_integer_nodata(&self, band: usize, overview: Option<usize>) -> Option<i128> {
        (overview.is_none() && (1..=self.plan.bands).contains(&band)).then_some(self.plan.integer_nodata).flatten()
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
            return Err(Error::InvalidArgument("netCDF variables have no overviews".into()));
        }
        if let Some(c) = cancel {
            c.check()?;
        }
        // Invalidate any prior read-ahead buffer before reading so in-place truncation surfaces
        // as an I/O error rather than returning cached bytes, and clear again when returning so
        // idle windows retain no cache buffer.
        self.read_ahead.clear();
        struct ClearOnDrop<'a>(&'a ReadAheadStorage);
        impl Drop for ClearOnDrop<'_> {
            fn drop(&mut self) {
                self.0.clear();
            }
        }
        let _clear = ClearOnDrop(&self.read_ahead);
        let p = &self.plan;
        window.check(p.cols, p.rows)?;
        let bands = crate::cog::read_bands(bands, p.bands)?;
        let disk_elem = nc_disk_elem(&p.dtype);
        let full_records = window.width == p.cols
            && (p.leading.is_empty() || (window.height == p.rows && p.leading.len() == 1 && bands.windows(2).all(|b| b[1] == b[0] + 1)));
        let max_gap = if full_records { p.record_pad } else { 0 };
        let selected_records = if p.leading.is_empty() { window.height } else { bands.len() };
        let padding_bytes = selected_records.saturating_sub(1).checked_mul(usize::try_from(max_gap).unwrap_or(usize::MAX));
        let expected_bytes = disk_elem
            .and_then(|elem| [window.width, window.height, bands.len(), elem].into_iter().try_fold(1usize, usize::checked_mul))
            .and_then(|bytes| padding_bytes.and_then(|pad| bytes.checked_add(pad)));
        self.read_ahead.set_window_policy(expected_bytes, max_gap);
        if let Some(data_type) = pixel_type(&p.dtype, p.unsigned) {
            crate::dataset::fallible::check_raster_buffer("a window", window.width, window.height, bands.len(), data_type)?;
        }
        let whole = window == crate::Window::full(p.cols, p.rows) && bands.iter().copied().eq(1..=p.bands);
        if whole && let Some(data_type) = pixel_type(&p.dtype, p.unsigned) {
            // The variable is read into an array, then copied into the raster's samples: both are
            // held at once.
            let bytes = [p.cols, p.rows, p.bands, data_type.size_bytes(), 2].iter().try_fold(1usize, |n, &d| n.checked_mul(d));
            crate::dataset::fallible::check_usable(bytes, || format!("netCDF variable {} read whole", p.name))
                .map_err(Error::ResourceLimit)?;
        }
        let selection = if whole { None } else { Some((window, bands.as_slice())) };
        let data = p.read(&self.file, &self.path, selection, cancel)?;
        if let Some(c) = cancel {
            c.check()?;
        }
        Ok(data)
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

/// Whether a variable is laid out as EMIT's radiance and reflectance, `(downtrack, crosstrack,
/// bands)`: three dimensions, the last named `bands` or `band` (exactly), which GDAL's netCDF driver
/// reads as the bands, the first two as the rows and columns.
fn trailing_bands(v: &NcVariable) -> bool {
    let dims = v.dimensions();
    dims.len() == 3 && matches!(dims[2].name.as_str(), "bands" | "band")
}

/// Whether a variable holds longitudes, as GDAL's `NCDFIsVarLongitude()` decides for an existing
/// variable: by its units, standard name, axis or long name, not with units `m` or `1`.
fn is_longitude(v: &NcVariable) -> bool {
    is_axis(v, &["degrees_east", "degree_east", "degrees_E"], "longitude", "X")
}

/// Whether a variable holds latitudes (`NCDFIsVarLatitude()`).
fn is_latitude(v: &NcVariable) -> bool {
    is_axis(v, &["degrees_north", "degree_north", "degrees_N"], "latitude", "Y")
}

fn is_axis(v: &NcVariable, units: &[&str], name: &str, axis: &str) -> bool {
    let get = |k: &str| attr_str(v, k).map(|s| s.trim_end_matches('\0').to_string());
    let is = |k: &str, values: &[&str]| get(k).is_some_and(|s| values.iter().any(|x| s.eq_ignore_ascii_case(x)));
    let found = is("units", units) || is("standard_name", &[name]) || is("axis", &[axis]) || is("long_name", &[name]);
    found && !is("units", &["m", "1"])
}

/// The geolocation arrays of a variable, as GDAL's netCDF driver finds them
/// (`ProcessCFGeolocation()`): the longitude and latitude variables its CF `coordinates`
/// attribute names (or 2D `lon` and `lat` variables on its last two dimensions), else NASA's
/// ocean color layout (`navigation_data`) and EMIT's (`location`, for 2-D variables and those of a
/// trailing `bands` dimension). Their full names.
fn cf_geolocation(f: &NcFile, var_ref: &VarRef, var: &NcVariable) -> Option<(String, String)> {
    let dims = var.dimensions();
    let nd = dims.len();
    let same_dims = |a: &[netcdf_reader::NcDimension], b: &[netcdf_reader::NcDimension]| {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.name == y.name && x.size == y.size)
    };
    let coordinates = attr_str(var, "coordinates").or_else(|| {
        // `lon` and `lat` in the variable's own group, on its last two dimensions (so never for a
        // variable of a trailing `bands` dimension, as in GDAL).
        let group = var_ref.groups.last()?;
        let lon = group.variables.iter().find(|v| v.name == "lon")?;
        let lat = group.variables.iter().find(|v| v.name == "lat")?;
        (lon.ndim() == 2
            && lat.ndim() == 2
            && same_dims(lon.dimensions(), lat.dimensions())
            && same_dims(lon.dimensions(), &dims[nd - 2..]))
        .then(|| "lon lat".to_string())
    });
    if let Some(coordinates) = coordinates {
        let tokens: Vec<&str> = coordinates.split_whitespace().collect();
        if tokens.len() < 2 {
            return None;
        }
        let (mut x, mut y) = (None, None);
        for t in tokens {
            let Some((_, v)) = var_ref.lookup(t) else { continue };
            if is_longitude(v) {
                x = Some(t);
            } else if is_latitude(v) {
                y = Some(t);
            }
        }
        return Some((var_ref.full_name(x?)?, var_ref.full_name(y?)?));
    }
    let root = f.root_group().ok()?;
    let group_named = |name: &str| root.groups.iter().find(|g| g.name == name);
    let pair = |g: &NcGroup, lon: &str, lat: &str| -> Option<(Vec<netcdf_reader::NcDimension>, Vec<netcdf_reader::NcDimension>)> {
        let (lon, lat) = (g.variables.iter().find(|v| v.name == lon)?, g.variables.iter().find(|v| v.name == lat)?);
        (lon.ndim() == 2 && lat.ndim() == 2).then(|| (lon.dimensions().to_vec(), lat.dimensions().to_vec()))
    };
    // NASA ocean color level 2: geophysical_data variables, navigation_data/longitude and
    // latitude of the same sizes.
    let in_group = var_ref.groups.last().map(|g| g.name.as_str());
    if in_group == Some("geophysical_data")
        && nd == 2
        && let Some(nav) = group_named("navigation_data")
        && let Some((lon, lat)) = pair(nav, "longitude", "latitude")
        && lon.iter().map(|d| &d.name).eq(lat.iter().map(|d| &d.name))
        && lon.iter().map(|d| d.size).eq(dims.iter().map(|d| d.size))
    {
        return Some(("/navigation_data/longitude".into(), "/navigation_data/latitude".into()));
    }
    // EMIT: location/lon and lat on the variable's first two dimensions (its rows and columns),
    // by name.
    if (nd == 2 || trailing_bands(var))
        && let Some(loc) = group_named("location")
        && let Some((lon, lat)) = pair(loc, "lon", "lat")
        && same_dims(&lon, &lat)
        && same_dims(&lon, &dims[..2])
    {
        return Some(("/location/lon".into(), "/location/lat".into()));
    }
    None
}

/// The type of the parts of a complex variable, as GDAL's netCDF driver reads compounds: two
/// members of the same type, `short`, `int`, `float` or `double`, one after the other.
fn complex_part(t: &NcType) -> Option<crate::raster::DataType> {
    let NcType::Compound { size, fields } = t else { return None };
    let [first, second] = fields.as_slice() else { return None };
    if second.dtype != first.dtype {
        return None;
    }
    let part = match first.dtype {
        NcType::Short => crate::raster::DataType::I16,
        NcType::Int => crate::raster::DataType::I32,
        NcType::Float => crate::raster::DataType::F32,
        NcType::Double => crate::raster::DataType::F64,
        _ => return None,
    };
    (first.offset == 0 && second.offset as usize == part.size_bytes() && *size as usize == 2 * part.size_bytes()).then_some(part)
}

/// Splits complex elements (real then imaginary part, native byte order), band by band or
/// pixel-interleaved (`interleaved`), into a real and an imaginary band per band.
fn complex_bands(raw: &[u8], part: crate::raster::DataType, plane: usize, bands: usize, interleaved: bool) -> Result<RasterData> {
    let size = part.size_bytes();
    if raw.len() < plane * bands * 2 * size {
        return Err(Error::InvalidData("complex variable shorter than its dimensions".into()));
    }
    let mut parts = Vec::with_capacity(plane * bands * 2 * size);
    for b in 0..bands {
        for offset in [0, size] {
            for i in 0..plane {
                let element = if interleaved { i * bands + b } else { b * plane + i };
                let at = element * 2 * size + offset;
                parts.extend_from_slice(&raw[at..at + size]);
            }
        }
    }
    let layout = common::Layout {
        cols: plane,
        rows: 1,
        bands: bands * 2,
        data_type: part,
        little_endian: cfg!(target_endian = "little"),
        interleave: common::Interleave::Bsq,
        offset: 0,
        bottom_up: false,
    };
    common::decode(&parts, &layout)
}

/// Whether a coordinate variable is a spatial axis as GDAL decides it (`NCDFIsVarLongitude()`,
/// `NCDFIsVarLatitude()`, `NCDFIsVarProjectionX()`, `NCDFIsVarProjectionY()`): by its units,
/// standard name, axis or long name (not with units `1`, nor `m` for geographic ones), or by its
/// name (`lon`, `longitude`, `lat`, `latitude`).
fn is_spatial_axis(v: &NcVariable) -> bool {
    let get = |k: &str| attr_str(v, k).map(|s| s.trim_end_matches('\0').to_string());
    let is = |k: &str, values: &[&str]| get(k).is_some_and(|s| values.iter().any(|x| s.eq_ignore_ascii_case(x)));
    let units = get("units");
    let unit_is = |u: &str| units.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(u));
    let geographic = |degrees: &[&str], name: &str, axis: &str| {
        (is("units", degrees) || is("standard_name", &[name]) || is("axis", &[axis]) || is("long_name", &[name]))
            && !unit_is("m")
            && !unit_is("1")
    };
    let projected = |std: &str, axis: &str, grid: &str| is("standard_name", &[std, grid]) || is("axis", &[axis]);
    geographic(&["degrees_east", "degree_east", "degrees_E"], "longitude", "X")
        || geographic(&["degrees_north", "degree_north", "degrees_N"], "latitude", "Y")
        || ((projected("projection_x_coordinate", "X", "grid_longitude") || projected("projection_y_coordinate", "Y", "grid_latitude"))
            && !unit_is("1"))
        || ["lon", "longitude", "lat", "latitude"].iter().any(|n| v.name.eq_ignore_ascii_case(n))
}

/// Whether coordinates are evenly spaced, as GDAL checks them: the first, middle and last steps
/// equal within 0.05 % (0.2 % for floats); for latitudes (`lenient`), within 0.1 degree.
fn evenly_spaced(v: &[f64], float: bool, lenient: bool) -> bool {
    let n = v.len();
    if n < 2 {
        return false;
    }
    if n == 2 {
        return true;
    }
    let (begin, middle, last) = (v[1] - v[0], v[n / 2 + 1] - v[n / 2], v[n - 1] - v[n - 2]);
    let eps = if float { 0.002 } else { 0.0005 } * begin.abs().max(middle.abs()).max(last.abs());
    let below = |a: f64, b: f64, e: f64| (a - b).abs() <= e;
    (below(begin, last, eps) && below(begin, middle, eps) && below(middle, last, eps))
        || (lenient && below(begin, last, 0.1) && below(begin, middle, 0.1) && below(middle, last, 0.1))
}

/// Longitudes as GDAL reads them: ]180, 540] shifted to ]-180, 180], and a single wrap around
/// the antimeridian (west east of east) undone.
fn unwrap_longitudes(x: &mut [f64]) {
    let n = x.len();
    if n < 2 {
        return;
    }
    if x[0].min(x[n - 1]) > 180.0 && x[0].max(x[n - 1]) <= 540.0 {
        x.iter_mut().for_each(|v| *v -= 360.0);
    }
    if n > 2 && x[0] >= x[n - 1] && x.windows(2).filter(|w| w[1] < w[0]).count() == 1 {
        let last = x[n - 1];
        x.iter_mut().filter(|v| **v > last).for_each(|v| *v -= 360.0);
    }
}

/// Reverses the row order of every band of band-major samples `cols` wide and `rows` high.
fn flip_rows(data: &mut RasterData, cols: usize, rows: usize) {
    macro_rules! go {
        ($v:expr) => {
            if cols > 0 && rows > 0 {
                for band in $v.chunks_exact_mut(cols * rows) {
                    for row in 0..rows / 2 {
                        let (a, b) = band.split_at_mut((rows - 1 - row) * cols);
                        a[row * cols..(row + 1) * cols].swap_with_slice(&mut b[..cols]);
                    }
                }
            }
        };
    }
    match data {
        RasterData::U8(v) => go!(v),
        RasterData::I8(v) => go!(v),
        RasterData::U16(v) => go!(v),
        RasterData::I16(v) => go!(v),
        RasterData::U32(v) => go!(v),
        RasterData::I32(v) => go!(v),
        RasterData::U64(v) => go!(v),
        RasterData::I64(v) => go!(v),
        RasterData::F32(v) => go!(v),
        RasterData::F64(v) => go!(v),
    }
}

/// The CRS of a CF grid mapping variable: its WKT (as GDAL writes it), or its CF parameters.
fn grid_mapping_crs(g: &NcVariable) -> Option<CrsInfo> {
    super::cf::cf_crs(|k| attr_str(g, k), |k| attr(g, k).and_then(NcAttrValue::as_f64_vec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_takes_only_the_pixels_it_declares() {
        use crate::raster::{CrsInfo, DataType};
        let header = common::raster_header(4, 3, 2, DataType::F32, [0.0, 1.0, 0.0, 3.0, 0.0, -1.0], CrsInfo::default(), None).unwrap();
        let mut ds = RasterDataset::with_driver(header, RasterDriver::NetCDF, false);
        for wrong in [RasterData::F32(vec![0.0; 23]), RasterData::F64(vec![0.0; 24])] {
            assert!(matches!(set_pixels(&mut ds, wrong), Err(Error::InvalidData(_))));
        }
        set_pixels(&mut ds, RasterData::F32(vec![0.0; 24])).unwrap();
        assert_eq!(ds.raster.data.len(), 24);
    }

    /// Under an eager budget a variable is opened by the whole read, which the budget bounds, as
    /// before; without one it is read by window.
    #[test]
    fn an_eager_budget_leaves_the_variable_to_the_whole_read() {
        use crate::raster::{CrsInfo, DataType, RasterData};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.nc");
        let data = RasterData::from_f64_vec(DataType::F32, (0..40 * 30).map(|i| (i % 100) as f64).collect());
        let r = common::make_raster(40, 30, 1, data, [10.0, 0.5, 0.0, 50.0, 0.0, -0.25], CrsInfo::from_epsg(4326), Some(-1.0)).unwrap();
        super::super::netcdf_write::write(
            &r,
            None,
            None,
            &path,
            &super::super::netcdf_write::Options { format: Some("NC4"), ..Default::default() },
        )
        .unwrap();
        let path = path.to_str().unwrap();
        assert!(crate::LazyRaster::open(path).unwrap().is_lazy());
        let budget = crate::declared::EagerBudget::new(1 << 30, "TERRIO_MAX_DECLARED_BYTES");
        assert!(!crate::LazyRaster::open_with_eager_budget(path, &budget).unwrap().is_lazy());
        // A budget the variable exceeds refuses it, as the whole read does.
        let small = crate::declared::EagerBudget::new(100, "TERRIO_MAX_DECLARED_BYTES");
        assert!(matches!(crate::LazyRaster::open_with_eager_budget(path, &small), Err(Error::ResourceLimit(_))));
    }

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
        // An already-cancelled token stops a whole-variable read at entry with `Error::Cancelled`.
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

    /// Explicit selection does not reopen HDF5 (or clone a byte-backed file); an unavailable
    /// auxiliary header on a listing retains the netCDF reader's order rather than guessing.
    #[test]
    fn explicit_selection_skips_auxiliary_order_reads_and_unavailable_headers_keep_reader_order() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_order/definition_order.nc");
        let bytes = std::fs::read(&path).unwrap();
        let file = NcFile::from_bytes(&bytes).unwrap();
        let opens = std::cell::Cell::new(0);
        let unavailable = || {
            opens.set(opens.get() + 1);
            None
        };
        let selected = read_file(&file, &path, &unavailable, Some("zulu")).unwrap();
        assert_eq!(selected.raster.data.to_f64_vec(), [2.0, 3.0, 0.0, 1.0]);
        assert_eq!(opens.get(), 0, "explicit selection must not open the auxiliary reader");
        let h5 = LazyHdf5::new(&unavailable);
        let vars = all_variables(&file, &path, &h5, true).unwrap();
        assert_eq!(opens.get(), 1, "a listing attempts at most one auxiliary open");
        let root = file.root_group().unwrap();
        let expected: Vec<_> = root.variables.iter().map(|v| v.name.as_str()).collect();
        let actual: Vec<_> = vars[..expected.len()].iter().map(|v| v.full.as_str()).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn formats_numbers_as_c_does() {
        assert_eq!(format_g(f64::from(0.01f32), 8), "0.0099999998");
        assert_eq!(format_g(0.01, 16), "0.01");
        assert_eq!(format_g(-9999.0, 8), "-9999");
        assert_eq!(format_g(1e20, 8), "1e+20");
        assert_eq!(format_g(1.5e-5, 8), "1.5e-05");
        assert_eq!(format_g(123456789.0, 8), "1.2345679e+08");
        assert_eq!(format_g(f64::NAN, 8), "nan");
        assert_eq!(format_g(0.0, 8), "0");
    }

    #[test]
    fn masks_values_outside_the_valid_range() {
        let mut d = RasterData::I16(vec![-9997, 0, 255, 300, -9999]);
        mask_outside(&mut d, 0.0, 255.0, -9999.0, None);
        assert_eq!(d.to_f64_vec(), vec![-9999.0, 0.0, 255.0, -9999.0, -9999.0]);
    }

    #[test]
    fn reads_signed_values_as_unsigned() {
        // GOES ABI L2: Short `_Unsigned`, `_FillValue = -1`, `valid_range = [9200, -9536]`.
        assert_eq!(as_unsigned(-1.0, &NcType::Short), 65535.0);
        assert_eq!(as_unsigned(-9536.0, &NcType::Short), 56000.0);
        assert_eq!(as_unsigned(9200.0, &NcType::Short), 9200.0);
        assert_eq!(as_unsigned(-1.0, &NcType::Byte), 255.0);
        assert_eq!(as_unsigned(-1.0, &NcType::Int), 4294967295.0);
        // `_Unsigned` is ignored on `Int64`.
        assert_eq!(as_unsigned(-1.0, &NcType::Int64), -1.0);
        assert_eq!(as_unsigned(-1.0, &NcType::Float), -1.0);
        assert_eq!(as_unsigned(f64::NEG_INFINITY, &NcType::Short), f64::NEG_INFINITY);
        let mut d = RasterData::U16(vec![9199, 9200, 32197, 56000, 56001, 65535]);
        mask_outside(&mut d, as_unsigned(9200.0, &NcType::Short), as_unsigned(-9536.0, &NcType::Short), 65535.0, None);
        assert_eq!(d.to_f64_vec(), vec![65535.0, 9200.0, 32197.0, 56000.0, 65535.0, 65535.0]);
    }

    #[test]
    fn parses_subdataset_names() {
        assert_eq!(parse_subdataset("NETCDF:\"/data/a b.nc\":u_wind"), Some(("/data/a b.nc".into(), "u_wind".into())));
        assert_eq!(parse_subdataset("netcdf:wind.nc:v"), Some(("wind.nc".into(), "v".into())));
        assert_eq!(parse_subdataset("wind.nc"), None);
    }

    #[test]
    fn complex_compounds_have_two_parts_of_one_type() {
        let field = |name: &str, offset: u64, dtype: NcType| netcdf_reader::NcCompoundField { name: name.into(), offset, dtype };
        let compound = |size: u32, fields| NcType::Compound { size, fields };
        let ok = compound(8, vec![field("r", 0, NcType::Float), field("i", 4, NcType::Float)]);
        assert_eq!(complex_part(&ok), Some(crate::raster::DataType::F32));
        // The second part of another type, or not right after the first.
        assert_eq!(complex_part(&compound(8, vec![field("r", 0, NcType::Float), field("i", 4, NcType::Int)])), None);
        assert_eq!(complex_part(&compound(16, vec![field("r", 0, NcType::Float), field("i", 8, NcType::Float)])), None);
    }

    #[test]
    fn gdal_attribute_marks_cf_netcdf_from_the_cf_driver_on() {
        for (version, cf) in [
            ("GDAL 3.12.1, released 2025/12/22", true),
            ("GDAL 1.9.0, released 2011/12/29", true),
            ("GDAL 1.10.1, released 2013/08/26", true),
            ("GDAL 1.9dev, released 2011/01/18", true),
            ("GDAL 2.0dev, released 2011/12/29", true),
            ("GDAL 1.8.1 ", false),
            ("GDAL 1.8dev", false),
            ("gdal 3.13.3", true),
            ("terrio 0.7", false),
            ("", false),
        ] {
            assert_eq!(gdal_attribute_marks_cf_netcdf(version), cf, "{version}");
        }
    }

    #[test]
    fn each_band_has_the_items_listed_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.nc").to_string_lossy().into_owned();
        let cfg = crate::RasterConfig { cols: 2, rows: 2, bands: 2, data_type: crate::DataType::F32, ..Default::default() };
        let raster = crate::Raster::from_data(cfg, vec![1.0; 8]).unwrap();
        crate::write_raster(&raster, &path, &Default::default()).unwrap();
        for ds in [crate::open_raster(&path).unwrap(), crate::open_raster_lazy(&path).unwrap().header()] {
            for (i, band) in ds.band_metadata.iter().enumerate() {
                let prefix = format!("BAND_{}#", i + 1);
                let listed = ds.raster.metadata.iter().filter_map(|(k, v)| Some((k.strip_prefix(&prefix)?.to_string(), v.clone())));
                assert_eq!(band.items, listed.collect::<Vec<_>>());
                assert!(band.items.iter().any(|(k, _)| k == "NETCDF_VARNAME"));
            }
            assert_eq!(ds.band_metadata.len(), 2);
        }
    }

    #[test]
    fn reordered_netcdf_bands_reuse_buffer_and_bound_scatter_peak() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cube.nc");
        // 3 x 1536 x 1024 Float32 = 18 MiB (above `fallible::check_usable`'s 16 MiB floor).
        let (cols, rows, bands) = (1024, 1536, 3);
        let plane = cols * rows;
        let mut data = vec![0.0f32; bands * plane];
        for b in 0..bands {
            data[b * plane] = (b + 1) as f32;
        }
        let cfg = crate::RasterConfig { cols, rows, bands, data_type: crate::DataType::F32, ..Default::default() };
        let raster = crate::Raster::from_data_native(cfg, RasterData::F32(data)).unwrap();
        let opts = crate::RasterWriteOptions {
            driver: Some(RasterDriver::NetCDF),
            creation_options: vec![("FORMAT".into(), "NC".into())],
            ..Default::default()
        };
        crate::write_raster(&raster, path.to_str().unwrap(), &opts).unwrap();
        let Opened::Window(_, mut source) = open_lazy(&path, path.to_str().unwrap(), None, Box::new(())).unwrap() else {
            panic!("expected netCDF file to open by window");
        };
        let w = crate::Window { x: 0, y: 0, width: cols, height: rows };
        // Single-run permutation [3, 2, 1] (18 MiB raw + 18 MiB typed = 36 MiB) fits under 36 MiB.
        let got_rev =
            crate::dataset::fallible::with_usable_memory(Some(36 << 20), || crate::cog::WindowSource::read(&mut *source, 0, w, &[3, 2, 1]))
                .unwrap();
        let RasterData::F32(vals) = got_rev else { panic!("expected F32") };
        assert_eq!((vals[0], vals[plane], vals[2 * plane]), (3.0, 2.0, 1.0));
        // Ascending multi-run [1, 3] (12 MiB output; 6 MiB live + 6 MiB raw + 6 MiB typed = 18 MiB)
        // is refused under 17 MiB.
        let asc_err =
            crate::dataset::fallible::with_usable_memory(Some(17 << 20), || crate::cog::WindowSource::read(&mut *source, 0, w, &[1, 3]));
        assert!(matches!(asc_err, Err(Error::ResourceLimit(_))), "{asc_err:?}");
        // Scatter [3, 1] (12 MiB output + 6 MiB raw + 6 MiB typed = 24 MiB) is refused under 23 MiB.
        let scatter_err =
            crate::dataset::fallible::with_usable_memory(Some(23 << 20), || crate::cog::WindowSource::read(&mut *source, 0, w, &[3, 1]));
        assert!(matches!(scatter_err, Err(Error::ResourceLimit(_))), "{scatter_err:?}");
    }

    /// `ReadAheadStorage` coalesces sequential small range reads (such as packed classic netCDF
    /// record variables, which `netcdf-reader` requests one record at a time) into bounded 64 KiB
    /// positional reads without amplifying sparse non-adjacent selections (such as a single column
    /// across wide rows).
    #[test]
    fn read_ahead_storage_coalesces_sequential_and_keeps_sparse_exact() {
        use hdf5_reader::storage::Storage as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("packed.bin");
        let n_records = 100_000usize;
        let payload: Vec<u8> = (0..n_records * 4).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &payload).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let storage = ReadAheadStorage::new(std::sync::Arc::new(hdf5_reader::storage::FileStorage::from_file(file).unwrap()));
        storage.enable();
        storage.reset_read_count();
        storage.set_window_policy(Some(payload.len()), 0);
        for rec in 0..n_records {
            let off = (rec * 4) as u64;
            let got = storage.read_range(off, 4).unwrap();
            assert_eq!(got.as_ref(), &payload[rec * 4..(rec + 1) * 4]);
        }
        // 400,000 bytes / 64 KiB (+ 1 initial exact probe) = 8 positional reads and exact bytes.
        assert!(storage.read_count() <= 16, "expected <= 16 positional reads, got {}", storage.read_count());
        assert_eq!(storage.bytes_read_count(), payload.len() as u64);

        // A short 2-row packed window (8 bytes total inside a 400 KiB file) caps read-ahead at the
        // end of the selected rows rather than fetching 64 KiB past the selection.
        storage.clear();
        storage.reset_read_count();
        storage.set_window_policy(Some(8), 0);
        for rec in 0..2 {
            let off = (rec * 4) as u64;
            let got = storage.read_range(off, 4).unwrap();
            assert_eq!(got.as_ref(), &payload[rec * 4..(rec + 1) * 4]);
        }
        assert_eq!(storage.read_count(), 2);
        assert_eq!(storage.bytes_read_count(), 8);

        // A 2-column byte raster reading column 1 of 3 rows requests 1 byte at offsets 1, 3, and 5
        // (1-byte column gaps, not record padding): with max_gap = 0 it must never read the
        // unselected bytes at offsets 2 or 4.
        let narrow_path = dir.path().join("narrow.bin");
        let narrow = [10u8, 11, 20, 21, 30, 31];
        std::fs::write(&narrow_path, narrow).unwrap();
        let narrow_storage = ReadAheadStorage::new(std::sync::Arc::new(
            hdf5_reader::storage::FileStorage::from_file(std::fs::File::open(&narrow_path).unwrap()).unwrap(),
        ));
        narrow_storage.enable();
        narrow_storage.reset_read_count();
        narrow_storage.set_window_policy(Some(3), 0);
        for (row, &expected) in [11u8, 21, 31].iter().enumerate() {
            let got = narrow_storage.read_range((row * 2 + 1) as u64, 1).unwrap();
            assert_eq!(got.as_ref(), &[expected]);
        }
        assert_eq!(narrow_storage.read_count(), 3);
        assert_eq!(narrow_storage.bytes_read_count(), 3);

        // When the read plan establishes classic 4-byte record padding (e.g. 3-byte records with
        // 1-byte padding, stride 4), full-record reads coalesce across the 1-byte padding gap.
        let padded_path = dir.path().join("padded.bin");
        let padded_records = 256usize;
        let padded: Vec<u8> = (0..padded_records * 4).map(|i| (i % 239) as u8).collect();
        std::fs::write(&padded_path, &padded).unwrap();
        let padded_storage = ReadAheadStorage::new(std::sync::Arc::new(
            hdf5_reader::storage::FileStorage::from_file(std::fs::File::open(&padded_path).unwrap()).unwrap(),
        ));
        padded_storage.enable();
        padded_storage.reset_read_count();
        padded_storage.set_window_policy(Some(padded_records * 3 + (padded_records - 1)), 1);
        for rec in 0..padded_records {
            let got = padded_storage.read_range((rec * 4) as u64, 3).unwrap();
            assert_eq!(got.as_ref(), &padded[rec * 4..rec * 4 + 3]);
        }
        assert_eq!(padded_storage.read_count(), 2);
        // First record reads 3 exact bytes, skipping the first 1-byte padding gap, then one
        // coalesced read covers records 1..256 (3 + (256 * 4 - 5) = 1022 bytes).
        assert_eq!(padded_storage.bytes_read_count(), (padded_records * 4 - 2) as u64);

        // A sparse 1-column selection across wide rows (stride 65,536 bytes) must perform exact
        // 1-byte reads instead of expanding each row to a 64 KiB read-ahead window.
        let sparse_path = dir.path().join("wide.bin");
        let (wide_cols, wide_rows) = (65_536usize, 32usize);
        let mut wide = vec![0u8; wide_cols * wide_rows];
        for r in 0..wide_rows {
            wide[r * wide_cols + 17] = (r as u8).wrapping_mul(7).wrapping_add(3);
        }
        std::fs::write(&sparse_path, &wide).unwrap();
        let sparse_storage = ReadAheadStorage::new(std::sync::Arc::new(
            hdf5_reader::storage::FileStorage::from_file(std::fs::File::open(&sparse_path).unwrap()).unwrap(),
        ));
        sparse_storage.enable();
        sparse_storage.reset_read_count();
        for r in 0..wide_rows {
            let off = (r * wide_cols + 17) as u64;
            let got = sparse_storage.read_range(off, 1).unwrap();
            assert_eq!(got.as_ref(), &[wide[r * wide_cols + 17]]);
        }
        assert_eq!(sparse_storage.read_count(), wide_rows);
        assert_eq!(sparse_storage.bytes_read_count(), wide_rows as u64);
    }

    #[test]
    fn preserves_exact_64_bit_integer_fill_values_and_masks() {
        use crate::multidim::{Array, ArrayInfo, Buffer, Dataset as MdDataset, Dimension, Group, NetcdfWriter};
        use crate::{DataType, FloatReadOptions, LazyRaster, Raster, RasterConfig, RasterWriteOptions, ResampledReadOptions, Window};
        use serde_json::json;

        #[derive(Clone, Copy)]
        enum Case {
            Signed { label: &'static str, fill: i64, adj: i64 },
            Unsigned { label: &'static str, fill: u64, adj: u64 },
        }
        impl Case {
            fn label(self) -> &'static str {
                match self {
                    Self::Signed { label, .. } | Self::Unsigned { label, .. } => label,
                }
            }
            fn dt(self) -> DataType {
                match self {
                    Self::Signed { .. } => DataType::I64,
                    Self::Unsigned { .. } => DataType::U64,
                }
            }
            fn i128_val(self) -> i128 {
                match self {
                    Self::Signed { fill, .. } => i128::from(fill),
                    Self::Unsigned { fill, .. } => i128::from(fill),
                }
            }
            fn adj_f64(self) -> f64 {
                match self {
                    Self::Signed { adj, .. } => adj as f64,
                    Self::Unsigned { adj, .. } => adj as f64,
                }
            }
            fn data(self) -> RasterData {
                match self {
                    Self::Signed { fill, adj, .. } => RasterData::I64(vec![fill, adj, fill, 10]),
                    Self::Unsigned { fill, adj, .. } => RasterData::U64(vec![fill, adj, fill, 10]),
                }
            }
            fn bytes_le(self) -> Vec<u8> {
                match self.data() {
                    RasterData::I64(v) => v.into_iter().flat_map(i64::to_le_bytes).collect(),
                    RasterData::U64(v) => v.into_iter().flat_map(u64::to_le_bytes).collect(),
                    _ => unreachable!(),
                }
            }
        }

        let cases = [
            Case::Signed { label: "nc_fill_i64", fill: -9_223_372_036_854_775_806, adj: i64::MIN },
            Case::Unsigned { label: "nc_fill_u64", fill: 18_446_744_073_709_551_614, adj: u64::MAX },
            Case::Signed { label: "pos_2p53_plus_1_i64", fill: 9_007_199_254_740_993, adj: 9_007_199_254_740_992 },
            Case::Signed { label: "neg_2p53_plus_1_i64", fill: -9_007_199_254_740_993, adj: -9_007_199_254_740_992 },
            Case::Unsigned { label: "pos_2p53_plus_1_u64", fill: (1 << 53) + 1, adj: 1 << 53 },
        ];

        let write_nc = |path: &Path, case: Case, attrs: serde_json::Value, attr_type: Option<&str>| {
            let dim = |name: &str, size: usize| Dimension {
                name: name.into(),
                path: format!("/{name}"),
                size,
                unlimited: false,
                indexing_variable: None,
            };
            let dims = vec![dim("y", 1), dim("x", 4)];
            let mut arr = Array::declare(ArrayInfo {
                name: "band1".into(),
                path: "/band1".into(),
                data_type: case.dt(),
                dimensions: dims.clone(),
                chunks: Some(vec![1, 4]),
                attributes: attrs,
                coordinates: vec![],
            })
            .unwrap();
            if let Some(name) = attr_type {
                arr.set_attribute_type(name, case.dt()).unwrap();
            }
            let mut root = Group::new("/");
            root.dimensions = dims;
            root.arrays = vec![arr];
            let buf = Buffer { data_type: case.dt(), shape: vec![1, 4], bytes: case.bytes_le() };
            let mut writer = NetcdfWriter::create(path, &MdDataset { driver: "Memory".into(), root }).unwrap();
            writer.write_window("/band1", &[0, 0], &buf).unwrap();
            writer.close().unwrap();
        };

        let assert_reopened = |path: &Path, case: Case, var: Option<&str>, ctx: &str| {
            let open_spec = match var {
                Some(v) => format!("NETCDF:\"{}\":{v}", path.display()),
                None => path.to_string_lossy().into_owned(),
            };
            let ds = crate::open_raster(&open_spec).unwrap();
            assert_eq!(ds.integer_nodata(), Some(case.i128_val()), "{ctx}: ds.integer_nodata");
            let f64_ds = ds.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
            assert!(f64_ds[0].is_nan() && f64_ds[1] == case.adj_f64() && f64_ds[2].is_nan() && f64_ds[3] == 10.0, "{ctx}: ds f64");

            let mut lazy = LazyRaster::open(&open_spec).unwrap();
            assert_eq!(lazy.band_integer_nodata(1, None), Some(case.i128_val()), "{ctx}: lazy.band_integer_nodata");
            assert_eq!(lazy.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255], "{ctx}: band mask");
            let res_opts = ResampledReadOptions { size: (4, 1), ..Default::default() };
            assert_eq!(lazy.read_resampled_masks(&res_opts).unwrap(), [0, 255, 0, 255], "{ctx}: resampled mask");
            let f64_lazy = lazy.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
            assert!(
                f64_lazy[0].is_nan() && f64_lazy[1] == case.adj_f64() && f64_lazy[2].is_nan() && f64_lazy[3] == 10.0,
                "{ctx}: lazy f64"
            );
        };

        let assert_serialized_fill = |path: &Path, var_path: &str, case: Case, check_hdf5_fill: bool, ctx: &str| {
            let f = NcFile::open(path).unwrap();
            let v = f.variable(var_path.trim_start_matches('/')).unwrap();
            let fill = attr(v, "_FillValue").expect("_FillValue attribute must exist");
            match case {
                Case::Signed { fill: expected, .. } => assert_eq!(fill, &NcAttrValue::Int64s(vec![expected]), "{ctx}"),
                Case::Unsigned { fill: expected, .. } => assert_eq!(fill, &NcAttrValue::UInt64s(vec![expected]), "{ctx}"),
            }
            if check_hdf5_fill {
                let h5 = super::super::hdf5::open_file(path).unwrap();
                let h5_ds = h5.dataset(var_path).unwrap();
                let fv = h5_ds.fill_value().unwrap();
                assert!(fv.defined, "{ctx}: hdf5 fill_value must be defined");
                let raw = fv.value.as_deref().unwrap();
                match case {
                    Case::Signed { fill: expected, .. } => assert_eq!(raw, expected.to_le_bytes(), "{ctx}: hdf5 fill bytes"),
                    Case::Unsigned { fill: expected, .. } => assert_eq!(raw, expected.to_le_bytes(), "{ctx}: hdf5 fill bytes"),
                }
            }
        };

        let dir = tempfile::tempdir().unwrap();
        for (idx, case) in cases.iter().copied().enumerate() {
            // 1. Explicit `_FillValue` and `missing_value` read + mask + NC4/NC5 write round trips.
            for (kind, attr_name) in [("fill", "_FillValue"), ("missing", "missing_value")] {
                let attrs = match case {
                    Case::Signed { fill, .. } => json!({ attr_name: fill }),
                    Case::Unsigned { fill, .. } => json!({ attr_name: fill }),
                };
                let src = dir.path().join(format!("src_{idx}_{kind}.nc"));
                write_nc(&src, case, attrs, Some(attr_name));
                assert_reopened(&src, case, None, &format!("read {kind} {}", case.label()));

                for (fmt, is_nc4) in [("NC4", true), ("NC5", false)] {
                    let opts = RasterWriteOptions {
                        driver: Some(RasterDriver::NetCDF),
                        creation_options: vec![("FORMAT".into(), fmt.into())],
                        ..Default::default()
                    };
                    // `write_raster_dataset`
                    let ds = crate::open_raster(src.to_str().unwrap()).unwrap();
                    let dst_ds = dir.path().join(format!("ds_{idx}_{kind}_{fmt}.nc"));
                    crate::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &opts).unwrap();
                    assert_serialized_fill(&dst_ds, "/Band1", case, is_nc4, &format!("write_raster_dataset {kind} {fmt}"));
                    assert_reopened(&dst_ds, case, None, &format!("reopen write_raster_dataset {kind} {fmt}"));

                    // `LazyRaster::write`
                    let mut lazy = LazyRaster::open(src.to_str().unwrap()).unwrap();
                    let dst_lazy = dir.path().join(format!("lazy_{idx}_{kind}_{fmt}.nc"));
                    lazy.write(dst_lazy.to_str().unwrap(), &opts).unwrap();
                    assert_serialized_fill(&dst_lazy, "/Band1", case, is_nc4, &format!("LazyRaster::write {kind} {fmt}"));
                    assert_reopened(&dst_lazy, case, None, &format!("reopen LazyRaster::write {kind} {fmt}"));

                    // `memory::write_raster_bytes`
                    let mem_bytes = crate::memory::write_raster_bytes(&ds, "out.nc", &opts).unwrap();
                    let mem_path = dir.path().join(format!("mem_{idx}_{kind}_{fmt}.nc"));
                    std::fs::write(&mem_path, &mem_bytes).unwrap();
                    assert_serialized_fill(&mem_path, "/Band1", case, is_nc4, &format!("write_raster_bytes {kind} {fmt}"));
                    assert_reopened(&mem_path, case, None, &format!("reopen write_raster_bytes {kind} {fmt}"));
                }

                // `write_netcdf_groups` and `APPEND_SUBDATASET=YES`
                let ds = crate::open_raster(src.to_str().unwrap()).unwrap();
                let grp_path = dir.path().join(format!("grp_{idx}_{kind}.nc"));
                let opts_nc4 = RasterWriteOptions {
                    driver: Some(RasterDriver::NetCDF),
                    creation_options: vec![("FORMAT".into(), "NC4".into())],
                    ..Default::default()
                };
                crate::write_netcdf_groups(&[("/g1", &ds)], grp_path.to_str().unwrap(), &opts_nc4).unwrap();
                assert_serialized_fill(&grp_path, "/g1/Band1", case, true, &format!("write_netcdf_groups {kind}"));
                assert_reopened(&grp_path, case, Some("/g1/Band1"), &format!("reopen write_netcdf_groups {kind}"));

                let append_opts = RasterWriteOptions {
                    driver: Some(RasterDriver::NetCDF),
                    creation_options: vec![
                        ("FORMAT".into(), "NC4".into()),
                        ("APPEND_SUBDATASET".into(), "YES".into()),
                        ("GROUP".into(), "/g2".into()),
                    ],
                    ..Default::default()
                };
                crate::write_raster_dataset(&ds, grp_path.to_str().unwrap(), &append_opts).unwrap();
                assert_serialized_fill(&grp_path, "/g1/Band1", case, true, "append keeps g1");
                assert_serialized_fill(&grp_path, "/g2/Band1", case, true, "append writes g2");
                assert_reopened(&grp_path, case, Some("/g2/Band1"), "reopen appended g2");
            }

            // 2. Implicit NC_FILL defaults (for NC_FILL_INT64 / NC_FILL_UINT64).
            if idx < 2 {
                let imp = dir.path().join(format!("implicit_{idx}.nc"));
                write_nc(&imp, case, json!({}), None);
                assert_reopened(&imp, case, None, "implicit default");
            }
        }

        // 3. Precedence and non-integer float attributes:
        //    `_FillValue` as f64 `2^53` must win over `missing_value` integer `2^53 + 1` and
        //    NOT set `integer_nodata` (so pixel `2^53` is masked, not `2^53 + 1`).
        let prec_path = dir.path().join("prec_float_fill.nc");
        let case_pos = cases[2];
        // Write raw HDF5 with an F64 `_FillValue` to test float attribute non-integer behavior directly.
        {
            use super::super::hdf5_write::{self, Attr, H5Type, Values};
            let f64_fill_bytes = 9_007_199_254_740_992.0_f64.to_le_bytes().to_vec();
            let i64_missing_bytes = 9_007_199_254_740_993_i64.to_le_bytes().to_vec();
            let file = hdf5_write::File {
                datasets: vec![hdf5_write::Dataset {
                    name: "band1".into(),
                    dtype: H5Type::Int { size: 8, signed: true },
                    shape: Some(vec![1, 4]),
                    max_shape: None,
                    data: case_pos.bytes_le(),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![
                        Attr {
                            name: "_FillValue".into(),
                            dtype: H5Type::Float { size: 8 },
                            shape: None,
                            values: Values::Bytes(f64_fill_bytes),
                        },
                        Attr {
                            name: "missing_value".into(),
                            dtype: H5Type::Int { size: 8, signed: true },
                            shape: None,
                            values: Values::Bytes(i64_missing_bytes),
                        },
                    ],
                }],
                ..Default::default()
            };
            std::fs::write(&prec_path, hdf5_write::encode(&file)).unwrap();
        }
        let ds_prec = crate::open_raster(prec_path.to_str().unwrap()).unwrap();
        assert_eq!(ds_prec.integer_nodata(), None, "float _FillValue must not produce integer_nodata");
        assert_eq!(ds_prec.nodata(), Some(9_007_199_254_740_992.0));
        let mut lazy_prec = LazyRaster::open(prec_path.to_str().unwrap()).unwrap();
        assert_eq!(lazy_prec.band_integer_nodata(1, None), None);
        // Under float comparison (`2^53` as `i64`), only pixel 1 (`2^53`) matches, NOT `2^53 + 1`.
        assert_eq!(lazy_prec.read_band_mask(1, Window::full(4, 1), None).unwrap(), [255, 0, 255, 255]);

        // 4. `_NoFill` leaves nodata and `integer_nodata` unset.
        let nofill_path = dir.path().join("nofill.nc");
        {
            use super::super::hdf5_write::{self, Attr, H5Type};
            let file = hdf5_write::File {
                datasets: vec![hdf5_write::Dataset {
                    name: "band1".into(),
                    dtype: H5Type::Int { size: 8, signed: true },
                    shape: Some(vec![1, 4]),
                    max_shape: None,
                    data: cases[0].bytes_le(),
                    fill: vec![],
                    storage: Default::default(),
                    attrs: vec![Attr::text("_NoFill", "true")],
                }],
                ..Default::default()
            };
            std::fs::write(&nofill_path, hdf5_write::encode(&file)).unwrap();
        }
        let ds_nf = crate::open_raster(nofill_path.to_str().unwrap()).unwrap();
        assert_eq!(ds_nf.nodata(), None);
        assert_eq!(ds_nf.integer_nodata(), None);

        // 5. `mask_outside` preserves exact 64-bit integer nodata on out-of-range values.
        let mut out_of_range = RasterData::I64(vec![9_007_199_254_740_992, 0, 10]);
        mask_outside(&mut out_of_range, 0.0, 10.0, 9_007_199_254_740_993.0, Some(9_007_199_254_740_993));
        assert!(matches!(out_of_range, RasterData::I64(ref v) if v == &[9_007_199_254_740_993, 0, 10]));

        // 6. Non-extended netCDF-3 classic format still converts I64 to F64 cleanly without failing.
        let cfg = RasterConfig { cols: 4, rows: 1, bands: 1, data_type: DataType::I64, nodata: 0.0, ..Default::default() };
        let mut ds_classic =
            RasterDataset::with_driver(Raster::from_data_native(cfg, cases[2].data()).unwrap(), RasterDriver::NetCDF, true);
        ds_classic.set_integer_nodata(Some(cases[2].i128_val()));
        let classic_path = dir.path().join("classic.nc");
        crate::write_raster_dataset(&ds_classic, classic_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        let ds_classic_reopened = crate::open_raster(classic_path.to_str().unwrap()).unwrap();
        assert_eq!(ds_classic_reopened.raster.data_type, DataType::F64);
        assert_eq!(ds_classic_reopened.integer_nodata(), None);
    }
}
