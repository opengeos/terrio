// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/esri_ascii.rs and src/io_utils.rs.

//! Legacy Esri ASCII grid codec (used for in-memory `.asc` buffers and the opt-in
//! `TERRIO_WBRASTER_FALLBACK=YES` path) and shared text/path helpers for legacy raster drivers.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError, RasterResult};

/// Maximum size of a `.prj` sidecar read by legacy raster drivers (1 MiB).
pub(crate) const MAX_PRJ_BYTES: u64 = 1024 * 1024;

// ─── Shared helpers ───────────────────────────────────────────────────────────

/// Trim whitespace and strip an inline comment starting with `//` or `#`.
pub(crate) fn strip_comment(line: &str) -> &str {
    let line = line.trim();
    let line = if let Some(pos) = line.find("//") { &line[..pos] } else { line };
    let line = if let Some(pos) = line.find('#') {
        if pos == 0 || line.as_bytes()[pos - 1] == b' ' || line.as_bytes()[pos - 1] == b'\t' { &line[..pos] } else { line }
    } else {
        line
    };
    line.trim()
}

/// Parse a key/value pair from a header line like `NCOLS 100` or `ncols = 100`.
pub(crate) fn parse_key_value(line: &str) -> Option<(String, String)> {
    let line = strip_comment(line);
    if line.is_empty() {
        return None;
    }
    let sep = line.find(|c: char| c == '=' || c.is_ascii_whitespace())?;
    let key = line[..sep].trim().to_ascii_lowercase();
    let rest = line[sep..].trim_start_matches(|c: char| c == '=' || c.is_ascii_whitespace());
    Some((key, rest.trim().to_string()))
}

/// Replace or add a file extension, returning the new path as a `String`.
pub(crate) fn with_extension(path: &str, ext: &str) -> String {
    Path::new(path).with_extension(ext).to_string_lossy().into_owned()
}

/// Whether `s` looks like an OGC WKT CRS definition.
pub(crate) fn wkt_like(s: &str) -> bool {
    let t = s.trim();
    let upper = t.to_ascii_uppercase();
    !t.is_empty()
        && (upper.starts_with("GEOGCS[")
            || upper.starts_with("PROJCS[")
            || upper.starts_with("COMPOUNDCRS[")
            || upper.starts_with("GEODCRS[")
            || upper.starts_with("PROJCRS[")
            || upper.starts_with("VERTCRS["))
}

// ─── Legacy Esri ASCII codec ──────────────────────────────────────────────────

/// Read an Esri ASCII grid from `path` with the legacy `f64` parser, returning whether the header
/// declared a nodata value.
pub(crate) fn read_with_nodata(path: &str) -> RasterResult<(Raster, bool)> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(128 * 1024, file);
    parse_with_nodata(reader, path)
}

