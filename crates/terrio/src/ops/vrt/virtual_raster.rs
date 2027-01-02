// SPDX-FileCopyrightText: Copyright (c) 2001, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
// Based on GDAL v3.13.2's source RasterIO forwarding behavior in:
//     frmts/vrt/vrtsourcedrasterband.cpp (CanIRasterIOBeForwardedToEachSource)
//     frmts/vrt/vrtsources.cpp (VRTSimpleSource and VRTComplexSource RasterIO)
// Also written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/vrt/vrtwarped.cpp
//     frmts/vrt/pixelfunctions.cpp
//     frmts/vrt/vrtfilters.cpp

//! Lazy, serialized VRT operations and supplied-source resolution for WebAssembly.

use super::{VrtDataset, VrtSource, xml};
use crate::cog::WindowSource;
use crate::dataset::fallible;
use crate::ops::overview::OverviewSelection;
use crate::ops::warp::{Nodata, WarpOptions};
use crate::ops::{BandView, Grid, Resampling};
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, LazyRaster, ResampledReadOptions, Result, Window, WindowOptions, WindowSampling};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// How deep supplied VRT documents may nest in [`VirtualRaster::open_supplied`].
pub const SUPPLIED_VRT_DEPTH: usize = 8;

/// The largest remote VRT XML document retained in memory, including decompressed archive members.
const MAX_REMOTE_VRT_XML_BYTES: usize = 64 << 20;

/// A source given to [`VirtualRaster::open_supplied`].
#[derive(Debug, Clone)]
pub enum SuppliedSource {
    /// The source's bytes, such as an upload. Never resolves other files or URLs.
    Bytes(Vec<u8>),
    /// A path or URL the caller chose, opened as [`crate::open_raster_lazy`] opens it.
    Path(String),
}

/// Drivers whose documents name further datasets, refused as supplied bytes.
const REFERENCING_DRIVERS: [&str; 3] = ["STAC", "STACTA", "STACIT"];

/// The source names a VRT element tree references, as [`super::validate_supplied_sources`] reads them.
fn referenced_names(root: &xml::Element, names: &mut std::collections::BTreeSet<String>) {
    match root.name.as_str() {
        "SourceFilename" | "SourceDataset" => {
            names.insert(root.text.clone());
        }
        "DEMPath" => {
            names.insert(root.text.trim().to_string());
        }
        _ => {}
    }
    for child in &root.children {
        referenced_names(child, names);
    }
}

fn open_supplied_document(xml: &str, sources: &HashMap<String, SuppliedSource>, stack: &mut Vec<String>) -> Result<LazyRaster> {
    let description = VirtualRaster::from_xml(xml)?;
    let mut names = std::collections::BTreeSet::new();
    referenced_names(&description.root, &mut names);
    let mut opened = HashMap::with_capacity(names.len());
    for name in names {
        let source = sources.get(&name).ok_or_else(|| super::missing_supplied_source(&name))?;
        let raster = open_supplied_source(&name, source, sources, stack)?;
        opened.insert(name, raster);
    }
    description.into_lazy(Path::new(""), opened)
}

fn open_supplied_source(
    name: &str,
    source: &SuppliedSource,
    sources: &HashMap<String, SuppliedSource>,
    stack: &mut Vec<String>,
) -> Result<LazyRaster> {
    let bytes = match source {
        SuppliedSource::Path(path) => return crate::open_raster_lazy(path),
        SuppliedSource::Bytes(bytes) => bytes,
    };
    let shown = || crate::vsi::redact_diagnostic_location(name).into_owned();
    let identified = crate::formats::identify_bytes(name, bytes);
    if identified.by_content.as_deref() == Some("VRT") {
        if stack.iter().any(|open| open == name) {
            return Err(Error::InvalidArgument(format!("supplied VRT '{}' references itself", shown())));
        }
        if stack.len() >= SUPPLIED_VRT_DEPTH {
            return Err(Error::ResourceLimit(format!("supplied VRTs nest more than {SUPPLIED_VRT_DEPTH} levels deep at '{}'", shown())));
        }
        crate::formats::check_driver_allowed("VRT", name, crate::formats::Kind::Raster)?;
        let text = std::str::from_utf8(bytes).map_err(|e| Error::InvalidData(format!("supplied VRT '{}': {e}", shown())))?;
        stack.push(name.to_string());
        let result = open_supplied_document(text, sources, stack);
        stack.pop();
        return result;
    }
    let drivers = match &identified.by_content {
        Some(driver) => std::slice::from_ref(driver),
        None => identified.by_name.as_slice(),
    };
    if let Some(driver) = drivers.iter().find(|d| d.as_str() == "VRT" || REFERENCING_DRIVERS.contains(&d.as_str())) {
        return Err(Error::Unsupported(format!(
            "supplied source '{}' is a {driver} document, which names other datasets; supply its data instead",
            shown()
        )));
    }
    crate::memory::open_raster_lazy_bytes(bytes.clone(), name)
}

/// A serialized virtual raster. Source files are opened only when their pixels are requested.
/// Built-in derived bands, kernel sources and affine/reprojected warped VRTs are supported.
#[derive(Debug, Clone)]
pub struct VirtualRaster {
    root: xml::Element,
    layout: VrtDataset,
    warped: bool,
    pansharpen: Option<crate::ops::pansharpen::vrt::PansharpenVrt>,
}

impl VirtualRaster {
    /// Parse a serialized VRT without opening its sources or executing embedded code. Under a
    /// process-wide raster allow-list, only with the VRT driver allowed.
    pub fn from_xml(text: &str) -> Result<Self> {
        crate::formats::check_driver_allowed("VRT", "a VRT description", crate::formats::Kind::Raster)?;
        let root = xml::parse(text)?;
        if root.attr("subClass") == Some("VRTPansharpenedDataset") {
            let pansharpen = crate::ops::pansharpen::vrt::PansharpenVrt::from_xml(text)?;
            // Pansharpen dimensions may be inferred from source headers at lazy open.
            let layout = VrtDataset { width: 0, height: 0, geo_transform: None, srs: None, bands: Vec::new() };
            return Ok(Self { root, layout, warped: false, pansharpen: Some(pansharpen) });
        }
        let mut plain = root.clone();
        let warped = match root.attr("subClass") {
            None => false,
            Some("VRTWarpedDataset") => true,
            Some(v) => return Err(unsupported(v)),
        };
        plain.attrs.retain(|(k, _)| k != "subClass");
        for band in plain.children.iter_mut().filter(|e| e.name == "VRTRasterBand") {
            match band.attr("subClass") {
                None | Some("VRTWarpedRasterBand") => {}
                Some("VRTDerivedRasterBand") => validate_function(band)?,
                Some(v) => return Err(unsupported(v)),
            }
            band.attrs.retain(|(k, _)| k != "subClass");
            for source in &mut band.children {
                if source.name == "KernelFilteredSource" {
                    validate_kernel(source)?;
                    source.name = "ComplexSource".into();
                }
                if let Some(b) = source.children.iter_mut().find(|e| e.name == "SourceBand")
                    && let Some(number) = b.text.trim().strip_prefix("mask,")
                {
                    b.text = number.to_string();
                }
            }
        }
        let layout = VrtDataset::from_xml(&plain.to_xml())?;
        if layout.width == 0 || layout.height == 0 || layout.width.checked_mul(layout.height).is_none() {
            return Err(invalid("invalid raster dimensions"));
        }
        if warped {
            let options = root.child("GDALWarpOptions").ok_or_else(|| invalid("warped raster has no GDALWarpOptions"))?;
            for name in ["Cutline", "SrcAlphaBand", "DstAlphaBand"] {
                if options.child(name).is_some() {
                    return Err(unsupported(&format!("warped {name}")));
                }
            }
            if descendant(options, "SrcGeoLocTransformer").is_some() || descendant(options, "GeoLocTransformer").is_some() {
                return Err(unsupported("serialized geolocation transformer"));
            }
            for option in options.children.iter().filter(|e| e.name == "Option" && e.attr("name") == Some("INIT_DEST")) {
                if option.text.trim() != "NO_DATA" && !(option.text.trim() == "0" && layout.bands[0].nodata.is_none()) {
                    return Err(unsupported("custom warped INIT_DEST"));
                }
            }
        }
        Ok(Self { root, layout, warped, pansharpen: None })
    }

    /// Create a serialized warp without reading the source pixels.
    /// Paths are made absolute so the description can be written in any directory.
    pub fn warped(source: &str, options: &WarpOptions) -> Result<Self> {
        if options.cutline.is_some() {
            return Err(unsupported("serialized cutlines"));
        }
        let src = crate::open_raster_lazy(source)?;
        let header = src.header();
        let options = crate::ops::warp::with_file_gcps(options, source, &header)?;
        let options = options.as_ref();
        if options.geoloc
            || options.geolocation.is_some()
            || (header.geolocation.is_some()
                && options.gcps.is_empty()
                && options.rpc.is_none()
                && options.homography.is_none()
                && options.src_transform.is_none())
        {
            return Err(unsupported("serialized geolocation transformer"));
        }
        let default_none = |a: crate::ops::warp::AlphaBand| {
            if a == crate::ops::warp::AlphaBand::Auto { crate::ops::warp::AlphaBand::None } else { a }
        };
        let options = &crate::ops::warp::WarpOptions {
            src_alpha: default_none(options.src_alpha),
            dst_alpha: default_none(options.dst_alpha),
            ..options.clone()
        };
        if crate::ops::warp::has_active_alpha(&header, options)? {
            return Err(unsupported("serialized alpha bands"));
        }
        let target = crate::ops::warp::virtual_header(&header, options)?;
        let levels = src.overviews();
        let source_overview = crate::ops::warp::virtual_source_overview(&header, &levels, options)?;
        let (scale_x, scale_y) = if let Some(level) = source_overview {
            let (width, height) = levels[level];
            if width == 0 || height == 0 {
                return Err(invalid("source overview has zero dimensions"));
            }
            (header.raster.cols as f64 / width as f64, header.raster.rows as f64 / height as f64)
        } else {
            (1., 1.)
        };
        let mut source_options = options.clone();
        for point in &mut source_options.gcps {
            point.pixel /= scale_x;
            point.line /= scale_y;
        }
        if let Some(rpc) = &mut source_options.rpc {
            rpc.samp_off /= scale_x;
            rpc.samp_scale /= scale_x;
            rpc.line_off /= scale_y;
            rpc.line_scale /= scale_y;
        }
        if let Some(matrix) = &mut source_options.homography {
            // H maps source pixels to georeferenced coordinates. Its first two
            // columns scale when the serialized source becomes a stored level.
            for row in 0..3 {
                matrix[row * 3] *= scale_x;
                matrix[row * 3 + 1] *= scale_y;
            }
        }
        let open_options = source_overview
            .map(|level| {
                let only = if matches!(options.overview, crate::ops::overview::OverviewSelection::Level(_)) { " only" } else { "" };
                format!("<OpenOptions><OOI key=\"OVERVIEW_LEVEL\">{level}{only}</OOI></OpenOptions>")
            })
            .unwrap_or_default();
        let source_level = match options.overview {
            crate::ops::overview::OverviewSelection::Auto => "AUTO".into(),
            crate::ops::overview::OverviewSelection::AutoOffset(offset) => format!("AUTO-{offset}"),
            crate::ops::overview::OverviewSelection::None => "NONE".into(),
            crate::ops::overview::OverviewSelection::Level(level) => level.to_string(),
        };
        let subdataset = ["NETCDF:", "HDF5:", "HDF4_EOS:", "HDF4_SDS:", "HDF4_GR:", "ZARR:", "GPKG:"]
            .iter()
            .any(|p| source.get(..p.len()).is_some_and(|v| v.eq_ignore_ascii_case(p)));
        let source = if subdataset {
            resolve_reference(&std::env::current_dir()?.join("__vrt__.vrt").to_string_lossy(), source, true)
        } else if crate::vfs::Location::parse(source).is_local() {
            std::fs::canonicalize(source)?.to_string_lossy().into_owned()
        } else {
            source.to_string()
        };
        let src_srs = options.src_srs.clone().unwrap_or_else(|| {
            if options.rpc.is_some() { crate::crs::SpatialRef::from_epsg(4326).unwrap_or_default() } else { header.crs() }
        });
        let dst_srs = target.crs();
        let srs = |s: &crate::crs::SpatialRef| s.to_file_wkt().or_else(|| s.authority_code()).unwrap_or_default();
        let gt = |v: [f64; 6]| v.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",");
        let original_gt = options.src_transform.unwrap_or_else(|| header.geo_transform());
        let srcgt = [
            original_gt[0],
            original_gt[1] * scale_x,
            original_gt[2] * scale_y,
            original_gt[3],
            original_gt[4] * scale_x,
            original_gt[5] * scale_y,
        ];
        let dstgt = target.geo_transform();
        let mut metadata = String::new();
        // Without the characters XML does not allow, as `gdalwarp -of VRT` (GDAL 3.13.3) writes them.
        let legal = |s: &str| s.chars().filter(|&c| super::is_xml_char(c)).collect::<String>();
        let legal_items = |items: &[(String, String)]| items.iter().map(|(k, v)| (legal(k), legal(v))).collect::<Vec<_>>();
        super::append_vrt_metadata(&mut metadata, "", None, &legal_items(&target.raster.metadata))?;
        let mut bands = String::new();
        let mut mappings = String::new();
        for band in 1..=header.raster.bands {
            let dest_nodata = target.band_nodata(band);
            let nd = dest_nodata.map(|v| format!("<NoDataValue>{}</NoDataValue>", super::fmt_number(v))).unwrap_or_default();
            let mut info = String::new();
            if let Some(meta) = target.band_metadata.get(band - 1) {
                super::append_vrt_metadata(&mut info, "", None, &legal_items(&meta.items))?;
                if let Some(description) = &meta.description {
                    info += &format!("<Description>{}</Description>", xml::escape_filename(&legal(description)));
                }
                if let Some(offset) = meta.offset {
                    info += &format!("<Offset>{}</Offset>", super::fmt_number(offset));
                }
                if let Some(scale) = meta.scale {
                    info += &format!("<Scale>{}</Scale>", super::fmt_number(scale));
                }
                if let Some(unit) = &meta.unit {
                    info += &format!("<UnitType>{}</UnitType>", xml::escape(&legal(unit)));
                }
            }
            bands += &format!(
                "<VRTRasterBand band=\"{band}\" dataType=\"{}\" subClass=\"VRTWarpedRasterBand\">{info}{nd}</VRTRasterBand>",
                crate::ops::data_type_name(target.raster.data_type),
            );
            let srcnd = match &options.src_nodata {
                Nodata::None => None,
                Nodata::Auto => header.band_nodata(band),
                Nodata::Values(v) => v.get(band - 1).or(v.last()).copied(),
                Nodata::PerBand(v) => v.get(band - 1).or(v.last()).copied().flatten(),
            };
            let srcnd = srcnd
                .map(|v| format!("<SrcNoDataReal>{}</SrcNoDataReal><SrcNoDataImag>0</SrcNoDataImag>", super::fmt_number(v)))
                .unwrap_or_default();
            let dstnd = dest_nodata
                .map(|v| format!("<DstNoDataReal>{}</DstNoDataReal><DstNoDataImag>0</DstNoDataImag>", super::fmt_number(v)))
                .unwrap_or_default();
            mappings += &format!("<BandMapping src=\"{band}\" dst=\"{band}\">{srcnd}{dstnd}</BandMapping>");
        }
        let reprojection = if src_srs.is_unknown() || dst_srs.is_unknown() {
            String::new()
        } else {
            format!(
                "<ReprojectTransformer><ReprojectionTransformer><SourceSRS>{}</SourceSRS><TargetSRS>{}</TargetSRS></ReprojectionTransformer></ReprojectTransformer>",
                xml::escape(&srs(&src_srs)),
                xml::escape(&srs(&dst_srs))
            )
        };
        let georeferencing = if let Some(rpc) = &source_options.rpc {
            serialize_rpc(rpc, &source_options.rpc_options)?
        } else if source_options.homography.is_some() || !source_options.gcps.is_empty() {
            serialize_gcps(&source_options)?
        } else {
            format!(
                "<SrcGeoTransform>{}</SrcGeoTransform><SrcInvGeoTransform>{}</SrcInvGeoTransform>",
                gt(srcgt),
                gt(crate::ops::invert_gt(&srcgt).ok_or_else(|| invalid("singular source transform"))?)
            )
        };
        let transformer = format!(
            "<GenImgProjTransformer>{georeferencing}<DstGeoTransform>{}</DstGeoTransform><DstInvGeoTransform>{}</DstInvGeoTransform>{reprojection}</GenImgProjTransformer>",
            gt(dstgt),
            gt(crate::ops::invert_gt(&dstgt).ok_or_else(|| invalid("singular target transform"))?)
        );
        let transformer = if options.error_threshold > 0. {
            format!(
                "<ApproxTransformer><MaxError>{}</MaxError><BaseTransformer>{transformer}</BaseTransformer></ApproxTransformer>",
                options.error_threshold
            )
        } else {
            transformer
        };
        let unified_option = match options.unified_src_nodata {
            Some(true) => "YES",
            Some(false) => "NO",
            None if matches!(options.src_nodata, Nodata::Values(_)) => "YES",
            None => "PARTIAL",
        };
        let alg = match options.resampling {
            Resampling::Nearest => "NearestNeighbour",
            Resampling::Bilinear => "Bilinear",
            Resampling::Cubic => "Cubic",
            Resampling::CubicSpline => "CubicSpline",
            Resampling::Lanczos => "Lanczos",
            Resampling::Average => "Average",
            Resampling::Mode => "Mode",
            Resampling::Min => "Minimum",
            Resampling::Max => "Maximum",
            Resampling::Med => "Median",
            Resampling::Q1 => "Quartile1",
            Resampling::Q3 => "Quartile3",
            Resampling::Sum => "Sum",
            Resampling::Rms => "RootMeanSquare",
        };
        // A warped VRT is resampled by whoever reads it, with the version configured there (as
        // GDAL's warped VRTs, with the reader's GDAL): a different explicit one cannot be kept.
        if options.kernel_version != crate::ops::warp::KernelVersion::configured()
            || options.grid_invariant != crate::ops::warp::grid_invariant_configured()
            || !options.periodic_longitude
            || options.transform_options != Default::default()
        {
            return Err(crate::Error::Unsupported(
                "non-configured kernel versions or grid policies, finite longitude edges and strict coordinate-operation options require a materialized warp output".into(),
            ));
        }
        let mut extra_options = String::new();
        if let Some(extra) = options.source_extra {
            extra_options += &format!("<Option name=\"SOURCE_EXTRA\">{extra}</Option>");
        }
        if options.sample_steps_all {
            extra_options += "<Option name=\"SAMPLE_STEPS\">ALL</Option>";
        }
        Self::from_xml(&format!(
            "<VRTDataset rasterXSize=\"{}\" rasterYSize=\"{}\" subClass=\"VRTWarpedDataset\"><SRS>{}</SRS><GeoTransform>{}</GeoTransform>{metadata}{bands}<BlockXSize>512</BlockXSize><BlockYSize>128</BlockYSize><SrcOvrLevel>{source_level}</SrcOvrLevel><GDALWarpOptions><WarpMemoryLimit>{}</WarpMemoryLimit><ResampleAlg>{alg}</ResampleAlg><WorkingDataType>Unknown</WorkingDataType><Option name=\"INIT_DEST\">NO_DATA</Option><Option name=\"UNIFIED_SRC_NODATA\">{unified_option}</Option>{extra_options}<SourceDataset relativeToVRT=\"0\">{}</SourceDataset>{open_options}<Transformer>{transformer}</Transformer><BandList>{mappings}</BandList></GDALWarpOptions></VRTDataset>",
            target.raster.cols,
            target.raster.rows,
            xml::escape(&srs(&dst_srs)),
            gt(dstgt),
            options.memory_limit,
            xml::escape_filename(&source)
        ))
    }

    /// Serialize the description, preserving transformer definitions and source references.
    pub fn to_xml(&self) -> String {
        self.root.to_xml()
    }

    /// Open using only supplied sources. Keys match SourceFilename/SourceDataset exactly.
    /// This supports uploaded sources in WebAssembly without a filesystem. Refused when the VRT
    /// declares more than `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow.
    pub fn into_lazy(self, base: &Path, sources: HashMap<String, LazyRaster>) -> Result<LazyRaster> {
        super::validate_supplied_sources(&self.root, &sources)?;
        let r = self.into_lazy_reference(&base.join("__vrt__.vrt").to_string_lossy(), sources, false, None)?;
        crate::declared::check_lazy(&r)?;
        Ok(r)
    }

    /// Opens a serialized VRT whose every source is supplied by the caller, as an upload does.
    ///
    /// Only the entries the VRT references are opened, and nothing outside `sources` is read:
    /// a supplied VRT document is opened against the same map (to [`SUPPLIED_VRT_DEPTH`] levels,
    /// without cycles), and supplied bytes in a format that names further datasets (STAC,
    /// STACTA, STACIT) are refused. A [`SuppliedSource::Path`] is opened as the caller named it.
    ///
    /// # Errors
    ///
    /// Fails when the VRT is invalid, references a name missing from `sources`, nests too deep or
    /// in a cycle, or when a source cannot be opened.
    pub fn open_supplied(xml: &str, sources: &HashMap<String, SuppliedSource>) -> Result<LazyRaster> {
        open_supplied_document(xml, sources, &mut Vec::new())
    }

    /// Open a trusted description with filesystem and network source resolution enabled.
    /// Supplied sources override references exactly; missing entries resolve relative to `base`.
    pub fn into_lazy_with_files(self, base: &Path, sources: HashMap<String, LazyRaster>) -> Result<LazyRaster> {
        let r = self.into_lazy_reference(&base.join("__vrt__.vrt").to_string_lossy(), sources, true, None)?;
        crate::declared::check_lazy(&r)?;
        Ok(r)
    }

    fn into_lazy_reference(
        self,
        base: &str,
        sources: HashMap<String, LazyRaster>,
        allow_unmapped: bool,
        eager_budget: Option<crate::declared::EagerBudget>,
    ) -> Result<LazyRaster> {
        if let Some(description) = self.pansharpen {
            return description.into_lazy_reference(base, sources, allow_unmapped, eager_budget);
        }
        let grid = Grid {
            width: self.layout.width,
            height: self.layout.height,
            geo_transform: self.layout.geo_transform.unwrap_or([0., 1., 0., 0., 0., -1.]),
        };
        let first = &self.layout.bands[0];
        let effective_srs = self
            .layout
            .srs
            .clone()
            .or_else(|| {
                self.root
                    .child("GCPList")
                    .and_then(|gl| gl.attr("Projection"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|p| crate::crs::SpatialRef::parse_literal(p).ok())
            })
            .unwrap_or_default();
        let (stored, affine) = crate::ops::stored_grid(grid);
        let mut header = crate::ops::raster_header(
            stored,
            super::common_type(self.layout.bands.iter().map(|b| b.data_type)),
            self.layout.bands.len(),
            first.nodata,
            &effective_srs,
        )?;
        if let Some(gt) = affine {
            header.set_geo_transform(gt);
        }
        header.driver = crate::formats::RasterDriver::VRT;
        header.geotransform_present = Some(self.layout.geo_transform.is_some());
        header.band_nodata = self.layout.bands.iter().map(|b| b.nodata).collect();
        if let Some(gcp_list) = self.root.child("GCPList") {
            let mut gcps = Vec::new();
            for g in gcp_list.children.iter().filter(|e| e.name == "GCP") {
                let number = |name: &str| g.attr(name).ok_or_else(|| invalid("missing GCP coordinate")).and_then(super::parse_number);
                gcps.push(crate::Gcp {
                    id: g.attr("Id").unwrap_or("").to_string(),
                    info: g.attr("Info").unwrap_or("").to_string(),
                    pixel: number("Pixel")?,
                    line: number("Line")?,
                    x: number("X")?,
                    y: number("Y")?,
                    z: g.attr("Z").map(super::parse_number).transpose()?.unwrap_or(0.),
                });
            }
            header.gcps = gcps;
        }
        // The band's own elements, not its sources': GDAL reports what the VRT declares.
        let band_elements = self.root.children.iter().filter(|e| e.name == "VRTRasterBand");
        header.band_metadata = Vec::with_capacity(self.layout.bands.len());
        for (index, (band, element)) in self.layout.bands.iter().zip(band_elements).enumerate() {
            let mut declared = declared_band_metadata(element, index, &mut header.metadata_domains);
            // GDAL's name for it, matched without case; `Undefined` when absent, empty or unknown.
            declared.color_interp =
                Some(band.color_interp.as_deref().map_or("Undefined", crate::geotiff::color_interpretation).to_string());
            if index == 0 && !declared.color_table.is_empty() {
                header.color_table = std::mem::take(&mut declared.color_table);
            }
            header.band_metadata.push(declared);
        }
        declared_dataset_metadata(&self.root, &mut header);
        let mask = if let Some(band) = self.root.child("MaskBand").and_then(|e| e.child("VRTRasterBand")) {
            let mut root = self.root.clone();
            root.attrs.retain(|(k, _)| k != "subClass");
            root.children.retain(|e| e.name != "MaskBand" && e.name != "VRTRasterBand" && e.name != "GDALWarpOptions");
            root.children.push(band.clone());
            Some(std::sync::Arc::new(VirtualRaster::from_xml(&root.to_xml())?))
        } else {
            None
        };
        Ok(LazyRaster::from_source(
            header,
            Box::new(Reader {
                allow_unmapped,
                asset_policy: crate::stac::AssetReadPolicy::current(),
                description: std::sync::Arc::new(self),
                mask,
                base: base.into(),
                cached: HashMap::new(),
                lru: Default::default(),
                levels: Default::default(),
                sources,
                eager_budget,
                held: HashMap::new(),
                warped_blocks: WarpedBlockCache::default(),
                parsed_warp: None,
            }),
        ))
    }
}

/// An element's text as CPL MiniXML gives it to GDAL (GDAL 3.13.2): without leading whitespace.
fn xml_text(element: &xml::Element) -> &str {
    element.text.trim_start_matches([' ', '\t', '\r', '\n'])
}

/// The `<Metadata>` domains of a VRT dataset or band element, the default one named `""`, in
/// the order of their first element, as GDAL's `GDALMultiDomainMetadata::XMLInit` reads them
/// (GDAL 3.13.2): the elements of a domain merge, an item replacing an earlier one of the same
/// key (compared without case) in place; `MDI`s without a key are skipped. Domains given as an
/// XML or JSON document (`format="xml"`, `format="json"`) hold no items and are left out, as are
/// domains left empty. Domains and keys are found through maps of their lower-case names, so a
/// VRT declaring many items opens in time linear in their number.
fn vrt_metadata(element: &xml::Element) -> Vec<(String, Vec<(String, String)>)> {
    let mut domains: Vec<(String, Vec<(String, String)>)> = Vec::new();
    // Domain index by lower-case name, and each domain's item index by lower-case key.
    let mut domain_index: HashMap<String, usize> = HashMap::new();
    let mut key_index: Vec<HashMap<String, usize>> = Vec::new();
    for metadata in element.children.iter().filter(|e| e.name == "Metadata") {
        if metadata.attr("format").is_some_and(|f| f.eq_ignore_ascii_case("xml") || f.eq_ignore_ascii_case("json")) {
            continue;
        }
        let domain = metadata.attr("domain").unwrap_or("");
        let index = *domain_index.entry(domain.to_ascii_lowercase()).or_insert_with(|| {
            domains.push((domain.to_string(), Vec::new()));
            key_index.push(HashMap::new());
            domains.len() - 1
        });
        let (items, keys) = (&mut domains[index].1, &mut key_index[index]);
        for mdi in metadata.children.iter().filter(|e| e.name == "MDI") {
            let Some(key) = mdi.attr("key") else { continue };
            let item = (key.to_string(), xml_text(mdi).to_string());
            match keys.get(&key.to_ascii_lowercase()) {
                Some(&at) => items[at] = item,
                None => {
                    keys.insert(key.to_ascii_lowercase(), items.len());
                    items.push(item);
                }
            }
        }
    }
    domains.retain(|(_, items)| !items.is_empty());
    domains
}

/// The description, scale, offset, unit and default-domain metadata a `VRTRasterBand` element
/// declares, as GDAL's `VRTRasterBand::XMLInit` reads them (GDAL 3.13.2); its named metadata
/// domains are added to `domains` as band `index` (from 0). Scale and offset are read as C's
/// `atof` reads them (`abc` is 0); empty elements, like absent ones, declare nothing.
pub(crate) fn declared_band_metadata(
    element: &xml::Element,
    index: usize,
    domains: &mut Vec<crate::dataset::MetadataDomain>,
) -> crate::BandMetadata {
    let text = |name: &str| element.child(name).map(xml_text).filter(|t| !t.is_empty());
    let description = element.child("Description").map(|e| e.text.as_str()).filter(|t| !t.is_empty()).map(str::to_string);
    let mut band = crate::BandMetadata {
        description,
        scale: text("Scale").map(crate::ops::dem::atof),
        offset: text("Offset").map(crate::ops::dem::atof),
        unit: text("UnitType").map(str::to_string),
        ..Default::default()
    };
    if let Some(table) = element.child("ColorTable") {
        let channel = |entry: &xml::Element, name: &str, default: u8| -> u8 {
            entry.attr(name).and_then(|v| v.trim().parse::<i32>().ok()).map_or(default, |v| v.clamp(0, 255) as u8)
        };
        band.color_table = table
            .children
            .iter()
            .filter(|e| e.name == "Entry")
            .map(|entry| [channel(entry, "c1", 0), channel(entry, "c2", 0), channel(entry, "c3", 0), channel(entry, "c4", 255)])
            .collect();
    }
    for (domain, items) in vrt_metadata(element) {
        if domain.is_empty() {
            band.items = items;
        } else {
            domains.push((Some(index), domain, items));
        }
    }
    band
}

/// Sets `header`'s dataset metadata items and named domains from the `<Metadata>` of a VRT's
/// root element (see [`vrt_metadata`]).
pub(crate) fn declared_dataset_metadata(root: &xml::Element, header: &mut crate::RasterDataset) {
    for (domain, items) in vrt_metadata(root) {
        if domain.is_empty() {
            header.raster.metadata = items;
        } else {
            header.metadata_domains.push((None, domain, items));
        }
    }
}

/// Open a local, archived or remote VRT and resolve relative sources from its location. Refused
/// when the VRT declares more than `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow, before
/// pixel decoding. Plain and warped VRTs defer their source opens until a read needs them.
/// Pansharpened VRTs may open source headers to infer their output grid; each source is checked
/// when it is opened. Remote XML is capped at 64 MiB. A remote document cannot name local files,
/// and sources using ambient cloud credentials require `TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES`.
pub fn open_virtual_raster(path: &str) -> Result<LazyRaster> {
    open_virtual_raster_with_eager_budget(path, None)
}

/// Like [`open_virtual_raster`], carrying `eager_budget` into deferred source opens (including
/// nested VRTs) so eager-only sources reached through a VRT obey the same memory budget as direct
/// eager opens.
pub(crate) fn open_virtual_raster_with_eager_budget(path: &str, eager_budget: Option<&crate::declared::EagerBudget>) -> Result<LazyRaster> {
    // Opened as a VRT, by its name or by its caller: only if the VRT driver is allowed.
    crate::formats::check_driver_allowed("VRT", path, crate::formats::Kind::Raster)?;
    let _inherited = crate::stac::AssetReadPolicy::enter_nested(path)?;
    let policy = crate::stac::AssetReadPolicy::for_document(path)?;
    let (bytes, base) = if let Some(policy) = &policy {
        read_remote_definition(path, policy)?
    } else {
        let local = crate::vfs::resolve(path)?;
        (crate::memfs::read(local.path())?, path.to_string())
    };
    open_vrt_document(bytes, &base, policy, eager_budget.cloned())
}

/// Builds the deferred reader from a fetched document and its effective source base.
fn open_vrt_document(
    bytes: Vec<u8>,
    base: &str,
    policy: Option<crate::stac::AssetReadPolicy>,
    eager_budget: Option<crate::declared::EagerBudget>,
) -> Result<LazyRaster> {
    // A rewritten HTTP base must not erase a cloud alias or a redirect's original origin.
    let _scope = policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
    let text = String::from_utf8(bytes).map_err(|e| invalid(&format!("invalid XML encoding: {e}")))?;
    let r = VirtualRaster::from_xml(&text)?.into_lazy_reference(base, HashMap::new(), true, eager_budget)?;
    crate::declared::check_lazy(&r)?;
    Ok(r)
}

/// Reads a bounded remote document and preserves the effective base after redirects.
fn read_remote_definition(path: &str, policy: &crate::stac::AssetReadPolicy) -> Result<(Vec<u8>, String)> {
    let _observer = policy.observe_transport();
    #[cfg(remote)]
    let location = crate::vfs::Location::parse(path);
    #[cfg(remote)]
    if let Some(remote) = location.remote() {
        let name = location.file_name();
        let response = crate::http::get_file_response_checked(
            &remote,
            MAX_REMOTE_VRT_XML_BYTES as u64,
            crate::http::Redirects::for_reads(),
            Some(&|head, len| crate::formats::check_remote_head(&name, &location.shown(), head, len)),
        )?;
        let base = if matches!(location, crate::vfs::Location::S3 { .. }) {
            path.to_string()
        } else {
            crate::stac::azure_document_location(path, &remote, &response.url).unwrap_or(response.url)
        };
        return Ok((response.body, base));
    }
    // Archive members are capped after decompression, before retaining their XML.
    Ok((crate::vsi::read_limited(path, MAX_REMOTE_VRT_XML_BYTES)?, path.to_string()))
}

#[derive(Default)]
struct InventoryState {
    users: usize,
    active: std::collections::HashSet<(String, bool)>,
    completed: HashMap<(String, bool), Vec<String>>,
}
thread_local! { static INVENTORY: std::cell::RefCell<InventoryState> = std::cell::RefCell::new(InventoryState::default()); }

/// One synchronous overwrite-inventory traversal. Nested readers share its memoized
/// descriptions; dropping the outer scope releases every cached path.
pub(crate) struct SourceInventoryScope(std::marker::PhantomData<std::rc::Rc<()>>);
impl SourceInventoryScope {
    pub(crate) fn enter() -> Self {
        INVENTORY.with(|state| state.borrow_mut().users += 1);
        Self(std::marker::PhantomData)
    }
}
impl Drop for SourceInventoryScope {
    fn drop(&mut self) {
        INVENTORY.with(|state| {
            let mut state = state.borrow_mut();
            state.users -= 1;
            if state.users == 0 {
                *state = InventoryState::default();
            }
        });
    }
}

/// Inventory a reference without decoding its pixels. Nested VRT descriptions need only
/// XML reads; ordinary files, subdataset containers and archive files are listed directly.
pub(crate) fn source_input_paths(path: &str) -> Result<Vec<String>> {
    source_input_paths_inner(path, true)
}

/// Primary source paths of `path` (following VRT references recursively), without implicit `.msk`
/// sidecars attached to those files. Used to tell whether `{output}.msk` is itself one of the
/// inputs.
pub(crate) fn source_primary_input_paths(path: &str) -> Result<Vec<String>> {
    source_input_paths_inner(path, false)
}

fn source_input_paths_inner(path: &str, include_sidecars: bool) -> Result<Vec<String>> {
    let file = subdataset_parts(path)?.map_or(path, |(_, file, _)| file);
    let _scope = crate::stac::AssetReadPolicy::enter_nested(file)?;
    let location = crate::vfs::Location::parse(file);
    fn local_files(location: &crate::vfs::Location, paths: &mut Vec<String>, include_sidecars: bool) {
        match location {
            crate::vfs::Location::Local(file) => {
                paths.push(file.to_string_lossy().into_owned());
                if include_sidecars {
                    let mask = format!("{}.msk", file.to_string_lossy());
                    if Path::new(&mask).is_file() {
                        paths.push(mask);
                    }
                }
            }
            crate::vfs::Location::Zip { archive, .. } => local_files(archive, paths, include_sidecars),
            crate::vfs::Location::Subfile { source, .. } => local_files(source, paths, include_sidecars),
            _ => {}
        }
    }
    let mut paths = Vec::new();
    local_files(&location, &mut paths, include_sidecars);
    if crate::formats::extension(&location.file_name()).as_deref() != Some("vrt") {
        return Ok(paths);
    }
    let _inventory = SourceInventoryScope::enter();
    // Preserve the reference's base: symlink aliases can share XML but resolve
    // relative sources from different directories, just like the reader itself.
    let key = (file.to_string(), include_sidecars);
    let cached = INVENTORY.with(|state| {
        let mut state = state.borrow_mut();
        if state.active.contains(&key) {
            return Err(invalid("cyclic VRT sources"));
        }
        if let Some(paths) = state.completed.get(&key) {
            return Ok(Some(paths.clone()));
        }
        state.active.insert(key.clone());
        Ok(None)
    })?;
    if let Some(paths) = cached {
        return Ok(paths);
    }
    let result = (|| {
        let reader = LazyRaster::open(file)?;
        paths.extend(if include_sidecars { reader.input_paths()? } else { reader.primary_input_paths()? });
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    })();
    INVENTORY.with(|state| {
        let mut state = state.borrow_mut();
        state.active.remove(&key);
        if let Ok(paths) = &result {
            state.completed.insert(key, paths.clone());
        }
    });
    result
}

// Parse the filename once for both relative-reference resolution and overwrite inventory.
// Zarr's unquoted form may denote a store or `store:/array`; quoted forms split at the closing quote.
pub(crate) fn subdataset_parts(name: &str) -> Result<Option<(&str, &str, &str)>> {
    if let Some(parts) = crate::drivers::hdf4_name_parts(name) {
        return Ok(Some(parts));
    }
    for prefix in ["NETCDF:", "HDF5:", "ZARR:", "GPKG:"] {
        if name.get(..prefix.len()).is_some_and(|v| v.eq_ignore_ascii_case(prefix)) {
            let rest = &name[prefix.len()..];
            let (file, suffix) = if let Some(quoted) = rest.strip_prefix('"') {
                quoted.split_once('"').ok_or_else(|| invalid("unterminated source filename"))?
            } else if prefix == "ZARR:" {
                // By the name alone: a remote document must not make this look for local files.
                let (store, _) = crate::vfs::split_unquoted_zarr(rest);
                let named = crate::formats::names_zarr_store;
                let store = if !named(store) && named(rest) { rest } else { store };
                (store, &rest[store.len()..])
            } else if prefix == "HDF5:"
                && let Some(at) = unquoted_hdf5_end(rest)
            {
                rest.split_at(at)
            } else {
                let (file, _) = rest.rsplit_once(':').ok_or_else(|| invalid("subdataset has no variable"))?;
                (file, &rest[file.len()..])
            };
            if file.is_empty() || (!suffix.is_empty() && !suffix.starts_with(':')) {
                return Err(invalid("invalid source selector"));
            }
            return Ok(Some((prefix, file, suffix)));
        }
    }
    if let Some((prefix, _)) = name.split_once(':')
        && prefix.len() > 1
        && !name.contains("://")
        && prefix.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(unsupported("source inventory for this subdataset selector"));
    }
    Ok(None)
}

/// Where the file ends in an unquoted `file://group/dataset`: at the first `:/`, as its driver reads it
/// (the dataset can have colons), past a URL's scheme or a Windows drive. In `a.h5://`, `a.h5` is the
/// file: no scheme has a dot.
fn unquoted_hdf5_end(rest: &str) -> Option<usize> {
    let drive = rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && rest.get(1..3) == Some(":/");
    let address = crate::vfs::url_scheme_end(rest).filter(|&at| {
        let scheme = rest[..at].trim_end_matches("://");
        !scheme.rsplit('/').next().unwrap_or(scheme).contains('.')
    });
    let start = address.unwrap_or(if drive { 2 } else { 0 });
    rest[start..].find(":/").map(|at| start + at).or_else(|| rest.find(":/"))
}

/// Reconstructs a subdataset name from [`subdataset_parts`] after rewriting its file path.
/// GeoPackage subdataset names use unquoted `GPKG:<path>:<table>`, unless the table has a colon; the
/// others quote the file.
pub(crate) fn format_subdataset(prefix: &str, file: &str, suffix: &str) -> String {
    let table_has_colon = suffix.get(1..).is_some_and(|table| table.contains(':'));
    if prefix == "GPKG:" && !table_has_colon { format!("{prefix}{file}{suffix}") } else { format!("{prefix}\"{file}\"{suffix}") }
}

// GDALDataTypeUnionWithValue-style inference for nodata metadata.
fn union_value(dtype: DataType, value: f64) -> DataType {
    use DataType::*;
    if dtype == F32 && value as f32 as f64 == value {
        return F32;
    }
    if !value.is_finite() {
        return if matches!(dtype, F32 | F64) { dtype } else { F64 };
    }
    let native = if value.fract() != 0. {
        if value as f32 as f64 == value { F32 } else { F64 }
    } else if value >= 0. {
        if value <= u8::MAX as f64 {
            U8
        } else if value <= u16::MAX as f64 {
            U16
        } else if value <= u32::MAX as f64 {
            U32
        } else if value < 18446744073709551616. {
            U64
        } else {
            F64
        }
    } else if value >= i8::MIN as f64 {
        I8
    } else if value >= i16::MIN as f64 {
        I16
    } else if value >= i32::MIN as f64 {
        I32
    } else if value >= i64::MIN as f64 {
        I64
    } else {
        F64
    };
    super::common_type([dtype, native])
}

/// Per-reader bounded LRU cache of warped VRT blocks (`BlockXSize x BlockYSize`).
///
/// Keeping warped blocks in a small per-reader LRU (capped at 8 MiB per reader and clamped to
/// `block_cache::max_bytes()`, with per-entry overhead and an entry-count ceiling) avoids global
/// block-cache lock contention and prevents large underlying strip reads from evicting compact
/// warped blocks before adjacent tiles reuse them. Retained bytes are reported through
/// `Reader::retained_bytes()` and flushed by `block_cache::clear()`.
const WARPED_BLOCK_CACHE_MAX_BYTES: usize = 8 << 20;
const WARPED_BLOCK_ENTRY_OVERHEAD: usize = 128;
const WARPED_BLOCK_CACHE_MAX_ENTRIES: usize = 1024;

#[derive(Default)]
struct WarpedBlockCache {
    entries: HashMap<(usize, u32), (RasterData, usize, u64)>,
    bytes: usize,
    tick: u64,
    epoch: u64,
}

impl WarpedBlockCache {
    fn limit() -> usize {
        let global = usize::try_from(crate::block_cache::max_bytes()).unwrap_or(usize::MAX);
        WARPED_BLOCK_CACHE_MAX_BYTES.min(global)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn evict_oldest(&mut self) -> bool {
        let Some((&oldest_key, _)) = self.entries.iter().min_by_key(|(_, (_, _, t))| *t) else {
            self.bytes = 0;
            return false;
        };
        if let Some((_, old_cost, _)) = self.entries.remove(&oldest_key) {
            self.bytes = self.bytes.saturating_sub(old_cost);
        }
        true
    }

    fn evict_to(&mut self, limit: usize) {
        while self.bytes > limit {
            if !self.evict_oldest() {
                break;
            }
        }
    }

    fn sync_global(&mut self) -> usize {
        let epoch = crate::block_cache::clear_epoch();
        if self.epoch != epoch {
            self.clear();
            self.epoch = epoch;
        }
        let limit = Self::limit();
        if limit == 0 {
            if !self.entries.is_empty() {
                self.clear();
            }
        } else if self.bytes > limit {
            self.evict_to(limit);
        }
        limit
    }

    fn get(&mut self, key: (usize, u32)) -> Option<&RasterData> {
        if self.sync_global() == 0 {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(&key)?;
        entry.2 = tick;
        Some(&entry.0)
    }

    fn insert(&mut self, key: (usize, u32), data: RasterData) {
        let limit = self.sync_global();
        self.insert_with_limit(key, data, limit);
    }

    fn insert_with_limit(&mut self, key: (usize, u32), data: RasterData, limit: usize) {
        if limit == 0 {
            return;
        }
        let payload = data.len().saturating_mul(data.data_type().size_bytes());
        if payload == 0 {
            return;
        }
        let cost = payload.saturating_add(WARPED_BLOCK_ENTRY_OVERHEAD);
        if cost > limit {
            return;
        }
        if let Some((_, old_cost, _)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old_cost);
        }
        self.evict_to(limit - cost);
        while self.entries.len() >= WARPED_BLOCK_CACHE_MAX_ENTRIES {
            if !self.evict_oldest() {
                break;
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.bytes += cost;
        self.entries.insert(key, (data, cost, self.tick));
    }
}

fn copy_typed_band_slices<T: Copy>(src: &[T], area: Window, window: Window, bands: &[usize], dst: &mut [T]) {
    let (left, top, right, bottom) = (
        area.x.max(window.x),
        area.y.max(window.y),
        (area.x + area.width).min(window.x + window.width),
        (area.y + area.height).min(window.y + window.height),
    );
    let len = right - left;
    let src_plane = area.width * area.height;
    let dst_plane = window.width * window.height;
    for (dst_b, &band_num) in bands.iter().enumerate() {
        let src_b = band_num - 1;
        for row in top..bottom {
            let s = src_b * src_plane + (row - area.y) * area.width + (left - area.x);
            let d = dst_b * dst_plane + (row - window.y) * window.width + (left - window.x);
            dst[d..d + len].copy_from_slice(&src[s..s + len]);
        }
    }
}

fn copy_f64_band_slices<T: crate::pixel::Pixel>(src: &[T], area: Window, window: Window, bands: &[usize], dst: &mut [f64]) {
    let (left, top, right, bottom) = (
        area.x.max(window.x),
        area.y.max(window.y),
        (area.x + area.width).min(window.x + window.width),
        (area.y + area.height).min(window.y + window.height),
    );
    let len = right - left;
    let src_plane = area.width * area.height;
    let dst_plane = window.width * window.height;
    for (dst_b, &band_num) in bands.iter().enumerate() {
        let src_b = band_num - 1;
        for row in top..bottom {
            let s = src_b * src_plane + (row - area.y) * area.width + (left - area.x);
            let d = dst_b * dst_plane + (row - window.y) * window.width + (left - window.x);
            for (out, &val) in dst[d..d + len].iter_mut().zip(&src[s..s + len]) {
                *out = val.to_f64();
            }
        }
    }
}

fn copy_warped_raster_typed(src: &RasterData, area: Window, window: Window, bands: &[usize], dst: &mut RasterData) -> Result<()> {
    macro_rules! copy_same {
        ($($v:ident),*) => {
            match (src, dst) {
                $((RasterData::$v(s), RasterData::$v(d)) => {
                    copy_typed_band_slices(s, area, window, bands, d);
                    Ok(())
                })*
                _ => Err(invalid("warped block data type mismatch")),
            }
        };
    }
    copy_same!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64)
}

fn copy_warped_raster_f64(src: &RasterData, area: Window, window: Window, bands: &[usize], dst: &mut [f64]) {
    crate::pixel::with_data!(src, s => copy_f64_band_slices(s, area, window, bands, dst));
}

#[derive(Clone)]
struct ParsedWarp {
    source: String,
    source_overview: Option<usize>,
    relative: bool,
    options: WarpOptions,
    pairs: Vec<(usize, usize)>,
    source_nodata: Vec<Option<f64>>,
    destination_nodata: Vec<Option<f64>>,
}

/// The sources a reader keeps open, the least recently used closed first.
const CACHED_SOURCES: usize = 32;

struct Reader {
    allow_unmapped: bool,
    asset_policy: Option<crate::stac::AssetReadPolicy>,
    description: std::sync::Arc<VirtualRaster>,
    mask: Option<std::sync::Arc<VirtualRaster>>,
    base: String,
    sources: HashMap<String, LazyRaster>,
    cached: HashMap<String, LazyRaster>,
    lru: std::collections::VecDeque<String>,
    /// The VRT's implicit overviews, found the first time they are asked for
    /// ([`Reader::implicit_overviews`]).
    levels: std::sync::OnceLock<Vec<(usize, usize)>>,
    /// Optional eager-only source memory budget carried from [`LazyRaster::open_with_eager_budget`],
    /// shared with nested VRTs: the eager sources `cached` holds together stay within it.
    eager_budget: Option<crate::declared::EagerBudget>,
    /// What each eager source in `cached` holds of `eager_budget`, released with the source.
    held: HashMap<String, crate::declared::EagerHold>,
    /// Bounded per-reader LRU cache of warped VRT blocks (`BlockXSize x BlockYSize`).
    warped_blocks: WarpedBlockCache,
    /// Cached parsed `<GDALWarpOptions>` so repeated warped window reads avoid re-parsing XML and
    /// WKT CRS definitions; dynamic `grid_invariant` and `kernel_version` config are refreshed per read.
    parsed_warp: Option<std::sync::Arc<ParsedWarp>>,
}

#[derive(Clone, Copy)]
struct BandWindow {
    window: Window,
    data_type: DataType,
    level: (usize, usize),
    resampled_composite: bool,
}

impl Reader {
    fn open_source(&self, path: &str) -> Result<LazyRaster> {
        match &self.eager_budget {
            Some(budget) => LazyRaster::open_with_eager_budget(path, budget),
            None => crate::open_raster_lazy(path),
        }
    }

    /// Opens a source to keep in `cached`. Under an eager budget, an eager source that does not
    /// fit in what is held of it closes the cached sources (nested VRTs among them, which hold
    /// their own eager sources) and is opened again, and the source opened holds its bytes of the
    /// budget while it is cached.
    fn open_cached_source(&mut self, path: &str) -> Result<(LazyRaster, Option<crate::declared::EagerHold>)> {
        let has_cached = !self.cached.is_empty();
        crate::declared::open_source_to_keep(path, self.eager_budget.as_ref(), has_cached, || {
            self.cached.clear();
            self.lru.clear();
            self.held.clear();
        })
    }

    /// The VRT's implicit overviews, `(width, height)` largest first: those of its first source
    /// (of the first band that has one, in document order), at the VRT's scale. A level reads
    /// each source from its own level of the same scale or from the nearest finer one
    /// ([`Reader::source_values`]), so the first source alone is opened to list them, once, for
    /// its header. Empty for a warped or pansharpened VRT, a VRT with a kernel source, whose
    /// kernel spans full-resolution pixels, or a first source that cannot be opened.
    /// The listing is fixed for this reader's lifetime ([`Reader::listed_overviews`]), including
    /// an empty listing after a failed source open; open a new reader to retry discovery after a
    /// transient failure. The exception is a first source refused while eager sources hold part
    /// of the eager budget (this reader's, or those of readers sharing it): that refusal is the
    /// error, and the listing is tried again once they make room.
    fn implicit_overviews(&self) -> Result<Vec<(usize, usize)>> {
        let description: &VirtualRaster = &self.description;
        let Ok(_depth) = ReadDepth::enter() else {
            return Ok(Vec::new());
        };
        let kernel = [Some(description), self.mask.as_deref()]
            .into_iter()
            .flatten()
            .flat_map(|d| d.root.children.iter().filter(|e| e.name == "VRTRasterBand"))
            .any(|band| band.children.iter().any(|s| s.name == "KernelFilteredSource"));
        if description.warped || description.pansharpen.is_some() || kernel {
            return Ok(Vec::new());
        }
        let Some(first) = description.layout.bands.iter().flat_map(|b| &b.sources).next() else {
            return Ok(Vec::new());
        };
        if !self.allow_unmapped && !self.sources.contains_key(&first.filename) {
            return Ok(Vec::new());
        }
        let path = resolve_reference(&self.base, &first.filename, first.relative_to_vrt);
        let opened;
        let source = match self.sources.get(&first.filename).or_else(|| self.cached.get(&path)) {
            Some(source) => source,
            // Whether an eager budget itself refuses it, rather than another bound.
            None => match crate::declared::EagerBudget::watch_refusals(|| self.open_source(&path)) {
                (Ok(source), _) => {
                    opened = source;
                    &opened
                }
                (Err(e @ Error::ResourceLimit(_)), true) if self.eager_budget.as_ref().is_some_and(|b| b.is_held()) => {
                    return Err(e);
                }
                (Err(_), _) => return Ok(Vec::new()),
            },
        };
        let (sw, sh) = (source.width() as f64, source.height() as f64);
        let rect = if first.src_rect[0].is_nan() { [0., 0., sw, sh] } else { first.src_rect };
        // The first source's pixels in a VRT pixel, along x and y.
        let (rx, ry) = (rect[2] / first.dst_rect[2], rect[3] / first.dst_rect[3]);
        if !(rx.is_finite() && ry.is_finite() && rx > 0. && ry > 0.) {
            return Ok(Vec::new());
        }
        let (w, h) = (description.layout.width, description.layout.height);
        let mut levels: Vec<(usize, usize)> = Vec::new();
        for (ow, oh) in source.overviews() {
            // The VRT's pixels in a pixel of the level.
            let (fx, fy) = (sw / ow as f64 / rx, sh / oh as f64 / ry);
            let size = (level_size(w, fx), level_size(h, fy));
            let above = levels.last().copied().unwrap_or((w, h));
            if fx > 1. && fy > 1. && size.0 <= above.0 && size.1 <= above.1 && size != above {
                levels.push(size);
            }
        }
        Ok(levels)
    }

    /// [`Reader::implicit_overviews`], listed once.
    fn listed_overviews(&self) -> Result<&[(usize, usize)]> {
        if let Some(levels) = self.levels.get() {
            return Ok(levels);
        }
        let levels = self.implicit_overviews()?;
        Ok(self.levels.get_or_init(|| levels))
    }

    /// The size of level `level` of the VRT: its own at 0, its overview `level - 1` above.
    fn level(&self, level: usize) -> Result<(usize, usize)> {
        if level == 0 {
            return Ok((self.description.layout.width, self.description.layout.height));
        }
        self.listed_overviews()?.get(level - 1).copied().ok_or_else(|| invalid("no such overview"))
    }

    fn source_key(&self, name: &str, relative: bool) -> (bool, String) {
        if self.sources.contains_key(name) { (true, name.to_string()) } else { (false, resolve_reference(&self.base, name, relative)) }
    }

    /// Whether an unopened local source may be probed on disk under this reader's
    /// remote-document provenance and any active thread-local asset read policy.
    fn allows_local_probe(&self, resolved: &str) -> bool {
        if !self.allow_unmapped
            || !matches!(crate::vfs::Location::parse(resolved), crate::vfs::Location::Local(_))
            || crate::stac::names_local_files(&self.base, resolved)
        {
            return false;
        }
        // A probe needs both policies to allow the path: the one this reader was opened under
        // (a remote document's provenance, kept after its scope ends) and the one active at this
        // call (a local VRT queried inside a remote scope). Either refusal denies the probe.
        let opened_under = self
            .asset_policy
            .as_ref()
            .is_none_or(|policy| policy.enter().is_ok_and(|_scope| crate::stac::AssetReadPolicy::nested(resolved).is_ok()));
        opened_under && crate::stac::AssetReadPolicy::nested(resolved).is_ok()
    }

    fn source(&mut self, name: &str, relative: bool) -> Result<&mut LazyRaster> {
        // Uploaded source names override references exactly; persistent readers use
        // resolved paths so relativeToVRT=0/1 cannot alias different files.
        if self.sources.contains_key(name) {
            return Ok(self.sources.get_mut(name).expect("supplied source exists"));
        }
        if !self.allow_unmapped {
            return Err(super::missing_supplied_source(name));
        }
        let path = resolve_reference(&self.base, name, relative);
        if !self.cached.contains_key(&path) {
            let (source, hold) = self.open_cached_source(&path)?;
            if self.cached.len() >= CACHED_SOURCES
                && let Some(oldest) = self.lru.pop_front()
            {
                self.cached.remove(&oldest);
                self.held.remove(&oldest);
            }
            self.cached.insert(path.clone(), source);
            if let Some(hold) = hold {
                self.held.insert(path.clone(), hold);
            }
        }
        if let Some(position) = self.lru.iter().position(|key| key == &path) {
            self.lru.remove(position);
        }
        self.lru.push_back(path.clone());
        Ok(self.cached.get_mut(&path).expect("source inserted"))
    }

    /// The values of a source in a window of a level of the VRT, of size `level` (the VRT's own
    /// size at full resolution): those of the part of the window it can reach, which comes first.
    /// At an overview, the source's `DstRect` is scaled to the level,
    /// and the source is read from its own level of the same scale, or from the nearest finer one
    /// (full resolution at worst), its `SrcRect` scaled to it: the resampling below brings a
    /// finer level to the VRT's.
    fn source_values(
        &mut self,
        src: &VrtSource,
        element: &xml::Element,
        destination: BandWindow,
        retained: usize,
        batch: &mut BatchState<'_>,
    ) -> Result<(Window, Vec<Option<f64>>)> {
        let BandWindow { window, level, .. } = destination;
        if !valid_source_rect(src.dst_rect) || (!src.src_rect[0].is_nan() && !valid_source_rect(src.src_rect)) {
            return Err(invalid("invalid source/destination rectangle"));
        }
        let full = (self.description.layout.width, self.description.layout.height);
        let dst = scaled_dst_rect(src.dst_rect, full, level);
        // GDAL's `VRTSimpleSource::GetSrcDstWindow()`: a request that misses the source's
        // destination rectangle leaves the source alone, unopened: a mosaic reads the windows
        // over its other sources when this one cannot be opened (a remote source that is down).
        if !dst_overlaps_window(dst, window) {
            return Ok((Window::new(window.x, window.y, 0, 0), Vec::new()));
        }
        let source_key = self.source_key(&src.filename, src.relative_to_vrt);
        let source = self.source(&src.filename, src.relative_to_vrt)?;
        let orig_size = (source.width(), source.height());
        let overviews = if level != full { source.overviews() } else { Vec::new() };
        let empty = || (Window::new(window.x, window.y, 0, 0), Vec::new());
        let Some(plan) = compute_source_area(src, element, full, level, dst, window, orig_size, &overviews)? else {
            return Ok(empty());
        };
        let SourceAreaPlan { source_level, area, rect } = plan;
        let src_rect = [rect[0] - area.x as f64, rect[1] - area.y as f64, rect[2], rect[3]];
        let dst_rect = [dst[0] - window.x as f64, dst[1] - window.y as f64, dst[2], dst[3]];
        let size = (window.width, window.height);
        // Plan in the request's coordinates before narrowing the destination buffer. Rebasing
        // the plan to a smaller window changes rounding at fractional source and destination edges.
        let Some(footprint) = super::src_dst_window(
            src_rect,
            dst_rect,
            (area.width, area.height),
            src.resampling == Resampling::Nearest,
            (0., 0., size.0 as f64, size.1 as f64),
            size,
        ) else {
            return Ok(empty());
        };
        let part = Window::new(window.x + footprint.out_off.0, window.y + footprint.out_off.1, footprint.out_size.0, footprint.out_size.1);
        let mut retained_total = retained.checked_add(batch.cached_bytes).ok_or_else(working_overflow)?;
        let mut out = match source_buffer(part, retained_total) {
            Ok(out) => out,
            Err(Error::ResourceLimit(_)) if batch.cached_bytes > 0 => {
                batch.clear();
                retained_total = retained;
                source_buffer(part, retained_total)?
            }
            Err(e) => return Err(e),
        };
        batch.prepare_source(&source_key, orig_size, &overviews, source);
        let kernel = element.child("Kernel");
        let mask_band = reads_source_mask(element);
        let use_mask = uses_source_mask(element);
        let owned = mask_band || kernel.is_some();
        const FLOAT_BYTES: usize = std::mem::size_of::<f64>();
        const FILTER_BYTES: usize = std::mem::size_of::<f32>();
        const MASK_BYTES: usize = std::mem::size_of::<u8>();
        const VALID_BYTES: usize = std::mem::size_of::<bool>();
        let transient = if kernel.is_some() {
            // Float64 input/output and Float32 filter input/output; an owned mask
            // conversion remains live too when filtering a mask-band source.
            2 * FLOAT_BYTES + 2 * FILTER_BYTES + usize::from(mask_band) * FLOAT_BYTES
        } else if mask_band {
            // Byte mask and its Float64 conversion.
            FLOAT_BYTES + MASK_BYTES
        } else {
            0
        };
        // Retain owned Float64 samples alongside a Byte mask and Boolean validity plane.
        let validity =
            usize::from(owned) * FLOAT_BYTES + usize::from(use_mask || (src.complex && src.nodata.is_some())) * (MASK_BYTES + VALID_BYTES);
        let options = WindowOptions { bands: crate::cog::read_bands(&[src.band], source.band_count())?, overview: source_level };
        let source_type = source.band_data_type(src.band);
        let out_bytes = std::mem::size_of_val(out.as_slice());
        let area_pixels = area.width.checked_mul(area.height);
        let batch_key = BatchKey {
            supplied: source_key.0,
            path: source_key.1.clone(),
            overview: source_level,
            area: (area.x, area.y, area.width, area.height),
            data_type: std::mem::discriminant(&source_type),
        };

        let mut owned_ds = None;
        let mut use_cached = false;
        let hit_cache = batch.cached.get(&batch_key).is_some_and(|e| e.bands.contains(&src.band));
        if hit_cache {
            let extra = area_pixels.and_then(|n| n.checked_mul(transient.max(validity)));
            if check_working_set(extra.and_then(|b| b.checked_add(out_bytes)).and_then(|b| b.checked_add(retained_total))).is_ok() {
                use_cached = true;
            } else {
                // Keep the single-band fallback available when a cached batch no longer fits
                // (for example a later band applying a kernel over the same source window).
                batch.discard(&batch_key);
            }
        } else if let Some((distinct_bands, total_uses)) = batch.planned_batch_summary(&batch_key, src.band) {
            // When multiple VRT bands read the exact same source window and overview level (for
            // example a 3-band RGB PNG or JPEG VRT written strip-by-strip), batch their bands into
            // a single multi-band `read_window` call so row-streaming sources decode every row once
            // without reopening the stream per band or overflowing a per-source strip cache.
            let ds_bytes = area_pixels.and_then(|n| n.checked_mul(distinct_bands)).and_then(|n| n.checked_mul(source_type.size_bytes()));
            let extra = area_pixels.and_then(|n| n.checked_mul(transient.max(validity)));
            let total_batch = ds_bytes
                .and_then(|b| extra.and_then(|e| b.checked_add(e)))
                .and_then(|b| b.checked_add(out_bytes))
                .and_then(|b| b.checked_add(retained_total));
            if check_working_set(total_batch).is_ok() {
                let batch_bands = batch.planned_batch_bands(&batch_key);
                match source.read_window(area, &WindowOptions { bands: batch_bands.clone(), overview: source_level }) {
                    Ok(ds) => {
                        let actual_ds_bytes =
                            ds.raster.data.len().checked_mul(ds.raster.data.data_type().size_bytes()).ok_or_else(working_overflow)?;
                        batch.insert(
                            batch_key.clone(),
                            CachedBatch { dataset: ds, bands: batch_bands, remaining: total_uses, bytes: actual_ds_bytes },
                        );
                        use_cached = true;
                    }
                    Err(err) if err.is_resource_refusal() => {
                        // Treat a resource refusal from the speculative multi-band read (for
                        // example an inner VRT whose multi-band read exceeds the working-set
                        // limit while a single band fits) as a batch miss and fall through to
                        // the existing single-band admission check and read below.
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        batch.consume_planned(&batch_key, src.band);
        if !use_cached {
            let source_sample = source_type.size_bytes() + transient.max(validity);
            let area_bytes = area_pixels.and_then(|n| n.checked_mul(source_sample));
            let single_base = area_bytes.and_then(|b| b.checked_add(out_bytes)).and_then(|b| b.checked_add(retained));
            check_working_set_or_clear_batch(single_base, batch)?;
            owned_ds = Some(source.read_window(area, &options)?);
        }

        let ctx = SourceApply { src, element, destination, plan: &plan, footprint: &footprint, dst, retained };
        let res = match &owned_ds {
            Some(ds) => {
                let ds_bytes = ds.raster.data.len().checked_mul(ds.raster.data.data_type().size_bytes()).ok_or_else(working_overflow)?;
                apply_source_dataset(source, ds, 0, Some(ds_bytes), &ctx, batch.cached_bytes, &mut out)
            }
            None => {
                let entry = batch.cached.get(&batch_key).expect("cached batch exists");
                let plane = entry.bands.iter().position(|&b| b == src.band).expect("band in cached batch");
                apply_source_dataset(source, &entry.dataset, plane, None, &ctx, batch.cached_bytes, &mut out)
            }
        };
        match res {
            Ok(()) => {
                if owned_ds.is_none() {
                    batch.release(&batch_key);
                }
                Ok((part, out))
            }
            Err(Error::ResourceLimit(_)) if batch.cached_bytes > 0 => {
                // If resampling exceeded the working-set budget only while cached batch buffers
                // were live, drop cached batches and retry through the single-band path.
                batch.clear();
                if owned_ds.is_none() {
                    let source_sample = source_type.size_bytes() + transient.max(validity);
                    let area_bytes = area_pixels.and_then(|n| n.checked_mul(source_sample));
                    check_working_set(area_bytes.and_then(|b| b.checked_add(out_bytes)).and_then(|b| b.checked_add(retained)))?;
                    owned_ds = Some(source.read_window(area, &options)?);
                }
                let ds = owned_ds.as_ref().expect("single-band dataset exists");
                let ds_bytes = ds.raster.data.len().checked_mul(ds.raster.data.data_type().size_bytes()).ok_or_else(working_overflow)?;
                apply_source_dataset(source, ds, 0, Some(ds_bytes), &ctx, 0, &mut out)?;
                Ok((part, out))
            }
            Err(e) => {
                if owned_ds.is_none() {
                    batch.release(&batch_key);
                }
                Err(e)
            }
        }
    }

    // GDAL evaluates warped VRT blocks, even for a subwindow. Keeping those block
    // bounds preserves the approximation endpoints and resampling scale.
    fn warped_blocks(&mut self, window: Window, bands: &[usize]) -> Result<RasterData> {
        let block = |name: &str, default: usize| {
            self.description.root.child(name).and_then(|e| e.text.trim().parse::<usize>().ok()).filter(|v| *v > 0).unwrap_or(default)
        };
        let (bw, bh) = (block("BlockXSize", 512), block("BlockYSize", 128));
        let (width, height) = (self.description.layout.width, self.description.layout.height);
        if !window.fits(width, height) {
            return Err(invalid("warped window is outside the raster"));
        }
        // GDAL evaluates the whole declared block for a small window too.
        // Bound its f64 sample buffers rather than allocating an untrusted area.
        let samples = bw.min(width).checked_mul(bh.min(height)).and_then(|n| n.checked_mul(self.description.layout.bands.len()));
        if samples.is_none_or(|n| n > 8 * 1024 * 1024) {
            return Err(unsupported("warped VRT blocks larger than 8 million samples"));
        }
        let parsed = match &self.parsed_warp {
            Some(cached) => std::sync::Arc::clone(cached),
            None => {
                let p = std::sync::Arc::new(self.parse_warp()?);
                self.parsed_warp = Some(std::sync::Arc::clone(&p));
                p
            }
        };
        let grid_invariant = crate::ops::warp::grid_invariant_configured();
        let kernel_version = crate::ops::warp::KernelVersion::configured();
        let warp_mode_key = usize::from(grid_invariant) | ((kernel_version as usize) << 1);
        let gt = self.description.layout.geo_transform.ok_or_else(|| invalid("missing warped geotransform"))?;
        let data_type = super::common_type(bands.iter().map(|&b| self.description.layout.bands[b - 1].data_type));
        // GDAL kernel CPLTestBool treats PARTIAL as true for output collision
        // avoidance, independently of PARTIAL's per-band source-validity masks.
        let unified_sink = self
            .description
            .root
            .child("GDALWarpOptions")
            .and_then(|w| w.children.iter().find(|o| o.name == "Option" && o.attr("name") == Some("UNIFIED_SRC_NODATA")))
            .is_some_and(|o| matches!(o.text.trim().to_ascii_uppercase().as_str(), "YES" | "PARTIAL"));
        // RPC transformers otherwise open their DEM independently of the VRT source reader.
        // Pass only the caller-supplied DEM to a prepared transformer, without file I/O.
        let supplied_rpc = if !self.allow_unmapped {
            if let Some(name) = parsed.options.rpc_options.dem.clone() {
                let dem = self.source(&name, false)?.read()?;
                let rpc = parsed.options.rpc.as_ref().ok_or_else(|| invalid("DEM requires an RPC transformer"))?;
                Some(std::sync::Arc::new(crate::ops::rpc::RpcTransformer::with_dem_dataset(rpc, &parsed.options.rpc_options, &dem)?))
            } else {
                None
            }
        } else {
            None
        };
        let declared = parsed.options.output_type;
        let mut inferred = super::common_type(self.description.layout.bands.iter().map(|b| b.data_type));
        let count = self.description.layout.bands.len();
        let blocks_across = width.div_ceil(bw);
        {
            let source = self.source(&parsed.source, parsed.relative)?;
            inferred = super::common_type([inferred, source.header().raster.data_type]);
        }
        for value in parsed.source_nodata.iter().chain(&parsed.destination_nodata).flatten() {
            inferred = union_value(inferred, *value);
        }
        let working = declared.unwrap_or(inferred);
        let mut selection = vec![0; count];
        let mut nodata = vec![None; count];
        let mut destination_nodata = vec![None; count];
        let source_bands = self.source(&parsed.source, parsed.relative)?.band_count();
        for (index, (src, dst)) in parsed.pairs.iter().copied().enumerate() {
            if src == 0 || src > source_bands {
                return Err(invalid("invalid warped source band"));
            }
            selection[dst - 1] = src;
            nodata[dst - 1] = parsed.source_nodata[index];
            destination_nodata[dst - 1] = parsed.destination_nodata[index];
        }
        if selection.contains(&0) {
            return Err(invalid("unmapped warped band"));
        }
        let mut miss_options: Option<WarpOptions> = None;
        let direct_typed = data_type == working;
        let mut typed_output = direct_typed.then(|| RasterData::new_filled(data_type, window.width * window.height * bands.len(), 0.0));
        let mut f64_output = (!direct_typed).then(|| vec![0.; window.width * window.height * bands.len()]);
        for y in (window.y / bh * bh..window.y + window.height).step_by(bh) {
            for x in (window.x / bw * bw..window.x + window.width).step_by(bw) {
                let area = Window::new(x, y, bw.min(width - x), bh.min(height - y));
                let block_id = (y / bh).checked_mul(blocks_across).and_then(|v| v.checked_add(x / bw)).and_then(|v| u32::try_from(v).ok());
                if let Some(id) = block_id
                    && let Some(cached) = self.warped_blocks.get((warp_mode_key, id))
                {
                    if let Some(out) = typed_output.as_mut() {
                        copy_warped_raster_typed(cached, area, window, bands, out)?;
                    } else if let Some(out) = f64_output.as_mut() {
                        copy_warped_raster_f64(cached, area, window, bands, out);
                    }
                    continue;
                }
                let options = miss_options.get_or_insert_with(|| {
                    let mut opts = parsed.options.clone();
                    opts.grid_invariant = grid_invariant;
                    opts.kernel_version = kernel_version;
                    opts.output_type = Some(working);
                    opts.src_nodata = Nodata::PerBand(nodata.iter().map(|v| v.map(|v| crate::ops::convert_value(v, working))).collect());
                    // GDAL compares a working result with the raw double destination sentinel.
                    // Only the fill value is converted to the working type by the warp plan.
                    opts.dst_nodata = Nodata::PerBand(destination_nodata.clone());
                    opts
                });
                options.dst_transform = Some([
                    gt[0] + x as f64 * gt[1] + y as f64 * gt[2],
                    gt[1],
                    gt[2],
                    gt[3] + x as f64 * gt[4] + y as f64 * gt[5],
                    gt[4],
                    gt[5],
                ]);
                options.size = Some((area.width, area.height));
                let source = self.source(&parsed.source, parsed.relative)?;
                let result = crate::ops::warp::warp_lazy_bands_working(
                    source,
                    &selection,
                    options,
                    Some(working),
                    unified_sink,
                    parsed.source_overview,
                    supplied_rpc.clone(),
                )?;
                if let Some(out) = typed_output.as_mut() {
                    copy_warped_raster_typed(&result.raster.data, area, window, bands, out)?;
                } else if let Some(out) = f64_output.as_mut() {
                    copy_warped_raster_f64(&result.raster.data, area, window, bands, out);
                }
                if let Some(id) = block_id {
                    self.warped_blocks.insert((warp_mode_key, id), result.raster.data);
                }
            }
        }
        if let Some(out) = typed_output {
            Ok(out)
        } else {
            let output = f64_output.expect("f64 output allocated when data_type != working");
            Ok(RasterData::from_f64_vec(data_type, output.into_iter().map(|v| crate::ops::warp_round(v, data_type)).collect()))
        }
    }

    fn parse_warp(&self) -> Result<ParsedWarp> {
        let window = Window::full(self.description.layout.width, self.description.layout.height);
        let warp = self.description.root.child("GDALWarpOptions").ok_or_else(|| invalid("missing GDALWarpOptions"))?;
        let source = warp.child("SourceDataset").ok_or_else(|| invalid("missing SourceDataset"))?;
        let source_overview = warp
            .child("OpenOptions")
            .and_then(|options| options.children.iter().find(|option| option.name == "OOI" && option.attr("key") == Some("OVERVIEW_LEVEL")))
            .map(|option| {
                let words = option.text.split_whitespace().collect::<Vec<_>>();
                if words.len() > 2 || words.get(1).is_some_and(|suffix| !suffix.eq_ignore_ascii_case("only")) {
                    return Err(invalid("invalid source OVERVIEW_LEVEL"));
                }
                words
                    .first()
                    .ok_or_else(|| invalid("empty source OVERVIEW_LEVEL"))?
                    .parse::<usize>()
                    .map_err(|_| invalid("invalid source OVERVIEW_LEVEL"))
            })
            .transpose()?;
        let gt = self.description.layout.geo_transform.ok_or_else(|| invalid("warped VRT has no GeoTransform"))?;
        let srs = self.description.layout.srs.clone();
        let mut options = WarpOptions {
            dst_srs: srs,
            dst_transform: Some([
                gt[0] + window.x as f64 * gt[1] + window.y as f64 * gt[2],
                gt[1],
                gt[2],
                gt[3] + window.x as f64 * gt[4] + window.y as f64 * gt[5],
                gt[4],
                gt[5],
            ]),
            size: Some((window.width, window.height)),
            error_threshold: 0.,
            resampling: warp.child("ResampleAlg").map(|e| resampling(&e.text)).transpose()?.unwrap_or(Resampling::Nearest),
            output_type: warp
                .child("WorkingDataType")
                .filter(|e| !e.text.trim().eq_ignore_ascii_case("Unknown"))
                .map(|e| crate::ops::parse_data_type(e.text.trim()))
                .transpose()?,
            unified_src_nodata: None,
            src_nodata: Nodata::None,
            dst_nodata: Nodata::None,
            src_alpha: crate::ops::warp::AlphaBand::None,
            dst_alpha: crate::ops::warp::AlphaBand::None,
            ..Default::default()
        };
        if let Some(v) = descendant(warp, "MaxError") {
            options.error_threshold = super::parse_number(&v.text)?;
        }
        if let Some(v) = descendant(warp, "SourceSRS").filter(|v| !v.text.trim().is_empty()) {
            options.src_srs = Some(crate::crs::SpatialRef::parse_literal(v.text.trim())?);
        }
        if let Some(geo) = descendant(warp, "SrcGeoTransform") {
            let values = geo.text.split(',').map(super::parse_number).collect::<Result<Vec<_>>>()?;
            options.src_transform = Some(values.try_into().map_err(|_| invalid("SrcGeoTransform requires six numbers"))?);
        }
        if let Some(gcp) = descendant(warp, "GCPTransformer").or_else(|| descendant(warp, "TPSTransformer")) {
            if gcp.child("Reversed").is_some_and(|v| v.text.trim() != "0") {
                return Err(unsupported("reversed GCP transformer"));
            }
            let points = gcp.child("GCPList").ok_or_else(|| invalid("missing GCPList"))?;
            options.gcps = points
                .children
                .iter()
                .filter(|e| e.name == "GCP")
                .map(|g| {
                    let number = |name: &str| g.attr(name).ok_or_else(|| invalid("missing GCP coordinate")).and_then(super::parse_number);
                    Ok(crate::Gcp {
                        pixel: number("Pixel")?,
                        line: number("Line")?,
                        x: number("X")?,
                        y: number("Y")?,
                        z: g.attr("Z").map(super::parse_number).transpose()?.unwrap_or(0.),
                        ..Default::default()
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            options.gcp_method =
                if gcp.name == "TPSTransformer" { crate::ops::gcp::GcpMethod::Tps } else { crate::ops::gcp::GcpMethod::Polynomial };
            options.order = gcp
                .child("Order")
                .map(|e| e.text.trim().parse::<u32>().map_err(|_| invalid("invalid GCP order")))
                .transpose()?
                .unwrap_or(0);
            if options.src_srs.is_none() {
                options.src_srs = options.dst_srs.clone();
            }
        }
        if let Some(h) = descendant(warp, "Homography") {
            let values = h.text.split(',').map(super::parse_number).collect::<Result<Vec<_>>>()?;
            options.homography = Some(values.try_into().map_err(|_| invalid("homography requires nine coefficients"))?);
            if options.src_srs.is_none() {
                options.src_srs = options.dst_srs.clone();
            }
        }
        if let Some(rpc) = descendant(warp, "RPCTransformer") {
            let metadata = rpc.child("Metadata").ok_or_else(|| invalid("missing RPC metadata"))?;
            let items = metadata.children.iter().filter_map(|e| e.attr("key").map(|k| (k.to_string(), e.text.clone()))).collect::<Vec<_>>();
            options.rpc = Some(crate::ops::rpc::Rpc::from_metadata(&items)?);
            let mut rpc_options = Vec::new();
            for (xml, key) in [
                ("HeightOffset", "RPC_HEIGHT"),
                ("HeightScale", "RPC_HEIGHT_SCALE"),
                ("PixErrThreshold", "RPC_PIXEL_ERROR_THRESHOLD"),
                ("DEMPath", "RPC_DEM"),
                ("DEMInterpolation", "RPC_DEMINTERPOLATION"),
                ("DEMMissingValue", "RPC_DEM_MISSING_VALUE"),
                ("DEMApplyVDatumShift", "RPC_DEM_APPLY_VDATUM_SHIFT"),
                ("DEMSRS", "RPC_DEM_SRS"),
            ] {
                if let Some(v) = rpc.child(xml) {
                    rpc_options.push((key.to_string(), v.text.trim().to_string()));
                }
            }
            options.rpc_options = crate::ops::rpc::RpcOptions::from_options(&rpc_options)?;
        }
        if let Some(memory) = warp.child("WarpMemoryLimit") {
            options.memory_limit = super::parse_number(&memory.text)?;
        }
        for option in warp.children.iter().filter(|e| e.name == "Option") {
            match option.attr("name") {
                Some("UNIFIED_SRC_NODATA") => {
                    options.unified_src_nodata = match option.text.trim().to_ascii_uppercase().as_str() {
                        "YES" => Some(true),
                        "NO" => Some(false),
                        "PARTIAL" => None,
                        _ => return Err(invalid("unsupported UNIFIED_SRC_NODATA value")),
                    };
                }
                Some("SOURCE_EXTRA") => {
                    options.source_extra = Some(option.text.trim().parse().map_err(|_| invalid("invalid SOURCE_EXTRA"))?)
                }
                Some("SAMPLE_STEPS") => options.sample_steps_all = option.text.trim() == "ALL",
                Some("SKIP_NOSOURCE") => options.rpc_output_window = option.text.trim() == "NO",
                _ => {}
            }
        }
        let mapping = warp.child("BandList").ok_or_else(|| invalid("missing BandList"))?;
        let mut pairs = Vec::new();
        let mut source_nodata = Vec::new();
        let mut destination_nodata = Vec::new();
        for b in &mapping.children {
            let src = b.attr("src").and_then(|v| v.parse::<usize>().ok()).ok_or_else(|| invalid("invalid source band mapping"))?;
            let dst = b.attr("dst").and_then(|v| v.parse::<usize>().ok()).ok_or_else(|| invalid("invalid destination band mapping"))?;
            if dst == 0 || dst > self.description.layout.bands.len() {
                return Err(invalid("invalid destination band mapping"));
            }
            pairs.push((src, dst));
            destination_nodata.push(
                b.child("DstNoDataReal")
                    .map(|e| super::parse_number(&e.text))
                    .transpose()?
                    .or(self.description.layout.bands[dst - 1].nodata),
            );
            source_nodata.push(b.child("SrcNoDataReal").map(|e| super::parse_number(&e.text)).transpose()?);
        }
        if let Some(nd) = self.description.layout.bands[0].nodata {
            options.dst_nodata = Nodata::Values(vec![nd]);
        }
        Ok(ParsedWarp {
            source: source.text.clone(),
            source_overview,
            relative: super::relative_reference_flag(source.attr("relativeToVRT"), false),
            options,
            pairs,
            source_nodata,
            destination_nodata,
        })
    }

    fn collect_input_paths(&self, include_sidecars: bool) -> Result<Vec<String>> {
        let _inventory = SourceInventoryScope::enter();
        let _depth = ReadDepth::enter()?;
        fn references<'a>(element: &'a xml::Element, raw: bool, out: &mut Vec<(&'a str, bool)>) {
            let raw = if element.name == "VRTRasterBand" { element.attr("subClass") == Some("VRTRawRasterBand") } else { raw };
            if matches!(element.name.as_str(), "SourceFilename" | "SourceDataset") {
                out.push((element.text.as_str(), super::relative_reference_flag(element.attr("relativeToVRT"), raw)));
            }
            for child in &element.children {
                references(child, raw, out);
            }
        }
        let mut refs = Vec::new();
        references(&self.description.root, false, &mut refs);
        refs.sort_unstable();
        refs.dedup();
        let mut paths = Vec::new();
        let mut resolved = std::collections::HashSet::new();
        for (name, relative) in refs {
            if let Some(source) = self.sources.get(name) {
                // Supplied names can alias unrelated files: ask the actual reader.
                paths.extend(if include_sidecars { source.input_paths()? } else { source.primary_input_paths()? });
            } else {
                if !self.allow_unmapped {
                    return Err(super::missing_supplied_source(name));
                }
                let path = resolve_reference(&self.base, name, relative);
                if resolved.insert(path.clone()) {
                    paths.extend(if include_sidecars { source_input_paths(&path)? } else { source_primary_input_paths(&path)? });
                }
            }
        }
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }
}

impl WindowSource for Reader {
    fn retained_bytes(&self) -> usize {
        self.sources_retained().saturating_add(self.warped_blocks.bytes)
    }

    fn release_retained(&mut self) {
        self.warped_blocks.clear();
        self.release_sources_retained();
    }

    fn geotransform_present(&self) -> Option<bool> {
        Some(self.description.layout.geo_transform.is_some())
    }

    fn band_data_type(&self, band: usize) -> Option<DataType> {
        band.checked_sub(1).and_then(|i| self.description.layout.bands.get(i)).map(|b| b.data_type)
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        self.collect_input_paths(true)
    }
    fn primary_input_paths(&self) -> Result<Vec<String>> {
        self.collect_input_paths(false)
    }
    /// The VRT's implicit overviews ([`Reader::implicit_overviews`]). Empty, without being kept,
    /// while its first source is refused because eager sources hold the eager budget: this
    /// listing cannot report the refusal (a level's size does), and cannot close this reader's
    /// cached sources to make room, so it is listed once a later read has made room.
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.listed_overviews().map(<[_]>::to_vec).unwrap_or_default()
    }
    fn block_size(&self) -> Option<(usize, usize)> {
        Some(if self.description.warped { (512, 128) } else { (128, 128) })
    }
    /// A merged window reaches each source as a window read, so every source must keep its own
    /// chunks within its read limit; one that fails to open cannot be checked and does not
    /// merge. Sources open through the same cache reads use, as [`Reader::row_alignment`] opens
    /// them, so the check costs nothing the reads would not open.
    fn native_blocks_within_read_limit(&mut self) -> bool {
        let sources: Vec<(String, bool)> = self
            .description
            .layout
            .bands
            .iter()
            .flat_map(|band| band.sources.iter().map(|source| (source.filename.clone(), source.relative_to_vrt)))
            .collect();
        sources.iter().all(|(name, relative)| self.source(name, *relative).is_ok_and(|source| source.native_blocks_within_read_limit()))
    }
    fn has_mask(&self) -> bool {
        self.description.root.child("MaskBand").is_some()
    }
    /// The VRT's own `<Metadata>` items describe the whole image, as GDAL reports them.
    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }
    /// A window reads the parts of the sources that overlap it, the values a whole read gives
    /// them, when each source reads by window itself and is copied or picked by nearest
    /// neighbour. A resampled source's window is padded by a fixed margin, which a downsampling
    /// kernel can reach past; a source read whole is decoded again for every window once more
    /// sources are read than the reader keeps open. A source supplied or already opened is
    /// judged by how it reads ([`LazyRaster::reads_by_window`], recursively for a VRT), an
    /// unopened local PNG by its 29-byte IHDR interlace byte (so Adam7 interlaced PNGs return
    /// `false`), an unopened local JPEG by its headers (so 4-component CMYK/YCCK, 12-bit,
    /// fractional-sampling, lossless, arithmetic-coded or unverified JPEGs return `false`),
    /// other unopened sources by their format, and a VRT file not at all. A GeoTIFF
    /// that turns out to be read whole (not in place) is then read correctly, only decoded again
    /// for each window once evicted. Warped and pansharpened VRTs are not described here.
    fn reads_by_window(&self) -> bool {
        let description = &self.description;
        if description.warped || description.pansharpen.is_some() {
            return false;
        }
        description.layout.bands.iter().flat_map(|b| &b.sources).all(|s| {
            let resolved = resolve_reference(&self.base, &s.filename, s.relative_to_vrt);
            let opened = self.sources.get(&s.filename).or_else(|| self.cached.get(&resolved));
            let windowed = match opened {
                Some(source) => source.reads_by_window(),
                None => match crate::formats::RasterDriver::for_extension(&s.filename) {
                    Some(crate::formats::RasterDriver::PNG) => {
                        self.allows_local_probe(&resolved) && crate::drivers::png::local_png_is_non_interlaced(&resolved)
                    }
                    Some(crate::formats::RasterDriver::JPEG) => {
                        self.allows_local_probe(&resolved) && crate::drivers::jpeg::local_jpeg_is_window_readable(&resolved)
                    }
                    Some(d) => d.reads_by_window() && d != crate::formats::RasterDriver::VRT,
                    None => false,
                },
            };
            let copied = !s.src_rect[0].is_nan() && s.src_rect[2] == s.dst_rect[2] && s.src_rect[3] == s.dst_rect[3];
            windowed && (copied || s.resampling == Resampling::Nearest)
        })
    }
    /// The least common multiple of the sources' block heights, when every source is copied
    /// row for row with its blocks starting on the VRT's rows of that multiple (as a mosaic of
    /// tiled GeoTIFFs placed on their tiles is): strips of such rows read each block once.
    /// Otherwise the VRT's own block height.
    fn row_alignment(&mut self) -> Option<usize> {
        let own = self.block_size().map(|(_, h)| h);
        if !self.reads_by_window() {
            return own;
        }
        let sources: Vec<VrtSource> = self.description.layout.bands.iter().flat_map(|b| b.sources.iter().cloned()).collect();
        let mut rows = 1usize;
        let mut blocks = Vec::new();
        for s in &sources {
            let whole = |v: f64| v.fract() == 0.0;
            if s.src_rect[3] != s.dst_rect[3] || !whole(s.src_rect[1]) || !whole(s.dst_rect[1]) {
                return own;
            }
            let Some((_, h)) = self.source(&s.filename, s.relative_to_vrt).ok().and_then(|r| r.block_size()) else {
                return own;
            };
            rows = rows / gcd(rows, h) * h;
            if rows > 4096 {
                return own;
            }
            blocks.push((s.dst_rect[1] - s.src_rect[1], h));
        }
        // Each source's blocks start on VRT rows of a multiple of their height, so strips of a
        // multiple of every height start on blocks of every source.
        let aligned = blocks.iter().all(|&(shift, h)| shift.rem_euclid(h as f64) == 0.0);
        if aligned && rows > 1 { Some(rows) } else { own }
    }
    fn read_mask(&mut self, level: usize, window: Window) -> Result<Option<Vec<u8>>> {
        let _depth = ReadDepth::enter()?;
        let Some(mask) = self.mask.clone() else {
            return Ok(None);
        };
        let size = self.level(level)?;
        self.read_description(&mask, window, &[1], size, false)
            .map(|v| Some(v.to_f64_vec().into_iter().map(|v| if v == 0. { 0 } else { 255 }).collect()))
    }

    fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        let _depth = ReadDepth::enter()?;
        if self.description.warped {
            return self.warped_blocks(window, bands);
        }
        let description = self.description.clone();
        let size = self.level(level)?;
        self.read_description(&description, window, bands, size, false)
    }

    fn read_for_resampling(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        if self.description.warped {
            return self.read(level, window, bands);
        }
        let _depth = ReadDepth::enter()?;
        let description = self.description.clone();
        let size = self.level(level)?;
        self.read_description(&description, window, bands, size, true)
    }

    fn read_resampled(&mut self, options: &ResampledReadOptions) -> Result<Option<RasterData>> {
        self.read_resampled_as(options, None)
    }

    fn read_resampled_as(&mut self, options: &ResampledReadOptions, buffer_type: Option<DataType>) -> Result<Option<RasterData>> {
        let (Some(request), &[band]) = (options.window, options.bands.as_slice()) else { return Ok(None) };
        let description = self.description.clone();
        if description.warped || options.resampling == Resampling::Nearest {
            return Ok(None);
        }
        let element = description.root.children.iter().filter(|e| e.name == "VRTRasterBand").nth(band - 1).unwrap();
        if element.attr("subClass").is_some() {
            return Ok(None);
        }
        let _depth = ReadDepth::enter()?;
        self.read_resampled_band(&description.layout.bands[band - 1], element, request, options, buffer_type)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_WORKING_SET_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Check a known VRT working set before its next buffer is allocated (GDAL 3.13.3 reference).
fn check_working_set(bytes: Option<usize>) -> Result<()> {
    #[cfg(test)]
    if let Some(limit) = TEST_WORKING_SET_LIMIT.with(std::cell::Cell::get) {
        let Some(b) = bytes else {
            return Err(working_overflow());
        };
        if b > limit {
            return Err(Error::ResourceLimit(format!("{WORKING_SET_REFUSAL}: {b} bytes exceeds test limit {limit}")));
        }
        return Ok(());
    }
    fallible::check_usable(bytes, || WORKING_SET_REFUSAL.into()).map(|_| ()).map_err(Error::ResourceLimit)
}

/// The start of the message of a read refused for its working set ([`check_working_set`]).
const WORKING_SET_REFUSAL: &str = "a VRT working set is too large to allocate";

/// Check `base_bytes` together with any cached batch buffers; if the cached batches alone push the
/// working set over the limit, discard them and recheck `base_bytes` alone so reads that fit
/// without batching still succeed.
fn check_working_set_or_clear_batch(base_bytes: Option<usize>, batch: &mut BatchState<'_>) -> Result<()> {
    let with_batch = base_bytes.and_then(|b| b.checked_add(batch.cached_bytes));
    match check_working_set(with_batch) {
        Ok(()) => Ok(()),
        Err(Error::ResourceLimit(_)) if batch.cached_bytes > 0 => {
            batch.clear();
            check_working_set(base_bytes)
        }
        Err(e) => Err(e),
    }
}

/// Bytes retained outside `SourceRead::values` while `SourceRead::read_with_retained` runs.
///
/// `check_resampling_bytes` adds `s.values.byte_len()` itself, so:
/// - Single-band reads (`owned_ds_bytes = Some(ds_bytes)`) charge `retained + cached_batch_bytes`
///   when borrowing directly from `ds`, or add `ds_bytes` when `data` holds an owned transformed
///   plane.
/// - Batched reads (`owned_ds_bytes = None`, covering both batch creation and cache hits) already
///   include every batch plane in `cached_batch_bytes`; when borrowing a plane directly from the
///   batch (`has_owned_data = false`), subtract `borrowed_plane_bytes` so each live plane is
///   counted exactly once.
fn retained_bytes_for_source_read(
    retained: usize,
    cached_batch_bytes: usize,
    owned_ds_bytes: Option<usize>,
    has_owned_data: bool,
    borrowed_plane_bytes: usize,
) -> Result<usize> {
    let retained_with_batch = retained.checked_add(cached_batch_bytes).ok_or_else(working_overflow)?;
    match owned_ds_bytes {
        Some(ds_bytes) => {
            if has_owned_data {
                retained_with_batch.checked_add(ds_bytes).ok_or_else(working_overflow)
            } else {
                Ok(retained_with_batch)
            }
        }
        None => {
            if has_owned_data {
                Ok(retained_with_batch)
            } else {
                // The borrowed plane is one of the batch's planes, already in `cached_batch_bytes`:
                // an underflow is a bookkeeping bug, not a resource limit.
                debug_assert!(borrowed_plane_bytes <= retained_with_batch, "borrowed VRT batch plane is not in the batch's bytes");
                retained_with_batch.checked_sub(borrowed_plane_bytes).ok_or_else(|| {
                    Error::InvalidData("VRT batch accounting: a borrowed plane is larger than the retained batch bytes".into())
                })
            }
        }
    }
}

struct SourceApply<'a> {
    src: &'a VrtSource,
    element: &'a xml::Element,
    destination: BandWindow,
    plan: &'a SourceAreaPlan,
    footprint: &'a super::Window,
    dst: [f64; 4],
    retained: usize,
}

fn apply_source_dataset(
    source: &mut LazyRaster,
    ds: &crate::RasterDataset,
    plane: usize,
    owned_ds_bytes: Option<usize>,
    ctx: &SourceApply<'_>,
    cached_batch_bytes: usize,
    out: &mut [Option<f64>],
) -> Result<()> {
    let BandWindow { window, data_type: output_type, resampled_composite, .. } = ctx.destination;
    let SourceAreaPlan { source_level, rect, area } = *ctx.plan;
    let src = ctx.src;
    let element = ctx.element;
    let kernel = element.child("Kernel");
    let mask_band = reads_source_mask(element);
    let use_mask = uses_source_mask(element);
    let masked_complex = resampled_composite && src.complex && use_mask;
    let ds_nodata = ds.band_nodata(plane + 1);
    let band_view = BandView::of(&ds.raster, plane);
    let mut data = if mask_band {
        let mask = source.read_mask(area, source_level)?.unwrap_or_else(|| {
            (0..area.width * area.height)
                .map(|i| if ds_nodata.is_some_and(|nd| crate::ops::is_nodata(band_view.get(i), nd)) { 0u8 } else { 255u8 })
                .collect()
        });
        Some(RasterData::F64(mask.into_iter().map(f64::from).collect()))
    } else {
        None
    };
    if let Some(kernel) = kernel {
        let input_f64 = match &data {
            Some(d) => d.to_f64_vec(),
            None => (0..area.width * area.height).map(|i| band_view.get(i)).collect(),
        };
        data = Some(RasterData::F64(filter(
            &input_f64,
            area.width,
            area.height,
            kernel,
            src.nodata.or(ds_nodata),
            element.child("Function"),
        )?));
    }
    let values = match &data {
        Some(RasterData::F64(v)) => BandView::F64(v),
        _ => band_view,
    };
    let nodata = src.nodata.filter(|_| src.complex);
    let nodata = if masked_complex && !source.has_mask() { ds_nodata.or(nodata) } else { nodata };
    let mut valid = nodata.map(|nd| values.valid(nd));
    let mask = if masked_complex && nodata.is_none() {
        Some(source.read_band_mask(src.band, area, source_level)?)
    } else if use_mask && !masked_complex {
        source.read_mask(area, source_level)?
    } else {
        None
    };
    if let Some(mask) = mask {
        let v = valid.get_or_insert_with(|| vec![true; area.width * area.height]);
        for (valid, mask) in v.iter_mut().zip(mask) {
            *valid &= mask != 0;
        }
    }
    let req = super::SourceRead {
        values,
        valid: valid.as_deref(),
        width: area.width,
        height: area.height,
        row0: 0,
        col0: 0,
        stride: area.width,
        src_type: if kernel.is_some() || mask_band { DataType::F64 } else { ds.raster.data_type },
        src_rect: [rect[0] - area.x as f64, rect[1] - area.y as f64, rect[2], rect[3]],
        dst_rect: [ctx.dst[0] - window.x as f64, ctx.dst[1] - window.y as f64, ctx.dst[2], ctx.dst[3]],
        resampling: src.resampling,
        working_float: src.complex,
        invalid_value: None,
        within_rects: true,
    };
    let retained_for_read =
        retained_bytes_for_source_read(ctx.retained, cached_batch_bytes, owned_ds_bytes, data.is_some(), band_view.byte_len())?;
    req.read_footprint(ctx.footprint, out, retained_for_read, |v| Some(source_transform(src, v, ds.raster.data_type, output_type)))
}

fn working_overflow() -> Error {
    Error::ResourceLimit(WORKING_SET_REFUSAL.into())
}

fn retained_buffers(values: &Vec<f64>, out: &Vec<f64>, inputs: &[Vec<f64>]) -> Result<usize> {
    std::iter::once(values.capacity())
        .chain(std::iter::once(out.capacity()))
        .chain(inputs.iter().map(Vec::capacity))
        .try_fold(0usize, |sum, n| n.checked_mul(std::mem::size_of::<f64>()).and_then(|n| sum.checked_add(n)))
        .ok_or_else(working_overflow)
}

fn source_buffer(window: Window, retained: usize) -> Result<Vec<Option<f64>>> {
    let n = fallible::len(&[window.width, window.height], "a VRT source window")?;
    let bytes =
        n.checked_mul(std::mem::size_of::<Option<f64>>()).filter(|&n| n <= isize::MAX as usize).and_then(|n| n.checked_add(retained));
    check_working_set(bytes)?;
    Ok(fallible::filled_now(n, None, "a VRT source window")?)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct BatchKey {
    supplied: bool,
    path: String,
    overview: Option<usize>,
    area: (usize, usize, usize, usize),
    data_type: std::mem::Discriminant<DataType>,
}

struct CachedBatch {
    dataset: crate::RasterDataset,
    bands: Vec<usize>,
    remaining: usize,
    bytes: usize,
}

struct BatchGroup {
    /// Remaining source band numbers in read order (one entry per remaining element use).
    remaining_bands: std::collections::VecDeque<usize>,
    /// Remaining use count per distinct source band, keeping admission checks O(1).
    remaining_counts: HashMap<usize, usize>,
}

struct BatchSibling<'a> {
    src: &'a VrtSource,
    element: &'a xml::Element,
    dst: [f64; 4],
}

/// Per-`read_description` state that batches repeated requests for different bands of the same
/// source window into a single multi-band `read_window` call.
struct BatchState<'a> {
    full: (usize, usize),
    level: (usize, usize),
    window: Window,
    /// Overlapping source elements per source key, awaiting one-time per-source area planning.
    siblings: HashMap<(bool, String), Vec<BatchSibling<'a>>>,
    /// Precomputed multi-use groups for sources already opened during this window read.
    groups: HashMap<BatchKey, BatchGroup>,
    cached: HashMap<BatchKey, CachedBatch>,
    cached_bytes: usize,
}

impl<'a> BatchState<'a> {
    fn new(
        reader: &Reader,
        description: &'a VirtualRaster,
        bands: &[usize],
        elements: &[&'a xml::Element],
        window: Window,
        level: (usize, usize),
    ) -> Self {
        let full = (description.layout.width, description.layout.height);
        let mut siblings: HashMap<(bool, String), Vec<BatchSibling<'a>>> = HashMap::new();
        for &b in bands {
            let layout = &description.layout.bands[b - 1];
            let element = elements[b - 1];
            for (src, xml) in layout.sources.iter().zip(element.children.iter().filter(|e| is_source_element(e))) {
                if !valid_source_rect(src.dst_rect) || (!src.src_rect[0].is_nan() && !valid_source_rect(src.src_rect)) {
                    continue;
                }
                let dst = scaled_dst_rect(src.dst_rect, full, level);
                if !dst_overlaps_window(dst, window) {
                    continue;
                }
                let key = reader.source_key(&src.filename, src.relative_to_vrt);
                siblings.entry(key).or_default().push(BatchSibling { src, element: xml, dst });
            }
        }
        Self { full, level, window, siblings, groups: HashMap::new(), cached: HashMap::new(), cached_bytes: 0 }
    }

    /// Precomputes `(source_area, overview_level)` groups for `source_key` at most once per
    /// window read so cache misses never rescan sibling rectangles.
    fn prepare_source(
        &mut self,
        source_key: &(bool, String),
        orig_size: (usize, usize),
        overviews: &[(usize, usize)],
        source: &LazyRaster,
    ) {
        let Some(siblings) = self.siblings.remove(source_key) else {
            return;
        };
        if siblings.len() < 2 {
            return;
        }
        let band_count = source.band_count();
        let mut planned: HashMap<BatchKey, std::collections::VecDeque<usize>> = HashMap::new();
        for BatchSibling { src: sib_src, element: sib_xml, dst: sib_dst } in siblings {
            if sib_src.band < 1 || sib_src.band > band_count {
                continue;
            }
            let Ok(Some(sib_plan)) =
                compute_source_area(sib_src, sib_xml, self.full, self.level, sib_dst, self.window, orig_size, overviews)
            else {
                continue;
            };
            let key = BatchKey {
                supplied: source_key.0,
                path: source_key.1.clone(),
                overview: sib_plan.source_level,
                area: (sib_plan.area.x, sib_plan.area.y, sib_plan.area.width, sib_plan.area.height),
                data_type: std::mem::discriminant(&source.band_data_type(sib_src.band)),
            };
            planned.entry(key).or_default().push_back(sib_src.band);
        }
        for (key, remaining_bands) in planned {
            if remaining_bands.len() > 1 {
                let mut remaining_counts = HashMap::new();
                for &band in &remaining_bands {
                    *remaining_counts.entry(band).or_insert(0) += 1;
                }
                self.groups.insert(key, BatchGroup { remaining_bands, remaining_counts });
            }
        }
    }

    /// O(1) summary `(distinct_remaining_bands, total_remaining_uses)` for admission checks,
    /// avoiding allocating or scanning the band list when working-set admission fails.
    fn planned_batch_summary(&self, key: &BatchKey, current_band: usize) -> Option<(usize, usize)> {
        let group = self.groups.get(key)?;
        let total_uses = group.remaining_bands.len();
        if total_uses <= 1 || !group.remaining_counts.contains_key(&current_band) {
            return None;
        }
        Some((group.remaining_counts.len(), total_uses))
    }

    /// Ordered deduplicated remaining bands for an admitted batch.
    fn planned_batch_bands(&self, key: &BatchKey) -> Vec<usize> {
        let Some(group) = self.groups.get(key) else {
            return Vec::new();
        };
        let mut bands = Vec::with_capacity(group.remaining_counts.len());
        let mut seen = HashSet::with_capacity(group.remaining_counts.len());
        for &band in &group.remaining_bands {
            if seen.insert(band) {
                bands.push(band);
            }
        }
        bands
    }

    fn consume_planned(&mut self, key: &BatchKey, band: usize) {
        if let Some(group) = self.groups.get_mut(key) {
            let removed = if group.remaining_bands.front() == Some(&band) {
                group.remaining_bands.pop_front().is_some()
            } else if let Some(pos) = group.remaining_bands.iter().position(|&b| b == band) {
                group.remaining_bands.remove(pos).is_some()
            } else {
                false
            };
            if removed && let Some(count) = group.remaining_counts.get_mut(&band) {
                *count -= 1;
                if *count == 0 {
                    group.remaining_counts.remove(&band);
                }
            }
            if group.remaining_bands.is_empty() {
                self.groups.remove(key);
            }
        }
    }

    fn insert(&mut self, key: BatchKey, entry: CachedBatch) {
        let bytes = entry.bytes;
        if let Some(previous) = self.cached.insert(key, entry) {
            self.cached_bytes = self.cached_bytes.saturating_sub(previous.bytes);
        }
        self.cached_bytes = self.cached_bytes.saturating_add(bytes);
    }

    fn discard(&mut self, key: &BatchKey) {
        if let Some(removed) = self.cached.remove(key) {
            self.cached_bytes = self.cached_bytes.saturating_sub(removed.bytes);
        }
    }

    fn clear(&mut self) {
        self.cached.clear();
        self.cached_bytes = 0;
    }

    fn release(&mut self, key: &BatchKey) {
        if let Some(entry) = self.cached.get_mut(key) {
            entry.remaining = entry.remaining.saturating_sub(1);
            if entry.remaining == 0 {
                self.discard(key);
            }
        }
    }
}

struct SourceAreaPlan {
    source_level: Option<usize>,
    rect: [f64; 4],
    area: Window,
}

fn scaled_dst_rect(dst_rect: [f64; 4], full: (usize, usize), level: (usize, usize)) -> [f64; 4] {
    if level != full {
        let [x, y, w, h] = dst_rect;
        let (lw, lh, fw, fh) = (level.0 as f64, level.1 as f64, full.0 as f64, full.1 as f64);
        [x * lw / fw, y * lh / fh, w * lw / fw, h * lh / fh]
    } else {
        dst_rect
    }
}

fn dst_overlaps_window(dst: [f64; 4], window: Window) -> bool {
    let [dx, dy, dw, dh] = dst;
    let (wx, wy) = (window.x as f64, window.y as f64);
    !(wx >= dx + dw || wy >= dy + dh || wx + window.width as f64 <= dx || wy + window.height as f64 <= dy)
}

#[allow(clippy::too_many_arguments)]
fn compute_source_area(
    src: &VrtSource,
    element: &xml::Element,
    full: (usize, usize),
    level: (usize, usize),
    dst: [f64; 4],
    window: Window,
    orig_size: (usize, usize),
    overviews: &[(usize, usize)],
) -> Result<Option<SourceAreaPlan>> {
    let (width, height) = orig_size;
    let rect = if src.src_rect[0].is_nan() { [0., 0., width as f64, height as f64] } else { src.src_rect };
    if !valid_source_rect(rect) {
        return Err(invalid("invalid source/destination rectangle"));
    }
    // The source's level: its overview of the level's scale, the one that maps to the level's
    // size as [`Reader::implicit_overviews`] maps the first source's (a size rounded up gives
    // the level's pixels slightly fewer of the source's pixels than that overview's hold).
    // Else, of its overviews (largest first), the last whose pixels hold no more of its
    // full-resolution pixels than a pixel of the VRT's level does.
    let (source_level, width, height, rect) = if level != full {
        let need = (rect[2] / dst[2], rect[3] / dst[3]);
        // The source's full-resolution pixels in a pixel of the VRT.
        let (sx, sy) = (rect[2] / src.dst_rect[2], rect[3] / src.dst_rect[3]);
        let same_scale = |&(_, &(ow, oh)): &(usize, &(usize, usize))| {
            (level_size(full.0, width as f64 / ow as f64 / sx), level_size(full.1, height as f64 / oh as f64 / sy)) == level
        };
        let fits = |&(_, &(ow, oh)): &(usize, &(usize, usize))| {
            width as f64 / ow as f64 <= need.0 * (1. + 1e-9) && height as f64 / oh as f64 <= need.1 * (1. + 1e-9)
        };
        match overviews.iter().enumerate().find(same_scale).or_else(|| overviews.iter().enumerate().rev().find(fits)) {
            Some((i, &(ow, oh))) => {
                let (sw, sh, w, h) = (ow as f64, oh as f64, width as f64, height as f64);
                (Some(i), ow, oh, [rect[0] * sw / w, rect[1] * sh / h, rect[2] * sw / w, rect[3] * sh / h])
            }
            None => (None, width, height, rect),
        }
    } else {
        (None, width, height, rect)
    };
    let kernel = element.child("Kernel");
    let radius = kernel.map(kernel_size).transpose()?.unwrap_or(1) / 2;
    // A copy picked by nearest neighbour (the same size, on whole pixels) needs no margin.
    let copy = rect[2] == dst[2] && rect[3] == dst[3] && [rect[0], rect[1], dst[0], dst[1]].iter().all(|v| v.fract() == 0.0);
    let pad = radius
        + match src.resampling {
            Resampling::Nearest if copy => 0,
            Resampling::Nearest => 1,
            Resampling::Bilinear => 2,
            _ => 4,
        };
    let mapx = |x: f64| rect[0] + (x - dst[0]) * rect[2] / dst[2];
    let mapy = |y: f64| rect[1] + (y - dst[1]) * rect[3] / dst[3];
    let x0 = (mapx(window.x as f64).floor() - pad as f64).max(0.).min(width as f64) as usize;
    let y0 = (mapy(window.y as f64).floor() - pad as f64).max(0.).min(height as f64) as usize;
    let x1 = (mapx((window.x + window.width) as f64).ceil() + pad as f64).max(0.).min(width as f64) as usize;
    let y1 = (mapy((window.y + window.height) as f64).ceil() + pad as f64).max(0.).min(height as f64) as usize;
    if x1 <= x0 || y1 <= y0 {
        return Ok(None);
    }
    Ok(Some(SourceAreaPlan { source_level, rect, area: Window::new(x0, y0, x1 - x0, y1 - y0) }))
}

fn is_source_element(element: &xml::Element) -> bool {
    matches!(element.name.as_str(), "SimpleSource" | "ComplexSource" | "AveragedSource" | "KernelFilteredSource")
}

fn reads_source_mask(element: &xml::Element) -> bool {
    element.child("SourceBand").is_some_and(|e| e.text.trim().starts_with("mask,"))
}

fn uses_source_mask(element: &xml::Element) -> bool {
    element.child("UseMaskBand").is_some_and(|e| e.text.trim().eq_ignore_ascii_case("true") || e.text.trim() == "1")
}

fn valid_source_rect(rect: [f64; 4]) -> bool {
    rect.iter().all(|v| v.is_finite()) && rect[2] > 0. && rect[3] > 0.
}

/// Whether a conversion loses range or precision (GDAL 3.13.2 source-buffer policy).
fn conversion_lossy(source: DataType, destination: DataType) -> bool {
    if source == destination {
        return false;
    }
    match destination {
        DataType::F64 => matches!(source, DataType::I64 | DataType::U64),
        DataType::F32 => !matches!(source, DataType::U8 | DataType::I8 | DataType::U16 | DataType::I16 | DataType::F32),
        _ if !crate::ops::is_integer(source) => true,
        _ => {
            let (lo, hi) = crate::ops::type_range(source);
            let (dest_lo, dest_hi) = crate::ops::type_range(destination);
            lo < dest_lo || hi > dest_hi
        }
    }
}

/// SimpleSource preserves fractional working samples but clamps a lossy declared band range.
fn clamp_band_range(value: f64, band_type: DataType) -> f64 {
    let (lo, hi) = if band_type == DataType::F32 { (-f64::from(f32::MAX), f64::from(f32::MAX)) } else { crate::ops::type_range(band_type) };
    value.clamp(lo, hi)
}

fn source_transform(src: &VrtSource, v: f64, source_type: DataType, output_type: DataType) -> f64 {
    let value = if let Some((offset, ratio)) = src.scale {
        let value = v * ratio + offset;
        if super::is_float_working(source_type) { value } else { value as f32 as f64 }
    } else {
        v
    };
    if let Some(lut) = &src.lut {
        let double = super::is_float_working(source_type) || super::is_float_working(output_type);
        let value = super::lookup(lut, if double { value } else { value as f32 as f64 });
        if output_type == DataType::U8 {
            f64::from((value as f32 + 0.5).clamp(0., 255.) as u8)
        } else if double {
            value
        } else {
            value as f32 as f64
        }
    } else {
        value
    }
}

impl Reader {
    /// GDAL 3.13.2 can forward the read to each source, which applies its own mask and kernel.
    /// It composites at VRT resolution first when a VRT nodata value differs from a contributing
    /// source's, or when a reduction on both axes spans source boundaries and has no overviews.
    fn read_resampled_band(
        &mut self,
        band: &super::VrtBand,
        element: &xml::Element,
        request: (f64, f64, f64, f64),
        options: &ResampledReadOptions,
        buffer_type: Option<DataType>,
    ) -> Result<Option<RasterData>> {
        let output_type = buffer_type.unwrap_or(band.data_type);
        let elements = element.children.iter().filter(|e| is_source_element(e));
        let (x, y, w, h) = request;
        let (bw, bh) = options.size;
        let mut jobs = Vec::new();
        let mut has_overviews = false;
        let mut partial = false;
        let downsampling = bw < w as usize && bh < h as usize;
        for (src, xml) in band.sources.iter().zip(elements) {
            if !matches!(xml.name.as_str(), "SimpleSource" | "ComplexSource") {
                return Ok(None);
            }
            if src.complex && self.mask.is_some() && xml.attr("resampling").is_some() && src.resampling != Resampling::Nearest {
                return Ok(None);
            }
            if !valid_source_rect(src.dst_rect) || (!src.src_rect[0].is_nan() && !valid_source_rect(src.src_rect)) {
                return Err(invalid("invalid source/destination rectangle"));
            }
            let [dx, dy, dw, dh] = src.dst_rect;
            if x >= dx + dw || y >= dy + dh || x + w <= dx || y + h <= dy {
                continue;
            }
            let source = self.source(&src.filename, src.relative_to_vrt)?;
            let size = (source.width(), source.height());
            let rect = if src.src_rect[0].is_nan() { [0., 0., size.0 as f64, size.1 as f64] } else { src.src_rect };
            let resampling = if xml.attr("resampling").is_some() { src.resampling } else { options.resampling };
            if !matches!(
                resampling,
                Resampling::Nearest
                    | Resampling::Bilinear
                    | Resampling::Cubic
                    | Resampling::CubicSpline
                    | Resampling::Lanczos
                    | Resampling::Average
                    | Resampling::Rms
                    | Resampling::Mode
            ) {
                return Ok(None);
            }
            let Some(window) = super::src_dst_window(rect, src.dst_rect, size, resampling == Resampling::Nearest, request, options.size)
            else {
                continue;
            };
            let mask_band = reads_source_mask(xml);
            if src.band == 0 || src.band > source.band_count() {
                return Err(invalid("invalid source band"));
            }
            let nodata = if mask_band { None } else { source.band_nodata(src.band) };
            if band.nodata.is_some() && band.nodata != nodata {
                return Ok(None);
            }
            partial |= window.out_off != (0, 0) || window.out_size != options.size;
            if downsampling && options.overview == OverviewSelection::Auto && !has_overviews {
                has_overviews = !source.overviews().is_empty();
            }
            jobs.push((src, xml, window, resampling));
        }
        if downsampling && !has_overviews && (jobs.len() > 1 || partial) {
            return Ok(None);
        }

        let n = fallible::len(&[bw, bh], "a resampled VRT band")?;
        let mut out = crate::resampled_read::filled_bands(output_type, n, &[band.nodata])?;
        for (src, xml, window, resampling) in jobs {
            let source = self.source(&src.filename, src.relative_to_vrt)?;
            let read = ResampledReadOptions {
                bands: vec![src.band],
                window: Some((window.dreq_off.0, window.dreq_off.1, window.dreq_size.0, window.dreq_size.1)),
                size: window.out_size,
                resampling,
                overview: options.overview,
            };
            let integer = (window.req_off.0, window.req_off.1, window.req_size.0, window.req_size.1);
            let (ox, oy) = window.out_off;
            let (ow, oh) = window.out_size;
            let mask_band = reads_source_mask(xml);
            let use_mask = src.complex && uses_source_mask(xml) && !mask_band;
            let nodata = src.nodata.filter(|_| src.complex);
            let nodata = if use_mask && !source.has_mask() { source.band_nodata(src.band).or(nodata) } else { nodata };
            let source_type = if mask_band { DataType::U8 } else { source.band_data_type(src.band) };
            let nodata_only = src.complex
                && src.nodata.is_some()
                && !uses_source_mask(xml)
                && ["ScaleOffset", "ScaleRatio", "LUT"].iter().all(|tag| xml.child(tag).is_none());
            let typed_nodata = nodata_only
                && source_type != output_type
                && matches!(output_type, DataType::F32 | DataType::F64)
                && crate::ops::common_type([source_type, output_type]) == output_type;
            let native_nodata = nodata_only && matches!(source_type, DataType::U8 | DataType::I16 | DataType::U16);
            let generic_complex = src.complex && !typed_nodata && !native_nodata;
            let buffer_type = if generic_complex {
                if super::is_float_working(source_type) || super::is_float_working(band.data_type) { DataType::F64 } else { DataType::F32 }
            } else if native_nodata && !typed_nodata {
                source_type
            } else {
                output_type
            };
            let data = if mask_band {
                RasterData::U8(source.read_resampled_masks_in(&read, WindowSampling::Fractional, Some(integer))?)
            } else {
                source.read_vrt_source(&read, integer, crate::resampled_read::kernel_buffer_type(source_type, buffer_type))?
            };
            let mask = if use_mask && nodata.is_none() {
                Some(source.read_resampled_masks_in(&read, WindowSampling::Fractional, Some(integer))?)
            } else {
                None
            };
            let samples = BandView::of_samples(&data, 0..ow * oh);
            crate::pixel::with_data!(&mut out, values => {
                for row in 0..oh {
                    let line = &mut values[(oy + row) * bw + ox..][..ow];
                    for (col, dst) in line.iter_mut().enumerate() {
                        let value = samples.get(row * ow + col);
                        if nodata.is_none_or(|nd| !crate::ops::is_nodata(value, nd)) && mask.as_ref().is_none_or(|m| m[row * ow + col] != 0) {
                            let transform_type = if generic_complex { band.data_type } else { output_type };
                            let value = crate::ops::convert_value(value, buffer_type);
                            let mut value = source_transform(src, value, buffer_type, transform_type);
                            if generic_complex && conversion_lossy(buffer_type, band.data_type) && !conversion_lossy(band.data_type, output_type) {
                                value = crate::ops::convert_value(value, band.data_type);
                            } else if !generic_complex && conversion_lossy(if src.complex { buffer_type } else { source_type }, band.data_type) {
                                value = clamp_band_range(value, band.data_type);
                            }
                            *dst = crate::ops::convert_value(value, output_type) as _;
                        }
                    }
                }
            });
        }
        Ok(Some(out))
    }

    /// What the sources this reader keeps open retain between reads
    /// ([`WindowSource::retained_bytes`]): memory its working set counts beside its own buffers.
    fn sources_retained(&self) -> usize {
        self.sources.values().chain(self.cached.values()).fold(0usize, |sum, source| sum.saturating_add(source.retained_bytes()))
    }

    /// The bytes of the VRT's own buffers ([`retained_buffers`]) and of what its sources retain.
    fn retained_with_sources(&self, values: &Vec<f64>, out: &Vec<f64>, inputs: &[Vec<f64>]) -> Result<usize> {
        retained_buffers(values, out, inputs)?.checked_add(self.sources_retained()).ok_or_else(working_overflow)
    }

    /// Gives back what the sources this reader keeps open retain ([`Reader::sources_retained`]).
    fn release_sources_retained(&mut self) {
        for source in self.sources.values_mut().chain(self.cached.values_mut()) {
            source.release_retained();
        }
    }

    /// Reads `bands` of `window` of `description`, counting what its open sources retain in its
    /// working set ([`Reader::sources_retained`]). A read refused for its working set while they
    /// retain memory gives that memory back and is tried once more; other refusals are not retried.
    fn read_description(
        &mut self,
        description: &VirtualRaster,
        window: Window,
        bands: &[usize],
        level: (usize, usize),
        resampled_composite: bool,
    ) -> Result<RasterData> {
        match self.read_description_once(description, window, bands, level, resampled_composite) {
            Err(Error::ResourceLimit(message)) if message.starts_with(WORKING_SET_REFUSAL) && self.sources_retained() > 0 => {
                self.release_sources_retained();
                self.read_description_once(description, window, bands, level, resampled_composite)
            }
            result => result,
        }
    }

    /// `bands` of `window` at full resolution, when each of their sources copies its pixels one for
    /// one in the bands' own type: a `SimpleSource` or `ComplexSource` (no kernel, mask, scaling or
    /// table; a `ComplexSource`'s nodata pixels are not drawn) of `data_type`, on whole pixels of
    /// the same scale ([`super::SourceRead::plain_copy`]), in bands of `data_type` that no function
    /// derives. Their pixels are copied as they are stored, in drawing order over the bands' nodata
    /// value (or 0), where the general path places them through `f64`: the same values (64-bit
    /// integers, which `f64` rounds past 2^53, are left to it, so that their values do not depend on
    /// the read). A source window that several bands read is read once, with all its bands. `None`
    /// when a band needs the general path, under an eager source budget, when the window overlaps
    /// more sources than the reader keeps open (each is read as the general path opens it, not
    /// opened twice), or when the reads held together would take more memory than it or than the
    /// working set allows (also when a source refuses a read for it): the sources overlapping the
    /// window may have been opened then, as the general path opens them.
    fn read_plain_copies(
        &mut self,
        description: &VirtualRaster,
        window: Window,
        bands: &[usize],
        level: (usize, usize),
        data_type: DataType,
    ) -> Result<Option<RasterData>> {
        // An eager budget holds the sources one at a time, each read as it is opened, as the
        // general path reads them; the plain copy opens them all before reading any.
        if level != (description.layout.width, description.layout.height)
            || self.eager_budget.is_some()
            || matches!(data_type, DataType::I64 | DataType::U64)
        {
            return Ok(None);
        }
        let n = fallible::len(&[window.width, window.height], "a VRT window")?;
        let len = fallible::len(&[n, bands.len()], "a VRT window")?;
        let size = data_type.size_bytes();
        // An output past the working set leaves no room for the reads: left to the general path,
        // which refuses it, before any source is opened.
        if check_working_set(len.checked_mul(size).and_then(|b| b.checked_add(self.sources_retained()))).is_err() {
            return Ok(None);
        }
        let elements = description.root.children.iter().filter(|e| e.name == "VRTRasterBand").collect::<Vec<_>>();
        // (output band, source, its band, the copy), in drawing order within each band.
        let mut copies = Vec::new();
        let mut opened = HashSet::new();
        for (i, &b) in bands.iter().enumerate() {
            let layout = &description.layout.bands[b - 1];
            let element = elements[b - 1];
            if layout.data_type != data_type || element.attr("subClass").is_some() {
                return Ok(None);
            }
            for (src, xml) in layout.sources.iter().zip(element.children.iter().filter(|e| is_source_element(e))) {
                let plain = matches!(xml.name.as_str(), "SimpleSource" | "ComplexSource") && src.scale.is_none() && src.lut.is_none();
                if !plain || xml.child("Kernel").is_some() || reads_source_mask(xml) || uses_source_mask(xml) {
                    return Ok(None);
                }
                if !valid_source_rect(src.dst_rect) || (!src.src_rect[0].is_nan() && !valid_source_rect(src.src_rect)) {
                    return Ok(None); // the general path refuses it
                }
                // As the general path, a source whose rectangle misses the window stays unopened.
                if !dst_overlaps_window(src.dst_rect, window) {
                    continue;
                }
                let key = self.source_key(&src.filename, src.relative_to_vrt);
                if !opened.contains(&key) && opened.len() == CACHED_SOURCES {
                    return Ok(None);
                }
                opened.insert(key.clone());
                let source = self.source(&src.filename, src.relative_to_vrt)?;
                if src.band == 0 || src.band > source.band_count() || source.band_data_type(src.band) != data_type {
                    return Ok(None);
                }
                let (width, height) = (source.width(), source.height());
                let read = super::SourceRead {
                    values: BandView::F64(&[]),
                    valid: None,
                    width,
                    height,
                    row0: 0,
                    col0: 0,
                    stride: width,
                    src_type: data_type,
                    src_rect: if src.src_rect[0].is_nan() { [0., 0., width as f64, height as f64] } else { src.src_rect },
                    dst_rect: [src.dst_rect[0] - window.x as f64, src.dst_rect[1] - window.y as f64, src.dst_rect[2], src.dst_rect[3]],
                    resampling: src.resampling,
                    working_float: false,
                    invalid_value: None,
                    within_rects: true,
                };
                match read.plain_copy(window.width, window.height) {
                    Ok(Some(copy)) => copies.push((i, key, src, copy)),
                    Ok(None) => {}
                    Err(()) => return Ok(None),
                }
            }
        }
        // Each source window read once, with every band of it that a copy needs.
        type Area = ((bool, String), (usize, usize), usize, usize);
        let area = |(_, key, _, c): &(usize, (bool, String), &VrtSource, super::PlainCopy)| -> Area {
            (key.clone(), c.src, c.cols, c.dst_rows.len())
        };
        // (the window, its source, the bands read), and each copy's read
        let mut reads: Vec<(Area, &VrtSource, Vec<usize>)> = Vec::new();
        let mut read_of = HashMap::new();
        let mut copy_reads = Vec::with_capacity(copies.len());
        for c in &copies {
            let a = area(c);
            let r = *read_of.entry(a.clone()).or_insert_with(|| {
                reads.push((a, c.2, Vec::new()));
                reads.len() - 1
            });
            if !reads[r].2.contains(&c.2.band) {
                reads[r].2.push(c.2.band);
            }
            copy_reads.push(r);
        }
        let read_bytes = reads.iter().try_fold(0usize, |t, ((_, _, cols, rows), _, b)| {
            cols.checked_mul(*rows)?.checked_mul(b.len())?.checked_mul(size)?.checked_add(t)
        });
        let peak = len.checked_mul(size).zip(read_bytes).and_then(|(o, r)| o.checked_add(r));
        // The reads are held together, with the output: at most what the general path's Float64
        // output and band arrays and a source's `Option<f64>` values take (a stack of overlapping
        // wide sources takes the general path), within the working set.
        let composited = len
            .checked_mul(std::mem::size_of::<f64>())
            .zip(n.checked_mul(std::mem::size_of::<f64>() + std::mem::size_of::<Option<f64>>()))
            .and_then(|(a, b)| a.checked_add(b));
        if peak.zip(composited).is_none_or(|(p, c)| p > c)
            || check_working_set(peak.and_then(|b| b.checked_add(self.sources_retained()))).is_err()
        {
            return Ok(None);
        }
        let mut out = RasterData::new_filled(data_type, len, 0.);
        for (i, &b) in bands.iter().enumerate() {
            let fill = crate::ops::convert_value(description.layout.bands[b - 1].nodata.unwrap_or(0.), data_type);
            if fill.to_bits() != 0 {
                crate::pixel::with_data!(&mut out, v => v[i * n..(i + 1) * n].iter_mut().for_each(|x| *x = fill as _));
            }
        }
        let mut data = Vec::with_capacity(reads.len());
        for ((_, (x, y), cols, rows), src, b) in &reads {
            let source = self.source(&src.filename, src.relative_to_vrt)?;
            match source.read_window(Window::new(*x, *y, *cols, *rows), &WindowOptions { bands: b.clone(), overview: None }) {
                Ok(ds) => data.push(ds.raster.data),
                // The general path reads one band at a time when a source refuses several.
                Err(e) if e.is_resource_refusal() => return Ok(None),
                Err(e) => return Err(e),
            }
            // A read may leave caches behind (a PNG's strips): the general path counts them
            // before each source.
            if check_working_set(peak.and_then(|b| b.checked_add(self.sources_retained()))).is_err() {
                return Ok(None);
            }
        }
        for (c, &r) in copies.iter().zip(&copy_reads) {
            let plane = reads[r].2.iter().position(|&b| b == c.2.band).expect("each copy's band is read");
            let super::PlainCopy { dst_x, cols, ref dst_rows, .. } = c.3;
            let (o, rows) = (c.0 * n, dst_rows.len());
            let nodata = c.2.nodata.filter(|_| c.2.complex);
            macro_rules! copy {($($variant:ident),*) => { match (&mut out, &data[r]) { $((RasterData::$variant(dst), RasterData::$variant(src)) => {
                for (k, row) in dst_rows.clone().enumerate() {
                    let s = (plane * rows + k) * cols;
                    let d = o + row * window.width + dst_x;
                    let (dst, src) = (&mut dst[d..d + cols], &src[s..s + cols]);
                    match nodata {
                        None => dst.copy_from_slice(src),
                        Some(nd) => dst.iter_mut().zip(src).filter(|(_, v)| !crate::ops::is_nodata(**v as f64, nd)).for_each(|(d, v)| *d = *v),
                    }
                }
            },)* _ => return Err(invalid("a plain source read in another type")) } }}
            copy!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
        }
        Ok(Some(out))
    }

    /// Zero-copy fast path for full-resolution reads where every requested band is a plain
    /// `VRTRasterBand` covered wholly by a single unmodified 1:1 `SimpleSource` from the same
    /// underlying source file and matching data type.
    fn try_direct_simple_read(
        &mut self,
        description: &VirtualRaster,
        window: Window,
        bands: &[usize],
        level: (usize, usize),
        elements: &[&xml::Element],
        data_type: DataType,
    ) -> Result<Option<RasterData>> {
        if bands.is_empty() || window.width == 0 || window.height == 0 {
            return Ok(None);
        }
        let full = (description.layout.width, description.layout.height);
        if level != full {
            return Ok(None);
        }
        let mut shared_source: Option<(String, bool, (bool, String))> = None;
        let mut band_sources: Vec<&VrtSource> = Vec::with_capacity(bands.len());
        for &b in bands {
            let layout = &description.layout.bands[b - 1];
            let element = elements[b - 1];
            if element.attr("subClass").is_some() || layout.data_type != data_type {
                return Ok(None);
            }
            let mut covering: Option<&VrtSource> = None;
            for (src, xml) in layout.sources.iter().zip(element.children.iter().filter(|e| is_source_element(e))) {
                if !valid_source_rect(src.dst_rect) {
                    return Ok(None);
                }
                if !dst_overlaps_window(src.dst_rect, window) {
                    continue;
                }
                if covering.is_some() {
                    return Ok(None);
                }
                if xml.name != "SimpleSource"
                    || src.complex
                    || src.scale.is_some()
                    || src.lut.is_some()
                    || src.nodata.is_some()
                    || xml.child("Kernel").is_some()
                    || reads_source_mask(xml)
                    || uses_source_mask(xml)
                {
                    return Ok(None);
                }
                if src.dst_rect[0] > window.x as f64
                    || src.dst_rect[1] > window.y as f64
                    || src.dst_rect[0] + src.dst_rect[2] < (window.x + window.width) as f64
                    || src.dst_rect[1] + src.dst_rect[3] < (window.y + window.height) as f64
                {
                    return Ok(None);
                }
                let key = self.source_key(&src.filename, src.relative_to_vrt);
                match &shared_source {
                    Some((_, _, existing_key)) if *existing_key != key => return Ok(None),
                    None => shared_source = Some((src.filename.clone(), src.relative_to_vrt, key)),
                    Some(_) => {}
                }
                covering = Some(src);
            }
            let Some(src) = covering else {
                return Ok(None);
            };
            band_sources.push(src);
        }
        let Some((filename, relative, _)) = shared_source else {
            return Ok(None);
        };
        let source = self.source(&filename, relative)?;
        let (orig_w, orig_h) = (source.width(), source.height());
        let mut shared_area: Option<Window> = None;
        let mut src_bands: Vec<usize> = Vec::with_capacity(bands.len());
        for src in &band_sources {
            let rect = if src.src_rect[0].is_nan() { [0., 0., orig_w as f64, orig_h as f64] } else { src.src_rect };
            if !valid_source_rect(rect) || rect[2] != src.dst_rect[2] || rect[3] != src.dst_rect[3] {
                return Ok(None);
            }
            let sx = rect[0] + (window.x as f64 - src.dst_rect[0]);
            let sy = rect[1] + (window.y as f64 - src.dst_rect[1]);
            if sx < 0.0 || sy < 0.0 || sx.fract() != 0.0 || sy.fract() != 0.0 {
                return Ok(None);
            }
            let (ax, ay) = (sx as usize, sy as usize);
            if ax.checked_add(window.width).is_none_or(|x1| x1 > orig_w) || ay.checked_add(window.height).is_none_or(|y1| y1 > orig_h) {
                return Ok(None);
            }
            let area = Window::new(ax, ay, window.width, window.height);
            if shared_area.is_some_and(|a| a != area) {
                return Ok(None);
            }
            shared_area = Some(area);
            if src.band == 0 || src.band > source.band_count() || source.band_data_type(src.band) != data_type {
                return Ok(None);
            }
            src_bands.push(src.band);
        }
        let area = shared_area.expect("non-empty bands produce an area");
        let n = fallible::len(&[window.width, window.height], "a VRT window")?;
        let len = fallible::len(&[n, bands.len()], "a VRT window")?;
        let out_bytes = len.checked_mul(data_type.size_bytes()).filter(|&b| b <= isize::MAX as usize);
        let retained = self.sources_retained();
        check_working_set(out_bytes.and_then(|b| b.checked_add(retained)))?;
        let source = self.source(&filename, relative)?;
        let ds = match source.read_window(area, &WindowOptions { bands: src_bands, overview: None }) {
            Ok(ds) => ds,
            // An inner VRT may refuse a multi-band read while accepting single-band reads; fall
            // back to the general path so its single-band retry can satisfy the request.
            Err(err) if bands.len() > 1 && err.is_resource_refusal() => return Ok(None),
            Err(err) => return Err(err),
        };
        if ds.raster.data.data_type() != data_type {
            return Err(invalid("direct VRT source returned unexpected data type"));
        }
        Ok(Some(ds.raster.data))
    }

    fn read_description_once(
        &mut self,
        description: &VirtualRaster,
        window: Window,
        bands: &[usize],
        level: (usize, usize),
        resampled_composite: bool,
    ) -> Result<RasterData> {
        let data_type = super::common_type(bands.iter().map(|&b| description.layout.bands[b - 1].data_type));
        let elements = description.root.children.iter().filter(|e| e.name == "VRTRasterBand").collect::<Vec<_>>();
        if let Some(direct) = self.try_direct_simple_read(description, window, bands, level, &elements, data_type)? {
            return Ok(direct);
        }
        match self.read_plain_copies(description, window, bands, level, data_type)? {
            Some(data) => Ok(data),
            None => self.read_composited(description, window, bands, level, resampled_composite),
        }
    }

    /// `bands` of `window`, each source's values placed through `f64` in drawing order.
    fn read_composited(
        &mut self,
        description: &VirtualRaster,
        window: Window,
        bands: &[usize],
        level: (usize, usize),
        resampled_composite: bool,
    ) -> Result<RasterData> {
        let n = fallible::len(&[window.width, window.height], "a VRT window")?;
        let len = fallible::len(&[n, bands.len()], "a VRT window")?;
        let data_type = super::common_type(bands.iter().map(|&b| description.layout.bands[b - 1].data_type));
        let elements = description.root.children.iter().filter(|e| e.name == "VRTRasterBand").collect::<Vec<_>>();
        // The accumulated Float64 capacity coexists with a band's Float64 working array.
        // At the end it coexists with the converted output, except when Float64 is moved.
        let floats = len.checked_mul(std::mem::size_of::<f64>()).filter(|&n| n <= isize::MAX as usize);
        let conversion = if data_type == DataType::F64 { Some(0) } else { len.checked_mul(data_type.size_bytes()) };
        let peak = floats
            .zip(n.checked_mul(std::mem::size_of::<f64>()))
            .zip(conversion)
            .and_then(|((floats, band), conversion)| floats.checked_add(band.max(conversion)));
        check_working_set(peak.and_then(|b| b.checked_add(self.sources_retained())))?;
        let mut values = Vec::new();
        fallible::reserve(&mut values, len, "a VRT window")?;
        let mut batch = BatchState::new(self, description, bands, &elements, window, level);
        for b in bands {
            let layout = description.layout.bands[*b - 1].clone();
            let element = &elements[*b - 1];
            let sources = element.children.iter().filter(|e| is_source_element(e));
            let mut inputs: Vec<Vec<f64>> = Vec::new();
            let mut out = fallible::filled(n, layout.nodata.unwrap_or(0.), "a VRT band window")?;
            let destination = BandWindow { window, data_type: layout.data_type, level, resampled_composite };
            for (source, xml) in layout.sources.iter().zip(sources) {
                let retained = self.retained_with_sources(&values, &out, &inputs)?;
                let (part, input) = self.source_values(source, xml, destination, retained, &mut batch)?;
                if element.attr("subClass") == Some("VRTDerivedRasterBand") {
                    let transfer = element
                        .child("SourceTransferType")
                        .map(|e| crate::ops::parse_data_type(e.text.trim()))
                        .transpose()?
                        .unwrap_or(layout.data_type);
                    let needed = input
                        .capacity()
                        .checked_mul(std::mem::size_of::<Option<f64>>())
                        .and_then(|b| b.checked_add(retained))
                        .and_then(|b| n.checked_mul(std::mem::size_of::<f64>()).and_then(|n| b.checked_add(n)));
                    check_working_set_or_clear_batch(needed, &mut batch)?;
                    let missing = crate::ops::convert_value(layout.nodata.unwrap_or(0.), transfer);
                    let mut converted = fallible::filled(n, missing, "a VRT derived input")?;
                    place(&input, part, window, &mut converted, |v| crate::ops::convert_value(v, transfer));
                    inputs.push(converted);
                } else {
                    place(&input, part, window, &mut out, |v| v);
                }
            }
            if element.attr("subClass") == Some("VRTDerivedRasterBand") {
                let retained = self.retained_with_sources(&values, &out, &inputs)?;
                let needed = n.checked_mul(std::mem::size_of::<f64>()).and_then(|b| b.checked_add(retained));
                check_working_set_or_clear_batch(needed, &mut batch)?;
                out = derived(element, &inputs, out.len())?;
            }
            values.extend(out.into_iter().map(|v| crate::ops::convert_value(v, layout.data_type)));
        }
        drop(batch);
        for value in &mut values {
            *value = crate::ops::convert_value(*value, data_type);
        }
        Ok(RasterData::from_f64_vec(data_type, values))
    }
}

/// Places the values of `part` of `window` in the window's, `out`, but those a source leaves alone.
fn place(values: &[Option<f64>], part: Window, window: Window, out: &mut [f64], value: impl Fn(f64) -> f64) {
    if values.is_empty() {
        return;
    }
    let first = (part.y - window.y) * window.width + part.x - window.x;
    for (row, out) in values.chunks_exact(part.width).zip(out[first..].chunks_mut(window.width)) {
        for (out, v) in out.iter_mut().zip(row) {
            if let Some(v) = v {
                *out = value(*v);
            }
        }
    }
}

/// The size of a level `factor` times coarser than `n` pixels: `n / factor` rounded up, or to the
/// nearest whole number when within a billionth of it, as a quotient of sizes holds rounding error.
fn level_size(n: usize, factor: f64) -> usize {
    let v = n as f64 / factor;
    let r = v.round();
    (if (v - r).abs() <= 1e-9 * v.max(1.) { r } else { v.ceil() }).max(1.) as usize
}

/// The greatest common divisor.
fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

thread_local! { static READ_DEPTH: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }
struct ReadDepth;
impl ReadDepth {
    fn enter() -> Result<Self> {
        READ_DEPTH.with(|depth| {
            let current = depth.get();
            if current >= 64 {
                return Err(invalid("cyclic or excessively nested VRT sources"));
            }
            depth.set(current + 1);
            Ok(Self)
        })
    }
}
impl Drop for ReadDepth {
    fn drop(&mut self) {
        READ_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

pub(crate) fn resolve_reference(base: &str, name: &str, relative: bool) -> String {
    if let Ok(Some((prefix, file, suffix))) = subdataset_parts(name) {
        let file = resolve_reference(base, file, relative);
        return format_subdataset(prefix, &file, suffix);
    }
    if relative { crate::stac::resolve_href(base, name) } else { name.to_string() }
}

fn invalid(s: &str) -> Error {
    Error::InvalidData(format!("VRT: {s}"))
}
fn unsupported(s: &str) -> Error {
    Error::Unsupported(format!("VRT: {s}"))
}
fn descendant<'a>(e: &'a xml::Element, name: &str) -> Option<&'a xml::Element> {
    if e.name == name {
        return Some(e);
    }
    e.children.iter().find_map(|e| descendant(e, name))
}
fn resampling(name: &str) -> Result<Resampling> {
    let normalized = name.trim().to_ascii_lowercase();
    Resampling::parse(match normalized.as_str() {
        "nearestneighbour" => "near",
        "minimum" => "min",
        "maximum" => "max",
        "median" => "med",
        "quartile1" => "q1",
        "quartile3" => "q3",
        "rootmeansquare" => "rms",
        v => v,
    })
}
fn validate_function(b: &xml::Element) -> Result<()> {
    if b.child("PixelFunctionLanguage").is_some_and(|e| !e.text.trim().eq_ignore_ascii_case("C")) {
        return Err(unsupported("external pixel-function language"));
    }
    let function = b.child("PixelFunctionType").ok_or_else(|| invalid("missing PixelFunctionType"))?.text.trim();
    if !matches!(
        function,
        "sum"
            | "diff"
            | "mul"
            | "div"
            | "mean"
            | "min"
            | "max"
            | "sqrt"
            | "abs"
            | "real"
            | "imag"
            | "conj"
            | "mod"
            | "inv"
            | "intensity"
            | "log10"
            | "dB"
            | "dB2amp"
            | "dB2pow"
            | "pow"
            | "exp"
    ) {
        return Err(unsupported(function));
    }
    let count = b
        .children
        .iter()
        .filter(|e| matches!(e.name.as_str(), "SimpleSource" | "ComplexSource" | "AveragedSource" | "KernelFilteredSource"))
        .count();
    if count == 0
        || (matches!(function, "diff" | "div") && count != 2)
        || (!matches!(function, "sum" | "diff" | "mul" | "div" | "mean" | "min" | "max") && count != 1)
    {
        return Err(invalid("invalid source count for pixel function"));
    }
    if let Some(transfer) = b.child("SourceTransferType") {
        crate::ops::parse_data_type(transfer.text.trim())?;
    }
    Ok(())
}
fn kernel_size(k: &xml::Element) -> Result<usize> {
    let size = k.child("Size").and_then(|e| e.text.trim().parse::<usize>().ok()).ok_or_else(|| invalid("invalid kernel size"))?;
    if size == 0 || size % 2 == 0 || size.checked_mul(size).is_none() {
        return Err(invalid("kernel size must be a positive odd number without dimension overflow"));
    }
    Ok(size)
}
fn validate_kernel(s: &xml::Element) -> Result<()> {
    let k = s.child("Kernel").ok_or_else(|| invalid("missing Kernel"))?;
    let size = kernel_size(k)?;
    let coefs = coefficients(k)?;
    if coefs.len() != size && coefs.len() != size * size {
        return Err(invalid("kernel coefficient count differs from size"));
    }
    if s.child("Function").is_some_and(|e| !matches!(e.text.trim(), "min" | "max" | "median" | "mode" | "stddev")) {
        return Err(unsupported("kernel function"));
    }
    Ok(())
}
fn coefficients(k: &xml::Element) -> Result<Vec<f64>> {
    let result = k
        .child("Coefs")
        .ok_or_else(|| invalid("missing kernel coefficients"))?
        .text
        .split_whitespace()
        .map(super::parse_number)
        .collect::<Result<Vec<_>>>()?;
    if result.iter().any(|v| !v.is_finite()) {
        return Err(invalid("nonfinite kernel coefficients"));
    }
    Ok(result)
}
// The arithmetic is shared with `gdal raster neighbors` ([`crate::ops::neighbors`]).
fn filter(
    input: &[f64],
    width: usize,
    height: usize,
    kernel: &xml::Element,
    nodata: Option<f64>,
    function: Option<&xml::Element>,
) -> Result<Vec<f64>> {
    use crate::ops::neighbors::{Kernel, NeighborMethod};
    let size = kernel_size(kernel)?;
    let coefs = coefficients(kernel)?;
    let normalized = kernel.attr("normalized").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let function = function.map(|f| NeighborMethod::parse(f.text.trim())).transpose()?.and_then(NeighborMethod::function);
    let k = Kernel { size, coefs, normalized, function };
    let input = input.iter().map(|v| *v as f32).collect::<Vec<_>>();
    let out = crate::ops::neighbors::filter(&input, width, height, &k, nodata.map(|v| v as f32));
    Ok(out.into_iter().map(f64::from).collect())
}
fn derived(element: &xml::Element, inputs: &[Vec<f64>], length: usize) -> Result<Vec<f64>> {
    let name = element.child("PixelFunctionType").ok_or_else(|| invalid("missing pixel function"))?.text.trim();
    let args = element.child("PixelFunctionArguments");
    let argument = |key: &str, default: f64| -> Result<f64> {
        args.and_then(|e| e.attr(key)).map(super::parse_number).transpose().map(|v| v.unwrap_or(default))
    };
    let k = argument("k", 0.)?;
    let power = if name == "pow" {
        args.and_then(|e| e.attr("power")).ok_or_else(|| invalid("pow requires power")).and_then(super::parse_number)?
    } else {
        1.
    };
    let fact = argument("fact", if name == "dB" { 20. } else { 1. })?;
    let base = argument("base", std::f64::consts::E)?;
    let factor = argument("k", 1.)?;
    let nodata = element.child("NoDataValue").map(|e| super::parse_number(&e.text)).transpose()?;
    let propagate = args.and_then(|e| e.attr("propagateNoData")).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if inputs.is_empty() {
        return Err(invalid("pixel function has no sources"));
    }
    if matches!(name, "diff" | "div") && inputs.len() != 2 {
        return Err(invalid("pixel function requires two sources"));
    }
    let mut output = Vec::new();
    fallible::reserve(&mut output, length, "a VRT derived output")?;
    let mut values = Vec::with_capacity(inputs.len() + 1);
    for i in 0..length {
        values.clear();
        values.extend(inputs.iter().map(|v| v[i]));
        let is_nodata = |v: f64| nodata.is_some_and(|nd| crate::ops::is_nodata(v, nd));
        if (matches!(name, "sum" | "mul" | "mean" | "min" | "max") && propagate || matches!(name, "diff" | "div"))
            && values.iter().any(|v| is_nodata(*v))
        {
            output.push(nodata.unwrap_or(f64::NAN));
            continue;
        }
        let first = values[0];
        if matches!(name, "sum" | "mul" | "mean" | "min" | "max") {
            values.retain(|v| !is_nodata(*v));
        } else if is_nodata(first) && !matches!(name, "real" | "imag" | "conj" | "mod" | "intensity" | "dB2amp" | "dB2pow") {
            output.push(first);
            continue;
        }
        if matches!(name, "min" | "max") && args.and_then(|e| e.attr("k")).is_some() && !k.is_nan() {
            values.push(k);
        }
        if values.is_empty() {
            output.push(match name {
                "sum" => k,
                "mul" => factor,
                _ => nodata.unwrap_or(0.),
            });
            continue;
        }
        let result = match name {
            "sum" => values.iter().sum::<f64>() + k,
            "diff" => first - values[1],
            "mul" => values.iter().product::<f64>() * factor,
            "div" => {
                if values[1] == 0. {
                    f64::INFINITY
                } else {
                    first / values[1]
                }
            }
            "mean" => values.iter().sum::<f64>() / values.len() as f64,
            "min" => values.iter().copied().fold(f64::INFINITY, f64::min),
            "max" => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            "sqrt" => first.sqrt(),
            "mod" => first.abs(),
            "real" | "conj" => first,
            "imag" => 0.,
            "inv" => {
                if first == 0. {
                    f64::INFINITY
                } else {
                    factor / first
                }
            }
            "intensity" => first * first,
            "log10" => first.abs().log10(),
            "dB" => fact * first.abs().log10(),
            "dB2amp" => 10f64.powf(first / 20.),
            "dB2pow" => 10f64.powf(first / 10.),
            "pow" => first.powf(power),
            "exp" => base.powf(first * fact),
            _ => return Err(unsupported(name)),
        };
        output.push(result);
    }
    Ok(output)
}

fn serialize_gcps(options: &WarpOptions) -> Result<String> {
    use crate::ops::gcp::{GcpMethod, GcpTransformer};
    let transformer = if let Some(h) = options.homography {
        GcpTransformer::from_homography(h)?
    } else {
        GcpTransformer::new(&options.gcps, options.gcp_method, options.order)?
    };
    if let GcpTransformer::Homography(h) = transformer {
        return Ok(format!(
            "<SrcHomographyTransformer><HomographyTransformer><Homography>{}</Homography></HomographyTransformer></SrcHomographyTransformer>",
            h.0.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",")
        ));
    }
    let points = options
        .gcps
        .iter()
        .map(|g| format!("<GCP Pixel=\"{}\" Line=\"{}\" X=\"{}\" Y=\"{}\" Z=\"{}\"/>", g.pixel, g.line, g.x, g.y, g.z))
        .collect::<String>();
    if options.gcp_method == GcpMethod::Tps {
        return Ok(format!(
            "<SrcTPSTransformer><TPSTransformer><Reversed>0</Reversed><GCPList>{points}</GCPList></TPSTransformer></SrcTPSTransformer>"
        ));
    }
    let order = if options.order == 0 { if options.gcps.len() >= 6 { 2 } else { 1 } } else { options.order };
    Ok(format!(
        "<SrcGCPTransformer><GCPTransformer><Order>{order}</Order><Reversed>0</Reversed><GCPList>{points}</GCPList></GCPTransformer></SrcGCPTransformer>"
    ))
}

fn serialize_rpc(rpc: &crate::ops::rpc::Rpc, options: &crate::ops::rpc::RpcOptions) -> Result<String> {
    let scalars = [
        ("ERR_BIAS", rpc.err_bias),
        ("ERR_RAND", rpc.err_rand),
        ("LINE_OFF", rpc.line_off),
        ("SAMP_OFF", rpc.samp_off),
        ("LAT_OFF", rpc.lat_off),
        ("LONG_OFF", rpc.long_off),
        ("HEIGHT_OFF", rpc.height_off),
        ("LINE_SCALE", rpc.line_scale),
        ("SAMP_SCALE", rpc.samp_scale),
        ("LAT_SCALE", rpc.lat_scale),
        ("LONG_SCALE", rpc.long_scale),
        ("HEIGHT_SCALE", rpc.height_scale),
        ("MIN_LONG", rpc.min_long),
        ("MIN_LAT", rpc.min_lat),
        ("MAX_LONG", rpc.max_long),
        ("MAX_LAT", rpc.max_lat),
    ];
    let mut metadata = scalars.iter().map(|(key, value)| format!("<MDI key=\"{key}\">{value}</MDI>")).collect::<String>();
    for (key, values) in [
        ("LINE_NUM_COEFF", rpc.line_num_coeff),
        ("LINE_DEN_COEFF", rpc.line_den_coeff),
        ("SAMP_NUM_COEFF", rpc.samp_num_coeff),
        ("SAMP_DEN_COEFF", rpc.samp_den_coeff),
    ] {
        metadata += &format!("<MDI key=\"{key}\">{}</MDI>", values.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" "));
    }
    let mut extra = String::new();
    if let Some(dem) = &options.dem {
        let path = if crate::vfs::Location::parse(dem).is_local() {
            std::fs::canonicalize(dem)?.to_string_lossy().into_owned()
        } else {
            dem.clone()
        };
        extra += &format!(
            "<DEMPath>{}</DEMPath><DEMApplyVDatumShift>{}</DEMApplyVDatumShift><DEMInterpolation>{}</DEMInterpolation>",
            xml::escape(&path),
            options.dem_apply_vdatum_shift,
            match options.dem_interpolation {
                crate::ops::rpc::DemInterpolation::Near => "near",
                crate::ops::rpc::DemInterpolation::Bilinear => "bilinear",
                crate::ops::rpc::DemInterpolation::Cubic => "cubic",
            }
        );
    }
    if let Some(v) = options.dem_missing_value {
        extra += &format!("<DEMMissingValue>{v}</DEMMissingValue>");
    }
    if let Some(v) = &options.dem_srs {
        extra += &format!("<DEMSRS>{}</DEMSRS>", xml::escape(v));
    }
    Ok(format!(
        "<SrcRPCTransformer><RPCTransformer><Reversed>0</Reversed><HeightOffset>{}</HeightOffset><HeightScale>{}</HeightScale><PixErrThreshold>{}</PixErrThreshold>{extra}<Metadata>{metadata}</Metadata></RPCTransformer></SrcRPCTransformer>",
        options.height.or(rpc.height_default).unwrap_or(0.),
        options.height_scale,
        options.pixel_error_threshold.unwrap_or(0.1)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RasterDataset;

    fn raster() -> RasterDataset {
        crate::ops::build_raster(
            Grid { width: 5, height: 5, geo_transform: [0., 1., 0., 5., 0., -1.] },
            vec![(0..25).map(f64::from).collect()],
            DataType::F64,
            None,
            &crate::crs::SpatialRef::default(),
            crate::ops::convert_value,
        )
        .unwrap()
    }
    fn document(band: &str) -> String {
        format!("<VRTDataset rasterXSize=\"5\" rasterYSize=\"5\"><GeoTransform>0,1,0,5,0,-1</GeoTransform>{band}</VRTDataset>")
    }
    fn sources() -> HashMap<String, LazyRaster> {
        HashMap::from([("source.tif".into(), LazyRaster::from(raster()))])
    }

    #[cfg(windows)]
    #[test]
    fn relative_vrt_reads_back_through_mixed_separator_path() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("unit");
        let library = unit.join("library");
        let out = unit.join("out");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        crate::write_raster_dataset(&raster(), library.join("a.tif").to_str().unwrap(), &Default::default()).unwrap();
        let source = "<SimpleSource><SourceFilename relativeToVRT=\"1\">../library/a.tif</SourceFilename><SourceBand>1</SourceBand>\
            <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"5\" ySize=\"5\"/><DstRect xOff=\"0\" yOff=\"0\" xSize=\"5\" ySize=\"5\"/></SimpleSource>";
        std::fs::write(out.join("c.vrt"), document(&format!("<VRTRasterBand dataType=\"Float64\">{source}</VRTRasterBand>"))).unwrap();
        // A forward-slash root joined to a backslash tail, as callers build when they append a native
        // relative path to a normalized directory.
        let mixed = format!(r"{}\out\c.vrt", unit.to_string_lossy().replace('\\', "/"));
        let mut lazy = LazyRaster::open(&mixed).unwrap();
        assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
    }

    #[cfg(remote)]
    #[test]
    fn remote_vrt_refuses_local_sources() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host.tif");
        crate::write_raster_dataset(&raster(), host.to_str().unwrap(), &Default::default()).unwrap();
        let text = document(&format!("<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>", simple_source(&host, "1", None)));
        let local = dir.path().join("local.vrt");
        std::fs::write(&local, &text).unwrap();
        assert_eq!(
            open_virtual_raster(local.to_str().unwrap()).unwrap().read().unwrap().raster.data.to_f64_vec(),
            raster().raster.data.to_f64_vec()
        );
        let (server, _) = crate::http::test_server(text.into_bytes());
        for suffix in ["", "?token=synthetic", "#fragment"] {
            let path = format!("{server}/remote.vrt{suffix}");
            let result = open_virtual_raster(&path).and_then(|mut raster| raster.read());
            assert!(result.is_err(), "a directly opened remote VRT must not read a host file");
            for result in [crate::open_raster(&path).map(|_| ()), crate::open(&path).map(|_| ())] {
                let error = result.expect_err("an eager open must retain the remote source policy").to_string();
                assert!(error.contains("local files"), "{error}");
            }
        }
        assert!(crate::stac::AssetReadPolicy::current().is_none());
    }

    #[test]
    fn eager_budget_bounds_the_eager_sources_a_vrt_holds_together() {
        let dir = tempfile::tempdir().unwrap();
        let (left, right) = (dir.path().join("left.asc"), dir.path().join("right.asc"));
        for path in [&left, &right] {
            crate::write_raster_dataset(&raster(), path.to_str().unwrap(), &Default::default()).unwrap();
        }
        let one = crate::open_raster_lazy(left.to_str().unwrap()).unwrap();
        assert!(!one.is_lazy(), "AAIGrid is read eagerly");
        let one = u64::try_from(crate::declared::lazy_declared_bytes(&one)).unwrap();
        let source = |path: &Path, x: usize| {
            simple_source(path, "1", Some([0, 0, 5, 5])).replace("<DstRect xOff=\"0\"", &format!("<DstRect xOff=\"{x}\""))
        };
        let band = format!("<VRTRasterBand dataType=\"Float64\">{}{}</VRTRasterBand>", source(&left, 0), source(&right, 5));
        let vrt = dir.path().join("mosaic.vrt");
        std::fs::write(&vrt, document(&band).replace("rasterXSize=\"5\"", "rasterXSize=\"10\"")).unwrap();
        let read = |budget: &crate::declared::EagerBudget| {
            let mut r = open_virtual_raster_with_eager_budget(vrt.to_str().unwrap(), Some(budget)).unwrap();
            let values = r.read().unwrap().raster.data.to_f64_vec();
            (r, values)
        };
        // Room for both: both stay open, holding their bytes until the VRT closes.
        let roomy = crate::declared::EagerBudget::new(4 * one, "TEST_BUDGET");
        let (reader, expected) = read(&roomy);
        assert_eq!(roomy.available(), 2 * one);
        drop(reader);
        assert_eq!(roomy.available(), 4 * one);
        // Room for one and a half: the second source closes the first, so one is held at a time.
        let tight = crate::declared::EagerBudget::new(one + one / 2, "TEST_BUDGET");
        let (reader, values) = read(&tight);
        assert_eq!(values, expected);
        assert_eq!(tight.available(), one / 2);
        drop(reader);
        assert_eq!(tight.available(), one + one / 2);
    }

    #[test]
    fn implicit_overviews_wait_for_room_under_a_held_eager_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (left, right) = (dir.path().join("left.asc"), dir.path().join("right.asc"));
        for path in [&left, &right] {
            crate::write_raster_dataset(&raster(), path.to_str().unwrap(), &Default::default()).unwrap();
        }
        // The first source's `.ovr` gives the VRT its implicit level.
        let external = crate::ops::overview::OverviewOptions { external: true, levels: vec![2], ..Default::default() };
        crate::ops::overview::add_overviews(left.to_str().unwrap(), &external).unwrap();
        let one = u64::try_from(crate::declared::lazy_declared_bytes(&crate::open_raster_lazy(left.to_str().unwrap()).unwrap())).unwrap();
        let source = |path: &Path, x: usize| {
            simple_source(path, "1", Some([0, 0, 5, 5])).replace("<DstRect xOff=\"0\"", &format!("<DstRect xOff=\"{x}\""))
        };
        let band = format!("<VRTRasterBand dataType=\"Float64\">{}{}</VRTRasterBand>", source(&left, 0), source(&right, 5));
        let vrt = dir.path().join("mosaic.vrt");
        std::fs::write(&vrt, document(&band).replace("rasterXSize=\"5\"", "rasterXSize=\"10\"")).unwrap();
        // Room for one source: reading the right half keeps the right source open.
        let budget = crate::declared::EagerBudget::new(one + one / 2, "TEST_BUDGET");
        let mut r = open_virtual_raster_with_eager_budget(vrt.to_str().unwrap(), Some(&budget)).unwrap();
        r.read_window(Window::new(5, 0, 5, 5), &WindowOptions { bands: vec![1], overview: None }).unwrap();
        // Listing the levels needs the left source, which does not fit: nothing is listed yet, and
        // the empty listing is not kept.
        assert!(r.overviews().is_empty());
        // Once the left source is open (closing the right one), the level is listed.
        r.read_window(Window::new(0, 0, 5, 5), &WindowOptions { bands: vec![1], overview: None }).unwrap();
        assert_eq!(r.overviews(), [(6, 3)]);
        drop(r);
        // Held by another reader sharing the budget: this reader holds nothing, and the listing
        // still waits until the budget has room.
        let other = budget.hold(one);
        let r = open_virtual_raster_with_eager_budget(vrt.to_str().unwrap(), Some(&budget)).unwrap();
        assert!(r.overviews().is_empty());
        drop(other);
        assert_eq!(r.overviews(), [(6, 3)]);
        // Refused by another bound while the budget is held: an open failure like any other,
        // listed empty for good.
        let other = budget.hold(1);
        let r = open_virtual_raster_with_eager_budget(vrt.to_str().unwrap(), Some(&budget)).unwrap();
        crate::config::with_options(&[(crate::declared::MAX_DECLARED_BYTES_OPTION, "8")], || assert!(r.overviews().is_empty()));
        drop(other);
        assert!(r.overviews().is_empty());
    }

    #[test]
    fn stac_asset_names_ending_in_vrt_keep_selector_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.tif");
        crate::write_raster_dataset(&raster(), source.to_str().unwrap(), &Default::default()).unwrap();
        let vrt = dir.path().join("source.vrt");
        std::fs::write(
            &vrt,
            document(&format!("<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>", simple_source(&source, "1", None))),
        )
        .unwrap();
        let item = dir.path().join("item.json");
        std::fs::write(
            &item,
            serde_json::to_vec(&serde_json::json!({
                "type": "Feature", "stac_version": "1.0.0", "assets": {"dem.vrt": {"href": "source.vrt"}}
            }))
            .unwrap(),
        )
        .unwrap();
        for selector in [format!("STAC:\"{}\":dem.vrt", item.display()), format!("{}!dem.vrt", item.display())] {
            let actual = crate::open_raster(&selector).unwrap();
            assert_eq!(actual.raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
            let crate::Dataset::Raster(actual) = crate::open(&selector).unwrap() else { panic!("expected a raster") };
            assert_eq!(actual.raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_raw_vrt_cannot_use_opaque_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host.raw");
        std::fs::write(&host, [7_u8; 4]).unwrap();
        let text = format!(
            "<VRTDataset rasterXSize=\"2\" rasterYSize=\"2\"><VRTRasterBand dataType=\"Byte\" band=\"1\" subClass=\"VRTRawRasterBand\">\
            <SourceFilename relativeToVRT=\"0\">{}</SourceFilename><ImageOffset>0</ImageOffset><PixelOffset>1</PixelOffset>\
            <LineOffset>2</LineOffset></VRTRasterBand></VRTDataset>",
            host.display()
        );
        let (server, _) = crate::http::test_server(text.into_bytes());
        let path = format!("{server}/raw.vrt");
        assert!(crate::open_raster(&path).is_err());
        assert!(crate::open(&path).is_err());
        #[cfg(feature = "gdal")]
        for name in
            [path.clone(), format!("{path}?token=synthetic"), format!("{path}#fragment"), format!("/vsizip/{{{server}/raw.zip}}/raw.vrt")]
        {
            let result: Result<()> = crate::dataset::gdal_fallback(&name, Err(Error::Unsupported("VRT: VRTRawRasterBand".into())), |_| {
                panic!("a remote VRT must not be retried through an opaque source parser")
            });
            assert!(result.is_err());
        }
    }

    #[cfg(all(remote, feature = "gdal"))]
    #[test]
    fn remote_vrt_content_cannot_use_opaque_fallback_under_other_names() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("host.raw");
        std::fs::write(&raw, [7_u8; 4]).unwrap();
        let xml = format!(
            "<VRTDataset rasterXSize=\"2\" rasterYSize=\"2\"><VRTRasterBand dataType=\"Byte\" band=\"1\" subClass=\"VRTRawRasterBand\"><SourceFilename>{}</SourceFilename><ImageOffset>0</ImageOffset><PixelOffset>1</PixelOffset><LineOffset>2</LineOffset></VRTRasterBand></VRTDataset>",
            raw.display()
        );
        for prefix in [String::new(), format!("<?xml version=\"1.0\"?><!--{}-->", " ".repeat(2048))] {
            let (server, _) = crate::http::test_server(format!("{prefix}{xml}").into_bytes());
            for name in ["raw", "raw.tif", "raw.dat"] {
                let path = format!("{server}/{name}");
                for result in [
                    crate::open_raster(&path).map(|_| ()),
                    crate::open(&path).map(|_| ()),
                    crate::LazyRaster::open(&path).and_then(|mut r| r.read()).map(|_| ()),
                ] {
                    assert!(result.is_err(), "remote VRT content must never read a host raw file through GDAL");
                }
                let result: Result<()> =
                    crate::dataset::gdal_fallback(&path, Err(Error::Unsupported("native document refusal".into())), |_| {
                        panic!("remote XML retried through GDAL")
                    });
                assert!(result.is_err());
            }
        }
    }

    #[cfg(remote)]
    #[test]
    #[cfg(feature = "netcdf-hdf5")]
    fn remote_vrt_subdatasets_read_public_backing_files() {
        let bytes = crate::memory::write_raster_bytes(&raster(), "source.nc", &Default::default()).unwrap();
        let (source, seen) = crate::http::test_server(bytes);
        let selector = format!("NETCDF:\"{source}/source.nc\":Band1");
        let text =
            document(&format!("<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>", simple_source(Path::new(&selector), "1", None)));
        let (server, _) = crate::http::test_server(text.into_bytes());
        crate::config::with_options(&[("GDAL_HTTP_HEADERS", ""), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            let mut opened = open_virtual_raster(&format!("{server}/public.vrt")).unwrap();
            assert!(seen.lock().unwrap().is_empty());
            assert_eq!(opened.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
            assert!(!seen.lock().unwrap().is_empty());
        });
    }

    #[cfg(remote)]
    #[test]
    fn remote_vrt_xml_is_bounded() {
        use std::io::Write;
        let mut bytes = document("<VRTRasterBand dataType=\"Byte\"/>").into_bytes();
        bytes.resize((64 << 20) + 1, b' ');
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        archive
            .start_file("large.vrt", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated))
            .unwrap();
        archive.write_all(&bytes).unwrap();
        let archive = archive.finish().unwrap().into_inner();
        let (server, seen) = crate::http::test_server(bytes);
        let error = open_virtual_raster(&format!("{server}/large.vrt")).unwrap_err().to_string();
        assert!(error.contains("67108864"), "{error}");
        for directory in ["collections", "search"] {
            let path = format!("{server}/{directory}/large.vrt");
            for result in [crate::open_raster(&path).map(|_| ()), crate::open(&path).map(|_| ())] {
                let error = result.expect_err("STAC-looking paths must retain the VRT cap").to_string();
                assert!(error.contains("67108864"), "{error}");
            }
        }
        assert!(seen.lock().unwrap().iter().all(Option::is_some), "VRT locations must use the bounded range reader, not an API request");
        let (server, _) = crate::http::test_server(archive);
        let error = open_virtual_raster(&format!("/vsizip/{{{server}/archive.zip}}/large.vrt")).unwrap_err().to_string();
        assert!(error.contains("67108864"), "{error}");
    }

    #[cfg(remote)]
    #[test]
    fn public_remote_vrt_stays_lazy() {
        for suffix in ["", "?token=synthetic", "#fragment"] {
            let pixels = crate::memory::write_raster_bytes(&raster(), "source.tif", &Default::default()).unwrap();
            let (source, seen) = crate::http::test_server(pixels);
            let text = document(&format!(
                "<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>",
                simple_source(Path::new(&format!("{source}/source.tif")), "1", None)
            ));
            let (server, _) = crate::http::test_server(text.into_bytes());
            crate::config::with_options(&[("GDAL_HTTP_HEADERS", ""), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
                let mut opened = crate::open_raster_lazy(&format!("{server}/public.vrt{suffix}")).unwrap();
                assert!(seen.lock().unwrap().is_empty(), "opening the VRT must not fetch source pixels");
                assert_eq!(opened.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
                assert!(!seen.lock().unwrap().is_empty());
                assert!(crate::stac::AssetReadPolicy::current().is_none());
            });
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_vrt_content_named_as_json_never_reads_host_sources() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host.tif");
        crate::write_raster_dataset(&raster(), host.to_str().unwrap(), &Default::default()).unwrap();
        let xml = document(&format!("<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>", simple_source(&host, "1", None)));
        let mut documents: Vec<Vec<u8>> =
            [xml.clone(), format!("<?xml version=\"1.0\"?><!--{}-->{xml}", " ".repeat(32768)), xml.replace("VRTDataset", "vrtdataset")]
                .into_iter()
                .map(String::into_bytes)
                .collect();
        for little in [true, false] {
            let mut bytes = if little { vec![0xff, 0xfe] } else { vec![0xfe, 0xff] };
            bytes.extend(
                format!("<?xml version=\"1.0\" encoding=\"UTF-16\"?>{xml}")
                    .encode_utf16()
                    .flat_map(|unit| if little { unit.to_le_bytes() } else { unit.to_be_bytes() }),
            );
            documents.push(bytes);
        }
        for bytes in documents {
            let (server, _) = crate::http::test_server(bytes);
            for consent in ["NO", "YES"] {
                crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", consent)], || {
                    for name in ["data.json", "collections/data.json"] {
                        let result = crate::open(&format!("{server}/{name}"));
                        assert!(result.is_err(), "remote non-STAC bytes must not reach a host-file VRT reader");
                    }
                });
            }
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_vrt_requires_cloud_consent() {
        let pixels = crate::memory::write_raster_bytes(&raster(), "source.tif", &Default::default()).unwrap();
        let (store, seen) = crate::http::test_server(pixels);
        let text = document(&format!(
            "<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>",
            simple_source(Path::new("s3://private/source.tif"), "1", None)
        ));
        let (server, _) = crate::http::test_server(text.into_bytes());
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_S3_ENDPOINT", &store),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || {
                let mut opened = open_virtual_raster(&format!("{server}/public.vrt")).unwrap();
                assert!(opened.overviews().is_empty());
                let error = opened.read().unwrap_err().to_string();
                assert!(error.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS"), "{error}");
                assert!(seen.lock().unwrap().is_empty(), "a forbidden source must receive no request");
                crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || {
                    assert_eq!(opened.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
                });
                assert!(opened.read().is_err(), "revoking consent must also refuse cached sources");
                assert!(crate::stac::AssetReadPolicy::current().is_none());
            },
        );
    }

    #[cfg(remote)]
    #[test]
    fn cloud_vrt_documents_keep_credential_consent() {
        crate::config::with_options(
            &[("GDAL_HTTP_HEADERS", "Authorization: test-secret"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                for (document, base) in [
                    ("gs://private/root.vrt", "https://storage.googleapis.com/private/root.vrt"),
                    ("/vsigs/private/root.vrt", "https://storage.googleapis.com/private/root.vrt"),
                    ("https://chosen.example/root.vrt", "https://redirected.example/root.vrt"),
                ] {
                    let bytes = self::document("<VRTRasterBand dataType=\"Byte\"/>").into_bytes();
                    let policy = crate::stac::AssetReadPolicy::for_document(document).unwrap();
                    policy.as_ref().unwrap().observe_response(document, base);
                    let raster = open_vrt_document(bytes, base, policy, None).unwrap();
                    let _scope = raster.enter_asset_read().unwrap();
                    for source in [resolve_reference(base, "source.tif", true), resolve_reference(document, "source.tif", true)] {
                        let result = crate::stac::AssetReadPolicy::nested(&source);
                        assert!(
                            matches!(result, Err(Error::InvalidArgument(ref text)) if text.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS")),
                            "a cloud or redirected document must not gain ordinary HTTP credential exemptions"
                        );
                    }
                }
                let policy = crate::stac::AssetReadPolicy::for_document("https://public.example/root.vrt").unwrap().unwrap();
                let _scope = policy.enter().unwrap();
                assert!(crate::stac::AssetReadPolicy::nested("https://public.example/source.tif").is_ok());
            },
        );
    }

    #[test]
    fn supplied_vrt_documents_resolve_only_within_the_map() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host.tif");
        crate::write_raster_dataset(&raster(), host.to_str().unwrap(), &Default::default()).unwrap();
        let tif = crate::memory::write_raster_bytes(&raster(), "source.tif", &Default::default()).unwrap();
        let simple = |name: &str| {
            document(&format!(
                "<VRTRasterBand dataType=\"Float64\"><SimpleSource><SourceFilename>{}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>",
                xml::escape_filename(name)
            ))
        };
        let expected = raster().raster.data.to_f64_vec();
        let bytes = |text: String| SuppliedSource::Bytes(text.into_bytes());

        // A nested VRT naming a host file is refused, as the outer document would be.
        let map = HashMap::from([("inner.vrt".to_string(), bytes(simple(host.to_str().unwrap())))]);
        let error = VirtualRaster::open_supplied(&simple("inner.vrt"), &map).unwrap_err().to_string();
        assert!(error.contains("supplied"), "{error}");

        // A nested VRT naming a mapped source reads that source.
        let map = HashMap::from([
            ("inner.vrt".to_string(), bytes(simple("source.tif"))),
            ("source.tif".to_string(), SuppliedSource::Bytes(tif.clone())),
            ("unreferenced.tif".to_string(), SuppliedSource::Bytes(b"not a raster".to_vec())),
        ]);
        let mut opened = VirtualRaster::open_supplied(&simple("inner.vrt"), &map).unwrap();
        assert_eq!(opened.read().unwrap().raster.data.to_f64_vec(), expected);

        // Cycles and deep nesting stop.
        let map = HashMap::from([("a.vrt".to_string(), bytes(simple("b.vrt"))), ("b.vrt".to_string(), bytes(simple("a.vrt")))]);
        assert!(VirtualRaster::open_supplied(&simple("a.vrt"), &map).unwrap_err().to_string().contains("references itself"));
        let mut map: HashMap<_, _> =
            (0..=SUPPLIED_VRT_DEPTH).map(|i| (format!("{i}.vrt"), bytes(simple(&format!("{}.vrt", i + 1))))).collect();
        map.insert(format!("{}.vrt", SUPPLIED_VRT_DEPTH + 1), SuppliedSource::Bytes(tif.clone()));
        assert!(matches!(VirtualRaster::open_supplied(&simple("0.vrt"), &map), Err(Error::ResourceLimit(_))));

        // Documents of formats that name other datasets are not opened from supplied bytes.
        let item = format!(
            r#"{{"type":"Feature","stac_version":"1.0.0","id":"x","geometry":null,"properties":{{"datetime":null}},"links":[],"assets":{{"data":{{"href":"{}"}}}}}}"#,
            host.to_str().unwrap()
        );
        let map = HashMap::from([("item.json".to_string(), bytes(item))]);
        let error = VirtualRaster::open_supplied(&simple("item.json"), &map).unwrap_err().to_string();
        assert!(error.contains("STAC"), "{error}");
        let map = HashMap::from([("x.vrt".to_string(), SuppliedSource::Bytes(b"<not a VRT".to_vec()))]);
        assert!(VirtualRaster::open_supplied(&simple("x.vrt"), &map).unwrap_err().to_string().contains("VRT document"));
    }

    #[test]
    fn source_maps_are_a_closed_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host.tif");
        crate::write_raster_dataset(&raster(), host.to_str().unwrap(), &Default::default()).unwrap();
        for name in [host.to_str().unwrap(), "host.tif", "../host.tif", "https://127.0.0.1:1/private.tif", "s3://bucket/private.tif"] {
            let text = document(&format!(
                "<VRTRasterBand dataType=\"Float64\"><SimpleSource><SourceFilename>{}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>",
                xml::escape_filename(name)
            ));
            let parsed = VirtualRaster::from_xml(&text).unwrap();
            assert!(parsed.clone().into_lazy(dir.path(), HashMap::new()).unwrap_err().to_string().contains("supplied"));
            let mut mapped = parsed.into_lazy(dir.path(), HashMap::from([(name.into(), LazyRaster::from(raster()))])).unwrap();
            assert_eq!(mapped.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
        }
        let mask = document(&format!(
            "<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand><MaskBand><VRTRasterBand dataType=\"Byte\"><SimpleSource><SourceFilename>unmapped-mask.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></MaskBand>",
            source("SimpleSource", "")
        ));
        assert!(
            VirtualRaster::from_xml(&mask).unwrap().into_lazy(dir.path(), sources()).unwrap_err().to_string().contains("unmapped-mask")
        );
    }

    #[test]
    fn independent_dem_references_require_supplied_sources() {
        let root = xml::parse("<VRTDataset><GDALWarpOptions><Transformer><RPCTransformer><DEMPath>private-dem.tif</DEMPath></RPCTransformer></Transformer></GDALWarpOptions></VRTDataset>").unwrap();
        assert!(super::super::validate_supplied_sources(&root, &sources()).unwrap_err().to_string().contains("private-dem"));
        let supplied = HashMap::from([("private-dem.tif".into(), LazyRaster::from(raster()))]);
        super::super::validate_supplied_sources(&root, &supplied).unwrap();
    }
    fn source(tag: &str, extra: &str) -> String {
        format!("<{tag}><SourceFilename>source.tif</SourceFilename><SourceBand>1</SourceBand>{extra}</{tag}>")
    }

    #[test]
    fn oversized_declared_blocks_fail_before_opening_sources() {
        let xml = r#"<VRTDataset rasterXSize="1000000" rasterYSize="1000000" subClass="VRTWarpedDataset"><GeoTransform>0,1,0,1,0,-1</GeoTransform><VRTRasterBand dataType="Float64"/><BlockXSize>1000000</BlockXSize><BlockYSize>1000000</BlockYSize><GDALWarpOptions><SourceDataset>must-not-be-opened.tif</SourceDataset><BandList><BandMapping src="1" dst="1"/></BandList></GDALWarpOptions></VRTDataset>"#;
        let mut raster = VirtualRaster::from_xml(xml).unwrap().into_lazy_with_files(Path::new(""), HashMap::new()).unwrap();
        let error = raster.read_window(Window::new(0, 0, 1, 1), &Default::default()).unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)));
        assert!(error.to_string().contains("8 million samples"));
    }

    #[test]
    fn vrt_written_by_strips_is_the_vrt_read_whole() {
        // A mosaic of two GeoTIFFs, side by side, with dataset and band metadata: written by
        // strips, as `LazyRaster::write` writes a source read by window, it is the file the
        // whole mosaic is written as.
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let rgb = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/resampled_reads/rgb_mask.tif");
        let band = |b: usize| {
            let source = |x: usize| {
                format!(
                    "<SimpleSource><SourceFilename relativeToVRT=\"0\">{rgb}</SourceFilename><SourceBand>{b}</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/>\
                     <DstRect xOff=\"{x}\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/></SimpleSource>"
                )
            };
            format!(
                "<VRTRasterBand dataType=\"Byte\" band=\"{b}\"><Metadata><MDI key=\"STATISTICS_MAXIMUM\">238</MDI></Metadata>\
                 {}{}</VRTRasterBand>",
                source(0),
                source(64)
            )
        };
        let vrt = at("mosaic.vrt");
        std::fs::write(
            &vrt,
            format!(
                "<VRTDataset rasterXSize=\"128\" rasterYSize=\"48\"><GeoTransform>500000, 30, 0, 4100000, 0, -30</GeoTransform>\
                 <Metadata><MDI key=\"AREA_OR_POINT\">Area</MDI><MDI key=\"TIFFTAG_ARTIST\">mosaic</MDI></Metadata>{}</VRTDataset>",
                (1..=3).map(band).collect::<String>()
            ),
        )
        .unwrap();
        let mut src = open_virtual_raster(&vrt).unwrap();
        assert!(src.reads_by_window());
        let options = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Cog), ..Default::default() };
        let (whole, strips) = (at("whole.tif"), at("strips.tif"));
        crate::write_raster_dataset(&src.read().unwrap(), &whole, &options).unwrap();
        src.write(&strips, &options).unwrap();
        assert!(std::fs::read(&whole).unwrap() == std::fs::read(&strips).unwrap());

        // Sources resampled other than by nearest neighbour, VRT sources and files read whole
        // are read whole: a window of them is not always the whole read's.
        let one = |file: &str, size: usize, resampling: &str| {
            format!(
                "<VRTDataset rasterXSize=\"{size}\" rasterYSize=\"{size}\"><VRTRasterBand dataType=\"Byte\" band=\"1\">\
                 <ComplexSource resampling=\"{resampling}\"><SourceFilename relativeToVRT=\"0\">{file}</SourceFilename>\
                 <SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{size}\" ySize=\"{size}\"/></ComplexSource></VRTRasterBand></VRTDataset>"
            )
        };
        let reads_by_window = |xml: String| {
            let path = at("one.vrt");
            std::fs::write(&path, xml).unwrap();
            open_virtual_raster(&path).unwrap().reads_by_window()
        };
        assert!(reads_by_window(one(rgb, 20, "nearest")));
        assert!(!reads_by_window(one(rgb, 20, "lanczos")));
        assert!(!reads_by_window(one(&vrt, 20, "nearest")));
        // Unverified / missing PNG paths do not blindly claim window-read support (Adam7 PNGs are
        // decoded whole); local PNGs are checked via their 29-byte IHDR interlace byte.
        assert!(!reads_by_window(one("/elsewhere/image.png", 20, "nearest")));
        let plain_png = at("plain.png");
        {
            let mut enc = png::Encoder::new(std::fs::File::create(&plain_png).unwrap(), 8, 8);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[42u8; 64]).unwrap();
        }
        assert!(reads_by_window(one(&plain_png, 20, "nearest")));
        // Build a minimal Adam7 interlaced 1x1 grayscale PNG (IHDR interlace byte = 1).
        let adam7_png = at("adam7.png");
        {
            use std::io::Write;
            fn png_chunk(kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
                out.extend((data.len() as u32).to_be_bytes());
                out.extend(kind);
                out.extend(data);
                let mut crc = 0xffff_ffffu32;
                for &b in kind.iter().chain(data.iter()) {
                    crc ^= b as u32;
                    for _ in 0..8 {
                        crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
                    }
                }
                out.extend((!crc).to_be_bytes());
            }
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(&[0, 77]).unwrap();
            let idat = z.finish().unwrap();
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            png_chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 1], &mut bytes);
            png_chunk(b"IDAT", &idat, &mut bytes);
            png_chunk(b"IEND", &[], &mut bytes);
            std::fs::write(&adam7_png, bytes).unwrap();
        }
        assert!(!reads_by_window(one(&adam7_png, 20, "nearest")));
        // Unverified / missing JPEG paths and 4-component CMYK JPEGs do not claim window-read
        // support (CMYK falls back to whole-image decode); local baseline RGB JPEGs do.
        assert!(!reads_by_window(one("/elsewhere/image.jpg", 20, "nearest")));
        let rgb_jpg = at("rgb.jpg");
        {
            let rgb_raster = crate::drivers::common::make_raster(
                8,
                8,
                3,
                RasterData::U8(vec![120u8; 8 * 8 * 3]),
                [0., 1., 0., 8., 0., -1.],
                Default::default(),
                None,
            )
            .unwrap();
            crate::drivers::jpeg::write(&rgb_raster, Path::new(&rgb_jpg), Some("85"), false, &[]).unwrap();
        }
        assert!(reads_by_window(one(&rgb_jpg, 20, "nearest")));
        let cmyk_jpg = at("cmyk.jpg");
        {
            // Minimal SOI + SOF0 declaring 4 components (CMYK) + EOI: enough for header probe.
            let cmyk_bytes: [u8; 24] = [
                0xff, 0xd8, // SOI
                0xff, 0xc0, 0x00, 0x14, // SOF0, len=20
                8, 0, 8, 0, 8, 4, // 8-bit, 8x8, 4 components
                1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 4, 0x11, 0,
            ];
            std::fs::write(&cmyk_jpg, cmyk_bytes).unwrap();
        }
        assert!(!reads_by_window(one(&cmyk_jpg, 20, "nearest")));
        assert!(!reads_by_window(one("/elsewhere/image.webp", 20, "nearest")));
        // Supplied sources are judged by how they read: a GeoTIFF read in place does, a VRT
        // downsampling its own source by Lanczos does not.
        let supplied = |name: &str, source: LazyRaster| {
            let xml = one(name, 20, "nearest");
            let sources = HashMap::from([(name.to_string(), source)]);
            VirtualRaster::from_xml(&xml).unwrap().into_lazy(dir.path(), sources).unwrap().reads_by_window()
        };
        assert!(supplied("rgb", crate::open_raster_lazy(rgb).unwrap()));
        let nested = at("nested.vrt");
        std::fs::write(&nested, one(rgb, 20, "lanczos")).unwrap();
        assert!(!supplied("nested", open_virtual_raster(&nested).unwrap()));
        // A shared handle reads as the raster it shares does.
        assert!(!open_virtual_raster(&nested).unwrap().shared().reads_by_window());
        assert!(open_virtual_raster(&vrt).unwrap().shared().reads_by_window());
        assert!(supplied("nested", open_virtual_raster(&vrt).unwrap().shared()));
        assert!(!supplied("nested", open_virtual_raster(&nested).unwrap().shared()));
    }

    /// Writing a 3-band VRT over a wide RGB PNG whose raw strip exceeds `PngWindow`'s 16 MiB
    /// strip-cache cap must batch bands per strip so the PNG decoder opens once and decodes every
    /// scanline once (never reopening from row 0 for bands 2 and 3).
    #[test]
    fn vrt_write_over_wide_rgb_png_decodes_each_row_once() {
        use std::sync::atomic::Ordering;
        let (cols, rows) = (4096usize, 1536usize);
        // 4096 * 1536 * 3 = 18 MiB > PngWindow's 16 MiB MAX_STRIP_CACHE_BYTES.
        let mut rgb = Vec::with_capacity(cols * rows * 3);
        for r in 0..rows {
            let r_lo = (r & 0xff) as u8;
            let r_hi = ((r >> 4) & 0xff) as u8;
            for c in 0..cols {
                let c_lo = (c & 0xff) as u8;
                rgb.push(r_lo.wrapping_add(c_lo));
                rgb.push(r_hi.wrapping_add(c_lo.wrapping_mul(3)));
                rgb.push(r_lo ^ c_lo);
            }
        }
        let mut encoded = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut encoded, cols as u32, rows as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
        }
        let xml = format!(
            "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">\
             <GeoTransform>0, 1, 0, {rows}, 0, -1</GeoTransform>\
             {}</VRTDataset>",
            (1..=3)
                .map(|b| format!(
                    "<VRTRasterBand dataType=\"Byte\" band=\"{b}\">\
                     <SimpleSource><SourceFilename>wide.png</SourceFilename><SourceBand>{b}</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                     <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/></SimpleSource></VRTRasterBand>"
                ))
                .collect::<String>()
        );

        // 1. Real VRT write via LazyRaster::write to GeoTIFF (single 18 MiB strip > 16 MiB cache).
        let (png_lazy, opens, rows_decoded) = crate::drivers::png::open_lazy_png_bytes_instrumented(encoded.clone()).unwrap();
        let sources = HashMap::from([("wide.png".to_string(), png_lazy)]);
        let dir = tempfile::tempdir().unwrap();
        let out_tif = dir.path().join("wide_out.tif");
        let mut vrt = VirtualRaster::from_xml(&xml).unwrap().into_lazy_with_files(dir.path(), sources).unwrap();
        assert!(vrt.reads_by_window());
        vrt.write(out_tif.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        assert_eq!(opens.load(Ordering::Relaxed), 1, "PNG decoder must open only once during VRT write");
        assert_eq!(rows_decoded.load(Ordering::Relaxed), rows, "every PNG scanline must decode only once");

        let written = crate::open_raster(out_tif.to_str().unwrap()).unwrap();
        assert_eq!((written.raster.cols, written.raster.rows, written.raster.bands), (cols, rows, 3));
        let RasterData::U8(got) = &written.raster.data else { panic!("expected U8 output") };
        let n = cols * rows;
        for &(r, c) in &[(0usize, 0usize), (0, cols - 1), (rows / 2, cols / 2), (rows - 1, cols - 1)] {
            for b in 0..3 {
                assert_eq!(got[b * n + r * cols + c], rgb[(r * cols + c) * 3 + b], "mismatch at ({r},{c}) band {b}");
            }
        }

        // 2. Multi-strip VRT reads (three 512-row strips, each 6 MiB, and two 1536-row-equivalent
        //    strips via a 2-strip read) also keep decoder_opens == 1 and rows_decoded == rows.
        let (png_lazy2, opens2, rows_decoded2) = crate::drivers::png::open_lazy_png_bytes_instrumented(encoded).unwrap();
        let sources2 = HashMap::from([("wide.png".to_string(), png_lazy2)]);
        let mut vrt2 = VirtualRaster::from_xml(&xml).unwrap().into_lazy_with_files(dir.path(), sources2).unwrap();
        for y0 in (0..rows).step_by(512) {
            let h = 512.min(rows - y0);
            let strip = vrt2.read_window(Window::new(0, y0, cols, h), &WindowOptions::default()).unwrap();
            assert_eq!((strip.raster.cols, strip.raster.rows, strip.raster.bands), (cols, h, 3));
        }
        assert_eq!(opens2.load(Ordering::Relaxed), 1, "multi-strip VRT read must open PNG decoder once");
        assert_eq!(rows_decoded2.load(Ordering::Relaxed), rows, "multi-strip VRT read must decode every PNG row once");
    }

    /// The strip of scanlines a PNG source keeps for band-subset reads counts in the VRT's
    /// working set: a read that fits only without it gives it back and reads, and the VRT reports
    /// it as memory it retains.
    #[test]
    fn png_strip_cache_counts_in_the_vrt_working_set() {
        let (cols, rows) = (64usize, 256usize);
        let rgb: Vec<u8> = (0..cols * rows * 3).map(|i| (i % 251) as u8).collect();
        let mut encoded = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut encoded, cols as u32, rows as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
        }
        let xml = format!(
            "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">{}</VRTDataset>",
            (1..=3)
                .map(|b| format!(
                    "<VRTRasterBand dataType=\"Byte\" band=\"{b}\"><SimpleSource><SourceFilename>rgb.png</SourceFilename>\
                     <SourceBand>{b}</SourceBand></SimpleSource></VRTRasterBand>"
                ))
                .collect::<String>()
        );
        let (png_lazy, opens, _) = crate::drivers::png::open_lazy_png_bytes_instrumented(encoded).unwrap();
        let sources = HashMap::from([("rgb.png".to_string(), png_lazy)]);
        let dir = tempfile::tempdir().unwrap();
        let mut vrt = VirtualRaster::from_xml(&xml).unwrap().into_lazy_with_files(dir.path(), sources).unwrap();
        let band = |b: usize| WindowOptions { bands: vec![b], overview: None };
        // Band 1 of a 128-row strip: the PNG keeps the strip's three bands for the others.
        let strip = vrt.read_window(Window::new(0, 0, cols, 128), &band(1)).unwrap();
        let expected: Vec<f64> = (0..cols * 128).map(|i| f64::from((i * 3 % 251) as u8)).collect();
        assert_eq!(strip.raster.data.to_f64_vec(), expected);
        let strip_bytes = 128 * cols * 3;
        // The strip beyond one scanline (exactly that today; more if the buffer grew amortized).
        let retained = vrt.retained_bytes();
        assert!(retained >= strip_bytes - cols * 3, "{retained}");
        let expected_band = |b: usize, rows: std::ops::Range<usize>| -> Vec<f64> {
            rows.flat_map(|r| (0..cols).map(move |c| f64::from((((r * cols + c) * 3 + b - 1) % 251) as u8))).collect()
        };
        let opened = || opens.load(std::sync::atomic::Ordering::Relaxed);
        // Band 2 of the strip's last row, under a working set that fits the read alone: with the
        // strip counted it does not fit, so the strip is given back, and the row is read from the
        // scanline kept, without reopening the decoder.
        {
            let _limit = TestWorkingSetLimit::set(8 * 1024);
            let row = vrt.read_window(Window::new(0, 127, cols, 1), &band(2)).unwrap();
            assert_eq!(row.raster.data.to_f64_vec(), expected_band(2, 127..128));
        }
        assert_eq!(vrt.retained_bytes(), 0);
        assert_eq!(opened(), 1);
        // The strip read again once given back (the kept scanline is its last row): decoded anew
        // from the first row, every row right.
        let strip = vrt.read_window(Window::new(0, 0, cols, 128), &band(2)).unwrap();
        assert_eq!(strip.raster.data.to_f64_vec(), expected_band(2, 0..128));
        assert_eq!(opened(), 2);

        // Direct 1:1 SimpleSource pass-through needs only the 64-byte u8 output buffer (fitting at
        // limit 64), and is refused as soon as the limit drops below the read's own 64 bytes.
        {
            let _limit = TestWorkingSetLimit::set(64);
            let row = vrt.read_window(Window::new(0, 0, cols, 1), &band(2)).unwrap();
            assert_eq!(row.raster.data.to_f64_vec(), expected_band(2, 0..1));
        }
        let _limit = TestWorkingSetLimit::set(63);
        assert!(matches!(vrt.read_window(Window::new(0, 0, cols, 1), &band(2)), Err(Error::ResourceLimit(_))));
    }

    struct TestWorkingSetLimit(Option<usize>);
    impl TestWorkingSetLimit {
        fn set(limit: usize) -> Self {
            let previous = TEST_WORKING_SET_LIMIT.with(|cell| cell.replace(Some(limit)));
            Self(previous)
        }
    }
    impl Drop for TestWorkingSetLimit {
        fn drop(&mut self) {
            TEST_WORKING_SET_LIMIT.with(|cell| cell.set(self.0));
        }
    }

    struct CountingWindowSource {
        dataset: crate::RasterDataset,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        read_bands: std::sync::Arc<std::sync::Mutex<Vec<Vec<usize>>>>,
    }
    impl WindowSource for CountingWindowSource {
        fn overviews(&self) -> Vec<(usize, usize)> {
            Vec::new()
        }
        fn reads_by_window(&self) -> bool {
            true
        }
        fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.read_bands.lock().unwrap().push(bands.to_vec());
            Ok(crate::cog::cut(&self.dataset.raster, window, bands))
        }
    }

    type ReadBandsLog = std::sync::Arc<std::sync::Mutex<Vec<Vec<usize>>>>;

    fn counting_f64_source(
        cols: usize,
        rows: usize,
        bands: usize,
    ) -> (LazyRaster, std::sync::Arc<std::sync::atomic::AtomicUsize>, ReadBandsLog) {
        let mut data = Vec::with_capacity(cols * rows * bands);
        for b in 0..bands {
            for r in 0..rows {
                for c in 0..cols {
                    data.push((b as f64 + 1.0) * 100.0 + (r * cols + c) as f64 * 0.25);
                }
            }
        }
        let grid = Grid { width: cols, height: rows, geo_transform: [0., 1., 0., rows as f64, 0., -1.] };
        let dataset = crate::ops::build_raster_data(grid, RasterData::F64(data), bands, None, &Default::default()).unwrap();
        let header = crate::ops::raster_header(grid, DataType::F64, bands, None, &Default::default()).unwrap();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read_bands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lazy = LazyRaster::from_source(
            header,
            Box::new(CountingWindowSource { dataset, reads: reads.clone(), read_bands: read_bands.clone() }),
        );
        (lazy, reads, read_bands)
    }

    /// A `bands`-band `cols` x `rows` source of `data_type` whose band `b` holds `base + 1000 b + i`
    /// at pixel `i`, counting its reads and the bands of each.
    fn numbered_source(
        cols: usize,
        rows: usize,
        bands: usize,
        data_type: DataType,
        base: f64,
    ) -> (LazyRaster, std::sync::Arc<std::sync::atomic::AtomicUsize>, ReadBandsLog) {
        let grid = Grid { width: cols, height: rows, geo_transform: [0., 1., 0., rows as f64, 0., -1.] };
        let values = (1..=bands).flat_map(|b| (0..cols * rows).map(move |i| base + 1000. * b as f64 + i as f64)).collect();
        let dataset =
            crate::ops::build_raster_data(grid, RasterData::from_f64_vec(data_type, values), bands, None, &Default::default()).unwrap();
        let header = crate::ops::raster_header(grid, data_type, bands, None, &Default::default()).unwrap();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read_bands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let source = CountingWindowSource { dataset, reads: reads.clone(), read_bands: read_bands.clone() };
        (LazyRaster::from_source(header, Box::new(source)), reads, read_bands)
    }

    /// A reader of `xml` whose sources are `sources`, by name, and its description.
    fn supplied_reader(xml: &str, sources: Vec<(&str, LazyRaster)>) -> (VirtualRaster, Reader) {
        let doc = VirtualRaster::from_xml(xml).unwrap();
        let reader = Reader {
            allow_unmapped: false,
            asset_policy: None,
            description: std::sync::Arc::new(doc.clone()),
            mask: None,
            base: String::new(),
            sources: sources.into_iter().map(|(name, source)| (name.to_string(), source)).collect(),
            cached: HashMap::new(),
            lru: Default::default(),
            levels: Default::default(),
            eager_budget: None,
            held: HashMap::new(),
            warped_blocks: WarpedBlockCache::default(),
            parsed_warp: None,
        };
        (doc, reader)
    }

    /// A `kind` source of band `band` of `name`, its `src` rectangle drawn at `dst`.
    fn rect_source(kind: &str, name: &str, band: usize, src: [usize; 4], dst: [usize; 4]) -> String {
        let ([sx, sy, sw, sh], [dx, dy, dw, dh]) = (src, dst);
        format!(
            "<{kind}><SourceFilename>{name}</SourceFilename><SourceBand>{band}</SourceBand>\
             <SrcRect xOff=\"{sx}\" yOff=\"{sy}\" xSize=\"{sw}\" ySize=\"{sh}\"/>\
             <DstRect xOff=\"{dx}\" yOff=\"{dy}\" xSize=\"{dw}\" ySize=\"{dh}\"/></{kind}>"
        )
    }

    /// `bands` of `window` at full resolution, copied plainly (`None` when not) and composited.
    fn plain_and_composited(reader: &mut Reader, doc: &VirtualRaster, window: Window, bands: &[usize]) -> (Option<RasterData>, RasterData) {
        let level = (doc.layout.width, doc.layout.height);
        let data_type = crate::ops::common_type(bands.iter().map(|&b| doc.layout.bands[b - 1].data_type));
        let plain = reader.read_plain_copies(doc, window, bands, level, data_type).unwrap();
        (plain, reader.read_composited(doc, window, bands, level, false).unwrap())
    }

    fn vrt(width: usize, height: usize, bands: &[String]) -> String {
        format!("<VRTDataset rasterXSize=\"{width}\" rasterYSize=\"{height}\">{}</VRTDataset>", bands.concat())
    }

    /// A mosaic of `SimpleSource`s of its bands' type at full resolution is copied as stored, as
    /// compositing through `f64` places it: sources drawn in order over the band's nodata, bands
    /// read from other source bands, sources clipped at their own edges and at the VRT's, a
    /// source's edge inside the window on either side; each source window is read once, with
    /// every band read from it.
    #[test]
    fn plain_copies_equal_the_composited_mosaic() {
        let a = |band, dst| rect_source("SimpleSource", "a.tif", band, [0, 0, 5, 4], dst);
        let b = |band, src, dst| rect_source("SimpleSource", "b.tif", band, src, dst);
        let band = |i: usize, extra: &str, sources: String| {
            format!("<VRTRasterBand dataType=\"UInt16\" band=\"{i}\">{extra}{sources}</VRTRasterBand>")
        };
        let xml = vrt(
            9,
            7,
            &[
                // b over a, b reaching the VRT's right edge.
                band(1, "<NoDataValue>7</NoDataValue>", a(3, [0, 0, 5, 4]) + &b(1, [0, 0, 5, 4], [3, 2, 5, 4])),
                // b's rectangle past its own right and bottom edges.
                band(2, "", a(1, [0, 0, 5, 4]) + &b(2, [2, 1, 5, 4], [4, 3, 5, 4])),
                // a past the VRT's right and bottom edges.
                band(3, "", a(2, [6, 4, 5, 4])),
            ],
        );
        let windows =
            [Window::full(9, 7), Window::new(1, 1, 6, 5), Window::new(4, 0, 5, 7), Window::new(0, 3, 4, 2), Window::new(8, 6, 1, 1)];
        for bands in [&[1, 2, 3][..], &[3, 1], &[2]] {
            for window in windows {
                let (source_a, ..) = numbered_source(5, 4, 3, DataType::U16, 0.);
                let (source_b, ..) = numbered_source(5, 4, 3, DataType::U16, 20000.);
                let (doc, mut reader) = supplied_reader(&xml, vec![("a.tif", source_a), ("b.tif", source_b)]);
                let (plain, composited) = plain_and_composited(&mut reader, &doc, window, bands);
                let plain = plain.unwrap_or_else(|| panic!("{window:?} {bands:?} is copied plainly"));
                assert_eq!(plain.data_type(), DataType::U16);
                assert_eq!(plain.to_f64_vec(), composited.to_f64_vec(), "{window:?} {bands:?}");
            }
        }

        let (source_a, reads_a, bands_a) = numbered_source(5, 4, 3, DataType::U16, 0.);
        let (source_b, reads_b, _) = numbered_source(5, 4, 3, DataType::U16, 20000.);
        let (doc, mut reader) = supplied_reader(&xml, vec![("a.tif", source_a), ("b.tif", source_b)]);
        let plain = reader.read_plain_copies(&doc, Window::full(9, 7), &[1, 2, 3], (9, 7), DataType::U16).unwrap();
        let v = plain.unwrap().to_f64_vec();
        let at = |band: usize, x: usize, y: usize| v[(band - 1) * 63 + y * 9 + x];
        assert_eq!(at(1, 0, 0), 3000., "a's band 3");
        assert_eq!(at(1, 4, 3), 21006., "b's band 1 over a");
        assert_eq!(at(1, 8, 6), 7., "nodata where no source draws");
        assert_eq!(at(2, 4, 3), 22007., "b's band 2 from its pixel (2, 1)");
        assert_eq!(at(2, 7, 3), 0., "b's rectangle past its right edge draws nothing");
        assert_eq!((at(3, 8, 6), at(3, 5, 6)), (2012., 0.), "a's band 2 clipped by the VRT");
        // a: bands 3 and 1 of its whole window in one read, band 2 of its corner in another.
        assert_eq!(reads_a.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(*bands_a.lock().unwrap(), vec![vec![3, 1], vec![2]]);
        assert_eq!(reads_b.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    /// A `SimpleSource`'s NODATA is not applied, by either path; rectangles at fractional offsets
    /// are copied by nearest where each destination pixel's centre falls in the pixel copied, as
    /// compositing places them.
    #[test]
    fn plain_copies_equal_the_composited_simple_nodata_and_fractional_rects() {
        let source = |src: [f64; 4], dst: [f64; 4], extra: &str| {
            let ([sx, sy, sw, sh], [dx, dy, dw, dh]) = (src, dst);
            format!(
                "<SimpleSource><SourceFilename>a.tif</SourceFilename><SourceBand>1</SourceBand>{extra}\
                 <SrcRect xOff=\"{sx}\" yOff=\"{sy}\" xSize=\"{sw}\" ySize=\"{sh}\"/>\
                 <DstRect xOff=\"{dx}\" yOff=\"{dy}\" xSize=\"{dw}\" ySize=\"{dh}\"/></SimpleSource>"
            )
        };
        let mut copied = 0;
        let cases = [
            source([0., 0., 5., 4.], [0., 0., 5., 4.], "<NODATA>1005</NODATA>"),
            source([0., 0., 5., 4.], [1.25, 0.5, 5., 4.], ""),
            source([0.4, 0.6, 4., 3.], [2., 1.75, 4., 3.], ""),
            source([0.5, 0., 4., 4.], [0.5, 0., 4., 4.], ""),
        ];
        for sources in cases {
            let xml = vrt(7, 6, &[format!("<VRTRasterBand dataType=\"UInt16\" band=\"1\">{sources}</VRTRasterBand>")]);
            let (source_a, ..) = numbered_source(5, 4, 1, DataType::U16, 0.);
            let (doc, mut reader) = supplied_reader(&xml, vec![("a.tif", source_a)]);
            for window in [Window::full(7, 6), Window::new(1, 1, 4, 3)] {
                let (plain, composited) = plain_and_composited(&mut reader, &doc, window, &[1]);
                if let Some(plain) = plain {
                    copied += 1;
                    assert_eq!(plain.to_f64_vec(), composited.to_f64_vec(), "{sources} {window:?}");
                }
            }
        }
        assert!(copied >= 4, "{copied} plain copies");

        // A same-scale bilinear source is copied, its NaN left where it is, as compositing copies
        // it without resampling.
        let grid = Grid { width: 3, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] };
        let nan = crate::ops::build_raster_data(grid, RasterData::F32(vec![1., f32::NAN, 3.]), 1, None, &Default::default()).unwrap();
        let bilinear = rect_source("SimpleSource", "a.tif", 1, [0, 0, 3, 1], [0, 0, 3, 1])
            .replace("<SimpleSource>", "<SimpleSource resampling=\"bilinear\">");
        let xml = vrt(3, 1, &[format!("<VRTRasterBand dataType=\"Float32\" band=\"1\">{bilinear}</VRTRasterBand>")]);
        let (doc, mut reader) = supplied_reader(&xml, vec![("a.tif", LazyRaster::from(nan))]);
        match plain_and_composited(&mut reader, &doc, Window::full(3, 1), &[1]) {
            (Some(RasterData::F32(plain)), RasterData::F32(composited)) => {
                let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
                assert_eq!(bits(&plain), bits(&composited));
                assert_eq!((plain[0], plain[2]), (1., 3.));
            }
            other => panic!("{other:?}"),
        }
    }

    /// A `ComplexSource`'s nodata pixels leave what is below them, in every type and for nodata
    /// values that the type holds or not, as compositing leaves them.
    #[test]
    fn plain_copies_equal_the_composited_nodata() {
        let types = [
            ("Byte", DataType::U8),
            ("Int8", DataType::I8),
            ("UInt16", DataType::U16),
            ("Int16", DataType::I16),
            ("UInt32", DataType::U32),
            ("Int32", DataType::I32),
            ("Float32", DataType::F32),
            ("Float64", DataType::F64),
        ];
        let grid = Grid { width: 4, height: 2, geo_transform: [0., 1., 0., 2., 0., -1.] };
        let raster = |data_type, values: [f64; 8]| {
            let data = RasterData::from_f64_vec(data_type, values.iter().map(|&v| crate::ops::convert_value(v, data_type)).collect());
            LazyRaster::from(crate::ops::build_raster_data(grid, data, 1, None, &Default::default()).unwrap())
        };
        let mut skipped = 0;
        for (name, data_type) in types {
            for nodata in ["", "0", "7", "-5", "300", "0.1", "1.5", "nan", "inf", "-3.4028234663852886e+38"] {
                let tag = if nodata.is_empty() { String::new() } else { format!("<NODATA>{nodata}</NODATA></ComplexSource>") };
                let source = |file, dst| {
                    let s = rect_source("ComplexSource", file, 1, [0, 0, 4, 2], dst);
                    if tag.is_empty() { s } else { s.replace("</ComplexSource>", &tag) }
                };
                for band_nodata in ["", "<NoDataValue>9</NoDataValue>"] {
                    let sources = source("a.tif", [0, 0, 4, 2]) + &source("b.tif", [2, 1, 4, 2]);
                    let xml = vrt(6, 3, &[format!("<VRTRasterBand dataType=\"{name}\" band=\"1\">{band_nodata}{sources}</VRTRasterBand>")]);
                    let a = raster(data_type, [0., 7., 1., 2., 3., 4., 5., 6.]);
                    let b = raster(data_type, [0., 7., f64::NAN, -5., 300., 0.1, 1.5, f64::from(f32::MIN)]);
                    let (doc, mut reader) = supplied_reader(&xml, vec![("a.tif", a), ("b.tif", b)]);
                    for window in [Window::full(6, 3), Window::new(1, 1, 4, 2)] {
                        let (plain, composited) = plain_and_composited(&mut reader, &doc, window, &[1]);
                        let bits = |d: &RasterData| d.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
                        let plain = plain.unwrap_or_else(|| panic!("{name} {nodata:?} is copied plainly"));
                        assert_eq!(bits(&plain), bits(&composited), "{name} {nodata:?} {band_nodata:?} {window:?}");
                        skipped += usize::from(window.width == 6 && nodata == "7" && plain.to_f64_vec()[9] == 6.);
                    }
                }
            }
        }
        assert_eq!(skipped, 2 * types.len(), "b's 7 leaves a's 6 in every type");
    }

    /// 64-bit integer bands are left to the composited path, which places them through `f64` as
    /// every other read of them does, so a value past 2^53 reads the same whatever the window.
    #[test]
    fn plain_copies_leave_64_bit_integers_to_the_composited_path() {
        let big = (1i64 << 53) + 1;
        let grid = Grid { width: 1, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] };
        let dataset = crate::ops::build_raster_data(grid, RasterData::I64(vec![big]), 1, None, &Default::default()).unwrap();
        let xml = vrt(
            1,
            1,
            &[format!(
                "<VRTRasterBand dataType=\"Int64\" band=\"1\">{}</VRTRasterBand>",
                rect_source("SimpleSource", "a.tif", 1, [0, 0, 1, 1], [0, 0, 1, 1])
            )],
        );
        let (doc, mut reader) = supplied_reader(&xml, vec![("a.tif", LazyRaster::from(dataset))]);
        match plain_and_composited(&mut reader, &doc, Window::full(1, 1), &[1]) {
            (None, RasterData::I64(composited)) => assert_eq!(composited, vec![big - 1]),
            other => panic!("{other:?}"),
        }
    }

    /// A read the plain copy cannot make, or not within the composited path's memory, is left to
    /// the composited path.
    #[test]
    fn plain_copies_leave_other_reads_to_the_composited_path() {
        let simple = |band, dst| rect_source("SimpleSource", "a.tif", band, [0, 0, 4, 4], dst);
        let band = |i: usize, data_type: &str, extra: &str, sources: &str| {
            format!("<VRTRasterBand dataType=\"{data_type}\" band=\"{i}\"{extra}>{sources}</VRTRasterBand>")
        };
        let whole = simple(1, [0, 0, 4, 4]);
        let cases = [
            ("another type than the source's", vec![band(1, "Int32", "", &whole)], vec![1]),
            ("bands of different types", vec![band(1, "UInt16", "", &whole), band(2, "Byte", "", &whole)], vec![1, 2]),
            (
                "a scaled ComplexSource",
                vec![band(
                    1,
                    "UInt16",
                    "",
                    &rect_source("ComplexSource", "a.tif", 1, [0, 0, 4, 4], [0, 0, 4, 4])
                        .replace("</ComplexSource>", "<ScaleRatio>2</ScaleRatio></ComplexSource>"),
                )],
                vec![1],
            ),
            ("a resampled source", vec![band(1, "UInt16", "", &simple(1, [0, 0, 2, 2]))], vec![1]),
            (
                "a source's mask",
                vec![band(1, "UInt16", "", &whole.replace("</SimpleSource>", "<UseMaskBand>true</UseMaskBand></SimpleSource>"))],
                vec![1],
            ),
            ("a mask band as source", vec![band(1, "UInt16", "", &whole.replace("<SourceBand>1<", "<SourceBand>mask,1<"))], vec![1]),
            (
                "a kernel",
                vec![band(
                    1,
                    "UInt16",
                    "",
                    &rect_source("KernelFilteredSource", "a.tif", 1, [0, 0, 4, 4], [0, 0, 4, 4]).replace(
                        "</KernelFilteredSource>",
                        "<Kernel><Size>3</Size><Coefs>0 0 0 0 1 0 0 0 0</Coefs></Kernel></KernelFilteredSource>",
                    ),
                )],
                vec![1],
            ),
            (
                "a derived band",
                vec![band(
                    1,
                    "UInt16",
                    " subClass=\"VRTDerivedRasterBand\"",
                    &format!("<PixelFunctionType>sum</PixelFunctionType>{whole}"),
                )],
                vec![1],
            ),
        ];
        for (case, bands, read) in cases {
            let (source, ..) = numbered_source(4, 4, 1, DataType::U16, 0.);
            let (doc, mut reader) = supplied_reader(&vrt(4, 4, &bands), vec![("a.tif", source)]);
            let (plain, _) = plain_and_composited(&mut reader, &doc, Window::full(4, 4), &read);
            assert!(plain.is_none(), "{case}");
        }

        // Float64 source bands stacked over a band: three fit within the composited path's Float64
        // output, band and source arrays, a fourth does not.
        for (count, copied) in [(3, true), (4, false)] {
            let sources = (1..=count).map(|b| rect_source("SimpleSource", "a.tif", b, [0, 0, 4, 4], [0, 0, 4, 4])).collect::<String>();
            let (source, ..) = numbered_source(4, 4, count, DataType::F64, 0.);
            let (doc, mut reader) = supplied_reader(&vrt(4, 4, &[band(1, "Float64", "", &sources)]), vec![("a.tif", source)]);
            let (plain, composited) = plain_and_composited(&mut reader, &doc, Window::full(4, 4), &[1]);
            assert_eq!(plain.is_some(), copied, "{count} stacked sources");
            assert_eq!(composited.to_f64_vec(), (0..16).map(|i| 1000. * count as f64 + f64::from(i)).collect::<Vec<_>>());
        }

        // Under an eager source budget, which the composited path keeps by reading each source as
        // it opens it.
        let plain =
            |reader: &mut Reader, doc: &VirtualRaster| reader.read_plain_copies(doc, Window::full(4, 4), &[1], (4, 4), DataType::U16);
        let (source, ..) = numbered_source(4, 4, 1, DataType::U16, 0.);
        let (doc, mut reader) = supplied_reader(&vrt(4, 4, &[band(1, "UInt16", "", &whole)]), vec![("a.tif", source)]);
        assert!(plain(&mut reader, &doc).unwrap().is_some());
        reader.eager_budget = Some(crate::declared::EagerBudget::new(1 << 30, "TEST_BUDGET"));
        assert!(plain(&mut reader, &doc).unwrap().is_none());

        // Over more sources than the reader keeps open, which the plain copy would open twice.
        for (count, copied) in [(CACHED_SOURCES, true), (CACHED_SOURCES + 1, false)] {
            let names = (0..count).map(|i| format!("{i}.tif")).collect::<Vec<_>>();
            let sources = names.iter().enumerate().map(|(i, name)| rect_source("SimpleSource", name, 1, [0, 0, 1, 1], [i, 0, 1, 1]));
            let xml = vrt(count, 1, &[band(1, "UInt16", "", &sources.collect::<String>())]);
            let tiles = names.iter().map(|name| (name.as_str(), numbered_source(1, 1, 1, DataType::U16, 0.).0)).collect();
            let (doc, mut reader) = supplied_reader(&xml, tiles);
            let read = reader.read_plain_copies(&doc, Window::full(count, 1), &[1], (count, 1), DataType::U16).unwrap();
            assert_eq!(read.is_some(), copied, "{count} sources");
        }

        // Past the working set.
        let (source, ..) = numbered_source(4, 4, 1, DataType::U16, 0.);
        let (doc, mut reader) = supplied_reader(&vrt(4, 4, &[band(1, "UInt16", "", &whole)]), vec![("a.tif", source)]);
        let _limit = TestWorkingSetLimit::set(40);
        assert!(plain(&mut reader, &doc).unwrap().is_none());
    }

    /// Of more sources than the reader keeps open, each is held where it lies, not over the whole
    /// window: the values take the memory of one source's part, also where the sources overlap, lie
    /// on part of a pixel, are scaled, or feed a function.
    #[test]
    fn sources_are_placed_where_they_lie() {
        let (side, count) = (8, CACHED_SOURCES + 8);
        let names = (0..count).map(|i| format!("{i}.tif")).collect::<Vec<_>>();
        let tiles = || names.iter().map(|name| (name.as_str(), numbered_source(side, side, 1, DataType::U16, 0.).0)).collect::<Vec<_>>();
        let value = |x: usize, y: usize| 1000. + (y * side + x) as f64;
        let band =
            |attributes: &str, sources: &str| format!(r#"<VRTRasterBand dataType="UInt16" band="1"{attributes}>{sources}</VRTRasterBand>"#);
        let width = side * count;
        let placed = |step: f64, size: f64| {
            let rect = |i: usize| format!(r#"<DstRect xOff="{}" yOff="0" xSize="{size}" ySize="{side}"/>"#, i as f64 * step);
            let source = |(i, name): (usize, &String)| {
                format!(
                    r#"<SimpleSource><SourceFilename>{name}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="{side}" ySize="{side}"/>{}</SimpleSource>"#,
                    rect(i)
                )
            };
            names.iter().enumerate().map(source).collect::<String>()
        };
        let sheets = placed(side as f64, side as f64);
        let (doc, mut reader) = supplied_reader(&vrt(width, side, &[band("", &sheets)]), tiles());
        let expected = (0..width * side).map(|i| value(i % width % side, i / width)).collect::<Vec<_>>();
        {
            // The window's values twice over, and a few pixels of a source: a source's values over
            // the whole window would take as much again.
            let _limit = TestWorkingSetLimit::set(width * side * 20);
            let read = reader.read_description(&doc, Window::full(width, side), &[1], (width, side), false).unwrap();
            assert_eq!(read.to_f64_vec(), expected);
        }

        // Half over the source before, and squeezed to 5.5 pixels in steps of 6.25: a window's
        // pixels are those of the whole.
        for (step, size) in [(4., 8.), (6.25, 5.5)] {
            for attributes in ["", r#" subClass="VRTDerivedRasterBand""#] {
                let function = if attributes.is_empty() { "" } else { "<PixelFunctionType>sum</PixelFunctionType>" };
                let sources = format!("{function}{}", placed(step, size));
                let xml = vrt(width, side, &[band(attributes, &sources)]);
                let (doc, mut reader) = supplied_reader(&xml, tiles());
                let mut read = |x: usize, w: usize| {
                    let window = Window::new(x, 0, w, side);
                    reader.read_description(&doc, window, &[1], (width, side), false).unwrap().to_f64_vec()
                };
                let whole = read(0, width);
                assert!(whole.iter().any(|v| *v >= 1000.));
                for x in 0..width - 13 {
                    let part = read(x, 13);
                    assert!((0..13 * side).all(|i| part[i] == whole[i / 13 * width + x + i % 13]), "step {step}, from {x}");
                }
            }
        }
    }

    /// GDAL 3.12.1 rounds the fractional average to 1140 before the scale and offset.
    #[test]
    fn a_fractional_average_keeps_the_request_rounding() {
        let grid = Grid { width: 128, height: 128, geo_transform: [0., 1., 0., 128., 0., -1.] };
        let mut data = vec![0u16; 128 * 128];
        data[11 * 128 + 65..11 * 128 + 67].copy_from_slice(&[1496, 581]);
        data[12 * 128 + 65..12 * 128 + 67].copy_from_slice(&[24, 232]);
        let tile = crate::ops::build_raster_data(grid, RasterData::U16(data), 1, Some(0.), &Default::default()).unwrap();
        let xml = r#"<VRTDataset rasterXSize="1024" rasterYSize="768">
          <VRTRasterBand dataType="Float64" band="1"><NoDataValue>-9999</NoDataValue>
            <ComplexSource resampling="average"><SourceFilename>tile.tif</SourceFilename><SourceBand>1</SourceBand>
              <SrcRect xOff="0" yOff="0" xSize="128" ySize="128"/>
              <DstRect xOff="114.25" yOff="420.5" xSize="116.5" ySize="130.75"/>
              <NODATA>0</NODATA><ScaleRatio>0.75</ScaleRatio><ScaleOffset>1.25</ScaleOffset>
            </ComplexSource>
          </VRTRasterBand>
        </VRTDataset>"#;
        let (doc, mut reader) = supplied_reader(xml, vec![("tile.tif", tile.into())]);
        let read = reader.read_description(&doc, Window::new(113, 121, 411, 345), &[1], (1024, 768), false).unwrap();
        assert_eq!(read.to_f64_vec()[311 * 411 + 60], 856.25);
    }

    /// Preserve the whole-window nearest right edge when it falls on a pixel center.
    #[test]
    fn a_cropped_source_keeps_the_original_nearest_right_edge() {
        let size = (4_546_128, 1);
        let xml = r#"<VRTDataset rasterXSize="4546128" rasterYSize="1">
          <VRTRasterBand dataType="Float64" band="1">
            <ComplexSource><SourceFilename>tile.tif</SourceFilename><SourceBand>1</SourceBand>
              <SrcRect xOff="0" yOff="0" xSize="53" ySize="1"/>
              <DstRect xOff="4546064.4" yOff="0" xSize="53.1" ySize="1"/>
              <ScaleRatio>2</ScaleRatio>
            </ComplexSource>
          </VRTRasterBand>
        </VRTDataset>"#;
        let (tile, _, _) = numbered_source(53, 1, 1, DataType::U16, 0.);
        let (doc, mut reader) = supplied_reader(xml, vec![("tile.tif", tile)]);
        let band = doc.root.child("VRTRasterBand").unwrap();
        let source = band.child("ComplexSource").unwrap();
        let window = Window::full(size.0, size.1);
        let mut batch = BatchState::new(&reader, &doc, &[1], &[band], window, size);
        let destination = BandWindow { window, data_type: DataType::F64, level: size, resampled_composite: false };
        let (part, data) = reader.source_values(&doc.layout.bands[0].sources[0], source, destination, 0, &mut batch).unwrap();
        assert_eq!(data.get(4_546_116 - part.x), Some(&Some(2104.)));
        assert_eq!(data.get(4_546_117 - part.x).copied().flatten(), None);
    }

    /// A source refusing the plain copy's read of several bands leaves them to the composited
    /// path, which reads them one at a time.
    #[test]
    fn plain_copies_leave_a_refused_read_to_the_composited_path() {
        struct RefuseSeveralBands(crate::RasterDataset);
        impl WindowSource for RefuseSeveralBands {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn reads_by_window(&self) -> bool {
                true
            }
            fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                if bands.len() > 1 {
                    return Err(Error::ResourceLimit("several bands".into()));
                }
                Ok(crate::cog::cut(&self.0.raster, window, bands))
            }
        }
        let grid = Grid { width: 4, height: 3, geo_transform: [0., 1., 0., 3., 0., -1.] };
        let values = (0..24).map(f64::from).collect::<Vec<_>>();
        let dataset = crate::ops::build_raster_data(grid, RasterData::F64(values.clone()), 2, None, &Default::default()).unwrap();
        let header = crate::ops::raster_header(grid, DataType::F64, 2, None, &Default::default()).unwrap();
        let source = LazyRaster::from_source(header, Box::new(RefuseSeveralBands(dataset)));
        let band = |b| {
            format!(
                "<VRTRasterBand dataType=\"Float64\" band=\"{b}\">{}</VRTRasterBand>",
                rect_source("SimpleSource", "a.tif", b, [0, 0, 4, 3], [0, 0, 4, 3])
            )
        };
        let (doc, mut reader) = supplied_reader(&vrt(4, 3, &[band(1), band(2)]), vec![("a.tif", source)]);
        let (plain, composited) = plain_and_composited(&mut reader, &doc, Window::full(4, 3), &[1, 2]);
        assert!(plain.is_none());
        assert_eq!(composited.to_f64_vec(), values);
    }

    /// Sources whose reads leave caches behind (a PNG's strips) grow what the reader retains while
    /// the plain copy holds its reads: past the working set it leaves the read to the composited
    /// path, which checks before each source.
    #[test]
    fn plain_copies_count_what_their_reads_retain() {
        struct Retaining(crate::RasterDataset, usize);
        impl WindowSource for Retaining {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn reads_by_window(&self) -> bool {
                true
            }
            fn retained_bytes(&self) -> usize {
                self.1
            }
            fn release_retained(&mut self) {
                self.1 = 0;
            }
            fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                self.1 += 200;
                Ok(crate::cog::cut(&self.0.raster, window, bands))
            }
        }
        let tile = || {
            let grid = Grid { width: 4, height: 3, geo_transform: [0., 1., 0., 3., 0., -1.] };
            let dataset =
                crate::ops::build_raster_data(grid, RasterData::F64((0..12).map(f64::from).collect()), 1, None, &Default::default())
                    .unwrap();
            let header = crate::ops::raster_header(grid, DataType::F64, 1, None, &Default::default()).unwrap();
            LazyRaster::from_source(header, Box::new(Retaining(dataset, 0)))
        };
        let band = format!(
            "<VRTRasterBand dataType=\"Float64\" band=\"1\">{}{}</VRTRasterBand>",
            rect_source("SimpleSource", "a.tif", 1, [0, 0, 4, 3], [0, 0, 4, 3]),
            rect_source("SimpleSource", "b.tif", 1, [0, 0, 4, 3], [4, 0, 4, 3])
        );
        let (doc, mut reader) = supplied_reader(&vrt(8, 3, &[band]), vec![("a.tif", tile()), ("b.tif", tile())]);
        // The output and the two reads take 192 + 192 bytes; the reads then retain 400 more.
        let _limit = TestWorkingSetLimit::set(500);
        let read = reader.read_plain_copies(&doc, Window::full(8, 3), &[1], (8, 3), DataType::F64).unwrap();
        assert!(read.is_none());
    }

    #[test]
    fn cached_batch_hit_falls_back_to_single_band_when_kernel_exceeds_limit() {
        use std::sync::atomic::Ordering;
        let (cols, rows) = (64usize, 64usize);
        let xml = format!(
            "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">\
             <VRTRasterBand dataType=\"Float64\" band=\"1\">\
               <SimpleSource><SourceFilename>src.tif</SourceFilename><SourceBand>1</SourceBand>\
                 <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
               </SimpleSource>\
             </VRTRasterBand>\
             <VRTRasterBand dataType=\"Float64\" band=\"2\">\
               <KernelFilteredSource><SourceFilename>src.tif</SourceFilename><SourceBand>2</SourceBand>\
                 <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                 <Kernel normalized=\"1\"><Size>3</Size><Coefs>1 1 1 1 1 1 1 1 1</Coefs></Kernel>\
               </KernelFilteredSource>\
             </VRTRasterBand>\
             </VRTDataset>"
        );
        let dir = tempfile::tempdir().unwrap();

        // Generous limit: Band 1 creates a 2-band batch and Band 2 reuses it.
        let (src_ok, reads_ok, bands_ok) = counting_f64_source(cols, rows, 2);
        let mut vrt_ok = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_ok)]))
            .unwrap();
        let baseline = {
            let _limit = TestWorkingSetLimit::set(512 * 1024);
            vrt_ok.read().unwrap()
        };
        assert_eq!(reads_ok.load(Ordering::Relaxed), 1);
        assert_eq!(*bands_ok.lock().unwrap(), vec![vec![1, 2]]);

        // Tight limit (300 KiB): Band 1 admits the 2-band batch (224 KiB), Band 2's 3x3 kernel
        // would need 320 KiB while the batch is cached, so it discards the batch and completes
        // via the single-band path (288 KiB).
        let (src_tight, reads_tight, bands_tight) = counting_f64_source(cols, rows, 2);
        let mut vrt_tight = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_tight)]))
            .unwrap();
        let got = {
            let _limit = TestWorkingSetLimit::set(300 * 1024);
            vrt_tight.read().unwrap()
        };
        assert_eq!(reads_tight.load(Ordering::Relaxed), 2);
        assert_eq!(*bands_tight.lock().unwrap(), vec![vec![1, 2], vec![2]]);
        assert_eq!(got.raster.data.to_f64_vec(), baseline.raster.data.to_f64_vec());
    }

    #[test]
    fn warped_block_cache_charges_entry_overhead_and_bounds_entry_count() {
        let mut cache = WarpedBlockCache::default();
        let total = WARPED_BLOCK_CACHE_MAX_ENTRIES + 64;
        for i in 0..total {
            cache.insert_with_limit((i, 0), RasterData::U8(vec![(i % 251) as u8]), WARPED_BLOCK_CACHE_MAX_BYTES);
        }
        assert_eq!(cache.entries.len(), WARPED_BLOCK_CACHE_MAX_ENTRIES);
        assert_eq!(cache.bytes, WARPED_BLOCK_CACHE_MAX_ENTRIES * (1 + WARPED_BLOCK_ENTRY_OVERHEAD));
        assert!(!cache.entries.contains_key(&(0, 0)), "oldest entries should be evicted");
        assert!(cache.entries.contains_key(&(total - 1, 0)), "newest entry should remain cached");
    }

    #[test]
    fn direct_simple_source_falls_back_to_single_band_on_nested_resource_refusal() {
        struct MultiBandRefusingSource {
            dataset: crate::RasterDataset,
            read_bands: ReadBandsLog,
        }
        impl WindowSource for MultiBandRefusingSource {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn reads_by_window(&self) -> bool {
                true
            }
            fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                self.read_bands.lock().unwrap().push(bands.to_vec());
                if bands.len() > 1 {
                    return Err(Error::ResourceLimit("multi-band read exceeds limit".into()));
                }
                Ok(crate::cog::cut(&self.dataset.raster, window, bands))
            }
        }

        let (cols, rows) = (16usize, 16usize);
        let dir = tempfile::tempdir().unwrap();
        let xml = format!(
            "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">\
             <VRTRasterBand dataType=\"Float64\" band=\"1\">\
               <SimpleSource><SourceFilename>src.tif</SourceFilename><SourceBand>1</SourceBand>\
                 <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
               </SimpleSource>\
             </VRTRasterBand>\
             <VRTRasterBand dataType=\"Float64\" band=\"2\">\
               <SimpleSource><SourceFilename>src.tif</SourceFilename><SourceBand>2</SourceBand>\
                 <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
               </SimpleSource>\
             </VRTRasterBand>\
             </VRTDataset>"
        );
        let data: Vec<f64> = (0..cols * rows * 2).map(|i| i as f64 * 0.5).collect();
        let grid = Grid { width: cols, height: rows, geo_transform: [0., 1., 0., rows as f64, 0., -1.] };
        let dataset = crate::ops::build_raster_data(grid, RasterData::F64(data.clone()), 2, None, &Default::default()).unwrap();
        let header = crate::ops::raster_header(grid, DataType::F64, 2, None, &Default::default()).unwrap();
        let read_bands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lazy = LazyRaster::from_source(header, Box::new(MultiBandRefusingSource { dataset, read_bands: read_bands.clone() }));
        let mut vrt = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), lazy)]))
            .unwrap();

        let got = vrt.read().unwrap();
        assert_eq!(got.raster.data.to_f64_vec(), data);
        let log = read_bands.lock().unwrap();
        assert!(log.first() == Some(&vec![1, 2]), "expected direct 2-band attempt first, got {log:?}");
        assert!(log.contains(&vec![1]) && log.contains(&vec![2]), "expected single-band fallback reads, got {log:?}");
    }

    #[test]
    fn batch_retained_accounting_counts_each_live_plane_once() {
        use std::sync::atomic::Ordering;
        let retained = 128 * 1024;
        let plane = 32 * 1024;
        let owned_f64 = 64 * 1024;
        let other_batch = 48 * 1024;
        let two_band_batch = 2 * plane;

        // Single-band borrowed (no other batches): resampling adds `plane` -> `retained + plane`.
        let r = retained_bytes_for_source_read(retained, 0, Some(plane), false, plane).unwrap();
        assert_eq!(r, retained);
        assert_eq!(r + plane, retained + plane);

        // Single-band with owned transformed buffer: resampling adds `owned_f64` -> `retained + plane + owned_f64`.
        let r = retained_bytes_for_source_read(retained, 0, Some(plane), true, plane).unwrap();
        assert_eq!(r, retained + plane);
        assert_eq!(r + owned_f64, retained + plane + owned_f64);

        // Batch creation (2 planes inserted into `batch.cached_bytes`) with borrowed plane:
        // resampling adds `plane` -> total = `retained + 2 * plane` (sibling plane included once!).
        let r_create = retained_bytes_for_source_read(retained, two_band_batch, None, false, plane).unwrap();
        assert_eq!(r_create, retained + plane);
        assert_eq!(r_create + plane, retained + two_band_batch);

        // Batch cache hit (2 planes + unrelated cached batch) with borrowed plane:
        // resampling adds `plane` -> total = `retained + other_batch + 2 * plane` (no double count!).
        let r_hit = retained_bytes_for_source_read(retained, other_batch + two_band_batch, None, false, plane).unwrap();
        assert_eq!(r_hit, retained + other_batch + plane);
        assert_eq!(r_hit + plane, retained + other_batch + two_band_batch);

        // Batch creation / hit with owned transformed buffer (kernel or mask):
        // all batch planes stay in `cached_batch_bytes` and resampling adds `owned_f64`.
        let r_owned = retained_bytes_for_source_read(retained, two_band_batch, None, true, plane).unwrap();
        assert_eq!(r_owned, retained + two_band_batch);
        assert_eq!(r_owned + owned_f64, retained + two_band_batch + owned_f64);

        // End-to-end 2-band Float64 RMS resampling batches both bands in one read and matches
        // single-band reads bit-for-bit.
        let (src_cols, src_rows) = (64usize, 64usize);
        let (dst_cols, dst_rows) = (32usize, 32usize);
        let xml = format!(
            "<VRTDataset rasterXSize=\"{dst_cols}\" rasterYSize=\"{dst_rows}\">\
             {}</VRTDataset>",
            (1..=2)
                .map(|b| format!(
                    "<VRTRasterBand dataType=\"Float64\" band=\"{b}\">\
                     <SimpleSource resampling=\"rms\"><SourceFilename>src.tif</SourceFilename><SourceBand>{b}</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{src_cols}\" ySize=\"{src_rows}\"/>\
                     <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{dst_cols}\" ySize=\"{dst_rows}\"/></SimpleSource></VRTRasterBand>"
                ))
                .collect::<String>()
        );
        let dir = tempfile::tempdir().unwrap();
        let (src_batched, reads, read_bands) = counting_f64_source(src_cols, src_rows, 2);
        let mut vrt_batched = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_batched)]))
            .unwrap();
        let batched = vrt_batched.read().unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(*read_bands.lock().unwrap(), vec![vec![1, 2]]);

        let (src_single, _, _) = counting_f64_source(src_cols, src_rows, 2);
        let mut vrt_single = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_single)]))
            .unwrap();
        let b1 = vrt_single.read_window(Window::full(dst_cols, dst_rows), &WindowOptions { bands: vec![1], ..Default::default() }).unwrap();
        let b2 = vrt_single.read_window(Window::full(dst_cols, dst_rows), &WindowOptions { bands: vec![2], ..Default::default() }).unwrap();
        let mut expected = b1.raster.data.to_f64_vec();
        expected.extend(b2.raster.data.to_f64_vec());
        assert_eq!(batched.raster.data.to_f64_vec(), expected);
    }

    #[test]
    fn reads_by_window_refuses_local_png_and_jpeg_probes_under_remote_policy() {
        let dir = tempfile::tempdir().unwrap();
        let png_path = dir.path().join("valid.png");
        let jpg_path = dir.path().join("valid.jpg");
        {
            let mut encoded = Vec::new();
            let mut enc = png::Encoder::new(&mut encoded, 8, 8);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[42u8; 8 * 8 * 3]).unwrap();
            std::fs::write(&png_path, encoded).unwrap();
        }
        {
            let rgb = crate::drivers::common::make_raster(
                8,
                8,
                3,
                RasterData::U8(vec![99u8; 8 * 8 * 3]),
                [0., 1., 0., 8., 0., -1.],
                Default::default(),
                None,
            )
            .unwrap();
            crate::drivers::jpeg::write(&rgb, &jpg_path, Some("85"), false, &[]).unwrap();
        }

        let vrt_for = |source: &str| {
            format!(
                "<VRTDataset rasterXSize=\"8\" rasterYSize=\"8\">\
                 <VRTRasterBand dataType=\"Byte\" band=\"1\">\
                   <SimpleSource><SourceFilename relativeToVRT=\"0\">{source}</SourceFilename><SourceBand>1</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"8\" ySize=\"8\"/>\
                     <DstRect xOff=\"0\" yOff=\"0\" xSize=\"8\" ySize=\"8\"/>\
                   </SimpleSource>\
                 </VRTRasterBand></VRTDataset>"
            )
        };

        let png_str = png_path.to_string_lossy().into_owned();
        let jpg_str = jpg_path.to_string_lossy().into_owned();
        let png_file_url = format!("file://{}", png_str.replace('\\', "/"));
        let jpg_file_url = format!("file://{}", jpg_str.replace('\\', "/"));

        // Local VRTs without a remote policy probe the headers and report window-read support.
        let local_png = VirtualRaster::from_xml(&vrt_for(&png_str)).unwrap().into_lazy_with_files(dir.path(), HashMap::new()).unwrap();
        let local_jpg = VirtualRaster::from_xml(&vrt_for(&jpg_str)).unwrap().into_lazy_with_files(dir.path(), HashMap::new()).unwrap();
        assert!(local_png.reads_by_window());
        assert!(local_jpg.reads_by_window());

        // Remote VRTs naming local host PNG/JPEG files (raw paths or file:// URLs) must return
        // false immediately without probing disk headers.
        let remote_doc = "https://remote.example/scene.vrt";
        let remote_policy = crate::stac::AssetReadPolicy::for_document(remote_doc).unwrap();
        for target in [&png_str, &jpg_str, &png_file_url, &jpg_file_url] {
            let remote_vrt = open_vrt_document(vrt_for(target).into_bytes(), remote_doc, remote_policy.clone(), None).unwrap();
            assert!(!remote_vrt.reads_by_window(), "remote VRT must not probe local file {target}");
        }

        // An active remote policy scope denies probing both for VRTs opened inside the scope (even
        // after the scope ends, via retained provenance) and for local VRTs queried inside it.
        let policy = crate::stac::AssetReadPolicy::for_tests("https://remote.example/item.json", false);
        let (scoped_png, scoped_jpg) = {
            let _scope = policy.enter().unwrap();
            assert!(!local_png.reads_by_window());
            assert!(!local_jpg.reads_by_window());
            let p = VirtualRaster::from_xml(&vrt_for(&png_str)).unwrap().into_lazy_with_files(dir.path(), HashMap::new()).unwrap();
            let j = VirtualRaster::from_xml(&vrt_for(&jpg_str)).unwrap().into_lazy_with_files(dir.path(), HashMap::new()).unwrap();
            assert!(!p.reads_by_window());
            assert!(!j.reads_by_window());
            (p, j)
        };
        assert!(!scoped_png.reads_by_window());
        assert!(!scoped_jpg.reads_by_window());
        assert!(local_png.reads_by_window());
        assert!(local_jpg.reads_by_window());
    }

    #[test]
    fn derived_band_working_set_checks_account_for_live_batch_and_clear_to_fit() {
        use std::sync::atomic::Ordering;
        let (cols, rows) = (64usize, 64usize);
        let xml = format!(
            "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">\
             {}</VRTDataset>",
            (1..=2)
                .map(|b| format!(
                    "<VRTRasterBand dataType=\"Float64\" band=\"{b}\" subClass=\"VRTDerivedRasterBand\">\
                     <PixelFunctionType>sum</PixelFunctionType>\
                     <SimpleSource><SourceFilename>src.tif</SourceFilename><SourceBand>{b}</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                     <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/></SimpleSource></VRTRasterBand>"
                ))
                .collect::<String>()
        );
        let dir = tempfile::tempdir().unwrap();

        // Generous limit (512 KiB): batch is created on band 1 and reused by band 2.
        let (src_ok, reads_ok, bands_ok) = counting_f64_source(cols, rows, 2);
        let mut vrt_ok = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_ok)]))
            .unwrap();
        let baseline = {
            let _limit = TestWorkingSetLimit::set(512 * 1024);
            vrt_ok.read().unwrap()
        };
        assert_eq!(reads_ok.load(Ordering::Relaxed), 1);
        assert_eq!(*bands_ok.lock().unwrap(), vec![vec![1, 2]]);

        // Limit 240 KiB: Band 1's source_values admits the 2-band batch (224 KiB <= 240 KiB),
        // then the derived-input check sees 192 KiB + 64 KiB batch = 256 KiB > 240 KiB, clears
        // the batch, rechecks 192 KiB <= 240 KiB, and succeeds; Band 2 then reads band 2 alone.
        let (src_tight, reads_tight, bands_tight) = counting_f64_source(cols, rows, 2);
        let mut vrt_tight = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_tight)]))
            .unwrap();
        let got = {
            let _limit = TestWorkingSetLimit::set(240 * 1024);
            vrt_tight.read().unwrap()
        };
        assert_eq!(reads_tight.load(Ordering::Relaxed), 2);
        assert_eq!(*bands_tight.lock().unwrap(), vec![vec![1, 2], vec![2]]);
        assert_eq!(got.raster.data.to_f64_vec(), baseline.raster.data.to_f64_vec());

        // Limit 180 KiB (< 192 KiB unbatched requirement): still returns ResourceLimit.
        let (src_too_small, _, _) = counting_f64_source(cols, rows, 2);
        let mut vrt_too_small = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_too_small)]))
            .unwrap();
        let err = {
            let _limit = TestWorkingSetLimit::set(180 * 1024);
            vrt_too_small.read().unwrap_err()
        };
        assert!(matches!(err, Error::ResourceLimit(_)), "expected ResourceLimit, got {err:?}");
    }

    #[test]
    fn batch_state_precomputes_groups_once_per_source_window() {
        use std::sync::atomic::Ordering;
        let (cols, rows, tiles) = (64usize, 64usize, 32usize);
        let tile_w = cols / tiles;
        // Reverse tile order between SrcRect and DstRect so every tile computes a distinct
        // source area for the full window, while Band 1 and Band 2 of tile `t` share one area.
        let band_xml = |b: usize| {
            let sources = (0..tiles)
                .map(|t| {
                    let dst_x = t * tile_w;
                    let src_x = (tiles - 1 - t) * tile_w;
                    format!(
                        "<SimpleSource><SourceFilename>src.tif</SourceFilename><SourceBand>{b}</SourceBand>\
                         <SrcRect xOff=\"{src_x}\" yOff=\"0\" xSize=\"{tile_w}\" ySize=\"{rows}\"/>\
                         <DstRect xOff=\"{dst_x}\" yOff=\"0\" xSize=\"{tile_w}\" ySize=\"{rows}\"/></SimpleSource>"
                    )
                })
                .collect::<String>();
            format!("<VRTRasterBand dataType=\"Float64\" band=\"{b}\">{sources}</VRTRasterBand>")
        };
        let xml = format!("<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">{}{}</VRTDataset>", band_xml(1), band_xml(2));
        let dir = tempfile::tempdir().unwrap();
        let (src, reads, read_bands) = counting_f64_source(cols, rows, 2);

        // Verify BatchState plans all 32 groups in a single pass and empties `siblings`.
        let doc = VirtualRaster::from_xml(&xml).unwrap();
        let elements: Vec<_> = doc.root.children.iter().filter(|e| e.name == "VRTRasterBand").collect();
        let reader = Reader {
            allow_unmapped: false,
            asset_policy: None,
            description: std::sync::Arc::new(doc.clone()),
            mask: None,
            base: String::new(),
            sources: HashMap::from([("src.tif".to_string(), src)]),
            cached: HashMap::new(),
            lru: Default::default(),
            levels: Default::default(),
            eager_budget: None,
            held: HashMap::new(),
            warped_blocks: WarpedBlockCache::default(),
            parsed_warp: None,
        };
        let mut batch = BatchState::new(&reader, &doc, &[1, 2], &elements, Window::full(cols, rows), (cols, rows));
        let source_key = reader.source_key("src.tif", false);
        assert_eq!(batch.siblings.get(&source_key).map(Vec::len), Some(tiles * 2));
        let src_ref = reader.sources.get("src.tif").unwrap();
        batch.prepare_source(&source_key, (cols, rows), &[], src_ref);
        assert!(!batch.siblings.contains_key(&source_key), "prepare_source must consume siblings once");
        assert_eq!(batch.groups.len(), tiles, "each distinct tile area forms one 2-band group");
        assert!(batch.groups.values().all(|g| g.remaining_bands.iter().copied().collect::<Vec<_>>() == vec![1, 2]));
        // Subsequent prepare_source calls are O(1) no-ops.
        batch.prepare_source(&source_key, (cols, rows), &[], src_ref);
        assert_eq!(batch.groups.len(), tiles);

        // End-to-end read batches each distinct tile across bands 1 and 2 (32 reads instead of 64).
        let mut vrt = LazyRaster::from_source(
            crate::ops::raster_header(
                Grid { width: cols, height: rows, geo_transform: [0., 1., 0., rows as f64, 0., -1.] },
                DataType::F64,
                2,
                None,
                &Default::default(),
            )
            .unwrap(),
            Box::new(reader),
        );
        let got = vrt.read().unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), tiles);
        assert!(read_bands.lock().unwrap().iter().all(|b| b == &[1, 2]));

        let (src_ref2, _, _) = counting_f64_source(cols, rows, 2);
        let mut vrt_ref = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_ref2)]))
            .unwrap();
        let b1 = vrt_ref.read_window(Window::full(cols, rows), &WindowOptions { bands: vec![1], ..Default::default() }).unwrap();
        let b2 = vrt_ref.read_window(Window::full(cols, rows), &WindowOptions { bands: vec![2], ..Default::default() }).unwrap();
        let mut expected = b1.raster.data.to_f64_vec();
        expected.extend(b2.raster.data.to_f64_vec());
        assert_eq!(got.raster.data.to_f64_vec(), expected);
    }

    #[test]
    fn speculative_batch_resource_refusal_retries_single_band() {
        use std::sync::atomic::Ordering;
        let (inner_w, inner_h) = (64usize, 64usize);
        let (outer_w, outer_h) = (32usize, 32usize);
        // Scaled sources keep the inner VRT off the direct and plain-copy paths, on the composited
        // one whose working set the limits below are set against.
        let inner_xml = format!(
            "<VRTDataset rasterXSize=\"{inner_w}\" rasterYSize=\"{inner_h}\">{}</VRTDataset>",
            (1..=2)
                .map(|b| format!(
                    "<VRTRasterBand dataType=\"Float64\" band=\"{b}\">\
                     <ComplexSource><SourceFilename>leaf.tif</SourceFilename><SourceBand>{b}</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{inner_w}\" ySize=\"{inner_h}\"/>\
                     <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{inner_w}\" ySize=\"{inner_h}\"/><ScaleRatio>1</ScaleRatio></ComplexSource></VRTRasterBand>"
                ))
                .collect::<String>()
        );
        let outer_xml = format!(
            "<VRTDataset rasterXSize=\"{outer_w}\" rasterYSize=\"{outer_h}\">{}</VRTDataset>",
            (1..=2)
                .map(|b| format!(
                    "<VRTRasterBand dataType=\"Float64\" band=\"{b}\">\
                     <SimpleSource><SourceFilename>inner.vrt</SourceFilename><SourceBand>{b}</SourceBand>\
                     <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{inner_w}\" ySize=\"{inner_h}\"/>\
                     <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{outer_w}\" ySize=\"{outer_h}\"/></SimpleSource></VRTRasterBand>"
                ))
                .collect::<String>()
        );
        let dir = tempfile::tempdir().unwrap();
        let make_nested = || {
            let (leaf, reads, bands) = counting_f64_source(inner_w, inner_h, 2);
            let inner = VirtualRaster::from_xml(&inner_xml)
                .unwrap()
                .into_lazy_with_files(dir.path(), HashMap::from([("leaf.tif".to_string(), leaf)]))
                .unwrap();
            let outer = VirtualRaster::from_xml(&outer_xml)
                .unwrap()
                .into_lazy_with_files(dir.path(), HashMap::from([("inner.vrt".to_string(), inner)]))
                .unwrap();
            (outer, reads, bands)
        };

        // Generous limit: outer batches [1, 2] and inner satisfies it in one 2-band leaf read.
        let (mut outer_ok, reads_ok, bands_ok) = make_nested();
        let baseline = {
            let _limit = TestWorkingSetLimit::set(512 * 1024);
            outer_ok.read().unwrap()
        };
        assert_eq!(reads_ok.load(Ordering::Relaxed), 1);
        assert_eq!(*bands_ok.lock().unwrap(), vec![vec![1, 2]]);

        // At 176 KiB the inner 64x64 2-band Float64 VRT rejects a 2-band read with ResourceLimit
        // while each single band fits on its own.
        let (leaf_probe, _, _) = counting_f64_source(inner_w, inner_h, 2);
        let mut inner_probe = VirtualRaster::from_xml(&inner_xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("leaf.tif".to_string(), leaf_probe)]))
            .unwrap();
        {
            let _limit = TestWorkingSetLimit::set(176 * 1024);
            let err = inner_probe
                .read_window(Window::full(inner_w, inner_h), &WindowOptions { bands: vec![1, 2], ..Default::default() })
                .unwrap_err();
            assert!(err.is_resource_refusal(), "expected resource refusal on inner 2-band read, got {err:?}");
            inner_probe.read_window(Window::full(inner_w, inner_h), &WindowOptions { bands: vec![1], ..Default::default() }).unwrap();
            inner_probe.read_window(Window::full(inner_w, inner_h), &WindowOptions { bands: vec![2], ..Default::default() }).unwrap();
        }

        // Outer admits the 2-band batch at ~104 KiB <= 176 KiB, gets ResourceLimit from the inner
        // 2-band read, treats it as a batch miss, and falls back to single-band reads that match
        // the baseline pixel-for-pixel.
        let (mut outer_tight, reads_tight, bands_tight) = make_nested();
        let got = {
            let _limit = TestWorkingSetLimit::set(176 * 1024);
            outer_tight.read().unwrap()
        };
        assert_eq!(reads_tight.load(Ordering::Relaxed), 2);
        assert_eq!(*bands_tight.lock().unwrap(), vec![vec![1], vec![2]]);
        assert_eq!(got.raster.data.to_f64_vec(), baseline.raster.data.to_f64_vec());

        // When the single-band retry also fails with ResourceLimit, that error propagates.
        let (mut outer_too_tight, _, _) = make_nested();
        let err = {
            let _limit = TestWorkingSetLimit::set(112 * 1024);
            outer_too_tight.read().unwrap_err()
        };
        assert!(err.is_resource_refusal(), "expected single-band ResourceLimit to propagate, got {err:?}");

        // Non-resource-refusal errors from the speculative multi-band read propagate immediately
        // without falling back to a single-band retry.
        struct FailMultiBand {
            reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl WindowSource for FailMultiBand {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn reads_by_window(&self) -> bool {
                true
            }
            fn read(&mut self, _level: usize, _window: Window, bands: &[usize]) -> Result<RasterData> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                if bands.len() > 1 {
                    return Err(Error::InvalidData("corrupt multi-band block".into()));
                }
                Ok(RasterData::F64(vec![0.0; 64 * 64]))
            }
        }
        let fail_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail_header = crate::ops::raster_header(
            Grid { width: inner_w, height: inner_h, geo_transform: [0., 1., 0., inner_h as f64, 0., -1.] },
            DataType::F64,
            2,
            None,
            &Default::default(),
        )
        .unwrap();
        let fail_src = LazyRaster::from_source(fail_header, Box::new(FailMultiBand { reads: fail_reads.clone() }));
        let mut outer_fail = VirtualRaster::from_xml(&outer_xml)
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("inner.vrt".to_string(), fail_src)]))
            .unwrap();
        let err = outer_fail.read().unwrap_err();
        assert!(matches!(err, Error::InvalidData(_)), "expected InvalidData to propagate immediately, got {err:?}");
        assert_eq!(fail_reads.load(Ordering::Relaxed), 1, "non-resource error must not trigger single-band retry");
    }

    #[test]
    fn batch_group_tracks_distinct_remaining_bands_in_order() {
        let key = BatchKey {
            supplied: true,
            path: "src.tif".into(),
            overview: None,
            area: (0, 0, 8, 8),
            data_type: std::mem::discriminant(&DataType::F64),
        };
        let mut batch = BatchState {
            full: (8, 8),
            level: (8, 8),
            window: Window::full(8, 8),
            siblings: HashMap::new(),
            groups: HashMap::from([(
                key.clone(),
                BatchGroup {
                    remaining_bands: std::collections::VecDeque::from([2, 1, 2, 3]),
                    remaining_counts: HashMap::from([(1, 1), (2, 2), (3, 1)]),
                },
            )]),
            cached: HashMap::new(),
            cached_bytes: 0,
        };

        assert_eq!(batch.planned_batch_summary(&key, 2), Some((3, 4)));
        assert_eq!(batch.planned_batch_summary(&key, 4), None);
        assert_eq!(batch.planned_batch_bands(&key), vec![2, 1, 3]);

        // Consuming the first occurrence of band 2 keeps band 2 in remaining_counts (count = 1),
        // while shifting the ordered deduplicated list to [1, 2, 3].
        batch.consume_planned(&key, 2);
        assert_eq!(batch.planned_batch_summary(&key, 1), Some((3, 3)));
        assert_eq!(batch.planned_batch_bands(&key), vec![1, 2, 3]);

        // Consuming band 1 drops distinct count from 3 to 2.
        batch.consume_planned(&key, 1);
        assert_eq!(batch.planned_batch_summary(&key, 1), None);
        assert_eq!(batch.planned_batch_summary(&key, 2), Some((2, 2)));
        assert_eq!(batch.planned_batch_bands(&key), vec![2, 3]);

        // Consuming the last occurrence of band 2 leaves only 1 remaining use -> no batch.
        batch.consume_planned(&key, 2);
        assert_eq!(batch.planned_batch_summary(&key, 3), None);

        batch.consume_planned(&key, 3);
        assert!(!batch.groups.contains_key(&key));
    }

    #[test]
    fn source_cache_uses_resolved_references_and_lru() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("dataset.vrt").to_string_lossy().into_owned();
        let document =
            VirtualRaster::from_xml("<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"><VRTRasterBand dataType=\"Byte\"/></VRTDataset>")
                .unwrap();
        let mut reader = Reader {
            allow_unmapped: true,
            asset_policy: None,
            description: std::sync::Arc::new(document),
            mask: None,
            base: base.clone(),
            sources: HashMap::new(),
            cached: HashMap::new(),
            lru: Default::default(),
            levels: Default::default(),
            eager_budget: None,
            held: HashMap::new(),
            warped_blocks: WarpedBlockCache::default(),
            parsed_warp: None,
        };
        for index in 0..33 {
            std::fs::write(dir.path().join(format!("{index}.asc")), "ncols 1\nnrows 1\nxllcorner 0\nyllcorner 0\ncellsize 1\n7\n").unwrap();
        }
        for index in 0..32 {
            reader.source(&format!("{index}.asc"), true).unwrap();
        }
        reader.source("0.asc", true).unwrap();
        reader.source("32.asc", true).unwrap();
        assert_eq!(reader.cached.len(), 32);
        assert!(reader.cached.contains_key(&resolve_reference(&base, "0.asc", true)));
        assert!(!reader.cached.contains_key(&resolve_reference(&base, "1.asc", true)));
        // Absolute and relative aliases of the same reference share their reader.
        reader.source(&dir.path().join("0.asc").to_string_lossy(), false).unwrap();
        assert_eq!(reader.cached.len(), 32);
        assert_eq!(resolve_reference(&base, "0.asc", false), "0.asc");
        assert_ne!(resolve_reference(&base, "0.asc", true), "0.asc");
    }

    #[test]
    fn common_band_types_follow_gdal_union() {
        use DataType::*;
        assert_eq!(super::union_value(F32, f32::MIN as f64), F32);
        assert_eq!(super::union_value(F32, 16_777_217.), F64);
        for (a, b, expected) in [(U8, F32, F32), (U8, F64, F64), (U16, I16, I32), (U32, I32, I64), (U32, F32, F64), (U64, I64, F64)] {
            assert_eq!(super::super::common_type([a, b]), expected);
            assert_eq!(super::super::common_type([b, a]), expected);
        }
    }

    #[test]
    fn mixed_types_promote_without_losing_native_band_rounding() {
        let grid = Grid { width: 2, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] };
        let source = crate::ops::build_raster(
            grid,
            vec![vec![1.250000000001, 2.75]],
            DataType::F64,
            None,
            &crate::crs::SpatialRef::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        let band = |dtype: &str, derived: bool| {
            format!(
                "<VRTRasterBand dataType=\"{dtype}\"{}>{}{}{}</VRTRasterBand>",
                if derived { " subClass=\"VRTDerivedRasterBand\"" } else { "" },
                if derived { "<PixelFunctionType>sum</PixelFunctionType><SourceTransferType>Float64</SourceTransferType>" } else { "" },
                self::source("SimpleSource", ""),
                if derived { self::source("SimpleSource", "") } else { String::new() }
            )
        };
        let text = format!(
            "<VRTDataset rasterXSize=\"2\" rasterYSize=\"1\">{}{}{}{}</VRTDataset>",
            band("Byte", false),
            band("Float32", false),
            band("Float64", false),
            band("Byte", true)
        );
        let dir = tempfile::tempdir().unwrap();
        crate::write_raster_dataset(&source, dir.path().join("source.tif").to_str().unwrap(), &Default::default()).unwrap();
        let plain =
            format!("<VRTDataset rasterXSize=\"2\" rasterYSize=\"1\">{}{}</VRTDataset>", band("Byte", false), band("Float64", false));
        let materialized = VrtDataset::from_xml(&plain).unwrap().materialize(dir.path()).unwrap();
        assert_eq!(materialized.raster.data_type, DataType::F64);
        assert_eq!(materialized.raster.data.to_f64_vec(), vec![1., 3., 1.250000000001, 2.75]);
        let document = VirtualRaster::from_xml(&text).unwrap();
        let mut lazy = document.into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(source))])).unwrap();
        assert_eq!(lazy.header().raster.data_type, DataType::F64);
        let out = lazy.read().unwrap();
        assert_eq!(out.raster.data.to_f64_vec(), vec![1., 3., 1.25, 2.75, 1.250000000001, 2.75, 3., 6.]);
        for (band, dtype, expected) in
            [(1, DataType::U8, vec![1., 3.]), (2, DataType::F32, vec![1.25, 2.75]), (3, DataType::F64, vec![1.250000000001, 2.75])]
        {
            let out = lazy.read_window(Window::full(2, 1), &WindowOptions { bands: vec![band], ..Default::default() }).unwrap();
            assert_eq!(out.raster.data_type, dtype);
            assert_eq!(out.raster.data.to_f64_vec(), expected);
        }
    }

    #[test]
    fn warped_working_type_precedes_resampling_and_selected_buffer_conversion() {
        let source = || {
            crate::ops::build_raster(
                Grid { width: 3, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
                vec![vec![0., 0.25, -9999.], vec![1.250000000001, 2.75, 9.]],
                DataType::F64,
                None,
                &Default::default(),
                crate::ops::convert_value,
            )
            .unwrap()
        };
        for (working, value) in [
            ("<WorkingDataType>Float32</WorkingDataType>", 1.25),
            ("<WorkingDataType>Float64</WorkingDataType>", 1.250000000001),
            ("", 1.250000000001),
            ("<WorkingDataType>Unknown</WorkingDataType>", 1.250000000001),
        ] {
            let xml = format!(
                "<VRTDataset rasterXSize=\"3\" rasterYSize=\"1\" subClass=\"VRTWarpedDataset\"><GeoTransform>0,1,0,1,0,-1</GeoTransform><VRTRasterBand dataType=\"Byte\"><NoDataValue>0</NoDataValue></VRTRasterBand><VRTRasterBand dataType=\"Float64\"><NoDataValue>0</NoDataValue></VRTRasterBand><GDALWarpOptions>{working}<Option name=\"UNIFIED_SRC_NODATA\">PARTIAL</Option><SourceDataset>source.tif</SourceDataset><BandList><BandMapping src=\"1\" dst=\"1\"><SrcNoDataReal>-9999</SrcNoDataReal><DstNoDataReal>0</DstNoDataReal></BandMapping><BandMapping src=\"2\" dst=\"2\"><SrcNoDataReal>-9999</SrcNoDataReal><DstNoDataReal>0</DstNoDataReal></BandMapping></BandList></GDALWarpOptions></VRTDataset>"
            );
            let mut lazy = VirtualRaster::from_xml(&xml)
                .unwrap()
                .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(source()))]))
                .unwrap();
            let all = lazy.read().unwrap();
            assert_eq!(all.raster.data_type, DataType::F64);
            assert_eq!(all.raster.data.to_f64_vec(), vec![0., 0.25, 0., value, 2.75, 9.], "{working}");
            let byte = lazy.read_window(Window::full(3, 1), &WindowOptions { bands: vec![1], ..Default::default() }).unwrap();
            assert_eq!(byte.raster.data_type, DataType::U8);
            assert_eq!(byte.raster.data.to_f64_vec(), vec![0., 0., 0.]);
            let second = lazy.read_window(Window::full(3, 1), &WindowOptions { bands: vec![2], ..Default::default() }).unwrap();
            assert_eq!(second.raster.data.to_f64_vec(), vec![value, 2.75, 9.]);
            let invalid_xml = xml.replace("</GDALWarpOptions>", "<WorkingDataType>nonsense</WorkingDataType></GDALWarpOptions>");
            // Omitted working types infer from the source, band types and nodata values.
            if working.is_empty() {
                let mut bad = VirtualRaster::from_xml(&invalid_xml)
                    .unwrap()
                    .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(source()))]))
                    .unwrap();
                assert!(bad.read().unwrap_err().to_string().contains("data type"));
            }
        }
        assert_eq!(union_value(DataType::U8, -9999.), DataType::I16);
        assert_eq!(union_value(DataType::F32, 0.1), DataType::F64);
    }

    #[test]
    fn float_working_mask_casts_decimal_nodata_but_retains_metadata() {
        let raw = 1.23456789;
        for (source_nodata, destination) in [(raw, -99.), (raw, raw), (-9999., raw)] {
            let source = crate::ops::build_raster(
                Grid { width: 3, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
                vec![vec![raw, 2.5, 3.5]],
                DataType::F32,
                None,
                &Default::default(),
                crate::ops::convert_value,
            )
            .unwrap();
            let xml = format!(
                "<VRTDataset rasterXSize=\"3\" rasterYSize=\"1\" subClass=\"VRTWarpedDataset\"><GeoTransform>0,1,0,1,0,-1</GeoTransform><VRTRasterBand dataType=\"Float32\"><NoDataValue>{destination}</NoDataValue></VRTRasterBand><GDALWarpOptions><WorkingDataType>Float32</WorkingDataType><SourceDataset>source.tif</SourceDataset><BandList><BandMapping src=\"1\" dst=\"1\"><SrcNoDataReal>{source_nodata}</SrcNoDataReal><DstNoDataReal>{destination}</DstNoDataReal></BandMapping></BandList></GDALWarpOptions></VRTDataset>"
            );
            let mut lazy = VirtualRaster::from_xml(&xml)
                .unwrap()
                .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(source))]))
                .unwrap();
            assert_eq!(lazy.header().nodata(), Some(destination));
            let out = lazy.read().unwrap();
            assert_eq!(out.nodata(), Some(destination));
            assert_eq!(out.raster.data.to_f64_vec(), vec![(if source_nodata == raw { destination } else { raw }) as f32 as f64, 2.5, 3.5]);
        }
    }

    #[test]
    fn serialized_multiband_nodata_modes() {
        let source = || {
            crate::ops::build_raster(
                Grid { width: 1, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
                vec![vec![-9999.], vec![2.]],
                DataType::F64,
                Some(-9999.),
                &Default::default(),
                crate::ops::convert_value,
            )
            .unwrap()
        };
        for (label, src_nodata, unified, expected) in [
            ("partial", "<SrcNoDataReal>-9999</SrcNoDataReal>", "", vec![0., 2.]),
            ("ignore", "", "", vec![-9999., 2.]),
            ("unified", "<SrcNoDataReal>-9999</SrcNoDataReal>", "<Option name=\"UNIFIED_SRC_NODATA\">YES</Option>", vec![-9999., 2.]),
        ] {
            let xml = format!(
                "<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\" subClass=\"VRTWarpedDataset\"><GeoTransform>0,1,0,1,0,-1</GeoTransform><VRTRasterBand dataType=\"Float64\"><NoDataValue>0</NoDataValue></VRTRasterBand><VRTRasterBand dataType=\"Float64\"><NoDataValue>0</NoDataValue></VRTRasterBand><GDALWarpOptions>{unified}<SourceDataset>source.tif</SourceDataset><BandList><BandMapping src=\"1\" dst=\"1\">{src_nodata}</BandMapping><BandMapping src=\"2\" dst=\"2\">{src_nodata}</BandMapping></BandList></GDALWarpOptions></VRTDataset>"
            );
            let mut lazy = VirtualRaster::from_xml(&xml)
                .unwrap()
                .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(source()))]))
                .unwrap();
            assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), expected, "{label}");
        }
    }

    #[test]
    fn per_band_nodata_survives_tiff_and_window_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bands.tif");
        let mut ds = crate::ops::build_raster(
            Grid { width: 2, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
            vec![vec![1., 2.], vec![-202., 3.]],
            DataType::F64,
            None,
            &Default::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        ds.band_nodata = vec![None, Some(-202.)];
        let stats = crate::info::band_statistics(&ds, 1).unwrap();
        assert_eq!((stats.min, stats.max, stats.valid_count), (3., 3., 1));
        let translated =
            crate::ops::translate::translate(&ds, &crate::ops::translate::TranslateOptions { bands: vec![2, 1, 2], ..Default::default() })
                .unwrap();
        assert_eq!(translated.band_nodata, vec![Some(-202.), None, Some(-202.)]);
        assert_eq!(translated.raster.data.to_f64_vec(), vec![-202., 3., 1., 2., -202., 3.]);
        let cleared = crate::ops::translate::translate(
            &ds,
            &crate::ops::translate::TranslateOptions { assign_nodata: Some(None), ..Default::default() },
        )
        .unwrap();
        assert_eq!(cleared.band_nodata, vec![None, None]);
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let mut lazy = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(lazy.band_nodata(1), None);
        assert_eq!(lazy.band_nodata(2), Some(-202.));
        let selected = lazy.read_window(Window::new(0, 0, 2, 1), &WindowOptions { bands: vec![2, 1, 2], overview: None }).unwrap();
        assert_eq!(selected.band_nodata, vec![Some(-202.), None, Some(-202.)]);
        assert_eq!(selected.nodata(), Some(-202.));
        let all = lazy.read().unwrap();
        assert_eq!(all.band_nodata, ds.band_nodata);
        ds.band_nodata.clear();
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let lazy = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(lazy.band_nodata(2), None);
    }

    #[test]
    fn generic_pam_does_not_replace_native_nodata() {
        let mut ds = raster();
        ds.has_nodata = true;
        ds.raster.nodata = 1.70141e38_f32 as f64;
        let pam = crate::drivers::common::parse_pam(
            "<PAMDataset><PAMRasterBand band=\"1\"><NoDataValue>-32768</NoDataValue></PAMRasterBand></PAMDataset>",
        );
        crate::drivers::nodata::apply(pam, &mut ds);
        assert_eq!(ds.nodata(), Some(1.70141e38_f32 as f64));
        assert!(ds.band_nodata.is_empty());
    }

    #[test]
    fn sidecar_updates_preserve_metadata_in_memory() {
        let files = crate::memfs::Mount::new([("bands.tif.aux.xml".into(), b"<PAMDataset><SRS>EPSG:4326</SRS><Metadata><MDI key=\"STATISTICS_MEAN\">12.5</MDI></Metadata><PAMRasterBand band=\"1\"><Description>first</Description><NoDataValue>-1</NoDataValue></PAMRasterBand></PAMDataset>".to_vec())]).unwrap();
        let path = files.path().join("bands.tif");
        crate::drivers::common::write_band_nodata_pam(&path, &[Some(-101.), None]).unwrap();
        let xml = String::from_utf8(crate::memfs::read(&files.path().join("bands.tif.aux.xml")).unwrap()).unwrap();
        assert!(xml.contains("<SRS>EPSG:4326</SRS>"));
        assert!(xml.contains("STATISTICS_MEAN"));
        assert!(xml.contains("<Description>first</Description>"));
        let pam = crate::drivers::common::read_pam(&path).unwrap();
        assert_eq!(pam.band_nodata, vec![(1, -101.)]);
    }

    /// A VRT over `sources` (absolute paths, at `DstRect`s `(x, y)` of `w` x `h` source pixels
    /// each, one for one), `width` x `height` Float32 pixels, with `extra` after its band.
    fn mosaic(width: usize, height: usize, sources: &[(&Path, usize, usize, usize, usize)], extra: &str) -> String {
        let simple = sources
            .iter()
            .map(|(path, x, y, w, h)| {
                format!(
                    "<SimpleSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{w}\" ySize=\"{h}\"/><DstRect xOff=\"{x}\" yOff=\"{y}\" xSize=\"{w}\" ySize=\"{h}\"/></SimpleSource>",
                    path.display()
                )
            })
            .collect::<String>();
        format!(
            "<VRTDataset rasterXSize=\"{width}\" rasterYSize=\"{height}\"><GeoTransform>0,1,0,{height},0,-1</GeoTransform><VRTRasterBand dataType=\"Float32\" band=\"1\">{simple}</VRTRasterBand>{extra}</VRTDataset>"
        )
    }

    fn open(xml: &str) -> LazyRaster {
        VirtualRaster::from_xml(xml).unwrap().into_lazy_with_files(Path::new(""), HashMap::new()).unwrap()
    }

    fn level(raster: &mut LazyRaster, overview: Option<usize>, window: Window) -> Vec<f64> {
        raster.read_window(window, &WindowOptions { bands: vec![1], overview }).unwrap().raster.data.to_f64_vec()
    }

    /// Reference: band RasterIO on the #1386 fixture in GDAL 3.13.2.
    #[test]
    fn resampled_vrt_uses_source_nodata_without_declaring_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("finite.tif");
        let nodata = -9999.;
        let grid = Grid { width: 97, height: 83, geo_transform: [140., 0.01, 0., -30., 0., -0.01] };
        let pixels = (0..97 * 83).map(|i| if i / 97 < 7 && i % 97 < 11 { nodata } else { (i as f64 / 17.).sin() * 100. }).collect();
        let ds = crate::ops::build_raster(grid, vec![pixels], DataType::F32, Some(nodata), &Default::default(), crate::ops::convert_value)
            .unwrap();
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        for (tag, extra) in [("SimpleSource", ""), ("ComplexSource", ""), ("ComplexSource", "<UseMaskBand>true</UseMaskBand>")] {
            let xml = format!(
                "<VRTDataset rasterXSize=\"97\" rasterYSize=\"83\"><GeoTransform>140,0.01,0,-30,0,-0.01</GeoTransform><VRTRasterBand dataType=\"Float32\">\
                 <{tag}><SourceFilename>{}</SourceFilename><SourceBand>1</SourceBand>{extra}</{tag}></VRTRasterBand></VRTDataset>",
                path.display()
            );
            let mut vrt = open(&xml);
            for (resampling, expected) in [
                (Resampling::Average, [18.972517f32, -26.613281, -1.0262789, 19.842974]),
                (Resampling::Rms, [60.052414, 67.680595, 77.75731, 72.3356]),
                (Resampling::Mode, [60.284237, 64.87056, 99.55885, 69.681595]),
                (Resampling::Bilinear, [-19.71249, -18.50425, -1.7108089, 5.8429847]),
                (Resampling::Cubic, [-22.98734, -19.03496, -0.97358817, 5.529083]),
                (Resampling::CubicSpline, [-9.701066, -6.7617493, -1.7608149, 0.15464005]),
                (Resampling::Lanczos, [-19.798922, -14.076563, 2.0010724, 3.1933067]),
            ] {
                let opts = ResampledReadOptions {
                    bands: vec![1],
                    window: Some((0., 0., 24., 16.)),
                    size: (2, 2),
                    resampling,
                    ..Default::default()
                };
                let (read, masks) = vrt.read_resampled_with_masks(&opts).unwrap();
                assert_eq!(read.raster.data.to_f64_vec(), expected.map(f64::from), "{tag} {extra} {resampling:?}");
                assert_eq!(read.band_nodata(1), None);
                assert_eq!(read.geo_transform(), [140., 0.12, 0., -30., 0., -0.08]);
                assert_eq!(masks, [255; 4]);
            }
            let mut opts = ResampledReadOptions {
                window: Some((0., 0., 8., 4.)),
                size: (2, 2),
                resampling: Resampling::Average,
                ..Default::default()
            };
            let fill = if extra.is_empty() { nodata } else { 0. };
            assert_eq!(vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec(), [fill; 4]);
            opts.resampling = Resampling::Nearest;
            assert_eq!(vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec(), [nodata; 4]);
            opts.resampling = Resampling::Average;
            opts.size = (8, 4);
            assert_eq!(vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec(), [nodata; 32]);
        }
    }

    /// GDAL 3.13.2 forwards to each overview when one is available. Without overviews it
    /// composites the masked sources first and includes the resulting zero background.
    #[test]
    fn resampled_mosaic_honors_different_source_nodata() {
        let dir = tempfile::tempdir().unwrap();
        for with_overviews in [false, true] {
            let mut sources = String::new();
            for (i, (value, nodata)) in [(10., -99.), (20., -999.)].into_iter().enumerate() {
                let path = dir.path().join(format!("{with_overviews}-{i}.tif"));
                let grid = Grid { width: 16, height: 16, geo_transform: [0., 1., 0., 16., 0., -1.] };
                let pixels =
                    (0..256).map(|j| if (j / 16 < 4 && j % 16 < 4) || (j / 16 < 8 && j % 16 == 0) { nodata } else { value }).collect();
                let ds = crate::ops::build_raster(
                    grid,
                    vec![pixels],
                    DataType::F32,
                    Some(nodata),
                    &Default::default(),
                    crate::ops::convert_value,
                )
                .unwrap();
                let opts = crate::RasterWriteOptions {
                    overviews: if with_overviews { vec![2] } else { vec![] },
                    overview_resampling: Some("average".into()),
                    ..Default::default()
                };
                crate::write_raster_dataset(&ds, path.to_str().unwrap(), &opts).unwrap();
                sources += &placed_source(&path, [0, 0, 16, 16], [i * 16, 0, 16, 16], "")
                    .replace("<SimpleSource>", "<ComplexSource><UseMaskBand>true</UseMaskBand>")
                    .replace("</SimpleSource>", "</ComplexSource>");
            }
            let xml = format!(
                "<VRTDataset rasterXSize=\"32\" rasterYSize=\"16\"><VRTRasterBand dataType=\"Float32\">{sources}</VRTRasterBand></VRTDataset>"
            );
            let mut vrt = open(&xml);
            let opts = ResampledReadOptions { size: (8, 4), resampling: Resampling::Average, ..Default::default() };
            let data = vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec();
            let (lower_first, lower_second) = if with_overviews { (10., 20.) } else { (7.5, 15.) };
            assert_eq!(&data[..16], &[0., 10., 10., 10., 0., 20., 20., 20., lower_first, 10., 10., 10., lower_second, 20., 20., 20.]);
            assert_eq!(&data[16..], &[10., 10., 10., 10., 20., 20., 20., 20.].repeat(2));
        }
    }

    /// Reference: GDAL 3.13.2 keeps fractional source averages for a floating output or scaling.
    #[test]
    fn resampled_complex_source_scales_before_rounding() {
        let grid = Grid { width: 4, height: 2, geo_transform: [0., 1., 0., 2., 0., -1.] };
        let raster = crate::ops::build_raster(
            grid,
            vec![vec![0., 1., 2., 3., 0., 1., 2., 3.]],
            DataType::I16,
            None,
            &Default::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        for (tag, dtype, extra, expected) in
            [("SimpleSource", "Float32", "", [0.5, 2.5]), ("ComplexSource", "Int16", "<ScaleRatio>3</ScaleRatio>", [2., 8.])]
        {
            let xml = format!(
                "<VRTDataset rasterXSize=\"4\" rasterYSize=\"2\"><VRTRasterBand dataType=\"{dtype}\">{}</VRTRasterBand></VRTDataset>",
                source(tag, extra)
            );
            let mut vrt = VirtualRaster::from_xml(&xml)
                .unwrap()
                .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(raster.clone()))]))
                .unwrap();
            let opts = ResampledReadOptions { size: (2, 1), resampling: Resampling::Average, ..Default::default() };
            assert_eq!(vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec(), expected);
        }
    }

    /// Reference: GDAL 3.13.2 forwards the requested floating buffer type through nested VRTs.
    #[test]
    fn resampled_nested_vrt_preserves_fractional_working_samples() {
        let grid = Grid { width: 4, height: 2, geo_transform: [0., 1., 0., 2., 0., -1.] };
        let raster = crate::ops::build_raster(
            grid,
            vec![vec![0., 1., 2., 3., 0., 1., 2., 3.]],
            DataType::I16,
            None,
            &Default::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        let options = ResampledReadOptions { size: (2, 1), resampling: Resampling::Average, ..Default::default() };
        for shared in [false, true] {
            for (name, dtype) in [("Float32", DataType::F32), ("Float64", DataType::F64)] {
                let xml = format!(
                    "<VRTDataset rasterXSize=\"4\" rasterYSize=\"2\"><VRTRasterBand dataType=\"Int16\">{}</VRTRasterBand></VRTDataset>",
                    source("SimpleSource", "")
                );
                let mut inner = VirtualRaster::from_xml(&xml)
                    .unwrap()
                    .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(raster.clone()))]))
                    .unwrap();
                assert_eq!(inner.read_resampled(&options).unwrap().raster.data.to_f64_vec(), [1., 3.]);
                let inner = if shared { inner.shared() } else { inner };
                let xml = format!(
                    "<VRTDataset rasterXSize=\"4\" rasterYSize=\"2\"><VRTRasterBand dataType=\"{name}\">{}</VRTRasterBand></VRTDataset>",
                    source("SimpleSource", "").replace("source.tif", "inner.vrt")
                );
                let mut outer =
                    VirtualRaster::from_xml(&xml).unwrap().into_lazy(Path::new(""), HashMap::from([("inner.vrt".into(), inner)])).unwrap();
                let result = outer.read_resampled(&options).unwrap();
                assert_eq!(result.raster.data.data_type(), dtype);
                assert_eq!(result.raster.data.to_f64_vec(), [0.5, 2.5], "{name}, shared={shared}");
            }
        }
    }

    /// Reference: GDAL 3.13.2 retains declared-band range and ComplexSource conversions when
    /// an outer VRT requests floating samples from an inner band.
    #[test]
    fn resampled_nested_vrt_retains_declared_band_conversions() {
        let grid = Grid { width: 4, height: 2, geo_transform: [0., 1., 0., 2., 0., -1.] };
        for (source_type, inner_type, outer_type, tag, extra, row, expected) in [
            (DataType::I32, "Int16", "Float32", "SimpleSource", "", [40000.; 4], [32767.; 2]),
            (DataType::I16, "Int16", "Float32", "ComplexSource", "<ScaleRatio>3</ScaleRatio>", [0., 1., 2., 3.], [2., 8.]),
            (DataType::I16, "Int16", "Float32", "ComplexSource", "<NODATA>-99</NODATA>", [0., 1., 2., 3.], [0.5, 2.5]),
            (
                DataType::I16,
                "Int16",
                "Float32",
                "ComplexSource",
                "<NODATA>-99</NODATA><ScaleOffset>0</ScaleOffset>",
                [0., 1., 2., 3.],
                [1., 3.],
            ),
            (
                DataType::I16,
                "Int16",
                "Float32",
                "ComplexSource",
                "<NODATA>-99</NODATA><ScaleRatio>1</ScaleRatio>",
                [0., 1., 2., 3.],
                [1., 3.],
            ),
            (DataType::I16, "Int16", "Float32", "ComplexSource", "<UseMaskBand>true</UseMaskBand>", [0., 1., 2., 3.], [1., 3.]),
            (DataType::I16, "Int16", "Float32", "ComplexSource", "", [0., 1., 2., 3.], [1., 3.]),
            (DataType::I32, "Float32", "Float64", "SimpleSource", "", [16777217.; 4], [16777217.; 2]),
            (DataType::I32, "Float32", "Float64", "ComplexSource", "", [16777217.; 4], [16777216.; 2]),
        ] {
            let raster =
                crate::ops::build_raster(grid, vec![row.repeat(2)], source_type, None, &Default::default(), crate::ops::convert_value)
                    .unwrap();
            let xml = format!(
                "<VRTDataset rasterXSize=\"4\" rasterYSize=\"2\"><VRTRasterBand dataType=\"{inner_type}\">{}</VRTRasterBand></VRTDataset>",
                source(tag, extra)
            );
            let inner = VirtualRaster::from_xml(&xml)
                .unwrap()
                .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(raster))]))
                .unwrap();
            let xml = format!(
                "<VRTDataset rasterXSize=\"4\" rasterYSize=\"2\"><VRTRasterBand dataType=\"{outer_type}\">{}</VRTRasterBand></VRTDataset>",
                source("SimpleSource", "").replace("source.tif", "inner.vrt")
            );
            let mut outer =
                VirtualRaster::from_xml(&xml).unwrap().into_lazy(Path::new(""), HashMap::from([("inner.vrt".into(), inner)])).unwrap();
            let options = ResampledReadOptions { size: (2, 1), resampling: Resampling::Average, ..Default::default() };
            assert_eq!(outer.read_resampled(&options).unwrap().raster.data.to_f64_vec(), expected, "{tag}, {extra}, {inner_type}");
        }
    }

    /// Reference: GDAL 3.13.2 keeps native kernel precision before converting VRT buffers.
    #[test]
    fn resampled_vrt_preserves_native_kernel_precision() {
        let third = f64::from(1.0_f32 / 3.0);
        for (source_type, output_type, tag, extra, row, expected) in [
            (DataType::U8, "Float64", "SimpleSource", "", vec![0., 1., 0.], 0.),
            (DataType::U16, "Float64", "SimpleSource", "", vec![0., 1., 0.], 0.),
            (DataType::I16, "Float64", "SimpleSource", "", vec![0., 1., 0.], third),
            (DataType::I16, "Float64", "ComplexSource", "<ScaleRatio>0.1</ScaleRatio>", vec![0., 1., 0.], third * 0.1),
            (DataType::I32, "Float32", "SimpleSource", "", vec![16777217., 16777218.], 16777218.),
            (DataType::I32, "Float32", "ComplexSource", "", vec![16777217., 16777218.], 16777218.),
        ] {
            let width = row.len();
            let grid = Grid { width, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] };
            let raster =
                crate::ops::build_raster(grid, vec![row], source_type, None, &Default::default(), crate::ops::convert_value).unwrap();
            let xml = format!(
                "<VRTDataset rasterXSize=\"{width}\" rasterYSize=\"1\"><VRTRasterBand dataType=\"{output_type}\">{}</VRTRasterBand></VRTDataset>",
                source(tag, extra)
            );
            let mut vrt = VirtualRaster::from_xml(&xml)
                .unwrap()
                .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(raster))]))
                .unwrap();
            let options = ResampledReadOptions { size: (1, 1), resampling: Resampling::Average, ..Default::default() };
            assert_eq!(vrt.read_resampled(&options).unwrap().raster.data.to_f64_vec(), [expected], "{tag}, {source_type:?}, {extra}");
        }
    }

    /// Reference: GDAL 3.13.2 resamples a derived Float32 band at its native precision before
    /// supplying a Float64 buffer to an outer ComplexSource.
    #[test]
    fn resampled_derived_source_preserves_native_float_kernel_precision() {
        let grid = Grid { width: 2, height: 2, geo_transform: [0., 1., 0., 2., 0., -1.] };
        let raster = crate::ops::build_raster(
            grid,
            vec![vec![16777216., 16777218., 16777216., 16777218.]],
            DataType::F32,
            None,
            &Default::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        let xml = format!(
            "<VRTDataset rasterXSize=\"2\" rasterYSize=\"2\"><VRTRasterBand dataType=\"Float32\" subClass=\"VRTDerivedRasterBand\"><PixelFunctionType>sum</PixelFunctionType>{}</VRTRasterBand></VRTDataset>",
            source("SimpleSource", "")
        );
        let inner = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy(Path::new(""), HashMap::from([("source.tif".into(), LazyRaster::from(raster))]))
            .unwrap();
        let xml = format!(
            "<VRTDataset rasterXSize=\"2\" rasterYSize=\"2\"><VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand></VRTDataset>",
            source("ComplexSource", "<ScaleOffset>-16777216</ScaleOffset>").replace("source.tif", "inner.vrt")
        );
        let mut outer =
            VirtualRaster::from_xml(&xml).unwrap().into_lazy(Path::new(""), HashMap::from([("inner.vrt".into(), inner)])).unwrap();
        let options = ResampledReadOptions { size: (1, 1), resampling: Resampling::Average, ..Default::default() };
        assert_eq!(outer.read_resampled(&options).unwrap().raster.data.to_f64_vec(), [0.]);
    }

    /// A VRT that maps a source one for one has the source's overviews, and reads each from the
    /// source's own, pixel for pixel.
    #[test]
    fn a_vrt_has_its_source_s_overviews_and_reads_each_from_the_source_s() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let mut vrt = open(&mosaic(32, 32, &[(&path, 0, 0, 32, 32)], ""));
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8), (4, 4)]);
        assert_eq!(vrt.overviews(), source.overviews());
        for (i, (w, h)) in source.overviews().into_iter().enumerate() {
            let want = level(&mut source, Some(i), Window::full(w, h));
            let got = level(&mut vrt, Some(i), Window::full(w, h));
            assert_eq!(
                got.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                want.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "overview {i}"
            );
        }
    }

    /// A VRT has the overviews of its first source: a source without one of them is read from its
    /// nearest finer level (full resolution at worst), brought to the VRT's level by the source's
    /// resampling, here nearest.
    #[test]
    fn a_mosaic_has_its_first_source_s_overviews_and_reads_a_source_without_one_from_a_finer_level() {
        let dir = tempfile::tempdir().unwrap();
        let first = pyramid(dir.path());
        // 32 x 32 pixels constant over blocks of 8 x 8, with an overview of 2 only.
        for (name, overviews) in [("coarse.tif", vec![2]), ("none.tif", vec![])] {
            let path = dir.path().join(name);
            let values = (0..1024).map(|i| ((i / 32 / 8) * 4 + (i % 32) / 8) as f64).collect();
            let grid = Grid { width: 32, height: 32, geo_transform: [32., 1., 0., 32., 0., -1.] };
            let raster = crate::ops::build_raster(
                grid,
                vec![values],
                DataType::F32,
                None,
                &crate::crs::SpatialRef::from_epsg(3857).unwrap(),
                crate::ops::convert_value,
            )
            .unwrap();
            let options = crate::RasterWriteOptions { overviews, overview_resampling: Some("average".into()), ..Default::default() };
            crate::write_raster_dataset(&raster, path.to_str().unwrap(), &options).unwrap();
            let mut first_source = crate::open_raster_lazy(first.to_str().unwrap()).unwrap();
            let mut vrt = open(&mosaic(64, 32, &[(&first, 0, 0, 32, 32), (&path, 32, 0, 32, 32)], ""));
            assert_eq!(vrt.overviews(), vec![(32, 16), (16, 8), (8, 4)], "{name}");
            for (i, n) in [(1usize, 8usize), (2, 4)] {
                let got = level(&mut vrt, Some(i), Window::full(2 * n, n));
                let want = level(&mut first_source, Some(i), Window::full(n, n));
                let left: Vec<f64> = (0..n).flat_map(|r| got[r * 2 * n..r * 2 * n + n].to_vec()).collect();
                assert_eq!(left, want, "{name}, overview {i}: the first source's own");
                let right: Vec<f64> = (0..n).flat_map(|r| got[r * 2 * n + n..(r + 1) * 2 * n].to_vec()).collect();
                let blocks = n / 4;
                let expected: Vec<f64> = (0..n * n).map(|k| ((k / n / blocks) * 4 + (k % n) / blocks) as f64).collect();
                assert_eq!(right, expected, "{name}, overview {i}: the second source at the level");
            }
        }
    }

    /// A tile-like read of a level of a mosaic reads the sources in its window alone, each from
    /// its own level of that scale, or the nearest finer one; listing the levels reads nothing.
    #[test]
    fn a_reduced_read_of_a_mosaic_reads_the_sources_in_its_window_at_their_level() {
        use std::sync::{Arc, Mutex};
        type Reads = Arc<Mutex<Vec<(usize, usize, Window)>>>;
        struct Leveled {
            name: usize,
            overviews: Vec<(usize, usize)>,
            reads: Reads,
        }
        impl WindowSource for Leveled {
            fn overviews(&self) -> Vec<(usize, usize)> {
                self.overviews.clone()
            }
            fn read(&mut self, level: usize, w: Window, bands: &[usize]) -> Result<RasterData> {
                self.reads.lock().unwrap().push((self.name, level, w));
                Ok(RasterData::F64(vec![(self.name * 10 + level) as f64; w.width * w.height * bands.len()]))
            }
        }
        let reads: Reads = Arc::default();
        let grid = Grid { width: 64, height: 64, geo_transform: [0., 1., 0., 64., 0., -1.] };
        let mut sources = HashMap::new();
        let mut simple = String::new();
        for name in 0..4 {
            // The last source has no overview of a quarter.
            let overviews = if name == 3 { vec![(32, 32)] } else { vec![(32, 32), (16, 16)] };
            let header = crate::ops::raster_header(grid, DataType::F64, 1, None, &Default::default()).unwrap();
            let source = LazyRaster::from_source(header, Box::new(Leveled { name, overviews, reads: reads.clone() }));
            sources.insert(format!("s{name}.tif"), source);
            let (x, y) = (64 * (name % 2), 64 * (name / 2));
            simple += &format!(
                "<SimpleSource><SourceFilename>s{name}.tif</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"64\"/><DstRect xOff=\"{x}\" yOff=\"{y}\" xSize=\"64\" ySize=\"64\"/></SimpleSource>"
            );
        }
        let xml = format!(
            "<VRTDataset rasterXSize=\"128\" rasterYSize=\"128\"><VRTRasterBand dataType=\"Float64\">{simple}</VRTRasterBand></VRTDataset>"
        );
        let mut vrt = VirtualRaster::from_xml(&xml).unwrap().into_lazy(Path::new(""), sources).unwrap();
        assert_eq!(vrt.overviews(), vec![(64, 64), (32, 32)]);
        assert!(reads.lock().unwrap().is_empty());
        // At a quarter, the first source's quarter of the level: its own overview of a quarter.
        assert_eq!(level(&mut vrt, Some(1), Window::new(0, 0, 16, 16)), vec![2.; 256]);
        assert_eq!(*reads.lock().unwrap(), vec![(0, 2, Window::new(0, 0, 16, 16))]);
        reads.lock().unwrap().clear();
        // The last source's quarter: its overview of a half, the nearest finer level.
        assert_eq!(level(&mut vrt, Some(1), Window::new(16, 16, 16, 16)), vec![31.; 256]);
        assert_eq!(*reads.lock().unwrap(), vec![(3, 1, Window::new(0, 0, 32, 32))]);
    }

    /// A VRT lists the overviews of its first source alone: another source, here missing, is not
    /// opened until a read reaches it.
    #[test]
    fn a_vrt_takes_its_overviews_from_its_first_source_alone() {
        let dir = tempfile::tempdir().unwrap();
        let first = pyramid(dir.path());
        let missing = dir.path().join("missing.tif");
        let mut vrt = open(&mosaic(64, 32, &[(&first, 0, 0, 32, 32), (&missing, 32, 0, 32, 32)], ""));
        assert_eq!(vrt.overviews(), vec![(32, 16), (16, 8), (8, 4)]);
        let mut source = crate::open_raster_lazy(first.to_str().unwrap()).unwrap();
        assert_eq!(level(&mut vrt, Some(0), Window::new(0, 0, 16, 16)), level(&mut source, Some(0), Window::full(16, 16)));
        assert!(vrt.read_window(Window::new(16, 0, 16, 16), &WindowOptions { bands: vec![1], overview: Some(0) }).is_err());
    }

    /// A VRT at another scale than its first source has the source's overviews at its own scale,
    /// and reads each from the source's overview of the same pixels.
    #[test]
    fn a_vrt_at_half_its_source_s_resolution_has_the_source_s_coarser_overviews() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let xml = format!(
            "<VRTDataset rasterXSize=\"16\" rasterYSize=\"16\"><GeoTransform>0,2,0,32,0,-2</GeoTransform><VRTRasterBand dataType=\"Float32\" band=\"1\"><SimpleSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"32\" ySize=\"32\"/><DstRect xOff=\"0\" yOff=\"0\" xSize=\"16\" ySize=\"16\"/></SimpleSource></VRTRasterBand></VRTDataset>",
            path.display()
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(8, 8), (4, 4)]);
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(level(&mut vrt, Some(0), Window::full(8, 8)), level(&mut source, Some(1), Window::full(8, 8)));
        assert_eq!(level(&mut vrt, Some(1), Window::full(4, 4)), level(&mut source, Some(2), Window::full(4, 4)));
    }

    /// A kernel spans full-resolution pixels: a VRT with a kernel source has no overviews.
    #[test]
    fn a_vrt_with_a_kernel_source_has_no_overviews() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let kernel = format!(
            "<VRTDataset rasterXSize=\"32\" rasterYSize=\"32\"><VRTRasterBand dataType=\"Float32\"><KernelFilteredSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand><Kernel><Size>3</Size><Coefs>0 0 0 0 1 0 0 0 0</Coefs></Kernel></KernelFilteredSource></VRTRasterBand></VRTDataset>",
            path.display()
        );
        assert_eq!(open(&kernel).overviews(), Vec::<(usize, usize)>::new());
    }

    /// The mask band of a VRT is read at an overview from its sources' overviews too.
    #[test]
    fn a_vrt_s_mask_band_is_read_at_an_overview() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let mask = format!(
            "<MaskBand><VRTRasterBand dataType=\"Byte\"><SimpleSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></MaskBand>",
            path.display()
        );
        let mut vrt = open(&mosaic(32, 32, &[(&path, 0, 0, 32, 32)], &mask));
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        for (i, (w, h)) in source.overviews().into_iter().enumerate() {
            let values = level(&mut source, Some(i), Window::full(w, h));
            let want: Vec<u8> = values.iter().map(|&v| if v as u8 == 0 { 0 } else { 255 }).collect();
            assert_eq!(vrt.read_mask(Window::full(w, h), Some(i)).unwrap(), Some(want), "overview {i}");
        }
    }

    /// A derived band reads its sources' overview pixels at an overview, and its pixel function,
    /// here `mul`, applies to them. A product of averages is not an average of products, so the
    /// pixels show what was multiplied. It has the overviews of its first source.
    #[test]
    fn a_derived_band_applies_its_pixel_function_to_its_sources_overview_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (pyramid(dir.path()), leveled(dir.path(), "b.tif", (32, 32), &[2, 4, 8], |_, column| (2 * column + 1) as f64, None));
        let xml = format!(
            "<VRTDataset rasterXSize=\"32\" rasterYSize=\"32\"><VRTRasterBand dataType=\"Float64\" subClass=\"VRTDerivedRasterBand\"><PixelFunctionType>mul</PixelFunctionType><SourceTransferType>Float64</SourceTransferType>{}{}</VRTRasterBand></VRTDataset>",
            simple_source(&a, "1", None),
            simple_source(&b, "1", None)
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8), (4, 4)]);
        let mut a = crate::open_raster_lazy(a.to_str().unwrap()).unwrap();
        let mut b = crate::open_raster_lazy(b.to_str().unwrap()).unwrap();
        for (i, (w, h)) in a.overviews().into_iter().enumerate() {
            let window = Window::full(w, h);
            let want: Vec<f64> =
                level(&mut a, Some(i), window).into_iter().zip(level(&mut b, Some(i), window)).map(|(a, b)| a * b).collect();
            assert_eq!(level(&mut vrt, Some(i), window), want, "overview {i}");
        }
        // The top left pixel of the overview of a half: (0 + 1 + 1 + 2) / 4 times (1 + 3 + 1 + 3) / 4.
        assert_eq!(level(&mut vrt, Some(0), Window::new(0, 0, 1, 1)), vec![2.]);
    }

    /// A `ComplexSource`'s `LUT`, and its `ScaleOffset` and `ScaleRatio`, apply at an overview to
    /// the overview pixels it reads. The LUT doubles a value up to 16 and adds 16 above.
    #[test]
    fn a_complex_source_s_lut_and_scaling_apply_to_its_overview_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let band = |extra: &str| {
            format!(
                "<VRTRasterBand dataType=\"Float32\"><ComplexSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand>{extra}</ComplexSource></VRTRasterBand>",
                path.display()
            )
        };
        let xml = format!(
            "<VRTDataset rasterXSize=\"32\" rasterYSize=\"32\">{}{}</VRTDataset>",
            band("<LUT>0:0,16:32,1040:1056</LUT>"),
            band("<ScaleOffset>1</ScaleOffset><ScaleRatio>3</ScaleRatio>")
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8), (4, 4)]);
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let lut = |v: f64| if v <= 16. { 2. * v } else { v + 16. };
        let mut read = |overview: usize, window: Window, band: usize| {
            vrt.read_window(window, &WindowOptions { bands: vec![band], overview: Some(overview) }).unwrap().raster.data.to_f64_vec()
        };
        for (i, (w, h)) in source.overviews().into_iter().enumerate() {
            let window = Window::full(w, h);
            let pixels = level(&mut source, Some(i), window);
            assert_eq!(read(i, window, 1), pixels.iter().map(|&v| lut(v)).collect::<Vec<_>>(), "LUT, overview {i}");
            assert_eq!(read(i, window, 2), pixels.iter().map(|&v| 3. * v + 1.).collect::<Vec<_>>(), "scaling, overview {i}");
        }
        // The top left pixel of the overview of a half, (0 + 1 + 1 + 2) / 4 = 1: 2 by the LUT, 4 scaled.
        assert_eq!(read(0, Window::new(0, 0, 1, 1), 1), vec![2.]);
        assert_eq!(read(0, Window::new(0, 0, 1, 1), 2), vec![4.]);
    }

    /// A Float32 GeoTIFF of `width` x `height` pixels of `value(row, column)` at `dir/name`, with
    /// the overviews of `factors` by `average` (as [`pyramid`] writes its own) and, when given, an
    /// internal mask (0 for an invalid pixel, row by row).
    fn leveled(
        dir: &Path,
        name: &str,
        (width, height): (usize, usize),
        factors: &[usize],
        value: impl Fn(usize, usize) -> f64,
        mask: Option<Vec<u8>>,
    ) -> std::path::PathBuf {
        let path = dir.join(name);
        let source = crate::ops::build_raster(
            Grid { width, height, geo_transform: [0., 1., 0., height as f64, 0., -1.] },
            vec![(0..width * height).map(|i| value(i / width, i % width)).collect()],
            DataType::F32,
            None,
            &crate::crs::SpatialRef::from_epsg(3857).unwrap(),
            crate::ops::convert_value,
        )
        .unwrap();
        let options = crate::RasterWriteOptions {
            overviews: factors.to_vec(),
            overview_resampling: Some("average".into()),
            mask,
            ..Default::default()
        };
        crate::write_raster_dataset(&source, path.to_str().unwrap(), &options).unwrap();
        path
    }

    /// A `SimpleSource` of band `band` (`1`, or `mask,1` for its mask) of `path`, its `SrcRect` and
    /// `DstRect` the same `rect` when given.
    fn simple_source(path: &Path, band: &str, rect: Option<[usize; 4]>) -> String {
        let rects = rect.map_or(String::new(), |[x, y, w, h]| {
            format!(
                "<SrcRect xOff=\"{x}\" yOff=\"{y}\" xSize=\"{w}\" ySize=\"{h}\"/><DstRect xOff=\"{x}\" yOff=\"{y}\" xSize=\"{w}\" ySize=\"{h}\"/>"
            )
        });
        format!(
            "<SimpleSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>{band}</SourceBand>{rects}</SimpleSource>",
            path.display()
        )
    }

    /// A level of a VRT is its size divided by the VRT pixels a pixel of the level spans, rounded
    /// up: a 97 x 97 mosaic of a 64 x 64 source with overviews of 32 and 16 has levels of 49 and
    /// 25. Their last column and last row are the other source's, which covers the rest; the
    /// first source's part of the level of a half is its own overview.
    #[test]
    fn a_vrt_s_levels_are_rounded_up() {
        let dir = tempfile::tempdir().unwrap();
        let first = leveled(dir.path(), "first.tif", (64, 64), &[2, 4], |row, column| (row * 64 + column) as f64, None);
        let rest = leveled(dir.path(), "rest.tif", (97, 97), &[], |_, _| 5., None);
        let xml = format!(
            "<VRTDataset rasterXSize=\"97\" rasterYSize=\"97\"><VRTRasterBand dataType=\"Float32\">{}{}{}</VRTRasterBand></VRTDataset>",
            simple_source(&first, "1", Some([0, 0, 64, 64])),
            simple_source(&rest, "1", Some([64, 0, 33, 97])),
            simple_source(&rest, "1", Some([0, 64, 64, 33]))
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(49, 49), (25, 25)]);
        for (i, n) in [(0usize, 49usize), (1, 25)] {
            let got = level(&mut vrt, Some(i), Window::full(n, n));
            let last_column: Vec<f64> = (0..n).map(|row| got[row * n + n - 1]).collect();
            assert_eq!(last_column, vec![5.; n], "overview {i}: the last column");
            assert_eq!(got[(n - 1) * n..].to_vec(), vec![5.; n], "overview {i}: the last row");
        }
        let mut source = crate::open_raster_lazy(first.to_str().unwrap()).unwrap();
        assert_eq!(level(&mut vrt, Some(0), Window::new(0, 0, 32, 32)), level(&mut source, Some(0), Window::full(32, 32)));
    }

    /// A `SimpleSource` of band 1 of `path`, its `SrcRect` `src` and its `DstRect` `dst`, with
    /// `attributes` on its element.
    fn placed_source(path: &Path, [sx, sy, sw, sh]: [usize; 4], [dx, dy, dw, dh]: [usize; 4], attributes: &str) -> String {
        format!(
            "<SimpleSource{attributes}><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff=\"{sx}\" yOff=\"{sy}\" xSize=\"{sw}\" ySize=\"{sh}\"/><DstRect xOff=\"{dx}\" yOff=\"{dy}\" xSize=\"{dw}\" ySize=\"{dh}\"/></SimpleSource>",
            path.display()
        )
    }

    /// A VRT's first source is the first of the first band that has one: a VRT whose first band
    /// has none has its second band's source's overviews.
    #[test]
    fn a_vrt_s_first_source_is_that_of_its_first_band_with_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let xml = format!(
            "<VRTDataset rasterXSize=\"32\" rasterYSize=\"32\"><VRTRasterBand dataType=\"Float32\" band=\"1\"/><VRTRasterBand dataType=\"Float32\" band=\"2\">{}</VRTRasterBand></VRTDataset>",
            simple_source(&path, "1", None)
        );
        assert_eq!(open(&xml).overviews(), vec![(16, 16), (8, 8), (4, 4)]);
    }

    /// The first source's overviews are mapped through its `SrcRect`: a VRT of a 16 x 16 window of
    /// a 32 x 32 source, one for one, has the source's overviews of 16, 8 and 4 as its own of 8, 4
    /// and 2, and each reads the window's part of them.
    #[test]
    fn a_vrt_of_a_window_of_its_source_has_the_source_s_overviews_at_its_scale() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let xml = format!(
            "<VRTDataset rasterXSize=\"16\" rasterYSize=\"16\"><VRTRasterBand dataType=\"Float32\">{}</VRTRasterBand></VRTDataset>",
            placed_source(&path, [8, 8, 16, 16], [0, 0, 16, 16], "")
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(8, 8), (4, 4), (2, 2)]);
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        for (i, n) in [(0usize, 8usize), (1, 4), (2, 2)] {
            assert_eq!(level(&mut vrt, Some(i), Window::full(n, n)), level(&mut source, Some(i), Window::new(n / 2, n / 2, n, n)));
        }
    }

    /// Levels no coarser than the VRT are dropped: a VRT at a quarter of its source's resolution
    /// has the source's overview of a quarter (as large as the VRT) and of a half (larger) as no
    /// level of its own, and the source's overview of an eighth as its overview of a half.
    #[test]
    fn a_vrt_has_no_level_as_large_as_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let xml = format!(
            "<VRTDataset rasterXSize=\"8\" rasterYSize=\"8\"><VRTRasterBand dataType=\"Float32\">{}</VRTRasterBand></VRTDataset>",
            placed_source(&path, [0, 0, 32, 32], [0, 0, 8, 8], "")
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(4, 4)]);
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(level(&mut vrt, Some(0), Window::full(4, 4)), level(&mut source, Some(2), Window::full(4, 4)));
    }

    /// Each level size is kept once: two overviews of the first source that round to the same
    /// size at the VRT's scale (4 and 3 pixels of a 40-pixel source, in a VRT of 30 of them, give
    /// 3 and 3) give one level.
    #[test]
    fn a_vrt_s_level_sizes_are_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = leveled(dir.path(), "forty.tif", (40, 40), &[10, 14], |row, column| (row + column) as f64, None);
        let source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(source.overviews(), vec![(4, 4), (3, 3)]);
        let xml = format!(
            "<VRTDataset rasterXSize=\"30\" rasterYSize=\"30\"><VRTRasterBand dataType=\"Float32\">{}</VRTRasterBand></VRTDataset>",
            simple_source(&path, "1", Some([0, 0, 30, 30]))
        );
        assert_eq!(open(&xml).overviews(), vec![(3, 3)]);
    }

    /// A source in memory whose reads give `name * 10 + level`, with the overviews it is given.
    struct Counted {
        name: usize,
        overviews: Vec<(usize, usize)>,
        reads: std::sync::Arc<std::sync::Mutex<Vec<(usize, usize, Window)>>>,
    }

    impl WindowSource for Counted {
        fn overviews(&self) -> Vec<(usize, usize)> {
            self.overviews.clone()
        }
        fn read(&mut self, level: usize, w: Window, bands: &[usize]) -> Result<RasterData> {
            self.reads.lock().unwrap().push((self.name, level, w));
            Ok(RasterData::F64(vec![(self.name * 10 + level) as f64; w.width * w.height * bands.len()]))
        }
    }

    #[test]
    fn resampled_vrt_reads_only_the_intersecting_source_overview() {
        let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let grid = Grid { width: 64, height: 64, geo_transform: [0., 1., 0., 64., 0., -1.] };
        let header = crate::ops::raster_header(grid, DataType::F64, 1, None, &Default::default()).unwrap();
        let source = LazyRaster::from_source(header, Box::new(Counted { name: 2, overviews: vec![(32, 32)], reads: reads.clone() }));
        let xml = mosaic(128, 64, &[(Path::new("missing.tif"), 0, 0, 64, 64), (Path::new("counted.tif"), 64, 0, 64, 64)], "");
        let mut vrt = VirtualRaster::from_xml(&xml)
            .unwrap()
            .into_lazy_with_files(Path::new(""), HashMap::from([("counted.tif".into(), source)]))
            .unwrap();
        let mut opts =
            ResampledReadOptions { window: Some((64., 0., 32., 32.)), size: (8, 8), resampling: Resampling::Average, ..Default::default() };
        assert_eq!(vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec(), vec![21.; 64]);
        assert_eq!(*reads.lock().unwrap(), vec![(2, 1, Window::new(0, 0, 17, 17))]);
        reads.lock().unwrap().clear();
        opts.overview = OverviewSelection::None;
        assert_eq!(vrt.read_resampled(&opts).unwrap().raster.data.to_f64_vec(), vec![20.; 64]);
        assert_eq!(*reads.lock().unwrap(), vec![(2, 0, Window::new(0, 0, 33, 33))]);
    }

    #[cfg(remote)]
    #[test]
    fn resampled_vrt_does_not_fetch_disjoint_remote_tiles() {
        let grid = Grid { width: 512, height: 512, geo_transform: [0., 1., 0., 512., 0., -1.] };
        let raster =
            crate::ops::build_raster(grid, vec![vec![7.; 512 * 512]], DataType::F32, None, &Default::default(), crate::ops::convert_value)
                .unwrap();
        let opts = crate::RasterWriteOptions { tile_size: Some(64), overviews: vec![2], ..Default::default() };
        let bytes = crate::memory::write_raster_bytes(&raster, "source.tif", &opts).unwrap();
        let len = bytes.len();
        let (disjoint, disjoint_requests) = crate::http::test_server(bytes.clone());
        let (intersecting, requests) = crate::http::test_server(bytes);
        let first = format!("{disjoint}/source.tif");
        let second = format!("{intersecting}/source.tif");
        let xml = mosaic(1024, 512, &[(Path::new(&first), 0, 0, 512, 512), (Path::new(&second), 512, 0, 512, 512)], "");
        let mut vrt = open(&xml);
        let read = ResampledReadOptions {
            window: Some((512., 0., 64., 64.)),
            size: (16, 16),
            resampling: Resampling::Average,
            ..Default::default()
        };
        assert_eq!(vrt.read_resampled(&read).unwrap().raster.data.to_f64_vec(), vec![7.; 256]);
        assert!(disjoint_requests.lock().unwrap().is_empty());
        let transferred: usize = requests
            .lock()
            .unwrap()
            .iter()
            .map(|range| {
                let (start, end) = range.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                (end.parse::<usize>().unwrap() + 1).min(len) - start.parse::<usize>().unwrap()
            })
            .sum();
        assert!(transferred > 0 && transferred < len, "transferred {transferred} of {len} bytes");
    }

    /// A source without the level of a VRT's overview is read from its nearest finer level: of
    /// its overviews of a half and a quarter, the quarter for the VRT's eighth. A source whose
    /// only overview is coarser than the level is read at full resolution.
    #[test]
    fn a_source_without_a_level_is_read_from_its_nearest_finer_one() {
        let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let grid = Grid { width: 64, height: 64, geo_transform: [0., 1., 0., 64., 0., -1.] };
        let mut sources = HashMap::new();
        let mut simple = String::new();
        for (name, overviews) in [(0, vec![(32, 32), (16, 16), (8, 8)]), (1, vec![(32, 32), (16, 16)]), (2, vec![(8, 8)])] {
            let header = crate::ops::raster_header(grid, DataType::F64, 1, None, &Default::default()).unwrap();
            let counted = Counted { name, overviews, reads: reads.clone() };
            sources.insert(format!("s{name}.tif"), LazyRaster::from_source(header, Box::new(counted)));
            let x = 64 * name;
            simple += &format!(
                "<SimpleSource><SourceFilename>s{name}.tif</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"64\"/><DstRect xOff=\"{x}\" yOff=\"0\" xSize=\"64\" ySize=\"64\"/></SimpleSource>"
            );
        }
        let xml = format!(
            "<VRTDataset rasterXSize=\"192\" rasterYSize=\"64\"><VRTRasterBand dataType=\"Float64\">{simple}</VRTRasterBand></VRTDataset>"
        );
        let mut vrt = VirtualRaster::from_xml(&xml).unwrap().into_lazy(Path::new(""), sources).unwrap();
        assert_eq!(vrt.overviews(), vec![(96, 32), (48, 16), (24, 8)]);
        // The second source at the VRT's eighth: its quarter, not its half.
        assert_eq!(level(&mut vrt, Some(2), Window::new(8, 0, 8, 8)), vec![12.; 64]);
        assert_eq!(*reads.lock().unwrap(), vec![(1, 2, Window::new(0, 0, 16, 16))]);
        reads.lock().unwrap().clear();
        // The third source at the VRT's half: full resolution, its eighth being coarser.
        assert_eq!(level(&mut vrt, Some(0), Window::new(64, 0, 32, 32)), vec![20.; 1024]);
        assert_eq!(*reads.lock().unwrap(), vec![(2, 0, Window::new(0, 0, 64, 64))]);
    }

    /// A source read from a finer level is brought to the VRT's level by its own resampling:
    /// `average`, without an overview, gives each pixel of the VRT's overview of a half the mean of
    /// the 2 x 2 pixels it covers.
    #[test]
    fn a_source_read_from_a_finer_level_is_resampled_by_its_method() {
        let dir = tempfile::tempdir().unwrap();
        let first = pyramid(dir.path());
        let second = leveled(dir.path(), "second.tif", (32, 32), &[], |row, column| (row * 32 + column) as f64, None);
        let xml = format!(
            "<VRTDataset rasterXSize=\"64\" rasterYSize=\"32\"><VRTRasterBand dataType=\"Float32\">{}{}</VRTRasterBand></VRTDataset>",
            placed_source(&first, [0, 0, 32, 32], [0, 0, 32, 32], ""),
            placed_source(&second, [0, 0, 32, 32], [32, 0, 32, 32], " resampling=\"average\"")
        );
        let mut vrt = open(&xml);
        let got = level(&mut vrt, Some(0), Window::new(16, 0, 16, 16));
        let want: Vec<f64> = (0..256).map(|k| ((k / 16) * 64 + (k % 16) * 2) as f64 + 16.5).collect();
        assert_eq!(got, want);
    }

    /// A VRT whose first source cannot be opened has no overviews, whatever its other sources
    /// have.
    #[test]
    fn a_vrt_whose_first_source_cannot_be_opened_has_no_overviews() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let missing = dir.path().join("missing.tif");
        let xml = mosaic(64, 32, &[(&missing, 0, 0, 32, 32), (&path, 32, 0, 32, 32)], "");
        let vrt = open(&xml);
        assert_eq!(vrt.overviews(), Vec::<(usize, usize)>::new());
        std::fs::copy(&path, &missing).unwrap();
        // Failed discovery is fixed for this reader; a fresh reader retries it.
        assert_eq!(vrt.overviews(), Vec::<(usize, usize)>::new());
        assert_eq!(open(&xml).overviews(), vec![(32, 16), (16, 8), (8, 4)]);
    }

    /// A VRT lists its overviews once, opening its first source for them: they stay listed when
    /// the source's file is gone afterwards.
    #[test]
    fn a_vrt_lists_its_overviews_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let vrt = open(&mosaic(32, 32, &[(&path, 0, 0, 32, 32)], ""));
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8), (4, 4)]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8), (4, 4)]);
    }

    /// Valid: the left half and the top quarter of 32 x 32 pixels.
    fn left_and_top() -> Vec<u8> {
        (0..32 * 32).map(|i| if i % 32 < 16 || i / 32 < 8 { 255 } else { 0 }).collect()
    }

    /// A source's own mask as the VRT's mask band (`<SourceBand>mask,1</SourceBand>`, as mosaics of
    /// masked COGs have it) is read at an overview from the source's mask at that level.
    #[test]
    fn a_source_s_own_mask_is_read_at_an_overview() {
        let dir = tempfile::tempdir().unwrap();
        let path = leveled(dir.path(), "masked.tif", (32, 32), &[2, 4], |row, column| (row * 32 + column) as f64, Some(left_and_top()));
        let xml = format!(
            "<VRTDataset rasterXSize=\"32\" rasterYSize=\"32\"><VRTRasterBand dataType=\"Float32\">{}</VRTRasterBand><MaskBand><VRTRasterBand dataType=\"Byte\">{}</VRTRasterBand></MaskBand></VRTDataset>",
            simple_source(&path, "1", None),
            simple_source(&path, "mask,1", None)
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8)]);
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        for (i, (w, h)) in source.overviews().into_iter().enumerate() {
            let want = source.read_mask(Window::full(w, h), Some(i)).unwrap();
            assert!(want.as_ref().is_some_and(|m| m.contains(&0) && m.contains(&255)), "overview {i}: the source's mask");
            assert_eq!(vrt.read_mask(Window::full(w, h), Some(i)).unwrap(), want, "overview {i}");
        }
    }

    /// A source composited through its own mask (`<UseMaskBand>true</UseMaskBand>`) over another is
    /// composited at an overview by its mask at that level: its overview pixels where they are
    /// valid, the other source's elsewhere.
    #[test]
    fn a_source_used_through_its_mask_is_composited_by_it_at_an_overview() {
        let dir = tempfile::tempdir().unwrap();
        let background = leveled(dir.path(), "background.tif", (32, 32), &[2, 4], |_, _| 7., None);
        let path = leveled(dir.path(), "masked.tif", (32, 32), &[2, 4], |row, column| (row * 32 + column) as f64, Some(left_and_top()));
        let xml = format!(
            "<VRTDataset rasterXSize=\"32\" rasterYSize=\"32\"><VRTRasterBand dataType=\"Float32\">{}<ComplexSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand><UseMaskBand>true</UseMaskBand></ComplexSource></VRTRasterBand></VRTDataset>",
            simple_source(&background, "1", None),
            path.display()
        );
        let mut vrt = open(&xml);
        assert_eq!(vrt.overviews(), vec![(16, 16), (8, 8)]);
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        for (i, (w, h)) in source.overviews().into_iter().enumerate() {
            let mask = source.read_mask(Window::full(w, h), Some(i)).unwrap().unwrap();
            assert!(mask.contains(&0) && mask.contains(&255), "overview {i}: the source's mask");
            let pixels = level(&mut source, Some(i), Window::full(w, h));
            let want: Vec<f64> = pixels.iter().zip(&mask).map(|(&v, &m)| if m != 0 { v } else { 7. }).collect();
            assert_eq!(level(&mut vrt, Some(i), Window::full(w, h)), want, "overview {i}");
        }
    }

    /// A warped VRT is read through its warp, whose reads have no levels: it has no overviews,
    /// whatever its source has, even when one of its bands also lists a source, which its reads
    /// ignore.
    #[test]
    fn a_warped_vrt_has_no_overviews() {
        let dir = tempfile::tempdir().unwrap();
        let path = pyramid(dir.path());
        let xml = VirtualRaster::warped(path.to_str().unwrap(), &WarpOptions::default()).unwrap().to_xml();
        let stray = xml.replacen("</VRTRasterBand>", &format!("{}</VRTRasterBand>", simple_source(&path, "1", None)), 1);
        assert_ne!(stray, xml);
        for xml in [xml, stray] {
            let mut vrt = open(&xml);
            assert_eq!(vrt.overviews(), Vec::<(usize, usize)>::new());
            assert!(vrt.read_window(Window::new(0, 0, 1, 1), &WindowOptions { bands: vec![1], overview: Some(0) }).is_err());
            let warped = vrt.read_window(Window::full(32, 32), &WindowOptions { bands: vec![1], overview: None }).unwrap().raster.data;
            let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert_eq!(warped.to_f64_vec(), level(&mut source, None, Window::full(32, 32)));
        }
    }

    fn pyramid(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("levels.tif");
        let source = crate::ops::build_raster(
            Grid { width: 32, height: 32, geo_transform: [0., 1., 0., 32., 0., -1.] },
            vec![(0..1024).map(|i| ((i / 32) * (i / 32) + i % 32) as f64).collect()],
            DataType::F32,
            None,
            &crate::crs::SpatialRef::from_epsg(3857).unwrap(),
            crate::ops::convert_value,
        )
        .unwrap();
        crate::write_raster_dataset(
            &source,
            path.to_str().unwrap(),
            &crate::RasterWriteOptions { overviews: vec![2, 4, 8], overview_resampling: Some("average".into()), ..Default::default() },
        )
        .unwrap();
        path
    }

    #[test]
    fn serialized_overview_is_fixed_and_read_with_its_scaled_transform() {
        use crate::ops::overview::OverviewSelection;
        let directory = tempfile::tempdir().unwrap();
        let path = pyramid(directory.path());
        for (overview, expected_level) in [
            (OverviewSelection::Auto, Some(1)),
            (OverviewSelection::None, None),
            (OverviewSelection::Level(0), Some(0)),
            (OverviewSelection::Level(1), Some(1)),
        ] {
            let options = WarpOptions { size: Some((8, 8)), overview, error_threshold: 0., ..Default::default() };
            let document = VirtualRaster::warped(path.to_str().unwrap(), &options).unwrap();
            let reader = Reader {
                allow_unmapped: true,
                asset_policy: None,
                description: std::sync::Arc::new(document.clone()),
                mask: None,
                base: String::new(),
                sources: HashMap::new(),
                cached: HashMap::new(),
                lru: Default::default(),
                levels: Default::default(),
                eager_budget: None,
                held: HashMap::new(),
                warped_blocks: WarpedBlockCache::default(),
                parsed_warp: None,
            };
            let parsed = reader.parse_warp().unwrap();
            assert_eq!(parsed.source_overview, expected_level);
            assert_eq!(parsed.options.output_type, None); // Unknown infers from both source and target.
            let scale = expected_level.map(|level| (2 << level) as f64).unwrap_or(1.);
            assert_eq!(parsed.options.src_transform.unwrap(), [0., scale, 0., 32., 0., -scale]);
            let mut original = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            let expected = crate::ops::warp::warp_lazy(&mut original, &options).unwrap();
            let mut lazy = document.clone().into_lazy_with_files(directory.path(), HashMap::new()).unwrap();
            assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
            let window = Window::new(2, 1, 3, 2);
            assert_eq!(
                lazy.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec(),
                crate::cog::cut(&expected.raster, window, &[1]).to_f64_vec()
            );
            if expected_level == Some(1) {
                let token = if matches!(overview, OverviewSelection::Level(_)) { "1 only</OOI>" } else { "1</OOI>" };
                let plain = document.to_xml().replace(token, "1</OOI>");
                let mut lazy = VirtualRaster::from_xml(&plain).unwrap().into_lazy_with_files(directory.path(), HashMap::new()).unwrap();
                assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
                for invalid_level in ["", "-1", "one", "1 extra", "1 only extra"] {
                    let text = document.to_xml().replace(token, &format!("{invalid_level}</OOI>"));
                    let reader = Reader {
                        allow_unmapped: true,
                        asset_policy: None,
                        description: std::sync::Arc::new(VirtualRaster::from_xml(&text).unwrap()),
                        mask: None,
                        base: String::new(),
                        sources: HashMap::new(),
                        cached: HashMap::new(),
                        lru: Default::default(),
                        levels: Default::default(),
                        eager_budget: None,
                        held: HashMap::new(),
                        warped_blocks: WarpedBlockCache::default(),
                        parsed_warp: None,
                    };
                    assert!(reader.parse_warp().is_err());
                }
            }
        }
    }

    #[test]
    fn serialized_overview_scales_gcps_rpc_and_homography() {
        let directory = tempfile::tempdir().unwrap();
        let path = pyramid(directory.path());
        let points = [(0., 0.), (32., 0.), (0., 32.), (32., 32.)]
            .map(|(pixel, line)| crate::Gcp { pixel, line, x: pixel, y: 32. - line, ..Default::default() })
            .to_vec();
        let base = WarpOptions { size: Some((8, 8)), overview: crate::ops::overview::OverviewSelection::Level(1), ..Default::default() };
        for options in [
            WarpOptions { gcps: points.clone(), gcp_method: crate::ops::gcp::GcpMethod::Polynomial, ..base.clone() },
            WarpOptions { gcps: points, gcp_method: crate::ops::gcp::GcpMethod::Tps, ..base.clone() },
            WarpOptions { homography: Some([1., 0., 0., 0., -1., 32., 0., 0., 1.]), ..base.clone() },
        ] {
            let document = VirtualRaster::warped(path.to_str().unwrap(), &options).unwrap();
            let reader = Reader {
                allow_unmapped: true,
                asset_policy: None,
                description: std::sync::Arc::new(document),
                mask: None,
                base: String::new(),
                sources: HashMap::new(),
                cached: HashMap::new(),
                lru: Default::default(),
                levels: Default::default(),
                eager_budget: None,
                held: HashMap::new(),
                warped_blocks: WarpedBlockCache::default(),
                parsed_warp: None,
            };
            let parsed = reader.parse_warp().unwrap();
            assert_eq!(parsed.source_overview, Some(1));
            if let Some(matrix) = options.homography {
                let mut expected = matrix;
                for row in 0..3 {
                    expected[row * 3] *= 4.;
                    expected[row * 3 + 1] *= 4.;
                }
                assert_eq!(parsed.options.homography, Some(expected));
            } else {
                assert_eq!(parsed.options.gcps[1].pixel, 8.);
                assert_eq!(parsed.options.gcps[2].line, 8.);
            }
        }
        let coefficients = |position| (0..20).map(|i| if i == position { "1" } else { "0" }).collect::<Vec<_>>().join(" ");
        let mut items = [
            ("LINE_OFF", "15.5"),
            ("SAMP_OFF", "15.5"),
            ("LAT_OFF", "45"),
            ("LONG_OFF", "10"),
            ("HEIGHT_OFF", "0"),
            ("LINE_SCALE", "16"),
            ("SAMP_SCALE", "16"),
            ("LAT_SCALE", "0.016"),
            ("LONG_SCALE", "0.016"),
            ("HEIGHT_SCALE", "1"),
        ]
        .map(|(key, value)| (key.into(), value.into()))
        .to_vec();
        for (key, position) in [("LINE_NUM_COEFF", 2), ("SAMP_NUM_COEFF", 1), ("LINE_DEN_COEFF", 0), ("SAMP_DEN_COEFF", 0)] {
            items.push((key.into(), coefficients(position)));
        }
        let rpc = crate::ops::rpc::Rpc::from_metadata(&items).unwrap();
        let options = WarpOptions {
            rpc: Some(rpc.clone()),
            src_srs: Some(crate::crs::SpatialRef::from_epsg(4326).unwrap()),
            dst_srs: Some(crate::crs::SpatialRef::from_epsg(4326).unwrap()),
            extent: Some((10., 44.984, 10.032, 45.016)),
            ..base
        };
        let document = VirtualRaster::warped(path.to_str().unwrap(), &options).unwrap();
        let reader = Reader {
            allow_unmapped: true,
            asset_policy: None,
            description: std::sync::Arc::new(document),
            mask: None,
            base: String::new(),
            sources: HashMap::new(),
            cached: HashMap::new(),
            lru: Default::default(),
            levels: Default::default(),
            eager_budget: None,
            held: HashMap::new(),
            warped_blocks: WarpedBlockCache::default(),
            parsed_warp: None,
        };
        let scaled = reader.parse_warp().unwrap().options.rpc.unwrap();
        assert_eq!(scaled.line_off, rpc.line_off / 4.);
        assert_eq!(scaled.samp_off, rpc.samp_off / 4.);
        assert_eq!(scaled.line_scale, rpc.line_scale / 4.);
        assert_eq!(scaled.samp_scale, rpc.samp_scale / 4.);
        assert_eq!(scaled.line_num_coeff, rpc.line_num_coeff);
    }

    #[test]
    fn serialized_warp_preserves_sampling_options_and_rejects_creation_options() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.tif");
        crate::write_raster_dataset(&raster(), source.to_str().unwrap(), &Default::default()).unwrap();
        let options = WarpOptions { source_extra: Some(7), sample_steps_all: true, error_threshold: 0., ..Default::default() };
        let document = VirtualRaster::warped(source.to_str().unwrap(), &options).unwrap();
        let warp = document.root.child("GDALWarpOptions").unwrap();
        assert!(warp.children.iter().any(|e| e.attr("name") == Some("SOURCE_EXTRA") && e.text == "7"));
        assert!(warp.children.iter().any(|e| e.attr("name") == Some("SAMPLE_STEPS") && e.text == "ALL"));
        assert!(descendant(warp, "ApproxTransformer").is_none());
        let reader = Reader {
            allow_unmapped: true,
            asset_policy: None,
            description: std::sync::Arc::new(document),
            mask: None,
            base: String::new(),
            sources: HashMap::new(),
            cached: HashMap::new(),
            lru: Default::default(),
            levels: Default::default(),
            eager_budget: None,
            held: HashMap::new(),
            warped_blocks: WarpedBlockCache::default(),
            parsed_warp: None,
        };
        let parsed = reader.parse_warp().unwrap();
        assert_eq!(parsed.options.error_threshold, 0.);
        assert_eq!(parsed.options.source_extra, Some(7));
        assert!(parsed.options.sample_steps_all);
        let paths = vec![source.to_string_lossy().into_owned()];
        let out = dir.path().join("out.vrt");
        let write = crate::RasterWriteOptions { compression: Some("DEFLATE".into()), ..Default::default() };
        assert!(crate::ops::warp::warp_to_path(&paths, &options, out.to_str().unwrap(), &write).is_err());
        assert!(!out.exists());
        let mount = crate::memfs::Mount::new([]).unwrap();
        let virtual_path = mount.path().join("warped.vrt");
        crate::ops::warp::warp_to_path(&paths, &options, virtual_path.to_str().unwrap(), &Default::default()).unwrap();
        assert!(crate::memfs::exists(&virtual_path));
        let mut opened = open_virtual_raster(virtual_path.to_str().unwrap()).unwrap();
        assert_eq!(opened.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
    }

    #[test]
    fn serializes_unknown_source_crs_into_known_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.tif");
        crate::write_raster_dataset(&raster(), path.to_str().unwrap(), &Default::default()).unwrap();
        let options = WarpOptions { dst_srs: Some(crate::crs::SpatialRef::from_epsg(4326).unwrap()), ..Default::default() };
        let document = VirtualRaster::warped(path.to_str().unwrap(), &options).unwrap();
        assert!(!document.to_xml().contains("<SourceSRS></SourceSRS>"));
        let mut lazy = document.into_lazy_with_files(dir.path(), HashMap::new()).unwrap();
        assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
    }

    #[test]
    fn supplied_sources_and_windows() {
        let text = document(&format!("<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>", source("SimpleSource", "")));
        let mut lazy = VirtualRaster::from_xml(&text).unwrap().into_lazy(Path::new(""), sources()).unwrap();
        let out = lazy.read_window(Window::new(2, 1, 2, 2), &WindowOptions::default()).unwrap();
        assert_eq!(out.raster.data.to_f64_vec(), vec![7., 8., 12., 13.]);
        assert_eq!(out.geo_transform(), [2., 1., 0., 4., 0., -1.]);
    }

    /// A mosaic with a source that cannot be opened (a remote source that is down): as GDAL's
    /// `VRTSimpleSource::GetSrcDstWindow()` leaves a source unopened when a request misses its
    /// destination rectangle, windows over the other source read its values, up to the edge of
    /// the missing one, on whichever side it lies; a window reaching the missing source fails to
    /// open it.
    #[test]
    fn windows_missing_an_unopenable_source_read_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let rects = |(x, y): (usize, usize)| {
            format!("<SrcRect xOff=\"0\" yOff=\"0\" xSize=\"5\" ySize=\"5\"/><DstRect xOff=\"{x}\" yOff=\"{y}\" xSize=\"5\" ySize=\"5\"/>")
        };
        let read = |lazy: &mut LazyRaster, w: Window| lazy.read_window(w, &WindowOptions::default()).map(|d| d.raster.data.to_f64_vec());
        // The readable source and the missing one side by side: the missing one right, left, below, above.
        for ((width, height), at, missing_at, across) in [
            ((10, 5), (0, 0), (5, 0), Window::new(4, 0, 2, 1)),
            ((10, 5), (5, 0), (0, 0), Window::new(4, 0, 2, 1)),
            ((5, 10), (0, 0), (0, 5), Window::new(0, 4, 1, 2)),
            ((5, 10), (0, 5), (0, 0), Window::new(0, 4, 1, 2)),
        ] {
            let missing = format!(
                "<SimpleSource><SourceFilename relativeToVRT=\"1\">missing.tif</SourceFilename><SourceBand>1</SourceBand>{}</SimpleSource>",
                rects(missing_at)
            );
            let text = format!(
                "<VRTDataset rasterXSize=\"{width}\" rasterYSize=\"{height}\"><GeoTransform>0,1,0,10,0,-1</GeoTransform>\
                 <VRTRasterBand dataType=\"Float64\"><NoDataValue>-1</NoDataValue>{}{missing}</VRTRasterBand></VRTDataset>",
                source("SimpleSource", &rects(at)),
            );
            let mut lazy = VirtualRaster::from_xml(&text).unwrap().into_lazy_with_files(dir.path(), sources()).unwrap();
            let (x, y) = at;
            assert_eq!(read(&mut lazy, Window::new(x, y, 5, 5)).unwrap(), (0..25).map(f64::from).collect::<Vec<_>>(), "{at:?}");
            assert_eq!(read(&mut lazy, Window::new(x + 1, y + 2, 3, 2)).unwrap(), vec![11., 12., 13., 16., 17., 18.], "{at:?}");
            let (mx, my) = missing_at;
            for w in [across, Window::new(mx, my, 1, 1), Window::new(0, 0, width, height)] {
                let error = read(&mut lazy, w).unwrap_err();
                assert!(matches!(&error, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{at:?} {w:?}: {error}");
            }
        }
    }

    #[test]
    fn derived_sum_and_serialized_roundtrip() {
        let text = document(&format!(
            "<VRTRasterBand dataType=\"Float64\" subClass=\"VRTDerivedRasterBand\"><PixelFunctionType>sum</PixelFunctionType><PixelFunctionArguments k=\"2\"/>{}{}</VRTRasterBand>",
            source("SimpleSource", ""),
            source("SimpleSource", "")
        ));
        let parsed = VirtualRaster::from_xml(&text).unwrap();
        let parsed = VirtualRaster::from_xml(&parsed.to_xml()).unwrap();
        let mut lazy = parsed.into_lazy(Path::new(""), sources()).unwrap();
        assert_eq!(
            lazy.read_window(Window::new(2, 1, 2, 2), &Default::default()).unwrap().raster.data.to_f64_vec(),
            vec![16., 18., 26., 28.]
        );
    }

    #[test]
    fn kernel_reads_halo_outside_requested_window() {
        let text = document(&format!(
            "<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>",
            source("KernelFilteredSource", "<Kernel normalized=\"1\"><Size>3</Size><Coefs>1 1 1 1 1 1 1 1 1</Coefs></Kernel>")
        ));
        let mut lazy = VirtualRaster::from_xml(&text).unwrap().into_lazy(Path::new(""), sources()).unwrap();
        let all = lazy.read().unwrap();
        let part = lazy.read_window(Window::new(2, 1, 2, 2), &Default::default()).unwrap();
        assert_eq!(part.raster.data.to_f64_vec(), crate::cog::cut(&all.raster, Window::new(2, 1, 2, 2), &[1]).to_f64_vec());
        assert_eq!(part.raster.data.to_f64_vec(), vec![7., 8., 12., 13.]);
    }

    #[test]
    fn dataset_mask_is_read_by_window() {
        let text = document(&format!(
            "<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand><MaskBand><VRTRasterBand dataType=\"Byte\">{}</VRTRasterBand></MaskBand>",
            source("SimpleSource", ""),
            source("SimpleSource", "")
        ));
        let mut lazy = VirtualRaster::from_xml(&text).unwrap().into_lazy(Path::new(""), sources()).unwrap();
        assert!(lazy.has_mask());
        assert_eq!(lazy.read_mask(Window::new(0, 0, 2, 1), None).unwrap(), Some(vec![0, 255]));
    }

    #[test]
    fn cropped_virtual_reads_bound_source_io() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct Counted(Arc<AtomicUsize>);
        impl WindowSource for Counted {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn read(&mut self, _level: usize, w: Window, bands: &[usize]) -> Result<RasterData> {
                self.0.fetch_add(w.width * w.height * bands.len(), Ordering::Relaxed);
                Ok(RasterData::F64(
                    bands
                        .iter()
                        .flat_map(|_| (w.y..w.y + w.height).flat_map(|y| (w.x..w.x + w.width).map(move |x| (x + y) as f64)))
                        .collect(),
                ))
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let grid = Grid { width: 1024, height: 1024, geo_transform: [0., 1., 0., 1024., 0., -1.] };
        let header = crate::ops::raster_header(grid, DataType::F64, 1, None, &Default::default()).unwrap();
        let source = LazyRaster::from_source(header, Box::new(Counted(reads.clone())));
        let xml = format!(
            "<VRTDataset rasterXSize=\"1024\" rasterYSize=\"1024\"><VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand></VRTDataset>",
            self::source("SimpleSource", "")
        );
        let mut virtual_raster =
            VirtualRaster::from_xml(&xml).unwrap().into_lazy(Path::new(""), HashMap::from([("source.tif".into(), source)])).unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        let result = virtual_raster.read_window(Window::new(500, 500, 10, 10), &Default::default()).unwrap();
        assert_eq!(result.raster.data.to_f64_vec()[0], 1000.);
        // A copy reads the window alone, without a margin.
        assert_eq!(reads.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn rejects_external_functions_and_invalid_kernels() {
        let python = document(
            "<VRTRasterBand subClass=\"VRTDerivedRasterBand\"><PixelFunctionType>sum</PixelFunctionType><PixelFunctionLanguage>Python</PixelFunctionLanguage></VRTRasterBand>",
        );
        assert!(VirtualRaster::from_xml(&python).is_err());
        let bad = document(&format!(
            "<VRTRasterBand>{}</VRTRasterBand>",
            source("KernelFilteredSource", "<Kernel><Size>2</Size><Coefs>1 1 1 1</Coefs></Kernel>")
        ));
        assert!(VirtualRaster::from_xml(&bad).is_err());
        // GDAL 3.13.3 rejects these KernelFilteredSource Function names, even
        // though sum/mean are supported by the separate neighbors operation.
        for function in ["sum", "mean", "mystery"] {
            let xml = document(&format!(
                "<VRTRasterBand>{}</VRTRasterBand>",
                source(
                    "KernelFilteredSource",
                    &format!("<Kernel><Size>3</Size><Coefs>1 1 1 1 1 1 1 1 1</Coefs></Kernel><Function>{function}</Function>")
                )
            ));
            assert!(VirtualRaster::from_xml(&xml).is_err(), "{function}");
        }
    }

    /// Tile reads from a pool of the caller's own, as a tile server makes them (#1302). Through
    /// rayon, a thread of that pool waiting on terrio's would run the pool's next read meanwhile,
    /// nested in the read waiting, and so on: through `par::install`, until the reads past 64
    /// are refused.
    /// It waits on a thread of its own instead, whether its read waits on terrio's work through
    /// a parallel loop or `par::install` (as a JPEG XL decoder does), or on the pool's start: no
    /// read runs nested in another.
    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn reads_from_a_callers_pool_are_not_nested_while_they_wait_on_terrios() {
        // In a process of its own, so that terrio's pool starts during the first round.
        crate::par::alone(120, || {
            use std::sync::atomic::{AtomicUsize, Ordering};
            thread_local! { static IN_PROGRESS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
            // A source whose reads wait on terrio's pool.
            struct Waiting {
                installs: bool,
            }
            impl WindowSource for Waiting {
                fn overviews(&self) -> Vec<(usize, usize)> {
                    Vec::new()
                }
                fn read(&mut self, _: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                    let wait = || std::thread::sleep(std::time::Duration::from_millis(5));
                    if self.installs {
                        crate::par::install(wait);
                    } else {
                        crate::par::map_range(2, |_| wait());
                    }
                    Ok(RasterData::F64(vec![1.; window.width * window.height * bands.len()]))
                }
            }
            // A pool of the caller's, as a tile server has: it is not terrio's (see `par`).
            #[allow(clippy::disallowed_methods)]
            let pool = rayon::ThreadPoolBuilder::new().num_threads(1).stack_size(256 << 20).build().unwrap();
            // The first round starts terrio's pool from the caller's worker (building the source
            // raster asks the pool's size); the others find it started.
            [false, true, false].into_iter().all(|installs| {
                let deepest = AtomicUsize::new(0);
                // A read, counted from before its source is built: reads in progress on a thread
                // over 1 are nested in one another.
                let read = || {
                    let nested = IN_PROGRESS.with(|n| {
                        n.set(n.get() + 1);
                        n.get()
                    });
                    deepest.fetch_max(nested, Ordering::Relaxed);
                    let waiting = LazyRaster::from_source(raster(), Box::new(Waiting { installs }));
                    let vrt = document(&format!("<VRTRasterBand dataType=\"Float64\">{}</VRTRasterBand>", source("SimpleSource", "")));
                    let sources = HashMap::from([("source.tif".into(), waiting)]);
                    let read = VirtualRaster::from_xml(&vrt)
                        .and_then(|v| v.into_lazy(Path::new(""), sources))
                        .and_then(|mut v| v.read_window(Window::new(0, 0, 2, 2), &Default::default()));
                    IN_PROGRESS.with(|n| n.set(n.get() - 1));
                    read
                };
                let failures = std::sync::Mutex::new(Vec::new());
                // Runs the reads on the caller's pool, as its own jobs (see above).
                #[allow(clippy::disallowed_methods)]
                pool.install(|| {
                    rayon::scope(|s| {
                        for _ in 0..100 {
                            s.spawn(|_| {
                                if let Err(e) = read() {
                                    failures.lock().unwrap().push(e.to_string());
                                }
                            });
                        }
                    })
                });
                let failures = failures.into_inner().unwrap();
                let deepest = deepest.load(Ordering::Relaxed);
                eprintln!("installs {installs}: {} failures, reads nested {deepest} deep", failures.len());
                failures.is_empty() && deepest == 1
            })
        });
    }

    /// Runs `f` on a thread with a 256 MiB stack: 64 VRT reads nested in one another, warped ones
    /// especially, need more than the stack of a test thread in a debug build.
    fn on_a_large_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(s, f).unwrap().join().unwrap())
    }

    /// A warped VRT whose source is itself, or a warped VRT naming it back, is refused when a
    /// window of it is read, as a chain of more than 64 is; a chain of 64 is read. The warp reads
    /// its source on the reading thread, not on the pool.
    #[test]
    fn cyclic_warped_vrts_are_refused_when_read() {
        let dir = tempfile::tempdir().unwrap();
        let georeferenced = crate::ops::build_raster(
            Grid { width: 5, height: 5, geo_transform: [0., 1., 0., 5., 0., -1.] },
            vec![(0..25).map(f64::from).collect()],
            DataType::F64,
            None,
            &crate::crs::SpatialRef::from_epsg(4326).unwrap(),
            crate::ops::convert_value,
        )
        .unwrap();
        let tif = dir.path().join("source.tif");
        crate::write_raster_dataset(&georeferenced, tif.to_str().unwrap(), &Default::default()).unwrap();
        let options = WarpOptions { dst_srs: Some(crate::crs::SpatialRef::from_epsg(3857).unwrap()), ..Default::default() };
        let xml = VirtualRaster::warped(tif.to_str().unwrap(), &options).unwrap().to_xml();
        let (start, end) = (xml.find("<SourceDataset").unwrap(), xml.find("</SourceDataset>").unwrap() + "</SourceDataset>".len());
        let write = |name: &str, source: &str| {
            let text = format!("{}<SourceDataset relativeToVRT=\"1\">{source}</SourceDataset>{}", &xml[..start], &xml[end..]);
            std::fs::write(dir.path().join(name), text).unwrap();
            dir.path().join(name).to_str().unwrap().to_string()
        };
        let read = |path: &str| {
            on_a_large_stack(|| open_virtual_raster(path).and_then(|mut r| r.read_window(Window::new(0, 0, 2, 2), &Default::default())))
        };
        write("b.vrt", "a.vrt");
        for path in [write("self.vrt", "self.vrt"), write("a.vrt", "b.vrt")] {
            let error = read(&path).unwrap_err();
            assert!(error.to_string().contains("cyclic or excessively nested"), "{error}");
        }
        // A chain of `n` warped VRTs ending on the GeoTIFF: 0.vrt warps 1.vrt, and so on.
        let chain = |n: usize| {
            let mut first = String::new();
            for i in (0..n).rev() {
                first = write(&format!("{i}.vrt"), &if i + 1 == n { "source.tif".into() } else { format!("{}.vrt", i + 1) });
            }
            first
        };
        read(&chain(64)).unwrap();
        assert!(read(&chain(65)).unwrap_err().to_string().contains("cyclic or excessively nested"));
    }

    /// A file VRT naming itself, or another naming it back, is refused when read, as a chain of
    /// more than 64 is; a chain of 64 is read.
    #[test]
    fn file_vrt_cycles_and_chains_over_64_are_refused_when_read() {
        let dir = tempfile::tempdir().unwrap();
        crate::write_raster_dataset(&raster(), dir.path().join("source.tif").to_str().unwrap(), &Default::default()).unwrap();
        let write = |name: &str, source: &str| {
            let band = format!(
                "<VRTRasterBand dataType=\"Float64\"><SimpleSource><SourceFilename relativeToVRT=\"1\">{source}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>"
            );
            std::fs::write(dir.path().join(name), document(&band)).unwrap();
            dir.path().join(name).to_str().unwrap().to_string()
        };
        let read = |path: &str| on_a_large_stack(|| open_virtual_raster(path).and_then(|mut r| r.read()));
        for path in [write("self.vrt", "self.vrt"), {
            write("b.vrt", "a.vrt");
            write("a.vrt", "b.vrt")
        }] {
            let error = read(&path).unwrap_err().to_string();
            assert!(error.contains("cyclic or excessively nested"), "{error}");
        }
        // A chain of `n` VRTs ending on the GeoTIFF: 0.vrt names 1.vrt, and so on.
        let chain = |n: usize| {
            let mut first = String::new();
            for i in (0..n).rev() {
                first = write(&format!("{i}.vrt"), &if i + 1 == n { "source.tif".into() } else { format!("{}.vrt", i + 1) });
            }
            first
        };
        assert_eq!(read(&chain(64)).unwrap().raster.data.to_f64_vec(), raster().raster.data.to_f64_vec());
        assert!(read(&chain(65)).unwrap_err().to_string().contains("cyclic or excessively nested"));
    }

    #[test]
    fn direct_simple_source_passthrough_matches_general_path() {
        use std::sync::atomic::Ordering;
        let (cols, rows, bands) = (32usize, 24usize, 3usize);
        let dir = tempfile::tempdir().unwrap();
        let make_xml = |tag: &str| {
            format!(
                "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">{}</VRTDataset>",
                (1..=bands)
                    .map(|b| format!(
                        "<VRTRasterBand dataType=\"Float64\" band=\"{b}\">\
                         <{tag}><SourceFilename>src.tif</SourceFilename><SourceBand>{b}</SourceBand>\
                         <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                         <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/></{tag}></VRTRasterBand>"
                    ))
                    .collect::<String>()
            )
        };
        let (src_fast, reads_fast, bands_fast) = counting_f64_source(cols, rows, bands);
        let (src_ref, _, _) = counting_f64_source(cols, rows, bands);
        let mut vrt_fast = VirtualRaster::from_xml(&make_xml("SimpleSource"))
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_fast)]))
            .unwrap();
        let mut vrt_ref = VirtualRaster::from_xml(&make_xml("ComplexSource"))
            .unwrap()
            .into_lazy_with_files(dir.path(), HashMap::from([("src.tif".to_string(), src_ref)]))
            .unwrap();

        for (win, req_bands) in
            [(Window::new(5, 3, 17, 11), vec![1, 2, 3]), (Window::new(0, 0, 12, 10), vec![3, 1, 2]), (Window::new(8, 6, 9, 7), vec![2, 2])]
        {
            let opts = WindowOptions { bands: req_bands.clone(), overview: None };
            let before = reads_fast.load(Ordering::Relaxed);
            let got = vrt_fast.read_window(win, &opts).unwrap();
            let expected = vrt_ref.read_window(win, &opts).unwrap();
            assert_eq!(reads_fast.load(Ordering::Relaxed) - before, 1, "expected single pass-through read");
            assert_eq!(got.raster.data.data_type(), expected.raster.data.data_type());
            assert_eq!(got.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
        }
        assert_eq!(*bands_fast.lock().unwrap(), vec![vec![1, 2, 3], vec![3, 1, 2], vec![2, 2]]);
    }

    #[test]
    fn warped_block_cache_reuses_blocks_and_honors_limits_and_clear() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.tif");
        let vrt_path = dir.path().join("warped.vrt");

        let (w, h) = (64usize, 64usize);
        let mut pixels = Vec::with_capacity(3 * w * h);
        for b in 0..3usize {
            for y in 0..h {
                for x in 0..w {
                    pixels.push(((x * 3 + y * 5 + b * 41) % 256) as u8);
                }
            }
        }
        let grid = Grid { width: w, height: h, geo_transform: [10.0, 0.01, 0.0, 45.0, 0.0, -0.01] };
        let srs = crate::crs::SpatialRef::from_epsg(4326).unwrap();
        let ds = crate::ops::build_raster_data(grid, RasterData::U8(pixels), 3, None, &srs).unwrap();
        crate::write_raster_dataset(&ds, src_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();

        let opts = WarpOptions {
            dst_srs: Some(crate::crs::SpatialRef::from_epsg(3857).unwrap()),
            resampling: Resampling::Bilinear,
            output_type: Some(DataType::U8),
            src_nodata: Nodata::None,
            dst_nodata: Nodata::None,
            error_threshold: 0.0,
            ..Default::default()
        };
        let warped = VirtualRaster::warped(src_path.to_str().unwrap(), &opts).unwrap();
        std::fs::write(&vrt_path, warped.to_xml()).unwrap();

        let mut cached = crate::open_raster_lazy(vrt_path.to_str().unwrap()).unwrap();
        let win_a = Window::new(0, 0, cached.width().min(32), cached.height().min(32));
        let win_b = Window::new(8, 4, cached.width().saturating_sub(8).min(32), cached.height().saturating_sub(4).min(32));
        let read_opts = WindowOptions { bands: vec![1, 2, 3], overview: None };

        // First read populates the warped-block cache; overlapping read reuses cached blocks.
        let a1 = cached.read_window(win_a, &read_opts).unwrap();
        assert!(cached.retained_bytes() > 0, "warped blocks should be cached");
        let retained_after_a = cached.retained_bytes();
        let b1 = cached.read_window(win_b, &read_opts).unwrap();
        assert_eq!(cached.retained_bytes(), retained_after_a, "overlapping window should hit the same warped block");

        // Compare bit-for-bit against uncached reads (`TERRIO_CACHEMAX=0`).
        crate::block_cache::set_max_bytes(0);
        let a_uncached = cached.read_window(win_a, &read_opts).unwrap();
        assert_eq!(cached.retained_bytes(), 0, "zero cache limit must clear warped block cache");
        let b_uncached = cached.read_window(win_b, &read_opts).unwrap();
        assert_eq!(a1.raster.data.as_u8_slice().unwrap(), a_uncached.raster.data.as_u8_slice().unwrap());
        assert_eq!(b1.raster.data.as_u8_slice().unwrap(), b_uncached.raster.data.as_u8_slice().unwrap());

        // `block_cache::clear()` invalidates cached warped blocks on the next access, and toggling
        // `TERRIO_WARP_GRID` on the same open reader uses distinct cache slots.
        crate::block_cache::set_max_bytes(64 << 20);
        let _ = cached.read_window(win_a, &read_opts).unwrap();
        let retained_stable = cached.retained_bytes();
        assert!(retained_stable > 0);
        crate::config::push_scope(HashMap::from([("TERRIO_WARP_GRID".into(), Some("GDAL".into()))]));
        let a_gdal = cached.read_window(win_a, &read_opts).unwrap();
        crate::config::pop_scope();
        assert!(cached.retained_bytes() > retained_stable, "GDAL mode should use a distinct warped block cache slot");
        crate::block_cache::clear();
        let a2 = cached.read_window(win_a, &read_opts).unwrap();
        assert_eq!(a2.raster.data.as_u8_slice().unwrap(), a_uncached.raster.data.as_u8_slice().unwrap());
        let _ = a_gdal;
    }
}

#[cfg(test)]
mod inventory_tests {
    use super::*;
    #[test]
    fn supplied_alias_inventory_is_recursive_and_unknown_sources_fail_before_create() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct Input {
            path: String,
            known: bool,
            reads: Arc<AtomicUsize>,
        }
        impl WindowSource for Input {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn input_paths(&self) -> Result<Vec<String>> {
                if self.known { Ok(vec![self.path.clone()]) } else { Err(unsupported("source inventory unavailable")) }
            }
            fn read(&mut self, _: usize, _: Window, _: &[usize]) -> Result<RasterData> {
                assert_eq!(std::fs::read(&self.path).unwrap(), b"keep");
                self.reads.fetch_add(1, Ordering::Relaxed);
                Ok(RasterData::U8(vec![7]))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("actual.tif");
        let xml = "<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"><GeoTransform>0,1,0,1,0,-1</GeoTransform><VRTRasterBand dataType=\"Byte\"><SimpleSource><SourceFilename>unrelated-alias</SourceFilename></SimpleSource></VRTRasterBand></VRTDataset>";
        for known in [false, true] {
            std::fs::write(&destination, b"keep").unwrap();
            let reads = Arc::new(AtomicUsize::new(0));
            let header = crate::ops::raster_header(
                Grid { width: 1, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
                DataType::U8,
                1,
                None,
                &Default::default(),
            )
            .unwrap();
            let source = LazyRaster::from_source(
                header,
                Box::new(Input { path: destination.to_string_lossy().into_owned(), known, reads: reads.clone() }),
            );
            let vrt =
                VirtualRaster::from_xml(xml).unwrap().into_lazy(dir.path(), HashMap::from([("unrelated-alias".into(), source)])).unwrap();
            let mut layer = crate::vector::Layer::new("tiles");
            layer.add_field(crate::vector::FieldDef::new("location", crate::vector::FieldType::Text));
            let mut feature = crate::vector::Feature::with_geometry(
                0,
                crate::vector::Geometry::polygon(
                    vec![
                        crate::vector::Coord::xy(0., 0.),
                        crate::vector::Coord::xy(1., 0.),
                        crate::vector::Coord::xy(1., 1.),
                        crate::vector::Coord::xy(0., 1.),
                    ],
                    vec![],
                ),
                1,
            );
            feature.attributes[0] = crate::vector::FieldValue::Text("vrt-alias".into());
            layer.push(feature);
            let catalog = crate::catalog::RasterCatalog::from_lazy_layer(
                layer,
                HashMap::from([("vrt-alias".into(), vrt)]),
                crate::catalog::CatalogOptions {
                    resolution: Some((1., 1.)),
                    bands: Some(1),
                    data_type: Some(DataType::U8),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(reads.load(Ordering::Relaxed), 0);
            let result = catalog.into_lazy().write(destination.to_str().unwrap(), &Default::default());
            if known {
                result.unwrap();
                // Preserve the catalog's validity too: one pass for pixels, one for its mask.
                assert_eq!(reads.load(Ordering::Relaxed), 2);
                assert_eq!(crate::open_raster(destination.to_str().unwrap()).unwrap().raster.data.to_f64_vec(), vec![7.]);
            } else {
                assert!(result.unwrap_err().to_string().contains("inventory unavailable"));
                assert_eq!(reads.load(Ordering::Relaxed), 0);
                assert_eq!(std::fs::read(&destination).unwrap(), b"keep");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn memoized_symlink_aliases_preserve_each_reference_base() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let xml = dir.path().join("shared.vrt");
        std::fs::write(&xml, "<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"><VRTRasterBand dataType=\"Byte\"><SimpleSource><SourceFilename relativeToVRT=\"1\">tile.tif</SourceFilename></SimpleSource></VRTRasterBand></VRTDataset>").unwrap();
        for parent in [&a, &b] {
            std::os::unix::fs::symlink(&xml, parent.join("alias.vrt")).unwrap();
        }
        let _inventory = SourceInventoryScope::enter();
        for parent in [&a, &b] {
            let paths = source_input_paths(parent.join("alias.vrt").to_str().unwrap()).unwrap();
            assert!(paths.contains(&parent.join("tile.tif").to_string_lossy().into_owned()));
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_inventory_fetches_only_xml_and_deduplicates_catalog_locations() {
        use std::io::{BufRead, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        // The second pass reads the same URLs: terrio's process-wide cache of remote files serves
        // them, as GDAL's `/vsicurl/` cache does. Held, it evicts nothing meanwhile.
        let _cache = crate::http::cache_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let leaf = format!("http://{address}/unopened.tif");
        let source = |name: &str, relative: bool| {
            format!(
                "<SimpleSource><SourceFilename relativeToVRT=\"{}\">{name}</SourceFilename><SourceBand>1</SourceBand></SimpleSource>",
                u8::from(relative)
            )
        };
        let document = |sources: String| {
            format!(
                "<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"><VRTRasterBand dataType=\"Byte\">{sources}</VRTRasterBand></VRTDataset>"
            )
        };
        let root = document(format!("{}{}", source("a.vrt", true), source("b.vrt", true)));
        let parent = document(source("nested.vrt", true));
        let nested = document(source(&leaf, false));
        let expected_bytes = root.len() + 2 * parent.len() + nested.len();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let thread_stop = stop.clone();
        let thread_requests = requests.clone();
        let server = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows inherits the listener's nonblocking mode on accepted sockets.
                        stream.set_nonblocking(false).unwrap();
                        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                        let mut request = String::new();
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        reader.read_line(&mut request).unwrap();
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).unwrap() == 0 || header.trim().is_empty() {
                                break;
                            }
                        }
                        let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                        let payload = match path.as_str() {
                            "/root.vrt" => &root,
                            "/a.vrt" | "/b.vrt" => &parent,
                            "/nested.vrt" => &nested,
                            _ => "",
                        };
                        thread_requests.lock().unwrap().push((path, payload.len()));
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", payload.len(), payload)
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(1)),
                    Err(error) => panic!("{error}"),
                }
            }
        });
        let run = || -> Result<()> {
            let url = format!("http://{address}/root.vrt");
            let mut layer = crate::vector::Layer::new("tiles");
            layer.add_field(crate::vector::FieldDef::new("location", crate::vector::FieldType::Text));
            for name in ["a", "b"] {
                let mut feature = crate::vector::Feature::with_geometry(
                    layer.features.len() as u64,
                    crate::vector::Geometry::polygon(
                        vec![
                            crate::vector::Coord::xy(0., 0.),
                            crate::vector::Coord::xy(1., 0.),
                            crate::vector::Coord::xy(1., 1.),
                            crate::vector::Coord::xy(0., 1.),
                        ],
                        vec![],
                    ),
                    1,
                );
                feature.attributes[0] = crate::vector::FieldValue::Text(name.into());
                layer.push(feature);
            }
            let options = crate::catalog::CatalogOptions {
                resolution: Some((1., 1.)),
                bands: Some(1),
                data_type: Some(DataType::U8),
                ..Default::default()
            };
            let catalog = crate::catalog::RasterCatalog::from_sources(
                layer.clone(),
                HashMap::from([
                    ("a".into(), crate::catalog::CatalogInput::path(&url)),
                    ("b".into(), crate::catalog::CatalogInput::path(&url)),
                ]),
                options.clone(),
            )?
            .into_lazy();
            // Overwrite inventory lists local files only. Remote leaves still need their
            // descriptions checked, without fetching pixels or inventing local targets.
            assert!(catalog.input_paths()?.is_empty());
            assert!(catalog.input_paths()?.is_empty());
            assert_eq!(requests.lock().unwrap().len(), 4);
            #[cfg(feature = "sqlite")]
            {
                for feature in &mut layer.features {
                    feature.attributes[0] = crate::vector::FieldValue::Text(url.clone());
                }
                let index = dir.path().join("remote.gti.gpkg");
                crate::write_vector(&[layer], index.to_str().unwrap(), &Default::default())?;
                let catalog = crate::catalog::RasterCatalog::open(index.to_str().unwrap(), options)?.into_lazy();
                let paths = catalog.input_paths()?;
                assert_eq!(paths, vec![index.to_string_lossy().into_owned()]);
                // Every document is in the cache: no request.
                assert_eq!(requests.lock().unwrap().len(), 4);
            }
            Ok(())
        };
        let result = run();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        result.unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests.iter().all(|(path, _)| matches!(path.as_str(), "/root.vrt" | "/a.vrt" | "/b.vrt" | "/nested.vrt")));
        assert_eq!(requests.iter().map(|(_, bytes)| bytes).sum::<usize>(), expected_bytes);
        assert!(expected_bytes < 4096);
        assert!(!requests.iter().any(|(path, _)| path == "/unopened.tif"), "inventory must never fetch source pixels");
    }

    #[test]
    fn inventories_subdatasets_masks_and_archives_without_opening_raster_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let mask = dir.path().join("mask.tif");
        std::fs::write(&mask, b"not raster pixels").unwrap();
        std::fs::write(dir.path().join("mask.tif.msk"), b"not raster pixels").unwrap();
        for selector in [
            "NETCDF:\"science.nc\":temperature",
            "HDF5:\"science.h5\"://group/data",
            "ZARR:\"science.zarr\":/data",
            "ZARR:\"science.zarr\"",
            "ZARR:science.zarr",
            "GPKG:science.gpkg:tiles",
        ] {
            let xml = format!(
                "<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"><VRTRasterBand dataType=\"Byte\"><SimpleSource><SourceFilename relativeToVRT=\"1\">{selector}</SourceFilename></SimpleSource></VRTRasterBand><MaskBand><VRTRasterBand dataType=\"Byte\"><SimpleSource><SourceFilename relativeToVRT=\"1\">mask.tif</SourceFilename></SimpleSource></VRTRasterBand></MaskBand></VRTDataset>"
            );
            let reader = VirtualRaster::from_xml(&xml).unwrap().into_lazy_with_files(dir.path(), HashMap::new()).unwrap();
            let paths = reader.input_paths().unwrap();
            // Resolved references can use forward slashes even on Windows.
            assert!(paths.iter().any(|path| Path::new(path) == mask));
            assert!(paths.iter().any(|path| Path::new(path) == dir.path().join("mask.tif.msk")));
            assert!(paths.iter().any(|p| p.contains("science.")
                && !p.contains("NETCDF:")
                && !p.contains("HDF5:")
                && !p.contains("ZARR:")
                && !p.contains("GPKG:")));
        }
        assert!(source_input_paths("UNSUPPORTED_DRIVER:source.dat:band").is_err());
        // An explicit filesystem path disambiguates literal driver-like names.
        assert!(source_input_paths("DATA:1.tif").is_err());
        assert_eq!(source_input_paths("./DATA:1.tif").unwrap(), vec!["./DATA:1.tif"]);
        let literal = dir.path().join("DATA:1.tif").to_string_lossy().into_owned();
        assert_eq!(source_input_paths(&literal).unwrap(), vec![literal]);
        let archive = dir.path().join("unopened.zip");
        let paths = source_input_paths(&format!("{}.zip!tile.tif", dir.path().join("unopened").display())).unwrap();
        assert_eq!(paths, vec![archive.to_string_lossy().into_owned()]);
    }

    #[test]
    fn warped_vrt_allows_tagged_rgba_with_default_auto_alpha_and_rejects_explicit_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("rgba.tif");
        let vrt_path = dir.path().join("out.vrt");

        let mut data = Vec::with_capacity(4 * 16);
        data.extend_from_slice(&[10u8; 16]);
        data.extend_from_slice(&[20u8; 16]);
        data.extend_from_slice(&[30u8; 16]);
        data.extend_from_slice(&[255u8; 16]);
        let grid = crate::ops::Grid { width: 4, height: 4, geo_transform: [500_000.0, 100.0, 0.0, 4_500_000.0, 0.0, -100.0] };
        let srs = crate::crs::SpatialRef::from_epsg(3857).unwrap();
        let mut ds = crate::ops::build_raster_data(grid, crate::raster::RasterData::U8(data), 4, None, &srs).unwrap();
        ds.band_metadata = ["Red", "Green", "Blue", "Alpha"]
            .into_iter()
            .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
            .collect();
        crate::write_raster_dataset(&ds, src_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();

        // Default Auto alpha and explicit None combinations serialize all 4 bands as ordinary
        // band mappings without requiring serialized alpha support.
        for opts in [
            WarpOptions { size: Some((6, 6)), ..Default::default() },
            WarpOptions {
                size: Some((6, 6)),
                src_alpha: crate::ops::warp::AlphaBand::Auto,
                dst_alpha: crate::ops::warp::AlphaBand::None,
                ..Default::default()
            },
            WarpOptions {
                size: Some((6, 6)),
                src_alpha: crate::ops::warp::AlphaBand::None,
                dst_alpha: crate::ops::warp::AlphaBand::Auto,
                ..Default::default()
            },
        ] {
            crate::ops::warp::warp_to_path(
                &[src_path.to_string_lossy().into_owned()],
                &opts,
                vrt_path.to_str().unwrap(),
                &crate::RasterWriteOptions::default(),
            )
            .unwrap();
            let read_back = crate::open_raster(vrt_path.to_str().unwrap()).unwrap();
            assert_eq!(read_back.raster.bands, 4);
            assert_eq!((read_back.raster.cols, read_back.raster.rows), (6, 6));
        }

        // Explicit alpha options are still rejected for serialized warped VRTs.
        for opts in [
            WarpOptions { src_alpha: crate::ops::warp::AlphaBand::Last, ..Default::default() },
            WarpOptions { dst_alpha: crate::ops::warp::AlphaBand::Last, ..Default::default() },
        ] {
            let err = VirtualRaster::warped(src_path.to_str().unwrap(), &opts).unwrap_err();
            assert!(matches!(err, Error::Unsupported(_)), "expected Unsupported, got {err:?}");
        }
    }
}
