// Written to match the behavior of:
//   rio-stac (https://github.com/developmentseed/rio-stac):
//     rio_stac/scripts/cli.py
// No code is translated from these sources.

//! `terrio stac`: the STAC Item of a raster, as `rio stac` creates it, and of a point cloud, and the
//! validation of STAC documents (`stac_validate.rs`).

use serde_json::Value;
use terrio::stac_item::{
    ItemStatistics, StacItemOptions, create_stac_pointcloud, create_stac_raster, write_stac_pointcloud, write_stac_raster,
};
use terrio::{Error, Result};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
#[command(defer = true, next_display_order = None)]
enum Command {
    /// Create the STAC Item of a point cloud.
    ///
    /// Describes its footprint and date in STAC 1.1, from its header. `--with-pointcloud` adds the
    /// point count, dimensions and statistics, `--with-classification` the points of each class,
    /// `--with-proj` the CRS. Prints the item, or writes it with `-o`.
    #[command(name = "pointcloud")]
    PointCloud(PointCloudArgs),
    /// Create the STAC Item of a raster (like rio stac).
    ///
    /// Describes its footprint, date and bands, with their statistics, in STAC 1.1. `--with-proj`,
    /// `--with-raster` and `--with-eo` add extensions. `--stats sample` estimates the statistics from
    /// a small overview or from blocks spread over the raster, `--stats none` reads only the header.
    /// Prints the item, or writes it with `-o`.
    Raster(RasterArgs),
    /// Validate STAC items, collections and catalogs.
    ///
    /// Validates each document, and each member of a list such as API search results, against the
    /// JSON Schemas of its STAC version and of the extensions it declares; `--check-links` also
    /// checks that its assets exist. Schemas that are not part of terrio are downloaded only with
    /// `--download-schemas`; without it a document that declares one is not valid. The exit status is
    /// 1 when a document is not valid. Needs a build of terrio with the `stac-validate` feature.
    Validate(super::stac_validate::Args),
}

