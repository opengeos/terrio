// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! What a STAC Item says of a point cloud: the pointcloud 2.0 extension's fields, the CRS and
//! bounds, and the time of its points.

use super::info::{DetailedDimensionStatistics, DetailedPointStatistics, class_name, detailed_statistics};
use super::stac_fields::{las_crs, schemas};
use super::{PointCloudReader, names};
use crate::drivers::vector::datetime::parse_date;
use crate::stac_item::{Described, ItemStatistics, StacItemOptions, crs_properties, times};
use crate::{Error, Result};
use serde_json::{Map, Value, json};

/// The Unix time of the GPS epoch, 1980-01-06.
const GPS_EPOCH: f64 = 315_964_800.0;

/// The dates from which GPS time was a second further ahead of UTC.
const LEAP_SECONDS: [&str; 18] = [
    "1981-07-01",
    "1982-07-01",
    "1983-07-01",
    "1985-07-01",
    "1988-01-01",
    "1990-01-01",
    "1991-01-01",
    "1992-07-01",
    "1993-07-01",
    "1994-07-01",
    "1996-01-01",
    "1997-07-01",
    "1999-01-01",
    "2006-01-01",
    "2009-01-01",
    "2012-07-01",
    "2015-07-01",
    "2017-01-01",
];

/// Describes an open point cloud from its header, and from its points for the statistics of the
/// pointcloud extension.
pub(crate) fn describe(reader: &mut PointCloudReader, options: &StacItemOptions) -> Result<Described> {
    let statistics = match options.statistics {
        ItemStatistics::Sample => {
            return Err(Error::Unsupported("the statistics of a point cloud are not sampled: exact or none".into()));
        }
        ItemStatistics::None if options.classification => {
            return Err(Error::InvalidArgument("the points of each class are counted from every point: leave out stats none".into()));
        }
        ItemStatistics::Exact if options.reads_points() => Some(detailed_statistics(reader)?),
        ItemStatistics::Exact | ItemStatistics::None => None,
    };
    let mut properties = times(options, "point cloud", || {
        gps_times(reader, statistics.as_ref()).map(|(start, end)| (start, Some(end))).or_else(|| creation_time(reader).map(|t| (t, None)))
    })?;

    let schemas = schemas(reader);
    let header = reader.header();
    properties.insert("pc:count".into(), json!(header.point_count));
    properties.insert("pc:type".into(), json!("lidar"));
    if let Some(s) = &statistics {
        let list = statistics_of(s, &schemas, header.point_count);
        if !list.is_empty() {
            properties.insert("pc:statistics".into(), json!(list));
        }
        let classes = classes_of(&s.classification_counts);
        if !classes.is_empty() {
            properties.insert("classification:classes".into(), json!(classes));
        }
    }
    if !schemas.is_empty() {
        properties.insert("pc:schemas".into(), json!(schemas));
    }
    // With and without the vertical CRS that the file declares.
    let (full, crs) = match &options.assign_srs {
        Some(crs) => (crs.clone(), crs.clone()),
        None => {
            let crs = las_crs(reader);
            (crs.with_vertical(&crs.horizontal), crs.horizontal)
        }
    };
    crs_properties(&mut properties, &full);
    let ([x0, y0, z0], [x1, y1, z1]) = (header.min, header.max);
    let bounded = header.point_count > 0 && [x0, y0, z0, x1, y1, z1].iter().all(|v| v.is_finite()) && x0 <= x1 && y0 <= y1 && z0 <= z1;
    if bounded {
        properties.insert("proj:bbox".into(), json!([x0, y0, z0, x1, y1, z1]));
    }
    let media_type = match reader.format_name() {
        "COPC" => Some("application/vnd.laszip+copc"),
        "LAZ" => Some("application/vnd.laszip"),
        "LAS" => Some("application/vnd.las"),
        "EPT" => Some("application/json"),
        _ => None,
    };
    Ok(Described {
        properties,
        bands: None,
        media_type,
        // The horizontal bounds, as a grid of one cell.
        grid: (bounded && !crs.is_geocentric()).then_some(([x0, x1 - x0, 0.0, y1, 0.0, y0 - y1], [1, 1])),
        crs,
    })
}

/// `classification:classes`: the points of each class, and their share of all in percent.
fn classes_of(counts: &[(u8, u64)]) -> Vec<Value> {
    let total: u64 = counts.iter().map(|(_, n)| n).sum();
    let entry = |&(class, count): &(u8, u64)| {
        let name = match class_name(class) {
            "user defined" => format!("class_{class}"),
            name => name.replace(' ', "_"),
        };
        json!({ "value": class, "name": name, "count": count, "percentage": count as f64 / total as f64 * 100.0 })
    };
    counts.iter().map(entry).collect()
}

