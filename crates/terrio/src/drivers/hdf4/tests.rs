// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Reads the files in `tests/data/hdf4`, whose `.tsv` files say what HDF4's own library reads in
//! them, damaged copies of them, and files made here.

use super::array::Wanted;
use super::model::{Kind, Model};
use super::source::{Error, Result, Source, check_ends};
use super::values::Type;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Mutex;

const FILES: [&str; 7] = ["hdf4_data", "hdf4_old", "hdf4_tables", "hdf4_colours", "hdf4_images", "hdf4_szip", "eos"];

fn load(name: &str) -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf4").join(name)).unwrap()
}

fn hdf(name: &str) -> Vec<u8> {
    load(&format!("{name}.hdf"))
}

/// Numbers in a fixed sequence that looks random.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.max(1) as u64) as usize
    }
}

/// The dimensions of a variable in the order the library reads them: the points of an image have
/// their colours together.
fn order(model: &Model, variable: usize) -> Vec<usize> {
    let variable = &model.variables[variable];
    let mut order: Vec<usize> = (0..variable.array.shape.len()).collect();
    if matches!(variable.kind, Kind::Image(_)) {
        order.sort_by_key(|&d| ["rows", "columns", "colours"].iter().position(|n| *n == variable.dimensions[d].name));
    }
    order
}

/// The bytes of a window's numbers on a little-endian machine, in the library's order.
fn window(model: &Model, src: &dyn Source, variable: usize, start: &[usize], count: &[usize]) -> Result<Vec<u8>> {
    let mut to = vec![0; count.len()];
    let mut step = 1;
    for d in order(model, variable).into_iter().rev() {
        to[d] = step;
        step *= count[d];
    }
    let wanted = Wanted { start, count, to: &to };
    let variable = &model.variables[variable];
    macro_rules! read {
        ($($name:pat => $number:ty),*) => {
            match variable.datatype {
                $($name => {
                    let values: Vec<$number> = variable.array.read(&model.directory, src, &wanted, None, None)?;
                    values.iter().flat_map(|n| n.to_le_bytes()).collect()
                })*
            }
        };
    }
    Ok(read!(Type::Char | Type::UChar | Type::U8 => u8, Type::I8 => i8, Type::I16 => i16, Type::U16 => u16, Type::I32 => i32,
        Type::U32 => u32, Type::I64 => i64, Type::U64 => u64, Type::F32 => f32, Type::F64 => f64))
}

fn whole(model: &Model, src: &dyn Source, variable: usize) -> Result<Vec<u8>> {
    let shape = &model.variables[variable].array.shape;
    window(model, src, variable, &vec![0; shape.len()], shape)
}

