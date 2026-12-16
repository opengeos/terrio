//! Byte-bounded scans and random rereads of local FlatGeobuf and GeoPackage features.
//!
//! A cursor reads one layer on demand and keeps its stored declaration, including when the layer
//! is empty. A locator is issued by one open cursor; callers can keep it for a second pass that
//! reads geometry only for selected features. Scan order is file order for FlatGeobuf and signed
//! SQLite rowid order for GeoPackage. The ordinal is a zero-based scan position, independent of a
//! GeoPackage's declared feature-ID column.

#[cfg(feature = "flatgeobuf")]
use crate::drivers::vector::flatgeobuf::cursor::FlatGeobufCursor;
#[cfg(feature = "sqlite")]
use crate::drivers::vector::gpkg_read::cursor::GeoPackageCursor;
use crate::{Error, FieldValue, Geometry, Result};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::schema::DeclaredSchema;

/// Limits applied independently of the number of features in the layer.
#[derive(Debug, Clone, Copy)]
pub struct CursorLimits {
    /// Largest stored feature record, checked before allocating and reading its payload.
    pub max_record_bytes: usize,
    /// Maximum total charge for a batch: encoded record sizes and the capacities of the
    /// batch's feature vector and its owned coordinates, attributes, strings and blobs. Each
    /// record also uses this limit for the encoded bytes and its construction allocations.
    /// Allocator bookkeeping and fixed I/O buffers are excluded.
    pub max_batch_bytes: usize,
    /// Maximum total stored bytes of metadata read at open, including SQLite schema and catalog
    /// records, or the FlatGeobuf header. No spatial index is loaded by a sequential scan.
    pub max_metadata_bytes: usize,
}

impl Default for CursorLimits {
    fn default() -> Self {
        Self { max_record_bytes: 16 << 20, max_batch_bytes: 64 << 20, max_metadata_bytes: 16 << 20 }
    }
}

impl CursorLimits {
    pub(crate) fn record_limit(self) -> usize {
        self.max_record_bytes.min(self.max_batch_bytes.saturating_sub(size_of::<LocatedFeature>()))
    }

    pub(crate) fn decode_budget(self, size: usize) -> Result<DecodeBudget> {
        check_size(size, self.record_limit(), "stored feature record")?;
        let used = size.saturating_add(size_of::<LocatedFeature>());
        check_size(used, self.max_batch_bytes, "stored feature and inline value")?;
        Ok(DecodeBudget { limit: self.max_batch_bytes, remaining: self.max_batch_bytes - used })
    }
}

/// Construction allocations for one admitted record, including container slots and weakly
/// typed property values temporary to decoding. Charge before allocating each owned buffer.
pub(crate) struct DecodeBudget {
    limit: usize,
    remaining: usize,
}

impl DecodeBudget {
    /// A budget of `limit` bytes.
    #[cfg(feature = "sqlite")]
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self { limit, remaining: limit }
    }

    pub(crate) fn claim(&mut self, bytes: usize) -> Result<()> {
        self.remaining = self.remaining.checked_sub(bytes).ok_or_else(|| {
            Error::ResourceLimit(format!("decoded feature allocation exceeds the feature cursor byte limit of {} bytes", self.limit))
        })?;
        Ok(())
    }

    pub(crate) fn claim_vec<T>(&mut self, count: usize) -> Result<()> {
        self.claim(count.saturating_mul(size_of::<T>()))
    }
}

/// Whether to build geometries when reading features.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryRead {
    /// Read attributes and locators without allocating decoded geometries. The stored geometry
    /// is not decoded or checked, but each record is still read in full: a GeoPackage scan reads
    /// the whole row, and a FlatGeobuf feature is still verified as a FlatBuffer. A geometry that
    /// [`GeometryRead::Decode`] refuses is reported only when it is decoded, for example by
    /// [`FeatureCursor::reread`].
    Omit,
    /// Preserve stored coordinates, including ring closing coordinates and Z/M ordinates.
    Decode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Position {
    #[cfg(feature = "flatgeobuf")]
    FlatGeobuf(u64),
    #[cfg(feature = "sqlite")]
    GeoPackage(i64),
}

/// An opaque token identifying a feature of the open cursor that issued it.
///
/// A locator can be cloned and moved but cannot be used with another open cursor, including
/// another cursor over the same path and layer. Locators have no persistent representation.
#[derive(Clone)]
pub struct FeatureLocator {
    source: Arc<()>,
    position: Position,
    ordinal: u64,
}

