// Written to match the behavior of:
//   GDAL v3.13.3:
//     gcore/gdalpamdataset.cpp
//     frmts/hfa/hfadataset.cpp
// No code is translated from these sources.

//! Fixes for rasters read by wbraster's drivers: whether the file declares a nodata value (the
//! drivers default to -9999 when it does not), and CRSs the drivers miss.

use super::common;
use crate::RasterDataset;
use crate::formats::RasterDriver;
use std::path::{Path, PathBuf};
use wbraster::Raster;

/// Wraps a raster read by wbraster, with what the file really declares.
pub(crate) fn finish(path: &str, driver: RasterDriver, mut raster: Raster) -> RasterDataset {
    let p = Path::new(path);
    let has_nodata = match driver {
        // Formats without a nodata value of their own (GDAL may keep one in `.aux.xml`).
        RasterDriver::PNG | RasterDriver::JPEG | RasterDriver::XYZ | RasterDriver::GPKG => false,
        RasterDriver::RST => rst_flag(p, &mut raster),
        // DTED's void value.
        RasterDriver::DTED => {
            raster.nodata = -32767.0;
            true
        }
        // PCRaster marks missing REAL4 cells with NaN, which GDAL reports as the lowest float.
        RasterDriver::PCRaster => {
            if let wbraster::raster::RasterData::F32(v) = &mut raster.data {
                for x in v.iter_mut().filter(|x| x.is_nan()) {
                    *x = -f32::MAX;
                }
                raster.nodata = -f32::MAX as f64;
            }
            true
        }
        _ => true,
    };
    RasterDataset::with_driver(raster, driver, has_nodata)
}

/// Fills in what a GDAL `.aux.xml` sidecar holds and the file does not: CRS, geotransform,
/// nodata; and the band color interpretations, class metadata, descriptions, scales, offsets,
/// units and metadata items, which override the file's as GDAL reads them.
/// Returns the sidecar path when a `.aux.xml` file was read and applied.
pub(crate) fn apply_pam(path: &str, ds: &mut RasterDataset) -> Option<PathBuf> {
    let (aux, pam) = common::read_pam_with_path(Path::new(path))?;
    apply(pam, ds);
    Some(aux)
}

/// Fills in what a sidecar holds and the dataset does not.
pub(crate) fn apply(pam: common::Pam, ds: &mut RasterDataset) {
    let dataset_fallback = pam.dataset_nodata.or_else(|| pam.band_nodata.is_empty().then_some(pam.nodata).flatten());
    if (!pam.band_nodata.is_empty() || dataset_fallback.is_some()) && ds.raster.bands > 0 {
        let mut merged = Vec::with_capacity(ds.raster.bands);
        let mut changed = false;
        for b in 1..=ds.raster.bands {
            let native = ds.band_nodata(b);
            let pam_band = if ds.complex { (b - 1) / 2 + 1 } else { b };
            let val = native.or_else(|| pam.band_nodata.iter().find(|(i, _)| *i == pam_band).map(|(_, v)| *v).or(dataset_fallback));
            if val.map(f64::to_bits) != native.map(f64::to_bits) {
                changed = true;
            }
            merged.push(val);
        }
        if changed {
            if !ds.band_nodata.is_empty() || !pam.band_nodata.is_empty() {
                ds.band_nodata = merged;
                ds.has_nodata = ds.band_nodata[0].is_some();
                ds.raster.nodata = ds.band_nodata[0].unwrap_or(-9999.);
            } else if let Some(nd) = merged[0] {
                ds.raster.nodata = nd;
                ds.has_nodata = true;
            }
        }
    }
    if ds.raster.crs.is_unknown()
        && let Some(crs) = pam.crs
    {
        ds.raster.crs = crs;
    }
    if let Some(gt) = pam.geo_transform
        && ds.affine.is_none()
        && ds.geotransform_present != Some(true)
        && ds.raster.x_min == 0.0
        && ds.raster.cell_size_x == 1.0
        && ds.raster.cell_size_y == 1.0
        && gt.iter().all(|v| v.is_finite())
    {
        // Match GDAL 3.13.3 `GDALPamDataset::GetGeoTransform`: applying a sidecar
        // `<GeoTransform>` does not clear native GCPs already on the dataset.
        let gcps = std::mem::take(&mut ds.gcps);
        ds.set_geo_transform(gt);
        ds.gcps = gcps;
    }
    let bands = ds.raster.bands;
    let color_tables: Vec<(usize, Vec<[u8; 4]>)> = pam.band_color_table.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    let colors: Vec<(usize, String)> = pam.band_color_interp.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    let categories: Vec<(usize, Vec<String>)> = pam.band_categories.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    let rats: Vec<(usize, crate::RasterAttributeTable)> = pam.band_rat.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    if (!color_tables.is_empty() || !colors.is_empty() || !categories.is_empty() || !rats.is_empty()) && ds.band_metadata.len() < bands {
        ds.band_metadata.resize_with(bands, Default::default);
    }
    for (band, table) in color_tables {
        if band == 1 {
            ds.color_table = table;
            ds.band_metadata[0].color_interp = Some("Palette".into());
        }
    }
    for (band, color) in colors {
        ds.band_metadata[band - 1].color_interp = Some(color);
    }
    for (band, cats) in categories {
        ds.band_metadata[band - 1].categories = cats;
    }
    for (band, rat) in rats {
        ds.band_metadata[band - 1].rat = Some(rat);
    }
    apply_metadata(&pam.metadata, &pam.band_properties, ds);
}

