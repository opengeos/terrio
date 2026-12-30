// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/*, ogr/ogrsf_frmts/*
// No code is translated from these sources.

//! The format drivers terrio knows, named as GDAL names them.

use serde::Serialize;
use std::path::Path;

/// Whether a driver handles rasters, vectors or point clouds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Gridded data.
    Raster,
    /// Features with geometries and attributes.
    Vector,
    /// Point clouds (see [`crate::pointcloud`]).
    #[serde(rename = "pointcloud")]
    PointCloud,
}

/// A raster format driver. New drivers are added in minor releases: match with a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub enum RasterDriver {
    /// GeoTIFF and BigTIFF.
    GTiff,
    /// Cloud Optimized GeoTIFF (write only; COGs are read by [`RasterDriver::GTiff`]).
    Cog,
    /// Esri ASCII grid.
    AAIGrid,
    /// Esri binary grid workspace.
    AIG,
    /// Esri `.hdr` labelled raster: `.bil` or `.flt` with a `.hdr`.
    EHdr,
    /// GRASS ASCII raster.
    GRASSASCIIGrid,
    /// Surfer grid.
    GSBG,
    /// PCRaster.
    PCRaster,
    /// SAGA binary grid.
    SAGA,
    /// Idrisi / TerrSet.
    RST,
    /// ER Mapper.
    ERS,
    /// ENVI labelled raster.
    ENVI,
    /// ERDAS Imagine.
    HFA,
    /// GeoPackage tiles.
    GPKG,
    /// JPEG 2000.
    JP2,
    /// PNG with a world file.
    PNG,
    /// JPEG with a world file.
    JPEG,
    /// WebP with a world file, written lossless or lossy (see `drivers::webp`).
    WEBP,
    /// XYZ ASCII grid.
    XYZ,
    /// Zarr v2 and v3.
    Zarr,
    /// DTED elevation.
    DTED,
    /// SRTM HGT elevation tiles (`N37W120.hgt`), as GDAL's SRTMHGT driver reads and writes them.
    SRTMHGT,
    /// NetCDF: classic and netCDF-4 (groups included) read; classic (CDF-1, CDF-2, CDF-5) and
    /// netCDF-4 written.
    NetCDF,
    /// HDF5 (read only): its datasets as subdatasets, as GDAL's HDF5 driver reads them.
    HDF5,
    /// HDF4 (read only): the grids and swaths of HDF-EOS2 files, such as MODIS products, scientific
    /// datasets and raster images as subdatasets, as GDAL's HDF4 driver reads them.
    HDF4,
    /// GRIB editions 1 and 2, as GDAL's GRIB driver reads them: a band per message. GRIB2 is
    /// written as GDAL writes it, with simple packing or IEEE floating point; through GDAL in
    /// builds with the `gdal` feature and without `grib`.
    GRIB,
    /// GDAL virtual raster (read by [`crate::ops::vrt`]; written by mosaics).
    VRT,
    /// GDAL-compatible indexed raster catalogs (GeoPackage/FlatGeobuf, read only).
    GTI,
    /// A mosaic of the assets of STAC items (see [`crate::stac`]); read only.
    STACIT,
    /// A STAC item's tiled assets, one raster with its tile matrices as overviews, as GDAL's
    /// STACTA driver reads it (see [`crate::stac`]); read only.
    STACTA,
    /// MBTiles raster tiles (PNG, JPEG, WebP), see [`crate::tiles`].
    MBTiles,
    /// PMTiles raster tiles (PNG, JPEG, WebP), see [`crate::tiles`].
    PMTiles,
    /// Any raster GDAL reads, through the optional GDAL backend (the `gdal` feature, see
    /// `gdal_backend`). Listed in [`RasterDriver::ALL`] only when the feature is enabled.
    Gdal,
}

/// A vector format driver. New drivers are added in minor releases: match with a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub enum VectorDriver {
    /// GeoJSON.
    GeoJSON,
    /// GeoJSON text sequences (RFC 8142): a feature per line, as GDAL's GeoJSONSeq driver reads
    /// and writes them.
    GeoJSONSeq,
    /// TopoJSON.
    TopoJSON,
    /// CityJSON 1.1 and 2.0, as a flat XYZ vector view.
    CityJSON,
    /// CityGML 2.0 and 3.0, as a flat XYZ vector view (read only).
    CityGML,
    /// INTERLIS 2.3 transfer files (XTF), one layer per class and without the INTERLIS model (read only).
    Interlis,
    /// The JSON of ArcGIS feature-service queries (`f=json`), as GDAL's ESRIJSON driver reads it
    /// (read only). Shares `.json` with GeoJSON: recognized by its content.
    ESRIJSON,
    /// The protocol buffer of ArcGIS feature-service queries (`f=pbf`) (read only). Shares `.pbf`
    /// with OpenStreetMap: recognized by its content.
    ESRIPBF,
    /// GeoPackage.
    GPKG,
    /// GeoParquet.
    Parquet,
    /// FlatGeobuf.
    FlatGeobuf,
    /// Esri Shapefile.
    Shapefile,
    /// KML.
    KML,
    /// Zipped KML.
    KMZ,
    /// GML.
    GML,
    /// OGC Web Feature Service, read-only (the native remote transport).
    WFS,
    /// OGC API Features service, using JSON metadata and GeoJSON features.
    OAPIF,
    /// GPS Exchange Format.
    GPX,
    /// AutoCAD DXF (ASCII or binary). Requires the `cad` feature.
    DXF,
    /// AutoCAD DWG. Requires the `cad` feature.
    DWG,
    /// MapInfo interchange format.
    MapInfo,
    /// OpenStreetMap PBF and XML.
    OSM,
    /// HEC-RAS geometry (`.g##.hdf`) and plan (`.p##.hdf`) HDF5 files, read only (the `hecras`
    /// feature and its `terrio::hecras` module). Recognized by content: an HDF5 signature and the
    /// root `File Type` HEC-RAS writes, so that other HDF5 files stay rasters.
    HECRAS,
    /// Comma-separated values with X/Y or WKT geometry columns.
    CSV,
    /// Office Open XML spreadsheets: each worksheet is a layer (the `xlsx` feature).
    XLSX,
    /// MBTiles vector tiles, see [`crate::tiles`].
    MBTiles,
    /// PMTiles vector tiles, see [`crate::tiles`].
    PMTiles,
    /// Mapbox Vector Tiles: a single tile, or a directory of tiles with a `metadata.json`.
    MVT,
    /// Any vector format GDAL reads, through the optional GDAL backend (the `gdal` feature, see
    /// `gdal_backend`). Listed in [`VectorDriver::ALL`] only when the feature is enabled.
    Gdal,
}

/// A description of a driver, for listings.
#[derive(Debug, Clone, Serialize)]
pub struct DriverInfo {
    /// The short name, as GDAL names the driver (`GTiff`, `ESRI Shapefile`).
    pub name: &'static str,
    /// The long name.
    pub long_name: &'static str,
    /// Raster or vector.
    pub kind: Kind,
    /// File extensions, without the dot.
    pub extensions: &'static [&'static str],
    /// Whether terrio reads the format.
    pub read: bool,
    /// Whether terrio writes the format.
    pub write: bool,
}

impl RasterDriver {
    /// Whether this driver supports reading rasters by window, in place, rather than whole:
    /// GeoTIFF, JPEG 2000, PNG, JPEG, ERDAS Imagine (for local files and in-memory buffers; remote
    /// `.img` sources are not read in place), VRT, Zarr (by chunk), HDF4 and the raw layouts (SRTM
    /// HGT, EHdr, ENVI, SAGA, ERS, Idrisi and Surfer 6 binary grids).
    ///
    /// This reports a driver capability, not a guarantee for every file: some variants (such as
    /// interlaced Adam7 PNGs, or 4-component, fractional-sampling, 12-bit, lossless or
    /// arithmetic-coded JPEGs, or remote `.img` sources) still fall back to whole-image reads.
    /// Call [`crate::LazyRaster::reads_by_window`] to check a specific opened raster.
    pub fn reads_by_window(self) -> bool {
        matches!(
            self,
            Self::GTiff
                | Self::Cog
                | Self::JP2
                | Self::PNG
                | Self::JPEG
                | Self::HFA
                | Self::HDF4
                | Self::VRT
                | Self::Zarr
                | Self::SRTMHGT
                | Self::EHdr
                | Self::ENVI
                | Self::SAGA
                | Self::ERS
                | Self::RST
                | Self::GSBG
        )
    }

    /// Every raster driver.
    pub const ALL: &[RasterDriver] = &[
        Self::GTiff,
        Self::Cog,
        Self::AAIGrid,
        Self::AIG,
        Self::EHdr,
        Self::GRASSASCIIGrid,
        Self::GSBG,
        Self::PCRaster,
        Self::SAGA,
        Self::RST,
        Self::ERS,
        Self::ENVI,
        Self::HFA,
        Self::GPKG,
        Self::JP2,
        Self::PNG,
        Self::JPEG,
        Self::WEBP,
        Self::XYZ,
        Self::Zarr,
        Self::DTED,
        Self::SRTMHGT,
        Self::NetCDF,
        Self::HDF5,
        Self::HDF4,
        Self::GRIB,
        Self::VRT,
        Self::GTI,
        Self::STACIT,
        Self::STACTA,
        Self::MBTiles,
        Self::PMTiles,
        #[cfg(feature = "gdal")]
        Self::Gdal,
    ];

