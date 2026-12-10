// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/jpeg/jpgdataset.cpp
// No code is translated from these sources.

//! JPEG rasters, read and written as GDAL's JPEG driver does: 8-bit, 1 or 3 bands written (and
//! 4-band CMYK or YCCK read), a world file for the georeferencing and the CRS in a `.aux.xml`
//! sidecar. 8-bit baseline and progressive JPEGs of 1 or 3 components with integer sampling ratios
//! are read lazily by rows, with GDAL's DCT-scaled overviews; other JPEGs (CMYK and YCCK among
//! them) are read whole. The codec is [`crate::jpeg`].

use super::LazyOpen;
use super::common;
use super::world_file::{read_world_file, remove_stale_world_file, write_world_file};
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::raster::RasterData;
use crate::raster::{DataType, Raster};
use crate::{BandMetadata, Error, RasterDataset, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn jpeg_err(path: Option<&Path>, e: crate::jpeg::DecodeError) -> Error {
    if let crate::jpeg::DecodeError::Io(io) = e {
        let message = match path {
            Some(p) => format!("{}: {io}", p.display()),
            None => format!("JPEG: {io}"),
        };
        return Error::Io(std::io::Error::new(io.kind(), message));
    }
    let message = match path {
        Some(p) => format!("{}: {e}", p.display()),
        None => format!("JPEG: {e}"),
    };
    if crate::jpeg::is_resource_refusal(&e) { Error::ResourceLimit(message) } else { Error::InvalidData(message) }
}

/// GDAL's color interpretations for a decoded JPEG (`JPGRasterBand::GetColorInterpretation`,
/// GDAL 3.13.3): Gray for 1 component, Red/Green/Blue for 3 components, and
/// Cyan/Magenta/Yellow/Black for 4-component CMYK/YCCK streams (which terrio exposes as 4 bands).
fn jpeg_band_metadata(bands: usize) -> Vec<BandMetadata> {
    let interps: &[&str] = match bands {
        1 => &["Gray"],
        3 => &["Red", "Green", "Blue"],
        4 => &["Cyan", "Magenta", "Yellow", "Black"],
        _ => &[],
    };
    interps.iter().map(|c| BandMetadata { color_interp: Some((*c).to_string()), ..Default::default() }).collect()
}

/// Row-streaming [`crate::cog::WindowSource`] for baseline and progressive JPEG rasters, exposing
/// GDAL's DCT-scaled 1/2, 1/4 and 1/8 levels as overviews.
struct JpegWindow {
    file_path: Option<PathBuf>,
    cols: usize,
    rows: usize,
    bands: usize,
    /// `(scale_denom, width, height)` for each DCT-scaled overview, largest first.
    overviews: Vec<(usize, usize, usize)>,
    state: Mutex<crate::jpeg::LazyJpegState>,
}

impl JpegWindow {
    fn open(source: crate::jpeg::JpegSource, path: Option<&Path>) -> Result<Option<(Self, RasterDataset)>> {
        let header = match crate::jpeg::JpegHeader::parse(&source, crate::jpeg::Color::Auto) {
            Ok(h) => h,
            // Resource refusals stay errors. Any other header error (an unsupported coding mode,
            // or a stream this strict prefix parser rejects) is left to the eager reader, whose
            // `jpeg::decode_file` falls back to `jpeg-decoder`, so files that opened before keep
            // opening.
            Err(e) if crate::jpeg::is_resource_refusal(&e) => return Err(jpeg_err(path, e)),
            Err(_) => return Ok(None),
        };
        let gt = path.and_then(read_world_file);
        let raster = common::raster_header(
            header.width,
            header.height,
            header.components,
            DataType::U8,
            gt.unwrap_or(common::NO_GEOTRANSFORM),
            Default::default(),
            None,
        )?;
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::JPEG, false);
        ds.geotransform_present = Some(gt.is_some());
        ds.band_metadata = jpeg_band_metadata(header.components);
        let overviews = crate::jpeg::gdal_overviews(header.width, header.height);
        let window = Self {
            file_path: path.map(Path::to_path_buf),
            cols: header.width,
            rows: header.height,
            bands: header.components,
            overviews,
            state: Mutex::new(crate::jpeg::LazyJpegState::new(source, header)),
        };
        Ok(Some((window, ds)))
    }
}

impl crate::cog::WindowSource for JpegWindow {
    /// The dataset's items (from the `.aux.xml` sidecar) describe the whole image, as an eager
    /// read gives them.
    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.overviews.iter().map(|&(_, w, h)| (w, h)).collect()
    }

    fn block_size(&self) -> Option<(usize, usize)> {
        Some((self.cols, 1))
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.file_path.as_ref().map(|p| vec![p.to_string_lossy().into_owned()]).unwrap_or_default())
    }

    fn reads_by_window(&self) -> bool {
        true
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        let (scale_denom, lw, lh) = if level == 0 {
            (1, self.cols, self.rows)
        } else {
            self.overviews.get(level - 1).copied().ok_or_else(|| {
                Error::InvalidArgument(format!("no overview {}: the raster has {} overview(s)", level - 1, self.overviews.len()))
            })?
        };
        window.check(lw, lh)?;
        let bands = crate::cog::read_bands(bands, self.bands)?;
        let state = self.state.get_mut().map_err(|_| Error::InvalidData("JPEG reader lock poisoned".into()))?;
        let data = state
            .read_window(scale_denom, window.x, window.y, window.width, window.height, &bands)
            .map_err(|e| jpeg_err(self.file_path.as_deref(), e))?;
        Ok(RasterData::U8(data))
    }
}

