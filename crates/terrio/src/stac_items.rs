// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The STAC Items of several datasets at once ([`create_stac_items`]), written to one file or a
//! folder ([`write_stac_items`]): a GeoJSON ItemCollection, newline-delimited JSON, STAC GeoParquet
//! or an item per file. [`crate::stac_item`] describes each.

use crate::stac_item::{
    ItemStatistics, StacItemOptions, asset_location, check, create_stac_raster, file_stem, is_encoded, link_from, write_whole,
};
use crate::vfs::Location;
use crate::vsi::redact_diagnostic_location;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The rasters read at the same time, and the datasets of which only the header is.
const READ_AT_ONCE: usize = 8;

/// The kind of the datasets described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StacDataset {
    /// Rasters, as [`create_stac_raster`] describes them.
    Raster,
    /// Point clouds, as `create_stac_pointcloud` describes them.
    #[cfg(feature = "pointcloud")]
    #[cfg_attr(docsrs, doc(cfg(feature = "pointcloud")))]
    PointCloud,
}

impl StacDataset {
    /// Creates the item of the dataset at `path`.
    pub fn create(self, path: &str, options: &StacItemOptions) -> Result<Value> {
        match self {
            Self::Raster => create_stac_raster(path, options),
            #[cfg(feature = "pointcloud")]
            Self::PointCloud => crate::stac_item::create_stac_pointcloud(path, options),
        }
    }

    /// How many of `inputs` are read at once by default. A point cloud is read whole on one core, and
    /// in pieces, so as many as there are cores.
    fn jobs(self, inputs: &[String], options: &StacItemOptions) -> usize {
        #[cfg(not(feature = "pointcloud"))]
        let _ = inputs;
        let whole = options.statistics == ItemStatistics::Exact;
        match self {
            // Each uses several cores.
            Self::Raster if whole => READ_AT_ONCE.min(crate::par::threads()),
            Self::Raster => READ_AT_ONCE,
            // An E57 file's points are held in memory, about as large as the file.
            #[cfg(feature = "pointcloud")]
            Self::PointCloud if options.reads_points() => {
                let e57 = |input: &String| input.split(['?', '#']).next().unwrap_or(input).to_ascii_lowercase().ends_with(".e57");
                if inputs.iter().any(e57) { 1 } else { crate::par::threads() }
            }
            #[cfg(feature = "pointcloud")]
            Self::PointCloud => READ_AT_ONCE,
        }
    }
}

/// How several datasets are described.
#[derive(Clone, Copy, Default)]
pub struct StacBatch<'a> {
    /// The datasets read at once. By default, up to 8, or for the statistics of point clouds one per
    /// core, but one at a time with E57 files, each of which is held in memory.
    pub jobs: Option<NonZeroUsize>,
    /// The folder that the datasets are, or will be, published in, such as `https://example.com/dems/`:
    /// each asset's href is this and the dataset's file name. For items of local copies.
    pub asset_base_url: Option<&'a str>,
    /// Called as each dataset is done, from any thread, with how many are and how many there are.
    pub progress: Option<&'a (dyn Fn(usize, usize) + Sync)>,
}

/// How items are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StacItemsFormat {
    /// One item, as a JSON file.
    Item,
    /// An ItemCollection: a GeoJSON FeatureCollection of the items.
    GeoJson,
    /// Newline-delimited JSON: an item per line, as pgstac loads them.
    NdJson,
    /// STAC GeoParquet 1.1: a row per item, with nested assets and links.
    GeoParquet,
    /// A folder with a JSON file per item, named by its id.
    Folder,
}

impl StacItemsFormat {
    /// The format an output's name stands for. A `.json` or `.geojson` file is an ItemCollection for
    /// `several` items, and otherwise the item itself.
    pub fn from_output(output: &str, several: bool) -> Result<Self> {
        if output.ends_with('/') || (cfg!(windows) && output.ends_with('\\')) || Path::new(output).is_dir() {
            return Ok(Self::Folder);
        }
        let extension = Path::new(output).extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
        Ok(match extension.as_str() {
            "parquet" | "geoparquet" => Self::GeoParquet,
            "ndjson" | "jsonl" | "geojsonl" => Self::NdJson,
            _ if !several => Self::Item,
            "json" | "geojson" => Self::GeoJson,
            _ => {
                return Err(Error::InvalidArgument(format!(
                    "'{}' does not name a format for several items: end it with .geojson, .ndjson, .parquet or / (a folder), or give the format",
                    redact_diagnostic_location(output)
                )));
            }
        })
    }
}

