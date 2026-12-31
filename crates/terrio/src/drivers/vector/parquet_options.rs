//! The options of the GeoParquet writer, whatever a build includes.

use crate::ops::vector_schema::OgrType;
use crate::{Error, Result};
use std::collections::BTreeMap;

/// The compression of the column chunks of a written GeoParquet file (GDAL's `COMPRESSION`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ParquetCompression {
    /// `NONE` (or `UNCOMPRESSED`).
    None,
    /// `SNAPPY`.
    #[default]
    Snappy,
    /// `GZIP`.
    Gzip,
    /// `BROTLI`.
    Brotli,
    /// `ZSTD`: with the zstd C library in builds with the `libzstd` feature, else with `zrip`
    /// (pure Rust), which writes levels -7 to 4 (0 at zstd's default, 3): a level outside them is
    /// written at the nearest.
    Zstd,
    /// `LZ4_RAW`.
    Lz4Raw,
    /// `LZ4_HADOOP`.
    Lz4Hadoop,
}

/// The encoding of the geometry column of a written GeoParquet file (GDAL's `GEOMETRY_ENCODING`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ParquetGeometryEncoding {
    /// `WKB`: well-known binary, any geometry types.
    #[default]
    Wkb,
    /// `GEOARROW` (`GEOARROW_STRUCT`): the GeoArrow native encoding of GeoParquet 1.1, with the
    /// coordinates in a struct. The features must share one geometry type (a type and its
    /// multi-part form count as the multi-part form), as GDAL needs a declared one.
    GeoArrow,
    /// `GEOARROW_INTERLEAVED`: GeoArrow native geometries with the coordinates of a vertex
    /// together in a fixed-size list (`geoarrow.point` and the like in the `geo` metadata), as
    /// GDAL writes them, though it recommends `GEOARROW`. The same restrictions as `GEOARROW`.
    GeoArrowInterleaved,
}

/// The version of the GeoParquet specification a file is written to (`GEOPARQUET_VERSION`, as GDAL
/// 3.14 names it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GeoParquetVersion {
    /// `1.1` (default, and `AUTO`).
    #[default]
    V1_1,
    /// `2.0`: WKB geometries in a column of the Parquet `Geometry` logical type, whose per-row-group
    /// geospatial statistics take the place of the covering bounding-box column, which is written
    /// only when `WRITE_COVERING_BBOX=YES`.
    V2_0,
}

/// Whether the geometry column uses the Parquet `Geometry` logical type and per-row-group
/// geospatial statistics (GDAL's `USE_PARQUET_GEO_TYPES`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ParquetGeoTypes {
    /// `AUTO`: as `YES` for GeoParquet 2.0, as `NO` for 1.1 (default).
    #[default]
    Auto,
    /// `NO`: plain `BYTE_ARRAY` geometry column with GeoParquet `geo` metadata, which GeoParquet 2.0
    /// does not allow.
    No,
    /// `YES`: Parquet `Geometry` logical type with per-row-group geospatial statistics, alongside
    /// the GeoParquet `geo` metadata.
    Yes,
    /// `ONLY`: Parquet `Geometry` logical type with per-row-group geospatial statistics, and no
    /// GeoParquet `geo` metadata; leaves out the covering bounding-box column when
    /// `WRITE_COVERING_BBOX` is `AUTO` (default).
    Only,
}