fn find(model: &Model, name: &str) -> usize {
    model.variables.iter().position(|v| v.name == name).unwrap_or_else(|| panic!("no {name}"))
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

#[test]
fn values_are_those_the_library_reads() {
    let mut count = 0;
    for name in FILES {
        let data = hdf(name);
        let model = Model::open(&data).unwrap();
        assert_eq!(model.notes, [""; 0], "{name}");
        // The scales of dimensions without a name aren't kept.
        for line in String::from_utf8(load(&format!("{name}.tsv"))).unwrap().lines().filter(|l| !l.starts_with("fakeDim")) {
            let [path, shape, hash] = line.split('\t').collect::<Vec<_>>().try_into().unwrap();
            let n = find(&model, path.rsplit('/').next().unwrap());
            let mut found: Vec<usize> = order(&model, n).iter().map(|&d| model.variables[n].array.shape[d]).collect();
            if matches!(model.variables[n].kind, Kind::Image(_)) && found[2] == 1 {
                found.pop();
            }
            assert_eq!(found.iter().map(usize::to_string).collect::<Vec<_>>().join(","), shape, "{name} {path}");
            assert_eq!(format!("{:016x}", fnv(&whole(&model, &data, n).unwrap())), hash, "{name} {path}");
            count += 1;
        }
    }
    assert_eq!(count, 51);
}

#[test]
fn windows_are_parts_of_the_whole() {
    let mut random = Random(77);
    for name in FILES {
        let data = hdf(name);
        let model = Model::open(&data).unwrap();
        for (n, variable) in model.variables.iter().enumerate() {
            let shape = &variable.array.shape;
            let (all, size) = (whole(&model, &data, n).unwrap(), variable.datatype.size());
            for _ in 0..30 {
                let start: Vec<usize> = shape.iter().map(|&n| random.below(n)).collect();
                let count: Vec<usize> = shape.iter().zip(&start).map(|(n, start)| 1 + random.below(n - start)).collect();
                let mut wanted = Vec::new();
                for n in 0..count.iter().product::<usize>() {
                    let (mut rest, mut at, mut stride) = (n, 0, 1);
                    for d in order(&model, find(&model, &variable.name)).into_iter().rev() {
                        at += (start[d] + rest % count[d]) * stride;
                        rest /= count[d];
                        stride *= shape[d];
                    }
                    wanted.extend_from_slice(&all[at * size..][..size]);
                }
                assert!(window(&model, &data, n, &start, &count).unwrap() == wanted, "{name} {} {start:?} {count:?}", variable.name);
            }
        }
    }
}

/// The value of an attribute as text.
fn said(attributes: &[super::Attribute], name: &str) -> String {
    attributes.iter().find(|a| a.name == name).unwrap_or_else(|| panic!("no {name}")).listed()
}

#[test]
fn attributes_and_missing_values() {
    let model = Model::open(&hdf("hdf4_data")).unwrap();
    assert_eq!(said(&model.attributes, "title"), "small");
    let packed = &model.variables[find(&model, "packed")];
    assert_eq!(packed.dimensions.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["lat", "lon"]);

    let model = Model::open(&hdf("hdf4_old")).unwrap();
    let old = &model.variables[find(&model, "Data-Set-2")];
    assert_eq!(["long_name", "units", "format", "coordsys"].map(|n| said(&old.attributes, n)), ["Old label", "K", "F7.2", "polar"]);

    let data = hdf("hdf4_images");
    let model = Model::open(&data).unwrap();
    assert_eq!(said(&model.attributes, "campaign"), "summer");
    let empty = find(&model, "empty");
    // One value for each colour.
    assert_eq!(said(&model.variables[empty].attributes, "FillValue"), "-1, 300, 7");
    let colours = window(&model, &data, empty, &[1, 2, 1], &[1, 2, 2]).unwrap();
    assert_eq!(colours, [300_i16, 7, 300, 7].map(i16::to_le_bytes).as_flattened());
}

#[test]
fn a_group_of_images_without_a_class() {
    let mut data = hdf("hdf4_images");
    // Its name and then its class, each after its length.
    let both = b"\0\x06RIG0.0\0\x06RIG0.0";
    let at = data.windows(both.len()).position(|w| w == both).unwrap();
    // The version is found from the back, so what is left over in between does no harm.
    data[at + 8..at + 16].fill(0);
    let model = Model::open(&data).unwrap();
    assert_eq!(said(&model.attributes, "campaign"), "summer");
}

#[test]
fn values_in_another_file_are_not_read() {
    let data = hdf("hdf4_outside");
    let model = Model::open(&data).unwrap();
    let outside = find(&model, "outside");
    for result in [model.variables[outside].array.body.supported(), whole(&model, &data, outside).map(drop)] {
        assert!(matches!(result, Err(Error::Unsupported(why)) if why.contains("hdf4_outside.dat")));
    }
}

/// A file whose ranges are fetched when they are first read, or all together when it is told of
/// them: how often that is, and the bytes.
struct Remote {
    bytes: Vec<u8>,
    held: Mutex<Vec<Range<u64>>>,
    fetched: Mutex<(usize, u64)>,
}

impl Remote {
    fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, held: Mutex::default(), fetched: Mutex::default() }
    }

    fn fetch(&self, ranges: &[Range<u64>]) {
        let missing: Vec<_> = ranges.iter().filter(|r| !self.holds(r)).cloned().collect();
        if !missing.is_empty() {
            let mut fetched = self.fetched.lock().unwrap();
            *fetched = (fetched.0 + 1, fetched.1 + missing.iter().map(|r| r.end - r.start).sum::<u64>());
            self.held.lock().unwrap().extend(missing);
        }
    }

    /// The round trips since the last time, and the bytes.
    fn fetched(&self) -> (usize, u64) {
        std::mem::take(&mut *self.fetched.lock().unwrap())
    }
}

impl Source for Remote {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read(&self, at: u64, len: usize) -> Result<Cow<'_, [u8]>> {
        let range = at..at + len as u64;
        check_ends(self, std::slice::from_ref(&range))?;
        self.fetch(&[range]);
        self.bytes.read(at, len)
    }

    fn read_into(&self, at: u64, out: &mut [u8]) -> Result<()> {
        out.copy_from_slice(&self.read(at, out.len())?);
        Ok(())
    }

    fn prepare(&self, ranges: &[Range<u64>]) -> Result<()> {
        check_ends(self, ranges)?;
        self.fetch(ranges);
        Ok(())
    }

    fn fetches(&self) -> bool {
        true
    }

    fn holds(&self, range: &Range<u64>) -> bool {
        let held = self.held.lock().unwrap();
        let mut at = range.start;
        while at < range.end {
            let Some(end) = held.iter().filter(|h| h.start <= at && h.end > at).map(|h| h.end).max() else { return false };
            at = end;
        }
        true
    }
}

