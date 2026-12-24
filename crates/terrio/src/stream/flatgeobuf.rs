//! Streaming FlatGeobuf output.

/// Spatial index policy for fixed-schema FlatGeobuf output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FlatGeobufIndex {
    /// Index if the layer has features, every feature has an XY bounding box, and the index
    /// bookkeeping fits [`FlatGeobufWriteLimits::max_index_bytes`]. Otherwise write the layer
    /// unindexed, in input order.
    #[default]
    Auto,
    /// Require an XY bounding box for each feature and write a packed R-tree.
    /// Empty layers have no packed tree. A write fails once the index bookkeeping exceeds
    /// [`FlatGeobufWriteLimits::max_index_bytes`].
    Required,
    /// Omit the spatial index and store features in input order.
    Disabled,
}

/// Admission limits for a fixed-schema FlatGeobuf stream.
///
/// Limits account for the writer's variable-size work. The caller's features,
/// allocator overhead, and fixed I/O buffers are outside these limits. The defaults admit
/// any feature count, 64 MiB per feature, 512 MiB of index bookkeeping, and 1 TiB of
/// combined temporary disk space.
///
/// Indexing costs about 140 to 190 bytes of bookkeeping per feature, depending on buffer
/// growth, so the default index budget indexes roughly 2.8 to 3.8 million features. Beyond
/// that, [`FlatGeobufIndex::Auto`] writes unindexed output and [`FlatGeobufIndex::Required`]
/// fails. Raise `max_index_bytes` to index larger layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlatGeobufWriteLimits {
    /// Maximum number of features admitted to the writer.
    pub max_features: u64,
    /// Maximum conservative encoded size per feature, including structure and coordinates.
    /// The encoder admits one feature at a time and may use separate working buffers for
    /// its properties, coordinates, and FlatBuffer. At most 1 GiB can be admitted per feature.
    pub max_feature_bytes: usize,
    /// Maximum accounted bytes for per-feature index bookkeeping and peak tree construction,
    /// including offsets, sort scratch, and output order. A disabled index uses none of this budget.
    pub max_index_bytes: u64,
    /// Maximum combined on-disk size of the feature spool and staged output, including the
    /// staged file's header and spatial index.
    pub max_spool_bytes: u64,
}

impl Default for FlatGeobufWriteLimits {
    fn default() -> Self {
        Self { max_features: u64::MAX, max_feature_bytes: 64 << 20, max_index_bytes: 512 << 20, max_spool_bytes: 1 << 40 }
    }
}

/// Options for [`super::FeatureWriter::create_flatgeobuf`].
///
/// The declaration fixes the field types, metadata, and geometry dimensions. FlatGeobuf
/// cannot encode optional Z/M, a geometry column name, an independent native ID field,
/// a textual native field type name, or a Date type distinct from DateTime. A column's
/// unique and primary-key flags are stored as metadata. The writer checks field types,
/// value ranges and nullability and requires each coordinate's Z and M presence to match
/// the declaration. The writer requires finite XY and refuses empty MultiLineString and
/// MultiPolygon geometries. Polygon rings may omit their closing position. The writer copies
/// the first position to close them when start and end differ in X, Y or Z, and preserves all
/// ordinates (such as M or signed zero) of an explicit closing position whose X, Y and Z match.
/// Geometry nullability and an attribute-only declaration constrain
/// writes. FlatGeobuf has no header flags for those constraints.
///
/// An indexed file may reorder features in Hilbert order. With `Auto`, a feature
/// with no bounding box, or index bookkeeping beyond the index limit, disables indexing
/// for the entire layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlatGeobufWriteOptions {
    /// Whether to write a packed R-tree.
    pub index: FlatGeobufIndex,
    /// Limits applied before allocating encoding or index buffers and growing temporary files.
    pub limits: FlatGeobufWriteLimits,
}

#[cfg(feature = "flatgeobuf")]
pub(super) use sink::FgbSink;