/// Sets a sidecar's dataset and band metadata, descriptions, scales, offsets and units over a
/// dataset's, as GDAL reads a file under its `.aux.xml` (GDAL 3.13.2, measured): item by item
/// (keys compared without case) and domain by domain; the elements a band of the sidecar leaves
/// out keep the file's values.
pub(crate) fn apply_metadata(metadata: &[common::PamDomain], bands: &[(usize, common::PamBand)], ds: &mut RasterDataset) {
    common::set_metadata_items(&mut ds.raster.metadata, common::pam_default_items(metadata));
    common::set_metadata_domains(&mut ds.metadata_domains, None, metadata);
    let count = ds.band_count();
    let properties: Vec<&(usize, common::PamBand)> = bands.iter().filter(|(b, _)| (1..=count).contains(b)).collect();
    if !properties.is_empty() && ds.band_metadata.len() < count {
        ds.band_metadata.resize_with(count, Default::default);
    }
    for (band, pam) in properties {
        set_band_properties(&mut ds.band_metadata[band - 1], pam);
        common::set_metadata_domains(&mut ds.metadata_domains, Some(band - 1), &pam.metadata);
    }
}

/// Sets a sidecar band's description, scale, offset, unit and default-domain items over a band's.
pub(crate) fn set_band_properties(band: &mut crate::BandMetadata, pam: &common::PamBand) {
    if let Some(description) = &pam.description {
        band.description = Some(description.clone());
    }
    if let Some(scale) = pam.scale {
        band.scale = Some(scale);
    }
    if let Some(offset) = pam.offset {
        band.offset = Some(offset);
    }
    if let Some(unit) = &pam.unit {
        band.unit = Some(unit.clone());
    }
    common::set_metadata_items(&mut band.items, common::pam_default_items(&pam.metadata));
}

