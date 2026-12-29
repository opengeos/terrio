// Written to match the behavior of GDAL v3.13.4's HDF4 driver, as its output shows. The file format
// is read from the HDF4 Specification and Reference Manual and the HDF-EOS2 Library User's Guide.
// No code is translated.

//! HDF4 files, such as the land products of MODIS (HDF-EOS2): the grids, swaths, scientific datasets
//! and raster images of one are subdatasets, named as GDAL names them:
//!
//! - `HDF4_EOS:EOS_GRID:"file.hdf":grid:field`, with the grid's geotransform and CRS;
//! - `HDF4_EOS:EOS_SWATH:"file.hdf":swath:field`;
//! - `HDF4_SDS:UNKNOWN:"file.hdf":n`, the scientific dataset `n` of a file without grids or swaths;
//! - `HDF4_GR:UNKNOWN:"file.hdf":n`, the raster image `n`.
//!
//! A file GDAL wrote (`HDF4_SDS:GDAL_HDF4:"file.hdf":n`) has its geotransform, its CRS, and the
//! descriptions and nodata of its bands: those of a file with a dataset for each band are of that
//! band, where GDAL gives all the first one's.
//!
//! A file with several subdatasets opens as the first supported subdataset, and lists them all in
//! its metadata. Opening reads the descriptions alone; a window then reads the chunks it covers,
//! several at once, from a local file, memory or a remote file by range.
//!
//! What it reports is what GDAL does (scales and offsets are not applied, `_FillValue` is the
//! nodata of the fields of grids and swaths only), but where GDAL's reading of a file is wrong or
//! missing:
//!
//! - A field of a grid stored columns first (`XDim`, `YDim`) is read with its rows as rows; GDAL
//!   reads its values in the order of the file, as if its rows were first.
//! - A field of four dimensions or more has a band for each combination of the others, in the
//!   order of the file; GDAL 3.13.4 leaves one of the dimensions out.
//! - A field of a swath has the dimensions of the swath's longitudes as rows and columns wherever
//!   they are; GDAL takes some with the bands last for another shape.
//! - The angles among a projection's parameters are packed degrees, minutes and seconds, as GCTP
//!   defines them; GDAL 3.13.4 takes them for radians.
//! - A `_FillValue` that is text and no number, as the `NA` of the quality layers of MOD11, gives
//!   no nodata; GDAL takes it for 0, there the best quality.
//! - Longitudes and latitudes are on WGS 84, as they are in terrio's HDF-EOS5 grids; GDAL says
//!   Clarke 1866 whatever the file does.
//! - The colours of an image stored line by line or one after the other are put together; GDAL reads
//!   them as if they were stored point by point.
//! - The attributes of all raster images together, and the fill value of one, are listed too.
//! - Little-endian numbers and the types of 64-bit integers are read; GDAL refuses them.
//!
//! Tables (`Vdata`), palettes, annotations, images compressed with JPEG and datasets whose values are
//! in another file are not read.

use crate::cancel::Cancellation;
use crate::cog::WindowSource;
use crate::dataset::{BandMetadata, RasterDataset, fallible};
use crate::drivers::common;
use crate::formats::RasterDriver;
use crate::raster::{DataType, RasterData};
use crate::{Error, Result, Window};
use std::path::Path;
use std::sync::Arc;

mod array;
mod chain;
mod coders;
mod element;
mod eos;
mod model;
mod source;
mod szip;
mod table;
#[cfg(test)]
mod tests;
mod values;

use array::{Cache, Number, Wanted};
use eos::Structure;
use model::{Kind, Model, Variable};
use source::Source;
use values::Attribute;

/// The first bytes of every HDF4 file.
pub(crate) const SIGNATURE: &[u8] = crate::formats::HDF4_SIGNATURE;

/// Whether a file starting with `bytes` is an HDF4 file.
pub(crate) fn shows_hdf4(bytes: &[u8]) -> bool {
    bytes.starts_with(SIGNATURE)
}

/// Whether a local file is an HDF4 file.
pub(crate) fn is_hdf4(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && shows_hdf4(&head)
}

/// What a subdataset's name picks in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selected {
    Field { swath: bool, parent: String, name: String },
    Data(usize),
    Image(usize),
}

/// The parts of a name between colons, the ones in quotes without them. A quoted part goes on to
/// its closing quote.
fn parts(name: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = Some(name);
    while let Some(part) = rest {
        let quoted = part.strip_prefix('"').and_then(|p| p.split_once('"')).filter(|(_, r)| r.is_empty() || r.starts_with(':'));
        let (part, more) = match quoted {
            Some((part, more)) => (part, more.strip_prefix(':')),
            None => part.split_once(':').map_or((part, None), |(part, more)| (part, Some(more))),
        };
        out.push(part);
        rest = more;
    }
    out
}

