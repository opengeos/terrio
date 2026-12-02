//! Lazy PNG and JPEG reads opened by a relative path stay bound to the file resolved at
//! `LazyRaster::open` after the process working directory changes.
//!
//! `std::env::set_current_dir` changes process-wide state, so this binary holds a single test:
//! tests in one binary run in parallel and would race on the working directory.

use terrio::{LazyRaster, Window, WindowOptions};

/// Deferred PNG and JPEG reads, including a JPEG overview switch, read the file opened by a
/// relative path even after `chdir` to a directory holding a different file of the same name.
#[test]
fn relative_png_and_jpeg_reads_stay_bound_after_chdir() {
    let dir = tempfile::tempdir().unwrap();
    struct CwdGuard(std::path::PathBuf);
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _cwd_guard = CwdGuard(std::env::current_dir().unwrap());
    let dir_a = dir.path().join("dir_a");
    let dir_b = dir.path().join("dir_b");
    std::fs::create_dir(&dir_a).unwrap();
    std::fs::create_dir(&dir_b).unwrap();
    for (sub, val) in [(&dir_a, 30u8), (&dir_b, 220u8)] {
        let mut enc = png::Encoder::new(std::fs::File::create(sub.join("rel.png")).unwrap(), 64, 64);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&vec![val; 64 * 64]).unwrap();

        let jenc = jpeg_encoder::Encoder::new_file(sub.join("rel.jpg"), 95).unwrap();
        jenc.encode(&vec![val; 300 * 300], 300, 300, jpeg_encoder::ColorType::Luma).unwrap();
    }
    std::env::set_current_dir(&dir_a).unwrap();
    let mut rel_png = LazyRaster::open("rel.png").unwrap();
    let mut rel_jpg = LazyRaster::open("rel.jpg").unwrap();
    assert_eq!(rel_png.file_list().unwrap(), vec!["rel.png"]);
    assert_eq!(rel_jpg.file_list().unwrap(), vec!["rel.jpg"]);

    // Switch working directory to `dir_b` before any pixel read or overview switch.
    std::env::set_current_dir(&dir_b).unwrap();
    let p_mid = rel_png.read_window(Window::new(0, 32, 16, 16), &WindowOptions::default()).unwrap();
    let p_top = rel_png.read_window(Window::new(0, 0, 16, 16), &WindowOptions::default()).unwrap();
    assert!(p_mid.raster.data.to_f64_vec().iter().all(|&v| v == 30.0));
    assert!(p_top.raster.data.to_f64_vec().iter().all(|&v| v == 30.0));

    let j_full = rel_jpg.read_window(Window::new(0, 0, 16, 16), &WindowOptions::default()).unwrap();
    let j_ovr = rel_jpg.read_window(Window::new(0, 0, 16, 16), &WindowOptions { bands: vec![], overview: Some(0) }).unwrap();
    assert!(j_full.raster.data.to_f64_vec().iter().all(|&v| (v - 30.0).abs() <= 2.0));
    assert!(j_ovr.raster.data.to_f64_vec().iter().all(|&v| (v - 30.0).abs() <= 2.0));
}