/// Whether an Idrisi raster declares nodata (`flag def'n` of missing data or background), and
/// its value.
fn rst_flag(path: &Path, raster: &mut Raster) -> bool {
    let Ok(text) = std::fs::read_to_string(common::sibling(path, "rdc")) else { return false };
    let get = |k: &str| {
        text.lines().find(|l| l.to_ascii_lowercase().starts_with(k)).and_then(|l| l.split_once(':')).map(|(_, v)| v.trim().to_string())
    };
    let def = get("flag def").unwrap_or_default().to_ascii_lowercase();
    match get("flag value").and_then(|v| common::parse_f64(&v)) {
        Some(v) if def == "missing data" || def == "background" => {
            raster.nodata = v;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Gcp;
    use wbraster::{CrsInfo, DataType};

    fn two_band_dataset(band_nodata: Vec<Option<f64>>) -> RasterDataset {
        let first = band_nodata.first().copied().flatten();
        let raster = common::raster_header(4, 4, 2, DataType::U8, common::NO_GEOTRANSFORM, CrsInfo::default(), first).unwrap();
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::HFA, first.is_some());
        ds.band_nodata = band_nodata;
        ds
    }

    #[test]
    fn pam_merges_per_band_nodata_without_discarding_native_values() {
        // Case 1: native `[None, Some(254)]` + PAM band 1 = 255 -> `[Some(255), Some(254)]`.
        let mut ds = two_band_dataset(vec![None, Some(254.0)]);
        let pam = common::parse_pam(r#"<PAMDataset><PAMRasterBand band="1"><NoDataValue>255</NoDataValue></PAMRasterBand></PAMDataset>"#);
        apply(pam, &mut ds);
        assert_eq!(ds.band_nodata, vec![Some(255.0), Some(254.0)]);
        assert!(ds.has_nodata);
        assert_eq!(ds.nodata(), Some(255.0));
        assert_eq!(ds.band_nodata(1), Some(255.0));
        assert_eq!(ds.band_nodata(2), Some(254.0));

        // Case 2: native `[Some(254), None]` (so `has_nodata == true`) + PAM band 2 = 255 -> `[Some(254), Some(255)]`.
        let mut ds2 = two_band_dataset(vec![Some(254.0), None]);
        let pam2 = common::parse_pam(r#"<PAMDataset><PAMRasterBand band="2"><NoDataValue>255</NoDataValue></PAMRasterBand></PAMDataset>"#);
        apply(pam2, &mut ds2);
        assert_eq!(ds2.band_nodata, vec![Some(254.0), Some(255.0)]);
        assert!(ds2.has_nodata);
        assert_eq!(ds2.nodata(), Some(254.0));
        assert_eq!(ds2.band_nodata(1), Some(254.0));
        assert_eq!(ds2.band_nodata(2), Some(255.0));

        // Case 3: native `[Some(254), None]` + dataset-level PAM fallback = 255 -> `[Some(254), Some(255)]`.
        let mut ds3 = two_band_dataset(vec![Some(254.0), None]);
        let pam3 = common::parse_pam(r#"<PAMDataset><NoDataValue>255</NoDataValue></PAMDataset>"#);
        apply(pam3, &mut ds3);
        assert_eq!(ds3.band_nodata, vec![Some(254.0), Some(255.0)]);
        assert_eq!(ds3.band_nodata(1), Some(254.0));
        assert_eq!(ds3.band_nodata(2), Some(255.0));

        // Case 4: native values on both bands are preserved even when PAM specifies different values.
        let mut ds4 = two_band_dataset(vec![Some(10.0), Some(20.0)]);
        let pam4 = common::parse_pam(
            r#"<PAMDataset><PAMRasterBand band="1"><NoDataValue>255</NoDataValue></PAMRasterBand><PAMRasterBand band="2"><NoDataValue>254</NoDataValue></PAMRasterBand></PAMDataset>"#,
        );
        apply(pam4, &mut ds4);
        assert_eq!(ds4.band_nodata, vec![Some(10.0), Some(20.0)]);
    }

    #[test]
    fn pam_geotransform_preserves_existing_gcps() {
        let mut ds = two_band_dataset(Vec::new());
        let gcp = Gcp { id: "1".into(), info: "corner".into(), pixel: 0.5, line: 0.5, x: 10.0, y: 20.0, z: 0.0 };
        ds.gcps.push(gcp.clone());

        let pam = common::parse_pam(r#"<PAMDataset><GeoTransform>100.0, 2.0, 0.0, 200.0, 0.0, -2.0</GeoTransform></PAMDataset>"#);
        apply(pam, &mut ds);

        assert_eq!(ds.geotransform_present, Some(true));
        assert_eq!(ds.geo_transform(), [100.0, 2.0, 0.0, 200.0, 0.0, -2.0]);
        assert_eq!(ds.gcps, vec![gcp]);
    }
}
