//! The vector drivers terrio supplies itself, where the format libraries are wrong or missing, and
//! fixes applied to what the format libraries read.

const INVALID_DOCUMENT: &str = "invalid document:";

/// A recognized filename whose content is not a document of that format.
pub(crate) fn document_error(format: &str, detail: impl std::fmt::Display) -> crate::Error {
    crate::Error::InvalidData(format!("{format}: {INVALID_DOCUMENT} {detail}"))
}

/// A rectangle `(min_x, min_y, max_x, max_y)` by its corners' extent: an inverted one (its corners
/// swapped, such as `(10, 10, 0, 0)`) as the rectangle it spans, as `SpatialFilter` takes it. A NaN
/// corner gives the empty rectangle `(+inf, +inf, -inf, -inf)`, which every reader's test
/// excludes, whether it compares for overlap (`min <= x1`) or for separation (`min > x1`).
pub(crate) fn corners_extent((x0, y0, x1, y1): (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    if [x0, y0, x1, y1].iter().any(|v| v.is_nan()) {
        return (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    }
    (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
}

#[cfg(test)]
mod corners_extent_tests {
    #[test]
    fn corners_extent_orders_corners_and_makes_nan_empty() {
        assert_eq!(super::corners_extent((10.0, 10.0, 0.0, 0.0)), (0.0, 0.0, 10.0, 10.0));
        assert_eq!(super::corners_extent((0.0, 10.0, 10.0, 0.0)), (0.0, 0.0, 10.0, 10.0));
        assert_eq!(super::corners_extent((1.0, 2.0, 3.0, 4.0)), (1.0, 2.0, 3.0, 4.0));
        let empty = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        assert_eq!(super::corners_extent((f64::NAN, 0.0, 10.0, 10.0)), empty);
    }
}

/// These format refusals must not be retried as empty datasets by optional readers.
#[cfg(any(test, feature = "gdal"))]
pub(crate) fn is_document_error(error: &crate::Error) -> bool {
    matches!(error, crate::Error::InvalidData(message) if ["KML", "GPX", "OSM", "OSM XML", "OSM PBF", "GeoJSONSeq"]
        .iter().any(|format| message.contains(&format!("{format}: {INVALID_DOCUMENT} "))))
}

#[cfg(feature = "cad")]
pub(crate) mod cad;
mod city;
mod city_write;
pub mod citygml;
pub(crate) mod citygml_write;
pub mod cityjson;
pub(crate) mod cityjson_write;
pub mod csv;
pub(crate) mod datetime;
pub mod esrijson;
pub mod esripbf;
pub(crate) mod featureservice;
#[cfg(feature = "flatgeobuf")]
pub mod flatgeobuf;
pub mod flatgeobuf_options;
pub mod geojson;
pub(crate) mod geojson_lists;
#[cfg(feature = "sqlite")]
pub mod geopackage;
#[cfg(feature = "parquet")]
pub mod geoparquet;
#[cfg(feature = "parquet")]
pub(crate) mod geoparquet_arrow;
#[cfg(feature = "parquet")]
mod geoparquet_column_order;
#[cfg(feature = "parquet")]
pub(crate) mod geoparquet_stored;
#[cfg(feature = "parquet")]
mod geoparquet_zstd;
pub mod gml;
#[cfg(feature = "sqlite")]
pub(crate) mod gpkg_edit;
#[cfg(feature = "sqlite")]
pub(crate) mod gpkg_inplace;
#[cfg(feature = "sqlite")]
pub(crate) mod gpkg_read;
#[cfg(feature = "sqlite")]
pub(crate) mod gpkg_update;
pub mod gpx;
pub mod hecras_options;
#[cfg(feature = "sqlite")]
pub(crate) mod ili;
#[cfg(feature = "sqlite")]
pub(crate) mod ili2db;
pub(crate) mod interlis;
#[cfg(feature = "sqlite")]
pub(crate) mod interlis_gpkg;
#[cfg(feature = "sqlite")]
pub(crate) mod interlis_types;
pub mod kml;
pub mod kml_style;
pub mod mapinfo;
pub mod oapif;
#[cfg(feature = "osm")]
pub mod osm;
pub mod parquet_options;
pub(crate) mod profile;
pub(crate) mod projjson;
pub mod shapefile;
#[cfg(remote)]
pub(crate) mod shapefile_remote;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub(crate) mod stored_crs;
pub mod tab;
pub mod topojson;
pub mod wfs;
pub(crate) mod wkb;
pub mod wkt;
#[cfg(feature = "xlsx")]
pub mod xlsx;
pub mod xlsx_options;
#[cfg(feature = "xlsx")]
pub mod xlsx_workbook;
pub mod xml;

use crate::Result;
use crate::dataset::{VectorOpenOptions, VectorWriteOptions};
use crate::formats::VectorDriver;
use crate::vector::{GeometryType, Layer};

/// Gives declared columns distinct names without taking another original column's name.
/// Case remains significant; blank names use the `field_N` convention.
pub(crate) fn unique_column_names(header: Vec<String>) -> Vec<String> {
    use std::collections::HashSet;
    let reserved: HashSet<&str> = header.iter().filter(|name| !name.is_empty()).map(String::as_str).collect();
    let mut emitted = HashSet::new();
    header
        .iter()
        .enumerate()
        .map(|(index, original)| {
            let base = if original.is_empty() { format!("field_{}", index + 1) } else { original.clone() };
            let name = if !emitted.contains(&base) && (!original.is_empty() || !reserved.contains(base.as_str())) {
                base
            } else {
                (2usize..)
                    .map(|suffix| format!("{base}_{suffix}"))
                    .find(|name| !emitted.contains(name) && !reserved.contains(name.as_str()))
                    .expect("column names cannot exhaust every suffix")
            };
            emitted.insert(name.clone());
            name
        })
        .collect()
}

/// Preserves declared field order and metadata while making every name distinct.
pub(crate) fn unique_field_defs(fields: Vec<crate::vector::FieldDef>) -> impl Iterator<Item = crate::vector::FieldDef> {
    let names = unique_column_names(fields.iter().map(|field| field.name.clone()).collect());
    fields.into_iter().zip(names).map(|(mut field, name)| {
        field.name = name;
        field
    })
}

/// A layer in WGS 84, reprojected when its CRS is another one.
pub(crate) fn in_wgs84(layer: &Layer) -> Result<std::borrow::Cow<'_, Layer>> {
    let srs = crate::crs::SpatialRef::from_layer(layer);
    if srs.is_unknown() || srs.epsg == Some(4326) {
        return Ok(std::borrow::Cow::Borrowed(layer));
    }
    Ok(std::borrow::Cow::Owned(crate::vector::reproject_layer(layer, &crate::crs::SpatialRef::from_epsg(4326)?)?))
}

/// A temporary file to write and read back (in memory in WebAssembly).
pub(crate) trait Spill: std::io::Read + std::io::Write + std::io::Seek + Send {}
impl<T: std::io::Read + std::io::Write + std::io::Seek + Send> Spill for T {}

/// A new, empty [`Spill`], deleted when dropped.
pub(crate) fn spill() -> Result<Box<dyn Spill>> {
    #[cfg(not(target_family = "wasm"))]
    {
        Ok(Box::new(crate::config::unnamed_temp_file()?))
    }
    #[cfg(target_family = "wasm")]
    {
        Ok(Box::new(std::io::Cursor::new(Vec::new())))
    }
}

/// Reads a dataset with terrio's own driver for the format. `None` when the format library reads it.
/// With a spatial filter, the layers keep only the features whose geometry envelope intersects it
/// (`OGRLayer::SetSpatialFilterRect`), whether or not the driver filtered: the caller's skip and
/// max then count the features kept.
pub(crate) fn read(path: &str, driver: VectorDriver, options: &VectorOpenOptions) -> Result<Option<Vec<Layer>>> {
    Ok(read_unfiltered(path, driver, options)?.map(|layers| keep_in_filter(layers, driver, options)))
}

/// The layers with only the features whose geometry envelope intersects `options`' spatial filter
/// (all of them without one). Filtering twice changes nothing, so a driver's own filter is no
/// reason to skip it. A CSV or XLSX layer read without coordinates, or a GeoPackage table without a
/// geometry column, has no geometry field and keeps every feature: GDAL 3.13.3 refuses a spatial
/// filter on a layer with no geometry field, so it reads all of them. (A local GeoPackage file is
/// filtered by its reader, which keeps such a table whole too; GeoPackage bytes, such as a URL's,
/// are filtered here.) A GeoPackage table with a geometry column of a generic type whose
/// geometries are all null also keeps its rows here, where GDAL empties it. Elsewhere a feature
/// without a geometry is dropped, even when no feature in the layer has one: layers do not yet
/// record whether they have a geometry field, so an attribute-only GeoParquet, FlatGeobuf or
/// Shapefile layer comes back empty where GDAL keeps its rows.
pub(crate) fn keep_in_filter(mut layers: Vec<Layer>, driver: VectorDriver, options: &VectorOpenOptions) -> Vec<Layer> {
    let may_lack_geometry_field = matches!(driver, VectorDriver::CSV | VectorDriver::XLSX | VectorDriver::GPKG);
    if let Some(rect) = options.spatial_filter {
        for layer in &mut layers {
            if may_lack_geometry_field && layer.geom_type.is_none() && layer.features.iter().all(|f| f.geometry.is_none()) {
                continue;
            }
            layer.features.retain(|f| f.geometry.as_ref().is_some_and(|g| crate::ops::vector_filter::bbox_intersects(g, rect)));
            layer.extent = None;
        }
    }
    layers
}

/// Reads with the format's own driver, before [`keep_in_filter`]. A driver must not apply the
/// caller's skip or max here unless it applies the spatial filter first, or the features it
/// drops would be counted before filtering.
fn read_unfiltered(path: &str, driver: VectorDriver, options: &VectorOpenOptions) -> Result<Option<Vec<Layer>>> {
    driver.ensure_built()?;
    Ok(Some(match driver {
        #[cfg(feature = "flatgeobuf")]
        VectorDriver::FlatGeobuf => match options.spatial_filter {
            // With a filter, only the index nodes on the way and the features found are read: each
            // read seeks first, so the file is not buffered (a buffer would be dropped and filled
            // again at every seek).
            Some(rect) => {
                let mut f = std::fs::File::open(path)?;
                let len = f.metadata()?.len();
                vec![flatgeobuf::read_filtered(&mut f, len, Some(rect), &|_| Ok(()))?.1]
            }
            None => vec![flatgeobuf::read(path)?],
        },
        #[cfg(feature = "cad")]
        VectorDriver::DXF | VectorDriver::DWG => vec![cad::parse(std::fs::read(path)?, driver, options)?],
        VectorDriver::GeoJSON => vec![geojson::read(path)?],
        VectorDriver::CityJSON => cityjson::parse(&std::fs::read(path)?)?,
        VectorDriver::CityGML => citygml::parse(&citygml::read_path_bytes(path, false)?)?,
        VectorDriver::Interlis => interlis::read(path)?,
        VectorDriver::ESRIJSON => vec![esrijson::read(path)?],
        VectorDriver::ESRIPBF => vec![esripbf::read(path)?],
        VectorDriver::OAPIF => {
            return Err(crate::Error::InvalidArgument("OAPIF metadata describes a service; open its endpoint with OAPIF:".into()));
        }
        VectorDriver::WFS => {
            return Err(crate::Error::InvalidArgument("WFS access requires a service URL, not a local feature file".into()));
        }
        VectorDriver::GeoJSONSeq => {
            let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
            vec![geojson::parse_seq(&std::fs::read(path)?, stem)?]
        }
        VectorDriver::CSV => vec![csv::read(path, &options.csv)?],
        #[cfg(feature = "xlsx")]
        VectorDriver::XLSX => xlsx::read(path, &options.layers, &options.xlsx)?,
        #[cfg(feature = "parquet")]
        VectorDriver::Parquet => vec![geoparquet::read_filtered(path, options.spatial_filter)?],
        VectorDriver::Shapefile => vec![match options.spatial_filter {
            Some(bbox) => shapefile::read_filtered(path, bbox, options.skip_features, options.max_features, &options.shapefile)?,
            None if options.has_range() => shapefile::read_range(path, options.skip_features, options.max_features, &options.shapefile)?,
            None => shapefile::read(path, &options.shapefile)?,
        }],
        VectorDriver::GML => gml::read_with_options(path, &options.gml).map_err(|e| gml::keep_native(e, &options.gml))?,
        VectorDriver::GPX => gpx::read(path)?,
        VectorDriver::KML => kml::read(path)?,
        VectorDriver::KMZ => kml::read_kmz(path)?,
        VectorDriver::TopoJSON => topojson::read(path)?,
        VectorDriver::MapInfo if crate::formats::extension(path).as_deref() == Some("tab") => vec![tab::read(path)?],
        VectorDriver::MapInfo => vec![mapinfo::read(path)?],
        #[cfg(feature = "osm")]
        VectorDriver::OSM => osm::read(path, &options.layers)?,
        #[cfg(feature = "hecras")]
        VectorDriver::HECRAS => crate::drivers::hecras::driver::read(path, options)?,
        _ => return Ok(None),
    }))
}

/// Writes layers with terrio's own driver for the format. `false` when the format library writes it.
pub(crate) fn write(layer: &Layer, path: &str, driver: VectorDriver, options: &VectorWriteOptions) -> Result<bool> {
    driver.ensure_built()?;
    match driver {
        #[cfg(feature = "flatgeobuf")]
        VectorDriver::FlatGeobuf => flatgeobuf::write(layer, path, &options.flatgeobuf)?,
        #[cfg(feature = "cad")]
        VectorDriver::DXF | VectorDriver::DWG => std::fs::write(path, cad::to_bytes(std::slice::from_ref(layer), driver)?)?,
        VectorDriver::GeoJSON => geojson::write(layer, path, &options.geojson)?,
        VectorDriver::GeoJSONSeq => std::fs::write(path, geojson::to_seq_string(layer, &options.geojson)?)?,
        VectorDriver::CSV => csv::write(layer, path, &options.csv)?,
        #[cfg(feature = "parquet")]
        VectorDriver::Parquet => geoparquet::write_with(layer, path, &options.parquet)?,
        VectorDriver::Shapefile => shapefile::write(layer, path)?,
        VectorDriver::GML => gml::write_with_options(layer, path, &options.gml)?,
        VectorDriver::GPX => gpx::write(layer, path)?,
        VectorDriver::KML => kml::write_styled(std::slice::from_ref(layer), &options.style_table, path)?,
        VectorDriver::KMZ => kml::write_kmz_styled(std::slice::from_ref(layer), &options.style_table, path, &options.kmz)?,
        VectorDriver::TopoJSON => topojson::write(layer, path)?,
        VectorDriver::MapInfo if crate::formats::extension(path).as_deref() == Some("tab") => tab::write(layer, path)?,
        VectorDriver::MapInfo => mapinfo::write(layer, path)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// The layers of a KML or KMZ dataset in memory with its style table.
pub(crate) fn read_kml_bytes(bytes: Vec<u8>, name: &str, driver: VectorDriver) -> Result<kml::Styled> {
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    if driver == VectorDriver::KMZ { kml::parse_kmz_styled(bytes, stem) } else { kml::parse_styled(&xml::decode(&bytes), stem) }
}

/// Reads a dataset held in memory with terrio's own driver for the format. `name` is the file
/// name the bytes came from (its stem names single layers). `None` for formats terrio cannot read
/// from memory itself. Formats made of several files are read from their main file alone (a
/// shapefile without attributes or CRS): see [`read_parts`].
pub(crate) fn read_bytes(bytes: Vec<u8>, name: &str, driver: VectorDriver, options: &VectorOpenOptions) -> Result<Option<Vec<Layer>>> {
    Ok(read_bytes_unfiltered(bytes, name, driver, options)?.map(|layers| keep_in_filter(layers, driver, options)))
}

fn read_bytes_unfiltered(bytes: Vec<u8>, name: &str, driver: VectorDriver, options: &VectorOpenOptions) -> Result<Option<Vec<Layer>>> {
    options.oapif.validate_source(name)?;
    crate::formats::check_driver_allowed(driver.name(), name, crate::formats::Kind::Vector)?;
    driver.ensure_built()?;
    if matches!(driver, VectorDriver::Shapefile | VectorDriver::MapInfo) {
        return read_parts(&bytes, name, driver, &|_: &str| None, options).map(Some);
    }
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    Ok(Some(match driver {
        #[cfg(feature = "flatgeobuf")]
        VectorDriver::FlatGeobuf => vec![flatgeobuf::parse(&bytes)?],
        #[cfg(feature = "cad")]
        VectorDriver::DXF | VectorDriver::DWG => vec![cad::parse(bytes, driver, options)?],
        VectorDriver::GeoJSON => vec![geojson::parse(&bytes, stem)?],
        VectorDriver::CityJSON => cityjson::parse(&bytes)?,
        VectorDriver::CityGML => citygml::parse(&bytes)?,
        VectorDriver::Interlis => interlis::read_bytes(&bytes)?,
        VectorDriver::ESRIJSON => vec![esrijson::parse(&bytes, stem)?],
        VectorDriver::ESRIPBF => vec![esripbf::page(&bytes, stem, name)?.layer],
        VectorDriver::WFS => {
            return Err(crate::Error::InvalidArgument("WFS capabilities describe a service; open its endpoint with WFS:".into()));
        }
        VectorDriver::GeoJSONSeq => vec![geojson::parse_seq(&bytes, stem)?],
        VectorDriver::CSV => {
            let tsv = crate::formats::extension(name).as_deref() == Some("tsv");
            let options = csv::CsvOptions { separator: options.csv.separator.or(tsv.then_some(b'\t')), ..options.csv.clone() };
            vec![csv::parse(&xml::decode(&bytes), stem, &options)?]
        }
        #[cfg(feature = "xlsx")]
        VectorDriver::XLSX => xlsx::parse_named(bytes, &options.layers, &options.xlsx, Some(name))?,
        #[cfg(feature = "parquet")]
        VectorDriver::Parquet => vec![geoparquet::parse(bytes, stem)?],
        VectorDriver::GML => gml::parse_bytes(&bytes, &options.gml).map_err(|e| gml::keep_native(e, &options.gml))?,
        VectorDriver::GPX => gpx::parse(&xml::decode(&bytes))?,
        VectorDriver::KML => kml::parse(&xml::decode(&bytes), stem)?,
        VectorDriver::KMZ => kml::parse_kmz(bytes, stem)?,
        VectorDriver::TopoJSON => topojson::parse(&bytes)?,
        #[cfg(feature = "osm")]
        VectorDriver::OSM => osm::parse(bytes, &options.layers)?,
        #[cfg(feature = "sqlite")]
        VectorDriver::GPKG => gpkg_read::parse(bytes, &[])?,
        #[cfg(feature = "hecras")]
        VectorDriver::HECRAS => crate::drivers::hecras::driver::read_bytes(bytes, name, options)?,
        _ => return Ok(None),
    }))
}

/// Reads a format made of several files from memory: the main file (`.shp`, `.mif`) and its
/// sidecars, which `sidecar` returns by extension (`dbf`, `prj`, `cpg`, `mid`; lowercase).
pub(crate) fn read_parts(
    main: &[u8],
    name: &str,
    driver: VectorDriver,
    sidecar: &dyn Fn(&str) -> Option<Vec<u8>>,
    options: &VectorOpenOptions,
) -> Result<Vec<Layer>> {
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    let text = |ext: &str| sidecar(ext).map(|b| String::from_utf8_lossy(&b).into_owned());
    match driver {
        VectorDriver::Shapefile => {
            let dbf = sidecar("dbf");
            let prj_name = std::path::Path::new(name).with_extension("prj");
            let prj = sidecar("prj").and_then(|bytes| shapefile::decode_prj(bytes, &prj_name.display().to_string()));
            let mut layer = shapefile::parse(main, dbf.as_deref(), prj.as_deref(), text("cpg").as_deref(), stem, &options.shapefile)?;
            if let Some(bbox) = options.spatial_filter {
                let rect = corners_extent(bbox);
                layer.features.retain(|f| f.geometry.as_ref().is_some_and(|g| shapefile::geometry_intersects(g, rect)));
            }
            Ok(vec![layer])
        }
        VectorDriver::MapInfo if crate::formats::extension(name).as_deref() == Some("tab") => {
            let dat = sidecar("dat").ok_or_else(|| crate::Error::InvalidData(format!("'{name}': no .dat file")))?;
            Ok(vec![tab::parse(main, &dat, sidecar("map").as_deref(), sidecar("id").as_deref(), stem)?])
        }
        VectorDriver::MapInfo => Ok(vec![mapinfo::parse(main, sidecar("mid").as_deref(), stem)?]),
        d => Err(crate::Error::Unsupported(format!("the {} format is not made of several files", d.name()))),
    }
}

/// Encodes layers with terrio's own driver for the format. `None` for formats made of several
/// files (Shapefile, MapInfo). GML goes without its `.xsd`. Single-layer formats reject
/// multi-layer input rather than discarding later layers.
pub(crate) fn write_bytes(layers: &[Layer], driver: VectorDriver, options: &VectorWriteOptions) -> Result<Option<Vec<u8>>> {
    let Some(first) = layers.first() else { return Err(crate::Error::InvalidArgument("no layers to write".into())) };
    driver.ensure_built()?;
    if layers.len() > 1
        && matches!(
            driver,
            VectorDriver::GeoJSON
                | VectorDriver::GeoJSONSeq
                | VectorDriver::CSV
                | VectorDriver::FlatGeobuf
                | VectorDriver::Parquet
                | VectorDriver::GML
                | VectorDriver::Shapefile
                | VectorDriver::MapInfo
        )
    {
        return Err(crate::Error::InvalidArgument(format!(
            "the {} format holds one layer: choose a layer, or write a GeoPackage",
            driver.name()
        )));
    }
    Ok(Some(match driver {
        #[cfg(feature = "sqlite")]
        VectorDriver::GPKG => geopackage::to_bytes_with_options(layers, options)?,
        #[cfg(feature = "cad")]
        VectorDriver::DXF | VectorDriver::DWG => cad::to_bytes(layers, driver)?,
        VectorDriver::GPX => gpx::layers_to_string(layers)?.into_bytes(),
        VectorDriver::KML => kml::to_string_styled(layers, &options.style_table)?.into_bytes(),
        VectorDriver::KMZ => kml::kmz_bytes_styled(layers, &options.style_table, &options.kmz)?,
        VectorDriver::TopoJSON => topojson::to_string(layers)?.into_bytes(),
        VectorDriver::CityJSON => cityjson_write::to_bytes(layers, options.cityjson_version.unwrap_or_default())?,
        VectorDriver::CityGML => {
            citygml_write::to_bytes(layers, options.citygml_version.unwrap_or_default(), options.citygml_lod0_surface)?
        }
        #[cfg(feature = "flatgeobuf")]
        VectorDriver::FlatGeobuf => flatgeobuf::to_bytes(first, &options.flatgeobuf)?,
        VectorDriver::GeoJSON => geojson::to_string(first, &options.geojson)?.into_bytes(),
        VectorDriver::GeoJSONSeq => geojson::to_seq_string(first, &options.geojson)?.into_bytes(),
        VectorDriver::CSV => csv::to_string(first, &options.csv)?.into_bytes(),
        #[cfg(feature = "xlsx")]
        VectorDriver::XLSX => xlsx::to_bytes(layers, &options.xlsx)?,
        #[cfg(feature = "parquet")]
        VectorDriver::Parquet => geoparquet::to_bytes_with(first, &options.parquet)?,
        // Without its schema file: readers infer the field types.
        VectorDriver::GML => gml::to_string_with_options(first, "", &options.gml)?.into_bytes(),
        _ => return Ok(None),
    }))
}

/// The EPSG code to write for a layer's CRS: the layer's code when its WKT is absent or is the
/// registry's definition of that code, otherwise only a code the WKT itself declares. Codes
/// identified by matching parameters can be wrong (a US survey foot State Plane CRS matched to
/// its metre twin), so a writer keeps the source WKT instead. ESRI codes the registry holds as
/// EPSG codes (54009) are not EPSG codes.
pub(crate) fn trusted_epsg(layer: &Layer) -> Option<u32> {
    // The layer's WKT as a file's text, up to its first NUL, as GDAL reads it (and identified it
    // in `fix_layer`): a `.prj` padded with NULs is its registry WKT.
    let code = match (layer.crs_epsg(), layer.crs_wkt().map(terrio_crs::until_nul)) {
        (code, None) => code,
        (Some(code), Some(wkt)) if crate::raster::CrsInfo::from_epsg(code).wkt.is_some_and(|w| w == wkt) => Some(code),
        // Only a code the WKT's root node declares for itself (never an inner parameter, unit,
        // datum, or base CRS identifier), validated against the WKT's content, and only a
        // registered CRS of the WKT's own kind.
        (_, Some(wkt)) => terrio_crs::declared_epsg(wkt)
            .filter(|c| crate::crs::identify_epsg(wkt) == Some(*c) && crate::crs_fallback::knows_epsg(*c) && same_kind(wkt, *c)),
    };
    code.filter(|c| !crate::crs::is_esri_code(*c))
}

/// Whether an EPSG code is a CRS of a WKT's kind: projected for a projected CRS, geographic or
/// geocentric for the matching geodetic CRS, vertical for a vertical CRS, or compound with a
/// matching horizontal kind for a compound CRS. Engineering and unrecognized kinds (`LOCAL_CS`,
/// `ENGCRS`) match no registered EPSG CRS.
fn same_kind(wkt: &str, code: u32) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        Projected,
        Geographic,
        Geocentric,
        Geodetic,
        Vertical,
        Compound(bool),
        Other,
    }
    let head = |w: &str| w.trim_start().split(['[', '(']).next().unwrap_or_default().trim().to_ascii_uppercase();
    let horizontal_head = |w: &str| {
        let mut quoted = false;
        let after_name = w.char_indices().find_map(|(i, c)| match c {
            '"' => {
                quoted = !quoted;
                None
            }
            ',' if !quoted => Some(&w[i + 1..]),
            _ => None,
        })?;
        Some(head(after_name))
    };
    let kind = |w: &str| match head(w).as_str() {
        "PROJCS" | "PROJCRS" | "PROJECTEDCRS" => Kind::Projected,
        "GEOGCS" | "GEOGCRS" | "GEOGRAPHICCRS" => Kind::Geographic,
        "GEOCCS" => Kind::Geocentric,
        "GEODCRS" | "GEODETICCRS" => Kind::Geodetic,
        "VERT_CS" | "VERTCS" | "VERTCRS" | "VERTICALCRS" => Kind::Vertical,
        "COMPD_CS" | "COMPOUNDCRS" => match horizontal_head(w).as_deref() {
            Some("PROJCS" | "PROJCRS" | "PROJECTEDCRS") => Kind::Compound(true),
            Some("GEOGCS" | "GEOGCRS" | "GEOGRAPHICCRS" | "GEOCCS" | "GEODCRS" | "GEODETICCRS") => Kind::Compound(false),
            _ => Kind::Other,
        },
        _ => Kind::Other,
    };
    let compatible = |a: Kind, b: Kind| match (a, b) {
        (Kind::Other, _) | (_, Kind::Other) => false,
        (Kind::Geodetic, Kind::Geographic | Kind::Geocentric | Kind::Geodetic) | (Kind::Geographic | Kind::Geocentric, Kind::Geodetic) => {
            true
        }
        _ => a == b,
    };
    let wkt_kind = kind(wkt);
    wkt_kind != Kind::Other && crate::raster::CrsInfo::from_epsg(code).wkt.is_some_and(|c| compatible(wkt_kind, kind(&c)))
}

/// The WKT to write for a layer's CRS: GDAL-style WKT with the EPSG authority when the code is
/// trusted (so that GDAL and PROJ recognize it), and the stored definition otherwise.
pub(crate) fn output_wkt(layer: &Layer) -> Option<String> {
    match trusted_epsg(layer).and_then(|c| crate::crs::SpatialRef::from_epsg(c).ok()) {
        Some(s) => super::wkt::gdal_wkt(&s),
        None => crate::crs::SpatialRef::from_layer(layer).to_file_wkt(),
    }
}

/// The EPSG code naming a layer's CRS in formats that can only name it by code (GeoJSON, GML):
/// the trusted code, the identified code, or for an unregistered compound CRS its horizontal CRS's
/// code.
pub(crate) fn naming_epsg(layer: &Layer) -> Option<u32> {
    trusted_epsg(layer).or_else(|| crate::crs::SpatialRef::from_layer(layer).epsg).or_else(|| {
        layer
            .crs_wkt()
            .map(terrio_crs::until_nul)
            .and_then(crate::crs_fallback::compound_horizontal)
            .and_then(terrio_crs::identify_epsg)
            .filter(|c| !crate::crs::is_esri_code(*c))
    })
}

/// The geometry type every feature has, as GDAL declares a layer it writes; `None` when they
/// differ (GDAL then declares `GEOMETRY`, keeping each feature's type) or there are none.
pub(crate) fn uniform_type(layer: &Layer) -> Option<GeometryType> {
    let mut types = layer.features.iter().filter_map(|f| f.geometry.as_ref()).map(|g| g.geom_type());
    let first = types.next()?;
    types.all(|t| t == first).then_some(first)
}

/// Builds polygons from rings by containment, whatever their orientation, as GDAL's
/// `organizePolygons` does: a ring inside an odd number of others is a hole of the smallest ring
/// containing it. Rings of fewer than three points are dropped; several polygons make a
/// multipolygon.
pub(crate) fn polygons_from_rings(rings: Vec<Vec<crate::vector::Coord>>) -> Option<crate::vector::Geometry> {
    use crate::vector::{Geometry, Ring};
    let rings: Vec<Ring> = rings
        .into_iter()
        .map(crate::vector::open_ring)
        .filter(|r| {
            let distinct_spatial = r.len() - usize::from(r.len() > 1 && !crate::vector::ring_needs_closing(&r.0));
            distinct_spatial >= 3
        })
        .collect();
    // Like GDAL, decide with the first vertex not on the other ring's boundary.
    let inside = |a: &Ring, b: &Ring| a.0.iter().find(|p| !on_boundary(b, p.x, p.y)).is_some_and(|p| shapefile::ring_contains(b, p.x, p.y));
    let depth: Vec<usize> =
        rings.iter().enumerate().map(|(i, r)| rings.iter().enumerate().filter(|(j, o)| *j != i && inside(r, o)).count()).collect();
    // The rings are moved into the polygons: exteriors first, then each hole to its owner.
    let mut rings: Vec<Option<Ring>> = rings.into_iter().map(Some).collect();
    let mut polygons: Vec<(usize, Ring, Vec<Ring>)> = Vec::new();
    for (i, r) in rings.iter_mut().enumerate() {
        if depth[i].is_multiple_of(2)
            && let Some(r) = r.take()
        {
            polygons.push((i, r, Vec::new()));
        }
    }
    let areas: Vec<f64> = polygons.iter().map(|(_, e, _)| e.signed_area().abs()).collect();
    for r in rings.into_iter().flatten() {
        let owner = polygons
            .iter()
            .enumerate()
            .filter(|(_, (_, e, _))| inside(&r, e))
            .min_by(|a, b| areas[a.0].total_cmp(&areas[b.0]))
            .map(|(k, _)| k);
        if let Some(k) = owner {
            polygons[k].2.push(r);
        }
    }
    let mut polygons: Vec<(Ring, Vec<Ring>)> = polygons.into_iter().map(|(_, e, h)| (e, h)).collect();
    match polygons.len() {
        0 => None,
        1 => {
            let (exterior, interiors) = polygons.pop()?;
            Some(Geometry::Polygon { exterior, interiors })
        }
        _ => Some(Geometry::MultiPolygon(polygons)),
    }
}

/// Whether a point lies on a ring's boundary.
fn on_boundary(r: &crate::vector::Ring, x: f64, y: f64) -> bool {
    let cs = &r.0;
    (0..cs.len()).any(|i| {
        let (a, b) = (&cs[i], &cs[(i + 1) % cs.len()]);
        let cross = (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x);
        let scale = (b.x - a.x).abs().max((b.y - a.y).abs()).max(1e-300);
        cross.abs() <= 1e-12 * scale && x >= a.x.min(b.x) && x <= a.x.max(b.x) && y >= a.y.min(b.y) && y <= a.y.max(b.y)
    })
}

#[cfg(test)]
mod byte_writer_layer_tests {
    use super::*;
    #[test]
    fn duplicate_declared_fields_keep_positions_and_reserved_names() {
        let names = ["count", "count", "count_2", "total", "", "field_5", "Count"];
        let names = unique_column_names(names.into_iter().map(str::to_string).collect());
        assert_eq!(names, ["count", "count_3", "count_2", "total", "field_5_2", "field_5", "Count"]);
        let fields = vec![
            crate::vector::FieldDef::new("value", crate::vector::FieldType::Integer).width(12),
            crate::vector::FieldDef::new("value", crate::vector::FieldType::Float).width(24).precision(5),
        ];
        let fields: Vec<_> = unique_field_defs(fields).collect();
        assert_eq!(fields[0].name, "value");
        assert_eq!(fields[1].name, "value_2");
        assert_eq!(fields[0].field_type, crate::vector::FieldType::Integer);
        assert_eq!(fields[1].field_type, crate::vector::FieldType::Float);
        assert_eq!((fields[0].width, fields[1].width, fields[1].precision), (12, 24, 5));
    }

    #[test]
    fn single_layer_byte_formats_refuse_to_drop_other_layers() {
        let layers = [Layer::new("first"), Layer::new("second")];
        for driver in [
            VectorDriver::GeoJSON,
            VectorDriver::GeoJSONSeq,
            VectorDriver::CSV,
            VectorDriver::FlatGeobuf,
            VectorDriver::Parquet,
            VectorDriver::GML,
            VectorDriver::Shapefile,
            VectorDriver::MapInfo,
        ] {
            if driver.ensure_built().is_ok() {
                assert!(
                    matches!(write_bytes(&layers,driver,&Default::default()),Err(crate::Error::InvalidArgument(message)) if message.contains("one layer")),
                    "{driver:?}"
                );
            }
        }
        let output = write_bytes(&layers[..1], VectorDriver::GeoJSON, &Default::default()).unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["features"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn polygons_from_rings_drops_two_vertex_ring_with_distinct_closing_m() {
        let zm = |x, y, z, m| crate::vector::Coord { x, y, z: Some(z), m: Some(m) };
        let degenerate = vec![zm(0.0, 0.0, 1.0, 0.0), zm(1.0, 1.0, 1.0, 1.0), zm(0.0, 0.0, 1.0, 2.0)];
        assert_eq!(polygons_from_rings(vec![degenerate]), None);
        let vertical = vec![zm(0.0, 0.0, 1.0, 0.0), zm(1.0, 1.0, 1.0, 1.0), zm(0.0, 0.0, 0.0, 2.0)];
        assert!(
            matches!(polygons_from_rings(vec![vertical]), Some(crate::vector::Geometry::Polygon { exterior, .. }) if exterior.0.len() == 3)
        );
    }

    #[test]
    fn trusted_epsg_uses_root_declared_code_and_matching_kind() {
        let layer_with_wkt = |wkt: &str| {
            let mut layer = Layer::new("p");
            layer.set_crs_wkt(Some(wkt.to_string()));
            layer
        };
        // WKT 2 with root ID resolves; nested parameter/unit IDs without a root ID do not.
        let wkt2_named = concat!(
            r#"PROJCRS["WGS 84 / UTM zone 15N",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984","#,
            r#"ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]]],"#,
            r#"PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],"#,
            r#"CONVERSION["UTM zone 15N",METHOD["Transverse Mercator",ID["EPSG",9807]],"#,
            r#"PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],"#,
            r#"PARAMETER["Longitude of natural origin",-93,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],"#,
            r#"PARAMETER["Scale factor at natural origin",0.9996,SCALEUNIT["unity",1],ID["EPSG",8805]],"#,
            r#"PARAMETER["False easting",500000,LENGTHUNIT["metre",1],ID["EPSG",8806]],"#,
            r#"PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],"#,
            r#"CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]],"#,
            r#"ID["EPSG",32615]]"#,
        );
        assert_eq!(trusted_epsg(&layer_with_wkt(wkt2_named)), Some(32615));

        let wkt2_unnamed = wkt2_named.replace(r#",ID["EPSG",32615]]"#, "]");
        assert_eq!(trusted_epsg(&layer_with_wkt(&wkt2_unnamed)), None);

        // A root EPSG code whose WKT content describes a different CRS is not trusted.
        let wkt_32611 = crate::crs::SpatialRef::from_epsg(32611).unwrap().to_wkt().unwrap();
        let mismatched = wkt_32611.replace(r#"AUTHORITY["EPSG","32611"]]"#, r#"AUTHORITY["EPSG","32615"]]"#);
        assert_ne!(mismatched, wkt_32611);
        assert_eq!(trusted_epsg(&layer_with_wkt(&mismatched)), None);

        // An unregistered compound CRS must not downgrade to its horizontal EPSG code in
        // trusted_epsg (so formats that store WKT keep the full COMPD_CS), while naming_epsg falls
        // back to its horizontal EPSG code for code-only formats like GeoJSON.
        let vert = crate::crs::SpatialRef::from_epsg(5703).unwrap().to_wkt().unwrap();
        let compound_unnamed = format!(r#"COMPD_CS["WGS 84 / UTM zone 11N + NAVD88 height",{wkt_32611},{vert}]"#);
        let compound_layer = layer_with_wkt(&compound_unnamed);
        assert_eq!(trusted_epsg(&compound_layer), None);
        assert_eq!(naming_epsg(&compound_layer), Some(32611));

        // An unregistered compound CRS whose horizontal CRS is custom has no naming_epsg either.
        let custom_horiz = wkt2_unnamed.replace("-93,", "-93.5,");
        let custom_compound = format!(r#"COMPOUNDCRS["custom + NAVD88",{custom_horiz},{vert}]"#);
        let custom_compound_layer = layer_with_wkt(&custom_compound);
        assert_eq!(trusted_epsg(&custom_compound_layer), None);
        assert_eq!(naming_epsg(&custom_compound_layer), None);

        // A registered compound CRS declaring its root code keeps it.
        let compound_named = crate::crs::SpatialRef::from_epsg(7415).unwrap().to_wkt().unwrap();
        assert_eq!(trusted_epsg(&layer_with_wkt(&compound_named)), Some(7415));

        // Mismatched root kinds are refused even when the code exists in the registry.
        // EPSG:8807 is both the "False northing" parameter ID and a registered compound CRS
        // (NAD83 / Alaska zone 5 + NAVD88 height).
        assert!(crate::crs_fallback::knows_epsg(8807));
        assert!(!same_kind(&wkt2_unnamed, 8807)); // 2D projected vs compound (8807)
        assert!(!same_kind(&wkt2_unnamed, 7415)); // 2D projected vs compound (7415)
        assert!(!same_kind(&wkt2_unnamed, 4326)); // projected vs geographic
        assert!(!same_kind(r#"LOCAL_CS["site",UNIT["metre",1]]"#, 4326)); // engineering vs geographic
        assert!(!same_kind(r#"VERT_CS["NAVD88",VERT_DATUM["NAVD88",2005],UNIT["metre",1]]"#, 4326)); // vertical vs geographic
        assert!(!same_kind(r#"GEOGCS["WGS 84",UNIT["degree",0.0174532925199433]]"#, 4978)); // geographic vs geocentric
        assert!(!same_kind(&compound_unnamed, 32611)); // compound vs 2D projected
        assert!(!same_kind(&compound_unnamed, 5498)); // compound(projected) vs compound(geographic)

        // Matching kinds succeed.
        assert!(same_kind(&wkt2_unnamed, 32615));
        assert!(same_kind(r#"GEODCRS["WGS 84",CS[ellipsoidal,2]]"#, 4326));
        assert!(same_kind(r#"GEODCRS["WGS 84",CS[Cartesian,3]]"#, 4978));
        assert!(same_kind(r#"VERT_CS["NAVD88",VERT_DATUM["NAVD88",2005],UNIT["metre",1]]"#, 5703));
        assert!(same_kind(&compound_named, 7415));
    }
}
