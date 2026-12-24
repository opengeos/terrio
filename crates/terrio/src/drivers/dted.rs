// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/dted.rs.

//! DTED (Digital Terrain Elevation Data) format (`.dt0`, `.dt1`, `.dt2`).

use std::fs::File;
use std::io::{BufWriter, Read, Write};

use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError, RasterResult};

const UHL_SIZE: usize = 80;
const DSI_SIZE: usize = 648;
const ACC_SIZE: usize = 2700;
const HEADER_SIZE: usize = UHL_SIZE + DSI_SIZE + ACC_SIZE;

const DTED_VOID_MAG: u16 = 0xFFFF; // -32767 in MIL-PRF-89020B sign-magnitude
const NODATA: f64 = -32767.0;

/// Read a DTED elevation file (`.dt0`, `.dt1`, or `.dt2`).
pub(crate) fn read(path: &str) -> RasterResult<Raster> {
    let mut file = File::open(path)?;
    let mut raw: Vec<u8> = Vec::new();
    file.read_to_end(&mut raw)?;

    if raw.len() < HEADER_SIZE {
        return Err(RasterError::CorruptData(format!("DTED file too short: {} bytes (minimum {HEADER_SIZE})", raw.len())));
    }

    let uhl = &raw[..UHL_SIZE];
    if &uhl[0..4] != b"UHL1" {
        return Err(RasterError::CorruptData("DTED: UHL record does not begin with 'UHL1'".into()));
    }

    let lon_sw = parse_dted_coord(&uhl[4..12])?;
    let lat_sw = parse_dted_coord(&uhl[12..20])?;

    let lon_interval_tenths = parse_4digit_ascii(&uhl[20..24])?;
    let lat_interval_tenths = parse_4digit_ascii(&uhl[24..28])?;
    let lon_interval = lon_interval_tenths as f64 / 36000.0;
    let lat_interval = lat_interval_tenths as f64 / 36000.0;

    if lon_interval <= 0.0 || lat_interval <= 0.0 {
        return Err(RasterError::CorruptData("DTED: zero arc interval in UHL".into()));
    }

    let num_cols = parse_4digit_ascii(&uhl[47..51])? as usize;
    let num_rows = parse_4digit_ascii(&uhl[51..55])? as usize;

    if num_cols == 0 || num_rows == 0 {
        return Err(RasterError::InvalidDimensions { cols: num_cols, rows: num_rows });
    }

    let record_size = 12usize
        .checked_add(num_rows.checked_mul(2).ok_or_else(|| RasterError::CorruptData("DTED record size overflow".into()))?)
        .ok_or_else(|| RasterError::CorruptData("DTED record size overflow".into()))?;
    let expected_data = num_cols.checked_mul(record_size).ok_or_else(|| RasterError::CorruptData("DTED size overflow".into()))?;
    if raw.len() < HEADER_SIZE + expected_data {
        return Err(RasterError::CorruptData(format!(
            "DTED: file too short for declared grid ({num_cols}×{num_rows}): expected {} bytes, got {}",
            HEADER_SIZE + expected_data,
            raw.len()
        )));
    }

    let n = num_cols.checked_mul(num_rows).ok_or_else(|| RasterError::CorruptData("DTED cell count overflow".into()))?;
    let mut data = vec![NODATA; n];

    for col in 0..num_cols {
        let rec_start = HEADER_SIZE + col * record_size;
        let rec = &raw[rec_start..rec_start + record_size];

        if rec[0] != 0xAA {
            return Err(RasterError::CorruptData(format!("DTED: missing 0xAA sentinel at column {col}")));
        }

        for lat_idx in 0..num_rows {
            let off = 8 + lat_idx * 2;
            // MIL-PRF-89020B stores elevations as 16-bit big-endian sign-magnitude
            // (bit 15 = sign, bits 14..0 = magnitude; 0xFFFF = void, 0x8000 = 0, matching GDAL 3.12.1).
            let raw_u16 = u16::from_be_bytes([rec[off], rec[off + 1]]);
            let z = if raw_u16 == DTED_VOID_MAG {
                NODATA
            } else if raw_u16 & 0x8000 != 0 {
                -((raw_u16 & 0x7FFF) as i32) as f64
            } else {
                (raw_u16 & 0x7FFF) as f64
            };
            let raster_row = num_rows - 1 - lat_idx;
            data[raster_row * num_cols + col] = z;
        }
    }

    let crs = CrsInfo { epsg: Some(4326), ..Default::default() };
    let cell_size = lon_interval;
    let x_min = lon_sw - cell_size * 0.5;
    let y_min = lat_sw - lat_interval * 0.5;

    let cfg = RasterConfig {
        cols: num_cols,
        rows: num_rows,
        x_min,
        y_min,
        cell_size,
        cell_size_y: Some(-lat_interval),
        nodata: NODATA,
        data_type: DataType::I16,
        crs,
        ..Default::default()
    };
    Raster::from_data(cfg, data)
}

