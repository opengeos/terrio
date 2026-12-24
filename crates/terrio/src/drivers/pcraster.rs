// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/pcraster.rs.

//! PCRaster raster format (`.map`) based on CSF v1/v2 headers.

use std::fs::File;
use std::io::{BufWriter, Write};

use super::esri_ascii_legacy::{read_prj_sidecar, wkt_like, write_prj_sidecar};
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError, RasterResult};

const CSF_SIG: &str = "RUU CROSS SYSTEM MAP FORMAT";
const ADDR_SECOND_HEADER: usize = 64;
const ADDR_DATA: usize = 256;

const ORD_OK: u32 = 0x0000_0001;
const ORD_SWAB: u32 = 0x0100_0000;

const T_RASTER: u16 = 1;
const CSF_VERSION_1: u16 = 1;
const CSF_VERSION_2: u16 = 2;

const PT_YDECT2B: u16 = 1;

// The value scales of CSF version 2, as in GDAL 3.13.3's `csftypes.h`.
const VS_BOOLEAN: u16 = 0xE0;
const VS_NOMINAL: u16 = 0xE2;
const VS_ORDINAL: u16 = 0xF2;
const VS_SCALAR: u16 = 0xEB;
const VS_DIRECTION: u16 = 0xFB;
const VS_LDD: u16 = 0xF0;

const CR_UINT1: u16 = 0x00;
const CR_INT4: u16 = 0x26;
const CR_REAL4: u16 = 0x5A;
const CR_REAL8: u16 = 0xDB;

#[derive(Clone, Copy)]
struct WriteProfile {
    value_scale: u16,
    cell_repr: u16,
}

#[derive(Clone, Copy)]
enum Encoded {
    U8(u8),
    I32(i32),
    F32(f32),
    F64(f64),
}

impl Encoded {
    fn as_f64(self) -> f64 {
        match self {
            Encoded::U8(v) => v as f64,
            Encoded::I32(v) => v as f64,
            Encoded::F32(v) => v as f64,
            Encoded::F64(v) => v,
        }
    }
}