impl PartialEq for FeatureLocator {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.source, &other.source) && self.position == other.position && self.ordinal == other.ordinal
    }
}

impl Eq for FeatureLocator {}

impl std::fmt::Debug for FeatureLocator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeatureLocator").finish_non_exhaustive()
    }
}

/// A feature's values and a locator for rereading it.
#[derive(Debug, Clone)]
pub struct LocatedFeature {
    /// Zero-based position in this layer's sequential scan order.
    pub ordinal: u64,
    /// Signed ID stored by a GeoPackage `INTEGER PRIMARY KEY` alias, when declared.
    /// FlatGeobuf and GeoPackage tables without an alias have no stored native feature ID.
    pub native_id: Option<i64>,
    /// Stable token for the lifetime of this cursor and the unchanged source.
    pub locator: FeatureLocator,
    /// Geometry if decoded and present. A null geometry or [`GeometryRead::Omit`] gives `None`.
    pub geometry: Option<Geometry>,
    /// The stored `(has_z, has_m)` geometry dimensions, including for empty geometries.
    /// `None` when there is no decoded geometry.
    pub geometry_dimensions: Option<(bool, bool)>,
    /// Attribute values in the layer declaration's field order, including null slots.
    pub attributes: Vec<FieldValue>,
}

/// A nonempty scan batch and its byte accounting.
#[derive(Debug)]
pub struct FeatureBatch {
    /// Features in scan order.
    pub features: Vec<LocatedFeature>,
    /// Batch charge as defined by [`CursorLimits::max_batch_bytes`].
    pub charged_bytes: usize,
}

pub(crate) struct Record {
    pub position: Position,
    pub size: usize,
}

pub(crate) struct Decoded {
    pub native_id: Option<i64>,
    pub geometry: Option<Geometry>,
    pub geometry_dimensions: Option<(bool, bool)>,
    pub attributes: Vec<FieldValue>,
}

/// A local, read-only cursor over one layer of an unchanged file.
///
/// Keep the source unchanged until the cursor is dropped. The cursor holds the open file, uses
/// its metadata to detect changes before and after each operation, and refuses active SQLite
/// journal or WAL sidecars. Its locators are usable until the cursor is dropped or detects a
/// changed source. Opening a cursor does not lock the file against other processes.
///
/// Fields that cannot be represented by [`FieldValue`] cause an error, including FlatGeobuf
/// `UInt64` values greater than `i64::MAX`. This API exposes local native drivers only.
pub struct FeatureCursor {
    source: Source,
    snapshot: Snapshot,
    schema: DeclaredSchema,
    token: Arc<()>,
    limits: CursorLimits,
    ordinal: u64,
    finished: bool,
    scan_error: Option<Error>,
    /// The scan failed: a record was refused, or a batch was read but not delivered because
    /// the source check after it failed. Every later batch read fails.
    failed: bool,
}

enum Source {
    #[cfg(feature = "flatgeobuf")]
    FlatGeobuf(FlatGeobufCursor),
    #[cfg(feature = "sqlite")]
    GeoPackage(Box<GeoPackageCursor>),
}

impl FeatureCursor {
    /// Opens the named layer of a local `.fgb` or `.gpkg` file. Use `None` for a single-layer
    /// dataset. Use [`crate::list_layers`] to discover the names of a multi-layer dataset.
    ///
    /// ```no_run
    /// use terrio::vector::cursor::{FeatureCursor, GeometryRead};
    /// let mut cursor = FeatureCursor::open("network.gpkg", Some("segments"), Default::default())?;
    /// while let Some(batch) = cursor.read_batch(1024, GeometryRead::Omit)? {
    ///     for row in batch.features {
    ///         if row.native_id == Some(32) {
    ///             let selected = cursor.reread(&row.locator, GeometryRead::Decode)?;
    ///             println!("{:?}", selected.geometry);
    ///         }
    ///     }
    /// }
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn open(path: impl AsRef<Path>, layer: Option<&str>, limits: CursorLimits) -> Result<Self> {
        let path = path.as_ref();
        let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
        let driver = match extension.as_str() {
            "fgb" => "FlatGeobuf",
            "gpkg" => "GPKG",
            _ => return Err(Error::Unsupported("feature cursor requires a local .fgb or .gpkg file".into())),
        };
        crate::formats::check_driver_allowed(driver, &path.to_string_lossy(), crate::formats::Kind::Vector)?;
        if limits.max_record_bytes == 0 || limits.max_batch_bytes == 0 || limits.max_metadata_bytes == 0 {
            return Err(Error::InvalidArgument("feature cursor byte limits must be positive".into()));
        }
        let mut snapshot = Snapshot::open(path, driver == "GPKG")?;
        let file = snapshot.file.try_clone()?;
        let (source, schema) = match driver {
            #[cfg(feature = "flatgeobuf")]
            "FlatGeobuf" => {
                let (source, schema) = FlatGeobufCursor::open(file, path, layer, limits.max_metadata_bytes)?;
                (Source::FlatGeobuf(source), schema)
            }
            #[cfg(feature = "sqlite")]
            "GPKG" => {
                let (source, schema) = GeoPackageCursor::open(file, layer, limits.max_metadata_bytes)?;
                (Source::GeoPackage(Box::new(source)), schema)
            }
            _ => return Err(Error::disabled(if driver == "GPKG" { "sqlite" } else { "flatgeobuf" })),
        };
        snapshot.check()?;
        Ok(Self { source, snapshot, schema, token: Arc::new(()), limits, ordinal: 0, finished: false, scan_error: None, failed: false })
    }