    /// The driver's description.
    pub fn info(self) -> DriverInfo {
        let (name, long_name, extensions, read, write): (_, _, &'static [&'static str], _, _) = match self {
            Self::GTiff => ("GTiff", "GeoTIFF", &["tif", "tiff"], true, true),
            Self::Cog => ("COG", "Cloud Optimized GeoTIFF", &["tif", "tiff"], true, true),
            Self::AAIGrid => ("AAIGrid", "Esri ASCII Grid", &["asc"], true, true),
            Self::AIG => ("AIG", "Esri Binary Grid", &["adf"], true, true),
            Self::EHdr => ("EHdr", "Esri .hdr Labelled (BIL, FLT)", &["bil", "flt"], true, true),
            Self::GRASSASCIIGrid => ("GRASSASCIIGrid", "GRASS ASCII Raster", &[], true, true),
            Self::GSBG => ("GSBG", "Surfer Grid", &["grd"], true, true),
            Self::PCRaster => ("PCRaster", "PCRaster", &["map"], true, true),
            Self::SAGA => ("SAGA", "SAGA GIS Binary Grid", &["sdat", "sgrd"], true, true),
            Self::RST => ("RST", "Idrisi / TerrSet Raster", &["rst", "rdc"], true, true),
            Self::ERS => ("ERS", "ER Mapper", &["ers"], true, true),
            Self::ENVI => ("ENVI", "ENVI Labelled Raster", &["envi", "hdr", "dat", "bsq", "bip"], true, true),
            // Written through GDAL when the `gdal` feature is enabled.
            Self::HFA => ("HFA", "ERDAS Imagine", &["img"], true, cfg!(feature = "gdal")),
            Self::GPKG => ("GPKG", "GeoPackage Tiles", &["gpkg"], true, true),
            Self::JP2 => ("JP2", "JPEG 2000", &["jp2", "j2k"], true, true),
            Self::PNG => ("PNG", "PNG with World File", &["png"], true, true),
            Self::JPEG => ("JPEG", "JPEG with World File", &["jpg", "jpeg"], true, true),
            Self::WEBP => ("WEBP", "WebP with World File", &["webp"], true, true),
            Self::XYZ => ("XYZ", "XYZ ASCII Grid", &["xyz"], true, true),
            Self::Zarr => ("Zarr", "Zarr v2/v3", &["zarr"], true, true),
            Self::DTED => ("DTED", "DTED Elevation", &["dt0", "dt1", "dt2"], true, true),
            Self::SRTMHGT => ("SRTMHGT", "SRTMHGT File Format", &["hgt"], true, true),
            Self::NetCDF => ("netCDF", "Network Common Data Format", &["nc", "nc4", "cdf"], true, true),
            Self::HDF5 => ("HDF5", "Hierarchical Data Format Release 5", &["h5", "hdf5", "he5"], true, false),
            // No extension of its own: `.hdf` files hold HDF4, HDF5 or HEC-RAS data, which their first
            // bytes tell.
            Self::HDF4 => ("HDF4", "Hierarchical Data Format Release 4", &[], true, false),
            // Written by terrio's GRIB2 writer, or through GDAL in builds with the `gdal` feature
            // and without `grib`.
            Self::GRIB => ("GRIB", "GRIdded Binary (.grb, .grb2)", &["grb", "grb2", "grib", "grib2"], true, true),
            Self::GTI => ("GTI", "GDAL Raster Tile Index", &["gti"], true, false),
            Self::VRT => ("VRT", "Virtual Raster", &["vrt"], true, true),
            Self::STACIT => ("STACIT", "Spatio-Temporal Asset Catalog Items", &[], true, false),
            Self::STACTA => ("STACTA", "Spatio-Temporal Asset Catalog Tiled Assets", &[], true, false),
            Self::MBTiles => ("MBTiles", "MBTiles", &["mbtiles"], true, true),
            Self::PMTiles => ("PMTiles", "ProtoMap Tiles", &["pmtiles"], true, true),
            Self::Gdal => ("GDAL", "Any raster GDAL reads (optional backend)", &[], cfg!(feature = "gdal"), false),
        };
        let built = self.missing_feature().is_none();
        DriverInfo { name, long_name, kind: Kind::Raster, extensions, read: read && built, write: write && built }
    }

    /// The cargo feature that builds the driver, when this build leaves it out.
    pub(crate) fn missing_feature(self) -> Option<&'static str> {
        let (feature, built) = match self {
            Self::GPKG => ("sqlite", cfg!(feature = "sqlite")),
            Self::JP2 => ("jp2", cfg!(feature = "jp2")),
            Self::WEBP => ("webp", cfg!(feature = "webp")),
            Self::Zarr => ("zarr", cfg!(feature = "zarr")),
            Self::NetCDF | Self::HDF5 => ("netcdf-hdf5", cfg!(feature = "netcdf-hdf5")),
            // Read by GDAL in builds with the GDAL backend without terrio's driver.
            Self::HDF4 => ("hdf4", cfg!(feature = "hdf4") || cfg!(feature = "gdal")),
            Self::MBTiles | Self::PMTiles => ("tiles", cfg!(feature = "tiles")),
            // Read and written by GDAL in builds with the GDAL backend without terrio's driver.
            Self::GRIB => ("grib", cfg!(feature = "grib") || cfg!(feature = "gdal")),
            _ => return None,
        };
        (!built).then_some(feature)
    }

    /// Fails when this build leaves the driver out.
    pub(crate) fn ensure_built(self) -> crate::Result<()> {
        self.missing_feature().map_or(Ok(()), |f| Err(crate::Error::disabled(f)))
    }

    /// The driver's short name.
    pub fn name(self) -> &'static str {
        self.info().name
    }

    /// The driver with a short name (case-insensitive), accepting GDAL's aliases. The name is read
    /// as [`canonical_driver_name`] reads it for [`check_drivers`] and the allow-list, so that the
    /// writers take the same names: the names of JPEG 2000 drivers (`JP2OpenJPEG`...) select
    /// [`RasterDriver::JP2`].
    pub fn from_name(name: &str) -> Option<Self> {
        let n = canonical_driver_name(name).to_ascii_lowercase();
        let alias = match n.as_str() {
            "geotiff" | "tif" | "tiff" => Some(Self::GTiff),
            "gs7bg" | "gsag" | "surfer" => Some(Self::GSBG),
            "hgt" | "srtm" => Some(Self::SRTMHGT),
            "imagine" | "erdas" => Some(Self::HFA),
            "jpg" => Some(Self::JPEG),
            "geopackage" => Some(Self::GPKG),
            "nc" | "netcdf4" => Some(Self::NetCDF),
            "hdf5image" => Some(Self::HDF5),
            "hdf4image" => Some(Self::HDF4),
            "grib2" | "grb" | "grb2" => Some(Self::GRIB),
            _ => None,
        };
        alias.or_else(|| Self::ALL.iter().copied().find(|d| d.name().eq_ignore_ascii_case(&n)))
    }

    /// The driver for an output path's extension.
    pub fn for_extension(path: &str) -> Option<Self> {
        let ext = extension(path)?;
        match ext.as_str() {
            "tif" | "tiff" => Some(Self::GTiff),
            "grd" => Some(Self::GSBG),
            "img" => Some(Self::HFA),
            _ => Self::ALL.iter().copied().find(|d| *d != Self::Cog && d.info().extensions.contains(&ext.as_str())),
        }
    }
}

impl VectorDriver {
    /// Whether the format holds shared styles: `VectorWriteOptions::style_table` writes them.
    pub fn holds_style_table(self) -> bool {
        matches!(self, Self::KML | Self::KMZ)
    }

    /// Every vector driver.
    pub const ALL: &[VectorDriver] = &[
        Self::GeoJSON,
        Self::GeoJSONSeq,
        Self::TopoJSON,
        Self::CityJSON,
        Self::CityGML,
        Self::Interlis,
        // After GeoJSON, so that `.json` names GeoJSON by its extension: ESRIJSON is told by content.
        Self::ESRIJSON,
        Self::GPKG,
        Self::Parquet,
        Self::FlatGeobuf,
        Self::Shapefile,
        Self::KML,
        Self::KMZ,
        Self::GML,
        Self::WFS,
        Self::OAPIF,
        Self::GPX,
        Self::DXF,
        Self::DWG,
        Self::MapInfo,
        Self::OSM,
        // After OSM, so that `.pbf` names OSM by its extension: ESRIPBF is told by content.
        Self::ESRIPBF,
        Self::HECRAS,
        Self::CSV,
        Self::XLSX,
        Self::MBTiles,
        Self::PMTiles,
        Self::MVT,
        #[cfg(feature = "gdal")]
        Self::Gdal,
    ];

    /// The driver's description.
    pub fn info(self) -> DriverInfo {
        let (name, long_name, extensions, read, write): (_, _, &'static [&'static str], _, _) = match self {
            Self::GeoJSON => ("GeoJSON", "GeoJSON", &["geojson", "json"], true, true),
            Self::GeoJSONSeq => ("GeoJSONSeq", "GeoJSON text sequences", &["geojsonl", "geojsons", "geojsonseq"], true, true),
            Self::TopoJSON => ("TopoJSON", "TopoJSON", &["topojson"], true, true),
            Self::CityJSON => ("CityJSON", "CityJSON 3D city models", &["city.json", "cityjson"], true, true),
            Self::CityGML => ("CityGML", "CityGML 3D city models", &["citygml"], true, true),
            Self::Interlis => ("INTERLIS", "INTERLIS 2 transfer files (XTF)", &["xtf"], true, false),
            Self::ESRIJSON => ("ESRIJSON", "ESRIJSON", &["json"], true, false),
            Self::ESRIPBF => ("ESRIPBF", "ArcGIS feature-service protocol buffers", &["pbf"], true, false),
            Self::GPKG => ("GPKG", "GeoPackage", &["gpkg"], true, true),
            Self::Parquet => ("Parquet", "GeoParquet", &["parquet", "geoparquet"], true, true),
            Self::FlatGeobuf => ("FlatGeobuf", "FlatGeobuf", &["fgb"], true, true),
            Self::Shapefile => ("ESRI Shapefile", "Esri Shapefile", &["shp"], true, true),
            Self::KML => ("KML", "Keyhole Markup Language", &["kml"], true, true),
            Self::KMZ => ("KMZ", "Zipped KML", &["kmz"], true, true),
            Self::GML => ("GML", "Geography Markup Language", &["gml"], true, true),
            Self::WFS => ("WFS", "OGC Web Feature Service", &[], true, false),
            Self::OAPIF => ("OAPIF", "OGC API Features", &[], true, false),
            Self::GPX => ("GPX", "GPS Exchange Format", &["gpx"], true, true),
            Self::DXF => ("DXF", "AutoCAD DXF", &["dxf"], true, true),
            Self::DWG => ("DWG", "AutoCAD DWG", &["dwg"], true, true),
            Self::MapInfo => ("MapInfo File", "MapInfo TAB and Interchange Format", &["mif", "tab"], true, true),
            Self::OSM => ("OSM", "OpenStreetMap PBF and XML", &["pbf", "osm"], true, false),
            // No extension of its own: HEC-RAS files share `.hdf` and `.h5` with other HDF5 files.
            Self::HECRAS => ("HECRAS", "HEC-RAS geometry and plan HDF5", &[], true, false),
            Self::CSV => ("CSV", "Comma Separated Value", &["csv", "tsv"], true, true),
            Self::XLSX => ("XLSX", "MS Office Open XML spreadsheet", &["xlsx", "xlsm"], true, true),
            Self::MBTiles => ("MBTiles", "MBTiles", &["mbtiles"], true, true),
            Self::PMTiles => ("PMTiles", "ProtoMap Tiles", &["pmtiles"], true, true),
            Self::MVT => ("MVT", "Mapbox Vector Tiles", &["mvt"], true, true),
            Self::Gdal => ("GDAL", "Any vector format GDAL reads (optional backend)", &[], cfg!(feature = "gdal"), false),
        };
        let built = self.missing_feature().is_none();
        DriverInfo { name, long_name, kind: Kind::Vector, extensions, read: read && built, write: write && built }
    }

    /// The cargo feature that builds the driver, when this build leaves it out.
    pub(crate) fn missing_feature(self) -> Option<&'static str> {
        let (feature, built) = match self {
            Self::GPKG => ("sqlite", cfg!(feature = "sqlite")),
            Self::Parquet => ("parquet", cfg!(feature = "parquet")),
            Self::FlatGeobuf => ("flatgeobuf", cfg!(feature = "flatgeobuf")),
            Self::DXF | Self::DWG => ("cad", cfg!(feature = "cad")),
            Self::OSM => ("osm", cfg!(feature = "osm")),
            Self::HECRAS => ("hecras", cfg!(feature = "hecras")),
            Self::XLSX => ("xlsx", cfg!(feature = "xlsx")),
            Self::WFS => ("remote", cfg!(remote)),
            Self::OAPIF => ("remote", cfg!(remote) || cfg!(target_arch = "wasm32")),
            Self::MBTiles | Self::PMTiles | Self::MVT => ("tiles", cfg!(feature = "tiles")),
            _ => return None,
        };
        (!built).then_some(feature)
    }

    /// Fails when this build leaves the driver out.
    pub(crate) fn ensure_built(self) -> crate::Result<()> {
        self.missing_feature().map_or(Ok(()), |f| Err(crate::Error::disabled(f)))
    }

    /// The driver's short name.
    pub fn name(self) -> &'static str {
        self.info().name
    }

    /// The driver with a short name (case-insensitive), accepting GDAL's aliases.
    pub fn from_name(name: &str) -> Option<Self> {
        let n = name.to_ascii_lowercase();
        let alias = match n.as_str() {
            "shp" | "shapefile" | "esri_shapefile" => Some(Self::Shapefile),
            "geopackage" => Some(Self::GPKG),
            "geoparquet" => Some(Self::Parquet),
            "fgb" => Some(Self::FlatGeobuf),
            "libkml" => Some(Self::KML),
            "mapinfo" | "mif" => Some(Self::MapInfo),
            "json" => Some(Self::GeoJSON),
            "hec-ras" | "hec_ras" | "hecras_hdf" => Some(Self::HECRAS),
            _ => None,
        };
        alias.or_else(|| Self::ALL.iter().copied().find(|d| d.name().eq_ignore_ascii_case(name)))
    }

    /// Whether only vector data is written to `path` in `format` (a short name; by default the
    /// path's extension): a vector format that is not also a raster one. Conversions check such an
    /// output's layer creation options before reading the input; for an output a raster can be
    /// written to as well (GeoPackage, PMTiles...), only once the input turns out to be vector data.
    ///
    /// ```
    /// use terrio::formats::VectorDriver;
    /// assert!(VectorDriver::is_vector_only_output(None, "points.csv"));
    /// assert!(!VectorDriver::is_vector_only_output(None, "points.gpkg"));
    /// assert!(!VectorDriver::is_vector_only_output(None, "dem.tif"));
    /// ```
    pub fn is_vector_only_output(format: Option<&str>, path: &str) -> bool {
        format.map_or_else(|| Self::for_extension(path), Self::from_name).is_some()
            && format.map_or_else(|| RasterDriver::for_extension(path), RasterDriver::from_name).is_none()
    }

    /// The driver for a path's extension.
    pub fn for_extension(path: &str) -> Option<Self> {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".city.json") {
            return Some(Self::CityJSON);
        }
        if lower.ends_with(".osm.pbf") {
            return Some(Self::OSM);
        }
        let ext = extension(path)?;
        Self::ALL.iter().copied().find(|d| d.info().extensions.contains(&ext.as_str()))
    }
}

