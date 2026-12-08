// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/surfer.rs.

//! Surfer ASCII (`DSAA`) and Surfer 7 binary (`DSRB`) grid reader (fallback for `.grd` files not
//! handled by `drivers::gsbg`, which reads and writes Surfer 6 binary `DSBB` grids).

use std::fs::File;
use std::io::{BufRead, BufReader, Read};

use super::esri_ascii_legacy::{parse_f64, parse_usize, read_prj_sidecar, wkt_like};
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError};
use crate::{Error, Result};

const SURFER_NODATA_ASCII: f64 = 1.70141e38;

/// Read a Surfer `DSAA` (ASCII) or `DSRB` (Surfer 7 binary) grid from `path`.
pub(crate) fn read(path: &str) -> Result<Raster> {
    let mut f = File::open(path)?;
    let mut sig = [0u8; 4];
    f.read_exact(&mut sig)?;

    if &sig == b"DSAA" {
        let file = File::open(path)?;
        let reader = BufReader::with_capacity(128 * 1024, file);
        let mut raster = read_dsaa(reader)?;
        apply_prj_sidecar(path, &mut raster);
        return Ok(raster);
    }

    if i32::from_le_bytes(sig) == 0x4252_5344 {
        let mut raster = read_dsrb(path)?;
        apply_prj_sidecar(path, &mut raster);
        return Ok(raster);
    }

    Err(Error::Raster(RasterError::UnknownFormat("unsupported Surfer GRD signature (expected DSAA or DSRB)".into())))
}

fn apply_prj_sidecar(path: &str, raster: &mut Raster) {
    if let Some(text) = read_prj_sidecar(path) {
        raster.metadata.push(("surfer_prj_text".to_string(), text.clone()));
        if wkt_like(&text) {
            raster.crs = CrsInfo::from_wkt(text);
        }
    }
}