/// `pc:statistics`: the dimensions' statistics, under the names and in the order of `schemas`. The
/// overlap flag, which `schemas` lists for point formats without one too, is 0 there, as in PDAL.
fn statistics_of(statistics: &DetailedPointStatistics, schemas: &[Value], points: u64) -> Vec<Value> {
    let mut out = Vec::new();
    for (position, schema) in schemas.iter().enumerate() {
        let Some(name) = schema["name"].as_str() else { continue };
        let same = |ours: &str| {
            ours == name
                || names::from_pdal(name) == ours
                || names::pdal_standard_ignore_case(ours) == Some(name)
                || (name == "ScanAngleRank" && ours == "scan_angle")
        };
        let found = statistics.dimensions.iter().find(|d| same(&d.name)).cloned();
        let unset = || DetailedDimensionStatistics { name: name.into(), min: 0.0, max: 0.0, mean: 0.0, count: points, variance: 0.0 };
        // Point formats 6 to 10 store the angle in steps of 0.006 degrees.
        let found = found.map(|d| if d.name == "scan_angle" { scaled(d, 0.006) } else { d });
        let Some(d) = found.or_else(|| (name == "Overlap" && points > 0).then(unset)) else { continue };
        let mut entry = Map::new();
        entry.insert("name".into(), json!(name));
        entry.insert("position".into(), json!(position));
        entry.insert("count".into(), json!(d.count));
        let numbers =
            [("minimum", d.min), ("maximum", d.max), ("average", d.mean), ("stddev", d.variance.sqrt()), ("variance", d.variance)];
        for (key, value) in numbers {
            if value.is_finite() {
                entry.insert(key.into(), json!(value));
            }
        }
        out.push(Value::Object(entry));
    }
    out
}

/// The statistics of the values multiplied by a positive `factor`.
fn scaled(d: DetailedDimensionStatistics, factor: f64) -> DetailedDimensionStatistics {
    DetailedDimensionStatistics {
        min: d.min * factor,
        max: d.max * factor,
        mean: d.mean * factor,
        variance: d.variance * factor * factor,
        ..d
    }
}

/// The times of the first and last points, in milliseconds since the Unix epoch, when they are
/// known without reading the points (COPC) or from `statistics`, and are dates: adjusted standard
/// GPS time, not seconds of a week.
fn gps_times(reader: &PointCloudReader, statistics: Option<&DetailedPointStatistics>) -> Option<(i64, i64)> {
    if !reader.header().adjusted_gps_time() {
        return None;
    }
    let read = statistics.and_then(|s| s.dimensions.iter().find(|d| d.name == "gps_time")).map(|d| (d.min, d.max));
    let (start, end) = read.or_else(|| reader.copc_info().map(|c| (c.gpstime_minimum, c.gpstime_maximum)))?;
    gps_range(start, end)
}

fn gps_range(start: f64, end: f64) -> Option<(i64, i64)> {
    const WEEK: f64 = 604_800.0;
    // From the GPS epoch, and before 2100. Files of week seconds that claim to hold dates, and
    // unset times, would all be of the week of 2011-09-14.
    let dates = start >= -1e9 && start <= end && end < 2.8e9 && !(start >= 0.0 && end <= WEEK);
    dates.then(|| ((unix_time(start) * 1000.0).floor() as i64, (unix_time(end) * 1000.0).ceil() as i64))
}

/// The Unix time of an adjusted standard GPS time (GPS seconds less 10^9).
fn unix_time(adjusted: f64) -> f64 {
    let gps = adjusted + 1e9 + GPS_EPOCH;
    let leaps = LEAP_SECONDS.iter().filter_map(|d| parse_date(d)).enumerate();
    // The n-th leap second came when GPS time was n seconds ahead.
    gps - leaps.filter(|(n, day)| gps - (*n as f64 + 1.0) >= f64::from(*day) * 86_400.0).count() as f64
}

/// The header's creation date, in milliseconds since the Unix epoch.
fn creation_time(reader: &PointCloudReader) -> Option<i64> {
    let h = reader.header();
    if h.creation_year == 0 || !(1..=366).contains(&h.creation_day) {
        return None;
    }
    let first = parse_date(&format!("{:04}-01-01", h.creation_year))?;
    Some((i64::from(first) + i64::from(h.creation_day) - 1) * 86_400_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::vector::datetime::format_datetime;

    #[test]
    fn adjusted_gps_times_are_utc() {
        let utc = |t: f64| format_datetime((unix_time(t) * 1000.0).round() as i64, true);
        assert_eq!(utc(-1e9), "1980-01-06T00:00:00Z");
        // GPS second 1e9 was 2011-09-14T01:46:40 GPS time, 15 seconds ahead of UTC.
        assert_eq!(utc(0.0), "2011-09-14T01:46:25Z");
        // GPS week 1930 began on 2017-01-01, 18 seconds ahead of UTC.
        assert_eq!(utc(1930.0 * 604_800.0 - 1e9 + 18.0), "2017-01-01T00:00:00Z");
        assert_eq!(utc(1930.0 * 604_800.0 - 1e9 + 16.0), "2016-12-31T23:59:59Z");
    }

    #[test]
    fn week_seconds_and_unset_times_are_not_dates() {
        assert_eq!(gps_range(0.0, 0.0), None);
        assert_eq!(gps_range(1000.0, 500_000.0), None);
        assert_eq!(gps_range(f64::INFINITY, f64::NEG_INFINITY), None);
        assert_eq!(gps_range(f64::NAN, 3e8), None);
        assert!(gps_range(3e8, 3e8 + 60.0).is_some());
    }
}
