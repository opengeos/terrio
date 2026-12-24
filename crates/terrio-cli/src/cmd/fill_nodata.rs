// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_fillnodata.rst
// No code is translated from these sources.

//! `terrio fill-nodata`.

use super::rasterout::{OutputArgs, open_lazy};
use terrio::ops::fill_nodata::{FillNodataOptions, Interpolation, fill_nodata_lazy, raster_mask_lazy};

#[derive(clap::Args)]
pub struct Args {
    /// The input raster.
    input: String,
    /// The output path.
    output: String,
    /// The band to fill, from 1. The output contains only this band.
    #[arg(short = 'b', long, default_value_t = 1)]
    band: usize,
    /// Maximum search distance in pixels; 0 searches the whole image.
    #[arg(long, alias = "md", default_value_t = 100.0)]
    max_distance: f64,
    /// Interpolation: inv_dist or nearest.
    #[arg(long, alias = "interp", default_value = "inv_dist")]
    interpolation: String,
    /// Number of 3x3 smoothing passes on filled pixels.
    #[arg(long, alias = "si", default_value_t = 0)]
    smoothing_iterations: usize,
    /// Raster whose band 1 is zero at holes and nonzero at valid donor pixels.
    #[arg(long)]
    mask: Option<String>,
    #[command(flatten)]
    out: OutputArgs,
}

pub fn run(a: Args) -> terrio::Result<()> {
    let interpolation = Interpolation::parse(&a.interpolation)?;
    let mut input = open_lazy(&a.input)?;
    let (w, h) = (input.width(), input.height());
    let mask = match a.mask.as_deref() {
        Some(path) => Some(raster_mask_lazy(&mut open_lazy(path)?, w, h)?),
        None => None,
    };
    let mut write_options = a.out.options()?;
    input.keep_source_mask(&mut write_options, &a.output);
    if let Some(mask_path) = &a.mask {
        write_options.keep_source_mask(&a.output, &[mask_path]);
    }
    let options = FillNodataOptions {
        band: a.band,
        mask: mask.as_deref(),
        max_distance: a.max_distance,
        interpolation,
        smoothing_iterations: a.smoothing_iterations,
    };
    let filled = fill_nodata_lazy(&mut input, &options)?;
    drop((input, mask));
    terrio::write_raster_dataset(&filled, &a.output, &write_options)
}