fn many_chunks(rows: u16) -> Vec<u8> {
    chunks_of(rows, 400, 20)
}

/// A dataset of `rows` rows of `columns` bytes, each a chunk packed as run lengths: 130 times the
/// row's number, 130 times 7 and then noise. Its blocks of descriptors list `listed` elements.
fn chunks_of(rows: u16, columns: u32, listed: usize) -> Vec<u8> {
    let mut random = Random(5);
    // The elements in the order of the file, with what each holds.
    let mut elements: Vec<(u16, u16, Vec<u8>)> = vec![(30, 1, vec![0; 92])];
    for row in 0..rows {
        let mut noise = vec![0_u8; columns as usize - 100 + random.below(60)];
        noise.iter_mut().for_each(|b| *b = random.below(256) as u8);
        // One run of one value, then others as they are.
        let mut packed = vec![255, (row % 251) as u8, 255, 7];
        noise.chunks(128).for_each(|part| {
            packed.push(part.len() as u8 - 1);
            packed.extend(part);
        });
        let [high, low] = (row + 2).to_be_bytes();
        elements.push((0x4000 | 61, row + 2, [&[0, 3, 0, 0], &columns.to_be_bytes()[..], &[high, low, 0, 0, 0, 1]].concat()));
        elements.push((40, row + 2, packed));
    }
    let text = |text: &str| [&(text.len() as u16).to_be_bytes(), text.as_bytes()].concat();
    // The table of chunks: a row and a column, a tag and a reference number.
    let class = "_HDF_CHK_TBL_0";
    let mut table = [&[0, 0][..], &u32::from(rows).to_be_bytes(), &[0, 12, 0, 3], &[0, 24, 0, 23, 0, 23], &[0, 8, 0, 2, 0, 2]].concat();
    table.extend([0, 0, 0, 8, 0, 10, 0, 2, 0, 1, 0, 1]);
    [text("origin"), text("chk_tag"), text("chk_ref"), text("table"), text(class)].iter().for_each(|t| table.extend(t));
    table.extend([0, 0, 0, 0, 0, 3, 0, 0, 0]);
    let places = (0..rows).flat_map(|row| [&u32::from(row).to_be_bytes()[..], &[0; 4], &[0, 61], &(row + 2).to_be_bytes()].concat());
    elements.push((1963, 9000, places.collect()));
    elements.push((1962, 9000, table));
    // The dataset, as one from before Vgroups.
    let mut special =
        [&[0, 5, 0, 0, 0, 71, 0, 0, 0, 0, 3][..], &(u32::from(rows) * columns).to_be_bytes(), &columns.to_be_bytes()].concat();
    special.extend([0, 0, 0, 1, 0x07, 0xaa, 0x23, 0x28, 0, 0, 0, 0, 0, 0, 0, 2]);
    for (len, chunk) in [(u32::from(rows), 1_u32), (columns, columns)] {
        special.extend([1_u32, len, chunk].iter().flat_map(|n| n.to_be_bytes()));
    }
    special.extend([0, 0, 0, 1, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0, 1]);
    elements.push((0x4000 | 702, 9001, special));
    elements.push((106, 9002, vec![1, 21, 8, 1]));
    elements.push((701, 9001, [&[0, 2][..], &u32::from(rows).to_be_bytes(), &columns.to_be_bytes(), &[0, 106, 0x23, 0x2a]].concat()));
    elements.push((720, 9001, [701_u16, 9001, 702, 9001].iter().flat_map(|n| n.to_be_bytes()).collect()));
    let mut file = vec![0x0e, 3, 0x13, 1];
    let blocks = elements.chunks(listed);
    let last = blocks.len() - 1;
    for (n, block) in blocks.enumerate() {
        let mut at = file.len() + 6 + 12 * listed;
        let end = at + block.iter().map(|e| e.2.len()).sum::<usize>();
        file.extend((listed as u16).to_be_bytes());
        file.extend((if n == last { 0 } else { end as u32 }).to_be_bytes());
        for (tag, reference, bytes) in block {
            file.extend([tag.to_be_bytes(), reference.to_be_bytes()].concat());
            file.extend([(at as u32).to_be_bytes(), (bytes.len() as u32).to_be_bytes()].concat());
            at += bytes.len();
        }
        file.extend([0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].repeat(listed - block.len()));
        block.iter().for_each(|e| file.extend(&e.2));
    }
    file
}

