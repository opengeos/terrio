//! Decoding of a WebP image's pixels: lossy images without alpha with Terrio's own decoder
//! ([`frame`]) on x86-64, for its speed, and the others with `image-webp`.

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod bits;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod color;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod filter;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod frame;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod predict;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod sse2;

use std::io::{BufRead, Seek};

use image_webp::{DecodingError, WebPDecoder};

/// Fills `out` with the pixels of `bytes`, a WebP file that `decoder` was opened on, as
/// [`WebPDecoder::read_image`] does: RGB, or RGBA when it has alpha.
pub(crate) fn read_image<R: BufRead + Seek>(bytes: &[u8], decoder: &mut WebPDecoder<R>, out: &mut [u8]) -> Result<(), DecodingError> {
    if opaque::<3>(bytes, decoder, out) {
        return Ok(());
    }
    decoder.read_image(out)
}

/// Whether [`opaque`] may take a file, by its headers.
pub(crate) fn may_be_opaque(bytes: &[u8]) -> bool {
    cfg!(all(target_arch = "x86_64", target_feature = "sse2")) && lossy_frame(bytes).is_some()
}

/// Fills `out` with the pixels of `bytes`, of `S` samples each (opaque alpha is the fourth), when
/// the fast decoder takes them; false, with `out` left in any state, when it does not.
pub(crate) fn opaque<const S: usize>(bytes: &[u8], decoder: &WebPDecoder<impl BufRead + Seek>, out: &mut [u8]) -> bool {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    if let Some(data) = lossy_frame(bytes) {
        let (width, height) = decoder.dimensions();
        return frame::decode::<S>(data, width as usize, height as usize, out);
    }
    let _ = (bytes, decoder, out);
    false
}