/// Write a raster as a DTED file.
///
/// Per MIL-PRF-89020B, the UHL header encodes cell intervals as integer tenths of an arc-second
/// and the southwest cell-center origin as integer arc-seconds; non-integral spacings and origins
/// are rounded to that grid.
///
/// Cells equal to `nodata`, the declared value, are written as voids.
pub(crate) fn write(raster: &Raster, nodata: Option<f64>, path: &str) -> RasterResult<()> {
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("DTED writer supports single-band rasters only".into()));
    }

    let cols = raster.cols;
    let rows = raster.rows;
    if cols == 0 || rows == 0 || cols > 9999 || rows > 9999 {
        return Err(RasterError::InvalidDimensions { cols, rows });
    }
    let cs = raster.cell_size_x;
    let lat_cs = raster.cell_size_y.abs();

    let lon_sw = raster.x_min + cs * 0.5;
    let lat_sw = raster.y_min + lat_cs * 0.5;

    let lon_interval_f = (cs * 36000.0).round();
    let lat_interval_f = (lat_cs * 36000.0).round();
    if !(1.0..=9999.0).contains(&lon_interval_f) || !(1.0..=9999.0).contains(&lat_interval_f) {
        return Err(RasterError::CorruptData(format!(
            "DTED arc intervals out of 4-digit range [1, 9999] tenths of arc-seconds: lon={lon_interval_f}, lat={lat_interval_f}"
        )));
    }
    let lon_interval_tenths = lon_interval_f as u32;
    let lat_interval_tenths = lat_interval_f as u32;

    let file = File::create(path)?;
    let mut w = BufWriter::with_capacity((HEADER_SIZE + cols * (12 + rows * 2)).max(65536), file);

    let mut uhl = [b' '; UHL_SIZE];
    uhl[0..4].copy_from_slice(b"UHL1");
    encode_dted_coord(&mut uhl[4..12], lon_sw, false);
    encode_dted_coord(&mut uhl[12..20], lat_sw, true);
    write_4digit(&mut uhl[20..24], lon_interval_tenths);
    write_4digit(&mut uhl[24..28], lat_interval_tenths);
    uhl[28..32].copy_from_slice(b"    ");
    uhl[32..35].copy_from_slice(b"U  ");
    uhl[35..47].copy_from_slice(b"            ");
    write_4digit(&mut uhl[47..51], cols as u32);
    write_4digit(&mut uhl[51..55], rows as u32);
    uhl[55] = b'0';
    w.write_all(&uhl)?;

    let mut dsi = [b' '; DSI_SIZE];
    dsi[0..3].copy_from_slice(b"DSI");
    dsi[3] = b' ';
    w.write_all(&dsi)?;

    let mut acc = [b' '; ACC_SIZE];
    acc[0..3].copy_from_slice(b"ACC");
    w.write_all(&acc)?;

    for (block_count, col) in (0_u32..).zip(0..cols) {
        let mut rec_payload: Vec<u8> = Vec::with_capacity(4 + rows * 2);
        rec_payload.extend_from_slice(&(col as u16).to_be_bytes());
        rec_payload.extend_from_slice(&0u16.to_be_bytes());
        for lat_idx in 0..rows {
            let raster_row = (rows - 1 - lat_idx) as isize;
            let z = raster.get(0, raster_row, col as isize);
            let encoded: u16 = if nodata == Some(z) || z.is_nan() {
                DTED_VOID_MAG
            } else {
                let rounded = z.round().clamp(-32766.0, 32767.0) as i32;
                if rounded < 0 { 0x8000 | ((-rounded) as u16) } else { rounded as u16 }
            };
            rec_payload.extend_from_slice(&encoded.to_be_bytes());
        }
        let block_bytes = block_count.to_be_bytes();
        // MIL-PRF-89020B checksum: algebraic sum of sentinel, 3-byte block count, and payload.
        let mut checksum: u32 =
            0xAAu32.wrapping_add(u32::from(block_bytes[1])).wrapping_add(u32::from(block_bytes[2])).wrapping_add(u32::from(block_bytes[3]));
        for b in &rec_payload {
            checksum = checksum.wrapping_add(u32::from(*b));
        }

        w.write_all(&[0xAA])?;
        w.write_all(&block_bytes[1..4])?;
        w.write_all(&rec_payload)?;
        w.write_all(&checksum.to_be_bytes())?;
    }

    w.flush()?;
    Ok(())
}

