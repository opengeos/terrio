//! `LazyRaster::rpc`: the RPCs of a GeoTIFF from its tag (by path, in memory or sparse) or from a
//! `_RPC.TXT` sidecar, as `ops::rpc::read_rpc` reads them by path.

#[cfg(all(not(target_family = "wasm"), feature = "remote"))]
#[path = "common/serve.rs"]
mod serve;

use terrio::raster::RasterData;
use terrio::sparse::{SparseFile, read_with};
use terrio::{DataType, LazyRaster, RasterConfig, RasterDataset, RasterWriteOptions};

/// The 92 values of an `RPCCoefficientTag`: offsets, scales, then line = lat, sample = lon.
fn coefficients() -> Vec<f64> {
    let mut v = vec![0.0; 92];
    v[..12].copy_from_slice(&[0.5, 0.25, 50.0, 60.0, 45.0, 10.0, 100.0, 50.0, 60.0, 0.1, 0.2, 500.0]);
    v[12 + 2] = 1.0; // line numerator: latitude
    v[32] = 1.0; // line denominator: 1
    v[52 + 1] = 1.0; // sample numerator: longitude
    v[72] = 1.0; // sample denominator: 1
    v
}

fn write(dir: &std::path::Path, rpc: Vec<f64>) -> String {
    let cfg = RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::U8, ..Default::default() };
    let r = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![0; 12])).unwrap();
    let path = dir.join("img.tif").to_string_lossy().into_owned();
    let options = RasterWriteOptions { rpc, ..Default::default() };
    terrio::write_raster_dataset(&RasterDataset::new(r, false), &path, &options).unwrap();
    path
}

#[test]
fn rpc_tags_are_read_from_every_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), coefficients());
    let want = terrio::ops::rpc::read_rpc(&path).unwrap().unwrap();
    assert_eq!((want.line_off, want.long_scale, want.line_num_coeff[2]), (50.0, 0.2, 1.0));
    assert_eq!(terrio::open_raster_lazy(&path).unwrap().rpc().unwrap().as_ref(), Some(&want));
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(LazyRaster::from_tiff_bytes(bytes.clone()).unwrap().unwrap().rpc().unwrap(), Some(want.clone()));
    let file = SparseFile::new(bytes.len() as u64);
    let fetch = |o: u64, n: u64| Ok(bytes[o as usize..(o + n) as usize].to_vec());
    let r = read_with(&file, 8, fetch, || Ok(LazyRaster::from_sparse(file.clone())?.unwrap())).unwrap();
    assert_eq!(r.rpc().unwrap(), Some(want));
}

#[test]
fn rpc_sidecars_are_read_for_local_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), Vec::new());
    assert_eq!(terrio::open_raster_lazy(&path).unwrap().rpc().unwrap(), None);
    let mut txt = String::from("LINE_OFF: 50\nSAMP_OFF: 60\nLAT_OFF: 45\nLONG_OFF: 10\nHEIGHT_OFF: 100\n");
    txt.push_str("LINE_SCALE: 50\nSAMP_SCALE: 60\nLAT_SCALE: 0.1\nLONG_SCALE: 0.2\nHEIGHT_SCALE: 500\n");
    for (name, one) in [("LINE_NUM_COEFF", 3), ("LINE_DEN_COEFF", 1), ("SAMP_NUM_COEFF", 2), ("SAMP_DEN_COEFF", 1)] {
        for i in 1..=20 {
            txt.push_str(&format!("{name}_{i}: {}\n", u8::from(i == one)));
        }
    }
    std::fs::write(dir.path().join("img_rpc.txt"), txt).unwrap();
    let want = terrio::ops::rpc::read_rpc(&path).unwrap().unwrap();
    assert_eq!(terrio::open_raster_lazy(&path).unwrap().rpc().unwrap(), Some(want));
    // A file in memory has no sidecars.
    assert_eq!(LazyRaster::from_tiff_bytes(std::fs::read(&path).unwrap()).unwrap().unwrap().rpc().unwrap(), None);
}

#[test]
fn explicit_unit_geotransform_takes_precedence_over_rpc_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RasterConfig {
        cols: 4,
        rows: 3,
        bands: 1,
        x_min: 0.0,
        y_min: 0.0,
        cell_size: 1.0,
        data_type: DataType::U8,
        crs: terrio::crs::SpatialRef::parse("EPSG:3857").unwrap().to_crs_info(),
        ..Default::default()
    };
    let r = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![0; 12])).unwrap();
    let path = dir.path().join("unit_gt.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&RasterDataset::new(r, false), &path, &RasterWriteOptions::default()).unwrap();

    let mut txt = String::from("LINE_OFF: 50\nSAMP_OFF: 60\nLAT_OFF: 45\nLONG_OFF: 10\nHEIGHT_OFF: 100\n");
    txt.push_str("LINE_SCALE: 50\nSAMP_SCALE: 60\nLAT_SCALE: 0.1\nLONG_SCALE: 0.2\nHEIGHT_SCALE: 500\n");
    for (name, one) in [("LINE_NUM_COEFF", 3), ("LINE_DEN_COEFF", 1), ("SAMP_NUM_COEFF", 2), ("SAMP_DEN_COEFF", 1)] {
        for i in 1..=20 {
            txt.push_str(&format!("{name}_{i}: {}\n", u8::from(i == one)));
        }
    }
    std::fs::write(dir.path().join("unit_gt_rpc.txt"), txt).unwrap();

    let mut header = terrio::open_raster_lazy(&path).unwrap().header();
    assert_eq!(header.geotransform_present, Some(true));
    assert_eq!(header.geo_transform(), [0.0, 1.0, 0.0, 3.0, 0.0, -1.0]);
    let o = terrio::ops::warp::WarpOptions::default();
    assert!(terrio::ops::warp::with_file_gcps(&o, &path, &header).unwrap().rpc.is_none());

    // When no geotransform is present, `with_file_gcps` still falls back to the sidecar RPC.
    header.geotransform_present = Some(false);
    assert!(terrio::ops::warp::with_file_gcps(&o, &path, &header).unwrap().rpc.is_some());
}