fn described(model: &Model) -> String {
    model.variables.iter().map(|v| format!("{} {:?} {:?}\n", v.name, v.array.shape, v.dimensions)).collect::<String>()
        + &model.notes.join("\n")
}

#[test]
fn a_long_directory_takes_few_round_trips() {
    // 401 blocks of descriptors.
    let data = many_chunks(4000);
    let src = Remote::new(data.clone());
    let model = Model::open(&src).unwrap();
    let (trips, bytes) = src.fetched();
    assert!(trips < 10 && bytes < data.len() as u64, "opened in {trips} round trips, {bytes} bytes of {}", data.len());
    let local = Model::open(&data).unwrap();
    assert_eq!(described(&model), described(&local));
    let n = model.variables.iter().position(|v| v.array.shape == [4000, 400]).unwrap();
    let values = window(&model, &src, n, &[1500, 100], &[90, 300]).unwrap();
    let (trips, _) = src.fetched();
    assert!(trips <= 3, "read in {trips} round trips");
    assert_eq!(values, window(&local, &data, n, &[1500, 100], &[90, 300]).unwrap());
    assert_eq!((values.len(), values[0], values[89 * 300]), (27_000, (1500 % 251) as u8, (1589 % 251) as u8));
    // Damage to the directory gives what it does without a network.
    let mut random = Random(9);
    let data = many_chunks(2800);
    for _ in 0..40 {
        let mut data = data.clone();
        let block = random.below(data.len() - 400);
        // The next start of a block, or some other byte.
        let block = (block..data.len() - 6).find(|&at| data[at..at + 2] == [0, 20]).unwrap_or(block);
        let at = block + random.below(20);
        data[at] = random.below(256) as u8;
        let opened = |src: &dyn Source| Model::open(src).map(|m| described(&m)).map_err(|e| format!("{e:?}"));
        assert_eq!(opened(&Remote::new(data.clone())), opened(&data), "byte {at}");
    }
}

#[test]
fn a_directory_among_tiny_or_large_chunks_takes_few_round_trips() {
    // 8,000 blocks a few hundred bytes apart, and 100 about 400 KB apart, so that no header of a
    // chunk is near most places.
    for (data, most) in [(chunks_of(16_000, 110, 4), 4_000_000), (chunks_of(500, 80_000, 10), 10_000_000)] {
        let src = Remote::new(data);
        let model = Model::open(&src).unwrap();
        let (trips, bytes) = src.fetched();
        assert!(trips <= 15 && bytes < most, "opened in {trips} round trips, {bytes} bytes of {}", src.bytes.len());
        assert_eq!(described(&model), described(&Model::open(&src.bytes).unwrap()));
    }
}

#[test]
fn texts_that_overlap_cannot_fill_the_memory() {
    // 2,000 descriptions of the file, all in the same 2 MB.
    let (count, len) = (2000_u16, 2_000_000_u32);
    let mut data = [&[0x0e, 3, 0x13, 1][..], &count.to_be_bytes(), &[0; 4]].concat();
    for n in 0..count {
        data.extend([101_u16.to_be_bytes(), (n + 1).to_be_bytes()].concat());
        data.extend([(6 + 4 + 12 * u32::from(count)).to_be_bytes(), len.to_be_bytes()].concat());
    }
    data.resize(data.len() + len as usize, b'a');
    let kept: usize = Model::open(&data).unwrap().attributes.iter().map(|a| a.bytes.len()).sum();
    assert!(kept < 20 << 20, "{kept} bytes");
}

/// Opens a file and reads everything in it, whatever comes of it.
fn try_all(data: Vec<u8>) {
    if let Ok(model) = Model::open(&data) {
        for (n, variable) in model.variables.iter().enumerate() {
            let shape = &variable.array.shape;
            if shape.iter().fold(variable.datatype.size(), |all, &n| all.saturating_mul(n)) < 1 << 24 {
                let _ = whole(&model, &data, n);
            }
            let start: Vec<usize> = shape.iter().map(|n| n / 2).collect();
            let count: Vec<usize> = shape.iter().zip(&start).map(|(n, start)| (n - start).min(3)).collect();
            let _ = window(&model, &data, n, &start, &count);
        }
    }
    let _ = super::open_lazy_bytes(data, "damaged.hdf", None);
}

