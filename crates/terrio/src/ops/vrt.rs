// SPDX-FileCopyrightText: Copyright (c) 2001, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2014, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2000, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2010, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 1999, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     frmts/vrt/vrtsources.cpp
//     gcore/rasterio.cpp
//     gcore/overview.cpp
//     gcore/gdal_misc.cpp

//! GDAL virtual rasters (`.vrt`): reading, writing, and the source windowing they share with
//! [`translate`](super::translate).
//!
//! A VRT is an XML description of a raster whose bands are composed of windows of other rasters
//! ("sources"). terrio writes VRTs GDAL opens, and opens the VRTs GDAL writes for mosaics and
//! subsets: `SimpleSource`, `ComplexSource` (with `NODATA`, `ScaleOffset`, `ScaleRatio` and
//! `LUT`, as `gdaldem color-relief -of VRT` writes them) and `AveragedSource`, with
//! `SrcRect`/`DstRect` windows. [`VirtualRaster`] extends serialized interoperability with
//! lazy warped VRTs, built-in scalar derived bands, kernel sources and validity masks.

mod virtual_raster;
pub use virtual_raster::{SUPPLIED_VRT_DEPTH, SuppliedSource, VirtualRaster, open_virtual_raster};
pub(crate) use virtual_raster::{
    SourceInventoryScope, format_subdataset, open_virtual_raster_with_eager_budget, resolve_reference, source_input_paths,
    source_primary_input_paths, subdataset_parts,
};
pub(crate) use virtual_raster::{declared_band_metadata, declared_dataset_metadata};

use super::{Grid, Resampling, common_type, convert_value, data_type_name, parse_data_type};
use crate::crs::SpatialRef;
use crate::formats::RasterDriver;
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// GDAL sourced bands use an integer flag; raw bands use CPLTestBool.
pub(crate) fn relative_reference_flag(value: Option<&str>, raw: bool) -> bool {
    let Some(value) = value else {
        return raw;
    };
    if raw {
        return !matches!(value.to_ascii_lowercase().as_str(), "0" | "no" | "off" | "false");
    }
    let value = value.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let digits = value.strip_prefix('+').or_else(|| value.strip_prefix('-')).unwrap_or(value);
    digits.chars().take_while(char::is_ascii_digit).any(|digit| digit != '0')
}

/// A virtual raster.
#[derive(Debug, Clone, PartialEq)]
pub struct VrtDataset {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// The geotransform, when georeferenced.
    pub geo_transform: Option<[f64; 6]>,
    /// The CRS.
    pub srs: Option<SpatialRef>,
    /// The bands.
    pub bands: Vec<VrtBand>,
}

/// A band of a virtual raster.
#[derive(Debug, Clone, PartialEq)]
pub struct VrtBand {
    /// The data type.
    pub data_type: DataType,
    /// The nodata value.
    pub nodata: Option<f64>,
    /// The band description, when declared.
    pub description: Option<String>,
    /// The color interpretation (`Red`, `Green`, `Blue`, `Alpha`...), when declared.
    pub color_interp: Option<String>,
    /// The scale from pixel values to physical ones, when declared.
    pub scale: Option<f64>,
    /// The offset added to scaled pixel values, when declared.
    pub offset: Option<f64>,
    /// The sources, drawn in order (later ones on top).
    pub sources: Vec<VrtSource>,
}

/// A window of a band of another raster, placed in a virtual band.
#[derive(Debug, Clone, PartialEq)]
pub struct VrtSource {
    /// The raster's path: absolute, or relative to the VRT's directory when
    /// [`VrtSource::relative_to_vrt`] is set.
    pub filename: String,
    /// Whether [`VrtSource::filename`] is relative to the VRT's directory.
    pub relative_to_vrt: bool,
    /// The band, from 1.
    pub band: usize,
    /// The window read: `[x_off, y_off, x_size, y_size]` in source pixels.
    pub src_rect: [f64; 4],
    /// Where it goes: `[x_off, y_off, x_size, y_size]` in VRT pixels.
    pub dst_rect: [f64; 4],
    /// Whether it is a `ComplexSource` (nodata skipping and scaling) rather than a `SimpleSource`.
    pub complex: bool,
    /// Source pixels with this value are not drawn (`ComplexSource` only).
    pub nodata: Option<f64>,
    /// Linear scaling `value * ratio + offset` (`ComplexSource` only).
    pub scale: Option<(f64, f64)>,
    /// A lookup table `(input, output)` applied after scaling, interpolating linearly between
    /// its inputs and clamping beyond them (`ComplexSource` only).
    pub lut: Option<Vec<(f64, f64)>>,
    /// Resampling when the source and destination windows differ in size.
    pub resampling: Resampling,
    /// The source's size and data type, written to help GDAL open the VRT lazily.
    pub properties: Option<(usize, usize, DataType)>,
}

impl VrtDataset {
    /// Reads a VRT file's description.
    #[cfg(not(target_family = "wasm"))]
    pub fn open(path: &str) -> Result<Self> {
        crate::formats::check_driver_allowed("VRT", path, crate::formats::Kind::Raster)?;
        let dataset = Self::from_xml(&std::fs::read_to_string(path)?)?;
        crate::declared::check(
            dataset.width,
            dataset.height,
            dataset.bands.len(),
            common_type(dataset.bands.iter().map(|b| b.data_type)),
            false,
        )?;
        Ok(dataset)
    }

    /// Parses a VRT description. Under a process-wide raster allow-list, only with the VRT driver
    /// allowed, as GDAL's VRT driver reads one.
    pub fn from_xml(text: &str) -> Result<Self> {
        crate::formats::check_driver_allowed("VRT", "a VRT description", crate::formats::Kind::Raster)?;
        let root = xml::parse(text)?;
        if root.name != "VRTDataset" {
            return Err(Error::InvalidData(format!("not a VRT: root element is <{}>", root.name)));
        }
        if root.attr("subClass").is_some() {
            return Err(Error::Unsupported(format!("VRT subclass {} is not supported", root.attr("subClass").unwrap_or_default())));
        }
        let size = |name: &str| -> Result<usize> {
            root.attr(name).and_then(|v| v.trim().parse().ok()).ok_or_else(|| Error::InvalidData(format!("VRT: missing {name}")))
        };
        let (width, height) = (size("rasterXSize")?, size("rasterYSize")?);
        let geo_transform = match root.child("GeoTransform") {
            Some(g) => {
                let v: Vec<f64> = g
                    .text
                    .split(',')
                    .map(|s| s.trim().parse().map_err(|_| Error::InvalidData("VRT: invalid GeoTransform".into())))
                    .collect::<Result<_>>()?;
                if v.len() != 6 {
                    return Err(Error::InvalidData("VRT: GeoTransform needs 6 values".into()));
                }
                Some([v[0], v[1], v[2], v[3], v[4], v[5]])
            }
            None => None,
        };
        let srs = root.child("SRS").filter(|s| !s.text.trim().is_empty()).map(|s| SpatialRef::parse_literal(s.text.trim())).transpose()?;
        let mut bands = Vec::new();
        for b in root.children.iter().filter(|c| c.name == "VRTRasterBand") {
            if let Some(sub) = b.attr("subClass") {
                return Err(Error::Unsupported(format!("VRT band subclass {sub} is not supported")));
            }
            let data_type = parse_data_type(b.attr("dataType").unwrap_or("Byte"))?;
            let nodata = b.child("NoDataValue").map(|n| parse_number(&n.text)).transpose()?;
            let mut sources = Vec::new();
            for s in &b.children {
                let complex = match s.name.as_str() {
                    "SimpleSource" | "AveragedSource" => false,
                    "ComplexSource" => true,
                    "KernelFilteredSource" => return Err(Error::Unsupported("VRT KernelFilteredSource is not supported".into())),
                    _ => continue,
                };
                let fname = s.child("SourceFilename").ok_or_else(|| Error::InvalidData("VRT: source without SourceFilename".into()))?;
                let band = match s.child("SourceBand") {
                    Some(sb) => sb
                        .text
                        .trim()
                        .parse()
                        .map_err(|_| Error::Unsupported(format!("VRT source band '{}' is not supported", sb.text.trim())))?,
                    None => 1,
                };
                let rect = |name: &str| -> Option<[f64; 4]> {
                    let r = s.child(name)?;
                    let g = |a: &str| r.attr(a).and_then(|v| v.trim().parse::<f64>().ok());
                    Some([g("xOff")?, g("yOff")?, g("xSize")?, g("ySize")?])
                };
                let properties = s.child("SourceProperties").and_then(|p| {
                    let w = p.attr("RasterXSize")?.parse().ok()?;
                    let h = p.attr("RasterYSize")?.parse().ok()?;
                    let dt = parse_data_type(p.attr("DataType")?).ok()?;
                    Some((w, h, dt))
                });
                let src_rect = rect("SrcRect").unwrap_or([f64::NAN; 4]);
                let dst_rect = rect("DstRect").unwrap_or([0.0, 0.0, width as f64, height as f64]);
                let nodata = s.child("NODATA").map(|n| parse_number(&n.text)).transpose()?;
                let offset = s.child("ScaleOffset").map(|n| parse_number(&n.text)).transpose()?;
                let ratio = s.child("ScaleRatio").map(|n| parse_number(&n.text)).transpose()?;
                let scale = (offset.is_some() || ratio.is_some()).then(|| (offset.unwrap_or(0.0), ratio.unwrap_or(1.0)));
                if s.child("Exponent").is_some() {
                    return Err(Error::Unsupported("VRT exponential scaling is not supported".into()));
                }
                let lut = s.child("LUT").map(|l| parse_lut(&l.text)).transpose()?.filter(|l| !l.is_empty());
                let resampling = match s.attr("resampling") {
                    Some(r) => Resampling::parse(r)?,
                    None if s.name == "AveragedSource" => Resampling::Average,
                    None => Resampling::Nearest,
                };
                sources.push(VrtSource {
                    filename: fname.text.clone(),
                    relative_to_vrt: relative_reference_flag(fname.attr("relativeToVRT"), false),
                    band,
                    src_rect,
                    dst_rect,
                    complex,
                    nodata,
                    scale,
                    lut,
                    resampling,
                    properties,
                });
            }
            let description = b.child("Description").map(|d| d.text.as_str()).filter(|t| !t.is_empty()).map(str::to_string);
            let color_interp = b.child("ColorInterp").map(|c| c.text.trim().to_string());
            // As the band's metadata reads them.
            let number = |name: &str| b.child(name).map(|n| n.text.trim()).filter(|t| !t.is_empty()).map(super::dem::atof);
            let (scale, offset) = (number("Scale"), number("Offset"));
            bands.push(VrtBand { data_type, nodata, description, color_interp, scale, offset, sources });
        }
        if bands.is_empty() {
            return Err(Error::InvalidData("VRT: no bands".into()));
        }
        Ok(Self { width, height, geo_transform, srs, bands })
    }

    /// The VRT's XML description, as GDAL writes it.
    pub fn to_xml(&self) -> String {
        let mut s = format!("<VRTDataset rasterXSize=\"{}\" rasterYSize=\"{}\">\n", self.width, self.height);
        // GDAL reads any CRS definition here; an EPSG (or ESRI) code is the most portable.
        let srs = self.srs.as_ref().and_then(|s| s.authority_code().or_else(|| s.to_file_wkt()));
        if let Some(def) = srs {
            s += &format!("  <SRS>{}</SRS>\n", xml::escape(&def));
        }
        if let Some(gt) = self.geo_transform {
            let v: Vec<String> = gt.iter().map(|x| format!("{x:.16e}")).collect();
            s += &format!("  <GeoTransform>{}</GeoTransform>\n", v.join(", "));
        }
        for (i, b) in self.bands.iter().enumerate() {
            s += &format!("  <VRTRasterBand dataType=\"{}\" band=\"{}\">\n", data_type_name(b.data_type), i + 1);
            if let Some(desc) = b.description.as_deref().filter(|d| !d.is_empty()) {
                s += &format!("    <Description>{}</Description>\n", xml::escape_filename(desc));
            }
            if let Some(nd) = b.nodata {
                s += &format!("    <NoDataValue>{}</NoDataValue>\n", fmt_number(nd));
            }
            if let Some(offset) = b.offset {
                s += &format!("    <Offset>{}</Offset>\n", fmt_number(offset));
            }
            if let Some(scale) = b.scale {
                s += &format!("    <Scale>{}</Scale>\n", fmt_number(scale));
            }
            if let Some(ci) = &b.color_interp {
                s += &format!("    <ColorInterp>{}</ColorInterp>\n", xml::escape(ci));
            }
            for src in &b.sources {
                let tag = if src.complex { "ComplexSource" } else { "SimpleSource" };
                let res = if src.resampling == Resampling::Nearest {
                    String::new()
                } else {
                    format!(" resampling=\"{}\"", src.resampling.name())
                };
                s += &format!("    <{tag}{res}>\n");
                s += &format!(
                    "      <SourceFilename relativeToVRT=\"{}\">{}</SourceFilename>\n",
                    u8::from(src.relative_to_vrt),
                    xml::escape_filename(&src.filename)
                );
                s += &format!("      <SourceBand>{}</SourceBand>\n", src.band);
                if let Some((w, h, dt)) = src.properties {
                    s += &format!(
                        "      <SourceProperties RasterXSize=\"{w}\" RasterYSize=\"{h}\" DataType=\"{}\" BlockXSize=\"{}\" BlockYSize=\"1\" />\n",
                        data_type_name(dt),
                        w
                    );
                }
                let r = |name: &str, r: &[f64; 4]| {
                    format!(
                        "      <{name} xOff=\"{}\" yOff=\"{}\" xSize=\"{}\" ySize=\"{}\" />\n",
                        fmt_number(r[0]),
                        fmt_number(r[1]),
                        fmt_number(r[2]),
                        fmt_number(r[3])
                    )
                };
                s += &r("SrcRect", &src.src_rect);
                s += &r("DstRect", &src.dst_rect);
                if src.complex {
                    if let Some(nd) = src.nodata {
                        s += &format!("      <NODATA>{}</NODATA>\n", fmt_number(nd));
                    }
                    if let Some((off, ratio)) = src.scale {
                        s += &format!(
                            "      <ScaleOffset>{}</ScaleOffset>\n      <ScaleRatio>{}</ScaleRatio>\n",
                            fmt_number(off),
                            fmt_number(ratio)
                        );
                    }
                    if let Some(lut) = &src.lut {
                        s += &format!("      <LUT>{}</LUT>\n", format_lut(lut));
                    }
                }
                s += &format!("    </{tag}>\n");
            }
            s += "  </VRTRasterBand>\n";
        }
        s += "</VRTDataset>\n";
        s
    }

    /// Writes the VRT file. An output that is not a local file is refused first.
    #[cfg(fs)]
    pub fn write(&self, path: &str) -> Result<()> {
        crate::dataset::ensure_local_output(path)?;
        Ok(std::fs::write(path, self.to_xml())?)
    }

    /// Reads the pixels of the virtual raster. `base` is the directory relative source paths are
    /// relative to. Refused, before any source is read, when the VRT declares more than
    /// `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow.
    pub fn materialize(&self, base: &Path) -> Result<RasterDataset> {
        let data_type = common_type(self.bands.iter().map(|b| b.data_type));
        // What the VRT declares, before its output is allocated (see `crate::declared`).
        crate::declared::check(self.width, self.height, self.bands.len(), data_type, false)?;
        crate::dataset::fallible::check_raster_buffer("a VRT", self.width, self.height, self.bands.len(), data_type)?;
        let mut cache: HashMap<PathBuf, RasterDataset> = HashMap::new();
        let n = crate::dataset::fallible::len(&[self.width, self.height], "a VRT output")?;
        let samples = crate::dataset::fallible::len(&[n, self.bands.len()], "a VRT output")?;
        let output_bytes = crate::dataset::fallible::len(&[samples, data_type.size_bytes()], "a VRT output")?;
        let output_band_bytes = crate::dataset::fallible::len(&[n, data_type.size_bytes()], "a VRT band")?;
        let mut cached_bytes = 0usize;
        let nodata = self.bands[0].nodata;
        // The output in its type, values converted as they are stored.
        let mut out = crate::dataset::fallible::raster_data(data_type, samples, 0.0, "a VRT output")?;
        let mut srs = self.srs.clone();
        for (bi, band) in self.bands.iter().enumerate() {
            crate::pixel::with_data!(&mut out, v => {
                let fill = convert_value(band.nodata.unwrap_or(0.0), band.data_type);
                v[bi * n..(bi + 1) * n].iter_mut().for_each(|x| *x = fill as _);
            });
            for src in &band.sources {
                let path = resolve_materialize_path(base, &src.filename, src.relative_to_vrt);
                if !cache.contains_key(&path) {
                    let ds = crate::open_raster(&path.to_string_lossy())?;
                    cached_bytes = ds
                        .raster
                        .data
                        .len()
                        .checked_mul(ds.raster.data_type.size_bytes())
                        .and_then(|bytes| cached_bytes.checked_add(bytes))
                        .ok_or_else(|| Error::ResourceLimit("VRT cached source buffers exceed the address space".into()))?;
                    cache.insert(path.clone(), ds);
                }
                let ds = &cache[&path];
                if srs.is_none() {
                    let s = ds.crs();
                    srs = (!s.is_unknown()).then_some(s);
                }
                let r = &ds.raster;
                if src.band == 0 || src.band > r.bands {
                    return Err(Error::InvalidData(format!("VRT: '{}' has no band {}", path.display(), src.band)));
                }
                let values = super::BandView::of(r, src.band - 1);
                let skip = if src.complex { src.nodata } else { None };
                let valid_bytes = if skip.is_some() { r.cols.checked_mul(r.rows) } else { Some(0) };
                let peak = output_bytes.checked_add(cached_bytes).and_then(|bytes| valid_bytes.and_then(|mask| bytes.checked_add(mask)));
                crate::dataset::fallible::check_usable(peak, || {
                    "VRT output, cached sources and validity buffers are too large to allocate".into()
                })
                .map_err(Error::ResourceLimit)?;
                let retained = output_bytes
                    .checked_sub(output_band_bytes)
                    .and_then(|bytes| cached_bytes.checked_sub(values.byte_len()).and_then(|cached| bytes.checked_add(cached)))
                    .ok_or_else(|| Error::ResourceLimit("VRT retained buffers exceed the address space".into()))?;
                let valid: Option<Vec<bool>> = skip.map(|nd| values.valid(nd));
                let src_rect = if src.src_rect[0].is_nan() { [0.0, 0.0, r.cols as f64, r.rows as f64] } else { src.src_rect };
                let req = SourceRead {
                    values,
                    valid: valid.as_deref(),
                    width: r.cols,
                    height: r.rows,
                    row0: 0,
                    col0: 0,
                    stride: r.cols,
                    src_type: r.data_type,
                    src_rect,
                    dst_rect: src.dst_rect,
                    resampling: src.resampling,
                    working_float: src.complex,
                    invalid_value: None,
                    within_rects: true,
                };
                // GDAL's complex sources work in double precision for some types, else in float.
                let double = is_float_working(r.data_type)
                    || matches!(band.data_type, DataType::I32 | DataType::U32 | DataType::I64 | DataType::U64 | DataType::F64);
                let value = |v: f64| {
                    let v = match src.scale {
                        Some((off, ratio)) => {
                            let v = v * ratio + off;
                            if is_float_working(r.data_type) { v } else { v as f32 as f64 }
                        }
                        None => v,
                    };
                    match &src.lut {
                        Some(lut) => {
                            let w = if double { v } else { v as f32 as f64 };
                            let out = lookup(lut, w);
                            if band.data_type == DataType::U8 {
                                // Byte output: rounded in float, half up, and clamped.
                                ((out as f32 + 0.5).clamp(0.0, 255.0) as u8) as f64
                            } else if double {
                                out
                            } else {
                                out as f32 as f64
                            }
                        }
                        None => v,
                    }
                };
                crate::pixel::with_data!(&mut out, v => {
                    req.read_with_retained(self.width, self.height, &mut v[bi * n..(bi + 1) * n], retained, |x| convert_value(value(x), band.data_type) as _)?;
                });
            }
        }
        let grid =
            Grid { width: self.width, height: self.height, geo_transform: self.geo_transform.unwrap_or([0.0, 1.0, 0.0, 0.0, 0.0, -1.0]) };
        let mut ds = super::build_affine_raster_data(grid, out, self.bands.len(), nodata, &srs.unwrap_or_default())?;
        ds.driver = RasterDriver::VRT;
        ds.geotransform_present = Some(self.geo_transform.is_some());
        Ok(ds)
    }
}

