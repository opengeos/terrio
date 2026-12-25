//! Compressed tiled GeoTIFFs read one after another, whole and by windows: the threads that decode the
//! tiles place them, in buffers that the tiles before them left. No read may see the samples of another.
use std::path::Path;
use terrio::raster::{Raster, RasterConfig, RasterData};
use terrio::{Cancellation, RasterDataset, RasterWriteOptions, Window, WindowOptions};

/// Tiles of 64 to 256 pixels, those at the right and the bottom cut by the image.
const W: usize = 300;
const H: usize = 300;
const BANDS: usize = 3;

/// Whether this build writes and reads tiles of a compression.
fn built(compression: &str) -> bool {
    compression != "LERC" || cfg!(feature = "lerc")
}

/// Samples that compress, differ from pixel to pixel and band to band, and depend on `seed`.
fn sample(i: usize, seed: usize) -> usize {
    let (band, row, col) = (i / (W * H), i / W % H, i % W);
    (row * 3 + col * 7 + band * 31 + seed * 57 + row * col % 11) % 251
}

fn samples(kind: &str, seed: usize) -> RasterData {
    let n = W * H * BANDS;
    match kind {
        "u8" => RasterData::U8((0..n).map(|i| sample(i, seed) as u8).collect()),
        "u16" => RasterData::U16((0..n).map(|i| sample(i, seed) as u16 * 200).collect()),
        _ => RasterData::F32((0..n).map(|i| sample(i, seed) as f32 * 0.25 - 10.0).collect()),
    }
}

fn write(path: &Path, compression: &str, kind: &str, interleave: &str, tile: u32, seed: usize) {
    let data = samples(kind, seed);
    let cfg = RasterConfig { cols: W, rows: H, bands: BANDS, data_type: data.data_type(), ..Default::default() };
    let options = RasterWriteOptions {
        compression: Some(compression.into()),
        tile_size: Some(tile),
        creation_options: vec![("INTERLEAVE".into(), interleave.into())],
        ..Default::default()
    };
    write_dataset(path, Raster::from_data_native(cfg, data).unwrap(), &options);
}

fn write_dataset(path: &Path, raster: Raster, options: &RasterWriteOptions) {
    terrio::write_raster_dataset(&RasterDataset::new(raster, false), path.to_str().unwrap(), options).unwrap();
}

/// The files, each with what it holds: one of each codec, sample type and interleaving, of two contents.
fn files(dir: &Path) -> Vec<(String, RasterData)> {
    let mut out = Vec::new();
    for (compression, kind) in
        [("ZSTD", "u8"), ("ZSTD", "u16"), ("ZSTD", "f32"), ("LERC", "f32"), ("LERC", "u16"), ("DEFLATE", "u16"), ("LZW", "f32")]
            .into_iter()
            .filter(|(compression, _)| built(compression))
    {
        // Three bands of Float32 make tiles of 192 KiB at 128 pixels, whose buffers are handed on, and of
        // 768 KiB at 256 pixels, which the threads place whether they are cached or not.
        for (interleave, tile) in [("PIXEL", 64), ("BAND", 64), ("PIXEL", 128), ("PIXEL", 256)] {
            for seed in [1, 2] {
                let path = dir.join(format!("{compression}_{kind}_{interleave}_{tile}_{seed}.tif"));
                write(&path, compression, kind, interleave, tile, seed);
                out.push((path.to_str().unwrap().to_string(), samples(kind, seed)));
            }
        }
    }
    // Lossy: what each file holds is what its tiles give one at a time.
    for seed in [1, 2] {
        let path = dir.join(format!("JPEG_{seed}.tif"));
        write(&path, "JPEG", "u8", "PIXEL", 64, seed);
        let path = path.to_str().unwrap().to_string();
        let mut whole = vec![0u8; W * H * BANDS];
        for (y, x) in (0..H).step_by(64).flat_map(|y| (0..W).step_by(64).map(move |x| (y, x))) {
            let window = Window::new(x, y, 64.min(W - x), 64.min(H - y));
            let RasterData::U8(tile) = read(&path, window, &[1, 2, 3]) else { panic!("{path}: not bytes") };
            for (i, v) in tile.into_iter().enumerate() {
                let (band, row, col) = (i / (window.width * window.height), i / window.width % window.height, i % window.width);
                whole[(band * H + y + row) * W + x + col] = v;
            }
        }
        let RasterData::U8(original) = samples("u8", seed) else { unreachable!() };
        let off = whole.iter().zip(&original).map(|(a, b)| u64::from(a.abs_diff(*b))).sum::<u64>() / whole.len() as u64;
        assert!(off < 60, "{path}: {off} off on average");
        out.push((path, RasterData::U8(whole)));
    }
    out
}