/// Options for writing GeoParquet files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParquetOptions {
    /// The compression of the column chunks (`COMPRESSION`). Snappy by default, as GDAL.
    pub compression: ParquetCompression,
    /// The compression level (`COMPRESSION_LEVEL`) of GZIP (1 to 9), BROTLI (0 to 11) or ZSTD
    /// (-131072 to 22). By default GDAL's: 9, 8 and 9.
    pub compression_level: Option<i32>,
    /// The most rows of a row group (`ROW_GROUP_SIZE`): 65,536 by default, as GDAL.
    pub row_group_size: usize,
    /// The encoding of the geometry column (`GEOMETRY_ENCODING`): WKB by default, as GDAL.
    pub geometry_encoding: ParquetGeometryEncoding,
    /// Whether the features are written in the order of the Hilbert code of the centres of their
    /// bounding boxes (`SORT_BY_BBOX=YES`), so that a row group covers a compact area and a
    /// bounding-box read skips the others. The whole layer is held in memory to be sorted (a
    /// streamed conversion is refused with [`Error::ResourceLimit`] once the features would take
    /// more than half the memory the process can use). Features with no bounding box go last. Off by
    /// default, as GDAL.
    pub sort_by_bbox: bool,
    /// The name of the geometry column, also the `primary_column` of the `geo` metadata
    /// (`GEOMETRY_NAME`): `geometry` by default, as GDAL.
    pub geometry_name: String,
    /// Whether the covering bounding-box column and its `geo` metadata are written
    /// (`WRITE_COVERING_BBOX`): `None` (`AUTO`, default) writes it except with
    /// [`ParquetGeoTypes::Only`] or GeoParquet 2.0, `Some(true)` (`YES`) always writes it, and `Some(false)` (`NO`)
    /// omits it. Without a covering column or native geospatial statistics, a bounding-box read
    /// still returns the same features but cannot skip row groups.
    pub write_covering_bbox: Option<bool>,
    /// The name of the covering column (`COVERING_BBOX_NAME`): `<geometry name>_bbox` when `None`,
    /// as GDAL. Ignored when [`writes_covering_bbox`](Self::writes_covering_bbox) is `false`.
    pub covering_bbox_name: Option<String>,
    /// Whether the geometry column is annotated with the Parquet `Geometry` logical type and
    /// per-row-group geospatial statistics (`USE_PARQUET_GEO_TYPES`): [`ParquetGeoTypes::Auto`] by
    /// default, as GDAL 3.13.3.
    pub use_parquet_geo_types: ParquetGeoTypes,
    /// The version of the GeoParquet specification (`GEOPARQUET_VERSION`): 1.1 by default.
    pub geoparquet_version: GeoParquetVersion,
    /// The fields of JSON text written as Parquet list columns, by name, with their list type: as
    /// [`crate::VectorDataset::list_types`] gives them for a layer read from a file. Their values
    /// must be null or JSON arrays of that type. [`crate::stream::convert`] fills an empty map from
    /// its source. The others are written as text. Other formats leave them out.
    pub list_types: BTreeMap<String, OgrType>,
}

impl Default for ParquetOptions {
    fn default() -> Self {
        Self {
            compression: ParquetCompression::default(),
            compression_level: None,
            row_group_size: 65_536,
            geometry_encoding: ParquetGeometryEncoding::default(),
            sort_by_bbox: false,
            geometry_name: "geometry".into(),
            write_covering_bbox: None,
            covering_bbox_name: None,
            use_parquet_geo_types: ParquetGeoTypes::default(),
            geoparquet_version: GeoParquetVersion::default(),
            list_types: BTreeMap::new(),
        }
    }
}

