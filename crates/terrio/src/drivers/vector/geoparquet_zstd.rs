//! Zstandard column chunks of Parquet files, without the `parquet` crate's Zstandard, which is the
//! zstd C library. A chunk's pages are read as if they were not compressed, and then decompressed
//! here with `crate::zstandard`; written chunks are encoded uncompressed by the crate, and then
//! their pages compressed here with `zrip` (`compress_chunks`). Other compressions stay with the
//! crate.

use std::sync::Arc;

use arrow_schema::{Fields, Schema};
use bytes::Bytes;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, RowGroups, RowSelection};
use parquet::arrow::parquet_to_arrow_field_levels;
use parquet::basic::Compression;
use parquet::column::page::{Page, PageIterator, PageMetadata, PageReader};
use parquet::errors::{ParquetError, Result};
use parquet::file::metadata::{ColumnChunkMetaData, ParquetMetaData, RowGroupMetaData};
use parquet::file::reader::{ChunkReader, Length};
use parquet::file::serialized_reader::SerializedPageReader;

/// One opened input shared by a metadata reader and a page reader, so that a file is not opened
/// again for its Zstandard chunks.
pub(super) struct SharedInput<R>(pub(super) Arc<R>);

impl<R> Clone for SharedInput<R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<R: Length> Length for SharedInput<R> {
    fn len(&self) -> u64 {
        self.0.len()
    }
}

impl<R: ChunkReader> ChunkReader for SharedInput<R> {
    type T = R::T;

    fn get_read(&self, start: u64) -> Result<Self::T> {
        self.0.get_read(start)
    }

    fn get_bytes(&self, start: u64, length: usize) -> Result<Bytes> {
        self.0.get_bytes(start, length)
    }
}

/// Whether a chunk of the projected columns of `groups` is compressed with Zstandard.
pub(super) fn has_zstd(meta: &ParquetMetaData, groups: &[usize], mask: &ProjectionMask) -> bool {
    groups.iter().any(|&g| {
        meta.row_group(g)
            .columns()
            .iter()
            .enumerate()
            .any(|(i, c)| mask.leaf_included(i) && matches!(c.compression(), Compression::ZSTD(_)))
    })
}

/// A reader of the rows of `groups`, like `ParquetRecordBatchReaderBuilder`'s, that also reads
/// Zstandard chunks.
pub(super) fn reader<R: ChunkReader + 'static>(
    input: R,
    meta: &Arc<ParquetMetaData>,
    schema: &Schema,
    mask: ProjectionMask,
    groups: Vec<usize>,
    selection: Option<RowSelection>,
    batch_size: usize,
) -> Result<ParquetRecordBatchReader> {
    let fields: &Fields = schema.fields();
    let levels = parquet_to_arrow_field_levels(meta.file_metadata().schema_descr(), mask, Some(fields))?;
    // As `ParquetRecordBatchReaderBuilder` does, to avoid allocating a large buffer.
    let batch_size = batch_size.min(meta.file_metadata().num_rows() as usize).max(1);
    let row_groups = ZstdRowGroups { input: Arc::new(input), meta: meta.clone(), groups, indexed: selection.is_some() };
    ParquetRecordBatchReader::try_new_with_row_groups(&levels, &row_groups, batch_size, selection)
}

struct ZstdRowGroups<R> {
    input: Arc<R>,
    meta: Arc<ParquetMetaData>,
    groups: Vec<usize>,
    /// Whether rows are selected: pages are then found from the offset index where it is sound.
    indexed: bool,
}

impl<R: ChunkReader + 'static> RowGroups for ZstdRowGroups<R> {
    fn num_rows(&self) -> usize {
        self.groups.iter().map(|&g| self.meta.row_group(g).num_rows() as usize).sum()
    }

    fn column_chunks(&self, i: usize) -> Result<Box<dyn PageIterator>> {
        Ok(Box::new(Chunks {
            input: self.input.clone(),
            meta: self.meta.clone(),
            column: i,
            groups: self.groups.clone().into_iter(),
            indexed: self.indexed,
        }))
    }

    fn row_groups(&self) -> Box<dyn Iterator<Item = &RowGroupMetaData> + '_> {
        Box::new(self.groups.iter().map(|&g| self.meta.row_group(g)))
    }

    fn metadata(&self) -> &ParquetMetaData {
        &self.meta
    }
}