impl std::str::FromStr for StacItemsFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "item" => Ok(Self::Item),
            "geojson" => Ok(Self::GeoJson),
            "ndjson" => Ok(Self::NdJson),
            "parquet" => Ok(Self::GeoParquet),
            "folder" => Ok(Self::Folder),
            _ => Err(Error::InvalidArgument(format!("unknown STAC format '{s}': item, geojson, ndjson, parquet or folder"))),
        }
    }
}

/// A dataset that no item was created of.
#[derive(Debug)]
pub struct StacItemFailure {
    /// The dataset, as it was given.
    pub input: String,
    /// Why.
    pub error: Error,
}

/// The items of several datasets, in their order, without those that failed.
#[derive(Debug, Default)]
pub struct StacItems {
    /// The items.
    pub items: Vec<Value>,
    /// The datasets that failed.
    pub failures: Vec<StacItemFailure>,
}

impl StacItems {
    /// The items as an ItemCollection.
    pub fn into_collection(self) -> Value {
        json!({ "type": "FeatureCollection", "features": self.items })
    }
}

/// Creates the items of `inputs`. One that cannot be described does not keep the others from being:
/// it is among [`StacItems::failures`].
pub fn create_stac_items(inputs: &[String], dataset: StacDataset, batch: &StacBatch, options: &StacItemOptions) -> Result<StacItems> {
    check_inputs(inputs, batch, options)?;
    describe(inputs, dataset, batch, options, |_, input| dataset.create(input, &published_options(input, batch, options)?))
}

