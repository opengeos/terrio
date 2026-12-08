// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/grass_ascii.rs.

//! GRASS ASCII raster format reader and writer.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};

use super::esri_ascii_legacy::{format_float, with_extension, wkt_like};
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError, RasterResult};

/// Read a GRASS ASCII raster from `path`.
pub(crate) fn read(path: &str) -> RasterResult<Raster> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(128 * 1024, file);
    parse_with_source(reader, path)
}

fn parse_with_source<R: BufRead>(reader: R, source: &str) -> RasterResult<Raster> {
    let mut rows: Option<usize> = None;
    let mut cols: Option<usize> = None;
    let mut north: Option<f64> = None;
    let mut south: Option<f64> = None;
    let mut east: Option<f64> = None;
    let mut west: Option<f64> = None;
    let mut cellsize: Option<f64> = None;
    let mut nodata = -9999.0f64;
    let mut nodata_token: Option<String> = None;
    let mut data_type = DataType::F64;

    let mut data: Vec<f64> = Vec::new();
    let mut in_data = false;

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if !in_data {
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "rows" => rows = Some(parse_usize("rows", val)?),
                    "cols" => cols = Some(parse_usize("cols", val)?),
                    "north" => north = Some(parse_f64("north", val)?),
                    "south" => south = Some(parse_f64("south", val)?),
                    "east" => east = Some(parse_f64("east", val)?),
                    "west" => west = Some(parse_f64("west", val)?),
                    "cellsize" => cellsize = Some(parse_f64("cellsize", val)?),
                    "null" => {
                        if let Ok(v) = val.parse::<f64>() {
                            nodata = v;
                            nodata_token = None;
                        } else {
                            nodata_token = Some(val.to_string());
                        }
                    }
                    "type" => {
                        let t = val.to_ascii_lowercase();
                        data_type = if t.contains("double") {
                            DataType::F64
                        } else if t.contains("float") {
                            DataType::F32
                        } else {
                            DataType::I32
                        };
                    }
                    _ => {}
                }
                continue;
            }
            in_data = true;
        }

        for token in trimmed.split_ascii_whitespace() {
            if let Some(null_tok) = &nodata_token
                && token == null_tok
            {
                data.push(nodata);
                continue;
            }
            let v: f64 = token.parse().map_err(|_| RasterError::CorruptData(format!("invalid data token in GRASS ASCII: '{token}'")))?;
            data.push(v);
        }
    }

    let rows = rows.ok_or_else(|| RasterError::MissingField("rows".into()))?;
    let cols = cols.ok_or_else(|| RasterError::MissingField("cols".into()))?;
    let north = north.ok_or_else(|| RasterError::MissingField("north".into()))?;
    let south = south.ok_or_else(|| RasterError::MissingField("south".into()))?;
    let east = east.ok_or_else(|| RasterError::MissingField("east".into()))?;
    let west = west.ok_or_else(|| RasterError::MissingField("west".into()))?;

    if rows == 0 || cols == 0 {
        return Err(RasterError::InvalidDimensions { cols, rows });
    }

    let expected = rows.checked_mul(cols).ok_or_else(|| RasterError::CorruptData("rows*cols overflow".into()))?;
    if data.len() < expected {
        return Err(RasterError::CorruptData(format!("expected {expected} values, got {}", data.len())));
    }
    data.truncate(expected);

    let x_res = cellsize.unwrap_or_else(|| (east - west) / cols as f64);
    let y_res = cellsize.unwrap_or_else(|| (north - south) / rows as f64);

    let prj_text = read_prj_sidecar(source);
    let mut metadata = Vec::new();
    let crs = if let Some(ref text) = prj_text {
        metadata.push(("grass_ascii_prj_text".to_string(), text.clone()));
        if wkt_like(text) { CrsInfo::from_wkt(text.clone()) } else { CrsInfo::default() }
    } else {
        CrsInfo::default()
    };

    let cfg = RasterConfig {
        cols,
        rows,
        x_min: west,
        y_min: south,
        cell_size: x_res,
        cell_size_y: Some(y_res),
        nodata,
        data_type,
        crs,
        metadata,
        ..Default::default()
    };
    Raster::from_data(cfg, data)
}