/// Parses GDAL's names of subdatasets (see the module's documentation), the parts quoted or not:
/// the file, and what is picked in it.
pub(crate) fn parse_subdataset(name: &str) -> Option<(String, Selected)> {
    let (driver, rest) = name.split_once(':')?;
    let count = match driver.to_ascii_uppercase().as_str() {
        "HDF4_EOS" => 2,
        "HDF4_SDS" | "HDF4_GR" => 1,
        _ => return None,
    };
    // `EOS_GRID`, or a word for what made the file.
    let (kind, rest) = rest.split_once(':')?;
    let all = parts(rest);
    let (file, selectors) = all.split_at_checked(all.len().checked_sub(count)?)?;
    let file = file.join(":");
    if file.is_empty() {
        return None;
    }
    let selected = match selectors {
        [parent, name] => {
            let swath = match kind.to_ascii_uppercase().as_str() {
                "EOS_GRID" => false,
                "EOS_SWATH" | "EOS_SWATH_GEOL" => true,
                _ => return None,
            };
            Selected::Field { swath, parent: (*parent).to_owned(), name: (*name).to_owned() }
        }
        [n] if driver.eq_ignore_ascii_case("HDF4_SDS") => Selected::Data(n.parse().ok()?),
        [n] => Selected::Image(n.parse().ok()?),
        _ => return None,
    };
    Some((file, selected))
}

/// Where the pixels of a subdataset are in its array.
#[derive(Debug, Clone)]
struct Layout {
    /// For each dimension of the array, where the subdataset starts and its size there.
    start: Vec<usize>,
    count: Vec<usize>,
    /// The dimensions of the columns, the rows and the bands: for several of those, the last one
    /// varies fastest from band to band.
    x: usize,
    y: Option<usize>,
    bands: Vec<usize>,
}

impl Layout {
    /// The layout of a whole array whose columns and rows are along these dimensions.
    fn of(shape: &[usize], x: usize, y: Option<usize>) -> Self {
        let bands = (0..shape.len()).filter(|&d| d != x && Some(d) != y).collect();
        Self { start: vec![0; shape.len()], count: shape.to_vec(), x, y, bands }
    }

    /// The layout GDAL gives a dataset whose dimensions say nothing: the last two of two
    /// dimensions are rows and columns, and of three the bands are the first if it is smaller than
    /// the last, and else the smaller one of the others.
    fn guessed(shape: &[usize]) -> Self {
        let (x, y) = match *shape {
            [first, middle, last] if first >= last => {
                if middle <= last {
                    (2, Some(0))
                } else {
                    (1, Some(0))
                }
            }
            [] | [_] => (0, None),
            _ => (shape.len() - 1, Some(shape.len() - 2)),
        };
        Self::of(shape, x, y)
    }

    fn size(&self, d: usize) -> usize {
        self.count.get(d).copied().unwrap_or(1)
    }

    fn cols(&self) -> usize {
        self.size(self.x)
    }

    fn rows(&self) -> usize {
        self.y.map_or(1, |y| self.size(y))
    }

    fn band_count(&self) -> Result<usize> {
        let sizes: Vec<usize> = self.bands.iter().map(|&d| self.size(d)).collect();
        Ok(fallible::len(&sizes, "the bands of an HDF4 dataset")?)
    }

    /// The window of a run of bands, numbered from 0: along each dimension the first value and how
    /// many. A run that isn't one box of values is `None`.
    fn wanted(&self, w: Window, first: usize, count: usize) -> Option<(Vec<usize>, Vec<usize>)> {
        let mut out = (self.start.clone(), self.count.clone());
        let mut set = |d: usize, from: usize, n: usize| {
            if let (Some(start), Some(count)) = (out.0.get_mut(d), out.1.get_mut(d)) {
                *start += from;
                *count = n;
            }
        };
        set(self.x, w.x, w.width);
        if let Some(y) = self.y {
            set(y, w.y, w.height);
        }
        let all = self.bands.iter().fold(1_usize, |n, &d| n.saturating_mul(self.size(d)));
        if first != 0 || count != all {
            // Along the last dimension, within one place of the others.
            let mut left = first;
            for (n, &d) in self.bands.iter().enumerate().rev() {
                let size = self.size(d);
                let from = left % size;
                left /= size;
                let last = n + 1 == self.bands.len();
                if last && from + count > size {
                    return None;
                }
                set(d, from, if last { count } else { 1 });
            }
        }
        Some(out)
    }
}

/// A subdataset: what picks it, and how it is described.
struct Entry {
    selected: Selected,
    description: String,
    variable: usize,
    layout: Layout,
    field: Option<eos::Field>,
}

fn invalid(name: &str, message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("{name}: {message}"))
}

