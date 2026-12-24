// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Multidimensional scientific dataset & lazy array view bindings (`TrMdim`, `TrMdimArray`).

use std::fmt::Write as _;

use savvy::{
    IntegerSexp, ListSexp, OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRawSexp, OwnedRealSexp, OwnedStringSexp, RawSexp, Sexp,
    StringSexp, savvy,
};
use terrio::multidim::{self, ArrayInfo, Group, View};
use terrio::raster::RasterData;

use crate::adapter::to_err;

const MAX_EXACT_F64_INT: u64 = 1u64 << 53;

#[savvy]
pub fn tr_mdim_local_source_path_impl(path: &str) -> savvy::Result<Sexp> {
    let mut out = OwnedStringSexp::new(1)?;
    if let Some(p) = multidim::local_source_path(path) {
        out.set_elt(0, &p.to_string_lossy())?;
    } else {
        out.set_na(0)?;
    }
    Ok(out.into())
}

#[savvy]
pub fn tr_mdim_reopen_path_impl(path: &str) -> savvy::Result<Sexp> {
    let mut out = OwnedStringSexp::new(1)?;
    let (resolved, can_reopen) = terrio::vfs::absolutize_reader_path(path);
    if can_reopen {
        out.set_elt(0, &resolved)?;
    } else {
        out.set_na(0)?;
    }
    Ok(out.into())
}

#[savvy]
pub struct TrMdim {
    inner: multidim::Dataset,
}

#[savvy]
pub struct TrMdimArray {
    view: View,
    info: ArrayInfo,
}

#[savvy]
impl TrMdim {
    pub fn open_path(path: &str) -> savvy::Result<Self> {
        let inner = multidim::open(path).map_err(to_err)?;
        Ok(Self { inner })
    }

    pub fn open_bytes(bytes: RawSexp) -> savvy::Result<Self> {
        let inner = multidim::open_bytes_owned(bytes.as_slice().to_vec()).map_err(to_err)?;
        Ok(Self { inner })
    }

    pub fn open_zarr_store(keys: StringSexp, values: ListSexp) -> savvy::Result<Self> {
        if keys.len() != values.len() {
            return Err(savvy::Error::new("`keys` and `values` must have identical lengths"));
        }
        let mut entries = Vec::with_capacity(keys.len());
        for (k, v_sexp) in keys.iter().zip(values.values_iter()) {
            if k.is_empty() {
                return Err(savvy::Error::new("Zarr store `list` keys must be non-empty strings"));
            }
            let raw = RawSexp::try_from(Sexp(v_sexp.0))?;
            entries.push((k.to_string(), raw.as_slice().to_vec()));
        }
        let inner = multidim::open_zarr_store(entries).map_err(to_err)?;
        Ok(Self { inner })
    }

    pub fn array_paths(&self) -> savvy::Result<Sexp> {
        let paths: Vec<String> = self.inner.root.arrays_recursive().iter().map(|a| a.info.path.clone()).collect();
        let mut out = OwnedStringSexp::new(paths.len())?;
        for (i, p) in paths.iter().enumerate() {
            out.set_elt(i, p)?;
        }
        Ok(out.into())
    }

    pub fn group_paths(&self) -> savvy::Result<Sexp> {
        fn visit(g: &Group, out: &mut Vec<String>) {
            out.push(g.path.clone());
            for child in &g.groups {
                visit(child, out);
            }
        }
        let mut paths = Vec::new();
        visit(&self.inner.root, &mut paths);
        let mut out = OwnedStringSexp::new(paths.len())?;
        for (i, p) in paths.iter().enumerate() {
            out.set_elt(i, p)?;
        }
        Ok(out.into())
    }

    pub fn array(&self, name: &str) -> savvy::Result<TrMdimArray> {
        let a = self.inner.array(name).map_err(to_err)?;
        Ok(TrMdimArray { view: a.view(), info: a.info })
    }

