//! Opening HDF4 files (MODIS and other EOS products) and nothing else.
//!
//! [`LazyRaster::open`] and [`crate::memory::open_raster_lazy_bytes`] find a file's format among
//! every driver built, so a program that calls them holds them all. One that reads only HDF4, such
//! as a web page, stays smaller by calling these.

use crate::formats::{Kind, RasterDriver};
use crate::{LazyRaster, Result};

/// Opens an HDF4 file, or one of its subdatasets by the name [`LazyRaster::subdatasets`] gives, as
/// [`LazyRaster::open`] does, without looking for `.ovr` and `.msk` files beside it.
///
/// # Errors
///
/// When the file can't be read, isn't an HDF4 file, or declares more than the limits set allow.
pub fn open(path: &str) -> Result<LazyRaster> {
    crate::formats::check_allowed(path, Some(Kind::Raster))?;
    let raster = crate::drivers::hdf4::open_lazy_only(path)?;
    crate::declared::check_lazy(&raster)?;
    Ok(raster)
}

/// [`open`] for a file held in memory, `name` being its name or that of one of its subdatasets.
///
/// # Errors
///
/// As [`open`].
pub fn open_bytes(bytes: Vec<u8>, name: &str) -> Result<LazyRaster> {
    crate::formats::check_allowed_bytes(name, &bytes, Some(Kind::Raster))?;
    if !crate::drivers::hdf4::shows_hdf4(&bytes) {
        return Err(crate::drivers::hdf4::not_hdf4(name));
    }
    crate::drivers::check_recognised(RasterDriver::HDF4, name)?;
    let (file, selected) = crate::drivers::hdf4::parse_subdataset(name).map_or((name.to_string(), None), |(f, s)| (f, Some(s)));
    let raster = crate::drivers::hdf4::open_lazy_bytes(bytes, &file, selected.as_ref())?;
    crate::declared::check_lazy(&raster)?;
    Ok(raster)
}