/// Whether `bytes` begin with the JPEG SOI marker (`0xFF 0xD8`).
pub(crate) fn is_jpeg_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8])
}

/// Returns `true` when `path` is a local JPEG whose headers are supported by the lazy
/// row-streaming reader (1- or 3-component 8-bit Huffman baseline, extended sequential or
/// progressive JPEG with integer component sampling ratios), without decoding image data.
pub(crate) fn local_jpeg_is_window_readable(path: &str) -> bool {
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else {
        return false;
    };
    let Ok(mut file) = std::fs::File::open(&p) else {
        return false;
    };
    let mut head = [0u8; 2];
    if file.read_exact(&mut head).is_err() || !is_jpeg_bytes(&head) {
        return false;
    }
    let source = crate::jpeg::JpegSource::File(crate::geotiff::FileCursor::new(file));
    crate::jpeg::JpegHeader::parse(&source, crate::jpeg::Color::Auto).is_ok()
}

/// Opens a local baseline or progressive JPEG for row-by-row lazy reading and DCT-scaled
/// overviews. Returns `None` when `path` is not a local JPEG or uses an unsupported coding mode.
pub(crate) fn open_lazy(path: &str) -> Option<Result<crate::LazyRaster>> {
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else { return None };
    let mut file = std::fs::File::open(&p).ok()?;
    let mut head = [0u8; 2];
    file.read_exact(&mut head).ok()?;
    if !is_jpeg_bytes(&head) {
        return None;
    }
    // Two bytes do not make a JPEG: the driver allow-list is checked only once the headers parse
    // (or fail for resources) as JPEG, so another raster starting `FF D8` falls through to its own
    // driver.
    let cursor = crate::geotiff::FileCursor::new(file);
    match JpegWindow::open(crate::jpeg::JpegSource::File(cursor), Some(&p)) {
        Ok(Some((reader, mut ds))) => {
            if let Err(e) = super::check_recognised(RasterDriver::JPEG, path) {
                return Some(Err(e));
            }
            super::nodata::apply_pam(path, &mut ds);
            Some(Ok(crate::LazyRaster::from_source(ds, Box::new(reader))))
        }
        Ok(None) => None,
        Err(e) => Some(super::check_recognised(RasterDriver::JPEG, path).and(Err(e))),
    }
}

/// Opens an in-memory baseline or progressive JPEG for row-by-row lazy reading and DCT-scaled
/// overviews. Returns [`LazyOpen::Eager`] for unsupported coding modes or headers the lazy
/// parser rejects (left to the eager reader), giving the original buffer back without copying.
pub(crate) fn open_lazy_bytes(bytes: Vec<u8>) -> Result<LazyOpen> {
    let shared = Arc::new(bytes);
    match JpegWindow::open(crate::jpeg::JpegSource::Bytes(Arc::clone(&shared)), None)? {
        Some((reader, ds)) => Ok(LazyOpen::Lazy(crate::LazyRaster::from_source(ds, Box::new(reader)))),
        None => Ok(LazyOpen::Eager(Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone()))),
    }
}

/// Reads a JPEG file with its world file, decoded as GDAL's JPEG driver decodes it (libjpeg's
/// output, see [`crate::jpeg`]).
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    let bytes = std::fs::read(path)?;
    // What the frame header declares (any frame type, progressive included), before the scans
    // are decoded (see `crate::declared`).
    if let Ok((cols, rows, bands)) = crate::jpeg::declared_frame_dimensions(&bytes) {
        crate::declared::check(cols, rows, bands, DataType::U8, false)?;
    }
    let img = crate::jpeg::decode_file(&bytes).map_err(|e| {
        let message = format!("{}: {e}", path.display());
        if crate::jpeg::is_resource_refusal(&e) { Error::ResourceLimit(message) } else { Error::InvalidData(message) }
    })?;
    let (cols, rows, bands) = (img.width, img.height, img.components);
    let n = cols * rows;
    let mut data = fallible::filled(fallible::len(&[n, bands], "the JPEG raster")?, 0u8, "the JPEG raster")?;
    for (i, px) in img.data.chunks_exact(bands).enumerate() {
        for (b, v) in px.iter().enumerate() {
            data[b * n + i] = *v;
        }
    }
    let gt = read_world_file(path);
    let raster =
        common::make_raster(cols, rows, bands, RasterData::U8(data), gt.unwrap_or(common::NO_GEOTRANSFORM), Default::default(), None)?;
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::JPEG, false);
    ds.geotransform_present = Some(gt.is_some());
    ds.band_metadata = jpeg_band_metadata(bands);
    Ok(ds)
}

/// Writes a JPEG file (see [`encode`]), its world file and its CRS sidecar.
pub(crate) fn write(r: &Raster, path: &Path, quality: Option<&str>, georeferenced: bool, band_metadata: &[BandMetadata]) -> Result<()> {
    let bytes = encode(r, quality)?;
    common::write_replacing(path, bytes)?;
    remove_stale_world_file(r, path, georeferenced)?;
    write_world_file(r, path, georeferenced)?;
    common::write_pam_with_bands(path, Some(&r.crs), None, r.bands, &r.metadata, band_metadata, &[])
}