/// Read a PCRaster `.map` raster.
pub(crate) fn read(path: &str) -> RasterResult<Raster> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < ADDR_DATA {
        return Err(RasterError::CorruptData("PCRaster file too small for CSF headers".into()));
    }
    if !has_csf_signature(&bytes) {
        return Err(RasterError::CorruptData("invalid PCRaster CSF signature".into()));
    }

    let bo_bytes: [u8; 4] = bytes[46..50].try_into().map_err(|_| RasterError::CorruptData("truncated PCRaster byte order".into()))?;
    let byte_order_raw = u32::from_le_bytes(bo_bytes);
    let little_endian_file = match byte_order_raw {
        ORD_OK => true,
        ORD_SWAB => false,
        _ => return Err(RasterError::CorruptData(format!("unsupported PCRaster byte order marker: 0x{byte_order_raw:08X}"))),
    };

    let mut off = 32usize;
    let version = read_u16(&bytes, &mut off, little_endian_file)?;
    if version != CSF_VERSION_1 && version != CSF_VERSION_2 {
        return Err(RasterError::CorruptData(format!("unsupported PCRaster version: {version}")));
    }
    let _gis_file_id = read_u32(&bytes, &mut off, little_endian_file)?;
    let _projection = read_u16(&bytes, &mut off, little_endian_file)?;
    let _attr_table = read_u32(&bytes, &mut off, little_endian_file)?;
    let map_type = read_u16(&bytes, &mut off, little_endian_file)?;
    let _byte_order = read_u32(&bytes, &mut off, little_endian_file)?;
    if map_type != T_RASTER {
        return Err(RasterError::CorruptData(format!("unsupported PCRaster map type: {map_type}")));
    }

    off = ADDR_SECOND_HEADER;
    let value_scale = read_u16(&bytes, &mut off, little_endian_file)?;
    let cell_repr = read_u16(&bytes, &mut off, little_endian_file)?;

    let _min_val = read_f64(&bytes, &mut off, little_endian_file)?;
    let _max_val = read_f64(&bytes, &mut off, little_endian_file)?;
    let x_ul = read_f64(&bytes, &mut off, little_endian_file)?;
    let y_ul = read_f64(&bytes, &mut off, little_endian_file)?;
    let rows = read_u32(&bytes, &mut off, little_endian_file)? as usize;
    let cols = read_u32(&bytes, &mut off, little_endian_file)? as usize;
    let cell_size = read_f64(&bytes, &mut off, little_endian_file)?;
    let _cell_size_dupl = read_f64(&bytes, &mut off, little_endian_file)?;
    let _angle = if version == CSF_VERSION_2 { read_f64(&bytes, &mut off, little_endian_file)? } else { 0.0 };

    if rows == 0 || cols == 0 {
        return Err(RasterError::InvalidDimensions { cols, rows });
    }
    if !(cell_size > 0.0 && cell_size.is_finite()) {
        return Err(RasterError::CorruptData(format!("invalid PCRaster cell size: {cell_size}")));
    }

    let nodata = nodata_for_cell_repr(cell_repr)?;
    let (data_type, cell_bytes) = match cell_repr {
        CR_UINT1 => (DataType::U8, 1usize),
        CR_INT4 => (DataType::I32, 4),
        CR_REAL4 => (DataType::F32, 4),
        CR_REAL8 => (DataType::F64, 8),
        other => return Err(RasterError::UnsupportedDataType(format!("PCRaster cell representation not supported: 0x{other:02X}"))),
    };

    let n = rows.checked_mul(cols).ok_or_else(|| RasterError::CorruptData("rows*cols overflow".into()))?;
    let data_size = n.checked_mul(cell_bytes).ok_or_else(|| RasterError::CorruptData("data byte size overflow".into()))?;
    if bytes.len() < ADDR_DATA + data_size {
        return Err(RasterError::CorruptData(format!(
            "PCRaster file truncated: need at least {} bytes, got {}",
            ADDR_DATA + data_size,
            bytes.len()
        )));
    }

    let mut p = ADDR_DATA;
    let mut data = Vec::with_capacity(n);
    for _ in 0..n {
        let v = match cell_repr {
            CR_UINT1 => {
                let raw = bytes[p];
                p += 1;
                if raw == 0xFF { nodata } else { raw as f64 }
            }
            CR_INT4 => {
                let raw = read_i32_at(&bytes, p, little_endian_file)?;
                p += 4;
                if raw == i32::MIN { nodata } else { raw as f64 }
            }
            CR_REAL4 => {
                let raw_bits = read_u32_at(&bytes, p, little_endian_file)?;
                p += 4;
                if raw_bits == u32::MAX {
                    nodata
                } else {
                    let f = f32::from_bits(raw_bits);
                    if f.is_nan() { nodata } else { f as f64 }
                }
            }
            CR_REAL8 => {
                let raw_bits = read_u64_at(&bytes, p, little_endian_file)?;
                p += 8;
                if raw_bits == u64::MAX {
                    nodata
                } else {
                    let f = f64::from_bits(raw_bits);
                    if f.is_nan() { nodata } else { f }
                }
            }
            _ => unreachable!(),
        };
        data.push(v);
    }

    let y_min = y_ul - rows as f64 * cell_size;
    let mut metadata = Vec::new();
    if let Some(vs_name) = value_scale_name(value_scale) {
        metadata.push(("pcraster_valuescale".to_string(), vs_name.to_string()));
    }
    if let Some(cr_name) = cell_repr_name(cell_repr) {
        metadata.push(("pcraster_cellrepr".to_string(), cr_name.to_string()));
    }
    let prj_text = read_prj_sidecar(path);
    if let Some(ref text) = prj_text {
        metadata.push(("pcraster_prj_text".to_string(), text.clone()));
    }
    let crs = if let Some(text) = prj_text {
        if wkt_like(&text) { CrsInfo::from_wkt(text) } else { CrsInfo::default() }
    } else {
        CrsInfo::default()
    };

    let cfg = RasterConfig {
        cols,
        rows,
        x_min: x_ul,
        y_min,
        cell_size,
        cell_size_y: Some(cell_size),
        nodata,
        data_type,
        crs,
        metadata,
        ..Default::default()
    };
    Raster::from_data(cfg, data)
}