/// Parse an Esri ASCII grid from any `BufRead`, returning whether the header declared a nodata
/// value.
pub(crate) fn parse_with_nodata<R: BufRead>(reader: R, source: &str) -> RasterResult<(Raster, bool)> {
    let mut cols: Option<usize> = None;
    let mut rows: Option<usize> = None;
    let mut xll: Option<f64> = None;
    let mut yll: Option<f64> = None;
    let mut xll_is_corner = true;
    let mut yll_is_corner = true;
    let mut cell_size: Option<f64> = None;
    let mut dx: Option<f64> = None;
    let mut dy: Option<f64> = None;
    let mut nodata: f64 = -9999.0;
    let mut has_nodata = false;
    let mut data: Vec<f64> = Vec::new();

    let mut lines = reader.lines();

    loop {
        let raw = match lines.next() {
            Some(Ok(l)) => l,
            Some(Err(e)) => return Err(e.into()),
            None => break,
        };
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if is_data_line(line) {
            parse_data_line(line, &mut data)?;
            break;
        }
        if let Some((key, val)) = parse_key_value(line) {
            match key.as_str() {
                "ncols" => cols = Some(parse_usize(&key, &val)?),
                "nrows" => rows = Some(parse_usize(&key, &val)?),
                "xllcorner" => {
                    xll = Some(parse_f64(&key, &val)?);
                    xll_is_corner = true;
                }
                "xllcenter" => {
                    xll = Some(parse_f64(&key, &val)?);
                    xll_is_corner = false;
                }
                "yllcorner" => {
                    yll = Some(parse_f64(&key, &val)?);
                    yll_is_corner = true;
                }
                "yllcenter" => {
                    yll = Some(parse_f64(&key, &val)?);
                    yll_is_corner = false;
                }
                "cellsize" => cell_size = Some(parse_f64(&key, &val)?),
                "dx" => dx = Some(parse_f64(&key, &val)?),
                "dy" => dy = Some(parse_f64(&key, &val)?),
                "nodata_value" | "nodata" => {
                    nodata = parse_f64(&key, &val)?;
                    has_nodata = true;
                }
                _ => {}
            }
        }
    }

    let cols = cols.ok_or_else(|| RasterError::MissingField("ncols".into()))?;
    let rows = rows.ok_or_else(|| RasterError::MissingField("nrows".into()))?;
    let (cs_x, cs_y) = match cell_size {
        Some(cs) => (cs, cs),
        None => (
            dx.ok_or_else(|| RasterError::MissingField("cellsize".into()))?,
            dy.ok_or_else(|| RasterError::MissingField("cellsize".into()))?,
        ),
    };
    let xll = xll.ok_or_else(|| RasterError::MissingField("xllcorner/xllcenter".into()))?;
    let yll = yll.ok_or_else(|| RasterError::MissingField("yllcorner/yllcenter".into()))?;

    let x_min = if xll_is_corner { xll } else { xll - cs_x * 0.5 };
    let y_min = if yll_is_corner { yll } else { yll - cs_y * 0.5 };

    if cols == 0 || rows == 0 {
        return Err(RasterError::InvalidDimensions { cols, rows });
    }

    let expected = cols.checked_mul(rows).ok_or_else(|| RasterError::CorruptData("rows*cols overflow".into()))?;
    data.reserve(expected.saturating_sub(data.len()));

    for line_result in lines {
        let line = line_result?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        parse_data_line(line, &mut data)?;
        if data.len() >= expected {
            break;
        }
    }

    if data.len() < expected {
        return Err(RasterError::CorruptData(format!("expected {expected} values, got {}", data.len())));
    }
    data.truncate(expected);

    let prj_text = read_prj_sidecar(source);
    let mut metadata = Vec::new();
    let crs = if let Some(ref text) = prj_text {
        metadata.push(("esri_ascii_prj_text".to_string(), text.clone()));
        if wkt_like(text) { CrsInfo::from_wkt(text.clone()) } else { CrsInfo::default() }
    } else {
        CrsInfo::default()
    };

    let cfg = RasterConfig {
        cols,
        rows,
        x_min,
        y_min,
        cell_size: cs_x,
        cell_size_y: Some(cs_y),
        nodata,
        data_type: DataType::F64,
        crs,
        metadata,
        ..Default::default()
    };
    Ok((Raster::from_data(cfg, data)?, has_nodata))
}

#[cfg(test)]
pub(crate) fn parse<R: BufRead>(reader: R, source: &str) -> RasterResult<Raster> {
    parse_with_nodata(reader, source).map(|(r, _)| r)
}

/// Write an Esri ASCII grid to any `Write`, with a `NODATA_value` line when `nodata` is given.
pub(crate) fn write_to<W: Write>(w: &mut W, raster: &Raster, nodata: Option<f64>) -> RasterResult<()> {
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("Esri ASCII Grid writer currently supports single-band rasters only".into()));
    }
    writeln!(w, "ncols         {}", raster.cols)?;
    writeln!(w, "nrows         {}", raster.rows)?;
    writeln!(w, "xllcorner     {}", super::common::format_value(raster.x_min, DataType::F64))?;
    writeln!(w, "yllcorner     {}", super::common::format_value(raster.y_min, DataType::F64))?;
    if (raster.cell_size_x - raster.cell_size_y).abs() <= 1e-10 * raster.cell_size_x.abs() {
        writeln!(w, "cellsize      {}", super::common::format_value(raster.cell_size_x, DataType::F64))?;
    } else {
        writeln!(w, "dx            {}", super::common::format_value(raster.cell_size_x, DataType::F64))?;
        writeln!(w, "dy            {}", super::common::format_value(raster.cell_size_y, DataType::F64))?;
    }
    if let Some(nodata) = nodata {
        writeln!(w, "NODATA_value  {}", super::common::format_nodata(nodata, raster.data_type))?;
    }

    for row in 0..raster.rows {
        let slice = raster.row_slice(0, row as isize);
        let mut first = true;
        for v in slice {
            if !first {
                write!(w, " ")?;
            }
            first = false;
            write!(w, "{}", super::common::format_value(v, raster.data_type))?;
        }
        writeln!(w)?;
    }
    Ok(())
}

