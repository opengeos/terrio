// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Consumed-key creation-option parser for raster and vector drivers.
//!
//! Tracks which keys a native writer inspects or explicitly allows, then emits
//! GDAL 3.13-style warnings for any unrecognized options instead of silently ignoring them.

/// Case-insensitive view over `(KEY, VALUE)` creation options that records which keys
/// were consumed by the driver.
pub(crate) struct CreationOptions<'a> {
    pairs: &'a [(String, String)],
    consumed: Vec<bool>,
}

impl<'a> CreationOptions<'a> {
    /// Creates a new tracker over `pairs` with all keys initially unconsumed.
    pub(crate) fn new(pairs: &'a [(String, String)]) -> Self {
        Self { pairs, consumed: vec![false; pairs.len()] }
    }

    /// Marks every occurrence of `key` (case-insensitive) as consumed and returns the
    /// last supplied value, matching terrio's other last-wins creation option readers
    /// (such as `gtiff_write` and `common::georeferenced`).
    pub(crate) fn get(&mut self, key: &str) -> Option<&'a str> {
        let mut last = None;
        for (i, (k, v)) in self.pairs.iter().enumerate() {
            if k.eq_ignore_ascii_case(key) {
                self.consumed[i] = true;
                last = Some(v.as_str());
            }
        }
        last
    }

    /// Marks all keys listed in `keys` as consumed (for options parsed by downstream helpers).
    pub(crate) fn allow(&mut self, keys: &[&str]) {
        for (i, (k, _)) in self.pairs.iter().enumerate() {
            if keys.iter().any(|allowed| k.eq_ignore_ascii_case(allowed)) {
                self.consumed[i] = true;
            }
        }
    }

    /// Marks `BAND_<n>_<SUFFIX>` keys (case-insensitive, 1-based positive integer `<n>`)
    /// as consumed only when `<SUFFIX>` is in `suffixes`.
    pub(crate) fn allow_band_options(&mut self, suffixes: &[&str]) {
        for (i, (k, _)) in self.pairs.iter().enumerate() {
            if let Some(rest) = strip_ascii_prefix(k, "BAND_")
                && let Some((band_num, suffix)) = rest.split_once('_')
                && !band_num.is_empty()
                && band_num.bytes().all(|b| b.is_ascii_digit())
                && band_num.parse::<usize>().is_ok_and(|n| n >= 1)
                && suffixes.iter().any(|allowed| suffix.eq_ignore_ascii_case(allowed))
            {
                self.consumed[i] = true;
            }
        }
    }

    /// Returns deduplicated unconsumed option keys, excluding internal `@`-prefixed keys.
    pub(crate) fn unconsumed_keys(&self) -> Vec<&'a str> {
        let mut out: Vec<&'a str> = Vec::new();
        for (i, (k, _)) in self.pairs.iter().enumerate() {
            if !self.consumed[i] && !k.starts_with('@') && !out.iter().any(|seen| seen.eq_ignore_ascii_case(k)) {
                out.push(k.as_str());
            }
        }
        out
    }

    /// Emits a GDAL 3.13-style warning for each creation option ignored by the native writer.
    pub(crate) fn warn_unknown(&self, driver_name: &str) {
        for key in self.unconsumed_keys() {
            crate::warnings::warn(format!("native {driver_name} writer ignores unsupported creation option {key}"));
        }
    }
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let plen = prefix.len();
    if s.len() >= plen && s.is_char_boundary(plen) && s[..plen].eq_ignore_ascii_case(prefix) { Some(&s[plen..]) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::RasterDriver;
    use crate::raster::{DataType, Raster, RasterConfig, RasterData};

    #[test]
    fn consumed_keys_and_internal_keys_are_not_warned() {
        let pairs = vec![
            ("QUALITY".into(), "90".into()),
            ("quality".into(), "95".into()),
            ("GEOREFERENCED".into(), "NO".into()),
            ("@INTERNAL".into(), "1".into()),
            ("BOGUS".into(), "YES".into()),
            ("bogus".into(), "NO".into()),
        ];
        let mut opts = CreationOptions::new(&pairs);
        assert_eq!(opts.get("QUALITY"), Some("95"));
        opts.allow(&["GEOREFERENCED"]);
        assert_eq!(opts.unconsumed_keys(), vec!["BOGUS"]);
    }

    #[test]
    fn allow_band_options_validates_suffixes_and_multibyte_boundaries() {
        let pairs = vec![
            ("BAND_1_NBITS".into(), "8".into()),
            ("band_2_data_encoding".into(), "SIMPLE_PACKING".into()),
            ("BAND_1_BOGUS".into(), "YES".into()),
            ("BAND_0_NBITS".into(), "8".into()),
            ("BAND_abc_NBITS".into(), "8".into()),
            // 6 bytes; byte offset 5 ("BAND_".len()) lands inside the 2-byte UTF-8 'é'.
            ("BANDé".into(), "1".into()),
        ];
        let mut opts = CreationOptions::new(&pairs);
        opts.allow_band_options(&["NBITS", "DATA_ENCODING"]);
        assert_eq!(opts.unconsumed_keys(), vec!["BAND_1_BOGUS", "BAND_0_NBITS", "BAND_abc_NBITS", "BANDé"]);
    }

    #[test]
    fn native_drivers_warn_on_unknown_creation_option() {
        let dir = tempfile::tempdir().unwrap();
        let raster_1b = Raster::from_data_native(
            RasterConfig { rows: 2, cols: 2, bands: 1, data_type: DataType::U8, ..Default::default() },
            RasterData::U8(vec![10, 20, 30, 40]),
        )
        .unwrap();
        let raster_3b = Raster::from_data_native(
            RasterConfig { rows: 2, cols: 2, bands: 3, data_type: DataType::U8, ..Default::default() },
            RasterData::U8(vec![10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120]),
        )
        .unwrap();

        let cases: &[(&str, RasterDriver, &str, bool)] = &[
            ("out.png", RasterDriver::PNG, "PNG", false),
            ("out.jpg", RasterDriver::JPEG, "JPEG", false),
            #[cfg(feature = "webp")]
            ("out.webp", RasterDriver::WEBP, "WEBP", true),
            ("out.asc", RasterDriver::AAIGrid, "AAIGrid", false),
            ("out.envi", RasterDriver::ENVI, "ENVI", false),
        ];
        for (filename, driver, expected_name, rgb) in cases {
            let path = dir.path().join(filename);
            let _ = crate::warnings::take();
            let write_opts = crate::RasterWriteOptions {
                driver: Some(*driver),
                creation_options: vec![("UNSUPPORTED_FOO".into(), "BAR".into())],
                ..Default::default()
            };
            let src = if *rgb { &raster_3b } else { &raster_1b };
            crate::write_raster(src, path.to_str().unwrap(), &write_opts).unwrap();
            let warned = crate::warnings::take();
            assert!(
                warned
                    .iter()
                    .any(|w| w.contains(&format!("native {expected_name} writer ignores unsupported creation option UNSUPPORTED_FOO"))),
                "{expected_name}: expected unknown creation option warning, got {warned:?}"
            );
        }
    }

    #[test]
    fn valid_driver_creation_options_emit_no_unknown_warning() {
        let dir = tempfile::tempdir().unwrap();
        let raster_1b = Raster::from_data_native(
            RasterConfig { rows: 2, cols: 2, bands: 1, data_type: DataType::U8, ..Default::default() },
            RasterData::U8(vec![10, 20, 30, 40]),
        )
        .unwrap();
        let raster_3b = Raster::from_data_native(
            RasterConfig { rows: 2, cols: 2, bands: 3, data_type: DataType::U8, ..Default::default() },
            RasterData::U8(vec![10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120]),
        )
        .unwrap();

        type DriverCase<'a> = (&'a str, RasterDriver, bool, &'a [(&'a str, &'a str)]);
        let cases: &[DriverCase<'_>] = &[
            ("valid.png", RasterDriver::PNG, false, &[("ZLEVEL", "6"), ("GEOREFERENCED", "NO")]),
            ("valid.jpg", RasterDriver::JPEG, false, &[("QUALITY", "85"), ("GEOREFERENCED", "NO")]),
            #[cfg(feature = "webp")]
            ("valid.webp", RasterDriver::WEBP, true, &[("QUALITY", "80"), ("LOSSLESS", "NO"), ("EXACT", "NO")]),
            ("valid.envi", RasterDriver::ENVI, false, &[("GEOREFERENCED", "NO")]),
            ("valid.asc", RasterDriver::AAIGrid, false, &[("GEOREFERENCED", "NO")]),
            #[cfg(feature = "zarr")]
            (
                "valid.zarr",
                RasterDriver::Zarr,
                false,
                &[
                    ("FORMAT", "ZARR_V3"),
                    ("COMPRESS", "BLOSC"),
                    ("BLOSC_CNAME", "zstd"),
                    ("BLOSC_CLEVEL", "5"),
                    ("BLOSC_SHUFFLE", "BYTE"),
                    ("BLOSC_BLOCKSIZE", "0"),
                    ("BLOSC_NUM_THREADS", "1"),
                    ("BLOCKSIZE", "2,2"),
                    ("SHARD_SIZE", "4"),
                    ("GEOREFERENCING_CONVENTION", "GDAL"),
                    ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"),
                    ("MULTISCALES_LEVEL_NAMES", "full"),
                ],
            ),
            #[cfg(feature = "netcdf-hdf5")]
            ("valid.nc", RasterDriver::NetCDF, false, &[("FORMAT", "NC4"), ("COMPRESS", "DEFLATE"), ("ZLEVEL", "4")]),
        ];

        for &(filename, driver, rgb, opts) in cases {
            let _ = crate::warnings::take();
            let write_opts = crate::RasterWriteOptions {
                driver: Some(driver),
                creation_options: opts.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
                ..Default::default()
            };
            let src = if rgb { &raster_3b } else { &raster_1b };
            crate::write_raster(src, dir.path().join(filename).to_str().unwrap(), &write_opts).unwrap();
            let warned = crate::warnings::take();
            assert!(
                !warned.iter().any(|w| w.contains("ignores unsupported creation option")),
                "{filename}: unexpected unknown-option warning: {warned:?}"
            );
        }

        // Unreferenced `ops::create` injects `GEOREFERENCED=NO` internally and must not warn.
        let _ = crate::warnings::take();
        let created_path = dir.path().join("created.envi");
        crate::ops::create::create_raster_file(
            created_path.to_str().unwrap(),
            None,
            &crate::ops::create::CreateOptions { size: Some((2, 2)), ..Default::default() },
            &crate::RasterWriteOptions { driver: Some(RasterDriver::ENVI), ..Default::default() },
        )
        .unwrap();
        let warned = crate::warnings::take();
        assert!(
            !warned.iter().any(|w| w.contains("ignores unsupported creation option")),
            "ops::create emitted spurious warning: {warned:?}"
        );
    }
}
