// Written to match the behavior of:
//   rio-stac (https://github.com/developmentseed/rio-stac):
//     rio_stac/scripts/cli.py
// No code is translated from these sources.

//! `terrio stac`: the STAC Items of rasters, as `rio stac` creates them, and of point clouds, and the
//! validation of STAC documents (`stac_validate.rs`).

use std::io::IsTerminal;
use terrio::stac_item::{ItemStatistics, StacItemOptions};
use terrio::stac_items::{StacBatch, StacDataset, StacItems, StacItemsFormat, create_stac_items, write_stac_items};
use terrio::{Error, Result};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
#[command(defer = true, next_display_order = None)]
enum Command {
    /// Create the STAC Items of point clouds.
    ///
    /// Describes each item's footprint and date in STAC 1.1, from its header. `--with-pointcloud` adds the
    /// point count, dimensions and statistics, `--with-classification` the points of each class,
    /// `--with-proj` the CRS. Prints the items, or writes them with `-o` as GeoJSON, NDJSON, STAC
    /// GeoParquet or a folder.
    #[command(name = "pointcloud")]
    PointCloud(PointCloudArgs),
    /// Create the STAC Items of rasters (like rio stac).
    ///
    /// Describes each item's footprint, date and bands, with their statistics, in STAC 1.1. `--with-proj`,
    /// `--with-raster` and `--with-eo` add extensions. `--stats sample` estimates the statistics from
    /// a small overview or from blocks spread over the raster, `--stats none` reads only the header.
    /// Prints the items, or writes them with `-o` as GeoJSON, NDJSON, STAC GeoParquet or a folder.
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
    /// The rasters to describe: paths, URLs or cloud objects. A local file name can have the
    /// wildcards * and ?, and @FILE reads the inputs from a text file, one per line.
    #[arg(required = true)]
    inputs: Vec<String>,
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
    /// The point clouds (LAS, LAZ, COPC, EPT, PLY, E57) to describe: paths, URLs or cloud objects. A
    /// local file name can have the wildcards * and ?, and @FILE reads the inputs from a text file,
    /// one per line.
    #[arg(required = true)]
    inputs: Vec<String>,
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

#[derive(Clone, Copy, clap::ValueEnum)]
enum Format {
    /// One item, as JSON.
    Item,
    /// An ItemCollection: all items in one GeoJSON file.
    Geojson,
    /// An item per line, for loading into a STAC API (pgstac).
    Ndjson,
    /// STAC GeoParquet: a row per item.
    Parquet,
    /// A folder with a JSON file per item, named by its id.
    Folder,
}

impl From<Format> for StacItemsFormat {
    fn from(f: Format) -> Self {
        match f {
            Format::Item => Self::Item,
            Format::Geojson => Self::GeoJson,
            Format::Ndjson => Self::NdJson,
            Format::Parquet => Self::GeoParquet,
            Format::Folder => Self::Folder,
        }
    }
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
    /// The local file or folder to write to. Local datasets are linked relative to it. By default,
    /// the item, or an ItemCollection of several, is printed.
    #[arg(short = 'o', long)]
    output: Option<String>,
    /// The output's format. By default, that of its name: .json or .geojson, .ndjson, .parquet, or a
    /// folder (ending with /).
    #[arg(short = 'f', long, value_enum)]
    format: Option<Format>,
    /// Datasets to read at once. By default up to 8, or for the statistics of point clouds one per
    /// core (E57 files, which are held in memory, one at a time).
    #[arg(short = 'j', long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=1024))]
    jobs: Option<u32>,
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
    /// The URL of the folder the datasets are, or will be, published in: each asset links to it and
    /// its file name. For local copies, of one dataset or many.
    #[arg(long, value_name = "URL", conflicts_with = "asset_href")]
    asset_base_url: Option<String>,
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

fn run_raster(a: RasterArgs) -> Result<()> {
    let options =
        StacItemOptions { datetime: a.datetime, statistics: a.stats.into(), raster: a.with_raster, eo: a.with_eo, ..Default::default() };
    create_items(a.inputs, options, a.item, StacDataset::Raster)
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
    create_items(a.inputs, options, a.item, StacDataset::PointCloud)
}

/// Creates or writes the items with the options of their kind of data, `kind`, and those of any item.
fn create_items(given: Vec<String>, kind: StacItemOptions, a: ItemArgs, dataset: StacDataset) -> Result<()> {
    let inputs = super::expand_file_lists(&given)?;
    // A pattern or list that names one dataset still makes a collection.
    let several = inputs.len() > 1 || inputs != given;
    let format = a.format.map(StacItemsFormat::from);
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
    let jobs = a.jobs.and_then(|n| std::num::NonZeroUsize::new(n as usize));
    // A count of the datasets done, on a terminal, over itself at most ten times a second.
    let shown = std::sync::Mutex::new(None::<(usize, std::time::Instant)>);
    let show = |done: usize, of: usize| {
        let mut shown = shown.lock().unwrap_or_else(|e| e.into_inner());
        // Threads can come here in another order than they were counted.
        if shown.is_none_or(|(last, t)| done > last && (done == of || t.elapsed().as_millis() >= 100)) {
            *shown = Some((done, std::time::Instant::now()));
            eprint!("\r{done} of {of}");
            if done == of {
                // Clears the count, for what follows.
                eprint!("\r{:40}\r", "");
            }
        }
    };
    let progress: Option<&(dyn Fn(usize, usize) + Sync)> = (inputs.len() > 1 && std::io::stderr().is_terminal()).then_some(&show);
    let batch = StacBatch { jobs, asset_base_url: a.asset_base_url.as_deref(), progress };
    // Written to standard output, the items are in no folder that their links could be relative to.
    let output = a.output.as_ref().filter(|output| !super::writes_stdout(output));
    let made = match output {
        Some(output) => {
            let format = format.map_or_else(|| StacItemsFormat::from_output(output, several), Ok)?;
            super::quiet(|| write_stac_items(&inputs, output, dataset, Some(format), a.overwrite, &batch, &options))?
        }
        None if matches!(format, Some(StacItemsFormat::GeoParquet | StacItemsFormat::Folder)) => {
            return Err(Error::InvalidArgument("this format is not printed: give a file or folder as --output".into()));
        }
        None if several && format == Some(StacItemsFormat::Item) => {
            return Err(Error::InvalidArgument("the format 'item' is for one dataset: use geojson for several".into()));
        }
        None => super::quiet(|| create_stac_items(&inputs, dataset, &batch, &options))?,
    };
    let StacItems { items, mut failures } = made;
    // The one dataset's error is the command's.
    if !several && let Some(failure) = failures.pop() {
        return Err(failure.error);
    }
    match output {
        Some(_) if items.is_empty() => {}
        Some(output) if several => println!("wrote {} items to {output}", items.len()),
        Some(output) => println!("wrote {output}"),
        None if format == Some(StacItemsFormat::NdJson) => items.iter().for_each(|item| println!("{item}")),
        None => {
            let single = !several && format != Some(StacItemsFormat::GeoJson);
            let mut made = StacItems { items, failures: Vec::new() };
            let document = if single { made.items.remove(0) } else { made.into_collection() };
            println!("{}", serde_json::to_string_pretty(&document).map_err(|e| Error::InvalidData(e.to_string()))?);
        }
    }
    if !failures.is_empty() {
        eprintln!("{} of {} datasets have no item:", failures.len(), inputs.len());
        for failure in &failures {
            eprintln!(" - {}: {}", terrio::vsi::redact_diagnostic_location(&failure.input), failure.error);
        }
        super::set_exit_code(1);
    }
    Ok(())
}
