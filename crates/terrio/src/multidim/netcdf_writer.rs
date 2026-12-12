//! Native, bounded-payload NetCDF-4 writes. The HDF5 backend owns storage and chunk indexes.
use super::*;
use crate::drivers::hdf5_write::{Attr, H5Type as MetadataType, Values};
use rust_hdf5::{DatatypeMessage, H5Dataset, H5File, H5Group, H5Type};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn error(e: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("multidim netCDF writer: {e}"))
}

/// Lossless native NetCDF-4 storage options. Chunk shapes come from [`ArrayInfo::chunks`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NetcdfOptions {
    /// DEFLATE level (0–9), applied to nonscalar arrays. None writes uncompressed chunks.
    /// Arrays without explicit chunks use inferred chunks capped at 8 MiB.
    pub deflate: Option<u8>,
}

/// One complete batch for an array using the dimension passed to [`NetcdfWriter::append`].
#[derive(Debug, Clone, Copy)]
pub struct ArrayAppend<'a> {
    /// Absolute array path, or a root array's local name.
    pub array: &'a str,
    /// Exact native values; the record-axis length is the number of appended records.
    pub data: &'a Buffer,
}

/// An incremental native NetCDF-4 writer, requiring exclusive caller access to the file.
///
/// New files are staged and published without replacing a destination only by [`close`](Self::close).
/// Dropping a new writer discards the staged output. Updates are in place: validation failures
/// leave values/extents untouched, but an I/O failure can leave a partially applied update.
/// Append is not a transaction. After an I/O failure, stop using the writer and restore or
/// inspect the file under application policy. Process interruption can leave an invalid file;
/// neither flush nor drop is a successful-close guarantee. Always handle `close` errors.
/// Memory consists of the submitted window, touched chunk buffers and backend index metadata;
/// it does not include a full numeric array or encoded output file.
pub struct NetcdfWriter {
    file: Option<H5File>,
    arrays: BTreeMap<String, (ArrayInfo, Option<Arc<H5Dataset>>)>,
    scales: BTreeMap<String, Option<Arc<H5Dataset>>>,
    scale_paths: BTreeMap<String, String>,
    source: Option<PathBuf>,
    staged: Option<(write::StagedNetcdf, PathBuf)>,
    failed: bool,
}

pub(super) fn can_stream(dataset: &Dataset) -> bool {
    fn group(g: &Group) -> bool {
        g.attribute_types.compound.is_empty()
            && g.arrays.iter().all(|a| a.attribute_types.compound.is_empty())
            && g.groups.iter().all(group)
    }
    group(&dataset.root)
}