/// The VP8 frame of a file that holds only one, without the extended format's header.
fn lossy_frame(bytes: &[u8]) -> Option<&[u8]> {
    let (header, rest) = bytes.split_first_chunk::<20>()?;
    if header[..4] != *b"RIFF" || header[8..16] != *b"WEBPVP8 " {
        return None;
    }
    rest.get(..u32::from_le_bytes(*header.last_chunk()?) as usize)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// A picture with edges, gradients and noise, so that every kind of prediction is used.
    fn picture(width: usize, height: usize, seed: u32) -> Vec<u8> {
        let mut state = seed;
        let mut noise = move || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize
        };
        let mut rgb = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                let part = (x / 24 + y / 24 + seed as usize) % 4;
                for band in 0..3 {
                    let v = match part {
                        0 => 2 * x + 3 * y * (band + 1),
                        1 => noise(),
                        2 => (x / 5 + y / 7) % 2 * 255,
                        _ => 90 + 40 * band + noise() % 24,
                    };
                    rgb.push(v as u8);
                }
            }
        }
        rgb
    }

    /// A small lossy file, and its picture's size.
    fn lossy(seed: u32) -> (Vec<u8>, usize, usize) {
        let (width, height) = (1 + seed as usize * 37 % 90, 1 + seed as usize * 23 % 70);
        let rgba = picture(width, height, seed).as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        let quality = [0.0, 20.0, 75.0, 100.0][seed as usize % 4];
        (super::super::vp8::encode(&webp_rust::ImageBuffer { width, height, rgba }, quality).unwrap(), width, height)
    }

    /// The pixels `image-webp` decodes, and those [`read_image`] and [`opaque`] do.
    fn check(file: &[u8]) -> bool {
        let Ok(mut decoder) = WebPDecoder::new(Cursor::new(file)) else { return false };
        // Damage can declare an image of any size.
        let size = decoder.output_buffer_size().unwrap();
        if size > 1 << 20 {
            return false;
        }
        let (mut expected, mut rgb, mut rgba) = (vec![0; size], vec![1; size], vec![2; size / 3 * 4]);
        let read = decoder.read_image(&mut expected);
        let fast = opaque::<3>(file, &decoder, &mut rgb);
        assert!(!fast || (read.is_ok() && rgb == expected));
        assert_eq!(opaque::<4>(file, &decoder, &mut rgba), fast);
        assert!(!fast || rgba.iter().eq(expected.as_chunks::<3>().0.iter().flat_map(|[r, g, b]| [r, g, b, &255])));
        assert_eq!(read_image(file, &mut decoder, &mut rgb).is_ok(), read.is_ok());
        // What a CPU without AVX2 decodes, which the tests seldom run on.
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        if let Some(data) = lossy_frame(file) {
            let (width, height) = decoder.dimensions();
            let (width, height) = (width as usize, height as usize);
            // No byte is right before.
            let mut baseline: Vec<u8> = expected.iter().map(|v| !v).collect();
            let decoded =
                frame::decode_frame::<3>(sse2::Baseline, data, width, height, frame::Buffers::new(width, height).unwrap(), &mut baseline);
            assert_eq!(decoded.is_some(), fast);
            assert!(!fast || baseline == expected);
            let mut baseline: Vec<u8> = rgba.iter().map(|v| !v).collect();
            assert_eq!(
                frame::decode_frame::<4>(sse2::Baseline, data, width, height, frame::Buffers::new(width, height).unwrap(), &mut baseline)
                    .is_some(),
                fast
            );
            assert!(!fast || baseline == rgba);
        }
        fast
    }

    #[test]
    fn lossy_images_decode_as_image_webp_does() {
        for seed in 0..40 {
            let (file, width, height) = lossy(seed);
            assert_eq!(check(&file), cfg!(all(target_arch = "x86_64", target_feature = "sse2")), "{width}x{height}");
        }
    }

    #[test]
    fn edge_dimensions_decode_as_image_webp_does() {
        for (i, &(width, height)) in [(1, 1), (1, 17), (17, 1), (15, 15), (16, 16), (17, 17), (31, 33)].iter().enumerate() {
            let rgba = picture(width, height, i as u32 + 100).as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
            let file = super::super::vp8::encode(&webp_rust::ImageBuffer { width, height, rgba }, 75.0).unwrap();
            assert_eq!(check(&file), cfg!(all(target_arch = "x86_64", target_feature = "sse2")), "{width}x{height}");
        }
    }

    #[test]
    fn non_displayable_and_high_profile_headers_fall_back() {
        let (base, ..) = lossy(5);
        // Clear show_frame (bit 4 of the VP8 frame tag at offset 20).
        let mut hidden = base.clone();
        hidden[20] &= !(1 << 4);
        assert!(!check(&hidden));

        // Set profile/version (bits 1..=3) above 3.
        for version in 4..=7u8 {
            let mut bad_profile = base.clone();
            bad_profile[20] = (bad_profile[20] & !0b1110) | (version << 1);
            assert!(!check(&bad_profile), "version {version}");
        }
    }

    /// Mutating bytes in the 10-byte VP8 frame tag (offsets 20..30) never produces pixels that
    /// differ from `image-webp`.
    #[test]
    fn damaged_frame_tags_decode_as_image_webp_does_or_are_refused() {
        let (base, ..) = lossy(3);
        let mut state = 19u32;
        let mut random = |n: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 8) as usize % n
        };
        for _ in 0..200 {
            let mut file = base.clone();
            file[20 + random(10)] = random(256) as u8;
            let _ = check(&file);
        }
    }

    /// Damage changes everything a header can say (filters, segments, partitions, quantizers) and
    /// ends the data early: what is decoded is still what `image-webp` decodes, or refused.
    #[test]
    fn damaged_lossy_images_decode_as_image_webp_does_or_are_refused() {
        let mut state = 7u32;
        let mut random = |n: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 8) as usize % n
        };
        let mut decoded = 0;
        for seed in 0..40 {
            let (file, ..) = lossy(seed);
            for trial in 0..25 {
                let mut file = file.clone();
                // After the frame's size: its first bytes hold the settings.
                let end = if trial % 2 == 0 { file.len().min(45) } else { file.len() };
                for _ in 0..1 + trial % 3 {
                    file[30 + random(end - 30)] = random(256) as u8;
                }
                if trial % 5 == 4 {
                    let left = 30 + random(file.len() - 30);
                    file.truncate(left);
                    let frame = (left - 20) as u32;
                    file[16..20].copy_from_slice(&frame.to_le_bytes());
                }
                decoded += usize::from(check(&file));
            }
        }
        assert!(decoded > 500 || !cfg!(all(target_arch = "x86_64", target_feature = "sse2")), "{decoded}");
    }

    #[test]
    fn lossless_and_transparent_images_are_left_to_image_webp() {
        let pixels = picture(20, 10, 3);
        let mut file = Vec::new();
        image_webp::WebPEncoder::new(&mut file).encode(&pixels, 20, 10, image_webp::ColorType::Rgb8).unwrap();
        assert!(!check(&file));
        let mut decoder = WebPDecoder::new(Cursor::new(&file)).unwrap();
        let mut out = vec![0; pixels.len()];
        read_image(&file, &mut decoder, &mut out).unwrap();
        assert_eq!(out, pixels);
    }
}
