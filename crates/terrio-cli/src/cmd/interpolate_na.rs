//! `terrio interpolate-na`.

use super::rasterout::{OutputArgs, open, open_lazy};
use terrio::ops::fill_nodata::raster_mask;
use terrio::ops::interpolate_na::{InterpolateNaMethod, InterpolateNaOptions, interpolate_na};

#[derive(clap::Args)]
pub struct Args {
    /// The input raster.
    input: String,
    /// The output path.
    output: String,
    /// The band to fill, from 1. The output contains only this band.
    #[arg(short = 'b', long, default_value_t = 1)]
    band: usize,
    /// Interpolation: nearest, linear or cubic.
    ///
    /// Linear and cubic write Float64, and leave nodata outside the convex hull of the valid pixels.
    #[arg(long, default_value = "nearest")]
    method: String,
    /// Raster whose band 1 is zero at the pixels to fill and nonzero at valid ones.
    #[arg(long)]
    mask: Option<String>,
    /// Also fill the NaN pixels, whatever the mask and the nodata value say.
    #[arg(long)]
    nan_missing: bool,
    #[command(flatten)]
    out: OutputArgs,
}

pub fn run(a: Args) -> terrio::Result<()> {
    let method = InterpolateNaMethod::parse(&a.method)?;
    let mut input = open_lazy(&a.input)?;
    let (w, h) = (input.width(), input.height());
    let mask = match a.mask.as_deref() {
        Some(path) => Some(raster_mask(&open(path)?, w, h)?),
        None => input.read_mask(terrio::Window::new(0, 0, w, h), None)?,
    };
    let ds = input.read()?;
    let options = InterpolateNaOptions { band: a.band, mask: mask.as_deref(), method, nan_missing: a.nan_missing };
    let mut write_options = a.out.options()?;
    input.keep_source_mask(&mut write_options, &a.output);
    if let Some(mask_path) = &a.mask {
        write_options.keep_source_mask(&a.output, &[mask_path]);
    }
    terrio::write_raster_dataset(&interpolate_na(&ds, &options)?, &a.output, &write_options)
}