#[test]
fn damaged_files_are_errors() {
    let rounds: usize = std::env::var("HDF_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    for name in FILES.into_iter().chain(["grids"]) {
        let whole = hdf(name);
        let mut random = Random(1234 + rounds as u64);
        for _ in 0..150 * rounds {
            let mut data = whole.clone();
            for _ in 0..1 + random.below(6) {
                let at = random.below(data.len());
                let value = [0, 1, 0x7f, 0x80, 0xff, random.below(256) as u8][random.below(6)];
                let run = if random.below(4) == 0 { 4 } else { 1 };
                data.iter_mut().skip(at).take(run).for_each(|b| *b = value);
            }
            if random.below(5) == 0 {
                data.truncate(random.below(data.len()));
            }
            try_all(data);
        }
        // Every byte of the directory in turn: that is where most of the harm is.
        for at in (4..whole.len().min(700)).chain(whole.len().saturating_sub(1500)..whole.len()).step_by(if rounds > 1 { 1 } else { 5 }) {
            let mut data = whole.clone();
            data[at] ^= 0xff;
            try_all(data);
        }
    }
}

#[test]
fn a_directory_whose_blocks_overlap_is_refused() {
    // Each block lists 65,535 elements and leads to one 12 bytes further on, so that together they
    // list far more than the file has room for.
    let blocks = 300_u32;
    let mut data = vec![0x0e, 3, 0x13, 1];
    for n in 0..blocks {
        let next = if n + 1 == blocks { 0 } else { 4 + 12 * (n + 1) };
        data.extend([0xff, 0xff]);
        data.extend(next.to_be_bytes());
        data.extend([0, 40, 0, 1, 0, 0]);
    }
    data.resize(data.len() + 6 + 12 * 65_535, 0);
    assert!(matches!(Model::open(&data), Err(Error::Format(_))));
}

#[test]
fn a_dataset_shorter_than_its_dimensions_is_an_error() {
    // One in three datasets loses half its bytes. GDAL 3.10.3 gives an error too.
    let mut data = hdf("by_gdal_bands");
    let at = data.windows(4).position(|w| w == [2, 0xbe, 0, 5]).unwrap();
    assert_eq!(data[at + 8..at + 12], 1200_u32.to_be_bytes());
    data[at + 8..at + 12].copy_from_slice(&600_u32.to_be_bytes());
    let model = Model::open(&data).unwrap();
    assert!(matches!(whole(&model, &data, 0), Err(Error::Format(why)) if why.contains("shorter")));
    // The rows it has are read, and the other datasets.
    assert!(window(&model, &data, 0, &[0, 0], &[5, 30]).is_ok());
    assert!(whole(&model, &data, 1).is_ok());
}

#[test]
fn huge_declared_band_counts_are_refused_before_allocating_band_metadata() {
    // A GDAL-written file patched to declare 400 million bands (as Layout::guessed picks).
    let mut gdal = hdf("by_gdal");
    let orig: Vec<u8> = [3_u16.to_be_bytes().as_slice(), &20_u32.to_be_bytes(), &30_u32.to_be_bytes(), &3_u32.to_be_bytes()].concat();
    let at = gdal.windows(orig.len()).position(|w| w == orig).unwrap();
    let huge: Vec<u8> = [4_000_000_000_u32, 500_000_000, 400_000_000].into_iter().flat_map(u32::to_be_bytes).collect();
    gdal[at + 2..at + 2 + huge.len()].copy_from_slice(&huge);
    assert!(matches!(super::open_lazy_bytes(gdal.clone(), "huge_gdal.hdf", None), Err(crate::Error::ResourceLimit(_))));
    let capped = crate::config::with_options(&[("TERRIO_MAX_BANDS", "4")], || super::open_lazy_bytes(gdal, "huge_gdal.hdf", None));
    assert!(matches!(capped, Err(crate::Error::ResourceLimit(ref msg)) if msg.contains("TERRIO_MAX_BANDS")));

    // A plain dataset with calibration (scale_factor + add_offset) and 400 million declared bands.
    let mut sdd = vec![0, 3];
    sdd.extend(&huge);
    sdd.extend([0, 106, 0, 1]);
    let mut cal = Vec::new();
    for v in [2.0_f64, 0.0, 1.0, 0.0] {
        cal.extend(v.to_be_bytes());
    }
    cal.extend(21_u32.to_be_bytes());
    let group: Vec<u8> = [701_u16, 1, 702, 1, 731, 1].into_iter().flat_map(u16::to_be_bytes).collect();
    let elements: [(u16, u16, &[u8]); 5] = [(106, 1, &[1, 21, 8, 1]), (701, 1, &sdd), (702, 1, &[0]), (731, 1, &cal), (720, 1, &group)];
    let mut scaled = vec![0x0e, 3, 0x13, 1];
    scaled.extend((elements.len() as u16).to_be_bytes());
    scaled.extend(0_u32.to_be_bytes());
    let mut off = scaled.len() + 12 * elements.len();
    for (tag, reference, bytes) in elements {
        scaled.extend(tag.to_be_bytes());
        scaled.extend(reference.to_be_bytes());
        scaled.extend((off as u32).to_be_bytes());
        scaled.extend((bytes.len() as u32).to_be_bytes());
        off += bytes.len();
    }
    for (_, _, bytes) in elements {
        scaled.extend(bytes);
    }
    assert!(matches!(super::open_lazy_bytes(scaled, "huge_scaled.hdf", None), Err(crate::Error::ResourceLimit(_))));
}