/// Parse an 8-byte MIL-PRF-89020B UHL coordinate (`DDDMMSSH`, used for both longitude in
/// `uhl[4..12]` and latitude in `uhl[12..20]`, verified against GDAL 3.12.1).
fn parse_dted_coord(bytes: &[u8]) -> RasterResult<f64> {
    if bytes.len() < 8 {
        return Err(RasterError::CorruptData("DTED: coordinate field too short".into()));
    }
    if !bytes[..8].is_ascii() {
        return Err(RasterError::CorruptData("DTED: coordinate field not valid ASCII".into()));
    }
    let s = std::str::from_utf8(&bytes[..8]).map_err(|_| RasterError::CorruptData("DTED: coordinate field not valid ASCII".into()))?;
    let deg: u32 = s[0..3].trim().parse().map_err(|_| RasterError::ParseError {
        field: "DTED coord degrees".into(),
        value: s[0..3].into(),
        expected: "unsigned integer".into(),
    })?;
    let min: u32 = s[3..5].trim().parse().map_err(|_| RasterError::ParseError {
        field: "DTED coord minutes".into(),
        value: s[3..5].into(),
        expected: "unsigned integer".into(),
    })?;
    let sec: u32 = s[5..7].trim().parse().map_err(|_| RasterError::ParseError {
        field: "DTED coord seconds".into(),
        value: s[5..7].into(),
        expected: "unsigned integer".into(),
    })?;
    let hemi = bytes[7].to_ascii_uppercase();
    let decimal = f64::from(deg) + f64::from(min) / 60.0 + f64::from(sec) / 3600.0;
    let signed = match hemi {
        b'W' | b'S' => -decimal,
        _ => decimal,
    };
    Ok(signed)
}

fn parse_4digit_ascii(bytes: &[u8]) -> RasterResult<u32> {
    let s = std::str::from_utf8(bytes).map_err(|_| RasterError::CorruptData("DTED: non-ASCII field".into()))?;
    s.trim().parse::<u32>().map_err(|_| RasterError::ParseError {
        field: "DTED 4-digit field".into(),
        value: s.into(),
        expected: "non-negative integer".into(),
    })
}

fn encode_dted_coord(out: &mut [u8], decimal: f64, is_latitude: bool) {
    // Round total arc-seconds once so values like 46.999999° carry cleanly to 0470000 rather than 0465960.
    let total_sec = (decimal.abs() * 3600.0).round() as u64;
    let deg = total_sec / 3600;
    let min = (total_sec % 3600) / 60;
    let sec = total_sec % 60;
    let hemi = if is_latitude {
        if decimal >= 0.0 { b'N' } else { b'S' }
    } else if decimal >= 0.0 {
        b'E'
    } else {
        b'W'
    };
    let s = format!("{deg:03}{min:02}{sec:02}");
    out[..7].copy_from_slice(s.as_bytes());
    out[7] = hemi;
}

