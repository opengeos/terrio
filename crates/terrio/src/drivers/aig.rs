// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/esri_binary.rs.

//! Esri Binary Grid (`AIG`) single-tile float32 workspace reader and writer.
//!
//! Supports the common single-tile big-endian float32 layout (`hdr.adf`, `dblbnd.adf`,
//! `w001001.adf`, `w001001x.adf`, `sta.adf`, `prj.adf`); multi-tile and integer AIG workspaces
//! are not supported.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::esri_ascii_legacy::{MAX_PRJ_BYTES, read_bounded_text};
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError, RasterResult};

const HDR_ADF_MAGIC: [u8; 8] = [0x00, 0x00, 0x27, 0x0A, 0xFF, 0xFF, 0xFB, 0xF8];
const DATA_MAGIC: [u8; 8] = [0x00, 0x00, 0x27, 0x0A, 0xFF, 0xFF, 0xFB, 0xF8];

/// Returns `true` if `path` is an Esri Binary Grid directory containing `hdr.adf` and `w001001.adf`.
pub(crate) fn is_aig_dir(path: &Path) -> bool {
    path.is_dir() && path.join("hdr.adf").exists() && path.join("w001001.adf").exists()
}

/// Read an Esri Binary Grid from its directory, `hdr.adf`, or `w001001.adf`, returning whether
/// `hdr.adf` declared a nodata value.
pub(crate) fn read_with_nodata(path: &str) -> RasterResult<(Raster, bool)> {
    let grid_dir = resolve_grid_dir(path)?;
    read_from_dir(&grid_dir)
}

#[cfg(test)]
pub(crate) fn read(path: &str) -> RasterResult<Raster> {
    read_with_nodata(path).map(|(r, _)| r)
}

/// Write an Esri Binary Grid into a workspace directory.
///
/// An AIG workspace is a directory conventionally identified by `hdr.adf`, so paths ending in
/// `.adf` (for example `grid/hdr.adf`) target their parent directory (`grid/`). Declares
/// `nodata` in `hdr.adf`, or flags the grid as having none, and writes float32 tile samples
/// verbatim (matching legacy `wbraster`).
pub(crate) fn write(raster: &Raster, nodata: Option<f64>, path: &str) -> RasterResult<()> {
    let dir = if path.ends_with(".adf") { parent_dir_or_dot(Path::new(path)) } else { path.trim_end_matches('/').to_string() };
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("Esri Binary Grid writer currently supports single-band rasters only".into()));
    }
    let tile_bytes = raster
        .cols
        .checked_mul(raster.rows)
        .and_then(|n| n.checked_mul(4))
        .and_then(|b| u32::try_from(b).ok())
        .ok_or_else(|| RasterError::CorruptData("Esri Binary Grid tile exceeds 4 GiB index limit".into()))?;
    write_to_dir(raster, nodata, &dir, tile_bytes)
}

fn parent_dir_or_dot(path: &Path) -> String {
    path.parent().filter(|p| !p.as_os_str().is_empty()).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| ".".to_string())
}

fn resolve_grid_dir(path: &str) -> RasterResult<String> {
    let p = Path::new(path);
    if p.is_dir() {
        return Ok(path.trim_end_matches('/').to_string());
    }
    if p.is_file() {
        return Ok(parent_dir_or_dot(p));
    }
    if p.exists() {
        return Ok(path.to_string());
    }
    let shown = crate::vfs::shown_local_path(path);
    Err(RasterError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("grid directory not found: {shown}"))))
}

struct HdrAdf {
    cols: usize,
    rows: usize,
    nodata: f64,
    has_nodata: bool,
}

fn read_from_dir(dir: &str) -> RasterResult<(Raster, bool)> {
    let hdr_path = format!("{dir}/hdr.adf");
    let hdr = read_hdr_adf(&hdr_path)?;
    let (x_min, y_min, x_max, y_max) = read_dblbnd(dir)?;
    let cell_size_x = (x_max - x_min) / hdr.cols as f64;
    let cell_size_y = (y_max - y_min) / hdr.rows as f64;
    let crs = read_prj_adf(dir);
    let tile_path = format!("{dir}/w001001.adf");
    let data = read_tile_data(&tile_path, hdr.cols, hdr.rows, hdr.has_nodata.then_some(hdr.nodata))?;

    let cfg = RasterConfig {
        cols: hdr.cols,
        rows: hdr.rows,
        x_min,
        y_min,
        cell_size: cell_size_x,
        cell_size_y: Some(cell_size_y),
        nodata: hdr.nodata,
        data_type: DataType::F32,
        crs,
        ..Default::default()
    };
    Ok((Raster::from_data(cfg, data)?, hdr.has_nodata))
}

fn read_i32_be(buf: &[u8], offset: usize) -> RasterResult<i32> {
    let bytes: [u8; 4] = buf
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| RasterError::CorruptData("unexpected EOF reading i32".into()))?;
    Ok(i32::from_be_bytes(bytes))
}