#[test]
fn partial_imcomp_and_truncated_deflate_are_handled_correctly() {
    use super::coders::Coder;
    use super::element::Body;

    // A valid 4x4 IMCOMP image (16 logical bytes) can be read as a 1-byte partial prefix.
    let raw = vec![0x13_u8, 0xdf, 0, 1];
    let body = Body::Compressed { len: 16, coder: Coder::Imcomp(4), stored: Box::new(Body::Plain(0..4)) };
    let mut prefix = [0_u8; 1];
    body.load_into(&raw, &mut prefix).unwrap();
    assert_eq!(prefix, [1]);

    // A zlib stream missing its 4-byte Adler-32 trailer fails when reading the full element,
    // while a partial prefix read still succeeds.
    let no_trailer = vec![0x78_u8, 0x01, 0x01, 0x01, 0x00, 0xfe, 0xff, 0x41];
    let full_body = Body::Compressed { len: 1, coder: Coder::Deflate(6), stored: Box::new(Body::Plain(0..no_trailer.len() as u64)) };
    let mut full = [0_u8; 1];
    assert!(matches!(full_body.load_into(&no_trailer, &mut full), Err(Error::Format(_))));

    let two_bytes_no_trailer = vec![0x78_u8, 0x01, 0x01, 0x02, 0x00, 0xfd, 0xff, 0x41, 0x42];
    let partial_body =
        Body::Compressed { len: 2, coder: Coder::Deflate(6), stored: Box::new(Body::Plain(0..two_bytes_no_trailer.len() as u64)) };
    let mut one = [0_u8; 1];
    partial_body.load_into(&two_bytes_no_trailer, &mut one).unwrap();
    assert_eq!(one, [0x41]);
}

