// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_translate.rst
// No code is translated from these sources.

//! Output options shared by the raster processing commands.

use terrio::formats::RasterDriver;
use terrio::{RasterDataset, RasterWriteOptions};

// How to write an output raster.
#[derive(clap::Args)]
pub struct OutputArgs {
    /// The output format's short name (`GTiff`, `COG`...). By default, chosen from the output's
    /// extension.
    #[arg(short = 'f', long = "format", visible_alias = "of")]
    pub format: Option<String>,
    /// GeoTIFF/COG compression: NONE, LZW, DEFLATE, ZSTD, PACKBITS, LERC, LERC_DEFLATE, LERC_ZSTD, JXL, JPEG, WEBP. GeoPackage tiles: PNG, JPEG.
    #[arg(long)]
    pub compress: Option<String>,
    /// GeoTIFF/COG tile size.
    #[arg(long)]
    pub tile_size: Option<u32>,
    /// Write BigTIFF, whatever `--co BIGTIFF` says (BIGTIFF=YES).
    #[arg(long)]
    pub bigtiff: bool,
    /// A creation option, as GDAL names it: `KEY=VALUE` (GeoTIFF/COG:
    /// BIGTIFF=YES|NO|IF_NEEDED|IF_SAFER; Zarr: FORMAT=ZARR_V2|ZARR_V3; netCDF:
    /// FORMAT=NC|NC2|NC5|NC4|NC4C, COMPRESS=DEFLATE, ZLEVEL=1..9, CHUNKING=YES|NO).
    #[arg(long = "co", value_name = "KEY=VALUE")]
    pub creation_options: Vec<String>,
    /// A dataset metadata item `KEY=VALUE`, set over the output's own (`gdal_translate -mo`;
    /// repeatable, GeoTIFF and COG; `create-raster` also writes items to other formats).
    #[arg(long, visible_alias = "mo", value_name = "KEY=VALUE")]
    pub metadata: Vec<String>,
}

impl OutputArgs {
    /// Parses `--metadata` (`--mo`) `KEY=VALUE` items, rejecting missing `=` or empty keys.
    pub fn metadata_items(&self) -> terrio::Result<Vec<(String, String)>> {
        terrio::ops::vector_edit::parse_metadata_items(&self.metadata)
    }

    /// Refuses `--metadata` (`--mo`) for a virtual raster (`.vrt`) output.
    pub fn refuse_metadata_for_vrt(&self) -> terrio::Result<()> {
        if !self.metadata.is_empty() {
            return Err(terrio::Error::Unsupported(
                "metadata items are written to GeoTIFF and COG files (in a compression terrio encodes), not by the VRT writer".into(),
            ));
        }
        Ok(())
    }

    /// Writes a raster to `path`.
    pub fn write(&self, ds: &RasterDataset, path: &str) -> terrio::Result<()> {
        terrio::write_raster_dataset(ds, path, &self.options()?)
    }

    /// Writes a raster to `path`, keeping `{path}.msk` when it is one of `sources` (directly or
    /// through a VRT).
    pub fn write_from<S: AsRef<str>>(&self, ds: &RasterDataset, path: &str, sources: &[S]) -> terrio::Result<()> {
        let mut options = self.options()?;
        options.keep_source_mask(path, sources);
        terrio::write_raster_dataset(ds, path, &options)
    }

    /// The write options.
    pub fn options(&self) -> terrio::Result<RasterWriteOptions> {
        let driver = self
            .format
            .as_deref()
            .map(|f| RasterDriver::from_name(f).ok_or_else(|| terrio::Error::InvalidArgument(format!("unknown raster format '{f}'"))))
            .transpose()?;
        let creation_options =
            super::convert::key_values(&self.creation_options)?.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let metadata = self.metadata_items()?;
        Ok(RasterWriteOptions {
            driver,
            compression: self.compress.clone(),
            tile_size: self.tile_size,
            bigtiff: self.bigtiff,
            creation_options,
            metadata,
            ..Default::default()
        })
    }
}

/// Opens a raster quietly, for reading by windows (GeoTIFFs are read in place; other formats
/// are read whole).
pub fn open_lazy(path: &str) -> terrio::Result<terrio::LazyRaster> {
    super::quiet(|| terrio::open_raster_lazy(path))
}

/// Whether two paths name the same existing file by their canonical path: a hard link is another
/// file here, which the commands that read the source whole or write a temporary file take.
/// Commands that write the output over the source use `terrio::ops::same_file`.
pub fn same_file(a: &str, b: &str) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Opens a raster quietly.
pub fn open(path: &str) -> terrio::Result<RasterDataset> {
    super::quiet(|| terrio::open_raster(path))
}

pub use super::srs;

/// Parses a bounding box `xmin,ymin,xmax,ymax`, as GDAL's `--bbox` takes it.
pub fn parse_bbox(s: &str) -> terrio::Result<[f64; 4]> {
    let v: Vec<f64> = s
        .split(',')
        .map(|x| x.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|_| terrio::Error::InvalidArgument(format!("bounding box '{s}' is not xmin,ymin,xmax,ymax")))?;
    match v.as_slice() {
        [x0, y0, x1, y1] if x0 < x1 && y0 < y1 => Ok([*x0, *y0, *x1, *y1]),
        _ => Err(terrio::Error::InvalidArgument(format!("bounding box '{s}' is not xmin,ymin,xmax,ymax with xmin < xmax and ymin < ymax"))),
    }
}