    /// Returns the stored schema without scanning any features.
    pub fn schema(&self) -> &DeclaredSchema {
        &self.schema
    }

    /// Reads at most `max_features` features and at most [`CursorLimits::max_batch_bytes`].
    /// Returns `None` after the layer ends. A record exceeding a limit is refused. Any preceding
    /// features are returned first, and the next call returns the scan error. If the source
    /// check after reading a batch fails, the batch is not delivered. After either failure,
    /// every later call fails and never reports the end of the layer: reopen the cursor to scan
    /// again.
    pub fn read_batch(&mut self, max_features: usize, geometry: GeometryRead) -> Result<Option<FeatureBatch>> {
        if max_features == 0 {
            return Err(Error::InvalidArgument("feature cursor batch size must be positive".into()));
        }
        if self.failed {
            return Err(Error::InvalidData("feature cursor scan failed earlier; reopen the cursor".into()));
        }
        self.snapshot.check()?;
        if let Some(error) = self.scan_error.take() {
            self.failed = true;
            return Err(error);
        }
        let mut batch = FeatureBatch { features: Vec::new(), charged_bytes: 0 };
        while !self.finished && batch.features.len() < max_features {
            match self.scan_record(&mut batch, max_features, geometry) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    self.finished = true;
                    self.scan_error = Some(error);
                }
            }
        }
        if let Err(error) = self.snapshot.check() {
            // The scan has advanced past rows the caller never receives.
            self.failed |= !batch.features.is_empty();
            return Err(error);
        }
        if batch.features.is_empty() {
            let Some(error) = self.scan_error.take() else { return Ok(None) };
            self.failed = true;
            return Err(error);
        }
        Ok(Some(batch))
    }

    /// Reads the same feature again without advancing the sequential scan.
    pub fn reread(&mut self, locator: &FeatureLocator, geometry: GeometryRead) -> Result<LocatedFeature> {
        if !Arc::ptr_eq(&self.token, &locator.source) {
            return Err(Error::InvalidArgument("feature locator belongs to another cursor".into()));
        }
        self.snapshot.check()?;
        let record = self.source.reread(locator, geometry, self.limits);
        self.snapshot.check()?;
        let (size, decoded) = record?;
        check_size(decoded.charge(size).saturating_add(size_of::<LocatedFeature>()), self.limits.max_batch_bytes, "decoded feature")?;
        Ok(decoded.located(locator.clone()))
    }

    fn scan_record(&mut self, batch: &mut FeatureBatch, max_features: usize, geometry: GeometryRead) -> Result<bool> {
        let Some(record) = self.source.peek()? else {
            self.finished = true;
            return Ok(false);
        };
        let mut budget = self.limits.decode_budget(record.size)?;
        let remaining = self.limits.max_batch_bytes - batch.charged_bytes;
        if record.size > remaining {
            return Ok(false);
        }
        let decoded = self.source.decode(&record, geometry, &mut budget)?;
        let charge = decoded.charge(record.size);
        let slot = size_of::<LocatedFeature>();
        check_size(charge.saturating_add(slot), self.limits.max_batch_bytes, "decoded feature")?;
        if charge > remaining {
            return Ok(false);
        }
        let capacity = batch.features.capacity();
        if batch.features.len() == capacity {
            let slots = (remaining - charge) / slot;
            if slots == 0 {
                return Ok(false);
            }
            let growth = capacity.max(1).min(slots).min(max_features - batch.features.len());
            batch.features.try_reserve_exact(growth).map_err(|error| Error::ResourceLimit(format!("feature batch allocation: {error}")))?;
            batch.charged_bytes += (batch.features.capacity() - capacity) * slot;
        }
        self.source.advance(&record);
        let locator = FeatureLocator { source: self.token.clone(), position: record.position, ordinal: self.ordinal };
        self.ordinal += 1;
        batch.features.push(decoded.located(locator));
        batch.charged_bytes += charge;
        Ok(true)
    }
}