/// Write a PCRaster `.map` raster using value-scale aware cell representations. Cells equal to
/// `nodata` are written as the format's missing value, as NaN is when there is none.
pub(crate) fn write(raster: &Raster, nodata: Option<f64>, path: &str) -> RasterResult<()> {
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("PCRaster writer currently supports single-band rasters only".into()));
    }
    if (raster.cell_size_x - raster.cell_size_y).abs() > 1e-10 * raster.cell_size_x.abs() {
        return Err(RasterError::UnsupportedDataType(format!(
            "PCRaster requires square cells, got {} x {}",
            raster.cell_size_x, raster.cell_size_y
        )));
    }

    let profile = choose_write_profile(raster)?;

    // Without a nodata value only NaN is missing, as with a NaN one.
    let nodata = nodata.unwrap_or(f64::NAN);
    let missing = nodata_encoded(profile.cell_repr)?;
    let mut min_val: Option<Encoded> = None;
    let mut max_val: Option<Encoded> = None;

    for v in raster.data.iter_f64() {
        if let Some(encoded) = encode_value(v, nodata, profile)? {
            match min_val {
                Some(cur) if encoded.as_f64() >= cur.as_f64() => {}
                _ => min_val = Some(encoded),
            }
            match max_val {
                Some(cur) if encoded.as_f64() <= cur.as_f64() => {}
                _ => max_val = Some(encoded),
            }
        }
    }
    let min_hdr = min_val.unwrap_or(missing);
    let max_hdr = max_val.unwrap_or(missing);
    let y_ul = raster.y_max();

    let f = File::create(path)?;
    let mut w = BufWriter::with_capacity(256 * 1024, f);

    let mut sig = [0u8; 32];
    let sig_bytes = CSF_SIG.as_bytes();
    sig[..sig_bytes.len()].copy_from_slice(sig_bytes);
    w.write_all(&sig)?;

    w.write_all(&CSF_VERSION_2.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&PT_YDECT2B.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&T_RASTER.to_le_bytes())?;
    w.write_all(&ORD_OK.to_le_bytes())?;
    w.write_all(&[0u8; 14])?;

    w.write_all(&profile.value_scale.to_le_bytes())?;
    w.write_all(&profile.cell_repr.to_le_bytes())?;
    write_var_type(&mut w, min_hdr)?;
    write_var_type(&mut w, max_hdr)?;
    w.write_all(&raster.x_min.to_le_bytes())?;
    w.write_all(&y_ul.to_le_bytes())?;
    w.write_all(&(raster.rows as u32).to_le_bytes())?;
    w.write_all(&(raster.cols as u32).to_le_bytes())?;
    w.write_all(&raster.cell_size_x.to_le_bytes())?;
    w.write_all(&raster.cell_size_x.to_le_bytes())?;
    w.write_all(&0.0f64.to_le_bytes())?;
    w.write_all(&[0u8; 124])?;

    for row in 0..raster.rows {
        let slice = raster.row_slice(0, row as isize);
        for v in slice {
            let out = encode_value(v, nodata, profile)?.unwrap_or(missing);
            write_cell(&mut w, out)?;
        }
    }

    w.flush()?;
    write_prj_sidecar(raster, path, "pcraster_prj_text")
}

/// The items to write to a map's `.aux.xml`: all but those [`read`] sets, which describe the map that
/// was read. The new map's are in its header and `.prj`, and the sidecar's would override them.
pub(crate) fn sidecar_items(metadata: &[(String, String)]) -> Vec<(String, String)> {
    let own = ["pcraster_valuescale", "pcraster_cellrepr", "pcraster_prj_text"];
    metadata.iter().filter(|(k, _)| !own.iter().any(|o| k.eq_ignore_ascii_case(o))).cloned().collect()
}

fn has_csf_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(CSF_SIG.as_bytes())
}

