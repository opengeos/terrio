// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Hyperspectral scene inspection, spectral signature extraction and export.

use super::rasterout::parse_bbox;
use terrio::formats::RasterDriver;
use terrio::hyperspectral::{self, OpenOptions, Sensor, SpectralCube, WavelengthMethod};
use terrio::{Error, RasterWriteOptions, Result};

// Shared options for opening a hyperspectral scene.
#[derive(clap::Args)]
pub struct OpenArgs {
    /// Explicit sensor override (emit, pace, neon, prisma, tanager, aviris, enmap, desis, wyvern).
    #[arg(long)]
    pub sensor: Option<String>,
    /// Disable EMIT GLT orthorectification and keep native swath coordinates.
    #[arg(long)]
    pub no_ortho: bool,
    /// Data variable to read (for example Rrs, chlor_a, reflectance).
    #[arg(long)]
    pub variable: Option<String>,
    /// Product variant hint (for example Tanager basic_radiance or ortho_sr).
    #[arg(long)]
    pub product: Option<String>,
    /// Group hint (for example AVIRIS-3/5 reflectance group).
    #[arg(long)]
    pub group: Option<String>,
    /// Companion EnMAP *METADATA.xml path.
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    pub metadata_xml: Option<String>,
    /// Companion Tanager STAC item URL providing eo:bands metadata.
    #[arg(long)]
    pub stac_url: Option<String>,
    /// Inline STAC item JSON or path to a local STAC JSON file providing eo:bands metadata.
    #[arg(long)]
    pub stac_item_json: Option<String>,
    /// Override band center wavelengths in nanometers (comma-separated).
    #[arg(long, value_delimiter = ',')]
    pub band_wavelengths: Vec<f64>,
    /// Override band FWHM values in nanometers (comma-separated).
    #[arg(long, value_delimiter = ',')]
    pub fwhm: Vec<f64>,
}

impl OpenArgs {
    fn to_options(&self) -> Result<OpenOptions> {
        let sensor = self.sensor.as_deref().map(str::parse::<Sensor>).transpose()?;
        let stac_item_json = match self.stac_item_json.as_deref() {
            Some(s) if !s.trim_start().starts_with('{') && std::path::Path::new(s).is_file() => Some(std::fs::read_to_string(s)?),
            Some(s) => Some(s.to_string()),
            None => None,
        };
        Ok(OpenOptions {
            sensor,
            ortho: !self.no_ortho,
            variable: self.variable.clone(),
            product: self.product.clone(),
            group: self.group.clone(),
            wavelengths: (!self.band_wavelengths.is_empty()).then(|| self.band_wavelengths.clone()),
            fwhm: (!self.fwhm.is_empty()).then(|| self.fwhm.clone()),
            stac_item_json,
            metadata_xml: self.metadata_xml.clone(),
            stac_url: self.stac_url.clone(),
        })
    }
}

// Arguments for `terrio hsinfo`.
#[derive(clap::Args)]
pub struct InfoArgs {
    /// Hyperspectral file path or remote URL.
    input: String,
    #[command(flatten)]
    open: OpenArgs,
    /// Print complete metadata (including all wavelengths) as JSON.
    #[arg(long)]
    json: bool,
}

// Arguments for `terrio hsextract`.
#[derive(clap::Args)]
pub struct ExtractArgs {
    /// Hyperspectral file path or remote URL.
    input: String,
    #[command(flatten)]
    open: OpenArgs,
    /// Latitude in WGS 84 degrees (pair with --lon).
    #[arg(long, requires = "lon", conflicts_with_all = ["row", "col"], allow_hyphen_values = true)]
    lat: Option<f64>,
    /// Longitude in WGS 84 degrees (pair with --lat).
    #[arg(long, requires = "lat", conflicts_with_all = ["row", "col"], allow_hyphen_values = true)]
    lon: Option<f64>,
    /// Zero-based row index (pair with --col).
    #[arg(long, requires = "col")]
    row: Option<usize>,
    /// Zero-based column index (pair with --row).
    #[arg(long, requires = "row")]
    col: Option<usize>,
    /// Comma-separated target wavelengths in nanometers.
    #[arg(long, value_delimiter = ',')]
    wavelengths: Vec<f64>,
    /// Wavelength range min,max in nanometers.
    #[arg(long, value_name = "MIN,MAX", conflicts_with = "wavelengths")]
    wavelength_range: Option<String>,
    /// Wavelength matching strategy: nearest (default) or exact.
    #[arg(long, default_value = "nearest")]
    method: String,
    /// Print wavelength_nm,value CSV rows instead of JSON.
    #[arg(long)]
    csv: bool,
}