/// The page readers of a column's chunks. Pages are found from their headers, except in a read
/// of selected rows (`indexed`) of a chunk whose offset index is sound ([`super::geoparquet_arrow::pages_fill_chunk`]).
struct Chunks<R> {
    input: Arc<R>,
    meta: Arc<ParquetMetaData>,
    column: usize,
    groups: std::vec::IntoIter<usize>,
    indexed: bool,
}

impl<R: ChunkReader + 'static> Chunks<R> {
    fn pages(&self, group: usize) -> Result<Box<dyn PageReader>> {
        let rg = self.meta.row_group(group);
        let chunk = rg.column(self.column);
        let rows = rg.num_rows() as usize;
        // With the offset index, a page is found without reading the headers before it, so a
        // remote read that fetched only the pages it needs does not request the others' headers.
        let locations = || {
            // A read of all rows does not consult the index.
            if !self.indexed {
                return None;
            }
            let (start, len) = chunk.byte_range();
            let index = self.meta.page_index_for_row_group(group);
            let pages = index.offset_index(self.column)?.page_locations();
            super::geoparquet_arrow::pages_fill_chunk(pages, start, len).then(|| pages.clone())
        };
        if !matches!(chunk.compression(), Compression::ZSTD(_)) {
            return Ok(Box::new(SerializedPageReader::new(self.input.clone(), chunk, rows, locations())?));
        }
        let raw: ColumnChunkMetaData = chunk.clone().into_builder().set_compression(Compression::UNCOMPRESSED).build()?;
        let limit = usize::try_from(chunk.uncompressed_size()).map_err(|e| ParquetError::External(Box::new(e)))?;
        Ok(Box::new(ZstdPages { pages: SerializedPageReader::new(self.input.clone(), &raw, rows, locations())?, limit }))
    }
}

impl<R: ChunkReader + 'static> Iterator for Chunks<R> {
    type Item = Result<Box<dyn PageReader>>;

    fn next(&mut self) -> Option<Self::Item> {
        let group = self.groups.next()?;
        Some(self.pages(group))
    }
}

impl<R: ChunkReader + 'static> PageIterator for Chunks<R> {}

/// The pages of a Zstandard chunk, decompressed.
struct ZstdPages<R: ChunkReader> {
    pages: SerializedPageReader<R>,
    /// The chunk's uncompressed size: no page decompresses to more.
    limit: usize,
}

impl<R: ChunkReader> ZstdPages<R> {
    fn decompress(&self, data: &[u8]) -> Result<Vec<u8>> {
        // A page with no non-null values may have no data at all.
        if data.is_empty() {
            return Ok(Vec::new());
        }
        crate::zstandard::decompress(data, self.limit).map_err(|e| ParquetError::External(Box::new(e)))
    }

    fn page(&self, page: Page) -> Result<Page> {
        Ok(match page {
            Page::DataPage { buf, num_values, encoding, def_level_encoding, rep_level_encoding, statistics } => {
                let buf = Bytes::from(self.decompress(&buf)?);
                Page::DataPage { buf, num_values, encoding, def_level_encoding, rep_level_encoding, statistics }
            }
            // The levels of a v2 page come first, never compressed.
            Page::DataPageV2 {
                buf,
                num_values,
                encoding,
                num_nulls,
                num_rows,
                def_levels_byte_len,
                rep_levels_byte_len,
                is_compressed,
                statistics,
            } => {
                let levels = def_levels_byte_len as usize + rep_levels_byte_len as usize;
                let buf = match is_compressed {
                    true if levels > buf.len() => return Err(ParquetError::General("Invalid page header".to_string())),
                    true => {
                        let values = self.decompress(&buf[levels..])?;
                        Bytes::from([&buf[..levels], &values].concat())
                    }
                    false => buf,
                };
                Page::DataPageV2 {
                    buf,
                    num_values,
                    encoding,
                    num_nulls,
                    num_rows,
                    def_levels_byte_len,
                    rep_levels_byte_len,
                    is_compressed: false,
                    statistics,
                }
            }
            Page::DictionaryPage { buf, num_values, encoding, is_sorted } => {
                Page::DictionaryPage { buf: Bytes::from(self.decompress(&buf)?), num_values, encoding, is_sorted }
            }
        })
    }
}