#[test]
fn with_file_gcps_reuses_vrt_gcp_list() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::U8, ..Default::default() };
    let r = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![0; 12])).unwrap();
    let src_path = dir.path().join("raw.tif");
    terrio::write_raster_dataset(&RasterDataset::new(r, false), src_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    let vrt_path = dir.path().join("gcps.vrt");
    std::fs::write(
        &vrt_path,
        format!(
            r#"<VRTDataset rasterXSize="4" rasterYSize="3">
  <GCPList Projection="EPSG:4326">
    <GCP Id="1" Pixel="0" Line="0" X="10" Y="20" />
    <GCP Id="2" Pixel="4" Line="0" X="14" Y="20" />
    <GCP Id="3" Pixel="0" Line="3" X="10" Y="17" />
  </GCPList>
  <VRTRasterBand dataType="Byte" band="1">
    <SimpleSource>
      <SourceFilename relativeToVRT="1">{}</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>"#,
            src_path.file_name().unwrap().to_str().unwrap()
        ),
    )
    .unwrap();

    let vrt_str = vrt_path.to_str().unwrap();
    let ds = terrio::open_raster(vrt_str).unwrap();
    assert_eq!(ds.gcps.len(), 3);
    assert_eq!(ds.geotransform_present, Some(false));
    let opts = terrio::ops::warp::WarpOptions::default();
    let resolved = terrio::ops::warp::with_file_gcps(&opts, vrt_str, &ds).unwrap();
    assert_eq!(resolved.gcps.len(), 3);
    assert_eq!(resolved.gcps[0].x, 10.0);
    assert_eq!(resolved.gcps[2].y, 17.0);
}