impl NetcdfWriter {
    /// Declares a new file without reading any array payload. Arrays can be constructed with
    /// [`Array::declare`]. The destination must not exist; publication happens at `close`.
    ///
    /// ```no_run
    /// use terrio::multidim::{Dataset, NetcdfWriter};
    /// let schema = Dataset::from_schema_json(r#"{"arrays":[{"name":"value","data_type":"Byte"}]}"#)?;
    /// let writer = NetcdfWriter::create("new.nc", &schema)?;
    /// writer.close()?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn create(destination: impl AsRef<Path>, schema: &Dataset) -> Result<Self> {
        Self::create_with_options(destination, schema, NetcdfOptions::default())
    }

    /// Declares a new file with optional lossless DEFLATE compression.
    /// Nonscalar arrays use chunked storage, including fixed-shape arrays without compression.
    /// Inferred chunks are capped at 8 MiB; explicit chunks retain the caller's size policy.
    ///
    /// ```no_run
    /// use terrio::{DataType, multidim::{ArrayAppend, Buffer, Dataset, NetcdfOptions, NetcdfWriter}};
    /// let schema = Dataset::from_schema_json(r#"{
    ///   "dimensions":[{"name":"time","size":0,"unlimited":true,"indexing_variable":"time"}],
    ///   "arrays":[{"name":"time","data_type":"Int64","dimensions":["time"]}]
    /// }"#)?;
    /// let mut writer = NetcdfWriter::create_with_options("records.nc", &schema, NetcdfOptions { deflate: Some(1) })?;
    /// let records = Buffer { data_type: DataType::I64, shape: vec![2],
    ///     bytes: [100i64, 200].into_iter().flat_map(i64::to_le_bytes).collect() };
    /// writer.append("time", &[ArrayAppend { array: "time", data: &records }])?;
    /// writer.write_window("time", &[0], &records)?;
    /// writer.close()?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn create_with_options(destination: impl AsRef<Path>, schema: &Dataset, options: NetcdfOptions) -> Result<Self> {
        let destination = destination.as_ref();
        if let Some(name) = destination.to_str() {
            crate::dataset::ensure_local_output(name)?;
        }
        write::validate(schema)?;
        if !can_stream(schema) {
            return Err(Error::Unsupported("incremental netCDF writes do not support compound attributes".into()));
        }
        if options.deflate.is_some_and(|n| n > 9) {
            return Err(bad("DEFLATE level must be between 0 and 9"));
        }
        let metadata = write::netcdf_metadata(schema)?;
        if destination.try_exists()? {
            return Err(bad("destination already exists"));
        }
        let parent = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let temporary = write::StagedNetcdf::new(parent)?;
        let file = H5File::options().track_times(false).create(temporary.file.path()).map_err(error)?;
        write_attributes(Target::Group(file.root_group()), &metadata.attrs)?;
        for (name, attrs) in &metadata.group_attrs {
            let group = file.create_group(name).map_err(error)?;
            write_attributes(Target::Group(group), attrs)?;
        }
        let mut handles = Vec::with_capacity(metadata.datasets.len());
        for definition in &metadata.datasets {
            let shape = definition.shape.as_deref().unwrap_or_default();
            let dtype = datatype(&definition.dtype)?;
            let mut builder = file.new_dataset::<u8>().datatype(dtype).shape(shape).fill_value_bytes(&definition.fill);
            let chunks = (!shape.is_empty()).then(|| {
                definition.storage.chunks.clone().unwrap_or_else(|| {
                    let t = schema.array(&definition.name).map_or(DataType::I32, |a| a.info.data_type);
                    let shape_usize: Vec<_> = shape.iter().map(|&n| n as usize).collect();
                    write::default_chunks(&shape_usize, t).into_iter().map(|n| n as u64).collect()
                })
            });
            if let Some(chunks) = chunks {
                builder = builder.chunk(&chunks);
                if let Some(level) = options.deflate {
                    builder = builder.deflate(u32::from(level));
                }
            }
            if let Some(max) = &definition.max_shape {
                builder = builder.max_shape(&max.iter().map(|&n| (n != u64::MAX).then_some(n)).collect::<Vec<_>>());
            }
            let handle = builder.create(&definition.name).map_err(error)?;
            write_attributes(Target::Dataset(&handle), &definition.attrs)?;
            handles.push(Arc::new(handle));
        }
        let mut scales = BTreeMap::new();
        for (i, definition) in metadata.datasets.iter().enumerate() {
            if definition.attrs.iter().any(|a| a.name == "CLASS") {
                let name = definition.attrs.iter().find(|a| a.name == "NAME").map(attr_text).unwrap_or_default();
                handles[i].set_scale(Some(&name)).map_err(error)?;
            }
        }
        for (i, definition) in metadata.datasets.iter().enumerate() {
            if let Some(Attr { values: Values::DimensionList(indices), .. }) = definition.attrs.iter().find(|a| a.name == "DIMENSION_LIST")
            {
                for (axis, &index) in indices.iter().enumerate() {
                    handles[i].attach_scale(axis, &handles[index]).map_err(error)?;
                }
            }
        }
        let handles_by_name: BTreeMap<_, _> = metadata.datasets.iter().zip(&handles).map(|(d, h)| (d.name.as_str(), h)).collect();
        let arrays = schema
            .root
            .arrays_recursive()
            .into_iter()
            .map(|a| {
                let handle = handles_by_name[a.info.path.trim_start_matches('/')];
                (a.info.path.clone(), (a.info.clone(), Some(handle.clone())))
            })
            .collect();
        for dimension in dimensions(schema).values() {
            let name = dimension.indexing_variable.as_ref().unwrap_or(&dimension.path).trim_start_matches('/');
            let i = metadata.datasets.iter().position(|a| a.name == name).ok_or_else(|| bad("missing dimension scale"))?;
            scales.insert(dimension.path.clone(), Some(handles[i].clone()));
        }
        Ok(Self {
            file: Some(file),
            arrays,
            scales,
            scale_paths: BTreeMap::new(),
            source: None,
            staged: Some((temporary, destination.to_owned())),
            failed: false,
        })
    }

    /// Opens an existing supported numeric NetCDF-4 file for updates, preserving its objects.
    /// The backend opens for mutation only after a complete window/batch preflight succeeds;
    /// closing a session containing only rejected operations leaves the original bytes untouched.
    /// Classic CDF files, anonymous HDF5 axes, unsupported payloads/metadata, malformed scale
    /// relationships and unequal shared extents are refused before opening for mutation.
    ///
    /// ```no_run
    /// use terrio::{DataType, multidim::{Buffer, NetcdfWriter}};
    /// let mut writer = NetcdfWriter::open_update("records.nc")?;
    /// let corrected = Buffer { data_type: DataType::I64, shape: vec![1], bytes: 101i64.to_le_bytes().to_vec() };
    /// writer.write_window("time", &[0], &corrected)?;
    /// writer.close()?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    /// Files written by Terrio's byte encoder and native netCDF-C are supported when their
    /// storage layout and filters are supported by the backend. A writer must have exclusive
    /// access until close; concurrent readers or writers are outside this API's guarantees.
    pub fn open_update(source: impl AsRef<Path>) -> Result<Self> {
        let source = source.as_ref();
        let name = source.to_str().ok_or_else(|| bad("non-UTF8 netCDF path"))?;
        let schema = super::open(name)?;
        write::validate(&schema)?;
        if !can_stream(&schema) {
            return Err(Error::Unsupported("incremental netCDF updates do not support compound attributes".into()));
        }
        let hdf = hdf5_reader::Hdf5File::open(source).map_err(error)?;
        let dims = dimensions(&schema);
        let mut scale_paths = BTreeMap::new();
        for dimension in dims.values() {
            let path = dimension.indexing_variable.as_ref().unwrap_or(&dimension.path);
            let scale = hdf.dataset(path).map_err(error)?;
            if scale.shape() != [dimension.size as u64]
                || scale.attribute("CLASS").map_err(error)?.read_string().map_err(error)? != "DIMENSION_SCALE"
            {
                return Err(bad(format!("invalid dimension scale '{path}'")));
            }
            let unlimited = scale.max_dims().is_some_and(|m| m == [u64::MAX]);
            if unlimited != dimension.unlimited {
                return Err(bad(format!("inconsistent unlimited dimension '{path}'")));
            }
            scale_paths.insert(dimension.path.clone(), (path.clone(), scale.address()));
        }
        for array in schema.root.arrays_recursive() {
            let h = hdf.dataset(&array.info.path).map_err(error)?;
            if array.info.dimensions.len() == 1 && array.info.dimensions[0].indexing_variable.as_ref() == Some(&array.info.path) {
                continue;
            }
            if array.info.dimensions.is_empty() {
                continue;
            }
            let references = netcdf::dimension_references(&hdf, &array.info.path)?;
            for (axis, (targets, dimension)) in references.iter().zip(&array.info.dimensions).enumerate() {
                let expected = scale_paths[&dimension.path].1;
                if targets.as_slice() != [expected] || h.shape()[axis] != dimension.size as u64 {
                    return Err(bad(format!("array '{}' axis {axis} does not reference its declared dimension scale", array.info.path)));
                }
                let unlimited = h.max_dims().is_some_and(|m| m[axis] == u64::MAX);
                if unlimited != dimension.unlimited {
                    return Err(bad("inconsistent shared dimension maximum extent"));
                }
            }
        }
        let mut paths: BTreeSet<&str> = schema.root.arrays_recursive().into_iter().map(|a| a.info.path.as_str()).collect();
        paths.extend(scale_paths.values().map(|(path, _)| path.as_str()));
        refuse_unencodable_filters(source, paths)?;
        // Drop both metadata readers before acquiring the backend's exclusive writer lock.
        let infos: Vec<_> = schema.root.arrays_recursive().into_iter().map(|a| a.info.clone()).collect();
        drop(schema);
        drop(hdf);
        let arrays = infos.into_iter().map(|info| (info.path.clone(), (info, None))).collect();
        let scale_paths: BTreeMap<_, _> = scale_paths.into_iter().map(|(dimension, (path, _))| (dimension, path)).collect();
        let scales = scale_paths.keys().map(|dimension| (dimension.clone(), None)).collect();
        Ok(Self { file: None, arrays, scales, scale_paths, source: Some(source.to_owned()), staged: None, failed: false })
    }

    /// Writes an arbitrary row-major window within the current extent. Overlap replaces values;
    /// untouched elements retain prior values or the array's typed fill. Zero-sized windows are
    /// accepted. Types, byte lengths and all bounds are checked before mutation.
    pub fn write_window(&mut self, array: &str, start: &[usize], data: &Buffer) -> Result<()> {
        self.ready()?;
        let path = format!("/{}", array.trim_start_matches('/'));
        let (info, _) = self.arrays.get(&path).ok_or_else(|| bad(format!("no numeric array named '{array}'")))?;
        validate_buffer(info.data_type, data)?;
        if start.len() != info.dimensions.len()
            || data.shape.len() != start.len()
            || start.iter().zip(&data.shape).zip(&info.dimensions).any(|((&s, &n), d)| s.checked_add(n).is_none_or(|end| end > d.size))
        {
            return Err(bad("window is outside the current array extent"));
        }
        if data.shape.contains(&0) {
            return Ok(());
        }
        self.ensure_mutable()?;
        let handle = self.arrays[&path].1.as_ref().expect("opened array");
        let result = write_buffer(handle, start, data);
        self.failed |= result.is_err();
        result
    }

    /// Appends complete records to one unlimited dimension, including its coordinate and every
    /// array sharing it (for example bounds, values and masks). Each must appear exactly once,
    /// have the same positive record count and use its full fixed-axis extents. Repeated use of
    /// the record dimension in one array is refused. Validation completes before any resize.
    /// Existing prefix values and scale attachments are preserved. Backend I/O errors can leave
    /// unequal extents or incomplete trailing records; no rollback or crash atomicity is promised.
    pub fn append(&mut self, dimension: &str, batches: &[ArrayAppend<'_>]) -> Result<()> {
        self.ready()?;
        let dimension = format!("/{}", dimension.trim_start_matches('/'));
        if !self.scales.contains_key(&dimension) {
            return Err(bad("unknown record dimension"));
        }
        let expected: BTreeSet<_> =
            self.arrays.iter().filter(|(_, (a, _))| a.dimensions.iter().any(|d| d.path == dimension)).map(|(p, _)| p.clone()).collect();
        if expected.is_empty() {
            return Err(bad("record dimension is not used by any numeric array"));
        }
        let mut seen = BTreeSet::new();
        let mut records = None;
        let mut old_size = None;
        let mut prepared = Vec::with_capacity(batches.len());
        for batch in batches {
            let path = format!("/{}", batch.array.trim_start_matches('/'));
            if !expected.contains(&path) || !seen.insert(path.clone()) {
                return Err(bad("append arrays must exactly cover the shared record dimension once"));
            }
            let (info, _) = &self.arrays[&path];
            validate_buffer(info.data_type, batch.data)?;
            let axes: Vec<_> = info.dimensions.iter().enumerate().filter(|(_, d)| d.path == dimension).collect();
            if axes.len() != 1 || !axes[0].1.unlimited {
                return Err(bad("append requires one occurrence of an unlimited record dimension"));
            }
            let (axis, d) = axes[0];
            if batch.data.shape.len() != info.dimensions.len() {
                return Err(bad("append rank differs from the array"));
            }
            let count = batch.data.shape[axis];
            if count == 0
                || records.is_some_and(|n| n != count)
                || old_size.is_some_and(|n| n != d.size)
                || info.dimensions.iter().enumerate().any(|(i, dim)| i != axis && batch.data.shape[i] != dim.size)
            {
                return Err(bad("append batches must share record counts and current extents and cover every other axis"));
            }
            records = Some(count);
            old_size = Some(d.size);
            let mut shape: Vec<_> = info.dimensions.iter().map(|d| d.size).collect();
            shape[axis] = d.size.checked_add(count).ok_or_else(|| bad("appended extent overflows"))?;
            let mut start = vec![0; shape.len()];
            start[axis] = d.size;
            prepared.push((path, shape, start, batch.data));
        }
        if seen != expected {
            return Err(bad("append must include every array sharing the record dimension"));
        }
        let new_size = old_size.unwrap().checked_add(records.unwrap()).ok_or_else(|| bad("appended extent overflows"))?;
        self.ensure_mutable()?;
        let result: Result<()> = (|| {
            for (path, shape, _, _) in &prepared {
                let shape_u64: Vec<_> = shape.iter().map(|&n| n as u64).collect();
                self.arrays[path].1.as_ref().expect("opened array").extend(&shape_u64).map_err(error)?;
            }
            if !prepared.iter().any(|(p, _, _, _)| self.arrays[p].0.dimensions[0].indexing_variable.as_ref() == Some(p)) {
                self.scales[&dimension].as_ref().expect("opened scale").extend(&[new_size as u64]).map_err(error)?;
            }
            for (path, _, start, data) in &prepared {
                write_buffer(self.arrays[path].1.as_ref().expect("opened array"), start, data)?;
            }
            Ok(())
        })();
        self.failed |= result.is_err();
        result?;
        for (info, _) in self.arrays.values_mut() {
            for d in &mut info.dimensions {
                if d.path == dimension {
                    d.size = new_size;
                }
            }
        }
        Ok(())
    }

    /// Finalizes HDF5 metadata and synchronizes the file. Publishes a newly created file without
    /// replacing an existing destination. This synchronizes file contents, not its parent directory.
    /// Callers requiring directory durability must synchronize it under their own publication policy.
    pub fn close(mut self) -> Result<()> {
        let failed = self.failed;
        if let Some(file) = self.file.take() {
            file.close().map_err(error)?;
        }
        if failed {
            return Err(error(if self.staged.is_some() {
                "writer encountered an I/O error; staged output was not published"
            } else {
                "writer encountered an I/O error; the file may contain a partial update"
            }));
        }
        if let Some((temporary, destination)) = self.staged.take() {
            temporary.persist(&destination)?;
        }
        Ok(())
    }

    // Importing a native file into the backend can re-encode metadata on close. Delay it until
    // after complete user-input validation, so rejected-only update sessions are byte-preserving.
    fn ensure_mutable(&mut self) -> Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let result = (|| {
            self.file = Some(H5File::open_rw(self.source.as_ref().expect("update source")).map_err(error)?);
            let file = self.file.as_ref().expect("opened update file");
            for (path, (info, handle)) in &mut self.arrays {
                let opened = file.dataset_writer(path).map_err(error)?;
                if opened.shape().map_err(error)? != info.dimensions.iter().map(|d| d.size as u64).collect::<Vec<_>>() {
                    return Err(bad("array extent changed while opening for update"));
                }
                *handle = Some(Arc::new(opened));
            }
            for (dimension, path) in &self.scale_paths {
                self.scales.insert(dimension.clone(), Some(Arc::new(file.dataset_writer(path).map_err(error)?)));
            }
            Ok(())
        })();
        self.failed |= result.is_err();
        result
    }

    fn ready(&self) -> Result<()> {
        if self.failed { Err(error("writer encountered an I/O error; close and inspect or restore the file")) } else { Ok(()) }
    }
}