/// The cell representation of the raster's data type, and the value scale of its metadata item when
/// that fits: the item can come from a map of another type. One that does not fit INT4 or REAL4 is
/// changed to the scale that GDAL 3.13.3 gives it (its behavior is matched, not its code). Unlike
/// GDAL, bytes are not made boolean, 64-bit floats are written as REAL8, and UInt16 and UInt32 as
/// INT4.
fn choose_write_profile(raster: &Raster) -> RasterResult<WriteProfile> {
    let cell_repr = match raster.data_type {
        DataType::U8 => CR_UINT1,
        DataType::F32 => CR_REAL4,
        DataType::F64 => CR_REAL8,
        _ => CR_INT4,
    };
    let real = matches!(cell_repr, CR_REAL4 | CR_REAL8);
    let value_scale = match metadata_lookup(raster, "pcraster_valuescale").map(parse_value_scale).transpose()? {
        Some(VS_DIRECTION) if real => VS_DIRECTION,
        _ if real => VS_SCALAR,
        Some(VS_SCALAR | VS_DIRECTION) => VS_ORDINAL,
        Some(VS_BOOLEAN | VS_LDD) if cell_repr == CR_INT4 => VS_NOMINAL,
        Some(scale) => scale,
        None => VS_NOMINAL,
    };
    Ok(WriteProfile { value_scale, cell_repr })
}

fn encode_value(v: f64, nodata: f64, profile: WriteProfile) -> RasterResult<Option<Encoded>> {
    let is_nodata = if nodata.is_nan() { v.is_nan() } else { v == nodata };
    if is_nodata {
        return Ok(None);
    }
    if !v.is_finite() {
        return Err(RasterError::CorruptData("PCRaster writer encountered non-finite valid value".into()));
    }

    let encoded = match profile.cell_repr {
        CR_UINT1 => {
            let iv = require_integer(v, "PCRaster UINT1")?;
            if profile.value_scale == VS_BOOLEAN && !(iv == 0 || iv == 1) {
                return Err(RasterError::CorruptData(format!("PCRaster boolean expects values in {{0,1}}; got {iv}")));
            }
            if profile.value_scale == VS_LDD && !(1..=9).contains(&iv) {
                return Err(RasterError::CorruptData(format!("PCRaster LDD expects values in [1,9]; got {iv}")));
            }
            if !(0..=254).contains(&iv) {
                return Err(RasterError::CorruptData(format!("PCRaster UINT1 valid range is [0,254] (255 reserved nodata); got {iv}")));
            }
            Encoded::U8(iv as u8)
        }
        CR_INT4 => {
            let iv = require_integer(v, "PCRaster INT4")?;
            if !(i32::MIN as i64 + 1..=i32::MAX as i64).contains(&iv) {
                return Err(RasterError::CorruptData(format!(
                    "PCRaster INT4 valid range is [{},{}] ({} reserved nodata); got {iv}",
                    i32::MIN as i64 + 1,
                    i32::MAX,
                    i32::MIN
                )));
            }
            Encoded::I32(iv as i32)
        }
        CR_REAL4 => {
            let fv = v as f32;
            if !fv.is_finite() {
                return Err(RasterError::CorruptData(format!("PCRaster REAL4 cannot represent value {v}")));
            }
            Encoded::F32(fv)
        }
        CR_REAL8 => Encoded::F64(v),
        other => return Err(RasterError::UnsupportedDataType(format!("unsupported PCRaster cell representation: 0x{other:02X}"))),
    };

    Ok(Some(encoded))
}

fn require_integer(v: f64, label: &str) -> RasterResult<i64> {
    let rounded = v.round();
    if (v - rounded).abs() > 1e-9 {
        return Err(RasterError::CorruptData(format!("{label} requires integer values; got {v}")));
    }
    if rounded < i64::MIN as f64 || rounded > i64::MAX as f64 {
        return Err(RasterError::CorruptData(format!("{label} value out of i64 range: {v}")));
    }
    Ok(rounded as i64)
}