#[cfg(feature = "flatgeobuf")]
mod sink {
    use super::{FlatGeobufIndex, FlatGeobufWriteLimits, FlatGeobufWriteOptions};
    use crate::drivers::vector::flatgeobuf_options::FlatGeobufOptions;
    use crate::stream::{FeatureSink, LayerProfile, fgb};
    use crate::vector::schema::DeclaredSchema;
    use crate::{Error, Feature, Layer, Result};
    use flatbuffers::FlatBufferBuilder;
    use std::fs::File;
    use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};

    const IO_BYTES: usize = 1 << 20;

    pub(in crate::stream) struct FgbSink {
        path: PathBuf,
        spool: BufWriter<File>,
        spool_bytes: u64,
        encoding: Encoding,
        count: u64,
        extent: fgb::NodeItem,
        rows: Option<IndexRows>,
        failed: bool,
    }

    enum Encoding {
        Inferred(Box<Inferred>),
        Declared { encoder: Box<fgb::DeclaredEncoder>, options: FlatGeobufWriteOptions },
    }

    struct Inferred {
        layer: Layer,
        profile: LayerProfile,
        encoder: fgb::FgbEncoder,
        /// Runs encoded with earlier profiles, and the first feature using the current profile.
        stale: Vec<(usize, fgb::FgbHeader)>,
        fresh: usize,
        options: FlatGeobufOptions,
    }

    #[derive(Default)]
    struct IndexRows {
        nodes: Vec<fgb::NodeItem>,
        offsets: Vec<u64>,
    }

    impl IndexRows {
        fn push(&mut self, node: fgb::NodeItem, offset: u64) {
            self.nodes.push(node);
            self.offsets.push(offset);
        }

        fn admit(&mut self, count: u64, limit: u64) -> Result<()> {
            let count = usize::try_from(count).map_err(|_| allocation_error())?;
            let node_bytes = std::mem::size_of::<fgb::NodeItem>() as u64;
            let offset_bytes = std::mem::size_of::<u64>() as u64;
            let count_u64 = count as u64;
            let capacity = |current: usize| {
                if current >= count { current } else { count.max(current.saturating_mul(2)) }
            };
            let nodes = capacity(self.nodes.capacity());
            let offsets = capacity(self.offsets.capacity());
            // Count allocated capacity, a full additional node array for sorting (also covers
            // the old allocation during growth), the order array, and all levels of the tree.
            let bytes = (nodes as u64)
                .saturating_mul(node_bytes)
                .saturating_add((offsets as u64).saturating_mul(offset_bytes))
                .saturating_add(count_u64.saturating_mul(node_bytes + offset_bytes))
                .saturating_add(fgb::output_index_bytes(count_u64));
            if bytes > limit || bytes > isize::MAX as u64 {
                return Err(Error::ResourceLimit(format!("FlatGeobuf index needs {bytes} bytes, limit {limit}")));
            }
            if nodes > self.nodes.capacity() {
                self.nodes.try_reserve_exact(nodes - self.nodes.len()).map_err(|_| allocation_error())?;
            }
            if offsets > self.offsets.capacity() {
                self.offsets.try_reserve_exact(offsets - self.offsets.len()).map_err(|_| allocation_error())?;
            }
            Ok(())
        }
    }

    impl FgbSink {
        pub(in crate::stream) fn create(path: &str, layer: &Layer, options: &FlatGeobufOptions) -> Result<Self> {
            let profile = LayerProfile::new(layer);
            let encoder = fgb::FgbEncoder::new(layer, &profile);
            let inferred = Inferred { layer: layer.clone(), profile, encoder, stale: Vec::new(), fresh: 0, options: options.clone() };
            Self::new(path, Encoding::Inferred(Box::new(inferred)), true)
        }

        pub(in crate::stream) fn declared(path: &str, schema: &DeclaredSchema, options: &FlatGeobufWriteOptions) -> Result<Self> {
            let encoder = Box::new(fgb::DeclaredEncoder::new(schema)?);
            Self::new(path, Encoding::Declared { encoder, options: *options }, options.index != FlatGeobufIndex::Disabled)
        }

        fn new(path: &str, encoding: Encoding, track_rows: bool) -> Result<Self> {
            let path = resolve(Path::new(path))?;
            let spool = BufWriter::with_capacity(IO_BYTES, new_spool(&path)?);
            Ok(Self {
                path,
                spool,
                spool_bytes: 0,
                encoding,
                count: 0,
                extent: fgb::NodeItem::create(0),
                rows: track_rows.then(IndexRows::default),
                failed: false,
            })
        }

        fn write_batch(&mut self, features: &[Feature]) -> Result<()> {
            if self.failed {
                return Err(Error::InvalidData("FlatGeobuf writer has already failed".into()));
            }
            let result = self.write_batch_inner(features);
            if result.is_err() {
                self.fail();
            }
            result
        }

        /// Mark the writer failed and release its index rows and spooled features.
        fn fail(&mut self) {
            self.failed = true;
            self.rows = None;
            // Discard buffered bytes without flushing them, then truncate the spool.
            if let Ok(file) = self.spool.get_ref().try_clone() {
                drop(std::mem::replace(&mut self.spool, BufWriter::with_capacity(0, file)).into_parts());
                let _ = self.spool.get_mut().set_len(0);
            }
        }

        fn write_batch_inner(&mut self, features: &[Feature]) -> Result<()> {
            match &mut self.encoding {
                Encoding::Inferred(state) => {
                    state.profile.add(features);
                    let enc = fgb::FgbEncoder::new(&state.layer, &state.profile);
                    if !enc.same_encoding(&state.encoder) {
                        let n = self.count as usize;
                        if n > state.fresh {
                            state.stale.push((state.fresh, state.encoder.decoder()));
                            state.fresh = n;
                        }
                        state.encoder = enc;
                    }
                    let rows = self.rows.as_mut().ok_or_else(allocation_error)?;
                    for (bytes, node) in state.encoder.encode(features, self.count) {
                        self.spool.write_all(&bytes)?;
                        self.extent.expand(&node);
                        rows.push(node, self.spool_bytes);
                        self.spool_bytes += bytes.len() as u64;
                        self.count += 1;
                    }
                }
                Encoding::Declared { encoder, options } => {
                    let limits = options.limits;
                    let total = self.count.checked_add(features.len() as u64);
                    if total.is_none_or(|n| n > limits.max_features) {
                        return Err(Error::ResourceLimit(format!("FlatGeobuf exceeds {} feature limit", limits.max_features)));
                    }
                    let mut builder = FlatBufferBuilder::new();
                    for feature in features {
                        let (size, node) = encoder.measure(feature, self.count, limits.max_feature_bytes)?;
                        if !node.min_x.is_finite() {
                            if options.index == FlatGeobufIndex::Required {
                                return Err(Error::InvalidData(format!(
                                    "FlatGeobuf feature {} has no XY bounding box required for indexing",
                                    self.count
                                )));
                            }
                            self.rows = None;
                        }
                        if let Some(rows) = &mut self.rows
                            && let Err(e) = rows.admit(self.count + 1, limits.max_index_bytes)
                        {
                            if options.index == FlatGeobufIndex::Required {
                                return Err(e);
                            }
                            self.rows = None;
                        }
                        let bytes = encoder.encode(feature, self.count, size, &mut builder)?;
                        let spool_bytes = self.spool_bytes.saturating_add(bytes.len() as u64);
                        check_spool_size(spool_bytes.saturating_mul(2), limits)?;
                        self.spool.write_all(bytes)?;
                        self.extent.expand(&node);
                        if let Some(rows) = &mut self.rows {
                            rows.push(node, self.spool_bytes);
                        }
                        self.spool_bytes = spool_bytes;
                        self.count += 1;
                    }
                }
            }
            Ok(())
        }

        fn assemble(&mut self) -> Result<()> {
            if self.failed {
                return Err(Error::InvalidData("cannot finish a failed FlatGeobuf writer".into()));
            }
            self.spool.flush()?;
            self.spool.get_mut().rewind()?;
            let (header, index) = match &mut self.encoding {
                Encoding::Inferred(state) => {
                    if !state.stale.is_empty() {
                        let rows = self.rows.as_mut().ok_or_else(allocation_error)?;
                        (self.spool, self.spool_bytes) =
                            state.reencode_stale(&self.path, self.spool.get_mut(), &mut rows.offsets, self.spool_bytes)?;
                    }
                    let index = state.options.spatial_index && !state.profile.geometry.missing_bbox && self.count > 0;
                    (state.encoder.header(&state.layer, self.count, &self.extent, index, &state.options), index)
                }
                Encoding::Declared { encoder, options } => {
                    let index = self.rows.is_some() && self.count > 0;
                    let header = encoder.header(self.count, &self.extent, index);
                    let index_bytes = if index { fgb::output_index_bytes(self.count) } else { 0 };
                    let bytes = self.spool_bytes.saturating_mul(2).saturating_add(header.len() as u64).saturating_add(index_bytes);
                    check_spool_size(bytes, options.limits)?;
                    (header, index)
                }
            };
            let path = self.path.clone();
            publish(&path, |out| {
                let mut out = BufWriter::with_capacity(IO_BYTES, out);
                out.write_all(&header)?;
                let spool = self.spool.get_mut();
                if index {
                    let IndexRows { mut nodes, offsets } = self.rows.take().ok_or_else(allocation_error)?;
                    let size = |i: usize| offsets.get(i + 1).copied().unwrap_or(self.spool_bytes) - offsets[i];
                    let (tree, order) = fgb::sorted_index(&mut nodes, &self.extent, size)?;
                    drop(nodes);
                    tree.stream_write(&mut out)?;
                    drop(tree);
                    let mut buf = Vec::new();
                    for i in order {
                        let i = i as usize;
                        buf.resize(size(i) as usize, 0);
                        spool.seek(SeekFrom::Start(offsets[i]))?;
                        spool.read_exact(&mut buf)?;
                        out.write_all(&buf)?;
                    }
                } else {
                    std::io::copy(spool, &mut out)?;
                }
                out.flush()?;
                Ok(())
            })
        }
    }

    impl Inferred {
        /// Re-encode only stale runs. Charge the batch for its input bytes, decoded attribute
        /// slots (including null fields), and row count. Process an oversized record by itself.
        fn reencode_stale(&self, path: &Path, input: &mut File, offsets: &mut [u64], spool_bytes: u64) -> Result<(BufWriter<File>, u64)> {
            const BATCH_ROWS: usize = 65_536;
            const BATCH_BYTES: u64 = 16 << 20;
            let mut out = BufWriter::with_capacity(IO_BYTES, new_spool(path)?);
            let mut input = BufReader::with_capacity(IO_BYTES, input);
            let attribute_bytes = self.layer.schema.fields().len().saturating_mul(std::mem::size_of::<crate::FieldValue>()) as u64;
            let mut offset = 0u64;
            for (run, (start, header)) in self.stale.iter().enumerate() {
                let end = self.stale.get(run + 1).map_or(self.fresh, |s| s.0);
                let mut first = *start;
                while first < end {
                    let mut last = (first + 1).min(end);
                    let batch_end = (first + BATCH_ROWS).min(end);
                    let old = |i: usize| offsets.get(i).copied().unwrap_or(spool_bytes);
                    while last < batch_end
                        && (old(last + 1) - old(first)).saturating_add(attribute_bytes.saturating_mul((last + 1 - first) as u64))
                            <= BATCH_BYTES
                    {
                        last += 1;
                    }
                    let mut raw = vec![0; (old(last) - old(first)) as usize];
                    input.read_exact(&mut raw)?;
                    let decode = |i| {
                        let start = old(first + i) - old(first);
                        let end = old(first + i + 1) - old(first);
                        fgb::decode_feature_exact(&raw[start as usize..end as usize], header, (first + i) as u64)
                    };
                    let features: Result<Vec<Feature>> = crate::par::map_range(last - first, decode).into_iter().collect();
                    for (i, (bytes, _)) in self.encoder.encode(&features?, first as u64).into_iter().enumerate() {
                        out.write_all(&bytes)?;
                        offsets[first + i] = offset;
                        offset += bytes.len() as u64;
                    }
                    first = last;
                }
            }
            let old_fresh = offsets.get(self.fresh).copied().unwrap_or(spool_bytes);
            for o in &mut offsets[self.fresh..] {
                *o = *o - old_fresh + offset;
            }
            offset += std::io::copy(&mut input, &mut out)?;
            out.flush()?;
            out.get_mut().rewind()?;
            Ok((out, offset))
        }
    }

    impl FeatureSink for FgbSink {
        fn write(&mut self, chunk: &Layer) -> Result<()> {
            if let Encoding::Declared { encoder, .. } = &self.encoding
                && !encoder.accepts_fields(chunk.schema.fields())
            {
                self.fail();
                return Err(Error::InvalidData("FlatGeobuf chunk fields differ from the declared field names, order or types".into()));
            }
            self.write_batch(&chunk.features)
        }

        fn write_features(&mut self, features: &[Feature]) -> Result<()> {
            if !matches!(self.encoding, Encoding::Declared { .. }) {
                return Err(Error::Unsupported("writing bare features requires a declared FlatGeobuf writer".into()));
            }
            self.write_batch(features)
        }

        fn finish(mut self: Box<Self>) -> Result<()> {
            self.assemble()
        }
    }

    fn check_spool_size(bytes: u64, limits: FlatGeobufWriteLimits) -> Result<()> {
        if bytes > limits.max_spool_bytes {
            return Err(Error::ResourceLimit(format!("FlatGeobuf temporary files need {bytes} bytes, limit {}", limits.max_spool_bytes)));
        }
        Ok(())
    }

    fn allocation_error() -> Error {
        Error::ResourceLimit("cannot allocate FlatGeobuf index bookkeeping".into())
    }

    #[cfg(any(not(target_family = "wasm"), target_os = "wasi"))]
    fn parent(path: &Path) -> &Path {
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
    }

    /// Resolve the destination to an absolute path when the writer opens, so a later change of
    /// working directory cannot move it. Follow symbolic links, including links to a missing
    /// file, so the link itself is kept and its target is written.
    #[cfg(any(not(target_family = "wasm"), target_os = "wasi"))]
    fn resolve(path: &Path) -> Result<PathBuf> {
        let mut path = std::path::absolute(path)?;
        for _ in 0..40 {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    let target = std::fs::read_link(&path)?;
                    path = std::path::absolute(parent(&path).join(target))?;
                }
                Ok(_) => return Ok(std::fs::canonicalize(&path)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path),
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::InvalidArgument(format!("too many levels of symbolic links at {}", path.display())))
    }

    #[cfg(any(not(target_family = "wasm"), target_os = "wasi"))]
    fn new_spool(path: &Path) -> Result<File> {
        Ok(tempfile::tempfile_in(parent(path))?)
    }

    #[cfg(any(not(target_family = "wasm"), target_os = "wasi"))]
    fn publish(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".terrio-fgb-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Never expose staged data more widely than the file it replaces.
            match std::fs::metadata(path) {
                Ok(metadata) => builder.permissions(metadata.permissions()),
                Err(_) => builder.permissions(std::fs::Permissions::from_mode(0o666)),
            };
        }
        let mut stage = builder.tempfile_in(parent(path))?;
        write(stage.as_file_mut())?;
        if let Ok(metadata) = std::fs::metadata(path) {
            crate::vsi::keep_permissions(stage.as_file(), metadata.permissions())?;
        }
        stage.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    #[cfg(all(target_family = "wasm", not(target_os = "wasi")))]
    fn resolve(path: &Path) -> Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    #[cfg(all(target_family = "wasm", not(target_os = "wasi")))]
    fn new_spool(_path: &Path) -> Result<File> {
        Err(Error::Unsupported("FlatGeobuf stream output requires a local filesystem".into()))
    }

    #[cfg(all(target_family = "wasm", not(target_os = "wasi")))]
    fn publish(_path: &Path, _write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
        Err(Error::Unsupported("FlatGeobuf stream output requires a local filesystem".into()))
    }
}

#[cfg(all(test, feature = "flatgeobuf", not(target_family = "wasm")))]
mod tests;