impl<R: ChunkReader> Iterator for ZstdPages<R> {
    type Item = Result<Page>;

    fn next(&mut self) -> Option<Self::Item> {
        self.get_next_page().transpose()
    }
}

impl<R: ChunkReader> PageReader for ZstdPages<R> {
    fn get_next_page(&mut self) -> Result<Option<Page>> {
        self.pages.get_next_page()?.map(|page| self.page(page)).transpose()
    }

    fn peek_next_page(&mut self) -> Result<Option<PageMetadata>> {
        self.pages.peek_next_page()
    }

    fn skip_next_page(&mut self) -> Result<()> {
        self.pages.skip_next_page()
    }

    fn at_record_boundary(&mut self) -> Result<bool> {
        self.pages.at_record_boundary()
    }
}

/// Compresses with Zstandard (`zrip`, pure Rust), at `level`, the column chunks of one row group
/// that the `parquet` crate encoded uncompressed, for builds without the crate's Zstandard (the
/// zstd C library, `libzstd`): each chunk as its bytes and the result to append it with
/// (`SerializedRowGroupWriter::append_column`). The crate keeps a chunk's bytes to itself, so the
/// chunks are appended to a row group in memory first and their pages read back from it; each page
/// is then compressed (a v2 data page's levels stay uncompressed, as the format has them) and
/// written again, and the chunk's metadata takes the ZSTD codec, its new sizes and offsets, and an
/// offset index of the new pages. Values, statistics, encodings, the column index and the bloom
/// filter are the crate's. `zrip` writes levels -7 to 4, so another level is written at the
/// nearest of them. The row group is held in memory twice meanwhile, uncompressed and compressed.
pub(super) fn compress_chunks(
    chunks: Vec<parquet::arrow::arrow_writer::ArrowColumnChunk>,
    root: parquet::schema::types::TypePtr,
    level: i32,
) -> Result<Vec<(Bytes, parquet::column::writer::ColumnCloseResult)>> {
    use parquet::file::properties::WriterProperties;
    use parquet::file::writer::SerializedFileWriter;
    let closes: Vec<_> = chunks.iter().map(|c| c.close().clone()).collect();
    let props = Arc::new(WriterProperties::builder().set_compression(Compression::UNCOMPRESSED).build());
    let mut scratch = SerializedFileWriter::new(Vec::new(), root, props)?;
    let mut group = scratch.next_row_group()?;
    for chunk in chunks {
        chunk.append_to_row_group(&mut group)?;
    }
    let meta = group.close()?;
    let bytes = Bytes::from(scratch.into_inner()?);
    let rows = usize::try_from(meta.num_rows()).map_err(|_| ParquetError::General("Parquet row group of negative rows".into()))?;
    crate::par::map_range(closes.len(), |i| compress_chunk(&bytes, meta.column(i), rows, closes[i].clone(), level)).into_iter().collect()
}