#[test]
fn with_file_gcps_falls_back_to_vrt_rpc_metadata_domain() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::U8, ..Default::default() };
    let r = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![0; 12])).unwrap();
    let src_path = dir.path().join("raw.tif");
    let mut raw_ds = RasterDataset::new(r, false);
    raw_ds.geotransform_present = Some(false);
    let raw_opts = RasterWriteOptions { creation_options: vec![("GEOREFERENCED".into(), "NO".into())], ..Default::default() };
    terrio::write_raster_dataset(&raw_ds, src_path.to_str().unwrap(), &raw_opts).unwrap();

    let coeff_str = |idx_one: usize| (1..=20).map(|i| if i == idx_one { "1" } else { "0" }).collect::<Vec<_>>().join(" ");
    let vrt_path = dir.path().join("rpc.vrt");
    std::fs::write(
        &vrt_path,
        format!(
            r#"<VRTDataset rasterXSize="4" rasterYSize="3">
  <Metadata domain="RPC">
    <MDI key="LINE_OFF">1.5</MDI>
    <MDI key="SAMP_OFF">2.0</MDI>
    <MDI key="LAT_OFF">45</MDI>
    <MDI key="LONG_OFF">10</MDI>
    <MDI key="HEIGHT_OFF">100</MDI>
    <MDI key="LINE_SCALE">1.5</MDI>
    <MDI key="SAMP_SCALE">2.0</MDI>
    <MDI key="LAT_SCALE">0.03</MDI>
    <MDI key="LONG_SCALE">0.04</MDI>
    <MDI key="HEIGHT_SCALE">500</MDI>
    <MDI key="SATID">WV03</MDI>
    <MDI key="LINE_NUM_COEFF">{}</MDI>
    <MDI key="LINE_DEN_COEFF">{}</MDI>
    <MDI key="SAMP_NUM_COEFF">{}</MDI>
    <MDI key="SAMP_DEN_COEFF">{}</MDI>
  </Metadata>
  <VRTRasterBand dataType="Byte" band="1">
    <SimpleSource>
      <SourceFilename relativeToVRT="1">{}</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>"#,
            coeff_str(3),
            coeff_str(1),
            coeff_str(2),
            coeff_str(1),
            src_path.file_name().unwrap().to_str().unwrap()
        ),
    )
    .unwrap();

    let vrt_str = vrt_path.to_str().unwrap();
    let eager_ds = terrio::open_raster(vrt_str).unwrap();
    assert_eq!(eager_ds.geotransform_present, Some(false));
    let header = terrio::open_raster_lazy(vrt_str).unwrap().header();
    assert_eq!(header.geo_transform(), [0.0, 1.0, 0.0, 0.0, 0.0, -1.0]);
    assert_eq!(header.geotransform_present, Some(false));
    let opts = terrio::ops::warp::WarpOptions::default();
    assert!(terrio::ops::warp::with_file_gcps(&opts, vrt_str, &eager_ds).unwrap().rpc.is_some());
    let mut affine_unreferenced = header.clone();
    affine_unreferenced.affine = Some([0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    assert!(terrio::ops::warp::with_file_gcps(&opts, vrt_str, &affine_unreferenced).unwrap().rpc.is_some());
    let resolved = terrio::ops::warp::with_file_gcps(&opts, vrt_str, &header).unwrap();
    let rpc = resolved.rpc.as_ref().expect("expected RPC from VRT metadata domain");
    assert_eq!((rpc.line_off, rpc.long_scale, rpc.line_num_coeff[2]), (1.5, 0.04, 1.0));

    // End-to-end core `warp_to_path` without explicit `rpc` option warps via the VRT's RPC domain.
    let warped_path = dir.path().join("warped_auto_rpc.tif");
    let warp_opts = terrio::ops::warp::WarpOptions { resolution: Some((0.02, 0.02)), ..Default::default() };
    terrio::ops::warp::warp_to_path(&[vrt_str.to_string()], &warp_opts, warped_path.to_str().unwrap(), &RasterWriteOptions::default())
        .unwrap();
    let warped_ds = terrio::open_raster(warped_path.to_str().unwrap()).unwrap();
    assert_eq!(warped_ds.crs().epsg, Some(4326));
    assert!((warped_ds.raster.x_min - 9.95).abs() < 0.02);

    // Truncated or incomplete `RPC` metadata domain is ignored on the automatic path (never silently
    // zero-padded), while forced RPC resolution rejects it with an error.
    let mut truncated_header = header.clone();
    truncated_header.metadata_domains = vec![(
        None,
        "RPC".into(),
        vec![
            ("LINE_OFF".into(), "1.5".into()),
            ("SAMP_OFF".into(), "2.0".into()),
            ("LAT_OFF".into(), "45".into()),
            ("LONG_OFF".into(), "10".into()),
            ("HEIGHT_OFF".into(), "100".into()),
            ("LINE_SCALE".into(), "1.5".into()),
            ("SAMP_SCALE".into(), "2.0".into()),
            ("LAT_SCALE".into(), "0.03".into()),
            ("LONG_SCALE".into(), "0.04".into()),
            ("HEIGHT_SCALE".into(), "500".into()),
            ("LINE_NUM_COEFF".into(), "0 0 1".into()),
            ("LINE_DEN_COEFF".into(), coeff_str(1)),
            ("SAMP_NUM_COEFF".into(), coeff_str(2)),
            ("SAMP_DEN_COEFF".into(), coeff_str(1)),
        ],
    )];
    assert!(terrio::ops::warp::with_file_gcps(&opts, vrt_str, &truncated_header).unwrap().rpc.is_none());
    assert!(terrio::ops::warp::resolve_source_warp_options(&opts, None, &truncated_header, None, true).is_err());

    // Shared `resolve_source_warp_options` resolves forced RPC from VRT metadata without a path,
    // and rejects forced GCP order when no GCPs exist.
    let forced_rpc = terrio::ops::warp::resolve_source_warp_options(&opts, None, &header, None, true).unwrap();
    assert_eq!(forced_rpc.rpc.as_ref(), Some(rpc));
    let forced_gcp_opts = terrio::ops::warp::WarpOptions { order: 2, ..Default::default() };
    assert!(terrio::ops::warp::resolve_source_warp_options(&forced_gcp_opts, None, &header, None, false).is_err());

    // Embedded in-memory RPC fallback applies only when the source has no geotransform.
    let embedded = terrio::ops::rpc::Rpc::from_tiff_tag(&coefficients()).unwrap();
    let mut ref_ds = RasterDataset::new(
        terrio::Raster::from_data_native(
            RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::U8, ..Default::default() },
            RasterData::U8(vec![0; 12]),
        )
        .unwrap(),
        false,
    );
    ref_ds.geotransform_present = Some(true);
    let from_embedded = terrio::ops::warp::resolve_source_warp_options(&opts, None, &ref_ds, Some(embedded.clone()), false).unwrap();
    assert!(from_embedded.rpc.is_none());
    let mut unref_ds = header.clone();
    unref_ds.metadata_domains.clear();
    let from_unref_embedded =
        terrio::ops::warp::resolve_source_warp_options(&opts, None, &unref_ds, Some(embedded.clone()), false).unwrap();
    assert_eq!(from_unref_embedded.rpc.as_ref(), Some(&embedded));
}

