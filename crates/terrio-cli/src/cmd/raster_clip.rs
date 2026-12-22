// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_raster_clip.rst
// No code is translated from these sources.

//! `terrio raster-clip`.
use super::rasterout::{OutputArgs, open_lazy};
use terrio::crs::SpatialRef;
use terrio::formats::RasterDriver;
use terrio::ops::raster_clip::{ClipExtent, RasterClipOptions, clip_lazy};
use terrio::ops::vector_clip::{ClipRegion, ClipTemplateOptions};
use terrio::{Error, Result};

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("region").args(["bbox", "geometry", "like"]).required(true)))]
pub struct Args {
    /// The input raster.
    input: String,
    /// The output path.
    output: String,
    /// Clip to xmin,ymin,xmax,ymax in the raster's CRS, unless --bbox-crs is supplied.
    #[arg(action = clap::ArgAction::Set, long, value_delimiter = ',', allow_hyphen_values = true)]
    bbox: Option<Vec<f64>>,
    /// The CRS of --bbox (EPSG code, WKT, PROJ string or authority:code).
    #[arg(long, requires = "bbox")]
    bbox_crs: Option<String>,
    /// Polygon/multipolygon as WKT (raster CRS) or GeoJSON (WGS84 by default).
    #[arg(long)]
    geometry: Option<String>,
    /// The CRS of --geometry, overriding the raster's CRS (WKT) or WGS84 (GeoJSON).
    #[arg(long, requires = "geometry")]
    geometry_crs: Option<String>,
    /// Vector template whose polygons are unioned (points and lines are skipped with a warning),
    /// or a raster's rectangular bounds.
    #[arg(long)]
    like: Option<String>,
    #[arg(long, requires = "like")]
    like_layer: Option<String>,
    /// Filter template features with the supported OGR SQL WHERE subset.
    #[arg(long, requires = "like", conflicts_with = "like_sql")]
    like_where: Option<String>,
    /// Query the template with the supported vector SELECT subset.
    #[arg(long, requires = "like")]
    like_sql: Option<String>,
    /// Keep the bounding box of the region instead of masking outside the polygon.
    #[arg(long)]
    only_bbox: bool,
    /// Let the region reach beyond the raster; the outside is nodata, or alpha 0 with --add-alpha.
    #[arg(long)]
    allow_bbox_outside_source: bool,
    /// Add an alpha band that is 0 outside the polygon.
    #[arg(long)]
    add_alpha: bool,
    #[command(flatten)]
    out: OutputArgs,
}

pub fn run(a: Args) -> Result<()> {
    let extent = if let Some(bbox) = a.bbox {
        ClipExtent::Bbox(
            bbox.try_into().map_err(|_| Error::InvalidArgument("bbox needs four coordinates".into()))?,
            a.bbox_crs.as_deref().map(SpatialRef::parse).transpose()?,
        )
    } else if let Some(text) = a.geometry {
        ClipExtent::Region(ClipRegion::parse(&text, a.geometry_crs.as_deref().map(SpatialRef::parse).transpose()?)?)
    } else {
        let path = a.like.as_deref().unwrap();
        ClipExtent::Region(ClipRegion::from_path(
            path,
            &ClipTemplateOptions { layer: a.like_layer, where_clause: a.like_where, sql: a.like_sql },
        )?)
    };
    let o = RasterClipOptions { extent, only_bbox: a.only_bbox, allow_outside: a.allow_bbox_outside_source, add_alpha: a.add_alpha };
    let mut sources = vec![a.input.as_str()];
    sources.extend(a.like.as_deref());
    let (ds, mask) = clip_lazy(&mut open_lazy(&a.input)?, &o)?;
    let mut options = a.out.options()?;
    // As `terrio convert`: only a GeoTIFF or a COG keeps a dataset mask, and nothing is written otherwise.
    if mask.is_some()
        && !matches!(options.driver.or_else(|| RasterDriver::for_extension(&a.output)), Some(RasterDriver::GTiff | RasterDriver::Cog))
    {
        return Err(Error::InvalidArgument("this output format does not preserve dataset masks; write GeoTIFF or COG".into()));
    }
    options.mask = mask;
    options.keep_source_mask(&a.output, &sources);
    terrio::write_raster_dataset(&ds, &a.output, &options)
}