impl Source {
    fn peek(&mut self) -> Result<Option<Record>> {
        match self {
            #[cfg(feature = "flatgeobuf")]
            Self::FlatGeobuf(c) => c.peek(),
            #[cfg(feature = "sqlite")]
            Self::GeoPackage(c) => c.peek(),
        }
    }

    fn decode(&mut self, record: &Record, geometry: GeometryRead, budget: &mut DecodeBudget) -> Result<Decoded> {
        match self {
            #[cfg(feature = "flatgeobuf")]
            Self::FlatGeobuf(c) => c.decode_next(record, geometry, budget),
            #[cfg(feature = "sqlite")]
            Self::GeoPackage(c) => c.decode(record, geometry, budget),
        }
    }

    fn advance(&mut self, _record: &Record) {
        match self {
            #[cfg(feature = "flatgeobuf")]
            Self::FlatGeobuf(c) => c.advance(_record),
            #[cfg(feature = "sqlite")]
            Self::GeoPackage(c) => c.advance(),
        }
    }

    fn reread(&mut self, locator: &FeatureLocator, geometry: GeometryRead, limits: CursorLimits) -> Result<(usize, Decoded)> {
        match self {
            #[cfg(feature = "flatgeobuf")]
            Self::FlatGeobuf(c) => c.reread(locator.position, geometry, limits, locator.ordinal),
            #[cfg(feature = "sqlite")]
            Self::GeoPackage(c) => c.reread(locator.position, geometry, limits),
        }
    }
}

impl Decoded {
    fn charge(&self, stored_size: usize) -> usize {
        let mut bytes = stored_size.saturating_add(vec_bytes(&self.attributes));
        for value in &self.attributes {
            bytes = bytes.saturating_add(match value {
                FieldValue::Text(text) | FieldValue::Date(text) | FieldValue::DateTime(text) => text.capacity(),
                FieldValue::Blob(blob) => blob.capacity(),
                _ => 0,
            });
        }
        if let Some(geometry) = &self.geometry {
            bytes = bytes.saturating_add(geometry_bytes(geometry));
        }
        bytes
    }

    fn located(self, locator: FeatureLocator) -> LocatedFeature {
        LocatedFeature {
            ordinal: locator.ordinal,
            native_id: self.native_id,
            locator,
            geometry: self.geometry,
            geometry_dimensions: self.geometry_dimensions,
            attributes: self.attributes,
        }
    }
}

fn vec_bytes<T>(items: &Vec<T>) -> usize {
    items.capacity().saturating_mul(size_of::<T>())
}