/// Whether a source reference is remote or uses a GDAL VSI prefix rather than a plain local path.
pub(super) fn is_non_local_reference(path: &str) -> bool {
    (path.contains("://") && !path.starts_with("file://")) || path.starts_with("/vsi")
}

/// Resolves a VRT source filename for [`VrtDataset::materialize`], keeping subdataset wrappers
/// around the resolved underlying file path.
fn resolve_materialize_path(base: &Path, filename: &str, relative_to_vrt: bool) -> PathBuf {
    if let Ok(Some((prefix, file, suffix))) = subdataset_parts(filename) {
        let resolved = resolve_materialize_path(base, file, relative_to_vrt);
        return PathBuf::from(format!("{prefix}\"{}\"{suffix}", resolved.to_string_lossy()));
    }
    if !is_non_local_reference(filename) && (relative_to_vrt || Path::new(filename).is_relative()) {
        base.join(filename)
    } else {
        PathBuf::from(filename)
    }
}

/// Whether XML 1.0 allows a character: not a control character below 0x20 except tab, LF and CR,
/// nor U+FFFE and U+FFFF.
fn is_xml_char(c: char) -> bool {
    (c >= '\x20' || matches!(c, '\t' | '\n' | '\r')) && !matches!(c, '\u{FFFE}' | '\u{FFFF}')
}

/// Rejects characters illegal in XML 1.0 ([`is_xml_char`]).
fn check_xml_text(s: &str, field: &str) -> Result<()> {
    if !s.chars().all(is_xml_char) {
        return Err(Error::InvalidArgument(format!("VRT {field} contains an illegal XML 1.0 character")));
    }
    Ok(())
}

/// Escapes an XML double-quoted attribute value, preserving tab, LF and CR against XML attribute
/// value normalization.
fn escape_attr(s: &str) -> String {
    xml::escape(s).replace('\t', "&#9;").replace('\n', "&#10;").replace('\r', "&#13;")
}

/// Resolves a local path against `source_base_dir` when it is relative, then relative to `vrt_dir`
/// when inside it.
fn resolve_local_copy_path(local_path: &str, source_base_dir: Option<&Path>, vrt_dir: Option<&Path>) -> (String, bool) {
    let joined = match source_base_dir {
        Some(base) if Path::new(local_path).is_relative() => base.join(local_path).to_string_lossy().into_owned(),
        _ => local_path.to_string(),
    };
    super::mosaic::source_path(&joined, vrt_dir)
}

/// Resolves `(SourceFilename, relativeToVRT)` for a single-source copy VRT.
/// Local paths (including inside GDAL subdataset selectors such as `NETCDF:"data/x.nc":var`) are
/// resolved against `source_base_dir` when relative, then made relative to `vrt_dir` when inside
/// it and absolute otherwise, so moving the VRT or changing the working directory does not break
/// relative references.
pub(crate) fn copy_source_reference(source: &str, source_base_dir: Option<&Path>, vrt_dir: Option<&Path>) -> Result<(String, bool)> {
    check_xml_text(source, "source filename")?;
    if source.is_empty() {
        return Err(Error::InvalidArgument("VRT source filename is empty".into()));
    }
    match subdataset_parts(source) {
        Ok(Some((prefix, file, suffix))) => {
            if is_non_local_reference(file) {
                return Ok((source.to_string(), false));
            }
            let local_file = file.strip_prefix("file://").unwrap_or(file);
            let (resolved, relative) = resolve_local_copy_path(local_file, source_base_dir, vrt_dir);
            return Ok((format!("{prefix}\"{resolved}\"{suffix}"), relative));
        }
        Ok(None) => {}
        Err(Error::Unsupported(_)) => return Ok((source.to_string(), false)),
        Err(err) => return Err(err),
    }
    if source.starts_with("/vsizip/") {
        if let crate::vfs::Location::Zip { archive, inner } = crate::vfs::Location::parse(source)
            && let crate::vfs::Location::Local(archive_path) = *archive
        {
            let (abs_archive, _) = resolve_local_copy_path(&archive_path.to_string_lossy(), source_base_dir, None);
            let resolved = match inner {
                Some(member) => format!("/vsizip/{{{abs_archive}}}/{member}"),
                None => format!("/vsizip/{{{abs_archive}}}"),
            };
            return Ok((resolved, false));
        }
        return Ok((source.to_string(), false));
    }
    if is_non_local_reference(source) {
        return Ok((source.to_string(), false));
    }
    let local_src = source.strip_prefix("file://").unwrap_or(source);
    Ok(resolve_local_copy_path(local_src, source_base_dir, vrt_dir))
}

/// A ground control point serialized into a copy VRT's `<GCPList>`.
#[derive(Debug, Clone, PartialEq)]
pub struct VrtCopyGcp {
    /// GCP identifier.
    pub id: String,
    /// Column in source pixels.
    pub pixel: f64,
    /// Row in source pixels.
    pub line: f64,
    /// Georeferenced X coordinate.
    pub x: f64,
    /// Georeferenced Y coordinate.
    pub y: f64,
    /// Optional elevation.
    pub z: Option<f64>,
    /// Optional descriptive info string.
    pub info: Option<String>,
}

/// Per-band specification for [`VrtCopySpec`].
#[derive(Debug, Clone, PartialEq)]
pub struct VrtCopyBand {
    /// GDAL data type name (`Byte`, `Float32`, `CInt16`, ...).
    pub data_type: String,
    /// Source block dimensions `(block_x, block_y)`.
    pub block_size: (usize, usize),
    /// Optional band description.
    pub description: Option<String>,
    /// Optional nodata value.
    pub nodata: Option<f64>,
    /// Optional unit type.
    pub unit: Option<String>,
    /// Optional value offset (omitted when `None` or `0.0`).
    pub offset: Option<f64>,
    /// Optional value scale (omitted when `None` or `1.0`).
    pub scale: Option<f64>,
    /// Optional GDAL color interpretation name (omitted when `None` or `"Undefined"`).
    pub color_interp: Option<String>,
    /// Optional RGBA palette entries indexed from 0.
    pub color_table: Vec<[u8; 4]>,
    /// Default-domain metadata items.
    pub metadata: Vec<(String, String)>,
    /// Named metadata domains `(domain, items)`.
    pub metadata_domains: Vec<(String, Vec<(String, String)>)>,
}

/// Specification for writing a GDAL-compatible VRT that references a single source dataset
/// without copying its pixels (as `GDALDriver::CreateCopy` to VRT does).
#[derive(Debug, Clone, PartialEq)]
pub struct VrtCopySpec {
    /// Source path, URL, VSI path or subdataset selector.
    pub source: String,
    /// Optional working directory recorded when `source` was opened, used to resolve relative
    /// local paths even if the process working directory changed before writing the VRT.
    pub source_base_dir: Option<PathBuf>,
    /// Raster width in pixels.
    pub width: usize,
    /// Raster height in pixels.
    pub height: usize,
    /// Optional CRS definition (WKT or authority code).
    pub srs: Option<String>,
    /// Optional 6-element GDAL geotransform (omitted for unreferenced rasters).
    pub geo_transform: Option<[f64; 6]>,
    /// Default-domain dataset metadata items.
    pub metadata: Vec<(String, String)>,
    /// Named dataset metadata domains `(domain, items)`.
    pub metadata_domains: Vec<(String, Vec<(String, String)>)>,
    /// Ground control points (written when non-empty and `geo_transform` is `None`).
    pub gcps: Vec<VrtCopyGcp>,
    /// Optional CRS definition for `gcps`.
    pub gcp_srs: Option<String>,
    /// Band specifications, in 1-based band order.
    pub bands: Vec<VrtCopyBand>,
    /// Whether to emit a dataset-level `<MaskBand>` referencing `mask,1`.
    pub has_mask: bool,
    /// Block size `(block_x, block_y)` written into the mask band's `SourceProperties`.
    pub mask_block_size: (usize, usize),
}

fn append_vrt_metadata(out: &mut String, indent: &str, domain: Option<&str>, items: &[(String, String)]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    if let Some(d) = domain {
        check_xml_text(d, "metadata domain")?;
        out.push_str(&format!("{indent}<Metadata domain=\"{}\">\n", escape_attr(d)));
    } else {
        out.push_str(&format!("{indent}<Metadata>\n"));
    }
    for (k, v) in items {
        check_xml_text(k, "metadata key")?;
        check_xml_text(v, "metadata value")?;
        out.push_str(&format!("{indent}  <MDI key=\"{}\">{}</MDI>\n", escape_attr(k), xml::escape(v)));
    }
    out.push_str(&format!("{indent}</Metadata>\n"));
    Ok(())
}

impl VrtCopySpec {
    /// Serializes this copy specification to GDAL-compatible VRT XML.
    pub fn to_xml(&self, vrt_dir: Option<&Path>) -> Result<String> {
        if self.width == 0 || self.height == 0 {
            return Err(Error::InvalidArgument("VRT dimensions must be non-zero".into()));
        }
        if self.bands.is_empty() {
            return Err(Error::InvalidArgument("VRT must have at least one band".into()));
        }
        let (reference, relative) = copy_source_reference(&self.source, self.source_base_dir.as_deref(), vrt_dir)?;
        let rel_flag = u8::from(relative);
        let escaped_ref = xml::escape_filename(&reference);

        let mut out = format!("<VRTDataset rasterXSize=\"{}\" rasterYSize=\"{}\">\n", self.width, self.height);
        if let Some(srs) = self.srs.as_deref().filter(|s| !s.is_empty()) {
            check_xml_text(srs, "SRS")?;
            out.push_str(&format!("  <SRS>{}</SRS>\n", xml::escape(srs)));
        }
        if let Some(gt) = self.geo_transform {
            let vals: Vec<String> = gt.iter().map(|x| format!("{x:.16e}")).collect();
            out.push_str(&format!("  <GeoTransform>{}</GeoTransform>\n", vals.join(", ")));
        }
        append_vrt_metadata(&mut out, "  ", None, &self.metadata)?;
        for (domain, items) in &self.metadata_domains {
            append_vrt_metadata(&mut out, "  ", Some(domain), items)?;
        }
        if !self.gcps.is_empty() && self.geo_transform.is_none() {
            if let Some(proj) = self.gcp_srs.as_deref().filter(|s| !s.is_empty()) {
                check_xml_text(proj, "GCP projection")?;
                out.push_str(&format!("  <GCPList Projection=\"{}\">\n", escape_attr(proj)));
            } else {
                out.push_str("  <GCPList>\n");
            }
            for (idx, gcp) in self.gcps.iter().enumerate() {
                let id = if gcp.id.is_empty() { (idx + 1).to_string() } else { gcp.id.clone() };
                check_xml_text(&id, "GCP Id")?;
                out.push_str(&format!(
                    "    <GCP Id=\"{}\" Pixel=\"{}\" Line=\"{}\" X=\"{}\" Y=\"{}\"",
                    escape_attr(&id),
                    fmt_number(gcp.pixel),
                    fmt_number(gcp.line),
                    fmt_number(gcp.x),
                    fmt_number(gcp.y),
                ));
                if let Some(z) = gcp.z.filter(|&v| v != 0.0) {
                    out.push_str(&format!(" Z=\"{}\"", fmt_number(z)));
                }
                if let Some(info) = gcp.info.as_deref().filter(|s| !s.is_empty()) {
                    check_xml_text(info, "GCP Info")?;
                    out.push_str(&format!(" Info=\"{}\"", escape_attr(info)));
                }
                out.push_str(" />\n");
            }
            out.push_str("  </GCPList>\n");
        }
        for (idx, band) in self.bands.iter().enumerate() {
            let b = idx + 1;
            check_xml_text(&band.data_type, "band dataType")?;
            out.push_str(&format!("  <VRTRasterBand dataType=\"{}\" band=\"{b}\">\n", escape_attr(&band.data_type)));
            append_vrt_metadata(&mut out, "    ", None, &band.metadata)?;
            for (domain, items) in &band.metadata_domains {
                append_vrt_metadata(&mut out, "    ", Some(domain), items)?;
            }
            if let Some(desc) = band.description.as_deref().filter(|s| !s.is_empty()) {
                check_xml_text(desc, "band description")?;
                out.push_str(&format!("    <Description>{}</Description>\n", xml::escape_filename(desc)));
            }
            if let Some(nd) = band.nodata {
                out.push_str(&format!("    <NoDataValue>{}</NoDataValue>\n", fmt_number(nd)));
            }
            if let Some(unit) = band.unit.as_deref().filter(|s| !s.is_empty()) {
                check_xml_text(unit, "band unit")?;
                out.push_str(&format!("    <UnitType>{}</UnitType>\n", xml::escape(unit)));
            }
            if let Some(offset) = band.offset.filter(|&v| v != 0.0) {
                out.push_str(&format!("    <Offset>{}</Offset>\n", fmt_number(offset)));
            }
            if let Some(scale) = band.scale.filter(|&v| v != 1.0) {
                out.push_str(&format!("    <Scale>{}</Scale>\n", fmt_number(scale)));
            }
            if let Some(ci) = band.color_interp.as_deref().filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Undefined")) {
                check_xml_text(ci, "band color interpretation")?;
                out.push_str(&format!("    <ColorInterp>{}</ColorInterp>\n", xml::escape(ci)));
            }
            if !band.color_table.is_empty() {
                out.push_str("    <ColorTable>\n");
                for [r, g, bl, a] in &band.color_table {
                    out.push_str(&format!("      <Entry c1=\"{r}\" c2=\"{g}\" c3=\"{bl}\" c4=\"{a}\" />\n"));
                }
                out.push_str("    </ColorTable>\n");
            }
            let (bw, bh) = band.block_size;
            out.push_str("    <SimpleSource>\n");
            out.push_str(&format!("      <SourceFilename relativeToVRT=\"{rel_flag}\">{escaped_ref}</SourceFilename>\n"));
            out.push_str(&format!("      <SourceBand>{b}</SourceBand>\n"));
            out.push_str(&format!(
                "      <SourceProperties RasterXSize=\"{}\" RasterYSize=\"{}\" DataType=\"{}\" BlockXSize=\"{bw}\" BlockYSize=\"{bh}\" />\n",
                self.width,
                self.height,
                escape_attr(&band.data_type),
            ));
            out.push_str(&format!("      <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{}\" ySize=\"{}\" />\n", self.width, self.height));
            out.push_str(&format!("      <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{}\" ySize=\"{}\" />\n", self.width, self.height));
            out.push_str("    </SimpleSource>\n");
            out.push_str("  </VRTRasterBand>\n");
        }
        if self.has_mask {
            let (bw, bh) = self.mask_block_size;
            out.push_str("  <MaskBand>\n");
            out.push_str("    <VRTRasterBand dataType=\"Byte\">\n");
            out.push_str("      <SimpleSource>\n");
            out.push_str(&format!("        <SourceFilename relativeToVRT=\"{rel_flag}\">{escaped_ref}</SourceFilename>\n"));
            out.push_str("        <SourceBand>mask,1</SourceBand>\n");
            out.push_str(&format!(
                "        <SourceProperties RasterXSize=\"{}\" RasterYSize=\"{}\" DataType=\"Byte\" BlockXSize=\"{bw}\" BlockYSize=\"{bh}\" />\n",
                self.width, self.height
            ));
            out.push_str(&format!("        <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{}\" ySize=\"{}\" />\n", self.width, self.height));
            out.push_str(&format!("        <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{}\" ySize=\"{}\" />\n", self.width, self.height));
            out.push_str("      </SimpleSource>\n");
            out.push_str("    </VRTRasterBand>\n");
            out.push_str("  </MaskBand>\n");
        }
        out.push_str("</VRTDataset>\n");
        Ok(out)
    }

    /// Writes the serialized VRT XML to `dst_path`, resolving relative paths against its parent directory.
    /// An output that is not a local file is refused first.
    #[cfg(fs)]
    pub fn write(&self, dst_path: &str) -> Result<()> {
        crate::dataset::ensure_local_output(dst_path)?;
        let vrt_dir = Path::new(dst_path).parent().filter(|p| !p.as_os_str().is_empty()).or(Some(Path::new(".")));
        let xml = self.to_xml(vrt_dir)?;
        Ok(std::fs::write(dst_path, xml)?)
    }
}