/// Refuses, before the file is opened for mutation, any dataset whose filter pipeline the
/// backend cannot encode. Opening for update re-encodes metadata on close, so a chunk write
/// that failed only at encoding time would already have modified the file.
fn refuse_unencodable_filters<'a>(source: &Path, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
    use rust_hdf5::format::messages::filter::{
        FILTER_DEFLATE, FILTER_FLETCHER32, FILTER_LZF, FILTER_NBIT, FILTER_SCALEOFFSET, FILTER_SHUFFLE, FILTER_SZIP,
    };
    const ENCODABLE: [u16; 7] =
        [FILTER_DEFLATE, FILTER_SHUFFLE, FILTER_FLETCHER32, FILTER_SZIP, FILTER_NBIT, FILTER_SCALEOFFSET, FILTER_LZF];
    let file = H5File::open(source).map_err(error)?;
    for path in paths {
        let filters = file.dataset(path).and_then(|d| d.filters()).map_err(error)?;
        if let Some(filter) = filters.iter().find(|f| !ENCODABLE.contains(&f.id)) {
            return Err(Error::Unsupported(format!("incremental netCDF updates cannot encode HDF5 filter {} used by '{path}'", filter.id)));
        }
    }
    Ok(())
}

fn dimensions(schema: &Dataset) -> BTreeMap<String, Dimension> {
    fn visit(g: &Group, out: &mut BTreeMap<String, Dimension>) {
        for d in g.dimensions.iter().chain(g.arrays.iter().flat_map(|a| &a.info.dimensions)) {
            out.insert(d.path.clone(), d.clone());
        }
        for child in &g.groups {
            visit(child, out);
        }
    }
    let mut out = BTreeMap::new();
    visit(&schema.root, &mut out);
    out
}
fn validate_buffer(dtype: DataType, data: &Buffer) -> Result<()> {
    if data.data_type != dtype || elements(&data.shape)?.checked_mul(dtype.size_bytes()) != Some(data.bytes.len()) {
        return Err(bad("window type or byte length differs from its declared type and shape"));
    }
    Ok(())
}
fn write_buffer(handle: &H5Dataset, start: &[usize], data: &Buffer) -> Result<()> {
    let start_u64: Vec<_> = start.iter().map(|&n| n as u64).collect();
    let shape_u64: Vec<_> = data.shape.iter().map(|&n| n as u64).collect();
    macro_rules! typed {
        ($t:ty) => {{
            let values: Vec<$t> = data
                .bytes
                .chunks_exact(std::mem::size_of::<$t>())
                .map(|b| <$t>::from_le_bytes(b.try_into().expect("validated element width")))
                .collect();
            if data.shape.is_empty() {
                handle.write_raw(&values).map_err(error)
            } else {
                handle.write_slice(&start_u64, &shape_u64, &values).map_err(error)
            }
        }};
    }
    match data.data_type {
        DataType::U8 => {
            if data.shape.is_empty() {
                handle.write_raw(&data.bytes).map_err(error)
            } else {
                handle.write_slice(&start_u64, &shape_u64, &data.bytes).map_err(error)
            }
        }
        DataType::I8 => typed!(i8),
        DataType::U16 => typed!(u16),
        DataType::I16 => typed!(i16),
        DataType::U32 => typed!(u32),
        DataType::I32 => typed!(i32),
        DataType::U64 => typed!(u64),
        DataType::I64 => typed!(i64),
        DataType::F32 => typed!(f32),
        DataType::F64 => typed!(f64),
    }
}
fn datatype(t: &MetadataType) -> Result<DatatypeMessage> {
    Ok(match t {
        MetadataType::Int { size: 1, signed: false } => u8::hdf5_type(),
        MetadataType::Int { size: 1, signed: true } => i8::hdf5_type(),
        MetadataType::Int { size: 2, signed: false } => u16::hdf5_type(),
        MetadataType::Int { size: 2, signed: true } => i16::hdf5_type(),
        MetadataType::Int { size: 4, signed: false } => u32::hdf5_type(),
        MetadataType::Int { size: 4, signed: true } => i32::hdf5_type(),
        MetadataType::Int { size: 8, signed: false } => u64::hdf5_type(),
        MetadataType::Int { size: 8, signed: true } => i64::hdf5_type(),
        MetadataType::Float { size: 4 } => f32::hdf5_type(),
        MetadataType::Float { size: 8 } => f64::hdf5_type(),
        MetadataType::Str { len } => DatatypeMessage::FixedString { size: (*len).max(1), padding: 1, charset: 1 },
        _ => return Err(Error::Unsupported("unsupported incremental netCDF metadata type".into())),
    })
}
fn attr_text(a: &Attr) -> String {
    match &a.values {
        Values::Bytes(b) => String::from_utf8_lossy(b).trim_end_matches('\0').into(),
        _ => String::new(),
    }
}
enum Target<'a> {
    Group(H5Group),
    Dataset(&'a H5Dataset),
}
fn write_attributes(target: Target<'_>, attributes: &[Attr]) -> Result<()> {
    for attr in attributes {
        if matches!(attr.name.as_str(), "CLASS" | "NAME" | "DIMENSION_LIST" | "REFERENCE_LIST") {
            continue;
        }
        let Values::Bytes(bytes) = &attr.values else {
            return Err(Error::Unsupported(format!(
                "attribute '{}' holds references, which incremental netCDF writes do not support",
                attr.name
            )));
        };
        let shape = attr.shape.as_deref().unwrap_or_default();
        if shape.is_empty() {
            let dt = datatype(&attr.dtype)?;
            let bytes = if matches!(attr.dtype, MetadataType::Str { .. }) && bytes.is_empty() { vec![0] } else { bytes.clone() };
            match &target {
                Target::Group(g) => g.set_attr_typed(&attr.name, dt, bytes.clone()),
                Target::Dataset(d) => d.set_attr_typed(&attr.name, dt, bytes.clone()),
            }
            .map_err(error)?;
            continue;
        }
        macro_rules! numeric {
            ($t:ty) => {{
                let values: Vec<$t> = bytes
                    .chunks_exact(std::mem::size_of::<$t>())
                    .map(|b| <$t>::from_le_bytes(b.try_into().expect("attribute element width")))
                    .collect();
                match &target {
                    Target::Group(g) => g.set_attr_array_numeric_nd(&attr.name, &values, shape),
                    Target::Dataset(d) => d.new_attr::<$t>().shape(shape).create(&attr.name)?.write_array(&values),
                }
                .map(|()| true)
            }};
        }
        // `Ok(false)` marks an attribute type this encoder does not model, so a type that
        // slips past `can_stream` is refused instead of panicking.
        let result: rust_hdf5::Result<bool> = (|| match &attr.dtype {
            MetadataType::Int { size: 1, signed: false } => numeric!(u8),
            MetadataType::Int { size: 1, signed: true } => numeric!(i8),
            MetadataType::Int { size: 2, signed: false } => numeric!(u16),
            MetadataType::Int { size: 2, signed: true } => numeric!(i16),
            MetadataType::Int { size: 4, signed: false } => numeric!(u32),
            MetadataType::Int { size: 4, signed: true } => numeric!(i32),
            MetadataType::Int { size: 8, signed: false } => numeric!(u64),
            MetadataType::Int { size: 8, signed: true } => numeric!(i64),
            MetadataType::Float { size: 4 } => numeric!(f32),
            MetadataType::Float { size: 8 } => numeric!(f64),
            MetadataType::Str { len } => {
                let strings: Vec<_> = bytes
                    .chunks_exact((*len).max(1) as usize)
                    .map(|b| String::from_utf8_lossy(b).trim_end_matches('\0').to_owned())
                    .collect();
                let refs: Vec<_> = strings.iter().map(String::as_str).collect();
                match &target {
                    Target::Group(g) => g.set_attr_string_array_nd(&attr.name, &refs, shape),
                    Target::Dataset(d) => d.new_attr::<u8>().shape(shape).create(&attr.name)?.write_string_array(&refs),
                }
                .map(|()| true)
            }
            _ => Ok(false),
        })();
        if !result.map_err(error)? {
            return Err(Error::Unsupported(format!("attribute '{}' has a type incremental netCDF writes do not support", attr.name)));
        }
    }
    Ok(())
}