/// Encodes a JPEG as GDAL's JPEG driver does (`JPGDataset::CreateCopy`, GDAL 3.12.1, with
/// libjpeg's defaults): 1 band as grayscale, 3 bands as YCbCr with 4:2:0 chroma subsampling (each
/// 2 x 2 block's chroma averaged, as libjpeg's `h2v2_downsample` averages it), the quantization
/// tables of the `QUALITY` creation option (1 to 100, default 75) scaled as libjpeg scales them,
/// and optimized Huffman tables (GDAL sets `optimize_coding`). Grayscale files hold only the
/// luminance table, as libjpeg's do. Other data types are rounded and saturated to Byte, with a
/// warning (see [`crate::warnings`]). GDAL also writes 4 bands (as CMYK) and 12-bit samples; terrio
/// does not.
pub(crate) fn encode(r: &Raster, quality: Option<&str>) -> Result<Vec<u8>> {
    let quality = quality.map(common::jpeg_quality).transpose()?.unwrap_or(75);
    let color = match r.bands {
        1 => jpeg_encoder::ColorType::Luma,
        3 => jpeg_encoder::ColorType::Rgb,
        n => {
            return Err(Error::Unsupported(format!(
                "JPEG driver doesn't support {n} bands: terrio writes 1 (grey) or 3 (RGB) bands (GDAL also writes 4, as CMYK)"
            )));
        }
    };
    let (Ok(w), Ok(h)) = (u16::try_from(r.cols), u16::try_from(r.rows)) else {
        return Err(Error::Unsupported("JPEG files are at most 65535 pixels wide and high".into()));
    };
    let converted;
    let r = if r.data_type == DataType::U8 {
        r
    } else {
        converted = common::convert_with_warning(r, DataType::U8, "JPEG");
        &converted
    };
    let RasterData::U8(v) = &r.data else { unreachable!("converted above") };
    let n = r.cols * r.rows;
    let mut samples = fallible::filled(fallible::len(&[n, r.bands], "the JPEG image")?, 0u8, "the JPEG image")?;
    for (i, px) in samples.chunks_exact_mut(r.bands).enumerate() {
        for (b, s) in px.iter_mut().enumerate() {
            *s = v[b * n + i];
        }
    }
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, quality);
    if r.bands == 3 {
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        enc.set_chroma_subsampling_method(jpeg_encoder::ChromaSubsamplingMethod::Average);
    }
    enc.set_optimized_huffman_tables(true);
    enc.encode(&samples, w, h, color).map_err(|e| Error::InvalidData(format!("JPEG: {e}")))?;
    if r.bands == 1 {
        drop_chroma_table(&mut out);
    }
    Ok(out)
}