    /// Returns dataset metadata as JSON.
    pub fn info_json(&self) -> savvy::Result<Sexp> {
        let json = serde_json::to_string(&self.inner).map_err(to_err)?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &json)?;
        Ok(out.into())
    }

    pub fn info_text(&self) -> savvy::Result<Sexp> {
        fn write_group(g: &Group, buf: &mut String) {
            let _ = writeln!(buf, "Group {}", g.path);
            for d in &g.dimensions {
                let _ = writeln!(buf, "  Dimension {}: {}{}", d.name, d.size, if d.unlimited { " (unlimited)" } else { "" });
            }
            for a in &g.arrays {
                let _ = writeln!(buf, "  Array {}: {} {:?}", a.info.path, terrio::info::gdal_type_name(a.info.data_type), a.shape());
            }
            for a in &g.unsupported_arrays {
                let _ = writeln!(buf, "  Unsupported array {}: {} {:?}", a.path, a.data_type, a.shape);
            }
            for child in &g.groups {
                write_group(child, buf);
            }
        }
        let mut buf = String::new();
        let _ = writeln!(buf, "Driver: {}", self.inner.driver);
        write_group(&self.inner.root, &mut buf);
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &buf)?;
        Ok(out.into())
    }

    pub fn write_path(&self, path: &str) -> savvy::Result<()> {
        self.inner.write(path).map_err(to_err)
    }

    pub fn to_bytes(&self) -> savvy::Result<Sexp> {
        let bytes = self.inner.to_netcdf_bytes().map_err(to_err)?;
        let mut out = OwnedRawSexp::new(bytes.len())?;
        out.as_mut_slice().copy_from_slice(&bytes);
        Ok(out.into())
    }

    pub fn to_zarr_store(&self) -> savvy::Result<Sexp> {
        let files = self.inner.to_zarr_store().map_err(to_err)?;
        let mut out = OwnedListSexp::new(files.len(), true)?;
        for (i, (name, bytes)) in files.into_iter().enumerate() {
            let mut raw = OwnedRawSexp::new(bytes.len())?;
            raw.as_mut_slice().copy_from_slice(&bytes);
            out.set_name_and_value(i, &name, raw)?;
        }
        Ok(out.into())
    }
}

/// Preflight local-path and `.nc`/`.zarr` suffix check for `tr_mosaic_multidim(dst = ...)`.
#[savvy]
pub fn tr_mdim_preflight_dst_impl(dst: &str) -> savvy::Result<()> {
    terrio::__private::ensure_local_output(dst).map_err(to_err)?;
    let lower = dst.to_ascii_lowercase();
    if !lower.ends_with(".nc") && !lower.ends_with(".zarr") {
        return Err(savvy::Error::new("snapshot `dst` must end in `.nc` or `.zarr`"));
    }
    Ok(())
}

/// Builder for coordinate-aligned multidimensional mosaics (`terrio::multidim::mosaic`,
/// matching GDAL 3.13.3 `gdal mdim mosaic`).
#[savvy]
pub struct TrMdimMosaicPlan {
    datasets: Vec<multidim::Dataset>,
}

#[savvy]
impl TrMdimMosaicPlan {
    /// Creates an empty multidimensional mosaic plan.
    pub fn new() -> savvy::Result<Self> {
        Ok(Self { datasets: Vec::new() })
    }

    /// Appends an open multidimensional dataset to the plan.
    pub fn add(&mut self, ds: &TrMdim) -> savvy::Result<()> {
        self.datasets.push(ds.inner.clone());
        Ok(())
    }

    /// Builds the lazy coordinate-aligned mosaic over the added datasets.
    pub fn run(&self, arrays: StringSexp) -> savvy::Result<TrMdim> {
        let _ = terrio::warnings::take();
        let arrays: Vec<String> = arrays.iter().map(str::to_string).collect();
        let inner = multidim::mosaic(&self.datasets, &multidim::MosaicOptions { arrays }).map_err(to_err)?;
        Ok(TrMdim { inner })
    }
}