/// [`create_stac_items`], written to the local file or folder `output`, whose name gives the format
/// by default ([`StacItemsFormat::from_output`]). Local datasets are linked relative to it. A folder
/// is created if it does not exist. Nothing is written when every input fails.
pub fn write_stac_items(
    inputs: &[String],
    output: &str,
    dataset: StacDataset,
    format: Option<StacItemsFormat>,
    overwrite: bool,
    batch: &StacBatch,
    options: &StacItemOptions,
) -> Result<StacItems> {
    check_inputs(inputs, batch, options)?;
    let shown = redact_diagnostic_location(output).into_owned();
    let format = format.map_or_else(|| StacItemsFormat::from_output(output, inputs.len() > 1), Ok)?;
    if format == StacItemsFormat::Item && inputs.len() > 1 {
        return Err(Error::InvalidArgument("the format 'item' is for one dataset: use geojson for several".into()));
    }
    if format == StacItemsFormat::GeoParquet && !cfg!(feature = "parquet") {
        return Err(Error::Unsupported("STAC GeoParquet needs terrio's 'parquet' feature".into()));
    }
    #[cfg(feature = "parquet")]
    if format == StacItemsFormat::GeoParquet {
        crate::stac_geoparquet::check_property_names(options.properties.keys())?;
    }
    let Location::Local(path) = Location::parse(output) else {
        return Err(Error::Unsupported(format!("'{shown}': STAC items are written to a local file or folder")));
    };
    let path = crate::relative_link::resolve_output(&path)?;
    let is_folder = format == StacItemsFormat::Folder;
    let folder = if is_folder { path.as_path() } else { path.parent().unwrap_or(Path::new("")) };
    // What would fail after the datasets are read, which can take hours, fails before.
    if is_folder && path.exists() && !path.is_dir() {
        return Err(Error::InvalidArgument(format!("'{shown}' is a file, not a folder")));
    }
    if !is_folder && path.is_dir() {
        return Err(Error::InvalidArgument(format!("'{shown}' is a folder: name a file in it")));
    }
    if !is_folder && !folder.is_dir() {
        return Err(Error::InvalidArgument(format!("the folder of '{shown}' does not exist")));
    }
    let outputs = if is_folder { item_files(inputs, folder, options)? } else { vec![path.clone()] };
    if !overwrite && let Some(existing) = outputs.iter().find(|p| p.exists()) {
        let shown = if is_folder { crate::vfs::shown_local_path(&existing.to_string_lossy()).to_string() } else { shown };
        return Err(Error::InvalidArgument(format!("'{shown}' already exists: overwrite (--overwrite) to replace it")));
    }
    if outputs.iter().any(|p| p.is_symlink()) {
        let mut targets = HashSet::new();
        for output in &outputs {
            if !targets.insert(crate::relative_link::resolve_output(&link_target(output))?) {
                let output = output.to_string_lossy();
                let shown = crate::vfs::shown_local_path(&output);
                return Err(Error::InvalidArgument(format!("'{shown}' is the same file as that of another item, by a symbolic link")));
            }
        }
    }
    for input in inputs {
        // The file itself, also of a name for a part of it (`/vsisubfile/`, `/vsizip/`, a subdataset).
        if let Location::Local(input) = Location::parse(&asset_location(input)).backing()
            && outputs.iter().any(|p| p.exists() && crate::ops::same_file(input, p))
        {
            return Err(Error::InvalidArgument(format!("'{shown}': the output would overwrite the input")));
        }
    }
    // The folders to create, from the innermost.
    let missing: Vec<&Path> = folder.ancestors().take_while(|p| is_folder && !p.as_os_str().is_empty() && !p.exists()).collect();
    if is_folder {
        std::fs::create_dir_all(folder)?;
    }
    let made = describe(inputs, dataset, batch, options, |i, input| {
        let mut options = published_options(input, batch, options)?;
        link_from(folder, input, &mut options);
        let item = dataset.create(input, &options)?;
        if is_folder {
            write_whole(&outputs[i], &pretty(&item)?, overwrite).map_err(|e| not_written(&outputs[i], e))?;
        }
        Ok(item)
    });
    if made.as_ref().map_or(true, |made| made.items.is_empty()) {
        // One that is not empty by now is not removed.
        missing.iter().for_each(|folder| drop(std::fs::remove_dir(folder)));
    }
    let made = made?;
    if made.items.is_empty() || is_folder {
        return Ok(made);
    }
    let bytes = match format {
        StacItemsFormat::Item => pretty(&made.items[0])?,
        #[cfg(feature = "parquet")]
        StacItemsFormat::GeoParquet => crate::stac_geoparquet::to_bytes(&made.items)?,
        StacItemsFormat::NdJson => lines(&made.items, "\n").into_bytes(),
        _ => format!("{{\"type\":\"FeatureCollection\",\"features\":[\n{}]}}\n", lines(&made.items, ",\n")).into_bytes(),
    };
    write_whole(&path, &bytes, overwrite)?;
    Ok(made)
}

/// The file that the symbolic link `path` leads to, which need not exist, or `path` itself.
fn link_target(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // As many as Linux follows.
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else { break };
        path = path.parent().unwrap_or(Path::new("")).join(target);
    }
    path
}

/// The error of an item that was created, but whose file was not.
fn not_written(path: &Path, error: Error) -> Error {
    let kind = if let Error::Io(e) = &error { e.kind() } else { std::io::ErrorKind::Other };
    let shown = crate::vfs::shown_local_path(&path.to_string_lossy()).to_string();
    Error::Io(std::io::Error::new(kind, format!("its item could not be written to '{shown}': {error}")))
}

/// The items, one per line; `separator` ends each line but the last, which ends with a newline.
fn lines(items: &[Value], separator: &str) -> String {
    let mut text = items.iter().map(Value::to_string).collect::<Vec<_>>().join(separator);
    text.push('\n');
    text
}

fn pretty(item: &Value) -> Result<Vec<u8>> {
    let mut text = serde_json::to_vec_pretty(item).map_err(|e| Error::InvalidData(e.to_string()))?;
    text.push(b'\n');
    Ok(text)
}