fn read_f64_be(buf: &[u8], offset: usize) -> RasterResult<f64> {
    let bytes: [u8; 8] = buf
        .get(offset..offset + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| RasterError::CorruptData("unexpected EOF reading f64".into()))?;
    Ok(f64::from_be_bytes(bytes))
}

fn read_prefix(path: &str, max_bytes: u64) -> RasterResult<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes as usize);
    file.take(max_bytes).read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_hdr_adf(path: &str) -> RasterResult<HdrAdf> {
    let buf = read_prefix(path, 64)?;
    if buf.len() < 50 {
        return Err(RasterError::CorruptData(format!("hdr.adf too short ({} bytes)", buf.len())));
    }
    if buf[..8] != HDR_ADF_MAGIC {
        return Err(RasterError::UnsupportedDataType(
            "unsupported Esri Binary Grid hdr.adf header (only single-tile float32 AIG workspaces are supported)".into(),
        ));
    }
    let cols_i32 = read_i32_be(&buf, 16)?;
    let rows_i32 = read_i32_be(&buf, 20)?;
    if cols_i32 <= 0 || rows_i32 <= 0 {
        return Err(RasterError::InvalidDimensions { cols: cols_i32.max(0) as usize, rows: rows_i32.max(0) as usize });
    }
    let has_nodata = buf.get(48).copied().unwrap_or(0) != 0;
    let nodata = if has_nodata { read_f64_be(&buf, 40)? } else { -9999.0 };
    Ok(HdrAdf { cols: cols_i32 as usize, rows: rows_i32 as usize, nodata, has_nodata })
}

fn read_dblbnd(dir: &str) -> RasterResult<(f64, f64, f64, f64)> {
    let path = format!("{dir}/dblbnd.adf");
    let buf = read_prefix(&path, 32)?;
    if buf.len() < 32 {
        return Err(RasterError::CorruptData(format!("dblbnd.adf too short ({} bytes)", buf.len())));
    }
    Ok((read_f64_be(&buf, 0)?, read_f64_be(&buf, 8)?, read_f64_be(&buf, 16)?, read_f64_be(&buf, 24)?))
}

fn read_prj_adf(dir: &str) -> CrsInfo {
    let path = format!("{dir}/prj.adf");
    match read_bounded_text(Path::new(&path), MAX_PRJ_BYTES) {
        Some(wkt) => CrsInfo::from_wkt(wkt),
        None => CrsInfo::default(),
    }
}

fn read_tile_data(path: &str, cols: usize, rows: usize, nodata: Option<f64>) -> RasterResult<Vec<f64>> {
    let mut file = BufReader::with_capacity(512 * 1024, File::open(path)?);
    let n = cols.checked_mul(rows).ok_or_else(|| RasterError::CorruptData("rows*cols overflow".into()))?;
    let expected_bytes = n.checked_mul(4).ok_or_else(|| RasterError::CorruptData("tile byte size overflow".into()))?;

    let file_meta = fs::metadata(path)?;
    let file_size = file_meta.len() as usize;

    let data_offset = if file_size == expected_bytes {
        0
    } else if file_size == expected_bytes + 8 {
        8
    } else if file_size >= expected_bytes + 28 {
        28
    } else if file_size > expected_bytes {
        file_size - expected_bytes
    } else {
        return Err(RasterError::CorruptData(format!("tile data file {path} is {file_size} bytes; expected at least {expected_bytes}")));
    };

    if data_offset >= 8 {
        let mut magic = [0u8; 8];
        file.read_exact(&mut magic)?;
        if magic != DATA_MAGIC {
            return Err(RasterError::CorruptData(format!("unrecognized Esri Binary Grid tile magic in {path}")));
        }
    }
    file.seek(SeekFrom::Start(data_offset as u64))?;

    let mut data = Vec::with_capacity(n);
    let mut b = [0u8; 4];
    for _ in 0..n {
        file.read_exact(&mut b)?;
        let v = f32::from_be_bytes(b) as f64;
        // Preserve legacy wbraster 0.2.1 (`src/formats/esri_binary.rs`) f32 nodata sentinel mapping.
        let v = if let Some(nd) = nodata
            && (v - 1.175_494_e-38_f32 as f64).abs() < 1e-40
        {
            nd
        } else {
            v
        };
        data.push(v);
    }
    Ok(data)
}

fn write_to_dir(raster: &Raster, nodata: Option<f64>, dir: &str, tile_bytes: u32) -> RasterResult<()> {
    fs::create_dir_all(dir)?;
    write_hdr_adf(raster, nodata, dir)?;
    write_dblbnd(raster, dir)?;
    write_tile_data(raster, dir)?;
    write_tile_index(tile_bytes, dir)?;
    write_sta_adf(raster, nodata, dir)?;
    if !raster.crs.is_unknown() {
        write_prj_adf(raster, dir)?;
    }
    Ok(())
}