fn write_4digit(out: &mut [u8], v: u32) {
    let s = format!("{:04}", v.min(9999));
    out[..4].copy_from_slice(s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_dted() {
        let dir = tempfile::tempdir().unwrap();
        let dt1_path = dir.path().join("tile.dt1");
        let cfg = RasterConfig {
            cols: 2,
            rows: 3,
            x_min: -75.0 - 0.5 / 36000.0 * 10.0,
            y_min: 43.0 - 0.5 / 36000.0 * 10.0,
            cell_size: 10.0 / 36000.0,
            nodata: NODATA,
            data_type: DataType::I16,
            crs: CrsInfo { epsg: Some(4326), ..Default::default() },
            ..Default::default()
        };
        // Includes positive (250), negative (-100 -> 0x8064), and void (NODATA -> 0xFFFF).
        let raster = Raster::from_data(cfg, vec![250.0, 200.0, NODATA, 400.0, -100.0, 600.0]).unwrap();
        write(&raster, Some(NODATA), dt1_path.to_str().unwrap()).unwrap();
        let loaded = read(dt1_path.to_str().unwrap()).unwrap();
        assert_eq!((loaded.cols, loaded.rows, loaded.crs.epsg), (2, 3, Some(4326)));
        assert!((loaded.x_min - raster.x_min).abs() < 1e-12);
        assert!((loaded.y_min - raster.y_min).abs() < 1e-12);
        assert!((loaded.cell_size_x - raster.cell_size_x).abs() < 1e-12);
        assert!((loaded.cell_size_y.abs() - raster.cell_size_y.abs()).abs() < 1e-12);
        // Verify MIL-PRF-89020B sign-magnitude bytes and checksum.
        let bytes = std::fs::read(&dt1_path).unwrap();
        let rec_len = 12 + 3 * 2;
        // Column 0 south-to-north: row 2 (-100 -> 0x8064), row 1 (void -> 0xFFFF), row 0 (250 -> 0x00FA).
        let rec0 = &bytes[HEADER_SIZE..HEADER_SIZE + rec_len];
        assert_eq!(u16::from_be_bytes([rec0[8], rec0[9]]), 0x8064);
        assert_eq!(u16::from_be_bytes([rec0[10], rec0[11]]), 0xFFFF);
        assert_eq!(u16::from_be_bytes([rec0[12], rec0[13]]), 0x00FA);
        for col in 0..2 {
            let rec = &bytes[HEADER_SIZE + col * rec_len..HEADER_SIZE + (col + 1) * rec_len];
            let expected: u32 = rec[..rec_len - 4].iter().map(|&b| u32::from(b)).sum();
            let stored = u32::from_be_bytes(rec[rec_len - 4..].try_into().unwrap());
            assert_eq!(stored, expected, "column {col} checksum mismatch");
        }
        for row in 0..3isize {
            for col in 0..2isize {
                assert_eq!(loaded.get(0, row, col), raster.get(0, row, col));
            }
        }
    }

    #[test]
    fn parses_gdal_uhl_8byte_lon_and_lat_coords() {
        // Matches bytes produced by `gdal_translate -of DTED` for a tile at 10°E, 47°N:
        // UHL stores both longitude (bytes 4..12) and latitude (bytes 12..20) as 8-byte DDDMMSSH.
        let uhl = b"UHL10100000E0470000N03000300";
        assert!((parse_dted_coord(&uhl[4..12]).unwrap() - 10.0).abs() < 1e-12);
        assert!((parse_dted_coord(&uhl[12..20]).unwrap() - 47.0).abs() < 1e-12);

        // Rounding near a degree boundary carries into degrees instead of emitting 60 seconds.
        let mut buf = [0u8; 8];
        encode_dted_coord(&mut buf, 46.999_999, true);
        assert_eq!(&buf, b"0470000N");
    }

    #[test]
    fn decodes_sign_magnitude_neg_zero_as_zero_like_gdal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("negzero.dt1");
        let cfg = RasterConfig {
            cols: 1,
            rows: 1,
            x_min: 10.0 - 0.5 / 3600.0,
            y_min: 47.0 - 0.5 / 3600.0,
            cell_size: 1.0 / 3600.0,
            nodata: NODATA,
            data_type: DataType::I16,
            ..Default::default()
        };
        let r = Raster::from_data(cfg, vec![0.0]).unwrap();
        write(&r, Some(NODATA), path.to_str().unwrap()).unwrap();
        let mut raw = std::fs::read(&path).unwrap();
        raw[HEADER_SIZE + 8] = 0x80;
        raw[HEADER_SIZE + 9] = 0x00;
        std::fs::write(&path, raw).unwrap();
        let loaded = read(path.to_str().unwrap()).unwrap();
        assert_eq!(loaded.get(0, 0, 0), 0.0);
    }

    #[test]
    fn non_ascii_coord_returns_error_without_panicking() {
        // Multi-byte UTF-8 puts byte index 3 inside 'é'.
        assert!(matches!(parse_dted_coord("12é4567".as_bytes()), Err(RasterError::CorruptData(_))));
        // Non-finite or signed tokens must be rejected as unsigned integer parse errors.
        assert!(matches!(parse_dted_coord(b"NaN0000N"), Err(RasterError::ParseError { .. })));
        assert!(matches!(parse_dted_coord(b"inf0000N"), Err(RasterError::ParseError { .. })));
        assert!(matches!(parse_dted_coord(b"-100000N"), Err(RasterError::ParseError { .. })));
    }

    #[test]
    fn write_rejects_oversized_dimensions_and_intervals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.dt1");
        let cfg = RasterConfig { cols: 10_000, rows: 1, cell_size: 10.0 / 36000.0, data_type: DataType::I16, ..Default::default() };
        let r = Raster::new(cfg);
        assert!(matches!(write(&r, Some(NODATA), path.to_str().unwrap()), Err(RasterError::InvalidDimensions { cols: 10_000, rows: 1 })));
        assert!(!path.exists());

        let cfg = RasterConfig { cols: 2, rows: 2, cell_size: 1.0, data_type: DataType::I16, ..Default::default() };
        let r = Raster::new(cfg);
        assert!(matches!(write(&r, Some(NODATA), path.to_str().unwrap()), Err(RasterError::CorruptData(_))));
        assert!(!path.exists());
    }
}