fn read(path: &str, window: Window, bands: &[usize]) -> RasterData {
    let options = WindowOptions { bands: bands.to_vec(), overview: None };
    terrio::open_raster_lazy(path).unwrap().read_window(window, &options).unwrap_or_else(|e| panic!("{path}: {e}")).raster.data
}

/// The window of `whole`, of its `bands` in their order.
fn crop(whole: &RasterData, window: Window, bands: &[usize]) -> RasterData {
    fn of<T: Copy>(whole: &[T], w: Window, bands: &[usize]) -> Vec<T> {
        let rows = bands.iter().flat_map(|b| (w.y..w.y + w.height).map(move |y| ((b - 1) * H + y) * W + w.x));
        rows.flat_map(|start| whole[start..start + w.width].iter().copied()).collect()
    }
    match whole {
        RasterData::U8(v) => RasterData::U8(of(v, window, bands)),
        RasterData::U16(v) => RasterData::U16(of(v, window, bands)),
        RasterData::F32(v) => RasterData::F32(of(v, window, bands)),
        _ => unreachable!(),
    }
}

fn same(a: &RasterData, b: &RasterData) -> bool {
    match (a, b) {
        (RasterData::U8(a), RasterData::U8(b)) => a == b,
        (RasterData::U16(a), RasterData::U16(b)) => a == b,
        (RasterData::F32(a), RasterData::F32(b)) => a == b,
        _ => false,
    }
}

const WINDOWS: [Window; 5] = [
    Window { x: 0, y: 0, width: W, height: H },
    Window { x: 0, y: 0, width: 64, height: 64 },
    Window { x: 30, y: 50, width: 200, height: 120 },
    // Cut tiles only.
    Window { x: 256, y: 192, width: 44, height: 18 },
    Window { x: 1, y: 1, width: W - 1, height: H - 1 },
];

/// Each file opened, read and closed in turn, several times over.
#[test]
fn files_read_in_turn_hold_their_own_samples() {
    let dir = tempfile::tempdir().unwrap();
    let files = files(dir.path());
    for round in 0..3 {
        for (i, (path, whole)) in files.iter().enumerate() {
            for window in [WINDOWS[(i + round) % WINDOWS.len()], WINDOWS[0]] {
                for bands in [&[1, 2, 3][..], &[3, 1], &[2]] {
                    assert!(same(&read(path, window, bands), &crop(whole, window, bands)), "{path} {window:?} {bands:?}, round {round}");
                }
            }
        }
    }
}

/// Float32 tiles whose predictor differences the samples as integers (2) or their bytes (3).
#[test]
fn predicted_floats_are_read_as_written() {
    let dir = tempfile::tempdir().unwrap();
    for compression in ["ZSTD", "DEFLATE", "LZW"] {
        for (interleave, predictor) in [("PIXEL", "2"), ("BAND", "2"), ("PIXEL", "3"), ("BAND", "3")] {
            let path = dir.path().join(format!("{compression}_{interleave}_{predictor}.tif"));
            let whole = samples("f32", 5);
            let cfg = RasterConfig { cols: W, rows: H, bands: BANDS, data_type: whole.data_type(), ..Default::default() };
            let options = RasterWriteOptions {
                compression: Some(compression.into()),
                tile_size: Some(64),
                creation_options: vec![("INTERLEAVE".into(), interleave.into()), ("PREDICTOR".into(), predictor.into())],
                ..Default::default()
            };
            write_dataset(&path, Raster::from_data_native(cfg, whole).unwrap(), &options);
            let mut d = tiff::decoder::Decoder::new(std::fs::File::open(&path).unwrap()).unwrap();
            assert_eq!(d.get_tag_u32(tiff::tags::Tag::Predictor).unwrap().to_string(), predictor);
            for window in WINDOWS {
                let got = read(path.to_str().unwrap(), window, &[1, 2, 3]);
                assert!(same(&got, &crop(&samples("f32", 5), window, &[1, 2, 3])), "{} {window:?}", path.display());
            }
        }
    }
}