#[test]
fn validated_rpc_metadata_rejects_missing_unknown_or_truncated_items() {
    let coeff_str = |idx_one: usize, n: usize| (1..=n).map(|i| if i == idx_one { "1" } else { "0" }).collect::<Vec<_>>().join(" ");
    let valid: Vec<(String, String)> = [
        ("LINE_OFF", "50".into()),
        ("SAMP_OFF", "60".into()),
        ("LAT_OFF", "45".into()),
        ("LONG_OFF", "10".into()),
        ("HEIGHT_OFF", "100".into()),
        ("LINE_SCALE", "50".into()),
        ("SAMP_SCALE", "60".into()),
        ("LAT_SCALE", "0.1".into()),
        ("LONG_SCALE", "0.2".into()),
        ("HEIGHT_SCALE", "500".into()),
        ("LINE_NUM_COEFF", coeff_str(3, 20)),
        ("LINE_DEN_COEFF", coeff_str(1, 20)),
        ("SAMP_NUM_COEFF", coeff_str(2, 20)),
        ("SAMP_DEN_COEFF", coeff_str(1, 20)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert!(terrio::ops::rpc::Rpc::from_validated_metadata(&valid).is_ok());

    let missing: Vec<_> = valid.iter().filter(|(k, _)| k != "LINE_OFF").cloned().collect();
    assert!(terrio::ops::rpc::Rpc::from_validated_metadata(&missing).is_err());

    let mut typo = missing;
    typo.push(("LINE_OFFS".into(), "50".into()));
    assert!(terrio::ops::rpc::Rpc::from_validated_metadata(&typo).is_err());

    let mut short_coeffs = valid.clone();
    short_coeffs.iter_mut().find(|(k, _)| k == "LINE_NUM_COEFF").unwrap().1 = coeff_str(3, 19);
    assert!(terrio::ops::rpc::Rpc::from_validated_metadata(&short_coeffs).is_err());

    let mut zero_scale = valid;
    zero_scale.iter_mut().find(|(k, _)| k == "LINE_SCALE").unwrap().1 = "0".into();
    assert!(terrio::ops::rpc::Rpc::from_validated_metadata(&zero_scale).is_err());
}

#[cfg(all(not(target_family = "wasm"), feature = "remote"))]
mod remote_tests {
    use super::serve;
    use std::io::Write;
    use std::sync::atomic::Ordering;
    use terrio::raster::RasterData;
    use terrio::{DataType, Gcp, LazyRaster, RasterConfig, RasterDataset, RasterWriteOptions};

    #[test]
    fn remote_read_gcps_and_rpc_handle_unsupported_sample_type_by_range() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::I16, ..Default::default() };
        let r = terrio::Raster::from_data_native(cfg, RasterData::I16(vec![0; 12])).unwrap();
        let tif = dir.path().join("unsupported_sample.tif");
        let options = RasterWriteOptions {
            gcps: vec![Gcp { id: "1".into(), info: String::new(), pixel: 0.5, line: 0.5, x: 10.0, y: 45.0, z: 0.0 }],
            rpc: super::coefficients(),
            ..Default::default()
        };
        terrio::write_raster_dataset(&RasterDataset::new(r, false), tif.to_str().unwrap(), &options).unwrap();

        // Patch BitsPerSample (tag 258) on the I16 (SampleFormat=2) TIFF from 16 to 24, which LazyRaster::open_tiff rejects.
        let mut bytes = std::fs::read(&tif).unwrap();
        let ifd_off = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(bytes[ifd_off..ifd_off + 2].try_into().unwrap()) as usize;
        let mut patched = false;
        for i in 0..count {
            let entry = ifd_off + 2 + i * 12;
            if u16::from_le_bytes(bytes[entry..entry + 2].try_into().unwrap()) == 258 {
                bytes[entry + 8..entry + 10].copy_from_slice(&24u16.to_le_bytes());
                patched = true;
                break;
            }
        }
        assert!(patched, "BitsPerSample tag 258 not found");
        // Pad the file well past the HTTP range block size so partial reads are strictly smaller than file_len.
        bytes.resize(bytes.len() + 256 * 1024, 0);
        let file_len = bytes.len() as u64;
        std::fs::write(&tif, &bytes).unwrap();

        let (base, _requests, sent) = serve::serve(dir.path().to_path_buf());
        let url = format!("{base}/unsupported_sample.tif");
        assert!(matches!(terrio::open_raster_lazy(&url), Err(terrio::Error::Unsupported(_))));

        sent.store(0, Ordering::SeqCst);
        let gcps = terrio::read_gcps(&url).unwrap();
        assert_eq!(gcps.len(), 1);
        assert_eq!((gcps[0].x, gcps[0].y), (10.0, 45.0));

        let rpc = terrio::ops::rpc::read_rpc(&url).unwrap().unwrap();
        assert_eq!((rpc.line_off, rpc.long_scale, rpc.line_num_coeff[2]), (50.0, 0.2, 1.0));
        assert!(sent.load(Ordering::SeqCst) < file_len);

        sent.store(0, Ordering::SeqCst);
        let subfile_url = format!("/vsisubfile/0_{file_len},{url}");
        assert_eq!(terrio::read_gcps(&subfile_url).unwrap().len(), 1);
        assert!(terrio::ops::rpc::read_rpc(&subfile_url).unwrap().is_some());
        assert!(sent.load(Ordering::SeqCst) < file_len);
    }

    #[test]
    fn remote_zip_rpc_sidecars_work_for_stored_and_sozip_members() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig { cols: 128, rows: 128, bands: 1, data_type: DataType::U8, ..Default::default() };
        let pixels: Vec<u8> = (0..(128 * 128)).map(|i| ((i * 37) % 251) as u8).collect();
        let r = terrio::Raster::from_data_native(cfg, RasterData::U8(pixels)).unwrap();
        let tif = dir.path().join("img.tif");
        terrio::write_raster_dataset(&RasterDataset::new(r, false), tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        assert_eq!(LazyRaster::open_tiff(tif.to_str().unwrap()).unwrap().unwrap().rpc().unwrap(), None);

        let coeff_list = |one: usize| -> String { (1..=20).map(|i| if i == one { "1" } else { "0" }).collect::<Vec<_>>().join(", ") };
        let rpb = format!(
            "lineOffset = 50;\nsampOffset = 60;\nlatOffset = 45;\nlongOffset = 10;\nheightOffset = 100;\n\
             lineScale = 50;\nsampScale = 60;\nlatScale = 0.1;\nlongScale = 0.2;\nheightScale = 500;\n\
             lineNumCoef = ({});\nlineDenCoef = ({});\nsampNumCoef = ({});\nsampDenCoef = ({});\n",
            coeff_list(3),
            coeff_list(1),
            coeff_list(2),
            coeff_list(1),
        );
        let rpc_file = dir.path().join("img.RPB");
        std::fs::write(&rpc_file, &rpb).unwrap();
        let want = terrio::ops::rpc::read_rpc(tif.to_str().unwrap()).unwrap().unwrap();

        let mut rpc_txt = String::from("LINE_OFF: 50\nSAMP_OFF: 60\nLAT_OFF: 45\nLONG_OFF: 10\nHEIGHT_OFF: 100\n");
        rpc_txt.push_str("LINE_SCALE: 50\nSAMP_SCALE: 60\nLAT_SCALE: 0.1\nLONG_SCALE: 0.2\nHEIGHT_SCALE: 500\n");
        for (name, one) in [("LINE_NUM_COEFF", 3), ("LINE_DEN_COEFF", 1), ("SAMP_NUM_COEFF", 2), ("SAMP_DEN_COEFF", 1)] {
            for i in 1..=20 {
                rpc_txt.push_str(&format!("{name}_{i}: {}\n", u8::from(i == one)));
            }
        }
        let rpc_txt_file = dir.path().join("img_RPC.TXT");
        std::fs::write(&rpc_txt_file, &rpc_txt).unwrap();

        let stored_zip = dir.path().join("stored.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&stored_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("img.tif", opts).unwrap();
            zw.write_all(&std::fs::read(&tif).unwrap()).unwrap();
            zw.start_file("img.RPB", opts).unwrap();
            zw.write_all(rpb.as_bytes()).unwrap();
            zw.finish().unwrap();
        }

        let stored_txt_zip = dir.path().join("stored_txt.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&stored_txt_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("img.tif", opts).unwrap();
            zw.write_all(&std::fs::read(&tif).unwrap()).unwrap();
            zw.start_file("img_RPC.TXT", opts).unwrap();
            zw.write_all(rpc_txt.as_bytes()).unwrap();
            zw.finish().unwrap();
        }

        let sozip_zip = dir.path().join("sozip.zip");
        let sozip_opts = terrio::vsi::sozip::SozipOptions {
            enable: terrio::vsi::sozip::EnableSozip::Yes,
            chunk_size: 4096,
            junk_paths: true,
            ..Default::default()
        };
        terrio::vsi::sozip::create(&[tif.to_str().unwrap(), rpc_file.to_str().unwrap()], sozip_zip.to_str().unwrap(), &sozip_opts).unwrap();
        assert!(
            terrio::vsi::sozip::list(sozip_zip.to_str().unwrap())
                .unwrap()
                .iter()
                .any(|m| m.name == "img.tif" && m.sozip_chunk_size == Some(4096))
        );

        let sozip_txt_zip = dir.path().join("sozip_txt.zip");
        terrio::vsi::sozip::create(&[tif.to_str().unwrap(), rpc_txt_file.to_str().unwrap()], sozip_txt_zip.to_str().unwrap(), &sozip_opts)
            .unwrap();

        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let stored_url = format!("/vsizip/{{{base}/stored.zip}}/img.tif");
        let stored_txt_url = format!("/vsizip/{{{base}/stored_txt.zip}}/img.tif");
        let sozip_url = format!("/vsizip/{{{base}/sozip.zip}}/img.tif");
        let sozip_txt_url = format!("/vsizip/{{{base}/sozip_txt.zip}}/img.tif");
        assert_eq!(terrio::ops::rpc::read_rpc(&stored_url).unwrap().as_ref(), Some(&want));
        assert_eq!(terrio::ops::rpc::read_rpc(&stored_txt_url).unwrap().as_ref(), Some(&want));
        assert_eq!(terrio::ops::rpc::read_rpc(&sozip_url).unwrap().as_ref(), Some(&want));
        assert_eq!(terrio::ops::rpc::read_rpc(&sozip_txt_url).unwrap().as_ref(), Some(&want));
    }

    #[test]
    fn remote_read_gcps_and_rpc_refuse_misnamed_non_tiff_after_first_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.resize(256 * 1024, 0);
        let file_len = png.len() as u64;
        std::fs::write(dir.path().join("misnamed.tif"), &png).unwrap();
        std::fs::write(dir.path().join("image.png"), &png).unwrap();

        let (base, _requests, sent) = serve::serve(dir.path().to_path_buf());

        sent.store(0, Ordering::SeqCst);
        assert!(matches!(terrio::read_gcps(&format!("{base}/misnamed.tif")), Err(terrio::Error::Unsupported(_))));
        assert!(sent.load(Ordering::SeqCst) <= 32 * 1024);

        sent.store(0, Ordering::SeqCst);
        assert!(matches!(terrio::ops::rpc::read_rpc(&format!("{base}/misnamed.tif")), Err(terrio::Error::Unsupported(_))));
        assert!(sent.load(Ordering::SeqCst) <= 32 * 1024);

        sent.store(0, Ordering::SeqCst);
        assert!(terrio::read_gcps(&format!("{base}/image.png")).unwrap().is_empty());
        assert!(terrio::ops::rpc::read_rpc(&format!("{base}/image.png")).unwrap().is_none());
        assert!(sent.load(Ordering::SeqCst) < file_len);
    }

    fn tiff_with_ifd_past_first_read() -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::U8, ..Default::default() };
        let r = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![1; 12])).unwrap();
        let tif = dir.path().join("far_ifd.tif");
        let options = RasterWriteOptions {
            gcps: vec![Gcp { id: "1".into(), info: String::new(), pixel: 0.5, line: 0.5, x: 10.0, y: 45.0, z: 0.0 }],
            rpc: super::coefficients(),
            ..Default::default()
        };
        terrio::write_raster_dataset(&RasterDataset::new(r, false), tif.to_str().unwrap(), &options).unwrap();
        let mut bytes = std::fs::read(&tif).unwrap();
        let old_ifd = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(bytes[old_ifd..old_ifd + 2].try_into().unwrap()) as usize;
        let ifd_len = 2 + count * 12 + 4;
        let ifd_copy = bytes[old_ifd..old_ifd + ifd_len].to_vec();
        let new_ifd = 96 * 1024usize;
        bytes.resize(128 * 1024, 0);
        bytes[new_ifd..new_ifd + ifd_len].copy_from_slice(&ifd_copy);
        bytes[4..8].copy_from_slice(&(new_ifd as u32).to_le_bytes());
        bytes
    }

    fn serve_second_range_behavior(bytes: Vec<u8>, fail_after_first: bool) -> String {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/far.tif", listener.local_addr().unwrap());
        let data = Arc::new(bytes);
        let count = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let data = data.clone();
                let count = count.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut first = String::new();
                        if reader.read_line(&mut first).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut range = None;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                                break;
                            }
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=")
                                && let Some((a, b)) = v.trim().split_once('-')
                            {
                                range = Some((a.parse::<usize>().ok(), b.parse::<usize>().ok()));
                            }
                        }
                        let n = count.fetch_add(1, Ordering::SeqCst);
                        if fail_after_first && n >= 1 {
                            let _ =
                                stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            return;
                        }
                        let etag = if n == 0 { "\"v1\"" } else { "\"v2\"" };
                        let total = data.len();
                        let (start, end) = match range {
                            Some((Some(a), Some(b))) => (a.min(total - 1), b.min(total - 1)),
                            Some((Some(a), None)) => (a.min(total - 1), total - 1),
                            _ => (0, total - 1),
                        };
                        let slice = &data[start..=end];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\n\r\n",
                            slice.len()
                        );
                        if stream.write_all(header.as_bytes()).is_err() || stream.write_all(slice).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    #[test]
    fn remote_read_gcps_and_rpc_propagate_range_io_errors() {
        let bytes = tiff_with_ifd_past_first_read();
        let url_gcp = serve_second_range_behavior(bytes.clone(), true);
        assert!(terrio::read_gcps(&url_gcp).is_err());

        let url_rpc = serve_second_range_behavior(bytes, true);
        assert!(terrio::ops::rpc::read_rpc(&url_rpc).is_err());
    }

    #[test]
    fn remote_read_gcps_and_rpc_reject_changed_remote_object() {
        let bytes = tiff_with_ifd_past_first_read();
        let url_gcp = serve_second_range_behavior(bytes.clone(), false);
        let err_gcp = terrio::read_gcps(&url_gcp).unwrap_err();
        assert!(matches!(err_gcp, terrio::Error::Http(_)) && err_gcp.to_string().contains("changed while it was being read"), "{err_gcp}");

        let url_rpc = serve_second_range_behavior(bytes, false);
        let err_rpc = terrio::ops::rpc::read_rpc(&url_rpc).unwrap_err();
        assert!(matches!(err_rpc, terrio::Error::Http(_)) && err_rpc.to_string().contains("changed while it was being read"), "{err_rpc}");
    }

    #[test]
    fn remote_zip_read_gcps_and_rpc_reject_changed_archive() {
        let tiff_bytes = tiff_with_ifd_past_first_read();
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("far.tif", opts).unwrap();
            zw.write_all(&tiff_bytes).unwrap();
            zw.finish().unwrap();
        }
        let zip_bytes = cursor.into_inner();

        let url_gcp = serve_second_range_behavior(zip_bytes.clone(), false);
        let err_gcp = terrio::read_gcps(&format!("/vsizip/{{{url_gcp}}}/far.tif")).unwrap_err();
        assert!(matches!(err_gcp, terrio::Error::Http(_)) && err_gcp.to_string().contains("changed while it was being read"), "{err_gcp}");

        let url_rpc = serve_second_range_behavior(zip_bytes, false);
        let err_rpc = terrio::ops::rpc::read_rpc(&format!("/vsizip/{{{url_rpc}}}/far.tif")).unwrap_err();
        assert!(matches!(err_rpc, terrio::Error::Http(_)) && err_rpc.to_string().contains("changed while it was being read"), "{err_rpc}");
    }

    #[test]
    fn remote_zip_directory_dataset_returns_empty_gcps_and_rpc_without_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let zarr_zip = dir.path().join("zarr.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&zarr_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("store.zarr/zarr.json", opts).unwrap();
            zw.write_all(br#"{"zarr_format":3,"node_type":"group"}"#).unwrap();
            zw.finish().unwrap();
        }
        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let url = format!("/vsizip/{{{base}/zarr.zip}}/store.zarr");
        assert!(terrio::read_gcps(&url).unwrap().is_empty());
        assert!(terrio::ops::rpc::read_rpc(&url).unwrap().is_none());
    }

    #[test]
    fn remote_zip_with_preamble_reads_gcps_and_rpc_via_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = super::write(dir.path(), super::coefficients());
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("img.tif", opts).unwrap();
            zw.write_all(&std::fs::read(&path).unwrap()).unwrap();
            zw.finish().unwrap();
        }
        let mut bytes = b"PREAMBLE-HEADER\0".to_vec();
        bytes.extend_from_slice(&cursor.into_inner());
        let zip_path = dir.path().join("prefixed.zip");
        std::fs::write(&zip_path, &bytes).unwrap();

        let (base, requests, _sent) = serve::serve(dir.path().to_path_buf());
        let url = format!("/vsizip/{{{base}/prefixed.zip}}/img.tif");
        let rpc = terrio::ops::rpc::read_rpc(&url).unwrap().unwrap();
        assert_eq!((rpc.line_off, rpc.long_scale), (50.0, 0.2));
        assert!(terrio::read_gcps(&url).unwrap().is_empty());
        assert!(requests.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn remote_zip_exact_selector_does_not_alias_dot_prefixed_entry() {
        let dir = tempfile::tempdir().unwrap();
        let tiff_bytes = tiff_with_ifd_past_first_read();
        let zip_path = dir.path().join("dots.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("scene.tif", opts).unwrap();
            zw.write_all(&tiff_bytes).unwrap();
            zw.start_file("./scene.tif", opts).unwrap();
            zw.write_all(b"not a tiff").unwrap();
            zw.start_file("./only_dot.tif", opts).unwrap();
            zw.write_all(&tiff_bytes).unwrap();
            zw.finish().unwrap();
        }

        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let exact_url = format!("/vsizip/{{{base}/dots.zip}}/scene.tif");
        assert_eq!(terrio::ops::rpc::read_rpc(&exact_url).unwrap().unwrap().line_off, 50.0);
        assert_eq!(terrio::read_gcps(&exact_url).unwrap().len(), 1);

        let missing_url = format!("/vsizip/{{{base}/dots.zip}}/only_dot.tif");
        let err = terrio::ops::rpc::read_rpc(&missing_url).unwrap_err();
        assert!(matches!(err, terrio::Error::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound), "{err}");

        // Internal `..` components that stay inside the archive are enclosed, while escaping ones are refused.
        let parent_zip = dir.path().join("parent.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&parent_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("a/../nested.tif", opts).unwrap();
            zw.write_all(&tiff_bytes).unwrap();
            zw.start_file("../escape.tif", opts).unwrap();
            zw.write_all(&tiff_bytes).unwrap();
            zw.finish().unwrap();
        }
        let enclosed_url = format!("/vsizip/{{{base}/parent.zip}}/a/../nested.tif");
        assert_eq!(terrio::read_gcps(&enclosed_url).unwrap().len(), 1);
        assert_eq!(terrio::ops::rpc::read_rpc(&enclosed_url).unwrap().unwrap().line_off, 50.0);
        let escaping_url = format!("/vsizip/{{{base}/parent.zip}}/../escape.tif");
        assert!(matches!(terrio::read_gcps(&escaping_url), Err(terrio::Error::InvalidData(_))));
    }

    #[test]
    fn remote_zip_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let tiff_bytes = tiff_with_ifd_past_first_read();
        let zip_path = dir.path().join("symlink.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .external_attributes(0o120_777 << 16);
            zw.start_file("link.tif", opts).unwrap();
            zw.write_all(&tiff_bytes).unwrap();
            zw.finish().unwrap();
        }
        // The zip crate records the host system of the writer: MS-DOS on Windows, where the Unix mode
        // is not a symbolic link. Mark the entry as made on Unix (the high byte of "version made by"
        // in the central directory header), as it is on other platforms.
        let mut archive = std::fs::read(&zip_path).unwrap();
        let central = archive.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
        archive[central + 5] = 3;
        std::fs::write(&zip_path, archive).unwrap();
        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let url = format!("/vsizip/{{{base}/symlink.zip}}/link.tif");
        let err_gcp = terrio::read_gcps(&url).unwrap_err();
        assert!(matches!(err_gcp, terrio::Error::Unsupported(_)) && err_gcp.to_string().contains("symbolic link"), "{err_gcp}");
        let err_rpc = terrio::ops::rpc::read_rpc(&url).unwrap_err();
        assert!(matches!(err_rpc, terrio::Error::Unsupported(_)) && err_rpc.to_string().contains("symbolic link"), "{err_rpc}");
    }

    #[test]
    fn remote_concatenated_zip_reads_last_archive_member() {
        let dir = tempfile::tempdir().unwrap();
        let mut rpc_b = super::coefficients();
        rpc_b[2] = 75.0; // distinct line_off for archive B

        let mut bytes_a = Vec::new();
        {
            let dir_a = tempfile::tempdir().unwrap();
            let path_a = super::write(dir_a.path(), super::coefficients());
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes_a));
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("img.tif", opts).unwrap();
            zw.write_all(&std::fs::read(&path_a).unwrap()).unwrap();
            zw.finish().unwrap();
        }
        let mut bytes_b = Vec::new();
        {
            let dir_b = tempfile::tempdir().unwrap();
            let path_b = super::write(dir_b.path(), rpc_b);
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes_b));
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("img.tif", opts).unwrap();
            zw.write_all(&std::fs::read(&path_b).unwrap()).unwrap();
            zw.finish().unwrap();
        }
        let mut combined = bytes_a;
        combined.extend_from_slice(&bytes_b);
        std::fs::write(dir.path().join("concat.zip"), &combined).unwrap();

        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let url = format!("/vsizip/{{{base}/concat.zip}}/img.tif");
        let rpc = terrio::ops::rpc::read_rpc(&url).unwrap().unwrap();
        assert_eq!(rpc.line_off, 75.0);
    }

    #[test]
    fn remote_sozip_invalid_index_falls_back_to_vfs() {
        let dir = tempfile::tempdir().unwrap();
        let tiff_path = dir.path().join("far.tif");
        std::fs::write(&tiff_path, tiff_with_ifd_past_first_read()).unwrap();
        let zip_path = dir.path().join("bad_idx.zip");
        let opts = terrio::vsi::sozip::SozipOptions {
            enable: terrio::vsi::sozip::EnableSozip::Yes,
            chunk_size: 4096,
            min_file_size: 0,
            junk_paths: true,
            ..Default::default()
        };
        terrio::vsi::sozip::create(&[tiff_path.to_str().unwrap()], zip_path.to_str().unwrap(), &opts).unwrap();

        // Corrupt the first chunk offset in `.far.tif.sozip.idx` (keeping the Deflate stream intact).
        let mut bytes = std::fs::read(&zip_path).unwrap();
        let find_local_data = |buf: &[u8], name: &[u8]| -> usize {
            (0..buf.len().saturating_sub(30 + name.len()))
                .find_map(|i| {
                    if &buf[i..i + 4] == b"PK\x03\x04" {
                        let nlen = u16::from_le_bytes([buf[i + 26], buf[i + 27]]) as usize;
                        let elen = u16::from_le_bytes([buf[i + 28], buf[i + 29]]) as usize;
                        if nlen == name.len() && &buf[i + 30..i + 30 + nlen] == name {
                            return Some(i + 30 + nlen + elen);
                        }
                    }
                    None
                })
                .unwrap()
        };
        let idx_data = find_local_data(&bytes, b".far.tif.sozip.idx");
        let skip = u32::from_le_bytes(bytes[idx_data + 4..idx_data + 8].try_into().unwrap()) as usize;
        let first_offset = idx_data + 32 + skip;
        bytes[first_offset..first_offset + 8].copy_from_slice(&(u64::MAX - 10).to_le_bytes());
        std::fs::write(&zip_path, &bytes).unwrap();

        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let url = format!("/vsizip/{{{base}/bad_idx.zip}}/far.tif");
        assert_eq!(terrio::read_gcps(&url).unwrap().len(), 1);
        assert_eq!(terrio::ops::rpc::read_rpc(&url).unwrap().unwrap().line_off, 50.0);
    }

    #[test]
    fn remote_sozip_damaged_chunk_propagates_error_while_malformed_tiff_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let tiff_path = dir.path().join("far.tif");
        std::fs::write(&tiff_path, tiff_with_ifd_past_first_read()).unwrap();
        let zip_path = dir.path().join("bad_chunk.zip");
        let opts = terrio::vsi::sozip::SozipOptions {
            enable: terrio::vsi::sozip::EnableSozip::Yes,
            chunk_size: 4096,
            min_file_size: 0,
            junk_paths: true,
            ..Default::default()
        };
        terrio::vsi::sozip::create(&[tiff_path.to_str().unwrap()], zip_path.to_str().unwrap(), &opts).unwrap();

        let mut bytes = std::fs::read(&zip_path).unwrap();
        let chunk0_data = (0..bytes.len().saturating_sub(30 + 7))
            .find_map(|i| {
                if &bytes[i..i + 4] == b"PK\x03\x04" {
                    let nlen = u16::from_le_bytes([bytes[i + 26], bytes[i + 27]]) as usize;
                    let elen = u16::from_le_bytes([bytes[i + 28], bytes[i + 29]]) as usize;
                    if nlen == 7 && &bytes[i + 30..i + 37] == b"far.tif" {
                        return Some(i + 30 + nlen + elen);
                    }
                }
                None
            })
            .unwrap();
        bytes[chunk0_data + 4] ^= 0xFF;
        std::fs::write(&zip_path, &bytes).unwrap();

        let bad_tif_zip = dir.path().join("malformed_tif.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&bad_tif_zip).unwrap());
            let store = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file("bad.tif", store).unwrap();
            zw.write_all(b"II*\0\x08\0\0\0\xff\xff").unwrap();
            zw.finish().unwrap();
        }

        let (base, _requests, _sent) = serve::serve(dir.path().to_path_buf());
        let bad_chunk_url = format!("/vsizip/{{{base}/bad_chunk.zip}}/far.tif");
        assert!(terrio::read_gcps(&bad_chunk_url).is_err());
        assert!(terrio::ops::rpc::read_rpc(&bad_chunk_url).is_err());

        let malformed_url = format!("/vsizip/{{{base}/malformed_tif.zip}}/bad.tif");
        assert!(terrio::read_gcps(&malformed_url).unwrap().is_empty());
        assert!(terrio::ops::rpc::read_rpc(&malformed_url).unwrap().is_none());

        // Malformed BigTIFF with an overflowing tag length (TiffTagParseError) still yields None.
        let mut overflow_tif = Vec::new();
        overflow_tif.extend_from_slice(b"II");
        overflow_tif.extend_from_slice(&43u16.to_le_bytes());
        overflow_tif.extend_from_slice(&8u16.to_le_bytes());
        overflow_tif.extend_from_slice(&0u16.to_le_bytes());
        overflow_tif.extend_from_slice(&16u64.to_le_bytes());
        overflow_tif.extend_from_slice(&1u64.to_le_bytes());
        overflow_tif.extend_from_slice(&33922u16.to_le_bytes()); // MODEL_TIEPOINT
        overflow_tif.extend_from_slice(&12u16.to_le_bytes()); // DOUBLE (8 bytes)
        overflow_tif.extend_from_slice(&(u64::MAX / 2).to_le_bytes()); // overflows usize * 8
        overflow_tif.extend_from_slice(&0u64.to_le_bytes());
        std::fs::write(dir.path().join("overflow.tif"), &overflow_tif).unwrap();
        let overflow_url = format!("{base}/overflow.tif");
        assert!(terrio::read_gcps(&overflow_url).unwrap().is_empty());
        assert!(terrio::ops::rpc::read_rpc(&overflow_url).unwrap().is_none());
    }
}