/// Whether GDAL's complex sources work in double precision for this source type.
fn is_float_working(dt: DataType) -> bool {
    matches!(dt, DataType::F64 | DataType::I32 | DataType::U32 | DataType::I64 | DataType::U64)
}

/// Opens a VRT file and reads its pixels.
#[cfg(not(target_family = "wasm"))]
pub fn read_vrt(path: &str) -> Result<RasterDataset> {
    open_virtual_raster(path)?.read()
}

/// Opens a VRT file and reads its pixels.
#[cfg(target_family = "wasm")]
pub fn read_vrt(_path: &str) -> Result<RasterDataset> {
    Err(Error::Unsupported("VRT files are not supported in WebAssembly".into()))
}

/// Parses a `LUT` element: `input:output` pairs separated by commas.
fn parse_lut(text: &str) -> Result<Vec<(f64, f64)>> {
    let values: Vec<&str> = text.split([',', ':']).collect();
    if values.len() < 2 {
        return Ok(Vec::new());
    }
    values.as_chunks::<2>().0.iter().map(|[a, b]| Ok((parse_number(a)?, parse_number(b)?))).collect()
}

/// Formats a lookup table as GDAL writes it: `%g`, or `%.17g` where neighbouring inputs would
/// look the same in `%g`.
pub(crate) fn format_lut(lut: &[(f64, f64)]) -> String {
    let g = |v: f64| crate::drivers::common::fmt_g(v, 6);
    let mut parts = Vec::with_capacity(lut.len());
    for (i, (input, output)) in lut.iter().enumerate() {
        let same_as = |j: Option<usize>| j.and_then(|j| lut.get(j)).is_some_and(|(x, _)| g(*x) == g(*input));
        let precise = same_as(i.checked_sub(1)) || same_as(Some(i + 1));
        let input = if precise { crate::drivers::common::fmt_g(*input, 17) } else { g(*input) };
        parts.push(format!("{input}:{}", g(*output)));
    }
    parts.join(",")
}

/// GDAL's `VRTComplexSource::LookupValue()`: linear interpolation between the inputs, the first
/// or last output beyond them, a NaN first input mapping NaN.
fn lookup(lut: &[(f64, f64)], v: f64) -> f64 {
    let mut start = 0;
    if lut[0].0.is_nan() {
        if v.is_nan() || lut.len() == 1 {
            return lut[0].1;
        }
        start = 1;
    }
    let rest = &lut[start..];
    let i = start + rest.partition_point(|(x, _)| *x < v);
    if i == start {
        return lut[start].1;
    }
    if i == lut.len() {
        return lut[lut.len() - 1].1;
    }
    if lut[i].0 == v {
        return lut[i].1;
    }
    let (x0, y0) = lut[i - 1];
    let (x1, y1) = lut[i];
    y0 + (v - x0) * ((y1 - y0) / (x1 - x0))
}

fn parse_number(s: &str) -> Result<f64> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "nan" => Ok(f64::NAN),
        "inf" | "+inf" => Ok(f64::INFINITY),
        "-inf" => Ok(f64::NEG_INFINITY),
        _ => t.parse().map_err(|_| Error::InvalidData(format!("VRT: invalid number '{t}'"))),
    }
}

/// Formats a number as GDAL does: integers without a fraction, others with 17 significant digits.
pub(crate) fn fmt_number(v: f64) -> String {
    if v.is_nan() {
        "nan".into()
    } else if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

// ─── Reading a window of a source into a destination window ────────────────────────────────────

/// A read of a source window into a destination window, with GDAL's VRT source semantics
/// (`VRTSimpleSource::GetSrcDstWindow()` followed by `GDALRasterBand::RasterIO()`). A VRT
/// source's read stays within its rectangles ([`Self::within_rects`]).
pub(crate) struct SourceRead<'a> {
    /// The source band's pixels.
    pub values: super::BandView<'a>,
    /// Which source pixels are valid (`None`: all).
    pub valid: Option<&'a [bool]>,
    /// The source's size.
    pub width: usize,
    /// The source's height.
    pub height: usize,
    /// The source row `values` (and `valid`) start at: they hold rows `row0..`
    /// ([`SourceRead::source_rows`] tells which rows a read needs).
    pub row0: usize,
    /// The source column `values` (and `valid`) start at: each of their rows holds the columns
    /// `col0..col0 + stride`. A read uses the source's pixels where they are in the source
    /// (`width` and `height` place its edges), so `values` may hold only the part it uses.
    pub col0: usize,
    /// The pixels of each row of `values`: `width` when they hold whole rows.
    pub stride: usize,
    /// The source's data type (resampled values are rounded to it, as GDAL does).
    /// A `sum` is not: its value goes to the output's type as it is.
    pub src_type: DataType,
    /// The source window.
    pub src_rect: [f64; 4],
    /// The destination window.
    pub dst_rect: [f64; 4],
    /// The resampling method.
    pub resampling: Resampling,
    /// Whether values are resampled in floating point (complex sources) rather than in the
    /// source's type.
    pub working_float: bool,
    /// The value written where resampling finds no valid source pixel (`None`: nothing is
    /// written).
    pub invalid_value: Option<f64>,
    /// Whether the read stays within its rectangles, as a VRT source's does: it uses only the
    /// source pixels that meet `src_rect`, and writes a destination pixel only from the part of
    /// it inside `dst_rect` (a method sampling a point, only when the pixel's centre is inside).
    /// Otherwise, as for a window of one raster, kernels and areas reach the source pixels
    /// around `src_rect`. Either way, a window is copied one for one only as [`Self::copies`]
    /// says, and resampled at its offset otherwise.
    pub within_rects: bool,
}

impl SourceRead<'_> {
    /// Reads into a destination `out` of `dw × dh` pixels, setting each valid destination pixel
    /// the source covers to `f(value)`. Rows are read in parallel.
    pub fn read<T: Send>(&self, dw: usize, dh: usize, out: &mut [T], f: impl Fn(f64) -> T + Sync + Send) -> Result<()> {
        self.read_with_retained(dw, dh, out, 0, f)
    }

    /// Also account for buffers retained by a caller while this source is resampled.
    pub fn read_with_retained<T: Send>(
        &self,
        dw: usize,
        dh: usize,
        out: &mut [T],
        retained: usize,
        f: impl Fn(f64) -> T + Sync + Send,
    ) -> Result<()> {
        self.read_rows_with_retained(dw, dh, 0..dh, out, retained, f)
    }

    /// Copies or nearest-neighbour samples directly from native slice `src` into `out` without
    /// converting samples through `f64`, preserving exact 64-bit integer values.
    pub(crate) fn read_native_nearest<T: Copy + Sync + Send>(&self, src: &[T], dw: usize, dh: usize, out: &mut [T]) -> Result<()> {
        debug_assert_eq!(self.resampling, Resampling::Nearest);
        let rows = 0..dh.min(out.len() / dw.max(1));
        let Some((w, ra, rb)) = self.rows_window(dw, dh, &rows) else { return Ok(()) };
        let ow = w.out_size.0;
        let is_valid = |i: usize| self.valid.is_none_or(|m| m[i]);
        let first = w.out_off.1 + ra - rows.start;
        let lines = &mut out[first * dw..(first + rb - ra) * dw];
        let x0 = w.out_off.0;
        if self.copies(&w) {
            let [c0, r0, c1, r1] = self.copy_span(&w);
            let (a, b) = (ra.max(r0), rb.min(r1));
            if c0 >= c1 || a >= b {
                return Ok(());
            }
            let (sx, sy) = w.req_off;
            self.check_reach(sx + c0..sx + c1, sy + a..sy + b)?;
            crate::par::chunks_mut(lines, dw, |k, line| {
                let r = ra + k;
                if !(r0..r1).contains(&r) {
                    return;
                }
                let row = self.at(sx + c0, sy + r);
                for c in c0..c1 {
                    let i = row + c - c0;
                    if is_valid(i) {
                        line[x0 + c] = src[i];
                    }
                }
            });
            return Ok(());
        }
        let [c0, r0, c1, r1] = self.written(&w);
        let [sx0, sy0, sx1, sy1] = self.cover();
        if sx1 <= sx0 || sy1 <= sy0 {
            return Ok(());
        }
        let (a, b) = (ra.max(r0), rb.min(r1));
        if c0 >= c1 || a >= b {
            return Ok(());
        }
        let (fx, fw) = (w.dreq_off.0, w.dreq_size.0);
        let incx = fw / ow as f64;
        let mut sxf = 0.5 * incx + fx + NEAREST_EPS;
        let xs: Vec<usize> = (0..ow)
            .map(|_| {
                let sx = sxf.max(sx0 as f64).min((sx1 - 1) as f64) as usize;
                sxf += incx;
                sx
            })
            .collect();
        let written = &xs[c0..c1];
        let cols = written.iter().min().copied().unwrap_or(0)..written.iter().max().map_or(0, |&x| x + 1);
        self.check_reach(cols, self.nearest_row(&w, a)..self.nearest_row(&w, b - 1) + 1)?;
        crate::par::chunks_mut(lines, dw, |k, line| {
            let r = ra + k;
            if !(r0..r1).contains(&r) {
                return;
            }
            let sy = self.nearest_row(&w, r);
            for (c, &sx) in xs.iter().enumerate().take(c1).skip(c0) {
                let i = self.at(sx, sy);
                if is_valid(i) {
                    line[x0 + c] = src[i];
                }
            }
        });
        Ok(())
    }

    /// The source pixel `(x, y)`'s index in `values`.
    #[inline]
    fn at(&self, x: usize, y: usize) -> usize {
        debug_assert!(x >= self.col0 && x - self.col0 < self.stride && y >= self.row0, "({x}, {y}) is outside the values read");
        (y - self.row0) * self.stride + x - self.col0
    }

    /// Refuses a read of the source columns `cols` and rows `rows` that `values` (and `valid`)
    /// do not hold: [`Self::at`] checks each pixel only in debug builds, and a pixel outside
    /// would be another one. Each read path checks its reach once, before its loop.
    fn check_reach(&self, cols: std::ops::Range<usize>, rows: std::ops::Range<usize>) -> Result<()> {
        if cols.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let held = self.values.len().min(self.valid.map_or(usize::MAX, <[bool]>::len)) / self.stride.max(1);
        if cols.start >= self.col0 && cols.end <= self.col0 + self.stride && rows.start >= self.row0 && rows.end <= self.row0 + held {
            return Ok(());
        }
        Err(Error::InvalidData(format!(
            "a read needs source columns {cols:?} and rows {rows:?}, but holds columns {}..{} and rows {}..{}",
            self.col0,
            self.col0 + self.stride,
            self.row0,
            self.row0 + held
        )))
    }

    /// The rows `rows` of a read of the whole destination of `dw × dh` pixels ([`Self::read`])
    /// into `out`, `rows.len()` rows of `dw` pixels: each pixel is computed as the whole read
    /// computes it, so that reads of consecutive row ranges give the whole read, whatever the
    /// ranges. `values` need only hold the source rows [`Self::source_rows`] gives for `rows`.
    pub fn read_rows<T: Send>(
        &self,
        dw: usize,
        dh: usize,
        rows: std::ops::Range<usize>,
        out: &mut [T],
        f: impl Fn(f64) -> T + Sync + Send,
    ) -> Result<()> {
        self.read_rows_with_retained(dw, dh, rows, out, 0, f)
    }

    /// [`Self::read_rows`], accounting for buffers retained by a caller.
    fn read_rows_with_retained<T: Send>(
        &self,
        dw: usize,
        dh: usize,
        rows: std::ops::Range<usize>,
        out: &mut [T],
        retained: usize,
        f: impl Fn(f64) -> T + Sync + Send,
    ) -> Result<()> {
        // Rows past `out` are not read.
        let rows = rows.start..rows.end.min(rows.start + out.len() / dw.max(1));
        let Some((w, ra, rb)) = self.rows_window(dw, dh, &rows) else { return Ok(()) };
        let output_bytes = std::mem::size_of_val(out);
        let first = w.out_off.1 + ra - rows.start;
        let lines = &mut out[first * dw..(first + rb - ra) * dw];
        self.read_planned_rows(&w, ra..rb, (lines, dw, w.out_off.0), output_bytes, retained, f)
    }

    /// Reads only the planned footprint, keeping the source and destination coordinates of the
    /// original full-window request for edge decisions and resampling.
    pub(super) fn read_footprint<T: Send>(
        &self,
        window: &Window,
        out: &mut [T],
        retained: usize,
        f: impl Fn(f64) -> T + Sync + Send,
    ) -> Result<()> {
        let (width, height) = window.out_size;
        let output_bytes = std::mem::size_of_val(out);
        self.read_planned_rows(window, 0..height, (out, width, 0), output_bytes, retained, f)
    }

    /// Reads only the specified output rows of a plan into a possibly wider destination.
    fn read_planned_rows<T: Send>(
        &self,
        w: &Window,
        rows: std::ops::Range<usize>,
        destination: (&mut [T], usize, usize),
        output_bytes: usize,
        retained: usize,
        f: impl Fn(f64) -> T + Sync + Send,
    ) -> Result<()> {
        let (ra, rb) = (rows.start, rows.end);
        let (lines, dw, x0) = destination;
        let ow = w.out_size.0;
        let is_valid = |i: usize| self.valid.is_none_or(|m| m[i]);
        if self.copies(w) {
            let [c0, r0, c1, r1] = self.copy_span(w);
            let (a, b) = (ra.max(r0), rb.min(r1));
            if c0 >= c1 || a >= b {
                return Ok(());
            }
            let (sx, sy) = w.req_off;
            self.check_reach(sx + c0..sx + c1, sy + a..sy + b)?;
            crate::par::chunks_mut(lines, dw, |k, line| {
                let r = ra + k;
                if !(r0..r1).contains(&r) {
                    return;
                }
                // The row's first pixel copied, which the part holds when its left edge is there.
                let row = self.at(sx + c0, sy + r);
                for c in c0..c1 {
                    let i = row + c - c0;
                    if is_valid(i) {
                        line[x0 + c] = f(self.values.get(i));
                    }
                }
            });
            return Ok(());
        }
        // The destination pixels written, relative to the window, and the source pixels read.
        let [c0, r0, c1, r1] = self.written(w);
        let [sx0, sy0, sx1, sy1] = self.cover();
        if sx1 <= sx0 || sy1 <= sy0 {
            return Ok(());
        }
        let (fx, fy, fw, fh) = (w.dreq_off.0, w.dreq_off.1, w.dreq_size.0, w.dreq_size.1);
        if self.resampling == Resampling::Nearest {
            let (a, b) = (ra.max(r0), rb.min(r1));
            if c0 >= c1 || a >= b {
                return Ok(());
            }
            // The source column of each destination column, stepped as GDAL steps it.
            let incx = fw / ow as f64;
            let mut sxf = 0.5 * incx + fx + NEAREST_EPS;
            let xs: Vec<usize> = (0..ow)
                .map(|_| {
                    let sx = sxf.max(sx0 as f64).min((sx1 - 1) as f64) as usize;
                    sxf += incx;
                    sx
                })
                .collect();
            let written = &xs[c0..c1];
            let cols = written.iter().min().copied().unwrap_or(0)..written.iter().max().map_or(0, |&x| x + 1);
            self.check_reach(cols, self.nearest_row(w, a)..self.nearest_row(w, b - 1) + 1)?;
            crate::par::chunks_mut(lines, dw, |k, line| {
                let r = ra + k;
                if !(r0..r1).contains(&r) {
                    return;
                }
                let sy = self.nearest_row(w, r);
                for (c, &sx) in xs.iter().enumerate().take(c1).skip(c0) {
                    let i = self.at(sx, sy);
                    if is_valid(i) {
                        line[x0 + c] = f(self.values.get(i));
                    }
                }
            });
            return Ok(());
        }
        let retained = retained
            .checked_add(output_bytes)
            .ok_or_else(|| Error::ResourceLimit("a resampling working set is too large to allocate".into()))?;
        let oh = w.out_size.1;
        // A `sum` adds shares of source pixels, which neither the source type's precision nor its
        // range holds: it is passed on as it is, for `f` to store in the output's type.
        let keep = self.working_float || self.resampling == Resampling::Sum;
        let write = |k: usize, values: &[Option<f64>], line: &mut [T]| {
            if !(r0..r1).contains(&(ra + k)) {
                return;
            }
            for c in c0..c1 {
                match values[c] {
                    Some(v) => line[x0 + c] = f(if keep { v } else { convert_value(v, self.src_type) }),
                    None => {
                        if let Some(v) = self.invalid_value {
                            line[x0 + c] = f(v);
                        }
                    }
                }
            }
        };
        if self.resampling == Resampling::Average {
            check_resampling_bytes(self, average_scratch_bytes(ow, rb - ra), retained)?;
            return gdal_average_rows_into(self, w.req_off, (fx, fy, fw, fh), (ow, oh), None, ra..rb, (lines, dw), write);
        }
        let res = resample_window(self, (fx, fy, fw, fh), (ow, oh), ra..rb, retained)?;
        crate::par::chunks_mut(lines, dw, |k, line| write(k, &res[k * ow..(k + 1) * ow], line));
        Ok(())
    }

    /// The window of a whole read of `dw × dh` pixels, and the rows `ra..rb` of its output block
    /// (from `out_off.1`) among the destination rows `rows`; `None` when it draws none of them.
    fn rows_window(&self, dw: usize, dh: usize, rows: &std::ops::Range<usize>) -> Option<(Window, usize, usize)> {
        let w = self.window(dw as f64, dh as f64, dw, dh)?;
        let (ow, oh) = w.out_size;
        if ow == 0 || oh == 0 {
            return None;
        }
        let first = w.out_off.1.max(rows.start);
        let last = (w.out_off.1 + oh).min(rows.end).min(dh);
        if first >= last {
            return None;
        }
        let off = w.out_off.1;
        Some((w, first - off, last - off))
    }

    /// The source row a nearest-neighbour read through `w` samples for its output row `r`, as
    /// GDAL rounds it, among the source rows the read uses.
    fn nearest_row(&self, w: &Window, r: usize) -> usize {
        let [_, sy0, _, sy1] = self.cover();
        let incy = w.dreq_size.1 / w.out_size.1 as f64;
        ((r as f64 + 0.5) * incy + w.dreq_off.1 + NEAREST_EPS).max(sy0 as f64).min((sy1 - 1) as f64) as usize
    }

    /// The height, in destination rows, of the chunks an averaging read of the whole destination of
    /// `dw × dh` is computed in (GDAL's, at most about 1024 × 1024 source pixels): the rows
    /// [`Self::source_rows`] gives for a range of rows are those of the chunks it touches, so a caller
    /// that reads whole chunk rows does not read their other source rows again (adjacent chunk rows
    /// share one row). `None` for another method, a plain copy, or a destination that does not start
    /// at its origin.
    pub fn chunk_rows(&self, dw: usize, dh: usize) -> Option<usize> {
        if self.resampling != Resampling::Average {
            return None;
        }
        let (w, _, _) = self.rows_window(dw, dh, &(0..dh))?;
        if self.copies(&w) || w.out_off != (0, 0) {
            return None;
        }
        let (ow, oh) = w.out_size;
        let ratio = (w.dreq_size.0 / ow as f64, w.dreq_size.1 / oh as f64);
        gdal_chunks(self, w.req_off, ratio, (ow, oh), 0).first().map(|(dst, _)| dst[3])
    }

    /// The source rows a read of the destination rows `rows` of a whole read of `dw × dh`
    /// pixels ([`Self::read_rows`]) uses: `None` when it uses none. Only the read's geometry is
    /// used, not `values`. For GDAL's average, these are the rows of the whole read's chunks
    /// (of about 1024 × 1024 source pixels), whose validity decides how each of their pixels is
    /// averaged.
    pub fn source_rows(&self, dw: usize, dh: usize, rows: std::ops::Range<usize>) -> Option<std::ops::Range<usize>> {
        let (w, ra, rb) = self.rows_window(dw, dh, &rows)?;
        let (ow, oh) = w.out_size;
        let range = if self.copies(&w) {
            let [_, r0, _, r1] = self.copy_span(&w);
            w.req_off.1 + ra.max(r0)..w.req_off.1 + rb.min(r1)
        } else {
            let [_, r0, _, r1] = self.written(&w);
            let [sx0, sy0, sx1, sy1] = self.cover();
            if sx1 <= sx0 || sy1 <= sy0 {
                return None;
            }
            let (fx, fy, fw, fh) = (w.dreq_off.0, w.dreq_off.1, w.dreq_size.0, w.dreq_size.1);
            match self.resampling {
                Resampling::Nearest => {
                    let (a, b) = (ra.max(r0), rb.min(r1));
                    if a >= b {
                        return None;
                    }
                    self.nearest_row(&w, a)..self.nearest_row(&w, b - 1) + 1
                }
                Resampling::Average => gdal_average_rows(self, w.req_off, (fw / ow as f64, fh / oh as f64), (ow, oh), ra..rb),
                _ => resample_rows(self, (fx, fy, fw, fh), (ow, oh), ra..rb),
            }
        };
        (range.start < range.end).then_some(range)
    }

    /// How a read of the whole destination of `dw × dh` pixels copies source pixels, when it
    /// copies them one for one, without resampling: `Ok(None)` when it reads nothing, `Err(())`
    /// when it resamples.
    pub fn plain_copy(&self, dw: usize, dh: usize) -> std::result::Result<Option<PlainCopy>, ()> {
        let Some(w) = self.window(dw as f64, dh as f64, dw, dh) else { return Ok(None) };
        let (ow, oh) = w.out_size;
        if ow == 0 || oh == 0 {
            return Ok(None);
        }
        if !self.copies(&w) {
            return Err(());
        }
        // Source pixels past the source's edges (or, within the rectangles, outside them), and
        // rows past the destination's, are not read.
        let [c0, r0, c1, r1] = self.copy_span(&w);
        let cols = c1 - c0;
        let rows = (r1 - r0).min(dh.saturating_sub(w.out_off.1 + r0));
        if cols == 0 || rows == 0 {
            return Ok(None);
        }
        let (src, dst_y) = ((w.req_off.0 + c0, w.req_off.1 + r0), w.out_off.1 + r0);
        Ok(Some(PlainCopy { src, dst_x: w.out_off.0 + c0, cols, dst_rows: dst_y..dst_y + rows }))
    }

    /// Whether a read through `w` copies source pixels one for one: only a window of the same
    /// scale, which requests as many source pixels as it writes, by `nearest` when each
    /// destination pixel's centre is in the source pixel copied, and by the other methods on
    /// whole offsets only. Within its rectangles, a `sum` copies only into destination pixels
    /// wholly inside `dst_rect`. Another window is resampled at its offset: a `sum` shares each
    /// source pixel by the area inside each destination pixel.
    fn copies(&self, w: &Window) -> bool {
        const EPSILON: f64 = 1e-10;
        let whole = |f: f64, i: usize| (f - i as f64).abs() <= EPSILON;
        let same_scale = whole(w.dreq_size.0, w.out_size.0) && whole(w.dreq_size.1, w.out_size.1);
        let aligned = whole(w.dreq_off.0, w.req_off.0) && whole(w.dreq_off.1, w.req_off.1);
        if w.req_size != w.out_size || !same_scale {
            return false;
        }
        // The source pixel holding the first destination pixel's centre.
        let nearest = |f: f64, i: usize| (f + 0.5 + EPSILON).floor() == i as f64;
        match self.resampling {
            Resampling::Nearest => nearest(w.dreq_off.0, w.req_off.0) && nearest(w.dreq_off.1, w.req_off.1),
            Resampling::Sum => aligned && (!self.within_rects || self.inside(w)),
            _ => aligned,
        }
    }

    /// Whether each destination pixel of `w` is wholly inside `dst_rect`.
    fn inside(&self, w: &Window) -> bool {
        const EPSILON: f64 = 1e-10;
        let [dxo, dyo, dxs, dys] = self.dst_rect;
        let (x0, y0) = (w.out_off.0 as f64, w.out_off.1 as f64);
        let (x1, y1) = (x0 + w.out_size.0 as f64, y0 + w.out_size.1 as f64);
        dxo <= x0 + EPSILON && x1 <= dxo + dxs + EPSILON && dyo <= y0 + EPSILON && y1 <= dyo + dys + EPSILON
    }

    /// The source window a read's areas are clipped to, `[x0, y0, x1, y1]`: within its
    /// rectangles, `src_rect`, otherwise none.
    fn src_bounds(&self) -> [f64; 4] {
        if !self.within_rects {
            return [f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY];
        }
        let [x, y, xs, ys] = self.src_rect;
        [x, y, x + xs, y + ys]
    }

    /// The source pixels a read uses, `[x0, y0, x1, y1]`: within its rectangles, those that meet
    /// `src_rect`, otherwise all.
    fn cover(&self) -> [usize; 4] {
        if !self.within_rects {
            return [0, 0, self.width, self.height];
        }
        const EPSILON: f64 = 1e-10;
        let [x0, y0, x1, y1] = self.src_bounds();
        let span = |lo: f64, hi: f64, n: usize| {
            let a = (lo + EPSILON).floor().clamp(0.0, n as f64) as usize;
            (a, ((hi - EPSILON).ceil().clamp(0.0, n as f64) as usize).max(a))
        };
        let ((x0, x1), (y0, y1)) = (span(x0, x1, self.width), span(y0, y1, self.height));
        [x0, y0, x1, y1]
    }

    /// The destination pixels a read through `w` writes, `[c0, r0, c1, r1]` relative to the
    /// window: within its rectangles, a method sampling a point writes only those whose centres
    /// are inside `dst_rect` (a centre on its left or top edge is inside, on its right or bottom
    /// edge outside).
    fn written(&self, w: &Window) -> [usize; 4] {
        let (ow, oh) = w.out_size;
        if !self.within_rects || self.resampling.is_area_based() {
            return [0, 0, ow, oh];
        }
        const EPSILON: f64 = 1e-10;
        let [dxo, dyo, dxs, dys] = self.dst_rect;
        // The first pixel whose centre is at `edge` or past it.
        let first = |edge: f64, off: usize, n: usize| ((edge - 0.5 - EPSILON).ceil() - off as f64).clamp(0.0, n as f64) as usize;
        let span = |lo: f64, hi: f64, off: usize, n: usize| {
            let a = first(lo, off, n);
            (a, first(hi, off, n).max(a))
        };
        let ((c0, c1), (r0, r1)) = (span(dxo, dxo + dxs, w.out_off.0, ow), span(dyo, dyo + dys, w.out_off.1, oh));
        [c0, r0, c1, r1]
    }

    /// The destination pixels a copy through `w` writes, `[c0, r0, c1, r1]` relative to the
    /// window: those [`Self::written`] gives whose source pixels are among those it uses.
    fn copy_span(&self, w: &Window) -> [usize; 4] {
        let [c0, r0, c1, r1] = self.written(w);
        let [sx0, sy0, sx1, sy1] = self.cover();
        let span = |lo: usize, hi: usize, s0: usize, s1: usize, off: usize| {
            let a = lo.max(s0.saturating_sub(off));
            (a, hi.min(s1.saturating_sub(off)).max(a))
        };
        let ((c0, c1), (r0, r1)) = (span(c0, c1, sx0, sx1, w.req_off.0), span(r0, r1, sy0, sy1, w.req_off.1));
        [c0, r0, c1, r1]
    }

    /// `VRTSimpleSource::GetSrcDstWindow()` for a request covering the whole destination.
    fn window(&self, xsize: f64, ysize: f64, buf_w: usize, buf_h: usize) -> Option<Window> {
        let nearest = self.resampling == Resampling::Nearest;
        src_dst_window(self.src_rect, self.dst_rect, (self.width, self.height), nearest, (0.0, 0.0, xsize, ysize), (buf_w, buf_h))
    }
}