/// One chunk of `compress_chunks`: its pages, at `meta`'s offsets in `bytes`, compressed.
fn compress_chunk(
    bytes: &Bytes,
    meta: &ColumnChunkMetaData,
    rows: usize,
    mut close: parquet::column::writer::ColumnCloseResult,
    level: i32,
) -> Result<(Bytes, parquet::column::writer::ColumnCloseResult)> {
    use parquet::column::page::PageWriter;
    use parquet::file::writer::{SerializedPageWriter, TrackedWrite};
    let mut pages = SerializedPageReader::new(Arc::new(bytes.clone()), meta, rows, None)?;
    let mut out = TrackedWrite::new(Vec::new());
    let mut specs = Vec::new();
    {
        let mut writer = SerializedPageWriter::new(&mut out);
        while let Some(page) = pages.get_next_page()? {
            specs.push(writer.write_page(compress_page(page, level)?)?);
        }
    }
    let out = Bytes::from(out.into_inner()?);
    let is_dictionary = |s: &parquet::column::page::PageWriteSpec| s.page_type == parquet::basic::PageType::DICTIONARY_PAGE;
    let dictionary = specs.iter().find(|s| is_dictionary(s)).map(|s| s.offset as i64);
    let data: Vec<_> = specs.iter().filter(|s| !is_dictionary(s)).collect();
    let Some(first) = data.first().map(|s| s.offset as i64) else {
        return Err(ParquetError::General("Parquet ZSTD: column chunk without data pages".into()));
    };
    let size = |f: fn(&parquet::column::page::PageWriteSpec) -> usize| specs.iter().map(f).sum::<usize>() as i64;
    // The scratch file's column index, offset index and bloom filter offsets stay in this
    // metadata, but don't reach the output: `append_column` rebuilds the chunk's metadata without
    // them, and the file writer writes the indexes and bloom filter carried in `close` at the end
    // and sets their offsets (parquet 60.2.0, `finish_appended_column`).
    close.metadata = meta
        .clone()
        .into_builder()
        // The footer stores the codec, not its level: parquet's default level stands in for the
        // one `zrip` wrote.
        .set_compression(Compression::ZSTD(parquet::basic::ZstdLevel::default()))
        .set_total_compressed_size(size(|s| s.compressed_size))
        .set_total_uncompressed_size(size(|s| s.uncompressed_size))
        .set_data_page_offset(first)
        .set_dictionary_page_offset(dictionary)
        .build()?;
    close.bytes_written = out.len() as u64;
    if let Some(index) = close.offset_index.as_mut() {
        if index.page_locations.len() != data.len() {
            return Err(ParquetError::General(format!(
                "Parquet ZSTD: {} pages written for an offset index of {}",
                data.len(),
                index.page_locations.len()
            )));
        }
        for (location, spec) in index.page_locations.iter_mut().zip(&data) {
            location.offset = spec.offset as i64;
            location.compressed_page_size =
                i32::try_from(spec.bytes_written).map_err(|_| ParquetError::General("Parquet ZSTD page over 2 GiB".into()))?;
        }
    }
    Ok((out, close))
}