#[savvy]
impl TrMdimArray {
    pub fn path(&self) -> savvy::Result<Sexp> {
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &self.info.path)?;
        Ok(out.into())
    }

    pub fn dtype(&self) -> savvy::Result<Sexp> {
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, terrio::info::gdal_type_name(self.info.data_type))?;
        Ok(out.into())
    }

    pub fn shape(&self) -> savvy::Result<Sexp> {
        let shp = self.view.shape();
        let mut out = OwnedIntegerSexp::new(shp.len())?;
        for (i, &s) in shp.iter().enumerate() {
            out.set_elt(i, i32::try_from(s).map_err(|_| savvy::Error::new("dimension size exceeds R integer range"))?)?;
        }
        Ok(out.into())
    }

    pub fn dim_names(&self) -> savvy::Result<Sexp> {
        let dims = self.view.dimensions();
        let mut out = OwnedStringSexp::new(dims.len())?;
        for (i, d) in dims.iter().enumerate() {
            out.set_elt(i, &d.name)?;
        }
        Ok(out.into())
    }

    /// Returns array metadata as JSON. For views, `dimensions` reflect the current
    /// view selection and axis order while `chunks` and `coordinates` describe the
    /// source array layout.
    pub fn info_json(&self) -> savvy::Result<Sexp> {
        let mut info = self.info.clone();
        info.dimensions = self.view.dimensions();
        let json = serde_json::to_string(&info).map_err(to_err)?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &json)?;
        Ok(out.into())
    }

    pub fn isel_name(&self, dimension: &str, index0: i32) -> savvy::Result<Self> {
        if index0 < 0 {
            return Err(savvy::Error::new("`index` must be >= 1"));
        }
        let view = self.view.isel(dimension, index0 as usize).map_err(to_err)?;
        Ok(Self { view, info: self.info.clone() })
    }

    pub fn isel_axis(&self, axis0: i32, index0: i32) -> savvy::Result<Self> {
        if axis0 < 0 || index0 < 0 {
            return Err(savvy::Error::new("`dimension` and `index` must be >= 1"));
        }
        let view = self.view.isel_axis(axis0 as usize, index0 as usize).map_err(to_err)?;
        Ok(Self { view, info: self.info.clone() })
    }

    pub fn slice_name(&self, dimension: &str, start0: i32, count: i32, step: i32) -> savvy::Result<Self> {
        if start0 < 0 || count < 0 || step < 1 {
            return Err(savvy::Error::new("`start` must be >= 1, `count` >= 0, and `step` >= 1"));
        }
        let view = self.view.slice(dimension, start0 as usize, count as usize, step as usize).map_err(to_err)?;
        Ok(Self { view, info: self.info.clone() })
    }

    pub fn slice_axis(&self, axis0: i32, start0: i32, count: i32, step: i32) -> savvy::Result<Self> {
        if axis0 < 0 || start0 < 0 || count < 0 || step < 1 {
            return Err(savvy::Error::new("`dimension` and `start` must be >= 1, `count` >= 0, and `step` >= 1"));
        }
        let view = self.view.slice_axis(axis0 as usize, start0 as usize, count as usize, step as usize).map_err(to_err)?;
        Ok(Self { view, info: self.info.clone() })
    }

    pub fn transpose_axes(&self, order0: IntegerSexp) -> savvy::Result<Self> {
        let mut order = Vec::with_capacity(order0.len());
        for &ax in order0.iter() {
            if ax < 0 {
                return Err(savvy::Error::new("transpose axis must be >= 1"));
            }
            order.push(ax as usize);
        }
        let view = self.view.transpose(&order).map_err(to_err)?;
        Ok(Self { view, info: self.info.clone() })
    }

    pub fn transpose_names(&self, names: StringSexp) -> savvy::Result<Self> {
        let dims = self.view.dimensions();
        let mut order = Vec::with_capacity(names.len());
        for name in names.iter() {
            if name.is_empty() {
                return Err(savvy::Error::new("dimension name in `perm` must be non-empty"));
            }
            let matches: Vec<usize> =
                dims.iter().enumerate().filter_map(|(idx, d)| (d.name == name || d.path == name).then_some(idx)).collect();
            match matches.as_slice() {
                [] => return Err(savvy::Error::new(format!("unknown dimension '{name}'"))),
                [idx] => order.push(*idx),
                _ => return Err(savvy::Error::new(format!("dimension '{name}' is ambiguous; use full path or axis indices"))),
            }
        }
        let view = self.view.transpose(&order).map_err(to_err)?;
        Ok(Self { view, info: self.info.clone() })
    }

    pub fn read_buffer(&self) -> savvy::Result<Sexp> {
        let buf = self.view.read().map_err(to_err)?;
        let data = buf.data().map_err(to_err)?;

        let mut shp_sexp = OwnedIntegerSexp::new(buf.shape.len())?;
        for (i, &s) in buf.shape.iter().enumerate() {
            shp_sexp.set_elt(i, i32::try_from(s).map_err(|_| savvy::Error::new("dimension size exceeds R integer range"))?)?;
        }
        let dims = self.view.dimensions();
        let mut dims_sexp = OwnedStringSexp::new(dims.len())?;
        for (i, d) in dims.iter().enumerate() {
            dims_sexp.set_elt(i, &d.name)?;
        }

        let mut inexact_int64 = false;
        let vals = match data {
            RasterData::U8(v) => OwnedValues::Int(ints_to_sexp(v.iter().map(|&x| i32::from(x)), v.len())?),
            RasterData::I8(v) => OwnedValues::Int(ints_to_sexp(v.iter().map(|&x| i32::from(x)), v.len())?),
            RasterData::U16(v) => OwnedValues::Int(ints_to_sexp(v.iter().map(|&x| i32::from(x)), v.len())?),
            RasterData::I16(v) => OwnedValues::Int(ints_to_sexp(v.iter().map(|&x| i32::from(x)), v.len())?),
            RasterData::I32(v) if !v.contains(&i32::MIN) => {
                let mut out = OwnedIntegerSexp::new(v.len())?;
                out.as_mut_slice().copy_from_slice(&v);
                OwnedValues::Int(out)
            }
            RasterData::I32(v) => OwnedValues::Real(reals_to_sexp(v.iter().map(|&x| f64::from(x)), v.len())?),
            RasterData::U32(v) => OwnedValues::Real(reals_to_sexp(v.iter().map(|&x| f64::from(x)), v.len())?),
            RasterData::U64(v) => {
                inexact_int64 = v.iter().any(|&x| x > MAX_EXACT_F64_INT);
                OwnedValues::Real(reals_to_sexp(v.iter().map(|&x| x as f64), v.len())?)
            }
            RasterData::I64(v) => {
                inexact_int64 = v.iter().any(|&x| x.unsigned_abs() > MAX_EXACT_F64_INT);
                OwnedValues::Real(reals_to_sexp(v.iter().map(|&x| x as f64), v.len())?)
            }
            RasterData::F32(v) => OwnedValues::Real(reals_to_sexp(v.iter().map(|&x| f64::from(x)), v.len())?),
            RasterData::F64(v) => {
                let mut out = OwnedRealSexp::new(v.len())?;
                out.as_mut_slice().copy_from_slice(&v);
                OwnedValues::Real(out)
            }
        };

        let mut inexact_sexp = OwnedLogicalSexp::new(1)?;
        inexact_sexp.set_elt(0, inexact_int64)?;

        let mut out = OwnedListSexp::new(4, true)?;
        match vals {
            OwnedValues::Int(v) => out.set_name_and_value(0, "values", v)?,
            OwnedValues::Real(v) => out.set_name_and_value(0, "values", v)?,
        }
        out.set_name_and_value(1, "shape", shp_sexp)?;
        out.set_name_and_value(2, "dims", dims_sexp)?;
        out.set_name_and_value(3, "inexact_int64", inexact_sexp)?;
        Ok(out.into())
    }
}

enum OwnedValues {
    Int(OwnedIntegerSexp),
    Real(OwnedRealSexp),
}

fn ints_to_sexp(iter: impl Iterator<Item = i32>, len: usize) -> savvy::Result<OwnedIntegerSexp> {
    let mut out = OwnedIntegerSexp::new(len)?;
    for (i, val) in iter.enumerate() {
        out.set_elt(i, val)?;
    }
    Ok(out)
}

fn reals_to_sexp(iter: impl Iterator<Item = f64>, len: usize) -> savvy::Result<OwnedRealSexp> {
    let mut out = OwnedRealSexp::new(len)?;
    for (i, val) in iter.enumerate() {
        out.set_elt(i, val)?;
    }
    Ok(out)
}