/// Whether GDAL's driver wrote a file, which keeps the raster's georeferencing and what is said of its
/// bands in attributes of its own.
fn made_by_gdal(model: &Model) -> bool {
    model.attributes.iter().any(|a| a.name == "Signature" && a.listed().starts_with("Created with GDAL"))
}

/// The structure of grids and swaths, from the attributes `StructMetadata.0`, `.1` and so on: a long
/// one goes on in the next, wherever that is.
fn structure(model: &Model) -> source::Result<Option<Structure>> {
    let mut texts: Vec<(usize, &Attribute)> = Vec::new();
    for attribute in &model.attributes {
        if let Some(n) = attribute.name.strip_prefix("StructMetadata.").and_then(|n| n.parse().ok()) {
            texts.push((n, attribute));
        }
    }
    texts.sort_by_key(|(n, _)| *n);
    Structure::parse(&texts.iter().map(|(_, a)| a.listed()).collect::<String>())
}

/// The variable of a field: the one with its name in its grid or swath, or else in none.
fn find(model: &Model, parent: &str, name: &str) -> Option<usize> {
    let inside = |v: &Variable| v.path.iter().rev().skip(1).any(|p| p == parent);
    let mut found = model.variables.iter().enumerate().filter(|(_, v)| v.name == name && matches!(v.kind, Kind::Data(_)));
    let first = found.clone().next();
    found.find(|(_, v)| inside(v)).or(first).map(|(n, _)| n)
}

/// A field of a grid or swath as a subdataset. `None` when its dataset isn't there, or isn't as the
/// file's structure says.
fn field_entry(model: &Model, field: &eos::Field) -> Option<Entry> {
    let rank = field.dims.len();
    let (variable, layout) = match &field.merged {
        None => {
            let n = find(model, &field.parent, &field.name)?;
            let shape = &model.variables.get(n)?.array.shape;
            let layout = match field.columns_rows {
                Some((x, y)) if shape.len() == rank => Layout::of(shape, x, Some(y)),
                _ if field.grid.is_none() || shape.len() < 2 => Layout::guessed(shape),
                _ => Layout::of(shape, shape.len() - 1, Some(shape.len() - 2)),
            };
            (n, layout)
        }
        Some((dataset, at)) => {
            let n = find(model, &field.parent, dataset)?;
            let shape = &model.variables.get(n)?.array.shape;
            if shape.len() != 3 || !(2..=3).contains(&rank) {
                return None;
            }
            let own = 3 - rank;
            let (x, y) = field.columns_rows.map_or((2, 1), |(x, y)| (x + own, y + own));
            // The dimension of the fields holds the bands of this one.
            let bands = if rank == 2 { 1 } else { field.bands? };
            if x == 0 || y == 0 || at.checked_add(bands)? > *shape.first()? {
                return None;
            }
            let mut layout = Layout::of(shape, x, Some(y));
            *layout.start.first_mut()? = *at;
            *layout.count.first_mut()? = bands;
            (n, layout)
        }
    };
    let datatype = model.variables.get(variable)?.datatype;
    let own = if field.merged.is_some() && rank == 2 { 1 } else { 0 };
    let sizes: Vec<String> = layout.count.iter().skip(own).map(usize::to_string).collect();
    Some(Entry {
        selected: Selected::Field { swath: field.grid.is_none(), parent: field.parent.clone(), name: field.name.clone() },
        description: format!("[{}] {} {} ({})", sizes.join("x"), field.name, field.parent, datatype.words()),
        variable,
        layout,
        field: Some(field.clone()),
    })
}

fn variable_entry(n: usize, variable: &Variable) -> Entry {
    let shape = &variable.array.shape;
    let sizes = |list: &[usize]| list.iter().map(usize::to_string).collect::<Vec<_>>().join("x");
    let (selected, size, layout) = match variable.kind {
        Kind::Data(number) => (Selected::Data(number), sizes(shape), Layout::guessed(shape)),
        Kind::Image(number) => {
            let place = |name: &str| variable.dimensions.iter().position(|d| d.name == name).unwrap_or(0);
            let layout = Layout::of(shape, place("columns"), Some(place("rows")));
            let size = [layout.cols(), layout.rows(), layout.bands.first().map_or(1, |&d| layout.size(d))];
            (Selected::Image(number), sizes(&size), layout)
        }
    };
    let description = format!("[{size}] {} ({})", variable.name, variable.datatype.words());
    Entry { selected, description, variable: n, layout, field: None }
}

/// The subdatasets of a file: the fields of its grids and swaths if it has any, or else its datasets
/// and images. Those of one dimension are only opened by name.
fn entries(model: &Model, structure: Option<&Structure>) -> Vec<Entry> {
    let fields: Vec<Entry> =
        structure.iter().flat_map(|s| &s.fields).filter(|f| f.dims.len() > 1).filter_map(|f| field_entry(model, f)).collect();
    if !fields.is_empty() {
        return fields;
    }
    let mut out: Vec<Entry> =
        model.variables.iter().enumerate().filter(|(_, v)| v.array.shape.len() > 1).map(|(n, v)| variable_entry(n, v)).collect();
    out.sort_by_key(|e| matches!(e.selected, Selected::Image(_)));
    out
}