/// Removes the chroma quantization table that jpeg-encoder writes for a grayscale image too, in a
/// DQT segment of its own that no component uses: 69 bytes that GDAL's files do not have.
fn drop_chroma_table(jpeg: &mut Vec<u8>) {
    let mut i = 2;
    while i + 4 < jpeg.len() && jpeg[i] == 0xFF && jpeg[i + 1] != 0xDA {
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        // One 8-bit table (precision 0, id 1): the marker's length, then 1 + 64 bytes.
        if jpeg[i + 1] == 0xDB && len == 67 && jpeg[i + 4] == 0x01 && i + 2 + len <= jpeg.len() {
            jpeg.drain(i..i + 2 + len);
            return;
        }
        i += 2 + len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The eager JPEG reader checks what a progressive frame header declares before decoding: a
    /// header declaring 30000 x 20000 x 3 bytes is refused naming the bound, not decoded.
    #[test]
    fn read_jpeg_bounds_progressive_frames_from_their_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progressive.jpg");
        // SOF2 (progressive), 8-bit, 20000 rows x 30000 columns, 3 components; no scans.
        let header = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0x4e, 0x20, 0x75, 0x30, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
        std::fs::write(&path, header).unwrap();
        let refused = crate::config::with_options(&[(crate::declared::MAX_DECLARED_BYTES_OPTION, "1000000")], || read(&path));
        let declared = format!("{} bytes", 30000u64 * 20000 * 3);
        assert!(
            matches!(&refused, Err(Error::ResourceLimit(m)) if m.contains(crate::declared::MAX_DECLARED_BYTES_OPTION) && m.contains(&declared)),
            "{:?}",
            refused.err()
        );
    }

    /// The marker segments of a JPEG up to its first scan: `(marker, payload)`.
    fn segments(b: &[u8]) -> Vec<(u8, &[u8])> {
        let mut out = Vec::new();
        let mut i = 2;
        while i + 4 <= b.len() && b[i] == 0xFF {
            let marker = b[i + 1];
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            out.push((marker, &b[i + 4..i + 2 + len]));
            if marker == 0xDA {
                break;
            }
            i += 2 + len;
        }
        out
    }

    /// The quantization tables of a JPEG (8-bit, as baseline files have them), by table id.
    fn quant_tables(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        for (_, p) in segments(b).into_iter().filter(|(m, _)| *m == 0xDB) {
            for t in p.as_chunks::<65>().0.iter() {
                assert_eq!(t[0] >> 4, 0, "8-bit tables");
                out.push((t[0] & 0x0F, t[1..].to_vec()));
            }
        }
        out
    }

    /// The baseline frame header's components: `(id, sampling factors byte, table id)`.
    fn frame_components(b: &[u8]) -> Vec<(u8, u8, u8)> {
        let (_, sof) = segments(b).into_iter().find(|(m, _)| *m == 0xC0).expect("a baseline frame");
        sof[6..].as_chunks::<3>().0.iter().map(|c| (c[0], c[1], c[2])).collect()
    }

    /// Annex K's luminance table scaled as libjpeg scales it (`jpeg_quality_scaling`,
    /// `jpeg_add_quant_table` with baseline values), in zigzag order its first values are DC and
    /// the first AC coefficients: 16, 11, 12.
    fn libjpeg_luma(quality: u32) -> [u8; 3] {
        let scale = if quality < 50 { 5000 / quality } else { 200 - 2 * quality };
        [16u32, 11, 12].map(|v| ((v * scale + 50) / 100).clamp(1, 255) as u8)
    }

    fn rgb(cols: usize, rows: usize, v: Vec<u8>) -> Raster {
        common::make_raster(cols, rows, v.len() / (cols * rows), RasterData::U8(v), common::NO_GEOTRANSFORM, Default::default(), None)
            .unwrap()
    }

    /// `QUALITY` sets the tables as libjpeg scales them (GDAL's default 75 when not given), and
    /// three bands are YCbCr with 4:2:0 chroma, one band grayscale, as GDAL's JPEG driver writes
    /// them (`JPGDataset::CreateCopy`).
    #[test]
    fn jpeg_quality_and_chroma_subsampling_as_gdal() {
        let (cols, rows) = (40, 24);
        let v: Vec<u8> = (0..3 * cols * rows).map(|i| ((i * 37) % 256) as u8).collect();
        let r = rgb(cols, rows, v.clone());
        for (option, quality) in [(None, 75), (Some("50"), 50), (Some("75"), 75), (Some("90"), 90), (Some("95"), 95), (Some("85.9"), 85)] {
            let b = encode(&r, option).unwrap();
            let tables = quant_tables(&b);
            let luma = &tables.iter().find(|(id, _)| *id == 0).expect("table 0").1;
            assert_eq!(luma[..3], libjpeg_luma(quality), "QUALITY={option:?}");
            // Y sampled 2 x 2, Cb and Cr 1 x 1: 4:2:0.
            let comps = frame_components(&b);
            assert_eq!(comps.iter().map(|c| c.1).collect::<Vec<_>>(), [0x22, 0x11, 0x11], "QUALITY={option:?}");
        }
        let gray = rgb(cols, rows, v[..cols * rows].to_vec());
        let b = encode(&gray, Some("80")).unwrap();
        assert_eq!(frame_components(&b).iter().map(|c| c.1).collect::<Vec<_>>(), [0x11]);
        // The luminance table only, as libjpeg writes a grayscale file.
        let tables = quant_tables(&b);
        assert_eq!(tables.iter().map(|t| t.0).collect::<Vec<_>>(), [0]);
        assert_eq!(tables[0].1[..3], libjpeg_luma(80));
        let img = crate::jpeg::decode_file(&b).unwrap();
        assert_eq!((img.width, img.height, img.components), (cols, rows, 1));
    }

    /// The 4:2:0 chroma is each 2 x 2 block's average (libjpeg's `h2v2_downsample`), not one
    /// pixel's: on a checkerboard of red and blue pixels the decoded image keeps their mean, 127.5
    /// in red and in blue; taking the top-left (red) pixel's chroma gives a red mean near 230.
    #[test]
    fn jpeg_chroma_is_averaged_as_libjpeg_averages_it() {
        let (cols, rows) = (32, 32);
        let n = cols * rows;
        let red = |i: usize| (i / cols + i % cols).is_multiple_of(2);
        let mut v = vec![0u8; 3 * n];
        for i in 0..n {
            if red(i) {
                v[i] = 255;
            } else {
                v[2 * n + i] = 255;
            }
        }
        let b = encode(&rgb(cols, rows, v), Some("100")).unwrap();
        let img = crate::jpeg::decode_file(&b).unwrap();
        let mean = |c: usize| img.data.as_chunks::<3>().0.iter().map(|p| p[c] as f64).sum::<f64>() / n as f64;
        assert!((mean(0) - 127.5).abs() < 4.0 && (mean(2) - 127.5).abs() < 4.0, "mean red {} blue {}", mean(0), mean(2));
    }

    /// GDAL's refusals: a quality outside 1 to 100 (read with `atoi`), and band counts it does not
    /// write; terrio does not write GDAL's 4-band CMYK either.
    #[test]
    fn jpeg_refuses_what_gdal_refuses() {
        let r = rgb(4, 4, vec![9; 48]);
        for q in ["0", "101", "-5", "abc"] {
            let err = encode(&r, Some(q)).unwrap_err().to_string();
            assert!(err.contains(&format!("QUALITY={q} is not a legal value in the range 1-100.")), "{err}");
        }
        for bands in [2, 4, 5] {
            let err = encode(&rgb(4, 4, vec![9; 16 * bands]), None).unwrap_err().to_string();
            assert!(err.contains(&format!("doesn't support {bands} bands")), "{err}");
        }
    }

    /// Through the public write path, as `terrio.rio` writes it: the `QUALITY` creation option
    /// reaches the encoder, and the pixels decode close to the source.
    #[test]
    fn jpeg_write_path_takes_the_quality_option() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (48, 32);
        let v: Vec<u8> = (0..3 * cols * rows).map(|i| ((i % cols) * 4 + (i / cols % rows) * 2) as u8).collect();
        let ds = RasterDataset::with_driver(rgb(cols, rows, v.clone()), RasterDriver::GTiff, false);
        for quality in [60u32, 90] {
            let p = dir.path().join(format!("q{quality}.jpg"));
            let options = crate::RasterWriteOptions {
                driver: Some(RasterDriver::JPEG),
                creation_options: vec![("quality".into(), quality.to_string())],
                ..Default::default()
            };
            crate::write_raster_dataset(&ds, p.to_str().unwrap(), &options).unwrap();
            let b = std::fs::read(&p).unwrap();
            assert_eq!(quant_tables(&b)[0].1[..3], libjpeg_luma(quality), "QUALITY={quality}");
            let back = read(&p).unwrap();
            let RasterData::U8(got) = &back.raster.data else { panic!("Byte bands") };
            let mse = got.iter().zip(&v).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / v.len() as f64;
            assert!(10.0 * (255.0f64.powi(2) / mse.max(1e-9)).log10() > 30.0, "QUALITY={quality}: MSE {mse}");
        }
    }

    /// Lazy JPEG reading for baseline and progressive files (including issue #1381's 2600x1800
    /// dimensions): exposes GDAL's DCT-scaled 1/2, 1/4 and 1/8 overviews, reads arbitrary windows
    /// and resampled reads, and matches eager full-resolution reads bit-for-bit.
    #[test]
    fn lazy_jpeg_overviews_windows_and_resampled_reads() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (1031usize, 773usize);
        let rgb_interleaved: Vec<u8> = (0..cols * rows)
            .flat_map(|i| {
                let (x, y) = (i % cols, i / cols);
                [((x * 3 + y * 5) % 256) as u8, ((x * 7 + y * 2) % 256) as u8, (255 - (x + y) % 256) as u8]
            })
            .collect();

        let base_path = dir.path().join("base.jpg");
        let prog_path = dir.path().join("prog.jpg");
        {
            let mut enc = jpeg_encoder::Encoder::new_file(&base_path, 80).unwrap();
            enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
            enc.encode(&rgb_interleaved, cols as u16, rows as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        }
        {
            let mut enc = jpeg_encoder::Encoder::new_file(&prog_path, 80).unwrap();
            enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
            enc.set_progressive(true);
            enc.encode(&rgb_interleaved, cols as u16, rows as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        }
        std::fs::write(dir.path().join("base.jgw"), "0.5\n0.0\n0.0\n-0.5\n10.25\n20.75\n").unwrap();

        let eager_base = read(&base_path).unwrap();
        let mut lazy_base = crate::LazyRaster::open(base_path.to_str().unwrap()).unwrap();
        let mut lazy_prog = crate::LazyRaster::open(prog_path.to_str().unwrap()).unwrap();
        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(std::fs::read(&prog_path).unwrap(), "prog.jpg").unwrap();

        let expected_ovrs = vec![(516, 387), (258, 194), (129, 97)];
        assert!(lazy_base.is_lazy() && lazy_base.reads_by_window());
        assert!(lazy_prog.is_lazy() && lazy_prog.reads_by_window());
        assert!(lazy_mem.is_lazy() && lazy_mem.reads_by_window());
        assert_eq!(lazy_base.overviews(), expected_ovrs);
        assert_eq!(lazy_prog.overviews(), expected_ovrs);
        assert_eq!(lazy_mem.overviews(), expected_ovrs);
        assert!(lazy_base.geotransform_present());
        assert_eq!(lazy_base.geo_transform(), eager_base.geo_transform());
        assert_eq!(lazy_base.file_list().unwrap(), vec![base_path.to_string_lossy().into_owned()]);
        assert!(lazy_mem.file_list().unwrap().is_empty());

        // Full resolution matches eager read bit-for-bit.
        let full_base = lazy_base.read().unwrap();
        let full_prog = lazy_prog.read().unwrap();
        assert_eq!(full_base.raster.data.to_f64_vec(), eager_base.raster.data.to_f64_vec());
        assert_eq!(full_prog.raster.data.to_f64_vec(), eager_base.raster.data.to_f64_vec());

        // Every overview level (1/2, 1/4, 1/8) matches between baseline, progressive, and in-memory bytes.
        for (i, &(ow, oh)) in expected_ovrs.iter().enumerate() {
            let opts = crate::WindowOptions { bands: vec![], overview: Some(i) };
            let ob = lazy_base.read_window(crate::Window::full(ow, oh), &opts).unwrap();
            let op = lazy_prog.read_window(crate::Window::full(ow, oh), &opts).unwrap();
            let om = lazy_mem.read_window(crate::Window::full(ow, oh), &opts).unwrap();
            assert_eq!(ob.raster.data.to_f64_vec(), op.raster.data.to_f64_vec(), "overview {i}");
            assert_eq!(ob.raster.data.to_f64_vec(), om.raster.data.to_f64_vec(), "overview {i} mem");
        }

        // Resampled read matching overview 1 (258x194) produces the exact overview 1 pixels.
        let ov1 =
            lazy_base.read_window(crate::Window::full(258, 194), &crate::WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
        let resampled =
            lazy_base.read_resampled(&crate::ResampledReadOptions { size: (258, 194), bands: vec![1], ..Default::default() }).unwrap();
        assert_eq!(resampled.raster.data.to_f64_vec(), ov1.raster.data.to_f64_vec());
    }

    /// 4-component CMYK/YCCK JPEGs fall back to the eager decoder so lazy and eager reads agree
    /// bit-for-bit (and progressive Adobe YCCK keeps `jpeg-decoder`'s conversion).
    #[test]
    fn four_component_jpeg_lazy_and_eager_reads_agree() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (24usize, 20usize);
        let cmyk: Vec<u8> = (0..cols * rows)
            .flat_map(|i| {
                let (x, y) = (i % cols, i / cols);
                [((x * 9) % 256) as u8, ((y * 11) % 256) as u8, (((x + y) * 7) % 256) as u8, ((255 - x * 5) % 256) as u8]
            })
            .collect();

        for (name, progressive, color_type) in
            [("prog_ycck.jpg", true, jpeg_encoder::ColorType::CmykAsYcck), ("base_cmyk.jpg", false, jpeg_encoder::ColorType::Cmyk)]
        {
            let path = dir.path().join(name);
            let mut enc = jpeg_encoder::Encoder::new_file(&path, 85).unwrap();
            enc.set_progressive(progressive);
            enc.encode(&cmyk, cols as u16, rows as u16, color_type).unwrap();

            let eager = read(&path).unwrap();
            let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
            assert!(!lazy.is_lazy(), "{name}: 4-component JPEG should stay eager");
            assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec(), "{name}");

            let mut lazy_mem = crate::memory::open_raster_lazy_bytes(std::fs::read(&path).unwrap(), name).unwrap();
            assert!(!lazy_mem.is_lazy(), "{name}: in-memory 4-component JPEG should stay eager");
            assert_eq!(lazy_mem.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec(), "{name} mem");
        }
    }

    /// A JPEG whose headers the strict lazy parser rejects with an error other than a resource
    /// refusal (here a baseline scan declaring successive approximation `Ah = Al = 15`, which
    /// libjpeg-turbo 3.2.1 only warns about) still opens, local and in memory, through the eager
    /// reader, with the eager pixels, as it did before lazy JPEG reads.
    #[test]
    fn jpeg_rejected_by_lazy_header_parser_opens_eagerly() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (24u16, 16u16);
        let gray: Vec<u8> = (0..cols as usize * rows as usize).map(|i| (i * 7 % 251) as u8).collect();
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 90).encode(&gray, cols, rows, jpeg_encoder::ColorType::Luma).unwrap();
        let sos = jpg.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
        let len = u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
        let ah_al = sos + 2 + len - 1;
        assert_eq!(jpg[ah_al], 0);
        jpg[ah_al] = 0xff;

        let source = crate::jpeg::JpegSource::Bytes(Arc::new(jpg.clone()));
        let Err(err) = crate::jpeg::JpegHeader::parse(&source, crate::jpeg::Color::Auto) else {
            panic!("lazy header parser should reject Ah/Al = 15");
        };
        assert!(!crate::jpeg::is_resource_refusal(&err) && !crate::jpeg::is_unsupported(&err), "{err}");

        let path = dir.path().join("ah_al.jpg");
        std::fs::write(&path, &jpg).unwrap();
        let eager = read(&path).unwrap();
        let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(!lazy.is_lazy());
        assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(jpg, "ah_al.jpg").unwrap();
        assert!(!lazy_mem.is_lazy());
        assert_eq!(lazy_mem.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
    }

    /// The two-byte `FF D8` test alone does not refuse a raster under an allow-list without JPEG:
    /// a stream the lazy JPEG parser rejects falls through to the other drivers, as before lazy
    /// JPEG reads, while a real JPEG is still refused, locally and in memory.
    #[test]
    fn jpeg_allow_list_refuses_only_streams_parsed_as_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let mut not_jpeg = vec![0xffu8, 0xd8];
        not_jpeg.extend([0u8; 62]);
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 90).encode(&[7u8; 64], 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
        let (not_path, jpg_path) = (dir.path().join("not.bin"), dir.path().join("real.jpg"));
        std::fs::write(&not_path, &not_jpeg).unwrap();
        std::fs::write(&jpg_path, &jpg).unwrap();

        let option = ("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()));
        crate::config::push_scope(std::collections::HashMap::from([option]));
        let refused = |e: &Error| e.to_string().contains("JPEG driver is not allowed");
        let local_not = crate::LazyRaster::open(not_path.to_str().unwrap()).err();
        let mem_not = crate::memory::open_raster_lazy_bytes(not_jpeg, "not.bin").err();
        let local_jpg = crate::LazyRaster::open(jpg_path.to_str().unwrap()).err();
        let mem_jpg = crate::memory::open_raster_lazy_bytes(jpg, "real.jpg").err();
        crate::config::pop_scope();

        assert!(local_not.as_ref().is_none_or(|e| !refused(e)), "{local_not:?}");
        assert!(mem_not.as_ref().is_none_or(|e| !refused(e)), "{mem_not:?}");
        assert!(local_jpg.as_ref().is_some_and(refused), "{local_jpg:?}");
        assert!(mem_jpg.as_ref().is_some_and(refused), "{mem_jpg:?}");
    }

    /// A failed read of a lazily read JPEG is an I/O error, while running out of input is a
    /// truncated (invalid) stream.
    #[test]
    fn jpeg_read_failures_stay_io_errors_and_truncation_is_invalid_data() {
        let failed = crate::jpeg::DecodeError::from(std::io::Error::other("device error"));
        let err = jpeg_err(Some(Path::new("a.jpg")), failed);
        assert!(matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::Other && e.to_string() == "a.jpg: device error"), "{err:?}");
        let eof = crate::jpeg::DecodeError::from(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        assert!(matches!(jpeg_err(None, eof), Error::InvalidData(_)));
    }

    /// When the in-memory lazy JPEG probe declines (a 4-component CMYK JPEG), it returns the
    /// caller's original `Vec<u8>` buffer without copying.
    #[test]
    fn in_memory_cmyk_jpeg_fallback_returns_original_buffer_without_copying() {
        let mut cmyk_jpg = Vec::new();
        let enc = jpeg_encoder::Encoder::new(&mut cmyk_jpg, 85);
        enc.encode(&[10u8, 20, 30, 40].repeat(64), 8, 8, jpeg_encoder::ColorType::Cmyk).unwrap();
        let jpg_ptr = cmyk_jpg.as_ptr();
        let returned_jpg = match open_lazy_bytes(cmyk_jpg).unwrap() {
            LazyOpen::Lazy(_) => panic!("4-component CMYK JPEG should decline lazy open"),
            LazyOpen::Eager(buf) => buf,
        };
        assert_eq!(returned_jpg.as_ptr(), jpg_ptr, "CMYK JPEG fallback must return the original Vec without copying");
    }

    /// Both lazy (`JpegWindow::open`) and eager (`read`) JPEG readers populate GDAL's color
    /// interpretations: Gray for 1-component, Red/Green/Blue for 3-component (baseline and
    /// progressive, local and in-memory), and Cyan/Magenta/Yellow/Black for 4-component CMYK and
    /// Adobe YCCK (both baseline and progressive, with YCCK converted to CMYK before labeling).
    #[test]
    fn jpeg_color_interpretations_for_gray_rgb_and_cmyk() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (16usize, 12usize);
        let n = cols * rows;
        let gray: Vec<u8> = (0..n).map(|i| (i * 5 % 256) as u8).collect();
        let rgb_px: Vec<u8> = (0..3 * n).map(|i| (i * 7 % 256) as u8).collect();
        let cmyk_px: Vec<u8> = (0..4 * n).map(|i| (i * 11 % 256) as u8).collect();

        fn interps_of(bm: &[BandMetadata]) -> Vec<Option<&str>> {
            bm.iter().map(|m| m.color_interp.as_deref()).collect()
        }

        for (name, pixels, color_type, progressive, expect_lazy, expected) in [
            ("gray_base.jpg", &gray, jpeg_encoder::ColorType::Luma, false, true, &["Gray"][..]),
            ("gray_prog.jpg", &gray, jpeg_encoder::ColorType::Luma, true, true, &["Gray"][..]),
            ("rgb_base.jpg", &rgb_px, jpeg_encoder::ColorType::Rgb, false, true, &["Red", "Green", "Blue"][..]),
            ("rgb_prog.jpg", &rgb_px, jpeg_encoder::ColorType::Rgb, true, true, &["Red", "Green", "Blue"][..]),
            ("cmyk_base.jpg", &cmyk_px, jpeg_encoder::ColorType::Cmyk, false, false, &["Cyan", "Magenta", "Yellow", "Black"][..]),
            ("ycck_base.jpg", &cmyk_px, jpeg_encoder::ColorType::CmykAsYcck, false, false, &["Cyan", "Magenta", "Yellow", "Black"][..]),
            ("ycck_prog.jpg", &cmyk_px, jpeg_encoder::ColorType::CmykAsYcck, true, false, &["Cyan", "Magenta", "Yellow", "Black"][..]),
        ] {
            let path = dir.path().join(name);
            let mut enc = jpeg_encoder::Encoder::new_file(&path, 85).unwrap();
            enc.set_progressive(progressive);
            enc.encode(pixels, cols as u16, rows as u16, color_type).unwrap();
            let want_opt: Vec<Option<&str>> = expected.iter().copied().map(Some).collect();

            let eager = read(&path).unwrap();
            assert_eq!(interps_of(&eager.band_metadata), want_opt, "{name} eager band_metadata");
            assert_eq!((1..=expected.len()).map(|b| eager.band_color_interp(b)).collect::<Vec<_>>(), expected, "{name} eager");

            if matches!(color_type, jpeg_encoder::ColorType::CmykAsYcck) && !progressive {
                // Baseline Adobe YCCK must be converted to CMYK samples matching libjpeg-turbo's
                // `ycck_cmyk_convert` (Adobe-inverted CMYK, the same convention as `cmyk_base.jpg`,
                // i.e. `255 - v` relative to `jpeg-decoder`'s uninverted CMYK), not left as raw
                // Y/Cb/Cr/K planes.
                let raw_bytes = std::fs::read(&path).unwrap();
                let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(&raw_bytes));
                let ref_interleaved = dec.decode().unwrap();
                let ref_slice = ref_interleaved.as_slice();
                let raw_ycck = crate::jpeg::decode(&raw_bytes, crate::jpeg::Color::Raw).unwrap();
                let raw_slice = raw_ycck.data.as_slice();
                let RasterData::U8(got) = &eager.raster.data else { panic!("Byte bands") };
                let max_diff = (0..n).flat_map(|i| (0..4).map(move |b| got[b * n + i].abs_diff(255 - ref_slice[4 * i + b]))).max().unwrap();
                let raw_diff =
                    (0..n).flat_map(|i| (0..4).map(move |b| raw_slice[4 * i + b].abs_diff(255 - ref_slice[4 * i + b]))).max().unwrap();
                assert!(raw_diff > 50, "{name}: fixture must distinguish YCCK from CMYK (raw_diff={raw_diff})");
                assert!(max_diff <= 4, "{name}: baseline YCCK must convert to CMYK (max diff vs inverted jpeg-decoder: {max_diff})");
            }

            let opened = crate::open_raster(path.to_str().unwrap()).unwrap();
            assert_eq!(interps_of(&opened.band_metadata), want_opt, "{name} open_raster");

            let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
            assert_eq!(lazy.is_lazy(), expect_lazy, "{name} laziness");
            assert_eq!(interps_of(lazy.band_metadata()), want_opt, "{name} lazy band_metadata");
            let header = lazy.header();
            assert_eq!((1..=expected.len()).map(|b| header.band_color_interp(b)).collect::<Vec<_>>(), expected, "{name} header");
            let full = lazy.read().unwrap();
            assert_eq!(interps_of(&full.band_metadata), want_opt, "{name} lazy full read");

            if expected.len() == 3 {
                let subset =
                    lazy.read_window(crate::Window::new(0, 0, 8, 8), &crate::WindowOptions { bands: vec![3, 1], overview: None }).unwrap();
                assert_eq!(interps_of(&subset.band_metadata), vec![Some("Blue"), Some("Red")], "{name} lazy band subset");
            }

            if expected.len() == 4 {
                for (out_name, driver) in
                    [(format!("{name}_gtiff.tif"), RasterDriver::GTiff), (format!("{name}_cog.tif"), RasterDriver::Cog)]
                {
                    let out = dir.path().join(&out_name);
                    let options = crate::RasterWriteOptions { driver: Some(driver), ..Default::default() };
                    crate::write_raster_dataset(&opened, out.to_str().unwrap(), &options).unwrap();
                    let back = crate::open_raster(out.to_str().unwrap()).unwrap();
                    assert_eq!((1..=4).map(|b| back.band_color_interp(b)).collect::<Vec<_>>(), expected, "{out_name}");
                }
            }

            let bytes = std::fs::read(&path).unwrap();
            let mut lazy_mem = crate::memory::open_raster_lazy_bytes(bytes, name).unwrap();
            assert_eq!(lazy_mem.is_lazy(), expect_lazy, "{name} mem laziness");
            assert_eq!(interps_of(lazy_mem.band_metadata()), want_opt, "{name} mem band_metadata");
            assert_eq!(interps_of(&lazy_mem.read().unwrap().band_metadata), want_opt, "{name} mem read");
        }
    }

    /// A three-band JPEG keeps Red/Green/Blue across `.aux.xml` sidecars (CRS, band descriptions)
    /// and when written out as GeoTIFF, COG, or JPEG-compressed COG.
    #[test]
    fn jpeg_rgb_color_interpretation_survives_pam_and_geotiff_cog_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (32usize, 32usize);
        let n = cols * rows;
        let mut bands = vec![0u8; 3 * n];
        for i in 0..n {
            bands[i] = 200;
            bands[n + i] = ((i % cols) * 4 + 40) as u8;
            bands[2 * n + i] = ((i / cols) * 4 + 20) as u8;
        }
        let mut r = rgb(cols, rows, bands);
        r.crs = crate::raster::CrsInfo::from_epsg(4326);
        let jpg_path = dir.path().join("rgb.jpg");
        let band_meta = vec![
            BandMetadata { description: Some("r-band".into()), ..Default::default() },
            BandMetadata::default(),
            BandMetadata::default(),
        ];
        write(&r, &jpg_path, Some("85"), true, &band_meta).unwrap();
        assert!(dir.path().join("rgb.jpg.aux.xml").exists());

        let lazy = crate::LazyRaster::open(jpg_path.to_str().unwrap()).unwrap();
        assert!(lazy.is_lazy());
        let header = lazy.header();
        assert_eq!((1..=3).map(|b| header.band_color_interp(b)).collect::<Vec<_>>(), ["Red", "Green", "Blue"]);
        assert_eq!(header.band_metadata[0].description.as_deref(), Some("r-band"));

        let eager = crate::open_raster(jpg_path.to_str().unwrap()).unwrap();
        assert_eq!((1..=3).map(|b| eager.band_color_interp(b)).collect::<Vec<_>>(), ["Red", "Green", "Blue"]);
        assert_eq!(eager.band_metadata[0].description.as_deref(), Some("r-band"));

        for (name, driver, compression) in [
            ("copy.tif", RasterDriver::GTiff, None),
            ("copy_cog.tif", RasterDriver::Cog, None),
            ("copy_cog_jpeg.tif", RasterDriver::Cog, Some("JPEG")),
        ] {
            let out = dir.path().join(name);
            let options =
                crate::RasterWriteOptions { driver: Some(driver), compression: compression.map(String::from), ..Default::default() };
            crate::write_raster_dataset(&eager, out.to_str().unwrap(), &options).unwrap();
            let back = crate::open_raster(out.to_str().unwrap()).unwrap();
            assert_eq!((1..=3).map(|b| back.band_color_interp(b)).collect::<Vec<_>>(), ["Red", "Green", "Blue"], "{name}");
        }
    }
}