/// The same from several threads at once, which share the buffers.
#[test]
fn files_read_at_once_hold_their_own_samples() {
    let dir = tempfile::tempdir().unwrap();
    let files = files(dir.path());
    std::thread::scope(|s| {
        for thread in 0..4 {
            let files = &files;
            s.spawn(move || {
                for i in 0..files.len() * 2 {
                    let (path, whole) = &files[(i * 5 + thread * 7) % files.len()];
                    let window = WINDOWS[(i + thread) % WINDOWS.len()];
                    assert!(same(&read(path, window, &[1, 2, 3]), &crop(whole, window, &[1, 2, 3])), "{path} {window:?}");
                }
            });
        }
    });
}

/// A tile that cannot be decoded is an error of its read, whichever thread meets it, and leaves nothing to
/// the reads after it.
#[test]
fn a_damaged_tile_fails_its_read_only() {
    let dir = tempfile::tempdir().unwrap();
    for (compression, kind) in [("ZSTD", "u16"), ("LERC", "f32"), ("DEFLATE", "u16"), ("JPEG", "u8")].into_iter().filter(|(c, _)| built(c))
    {
        let good = dir.path().join(format!("{compression}.tif"));
        write(&good, compression, kind, "PIXEL", if kind == "f32" { 128 } else { 64 }, 3);
        let whole = read(good.to_str().unwrap(), WINDOWS[0], &[1, 2, 3]);
        let bytes = std::fs::read(&good).unwrap();
        let mut d = tiff::decoder::Decoder::new(std::io::Cursor::new(&bytes)).unwrap();
        let tags = [tiff::tags::Tag::TileOffsets, tiff::tags::Tag::TileByteCounts];
        let [offsets, counts] = tags.map(|t| d.get_tag_u64_vec(t).unwrap());
        for tile in [0, offsets.len() / 2, offsets.len() - 1] {
            let mut damaged = bytes.clone();
            damaged[offsets[tile] as usize..][..counts[tile] as usize].fill(0);
            let bad = dir.path().join(format!("{compression}_{tile}.tif"));
            std::fs::write(&bad, damaged).unwrap();
            for _ in 0..3 {
                let mut lazy = terrio::open_raster_lazy(bad.to_str().unwrap()).unwrap();
                assert!(lazy.read_window(WINDOWS[0], &WindowOptions::default()).is_err(), "{compression}, tile {tile}");
                assert!(same(&read(good.to_str().unwrap(), WINDOWS[0], &[1, 2, 3]), &whole), "{compression} after tile {tile}");
            }
        }
    }
}

/// A read cancelled while its tiles are decoded gives an error or all its samples, and the next one its own.
#[test]
fn a_cancelled_read_leaves_the_next_one_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.tif");
    write(&path, "ZSTD", "f32", "PIXEL", 128, 4);
    let (path, whole) = (path.to_str().unwrap(), samples("f32", 4));
    let before = terrio::CancelToken::new();
    before.cancel();
    let cancel = Cancellation::from_token(before);
    let read_cancelled =
        terrio::open_raster_lazy(path).unwrap().read_window_with_cancel(WINDOWS[0], &WindowOptions::default(), Some(&cancel));
    assert!(matches!(read_cancelled, Err(terrio::Error::Cancelled)));
    // At any moment of the read: how many end before it depends on the machine.
    for micros in (0..60).map(|i| i * 50) {
        let token = terrio::CancelToken::new();
        let cancel = Cancellation::from_token(token.clone());
        let read_cancelled = std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(std::time::Duration::from_micros(micros));
                token.cancel();
            });
            terrio::open_raster_lazy(path).unwrap().read_window_with_cancel(WINDOWS[0], &WindowOptions::default(), Some(&cancel))
        });
        match read_cancelled {
            Ok(ds) => assert!(same(&ds.raster.data, &whole)),
            Err(terrio::Error::Cancelled) => {}
            Err(e) => panic!("{e}"),
        }
        assert!(same(&read(path, WINDOWS[0], &[1, 2, 3]), &whole), "after a read cancelled at {micros} µs");
    }
}