impl Selected {
    /// The subdataset's name.
    fn name(&self, file: &str, by_gdal: bool) -> String {
        // Those with a space or a colon in them, so that they can be told apart.
        let quoted = |s: &str| if s.contains([' ', ':', '\t']) { format!("\"{s}\"") } else { s.to_owned() };
        match self {
            Self::Field { swath, parent, name } => {
                let kind = if *swath { "EOS_SWATH" } else { "EOS_GRID" };
                format!("HDF4_EOS:{kind}:\"{file}\":{}:{}", quoted(parent), quoted(name))
            }
            Self::Data(n) if by_gdal => format!("HDF4_SDS:GDAL_HDF4:\"{file}\":{n}"),
            Self::Data(n) => format!("HDF4_SDS:UNKNOWN:\"{file}\":{n}"),
            Self::Image(n) => format!("HDF4_GR:UNKNOWN:\"{file}\":{n}"),
        }
    }
}

/// Metadata items, one for each key without its case: the last one with it.
#[derive(Default)]
struct Items {
    list: Vec<(String, String)>,
    places: std::collections::HashMap<String, usize>,
}

impl Items {
    fn set(&mut self, key: String, value: String) {
        match self.places.entry(key.to_ascii_lowercase()) {
            std::collections::hash_map::Entry::Occupied(place) => {
                if let Some(item) = self.list.get_mut(*place.get()) {
                    *item = (key, value);
                }
            }
            std::collections::hash_map::Entry::Vacant(place) => {
                place.insert(self.list.len());
                self.list.push((key, value));
            }
        }
    }

    /// The attributes of the file, a grid or a dataset: those that hold statements of NASA's as the
    /// items they stand for.
    fn add(&mut self, attributes: &[Attribute]) {
        /// The names of those start with one of these, in any case.
        const STATEMENTS: [&str; 6] =
            ["coremetadata", "archivemetadata.", "productmetadata.", "badpixelinformation", "product_summary", "dem_specific"];
        for attribute in attributes {
            let name = attribute.name.to_ascii_lowercase();
            // How the file is made up, what the HDF-EOS library keeps for itself about a field,
            // and reserved subdataset keys that only this reader may emit.
            if name.starts_with("structmetadata.")
                || name.starts_with("_fv_")
                || (name.starts_with("subdataset_") && (name.ends_with("_name") || name.ends_with("_desc")))
            {
                continue;
            }
            if STATEMENTS.iter().any(|s| name.starts_with(s)) {
                eos::items(&attribute.listed())
                    .into_iter()
                    .filter(|(key, _)| {
                        let k = key.to_ascii_lowercase();
                        !(k.starts_with("subdataset_") && (k.ends_with("_name") || k.ends_with("_desc")))
                    })
                    .for_each(|(key, value)| self.set(key, value));
            } else {
                self.set(attribute.name.clone(), attribute.listed());
            }
        }
    }

    fn sorted(mut self) -> Vec<(String, String)> {
        common::sort_metadata_items(&mut self.list);
        self.list
    }
}

/// The most bands for which per-band metadata or nodata tables are allocated when opening a file.
const MAX_BAND_METADATA: usize = 65_536;

fn check_band_metadata_limit(bands: usize, name: &str) -> Result<()> {
    if bands > MAX_BAND_METADATA {
        return Err(Error::ResourceLimit(format!("{name}: {bands} bands exceed the per-band metadata limit ({MAX_BAND_METADATA})")));
    }
    Ok(())
}

/// Parses a GDAL per-band attribute name (`BandDesc1`, `NoDataValue1`, ...) into its 0-based band
/// index within `first..first + bands`, matching GDAL's canonical decimal formatting.
fn gdal_band_attr_index(name: &str, prefix: &str, first: usize, bands: usize) -> Option<usize> {
    let suffix = name.strip_prefix(prefix)?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) || (suffix.len() > 1 && suffix.starts_with('0')) {
        return None;
    }
    suffix.parse::<usize>().ok()?.checked_sub(first).filter(|&i| i < bands)
}

