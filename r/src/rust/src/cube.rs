// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Multidimensional Zarr v2/v3 & GeoZarr cubes (`TrCube`) and PMTiles/MBTiles archives (`TrTiles`).

#[cfg(feature = "zarr")]
use std::sync::Arc;
#[cfg(feature = "tiles")]
use std::sync::Mutex;

use savvy::{IntegerSexp, RawSexp, Sexp, savvy};
#[cfg(any(feature = "zarr", feature = "tiles"))]
use savvy::{OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRawSexp, OwnedRealSexp, OwnedStringSexp};

#[cfg(any(feature = "zarr", feature = "tiles"))]
use crate::adapter::to_err;
use crate::sparse::TrSparse;

// ── Multidimensional Zarr v2/v3 Cubes (`TrCube`) ─────────────────────────────

#[cfg(feature = "zarr")]
struct CubeState {
    ds: Arc<terrio::multidim::Dataset>,
    array_path: String,
    view: terrio::multidim::View,
    attrs_json: String,
    fill_value: Option<f64>,
}

#[savvy]
pub struct TrCube {
    #[cfg(feature = "zarr")]
    state: CubeState,
}

#[cfg(feature = "zarr")]
fn extract_fill_value(attrs: &serde_json::Value) -> Option<f64> {
    let obj = attrs.as_object()?;
    for key in ["_FillValue", "fill_value", "missing_value", "nodata"] {
        if let Some(val) = obj.get(key) {
            if let Some(f) = val.as_f64() {
                return Some(f);
            }
            if let Some(s) = val.as_str()
                && s.eq_ignore_ascii_case("nan")
            {
                return Some(f64::NAN);
            }
        }
    }
    None
}

#[cfg(feature = "zarr")]
fn pick_default_array(
    ds: &terrio::multidim::Dataset,
    requested: &str,
) -> savvy::Result<(String, terrio::multidim::View, String, Option<f64>)> {
    if !requested.trim().is_empty() {
        let arr = ds.array(requested).map_err(to_err)?;
        let fill = extract_fill_value(&arr.info.attributes);
        let attrs = serde_json::to_string(&arr.info.attributes).unwrap_or_else(|_| "{}".to_string());
        let path = arr.info.path.clone();
        return Ok((path, arr.view(), attrs, fill));
    }
    let all = ds.root.arrays_recursive();
    // Prefer the highest-dimensional data array over 1D coordinate vectors
    let chosen = all
        .iter()
        .max_by_key(|a| (a.info.dimensions.len(), a.shape().iter().product::<usize>()))
        .ok_or_else(|| savvy::Error::new("Zarr dataset contains no readable arrays"))?;
    let path = chosen.info.path.clone();
    let fill = extract_fill_value(&chosen.info.attributes);
    let attrs = serde_json::to_string(&chosen.info.attributes).unwrap_or_else(|_| "{}".to_string());
    Ok((path, chosen.view(), attrs, fill))
}