/// Whether `line` is a row of cells, not of the header: it starts as a number does, or is all
/// numbers, the first `nan` or `inf`.
fn is_data_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))
        || (!line.is_empty() && line.split_ascii_whitespace().all(|token| token.parse::<f64>().is_ok()))
}

#[cfg(test)]
fn declares_nodata(grid: &[u8]) -> bool {
    let header = grid.lines().map_while(Result::ok).take_while(|line| !is_data_line(line));
    header.filter_map(|line| parse_key_value(&line)).any(|(key, _)| matches!(key.as_str(), "nodata_value" | "nodata"))
}

/// Parse a `usize` header field, attaching the field name on failure.
pub(crate) fn parse_usize(field: &str, val: &str) -> RasterResult<usize> {
    val.trim().parse::<usize>().map_err(|_| RasterError::ParseError {
        field: field.into(),
        value: val.into(),
        expected: "positive integer".into(),
    })
}

/// Parse an `f64` header field, attaching the field name on failure.
pub(crate) fn parse_f64(field: &str, val: &str) -> RasterResult<f64> {
    val.trim().parse::<f64>().map_err(|_| RasterError::ParseError {
        field: field.into(),
        value: val.into(),
        expected: "floating-point number".into(),
    })
}

fn parse_data_line(line: &str, buf: &mut Vec<f64>) -> RasterResult<()> {
    for token in line.split_ascii_whitespace() {
        let v: f64 = token.parse().map_err(|_| RasterError::CorruptData(format!("invalid data token: '{token}'")))?;
        buf.push(v);
    }
    Ok(())
}

/// Read up to `limit` bytes from a UTF-8 text sidecar, returning `None` if missing, empty,
/// non-UTF-8, or oversized.
pub(crate) fn read_bounded_text(path: &Path, limit: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
}

/// Read a `.prj` sidecar next to `source` with a bounded read.
pub(crate) fn read_prj_sidecar(source: &str) -> Option<String> {
    if source.trim().is_empty() {
        return None;
    }
    let prj_path = with_extension(source, "prj");
    read_bounded_text(Path::new(&prj_path), MAX_PRJ_BYTES)
}