/// Opens a subdataset, or by default the first one, for its header and a reader of its windows. `name`
/// is the file's as it was given.
fn open(src: Box<dyn Source>, name: &str, selected: Option<&Selected>) -> Result<(RasterDataset, Hdf4Window)> {
    let shown = crate::vsi::redact_diagnostic_location(name).into_owned();
    let model = Model::open(src.as_ref()).map_err(|e| e.of(&shown))?;
    for note in &model.notes {
        crate::warnings::warn(format!("{shown}: {note}"));
    }
    let structure = structure(&model).map_err(|e| e.of(&shown))?;
    let mut list = entries(&model, structure.as_ref());
    let several = selected.is_none() && list.len() > 1;
    let mut items = Items::default();
    items.add(&model.attributes);
    if several {
        for (n, entry) in list.iter().enumerate() {
            items.set(format!("SUBDATASET_{}_NAME", n + 1), entry.selected.name(name, made_by_gdal(&model)));
            items.set(format!("SUBDATASET_{}_DESC", n + 1), entry.description.clone());
        }
    }
    let entry = match selected {
        None if list.is_empty() => return Err(invalid(&shown, "the file has no raster data")),
        // One whose values can be read, if there is one.
        None => {
            let read = |e: &Entry| model.variables.get(e.variable).is_some_and(|v| v.array.body.supported().is_ok());
            list.swap_remove(list.iter().position(read).unwrap_or(0))
        }
        Some(selected) => match list.iter().position(|e| e.selected == *selected) {
            Some(n) => list.swap_remove(n),
            None => unlisted(&model, structure.as_ref(), selected).ok_or_else(|| invalid(&shown, "the file has no such subdataset"))?,
        },
    };
    let Entry { variable, layout, field, .. } = entry;
    let Some(variable) = model.variables.get(variable) else { return Err(invalid(&shown, "the file has no such subdataset")) };
    variable.array.body.supported().map_err(|e| e.of(&format!("{shown}: {}", variable.name)))?;
    let grid = field.as_ref().and_then(|f| f.grid.clone());
    if !several {
        if let Some(field) = &field {
            items.add(model.group_attributes(&field.parent));
        }
        // Those of the dataset that holds several fields say where each is.
        if field.as_ref().is_none_or(|f| f.merged.is_none()) {
            items.add(&variable.attributes);
        }
    }
    let (cols, rows, bands) = (layout.cols(), layout.rows(), layout.band_count()?);
    let data_type = variable.datatype.data_type();
    crate::declared::check(cols, rows, bands, data_type, false)?;
    let attribute = |name: &str| variable.attributes.iter().find(|a| a.name.eq_ignore_ascii_case(name));
    let number = |name: &str| attribute(name).and_then(Attribute::number);
    let text = |name: &str| attribute(name).map(Attribute::listed).filter(|t| !t.is_empty());
    let image = matches!(variable.kind, Kind::Image(_));
    // GDAL's own files hold a raster, or one of its bands in each dataset: the number of the first.
    let of_file = |name: &str| model.attributes.iter().find(|a| a.name == name).map(Attribute::listed);
    let by_gdal = match variable.kind {
        Kind::Data(n) if made_by_gdal(&model) => Some(n + 1),
        _ => None,
    };
    let (mut named, mut missing): (Vec<BandMetadata>, Vec<Option<f64>>) = Default::default();
    // As their text says, like GDAL: 0.1 as a 32-bit number is 0.1000000015.
    let written = |name: &str| attribute(name).and_then(|a| a.listed().trim().parse::<f64>().ok());
    let (scale, offset) = (written("scale_factor"), written("add_offset"));
    let (nodata, mut band) = if field.is_some() {
        let scaled = scale.is_some() || offset.is_some();
        let band = BandMetadata {
            description: text("long_name"),
            unit: text("units"),
            scale: scaled.then(|| scale.unwrap_or(1.0)),
            offset: scaled.then(|| offset.unwrap_or(0.0)),
            ..BandMetadata::default()
        };
        (number("_FillValue"), band)
    } else if let Some(first) = by_gdal {
        if model.attributes.iter().any(|a| gdal_band_attr_index(&a.name, "BandDesc", first, bands).is_some()) {
            check_band_metadata_limit(bands, &shown)?;
            fallible::reserve(&mut named, bands, "the band descriptions")?;
            named.resize_with(bands, BandMetadata::default);
            for a in &model.attributes {
                if let Some(i) = gdal_band_attr_index(&a.name, "BandDesc", first, bands)
                    && let Some(meta) = named.get_mut(i)
                    && meta.description.is_none()
                {
                    meta.description = Some(a.listed());
                }
            }
        }
        let first_nodata = of_file(&format!("NoDataValue{first}")).and_then(|v| v.trim().parse().ok());
        if bands > 1 && model.attributes.iter().any(|a| gdal_band_attr_index(&a.name, "NoDataValue", first, bands).is_some()) {
            check_band_metadata_limit(bands, &shown)?;
            fallible::reserve(&mut missing, bands, "the band nodata values")?;
            missing.resize(bands, None);
            let mut seen = Vec::new();
            fallible::reserve(&mut seen, bands, "the band nodata flags")?;
            seen.resize(bands, false);
            for a in &model.attributes {
                if let Some(i) = gdal_band_attr_index(&a.name, "NoDataValue", first, bands)
                    && let Some(slot) = seen.get_mut(i)
                    && !*slot
                {
                    *slot = true;
                    if let Some(entry) = missing.get_mut(i) {
                        *entry = a.listed().trim().parse().ok();
                    }
                }
            }
        }
        (first_nodata, BandMetadata::default())
    } else {
        let both = scale.zip(offset).filter(|_| !image);
        let band = BandMetadata { scale: both.map(|b| b.0), offset: both.map(|b| b.1), ..BandMetadata::default() };
        (number("missing_value").filter(|_| !image), band)
    };
    let geotransform = grid.as_ref().and_then(|g| g.geo_transform()).or_else(|| {
        by_gdal?;
        let numbers: Vec<f64> = of_file("TransformationMatrix")?.split(',').map_while(|n| n.trim().parse().ok()).collect();
        numbers.try_into().ok()
    });
    let crs = grid.as_ref().and_then(|g| g.crs());
    let crs = crs.or_else(|| by_gdal.and_then(|_| common::crs_from_text(&of_file("Projection")?))).unwrap_or_default();
    let mut raster = common::raster_header(cols, rows, bands, data_type, geotransform.unwrap_or(common::NO_GEOTRANSFORM), crs, nodata)?;
    raster.metadata = items.sorted();
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::HDF4, nodata.is_some());
    ds.geotransform_present = Some(geotransform.is_some());
    if let Some(rotated) = geotransform.filter(|g| g[2] != 0.0 || g[4] != 0.0 || g[5] > 0.0) {
        ds.set_geo_transform(rotated);
    }
    if missing.windows(2).any(|two| two[0] != two[1]) {
        ds.band_nodata = missing;
    }
    let colours = ["Red", "Green", "Blue"].map(|c| Some(c.to_owned())).into_iter().filter(|_| image && bands == 3);
    if image && bands == 3 {
        ds.band_metadata = colours.map(|color_interp| BandMetadata { color_interp, ..BandMetadata::default() }).collect();
    } else if named.iter().any(|b| b.description.is_some()) {
        ds.band_metadata = named;
    } else if band.description.is_some() || band.unit.is_some() || band.scale.is_some() {
        check_band_metadata_limit(bands, &shown)?;
        let template = std::mem::take(&mut band);
        fallible::reserve(&mut ds.band_metadata, bands, "the band metadata")?;
        ds.band_metadata.resize(bands, template);
    }
    let array = variable.array.clone();
    let inner = Inner { src, model, array, layout, bands, data_type, cache: crate::block_cache::new_handle(), name: shown };
    Ok((ds, Hdf4Window { inner: Arc::new(inner), inputs: vec![name.to_owned()] }))
}