fn write_var_type<W: Write>(w: &mut W, v: Encoded) -> RasterResult<()> {
    let mut buf = [0u8; 8];
    match v {
        Encoded::U8(x) => buf[0] = x,
        Encoded::I32(x) => buf[..4].copy_from_slice(&x.to_le_bytes()),
        Encoded::F32(x) => buf[..4].copy_from_slice(&x.to_le_bytes()),
        Encoded::F64(x) => buf.copy_from_slice(&x.to_le_bytes()),
    }
    w.write_all(&buf)?;
    Ok(())
}

fn write_cell<W: Write>(w: &mut W, v: Encoded) -> RasterResult<()> {
    match v {
        Encoded::U8(x) => w.write_all(&[x])?,
        Encoded::I32(x) => w.write_all(&x.to_le_bytes())?,
        Encoded::F32(x) => w.write_all(&x.to_le_bytes())?,
        Encoded::F64(x) => w.write_all(&x.to_le_bytes())?,
    }
    Ok(())
}

fn nodata_encoded(cell_repr: u16) -> RasterResult<Encoded> {
    match cell_repr {
        CR_UINT1 => Ok(Encoded::U8(255)),
        CR_INT4 => Ok(Encoded::I32(i32::MIN)),
        CR_REAL4 => Ok(Encoded::F32(f32::from_bits(u32::MAX))),
        CR_REAL8 => Ok(Encoded::F64(f64::from_bits(u64::MAX))),
        other => Err(RasterError::UnsupportedDataType(format!("unsupported PCRaster cell representation: 0x{other:02X}"))),
    }
}

fn metadata_lookup<'a>(raster: &'a Raster, key: &str) -> Option<&'a str> {
    raster.metadata.iter().find_map(|(k, v)| k.eq_ignore_ascii_case(key).then_some(v.trim()))
}

fn parse_value_scale(s: &str) -> RasterResult<u16> {
    match s.trim().to_ascii_lowercase().as_str() {
        "boolean" | "vs_boolean" => Ok(VS_BOOLEAN),
        "nominal" | "vs_nominal" => Ok(VS_NOMINAL),
        "ordinal" | "vs_ordinal" => Ok(VS_ORDINAL),
        "scalar" | "vs_scalar" => Ok(VS_SCALAR),
        "direction" | "vs_direction" => Ok(VS_DIRECTION),
        "ldd" | "vs_ldd" => Ok(VS_LDD),
        other => Err(RasterError::UnsupportedDataType(format!("unsupported PCRaster value scale metadata '{other}'"))),
    }
}

fn value_scale_name(value_scale: u16) -> Option<&'static str> {
    match value_scale {
        VS_BOOLEAN => Some("boolean"),
        VS_NOMINAL => Some("nominal"),
        VS_ORDINAL => Some("ordinal"),
        VS_SCALAR => Some("scalar"),
        VS_DIRECTION => Some("direction"),
        VS_LDD => Some("ldd"),
        _ => None,
    }
}

fn cell_repr_name(cell_repr: u16) -> Option<&'static str> {
    match cell_repr {
        CR_UINT1 => Some("uint1"),
        CR_INT4 => Some("int4"),
        CR_REAL4 => Some("real4"),
        CR_REAL8 => Some("real8"),
        _ => None,
    }
}

fn nodata_for_cell_repr(cell_repr: u16) -> RasterResult<f64> {
    match cell_repr {
        CR_UINT1 => Ok(255.0),
        CR_INT4 => Ok(i32::MIN as f64),
        CR_REAL4 => Ok(f32::from_bits(u32::MAX) as f64),
        CR_REAL8 => Ok(f64::from_bits(u64::MAX)),
        other => Err(RasterError::UnsupportedDataType(format!("unsupported PCRaster cell representation: 0x{other:02X}"))),
    }
}

fn read_u16(buf: &[u8], off: &mut usize, le: bool) -> RasterResult<u16> {
    let b: [u8; 2] = buf
        .get(*off..*off + 2)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| RasterError::CorruptData("unexpected EOF reading u16".into()))?;
    *off += 2;
    Ok(if le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
}