// Arguments for `terrio hsexport`.
#[derive(clap::Args)]
pub struct ExportArgs {
    /// Hyperspectral file path or remote URL.
    input: String,
    /// Output raster (.tif/.tiff), NetCDF-4 (.nc) or Zarr (.zarr) path.
    output: String,
    #[command(flatten)]
    open: OpenArgs,
    /// Comma-separated target wavelengths in nanometers.
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["wavelength_range", "bands"])]
    wavelengths: Vec<f64>,
    /// Wavelength range min,max in nanometers.
    #[arg(long, value_name = "MIN,MAX", conflicts_with = "bands")]
    wavelength_range: Option<String>,
    /// Comma-separated zero-based band indices.
    #[arg(long, value_delimiter = ',')]
    bands: Vec<usize>,
    /// Wavelength matching strategy: nearest (default) or exact.
    #[arg(long, default_value = "nearest")]
    method: String,
    /// Spatial crop bounding box xmin,ymin,xmax,ymax in the cube CRS.
    #[arg(long, value_name = "XMIN,YMIN,XMAX,YMAX", allow_hyphen_values = true)]
    bbox: Option<String>,
    /// Output format override: GTiff, COG, NetCDF or Zarr.
    #[arg(short = 'f', long = "format", visible_alias = "of")]
    format: Option<String>,
    /// GeoTIFF/COG compression: NONE, LZW, DEFLATE, PACKBITS or ZSTD.
    #[arg(long)]
    compress: Option<String>,
    /// A dataset metadata item `KEY=VALUE`, set over the output's own (`gdal_translate -mo`;
    /// repeatable, GeoTIFF and COG).
    #[arg(long, visible_alias = "mo", value_name = "KEY=VALUE")]
    metadata: Vec<String>,
}

fn invalid(msg: impl std::fmt::Display) -> Error {
    Error::InvalidArgument(format!("hyperspectral: {msg}"))
}

fn parse_range(spec: &str) -> Result<(f64, f64)> {
    let parts: Vec<f64> = spec
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| invalid(format!("wavelength range '{spec}' must be min,max")))?;
    match parts.as_slice() {
        [a, b] if a.is_finite() && b.is_finite() => Ok((*a, *b)),
        _ => Err(invalid(format!("wavelength range '{spec}' must be min,max"))),
    }
}

fn apply_spectral_selection(
    cube: SpectralCube,
    wavelengths: &[f64],
    wavelength_range: Option<&str>,
    bands: &[usize],
    method: &str,
) -> Result<SpectralCube> {
    if !bands.is_empty() {
        return cube.select_band_indices(bands);
    }
    if !wavelengths.is_empty() {
        let m: WavelengthMethod = method.parse()?;
        return cube.select_wavelengths(wavelengths, m);
    }
    if let Some(spec) = wavelength_range {
        let (lo, hi) = parse_range(spec)?;
        return cube.select_wavelength_range(lo, hi);
    }
    Ok(cube)
}