/// `VRTSimpleSource::GetSrcDstWindow()`: the window of a source of `size` (`(width, height)`)
/// placed by `src_rect` and `dst_rect` that a request `(xoff, yoff, xsize, ysize)` of the
/// destination read into a buffer of `buf` pixels covers, and where it goes in the buffer; `None`
/// when it covers none. `nearest`: the request resamples by nearest neighbour.
/// Reference: GDAL 3.13.3.
pub(crate) fn src_dst_window(
    src_rect: [f64; 4],
    dst_rect: [f64; 4],
    size: (usize, usize),
    nearest: bool,
    request: (f64, f64, f64, f64),
    buf: (usize, usize),
) -> Option<Window> {
    let [sxo, syo, sxs, sys] = src_rect;
    let [dxo, dyo, dxs, dys] = dst_rect;
    let (xoff, yoff, xsize, ysize) = request;
    let (buf_w, buf_h) = buf;
    if sxs == 0.0 || sys == 0.0 || dxs == 0.0 || dys == 0.0 {
        return None;
    }
    if xoff >= dxo + dxs || yoff >= dyo + dys || xoff + xsize <= dxo || yoff + ysize <= dyo {
        return None;
    }
    let (mut rxo, mut ryo, mut rxs, mut rys) = (xoff, yoff, xsize, ysize);
    let (mut mod_x, mut mod_y) = (false, false);
    if rxo < dxo {
        rxs = rxs + rxo - dxo;
        rxo = dxo;
        mod_x = true;
    }
    if ryo < dyo {
        rys = rys + ryo - dyo;
        ryo = dyo;
        mod_y = true;
    }
    if rxo + rxs > dxo + dxs {
        rxs = dxo + dxs - rxo;
        mod_x = true;
    }
    if ryo + rys > dyo + dys {
        rys = dyo + dys - ryo;
        mod_y = true;
    }
    let (scx, scy) = (sxs / dxs, sys / dys);
    let mut fxo = (rxo - dxo) * scx + sxo;
    let mut fyo = (ryo - dyo) * scy + syo;
    let mut fxs = rxs * scx;
    let mut fys = rys * scy;
    if !(fxo.is_finite() && fyo.is_finite() && fxs >= 0.0 && fys >= 0.0) {
        return None;
    }
    if fxo < 0.0 {
        fxs += fxo;
        fxo = 0.0;
        mod_x = true;
    }
    if fyo < 0.0 {
        fys += fyo;
        fyo = 0.0;
        mod_y = true;
    }
    if fxo >= size.0 as f64 || fyo >= size.1 as f64 {
        return None;
    }
    const EPSILON: f64 = 1e-10;
    let fractional = [sxo, syo, dxo, dyo].iter().any(|v| (v - v.round()).abs() > EPSILON);
    let (mut ixo, mut iyo) =
        if nearest && fractional { ((fxo + 0.5 + EPSILON) as i64, (fyo + 0.5 + EPSILON) as i64) } else { (fxo as i64, fyo as i64) };
    if fxo - ixo as f64 > 1.0 - 1e-3 {
        ixo += 1;
        fxo = ixo as f64;
    }
    if fyo - iyo as f64 > 1.0 - 1e-3 {
        iyo += 1;
        fyo = iyo as f64;
    }
    let mut ixs = ((fxs + 0.5).floor() as i64).max(1);
    let mut iys = ((fys + 0.5).floor() as i64).max(1);
    let (w, h) = (size.0 as i64, size.1 as i64);
    if ixo.saturating_add(ixs) > w {
        ixs = w - ixo;
        mod_x = true;
    }
    if fxo + fxs > w as f64 {
        fxs = w as f64 - fxo;
        mod_x = true;
    }
    if iyo.saturating_add(iys) > h {
        iys = h - iyo;
        mod_y = true;
    }
    if fyo + fys > h as f64 {
        fys = h as f64 - fyo;
        mod_y = true;
    }
    if ixo >= w || iyo >= h || ixs <= 0 || iys <= 0 {
        return None;
    }
    let (mut oxo, mut oyo, mut oxs, mut oys) = (0i64, 0i64, buf_w as i64, buf_h as i64);
    const EPS: f64 = 1e-3;
    let src_to_dst = |x: f64, y: f64| ((x - sxo) * dxs / sxs + dxo, (y - syo) * dys / sys + dyo);
    let (ulx, uly) = src_to_dst(fxo, fyo);
    let (lrx, lry) = src_to_dst(fxo + fxs, fyo + fys);
    if mod_x {
        let scale = buf_w as f64 / xsize;
        let out_xo = (ulx - xoff) * scale;
        oxo = if out_xo <= 0.0 { 0 } else { (out_xo + EPS) as i64 };
        let delta = (out_xo - oxo as f64) / scale / dxs * sxs;
        fxo -= delta;
        fxs += delta;
        let out_right = (lrx - xoff) * scale;
        if out_right < out_xo {
            return None;
        }
        let right = (out_right - EPS).ceil() as i64;
        oxs = (right - oxo).min(buf_w as i64 - oxo);
        fxs += (right as f64 - out_right) / scale / dxs * sxs;
    }
    if mod_y {
        let scale = buf_h as f64 / ysize;
        let out_yo = (uly - yoff) * scale;
        oyo = if out_yo <= 0.0 { 0 } else { (out_yo + EPS) as i64 };
        let delta = (out_yo - oyo as f64) / scale / dys * sys;
        fyo -= delta;
        fys += delta;
        let out_bottom = (lry - yoff) * scale;
        if out_bottom < out_yo {
            return None;
        }
        let bottom = (out_bottom - EPS).ceil() as i64;
        oys = (bottom - oyo).min(buf_h as i64 - oyo);
        fys += (bottom as f64 - out_bottom) / scale / dys * sys;
    }
    if oxs <= 0 || oys <= 0 {
        return None;
    }
    Some(Window {
        req_off: (ixo as usize, iyo as usize),
        req_size: (ixs as usize, iys as usize),
        dreq_off: (fxo, fyo),
        dreq_size: (fxs, fys),
        out_off: (oxo as usize, oyo as usize),
        out_size: (oxs as usize, oys as usize),
    })
}

/// The epsilon of GDAL's nearest-neighbour source positions.
const NEAREST_EPS: f64 = 1e-10;

/// A read of source pixels one for one ([`SourceRead::plain_copy`]): source pixel
/// `(src.0 + c, src.1 + r)` goes to destination pixel `(dst_x + c, dst_rows.start + r)`, for `c`
/// below `cols`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlainCopy {
    pub src: (usize, usize),
    pub dst_x: usize,
    pub cols: usize,
    pub dst_rows: std::ops::Range<usize>,
}

pub(crate) struct Window {
    /// The integer source window GDAL is given: its offset and size.
    pub(crate) req_off: (usize, usize),
    pub(crate) req_size: (usize, usize),
    /// The floating-point source window: its offset and size.
    pub(crate) dreq_off: (f64, f64),
    pub(crate) dreq_size: (f64, f64),
    /// Where the source's pixels go in the buffer: their offset and size.
    pub(crate) out_off: (usize, usize),
    pub(crate) out_size: (usize, usize),
}

/// The type GDAL resamples a source type in (`GDALGetOvrWorkDataType()`) for the averaging and
/// convolution methods.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkType {
    U8,
    U16,
    F32,
    F64,
}

impl WorkType {
    fn of(dt: DataType) -> Self {
        match dt {
            DataType::U8 => Self::U8,
            DataType::U16 => Self::U16,
            DataType::I8 | DataType::I16 | DataType::F32 => Self::F32,
            _ => Self::F64,
        }
    }

    /// A value in the type, as `static_cast<T>()` makes it.
    fn cast(self, v: f64) -> f64 {
        match self {
            Self::U8 => v as u8 as f64,
            Self::U16 => v as u16 as f64,
            Self::F32 => v as f32 as f64,
            Self::F64 => v,
        }
    }

    /// `GDALGetNoDataReplacementValue()`: what a computed value equal to the nodata value
    /// becomes.
    fn nodata_replacement(self, nodata: f64) -> f64 {
        let (min, max) = match self {
            Self::U8 => (0.0, 255.0),
            Self::U16 => (0.0, 65535.0),
            Self::F32 => (f32::MIN as f64, f32::MAX as f64),
            Self::F64 => (f64::MIN, f64::MAX),
        };
        if nodata > max || nodata < min {
            return 0.0;
        }
        match self {
            Self::U8 | Self::U16 if nodata == max => max - 1.0,
            Self::U8 | Self::U16 => nodata + 1.0,
            Self::F32 => {
                let f = nodata as f32;
                (if nodata == max { f.next_down() } else { f.next_up() }) as f64
            }
            Self::F64 => {
                if nodata == max {
                    nodata.next_down()
                } else {
                    nodata.next_up()
                }
            }
        }
    }
}

