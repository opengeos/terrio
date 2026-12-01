// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Subprocess tests for the standalone `terrio` binary's `--threads` option.

use std::process::Command;

#[test]
fn standalone_binary_applies_threads_option_and_rejects_invalid_values() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.tif");
    let dst1 = dir.path().join("out1.tif");
    let dst2 = dir.path().join("out2.tif");
    let data = terrio::raster::RasterData::U8((0..64 * 64).map(|i| (i % 251) as u8).collect());
    let cfg = terrio::RasterConfig { cols: 64, rows: 64, bands: 1, data_type: terrio::DataType::U8, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, data).unwrap();
    let ds = terrio::RasterDataset::new(raster, false);
    terrio::write_raster_dataset(&ds, src.to_str().unwrap(), &Default::default()).unwrap();

    let bin = env!("CARGO_BIN_EXE_terrio");

    let ok1 = Command::new(bin).args(["--threads", "2", "translate"]).arg(&src).arg(&dst1).output().unwrap();
    assert!(ok1.status.success(), "stderr: {}", String::from_utf8_lossy(&ok1.stderr));
    assert!(dst1.exists());

    let ok2 = Command::new(bin).args(["translate", "--threads", "1"]).arg(&src).arg(&dst2).output().unwrap();
    assert!(ok2.status.success(), "stderr: {}", String::from_utf8_lossy(&ok2.stderr));
    assert!(dst2.exists());

    let zero = Command::new(bin).args(["--threads", "0", "info"]).arg(&src).output().unwrap();
    assert_eq!(zero.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&zero.stderr).contains("--threads"));

    // An out-of-range thread count is rejected by `terrio::set_max_threads` at binary startup.
    let overflow = Command::new(bin).args(["--threads", &usize::MAX.to_string(), "formats"]).output().unwrap();
    assert_eq!(overflow.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&overflow.stderr).contains("thread limit"));
}
