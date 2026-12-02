//! Bounded-memory tests for lazy row-streaming PNG and baseline/progressive JPEG reads.
//!
//! Uses a process-wide counting allocator to verify that reading a small window from a large
//! non-interlaced PNG, baseline JPEG, or progressive JPEG scales with the window and the image
//! width rather than the full image size, and that a band-subset PNG strip cache stays within its
//! 16 MiB cap.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use terrio::formats::RasterDriver;
use terrio::raster::RasterData;
use terrio::{DataType, LazyRaster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(n: usize) {
    let held = HELD.fetch_add(n, Ordering::Relaxed) + n;
    PEAK.fetch_max(held, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        grow(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let start = HELD.load(Ordering::Relaxed);
    PEAK.store(start, Ordering::Relaxed);
    let out = f();
    (out, PEAK.load(Ordering::Relaxed).saturating_sub(start))
}

#[test]
fn large_png_and_jpeg_window_reads_use_bounded_memory() {
    // 4096 x 4096 x 3 bytes = 48 MiB uncompressed.
    let (cols, rows) = (4096usize, 4096usize);
    let full_bytes = cols * rows * 3;
    let dir = tempfile::tempdir().unwrap();

    // 1. Write a 4096x4096 non-interlaced RGB PNG row-by-row.
    let png_path = dir.path().join("large.png");
    {
        let file = std::io::BufWriter::new(std::fs::File::create(&png_path).unwrap());
        let mut enc = png::Encoder::new(file, cols as u32, rows as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_deflate_compression(png::DeflateCompression::Level(1));
        let mut w = enc.write_header().unwrap();
        let mut stream = w.stream_writer().unwrap();
        let mut row = vec![0u8; cols * 3];
        for r in 0..rows {
            for c in 0..cols {
                row[c * 3] = ((r + c) % 256) as u8;
                row[c * 3 + 1] = ((r * 3 + c) % 256) as u8;
                row[c * 3 + 2] = ((r ^ c) % 256) as u8;
            }
            stream.write_all(&row).unwrap();
        }
        stream.finish().unwrap();
        w.finish().unwrap();
    }

    // Open and read top, middle, and bottom 128x128 windows; peak allocation must stay far below
    // the 48 MiB uncompressed image size.
    let (mut png_lazy, open_peak) = peak(|| LazyRaster::open(png_path.to_str().unwrap()).unwrap());
    assert!(png_lazy.is_lazy());
    assert!(png_lazy.reads_by_window());
    assert_eq!(png_lazy.overviews(), Vec::<(usize, usize)>::new());
    assert!(open_peak < 1 << 20, "PNG open allocated {open_peak} bytes");

    for y in [0usize, 2000, 3968] {
        let (win, win_peak) = peak(|| png_lazy.read_window(Window::new(100, y, 128, 128), &WindowOptions::default()).unwrap());
        let RasterData::U8(v) = &win.raster.data else { panic!("expected U8") };
        assert_eq!(v[0], ((y + 100) % 256) as u8);
        assert_eq!(v[128 * 128], ((y * 3 + 100) % 256) as u8);
        assert_eq!(v[2 * 128 * 128], ((y ^ 100) % 256) as u8);
        assert!(win_peak < full_bytes / 16, "PNG 128x128 window at y={y} peaked at {win_peak} bytes (full image is {full_bytes} bytes)");
    }

    // A band-subset strip read of a multi-band PNG keeps the strip's decoded scanlines (every
    // band) for the next band's read, up to a 16 MiB cap: 1000 rows of 4096 x 3 bytes (12 MB)
    // are cached, while 2000 rows (24 MB) exceed the cap and stream row by row.
    const STRIP_CACHE_CAP: usize = 16 * 1024 * 1024;
    let band1 = WindowOptions { bands: vec![1], overview: None };
    let (strip, strip_peak) = peak(|| png_lazy.read_window(Window::new(0, 0, cols, 1000), &band1).unwrap());
    let strip_out = cols * 1000;
    assert_eq!(strip.raster.data.len(), strip_out);
    assert!(strip_peak > cols * 3 * 1000, "a 1000-row band-subset strip should be cached ({strip_peak} bytes)");
    assert!(strip_peak < STRIP_CACHE_CAP + strip_out + (1 << 20), "cached 1000-row strip peaked at {strip_peak} bytes");
    drop(strip);
    let (tall, tall_peak) = peak(|| png_lazy.read_window(Window::new(0, 1000, cols, 2000), &band1).unwrap());
    let tall_out = cols * 2000;
    assert_eq!(tall.raster.data.len(), tall_out);
    assert!(tall_peak < tall_out + (2 << 20), "uncached 2000-row band-subset strip peaked at {tall_peak} bytes");
    drop(tall);

    // 2. Write a 4096x4096 baseline JPEG and a 4096x4096 progressive JPEG.
    let mut rgb = vec![0u8; cols * rows * 3];
    for r in 0..rows {
        for c in 0..cols {
            let i = (r * cols + c) * 3;
            rgb[i] = ((r / 16 + c / 16) % 256) as u8;
            rgb[i + 1] = ((r / 8) % 256) as u8;
            rgb[i + 2] = ((c / 8) % 256) as u8;
        }
    }
    let base_path = dir.path().join("base.jpg");
    {
        let mut enc = jpeg_encoder::Encoder::new_file(&base_path, 75).unwrap();
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        enc.encode(&rgb, cols as u16, rows as u16, jpeg_encoder::ColorType::Rgb).unwrap();
    }
    let prog_path = dir.path().join("prog.jpg");
    {
        let mut enc = jpeg_encoder::Encoder::new_file(&prog_path, 75).unwrap();
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        enc.set_progressive(true);
        enc.encode(&rgb, cols as u16, rows as u16, jpeg_encoder::ColorType::Rgb).unwrap();
    }
    drop(rgb);

    for (label, path) in [("baseline", &base_path), ("progressive", &prog_path)] {
        let (mut lazy, open_peak) = peak(|| LazyRaster::open(path.to_str().unwrap()).unwrap());
        assert!(lazy.is_lazy(), "{label}");
        assert!(lazy.reads_by_window(), "{label}");
        assert_eq!(lazy.overviews(), vec![(2048, 2048), (1024, 1024), (512, 512)], "{label}");
        assert!(open_peak < 1 << 20, "{label} JPEG open allocated {open_peak} bytes");

        for y in [0usize, 2000, 3968] {
            let (win, win_peak) = peak(|| lazy.read_window(Window::new(100, y, 128, 128), &WindowOptions::default()).unwrap());
            assert_eq!((win.raster.cols, win.raster.rows, win.raster.bands), (128, 128, 3));
            assert!(
                win_peak < full_bytes / 16,
                "{label} JPEG 128x128 window at y={y} peaked at {win_peak} bytes (full image is {full_bytes} bytes)"
            );
        }
        // Overview windows (1/2, 1/4, 1/8) also stay bounded.
        for (ovr, (ow, oh)) in [(0, (2048, 2048)), (1, (1024, 1024)), (2, (512, 512))] {
            let (win, win_peak) = peak(|| {
                lazy.read_window(Window::new(ow - 128, oh - 128, 128, 128), &WindowOptions { bands: vec![], overview: Some(ovr) }).unwrap()
            });
            assert_eq!((win.raster.cols, win.raster.rows, win.raster.bands), (128, 128, 3));
            assert!(
                win_peak < full_bytes / 16,
                "{label} JPEG overview {ovr} 128x128 window peaked at {win_peak} bytes (full image is {full_bytes} bytes)"
            );
        }
    }

    // Verify LazyRaster::write streams PNG strip-by-strip to GeoTIFF cleanly.
    let small_cfg = RasterConfig { cols: 64, rows: 48, bands: 3, data_type: DataType::U8, ..Default::default() };
    let small_data = RasterData::U8((0..64 * 48 * 3).map(|i| (i % 251) as u8).collect());
    let small_ds = RasterDataset::with_driver(terrio::Raster::from_data_native(small_cfg, small_data).unwrap(), RasterDriver::PNG, false);
    let small_png = dir.path().join("small.png");
    terrio::write_raster_dataset(&small_ds, small_png.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let out_tif = dir.path().join("small.tif");
    let mut small_lazy = LazyRaster::open(small_png.to_str().unwrap()).unwrap();
    small_lazy.write(out_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let back = terrio::open_raster(out_tif.to_str().unwrap()).unwrap();
    assert_eq!(back.raster.data.to_f64_vec(), small_ds.raster.data.to_f64_vec());
}