/// A subdataset that isn't in the list of the file's: a field of one dimension, the longitudes of a
/// swath, or a dataset of a file whose grids are listed.
fn unlisted(model: &Model, structure: Option<&Structure>, selected: &Selected) -> Option<Entry> {
    if let Selected::Field { swath, parent, name } = selected {
        let mut fields = structure.into_iter().flat_map(|s| &s.fields);
        if let Some(field) = fields.find(|f| f.grid.is_none() == *swath && f.parent == *parent && f.name == *name) {
            return field_entry(model, field);
        }
        let inside = |v: &&Variable| v.name == *name && v.path.iter().rev().skip(1).any(|p| p == parent);
        let n = model.variables.iter().position(|v| inside(&v))?;
        return model.variables.get(n).map(|v| variable_entry(n, v));
    }
    let wanted = |v: &Variable| match v.kind {
        Kind::Data(n) => *selected == Selected::Data(n),
        Kind::Image(n) => *selected == Selected::Image(n),
    };
    let n = model.variables.iter().position(wanted)?;
    model.variables.get(n).map(|v| variable_entry(n, v))
}

/// Opens a file held in memory.
pub(crate) fn open_lazy_bytes(bytes: Vec<u8>, name: &str, selected: Option<&Selected>) -> Result<crate::LazyRaster> {
    let (ds, window) = open(Box::new(bytes), name, selected)?;
    Ok(crate::LazyRaster::from_source(ds, Box::new(window)))
}

/// Opens a local file, `name` being what it was opened as. `keep` is held as long as the reader, for
/// the file a remote one was downloaded to.
fn open_local(path: &Path, name: &str, selected: Option<&Selected>, keep: Box<dyn Send + Sync>) -> Result<(RasterDataset, Hdf4Window)> {
    #[cfg(any(unix, windows))]
    let src = source::LocalFile::open(path, keep)?;
    #[cfg(not(any(unix, windows)))]
    let src = {
        drop(keep);
        std::fs::read(path)?
    };
    let (mut ds, mut window) = open(Box::new(src), name, selected)?;
    if let Some(pam) = super::nodata::apply_pam(&path.to_string_lossy(), &mut ds) {
        window.inputs.push(pam.to_string_lossy().into_owned());
    }
    Ok((ds, window))
}