pub(super) fn snapshot(dataset: &Dataset, destination: &str) -> Result<()> {
    let mut writer = NetcdfWriter::create(destination, dataset)?;
    for array in dataset.root.arrays_recursive() {
        let shape = array.shape();
        if shape.contains(&0) {
            continue;
        }
        let chunks = array.info.chunks.clone().unwrap_or_else(|| write::default_chunks(&shape, array.info.data_type));
        let mut start = vec![0; shape.len()];
        loop {
            let mut view = array.view();
            for (axis, ((&s, &n), &chunk)) in start.iter().zip(&shape).zip(&chunks).enumerate() {
                view = view.slice_axis(axis, s, chunk.min(n - s), 1)?;
            }
            writer.write_window(&array.info.path, &start, &view.read()?)?;
            let mut axis = shape.len();
            while axis > 0 {
                axis -= 1;
                start[axis] += chunks[axis].min(shape[axis] - start[axis]);
                if start[axis] < shape[axis] {
                    break;
                }
                start[axis] = 0;
            }
            if start.iter().all(|&n| n == 0) {
                break;
            }
        }
    }
    writer.close()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_snapshot_requests_bounded_logical_source_windows() {
        for chunks in [None, Some(vec![600, 700])] {
            let shape = [4096, 4096];
            let dimensions: Vec<_> = ["y", "x"]
                .iter()
                .map(|name| Dimension {
                    name: (*name).into(),
                    path: format!("/{name}"),
                    size: 4096,
                    unlimited: false,
                    indexing_variable: None,
                })
                .collect();
            let mut array = Array::from_bytes(
                ArrayInfo {
                    name: "pixels".into(),
                    path: "/pixels".into(),
                    data_type: DataType::U8,
                    dimensions: dimensions.clone(),
                    chunks: chunks.clone(),
                    attributes: serde_json::json!({}),
                    coordinates: vec![],
                },
                (0..shape.iter().product::<usize>()).map(|n| (n % 251) as u8).collect(),
            )
            .unwrap();
            let windows = Arc::new(std::sync::Mutex::new(Vec::new()));
            array.source = Source::Observed { source: Arc::new(array.source.clone()), windows: Arc::clone(&windows) };
            let mut root = Group::new("/");
            root.dimensions = dimensions;
            root.arrays.push(array);
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("streamed.nc");
            Dataset { driver: "Memory".into(), root }.write(path.to_str().unwrap()).unwrap();
            let requests = windows.lock().unwrap();
            let budget = chunks.as_ref().map_or(8 * 1024 * 1024, |c| c.iter().product());
            assert!(requests.len() > 1);
            assert!(requests.iter().all(|s| s.iter().product::<usize>() <= budget && s.as_slice() != shape));
            assert_eq!(requests.iter().map(|s| s.iter().product::<usize>()).sum::<usize>(), shape.iter().product::<usize>());
            let result = super::super::open(path.to_str().unwrap())
                .unwrap()
                .array("pixels")
                .unwrap()
                .view()
                .slice_axis(0, 4095, 1, 1)
                .unwrap()
                .slice_axis(1, 4095, 1, 1)
                .unwrap()
                .read()
                .unwrap();
            assert_eq!(result.bytes, [((shape.iter().product::<usize>() - 1) % 251) as u8]);
        }
    }
}