/// The chunks `GDALRasterBand::RasterIOResampled()` processes a request in: destination
/// windows `(x, y, width, height)`, each with the source window `(x0, y0, x1, y1)` it reads
/// (with `radius` pixels of margin). Chunks hold at most 1024 × 1024 source pixels; a raster
/// whose block is as wide as the request would be cut in height first, which is not known here,
/// so the larger dimension is cut, as for tiled rasters.
fn gdal_chunks(
    s: &SourceRead,
    req_off: (usize, usize),
    ratio: (f64, f64),
    out: (usize, usize),
    radius: usize,
) -> Vec<([usize; 4], [usize; 4])> {
    let (w, h) = (s.width as f64, s.height as f64);
    let (mut bw, mut bh) = out;
    loop {
        let cx = (3.0 + bw as f64 * ratio.0).min(w) as usize;
        let cy = (3.0 + bh as f64 * ratio.1).min(h) as usize;
        if (bw == 1 && bh == 1) || cx * cy <= 1024 * 1024 {
            break;
        }
        if bw > 1 && (cx > cy || bh == 1) {
            bw /= 2;
        } else {
            bh /= 2;
        }
    }
    let factor = |r: f64| ((0.5 + r) as usize).max(1);
    let (mx, my) = (radius * factor(ratio.0), radius * factor(ratio.1));
    let mut chunks = Vec::new();
    for dy in (0..out.1).step_by(bh) {
        let ny = bh.min(out.1 - dy);
        let y0 = req_off.1 + (dy as f64 * ratio.1) as usize;
        let y1 = (req_off.1 + 1 + ((dy + ny) as f64 * ratio.1).ceil() as usize).min(s.height);
        for dx in (0..out.0).step_by(bw) {
            let nx = bw.min(out.0 - dx);
            let x0 = req_off.0 + (dx as f64 * ratio.0) as usize;
            let x1 = (req_off.0 + 1 + ((dx + nx) as f64 * ratio.0).ceil() as usize).min(s.width);
            chunks
                .push(([dx, dy, nx, ny], [x0.saturating_sub(mx), y0.saturating_sub(my), (x1 + mx).min(s.width), (y1 + my).min(s.height)]));
        }
    }
    chunks
}

/// Refuses a source resampling that allocates `bytes` when they do not fit in memory with what its caller
/// holds (`retained`: the destination, other bands) and the borrowed source and mask buffers.
fn check_resampling_bytes(s: &SourceRead, bytes: Option<usize>, retained: usize) -> Result<()> {
    let bytes = bytes
        .filter(|&n| n <= isize::MAX as usize)
        .and_then(|n| n.checked_add(retained))
        .and_then(|n| n.checked_add(s.values.byte_len()))
        .and_then(|n| n.checked_add(s.valid.map_or(0, |v| v.len())));
    crate::dataset::fallible::check_usable(bytes, || "a source resampling working set is too large to allocate".into())
        .map(|_| ())
        .map_err(Error::ResourceLimit)
}

/// Reserve optional Float64 source-resampling samples (reference: GDAL 3.13.3).
/// They coexist with the destination and borrowed source/mask buffers.
fn resampling_values(s: &SourceRead, width: usize, height: usize, retained: usize) -> Result<Vec<Option<f64>>> {
    let what = "a source resampling working set";
    let n = crate::dataset::fallible::len(&[width, height], what)?;
    if n == 0 {
        return Ok(Vec::new());
    }
    check_resampling_bytes(s, n.checked_mul(std::mem::size_of::<Option<f64>>()), retained)?;
    Ok(crate::dataset::fallible::filled_now(n, None, what)?)
}

/// The source rows [`gdal_average_with_origin`] reads for the output rows `rows`: those of the
/// chunks the rows are in, whose validity decides how all their pixels are averaged.
fn gdal_average_rows(
    s: &SourceRead,
    req_off: (usize, usize),
    ratio: (f64, f64),
    out: (usize, usize),
    rows: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    let (mut y0, mut y1) = (usize::MAX, 0);
    for (dst, src) in gdal_chunks(s, req_off, ratio, out, 0) {
        if dst[1] < rows.end && rows.start < dst[1] + dst[3] {
            y0 = y0.min(src[1]);
            y1 = y1.max(src[3]);
        }
    }
    if y0 >= y1 { 0..0 } else { y0..y1 }
}

/// Averages a source window into `out` pixels with the arithmetic of GDAL's overview code
/// (`GDALResampleChunk_AverageOrRMS_T()`, through `GDALRasterBand::RasterIOResampled()`): per
/// chunk, a weighted sum scaled by the pixel count where the chunk has no nodata pixel (and, at a
/// factor of two, GDAL's sum of quarters in the work type), a sum over the valid pixels otherwise,
/// in the work type of the source's data type; `None` where no pixel is valid. `origin` gives an
/// explicit RasterIO reference frame, preserving virtual-output offsets. Only the output rows
/// `rows` (of `out.1`) are computed, `rows.len()` rows of `out.0` values, each as for the whole
/// output.
pub(crate) fn gdal_average_with_origin(
    s: &SourceRead,
    req_off: (usize, usize),
    win: (f64, f64, f64, f64),
    out: (usize, usize),
    origin: Option<[f64; 8]>,
    rows: std::ops::Range<usize>,
    retained: usize,
) -> Result<Vec<Option<f64>>> {
    let scratch = average_scratch_bytes(out.0, rows.len()).unwrap_or(usize::MAX);
    let mut res = resampling_values(s, out.0, rows.len(), retained.saturating_add(scratch))?;
    gdal_average_rows_into(s, req_off, win, out, origin, rows, (&mut res, out.0), |_, values, line| line.copy_from_slice(values))?;
    Ok(res)
}

/// The source columns averaged for a column of the output, with the weights of the outer two
/// ([`gdal_average_rows_into`]).
struct SrcX {
    x0: i64,
    x1: i64,
    left: f64,
    right: f64,
    full: f64,
    empty: bool,
}

/// The bytes an average of `rows` rows of `width` pixels holds besides its output: the source columns
/// of each pixel of a row, and a row of averages per thread.
fn average_scratch_bytes(width: usize, rows: usize) -> Option<usize> {
    // One row does not start the thread pool.
    let workers = if rows <= 1 { rows } else { rows.min(crate::par::threads()) };
    workers.checked_mul(std::mem::size_of::<Option<f64>>())?.checked_add(std::mem::size_of::<SrcX>())?.checked_mul(width)
}

thread_local! {
    /// This thread's row of averages, reused from row to row ([`gdal_average_rows_into`]).
    static AVERAGES: std::cell::Cell<Vec<Option<f64>>> = const { std::cell::Cell::new(Vec::new()) };
}

/// The longest row of averages a thread keeps for its next row: 1 MiB.
const AVERAGES_KEPT: usize = (1 << 20) / std::mem::size_of::<Option<f64>>();

/// [`gdal_average_with_origin`], each row handed to `write(k, averages, line)` as soon as it is
/// computed, `k` being its place among `rows` and `line` the `k`-th line of `width` values of
/// `lines`: the averages of one row per thread are held, not those of every row.
#[allow(clippy::too_many_arguments)]
fn gdal_average_rows_into<T: Send>(
    s: &SourceRead,
    req_off: (usize, usize),
    win: (f64, f64, f64, f64),
    out: (usize, usize),
    origin: Option<[f64; 8]>,
    rows: std::ops::Range<usize>,
    (lines, width): (&mut [T], usize),
    write: impl Fn(usize, &[Option<f64>], &mut [T]) + Sync + Send,
) -> Result<()> {
    let (fx, fy, fw, fh) = win;
    let (ow, oh) = out;
    if ow == 0 || oh == 0 {
        return Ok(());
    }
    let ratio = (fw / ow as f64, fh / oh as f64);
    // Offsets are relative to the request's integer origin, as in GDAL.
    let o = origin.unwrap_or([
        0.,
        0.,
        -(req_off.0 as f64),
        -(req_off.1 as f64),
        fx - req_off.0 as f64,
        fy - req_off.1 as f64,
        ratio.0,
        ratio.1,
    ]);
    let ratio = (o[6], o[7]);
    let delta = (o[4], o[5]);
    let source_origin = (o[2] as i64, o[3] as i64);
    let wt = WorkType::of(s.src_type);
    let float = matches!(wt, WorkType::F32 | WorkType::F64);
    let nodata = s.valid.and(s.invalid_value);
    let replace = |v: f64| match nodata {
        Some(nd) if v == wt.cast(nd) => wt.nodata_replacement(nd),
        _ => v,
    };
    let val = |x: usize, y: usize| wt.cast(s.values.get(s.at(x, y)));
    let valid = |x: usize, y: usize| s.valid.is_none_or(|m| m[s.at(x, y)]);
    // Within its rectangles, a read averages the part of each destination pixel inside them:
    // footprints are clipped to `src_rect`, request-relative `[x0, y0, x1, y1]`, and only the
    // source pixels that meet it are read.
    let clip = (origin.is_none() && s.within_rects).then(|| {
        let [x0, y0, x1, y1] = s.src_bounds();
        let (ox, oy) = (req_off.0 as f64, req_off.1 as f64);
        [x0 - ox, y0 - oy, x1 - ox, y1 - oy]
    });
    let cover = s.cover();
    /// The source columns of a column of chunks, the same for each of its chunks.
    struct Columns {
        spacing_two: bool,
        xs: Vec<SrcX>,
    }
    /// A chunk of the output, and what its rows are averaged with.
    struct Chunk {
        /// Its destination window.
        dst: [usize; 4],
        masked: bool,
        /// Its source rows, request-relative.
        ry: (i64, i64),
        /// The index of its [`Columns`].
        column: usize,
    }
    // The whole output's chunks that hold rows read, so that each pixel is computed as for the
    // whole output (the chunk's validity decides how it is averaged).
    let mut chunks = gdal_chunks(s, req_off, ratio, out, 0);
    chunks.retain(|(dst, _)| dst[1] < rows.end && dst[1] + dst[3] > rows.start);
    // A chunk's source window within the rectangles read.
    let within = |[x0, y0, x1, y1]: [usize; 4]| {
        if clip.is_none() {
            return [x0, y0, x1, y1];
        }
        let (x0, y0) = (x0.max(cover[0]), y0.max(cover[1]));
        [x0, y0, x1.min(cover[2]).max(x0), y1.min(cover[3]).max(y0)]
    };
    // Chunks come row by row, each row cut at the same columns.
    let across = chunks.iter().take_while(|(dst, _)| dst[1] == chunks[0].0[1]).count();
    let columns = crate::par::map_range(across, |k| {
        let ([dx0, _, nx, _], src) = chunks[k];
        let [cx0, _, cx1, _] = within(src);
        // Request-relative chunk bounds.
        let (rx0, rx1) = (cx0 as i64 + source_origin.0, cx1 as i64 + source_origin.0);
        let mut spacing_two = true;
        let mut last_x1 = -1i64;
        let xs: Vec<SrcX> = (dx0..dx0 + nx)
            .map(|i| {
                let a = delta.0 + (i as f64 + o[0]) * ratio.0;
                let b = delta.0 + (i as f64 + o[0] + 1.) * ratio.0;
                let (a, b, clipped) = match clip {
                    Some(c) if a < c[0] || b > c[2] => (a.max(c[0]), b.min(c[2]), true),
                    _ => (a, b, false),
                };
                // A clipped footprint is not two whole pixels.
                spacing_two &= !clipped;
                let x0 = ((a + 1e-8) as i64).max(rx0);
                let mut x1 = (b - 1e-8).ceil() as i64;
                if x1 == x0 {
                    x1 += 1;
                }
                x1 = x1.min(rx1);
                let left = if x1 == x0 + 1 { 1.0 } else { 1.0 - (a - x0 as f64) };
                let right = 1.0 - (x1 as f64 - b);
                let mut full = left;
                if x0 + 1 < x1 {
                    full += (x1 - x0 - 2) as f64;
                    full += right;
                }
                if x1 - x0 != 2 || (last_x1 >= 0 && last_x1 != x0) {
                    spacing_two = false;
                }
                last_x1 = x1;
                SrcX { x0, x1, left, right, full, empty: clipped && b <= a }
            })
            .collect();
        Columns { spacing_two, xs }
    });
    // The rows output row `j` averages in a chunk of the request-relative rows `ry0..ry1`:
    // its footprint `[a, b)`, whether it is clipped, and its rows `[y0, y1)`; `None` when
    // clipped away.
    let row_span = |j: usize, (ry0, ry1): (i64, i64)| {
        let a = delta.1 + (j as f64 + o[1]) * ratio.1;
        let b = delta.1 + (j as f64 + o[1] + 1.) * ratio.1;
        let (a, b, clipped) = match clip {
            Some(c) if a < c[1] || b > c[3] => (a.max(c[1]), b.min(c[3]), true),
            _ => (a, b, false),
        };
        if clipped && b <= a {
            return None;
        }
        let y0 = ((a + 1e-8) as i64).max(ry0);
        let mut y1 = (b - 1e-8).ceil() as i64;
        if y1 == y0 {
            y1 += 1;
        }
        Some((a, b, clipped, y0, y1.min(ry1)))
    };
    // Absolute source coordinates of request-relative ones: never negative, as each column and
    // row starts at its chunk's or after.
    let ax = |x: i64| (x - source_origin.0) as usize;
    let ay = |y: i64| (y - source_origin.1) as usize;
    // The source pixels read, `[x0, x1) x [y0, y1)`: the chunks' masks, and the columns and rows
    // each output pixel averages.
    let mut reach = [usize::MAX, usize::MAX, 0, 0];
    let mut add = |x0: usize, y0: usize, x1: usize, y1: usize| {
        if x0 < x1 && y0 < y1 {
            reach = [reach[0].min(x0), reach[1].min(y0), reach[2].max(x1), reach[3].max(y1)];
        }
    };
    for (k, &([_, dy0, _, ny], src)) in chunks.iter().enumerate() {
        let [cx0, cy0, cx1, cy1] = within(src);
        if s.valid.is_some() {
            add(cx0, cy0, cx1, cy1);
        }
        // Each row of the chunk reads every column of it: the union of each is its reach.
        let ry = (cy0 as i64 + source_origin.1, cy1 as i64 + source_origin.1);
        let (mut x0, mut x1, mut y0, mut y1) = (usize::MAX, 0, usize::MAX, 0);
        for sx in columns[k % across].xs.iter().filter(|sx| !sx.empty) {
            (x0, x1) = (x0.min(ax(sx.x0)), x1.max(ax(sx.x1.max(sx.x0 + 1))));
        }
        for j in rows.start.max(dy0)..rows.end.min(dy0 + ny) {
            if let Some((_, _, _, a, b)) = row_span(j, ry).filter(|r| r.3 < r.4) {
                (y0, y1) = (y0.min(ay(a)), y1.max(ay(b)));
            }
        }
        add(x0, y0, x1, y1);
    }
    s.check_reach(reach[0]..reach[2], reach[1]..reach[3])?;
    let chunks = crate::par::map_range(chunks.len(), |k| {
        let (dst, src) = chunks[k];
        let [cx0, cy0, cx1, cy1] = within(src);
        // GDAL reads the chunk's mask: all valid, it averages without one; none valid, nodata.
        let mut any_valid = false;
        let mut all_valid = true;
        for y in cy0..cy1 {
            for x in cx0..cx1 {
                let v = valid(x, y);
                any_valid |= v;
                all_valid &= v;
            }
        }
        any_valid.then(|| Chunk {
            dst,
            masked: !all_valid,
            ry: (cy0 as i64 + source_origin.1, cy1 as i64 + source_origin.1),
            column: k % across,
        })
    });
    crate::par::chunks_mut(lines, width, |k, to| {
        let j = rows.start + k;
        let mut averages = AVERAGES.take();
        averages.clear();
        averages.resize(ow, None);
        let line = &mut averages[..];
        for &Chunk { dst: [dx0, dy0, nx, ny], masked, ry: (ry0, ry1), column } in chunks.iter().flatten() {
            if !(dy0..dy0 + ny).contains(&j) {
                continue;
            }
            let &Columns { spacing_two, ref xs } = &columns[column];
            let Some((a, b, clipped, y0, y1)) = row_span(j, (ry0, ry1)) else { continue };
            if spacing_two && !clipped && y1 == y0 + 2 && !masked {
                // A factor of two without nodata.
                let (r0, r1) = (ay(y0), ay(y0 + 1));
                let quad = |c: usize| {
                    let x = ax(xs[c].x0);
                    (val(x, r0), val(x + 1, r0), val(x, r1), val(x + 1, r1))
                };
                // The columns are consecutive pairs (`spacing_two`): two rows of `2 * nx` samples, summed
                // as integers (the sums are whole numbers below 2^18, as exact in `f64` as here).
                macro_rules! halves {
                    ($v:expr) => {{
                        let (i0, i1) = (s.at(ax(xs[0].x0), r0), s.at(ax(xs[0].x0), r1));
                        match ($v.get(i0..i0 + 2 * nx), $v.get(i1..i1 + 2 * nx)) {
                            (Some(a), Some(b)) => {
                                let out = &mut line[dx0..dx0 + nx];
                                for ((o, a), b) in out.iter_mut().zip(a.chunks_exact(2)).zip(b.chunks_exact(2)) {
                                    *o = Some(((u32::from(a[0]) + u32::from(a[1]) + u32::from(b[0]) + u32::from(b[1]) + 2) >> 2) as f64);
                                }
                                true
                            }
                            _ => false,
                        }
                    }};
                }
                let typed = match (wt, s.values) {
                    (WorkType::U16, super::BandView::U16(v)) => halves!(v),
                    (WorkType::U8, super::BandView::U8(v)) => halves!(v),
                    _ => false,
                };
                match wt {
                    _ if typed => {}
                    WorkType::U8 | WorkType::U16 => {
                        for c in 0..nx {
                            let (p, q, r, t) = quad(c);
                            line[dx0 + c] = Some(((p + q + r + t + 2.0) / 4.0).floor());
                        }
                    }
                    WorkType::F32 => {
                        let q = |v: f64| 0.25f32 * v as f32;
                        let mut c = 0;
                        // SSE2, four pixels at a time: (a + c) + (b + d) of the quarters.
                        while nx >= 4 && c < nx - 3 {
                            for k in c..c + 4 {
                                let (p0, p1, p2, p3) = quad(k);
                                line[dx0 + k] = Some(((q(p0) + q(p2)) + (q(p1) + q(p3))) as f64);
                            }
                            c += 4;
                        }
                        for k in c..nx {
                            let (p0, p1, p2, p3) = quad(k);
                            line[dx0 + k] = Some((q(p0) + q(p1) + q(p2) + q(p3)) as f64);
                        }
                    }
                    WorkType::F64 => {
                        let mut c = 0;
                        while nx >= 2 && c < nx - 1 {
                            for k in c..c + 2 {
                                let (p0, p1, p2, p3) = quad(k);
                                line[dx0 + k] = Some((0.25 * p0 + 0.25 * p2) + (0.25 * p1 + 0.25 * p3));
                            }
                            c += 2;
                        }
                        for k in c..nx {
                            let (p0, p1, p2, p3) = quad(k);
                            line[dx0 + k] = Some(0.25 * p0 + 0.25 * p1 + 0.25 * p2 + 0.25 * p3);
                        }
                    }
                }
                continue;
            }
            let bottom = if y0 + 1 == y1 { 1.0 } else { 1.0 - (a - y0 as f64) };
            let top = 1.0 - (y1 as f64 - b);
            let mut full_col = bottom;
            if y0 + 1 < y1 {
                full_col += (y1 - y0 - 2) as f64;
                full_col += top;
            }
            for (c, sx) in xs.iter().enumerate().filter(|(_, sx)| !sx.empty) {
                let (mut total, mut total_weight, mut mul) = (0.0, 0.0, 1.0);
                if !masked {
                    let mut inv = 1.0;
                    if float {
                        mul = ((y1 - y0) * (sx.x1 - sx.x0)) as f64;
                        inv = 1.0 / mul;
                    }
                    let mut counter = y1 - y0 - 1;
                    let mut wy = bottom;
                    let mut y = y0;
                    loop {
                        let row = ay(y);
                        let mut t = val(ax(sx.x0), row) * inv * sx.left;
                        if sx.x0 + 1 < sx.x1 {
                            for x in sx.x0 + 1..sx.x1 - 1 {
                                t += val(ax(x), row) * inv;
                            }
                            t += val(ax(sx.x1 - 1), row) * inv * sx.right;
                        }
                        total += t * wy;
                        counter -= 1;
                        if counter < 0 {
                            break;
                        }
                        y += 1;
                        wy = if counter == 0 { top } else { 1.0 };
                    }
                    total_weight = sx.full * full_col;
                } else {
                    let mut count = 0usize;
                    for y in y0..y1 {
                        let row = ay(y);
                        let (mut t, mut tw) = (0.0, 0.0);
                        if valid(ax(sx.x0), row) {
                            count += 1;
                            tw = sx.left;
                            t = val(ax(sx.x0), row) * sx.left;
                        }
                        if sx.x0 < sx.x1 - 1 {
                            for x in sx.x0 + 1..sx.x1 - 1 {
                                if valid(ax(x), row) {
                                    count += 1;
                                    tw += 1.0;
                                    t += val(ax(x), row);
                                }
                            }
                            if valid(ax(sx.x1 - 1), row) {
                                count += 1;
                                tw += sx.right;
                                t += val(ax(sx.x1 - 1), row) * sx.right;
                            }
                        }
                        let wy = if y == y0 {
                            bottom
                        } else if y + 1 == y1 {
                            top
                        } else {
                            1.0
                        };
                        total += t * wy;
                        total_weight += tw * wy;
                    }
                    if count == 0 {
                        continue;
                    }
                }
                let v = match wt {
                    WorkType::U8 | WorkType::U16 => wt.cast(total / total_weight + 0.5),
                    _ => wt.cast(mul * (total / total_weight)),
                };
                line[dx0 + c] = Some(replace(v));
            }
        }
        write(k, &averages, to);
        if averages.capacity() <= AVERAGES_KEPT {
            AVERAGES.set(averages);
        }
    });
    Ok(())
}