/// Opens an HDF4 file, or a subdataset by its name, to be read by window: a local file (or a member
/// of an archive, unpacked first) found by its content, or a remote one, read by range. `None` when
/// `path` is neither.
pub(crate) fn open_lazy(path: &str) -> Option<Result<crate::LazyRaster>> {
    open_lazy_inner(path, false)
}

/// Opens `path` as HDF4 alone: resolves local files, archive members and remote URLs of any
/// extension, propagates I/O and remote read errors, and rejects other formats as not HDF4.
pub(crate) fn open_lazy_only(path: &str) -> Result<crate::LazyRaster> {
    open_lazy_inner(path, true).unwrap_or_else(|| Err(not_hdf4(path)))
}

pub(crate) fn not_hdf4(name: &str) -> Error {
    Error::InvalidData(format!("'{}' is not an HDF4 file", crate::vsi::redact_diagnostic_location(name)))
}

fn open_lazy_inner(path: &str, explicit: bool) -> Option<Result<crate::LazyRaster>> {
    use crate::vfs::Location;
    let named = parse_subdataset(path);
    let (file, selected) = match &named {
        Some((file, selected)) => (file.as_str(), Some(selected)),
        None => (path, None),
    };
    let location = Location::parse(file);
    let lazy = |(ds, window): (RasterDataset, Hdf4Window)| crate::LazyRaster::from_source(ds, Box::new(window));
    let only = explicit || named.is_some();
    // What its first bytes don't show is another driver's, unless the name is one of this driver's
    // or the caller asked for HDF4 alone.
    let refused = || {
        if explicit {
            Some(Err(not_hdf4(path)))
        } else if named.is_some() {
            Some(Err(invalid(&crate::vsi::redact_diagnostic_location(file), "not an HDF4 file")))
        } else {
            None
        }
    };
    #[cfg(remote)]
    if let Some(remote) = location.remote().filter(|_| matches!(location, Location::Url(_) | Location::S3 { .. })) {
        if !only && !crate::formats::extension(&location.file_name()).is_some_and(|e| e.eq_ignore_ascii_case("hdf")) {
            return None;
        }
        let mut options = crate::http::HttpOptions::from_env();
        if crate::config::get_any(&["TERRIO_HTTP_BLOCK_SIZE", "CPL_VSIL_CURL_CHUNK_SIZE"]).is_none() {
            options.block_size = source::REMOTE_BLOCK;
        }
        let reader = match crate::http::RangeReader::open_with(&remote, options) {
            Ok(reader) => reader,
            Err(e) => return only.then_some(Err(e)),
        };
        let src = source::RemoteFile(reader);
        match src.read(0, SIGNATURE.len()) {
            Ok(head) if shows_hdf4(&head) => {}
            // A server's error isn't a statement about the file.
            Err(e @ source::Error::Other(_)) if only => {
                return Some(Err(e.of(&crate::vsi::redact_diagnostic_location(file))));
            }
            _ => return refused(),
        }
        return Some(super::check_recognised(RasterDriver::HDF4, path).and_then(|()| open(Box::new(src), file, selected)).map(lazy));
    }
    if let Location::Local(p) = &location {
        use std::io::Read;
        let mut head = [0; 4];
        match std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut head)) {
            Ok(()) if shows_hdf4(&head) => {}
            Err(e) if only && e.kind() != std::io::ErrorKind::UnexpectedEof => {
                return Some(Err(Error::Io(e).naming_local_file(file)));
            }
            _ => return refused(),
        }
    } else if !only {
        // The member of an archive or a virtual file: its reader is given a local copy.
        return None;
    }
    let local = match crate::vfs::resolve(file) {
        Ok(local) => local,
        Err(e) => return Some(Err(e)),
    };
    let p = local.path().to_path_buf();
    if !is_hdf4(&p) {
        return refused();
    }
    Some(super::check_recognised(RasterDriver::HDF4, path).and_then(|()| open_local(&p, file, selected, Box::new(local))).map(lazy))
}

/// Reads a local file whole.
pub(crate) fn read(path: &Path, name: &str) -> Result<RasterDataset> {
    let (ds, window) = open_local(path, name, None, Box::new(()))?;
    crate::LazyRaster::from_source(ds, Box::new(window)).read()
}

struct Inner {
    src: Box<dyn Source>,
    model: Model,
    array: array::Array,
    layout: Layout,
    bands: usize,
    data_type: DataType,
    /// The chunks kept decoded, in the block cache.
    cache: u64,
    name: String,
}

impl Drop for Inner {
    fn drop(&mut self) {
        crate::block_cache::remove_handle(self.cache);
    }
}