/// Write a GRASS ASCII raster to `path`.
pub(crate) fn write(raster: &Raster, path: &str) -> RasterResult<()> {
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    write_to(&mut writer, raster)?;
    write_prj_sidecar(raster, path)
}

/// Write GRASS ASCII raster text to any writer.
fn write_to<W: Write>(w: &mut W, raster: &Raster) -> RasterResult<()> {
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("GRASS ASCII writer currently supports single-band rasters only".into()));
    }

    writeln!(w, "north: {}", format_float(raster.y_max(), 10))?;
    writeln!(w, "south: {}", format_float(raster.y_min, 10))?;
    writeln!(w, "east: {}", format_float(raster.x_max(), 10))?;
    writeln!(w, "west: {}", format_float(raster.x_min, 10))?;
    writeln!(w, "rows: {}", raster.rows)?;
    writeln!(w, "cols: {}", raster.cols)?;
    writeln!(w, "null: {}", format_float(raster.nodata, 10))?;

    let typ = match raster.data_type {
        DataType::F64 => "double",
        DataType::F32 => "float",
        _ => "int",
    };
    writeln!(w, "type: {typ}")?;

    let decimals = match raster.data_type {
        DataType::F32 | DataType::F64 => 6,
        _ => 0,
    };

    for row in 0..raster.rows {
        let slice = raster.row_slice(0, row as isize);
        let mut first = true;
        for v in slice {
            if !first {
                write!(w, " ")?;
            }
            first = false;
            write!(w, "{}", format_float(v, decimals))?;
        }
        writeln!(w)?;
    }
    Ok(())
}

fn parse_usize(field: &str, val: &str) -> RasterResult<usize> {
    val.trim().parse::<usize>().map_err(|_| RasterError::ParseError {
        field: field.into(),
        value: val.into(),
        expected: "positive integer".into(),
    })
}

fn parse_f64(field: &str, val: &str) -> RasterResult<f64> {
    val.trim().parse::<f64>().map_err(|_| RasterError::ParseError {
        field: field.into(),
        value: val.into(),
        expected: "floating-point number".into(),
    })
}

fn read_prj_sidecar(source: &str) -> Option<String> {
    if source.trim().is_empty() {
        return None;
    }
    let prj_path = with_extension(source, "prj");
    std::fs::read_to_string(prj_path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn write_prj_sidecar(raster: &Raster, path: &str) -> RasterResult<()> {
    let prj_text = raster
        .metadata
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("grass_ascii_prj_text"))
        .map(|(_, v)| v.as_str())
        .or(raster.crs.wkt.as_deref());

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

    const SAMPLE: &str = "\
north: 40
south: 10
east: 25
west: 5
rows: 3
cols: 4
null: -9999
type: float
1 2 3 4
5 -9999 7 8
9 10 11 12
";

    #[test]
    fn parse_and_roundtrip_grass_ascii() {
        let r = parse_with_source(BufReader::new(Cursor::new(SAMPLE)), "").unwrap();
        assert_eq!((r.cols, r.rows), (4, 3));
        assert_eq!((r.x_min, r.y_min), (5.0, 10.0));
        assert!((r.cell_size_x - 5.0).abs() < 1e-10);
        assert!((r.cell_size_y - 10.0).abs() < 1e-10);
        assert_eq!(r.get(0, 0, 0), 1.0);
        assert!(r.is_nodata(r.get(0, 1, 1)));

        let mut out = Vec::new();
        write_to(&mut out, &r).unwrap();
        let r2 = parse_with_source(BufReader::new(Cursor::new(&out)), "").unwrap();
        assert_eq!((r2.cols, r2.rows), (r.cols, r.rows));
        assert_eq!(r2.get(0, 2, 3), 12.0);
        assert!(r2.is_nodata(r2.get(0, 1, 1)));
    }
}