/// Every driver: rasters, vectors, then point clouds.
pub fn all_drivers() -> Vec<DriverInfo> {
    let point_clouds = [
        DriverInfo {
            name: "LAS",
            long_name: "ASPRS LAS 1.0 to 1.4",
            kind: Kind::PointCloud,
            extensions: &["las"],
            read: true,
            write: true,
        },
        DriverInfo {
            name: "LAZ",
            long_name: "LASzip-compressed LAS",
            kind: Kind::PointCloud,
            extensions: &["laz"],
            read: true,
            write: true,
        },
        DriverInfo {
            name: "COPC",
            long_name: "Cloud Optimized Point Cloud",
            kind: Kind::PointCloud,
            extensions: &["copc.laz"],
            read: true,
            write: true,
        },
        DriverInfo { name: "EPT", long_name: "Entwine Point Tile", kind: Kind::PointCloud, extensions: &["json"], read: true, write: true },
        DriverInfo {
            name: "VPC",
            long_name: "Virtual Point Cloud",
            kind: Kind::PointCloud,
            extensions: &["vpc"],
            read: true,
            write: false,
        },
        DriverInfo { name: "PLY", long_name: "Polygon File Format", kind: Kind::PointCloud, extensions: &["ply"], read: true, write: true },
        DriverInfo {
            name: "E57",
            long_name: "ASTM E57 3D imaging data",
            kind: Kind::PointCloud,
            extensions: &["e57"],
            read: true,
            write: true,
        },
    ];
    let point_clouds = point_clouds.map(|d| DriverInfo {
        read: d.read && cfg!(feature = "pointcloud"),
        write: d.write && cfg!(feature = "pointcloud"),
        ..d
    });
    RasterDriver::ALL.iter().map(|d| d.info()).chain(VectorDriver::ALL.iter().map(|d| d.info())).chain(point_clouds).collect()
}

/// The lowercase extension of a path.
pub(crate) fn extension(path: &str) -> Option<String> {
    Path::new(path.trim_end_matches(['/', '\\'])).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

/// What to add to the refusal of a file named for a proprietary raster format that only its vendor's
/// SDK reads (`.ecw`, `.sid`), which terrio does not include: how to convert it. Empty for any
/// other name.
pub(crate) fn vendor_sdk_note(path: &str) -> String {
    let format = match extension(path).as_deref() {
        Some("ecw") => "ECW",
        Some("sid") => "MrSID",
        _ => return String::new(),
    };
    format!(
        ": {format} is a proprietary format that needs its vendor's SDK; convert the file to GeoTIFF with software that \
         includes it, such as a GDAL build with the {format} driver"
    )
}

// ---------------------------------------------------------------------------------------------
// Which drivers may open a dataset: GDAL's driver de-registration (`GDALDeregisterDriver`) and the
// allowed drivers of `GDALOpenEx`, for code that opens untrusted files.
// ---------------------------------------------------------------------------------------------

/// The process-wide lists set with [`set_allowed_drivers`], upper case: the rasters', the vectors',
/// then the point clouds'. `None` until the first call for that kind.
static ALLOWED: std::sync::RwLock<AllowLists> = std::sync::RwLock::new([None, None, None]);

/// An allow-list per kind of driver: rasters, vectors, then point clouds.
type AllowLists = [Option<Vec<String>>; 3];

/// A driver name as terrio names it, in upper case. Whitespace around the name is ignored, and
/// GDAL's names for formats terrio names differently are accepted (`JP2OpenJPEG` is `JP2`).
pub fn canonical_driver_name(name: &str) -> String {
    let upper = name.trim().to_ascii_uppercase();
    match upper.as_str() {
        "JP2OPENJPEG" | "JPEG2000" | "JP2KAK" | "JP2ECW" | "JP2MRSID" => "JP2".to_string(),
        _ => upper,
    }
}

/// The slots of [`AllowLists`] a kind names: every one for `None`.
fn allow_list_slots(kind: Option<Kind>) -> &'static [usize] {
    match kind {
        None => &[0, 1, 2],
        Some(Kind::Raster) => &[0],
        Some(Kind::Vector) => &[1],
        Some(Kind::PointCloud) => &[2],
    }
}

/// Restricts the drivers datasets of `kind` may be opened with, process-wide: rasters, vectors,
/// point clouds, or every kind (`None`). It is the counterpart of de-registering GDAL's other
/// drivers, and like a de-registration it lasts for the process: the first call for a kind sets its
/// list, later calls intersect with it, so they narrow it but never re-enable a driver, and lifting
/// a list once set (`drivers: None`) is refused. Names are terrio's or GDAL's. With a restriction, a
/// dataset opens only if every driver its name and its content point to is allowed (see
/// [`check_drivers`]); pointer formats (VRT, STAC, STACIT, Zarr) must be named. The entry points
/// that read a dataset with one driver whatever its name (the multidimensional, VRT, tile archive,
/// caller-fetched and point cloud readers, `LazyRaster::open_tiff` and `from_tiff_bytes`, the GDAL
/// backend) read it only if that driver is allowed: a point cloud by the list of point clouds.
pub fn set_allowed_drivers(drivers: Option<&[&str]>, kind: Option<Kind>) -> crate::Result<()> {
    crate::par::fork_safe();
    let mut lists = ALLOWED.write().unwrap_or_else(|e| e.into_inner());
    narrow_allow_lists(&mut lists, drivers, kind)
}

/// Holds the allow-list's lock across a fork, for [`crate::par`]: the forking thread takes it
/// before the process is copied and lets it go after, so that the child never starts with it held
/// by a thread it does not have.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    crate::par::fork_safe();
    held.push(Box::new(ALLOWED.write().unwrap_or_else(|e| e.into_inner())));
}

/// [`set_allowed_drivers`] on `lists`: sets the list of each kind `kind` names that has none, and
/// intersects the others with `drivers`. Nothing changes when it fails.
fn narrow_allow_lists(lists: &mut AllowLists, drivers: Option<&[&str]>, kind: Option<Kind>) -> crate::Result<()> {
    let slots = allow_list_slots(kind);
    let Some(drivers) = drivers else {
        if slots.iter().any(|&i| lists[i].is_some()) {
            return Err(crate::Error::InvalidArgument(
                "the allowed drivers cannot be lifted once set: like a de-registered GDAL driver, a refused driver stays \
                 refused for the life of the process"
                    .into(),
            ));
        }
        return Ok(());
    };
    let mut names: Vec<String> = Vec::new();
    for name in drivers.iter().map(|n| canonical_driver_name(n)) {
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    for &i in slots {
        lists[i] = Some(match lists[i].take() {
            None => names.clone(),
            Some(set) => set.into_iter().filter(|n| names.contains(n)).collect(),
        });
    }
    Ok(())
}

/// The option that restricts the drivers of every kind (see [`allowed_drivers`]).
pub(crate) const ALLOWED_DRIVERS_OPTION: &str = "TERRIO_ALLOWED_DRIVERS";

/// The drivers a value of `TERRIO_ALLOWED_DRIVERS` names, canonical: none for an empty or blank
/// value, which allows no driver.
fn option_drivers(value: &str) -> Vec<String> {
    value.split(',').map(canonical_driver_name).filter(|n| !n.is_empty()).collect()
}

/// The value a scope of options gives `TERRIO_ALLOWED_DRIVERS` (see [`crate::config::push_scope`]),
/// which only narrows the value outside the scope, `outer`: the drivers of `value` that `outer`
/// allows too, and `outer` itself for a scope that unsets the option.
pub(crate) fn scoped_allowed_drivers(outer: Option<&str>, value: Option<&str>) -> Option<String> {
    match (outer, value) {
        (outer, None) => outer.map(str::to_string),
        (None, value) => value.map(str::to_string),
        (Some(outer), Some(value)) => {
            let outer = option_drivers(outer);
            Some(option_drivers(value).into_iter().filter(|d| outer.contains(d)).collect::<Vec<_>>().join(","))
        }
    }
}

/// The drivers datasets of `kind` may be opened with: its list from [`set_allowed_drivers`] and the
/// comma-separated `TERRIO_ALLOWED_DRIVERS` option (see [`crate::config`]), which applies to every
/// kind; when both are set, a driver must be in both. The option, set but empty or blank, allows
/// no driver; a thread's scope can only narrow it (see [`crate::config::push_scope`]), and the
/// environment's value applies too, should it have been set after the scope. For `None` (a dataset
/// whose kind is not known before it is opened: a raster or a vector, as point clouds are read by
/// readers of their own), a driver must be allowed by the list of each of those kinds it belongs
/// to. `None` when nothing restricts them.
pub fn allowed_drivers(kind: Option<Kind>) -> Option<Vec<String>> {
    crate::par::fork_safe();
    let lists = ALLOWED.read().unwrap_or_else(|e| e.into_inner()).clone();
    let set = match kind {
        Some(Kind::Raster) => lists[0].clone(),
        Some(Kind::Vector) => lists[1].clone(),
        Some(Kind::PointCloud) => lists[2].clone(),
        None => allowed_by_every_kind(&lists),
    };
    // The environment's list applies under a scope too, so it is read again after the scope's. A
    // value that is not UTF-8 is read as empty: it allows no driver, even where part of it names
    // one. Without a scoped value, get_including_empty reads the same environment value;
    // intersecting it again is intentional so both paths use the same restriction logic.
    let environment = std::env::var_os(ALLOWED_DRIVERS_OPTION).map(|v| v.into_string().unwrap_or_default());
    let option = [crate::config::get_including_empty(ALLOWED_DRIVERS_OPTION), environment]
        .into_iter()
        .flatten()
        .map(|v| option_drivers(&v))
        .reduce(|a, b| a.into_iter().filter(|d| b.contains(d)).collect());
    match (set, option) {
        (Some(a), Some(b)) => Some(a.into_iter().filter(|d| b.contains(d)).collect()),
        (a, b) => a.or(b),
    }
}

/// The drivers allowed by the list of every kind they belong to, as GDAL drops a driver that serves
/// both kinds (GPKG) when either kind's de-registration drops it, for a dataset that is a raster or
/// a vector: the list of point clouds, which their own readers judge them by, does not enter. A
/// name terrio lists under neither kind counts as both. `None` when neither kind has a list.
fn allowed_by_every_kind(lists: &AllowLists) -> Option<Vec<String>> {
    let [raster_list, vector_list, _] = lists;
    if raster_list.is_none() && vector_list.is_none() {
        return None;
    }
    let raster: Vec<String> = RasterDriver::ALL.iter().map(|d| canonical_driver_name(d.info().name)).collect();
    let vector: Vec<String> = VectorDriver::ALL.iter().map(|d| canonical_driver_name(d.info().name)).collect();
    let listed = [raster_list, vector_list].into_iter().flatten().flatten();
    let mut names: Vec<String> = raster.iter().chain(&vector).chain(listed).cloned().collect();
    names.sort();
    names.dedup();
    let allows = |list: &Option<Vec<String>>, name: &String| list.as_ref().is_none_or(|l| l.contains(name));
    names.retain(|n| {
        let (is_raster, is_vector) = match (raster.contains(n), vector.contains(n)) {
            (false, false) => (true, true),
            kinds => kinds,
        };
        (!is_raster || allows(raster_list, n)) && (!is_vector || allows(vector_list, n))
    });
    Some(names)
}

/// What a dataset's name and its content say its format is, as upper-case driver names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identified {
    /// The drivers its name points to: a GDAL-style prefix (`STAC:`, `ZARR:`, `NETCDF:`...), a
    /// `.zarr` component, or its extension (several drivers may share one).
    pub by_name: Vec<String>,
    /// The format its content shows, as terrio's readers find it whatever the name: the ENVI or
    /// EHdr header beside a data file, its first bytes, an SRTM tile's name and size, or the Zarr
    /// store a directory holds. Read from local files and archive members (as their extracted copy
    /// is read), and from remote files only when the name points to no driver.
    pub by_content: Option<String>,
}

