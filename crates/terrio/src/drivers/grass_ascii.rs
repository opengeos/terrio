// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/formats/grass_ascii.rs.

//! GRASS ASCII raster format reader and writer.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};

use super::esri_ascii_legacy::{parse_f64, parse_usize, read_prj_sidecar, wkt_like, write_prj_sidecar};
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig, RasterError, RasterResult};

/// Read a GRASS ASCII raster from `path`, returning whether the header declared a `null:` line.
pub(crate) fn read_with_nodata(path: &str) -> RasterResult<(Raster, bool)> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(128 * 1024, file);
    parse_with_source(reader, path)
}

fn parse_with_source<R: BufRead>(reader: R, source: &str) -> RasterResult<(Raster, bool)> {
    let mut rows: Option<usize> = None;
    let mut cols: Option<usize> = None;
    let mut north: Option<f64> = None;
    let mut south: Option<f64> = None;
    let mut east: Option<f64> = None;
    let mut west: Option<f64> = None;
    let mut cellsize: Option<f64> = None;
    let mut nodata = -9999.0f64;
    let mut has_nodata = false;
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
                        has_nodata = true;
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

    let x_res = cellsize.unwrap_or((east - west) / cols as f64);
    let y_res = cellsize.unwrap_or((north - south) / rows as f64);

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
    Ok((Raster::from_data(cfg, data)?, has_nodata))
}

/// Write a GRASS ASCII raster to `path`, with a `null:` line when `nodata` is given.
pub(crate) fn write(raster: &Raster, nodata: Option<f64>, path: &str) -> RasterResult<()> {
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("GRASS ASCII writer currently supports single-band rasters only".into()));
    }
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    write_to(&mut writer, raster, nodata)?;
    writer.flush()?;
    write_prj_sidecar(raster, path, "grass_ascii_prj_text")
}

/// Write GRASS ASCII raster text to any writer.
fn write_to<W: Write>(w: &mut W, raster: &Raster, nodata: Option<f64>) -> RasterResult<()> {
    if raster.bands != 1 {
        return Err(RasterError::UnsupportedDataType("GRASS ASCII writer currently supports single-band rasters only".into()));
    }

    writeln!(w, "north: {}", super::common::format_value(raster.y_max(), DataType::F64))?;
    writeln!(w, "south: {}", super::common::format_value(raster.y_min, DataType::F64))?;
    writeln!(w, "east: {}", super::common::format_value(raster.x_max(), DataType::F64))?;
    writeln!(w, "west: {}", super::common::format_value(raster.x_min, DataType::F64))?;
    writeln!(w, "rows: {}", raster.rows)?;
    writeln!(w, "cols: {}", raster.cols)?;
    if let Some(nodata) = nodata {
        writeln!(w, "null: {}", super::common::format_nodata(nodata, raster.data_type))?;
    }

    let typ = match raster.data_type {
        DataType::F64 => "double",
        DataType::F32 => "float",
        _ => "int",
    };
    writeln!(w, "type: {typ}")?;

    for row in 0..raster.rows {
        let slice = raster.row_slice(0, row as isize);
        let mut first = true;
        for v in slice {
            if !first {
                write!(w, " ")?;
            }
            first = false;
            if matches!(raster.data_type, DataType::F32 | DataType::F64) {
                write!(w, "{}", super::common::format_value(v, raster.data_type))?;
            } else {
                write!(w, "{}", v.round() as i64)?;
            }
        }
        writeln!(w)?;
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
        let (r, has_nodata) = parse_with_source(BufReader::new(Cursor::new(SAMPLE)), "").unwrap();
        assert!(has_nodata);
        assert_eq!((r.cols, r.rows), (4, 3));
        assert_eq!((r.x_min, r.y_min), (5.0, 10.0));
        assert!((r.cell_size_x - 5.0).abs() < 1e-10);
        assert!((r.cell_size_y - 10.0).abs() < 1e-10);
        assert_eq!(r.get(0, 0, 0), 1.0);
        assert!(r.is_nodata(r.get(0, 1, 1)));

        let mut out = Vec::new();
        write_to(&mut out, &r, Some(r.nodata)).unwrap();
        let (r2, has_nodata2) = parse_with_source(BufReader::new(Cursor::new(&out)), "").unwrap();
        assert!(has_nodata2);
        assert_eq!((r2.cols, r2.rows), (r.cols, r.rows));
        assert_eq!(r2.get(0, 2, 3), 12.0);
        assert!(r2.is_nodata(r2.get(0, 1, 1)));
    }

    #[test]
    fn multiband_write_fails_without_creating_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.txt");
        let r = Raster::new(RasterConfig { cols: 2, rows: 2, bands: 2, data_type: DataType::F32, ..Default::default() });
        assert!(matches!(write(&r, Some(r.nodata), path.to_str().unwrap()), Err(RasterError::UnsupportedDataType(_))));
        assert!(!path.exists());
    }
}