impl ParquetOptions {
    /// Sets a layer creation option, as GDAL names it. Returns `false` for other names.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a value the option refuses. Where GDAL warns and goes on
    /// with its default (a `ROW_GROUP_SIZE` that is not a positive integer, a `COMPRESSION_LEVEL`
    /// out of range) terrio refuses, as it does the names GDAL refuses (an unknown `COMPRESSION`
    /// or `GEOMETRY_ENCODING` and a `COMPRESSION_LEVEL` for a codec with no levels).
    /// An empty `GEOMETRY_NAME` and a `WRITE_COVERING_BBOX` other than `YES`/`NO` (or `TRUE`/`FALSE`,
    /// `ON`/`OFF`, `1`/`0`) are refused too; GDAL writes a column with no name and treats any other
    /// value as `YES`.
    /// [`Error::Unsupported`] for the `GEOMETRY_ENCODING` value GDAL has that terrio does not
    /// write: `WKT`.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        match key.to_ascii_uppercase().as_str() {
            "COMPRESSION" => {
                self.compression = match value.to_ascii_uppercase().as_str() {
                    "NONE" | "UNCOMPRESSED" => ParquetCompression::None,
                    "SNAPPY" => ParquetCompression::Snappy,
                    "GZIP" => ParquetCompression::Gzip,
                    "BROTLI" => ParquetCompression::Brotli,
                    "ZSTD" => ParquetCompression::Zstd,
                    "LZ4_RAW" => ParquetCompression::Lz4Raw,
                    "LZ4_HADOOP" => ParquetCompression::Lz4Hadoop,
                    _ => {
                        return Err(Error::InvalidArgument(format!(
                            "unknown Parquet COMPRESSION '{value}' (NONE, SNAPPY, GZIP, BROTLI, ZSTD, LZ4_RAW, LZ4_HADOOP)"
                        )));
                    }
                }
            }
            "COMPRESSION_LEVEL" => {
                self.compression_level = Some(
                    value
                        .trim()
                        .parse()
                        .map_err(|_| Error::InvalidArgument(format!("Parquet COMPRESSION_LEVEL '{value}' is not an integer")))?,
                )
            }
            "ROW_GROUP_SIZE" => {
                self.row_group_size = match value.trim().parse::<usize>() {
                    Ok(n) if n > 0 => n,
                    _ => return Err(Error::InvalidArgument(format!("Parquet ROW_GROUP_SIZE '{value}' is not a positive integer"))),
                }
            }
            "GEOMETRY_ENCODING" => {
                self.geometry_encoding = match value.to_ascii_uppercase().as_str() {
                    "WKB" => ParquetGeometryEncoding::Wkb,
                    "GEOARROW" | "GEOARROW_STRUCT" => ParquetGeometryEncoding::GeoArrow,
                    "GEOARROW_INTERLEAVED" => ParquetGeometryEncoding::GeoArrowInterleaved,
                    "WKT" => {
                        return Err(Error::Unsupported(format!(
                            "Parquet GEOMETRY_ENCODING={value} is not written (WKB, GEOARROW, GEOARROW_INTERLEAVED)"
                        )));
                    }
                    _ => {
                        return Err(Error::InvalidArgument(format!(
                            "unknown Parquet GEOMETRY_ENCODING '{value}' (WKB, GEOARROW, GEOARROW_INTERLEAVED)"
                        )));
                    }
                }
            }
            "SORT_BY_BBOX" => self.sort_by_bbox = crate::config::is_yes(value),
            "GEOMETRY_NAME" if value.is_empty() => return Err(Error::InvalidArgument("Parquet GEOMETRY_NAME is empty".into())),
            "GEOMETRY_NAME" => self.geometry_name = value.to_string(),
            "WRITE_COVERING_BBOX" => {
                self.write_covering_bbox = if value.eq_ignore_ascii_case("AUTO") {
                    None
                } else {
                    let flag = crate::config::parse_bool(value)
                        .ok_or_else(|| Error::InvalidArgument(format!("Parquet WRITE_COVERING_BBOX '{value}' is not YES, NO or AUTO")))?;
                    Some(flag)
                }
            }
            // An empty name is the default, as in GDAL.
            "COVERING_BBOX_NAME" => self.covering_bbox_name = Some(value.to_string()).filter(|n| !n.is_empty()),
            "USE_PARQUET_GEO_TYPES" => {
                self.use_parquet_geo_types = if value.eq_ignore_ascii_case("ONLY") {
                    ParquetGeoTypes::Only
                } else if value.eq_ignore_ascii_case("AUTO") {
                    ParquetGeoTypes::Auto
                } else {
                    match crate::config::parse_bool(value) {
                        Some(true) => ParquetGeoTypes::Yes,
                        Some(false) => ParquetGeoTypes::No,
                        None => {
                            return Err(Error::InvalidArgument(format!(
                                "unknown Parquet USE_PARQUET_GEO_TYPES '{value}' (AUTO, YES, NO, ONLY)"
                            )));
                        }
                    }
                }
            }
            "GEOPARQUET_VERSION" => {
                self.geoparquet_version = match value.to_ascii_uppercase().as_str() {
                    "1.1" | "AUTO" => GeoParquetVersion::V1_1,
                    "2.0" => GeoParquetVersion::V2_0,
                    _ => return Err(Error::InvalidArgument(format!("unknown Parquet GEOPARQUET_VERSION '{value}' (AUTO, 1.1, 2.0)"))),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// How the geometry column uses the Parquet `Geometry` logical type: `use_parquet_geo_types`, with
    /// `Auto` resolved by the GeoParquet version.
    pub fn geo_types(&self) -> ParquetGeoTypes {
        match (self.use_parquet_geo_types, self.geoparquet_version) {
            (ParquetGeoTypes::Auto, GeoParquetVersion::V1_1) => ParquetGeoTypes::No,
            (ParquetGeoTypes::Auto, GeoParquetVersion::V2_0) => ParquetGeoTypes::Yes,
            (chosen, _) => chosen,
        }
    }

    /// Whether the covering bounding-box column is written for these options.
    pub fn writes_covering_bbox(&self) -> bool {
        let native = self.geoparquet_version == GeoParquetVersion::V2_0 || self.geo_types() == ParquetGeoTypes::Only;
        self.write_covering_bbox.unwrap_or(!native)
    }

    /// The name of the covering column, or `None` when it is not written.
    pub(crate) fn covering_name(&self) -> Option<String> {
        self.writes_covering_bbox().then(|| self.covering_bbox_name.clone().unwrap_or_else(|| format!("{}_bbox", self.geometry_name)))
    }

    /// The level range of the codec, `(lowest, highest, default)`, or `None` when it has no levels.
    fn levels(&self) -> Option<(i32, i32, i32)> {
        match self.compression {
            ParquetCompression::Gzip => Some((1, 9, 9)),
            ParquetCompression::Brotli => Some((0, 11, 8)),
            ParquetCompression::Zstd => Some((-131072, 22, 9)),
            _ => None,
        }
    }

    /// Checks the options together, before a file is created: a row group of at least one row, a
    /// level only for a codec that has levels, within its range.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a row group of no rows or a level the codec does not take.
    pub fn check(&self) -> Result<()> {
        if self.row_group_size == 0 {
            return Err(Error::InvalidArgument("Parquet ROW_GROUP_SIZE must be a positive integer".into()));
        }
        if self.geoparquet_version == GeoParquetVersion::V2_0 {
            // The specification asks for both the logical type and the `geo` metadata.
            if self.geo_types() != ParquetGeoTypes::Yes {
                return Err(Error::InvalidArgument(
                    "Parquet GEOPARQUET_VERSION=2.0 goes with USE_PARQUET_GEO_TYPES=AUTO or YES only".into(),
                ));
            }
            if self.geometry_encoding != ParquetGeometryEncoding::Wkb {
                return Err(Error::InvalidArgument("Parquet GEOPARQUET_VERSION=2.0 requires GEOMETRY_ENCODING=WKB".into()));
            }
        }
        if self.geo_types() != ParquetGeoTypes::No && self.geometry_encoding != ParquetGeometryEncoding::Wkb {
            return Err(Error::InvalidArgument("Parquet USE_PARQUET_GEO_TYPES requires GEOMETRY_ENCODING=WKB".into()));
        }
        let Some(level) = self.compression_level else { return Ok(()) };
        match self.levels() {
            Some((low, high, _)) if (low..=high).contains(&level) => Ok(()),
            Some((low, high, _)) => Err(Error::InvalidArgument(format!(
                "Parquet COMPRESSION_LEVEL {level} is outside {low} to {high} for {:?}",
                self.compression
            ))),
            None => Err(Error::InvalidArgument(format!("Parquet {:?} compression has no COMPRESSION_LEVEL", self.compression))),
        }
    }

    /// The level to write with: the one set, else the default of GDAL 3.13.3's Parquet driver for
    /// the codec (a file written with no level is the size of one written with that level).
    pub(crate) fn level(&self) -> i32 {
        self.compression_level.or(self.levels().map(|l| l.2)).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_follow_gdal_names_and_defaults() {
        let mut o = ParquetOptions::default();
        assert_eq!((o.compression, o.row_group_size), (ParquetCompression::Snappy, 65_536));
        assert!(o.set("compression", "uncompressed").unwrap());
        assert_eq!(o.compression, ParquetCompression::None);
        assert!(o.set("COMPRESSION", "Zstd").unwrap());
        assert!(o.set("ROW_GROUP_SIZE", "10000").unwrap());
        assert_eq!((o.compression, o.row_group_size, o.level()), (ParquetCompression::Zstd, 10_000, 9));
        assert!(!o.set("NO_SUCH_OPTION", "WKB").unwrap());
        assert_eq!((o.geometry_name.as_str(), o.covering_name().as_deref()), ("geometry", Some("geometry_bbox")));
        assert!(o.set("geometry_name", "geom").unwrap());
        assert_eq!(o.covering_name().as_deref(), Some("geom_bbox"));
        assert!(o.set("COVERING_BBOX_NAME", "bb").unwrap());
        assert_eq!(o.covering_name().as_deref(), Some("bb"));
        assert!(o.set("COVERING_BBOX_NAME", "").unwrap());
        assert_eq!(o.covering_name().as_deref(), Some("geom_bbox"));
        assert!(o.set("write_covering_bbox", "no").unwrap());
        assert_eq!(o.covering_name(), None);
        assert!(o.set("WRITE_COVERING_BBOX", "YES").unwrap());
        for (k, v) in [("GEOMETRY_NAME", ""), ("WRITE_COVERING_BBOX", "maybe")] {
            assert!(o.set(k, v).is_err(), "{k}={v}");
        }
        let mut o = ParquetOptions::default();
        assert!(!o.sort_by_bbox);
        assert!(o.set("sort_by_bbox", "yes").unwrap());
        assert!(o.sort_by_bbox);
        assert!(o.set("SORT_BY_BBOX", "NO").unwrap());
        assert!(!o.sort_by_bbox);
        assert!(o.set("geometry_encoding", "geoarrow_struct").unwrap());
        assert_eq!(o.geometry_encoding, ParquetGeometryEncoding::GeoArrow);
        assert!(o.set("GEOMETRY_ENCODING", "WKB").unwrap());
        assert_eq!(o.geometry_encoding, ParquetGeometryEncoding::Wkb);
        assert!(o.set("GEOMETRY_ENCODING", "geoarrow_interleaved").unwrap());
        assert_eq!(o.geometry_encoding, ParquetGeometryEncoding::GeoArrowInterleaved);
        for (k, v) in [("GEOMETRY_ENCODING", "BOGUS"), ("GEOMETRY_ENCODING", "WKT")] {
            assert!(o.set(k, v).is_err(), "{k}={v}");
        }
        for (k, v) in [("COMPRESSION", "BOGUS"), ("ROW_GROUP_SIZE", "0"), ("ROW_GROUP_SIZE", "-5"), ("ROW_GROUP_SIZE", "abc")] {
            assert!(o.set(k, v).is_err(), "{k}={v}");
        }
        let mut o = ParquetOptions::default();
        assert_eq!((o.use_parquet_geo_types, o.geo_types()), (ParquetGeoTypes::Auto, ParquetGeoTypes::No));
        assert!(o.writes_covering_bbox());
        assert!(o.set("use_parquet_geo_types", "yes").unwrap());
        assert_eq!(o.use_parquet_geo_types, ParquetGeoTypes::Yes);
        assert!(o.writes_covering_bbox());
        assert!(o.set("USE_PARQUET_GEO_TYPES", "only").unwrap());
        assert_eq!(o.use_parquet_geo_types, ParquetGeoTypes::Only);
        assert!(!o.writes_covering_bbox());
        assert_eq!(o.covering_name(), None);
        assert!(o.set("WRITE_COVERING_BBOX", "YES").unwrap());
        assert!(o.writes_covering_bbox());
        assert_eq!(o.covering_name().as_deref(), Some("geometry_bbox"));
        assert!(o.set("WRITE_COVERING_BBOX", "AUTO").unwrap());
        assert!(!o.writes_covering_bbox());
        assert!(o.set("USE_PARQUET_GEO_TYPES", "NO").unwrap());
        assert!(o.writes_covering_bbox());
        assert!(o.set("USE_PARQUET_GEO_TYPES", "MAYBE").is_err());
        let mut bad = ParquetOptions::default();
        bad.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        bad.set("USE_PARQUET_GEO_TYPES", "YES").unwrap();
        assert!(bad.check().is_err());
    }

    /// GeoParquet 2.0 writes the native type and no covering column unless asked, as GDAL 3.14
    /// documents, and refuses the options its specification does not allow.
    #[test]
    fn geoparquet_2_takes_the_native_type_and_wkb_only() {
        let options = |pairs: &[(&str, &str)]| {
            let mut o = ParquetOptions::default();
            for (k, v) in pairs {
                assert!(o.set(k, v).unwrap());
            }
            o
        };
        for version in ["1.1", "AUTO", "auto"] {
            assert_eq!(options(&[("GEOPARQUET_VERSION", version)]), ParquetOptions::default());
        }
        let v2 = ("GEOPARQUET_VERSION", "2.0");
        for (more, types, covering) in [
            (None, ParquetGeoTypes::Yes, false),
            (Some(("USE_PARQUET_GEO_TYPES", "AUTO")), ParquetGeoTypes::Yes, false),
            (Some(("USE_PARQUET_GEO_TYPES", "YES")), ParquetGeoTypes::Yes, false),
            (Some(("WRITE_COVERING_BBOX", "YES")), ParquetGeoTypes::Yes, true),
        ] {
            let o = options(&std::iter::once(v2).chain(more).collect::<Vec<_>>());
            o.check().unwrap();
            assert_eq!((o.geo_types(), o.writes_covering_bbox()), (types, covering), "{more:?}");
        }
        for refused in [
            ("USE_PARQUET_GEO_TYPES", "NO"),
            ("USE_PARQUET_GEO_TYPES", "ONLY"),
            ("GEOMETRY_ENCODING", "GEOARROW"),
            ("GEOMETRY_ENCODING", "GEOARROW_INTERLEAVED"),
        ] {
            assert!(options(&[v2, refused]).check().is_err(), "{refused:?}");
        }
        for version in ["1.0", "2", "3.0", ""] {
            assert!(ParquetOptions::default().set("GEOPARQUET_VERSION", version).is_err(), "{version}");
        }
    }

    #[test]
    fn a_level_needs_a_codec_with_levels_in_range() {
        let mut o = ParquetOptions::default();
        o.set("COMPRESSION_LEVEL", "3").unwrap();
        assert!(o.check().is_err(), "Snappy has no levels");
        o.set("COMPRESSION", "GZIP").unwrap();
        o.check().unwrap();
        o.set("COMPRESSION_LEVEL", "10").unwrap();
        assert!(o.check().is_err(), "GZIP stops at 9");
        assert!(o.set("COMPRESSION_LEVEL", "x").is_err());
        assert!(ParquetOptions { row_group_size: 0, ..Default::default() }.check().is_err());
    }
}