/// Identifies a dataset's format by its name and its content, without opening it with any driver.
pub fn identify(path: &str) -> Identified {
    let trimmed = path.trim();
    let (location, by_name) = match named_drivers(trimmed) {
        Named::Prefix(driver) => return Identified { by_name: vec![driver.to_string()], by_content: None },
        Named::Name(location, by_name) => (location, by_name),
    };
    // The size of a remote file (as its first request gave it), a subfile, or an archive's member.
    let mut len = None;
    // The tests that look beyond a file's first bytes read an archive's member as its readers
    // do, in the copy they extract: on a private copy of what those tests read.
    let mut member_copy = None;
    let mut name = location.file_name();
    let head = if location.is_local() {
        read_head_local(Path::new(trimmed))
    } else if matches!(location, crate::vfs::Location::Zip { .. }) {
        // A member of an archive, local or remote: read from the archive.
        crate::vfs::member_probe(&location, 1024).and_then(|probe| {
            member_copy = probe.copy;
            probe.file.map(|file| {
                (name, len) = (file.name, Some(file.len));
                file.head
            })
        })
    } else if matches!(location, crate::vfs::Location::Subfile { .. }) {
        // A byte range of a file or URL: read from `offset` only when local or when the name
        // points to no driver (so named remote subfiles cost no extra request before open).
        if location.is_local_backed() || by_name.is_empty() {
            crate::vfs::subfile_head_and_len(&location, 1024).map(|(head, size)| {
                len = Some(size);
                head
            })
        } else {
            None
        }
    } else if by_name.is_empty() {
        read_head_query(trimmed, &location).or_else(|| {
            read_head_remote(&location).map(|(head, size)| {
                len = Some(size);
                head
            })
        })
    } else {
        None
    };
    let local = if location.is_local() { Some(trimmed) } else { member_copy.as_ref().map(crate::vfs::LocalPath::as_str) };
    // A data file with an ENVI or EHdr header beside it, which terrio's raw readers take by that
    // header before anything its first bytes show.
    let labelled = local.and_then(crate::drivers::labelled_raw_driver).map(|driver| canonical_driver_name(driver.name()));
    // An SRTM tile has no signature: its name and size are its content, as GDAL's SRTMHGT driver
    // identifies it, and terrio reads it whatever driver its extension names (`.img`, HFA's).
    let by_content = head.as_deref().and_then(|h| sniff_named(h, &by_name)).or_else(|| {
        let tile = match len {
            Some(len) => crate::drivers::hgt::is_tile(&name, len, head.as_deref().unwrap_or_default()),
            None => location.is_local() && crate::drivers::hgt::is_hgt(Path::new(trimmed)),
        };
        tile.then_some("SRTMHGT")
    });
    // A directory holding a Zarr store or array: terrio's Zarr reader takes it by this layout
    // whatever its name.
    #[cfg(feature = "zarr")]
    let by_content = by_content.or_else(|| local.is_some_and(|p| crate::drivers::zarr::is_zarr(Path::new(p))).then_some("ZARR"));
    Identified { by_name, by_content: labelled.or_else(|| by_content.map(str::to_string)) }
}

/// Identifies a dataset given as bytes by its name and its first bytes, as [`identify`] does a
/// file.
pub fn identify_bytes(name: &str, bytes: &[u8]) -> Identified {
    match named_drivers(name.trim()) {
        Named::Prefix(driver) => Identified { by_name: vec![driver.to_string()], by_content: None },
        Named::Name(_, by_name) => {
            let initial = &bytes[..bytes.len().min(1024)];
            let head =
                if inconclusive_xml(initial) { &bytes[..bytes.len().min(crate::inspection::IDENTIFICATION_HEADER_BYTES)] } else { initial };
            let by_content =
                sniff_named(head, &by_name).or_else(|| crate::drivers::hgt::is_hgt_bytes(name.trim(), bytes).then_some("SRTMHGT"));
            Identified { by_name, by_content: by_content.map(str::to_string) }
        }
    }
}

// Bounded prefixes must not assert a format before their JSON/XML root is known.
fn inconclusive_xml(head: &[u8]) -> bool {
    crate::drivers::vector::citygml::is_xml_prefix(head) && crate::drivers::vector::citygml::root_probe(head).is_none()
}

fn sniff_named(head: &[u8], names: &[String]) -> Option<&'static str> {
    let found = sniff(head);
    if matches!(found, Some("GML" | "XML")) && inconclusive_xml(head) {
        return None;
    }
    if found == Some("GEOJSON") && names.iter().any(|n| n == "CITYJSON") {
        let text = String::from_utf8_lossy(head);
        crate::inspection::root_json_type(text.trim_start_matches('\u{feff}').trim_start())?;
    }
    found
}

