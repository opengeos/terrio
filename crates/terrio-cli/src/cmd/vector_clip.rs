// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_vector_clip.rst
// No code is translated from these sources.

//! Polygon clipping of vector features.
use super::processing::{VectorInput, VectorOutput};
use terrio::crs::SpatialRef;
use terrio::formats::VectorDriver;
use terrio::ops::vector_clip::{ClipRegion, ClipTemplateOptions};
use terrio::{Error, Result};

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("region").args(["bbox", "geometry", "like"]).required(true)))]
pub struct Args {
    #[command(flatten)]
    input: VectorInput,
    #[command(flatten)]
    output: VectorOutput,
    /// Clip to xmin,ymin,xmax,ymax in the input CRS, unless --bbox-crs is supplied.
    // A fixed 4-tuple, unlike open-ended comma lists, so a second occurrence is an error (Set).
    #[arg(action = clap::ArgAction::Set, long, value_delimiter = ',', allow_hyphen_values = true)]
    bbox: Option<Vec<f64>>,
    /// The CRS of --bbox (EPSG code, WKT, PROJ string or authority:code).
    #[arg(long, requires = "bbox")]
    bbox_crs: Option<String>,
    /// Polygon/multipolygon as WKT (input CRS) or GeoJSON (WGS84 by default).
    #[arg(long)]
    geometry: Option<String>,
    /// The CRS of --geometry, overriding the input's CRS (WKT) or WGS84 (GeoJSON).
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
}

pub fn run(a: Args) -> Result<()> {
    if !a.output.append
        && !a.output.overwrite
        && (std::fs::symlink_metadata(&a.output.output).is_ok() || terrio::vsi::stat(&a.output.output)?.is_some())
    {
        return Err(Error::InvalidArgument("output exists; use --append or --overwrite explicitly".into()));
    }
    let region = if let Some(bbox) = a.bbox {
        ClipRegion::bbox(
            bbox.try_into().map_err(|_| Error::InvalidArgument("bbox needs four coordinates".into()))?,
            a.bbox_crs.as_deref().map(SpatialRef::parse).transpose()?,
        )?
    } else if let Some(text) = a.geometry {
        ClipRegion::parse(&text, a.geometry_crs.as_deref().map(SpatialRef::parse).transpose()?)?
    } else {
        let path = a.like.as_deref().unwrap();
        ClipRegion::from_path(path, &ClipTemplateOptions { layer: a.like_layer, where_clause: a.like_where, sql: a.like_sql })?
    };
    // Of the formats `input_filter` names, only the features near the region are held.
    let spatial_filter = region.input_filter(&a.input.input);
    // Between GeoParquet files, the columns are written as the source stores them: a layer read whole
    // has no lists, Float32 or small integers.
    let driver = a.output.driver()?;
    if driver == Some(VectorDriver::Parquet) && VectorDriver::for_extension(&a.input.input) == driver {
        let options = terrio::stream::ConvertOptions {
            open: terrio::VectorOpenOptions { layers: a.input.layers.clone(), spatial_filter, ..Default::default() },
            translate: terrio::ops::vector_filter::VectorTranslateOptions {
                layer_name: a.output.nln.clone(),
                clip: Some(Box::new(region)),
                ..Default::default()
            },
            write: terrio::VectorWriteOptions { driver, ..Default::default() },
            mode: a.output.mode(),
            ..Default::default()
        };
        return terrio::stream::convert(&a.input.input, &a.output.output, &options);
    }
    let input = a.input.open_dataset_near(spatial_filter)?.into_resolved_layers();
    let layers = input.iter().map(|l| terrio::ops::vector_clip::clip(l, &region)).collect::<Result<Vec<_>>>()?;
    a.output.write(layers)
}