/// Peak area/convolution scratch, including concurrent rows and vector growth.
/// Reference: GDAL 3.13.3 area kernels; storage follows this implementation's value/weight pairs.
fn resampling_scratch_bytes(s: &SourceRead, ratio: (f64, f64), out: (usize, usize)) -> Option<usize> {
    if out.0 == 0 || out.1 == 0 {
        return Some(0);
    }
    if !s.resampling.is_area_based() {
        let radius = s.resampling.radius().max(1) as f64;
        let taps = |ratio: f64, limit: usize| ((2.0 * radius * ratio.max(1.0)).ceil() as usize).saturating_add(2).min(limit);
        let columns = taps(ratio.0, s.width);
        let rows = taps(ratio.1, s.height);
        // Horizontal taps are kept for every output column; each concurrent row holds
        // vertical weights and a row of Option<f64> intermediate values.
        let horizontal =
            columns.checked_mul(std::mem::size_of::<f64>())?.checked_add(std::mem::size_of::<(usize, Vec<f64>)>())?.checked_mul(out.0)?;
        let per_row = rows.checked_mul(std::mem::size_of::<f64>() + std::mem::size_of::<Option<f64>>())?;
        let workers = out.1.min(crate::par::threads());
        return per_row.checked_mul(workers)?.checked_add(horizontal).filter(|&n| n <= isize::MAX as usize);
    }
    let columns = (ratio.0.ceil() as usize).saturating_add(1).min(s.width);
    let rows = (ratio.1.ceil() as usize).saturating_add(1).min(s.height);
    let samples = columns.checked_mul(rows)?;
    if samples == 0 {
        return Some(0);
    }
    let capacity = samples.max(4).checked_next_power_of_two()?;
    let values = capacity.checked_mul(std::mem::size_of::<(f64, f64)>())?;
    // A growing vector can retain its old half-capacity while requesting the new buffer.
    let growing_values = values.checked_add(values / 2)?;
    let extra = match s.resampling {
        Resampling::Mode => {
            let distinct = match s.values {
                super::BandView::U8(_) | super::BandView::I8(_) => samples.min(256),
                super::BandView::U16(_) | super::BandView::I16(_) => samples.min(65536),
                _ => samples,
            };
            let counts = distinct.max(4).checked_next_power_of_two()?.checked_mul(std::mem::size_of::<(f64, f32)>())?;
            counts.checked_add(counts / 2)?
        }
        // Stable sorting may allocate auxiliary storage for the contributing pairs.
        Resampling::Med | Resampling::Q1 | Resampling::Q3 => samples.checked_mul(std::mem::size_of::<(f64, f64)>())?,
        _ => 0,
    };
    let per_row = growing_values.max(values.checked_add(extra)?);
    let workers = if out.1 == 1 { 1 } else { out.1.min(crate::par::threads()) };
    per_row.checked_mul(workers).filter(|&bytes| bytes <= isize::MAX as usize)
}

/// The part `[a, b)` of output pixel `i`'s footprint `off + i * ratio .. + ratio` along an axis
/// that an area method reads: within its rectangles, the part inside `bounds` (of `src_rect`).
fn area_footprint(i: usize, off: f64, ratio: f64, (lo, hi): (f64, f64)) -> (f64, f64) {
    let a = off + i as f64 * ratio;
    (a.max(lo), (a + ratio).min(hi))
}

/// The source pixels `[start, stop)` along an axis of `n` an area method reads for the
/// footprint `[a, b)`.
fn area_pixels(a: f64, b: f64, n: usize) -> (usize, usize) {
    let start = (a + 1e-8).floor().max(0.0) as usize;
    let stop = ((b - 1e-8).ceil() as usize).min(n).max(start + 1).min(n);
    (start, stop)
}

/// A kernel's taps for output pixel `dst` along an axis, on the source pixels `[lo, hi)`: the
/// first and past-the-last source pixels, and the kernel's scale and centre.
fn kernel_taps(method: Resampling, dst: usize, ratio: f64, off: f64, lo: usize, hi: usize) -> (usize, usize, f64, f64) {
    let radius = method.radius().max(1) as f64;
    let center = (dst as f64 + 0.5) * ratio + off;
    let scale = if 1.0 / ratio >= 1.0 { 1.0 } else { 1.0 / ratio };
    let r = radius / scale;
    let start = ((center - r + 0.5).floor() as i64).max(lo as i64) as usize;
    let stop = ((center + r + 0.5) as i64).min(hi as i64).max(start as i64) as usize;
    (start, stop, scale, center)
}

/// The source rows [`resample_window`] reads for the output rows `rows` (of `out.1`).
fn resample_rows(s: &SourceRead, win: (f64, f64, f64, f64), out: (usize, usize), rows: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let [_, by0, _, by1] = s.src_bounds();
    let [_, sy0, _, sy1] = s.cover();
    resample_span(s, (win.1, win.3 / out.1 as f64), rows, (by0, by1), (sy0, sy1), s.height)
}

/// The source pixels along an axis of `n` that [`resample_window`] reads for the output pixels
/// `dst` along it, of footprints `off + i * ratio .. + ratio`: an area method's footprints within
/// `bounds`, or a kernel's taps on the source pixels `cover` the read uses.
fn resample_span(
    s: &SourceRead,
    (off, ratio): (f64, f64),
    dst: std::ops::Range<usize>,
    bounds: (f64, f64),
    (lo, hi): (usize, usize),
    n: usize,
) -> std::ops::Range<usize> {
    let (mut first, mut last) = (usize::MAX, 0);
    for i in dst {
        let (a, b) = if s.resampling.is_area_based() {
            let (a, b) = area_footprint(i, off, ratio, bounds);
            if s.within_rects && b <= a {
                continue;
            }
            area_pixels(a, b, n)
        } else {
            let (start, stop, _, _) = kernel_taps(s.resampling, i, ratio, off, lo, hi);
            (start, stop)
        };
        if a < b {
            first = first.min(a);
            last = last.max(b);
        }
    }
    if first >= last { 0..0 } else { first..last }
}

/// Resamples a floating-point source window to `out` pixels as GDAL's overview code does
/// (`GDALRasterIOResampled()`): separable convolution kernels stretched when downsampling,
/// coverage-weighted averages, or the most frequent value. A `sum` adds each valid source pixel
/// times the share of its area inside the destination pixel. Only the output rows `rows` (of
/// `out.1`) are computed, `rows.len()` rows of `out.0` values, each as for the whole output.
fn resample_window(
    s: &SourceRead,
    win: (f64, f64, f64, f64),
    out: (usize, usize),
    rows: std::ops::Range<usize>,
    retained: usize,
) -> Result<Vec<Option<f64>>> {
    let (fx, fy, fw, fh) = win;
    let (ow, oh) = out;
    let (rx, ry) = (fw / ow as f64, fh / oh as f64);
    let is_valid = |i: usize| s.valid.is_none_or(|m| m[i]);
    let scratch = resampling_scratch_bytes(s, (rx, ry), (ow, rows.len()))
        .and_then(|scratch| retained.checked_add(scratch))
        .ok_or_else(|| Error::ResourceLimit("resampling scratch is too large to allocate".into()))?;
    let mut res = resampling_values(s, ow, rows.len(), scratch)?;
    if ow == 0 || oh == 0 {
        return Ok(res);
    }
    let [bx0, by0, bx1, by1] = s.src_bounds();
    let [sx0, sy0, sx1, sy1] = s.cover();
    s.check_reach(
        resample_span(s, (fx, rx), 0..ow, (bx0, bx1), (sx0, sx1), s.width),
        resample_span(s, (fy, ry), rows.clone(), (by0, by1), (sy0, sy1), s.height),
    )?;
    match s.resampling {
        Resampling::Average
        | Resampling::Rms
        | Resampling::Mode
        | Resampling::Min
        | Resampling::Max
        | Resampling::Med
        | Resampling::Q1
        | Resampling::Q3
        | Resampling::Sum => {
            // Within its rectangles, a destination pixel takes the part of its area inside them.
            crate::par::chunks_mut(&mut res, ow, |k, line| {
                let mut vals: Vec<(f64, f64)> = Vec::new();
                let (y0, y1) = area_footprint(rows.start + k, fy, ry, (by0, by1));
                for (c, cell) in line.iter_mut().enumerate() {
                    let (x0, x1) = area_footprint(c, fx, rx, (bx0, bx1));
                    if s.within_rects && (x1 <= x0 || y1 <= y0) {
                        continue;
                    }
                    vals.clear();
                    let (iy0, iy1) = area_pixels(y0, y1, s.height);
                    let (ix0, ix1) = area_pixels(x0, x1, s.width);
                    for y in iy0..iy1 {
                        let wy = (y1.min(y as f64 + 1.0) - y0.max(y as f64)).max(0.0);
                        for x in ix0..ix1 {
                            let i = s.at(x, y);
                            if !is_valid(i) {
                                continue;
                            }
                            let wx = (x1.min(x as f64 + 1.0) - x0.max(x as f64)).max(0.0);
                            let weight =
                                if matches!(s.resampling, Resampling::Average | Resampling::Rms | Resampling::Sum) { wx * wy } else { 1.0 };
                            if weight > 0.0 {
                                vals.push((s.values.get(i), weight));
                            }
                        }
                    }
                    *cell = super::warp::area_value(s.resampling, &mut vals, true);
                }
            });
        }
        method => {
            // A kernel's taps on the source pixels the read uses, `[lo, hi)`.
            let taps = |dst: usize, ratio: f64, off: f64, lo: usize, hi: usize| -> (usize, Vec<f64>) {
                let (start, stop, scale, center) = kernel_taps(method, dst, ratio, off, lo, hi);
                let w = (start..stop).map(|p| method.weight(scale * (p as f64 - center + 0.5))).collect();
                (start, w)
            };
            let xt: Vec<(usize, Vec<f64>)> = (0..ow).map(|c| taps(c, rx, fx, sx0, sx1)).collect();
            let negative_weights = matches!(method, Resampling::Cubic | Resampling::Lanczos);
            // GDAL's work type is `float` for these types (`GDALGetOvrWorkDataType`), `double` else:
            // the result is rounded to float for them. The sums themselves stay in f64.
            let single = matches!(s.src_type, DataType::U8 | DataType::U16 | DataType::I8 | DataType::I16 | DataType::F32);
            let work = |v: f64| if single { v as f32 as f64 } else { v };
            crate::par::chunks_mut(&mut res, ow, |k, line| {
                let (y0, wys) = taps(rows.start + k, ry, fy, sy0, sy1);
                // GDAL's `GDALResampleChunk_ConvolutionT` filters rows first: each row is the
                // average of its valid pixels by their horizontal weights, or invalid when it has
                // none (or too few consecutive ones for a kernel with negative weights). The
                // column of rows is then the average of its valid rows by their vertical weights,
                // invalid by the same rules. With nodata, a pass keeps a total weight above 0.0,
                // with no epsilon, as GDAL 3.13.3 does (`dfWeightSum > 0.0` in both passes of
                // `GDALResampleChunk_ConvolutionT`, gcore/overview.cpp).
                let mut rows: Vec<Option<f64>> = Vec::with_capacity(wys.len());
                for c in 0..ow {
                    let (x0, wxs) = &xt[c];
                    rows.clear();
                    for j in 0..wys.len() {
                        // The index of the row's first tap (none for a row without taps).
                        let row = if wxs.is_empty() { 0 } else { s.at(*x0, y0 + j) };
                        let (mut acc, mut wsum) = (0.0, 0.0);
                        // An infinite nodata value (weight 0) makes the row NaN, as GDAL adds
                        // `value * weight * mask` for every pixel.
                        let mut infinite = false;
                        let (mut run, mut longest) = (0, 0);
                        for (i, wx) in wxs.iter().enumerate() {
                            let idx = row + i;
                            if is_valid(idx) {
                                acc += s.values.get(idx) * wx;
                                wsum += wx;
                                run += 1;
                                longest = longest.max(run);
                            } else {
                                infinite |= s.values.get(idx).is_infinite();
                                run = 0;
                            }
                        }
                        let skipped = negative_weights && longest < wxs.len() / 2;
                        rows.push(if skipped || (s.valid.is_some() && wsum <= 0.0) {
                            None
                        } else if infinite {
                            Some(f64::NAN)
                        } else if wsum != 0.0 {
                            Some(acc / wsum)
                        } else {
                            Some(acc)
                        });
                    }
                    let (mut acc, mut wsum) = (0.0, 0.0);
                    let (mut run, mut longest) = (0, 0);
                    for (h, wy) in rows.iter().zip(&wys) {
                        if let Some(h) = h {
                            acc += h * wy;
                            wsum += wy;
                            run += 1;
                            longest = longest.max(run);
                        } else {
                            run = 0;
                        }
                    }
                    if s.valid.is_some() {
                        if !(negative_weights && longest < wys.len() / 2) && wsum > 0.0 {
                            line[c] = Some(work(acc / wsum));
                        }
                    } else if wsum != 0.0 {
                        line[c] = Some(work(acc / wsum));
                    }
                }
            });
        }
    }
    Ok(res)
}

// ─── A small XML reader ─────────────────────────────────────────────────────────────────────────

/// Refuse undeclared capabilities before inspecting source headers or pixels.
pub(crate) fn validate_supplied_sources(root: &xml::Element, sources: &std::collections::HashMap<String, crate::LazyRaster>) -> Result<()> {
    if matches!(root.name.as_str(), "SourceFilename" | "SourceDataset" | "DEMPath") {
        let name = if root.name == "DEMPath" { root.text.trim() } else { root.text.as_str() };
        if !sources.contains_key(name) {
            return Err(missing_supplied_source(name));
        }
    }
    for child in &root.children {
        validate_supplied_sources(child, sources)?;
    }
    Ok(())
}

pub(crate) fn missing_supplied_source(name: &str) -> Error {
    Error::InvalidArgument(format!("VRT source must be supplied in the source map: {}", crate::vsi::redact_diagnostic_location(name)))
}

pub(crate) mod xml {
    use crate::{Error, Result};

    /// An element: name, attributes, text and children.
    #[derive(Debug, Default, Clone)]
    pub struct Element {
        pub name: String,
        pub attrs: Vec<(String, String)>,
        pub text: String,
        pub children: Vec<Element>,
    }