/// What a dataset's name says its format is.
enum Named {
    /// A GDAL-style prefix (`STAC:`, `ZARR:`...): it names the driver, and nothing is read.
    Prefix(&'static str),
    /// Its location, and the drivers a `.zarr` component or its extension points to.
    Name(crate::vfs::Location, Vec<String>),
}

/// Whether a part of a path names a Zarr store or an Icechunk repository of one: it ends in `.zarr`
/// or `.icechunk`.
pub(crate) fn names_zarr_store(path: &str) -> bool {
    path.split(['/', '\\']).map(str::to_ascii_lowercase).any(|c| c.ends_with(".zarr") || c.ends_with(".icechunk"))
}

/// The drivers a dataset's name points to (see [`Named`]).
fn named_drivers(trimmed: &str) -> Named {
    if crate::drivers::vector::oapif::service_target(trimmed).is_some() {
        return Named::Prefix("OAPIF");
    }
    if crate::drivers::vector::wfs::service_target(trimmed).is_some() {
        return Named::Prefix("WFS");
    }
    let upper = trimmed.to_ascii_uppercase();
    for (prefix, driver) in [
        ("STACIT:", "STACIT"),
        ("STACTA:", "STACTA"),
        ("STAC:", "STAC"),
        ("ZARR:", "ZARR"),
        ("ICECHUNK:", "ZARR"),
        ("NETCDF:", "NETCDF"),
        ("HDF5:", "HDF5"),
        ("HDF4_EOS:", "HDF4"),
        ("HDF4_SDS:", "HDF4"),
        ("HDF4_GR:", "HDF4"),
        ("GPKG:", "GPKG"),
        ("GDAL:", "GDAL"),
        ("MEM:", "MEM"),
        ("ESRIJSON:", "ESRIJSON"),
        ("ESRIPBF:", "ESRIPBF"),
    ] {
        if upper.starts_with(prefix) {
            return Named::Prefix(driver);
        }
    }
    let location = crate::vfs::Location::parse(trimmed);
    let name = location.file_name().to_ascii_lowercase();
    let mut by_name = Vec::new();
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if name.ends_with(".city.json") {
        by_name.push("CITYJSON".to_string());
    } else if names_zarr_store(without_query) {
        by_name.push("ZARR".to_string());
    } else {
        for d in all_drivers() {
            if d.extensions.iter().any(|e| name.ends_with(&format!(".{e}"))) {
                let n = canonical_driver_name(d.name);
                if !by_name.contains(&n) {
                    by_name.push(n);
                }
            }
        }
    }
    if name.ends_with(".gml") && by_name.iter().any(|name| name == "GML") {
        by_name.push("CITYGML".to_string());
    }
    // `.osm.pbf` is OpenStreetMap's alone, as `for_extension` reads it.
    if name.ends_with(".osm.pbf") {
        by_name.retain(|d| d == "OSM");
    }
    // Plain JSON is shared by GeoJSON and CityJSON; the reader chooses by root type.
    if name.ends_with(".json") && by_name.iter().any(|name| name == "GEOJSON") {
        by_name.push("CITYJSON".to_string());
    }
    Named::Name(location, by_name)
}

/// Up to 1024 bytes, extended to the identification bound for an inconclusive XML root.
fn read_head_local(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = vec![0u8; 1024];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    if inconclusive_xml(&buf) {
        let remaining = crate::inspection::IDENTIFICATION_HEADER_BYTES.saturating_sub(buf.len());
        f.take(remaining as u64).read_to_end(&mut buf).ok()?;
    }
    Some(buf)
}

/// The first bytes of a feature-service query, whose server may ignore ranges.
fn read_head_query(path: &str, location: &crate::vfs::Location) -> Option<Vec<u8>> {
    #[cfg(remote)]
    {
        use crate::drivers::vector::{esrijson, featureservice};
        if !featureservice::is_query_url(path) && !crate::drivers::vector::wfs::is_feature_request(path) {
            return None;
        }
        let maximum =
            if crate::drivers::vector::wfs::is_feature_request(path) { crate::http::FIRST_READ } else { esrijson::HEAD_BYTES as u64 };
        featureservice::query_head(&location.remote()?, maximum).ok()
    }
    #[cfg(not(remote))]
    {
        let _ = (path, location);
        None
    }
}

/// Up to 1024 bytes from the start of a remote file, and the file's length.
fn read_head_remote(location: &crate::vfs::Location) -> Option<(Vec<u8>, u64)> {
    #[cfg(remote)]
    {
        // Read as a lazy open reads it, so that the open after this check finds the bytes in the
        // process-wide cache instead of requesting them again.
        crate::http::head_and_len(&location.remote()?, 1024).ok()
    }
    #[cfg(not(remote))]
    {
        let _ = location;
        None
    }
}

/// Whether remote bytes could be a VRT that an opaque fallback would open by content.
/// An unfinished XML prolog is conservative: its root may lie beyond the bounded prefix.
/// An unavailable prefix is unknown, so it must also prevent an opaque retry.
#[cfg(feature = "gdal")]
pub(crate) fn remote_may_be_vrt(path: &str) -> bool {
    let location = crate::vfs::Location::parse(path);
    let head = if matches!(location, crate::vfs::Location::Zip { .. }) {
        crate::vfs::member_head(&location, 1024)
    } else if matches!(location, crate::vfs::Location::Subfile { .. }) {
        crate::vfs::subfile_head_and_len(&location, 1024).map(|(head, _)| head)
    } else {
        read_head_remote(&location).map(|(head, _)| head)
    };
    head.is_none_or(|head| sniff(&head) == Some("VRT") || inconclusive_xml(&head))
}

/// The drivers whose files start with a signature, with what shows it in a file's first bytes: a file
/// named for one of these drivers alone is read only if its first bytes show one of their formats.
/// Each is what terrio's reader of the format requires at the start of a file, or more lenient: a
/// TIFF's, PNG's, JPEG's, JPEG 2000's, GRIB's, WebP's or VRT's start as [`sniff`] finds it, SQLite's
/// header (GeoPackage, MBTiles), netCDF's (classic, or HDF5), HDF5's ([`shows_hdf5`]), an Imagine
/// file's, a DTED file's (any of the labels GDAL accepts, though terrio reads those starting with
/// `UHL1`), a Surfer grid's (text, 6 binary or 7 binary), and an Esri ASCII grid's header
/// ([`shows_ascii_grid`]).
type Signature = fn(&[u8]) -> bool;
const SIGNED_DRIVERS: &[(&str, Signature)] = &[
    ("GTIFF", |h| sniff(h) == Some("GTIFF")),
    ("COG", |h| sniff(h) == Some("GTIFF")),
    ("PNG", |h| sniff(h) == Some("PNG")),
    ("JPEG", |h| sniff(h) == Some("JPEG")),
    ("JP2", |h| sniff(h) == Some("JP2")),
    ("GRIB", |h| sniff(h) == Some("GRIB")),
    ("WEBP", |h| sniff(h) == Some("WEBP")),
    ("VRT", |h| sniff(h) == Some("VRT")),
    ("GPKG", |h| h.starts_with(b"SQLite format 3\0")),
    ("MBTILES", |h| h.starts_with(b"SQLite format 3\0")),
    ("NETCDF", |h| h.starts_with(b"CDF") || shows_hdf5(h)),
    ("HDF5", shows_hdf5),
    ("HFA", |h| h.starts_with(b"EHFA_HEADER_TAG")),
    ("DTED", |h| h.starts_with(b"UHL") || h.starts_with(b"VOL") || h.starts_with(b"HDR")),
    ("GSBG", |h| h.starts_with(b"DSAA") || h.starts_with(b"DSBB") || h.starts_with(b"DSRB")),
    ("AAIGRID", shows_ascii_grid),
];

/// Whether a file's first bytes show an HDF5 file: its signature at 0, or after a user block of
/// 512, 1,024, 2,048... bytes as far as `head` goes, or a user block marked `<HDF_UserBlock>`,
/// whose file GDAL's HDF5 driver takes too.
pub(crate) fn shows_hdf5(head: &[u8]) -> bool {
    if head.starts_with(b"<HDF_UserBlock>") {
        return true;
    }
    let mut offset = 0;
    while offset + 8 <= head.len() {
        if head[offset..offset + 8] == *b"\x89HDF\r\n\x1a\n" {
            return true;
        }
        offset = if offset == 0 { 512 } else { offset * 2 };
    }
    false
}

/// Whether a file's first bytes show an Esri ASCII grid as terrio's reader takes one: its first line
/// that is not blank starts with a header keyword. First bytes that are all blank tell nothing.
fn shows_ascii_grid(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    text.lines().map(str::trim).find(|line| !line.is_empty()).is_none_or(|line| {
        let key = line.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
        crate::drivers::aaigrid::HEADER_KEYS.contains(&key.as_str())
    })
}

/// Checks the first bytes of a remote file (up to [`crate::http::FIRST_READ`] of them) and its
/// length, `len`, before the rest is downloaded, as GDAL decides from its first read whether any
/// driver recognises a file: a file whose name points only to drivers that recognise their files
/// by a signature ([`SIGNED_DRIVERS`]) is refused when its first bytes show none, rather than
/// downloaded whole and refused by the reader: 64 MiB of noise named `.tif` cost 67,174,400 bytes
/// (GDAL 16,384), and a 50,000,000-byte GeoJSON document named `.vrt`, `.nc`, `.webp`, `.h5` or
/// `.gpkg` cost 49,999,930 (GDAL 49,152), `.vrt` under an allow-list of VRT too.
///
/// An SRTM tile has no signature: it is known by its name and size ([`crate::drivers::hgt::is_tile`]),
/// whatever driver its extension names (`N37W120.img`, Imagine's), and read when the SRTMHGT driver
/// is allowed (refused here otherwise, as its reader refuses it once downloaded). A file under a
/// tile's extension that is no tile, by its size (`N38W120.hgt` of 50,000,000 bytes) or by its name
/// (`big.hgt`, `N38W120_v2.hgt`), is refused, as GDAL's SRTMHGT driver does not take it (from its
/// name, or its size by `VSIStatL`) without reading it, unless what it is named for besides takes
/// it: a file named for signed drivers alone (`.img`) by their signatures, as above, any other by
/// what the read takes under its name ([`crate::drivers::takes_lone_file`]). Files named for other
/// drivers, or for none, are not judged here. `name` is the file's name, `shown` how the refusal
/// names it.
///
/// A Surfer 6 grid, which the read takes by its content whatever its name, is refused when the
/// GSBG driver is not allowed, as a local one is, under any name a raster read takes (a raster
/// driver's, or no driver's; a vector driver's name is read by that driver): `big.hgt`, a
/// 50,000,000-byte file starting with a Surfer 6 header, was downloaded whole (2 requests) under an
/// allow-list of SRTMHGT and GTiff and opened as GSBG.
#[cfg(remote)]
pub(crate) fn check_remote_head(name: &str, shown: &str, head: &[u8], len: u64) -> crate::Result<()> {
    let shown = crate::vsi::redact_diagnostic_location(shown);
    if sniff(head) == Some("GSBG") && read_as_raster(name) {
        check_driver_allowed("GSBG", &shown, Kind::Raster)?;
    }
    if crate::drivers::hgt::is_tile(name, len, head) {
        return check_driver_allowed("SRTMHGT", &shown, Kind::Raster);
    }
    let Named::Name(_, by_name) = named_drivers(name) else { return Ok(()) };
    let signed = |driver: &String| SIGNED_DRIVERS.iter().find(|(d, _)| d == driver).map(|(_, signature)| *signature);
    if by_name.is_empty() || !by_name.iter().all(|driver| signed(driver).is_some()) {
        if crate::drivers::hgt::has_tile_extension(name) && !crate::drivers::takes_lone_file(name, head, len) {
            let what = if crate::drivers::hgt::is_tile_name(name) {
                format!("it has {len} bytes, which is no SRTM tile's size")
            } else {
                "its name is no SRTM tile's".to_string()
            };
            return Err(crate::Error::Unsupported(format!(
                "'{shown}' not recognized as being in a supported file format: named for SRTMHGT, {what}"
            )));
        }
        return Ok(());
    }
    if by_name.iter().filter_map(signed).any(|shows| shows(head)) {
        return Ok(());
    }
    let what = match sniff(head) {
        Some(c) => format!("holds {c} data"),
        None => "starts with no signature of its format".to_string(),
    };
    Err(crate::Error::Unsupported(format!(
        "'{shown}' not recognized as being in a supported file format: named for {}, it {what}",
        by_name.join("/")
    )))
}

/// Whether a remote file's first bytes show a GRIB file: for remote files whose name has no GRIB
/// extension (NOAA names its products `gfs.t00z.pgrb2.1p00.f000`), so that they are read by range
/// as named ones are rather than downloaded whole.
pub(crate) fn remote_is_grib(location: &crate::vfs::Location) -> bool {
    read_head_remote(location).is_some_and(|(head, _)| sniff(&head) == Some("GRIB"))
}

/// Whether a `/vsisubfile/` byte range's first bytes show a GRIB file.
pub(crate) fn subfile_is_grib(location: &crate::vfs::Location) -> bool {
    crate::vfs::subfile_head_and_len(location, 1024).is_some_and(|(head, _)| sniff(&head) == Some("GRIB"))
}

/// Whether every whole read of a file named `name` reaches terrio's raster drivers, whatever kind of
/// dataset it opens: a name of a raster driver, or of none (an open of either kind reads a file
/// named for a vector driver with that driver).
#[cfg(remote)]
fn read_as_raster(name: &str) -> bool {
    RasterDriver::for_extension(name).is_some() || matches!(named_drivers(name), Named::Name(_, by_name) if by_name.is_empty())
}

/// The formats [`sniff`] names that terrio reads as rasters under names of theirs (a GeoPackage's
/// or an MBTiles archive's SQLite header, a PMTiles archive's, a STAC document's).
#[cfg(remote)]
const RASTER_CONTENT: &[&str] =
    &["GTIFF", "JP2", "PNG", "JPEG", "WEBP", "GRIB", "NETCDF", "HDF5", "HDF4", "GPKG", "PMTILES", "VRT", "STAC"];

/// The formats [`sniff`] names that terrio reads as vectors under names of theirs.
#[cfg(remote)]
const VECTOR_CONTENT: &[&str] = &[
    "GEOJSON",
    "TOPOJSON",
    "CITYJSON",
    "CITYGML",
    "INTERLIS",
    "ESRIJSON",
    "ESRIPBF",
    "PARQUET",
    "FLATGEOBUF",
    "ESRI SHAPEFILE",
    "KML",
    "GPX",
    "GML",
];

/// Whether terrio reads files of the format [`sniff`] names `format` under names of theirs: as
/// rasters, or, `generic`, as rasters or vectors.
#[cfg(remote)]
pub(crate) fn read_under_own_names(format: &str, generic: bool) -> bool {
    RASTER_CONTENT.contains(&format) || (generic && VECTOR_CONTENT.contains(&format))
}

/// The first bytes of an HDF4 file.
pub(crate) const HDF4_SIGNATURE: &[u8] = &[0x0e, 0x03, 0x13, 0x01];

/// The format a file's first bytes show, as an upper-case driver name.
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    let starts = |p: &[u8]| head.starts_with(p);
    if starts(b"II*\0") || starts(b"MM\0*") || starts(b"II+\0") || starts(b"MM\0+") {
        return Some("GTIFF");
    }
    if starts(b"\0\0\0\x0cjP  \r\n\x87\n") || starts(&[0xFF, 0x4F, 0xFF, 0x51]) {
        return Some("JP2");
    }
    if starts(b"\x89PNG\r\n\x1a\n") {
        return Some("PNG");
    }
    if starts(&[0xFF, 0xD8, 0xFF]) {
        return Some("JPEG");
    }
    if starts(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Some("WEBP");
    }
    if starts(b"GRIB") {
        return Some("GRIB");
    }
    if starts(b"CDF\x01") || starts(b"CDF\x02") || starts(b"CDF\x05") {
        return Some("NETCDF");
    }
    if starts(b"\x89HDF\r\n\x1a\n") {
        return Some("HDF5");
    }
    if starts(HDF4_SIGNATURE) {
        return Some("HDF4");
    }
    if starts(b"SQLite format 3\0") {
        return Some("GPKG");
    }
    // An ERDAS Imagine file: terrio's Imagine reader takes a local file by this header whatever
    // its name.
    if starts(b"EHFA_HEADER_TAG") {
        return Some("HFA");
    }
    // OpenStreetMap PBF: a big-endian header length, then a header blob of type `OSMHeader`. Named
    // here so that `.pbf`, which also names ESRIPBF, is judged by what it holds.
    if let Some(length) = head.get(..4).and_then(|h| h.try_into().ok()).map(u32::from_be_bytes)
        && (1..=65_536).contains(&length)
        && head
            .get(4..(length as usize).saturating_add(4).min(head.len()))
            .is_some_and(|header| header.windows(11).any(|w| w == b"\x0a\x09OSMHeader"))
    {
        return Some("OSM");
    }
    if starts(b"PMTiles") {
        return Some("PMTILES");
    }
    if starts(b"PAR1") {
        return Some("PARQUET");
    }
    if crate::drivers::vector::esripbf::is_esripbf(head) {
        return Some("ESRIPBF");
    }
    if starts(b"fgb\x03") {
        return Some("FLATGEOBUF");
    }
    if starts(&[0x00, 0x00, 0x27, 0x0A]) {
        return Some("ESRI SHAPEFILE");
    }
    // A Surfer 6 binary grid, which terrio's reader takes by its content whatever its name, as
    // GDAL's GSBG driver identifies it.
    if starts(b"DSBB") {
        return Some("GSBG");
    }
    // A GRIB message after a header (a WMO bulletin's, say): GDAL's GRIB driver looks for "GRIB"
    // and an edition (1 or 2) in the first kilobyte.
    if head[..head.len().min(1024)].windows(8).any(|w| &w[..4] == b"GRIB" && (w[7] == 1 || w[7] == 2)) {
        return Some("GRIB");
    }
    if crate::drivers::vector::wfs::is_capabilities(head) {
        return Some("WFS");
    }
    if crate::drivers::vector::citygml::looks_like(head) {
        return Some("CITYGML");
    }
    if crate::drivers::vector::interlis::looks_like(head) {
        return Some("INTERLIS");
    }
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with('<') {
        let lower = text.to_ascii_lowercase();
        return Some(if lower.contains("<vrtdataset") {
            "VRT"
        } else if lower.contains("<kml") {
            "KML"
        } else if lower.contains("<gpx") {
            "GPX"
        } else if lower.contains("gml") {
            "GML"
        } else {
            "XML"
        });
    }
    if text.starts_with('{') || text.starts_with('[') {
        return Some(if crate::inspection::root_json_type(text).as_deref() == Some("CityJSON") {
            "CITYJSON"
        } else if crate::drivers::vector::esrijson::is_esrijson(text.as_bytes()) {
            "ESRIJSON"
        } else if text.contains("\"stac_version\"") {
            "STAC"
        } else if text.contains("\"Topology\"") {
            "TOPOJSON"
        } else {
            "GEOJSON"
        });
    }
    None
}

/// Refuses `path` unless every driver its name points to — at least one of them, when several
/// share its extension — and the format its content shows are in `allowed` (terrio or GDAL names).
/// The content is what [`identify`] finds as terrio's readers find a format whatever the name: the
/// ENVI or EHdr header beside a data file, its first bytes, an SRTM tile's name and size, or the
/// Zarr store a directory holds, in a local file or an archive's member.
/// A dataset whose format neither its name nor its content shows is refused: an allow-list fails
/// closed. Nothing is opened with any driver.
///
/// rasterio's `driver=` asks GDAL to try only those drivers, and GDAL's GTiff driver identifies a
/// TIFF by its first bytes, whatever its name: a local TIFF named `a.jp2` opens with
/// `driver="GTiff"`. It is let through here when GTiff is allowed and its name points to
/// no driver that claims a file by its name before reading it (`opened_as_tiff_by_content`), so
/// that terrio's reader is the GeoTIFF one. The process-wide allow-list (`check_allowed`) keeps
/// the name rule.
pub fn check_drivers(path: &str, allowed: &[String]) -> crate::Result<()> {
    let id = identify(path);
    if opened_as_tiff_by_content(&id, allowed) {
        return Ok(());
    }
    check_identified(path, &id, allowed)?;
    #[cfg(remote)]
    check_remote_tile(path, &id, allowed)?;
    Ok(())
}