fn read_u32(buf: &[u8], off: &mut usize, le: bool) -> RasterResult<u32> {
    let b: [u8; 4] = buf
        .get(*off..*off + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| RasterError::CorruptData("unexpected EOF reading u32".into()))?;
    *off += 4;
    Ok(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
}

fn read_f64(buf: &[u8], off: &mut usize, le: bool) -> RasterResult<f64> {
    let b: [u8; 8] = buf
        .get(*off..*off + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| RasterError::CorruptData("unexpected EOF reading f64".into()))?;
    *off += 8;
    Ok(if le { f64::from_le_bytes(b) } else { f64::from_be_bytes(b) })
}

fn read_u32_at(buf: &[u8], at: usize, le: bool) -> RasterResult<u32> {
    let b: [u8; 4] =
        buf.get(at..at + 4).and_then(|s| s.try_into().ok()).ok_or_else(|| RasterError::CorruptData("unexpected EOF reading u32".into()))?;
    Ok(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
}

fn read_u64_at(buf: &[u8], at: usize, le: bool) -> RasterResult<u64> {
    let b: [u8; 8] =
        buf.get(at..at + 8).and_then(|s| s.try_into().ok()).ok_or_else(|| RasterError::CorruptData("unexpected EOF reading u64".into()))?;
    Ok(if le { u64::from_le_bytes(b) } else { u64::from_be_bytes(b) })
}

fn read_i32_at(buf: &[u8], at: usize, le: bool) -> RasterResult<i32> {
    let b: [u8; 4] =
        buf.get(at..at + 4).and_then(|s| s.try_into().ok()).ok_or_else(|| RasterError::CorruptData("unexpected EOF reading i32".into()))?;
    Ok(if le { i32::from_le_bytes(b) } else { i32::from_be_bytes(b) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_real8_and_uint1() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig {
            cols: 3,
            rows: 2,
            x_min: 10.0,
            y_min: 20.0,
            cell_size: 2.0,
            nodata: -9999.0,
            data_type: DataType::F64,
            ..Default::default()
        };
        let r = Raster::from_data(cfg, vec![1.0, 2.0, -9999.0, 4.0, 5.0, 6.0]).unwrap();
        let path = dir.path().join("scalar.map");
        write(&r, Some(r.nodata), path.to_str().unwrap()).unwrap();
        let r2 = read(path.to_str().unwrap()).unwrap();
        assert_eq!((r2.cols, r2.rows), (3, 2));
        assert_eq!(r2.get(0, 0, 0), 1.0);
        assert!(r2.is_nodata(r2.get(0, 0, 2)));

        let cfg = RasterConfig {
            cols: 3,
            rows: 2,
            x_min: 10.0,
            y_min: 20.0,
            cell_size: 2.0,
            nodata: 255.0,
            data_type: DataType::U8,
            metadata: vec![("pcraster_valuescale".into(), "nominal".into()), ("pcraster_cellrepr".into(), "uint1".into())],
            ..Default::default()
        };
        let r = Raster::from_data(cfg, vec![1.0, 2.0, 255.0, 4.0, 5.0, 6.0]).unwrap();
        let path = dir.path().join("nominal.map");
        write(&r, Some(r.nodata), path.to_str().unwrap()).unwrap();
        let r2 = read(path.to_str().unwrap()).unwrap();
        assert_eq!(r2.data_type, DataType::U8);
        assert_eq!(r2.get(0, 0, 0), 1.0);
        assert!(r2.is_nodata(r2.get(0, 0, 2)));
    }

    #[test]
    fn the_value_scale_codes_are_those_of_csf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.map");
        let path = path.to_str().unwrap();
        for (data_type, scale, code) in [
            (DataType::U8, "boolean", 0xE0),
            (DataType::I32, "nominal", 0xE2),
            (DataType::I32, "ordinal", 0xF2),
            (DataType::F32, "scalar", 0xEB),
            (DataType::F32, "direction", 0xFB),
            (DataType::U8, "ldd", 0xF0),
        ] {
            let metadata = vec![("pcraster_valuescale".into(), scale.into())];
            let cfg = RasterConfig { cols: 1, rows: 1, cell_size: 1.0, data_type, metadata, ..Default::default() };
            write(&Raster::from_data(cfg, vec![1.0]).unwrap(), Some(-9999.0), path).unwrap();
            assert_eq!(std::fs::read(path).unwrap()[64..66], [code, 0], "{scale}");
            assert_eq!(metadata_lookup(&read(path).unwrap(), "pcraster_valuescale"), Some(scale));
        }
    }

    #[test]
    fn a_map_reads_back_with_the_profile_of_its_cells_and_its_other_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.map").to_string_lossy().into_owned();
        let metadata =
            [("PCRASTER_VALUESCALE", "VS_NOMINAL"), ("pcraster_cellrepr", "int4"), ("pcraster_prj_text", "old"), ("SENSOR", "ETM")];
        let metadata = metadata.map(|(k, v)| (k.into(), v.into())).to_vec();
        let cfg = RasterConfig {
            cols: 1,
            rows: 1,
            cell_size: 1.0,
            data_type: DataType::F32,
            metadata,
            crs: CrsInfo::from_epsg(32614),
            ..Default::default()
        };
        crate::write_raster(&Raster::from_data(cfg, vec![1.5]).unwrap(), &path, &Default::default()).unwrap();
        let map = crate::open_raster(&path).unwrap().raster;
        let item = |key| metadata_lookup(&map, key);
        assert_eq!((item("pcraster_valuescale"), item("pcraster_cellrepr"), item("SENSOR")), (Some("scalar"), Some("real4"), Some("ETM")));
        assert_ne!(item("pcraster_prj_text"), Some("old"));
    }

    /// A `.prj` text that is not WKT is kept in a copy, but not once a CRS is assigned or removed.
    #[test]
    fn an_assigned_crs_replaces_a_prj_text_that_is_not_wkt() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let cfg = RasterConfig { cols: 1, rows: 1, cell_size: 1.0, data_type: DataType::F32, ..Default::default() };
        write(&Raster::from_data(cfg, vec![1.5]).unwrap(), Some(-9999.0), &at("a.map")).unwrap();
        std::fs::write(at("a.prj"), "Projection UTM").unwrap();
        let utm = crate::crs::SpatialRef::from_epsg(32614).unwrap();
        let unknown = crate::crs::SpatialRef::default();
        // A GeoTIFF keeps the text among its items.
        crate::write_raster_dataset(&crate::open_raster(&at("a.map")).unwrap(), &at("a.tif"), &Default::default()).unwrap();
        for (source, name, assigned) in [
            ("a.map", "copy", vec![]),
            ("a.map", "cleared", vec![&unknown]),
            ("a.map", "replaced", vec![&utm, &unknown]),
            ("a.tif", "copy", vec![]),
            ("a.tif", "cleared", vec![&unknown]),
        ] {
            let mut map = crate::open_raster_lazy(&at(source)).unwrap();
            assigned.into_iter().for_each(|srs| map.assign_crs(srs));
            let out = at(&format!("{source}_{name}.map"));
            let ds = map.dataset().cloned().map_or_else(|| map.read(), Ok).unwrap();
            crate::write_raster_dataset(&ds, &out, &Default::default()).unwrap();
            let expected = (name == "copy").then_some("Projection UTM");
            assert_eq!(read_prj_sidecar(&out).as_deref(), expected, "{source} {name}");
        }
    }

    /// The file is an Int32 map written by the PCRaster driver of GDAL 3.13.3 with
    /// `PCRASTER_VALUESCALE=VS_ORDINAL`.
    #[test]
    fn a_map_written_by_gdal_keeps_its_value_scale_in_a_copy() {
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pcraster_ordinal_gdal.map");
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy.map");
        let map = read(source).unwrap();
        assert_eq!((metadata_lookup(&map, "pcraster_valuescale"), map.data_type), (Some("ordinal"), DataType::I32));
        write(&map, Some(map.nodata), copy.to_str().unwrap()).unwrap();
        let (source, copy) = (std::fs::read(source).unwrap(), std::fs::read(copy).unwrap());
        assert_eq!((&copy[64..68], &copy[ADDR_DATA..]), (&source[64..68], &source[ADDR_DATA..]));
    }

    /// References: the PCRaster driver of GDAL 3.13.3, but for the types and scales of
    /// `choose_write_profile`.
    #[test]
    fn the_data_type_decides_the_cells_and_the_value_scale_fits_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.map");
        let path = path.to_str().unwrap();
        for (data_type, item, scale, read_type) in [
            (DataType::F32, "VS_NOMINAL", "scalar", DataType::F32),
            (DataType::F64, "VS_ORDINAL", "scalar", DataType::F64),
            (DataType::F32, "VS_DIRECTION", "direction", DataType::F32),
            (DataType::I32, "VS_ORDINAL", "ordinal", DataType::I32),
            (DataType::I32, "VS_SCALAR", "ordinal", DataType::I32),
            (DataType::I16, "VS_BOOLEAN", "nominal", DataType::I32),
            (DataType::U8, "VS_LDD", "ldd", DataType::U8),
        ] {
            let metadata = vec![("PCRASTER_VALUESCALE".into(), item.into()), ("pcraster_cellrepr".into(), "int4".into())];
            let value = if matches!(data_type, DataType::F32 | DataType::F64) { 1.5 } else { 1.0 };
            let cfg = RasterConfig { cols: 1, rows: 1, cell_size: 1.0, data_type, metadata, ..Default::default() };
            write(&Raster::from_data(cfg, vec![value]).unwrap(), Some(-9999.0), path).unwrap();
            let map = read(path).unwrap();
            assert_eq!((metadata_lookup(&map, "pcraster_valuescale"), map.data_type), (Some(scale), read_type), "{data_type:?} {item}");
            assert_eq!(map.get(0, 0, 0), value, "{data_type:?} {item}");
        }
    }

    #[test]
    fn rejects_nan_cell_size_and_non_square_writes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig { cols: 2, rows: 2, cell_size: 1.0, cell_size_y: Some(2.0), data_type: DataType::F32, ..Default::default() };
        let r = Raster::new(cfg);
        let non_square = dir.path().join("non_square.map");
        assert!(matches!(write(&r, Some(r.nodata), non_square.to_str().unwrap()), Err(RasterError::UnsupportedDataType(_))));
        assert!(!non_square.exists());

        // Write a valid file, then overwrite its cell_size header field with NaN.
        let ok =
            Raster::from_data(RasterConfig { cols: 1, rows: 1, cell_size: 1.0, data_type: DataType::F32, ..Default::default() }, vec![1.0])
                .unwrap();
        let nan_path = dir.path().join("nan_cellsize.map");
        write(&ok, Some(ok.nodata), nan_path.to_str().unwrap()).unwrap();
        let mut bytes = std::fs::read(&nan_path).unwrap();
        // Second header starts at 64: value_scale(2) + cell_repr(2) + min(8) + max(8) + x_ul(8) + y_ul(8) + rows(4) + cols(4) = 44 -> offset 108.
        bytes[108..116].copy_from_slice(&f64::NAN.to_le_bytes());
        std::fs::write(&nan_path, &bytes).unwrap();
        assert!(matches!(read(nan_path.to_str().unwrap()), Err(RasterError::CorruptData(_))));

        // Invalid boolean cell value fails before creating any output file.
        let bad_bool = Raster::from_data(
            RasterConfig {
                cols: 1,
                rows: 1,
                nodata: 255.0,
                data_type: DataType::U8,
                metadata: vec![("pcraster_valuescale".into(), "boolean".into())],
                ..Default::default()
            },
            vec![2.0],
        )
        .unwrap();
        let bad_path = dir.path().join("bad_bool.map");
        assert!(matches!(write(&bad_bool, Some(bad_bool.nodata), bad_path.to_str().unwrap()), Err(RasterError::CorruptData(_))));
        assert!(!bad_path.exists());
    }
}