#[test]
fn repeated_special_metadata_and_chunk_part_lists_are_bounded() {
    use super::array::Array;
    use super::element::{Directory, Meta};

    // Reading a sparse chunked array with [1, 1] chunks succeeds up to MAX_CHUNKS
    // grid positions and fails with TooLarge past that boundary before allocating its Part list.
    const LIMIT: usize = super::array::MAX_CHUNKS;
    let total_len = (LIMIT + 1) as u32;
    let mut special = vec![0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    special.extend(total_len.to_be_bytes());
    special.extend(1_u32.to_be_bytes());
    special.extend([0, 0, 0, 1, 0x07, 0xaa, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2]);
    for (len, chunk) in [(1_u32, 1_u32), (total_len, 1_u32)] {
        special.extend([1_u32, len, chunk].iter().flat_map(|n| n.to_be_bytes()));
    }
    special.extend([0, 0, 0, 0]);
    // A 0-record chunk-table Vdata (origin: 8B, tag: 2B, ref: 2B) so a read at LIMIT succeeds.
    let mut vdata = Vec::new();
    vdata.extend(0_u16.to_be_bytes());
    vdata.extend(0_u32.to_be_bytes());
    vdata.extend(12_u16.to_be_bytes());
    vdata.extend(3_u16.to_be_bytes());
    for v in [24_u16, 23, 23, 8, 2, 2, 0, 8, 10, 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 3, 0] {
        vdata.extend(v.to_be_bytes());
    }
    let mut chunk_file = vec![0x0e_u8, 3, 0x13, 1, 0, 3, 0, 0, 0, 0];
    let special_at = (chunk_file.len() + 36) as u32;
    let vdata_at = special_at + special.len() as u32;
    let bytes_at = vdata_at + vdata.len() as u32;
    for (tag, reference, at, len) in
        [(0x4000_u16 | 702, 1_u16, special_at, special.len() as u32), (1962, 1, vdata_at, vdata.len() as u32), (1963, 1, bytes_at, 0)]
    {
        chunk_file.extend(tag.to_be_bytes());
        chunk_file.extend(reference.to_be_bytes());
        chunk_file.extend(at.to_be_bytes());
        chunk_file.extend(len.to_be_bytes());
    }
    chunk_file.extend(&special);
    chunk_file.extend(&vdata);
    let meta = Meta::in_blocks(&chunk_file);
    let dir = Directory::read(&meta).unwrap();
    let body = dir.resolve(&meta, (702, 1)).unwrap();
    let array = Array { body, shape: vec![1, LIMIT + 1], size: 1, big: true, fill: vec![0], turned: false, grows: false };
    let over = Wanted { start: &[0, 0], count: &[1, LIMIT + 1], to: &[LIMIT + 1, 1] };
    assert!(matches!(array.read::<u8>(&dir, &chunk_file, &over, None, None), Err(Error::TooLarge(_))));
    let at_limit = Wanted { start: &[0, 0], count: &[1, LIMIT], to: &[LIMIT, 1] };
    let values = array.read::<u8>(&dir, &chunk_file, &at_limit, None, None).unwrap();
    assert_eq!(values.len(), LIMIT);
    assert!(values.iter().all(|&v| v == 0));

    // Repeated loads of a special linked metadata body (even with table=0) are charged cumulatively.
    let linked_head: Vec<u8> =
        [1_u16.to_be_bytes().as_slice(), &(4_u32 << 20).to_be_bytes(), &4096_u32.to_be_bytes(), &1_u32.to_be_bytes(), &0_u16.to_be_bytes()]
            .concat();
    let mut file = vec![0x0e_u8, 3, 0x13, 1, 0, 1, 0, 0, 0, 0];
    let at = (file.len() + 12) as u32;
    file.extend((0x4000_u16 | 1963).to_be_bytes());
    file.extend(1_u16.to_be_bytes());
    file.extend(at.to_be_bytes());
    file.extend((linked_head.len() as u32).to_be_bytes());
    file.extend(&linked_head);
    let meta = Meta::in_blocks(&file);
    let dir = Directory::read(&meta).unwrap();
    let mut hits = 0;
    let mut refused = false;
    for _ in 0..8 {
        match dir.bytes(&meta, (1963, 1)) {
            Ok(_) => hits += 1,
            Err(Error::Overrun(_)) => {
                refused = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert!(hits >= 1 && refused, "expected cumulative budget refusal after {hits} loads");
}

#[test]
fn file_authored_subdataset_attributes_are_ignored() {
    let mut items = super::Items::default();
    items.add(&[
        super::Attribute::text("SUBDATASET_1_NAME", b"/etc/passwd"),
        super::Attribute::text("SUBDATASET_1_DESC", b"forged"),
        super::Attribute::text("title", b"kept"),
    ]);
    let list = items.sorted();
    assert_eq!(list, vec![("title".to_string(), "kept".to_string())]);
    assert!(crate::formats::RasterDriver::HDF4.reads_by_window());
}

/// `eos.hdf` with another text for the structure of its grids, put at the end of the file.
fn with_structure(text: &str) -> Vec<u8> {
    let mut data = hdf("eos");
    // The bytes of the attribute, 32,000 a record, and the count of its records.
    let (at, table) = (490, 72_879);
    assert_eq!(data[at..at + 4], [0x07, 0xab, 0, 33]);
    let records = text.len().div_ceil(32_000);
    let (start, len) = (data.len() as u32, 32_000 * records);
    data[at + 4..at + 8].copy_from_slice(&start.to_be_bytes());
    data[at + 8..at + 12].copy_from_slice(&(len as u32).to_be_bytes());
    data[table + 2..table + 6].copy_from_slice(&(records as u32).to_be_bytes());
    data.extend(text.as_bytes());
    data.resize(start as usize + len, 0);
    data
}

/// The structure of a grid of `fields` fields, all of one dataset, with `merged` after them.
fn grid_of(name: &str, fields: usize, merged: &str) -> String {
    let field = "OBJECT=F\nDataFieldName=\"NDVI\"\nDimList=(\"YDim\",\"XDim\")\nEND_OBJECT=F\n".repeat(fields);
    format!(
        "GROUP=GridStructure\nGROUP=G\nGridName=\"{name}\"\nXDim=20\nYDim=10\nGROUP=DataField\n{field}END_GROUP=DataField\n\
         {merged}END_GROUP=G\nEND_GROUP=GridStructure\nEND\n"
    )
}

#[test]
fn a_long_name_repeated_by_many_fields_is_refused() {
    let open = |text: &str| super::open_lazy_bytes(with_structure(text), "names.hdf", None);
    // A long name, and many fields, are read when there aren't both.
    assert_eq!(open(&grid_of(&"p".repeat(100_000), 3, "")).unwrap().subdatasets().len(), 3);
    assert_eq!(open(&grid_of("grid", 2_000, "")).unwrap().subdatasets().len(), 2_000);
    // Each field's name holds its grid's: these would be 2 GB of names, of a file under 1 MB.
    let text = grid_of(&"p".repeat(500_000), 4_000, "");
    assert!(matches!(open(&text), Err(crate::Error::ResourceLimit(why)) if why.contains("repeats names")));
    // Each merged field keeps the name of the dataset that holds it.
    let list = "\"a\",".repeat(8_000);
    let merged = format!(
        "GROUP=MergedFields\nOBJECT=M\nMergedFieldName=\"{}\"\nFieldList=({list}\"b\")\nEND_OBJECT=M\nEND_GROUP=MergedFields\n",
        "m".repeat(500_000)
    );
    assert!(matches!(open(&grid_of("grid", 1, &merged)), Err(crate::Error::ResourceLimit(why)) if why.contains("repeats names")));
    let merged = format!(
        "GROUP=MergedFields\nOBJECT=M\nMergedFieldName=\"m\"\nFieldList=({}\"b\")\nEND_OBJECT=M\nEND_GROUP=MergedFields\n",
        "\"a\",".repeat(20_000)
    );
    assert!(matches!(open(&grid_of("grid", 1, &merged)), Err(crate::Error::ResourceLimit(why)) if why.contains("merges more than 16384")));
    assert!(matches!(open(&grid_of("grid", 20_000, "")), Err(crate::Error::ResourceLimit(why)) if why.contains("16384 fields")));
}

#[test]
fn a_long_name_of_a_group_of_many_datasets_is_refused() {
    let file = |name: &str, datasets: u16| {
        let shape = [0, 2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 106, 0, 1];
        let mut group = datasets.to_be_bytes().to_vec();
        group.extend((0..datasets).flat_map(|_| 720_u16.to_be_bytes()));
        group.extend((1..=datasets).flat_map(u16::to_be_bytes));
        group.extend((name.len() as u16).to_be_bytes());
        group.extend(name.as_bytes());
        // No class, nothing that extends it, version 3.
        group.extend([0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]);
        let dataset: Vec<u8> = [701_u16, 1, 702, 1].into_iter().flat_map(u16::to_be_bytes).collect();
        let mut elements: Vec<(u16, u16, &[u8])> = vec![(106, 1, &[1, 21, 8, 1]), (701, 1, &shape), (702, 1, &[7]), (1965, 1, &group)];
        elements.extend((1..=datasets).map(|n| (720, n, dataset.as_slice())));
        let mut out = vec![0x0e, 3, 0x13, 1];
        out.extend((elements.len() as u16).to_be_bytes());
        out.extend(0_u32.to_be_bytes());
        let mut at = out.len() + 12 * elements.len();
        for (tag, reference, bytes) in &elements {
            out.extend(tag.to_be_bytes());
            out.extend(reference.to_be_bytes());
            out.extend((at as u32).to_be_bytes());
            out.extend((bytes.len() as u32).to_be_bytes());
            at += bytes.len();
        }
        elements.iter().for_each(|(.., bytes)| out.extend(*bytes));
        out
    };
    let model = Model::open(&file("group", 2_000)).unwrap();
    assert_eq!((model.variables.len(), model.notes.len()), (2_000, 0));
    assert_eq!(model.variables[0].path[0], "group");
    // The path of each dataset has it: 120 MB, of a file of 100 KB.
    for datasets in [2_000, 150] {
        let model = Model::open(&file(&"g".repeat(60_000), datasets));
        assert!(matches!(model, Err(Error::Overrun(_))), "{datasets}");
    }
    // Whatever goes past the limit, a name or a record read after them, a file never opens with
    // some datasets left out for it. The record is read for each of the 130 datasets.
    let (mut opened, mut refused) = (0, 0);
    for padding in (0..12_000).step_by(1_000) {
        let mut data = file(&"g".repeat(60_000), 130);
        // The shared dimensions, made longer by what follows them.
        let at = 10 + 12;
        assert_eq!(data[at..at + 4], [0x02, 0xbd, 0, 1]);
        data[at + 8..at + 12].copy_from_slice(&(14_u32 + padding).to_be_bytes());
        match Model::open(&data) {
            Ok(model) => {
                assert_eq!((model.variables.len(), model.notes.len()), (130, 0), "{padding}");
                opened += 1;
            }
            Err(error) => {
                assert!(matches!(error, Error::Overrun(_)), "{padding}: {error}");
                refused += 1;
            }
        }
    }
    assert!(opened > 0 && refused > 0, "{opened} opened, {refused} refused");
    assert_eq!(Model::open(&file(&"g".repeat(60_000), 100)).unwrap().variables.len(), 100);
}