/// [`check_drivers`] for a remote file named as an SRTM tile and for a driver `allowed` has
/// (`N37W120.img`, Imagine's, as NASADEM names its tiles), whose content [`identify`] does not
/// read: when `allowed` leaves SRTMHGT out, its first request (made by the open anyway, which then
/// finds it in the process-wide cache) tells whether it is a tile, refused as a local one is.
#[cfg(remote)]
fn check_remote_tile(path: &str, id: &Identified, allowed: &[String]) -> crate::Result<()> {
    let location = crate::vfs::Location::parse(path.trim());
    let name = location.file_name();
    if id.by_content.is_some() || !crate::drivers::hgt::is_tile_name(&name) || allowed.iter().any(|d| canonical_driver_name(d) == "SRTMHGT")
    {
        return Ok(());
    }
    let Some(remote) = location.remote() else { return Ok(()) };
    match crate::http::head_and_len(&remote, crate::http::FIRST_READ) {
        Ok((head, len)) if crate::drivers::hgt::is_tile(&name, len, &head) => {
            check_identified(path, &Identified { by_name: id.by_name.clone(), by_content: Some("SRTMHGT".to_string()) }, allowed)
        }
        _ => Ok(()),
    }
}

/// Whether a dataset whose first bytes show a TIFF, with GTiff among the `allowed` drivers, is
/// opened by terrio's GeoTIFF reader whatever its name says: `LazyRaster::open` reads a TIFF by
/// its content unless a driver that claims files by their name (GRIB by its extension, tile
/// archives, Zarr stores, STAC names) takes it first. Its content is known only for local files
/// and archive members.
fn opened_as_tiff_by_content(id: &Identified, allowed: &[String]) -> bool {
    const BY_NAME: [&str; 7] = ["GRIB", "PMTILES", "MBTILES", "ZARR", "STAC", "STACTA", "STACIT"];
    id.by_content.as_deref() == Some("GTIFF")
        && allowed.iter().any(|a| canonical_driver_name(a) == "GTIFF")
        && !id.by_name.iter().any(|d| BY_NAME.contains(&d.as_str()))
}

/// An allowed list as a refusal names it: `none` for a list that allows nothing.
pub(crate) fn allowed_text(allowed: &[String]) -> String {
    if allowed.is_empty() { "none".to_string() } else { allowed.join(", ") }
}

/// [`check_drivers`] on what [`identify`] or [`identify_bytes`] found for `path`.
fn check_identified(path: &str, id: &Identified, allowed: &[String]) -> crate::Result<()> {
    let allowed: Vec<String> = allowed.iter().map(|n| canonical_driver_name(n)).collect();
    let shown = crate::vsi::redact_diagnostic_location(path);
    if !id.by_name.is_empty() && !id.by_name.iter().any(|d| allowed.contains(d)) {
        return Err(crate::Error::Unsupported(format!(
            "'{shown}': the {} driver is not allowed (allowed: {})",
            id.by_name.join("/"),
            allowed_text(&allowed)
        )));
    }
    if let Some(content) = &id.by_content
        && !allowed.contains(content)
    {
        return Err(crate::Error::Unsupported(format!(
            "'{shown}' holds {content} data, and the {content} driver is not allowed (allowed: {})",
            allowed_text(&allowed)
        )));
    }
    if id.by_name.is_empty() && id.by_content.is_none() {
        return Err(crate::Error::Unsupported(format!("'{shown}': no allowed driver recognises its format")));
    }
    Ok(())
}

/// [`check_drivers`] against the process-wide allowed drivers of `kind` (see [`allowed_drivers`]),
/// when there are any: by name and by content, every path that opens a file (the whole-file
/// readers dispatch by extension) refusing a name that points to a driver the list leaves out.
pub(crate) fn check_allowed(path: &str, kind: Option<Kind>) -> crate::Result<()> {
    match allowed_drivers(kind) {
        Some(list) => {
            // Before `identify`, which requests the start of a query's answer.
            #[cfg(remote)]
            check_query_readable(path, kind, &list)?;
            // A name that points only to drivers the list leaves out is refused whatever the content
            // shows: before `identify` reads it (an archive's member, remote by range requests).
            if let Named::Name(_, by_name) = named_drivers(path.trim())
                && !by_name.is_empty()
            {
                check_identified(path, &Identified { by_name, by_content: None }, &list)?;
            }
            check_identified(path, &identify(path), &list)
        }
        None => Ok(()),
    }
}

/// Refuses `driver` when the process-wide allowed drivers of `kind` leave it out: for a driver
/// that recognises a file by more than its name and first bytes (an SRTM tile, by its name and
/// size, whatever driver its extension names), and for a reader that always opens files with one
/// driver, checked where it opens one. `path` names the dataset in the refusal. Public for the
/// bindings' own readers (Python's `tiff_tags`).
pub fn check_driver_allowed(driver: &str, path: &str, kind: Kind) -> crate::Result<()> {
    match allowed_drivers(Some(kind)) {
        Some(list) if !list.contains(&canonical_driver_name(driver)) => {
            let shown = crate::vsi::redact_diagnostic_location(path);
            Err(crate::Error::Unsupported(format!(
                "'{shown}' holds {driver} data, and the {driver} driver is not allowed (allowed: {})",
                allowed_text(&list)
            )))
        }
        _ => Ok(()),
    }
}

/// The drivers `dataset::open_query` reads the answer to a feature-service query or a WFS
/// GetFeature request with.
#[cfg(remote)]
const QUERY_ANSWER_DRIVERS: [VectorDriver; 4] = [VectorDriver::ESRIJSON, VectorDriver::ESRIPBF, VectorDriver::GeoJSON, VectorDriver::GML];

/// Whether `allowed` lists `driver`.
#[cfg(remote)]
fn lists(allowed: &[String], driver: &str) -> bool {
    allowed.iter().any(|a| canonical_driver_name(a) == canonical_driver_name(driver))
}

/// Whether the allowed vector drivers have one of [`QUERY_ANSWER_DRIVERS`]: without one,
/// `dataset::open_query` could only refuse what a query answers.
#[cfg(remote)]
pub(crate) fn query_answer_allowed() -> bool {
    allowed_drivers(Some(Kind::Vector)).is_none_or(|list| QUERY_ANSWER_DRIVERS.iter().any(|d| lists(&list, d.name())))
}

/// Refuses a feature-service query or WFS GetFeature URL whose name points to no driver before
/// [`identify`] requests the start of its answer, when `allowed` has no driver that could read the
/// answer: none of [`QUERY_ANSWER_DRIVERS`], not the GDAL backend's (with the `gdal` feature it
/// reads what they do not), and, for a dataset of any kind (`kind` `None`), no raster driver, as a
/// raster answer is read as a raster. A raster open is left to identification.
#[cfg(remote)]
fn check_query_readable(path: &str, kind: Option<Kind>, allowed: &[String]) -> crate::Result<()> {
    let url = path.trim();
    let Named::Name(location, by_name) = named_drivers(url) else { return Ok(()) };
    let query = crate::drivers::vector::featureservice::is_query_url(url) || crate::drivers::vector::wfs::is_feature_request(url);
    if !query || !by_name.is_empty() || location.remote().is_none() {
        return Ok(());
    }
    let mut readers: Vec<&str> = QUERY_ANSWER_DRIVERS.iter().map(|d| d.name()).collect();
    if cfg!(feature = "gdal") {
        readers.push(VectorDriver::Gdal.name());
    }
    let raster = match kind {
        Some(Kind::Vector) => false,
        None => RasterDriver::ALL.iter().any(|d| lists(allowed, d.info().name)),
        Some(_) => return Ok(()),
    };
    if raster || readers.iter().any(|name| lists(allowed, name)) {
        return Ok(());
    }
    let shown = crate::vsi::redact_diagnostic_location(url);
    let or_raster = if kind.is_none() { ", or any raster driver" } else { "" };
    Err(crate::Error::Unsupported(format!(
        "'{shown}': the drivers that read its answer ({}{or_raster}) are not allowed (allowed: {})",
        readers.join(", "),
        allowed_text(allowed)
    )))
}

/// [`check_allowed`] for a dataset given as bytes, by its name and its first bytes.
pub(crate) fn check_allowed_bytes(name: &str, bytes: &[u8], kind: Option<Kind>) -> crate::Result<()> {
    match allowed_drivers(kind) {
        Some(list) => check_identified(name, &identify_bytes(name, bytes), &list),
        None => Ok(()),
    }
}

#[cfg(test)]
mod allow_list_tests {
    use super::*;

    fn temp(name: &str, bytes: &[u8]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (dir, path.to_str().unwrap().to_string())
    }

    const VRT: &[u8] = b"<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"><VRTRasterBand dataType=\"Byte\" band=\"1\">\
<SimpleSource><SourceFilename>/vsicurl/http://127.0.0.1:9/x.tif</SourceFilename></SimpleSource></VRTRasterBand></VRTDataset>";

    #[test]
    fn identifies_by_name_and_content() {
        let (_d, tif) = temp("a.tif", b"II*\0\x08\0\0\0");
        assert_eq!(identify(&tif), Identified { by_name: vec!["GTIFF".into(), "COG".into()], by_content: Some("GTIFF".into()) });
        let (_d, vrt) = temp("disguised.tif", VRT);
        assert_eq!(identify(&vrt).by_content.as_deref(), Some("VRT"));
        assert_eq!(identify("STACIT:\"https://x/search\":asset=red").by_name, vec!["STACIT".to_string()]);
        assert_eq!(identify("https://x.blob.core.windows.net/c/a.TIF?sv=1&sig=2").by_name, vec!["GTIFF".to_string(), "COG".to_string()]);
        assert_eq!(identify("https://x/store.zarr/group/b02").by_name, vec!["ZARR".to_string()]);
    }

    #[cfg(feature = "pointcloud")]
    #[test]
    fn ept_is_listed_as_written() {
        assert!(all_drivers().iter().any(|d| d.name == "EPT" && d.read && d.write));
    }

    #[test]
    fn allowed_drivers_refuse_pointer_files_and_unknown_formats() {
        let allowed: Vec<String> = ["GTiff", "COG", "JP2OpenJPEG", "PNG", "JPEG"].iter().map(|s| s.to_string()).collect();
        let (_d, tif) = temp("a.tif", b"II*\0\x08\0\0\0");
        assert!(check_drivers(&tif, &allowed).is_ok());
        let (_d, jp2) = temp("a.jp2", b"\0\0\0\x0cjP  \r\n\x87\nrest");
        assert!(check_drivers(&jp2, &allowed).is_ok(), "GDAL's JP2OpenJPEG name allows terrio's JP2");
        for (name, bytes) in [("pointer.vrt", VRT), ("disguised.tif", VRT), ("no_extension", VRT)] {
            let (_d, p) = temp(name, bytes);
            let err = check_drivers(&p, &allowed).unwrap_err().to_string();
            assert!(err.contains("VRT") || err.contains("not allowed"), "{name}: {err}");
        }
        let (_d, unknown) = temp("blob", b"\x00\x01\x02\x03");
        assert!(check_drivers(&unknown, &allowed).is_err(), "unknown formats fail closed");
        assert!(check_drivers("STAC:\"https://x/item.json\":red", &allowed).is_err());
        let with_vrt: Vec<String> = allowed.iter().cloned().chain(["VRT".to_string()]).collect();
        let (_d, vrt) = temp("pointer.vrt", VRT);
        assert!(check_drivers(&vrt, &with_vrt).is_ok(), "a pointer format opens when named");
    }

    /// GDAL's GTiff driver identifies a TIFF by its content, so `driver="GTiff"` opens a
    /// TIFF named `.jp2` (or `.png`). It does not open other content under a TIFF's name, nor a
    /// TIFF a driver outside the list would claim by its name; the process-wide list keeps the
    /// name rule.
    #[test]
    fn a_forced_gtiff_driver_opens_a_tiff_whatever_its_name() {
        let gtiff = vec!["GTiff".to_string()];
        let tiff = b"II*\0\x08\0\0\0".as_slice();
        for name in ["a.jp2", "a.png", "a.JP2", "asset"] {
            let (_d, p) = temp(name, tiff);
            assert!(check_drivers(&p, &gtiff).is_ok(), "{name}");
        }
        // Content the list does not allow, whatever the name.
        let (_d, jp2) = temp("a.tif", b"\0\0\0\x0cjP  \r\n\x87\nrest");
        assert!(check_drivers(&jp2, &gtiff).is_err());
        let (_d, vrt) = temp("a.tif", VRT);
        assert!(check_drivers(&vrt, &gtiff).is_err());
        // A TIFF named for a driver that claims files by name, and a TIFF with another driver forced.
        for name in ["a.grib2", "a.pmtiles", "a.mbtiles"] {
            let (_d, p) = temp(name, tiff);
            assert!(check_drivers(&p, &gtiff).is_err(), "{name}");
        }
        let (_d, p) = temp("a.jp2", tiff);
        assert!(check_drivers(&p, &["JP2OpenJPEG".to_string()]).is_err());
        let (_d, p) = temp("a.jp2", tiff);
        assert!(check_identified(&p, &identify(&p), &gtiff).is_err(), "the process-wide list keeps the name rule");
    }