pub fn run(a: Args) -> Result<()> {
    match a.command {
        Command::PointCloud(a) => run_pointcloud(a),
        Command::Raster(a) => run_raster(a),
        Command::Validate(a) => super::stac_validate::run(a),
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RasterStats {
    /// Every pixel, which reads the whole raster: best for elevations and other measurements.
    Exact,
    /// The pixels of a small overview, or of blocks spread over the raster: fast, and enough for
    /// imagery, but the minimum and maximum may be missed.
    Sample,
    /// No statistics: only the header is read.
    None,
}

impl From<RasterStats> for ItemStatistics {
    fn from(s: RasterStats) -> Self {
        match s {
            RasterStats::Exact => Self::Exact,
            RasterStats::Sample => Self::Sample,
            RasterStats::None => Self::None,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PointStats {
    /// Every point, which reads the whole point cloud.
    Exact,
    /// No statistics: only the header is read, but a remote LAS or LAZ that is not COPC is still
    /// downloaded whole.
    None,
}

impl From<PointStats> for ItemStatistics {
    fn from(s: PointStats) -> Self {
        match s {
            PointStats::Exact => Self::Exact,
            PointStats::None => Self::None,
        }
    }
}

#[derive(clap::Args)]
struct RasterArgs {
    /// The raster to describe: a path, URL or cloud object.
    input: String,
    /// When the data were acquired: a date-time, a date, or START/END; UTC without an offset. By
    /// default, the file's ACQUISITIONDATETIME or TIFFTAG_DATETIME.
    #[arg(long, short = 'd', value_name = "DATETIME")]
    datetime: Option<String>,
    /// The bands' statistics: from every pixel, from a sample, or none.
    #[arg(long, value_enum, default_value_t = RasterStats::Exact)]
    stats: RasterStats,
    /// Add the raster extension: the bands' scale, offset and sampling.
    #[arg(long)]
    with_raster: bool,
    /// Add the EO extension: the bands' common names and the cloud cover.
    #[arg(long)]
    with_eo: bool,
    #[command(flatten)]
    item: ItemArgs,
}

#[derive(clap::Args)]
struct PointCloudArgs {
    /// The point cloud (LAS, LAZ, COPC, EPT, PLY, E57) to describe: a path, URL or cloud object.
    input: String,
    /// When the data were acquired: a date-time, a date, or START/END; UTC without an offset. By
    /// default, the GPS times of the points when they are dates, else the header's creation date.
    /// Without statistics, only a COPC header gives the times of the points.
    #[arg(long, short = 'd', value_name = "DATETIME")]
    datetime: Option<String>,
    /// Add the pointcloud extension: the point count, the dimensions and their statistics. Without
    /// it, only the header is read.
    #[arg(long)]
    with_pointcloud: bool,
    /// Add the classification extension: how many points are ground, buildings and each other class.
    /// Every point is read.
    #[arg(long)]
    with_classification: bool,
    /// The dimensions' statistics in the pointcloud extension: from every point (the default), or
    /// none.
    #[arg(long, value_enum)]
    stats: Option<PointStats>,
    #[command(flatten)]
    item: ItemArgs,
}

// The options of any item.
#[derive(clap::Args)]
struct ItemArgs {
    /// The start of the interval the data were acquired in, with --end-datetime. --datetime is then
    /// one time that stands for it, null by default.
    #[arg(long, value_name = "DATETIME", requires = "end_datetime")]
    start_datetime: Option<String>,
    /// The end of that interval. A date is its midnight, UTC, at which the day starts.
    #[arg(long, value_name = "DATETIME", requires = "start_datetime")]
    end_datetime: Option<String>,
    /// The local file to write the item to. A local dataset is linked relative to it. By default,
    /// the item is printed.
    #[arg(short = 'o', long)]
    output: Option<String>,
    /// Replace an existing output.
    #[arg(long, requires = "output")]
    overwrite: bool,
    /// The item's id. By default, the file name without its extension.
    #[arg(long)]
    id: Option<String>,
    /// The id of the collection the item belongs to.
    #[arg(long, short = 'c')]
    collection: Option<String>,
    /// The link to the collection. By default, its id.
    #[arg(long, requires = "collection", value_name = "URL")]
    collection_url: Option<String>,
    /// A property to add to the item (repeat for several). The value is read as JSON, else as text.
    #[arg(long = "property", short = 'p', value_name = "NAME=VALUE")]
    properties: Vec<String>,
    /// The CRS of the coordinates, in place of the file's (when it has none or a wrong one). Nothing
    /// is reprojected.
    #[arg(long, value_name = "CRS")]
    a_srs: Option<String>,
    /// Add the projection extension: the CRS, and the grid or bounds in it.
    #[arg(long)]
    with_proj: bool,
    /// The schema URL of another extension to declare (repeat for several).
    #[arg(long = "extension", short = 'e', value_name = "URL")]
    extensions: Vec<String>,
    /// The key of the dataset's asset.
    #[arg(long, short = 'n', default_value = "data")]
    asset_name: String,
    /// The asset's link. By default, the dataset's location, the query of a signed URL (its token)
    /// included.
    #[arg(long, value_name = "HREF")]
    asset_href: Option<String>,
    /// The asset's media type. By default, that of the dataset's format.
    #[arg(long, value_name = "TYPE")]
    asset_media_type: Option<String>,
    /// A role of the asset (repeat for several).
    #[arg(long = "asset-role", value_name = "ROLE", default_value = "data")]
    asset_roles: Vec<String>,
    /// Points to add along each edge of the footprint, whose edges may be curved in longitude and
    /// latitude. None are added in a geographic CRS, whose edges are straight.
    #[arg(long, value_name = "N", default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=10_000))]
    densify_geom: u32,
    /// Round the footprint's coordinates to this many decimals.
    #[arg(long, value_name = "DECIMALS")]
    geom_precision: Option<u8>,
}

type Create = fn(&str, &StacItemOptions) -> Result<Value>;
type Write = fn(&str, &str, &StacItemOptions) -> Result<Value>;

fn run_raster(a: RasterArgs) -> Result<()> {
    let options =
        StacItemOptions { datetime: a.datetime, statistics: a.stats.into(), raster: a.with_raster, eo: a.with_eo, ..Default::default() };
    create_item(&a.input, options, a.item, create_stac_raster, write_stac_raster)
}

fn run_pointcloud(a: PointCloudArgs) -> Result<()> {
    if matches!(a.stats, Some(PointStats::Exact)) && !a.with_pointcloud && !a.with_classification {
        return Err(Error::InvalidArgument("--stats exact is of the pointcloud extension: add --with-pointcloud".into()));
    }
    let options = StacItemOptions {
        datetime: a.datetime,
        statistics: a.stats.map(Into::into).unwrap_or_default(),
        pointcloud: a.with_pointcloud,
        classification: a.with_classification,
        ..Default::default()
    };
    create_item(&a.input, options, a.item, create_stac_pointcloud, write_stac_pointcloud)
}

/// Creates or writes the item with the options of its kind of data, `kind`, and those of any item.
fn create_item(input: &str, kind: StacItemOptions, a: ItemArgs, create: Create, write: Write) -> Result<()> {
    let mut properties = serde_json::Map::new();
    for property in &a.properties {
        let (name, value) = property
            .split_once('=')
            .filter(|(name, _)| !name.is_empty())
            .ok_or_else(|| Error::InvalidArgument(format!("'{property}' is not NAME=VALUE")))?;
        properties.insert(name.into(), serde_json::from_str(value).unwrap_or_else(|_| value.into()));
    }
    let options = StacItemOptions {
        id: a.id,
        start_datetime: a.start_datetime,
        end_datetime: a.end_datetime,
        collection: a.collection,
        collection_url: a.collection_url,
        properties,
        assign_srs: super::srs(&a.a_srs)?,
        projection: a.with_proj,
        extensions: a.extensions,
        asset_name: a.asset_name,
        asset_href: a.asset_href,
        asset_media_type: a.asset_media_type,
        asset_roles: a.asset_roles,
        densify: a.densify_geom as usize,
        precision: a.geom_precision,
        ..kind
    };
    // Written to standard output, the item is in no folder that its links could be relative to.
    let Some(output) = a.output.filter(|output| !super::writes_stdout(output)) else {
        let item = super::quiet(|| create(input, &options))?;
        println!("{}", serde_json::to_string_pretty(&item).map_err(|e| Error::InvalidData(e.to_string()))?);
        return Ok(());
    };
    if !a.overwrite && std::path::Path::new(&output).exists() {
        let shown = terrio::vfs::shown_local_path(&output);
        return Err(Error::InvalidArgument(format!("'{shown}' already exists: give --overwrite to replace it")));
    }
    super::quiet(|| write(input, &output, &options))?;
    println!("wrote {output}");
    Ok(())
}