/// Refuses options that would fail or repeat for every input.
fn check_inputs(inputs: &[String], batch: &StacBatch, options: &StacItemOptions) -> Result<()> {
    check(options)?;
    if let Some(base) = batch.asset_base_url {
        if options.asset_href.is_some() {
            return Err(Error::InvalidArgument("give the asset's href or its base URL, not both".into()));
        }
        if base.is_empty() || base.contains(['?', '#']) {
            return Err(Error::InvalidArgument("the asset's base URL is a folder's, without a query or fragment".into()));
        }
    }
    if inputs.is_empty() {
        return Err(Error::InvalidArgument("no dataset to describe".into()));
    }
    for (what, given) in [("id", options.id.is_some()), ("asset href", options.asset_href.is_some())] {
        if given && inputs.len() > 1 {
            return Err(Error::InvalidArgument(format!("the {what} is that of one dataset, not of {}: leave it out", inputs.len())));
        }
    }
    Ok(())
}

/// The options of the item of `input`, whose asset is in the folder [`StacBatch::asset_base_url`] when
/// there is one.
fn published_options(input: &str, batch: &StacBatch, options: &StacItemOptions) -> Result<StacItemOptions> {
    let mut options = options.clone();
    if let Some(base) = batch.asset_base_url {
        options.asset_href = Some(published(base, &asset_location(input))?);
    }
    Ok(options)
}

/// The URL of the dataset at `location` once it is in the folder `base`. An EPT dataset is a folder.
fn published(base: &str, location: &str) -> Result<String> {
    // `/vsicurl/` is followed by a URL.
    let location = location.trim_start_matches("/vsicurl/");
    let is_url = location.contains("://");
    let encoded = is_encoded(location);
    let path = if encoded { location.split(['?', '#']).next().unwrap_or(location) } else { location };
    let separators: &[char] = if is_url || !cfg!(windows) { &['/'] } else { &['/', '\\'] };
    let mut parts = path.rsplit(separators);
    let mut name = parts.next().unwrap_or_default().to_string();
    if name == "ept.json" {
        let folder = parts.next().filter(|f| !matches!(*f, "" | "." | ".."));
        let folder = folder.ok_or_else(|| Error::InvalidArgument("the EPT dataset's folder has no name: give the asset's href".into()))?;
        name = format!("{folder}/{name}");
    }
    if name.is_empty() {
        return Err(Error::InvalidArgument("a base URL needs a dataset with a file name: give the asset's href".into()));
    }
    let web = ["http://", "https://"].iter().any(|s| base.get(..s.len()).is_some_and(|b| b.eq_ignore_ascii_case(s)));
    if encoded && !web {
        name = crate::vsi::listing::percent_decoded(&name);
    }
    if web && !encoded {
        let mut url = String::new();
        for b in name.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/!$&'()*+,;=:@".contains(&b) {
                url.push(b.into());
            } else {
                url.push_str(&format!("%{b:02X}"));
            }
        }
        name = url;
    }
    Ok(format!("{}/{name}", base.trim_end_matches('/')))
}

/// The files of the items in `folder`, one per input, named by the items' ids.
fn item_files(inputs: &[String], folder: &Path, options: &StacItemOptions) -> Result<Vec<PathBuf>> {
    let mut names = HashSet::new();
    inputs
        .iter()
        .map(|input| {
            let id = options.id.clone().unwrap_or_else(|| file_stem(&asset_location(input)));
            let name: String = id.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
            // Names that differ by case are one file on Windows and macOS.
            if !names.insert(name.to_lowercase()) {
                return Err(Error::InvalidArgument(format!("two datasets have the id '{id}', and would be written to one file")));
            }
            Ok(folder.join(format!("{name}.json")))
        })
        .collect()
}