/// The reader of the windows of a subdataset.
pub(crate) struct Hdf4Window {
    inner: Arc<Inner>,
    inputs: Vec<String>,
}

impl Inner {
    fn read<T: Number>(&self, w: Window, bands: &[usize], cancel: Option<&Cancellation>) -> Result<RasterData> {
        let plane = w.width * w.height;
        let read = |first: usize, count: usize| -> Option<Result<Vec<T>>> {
            let layout = &self.layout;
            let (start, count) = layout.wanted(w, first, count)?;
            // Pixels are in rows of columns, band after band.
            let mut to = vec![0; count.len()];
            let mut step = 1_usize;
            for d in [Some(layout.x), layout.y].into_iter().flatten().chain(layout.bands.iter().rev().copied()) {
                if let (Some(to), Some(count)) = (to.get_mut(d), count.get(d)) {
                    *to = step;
                    step = step.saturating_mul(*count);
                }
            }
            let wanted = Wanted { start: &start, count: &count, to: &to };
            let cache = Some(Cache { handle: self.cache, array: 0 });
            Some(self.array.read(&self.model.directory, self.src.as_ref(), &wanted, cache, cancel).map_err(|e| e.of(&self.name)))
        };
        let mut out: Vec<T> = Vec::new();
        let mut rest = bands;
        while let Some(&first) = rest.first() {
            let mut run = rest.iter().zip(first..).take_while(|(b, n)| *b == n).count();
            let values = loop {
                match read(first - 1, run) {
                    Some(values) => break values?,
                    // Bands that aren't next to each other in the file.
                    None if run > 1 => run = 1,
                    None => return Err(invalid(&self.name, "a band is out of range")),
                }
            };
            if run == bands.len() {
                return Ok(T::pixels(values));
            }
            if out.is_empty() {
                fallible::reserve(&mut out, plane.saturating_mul(bands.len()), "a window")?;
            }
            out.extend_from_slice(&values);
            rest = rest.get(run..).unwrap_or_default();
        }
        Ok(T::pixels(out))
    }
}

impl WindowSource for Hdf4Window {
    fn windows_are_whole_slices(&self) -> bool {
        true
    }

    fn keeps_blocks(&self) -> bool {
        let max = crate::block_cache::max_bytes();
        max > 0 && self.inner.array.cached_block_bytes().is_some_and(|bytes| (bytes as u64) <= max)
    }

    fn shared_clone(&self) -> Option<Box<dyn WindowSource>> {
        Some(Box::new(Self { inner: Arc::clone(&self.inner), inputs: self.inputs.clone() }))
    }

    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.inputs.clone())
    }

    /// The size of the file's chunks, or the rows read at a time of values that aren't in chunks.
    fn block_size(&self) -> Option<(usize, usize)> {
        let chunks = self.inner.array.chunks()?;
        let layout = &self.inner.layout;
        Some((*chunks.get(layout.x)?, layout.y.map_or(Some(1), |y| chunks.get(y).copied())?))
    }

    fn reads_by_window(&self) -> bool {
        true
    }

    fn keeps_whole_write(&self) -> bool {
        true
    }

    fn clones_pin_open_file(&self) -> bool {
        true
    }

    fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.read_with_cancel(level, window, bands, None)
    }

    fn read_with_cancel(&mut self, level: usize, window: Window, bands: &[usize], cancel: Option<&Cancellation>) -> Result<RasterData> {
        if level != 0 {
            return Err(Error::InvalidArgument("HDF4 datasets have no overviews".into()));
        }
        let inner = &self.inner;
        window.check(inner.layout.cols(), inner.layout.rows())?;
        let bands = crate::cog::read_bands(bands, inner.bands)?;
        fallible::check_raster_buffer("a window", window.width, window.height, bands.len(), inner.data_type)?;
        match inner.data_type {
            DataType::U8 => inner.read::<u8>(window, &bands, cancel),
            DataType::I8 => inner.read::<i8>(window, &bands, cancel),
            DataType::U16 => inner.read::<u16>(window, &bands, cancel),
            DataType::I16 => inner.read::<i16>(window, &bands, cancel),
            DataType::U32 => inner.read::<u32>(window, &bands, cancel),
            DataType::I32 => inner.read::<i32>(window, &bands, cancel),
            DataType::U64 => inner.read::<u64>(window, &bands, cancel),
            DataType::I64 => inner.read::<i64>(window, &bands, cancel),
            DataType::F32 => inner.read::<f32>(window, &bands, cancel),
            DataType::F64 => inner.read::<f64>(window, &bands, cancel),
        }
    }

    /// The same read, whose pixels serve resampling too.
    fn read_for_resampling_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&Cancellation>,
    ) -> Result<RasterData> {
        self.read_with_cancel(level, window, bands, cancel)
    }
}