    impl Element {
        pub fn to_xml(&self) -> String {
            let attrs = self.attrs.iter().map(|(k, v)| format!(" {k}=\"{}\"", escape(v))).collect::<String>();
            let children = self.children.iter().map(Self::to_xml).collect::<String>();
            let text = if matches!(self.name.as_str(), "SourceFilename" | "SourceDataset" | "Description") {
                escape_filename(&self.text)
            } else {
                escape(&self.text)
            };
            format!("<{}{attrs}>{text}{children}</{}>", self.name, self.name)
        }

        pub fn attr(&self, name: &str) -> Option<&str> {
            self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
        }

        pub fn child(&self, name: &str) -> Option<&Element> {
            self.children.iter().find(|c| c.name == name)
        }
    }

    pub fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    /// Preserve leading filename whitespace through CPL MiniXML's literal-space skipping.
    pub fn escape_filename(s: &str) -> String {
        let prefix = s.len() - s.trim_start_matches([' ', '\t', '\r', '\n']).len();
        let mut text = String::new();
        for byte in s[..prefix].bytes() {
            text.push_str(&format!("&#{byte};"));
        }
        text.push_str(&escape(&s[prefix..]));
        text
    }

    fn unescape(s: &str) -> String {
        if !s.contains('&') {
            return s.to_string();
        }
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(i) = rest.find('&') {
            out.push_str(&rest[..i]);
            let after = &rest[i..];
            let end = after.find(';').unwrap_or(0);
            let ent = &after[1..end.max(1)];
            let ch = match ent {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
                e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            match ch {
                Some(c) if end > 0 => {
                    out.push(c);
                    rest = &after[end + 1..];
                }
                _ => {
                    out.push('&');
                    rest = &after[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// Parses a document and returns its root element.
    pub fn parse(text: &str) -> Result<Element> {
        let err = |m: &str| Error::InvalidData(format!("VRT XML: {m}"));
        let b = text.as_bytes();
        let mut i = 0;
        let mut stack: Vec<Element> = vec![Element::default()];
        let mut cdata_end = usize::MAX;
        while i < b.len() {
            if b[i] != b'<' {
                let end = text[i..].find('<').map_or(b.len(), |k| i + k);
                if let Some(top) = stack.last_mut() {
                    let mut value = &text[i..end];
                    if matches!(top.name.as_str(), "SourceFilename" | "SourceDataset") {
                        if i == cdata_end {
                            if !value.trim().is_empty() {
                                return Err(err("mixed XML source filename content"));
                            }
                            value = "";
                        } else if top.text.is_empty() {
                            value = value.trim_start_matches([' ', '\t', '\r', '\n']);
                        }
                    } else if top.name == "Description" && top.text.is_empty() {
                        value = value.trim_start_matches([' ', '\t', '\r', '\n']);
                    }
                    top.text.push_str(&unescape(value));
                }
                i = end;
                continue;
            }
            if text[i..].starts_with("<![CDATA[") {
                let end = text[i + 9..].find("]]>").map(|k| i + 9 + k).ok_or_else(|| err("unterminated CDATA"))?;
                if let Some(top) = stack.last_mut() {
                    if matches!(top.name.as_str(), "SourceFilename" | "SourceDataset") && !top.text.is_empty() {
                        return Err(err("mixed XML source filename content"));
                    }
                    top.text.push_str(&text[i + 9..end]);
                }
                i = end + 3;
                cdata_end = i;
            } else if text[i..].starts_with("<!--") {
                if stack.last().is_some_and(|top| matches!(top.name.as_str(), "SourceFilename" | "SourceDataset")) {
                    return Err(err("invalid XML source filename content"));
                }
                i = text[i..].find("-->").map(|k| i + k + 3).ok_or_else(|| err("unterminated comment"))?;
            } else if text[i..].starts_with("<?") || text[i..].starts_with("<!") {
                i = text[i..].find('>').map(|k| i + k + 1).ok_or_else(|| err("unterminated declaration"))?;
            } else if text[i..].starts_with("</") {
                let end = text[i..].find('>').map(|k| i + k).ok_or_else(|| err("unterminated end tag"))?;
                let name = text[i + 2..end].trim();
                let el = stack.pop().ok_or_else(|| err("unbalanced tags"))?;
                if el.name != name {
                    return Err(err(&format!("</{name}> closes <{}>", el.name)));
                }
                stack.last_mut().ok_or_else(|| err("unbalanced tags"))?.children.push(el);
                i = end + 1;
            } else {
                // Find the end of the tag, skipping quoted attribute values.
                let mut j = i + 1;
                let mut quote = None;
                while j < b.len() {
                    match (quote, b[j]) {
                        (None, b'"' | b'\'') => quote = Some(b[j]),
                        (Some(q), c) if c == q => quote = None,
                        (None, b'>') => break,
                        _ => {}
                    }
                    j += 1;
                }
                if j >= b.len() {
                    return Err(err("unterminated tag"));
                }
                let self_closing = b[j - 1] == b'/';
                let inner = &text[i + 1..if self_closing { j - 1 } else { j }];
                let name_end = inner.find(|c: char| c.is_whitespace()).unwrap_or(inner.len());
                let mut el = Element { name: inner[..name_end].to_string(), ..Default::default() };
                let mut rest = inner[name_end..].trim_start();
                while !rest.is_empty() {
                    let eq = rest.find('=').ok_or_else(|| err("attribute without value"))?;
                    let key = rest[..eq].trim().to_string();
                    let after = rest[eq + 1..].trim_start();
                    let q = after.chars().next().ok_or_else(|| err("attribute without value"))?;
                    if q != '"' && q != '\'' {
                        return Err(err("unquoted attribute"));
                    }
                    let close = after[1..].find(q).ok_or_else(|| err("unterminated attribute"))?;
                    el.attrs.push((key, unescape(&after[1..1 + close])));
                    rest = after[close + 2..].trim_start();
                }
                if self_closing {
                    stack.last_mut().ok_or_else(|| err("unbalanced tags"))?.children.push(el);
                } else {
                    stack.push(el);
                }
                i = j + 1;
            }
        }
        if stack.len() != 1 {
            return Err(err("unclosed elements"));
        }
        stack.pop().and_then(|mut d| d.children.pop()).ok_or_else(|| err("empty document"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_writes_xml() {
        let text = r#"<?xml version="1.0"?>
<!-- a comment -->
<VRTDataset rasterXSize="20" rasterYSize="10">
  <SRS dataAxisToSRSAxisMapping="1,2">EPSG:32610</SRS>
  <GeoTransform>  5.0e5,  3.0e1,  0.0,  4.0e6,  0.0, -3.0e1</GeoTransform>
  <VRTRasterBand dataType="Int16" band="1">
    <NoDataValue>-32768</NoDataValue>
    <ColorInterp>Gray</ColorInterp>
    <ComplexSource>
      <SourceFilename relativeToVRT="1">a &amp; b.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="10" ySize="10" />
      <DstRect xOff="10" yOff="0" xSize="10" ySize="10" />
      <NODATA>0</NODATA>
    </ComplexSource>
  </VRTRasterBand>
</VRTDataset>"#;
        let v = VrtDataset::from_xml(text).unwrap();
        assert_eq!((v.width, v.height), (20, 10));
        assert_eq!(v.geo_transform.unwrap()[5], -30.0);
        assert_eq!(v.srs.as_ref().unwrap().epsg, Some(32610));
        let s = &v.bands[0].sources[0];
        assert_eq!(s.filename, "a & b.tif");
        assert!(s.relative_to_vrt && s.complex);
        assert_eq!(s.dst_rect, [10.0, 0.0, 10.0, 10.0]);
        assert_eq!(s.nodata, Some(0.0));
        assert_eq!(v.bands[0].data_type, DataType::I16);
        let again = VrtDataset::from_xml(&v.to_xml()).unwrap();
        assert_eq!(again.bands, v.bands);
        assert_eq!(again.geo_transform, v.geo_transform);
    }

    /// A read from a part of the source gives the read of the whole source, or refuses the part
    /// when it lacks a pixel the read uses: never another pixel. Each read path (a copy, nearest,
    /// kernels, area methods, GDAL's average), within the rectangles and not, with and without a
    /// mask, at three scales, each side of the part cut one pixel at a time. Reads by strips of
    /// rows whose parts hold only [`SourceRead::source_rows`], as callers load them, are not
    /// refused.
    #[test]
    fn a_read_refuses_a_part_too_short_instead_of_reading_another_pixel() {
        use crate::ops::BandView;
        let (w, h) = (30usize, 24usize);
        // Distinct values, so that any other pixel read changes the result.
        let values: Vec<f64> = (0..w * h).map(|i| i as f64 * 1.37 + 0.5).collect();
        let mask: Vec<bool> = (0..w * h).map(|i| i % 11 != 3).collect();
        let part = |[c0, r0, c1, r1]: [usize; 4]| {
            let v: Vec<f64> = (r0..r1).flat_map(|y| values[y * w + c0..y * w + c1].iter().copied()).collect();
            let m: Vec<bool> = (r0..r1).flat_map(|y| mask[y * w + c0..y * w + c1].iter().copied()).collect();
            (v, m)
        };
        // (source window, destination window, destination size): a copy, down by 2, down by
        // about 1.7 at fractional offsets, and up by about 2.
        let scales = [
            ([6.0, 5.0, 12.0, 10.0], [0.0, 0.0, 12.0, 10.0], (12, 10)),
            ([6.0, 5.0, 12.0, 10.0], [0.0, 0.0, 6.0, 5.0], (6, 5)),
            ([6.3, 5.2, 11.9, 10.2], [0.0, 0.0, 7.0, 6.0], (7, 6)),
            ([6.0, 5.0, 6.0, 5.0], [0.0, 0.0, 13.0, 11.0], (13, 11)),
        ];
        let methods = [
            Resampling::Nearest,
            Resampling::Bilinear,
            Resampling::Cubic,
            Resampling::Lanczos,
            Resampling::Average,
            Resampling::Mode,
            Resampling::Min,
            Resampling::Sum,
        ];
        for (src_rect, dst_rect, (dw, dh)) in scales {
            for resampling in methods {
                for within_rects in [true, false] {
                    for masked in [false, true] {
                        let case = format!("{resampling:?} {src_rect:?} within {within_rects} masked {masked}");
                        let read_part = |[c0, r0, c1, r1]: [usize; 4], rows: std::ops::Range<usize>| {
                            let (v, m) = part([c0, r0, c1, r1]);
                            let read = SourceRead {
                                values: BandView::F64(&v),
                                valid: masked.then_some(&m[..]),
                                width: w,
                                height: h,
                                row0: r0,
                                col0: c0,
                                stride: c1 - c0,
                                src_type: DataType::F64,
                                src_rect,
                                dst_rect,
                                resampling,
                                working_float: false,
                                invalid_value: Some(-9.0),
                                within_rects,
                            };
                            let mut out = vec![-1.0; dw * rows.len()];
                            read.read_rows(dw, dh, rows, &mut out, |v| v).map(|()| out)
                        };
                        let whole = read_part([0, 0, w, h], 0..dh).unwrap_or_else(|e| panic!("{case}: {e}"));
                        // Each side is cut until none of the source window is left, as every
                        // window starts at (6, 5) or after and ends by (19, 16): the last cut
                        // must be refused.
                        let sides = [(20, [1, 0, 0, 0]), (17, [0, 1, 0, 0]), (24, [0, 0, 1, 0]), (19, [0, 0, 0, 1])];
                        for (last, [l, t, r, b]) in sides {
                            for cut in 0..=last {
                                let p = [l * cut, t * cut, w - r * cut, h - b * cut];
                                match read_part(p, 0..dh) {
                                    Ok(out) => assert_eq!(out, whole, "{case}: part {p:?}"),
                                    Err(Error::InvalidData(_)) => {}
                                    Err(e) => panic!("{case}: part {p:?}: {e}"),
                                }
                            }
                            let p = [l * last, t * last, w - r * last, h - b * last];
                            assert!(read_part(p, 0..dh).is_err(), "{case}: a part {p:?} without the pixels the read uses is read");
                        }
                        // By strips, each from the rows it uses only.
                        let probe = SourceRead {
                            values: BandView::F64(&values),
                            valid: masked.then_some(&mask[..]),
                            width: w,
                            height: h,
                            row0: 0,
                            col0: 0,
                            stride: w,
                            src_type: DataType::F64,
                            src_rect,
                            dst_rect,
                            resampling,
                            working_float: false,
                            invalid_value: Some(-9.0),
                            within_rects,
                        };
                        let mut strips = Vec::new();
                        for rows in [0..dh / 3, dh / 3..dh / 2, dh / 2..dh] {
                            match probe.source_rows(dw, dh, rows.clone()) {
                                Some(used) => {
                                    strips.extend(read_part([0, used.start, w, used.end], rows).unwrap_or_else(|e| panic!("{case}: {e}")))
                                }
                                None => strips.extend(vec![-1.0; dw * rows.len()]),
                            }
                        }
                        assert_eq!(strips, whole, "{case}: by strips");
                    }
                }
            }
        }
    }

    #[test]
    fn reads_windows() {
        // A 4×4 source placed at (2, 1) in a 8×6 destination.
        let values: Vec<f64> = (0..16).map(f64::from).collect();
        let r = SourceRead {
            values: crate::ops::BandView::F64(&values),
            valid: None,
            width: 4,
            height: 4,
            row0: 0,
            col0: 0,
            stride: 4,
            src_type: DataType::F32,
            src_rect: [0.0, 0.0, 4.0, 4.0],
            dst_rect: [2.0, 1.0, 4.0, 4.0],
            resampling: Resampling::Nearest,
            working_float: false,
            invalid_value: None,
            within_rects: true,
        };
        let mut out = vec![-1.0; 48];
        r.read(8, 6, &mut out, |v| v).unwrap();
        assert_eq!(out[8 + 2], 0.0);
        assert_eq!(out[4 * 8 + 5], 15.0);
        assert_eq!(out[0], -1.0);
        // Downsampling by 2 with average.
        let r = SourceRead { dst_rect: [0.0, 0.0, 2.0, 2.0], resampling: Resampling::Average, ..r };
        let mut out = vec![-1.0; 4];
        r.read(2, 2, &mut out, |v| v).unwrap();
        assert_eq!(out, vec![2.5, 4.5, 10.5, 12.5]);
    }

    /// An average over several of GDAL's chunks, with and without nodata among them, is the same on
    /// several threads as on one, whole and by ranges of rows: at a factor of two and at others, in
    /// each working type, and within rectangles that cut pixels.
    #[test]
    fn an_average_on_several_threads_is_the_average_on_one() {
        use crate::ops::BandView;
        let (w, h) = (2100usize, 1300usize);
        // Nodata over a whole chunk, over part of another, and none elsewhere.
        let values: Vec<u16> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let holed = (x < 1100 && y < 1100) || (x > 2000 && i % 3 == 0);
                if holed { 0 } else { ((i * 7919) % 60_000) as u16 + 1 }
            })
            .collect();
        let valid: Vec<bool> = values.iter().map(|&v| v != 0).collect();
        let f32s: Vec<f32> = values.iter().map(|&v| f32::from(v) / 7.0).collect();
        let f64s: Vec<f64> = values.iter().map(|&v| f64::from(v) / 7.0).collect();
        let types = [(BandView::U16(&values), DataType::U16), (BandView::F32(&f32s), DataType::F32), (BandView::F64(&f64s), DataType::F64)];
        let whole = [0.0, 0.0, w as f64, h as f64];
        for (dw, dh, src_rect, within_rects) in [
            (w / 2, h / 2, whole, false),
            (700, 500, whole, false),
            (333, 217, whole, false),
            (w / 2, h / 2, [10.3, 7.6, 2050.5, 1250.2], true),
        ] {
            for ((view, src_type), valid) in types.iter().flat_map(|t| [(t, None), (t, Some(&valid[..]))]) {
                let dst_rect = if within_rects { [3.4, 2.7, 1000.5, 600.1] } else { [0.0, 0.0, dw as f64, dh as f64] };
                let read = SourceRead {
                    values: *view,
                    valid,
                    width: w,
                    height: h,
                    row0: 0,
                    col0: 0,
                    stride: w,
                    src_type: *src_type,
                    src_rect,
                    dst_rect,
                    resampling: Resampling::Average,
                    working_float: false,
                    invalid_value: valid.map(|_| 0.0),
                    within_rects,
                };
                let rows = |rows: std::ops::Range<usize>| {
                    let mut out = vec![-1.0; dw * rows.len()];
                    read.read_rows(dw, dh, rows, &mut out, |v| v).unwrap();
                    out
                };
                let what = format!("{dw}x{dh} {src_type:?} nodata {} within {within_rects}", valid.is_some());
                let one = crate::par::with_thread_limit(1, || rows(0..dh));
                // The rectangles leave the pixels around them unwritten, and only those.
                assert_eq!(one.contains(&-1.0), within_rects, "{what}");
                assert!(one.iter().any(|v| *v > 0.0), "{what}");
                assert!(one == rows(0..dh), "{what}");
                let cut = dh / 3;
                assert!(one == [rows(0..cut), rows(cut..dh)].concat(), "{what}, by rows");
            }
        }
    }

    /// Interpolating kernels weigh nodata pixels as GDAL does: each source row is averaged over
    /// its valid pixels by their horizontal weights, then the rows over the valid ones by their
    /// vertical weights, rather than all valid weights at once. The expected values are those of
    /// `gdalbuildvrt -r <method> -tr 5 5` (GDAL 3.13.3) read with `gdal_translate`, for a 20 x 20
    /// Float32 tile of 10 m pixels whose pixel (row 7, column 9) is nodata.
    #[test]
    fn kernels_average_each_row_of_a_source_with_nodata_over_its_valid_pixels() {
        let mut values: Vec<f64> = (0..400).map(|k| ((k % 37) * 3 + k / 20) as f64).collect();
        values[7 * 20 + 9] = -9999.0;
        let valid: Vec<bool> = values.iter().map(|v| *v != -9999.0).collect();
        let read = |resampling| {
            let r = SourceRead {
                values: crate::ops::BandView::F64(&values),
                valid: Some(&valid),
                width: 20,
                height: 20,
                row0: 0,
                col0: 0,
                stride: 20,
                src_type: DataType::F32,
                src_rect: [0.0, 0.0, 20.0, 20.0],
                dst_rect: [0.0, 0.0, 40.0, 40.0],
                resampling,
                working_float: false,
                invalid_value: None,
                within_rects: true,
            };
            let mut out = vec![f64::NAN; 1600];
            r.read(40, 40, &mut out, |v| v).unwrap();
            out
        };
        // The 16 pixels whose bilinear kernel reaches the nodata pixel, rows 13 to 16 and
        // columns 17 to 20. Weighing all valid weights at once gave 47.6 for the first and up to
        // 20.3 more than GDAL at (row 15, column 18).
        #[rustfmt::skip]
        let bilinear = [
            45.0625, 46.1875, 48.8125, 49.9375,
            19.6875, 20.0625, 24.9375, 25.3125,
            22.4375, 22.8125, 27.6875, 28.0625,
            53.3125, 54.4375, 57.0625, 58.1875,
        ];
        let out = read(Resampling::Bilinear);
        for (i, expected) in bilinear.iter().enumerate() {
            let (row, col) = (13 + i / 4, 17 + i % 4);
            assert_eq!(out[row * 40 + col], *expected, "bilinear ({row}, {col})");
        }
        let out = read(Resampling::Cubic);
        for ((row, col), expected) in [((12, 16), 69.85305786132812), ((14, 18), -7.288028717041016), ((16, 20), 63.35245132446289)] {
            let got = out[row * 40 + col];
            assert!((got - expected).abs() <= 1e-5, "cubic ({row}, {col}): {got} vs {expected}");
        }
    }

    /// A source resampled with `sum` gives each destination pixel the part of each source pixel
    /// that lies inside it.
    #[test]
    fn sum_resampling_shares_each_source_pixel_by_the_area_inside_each_destination_pixel() {
        let values: Vec<f64> = (1..=9).map(f64::from).collect();
        // 2 × 2 pixels into 4 × 4: a quarter of a source pixel in each.
        let r = SourceRead {
            values: crate::ops::BandView::F64(&values[..4]),
            valid: None,
            width: 2,
            height: 2,
            row0: 0,
            col0: 0,
            stride: 2,
            src_type: DataType::F32,
            src_rect: [0.0, 0.0, 2.0, 2.0],
            dst_rect: [0.0, 0.0, 4.0, 4.0],
            resampling: Resampling::Sum,
            working_float: false,
            invalid_value: None,
            within_rects: true,
        };
        let mut out = vec![-1.0; 16];
        r.read(4, 4, &mut out, |v| v).unwrap();
        let quarters: Vec<f64> =
            [1.0, 1.0, 2.0, 2.0, 1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0, 3.0, 3.0, 4.0, 4.0].iter().map(|v| v / 4.0).collect();
        assert_eq!(out, quarters);
        // 3 × 3 pixels into 2 × 2: a source pixel whole, halves of two and a quarter of one in each.
        let r = SourceRead {
            values: crate::ops::BandView::F64(&values),
            width: 3,
            height: 3,
            row0: 0,
            col0: 0,
            stride: 3,
            src_rect: [0.0, 0.0, 3.0, 3.0],
            dst_rect: [0.0, 0.0, 2.0, 2.0],
            ..r
        };
        let mut out = vec![-1.0; 4];
        r.read(2, 2, &mut out, |v| v).unwrap();
        assert_eq!(out, vec![5.25, 8.25, 14.25, 17.25]);
    }

    /// A `sum` read of a source window that starts a fraction of a pixel in, or spans a fraction
    /// of a pixel more than the destination, gives each destination pixel the share of each source
    /// pixel inside it. Only a window of whole pixels, one per destination pixel, is copied.
    #[test]
    fn sum_resampling_shares_source_pixels_of_a_window_with_fractional_edges() {
        let values: Vec<f64> = (1..=9).map(|v| f64::from(v) * 10.0).collect();
        // What a destination pixel covering `[x0, x1] × [y0, y1]` of the 3 × 3 source holds.
        let share = |x0: f64, x1: f64, y0: f64, y1: f64| -> f64 {
            let mut total = 0.0;
            for (i, v) in values.iter().enumerate() {
                let (x, y) = ((i % 3) as f64, (i / 3) as f64);
                total += v * (x1.min(x + 1.0) - x0.max(x)).max(0.0) * (y1.min(y + 1.0) - y0.max(y)).max(0.0);
            }
            total
        };
        let base = SourceRead {
            values: crate::ops::BandView::F64(&values),
            valid: None,
            width: 3,
            height: 3,
            row0: 0,
            col0: 0,
            stride: 3,
            src_type: DataType::F64,
            src_rect: [0.0, 0.0, 2.0, 2.0],
            dst_rect: [0.0, 0.0, 2.0, 2.0],
            resampling: Resampling::Sum,
            working_float: false,
            invalid_value: None,
            within_rects: true,
        };
        for src_rect in [[0.25, 0.0, 2.0, 2.0], [0.0, 0.25, 2.0, 2.0], [0.0, 0.0, 2.25, 2.0], [0.0, 0.0, 2.0, 2.25]] {
            let r = SourceRead { src_rect, ..base };
            let mut out = vec![-1.0; 4];
            r.read(2, 2, &mut out, |v| v).unwrap();
            let [x, y, w, h] = src_rect;
            let (sx, sy) = (w / 2.0, h / 2.0);
            let expected: Vec<f64> = (0..4)
                .map(|i| {
                    let (c, r) = ((i % 2) as f64, (i / 2) as f64);
                    share(x + c * sx, x + (c + 1.0) * sx, y + r * sy, y + (r + 1.0) * sy)
                })
                .collect();
            assert_eq!(out, expected, "{src_rect:?}");
            assert_eq!(r.plain_copy(2, 2), Err(()), "{src_rect:?}");
        }
        // `[10, 20, 30]` read from x = 0.25.
        let r = SourceRead { src_rect: [0.25, 0.0, 2.0, 2.0], ..base };
        let mut out = vec![-1.0; 4];
        r.read(2, 2, &mut out, |v| v).unwrap();
        assert_eq!(out[..2], [12.5, 22.5]);
        let r = SourceRead { src_rect: [1.0, 1.0, 2.0, 2.0], ..base };
        assert_eq!(r.plain_copy(2, 2), Ok(Some(PlainCopy { src: (1, 1), dst_x: 0, cols: 2, dst_rows: 0..2 })));
    }

    /// A `sum` read is not rounded to the source's type: its fractions, and sums beyond that
    /// type's range, reach the caller, which stores them in the output's type. A Byte pixel of 1
    /// upsampled to 2 × 2 gives four 0.25 in a floating-point output, and four Byte pixels of 200
    /// summed into one give 800 in a UInt16 output.
    #[test]
    fn sum_resampling_is_not_rounded_to_the_source_type() {
        let one = [1.0];
        let r = SourceRead {
            values: crate::ops::BandView::F64(&one),
            valid: None,
            width: 1,
            height: 1,
            row0: 0,
            col0: 0,
            stride: 1,
            src_type: DataType::U8,
            src_rect: [0.0, 0.0, 1.0, 1.0],
            dst_rect: [0.0, 0.0, 2.0, 2.0],
            resampling: Resampling::Sum,
            working_float: false,
            invalid_value: None,
            within_rects: true,
        };
        let mut quarters = vec![-1.0; 4];
        r.read(2, 2, &mut quarters, |v| v).unwrap();
        let two_hundreds = [200.0; 4];
        let r = SourceRead {
            values: crate::ops::BandView::F64(&two_hundreds),
            width: 2,
            height: 2,
            row0: 0,
            col0: 0,
            stride: 2,
            src_rect: [0.0, 0.0, 2.0, 2.0],
            dst_rect: [0.0, 0.0, 1.0, 1.0],
            ..r
        };
        let mut total = vec![-1.0; 1];
        r.read(1, 1, &mut total, |v| convert_value(v, DataType::U16)).unwrap();
        assert_eq!((quarters, total), (vec![0.25; 4], vec![800.0]));
    }

    /// Within its rectangles, a read copies source pixels one for one only where a copy is what
    /// its method gives, along rows as along columns, over `[10, 20, 30, 40]`. A window a quarter
    /// pixel in is resampled, but by `nearest`. A window of whole pixels, 2.5 pixels long, is
    /// copied into the pixels whose centres it covers (`nearest`, `bilinear`) or into all those it
    /// meets (`average`), and shared by area by a `sum`. A window from 0.6 placed at 0.25 has as
    /// many source pixels as it writes, but the pixels nearest the centres start a pixel before.
    #[test]
    fn a_read_within_its_rectangles_copies_only_what_its_method_gives() {
        let values = [10.0, 20.0, 30.0, 40.0];
        for along_row in [true, false] {
            // The source's size, and the destination's.
            let ((width, height), (dw, dh)) = if along_row { ((4, 1), (3, 1)) } else { ((1, 4), (1, 3)) };
            let rect = |off: f64, len: f64| if along_row { [off, 0.0, len, 1.0] } else { [0.0, off, 1.0, len] };
            let copy = |n: usize| {
                let (cols, rows) = if along_row { (n, 1) } else { (1, n) };
                PlainCopy { src: (0, 0), dst_x: 0, cols, dst_rows: 0..rows }
            };
            let (quarter_in, whole) = ((rect(0.25, 2.0), rect(0.0, 2.0)), (rect(0.0, 2.5), rect(0.0, 2.5)));
            for ((src_rect, dst_rect), resampling, expected, copied) in [
                (quarter_in, Resampling::Nearest, [10.0, 20.0, -1.0], Some(2)),
                (quarter_in, Resampling::Bilinear, [12.5, 22.5, -1.0], None),
                (quarter_in, Resampling::Average, [12.5, 22.5, -1.0], None),
                (whole, Resampling::Nearest, [10.0, 20.0, -1.0], Some(2)),
                (whole, Resampling::Bilinear, [10.0, 20.0, -1.0], Some(2)),
                (whole, Resampling::Average, [10.0, 20.0, 30.0], Some(3)),
                (whole, Resampling::Sum, [10.0, 20.0, 15.0], None),
                ((rect(0.6, 2.5), rect(0.25, 2.5)), Resampling::Nearest, [10.0, 20.0, 30.0], None),
            ] {
                let r = SourceRead {
                    values: crate::ops::BandView::F64(&values),
                    valid: None,
                    width,
                    height,
                    row0: 0,
                    col0: 0,
                    stride: width,
                    src_type: DataType::F64,
                    src_rect,
                    dst_rect,
                    resampling,
                    working_float: false,
                    invalid_value: None,
                    within_rects: true,
                };
                let mut out = vec![-1.0; 3];
                r.read(dw, dh, &mut out, |v| v).unwrap();
                let case = format!("{resampling:?} {src_rect:?} at {dst_rect:?}");
                assert_eq!(out, expected, "{case}");
                assert_eq!(r.plain_copy(dw, dh), copied.map(|n| Some(copy(n))).ok_or(()), "{case}");
            }
        }
    }

    /// Within its rectangles, `nearest` reads no source pixel past the `SrcRect`, even for a
    /// destination pixel whose centre is inside the `DstRect` by less than the tolerance its
    /// sample takes: the first pixel of `[10, 20, 30]` upsampled 2.5 times into a `DstRect` 1.5e-10
    /// pixel longer, whose last centre samples the `SrcRect`'s edge.
    #[test]
    fn nearest_reads_no_pixel_past_the_src_rect_at_its_edge() {
        let values = [10.0, 20.0, 30.0];
        let r = SourceRead {
            values: crate::ops::BandView::F64(&values),
            valid: None,
            width: 3,
            height: 1,
            row0: 0,
            col0: 0,
            stride: 3,
            src_type: DataType::F64,
            src_rect: [0.0, 0.0, 1.0, 1.0],
            dst_rect: [0.0, 0.0, 2.5 + 1.5e-10, 1.0],
            resampling: Resampling::Nearest,
            working_float: false,
            invalid_value: None,
            within_rects: true,
        };
        let mut out = vec![-1.0; 3];
        r.read(3, 1, &mut out, |v| v).unwrap();
        assert_eq!(out, [10.0; 3]);
    }

    /// A VRT source reads only the pixels that meet its `SrcRect` and places them only inside its
    /// `DstRect`, whatever their offsets. A window of the same size with a fractional offset is
    /// resampled by the source's method, `nearest` picking the nearest pixel. A method sampling a
    /// point writes only the pixels whose centres are inside the `DstRect`; a method over an area
    /// gives a pixel partly inside it the part of the source inside it. Over the one-row sources
    /// `[10, 20, 30]` and `[10, 20, 30, 40]`, through each kind of source, opened, read lazily,
    /// read by windows of one pixel and materialized; -1, the band's nodata, is where the source
    /// writes nothing.
    #[test]
    fn a_source_reads_only_its_src_rect_into_its_dst_rect() {
        let dir = tempfile::tempdir().unwrap();
        let write_source = |values: &[f64]| {
            let path = dir.path().join(format!("source{}.tif", values.len())).to_string_lossy().into_owned();
            let grid = Grid { width: values.len(), height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
            let ds =
                crate::ops::build_raster(grid, vec![values.to_vec()], DataType::F32, None, &SpatialRef::default(), convert_value).unwrap();
            crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
            path
        };
        let (three, four) = (write_source(&[10.0, 20.0, 30.0]), write_source(&[10.0, 20.0, 30.0, 40.0]));
        // (source, band width, SrcRect x offset, DstRect x offset, each method's row): both
        // rectangles are 2 x 1 pixels.
        let cases = [
            (
                &three,
                2,
                0.25,
                0.0,
                [
                    ("nearest", vec![10.0, 20.0]),
                    ("bilinear", vec![12.5, 22.5]),
                    ("average", vec![12.5, 22.5]),
                    ("sum", vec![12.5, 22.5]),
                    ("max", vec![20.0, 30.0]),
                    ("min", vec![10.0, 20.0]),
                ],
            ),
            (
                &three,
                3,
                0.0,
                0.25,
                [
                    ("nearest", vec![10.0, 20.0, -1.0]),
                    ("bilinear", vec![10.0, 17.5, -1.0]),
                    ("average", vec![10.0, 17.5, 20.0]),
                    ("sum", vec![7.5, 17.5, 5.0]),
                    ("max", vec![10.0, 20.0, 20.0]),
                    ("min", vec![10.0, 10.0, 20.0]),
                ],
            ),
            (
                &four,
                3,
                1.0,
                0.5,
                [
                    ("nearest", vec![20.0, 30.0, -1.0]),
                    ("bilinear", vec![20.0, 25.0, -1.0]),
                    ("average", vec![20.0, 25.0, 30.0]),
                    ("sum", vec![10.0, 25.0, 15.0]),
                    ("max", vec![20.0, 30.0, 30.0]),
                    ("min", vec![20.0, 20.0, 30.0]),
                ],
            ),
        ];
        let mut wrong = Vec::new();
        for (path, width, sx, dx, methods) in &cases {
            let average = methods.iter().find(|(m, _)| *m == "average").map(|(_, row)| row).unwrap();
            let sources = methods
                .iter()
                .flat_map(|(method, row)| ["SimpleSource", "ComplexSource", "KernelFilteredSource"].map(|tag| (tag, Some(*method), row)))
                .chain([("AveragedSource", None, average)]);
            for (tag, method, expected) in sources {
                let resampling = method.map(|m| format!(" resampling=\"{m}\"")).unwrap_or_default();
                // A kernel of one pixel of weight 1 leaves the source as it is.
                let kernel = if tag == "KernelFilteredSource" { "<Kernel><Size>1</Size><Coefs>1</Coefs></Kernel>" } else { "" };
                let text = format!(
                    "<VRTDataset rasterXSize=\"{width}\" rasterYSize=\"1\"><VRTRasterBand dataType=\"Float32\" band=\"1\">\
                     <NoDataValue>-1</NoDataValue><{tag}{resampling}><SourceFilename relativeToVRT=\"0\">{path}</SourceFilename>\
                     <SourceBand>1</SourceBand><SrcRect xOff=\"{sx}\" yOff=\"0\" xSize=\"2\" ySize=\"1\"/>\
                     <DstRect xOff=\"{dx}\" yOff=\"0\" xSize=\"2\" ySize=\"1\"/>{kernel}</{tag}></VRTRasterBand></VRTDataset>"
                );
                let file = dir.path().join("read.vrt");
                std::fs::write(&file, &text).unwrap();
                let file = file.to_string_lossy().into_owned();
                let mut lazy = crate::open_raster_lazy(&file).unwrap();
                let pixel = |c: usize| crate::Window::new(c, 0, 1, 1);
                let mut reads = vec![
                    ("opened", crate::open_raster(&file).unwrap().raster.data.to_f64_vec()),
                    ("read lazily", lazy.read().unwrap().raster.data.to_f64_vec()),
                    (
                        "read by windows of one pixel",
                        (0..*width).map(|c| lazy.read_window(pixel(c), &Default::default()).unwrap().raster.data.to_f64_vec()[0]).collect(),
                    ),
                ];
                // `VrtDataset` reads every kind of source but a kernel-filtered one.
                if tag != "KernelFilteredSource" {
                    let materialized = VrtDataset::from_xml(&text).unwrap().materialize(dir.path()).unwrap();
                    reads.push(("materialized", materialized.raster.data.to_f64_vec()));
                }
                let source = method.map_or(tag.to_string(), |m| format!("{tag} {m}"));
                for (how, got) in reads {
                    if &got != expected {
                        wrong.push(format!("{source}, SrcRect x {sx} at x {dx}, {how}: {got:?}, not {expected:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} reads differ:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn resolve_materialize_path_handles_subdatasets_and_non_local_sources() {
        let base = std::env::temp_dir();
        let abs = base.join("grids.hdf");
        let joined = base.join("sub/data.nc");
        assert_eq!(
            resolve_materialize_path(&base, r#"NETCDF:"sub/data.nc":band"#, true),
            PathBuf::from(format!(r#"NETCDF:"{}":band"#, joined.to_string_lossy())),
        );
        assert_eq!(
            resolve_materialize_path(&base, &format!(r#"HDF4_EOS:EOS_GRID:"{}":grid:field"#, abs.to_string_lossy()), false),
            PathBuf::from(format!(r#"HDF4_EOS:EOS_GRID:"{}":grid:field"#, abs.to_string_lossy())),
        );
        assert_eq!(resolve_materialize_path(&base, "https://example.com/a.tif", true), PathBuf::from("https://example.com/a.tif"),);
        assert_eq!(
            resolve_materialize_path(&base, "/vsicurl/https://example.com/a.tif", false),
            PathBuf::from("/vsicurl/https://example.com/a.tif"),
        );
    }
}