#[savvy]
impl TrCube {
    #[allow(unused_variables)]
    pub fn open_path(path: &str, array: &str) -> savvy::Result<Self> {
        #[cfg(feature = "zarr")]
        {
            let ds = Arc::new(terrio::multidim::open(path).map_err(to_err)?);
            let (array_path, view, attrs_json, fill_value) = pick_default_array(&ds, array)?;
            Ok(Self { state: CubeState { ds, array_path, view, attrs_json, fill_value } })
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("terrio was compiled without the 'zarr' feature"))
        }
    }

    pub fn array_paths(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let arrays = self.state.ds.root.arrays_recursive();
            let mut out = OwnedStringSexp::new(arrays.len())?;
            for (i, a) in arrays.iter().enumerate() {
                out.set_elt(i, &a.info.path)?;
            }
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    #[allow(unused_variables)]
    pub fn select_array(&self, array: &str) -> savvy::Result<Self> {
        #[cfg(feature = "zarr")]
        {
            let (array_path, view, attrs_json, fill_value) = pick_default_array(&self.state.ds, array)?;
            Ok(Self { state: CubeState { ds: Arc::clone(&self.state.ds), array_path, view, attrs_json, fill_value } })
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    pub fn active_array(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let mut out = OwnedStringSexp::new(1)?;
            out.set_elt(0, &self.state.array_path)?;
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    pub fn driver_name(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let mut out = OwnedStringSexp::new(1)?;
            out.set_elt(0, &self.state.ds.driver)?;
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    pub fn data_type(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let mut out = OwnedStringSexp::new(1)?;
            out.set_elt(0, self.state.view.data_type().as_str())?;
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    pub fn shape(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let shp = self.state.view.shape();
            let mut out = OwnedIntegerSexp::new(shp.len())?;
            for (i, &s) in shp.iter().enumerate() {
                out.set_elt(i, s as i32)?;
            }
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    pub fn dim_names(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let dims = self.state.view.dimensions();
            let mut out = OwnedStringSexp::new(dims.len())?;
            for (i, d) in dims.iter().enumerate() {
                out.set_elt(i, &d.name)?;
            }
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    pub fn attributes_json(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let mut out = OwnedStringSexp::new(1)?;
            out.set_elt(0, &self.state.attrs_json)?;
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    // Non-mutating hyperslab slice returning a new `TrCube` view.
    #[allow(unused_variables)]
    pub fn slice_dim(&self, dimension: &str, start_0based: i32, count: i32, step: i32) -> savvy::Result<Self> {
        #[cfg(feature = "zarr")]
        {
            if start_0based < 0 || count <= 0 || step <= 0 {
                return Err(savvy::Error::new("slice requires start >= 0, count >= 1, and step >= 1"));
            }
            let new_view = self.state.view.slice(dimension, start_0based as usize, count as usize, step as usize).map_err(to_err)?;
            Ok(Self {
                state: CubeState {
                    ds: Arc::clone(&self.state.ds),
                    array_path: self.state.array_path.clone(),
                    view: new_view,
                    attrs_json: self.state.attrs_json.clone(),
                    fill_value: self.state.fill_value,
                },
            })
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    // Non-mutating index selection returning a new `TrCube` view with `dimension` dropped.
    #[allow(unused_variables)]
    pub fn isel_dim(&self, dimension: &str, index_0based: i32) -> savvy::Result<Self> {
        #[cfg(feature = "zarr")]
        {
            if index_0based < 0 {
                return Err(savvy::Error::new("isel index must be >= 0"));
            }
            let new_view = self.state.view.isel(dimension, index_0based as usize).map_err(to_err)?;
            Ok(Self {
                state: CubeState {
                    ds: Arc::clone(&self.state.ds),
                    array_path: self.state.array_path.clone(),
                    view: new_view,
                    attrs_json: self.state.attrs_json.clone(),
                    fill_value: self.state.fill_value,
                },
            })
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    // Non-mutating axis transposition returning a new `TrCube` view.
    #[allow(unused_variables)]
    pub fn transpose(&self, perm_0based: IntegerSexp) -> savvy::Result<Self> {
        #[cfg(feature = "zarr")]
        {
            let mut perm = Vec::with_capacity(perm_0based.len());
            for &p in perm_0based.iter() {
                if p < 0 {
                    return Err(savvy::Error::new("Permutation axis must be >= 0"));
                }
                perm.push(p as usize);
            }
            let new_view = self.state.view.transpose(&perm).map_err(to_err)?;
            Ok(Self {
                state: CubeState {
                    ds: Arc::clone(&self.state.ds),
                    array_path: self.state.array_path.clone(),
                    view: new_view,
                    attrs_json: self.state.attrs_json.clone(),
                    fill_value: self.state.fill_value,
                },
            })
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    // Materialize the lazy hyperslab view as `list(values = ..., shape = ..., dims = ...)`.
    pub fn read_buffer(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "zarr")]
        {
            let buf = self.state.view.read().map_err(to_err)?;
            let rdata = buf.data().map_err(to_err)?;
            let n = rdata.len();
            let fill = self.state.fill_value;
            let mut vals = OwnedRealSexp::new(n)?;
            for i in 0..n {
                let v = rdata.get_f64(i);
                let is_fill = v.is_nan() || fill.is_some_and(|fv| !fv.is_nan() && (v - fv).abs() == 0.0);
                if is_fill {
                    vals.set_na(i)?;
                } else {
                    vals.set_elt(i, v)?;
                }
            }
            let mut shp = OwnedIntegerSexp::new(buf.shape.len())?;
            for (i, &s) in buf.shape.iter().enumerate() {
                shp.set_elt(i, s as i32)?;
            }
            let dims = self.state.view.dimensions();
            let mut dnames = OwnedStringSexp::new(dims.len())?;
            for (i, d) in dims.iter().enumerate() {
                dnames.set_elt(i, &d.name)?;
            }

            let mut out = OwnedListSexp::new(3, true)?;
            out.set_name_and_value(0, "values", vals)?;
            out.set_name_and_value(1, "shape", shp)?;
            out.set_name_and_value(2, "dims", dnames)?;
            Ok(out.into())
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }

    #[allow(unused_variables)]
    pub fn write_zarr(&self, path: &str) -> savvy::Result<()> {
        #[cfg(feature = "zarr")]
        {
            self.state.ds.write(path).map_err(to_err)
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("zarr feature disabled"))
        }
    }
}

// ── PMTiles v3 & MBTiles Archives (`TrTiles`) ────────────────────────────────

#[savvy]
pub struct TrTiles {
    #[cfg(feature = "tiles")]
    archive: Mutex<terrio::tiles::TileArchive>,
}

#[savvy]
impl TrTiles {
    #[allow(unused_variables)]
    pub fn open_path(path: &str) -> savvy::Result<Self> {
        #[cfg(feature = "tiles")]
        {
            let archive = terrio::tiles::TileArchive::open(path).map_err(to_err)?;
            Ok(Self { archive: Mutex::new(archive) })
        }
        #[cfg(not(feature = "tiles"))]
        {
            Err(savvy::Error::new("terrio was compiled without the 'tiles' feature"))
        }
    }

    #[allow(unused_variables)]
    pub fn from_bytes(raw: RawSexp) -> savvy::Result<Self> {
        #[cfg(feature = "tiles")]
        {
            let archive = terrio::tiles::TileArchive::from_bytes(raw.as_slice().to_vec()).map_err(to_err)?;
            Ok(Self { archive: Mutex::new(archive) })
        }
        #[cfg(not(feature = "tiles"))]
        {
            Err(savvy::Error::new("terrio was compiled without the 'tiles' feature"))
        }
    }

    #[allow(unused_variables)]
    pub fn from_sparse(sparse: &TrSparse) -> savvy::Result<Self> {
        #[cfg(feature = "tiles")]
        {
            let archive = terrio::tiles::TileArchive::from_sparse(sparse.inner.clone()).map_err(to_err)?;
            Ok(Self { archive: Mutex::new(archive) })
        }
        #[cfg(not(feature = "tiles"))]
        {
            Err(savvy::Error::new("terrio was compiled without the 'tiles' feature"))
        }
    }

    pub fn info(&self) -> savvy::Result<Sexp> {
        #[cfg(feature = "tiles")]
        {
            let g = self.archive.lock().map_err(|_| savvy::Error::new("Poisoned TileArchive lock"))?;
            let mut out = OwnedListSexp::new(5, true)?;

            let mut drv = OwnedStringSexp::new(1)?;
            drv.set_elt(0, g.driver_name())?;
            out.set_name_and_value(0, "driver", drv)?;

            let mut fmt = OwnedStringSexp::new(1)?;
            fmt.set_elt(0, g.format().name())?;
            out.set_name_and_value(1, "format", fmt)?;

            let mut is_vec = OwnedLogicalSexp::new(1)?;
            is_vec.set_elt(0, g.is_vector())?;
            out.set_name_and_value(2, "is_vector", is_vec)?;

            let (zmin, zmax) = g.zoom_range();
            let mut zrng = OwnedIntegerSexp::new(2)?;
            zrng.set_elt(0, zmin as i32)?;
            zrng.set_elt(1, zmax as i32)?;
            out.set_name_and_value(3, "zoom_range", zrng)?;

            let mut bnds = OwnedRealSexp::new(4)?;
            if let Some(b) = g.bounds() {
                bnds.as_mut_slice().copy_from_slice(&[b[0], b[2], b[1], b[3]]);
            } else {
                for i in 0..4 {
                    bnds.set_na(i)?;
                }
            }
            out.set_name_and_value(4, "extent", bnds)?;
            Ok(out.into())
        }
        #[cfg(not(feature = "tiles"))]
        {
            Err(savvy::Error::new("tiles feature disabled"))
        }
    }

    #[allow(unused_variables)]
    pub fn tile(&self, z: i32, x: i32, y: i32) -> savvy::Result<Sexp> {
        #[cfg(feature = "tiles")]
        {
            if !(0..=32).contains(&z) || x < 0 || y < 0 {
                return Err(savvy::Error::new("Invalid XYZ tile coordinates"));
            }
            let mut g = self.archive.lock().map_err(|_| savvy::Error::new("Poisoned TileArchive lock"))?;
            match g.tile(z as u8, x as u32, y as u32).map_err(to_err)? {
                Some(bytes) => {
                    let mut raw = OwnedRawSexp::new(bytes.len())?;
                    raw.as_mut_slice().copy_from_slice(&bytes);
                    Ok(raw.into())
                }
                None => Ok(savvy::NullSexp.into()),
            }
        }
        #[cfg(not(feature = "tiles"))]
        {
            Err(savvy::Error::new("tiles feature disabled"))
        }
    }
}