/// Runs `create` on every input, several at a time, and passes on their warnings in order.
fn describe(
    inputs: &[String],
    dataset: StacDataset,
    batch: &StacBatch,
    options: &StacItemOptions,
    create: impl Fn(usize, &str) -> Result<Value> + Sync,
) -> Result<StacItems> {
    let done = AtomicUsize::new(0);
    let jobs = batch.jobs.map_or_else(|| dataset.jobs(inputs, options), NonZeroUsize::get);
    let results = crate::par::map_waiting(inputs.len(), jobs, |i| {
        let result = crate::warnings::capture(|| create(i, &inputs[i]));
        let done = done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(progress) = batch.progress {
            progress(done, inputs.len());
        }
        Ok(result)
    })?;
    let mut out = StacItems::default();
    for (input, (result, warnings)) in inputs.iter().zip(results) {
        warnings.into_iter().for_each(crate::warnings::warn);
        match result {
            Ok(item) => out.items.push(item),
            Err(error) => out.failures.push(StacItemFailure { input: input.clone(), error }),
        }
    }
    let mut ids = HashSet::new();
    if let Some(item) = out.items.iter().find(|item| !ids.insert(item["id"].as_str())) {
        crate::warnings::warn(format!("STAC: several items have the id {}: ids should be unique in a collection", item["id"]));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_base_url_is_joined_to_the_file_name() {
        for (base, location, href) in [
            ("https://a.com/dems", "tiles/a.tif", "https://a.com/dems/a.tif"),
            ("https://a.com/dems/", "a b#1%.tif", "https://a.com/dems/a%20b%231%25.tif"),
            ("s3://bucket/dems/", "x/a b.tif", "s3://bucket/dems/a b.tif"),
            ("https://a.com", "https://b.com/x/a%20b.tif?sig=1", "https://a.com/a%20b.tif"),
            ("https://a.com", "data/tiles/ept.json", "https://a.com/tiles/ept.json"),
            // The keys of object stores are not encoded, and can have any character.
            ("https://a.com", "s3://b/x/a b#1.tif", "https://a.com/a%20b%231.tif"),
            ("s3://bucket/dems", "https://b.com/a%20b%231.tif?sig=1", "s3://bucket/dems/a b#1.tif"),
            ("s3://bucket/dems", "gs://b/a%20b.tif", "s3://bucket/dems/a%20b.tif"),
            ("https://a.com", "/vsicurl/https://b.com/a%20b.tif?sig=1", "https://a.com/a%20b.tif"),
            ("https://a.com", "/vsis3/b/x/a b#1.tif", "https://a.com/a%20b%231.tif"),
        ] {
            assert_eq!(published(base, location).unwrap(), href);
        }
        assert!(published("https://a.com", "").is_err());
        assert!(published("https://a.com", "ept.json").is_err());
    }

    #[test]
    fn files_are_named_by_the_whole_key_of_an_object() {
        let names = |inputs: &[&str]| -> Vec<String> {
            let inputs: Vec<String> = inputs.iter().map(|i| i.to_string()).collect();
            let files = item_files(&inputs, Path::new(""), &Default::default()).unwrap();
            files.iter().map(|f| f.to_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(&["s3://b/x/a#1.tif", "s3://b/x/a#2.tif", "/vsis3/b/a#3.tif"]), ["a#1.json", "a#2.json", "a#3.json"]);
        assert_eq!(names(&["https://a.com/a.tif?sig=x.y#1", "/vsicurl/https://a.com/b.tif?sig=x.y"]), ["a.json", "b.json"]);
    }

    #[cfg(feature = "pointcloud")]
    #[test]
    fn default_jobs_follow_what_a_dataset_uses() {
        let whole = StacItemOptions { pointcloud: true, ..Default::default() };
        let inputs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let laz = inputs(&["a.laz", "b.laz"]);
        crate::with_thread_limit(2, || {
            let cores = crate::par::threads();
            assert_eq!(StacDataset::PointCloud.jobs(&laz, &whole), cores);
            assert_eq!(StacDataset::Raster.jobs(&laz, &whole), cores);
            assert_eq!(StacDataset::PointCloud.jobs(&inputs(&["a.laz", "https://a.com/b.E57?x=1"]), &whole), 1);
            // Reading headers waits on disks and servers, not on cores.
            assert_eq!(StacDataset::PointCloud.jobs(&laz, &Default::default()), READ_AT_ONCE);
        });
    }

    #[test]
    fn progress_counts_every_dataset() {
        let inputs = ["no1.tif", "no2.tif", "no3.tif"].map(String::from);
        let seen = std::sync::Mutex::new(Vec::new());
        let progress = |done, of| seen.lock().unwrap().push((done, of));
        let batch = StacBatch { progress: Some(&progress), ..Default::default() };
        let made = create_stac_items(&inputs, StacDataset::Raster, &batch, &Default::default()).unwrap();
        assert_eq!(made.failures.len(), 3);
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        assert_eq!(seen, [(1, 3), (2, 3), (3, 3)]);
    }
}