    /// Catches a dataset that one of terrio's readers takes by its content or layout whatever its
    /// name passing a list that leaves that reader's driver out: an Imagine file (by its header),
    /// from a path and as bytes, a directory holding a Zarr array, and a data file with an ENVI or
    /// EHdr header beside it, named for allowed drivers.
    #[test]
    fn a_format_a_reader_takes_whatever_its_name_is_identified_by_its_content() {
        let mut imagine = b"EHFA_HEADER_TAG".to_vec();
        imagine.resize(64, 0);
        for (name, driver) in [("a.tif", "GTiff"), ("a.png", "PNG"), ("a.jpg", "JPEG"), ("a.img", "HFA")] {
            let (_d, p) = temp(name, &imagine);
            assert_eq!(identify(&p).by_content.as_deref(), Some("HFA"), "{name}");
            assert_eq!(identify_bytes(name, &imagine).by_content.as_deref(), Some("HFA"), "{name} as bytes");
            let refused = check_drivers(&p, &[driver.to_string()]);
            if driver == "HFA" {
                assert!(refused.is_ok(), "{name}: {refused:?}");
            } else {
                assert!(refused.unwrap_err().to_string().contains("holds HFA data"), "{name}");
                assert!(check_drivers(&p, &[driver.to_string(), "HFA".to_string()]).is_ok(), "{name} with HFA allowed");
            }
        }
        #[cfg(feature = "zarr")]
        {
            let dir = tempfile::tempdir().unwrap();
            for (store, meta) in [("v2.tif", ".zarray"), ("group.tif", ".zgroup"), ("v3.png", "zarr.json")] {
                let path = dir.path().join(store);
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join(meta), "{}").unwrap();
                let p = path.to_str().unwrap();
                assert_eq!(identify(p).by_content.as_deref(), Some("ZARR"), "{store}");
                let err = check_drivers(p, &["GTiff".to_string(), "PNG".to_string()]).unwrap_err().to_string();
                assert!(err.contains("holds ZARR data"), "{store}: {err}");
                assert!(check_drivers(p, &["GTiff".to_string(), "PNG".to_string(), "Zarr".to_string()]).is_ok(), "{store}");
            }
            // A directory that holds no store is not a format by its layout.
            std::fs::create_dir(dir.path().join("plain.tif")).unwrap();
            assert_eq!(identify(dir.path().join("plain.tif").to_str().unwrap()).by_content, None);
        }
        // A data file with an ENVI or EHdr header beside it, named for Imagine or for either
        // labelled driver, is identified by that header.
        let dir = tempfile::tempdir().unwrap();
        for (header, labelled) in [(LABELLED_ENVI, "ENVI"), (LABELLED_EHDR, "EHDR")] {
            for (name, driver) in [("a.img", "HFA"), ("a.dat", "ENVI"), ("a.bil", "EHdr")] {
                let folder = dir.path().join(format!("{labelled}-{name}"));
                std::fs::create_dir(&folder).unwrap();
                std::fs::write(folder.join(name), [0u8; 4]).unwrap();
                std::fs::write(folder.join("a.hdr"), header).unwrap();
                let p = folder.join(name);
                let p = p.to_str().unwrap();
                assert_eq!(identify(p).by_content.as_deref(), Some(labelled), "{labelled} {name}");
                let checked = check_drivers(p, &[driver.to_string()]);
                assert_eq!(checked.is_ok(), canonical_driver_name(driver) == labelled, "{labelled} {name}: {checked:?}");
            }
        }
    }

    const LABELLED_ENVI: &[u8] = b"ENVI\nsamples = 2\nlines = 2\nbands = 1\ndata type = 1\n";
    const LABELLED_EHDR: &[u8] = b"ncols 2\nnrows 2\nnbits 8\n";

    /// Catches an archive's member that its readers take, once extracted, by a header beside it or
    /// by its size or layout, whatever its name, passing a list that leaves their driver out: a
    /// data file with an ENVI or EHdr header, an SRTM tile, and a directory holding a Zarr array.
    /// The member is identified as its extracted copy is.
    #[test]
    fn an_archive_member_is_identified_as_its_extracted_copy_is() {
        let tile = vec![0u8; 1201 * 1201 * 2];
        let members: [(&str, &[u8]); 7] = [
            ("d/a.img", &[0; 4]),
            ("d/a.hdr", LABELLED_ENVI),
            ("d/b.img", &[0; 4]),
            ("d/b.hdr", LABELLED_EHDR),
            ("N37W120.img", &tile),
            ("s.tif/.zarray", b"{}"),
            ("plain.img", &[0; 4]),
        ];
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buf);
        for (name, bytes) in members {
            zip.start_file(name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            std::io::Write::write_all(&mut zip, bytes).unwrap();
        }
        zip.finish().unwrap();
        let (_d, archive) = temp("a.zip", &buf.into_inner());
        for (member, content, driver) in [
            ("d/a.img", Some("ENVI"), "HFA"),
            ("d/b.img", Some("EHDR"), "HFA"),
            ("N37W120.img", Some("SRTMHGT"), "HFA"),
            ("s.tif", cfg!(feature = "zarr").then_some("ZARR"), "GTiff"),
            ("plain.img", None, "HFA"),
        ] {
            let p = format!("/vsizip/{archive}/{member}");
            assert_eq!(identify(&p).by_content.as_deref(), content, "{member}");
            let checked = check_drivers(&p, &[driver.to_string()]);
            match content {
                Some(content) => assert!(checked.unwrap_err().to_string().contains(&format!("holds {content} data")), "{member}"),
                None => assert!(checked.is_ok(), "{member}: {checked:?}"),
            }
        }
    }

    /// Finding 17: a member of a zip archive is identified by its content too, as a file is.
    #[test]
    fn allowed_drivers_see_inside_zip_members() {
        let allowed = vec!["GTIFF".to_string()];
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buf);
        for (name, bytes) in [("x.tif", VRT), ("y.tif", b"II*\0\x08\0\0\0".as_slice())] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut zip, bytes).unwrap();
        }
        zip.finish().unwrap();
        let (_d, archive) = temp("a.zip", &buf.into_inner());
        let err = check_drivers(&format!("/vsizip/{archive}/x.tif"), &allowed).unwrap_err().to_string();
        assert!(err.contains("holds VRT data"), "{err}");
        assert!(check_drivers(&format!("{archive}!x.tif"), &allowed).is_err());
        assert!(check_drivers(&format!("/vsizip/{archive}/y.tif"), &allowed).is_ok(), "a GeoTIFF member is allowed");
    }

    /// A remote archive's member whose name points only to drivers the list leaves out is refused by
    /// that name before any request, as a remote file is: its content could not make it allowed.
    #[cfg(remote)]
    #[test]
    fn a_disallowed_remote_zip_member_is_refused_by_its_name_before_any_request() {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buf);
        zip.start_file("x.fgb", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut zip, b"fgb\x03fgb\0").unwrap();
        zip.finish().unwrap();
        let (base, requests) = crate::http::test_server(buf.into_inner());
        let url = format!("{base}/a.zip!x.fgb");
        let err = crate::config::with_options(&[("TERRIO_ALLOWED_DRIVERS", "GTiff")], || {
            crate::open_vector(&url, &Default::default()).map(|_| ()).unwrap_err().to_string()
        });
        assert!(err.contains("the FLATGEOBUF driver is not allowed"), "{err}");
        assert!(requests.lock().unwrap().is_empty(), "the refused archive was requested");
    }

    #[test]
    fn bytes_are_identified_by_name_and_content() {
        let allowed = vec!["GTIFF".to_string()];
        let tif = b"II*\0\x08\0\0\0".as_slice();
        assert!(check_identified("a.tif", &identify_bytes("a.tif", tif), &allowed).is_ok());
        let err = check_identified("a.tif", &identify_bytes("a.tif", VRT), &allowed).unwrap_err().to_string();
        assert!(err.contains("holds VRT data"), "a disguised pointer file: {err}");
        assert!(check_identified("a.png", &identify_bytes("a.png", tif), &allowed).is_err(), "named PNG");
        assert!(check_identified("blob", &identify_bytes("blob", b"\x00\x01"), &allowed).is_err(), "unknown fails closed");
    }

    /// A Surfer 6 grid (`DSBB`), which terrio's reader takes by its content whatever its name, is
    /// identified so (`sniff` knew no Surfer signature, so a grid named `x.tif` passed as a TIFF's
    /// name alone): refused before it is opened unless GSBG is allowed, by `driver=` and by the
    /// process-wide lists, from a file or bytes.
    #[test]
    fn a_surfer_6_grid_is_identified_by_its_content() {
        let grid = [b"DSBB".as_slice(), &[0u8; 52]].concat();
        assert_eq!(sniff(&grid), Some("GSBG"));
        let (_d, tif) = temp("x.tif", &grid);
        assert_eq!(identify(&tif), Identified { by_name: vec!["GTIFF".into(), "COG".into()], by_content: Some("GSBG".into()) });
        let err = check_drivers(&tif, &["GTiff".to_string()]).unwrap_err().to_string();
        assert_eq!(err, format!("'{tif}' holds GSBG data, and the GSBG driver is not allowed (allowed: GTIFF)"));
        check_drivers(&tif, &["GTiff".to_string(), "GSBG".to_string()]).unwrap();
        let err = check_identified("x.png", &identify_bytes("x.png", &grid), &["PNG".to_string()]).unwrap_err().to_string();
        assert_eq!(err, "'x.png' holds GSBG data, and the GSBG driver is not allowed (allowed: PNG)");
    }

    #[test]
    fn late_json_root_type_is_ambiguous_until_the_driver_is_selected() {
        let bytes = format!(r#"{{"padding":"{}","type":"CityJSON","version":"2.0","transform":{{"scale":[1,1,1],"translate":[0,0,0]}},"vertices":[],"CityObjects":{{}}}}"#, "x".repeat(2000)).into_bytes();
        let id = identify_bytes("late.json", &bytes);
        assert!(id.by_name.contains(&"CITYJSON".to_string()));
        assert_eq!(id.by_content, None);
        let (_dir, path) = temp("late.json", &bytes);
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("CityJSON".to_string()))]));
        let allowed = check_allowed(&path, Some(Kind::Vector));
        let opened = crate::open_vector(&path, &Default::default());
        let bytes_opened = crate::memory::open_vector_bytes(bytes.clone(), "late.json", &Default::default());
        let geojson = format!(r#"{{"padding":"{}","type":"FeatureCollection","features":[]}}"#, "x".repeat(2000));
        let geojson_refused = crate::memory::open_vector_bytes(geojson.into_bytes(), "late.json", &Default::default());
        crate::config::pop_scope();
        allowed.unwrap();
        assert_eq!(opened.unwrap().driver, VectorDriver::CityJSON);
        assert_eq!(bytes_opened.unwrap().driver, VectorDriver::CityJSON);
        assert!(geojson_refused.unwrap_err().to_string().contains("not allowed"));
    }

    #[test]
    fn citygml_after_a_leading_comment_is_not_refused_as_generic_xml() {
        let body = r#"<c:CityModel xmlns:c="http://www.opengis.net/citygml/3.0"/>"#;
        for padding in [4096, crate::inspection::IDENTIFICATION_HEADER_BYTES * 2] {
            let bytes = format!("<!--{}-->{body}", "x".repeat(padding)).into_bytes();
            let id = identify_bytes("late.gml", &bytes);
            assert!(id.by_name.contains(&"CITYGML".to_string()));
            assert_eq!(id.by_content.as_deref(), (padding < crate::inspection::IDENTIFICATION_HEADER_BYTES).then_some("CITYGML"));
            let (_dir, path) = temp("late.gml", &bytes);
            crate::config::push_scope(std::collections::HashMap::from([(
                "TERRIO_ALLOWED_DRIVERS".to_string(),
                Some("CityGML".to_string()),
            )]));
            let allowed = check_allowed(&path, Some(Kind::Vector));
            let opened = crate::open_vector(&path, &Default::default());
            crate::config::pop_scope();
            allowed.unwrap();
            assert_eq!(opened.unwrap().driver, VectorDriver::CityGML);
        }
    }

    #[test]
    fn the_option_restricts_drivers_on_its_thread() {
        assert_eq!(allowed_drivers(None), None);
        crate::config::push_scope(std::collections::HashMap::from([(
            "TERRIO_ALLOWED_DRIVERS".to_string(),
            Some("GTiff, JP2OpenJPEG".to_string()),
        )]));
        assert_eq!(allowed_drivers(None), Some(vec!["GTIFF".to_string(), "JP2".to_string()]));
        assert_eq!(
            allowed_drivers(Some(Kind::Vector)),
            Some(vec!["GTIFF".to_string(), "JP2".to_string()]),
            "the option applies to every kind"
        );
        let (_d, vrt) = temp("pointer.vrt", VRT);
        assert!(check_allowed(&vrt, Some(Kind::Raster)).is_err());
        crate::config::pop_scope();
        assert!(check_allowed(&vrt, Some(Kind::Raster)).is_ok(), "no restriction without the option");
    }

    /// The option's drivers on the calling thread, scoped to `value` (unset for `None`).
    fn scoped(value: Option<&str>) -> Option<Vec<String>> {
        crate::config::push_scope(std::collections::HashMap::from([(ALLOWED_DRIVERS_OPTION.to_string(), value.map(str::to_string))]));
        let allowed = allowed_drivers(None);
        crate::config::pop_scope();
        allowed
    }

    #[test]
    fn the_option_set_but_empty_allows_no_driver() {
        let (_d, tif) = temp("a.tif", b"II*\0\x08\0\0\0");
        for value in ["", " ", ",", " , "] {
            assert_eq!(scoped(Some(value)), Some(Vec::new()), "{value:?}");
            let refused = crate::config::with_options(&[(ALLOWED_DRIVERS_OPTION, value)], || check_allowed(&tif, Some(Kind::Raster)));
            assert!(refused.is_err_and(|e| e.to_string().ends_with("driver is not allowed (allowed: none)")), "{value:?}");
        }
        assert_eq!(scoped(None), None, "unset, it restricts nothing");
    }

    #[test]
    fn a_scope_only_narrows_the_option_outside_it() {
        let names = |n: &[&str]| Some(n.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        crate::config::with_options(&[(ALLOWED_DRIVERS_OPTION, "GTiff, png")], || {
            assert_eq!(allowed_drivers(None), names(&["GTIFF", "PNG"]));
            for (value, allowed) in [
                (Some("PNG, AAIGrid"), names(&["PNG"])),
                (Some("AAIGrid"), names(&[])),
                (Some(""), names(&[])),
                (Some(" "), names(&[])),
                (None, names(&["GTIFF", "PNG"])),
            ] {
                assert_eq!(scoped(value), allowed, "{value:?}");
            }
            // A scope inside a narrower one cannot regain what that one left out.
            let nested = crate::config::with_options(&[(ALLOWED_DRIVERS_OPTION, "PNG,AAIGrid")], || scoped(Some("GTiff,AAIGrid,PNG")));
            assert_eq!(nested, names(&["PNG"]));
            assert_eq!(allowed_drivers(None), names(&["GTIFF", "PNG"]), "the list outside the scopes is as it was");
        });
    }

    #[test]
    fn a_narrowed_option_follows_work_handed_to_another_thread() {
        let (here, there) = crate::config::with_options(&[(ALLOWED_DRIVERS_OPTION, "GTiff,PNG")], || {
            crate::config::with_options(&[(ALLOWED_DRIVERS_OPTION, "PNG,AAIGrid")], || {
                let options = crate::config::ThreadOptions::capture();
                let there = std::thread::spawn(move || crate::config::with_thread_options(options, || allowed_drivers(None)));
                (allowed_drivers(None), there.join().unwrap())
            })
        });
        assert_eq!(here, Some(vec!["PNG".to_string()]));
        assert_eq!(there, here);
    }

    // The process-wide lists last for the process, so these tests run the narrowing on lists of
    // their own; `tests/allow_list.rs` checks the process-wide wiring in a process of its own.

    fn list(names: &[&str]) -> Option<Vec<String>> {
        Some(names.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn a_later_broader_call_narrows_and_never_re_enables() {
        let mut lists: AllowLists = [None, None, None];
        narrow_allow_lists(&mut lists, Some(&["GTiff", "COG", "PNG"]), Some(Kind::Raster)).unwrap();
        assert_eq!(lists, [list(&["GTIFF", "COG", "PNG"]), None, None], "the first call sets the raster list only");
        narrow_allow_lists(&mut lists, Some(&["GTiff", "PNG", "VRT", "JPEG"]), Some(Kind::Raster)).unwrap();
        assert_eq!(lists[0], list(&["GTIFF", "PNG"]), "VRT and JPEG are not re-enabled; COG is dropped");
        narrow_allow_lists(&mut lists, Some(&["GeoJSON", "ESRI Shapefile", "GTiff", "LAS"]), None).unwrap();
        let every = list(&["GEOJSON", "ESRI SHAPEFILE", "GTIFF", "LAS"]);
        assert_eq!(lists, [list(&["GTIFF"]), every.clone(), every], "None narrows every kind");
        narrow_allow_lists(&mut lists, Some(&["LAS", "PLY"]), Some(Kind::PointCloud)).unwrap();
        assert_eq!(lists[2], list(&["LAS"]), "the point cloud list narrows alone; PLY is not added");
        narrow_allow_lists(&mut lists, Some(&[]), Some(Kind::Vector)).unwrap();
        assert_eq!(lists, [list(&["GTIFF"]), list(&[]), list(&["LAS"])], "an empty list refuses every driver of its kind");
    }

    #[test]
    fn lifting_a_set_list_is_refused_and_changes_nothing() {
        let mut lists: AllowLists = [None, None, None];
        narrow_allow_lists(&mut lists, None, None).unwrap();
        assert_eq!(lists, [None, None, None], "lifting no list is a no-op");
        narrow_allow_lists(&mut lists, Some(&["GeoJSON"]), Some(Kind::Vector)).unwrap();
        narrow_allow_lists(&mut lists, None, Some(Kind::Raster)).unwrap();
        narrow_allow_lists(&mut lists, None, Some(Kind::PointCloud)).unwrap();
        narrow_allow_lists(&mut lists, Some(&["E57"]), Some(Kind::PointCloud)).unwrap();
        for kind in [Some(Kind::Vector), Some(Kind::PointCloud), None] {
            let err = narrow_allow_lists(&mut lists, None, kind).unwrap_err().to_string();
            assert!(err.contains("cannot be lifted"), "{err}");
        }
        assert_eq!(lists, [None, list(&["GEOJSON"]), list(&["E57"])]);
    }

    #[test]
    fn a_dataset_of_unknown_kind_needs_every_kind_of_its_driver() {
        // GPKG serves rasters and vectors: dropped from either list, it is gone for both.
        let lists: AllowLists = [list(&["GTIFF", "PNG", "VRT"]), None, None];
        let both = allowed_by_every_kind(&lists).unwrap();
        for name in ["GTIFF", "PNG", "VRT", "GEOJSON", "ESRI SHAPEFILE"] {
            assert!(both.contains(&name.to_string()), "{name}");
        }
        for name in ["GPKG", "JPEG", "NETCDF", "MBTILES", "STACIT"] {
            assert!(!both.contains(&name.to_string()), "{name}");
        }
        let lists: AllowLists = [list(&["GTIFF", "GPKG", "MEM"]), list(&["GEOJSON"]), None];
        let both = allowed_by_every_kind(&lists).unwrap();
        assert!(both.contains(&"GTIFF".to_string()) && both.contains(&"GEOJSON".to_string()));
        assert!(!both.contains(&"GPKG".to_string()), "the vector list drops GPKG");
        assert!(!both.contains(&"MEM".to_string()), "a name of neither kind needs both lists");
        assert_eq!(allowed_by_every_kind(&[None, None, None]), None);
        // A dataset of unknown kind is a raster or a vector: the point cloud list does not enter.
        assert_eq!(allowed_by_every_kind(&[None, None, list(&["LAS"])]), None);
        let lists: AllowLists = [list(&["GTIFF"]), list(&["GTIFF"]), list(&[])];
        assert_eq!(allowed_by_every_kind(&lists), list(&["GTIFF"]));
    }

    #[cfg(remote)]
    #[test]
    fn a_query_is_refused_unrequested_only_when_no_allowed_driver_could_read_its_answer() {
        let refused = |path: &str, kind: Option<Kind>, allowed: &[&str]| {
            let allowed: Vec<String> = allowed.iter().map(|name| canonical_driver_name(name)).collect();
            check_query_readable(path, kind, &allowed).is_err_and(|e| e.to_string().contains("the drivers that read its answer"))
        };
        for url in [
            "https://example.com/FeatureServer/0/query?where=1%3D1&f=json",
            "https://example.com/FeatureServer/0/query?f=pbf",
            "https://example.com/MapServer/0/query?resultRecordCount=10",
            "https://example.com/wfs?service=WFS&request=GetFeature&typeNames=x",
        ] {
            for driver in ["ESRIJSON", "ESRIPBF", "GeoJSON", "GML"] {
                assert!(!refused(url, Some(Kind::Vector), &[driver]), "{url} with {driver}");
                assert!(!refused(url, None, &[driver]), "{url} with {driver}, any kind");
            }
            for allowed in [&[][..], &["ESRI Shapefile", "FlatGeobuf", "WFS", "OAPIF"][..]] {
                assert!(refused(url, Some(Kind::Vector), allowed), "{url} with {allowed:?}");
                assert!(refused(url, None, allowed), "{url} with {allowed:?}, any kind");
            }
            // A dataset of any kind reads a raster answer as a raster; a raster open is left to
            // identification.
            assert!(refused(url, Some(Kind::Vector), &["GTiff"]), "{url} with GTiff");
            assert!(!refused(url, None, &["GTiff"]), "{url} with GTiff, any kind");
            assert!(!refused(url, Some(Kind::Raster), &[]), "{url}, a raster");
            // The GDAL backend reads what the query drivers do not.
            assert_eq!(refused(url, Some(Kind::Vector), &["GDAL"]), !cfg!(feature = "gdal"), "{url} with GDAL");
        }
        // A name that points to a driver is judged by it, and other URLs and local files by their
        // content.
        for path in [
            "ESRIJSON:https://example.com/FeatureServer/0/query?f=json",
            "https://example.com/layer.fgb?f=json",
            "https://example.com/collections/x/items?f=json",
            "https://example.com/data",
            "/data/x?service=WFS&request=GetFeature",
        ] {
            assert!(!refused(path, Some(Kind::Vector), &[]), "{path}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RasterDriver, canonical_driver_name, sniff};

    /// Each name of a JPEG 2000 driver that the allow-list and `driver=` of a read take as `JP2`
    /// names the `JP2` driver for writing too (`--format`, `Raster.write(driver=...)`), read as the
    /// allow-list reads it: in any case, and without the spaces around it.
    #[test]
    fn jpeg_2000_driver_names_select_the_jp2_writer() {
        for name in ["JP2", "jp2", "JP2OpenJPEG", " jp2openjpeg ", "JPEG2000", "JP2KAK", "JP2ECW", "JP2MrSID"] {
            assert_eq!(canonical_driver_name(name), "JP2", "{name}");
            assert_eq!(RasterDriver::from_name(name), Some(RasterDriver::JP2), "{name}");
        }
    }

    /// The other names select the drivers they selected: terrio's names in any case and the
    /// aliases; a name of no raster driver selects none.
    #[test]
    fn raster_driver_names_and_aliases_select_their_drivers() {
        for (name, driver) in [
            ("GTiff", RasterDriver::GTiff),
            ("geotiff", RasterDriver::GTiff),
            ("TIF", RasterDriver::GTiff),
            ("cog", RasterDriver::Cog),
            ("netCDF", RasterDriver::NetCDF),
            ("nc", RasterDriver::NetCDF),
            ("Surfer", RasterDriver::GSBG),
            ("jpg", RasterDriver::JPEG),
            ("GRIB2", RasterDriver::GRIB),
            ("Zarr", RasterDriver::Zarr),
        ] {
            assert_eq!(RasterDriver::from_name(name), Some(driver), "{name}");
        }
        for name in ["ESRI Shapefile", "JP2X", "OpenJPEG", ""] {
            assert_eq!(RasterDriver::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn a_query_page_naming_other_formats_is_sniffed_as_esrijson() {
        let page = br#"{"fields":[{"name":"Topology","type":"esriFieldTypeString"},{"name":"stac_version","type":"esriFieldTypeString"}],"features":[]}"#;
        assert_eq!(sniff(page), Some("ESRIJSON"));
        assert_eq!(sniff(br#"{"type":"Topology","objects":{}}"#), Some("TOPOJSON"));
        assert_eq!(sniff(br#"{"type":"Feature","stac_version":"1.0.0","geometry":null}"#), Some("STAC"));
    }
}