/// A page of an uncompressed chunk, compressed with `zrip` at `level`: the whole buffer, but for
/// a v2 data page, whose definition and repetition levels stay as they are.
fn compress_page(page: Page, level: i32) -> Result<parquet::column::page::CompressedPage> {
    let z = |b: &[u8]| crate::zstandard::pure::compress(b, level).map_err(|e| ParquetError::External(Box::new(e)));
    let size = page.buffer().len();
    let page = match page {
        Page::DataPage { buf, num_values, encoding, def_level_encoding, rep_level_encoding, statistics } => {
            Page::DataPage { buf: Bytes::from(z(&buf)?), num_values, encoding, def_level_encoding, rep_level_encoding, statistics }
        }
        Page::DataPageV2 {
            buf, num_values, encoding, num_nulls, num_rows, def_levels_byte_len, rep_levels_byte_len, statistics, ..
        } => {
            let levels = def_levels_byte_len as usize + rep_levels_byte_len as usize;
            if levels > buf.len() {
                return Err(ParquetError::General("Parquet ZSTD: page levels longer than the page".into()));
            }
            let mut b = buf[..levels].to_vec();
            b.extend(z(&buf[levels..])?);
            Page::DataPageV2 {
                buf: Bytes::from(b),
                num_values,
                encoding,
                num_nulls,
                num_rows,
                def_levels_byte_len,
                rep_levels_byte_len,
                is_compressed: true,
                statistics,
            }
        }
        Page::DictionaryPage { buf, num_values, encoding, is_sorted } => {
            Page::DictionaryPage { buf: Bytes::from(z(&buf)?), num_values, encoding, is_sorted }
        }
    };
    Ok(parquet::column::page::CompressedPage::new(page, size))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs::File;
    use std::path::PathBuf;

    use super::super::geoparquet::ParquetStream;
    use super::*;
    use parquet::file::metadata::PageIndexPolicy;

    /// How many times reading a fixture opens it.
    fn opens(file: &str, bbox: Option<(f64, f64, f64, f64)>) -> u32 {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/parquet_zstd").join(file);
        let count = Cell::new(0);
        let open = || {
            count.set(count.get() + 1);
            Ok(File::open(&path)?)
        };
        assert!(ParquetStream::open(open, "t", None, bbox, 64, None, None).is_ok());
        count.get()
    }

    /// Zstandard chunks open a file no more often than others, so a remote file's footer is not
    /// fetched again.
    #[test]
    fn zstd_chunks_add_no_opens() {
        let bbox = Some((-5.5, -2.5, 5.5, 2.5));
        for file in ["snappy.parquet", "zstd_v1.parquet", "zstd_mixed.parquet"] {
            assert_eq!(opens(file, None), 1, "{file}");
            assert_eq!(opens(file, bbox), 2, "{file}");
        }
    }

    /// Chunks compressed with `zrip` (`compress_chunks`), in every build: a dictionary column with
    /// nulls, a plain one, a nested list and several pages per chunk read back as written, through
    /// this module's reader; every chunk is ZSTD, its offset index names its new pages end to end
    /// from its first data page, the page indexes and bloom filters follow the chunks and read back,
    /// and the file is smaller than the uncompressed one. Both data page versions are written: a v2
    /// page keeps its levels uncompressed ahead of its compressed values.
    #[test]
    fn zstd_chunks_read_back_as_written() {
        use parquet::file::properties::WriterVersion;
        for version in [WriterVersion::PARQUET_1_0, WriterVersion::PARQUET_2_0] {
            zstd_chunks_read_back_as_written_with(version);
        }
    }

    fn zstd_chunks_read_back_as_written_with(version: parquet::file::properties::WriterVersion) {
        use arrow_array::types::Int32Type;
        use arrow_array::{Array, ArrayRef, Int64Array, ListArray, RecordBatch, StringArray};
        use parquet::arrow::ArrowWriter;
        use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
        use parquet::arrow::arrow_writer::compute_leaves;
        use parquet::file::properties::{EnabledStatistics, WriterProperties};
        let n = 5000i64;
        let ints: ArrayRef = Arc::new(Int64Array::from_iter((0..n).map(|i| (i % 7 != 0).then_some(i * 3))));
        let text: ArrayRef = Arc::new(StringArray::from_iter((0..n).map(|i| (i % 11 != 0).then(|| format!("class {}", i % 5)))));
        let lists: ArrayRef = Arc::new(ListArray::from_iter_primitive::<Int32Type, _, _>(
            (0..n).map(|i| (i % 13 != 0).then(|| (0..(i % 4) as i32).map(Some).collect::<Vec<_>>())),
        ));
        let batch = RecordBatch::try_from_iter([("i", ints), ("s", text), ("l", lists)]).unwrap();
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .set_writer_version(version)
            .set_data_page_row_count_limit(700)
            .set_write_batch_size(700)
            .set_statistics_enabled(EnabledStatistics::Page)
            .set_bloom_filter_enabled(true)
            .build();
        let write = |zstd: bool| {
            let arrow = ArrowWriter::try_new(Vec::new(), batch.schema(), Some(props.clone())).unwrap();
            let (mut writer, factory) = arrow.into_serialized_writer().unwrap();
            let mut chunks = Vec::new();
            for (field, mut w) in factory.create_column_writers(0).unwrap().into_iter().enumerate() {
                for leaf in compute_leaves(batch.schema().field(field), batch.column(field)).unwrap() {
                    w.write(&leaf).unwrap();
                }
                chunks.push(w.close().unwrap());
            }
            let root = writer.schema_descr().root_schema_ptr();
            let compressed = zstd.then(|| compress_chunks(std::mem::take(&mut chunks), root, 3).unwrap());
            let mut group = writer.next_row_group().unwrap();
            for (bytes, close) in compressed.into_iter().flatten() {
                group.append_column(&bytes, close).unwrap();
            }
            for c in chunks {
                c.append_to_row_group(&mut group).unwrap();
            }
            group.close().unwrap();
            Bytes::from(writer.into_inner().unwrap())
        };
        let (plain, zstd) = (write(false), write(true));
        assert!(zstd.len() * 2 < plain.len(), "{} bytes compressed, {} not", zstd.len(), plain.len());
        let meta = ArrowReaderMetadata::load(&zstd, ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Required)).unwrap();
        let file = meta.metadata().clone();
        let index = file.page_index_for_row_group(0);
        let chunks_end = file.row_group(0).columns().iter().map(|c| c.byte_range()).map(|(s, l)| s + l).max().unwrap();
        for (c, chunk) in file.row_group(0).columns().iter().enumerate() {
            // The page indexes follow the column chunks, as the writer puts them, not the scratch
            // file's positions.
            assert!(index.column_index(c).is_some(), "column {c}");
            assert!(chunk.column_index_offset().unwrap() as u64 >= chunks_end, "column {c}");
            assert!(chunk.offset_index_offset().unwrap() as u64 >= chunks_end, "column {c}");
            assert!(chunk.bloom_filter_offset().unwrap() as u64 >= chunks_end, "column {c}");
            assert!(matches!(chunk.compression(), Compression::ZSTD(_)), "column {c}");
            let pages = &index.offset_index(c).unwrap().page_locations;
            assert!(pages.len() > 1, "column {c}: {} pages", pages.len());
            assert_eq!(pages[0].offset, chunk.data_page_offset(), "column {c}");
            for w in pages.windows(2) {
                assert_eq!(w[0].offset + i64::from(w[0].compressed_page_size), w[1].offset, "column {c}");
            }
            let (start, len) = chunk.byte_range();
            let last = pages.last().unwrap();
            assert_eq!(last.offset + i64::from(last.compressed_page_size), (start + len) as i64, "column {c}");
        }
        // The bloom filters, written after the chunks, are the crate's and read back.
        {
            use parquet::file::properties::ReaderProperties;
            use parquet::file::reader::FileReader;
            use parquet::file::serialized_reader::{ReadOptionsBuilder, SerializedFileReader};
            let options =
                ReadOptionsBuilder::new().with_reader_properties(ReaderProperties::builder().set_read_bloom_filter(true).build()).build();
            let reader = SerializedFileReader::new_with_options(zstd.clone(), options).unwrap();
            let group = reader.get_row_group(0).unwrap();
            let ints = group.get_column_bloom_filter(0).unwrap();
            assert!(ints.check(&3i64) && !ints.check(&1i64));
            let text = group.get_column_bloom_filter(1).unwrap();
            assert!(text.check("class 1") && !text.check("class 9"));
            // The nested list column, with definition and repetition levels, is given to `zrip` in
            // pages of the version written (read from the uncompressed file: parquet reads ZSTD
            // pages only with `libzstd`).
            let plain = SerializedFileReader::new(plain.clone()).unwrap();
            let mut pages = plain.get_row_group(0).unwrap().get_column_page_reader(2).unwrap();
            let (mut v1, mut v2) = (0, 0);
            while let Some(page) = pages.get_next_page().unwrap() {
                match page {
                    Page::DataPage { .. } => v1 += 1,
                    Page::DataPageV2 { .. } => v2 += 1,
                    Page::DictionaryPage { .. } => {}
                }
            }
            let expected = if version == parquet::file::properties::WriterVersion::PARQUET_2_0 { (0, v2) } else { (v1, 0) };
            assert!(v1 + v2 > 1 && (v1, v2) == expected, "{version:?}: {v1} v1 pages, {v2} v2");
        }
        let mask = ProjectionMask::all();
        let back: Vec<RecordBatch> =
            reader(zstd.clone(), &file, meta.schema(), mask, vec![0], None, 1024).unwrap().map(|b| b.unwrap()).collect();
        let back = arrow_select::concat::concat_batches(&batch.schema(), &back).unwrap();
        assert_eq!(back.num_rows(), batch.num_rows());
        for c in 0..batch.num_columns() {
            assert_eq!(back.column(c).to_data(), batch.column(c).to_data(), "column {c}");
        }
    }
}