/// Write a `.prj` sidecar next to `path`: `raster.crs.wkt`, or for a raster without a CRS the text of
/// the `.prj` it was read with, which the reader keeps in `metadata_key`, if that is not WKT. A WKT
/// text was the raster's CRS, which has been removed since.
pub(crate) fn write_prj_sidecar(raster: &Raster, path: &str, metadata_key: &str) -> RasterResult<()> {
    let crs = &raster.crs;
    let kept = || raster.metadata.iter().find(|(k, _)| k.eq_ignore_ascii_case(metadata_key)).map(|(_, v)| v.as_str());
    let prj_text = crs.wkt.as_deref().or_else(|| kept().filter(|text| crs.epsg.is_none() && crs.proj4.is_none() && !wkt_like(text)));

    if let Some(text) = prj_text {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let prj_path = with_extension(path, "prj");
            std::fs::write(prj_path, trimmed)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn a_prj_sidecar_is_the_crs_of_the_raster_not_the_text_it_was_read_with() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.map").to_string_lossy().into_owned();
        let cfg = RasterConfig { cols: 1, rows: 1, metadata: vec![("x_prj_text".into(), "Projection UTM".into())], ..Default::default() };
        let mut raster = Raster::from_data(cfg, vec![1.0]).unwrap();
        write_prj_sidecar(&raster, &path, "x_prj_text").unwrap();
        assert_eq!(read_prj_sidecar(&path).as_deref(), Some("Projection UTM"));
        raster.crs = CrsInfo::from_epsg(32614);
        write_prj_sidecar(&raster, &path, "x_prj_text").unwrap();
        assert_eq!(read_prj_sidecar(&path), raster.crs.wkt);
        // A CRS removed, or replaced by one without WKT, does not come back from the text.
        let path = dir.path().join("b.map").to_string_lossy().into_owned();
        raster.metadata[0].1 = raster.crs.wkt.take().unwrap();
        for (text, epsg) in [(raster.metadata[0].1.clone(), None), ("Projection UTM".into(), Some(4326))] {
            raster.metadata[0].1 = text;
            raster.crs = CrsInfo { epsg, ..Default::default() };
            write_prj_sidecar(&raster, &path, "x_prj_text").unwrap();
            assert_eq!(read_prj_sidecar(&path), None);
        }
    }

    #[test]
    fn non_square_cells_roundtrip_via_dx_dy() {
        let cfg = RasterConfig {
            cols: 2,
            rows: 2,
            x_min: 10.0,
            y_min: 20.0,
            cell_size: 2.0,
            cell_size_y: Some(5.0),
            nodata: -9999.0,
            data_type: DataType::F64,
            ..Default::default()
        };
        let r = Raster::from_data(cfg, vec![1e-9, 1.234_567_89, 3.0, 4.0]).unwrap();
        let mut buf = Vec::new();
        write_to(&mut buf, &r, Some(r.nodata)).unwrap();
        let text = std::str::from_utf8(&buf).unwrap();
        assert!(text.contains("dx") && text.contains("dy"), "{text}");
        let r2 = parse(Cursor::new(buf), "").unwrap();
        assert_eq!((r2.cell_size_x, r2.cell_size_y), (2.0, 5.0));
        assert_eq!(r2.get(0, 0, 0), 1e-9);
        assert_eq!(r2.get(0, 0, 1), 1.234_567_89);
    }

    #[test]
    fn a_grid_has_a_nodata_value_only_when_one_is_written() {
        let cfg = RasterConfig { cols: 2, rows: 1, cell_size: 1.0, nodata: -9999.0, data_type: DataType::F32, ..Default::default() };
        let r = Raster::from_data(cfg, vec![-9999.0, 1.5]).unwrap();
        for nodata in [None, Some(-9999.0)] {
            let mut buf = Vec::new();
            write_to(&mut buf, &r, nodata).unwrap();
            assert_eq!(declares_nodata(&buf), nodata.is_some());
            assert_eq!(String::from_utf8(buf).unwrap().contains("NODATA_value  -9999\n"), nodata.is_some());
        }
        assert!(declares_nodata(b"ncols 1\n\nNODATA = 0\n1\n"));
        assert!(!declares_nodata(b"ncols 1\n  -1\nnodata 0\n"));
    }

    #[test]
    fn a_grid_may_start_with_a_cell_that_is_not_finite() {
        for (first, cell) in [("nan", f64::NAN), ("NaN", f64::NAN), ("inf", f64::INFINITY), ("-inf", f64::NEG_INFINITY)] {
            let asc = format!("ncols 2\nnrows 1\nxllcorner 0\nyllcorner 0\ncellsize 1\n{first} 1.5\n");
            let r = parse(Cursor::new(asc.as_bytes()), "").unwrap();
            assert_eq!((r.get(0, 0, 0).total_cmp(&cell), r.get(0, 0, 1)), (std::cmp::Ordering::Equal, 1.5), "{first}");
            assert!(!declares_nodata(asc.as_bytes()));
        }
    }

    #[test]
    fn parses_first_data_row_starting_with_leading_dot() {
        let asc = "ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n.5 1.5\n2.5 3.5\n";
        let r = parse(Cursor::new(asc.as_bytes()), "").unwrap();
        assert_eq!((r.get(0, 0, 0), r.get(0, 0, 1), r.get(0, 1, 0), r.get(0, 1, 1)), (0.5, 1.5, 2.5, 3.5));
    }
}