fn next_data_line<I: Iterator<Item = std::io::Result<String>>>(lines: &mut I) -> Result<String> {
    for line in lines {
        let line = line?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Err(Error::Raster(RasterError::CorruptData("unexpected EOF in DSAA header".into())))
}

fn read_dsaa<R: BufRead>(reader: R) -> Result<Raster> {
    let mut lines = reader.lines();

    let line1 = next_data_line(&mut lines)?;
    if !line1.eq_ignore_ascii_case("DSAA") {
        return Err(Error::Raster(RasterError::CorruptData("invalid DSAA header magic".into())));
    }

    let dims = next_data_line(&mut lines)?;
    let dims: Vec<&str> = dims.split_ascii_whitespace().collect();
    if dims.len() != 2 {
        return Err(Error::Raster(RasterError::CorruptData("invalid DSAA dimension line".into())));
    }
    let cols = parse_usize("cols", dims[0])?;
    let rows = parse_usize("rows", dims[1])?;

    let xline = next_data_line(&mut lines)?;
    let xs: Vec<&str> = xline.split_ascii_whitespace().collect();
    if xs.len() != 2 {
        return Err(Error::Raster(RasterError::CorruptData("invalid DSAA X-range line".into())));
    }
    let west = parse_f64("x_min", xs[0])?;
    let east = parse_f64("x_max", xs[1])?;

    let yline = next_data_line(&mut lines)?;
    let ys: Vec<&str> = yline.split_ascii_whitespace().collect();
    if ys.len() != 2 {
        return Err(Error::Raster(RasterError::CorruptData("invalid DSAA Y-range line".into())));
    }
    let south = parse_f64("y_min", ys[0])?;
    let north = parse_f64("y_max", ys[1])?;

    let _zline = next_data_line(&mut lines)?;

    if cols == 0 || rows == 0 {
        return Err(Error::Raster(RasterError::InvalidDimensions { cols, rows }));
    }
    crate::declared::check(cols, rows, 1, DataType::F64, false)?;
    let n = rows.checked_mul(cols).ok_or_else(|| Error::Raster(RasterError::CorruptData("rows*cols overflow".into())))?;

    // Stream tokens into a growable buffer rather than pre-allocating `n` elements up front so a
    // tiny file declaring huge dimensions fails at EOF without allocating for the declared size.
    let mut data = Vec::new();
    for line in lines {
        let line = line?;
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        for tok in t.split_ascii_whitespace() {
            if data.len() >= n {
                break;
            }
            let v = parse_f64("value", tok)?;
            data.push(if v >= SURFER_NODATA_ASCII { SURFER_NODATA_ASCII } else { v });
        }
        if data.len() >= n {
            break;
        }
    }

    if data.len() < n {
        return Err(Error::Raster(RasterError::CorruptData(format!("expected {n} values in DSAA grid, got {}", data.len()))));
    }

    // DSAA stores rows south-to-north; flip to north-to-south in place.
    for south_row in 0..rows / 2 {
        let north_row = rows - 1 - south_row;
        let (top, bot) = data.split_at_mut(north_row * cols);
        top[south_row * cols..(south_row + 1) * cols].swap_with_slice(&mut bot[..cols]);
    }

    // Surfer grid coordinates are node (cell-center) positions (verified against GDAL 3.12.1 GSAG
    // and `drivers::gsbg`). Shift by half a cell to outer-edge `x_min`/`y_min`. For 1-cell axes
    // where node spacing is undetermined, fall back to a unit spacing so coordinates stay finite.
    let dx = if cols > 1 { (east - west) / (cols - 1) as f64 } else { 1.0 };
    let dy = if rows > 1 { (north - south) / (rows - 1) as f64 } else { 1.0 };
    if !west.is_finite() || !south.is_finite() || !dx.is_finite() || dx <= 0.0 || !dy.is_finite() || dy <= 0.0 {
        return Err(Error::Raster(RasterError::CorruptData(format!("invalid DSAA grid spacing/origin: dx={dx}, dy={dy}"))));
    }
    let cfg = RasterConfig {
        cols,
        rows,
        x_min: west - dx / 2.0,
        y_min: south - dy / 2.0,
        cell_size: dx,
        cell_size_y: Some(dy),
        nodata: SURFER_NODATA_ASCII,
        data_type: DataType::F64,
        ..Default::default()
    };
    Raster::from_data(cfg, data).map_err(Into::into)
}

fn read_dsrb(path: &str) -> Result<Raster> {
    let mut file = File::open(path)?;
    let mut hdr = Vec::with_capacity(104);
    file.by_ref().take(104).read_to_end(&mut hdr)?;
    if hdr.len() < 96 {
        return Err(Error::Raster(RasterError::CorruptData("DSRB file too small for header".into())));
    }

    let mut off = 0usize;
    let hdr_id = read_i32_le_at(&hdr, &mut off)?;
    if hdr_id != 0x4252_5344 {
        return Err(Error::Raster(RasterError::CorruptData("invalid DSRB header id".into())));
    }
    let hdr_sz = read_i32_le_at(&hdr, &mut off)?;
    if hdr_sz != 4 {
        return Err(Error::Raster(RasterError::CorruptData("invalid DSRB header size".into())));
    }
    let _version = read_i32_le_at(&hdr, &mut off)?;

    let grid_id = read_i32_le_at(&hdr, &mut off)?;
    if grid_id != 0x4449_5247 {
        return Err(Error::Raster(RasterError::CorruptData("missing GRID section in DSRB".into())));
    }
    let grid_sz = read_i32_le_at(&hdr, &mut off)?;
    if grid_sz != 72 {
        return Err(Error::Raster(RasterError::CorruptData("unexpected DSRB GRID section size".into())));
    }

    let rows_i32 = read_i32_le_at(&hdr, &mut off)?;
    let cols_i32 = read_i32_le_at(&hdr, &mut off)?;
    if rows_i32 <= 0 || cols_i32 <= 0 {
        return Err(Error::Raster(RasterError::InvalidDimensions { cols: cols_i32.max(0) as usize, rows: rows_i32.max(0) as usize }));
    }
    let rows = rows_i32 as usize;
    let cols = cols_i32 as usize;
    let west = read_f64_le_at(&hdr, &mut off)?;
    let south = read_f64_le_at(&hdr, &mut off)?;
    let dx = read_f64_le_at(&hdr, &mut off)?;
    let dy = read_f64_le_at(&hdr, &mut off)?;
    if !west.is_finite() || !south.is_finite() || !dx.is_finite() || dx <= 0.0 || !dy.is_finite() || dy <= 0.0 {
        return Err(Error::Raster(RasterError::CorruptData(format!("invalid DSRB grid spacing/origin: dx={dx}, dy={dy}"))));
    }
    let _zmin = read_f64_le_at(&hdr, &mut off)?;
    let _zmax = read_f64_le_at(&hdr, &mut off)?;
    let _rotation = read_f64_le_at(&hdr, &mut off)?;
    let nodata = read_f64_le_at(&hdr, &mut off)?;

    crate::declared::check(cols, rows, 1, DataType::F64, false)?;
    let n = rows.checked_mul(cols).ok_or_else(|| Error::Raster(RasterError::CorruptData("rows*cols overflow".into())))?;
    let data_bytes = n.checked_mul(8).ok_or_else(|| Error::Raster(RasterError::CorruptData("DSRB byte size overflow".into())))?;

    if off + 8 <= hdr.len() {
        let maybe_data =
            i32::from_le_bytes(hdr[off..off + 4].try_into().map_err(|_| Error::Raster(RasterError::CorruptData("truncated DSRB".into())))?);
        if maybe_data == 0x4154_4144 {
            off += 4;
            let _section_bytes = read_i32_le_at(&hdr, &mut off)?;
        }
    }

    let mut raw = hdr[off..].to_vec();
    if raw.len() < data_bytes {
        let need = (data_bytes - raw.len()) as u64;
        file.take(need).read_to_end(&mut raw)?;
    }
    if raw.len() < data_bytes {
        return Err(Error::Raster(RasterError::CorruptData(format!(
            "DSRB file truncated: need {data_bytes} data bytes, got {}",
            raw.len()
        ))));
    }

    let mut data = vec![nodata; n];
    let mut pos = 0usize;
    for south_row in 0..rows {
        for col in 0..cols {
            let v = read_f64_le_at(&raw, &mut pos)?;
            let north_row = rows - 1 - south_row;
            data[north_row * cols + col] = if v == nodata || v >= SURFER_NODATA_ASCII { nodata } else { v };
        }
    }

    // Surfer 7 GRID `xLL`/`yLL` are lower-left node (cell-center) coordinates (verified against
    // GDAL 3.12.1 GS7BG). Shift by half a cell to outer-edge `x_min`/`y_min`.
    let cfg = RasterConfig {
        cols,
        rows,
        x_min: west - dx / 2.0,
        y_min: south - dy / 2.0,
        cell_size: dx,
        cell_size_y: Some(dy),
        nodata,
        data_type: DataType::F64,
        ..Default::default()
    };
    Raster::from_data(cfg, data).map_err(Into::into)
}

fn read_i32_le_at(buf: &[u8], off: &mut usize) -> Result<i32> {
    let b: [u8; 4] = buf
        .get(*off..*off + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::Raster(RasterError::CorruptData("unexpected EOF reading i32".into())))?;
    *off += 4;
    Ok(i32::from_le_bytes(b))
}

fn read_f64_le_at(buf: &[u8], off: &mut usize) -> Result<f64> {
    let b: [u8; 8] = buf
        .get(*off..*off + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::Raster(RasterError::CorruptData("unexpected EOF reading f64".into())))?;
    *off += 8;
    Ok(f64::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dsaa_and_dsrb_grids() {
        let dir = tempfile::tempdir().unwrap();
        let dsaa = dir.path().join("ascii.grd");
        std::fs::write(&dsaa, "DSAA\n2 2\n0 2\n0 2\n1 4\n3 4\n1 1.70141e38\n").unwrap();
        let r = read(dsaa.to_str().unwrap()).unwrap();
        assert_eq!((r.cols, r.rows), (2, 2));
        assert_eq!((r.x_min, r.y_min, r.cell_size_x, r.cell_size_y), (-1.0, -1.0, 2.0, 2.0));
        assert_eq!(r.nodata, 1.70141e38);
        assert_eq!(r.get(0, 0, 0), 1.0);
        assert!(r.is_nodata(r.get(0, 0, 1)));
        assert_eq!(r.get(0, 1, 1), 4.0);

        let one = dir.path().join("one.grd");
        std::fs::write(&one, "DSAA\n1 1\n10 10\n20 20\n5 5\n5\n").unwrap();
        let r1 = read(one.to_str().unwrap()).unwrap();
        assert_eq!((r1.cols, r1.rows), (1, 1));
        assert!(r1.cell_size_x.is_finite() && r1.cell_size_y.is_finite());

        let dsrb = dir.path().join("surfer7.grd");
        let mut b = Vec::new();
        b.extend_from_slice(&0x4252_5344_i32.to_le_bytes()); // DSRB
        b.extend_from_slice(&4_i32.to_le_bytes());
        b.extend_from_slice(&1_i32.to_le_bytes());
        b.extend_from_slice(&0x4449_5247_i32.to_le_bytes()); // GRID
        b.extend_from_slice(&72_i32.to_le_bytes());
        b.extend_from_slice(&2_i32.to_le_bytes()); // rows
        b.extend_from_slice(&2_i32.to_le_bytes()); // cols
        b.extend_from_slice(&10.0_f64.to_le_bytes()); // west
        b.extend_from_slice(&20.0_f64.to_le_bytes()); // south
        b.extend_from_slice(&5.0_f64.to_le_bytes()); // dx
        b.extend_from_slice(&5.0_f64.to_le_bytes()); // dy
        b.extend_from_slice(&1.0_f64.to_le_bytes()); // zmin
        b.extend_from_slice(&4.0_f64.to_le_bytes()); // zmax
        b.extend_from_slice(&0.0_f64.to_le_bytes()); // rotation
        b.extend_from_slice(&1.70141e38_f64.to_le_bytes()); // blank
        b.extend_from_slice(&0x4154_4144_i32.to_le_bytes()); // DATA
        b.extend_from_slice(&32_i32.to_le_bytes());
        for v in [3.0_f64, 4.0, 1.0, 1.70141e38] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&dsrb, b).unwrap();
        let ds = crate::open_raster(dsrb.to_str().unwrap()).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows), (2, 2));
        assert_eq!((ds.raster.x_min, ds.raster.y_min, ds.raster.cell_size_x, ds.raster.cell_size_y), (7.5, 17.5, 5.0, 5.0));
        assert_eq!(ds.raster.get(0, 0, 0), 1.0);
        assert!(ds.raster.is_nodata(ds.raster.get(0, 0, 1)));
        assert_eq!(ds.raster.get(0, 1, 1), 4.0);
    }

    #[test]
    fn truncated_dsaa_with_huge_dimensions_fails_without_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("huge.grd");
        std::fs::write(&bad, "DSAA\n100000 100000\n0 1\n0 1\n0 1\n1 2\n").unwrap();
        let err = read(bad.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("expected 10000000000 values"), "{err}");
    }

    #[test]
    fn dsrb_negative_blank_value_preserves_valid_samples() {
        let dir = tempfile::tempdir().unwrap();
        let dsrb = dir.path().join("neg_blank.grd");
        let blank = -99999.0_f64;
        let mut b = Vec::new();
        b.extend_from_slice(&0x4252_5344_i32.to_le_bytes()); // DSRB
        b.extend_from_slice(&4_i32.to_le_bytes());
        b.extend_from_slice(&1_i32.to_le_bytes());
        b.extend_from_slice(&0x4449_5247_i32.to_le_bytes()); // GRID
        b.extend_from_slice(&72_i32.to_le_bytes());
        b.extend_from_slice(&2_i32.to_le_bytes()); // rows
        b.extend_from_slice(&2_i32.to_le_bytes()); // cols
        b.extend_from_slice(&0.0_f64.to_le_bytes()); // west
        b.extend_from_slice(&0.0_f64.to_le_bytes()); // south
        b.extend_from_slice(&1.0_f64.to_le_bytes()); // dx
        b.extend_from_slice(&1.0_f64.to_le_bytes()); // dy
        b.extend_from_slice(&1.0_f64.to_le_bytes()); // zmin
        b.extend_from_slice(&3.0_f64.to_le_bytes()); // zmax
        b.extend_from_slice(&0.0_f64.to_le_bytes()); // rotation
        b.extend_from_slice(&blank.to_le_bytes()); // negative blank sentinel
        b.extend_from_slice(&0x4154_4144_i32.to_le_bytes()); // DATA
        b.extend_from_slice(&32_i32.to_le_bytes());
        for v in [3.0_f64, blank, 1.0, 2.0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&dsrb, b).unwrap();
        let r = read(dsrb.to_str().unwrap()).unwrap();
        assert_eq!(r.get(0, 0, 0), 1.0);
        assert_eq!(r.get(0, 0, 1), 2.0);
        assert_eq!(r.get(0, 1, 0), 3.0);
        assert_eq!(r.get(0, 1, 1), blank);
    }
}