fn geometry_bytes(geometry: &Geometry) -> usize {
    use crate::vector::{Curve, CurveSegment, Ring, Surface};
    fn polygon(exterior: &Ring, interiors: &Vec<Ring>) -> usize {
        interiors.iter().fold(vec_bytes(&exterior.0).saturating_add(vec_bytes(interiors)), |n, r| n.saturating_add(vec_bytes(&r.0)))
    }
    fn seg(s: &CurveSegment) -> usize {
        match s {
            CurveSegment::LineString(cs) | CurveSegment::CircularString(cs) => vec_bytes(cs),
        }
    }
    fn curve(c: &Curve) -> usize {
        match c {
            Curve::LineString(cs) | Curve::CircularString(cs) => vec_bytes(cs),
            Curve::CompoundCurve(segs) => segs.iter().fold(vec_bytes(segs), |n, s| n.saturating_add(seg(s))),
        }
    }
    fn curve_polygon(exterior: &Curve, interiors: &Vec<Curve>) -> usize {
        interiors.iter().fold(curve(exterior).saturating_add(vec_bytes(interiors)), |n, r| n.saturating_add(curve(r)))
    }
    match geometry {
        Geometry::Point(_) => 0,
        Geometry::MultiPoint(coords) | Geometry::LineString(coords) | Geometry::CircularString(coords) => vec_bytes(coords),
        Geometry::Polygon { exterior, interiors } => polygon(exterior, interiors),
        Geometry::MultiLineString(lines) => lines.iter().fold(vec_bytes(lines), |n, line| n.saturating_add(vec_bytes(line))),
        Geometry::MultiPolygon(polygons) => polygons.iter().fold(vec_bytes(polygons), |n, (e, i)| n.saturating_add(polygon(e, i))),
        Geometry::GeometryCollection(geometries) => {
            geometries.iter().fold(vec_bytes(geometries), |n, g| n.saturating_add(geometry_bytes(g)))
        }
        Geometry::CompoundCurve(segs) => segs.iter().fold(vec_bytes(segs), |n, s| n.saturating_add(seg(s))),
        Geometry::CurvePolygon { exterior, interiors } => curve_polygon(exterior, interiors),
        Geometry::MultiCurve(curves) => curves.iter().fold(vec_bytes(curves), |n, c| n.saturating_add(curve(c))),
        Geometry::MultiSurface(surfaces) => surfaces.iter().fold(vec_bytes(surfaces), |n, s| {
            n.saturating_add(match s {
                Surface::Polygon { exterior, interiors } => polygon(exterior, interiors),
                Surface::CurvePolygon { exterior, interiors } => curve_polygon(exterior, interiors),
            })
        }),
    }
}

pub(crate) fn check_size(size: usize, limit: usize, resource: &str) -> Result<()> {
    if size > limit {
        Err(Error::ResourceLimit(format!("{resource} is {size} bytes, exceeding the feature cursor limit of {limit} bytes")))
    } else {
        Ok(())
    }
}

struct Snapshot {
    file: File,
    metadata: std::fs::Metadata,
    sidecars: Option<[PathBuf; 2]>,
    changed: bool,
    /// Injected outcomes of the next checks: `Some(message)` fails that check.
    #[cfg(test)]
    fail_next_checks: Option<std::vec::IntoIter<Option<&'static str>>>,
}

impl Snapshot {
    fn open(path: &Path, sqlite: bool) -> Result<Self> {
        let path = std::fs::canonicalize(path)?;
        if !std::fs::metadata(&path)?.is_file() {
            return Err(Error::InvalidArgument("feature cursor requires a regular file".into()));
        }
        let mut options = File::options();
        options.read(true);
        #[cfg(all(unix, not(target_os = "emscripten")))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A FIFO substituted between the metadata check and open must not block.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(Error::InvalidArgument("feature cursor requires a regular file".into()));
        }
        let sidecars = sqlite.then(|| {
            ["-wal", "-journal"].map(|suffix| {
                let mut sidecar = path.as_os_str().to_owned();
                sidecar.push(suffix);
                PathBuf::from(sidecar)
            })
        });
        let snapshot = Self {
            file,
            metadata,
            sidecars,
            changed: false,
            #[cfg(test)]
            fail_next_checks: None,
        };
        if snapshot.has_sidecar()? {
            return Err(Error::Unsupported("feature cursor requires a checkpointed GeoPackage without a rollback journal".into()));
        }
        Ok(snapshot)
    }

    fn check(&mut self) -> Result<()> {
        #[cfg(test)]
        if let Some(error) = self.fail_next_checks.as_mut().and_then(Iterator::next).flatten() {
            return Err(Error::Io(std::io::Error::other(error)));
        }
        if !self.changed {
            let current = self.file.metadata()?;
            self.changed = !same_revision(&self.metadata, &current)? || self.has_sidecar()?;
        }
        if self.changed { Err(Error::InvalidData("feature cursor source changed after open".into())) } else { Ok(()) }
    }

    fn has_sidecar(&self) -> Result<bool> {
        for path in self.sidecars.iter().flatten() {
            match std::fs::metadata(path) {
                Ok(metadata) if metadata.len() > 0 => return Ok(true),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }
}

fn same_revision(a: &std::fs::Metadata, b: &std::fs::Metadata) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (a.ctime(), a.ctime_nsec()) != (b.ctime(), b.ctime_nsec()) {
            return Ok(false);
        }
    }
    Ok(a.len() == b.len() && a.modified()? == b.modified()?)
}

#[cfg(all(test, fs))]
#[path = "cursor_tests.rs"]
mod tests;