fn write_hdr_adf(raster: &Raster, nodata: Option<f64>, dir: &str) -> RasterResult<()> {
    let path = format!("{dir}/hdr.adf");
    let mut w = BufWriter::new(File::create(&path)?);
    w.write_all(&HDR_ADF_MAGIC)?;
    w.write_all(&[0u8; 8])?;
    w.write_all(&(raster.cols as i32).to_be_bytes())?;
    w.write_all(&(raster.rows as i32).to_be_bytes())?;
    w.write_all(&(raster.cols as i32).to_be_bytes())?;
    w.write_all(&(raster.rows as i32).to_be_bytes())?;
    w.write_all(&[0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01])?;
    w.write_all(&nodata.unwrap_or(raster.nodata).to_be_bytes())?;
    w.write_all(&[u8::from(nodata.is_some())])?;
    w.write_all(&[0x00])?;
    w.flush()?;
    Ok(())
}

fn write_dblbnd(raster: &Raster, dir: &str) -> RasterResult<()> {
    let path = format!("{dir}/dblbnd.adf");
    let mut w = BufWriter::new(File::create(&path)?);
    w.write_all(&raster.x_min.to_be_bytes())?;
    w.write_all(&raster.y_min.to_be_bytes())?;
    w.write_all(&raster.x_max().to_be_bytes())?;
    w.write_all(&raster.y_max().to_be_bytes())?;
    w.flush()?;
    Ok(())
}

fn write_tile_data(raster: &Raster, dir: &str) -> RasterResult<()> {
    let path = format!("{dir}/w001001.adf");
    let mut w = BufWriter::with_capacity(512 * 1024, File::create(&path)?);
    w.write_all(&DATA_MAGIC)?;
    for v in raster.data.iter_f64() {
        let f = v as f32;
        w.write_all(&f.to_be_bytes())?;
    }
    w.flush()?;
    Ok(())
}

fn write_tile_index(size: u32, dir: &str) -> RasterResult<()> {
    let path = format!("{dir}/w001001x.adf");
    let mut w = BufWriter::new(File::create(&path)?);
    let offset: u32 = 8;
    w.write_all(&offset.to_be_bytes())?;
    w.write_all(&size.to_be_bytes())?;
    w.flush()?;
    Ok(())
}

fn write_sta_adf(raster: &Raster, nodata: Option<f64>, dir: &str) -> RasterResult<()> {
    let path = format!("{dir}/sta.adf");
    let mut w = BufWriter::new(File::create(&path)?);
    // Not `raster.nodata`, which may be only the placeholder, or not rounded as the pixels are.
    let stats = raster.statistics_skipping(nodata.unwrap_or(f64::NAN));
    w.write_all(&stats.min.to_be_bytes())?;
    w.write_all(&stats.max.to_be_bytes())?;
    w.write_all(&stats.mean.to_be_bytes())?;
    w.write_all(&stats.std_dev.to_be_bytes())?;
    for _ in 0..4 {
        w.write_all(&0.0_f64.to_be_bytes())?;
    }
    w.flush()?;
    Ok(())
}

fn write_prj_adf(raster: &Raster, dir: &str) -> RasterResult<()> {
    if let Some(ref wkt) = raster.crs.wkt {
        let path = format!("{dir}/prj.adf");
        fs::write(&path, wkt.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_esri_binary() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("testgrid");
        let dir_str = dir.to_str().unwrap();

        let cfg = RasterConfig { cols: 3, rows: 2, x_min: 0.0, y_min: 0.0, cell_size: 10.0, nodata: -9999.0, ..Default::default() };
        let r = Raster::from_data(cfg, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap();

        write(&r, Some(-9999.0), dir_str).unwrap();
        assert!(is_aig_dir(&dir));
        let r2 = read(dir_str).unwrap();

        assert_eq!(r2.cols, 3);
        assert_eq!(r2.rows, 2);
        assert!((r2.get(0, 0, 0) - 1.0).abs() < 1e-4);
        assert!((r2.get(0, 1, 2) - 6.0).abs() < 1e-4);
    }

    #[test]
    fn bare_relative_adf_parent_resolves_to_dot_not_root() {
        assert_eq!(parent_dir_or_dot(Path::new("hdr.adf")), ".");
        assert_eq!(parent_dir_or_dot(Path::new("sub/hdr.adf")), "sub");
        assert_eq!(parent_dir_or_dot(Path::new("/abs/hdr.adf")), "/abs");
    }

    #[test]
    fn rejects_unrecognized_hdr_magic() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("intgrid");
        fs::create_dir_all(&dir).unwrap();
        let mut hdr = vec![0u8; 64];
        hdr[..8].copy_from_slice(b"GRID1.2\0");
        fs::write(dir.join("hdr.adf"), hdr).unwrap();
        fs::write(dir.join("w001001.adf"), vec![0u8; 16]).unwrap();
        assert!(matches!(read(dir.to_str().unwrap()), Err(RasterError::UnsupportedDataType(_))));
    }
}