/// Runs `terrio hsinfo`.
pub fn info(args: InfoArgs) -> Result<()> {
    let cube = hyperspectral::open(&args.input, &args.open.to_options()?)?;
    let summary = cube.info();
    if args.json {
        println!("{}", serde_json::to_string_pretty(&summary).map_err(invalid)?);
        return Ok(());
    }
    println!("Sensor: {}", summary.sensor);
    println!("Variable: {}", summary.variable);
    println!("Shape: {} bands x {} rows x {} cols", summary.bands, summary.rows, summary.cols);
    if let (Some(first), Some(last)) = (summary.wavelengths_nm.first(), summary.wavelengths_nm.last()) {
        println!("Wavelengths: {:.2}..{:.2} nm ({} bands)", first, last, summary.wavelengths_nm.len());
    }
    if let Some(crs) = &summary.crs {
        println!("CRS: {crs}");
    }
    if let Some(gt) = summary.geo_transform {
        println!("GeoTransform: [{}, {}, {}, {}, {}, {}]", gt[0], gt[1], gt[2], gt[3], gt[4], gt[5]);
    }
    if summary.has_swath_coords {
        println!("Georeferencing: 2-D swath latitude/longitude");
    }
    println!("Orthorectified: {}", summary.orthorectified);
    if let Some(nd) = summary.nodata {
        println!("NoData: {nd}");
    }
    Ok(())
}

/// Runs `terrio hsextract`.
pub fn extract(args: ExtractArgs) -> Result<()> {
    let cube = hyperspectral::open(&args.input, &args.open.to_options()?)?;
    let cube = apply_spectral_selection(cube, &args.wavelengths, args.wavelength_range.as_deref(), &[], &args.method)?;
    let profile = match (args.lat, args.lon, args.row, args.col) {
        (Some(lat), Some(lon), None, None) => cube.extract_point(lat, lon)?,
        (None, None, Some(row), Some(col)) => cube.extract_pixel(row, col)?,
        _ => return Err(invalid("specify either --lat and --lon, or --row and --col")),
    };
    if args.csv {
        println!("wavelength_nm,value");
        for (wl, val) in profile.wavelengths_nm.iter().zip(&profile.values) {
            if val.is_nan() {
                println!("{wl},");
            } else {
                println!("{wl},{val}");
            }
        }
    } else {
        println!("{}", serde_json::to_string_pretty(&profile).map_err(invalid)?);
    }
    Ok(())
}

/// Runs `terrio hsexport`.
pub fn export(args: ExportArgs) -> Result<()> {
    let metadata = terrio::ops::vector_edit::parse_metadata_items(&args.metadata)?;
    let mut cube = hyperspectral::open(&args.input, &args.open.to_options()?)?;
    cube = apply_spectral_selection(cube, &args.wavelengths, args.wavelength_range.as_deref(), &args.bands, &args.method)?;
    if let Some(bbox) = &args.bbox {
        let [xmin, ymin, xmax, ymax] = parse_bbox(bbox)?;
        cube = cube.crop_bbox(xmin, ymin, xmax, ymax)?;
    }

    let fmt = args.format.as_deref().map(|s| s.trim().to_ascii_lowercase());
    let ext = std::path::Path::new(&args.output).extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase());

    match fmt.as_deref().or(ext.as_deref()) {
        Some("nc" | "nc4" | "netcdf") => {
            if !metadata.is_empty() {
                return Err(Error::Unsupported("metadata items are written to GeoTIFF and COG files, not NetCDF exports".into()));
            }
            cube.write_netcdf(&args.output)
        }
        Some("zarr") => {
            if !metadata.is_empty() {
                return Err(Error::Unsupported("metadata items are written to GeoTIFF and COG files, not Zarr exports".into()));
            }
            cube.write_zarr(&args.output)
        }
        other => {
            let driver = match other {
                Some("cog") => Some(RasterDriver::Cog),
                Some("gtiff" | "tif" | "tiff") | None => None,
                Some(name) => Some(RasterDriver::from_name(name).ok_or_else(|| invalid(format!("unknown output format '{name}'")))?),
            };
            let opts = RasterWriteOptions { driver, compression: args.compress, metadata, ..Default::default() };
            cube.write_raster(&args.output, &opts)
        }
    }
}
