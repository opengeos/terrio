// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_raster_tile.rst
// No code is translated from these sources.

//! Directory tiles using the shared incremental renderer.
use terrio::ops::raster_tile::{self as tile, Convention, GridOptions, OverviewSource, TileLimits, TileOptions};

#[derive(clap::Args)]
pub struct Args {
    /// Input raster (local, remote or archive member).
    input: String,
    /// Output directory (must be new unless --resume).
    output: std::path::PathBuf,
    /// WebMercatorQuad, WorldCRS84Quad or raster.
    #[arg(long, default_value = "WebMercatorQuad")]
    tiling_scheme: String,
    #[arg(long)]
    min_zoom: Option<u8>,
    #[arg(long)]
    max_zoom: Option<u8>,
    #[arg(long, default_value_t = 256)]
    tile_size: usize,
    /// Minimum column at maximum zoom.
    #[arg(long)]
    min_x: Option<u64>,
    #[arg(long)]
    max_x: Option<u64>,
    /// Minimum top-origin row at maximum zoom, also with TMS filenames.
    #[arg(long)]
    min_y: Option<u64>,
    #[arg(long)]
    max_y: Option<u64>,
    #[arg(long)]
    no_intersection_ok: bool,
    #[arg(long, default_value = "xyz", value_parser = ["xyz", "tms"])]
    convention: String,
    /// PNG or WEBP (lossless; Byte gray/RGB/palette), or GTiff (retains sample types).
    #[arg(short = 'f', long, default_value = "PNG")]
    format: String,
    #[arg(short = 'r', long, default_value = "cubic")]
    resampling: String,
    /// Resampling of the lower zooms; defaults to --resampling.
    #[arg(long)]
    overview_resampling: Option<String>,
    /// Build each lower-zoom tile from the four tiles below it (tiles), or from the source
    /// (source). Source windows stay one tile in size with `tiles`, for mosaics without overviews
    /// (except when --resume rebuilds a parent from the source).
    #[arg(long, default_value = "tiles", value_parser = ["tiles", "source"])]
    overview_source: String,
    #[arg(long, conflicts_with = "no_alpha")]
    add_alpha: bool,
    #[arg(long)]
    no_alpha: bool,
    #[arg(long, allow_hyphen_values = true)]
    output_nodata: Option<f64>,
    #[arg(long)]
    skip_blank: bool,
    /// Fill missing files; existing tiles are trusted without checking their contents/options.
    #[arg(long)]
    resume: bool,
    #[arg(long, default_value_t = 1_000_000)]
    max_tiles: u64,
    /// Publication companions: none, all, leaflet, openlayers, mapml, stac. Repeat as needed.
    #[arg(long = "webviewer", value_delimiter = ',')]
    webviewer: Vec<String>,
    /// URL of the published tile directory itself.
    #[arg(long)]
    url: Option<String>,
    #[arg(long, default_value = "")]
    title: String,
    #[arg(long, default_value = "")]
    copyright: String,
    /// Read a MapML template containing GDAL-style ${TITLE}, ${URL}, etc.
    #[arg(long)]
    mapml_template: Option<std::path::PathBuf>,
    #[arg(long)]
    kml: bool,
    /// Report grid without reading pixels or creating output.
    #[arg(long)]
    dry_run: bool,
}
pub fn run(args: &Args) -> terrio::Result<()> {
    let options = TileOptions {
        tiling_scheme: args.tiling_scheme.clone(),
        grid: GridOptions {
            tile_size: args.tile_size,
            min_zoom: args.min_zoom,
            max_zoom: args.max_zoom,
            limits: TileLimits { min_x: args.min_x, max_x: args.max_x, min_y: args.min_y, max_y: args.max_y },
            no_intersection_ok: args.no_intersection_ok,
        },
        convention: if args.convention == "tms" { Convention::Tms } else { Convention::Xyz },
        format: args.format.clone(),
        resampling: args.resampling.clone(),
        overview_resampling: args.overview_resampling.clone(),
        overview_source: if args.overview_source == "source" { OverviewSource::Source } else { OverviewSource::Tiles },
        alpha: if args.add_alpha {
            Some(true)
        } else if args.no_alpha {
            Some(false)
        } else {
            None
        },
        output_nodata: args.output_nodata,
        skip_blank: args.skip_blank,
        max_tiles: args.max_tiles,
        publication: terrio::ops::raster_publication::PublicationOptions {
            viewers: args.webviewer.clone(),
            url: args.url.clone(),
            title: args.title.clone(),
            copyright: args.copyright.clone(),
            mapml_template: args.mapml_template.as_deref().map(read_mapml_template).transpose()?,
            kml: args.kml,
        },
    };
    let mut source = super::rasterout::open_lazy(&args.input)?;
    if args.dry_run {
        let (plan, _) = tile::plan(&source.header(), &options)?;
        println!("{}", serde_json::to_string_pretty(&plan).map_err(|e| terrio::Error::InvalidData(e.to_string()))?);
    } else {
        let report = tile::to_directory(&mut source, &options, &args.output, args.resume)?;
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| terrio::Error::InvalidData(e.to_string()))?);
    }
    Ok(())
}

fn read_mapml_template(path: &std::path::Path) -> terrio::Result<String> {
    let limit = terrio::ops::raster_publication::MAX_METADATA as u64;
    super::read_regular_file_string(path, limit, "MapML template").map_err(|err| match err {
        terrio::Error::InvalidArgument(msg) if msg.contains(": larger than ") => {
            terrio::Error::InvalidArgument(format!("MapML template exceeds its {} MiB byte budget: {}", limit >> 20, path.display()))
        }
        other => other,
    })
}

#[cfg(test)]
mod template_tests {
    #[test]
    fn oversized_templates_are_rejected_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge.mapml");
        std::fs::File::create(&huge).unwrap().set_len((terrio::ops::raster_publication::MAX_METADATA + 1) as u64).unwrap();
        let err = super::read_mapml_template(&huge).unwrap_err();
        assert!(err.to_string().contains("template exceeds"), "{err}");

        let ok = dir.path().join("ok.mapml");
        std::fs::write(&ok, "<mapml/>").unwrap();
        assert_eq!(super::read_mapml_template(&ok).unwrap(), "<mapml/>");

        let dir_err = super::read_mapml_template(dir.path()).unwrap_err();
        assert!(dir_err.to_string().contains("not a regular file"), "{dir_err}");
    }
}
