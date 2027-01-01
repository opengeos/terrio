//! Format drivers that terrio supplies itself, where the format libraries are wrong or missing.
//! Each reads and writes files the way GDAL does, so that both tools exchange them losslessly.

use crate::formats::RasterDriver;
use crate::{Raster, RasterDataset, Result};
use std::path::Path;

pub(crate) mod aaigrid;
pub(crate) mod aig;
pub(crate) mod area_matched;
#[cfg(any(feature = "netcdf-hdf5", feature = "zarr"))]
mod cf;
pub(crate) mod common;
pub(crate) mod declared_header;
pub(crate) mod dted;
mod ehdr;
pub(crate) mod envi;
mod ers;
pub(crate) mod esri_ascii_legacy;
pub(crate) mod gdal_overview;
#[cfg(feature = "sqlite")]
pub(crate) mod gpkg;
pub(crate) mod grass_ascii;
#[cfg(feature = "grib")]
pub(crate) mod grib;
mod gsbg;
pub(crate) mod gtiff_update;
pub(crate) mod gtiff_write;
#[cfg(feature = "hdf4")]
pub(crate) mod hdf4;
#[cfg(feature = "netcdf-hdf5")]
pub(crate) mod hdf5;
#[cfg(all(feature = "netcdf-hdf5", any(unix, windows)))]
mod hdf5_contiguous;
#[cfg(feature = "netcdf-hdf5")]
pub(crate) mod hdf5_write;
#[cfg(any(feature = "netcdf-hdf5", feature = "hdf4"))]
#[cfg_attr(not(all(feature = "netcdf-hdf5", feature = "hdf4")), allow(dead_code))]
pub(crate) mod hdfeos;
#[cfg(feature = "hecras")]
pub mod hecras;
pub(crate) mod hfa;
pub(crate) mod hgt;
#[cfg(feature = "zarr")]
mod icechunk;
#[cfg(feature = "jp2")]
pub(crate) mod jp2;
pub(crate) mod jpeg;
pub(crate) mod jxl_encoder;
#[cfg(feature = "netcdf-hdf5")]
pub(crate) mod netcdf;
#[cfg(feature = "netcdf-hdf5")]
pub(crate) mod netcdf_write;
pub(crate) mod nodata;
pub(crate) mod options;
pub(crate) mod pcraster;
pub(crate) mod png;
mod rst;
mod saga;
#[cfg(feature = "sqlite")]
pub(crate) mod sqlite;
#[cfg(feature = "sqlite")]
pub(crate) mod sqlite_edit;
#[cfg(feature = "sqlite")]
pub(crate) mod sqlite_repack;
pub(crate) mod surfer_legacy;
mod tiff_lzw;
pub(crate) mod vector;
#[cfg(feature = "webp")]
pub(crate) mod webp;
pub(crate) mod wkt;
pub(crate) mod world_file;
mod xyz;
#[cfg(feature = "zarr")]
pub(crate) mod zarr;
#[cfg(feature = "zarr")]
mod zarr_store;

/// The outcome of an in-memory lazy open: a row-streaming raster, or the caller's buffer handed
/// back for the eager reader.
pub(crate) enum LazyOpen {
    /// The stream is read lazily, by rows.
    Lazy(crate::LazyRaster),
    /// The stream is left to the eager reader; this is the original buffer, not a copy.
    Eager(Vec<u8>),
}

/// Reads a raster with one of terrio's own drivers. `None` when none of them handles the file.
pub(crate) fn read(path: &str) -> Option<Result<RasterDataset>> {
    Some(read_own(path)?.map(|mut ds| {
        nodata::apply_pam(path, &mut ds);
        ds
    }))
}

fn read_own(path: &str) -> Option<Result<RasterDataset>> {
    let p = Path::new(path);
    if let Some(open) = raw_opener(path) {
        return Some(open(p).and_then(common::RawRaster::read));
    }
    let by_extension = RasterDriver::for_extension(path);
    // The formats found below by their content, not by the name's driver, are read only if their
    // driver is allowed, as `raw_opener`'s are.
    #[cfg(feature = "zarr")]
    if zarr::is_zarr(p) {
        return Some(check_recognised(RasterDriver::Zarr, path).and_then(|()| zarr::read(p)));
    }
    #[cfg(feature = "netcdf-hdf5")]
    if by_extension.is_none() && hdf5::is_hdf5(p) {
        return Some(check_recognised(RasterDriver::HDF5, path).and_then(|()| hdf5::read(p, path, None)));
    }
    #[cfg(feature = "netcdf-hdf5")]
    if by_extension.is_none() && netcdf::is_netcdf(p) {
        return Some(check_recognised(RasterDriver::NetCDF, path).and_then(|()| netcdf::read(p, None)));
    }
    #[cfg(feature = "hdf4")]
    if by_extension.is_none() && hdf4::is_hdf4(p) {
        return Some(check_recognised(RasterDriver::HDF4, path).and_then(|()| hdf4::read(p, path)));
    }
    #[cfg(feature = "grib")]
    if by_extension.is_none() && grib::is_grib(p) {
        return Some(check_recognised(RasterDriver::GRIB, path).and_then(|()| grib::read(p)));
    }
    let driver = by_extension.or_else(|| {
        use std::io::Read;
        let mut head = [0; 16];
        let n = std::fs::File::open(p).ok()?.read(&mut head).ok()?;
        image_content_driver(&head[..n])
    })?;
    if by_extension.is_none()
        && let Err(error) = check_recognised(driver, path)
    {
        return Some(Err(error));
    }
    if let Err(e) = driver.ensure_built() {
        return Some(Err(e));
    }
    Some(match driver {
        RasterDriver::AAIGrid => aaigrid::read(p),
        RasterDriver::XYZ => xyz::read(p),
        RasterDriver::PNG => png::read(p),
        RasterDriver::JPEG => jpeg::read(p),
        RasterDriver::GTiff if by_extension.is_none() => crate::geotiff::read_geotiff(p),
        #[cfg(feature = "webp")]
        RasterDriver::WEBP => webp::read(p),
        #[cfg(feature = "jp2")]
        RasterDriver::JP2 => jp2::read(p),
        #[cfg(feature = "sqlite")]
        RasterDriver::GPKG => gpkg::read(p),
        RasterDriver::HFA => hfa::read(p),
        // Not a tile, as `is_hgt` found: the reader says why.
        RasterDriver::SRTMHGT => hgt::read(p),
        #[cfg(feature = "netcdf-hdf5")]
        RasterDriver::NetCDF => netcdf::read(p, None),
        #[cfg(feature = "netcdf-hdf5")]
        RasterDriver::HDF5 => hdf5::read(p, path, None),
        #[cfg(feature = "grib")]
        RasterDriver::GRIB => grib::read(p),
        // Never `wbraster`'s Zarr reader (`ruzstd` 0.8, RUSTSEC-2026-0344): terrio's driver
        // reads the store or says why it is not one.
        #[cfg(feature = "zarr")]
        RasterDriver::Zarr => zarr::read(p),
        _ => return None,
    })
}

/// Native image formats whose signatures also select a whole-file reader without an extension.
fn image_content_driver(head: &[u8]) -> Option<RasterDriver> {
    match crate::formats::sniff(head)? {
        "PNG" => Some(RasterDriver::PNG),
        "JPEG" => Some(RasterDriver::JPEG),
        "GTIFF" => Some(RasterDriver::GTiff),
        _ => None,
    }
}

/// Whether [`read`] takes a lone file named `name` (in a directory of its own, as a remote file's
/// downloaded copy is) of `len` bytes whose first bytes are `head`, as far as they tell. For a name
/// of no raster driver, or of a labelled raw raster (ENVI, EHdr) whose `.hdr` is not beside it,
/// `read_own` finds the format by content alone: an HDF5 file (but under the name of another driver
/// that reads HDF5, [`hdf5::OTHER_DRIVERS`]), a netCDF file (classic, or HDF5 under one of netCDF's
/// extensions) and a GRIB file named for no raster driver, and a Surfer 6 binary grid under any
/// name. An SRTM tile is taken under any of its names by its name and size ([`hgt::is_tile`]). An
/// HDF5 signature after a user block is found only within `head`. The read refuses each of them
/// when the process-wide allow-list leaves out the driver [`lone_file_driver`] names.
#[cfg(remote)]
pub(crate) fn takes_lone_file(name: &str, head: &[u8], len: u64) -> bool {
    lone_file_driver(name, head, len).is_some()
}

/// The driver [`read`] takes a lone file with (see [`takes_lone_file`]), found by its content or,
/// for an SRTM tile, by its name and size. `None` when it does not take the file.
#[cfg(remote)]
pub(crate) fn lone_file_driver(name: &str, head: &[u8], len: u64) -> Option<RasterDriver> {
    if head.starts_with(b"DSBB") {
        return Some(RasterDriver::GSBG);
    }
    if hgt::is_tile(name, len, head) {
        return Some(RasterDriver::SRTMHGT);
    }
    if RasterDriver::for_extension(name).is_some() {
        return None;
    }
    #[cfg(feature = "netcdf-hdf5")]
    {
        let ext = crate::formats::extension(name).unwrap_or_default();
        let hdf5 = crate::formats::shows_hdf5(head);
        if hdf5 && !hdf5::OTHER_DRIVERS.contains(&ext.as_str()) {
            return Some(RasterDriver::HDF5);
        }
        if (head.len() >= 8 && head.starts_with(b"CDF")) || (hdf5 && netcdf::EXTENSIONS.contains(&ext.as_str())) {
            return Some(RasterDriver::NetCDF);
        }
    }
    #[cfg(feature = "hdf4")]
    if hdf4::shows_hdf4(head) {
        return Some(RasterDriver::HDF4);
    }
    #[cfg(feature = "grib")]
    if grib::is_grib_bytes(head) {
        return Some(RasterDriver::GRIB);
    }
    image_content_driver(head)
}

/// Refuses `path`, which one of terrio's drivers recognised by its content or by a file beside it
/// rather than by its name, when the process-wide raster allow-list leaves `driver` out: the list
/// holds however a format is recognised, as a de-registered GDAL driver identifies no file.
pub(crate) fn check_recognised(driver: RasterDriver, path: &str) -> Result<()> {
    crate::formats::check_driver_allowed(driver.name(), path, crate::formats::Kind::Raster)
}

/// Opens a raster of a raw layout (the samples at fixed offsets in a data file) for its header.
type RawOpener = fn(&Path) -> Result<common::RawRaster>;

/// The labelled raw driver, ENVI or EHdr, that reads a local data file by the header beside it,
/// whatever driver its name points to: [`raw_opener`] opens the file with it, and the allow-list
/// identifies the file by it (`formats::identify`).
pub(crate) fn labelled_raw_driver(path: &str) -> Option<RasterDriver> {
    let p = Path::new(path);
    // Labelled raw rasters (a data file with a `.hdr`) use many extensions; the formats with
    // extensions of their own are never sniffed as such.
    if !matches!(RasterDriver::for_extension(path), None | Some(RasterDriver::ENVI | RasterDriver::EHdr | RasterDriver::HFA)) {
        return None;
    }
    if envi::is_envi(p) {
        return Some(RasterDriver::ENVI);
    }
    ehdr::is_ehdr(p).then_some(RasterDriver::EHdr)
}

/// The raw-layout driver (EHdr, ENVI, ERS, GSBG, RST, SAGA, SRTMHGT) that reads a local file,
/// found as `read_own` finds a file's driver: `None` when another driver reads it, so that a
/// raster read whole and read by window are read by the same driver. The drivers found by a file's
/// content or by the header beside it, whatever driver its name points to (ENVI, EHdr, GSBG,
/// SRTMHGT), open it only if the process-wide allow-list has them.
fn raw_opener(path: &str) -> Option<RawOpener> {
    let p = Path::new(path);
    let by_extension = RasterDriver::for_extension(path);
    match labelled_raw_driver(path) {
        Some(RasterDriver::ENVI) => return Some(envi::open_recognised),
        Some(RasterDriver::EHdr) => return Some(ehdr::open_recognised),
        _ => {}
    }
    #[cfg(feature = "zarr")]
    if zarr::is_zarr(p) {
        return None;
    }
    #[cfg(feature = "netcdf-hdf5")]
    if by_extension.is_none() && (hdf5::is_hdf5(p) || netcdf::is_netcdf(p)) {
        return None;
    }
    #[cfg(feature = "hdf4")]
    if by_extension.is_none() && hdf4::is_hdf4(p) {
        return None;
    }
    if gsbg::is_gsbg(p) {
        return Some(gsbg::open_recognised);
    }
    // SRTM tiles are known by their name and size, whatever their extension (`.raw`, `.img`...).
    // The process-wide allow-list is checked here too: a tile named for another driver (`.img`,
    // HFA's) reaches this point from an archive or a download as that driver's file.
    if hgt::is_hgt(p) {
        return Some(hgt::open_recognised);
    }
    // GRIB files, which `read_own` sniffs next, have none of these extensions.
    match by_extension? {
        RasterDriver::ERS => Some(ers::open),
        RasterDriver::SAGA => Some(saga::open),
        RasterDriver::RST => Some(rst::open),
        _ => None,
    }
}

/// Opens a raw-layout raster for its header, to be read by window: a local file one of those
/// drivers reads (see [`raw_opener`]), or a remote SRTM tile, read with range requests. `None`
/// for other files.
pub(crate) fn open_raw(path: &str) -> Option<Result<common::RawRaster>> {
    use crate::vfs::Location;
    match Location::parse(path) {
        Location::Local(p) => {
            let local = p.to_str()?;
            let open = raw_opener(local)?;
            Some(open(&p).map(|mut raw| {
                nodata::apply_pam(local, &mut raw.header);
                raw
            }))
        }
        #[cfg(remote)]
        loc @ (Location::Url(_) | Location::S3 { .. }) => hgt::open_remote(&loc),
        _ => None,
    }
}

/// Opens a raster read by window with one of terrio's own drivers (raw layouts such as SRTM tiles
/// and EHdr, ENVI or SAGA grids, read row by row; ERDAS Imagine by tile and overview; Zarr stores,
/// local or remote, read chunk by chunk; JPEG 2000 by tile and resolution level; GRIB by message; HDF4 by chunk).
/// `None` when none of them reads the file so.
pub(crate) fn open_lazy(path: &str) -> Option<Result<crate::LazyRaster>> {
    if let Some(result) = open_raw(path) {
        return Some(result.map(common::RawRaster::into_lazy));
    }
    // Not a TIFF's: these drivers each open the file for its first bytes, which are of one format.
    let tiff = shows_tiff(path);
    if !tiff && let Some(result) = hfa::open_lazy(path) {
        return Some(result);
    }
    #[cfg(feature = "zarr")]
    if let Some(result) = zarr::open_lazy(path) {
        return Some(result);
    }
    #[cfg(feature = "jp2")]
    if !tiff && let Some(result) = jp2::open_lazy(path) {
        return Some(result);
    }
    #[cfg(feature = "grib")]
    if let Some(result) = grib::open_lazy(path) {
        return Some(result);
    }
    if tiff {
        return None;
    }
    #[cfg(feature = "hdf4")]
    if let Some(result) = hdf4::open_lazy(path) {
        return Some(result);
    }
    if let Some(result) = png::open_lazy_png(path) {
        return Some(result);
    }
    if let Some(result) = jpeg::open_lazy(path) {
        return Some(result);
    }
    None
}

/// Whether the first bytes of a local file are a TIFF's.
fn shows_tiff(path: &str) -> bool {
    use std::io::Read;
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else { return false };
    let mut head = [0u8; 4];
    std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut head)).is_ok() && crate::formats::sniff(&head) == Some("GTIFF")
}

/// Whether a name starts with a prefix (a GDAL driver's, `NETCDF:`), case-insensitively, as GDAL's
/// `STARTS_WITH_CI`.
pub(crate) fn has_prefix(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// Reads a dataset that terrio's own drivers read in place rather than downloading it (remote
/// Zarr stores, GDAL's `ZARR:` names). `None` when `path` is no such dataset.
pub(crate) fn open_in_place(path: &str) -> Option<Result<RasterDataset>> {
    #[cfg(feature = "zarr")]
    return zarr::open_named(path);
    #[cfg(not(feature = "zarr"))]
    (has_prefix(path, "ZARR:") || has_prefix(path, "ICECHUNK:")).then(|| Err(crate::Error::disabled("zarr")))
}

/// The parts of a name of a subdataset of an HDF4 file, in quotes or not: up to the file
/// (`HDF4_EOS:EOS_GRID:`, `HDF4_SDS:UNKNOWN:`), the file, and what picks one of its subdatasets
/// (`:grid:field`, `:0`).
pub(crate) fn hdf4_name_parts(name: &str) -> Option<(&str, &str, &str)> {
    let selectors = match () {
        () if has_prefix(name, "HDF4_EOS:") => 2,
        () if has_prefix(name, "HDF4_SDS:") || has_prefix(name, "HDF4_GR:") => 1,
        () => return None,
    };
    // After the driver, a word for what is in the file or made it.
    let start = name.match_indices(':').nth(1)?.0 + 1;
    let (prefix, rest) = name.split_at_checked(start)?;
    if let Some((file, suffix)) = rest.strip_prefix('"').and_then(|r| r.split_once('"')) {
        return (!file.is_empty() && suffix.starts_with(':')).then_some((prefix, file, suffix));
    }
    // The colons outside of quotes, from the end.
    let mut quoted = false;
    let colons: Vec<usize> = rest
        .bytes()
        .enumerate()
        .filter_map(|(at, b)| {
            quoted ^= b == b'"';
            (b == b':' && !quoted).then_some(at)
        })
        .collect();
    let (file, suffix) = rest.split_at_checked(*colons.get(colons.len().checked_sub(selectors)?)?)?;
    (!file.is_empty()).then_some((prefix, file, suffix))
}

/// Opens a subdataset named as GDAL names them (`NETCDF:"file.nc":variable`,
/// `NETCDF:"file.nc":/group/variable`, `HDF5:"file.h5"://group/dataset`, `GPKG:file.gpkg:table`).
/// `None` when the path is not a subdataset name.
pub(crate) fn open_subdataset(path: &str) -> Option<Result<RasterDataset>> {
    #[cfg(feature = "hdf4")]
    if hdf4::parse_subdataset(path).is_some() {
        return hdf4::open_lazy(path).map(|raster| raster?.read());
    }
    #[cfg(not(any(feature = "hdf4", feature = "gdal")))]
    if hdf4_name_parts(path).is_some() {
        return Some(Err(crate::Error::disabled("hdf4")));
    }
    #[cfg(feature = "netcdf-hdf5")]
    if let Some((file, dataset)) = hdf5::parse_subdataset(path) {
        return Some(crate::vfs::resolve(&file).and_then(|local| {
            let mut ds = hdf5::read(Path::new(local.as_str()), &file, Some(&dataset))?;
            nodata::apply_pam(local.as_str(), &mut ds);
            Ok(ds)
        }));
    }
    #[cfg(feature = "sqlite")]
    if let Some((file, table)) = gpkg::parse_subdataset(path) {
        return Some(crate::vfs::resolve(&file).and_then(|local| {
            let mut ds = gpkg::read_bytes(sqlite_edit::read_consistent(Path::new(local.as_str()))?, Some(&table), Some(local.as_str()))?;
            nodata::apply_pam(local.as_str(), &mut ds);
            Ok(ds)
        }));
    }
    #[cfg(not(feature = "sqlite"))]
    if has_prefix(path, "GPKG:") {
        return Some(Err(crate::Error::disabled("sqlite")));
    }
    #[cfg(feature = "netcdf-hdf5")]
    if let Some((file, variable)) = netcdf::parse_subdataset(path) {
        return Some(crate::vfs::resolve(&file).and_then(|local| {
            let mut ds = netcdf::read(Path::new(local.as_str()), Some(&variable))?;
            nodata::apply_pam(local.as_str(), &mut ds);
            Ok(ds)
        }));
    }
    #[cfg(not(feature = "netcdf-hdf5"))]
    if has_prefix(path, "NETCDF:") || has_prefix(path, "HDF5:") {
        return Some(Err(crate::Error::disabled("netcdf-hdf5")));
    }
    None
}

/// Opens a netCDF variable or an HDF5 dataset to be read by window: a window is read from the
/// chunks (or the rows of a contiguous variable) it covers alone. A subdataset name
/// (`NETCDF:"file.nc":variable`, `HDF5:"file.h5"://dataset`, whose file, if remote and showing
/// netCDF or HDF5, is read in place by range requests, else downloaded whole once for the native
/// path; an eligible GDAL fallback may fetch it again), or the name of a local or remote file with
/// a netCDF or HDF5 extension (its first variable or dataset).
///
/// Returns `None` for other paths and when an ordinary local window probe fails, delegating to the
/// caller's whole-read path (and any optional GDAL fallback). Returns `Some` for remote selectors
/// (falling back to the native whole read on the single downloaded copy, including on error; a
/// refusal of a file read in place by range goes to GDAL alone), for resource-limit refusals
/// (`Some(Err(_))`), and for variables that cannot be read by window (read whole directly).
#[cfg(feature = "netcdf-hdf5")]
pub(crate) fn open_lazy_netcdf_hdf5(path: &str) -> Option<Result<crate::LazyRaster>> {
    enum Kind {
        Hdf5,
        NetCdf,
    }
    let (kind, file, selected) = if let Some((file, dataset)) = hdf5::parse_subdataset(path) {
        (Kind::Hdf5, file, Some(dataset))
    } else if let Some((file, variable)) = netcdf::parse_subdataset(path) {
        (Kind::NetCdf, file, Some(variable))
    } else {
        let kind = match RasterDriver::for_extension(path) {
            Some(RasterDriver::HDF5) => Kind::Hdf5,
            Some(RasterDriver::NetCDF) => Kind::NetCdf,
            _ => return None,
        };
        // A local file, or a remote one (read in place, by range).
        if !Path::new(path).is_file()
            && !matches!(crate::vfs::Location::parse(path), crate::vfs::Location::Url(_) | crate::vfs::Location::S3 { .. })
        {
            return None;
        }
        (kind, path.to_string(), None)
    };
    // A failure to open for windows (a file the pure reader refuses, a driver that is not built or
    // not allowed) leaves a local file to the whole read, as before: its own fallbacks (GDAL's,
    // when built) and its errors apply. A remote file, downloaded for this open, is not downloaded
    // again for that: the whole read of the copy gives the result.
    let remote = !matches!(crate::vfs::Location::parse(&file), crate::vfs::Location::Local(_));
    let driver = if matches!(kind, Kind::Hdf5) { RasterDriver::HDF5 } else { RasterDriver::NetCDF };
    enum LazyAttempt {
        Opened(crate::LazyRaster),
        WholeFailed(crate::Error),
        Fallback,
    }
    // What an open for windows gives; `$pam` is the path of the local file whose sidecar applies.
    macro_rules! attempt {
        ($driver:ident, $opened:expr, $pam:expr) => {
            match $opened {
                Ok($driver::Opened::Window(mut ds, mut w)) => {
                    if let Some(pam) = $pam.and_then(|p: &Path| nodata::apply_pam(&p.to_string_lossy(), &mut ds)) {
                        w.add_input(pam.to_string_lossy().into_owned());
                    }
                    LazyAttempt::Opened(crate::LazyRaster::from_source(*ds, w))
                }
                Ok($driver::Opened::Whole(mut ds)) => {
                    $pam.and_then(|p: &Path| nodata::apply_pam(&p.to_string_lossy(), &mut ds));
                    LazyAttempt::Opened((*ds).into())
                }
                Ok($driver::Opened::WholeFailed(e)) => LazyAttempt::WholeFailed(e),
                Err(e) if e.is_resource_refusal() => LazyAttempt::WholeFailed(e),
                Err(_) => LazyAttempt::Fallback,
            }
        };
    }
    // A remote file is read in place, by range requests (as `open_multidim` reads one), instead of
    // downloaded whole: the open and a window fetch only the bytes they need. Only a file whose
    // first bytes show netCDF or HDF5 is; any other, or one this does not open, is refused or
    // downloaded and read as before.
    #[cfg(remote)]
    if let Some(remote_file) = crate::vfs::Location::parse(&file).remote()
        && driver.ensure_built().is_ok()
        && let Ok((head, _)) = crate::http::head_and_len(&remote_file, 16384)
        && (head.starts_with(b"CDF") || crate::formats::shows_hdf5(&head))
        && let Ok(storage) = crate::multidim::netcdf::remote_storage(&remote_file, true)
    {
        let named = Path::new(&file);
        let keep = Box::new(());
        match match kind {
            Kind::Hdf5 => attempt!(
                hdf5,
                hdf5::open_storage(storage, named).and_then(|f| hdf5::open_lazy_file(f, named, &file, selected.as_deref(), true, keep)),
                None::<&Path>
            ),
            Kind::NetCdf => attempt!(netcdf, netcdf::open_lazy_storage(storage, named, &file, selected.as_deref(), keep), None::<&Path>),
        } {
            LazyAttempt::Opened(raster) => return Some(Ok(raster)),
            LazyAttempt::WholeFailed(e) => return Some(whole_fallback(path, Err(e))),
            LazyAttempt::Fallback => {}
        }
    }
    let local = match crate::vfs::resolve(&file) {
        Ok(local) => std::sync::Arc::new(local),
        Err(e) if remote => return Some(whole_fallback(path, Err(e))),
        Err(_) => return None,
    };
    let p = local.path().to_path_buf();
    let attempt = match driver.ensure_built() {
        Err(_) => LazyAttempt::Fallback,
        Ok(()) => {
            let keep = Box::new(std::sync::Arc::clone(&local));
            match kind {
                Kind::Hdf5 => attempt!(hdf5, hdf5::open_lazy(&p, &file, selected.as_deref(), keep), Some(p.as_path())),
                Kind::NetCdf => attempt!(netcdf, netcdf::open_lazy(&p, &file, selected.as_deref(), keep), Some(p.as_path())),
            }
        }
    };
    match attempt {
        LazyAttempt::Opened(raster) => Some(Ok(raster)),
        LazyAttempt::WholeFailed(e) => Some(whole_fallback(path, Err(e))),
        LazyAttempt::Fallback if !remote => None,
        LazyAttempt::Fallback => {
            // As `open_subdataset` reads it, from the copy.
            let whole = match kind {
                Kind::Hdf5 => hdf5::read(&p, &file, selected.as_deref()),
                Kind::NetCdf => netcdf::read(&p, selected.as_deref()),
            };
            Some(whole_fallback(
                path,
                whole.map(|mut ds| {
                    nodata::apply_pam(&p.to_string_lossy(), &mut ds);
                    ds.into()
                }),
            ))
        }
    }
}

/// The result of a whole read of a subdataset of a remote file, as `open_raster` gives it: GDAL
/// reads what terrio's drivers refuse, when GDAL is built in. GDAL is given the name as it was
/// given, not the downloaded copy, which is deleted when this returns: the names of a geolocated
/// raster's arrays (`X_DATASET`, `Y_DATASET`) must stay valid, and it reads the file again, as it
/// does after `open_raster`'s own refusal.
fn whole_fallback(path: &str, result: Result<crate::LazyRaster>) -> Result<crate::LazyRaster> {
    #[cfg(feature = "gdal")]
    let result = crate::dataset::gdal_fallback(path, result, |p| crate::gdal_backend::open_raster(p).map(crate::LazyRaster::from));
    #[cfg(not(feature = "gdal"))]
    let _ = path;
    result
}

/// Creation options recognized by the native Zarr writer (shared by file and in-memory writes).
#[cfg(feature = "zarr")]
pub(crate) const ZARR_CREATION_OPTIONS: &[&str] = &[
    "FORMAT",
    "COMPRESS",
    "BLOCKSIZE",
    "ZLIB_LEVEL",
    "GZIP_LEVEL",
    "ZSTD_LEVEL",
    "BLOSC_CNAME",
    "BLOSC_CLEVEL",
    "BLOSC_SHUFFLE",
    "BLOSC_BLOCKSIZE",
    "BLOSC_NUM_THREADS",
    "LZ4_ACCELERATION",
    "SHARD_SIZE",
    "GEOREFERENCING_CONVENTION",
    "OVERVIEW_LEVELS",
    "OVERVIEW_RESAMPLING",
    "MULTISCALES_LAYOUT",
    "MULTISCALES_LEVEL_NAMES",
    "DIMENSION_NAMES",
];

/// Creation options recognized by the native JPEG 2000 writer (shared by file and in-memory writes).
#[cfg(feature = "jp2")]
pub(crate) const JP2_CREATION_OPTIONS: &[&str] = &["QUALITY", "REVERSIBLE", "WRITE_METADATA"];

/// Writes rasters into one netCDF-4 file, each in its group (see `netcdf_write::groups_to_bytes`).
#[cfg(feature = "netcdf-hdf5")]
pub(crate) fn write_netcdf_groups(rasters: &[(&str, &RasterDataset)], path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
    common::write_replacing(path, netcdf_groups_to_bytes(rasters, options)?)?;
    Ok(())
}

/// Encodes rasters as one netCDF-4 file, each in its group, with the netCDF creation options of
/// `options` (`FORMAT`, `COMPRESS`, `ZLEVEL`, `CHUNKING`), warning on unrecognized options.
#[cfg(feature = "netcdf-hdf5")]
pub(crate) fn netcdf_groups_to_bytes(rasters: &[(&str, &RasterDataset)], options: &crate::RasterWriteOptions) -> Result<Vec<u8>> {
    netcdf_groups_to_bytes_inner(rasters, options, true)
}

#[cfg(feature = "netcdf-hdf5")]
fn netcdf_groups_to_bytes_inner(
    rasters: &[(&str, &RasterDataset)],
    options: &crate::RasterWriteOptions,
    validate_options: bool,
) -> Result<Vec<u8>> {
    if validate_options {
        options.check_written_by_tiff_writer(RasterDriver::NetCDF)?;
    }
    let mut co = options::CreationOptions::new(&options.creation_options);
    co.allow(&["GEOREFERENCED"]);
    let o = netcdf_write::Options {
        format: co.get("FORMAT"),
        compress: co.get("COMPRESS").or(options.compression.as_deref()),
        zlevel: co.get("ZLEVEL"),
        chunking: co.get("CHUNKING"),
        group: None,
    };
    if validate_options {
        co.warn_unknown(RasterDriver::NetCDF.name());
    }
    let entries: Vec<(&str, &Raster, Option<f64>, Option<i128>)> =
        rasters.iter().map(|(g, ds)| (*g, &ds.raster, ds.nodata(), ds.integer_nodata())).collect();
    netcdf_write::groups_to_bytes(&entries, &o)
}

/// The rasters of an existing netCDF file with the group each is in, to append another one to
/// it (`APPEND_SUBDATASET=YES`): each of its raster variables, read as rasters and written again
/// with the new one (so what terrio's raster model does not hold, such as other variables and
/// attributes or the original chunking, is not carried over). Files with several variables in
/// one group cannot be carried over, since terrio writes one raster per group.
#[cfg(feature = "netcdf-hdf5")]
fn netcdf_rasters_of(path: &str) -> Result<Vec<(String, RasterDataset)>> {
    let mut out: Vec<(String, RasterDataset)> = Vec::new();
    for var in netcdf::data_variable_paths(Path::new(path))? {
        let group = var.trim_start_matches('/').rsplit_once('/').map_or("", |(g, _)| g).to_string();
        if out.iter().any(|(g, _)| *g == group) {
            return Err(crate::Error::Unsupported(format!(
                "{path} has several variables in the group '/{group}': terrio appends only to files with one raster per group"
            )));
        }
        out.push((group, crate::open_raster(&format!("NETCDF:\"{path}\":{var}"))?));
    }
    Ok(out)
}

/// Writes a raster with one of terrio's own drivers, declaring `nodata` (and optional exact
/// 64-bit integer nodata when `r` holds 64-bit integers), with the format's compression and
/// creation options when it has a choice. `None` when none of them handles the format.
pub(crate) fn write(
    r: &Raster,
    nodata: Option<f64>,
    integer_nodata: Option<i128>,
    path: &str,
    driver: RasterDriver,
    options: &crate::RasterWriteOptions,
) -> Option<Result<()>> {
    let _ = integer_nodata;
    if let Err(e) = driver.ensure_built() {
        return Some(Err(e));
    }
    let p = Path::new(path);
    #[cfg_attr(not(any(feature = "netcdf-hdf5", feature = "sqlite", feature = "zarr")), allow(unused_variables))]
    let compression = options.compression.as_deref();
    let mut co = options::CreationOptions::new(&options.creation_options);
    // `common::georeferenced` inspects `GEOREFERENCED` (which `ops::create` and `keep_unreferenced`
    // also inject internally for unreferenced rasters), so mark it consumed across drivers.
    co.allow(&["GEOREFERENCED"]);
    let georeferenced = common::georeferenced(&options.creation_options);
    let pam_color_table = if r.bands == 1 && common::pam_supports_color_table(driver, 1) { options.color_table.as_slice() } else { &[] };
    let png_color_table = if r.bands == 1 { options.color_table.as_slice() } else { &[] };
    // As the pixels hold it, for the writers that compare the two or print both.
    let held_nodata = nodata.map(|v| crate::cog::nodata_for_data_type(v, r.data_type).unwrap_or(v));
    let result = match driver {
        RasterDriver::ENVI => {
            co.warn_unknown(driver.name());
            envi::write(r, nodata, p)
        }
        RasterDriver::EHdr => {
            co.warn_unknown(driver.name());
            ehdr::write(r, nodata, p)
        }
        RasterDriver::AAIGrid => {
            co.warn_unknown(driver.name());
            aaigrid::write(r, nodata, p)
                .and_then(|()| common::write_pam_with_bands(p, None, None, r.bands, &r.metadata, &options.band_metadata, pam_color_table))
        }
        RasterDriver::ERS => {
            co.warn_unknown(driver.name());
            ers::write(r, nodata, p, &options.band_metadata, pam_color_table)
        }
        RasterDriver::GSBG => {
            co.warn_unknown(driver.name());
            gsbg::write(r, nodata, p, &options.band_metadata, pam_color_table)
        }
        RasterDriver::SRTMHGT => {
            co.warn_unknown(driver.name());
            hgt::write(r, nodata, p)
        }
        RasterDriver::SAGA => {
            co.warn_unknown(driver.name());
            saga::write(r, nodata, p)
        }
        RasterDriver::XYZ => {
            co.warn_unknown(driver.name());
            xyz::write(r, p, &options.band_metadata, pam_color_table)
        }
        RasterDriver::RST => {
            co.warn_unknown(driver.name());
            rst::write(r, nodata, p, &options.band_metadata, pam_color_table)
        }
        RasterDriver::PNG => {
            let zlevel = co.get("ZLEVEL");
            co.warn_unknown(driver.name());
            png::write(r, nodata, p, zlevel, georeferenced, &options.band_metadata, png_color_table)
        }
        RasterDriver::JPEG => {
            let quality = co.get("QUALITY");
            co.warn_unknown(driver.name());
            jpeg::write(r, p, quality, georeferenced, &options.band_metadata)
        }
        #[cfg(feature = "webp")]
        RasterDriver::WEBP => {
            co.allow(&["QUALITY", "LOSSLESS", "EXACT"]);
            co.warn_unknown(driver.name());
            webp::write(r, nodata, p, &options.creation_options, &options.band_metadata)
        }
        #[cfg(feature = "grib")]
        RasterDriver::GRIB => {
            const GRIB_BAND_OPTIONS: &[&str] = &[
                "DATA_ENCODING",
                "NBITS",
                "DECIMAL_SCALE_FACTOR",
                "DISCIPLINE",
                "IDS",
                "IDS_CENTER",
                "IDS_SUBCENTER",
                "IDS_MASTER_TABLE",
                "IDS_SIGNF_REF_TIME",
                "IDS_REF_TIME",
                "IDS_PROD_STATUS",
                "IDS_TYPE",
                "INPUT_UNIT",
                "SPATIAL_DIFFERENCING_ORDER",
                "PDS_PDTN",
                "PDS_TEMPLATE_NUMBERS",
                "PDS_TEMPLATE_ASSEMBLED_VALUES",
            ];
            co.allow(&["APPEND_SUBDATASET", "WRITE_SUBGRIDS"]);
            co.allow(GRIB_BAND_OPTIONS);
            // Per-band overrides (`BAND_<n>_<KEY>`) parsed by `grib::write::Options::band`.
            co.allow_band_options(GRIB_BAND_OPTIONS);
            co.warn_unknown(driver.name());
            grib::write::write(r, nodata, p, options)
        }
        #[cfg(feature = "jp2")]
        RasterDriver::JP2 => {
            co.allow(JP2_CREATION_OPTIONS);
            co.warn_unknown(driver.name());
            jp2::write(
                r,
                nodata,
                p,
                georeferenced,
                options.geo_transform,
                &options.band_metadata,
                pam_color_table,
                &options.creation_options,
            )
        }
        #[cfg(feature = "zarr")]
        RasterDriver::Zarr => {
            co.allow(ZARR_CREATION_OPTIONS);
            co.warn_unknown(driver.name());
            zarr::write_with_integer_nodata(r, nodata, integer_nodata, p, compression, &options.creation_options, &options.band_metadata)
        }
        #[cfg(feature = "netcdf-hdf5")]
        RasterDriver::NetCDF => {
            let o = netcdf_write::Options {
                format: co.get("FORMAT"),
                compress: co.get("COMPRESS").or(compression),
                zlevel: co.get("ZLEVEL"),
                chunking: co.get("CHUNKING"),
                group: co.get("GROUP"),
            };
            let append = co.get("APPEND_SUBDATASET").is_some_and(crate::config::is_yes);
            co.warn_unknown(driver.name());
            if append && p.exists() {
                // The file's rasters, then this one in its group: the file written again.
                (|| {
                    let existing = netcdf_rasters_of(path)?;
                    let mut new = RasterDataset::with_driver(r.clone(), RasterDriver::NetCDF, nodata.is_some());
                    if let Some(int_nd) = crate::dataset::exact_nodata(integer_nodata, nodata) {
                        new.set_integer_nodata(Some(int_nd));
                    }
                    let mut all: Vec<(&str, &RasterDataset)> = existing.iter().map(|(g, ds)| (g.as_str(), ds)).collect();
                    all.push((o.group.unwrap_or(""), &new));
                    let bytes = netcdf_groups_to_bytes_inner(&all, options, false)?;
                    // Written beside the file, then renamed over it: an interrupted write leaves the
                    // original as it was.
                    crate::vsi::write_local_atomic(p, |f| Ok(std::io::Write::write_all(f, &bytes)?))?;
                    Ok(())
                })()
            } else {
                netcdf_write::write(r, nodata, integer_nodata, p, &o)
            }
        }
        #[cfg(feature = "sqlite")]
        RasterDriver::GPKG => {
            let tile_format = compression.or(co.get("TILE_FORMAT"));
            let raster_table = co.get("RASTER_TABLE");
            co.warn_unknown(driver.name());
            gpkg::write(r, nodata, p, tile_format, raster_table)
        }
        #[cfg(feature = "tiles")]
        RasterDriver::MBTiles | RasterDriver::PMTiles => {
            let ds = RasterDataset::with_driver(r.clone(), driver, nodata.is_some());
            crate::tiles::write_raster(&ds, path, driver, options)
        }
        // Legacy writers ported from wbraster. `r.nodata` is only a placeholder when `nodata` is `None`.
        RasterDriver::AIG => {
            co.warn_unknown(driver.name());
            aig::write(r, held_nodata, path).map_err(Into::into)
        }
        RasterDriver::DTED => {
            co.warn_unknown(driver.name());
            dted::write(r, held_nodata, path).map_err(Into::into)
        }
        // Formats without a CRS of their own: GDAL's sidecar holds it.
        RasterDriver::PCRaster => {
            co.warn_unknown(driver.name());
            pcraster::write(r, held_nodata, path).map_err(Into::into).and_then(|()| {
                let items = pcraster::sidecar_items(&r.metadata);
                common::write_pam_with_bands(p, Some(&r.crs), None, r.bands, &items, &options.band_metadata, pam_color_table)
            })
        }
        RasterDriver::GRASSASCIIGrid => {
            co.warn_unknown(driver.name());
            grass_ascii::write(r, held_nodata, path).map_err(Into::into).and_then(|()| {
                common::write_pam_with_bands(p, Some(&r.crs), None, r.bands, &r.metadata, &options.band_metadata, pam_color_table)
            })
        }
        _ => return None,
    };
    Some(result)
}

#[cfg(all(test, remote))]
mod tests {
    use super::*;

    /// The files that [`open_lazy`] does not offer to the drivers of other formats: TIFFs by their first
    /// bytes, whatever their names.
    #[test]
    fn a_tiff_is_told_by_its_first_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let shows = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            shows_tiff(path.to_str().unwrap())
        };
        for (name, head) in [("a.tif", b"II*\0"), ("b.img", b"MM\0*"), ("c.jp2", b"II+\0"), ("d.png", b"MM\0+")] {
            assert!(shows(name, head), "{name}");
            assert!(shows(name, &[&head[..], &[0; 60]].concat()), "{name}");
            assert!(open_lazy(dir.path().join(name).to_str().unwrap()).is_none(), "{name}");
        }
        for head in [&b"\x89PNG\r\n\x1a\n"[..], b"\xff\xd8\xff\xe0", b"\0\0\0\x0cjP  \r\n\x87\n", b"EHFA_HEADER_TAG\0", b"II*", b""] {
            assert!(!shows("e.tif", head), "{head:?}");
        }
        assert!(!shows_tiff(dir.path().join("missing.tif").to_str().unwrap()));
    }

    /// [`takes_lone_file`] says of a lone file, from its first bytes, what `read_own` does with the
    /// whole of it: it claims exactly the files the predicate takes (reading them, or failing to
    /// read them as that format), under the names a remote file's whole read judges by content.
    /// Not `.hdr`: `read_own` claims an ENVI header named so, and fails without its data file.
    #[test]
    fn a_lone_file_is_taken_as_read_own_claims_it() {
        let at = |offset: usize, magic: &[u8]| {
            let mut v = vec![0u8; offset];
            v.extend_from_slice(magic);
            v.resize(offset + 4096, 0);
            v
        };
        let contents = [
            ("HDF5", at(0, b"\x89HDF\r\n\x1a\n")),
            ("HDF5 after a user block", at(1024, b"\x89HDF\r\n\x1a\n")),
            #[cfg(feature = "hdf4")]
            ("HDF4", at(0, hdf4::SIGNATURE)),
            ("netCDF", at(0, b"CDF\x01")),
            ("GRIB", at(0, b"GRIB\0\0\0\x02")),
            ("GRIB after a header", at(100, b"GRIB\0\0\0\x02")),
            ("Surfer 6 grid", at(0, b"DSBB")),
            ("TIFF", at(0, b"II*\0")),
            ("PNG", at(0, b"\x89PNG\r\n\x1a\n")),
            ("JPEG", at(0, &[0xFF, 0xD8, 0xFF, 0xE0])),
            ("JPEG 2000", at(0, b"\0\0\0\x0cjP  \r\n\x87\n")),
            ("SQLite", at(0, b"SQLite format 3\0")),
            ("STAC", br#"{"type":"Feature","stac_version":"1.0.0","id":"a"}"#.to_vec()),
            ("CSV", b"id,name\n1,a\n".to_vec()),
            ("SRTM tile", vec![0u8; 1201 * 1201 * 2]),
        ];
        let dir = tempfile::tempdir().unwrap();
        let names = ["x", "x.bin", "x.csv", "x.kea", "x.nc2", "x.gmac", "x.dat", "x.bsq", "x.bil", "x.flt", "N37W120.hgts", "N37W120.raw"];
        for (i, name) in names.iter().enumerate() {
            for (j, (what, bytes)) in contents.iter().enumerate() {
                let alone = dir.path().join(format!("{i}-{j}"));
                std::fs::create_dir(&alone).unwrap();
                let path = alone.join(name);
                std::fs::write(&path, bytes).unwrap();
                let claimed = read_own(path.to_str().unwrap()).is_some();
                assert_eq!(takes_lone_file(name, bytes, bytes.len() as u64), claimed, "{what} named {name}");
            }
        }
    }
}

/// The process-wide allow-list and the formats terrio's drivers recognise by their content or by
/// a file beside them, whatever driver the name points to: each is opened only if its driver is
/// allowed, by the open that judges the name and first bytes first (`crate::open_raster`,
/// `crate::LazyRaster::open`) and by the opener itself ([`read`], [`open_lazy`]), which other paths
/// reach. The list is set with `TERRIO_ALLOWED_DRIVERS` on the test's thread, which the
/// process-wide list joins; `tests/content_allow_list.rs` sets the process-wide list itself.
#[cfg(test)]
mod content_allow_list_tests {
    use super::*;

    fn allowing<T>(drivers: &str, f: impl FnOnce() -> T) -> T {
        let option = std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some(drivers.to_string()))]);
        crate::config::push_scope(option);
        let out = f();
        crate::config::pop_scope();
        out
    }

    /// The driver an open used, or its error.
    fn outcome<T>(result: Option<Result<T>>, driver: impl Fn(&T) -> RasterDriver) -> std::result::Result<&'static str, String> {
        match result {
            None => Err("not claimed".into()),
            Some(r) => r.map(|d| driver(&d).name()).map_err(|e| e.to_string()),
        }
    }

    /// How `path` opens: [`read`], [`open_lazy`], `crate::open_raster` and `crate::LazyRaster::open`.
    fn opens(path: &str) -> [std::result::Result<&'static str, String>; 4] {
        [
            outcome(read(path), |d| d.driver),
            outcome(open_lazy(path), crate::LazyRaster::driver),
            outcome(Some(crate::open_raster(path)), |d| d.driver),
            outcome(Some(crate::LazyRaster::open(path)), crate::LazyRaster::driver),
        ]
    }

    /// Every open of [`opens`] with `driver`.
    fn opened(driver: &'static str) -> [std::result::Result<&'static str, String>; 4] {
        std::array::from_fn(|_| Ok(driver))
    }

    fn assert_refused(outcomes: &[std::result::Result<&'static str, String>], driver: &str, what: &str) {
        for (i, o) in outcomes.iter().enumerate() {
            // By its content ("holds GSBG data, and the GSBG driver...", the driver's upper-case name
            // when the allow-list's identification finds it), or by its name (`x.grd`).
            let names = [driver.to_string(), crate::formats::canonical_driver_name(driver)];
            let refused = o.as_ref().is_err_and(|e| names.iter().any(|d| e.contains(&format!("the {d} driver is not allowed (allowed: "))));
            assert!(refused, "{what}, open #{i}: {o:?}");
        }
    }

    /// A 10 x 10 Surfer 6 binary grid (`DSBB`) of the values 0 to 99.
    fn surfer_grid() -> Vec<u8> {
        let mut b = b"DSBB".to_vec();
        b.extend_from_slice(&10i16.to_le_bytes());
        b.extend_from_slice(&10i16.to_le_bytes());
        for v in [0.0f64, 9.0, 0.0, 9.0, 0.0, 99.0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for v in 0..100u8 {
            b.extend_from_slice(&f32::from(v).to_le_bytes());
        }
        b
    }

    /// `magic` at 0, then `inner` at `offset`, then zeros to 4,096 bytes: a file whose first bytes
    /// show one format and whose reader finds another.
    fn polyglot(magic: &[u8], offset: usize, inner: &[u8]) -> Vec<u8> {
        let mut v = magic.to_vec();
        v.resize(offset, 0);
        v.extend_from_slice(inner);
        v.resize(4096, 0);
        v
    }

    /// A Surfer 6 grid under the name of another driver, or of none, was opened as GSBG under an
    /// allow-list without GSBG (`x.tif` and `x.png` under a tile server's list of GTiff, COG, JPEG,
    /// JP2OpenJPEG and PNG), as GDAL never opens it. It is refused under every name, and opened as
    /// before, with its values, once GSBG is allowed.
    #[test]
    fn a_surfer_6_grid_opens_only_with_gsbg_allowed_whatever_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let named = "GTiff,COG,JPEG,JP2OpenJPEG,PNG,SRTMHGT,HFA,XYZ";
        for name in ["x.tif", "x.png", "x.jpg", "x.hgt", "N37W120.hgt", "x.img", "x.xyz", "noext", "x.grd"] {
            let path = dir.path().join(name);
            std::fs::write(&path, surfer_grid()).unwrap();
            let path = path.to_str().unwrap();
            assert_refused(&allowing(named, || opens(path)), "GSBG", name);
            assert_eq!(allowing(&format!("{named},GSBG"), || opens(path)), opened("GSBG"), "{name}");
            let values = allowing(&format!("{named},GSBG"), || crate::open_raster(path)).unwrap().raster.data.to_f64_vec();
            assert_eq!(values.iter().sum::<f64>(), 4950.0, "{name}");
        }
    }

    /// ENVI and EHdr data files are found by the header beside them (`name.hdr`): under Imagine's
    /// `.img` (`e.img` with an ENVI header was opened as ENVI under an allow-list of HFA alone),
    /// and under each other's names, they open only with their own driver allowed.
    #[test]
    fn labelled_raw_rasters_open_only_with_their_own_driver_allowed() {
        let envi = "ENVI\nsamples = 10\nlines = 10\nbands = 1\nheader offset = 0\ndata type = 1\ninterleave = bsq\nbyte order = 0\n";
        let ehdr = "ncols 10\nnrows 10\nnbands 1\nnbits 8\nbyteorder I\nlayout bil\n";
        let dir = tempfile::tempdir().unwrap();
        for (data, header, driver, named) in [
            ("e.img", envi, "ENVI", "HFA,EHdr"),
            ("h.img", ehdr, "EHdr", "HFA,ENVI"),
            ("b.bil", envi, "ENVI", "EHdr"),
            ("d.dat", ehdr, "EHdr", "ENVI"),
        ] {
            let path = dir.path().join(data);
            std::fs::write(&path, (0..100u8).collect::<Vec<u8>>()).unwrap();
            std::fs::write(path.with_extension("hdr"), header).unwrap();
            let path = path.to_str().unwrap();
            assert_refused(&allowing(named, || opens(path)), driver, data);
            assert_eq!(allowing(&format!("{named},{driver}"), || opens(path)), opened(driver), "{data}");
            let values = allowing(&format!("{named},{driver}"), || crate::open_raster(path)).unwrap().raster.data.to_f64_vec();
            assert_eq!(values.iter().sum::<f64>(), 4950.0, "{data}");
        }
    }

    /// The formats terrio reads by their content under a name of no raster driver (HDF5, netCDF,
    /// GRIB) or under any name (a Zarr store's directory) open only with their driver allowed,
    /// where the first bytes the open judges show another format (a TIFF's signature before an
    /// HDF5 user block, or before a GRIB message within the first kilobyte), or none (a directory).
    #[cfg(all(feature = "netcdf-hdf5", feature = "grib", feature = "zarr"))]
    #[test]
    fn formats_found_by_content_open_only_with_their_driver_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path.to_str().unwrap().to_string()
        };
        // A Zarr store in a directory named for GTiff.
        let cfg = crate::raster::RasterConfig {
            cols: 4,
            rows: 3,
            bands: 1,
            x_min: 10.0,
            y_min: 47.0,
            cell_size: 0.5,
            data_type: crate::raster::DataType::U8,
            ..Default::default()
        };
        let raster = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8((0..12).collect())).unwrap();
        let store = dir.path().join("s.zarr");
        crate::write_raster(&raster, store.to_str().unwrap(), &Default::default()).unwrap();
        let zarr = dir.path().join("z.tif");
        std::fs::rename(&store, &zarr).unwrap();
        let zarr = zarr.to_str().unwrap();
        assert_refused(&allowing("GTiff", || opens(zarr)), "Zarr", "a Zarr store named z.tif");
        assert_eq!(allowing("GTiff,Zarr", || opens(zarr)), opened("Zarr"));
        // A GRIB message after a TIFF's signature, named for no driver; a GRIB file so named.
        let grib = at("g", &polyglot(b"II*\0", 100, b"GRIB\0\0\0\x02"));
        let real = at("r", &std::fs::read("tests/data/grib/simple.grib2").unwrap());
        assert_refused(&allowing("GTiff", || opens(&grib)), "GRIB", "GRIB after a TIFF signature");
        assert_eq!(allowing("GRIB", || opens(&real)), opened("GRIB"));
        let bytes = |b: Vec<u8>| crate::memory::open_raster_lazy_bytes(b, "g").map(|r| r.driver().name()).map_err(|e| e.to_string());
        assert_refused(&[allowing("GTiff", || bytes(std::fs::read(&grib).unwrap()))], "GRIB", "GRIB bytes");
        assert_eq!(allowing("GRIB", || bytes(std::fs::read(&real).unwrap())), Ok("GRIB"));
        // HDF5 after a 512-byte user block starting as a TIFF, named for no driver.
        let hdf5 = at("h", &polyglot(b"II*\0", 512, b"\x89HDF\r\n\x1a\n"));
        let [whole, _, public, _] = allowing("GTiff", || opens(&hdf5));
        assert_refused(&[whole, public], "HDF5", "HDF5 after a user block");
        let netcdf4 = std::fs::read("tests/data/netcdf_bands/axes.nc").unwrap();
        let n = at("n", &netcdf4);
        assert_eq!(allowing("HDF5", || crate::open_raster(&n).map(|d| d.driver.name()).map_err(|e| e.to_string())), Ok("HDF5"));
        // A netCDF-4 file (HDF5) under one of netCDF's extensions that no raster driver names.
        let nc3 = at("x.nc3", &netcdf4);
        let [whole, _, public, _] = allowing("HDF5", || opens(&nc3));
        assert_refused(&[whole, public], "netCDF", "netCDF-4 named x.nc3");
        let opened = allowing("HDF5,netCDF", || crate::open_raster(&nc3).map(|d| d.driver.name()).map_err(|e| e.to_string()));
        assert_eq!(opened, Ok("netCDF"));
    }

    /// With `TERRIO_WBRASTER_FALLBACK=YES`, `wbraster` detects a file named for no raster driver by
    /// its content (a CSF raster's, written as `.map`) where `sniff` sees nothing: the format it
    /// finds is read only if its driver is allowed.
    #[test]
    fn the_wbraster_fallback_reads_only_allowed_drivers() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::raster::RasterConfig {
            cols: 4,
            rows: 3,
            bands: 1,
            x_min: 10.0,
            y_min: 47.0,
            cell_size: 0.5,
            data_type: crate::raster::DataType::F32,
            ..Default::default()
        };
        let data = crate::raster::RasterData::F32((0..12u8).map(f32::from).collect());
        let raster = crate::raster::Raster::from_data_native(cfg, data).unwrap();
        let map = dir.path().join("p.map");
        crate::write_raster(&raster, map.to_str().unwrap(), &Default::default()).unwrap();
        let path = dir.path().join("p.geojson");
        std::fs::rename(&map, &path).unwrap();
        let path = path.to_str().unwrap();
        let open = |drivers: &str| {
            let options = std::collections::HashMap::from([
                ("TERRIO_ALLOWED_DRIVERS".to_string(), Some(drivers.to_string())),
                ("TERRIO_WBRASTER_FALLBACK".to_string(), Some("YES".to_string())),
            ]);
            crate::config::push_scope(options);
            let out = crate::open_raster(path).map(|d| d.driver.name()).map_err(|e| e.to_string());
            crate::config::pop_scope();
            out
        };
        let csf = RasterDriver::for_extension("p.map").unwrap().name();
        assert_refused(&[open("GeoJSON")], csf, "a CSF raster named p.geojson");
        assert_eq!(open(&format!("GeoJSON,{csf}")), Ok(csf));
    }
}

/// A build without the `webp` feature names it for WebP files, read from a path or from memory,
/// and for WebP writes.
#[cfg(all(test, not(feature = "webp"), not(target_family = "wasm")))]
mod webp_disabled_tests {
    #[test]
    fn webp_files_are_refused_by_a_build_without_webp() {
        let disabled = |e: crate::Error| assert!(e.to_string().contains("built without the `webp` feature"), "{e}");
        // The header of a 1 x 1 lossless WebP: refused before it is decoded.
        let bytes = b"RIFF\x1a\0\0\0WEBPVP8L\x0d\0\0\0\x2f\0\0\0\x10\x07\x10\x11\x11\x88\x88\xfe\x07\0".to_vec();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.webp");
        std::fs::write(&path, &bytes).unwrap();
        disabled(crate::open_raster(path.to_str().unwrap()).unwrap_err());
        disabled(crate::memory::open_raster_bytes(bytes, "x.webp").unwrap_err());
        let config = crate::RasterConfig { cols: 1, rows: 1, bands: 3, data_type: crate::DataType::U8, ..Default::default() };
        let raster = crate::Raster::from_data(config, vec![0.0; 3]).unwrap();
        let out = dir.path().join("out.webp");
        disabled(crate::write_raster(&raster, out.to_str().unwrap(), &Default::default()).unwrap_err());
        assert!(!out.exists());
    }
}

/// `APPEND_SUBDATASET` reads GDAL's boolean words without regard to case and without trimming:
/// only `YES`, `TRUE`, `ON` and `1` keep the rasters of the file already there; anything else (an
/// unknown, empty or padded value included) writes the file anew.
#[cfg(all(test, feature = "netcdf-hdf5"))]
mod append_subdataset_tests {
    use crate::{DataType, RasterConfig, RasterDataset, RasterWriteOptions};

    #[test]
    fn append_subdataset_reads_gdal_words_untrimmed() {
        let cfg = RasterConfig { cols: 3, rows: 2, bands: 1, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::new(crate::Raster::from_data(cfg, vec![1.0; 6]).unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.nc").to_str().unwrap().to_string();
        let write = |group: &str, append: Option<&str>| {
            let creation_options = [("GROUP".to_string(), group.to_string())]
                .into_iter()
                .chain(append.map(|v| ("APPEND_SUBDATASET".to_string(), v.to_string())))
                .collect();
            let options = RasterWriteOptions { creation_options, ..Default::default() };
            crate::write_raster_dataset(&ds, &path, &options).unwrap();
            super::netcdf_rasters_of(&path).unwrap().len()
        };
        for (value, appended) in [
            (Some("YES"), true),
            (Some("true"), true),
            (Some("On"), true),
            (Some("1"), true),
            (Some("NO"), false),
            (Some("0"), false),
            (Some("maybe"), false),
            (Some(""), false),
            (Some(" YES"), false),
            (Some("YES "), false),
            (None, false),
        ] {
            assert_eq!(write("/first", None), 1);
            assert_eq!(write("/second", value), if appended { 2 } else { 1 }, "{value:?}");
        }
    }
}

/// A netCDF variable or an HDF5 dataset of a remote file is read in place: the open and a window
/// fetch the ranges they need, not the file, and give the values of the same file on disk.
#[cfg(all(test, feature = "netcdf-hdf5", remote))]
mod remote_range_tests {
    use crate::raster::RasterData;
    use crate::{DataType, LazyRaster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

    #[test]
    fn a_remote_netcdf_or_hdf5_variable_is_read_by_range() {
        let _serial = crate::http::cache_test_guard();
        let size = 2048;
        let cfg = RasterConfig {
            cols: size,
            rows: size,
            bands: 1,
            cell_size: 10.0,
            x_min: 500_000.0,
            y_min: 4_000_000.0,
            nodata: -9999.0,
            data_type: DataType::F32,
            crs: crate::crs::SpatialRef::from_epsg(32631).unwrap().to_crs_info(),
            ..Default::default()
        };
        // Values that deflate does not shrink to nothing.
        let values = (0..size * size).map(|i| ((i as u64 * 2_654_435_761) >> 7) as f64 % 1000.0).collect();
        let ds = RasterDataset::new(crate::Raster::from_data_native(cfg, RasterData::from_f64_vec(DataType::F32, values)).unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        let window = Window { x: 100, y: 200, width: 64, height: 4 };
        // Classic, contiguous netCDF-4 and chunked, deflated netCDF-4: each also named as HDF5.
        for (name, format, compression) in [("classic", "NC", None), ("contiguous", "NC4", None), ("chunked", "NC4C", Some("DEFLATE"))] {
            let path = dir.path().join(format!("{name}.nc")).to_str().unwrap().to_string();
            let options = RasterWriteOptions {
                driver: Some(crate::formats::RasterDriver::NetCDF),
                compression: compression.map(Into::into),
                creation_options: vec![("FORMAT".into(), format.into())],
                ..Default::default()
            };
            crate::write_raster_dataset(&ds, &path, &options).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let file_size = bytes.len();
            let variable = crate::drivers::netcdf::data_variable_paths(std::path::Path::new(&path)).unwrap().remove(0);
            let (base, seen) = crate::http::test_server(bytes);
            let fetched = || {
                std::mem::take(&mut *seen.lock().unwrap())
                    .iter()
                    .map(|r| {
                        let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                        b.parse::<usize>().unwrap().min(file_size - 1) + 1 - a.parse::<usize>().unwrap()
                    })
                    .sum::<usize>()
            };
            let h5 = format != "NC";
            for (driver, url) in [("NETCDF", format!("{base}/{name}.nc")), ("HDF5", format!("{base}/{name}.h5"))] {
                if driver == "HDF5" && !h5 {
                    continue;
                }
                let selector =
                    |u: &str| if driver == "HDF5" { format!("HDF5:\"{u}\"://{variable}") } else { format!("NETCDF:\"{u}\":{variable}") };
                let local = if driver == "HDF5" {
                    let copy = dir.path().join(format!("{name}.h5")).to_str().unwrap().to_string();
                    std::fs::copy(&path, &copy).unwrap();
                    copy
                } else {
                    path.clone()
                };
                // The variable named, and the file alone (its first variable).
                for (local, url) in [(selector(&local), selector(&url)), (local.clone(), url.clone())] {
                    let want = LazyRaster::open(&local).unwrap().read_window(window, &WindowOptions::default()).unwrap();
                    fetched();
                    let mut got = LazyRaster::open(&url).unwrap();
                    let opened = fetched();
                    let read = got.read_window(window, &WindowOptions::default()).unwrap();
                    let windowed = fetched();
                    assert_eq!(read.raster.data.to_f64_vec(), want.raster.data.to_f64_vec(), "{url}");
                    assert_eq!((read.geo_transform(), read.nodata()), (want.geo_transform(), want.nodata()), "{url}");
                    assert!(
                        opened + windowed < file_size / 2,
                        "{url}: the open fetched {opened} and a window {windowed} bytes of a {file_size}-byte file"
                    );
                }
            }
        }
    }

    /// Catches a window of a remote file read after the file changed on its server decoded under
    /// the metadata of the version it opened: the read fails, and a raster opened afterwards reads.
    #[test]
    fn a_window_read_after_its_remote_file_changed_fails() {
        let _serial = crate::http::cache_test_guard();
        crate::http::clear_cache();
        let size = 1024;
        let cfg = RasterConfig { cols: size, rows: size, bands: 1, data_type: DataType::F32, ..Default::default() };
        let values = (0..size * size).map(|i| (i % 1000) as f64).collect();
        let ds = RasterDataset::new(crate::Raster::from_data_native(cfg, RasterData::from_f64_vec(DataType::F32, values)).unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.nc").to_str().unwrap().to_string();
        let options = RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::NetCDF),
            creation_options: vec![("FORMAT".into(), "NC4".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, &path, &options).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // A weak validator: the server answers ranges of the new version, without `If-Range`.
        let (base, served) = crate::http::tests::serve_versioned(bytes.clone(), "W/\"1\"");
        let url = format!("{base}/c.nc");
        let mut opened = LazyRaster::open(&url).unwrap();
        opened.read_window(Window { x: 0, y: 0, width: 16, height: 16 }, &WindowOptions::default()).unwrap();
        served.replace(bytes, "W/\"2\"");
        let far = Window { x: 0, y: size - 16, width: 16, height: 16 };
        let error = opened.read_window(far, &WindowOptions::default()).unwrap_err().to_string();
        assert!(error.contains("the file changed on its server"), "{error}");
        LazyRaster::open(&url).unwrap().read_window(far, &WindowOptions::default()).unwrap();
    }

    /// A remote file named for netCDF or HDF5 whose first bytes show another format is refused after
    /// them, as before: one request of at most 16 KiB, not a search for a superblock by range.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_misnamed_remote_file_is_refused_after_its_first_bytes() {
        let _serial = crate::http::cache_test_guard();
        let doc = format!(r#"{{"type":"FeatureCollection","features":[{{"properties":{{"s":"{}"}}}}]}}"#, "x".repeat(4 << 20));
        let (base, seen) = crate::http::test_server(doc.into_bytes());
        for name in ["x.nc", "x.h5", "NETCDF:\"{base}/x.nc\":a", "HDF5:\"{base}/x.h5\"://a"] {
            let url = if name.contains(':') { name.replace("{base}", &base) } else { format!("{base}/{name}") };
            let Err(refusal) = LazyRaster::open(&url) else { panic!("{url}: opened") };
            let message = refusal.to_string();
            assert!(message.contains("not recognized as being in a supported file format"), "{url}: {message}");
            let requests = std::mem::take(&mut *seen.lock().unwrap());
            assert!(requests.len() <= 1, "{url}: {requests:?}");
            assert!(requests.iter().flatten().all(|r| r == "bytes=0-16383"), "{url}: {requests:?}");
        }
    }
}

/// The writers ported from wbraster declare a nodata value only when the dataset has one.
#[cfg(test)]
mod legacy_writer_nodata_tests {
    use crate::formats::RasterDriver;
    use crate::raster::{DataType, Raster, RasterConfig};
    use crate::{RasterDataset, RasterWriteOptions};

    /// Writes `values` as `name`, one row (a column for DTED, its cells an arc-second), with
    /// no nodata value, only the placeholder -9999.
    fn write(dir: &tempfile::TempDir, name: &str, driver: RasterDriver, data_type: DataType, values: [f64; 2]) {
        write_nodata(dir, name, driver, data_type, values, -9999.0, false);
    }

    fn write_nodata(
        dir: &tempfile::TempDir,
        name: &str,
        driver: RasterDriver,
        data_type: DataType,
        values: [f64; 2],
        nodata: f64,
        declared: bool,
    ) {
        let (cols, rows) = if driver == RasterDriver::DTED { (1, 2) } else { (2, 1) };
        let cell_size = if driver == RasterDriver::DTED { 1.0 / 3600.0 } else { 1.0 };
        let cfg = RasterConfig { cols, rows, cell_size, nodata, data_type, ..Default::default() };
        let ds = RasterDataset::with_driver(Raster::from_data(cfg, values.to_vec()).unwrap(), driver, declared);
        let options = RasterWriteOptions { driver: Some(driver), ..Default::default() };
        crate::write_raster_dataset(&ds, dir.path().join(name).to_str().unwrap(), &options).unwrap();
    }

    fn bytes(dir: &tempfile::TempDir, name: &str) -> Vec<u8> {
        std::fs::read(dir.path().join(name)).unwrap()
    }

    /// The nodata value and its flag in `hdr.adf`, the two cells, and the minimum in `sta.adf`.
    fn aig() -> (Vec<u8>, Vec<u8>, f64) {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "hdr.adf", RasterDriver::AIG, DataType::F32, [-9999.0, 1.5]);
        let min = f64::from_be_bytes(bytes(&dir, "sta.adf")[..8].try_into().unwrap());
        (bytes(&dir, "hdr.adf")[40..50].to_vec(), bytes(&dir, "w001001.adf")[8..].to_vec(), min)
    }

    /// The two elevations of the column, south first.
    fn dted() -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.dt1", RasterDriver::DTED, DataType::F32, [-9999.0, 5.0]);
        bytes(&dir, "a.dt1")[3436..3440].to_vec()
    }

    /// The header's minimum and the two cells.
    fn pcraster(data_type: DataType, values: [f64; 2]) -> (Vec<u8>, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.map", RasterDriver::PCRaster, data_type, values);
        let map = bytes(&dir, "a.map");
        (map[68..76].to_vec(), map[256..].to_vec())
    }

    fn grass() -> String {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.txt", RasterDriver::GRASSASCIIGrid, DataType::F32, [-9999.0, 1.5]);
        String::from_utf8(bytes(&dir, "a.txt")).unwrap()
    }

    const CELLS_BE: [u8; 8] = [0xC6, 0x1C, 0x3C, 0x00, 0x3F, 0xC0, 0x00, 0x00];

    #[test]
    fn aig_keeps_an_undeclared_placeholder_as_a_value() {
        let (header, cells, min) = aig();
        assert_eq!(header[8..], [0, 0]);
        assert_eq!((cells.as_slice(), min), (&CELLS_BE[..], -9999.0));
    }

    /// The placeholder is 0 for unsigned results of operations such as `translate`.
    #[test]
    fn a_zero_is_kept_when_it_is_only_the_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        for (name, driver) in [
            ("hdr.adf", RasterDriver::AIG),
            ("a.dt1", RasterDriver::DTED),
            ("a.map", RasterDriver::PCRaster),
            ("a.txt", RasterDriver::GRASSASCIIGrid),
        ] {
            write_nodata(&dir, name, driver, DataType::F32, [0.0, 5.0], 0.0, false);
        }
        assert_eq!(bytes(&dir, "hdr.adf")[48..50], [0, 0]);
        assert_eq!(bytes(&dir, "sta.adf")[..8], 0f64.to_be_bytes());
        assert_eq!(bytes(&dir, "a.dt1")[3436..3440], [0x00, 0x05, 0x00, 0x00]);
        assert_eq!(bytes(&dir, "a.map")[256..260], [0; 4]);
        assert!(!String::from_utf8(bytes(&dir, "a.txt")).unwrap().contains("null"));
    }

    /// Float32 holds -9999.9 as -9999.900390625: the cells and the nodata value still match.
    #[test]
    fn a_declared_nodata_value_that_float32_rounds_is_matched() {
        let dir = tempfile::tempdir().unwrap();
        for (name, driver) in [
            ("hdr.adf", RasterDriver::AIG),
            ("a.dt1", RasterDriver::DTED),
            ("a.map", RasterDriver::PCRaster),
            ("a.txt", RasterDriver::GRASSASCIIGrid),
        ] {
            write_nodata(&dir, name, driver, DataType::F32, [-9999.9, 5.0], -9999.9, true);
        }
        assert_eq!(bytes(&dir, "hdr.adf")[40..48], (-9999.900390625f64).to_be_bytes());
        assert_eq!(bytes(&dir, "hdr.adf")[48..50], [1, 0]);
        assert_eq!(bytes(&dir, "sta.adf")[..8], 5f64.to_be_bytes());
        assert_eq!(bytes(&dir, "a.dt1")[3436..3440], [0x00, 0x05, 0xFF, 0xFF]);
        let map = bytes(&dir, "a.map");
        assert_eq!((&map[68..72], &map[256..260]), (&5f32.to_le_bytes()[..], &[0xFF; 4][..]));
        assert!(String::from_utf8(bytes(&dir, "a.txt")).unwrap().ends_with("null: -9999.9\ntype: float\n-9999.9 5\n"));
    }

    /// Esri Binary Grids hold Float32 cells whatever the raster's type.
    #[test]
    fn a_declared_nodata_value_reads_back_as_its_cells() {
        let fallback = [("TERRIO_WBRASTER_FALLBACK", "YES")];
        for (name, driver) in [("hdr.adf", RasterDriver::AIG), ("a.map", RasterDriver::PCRaster), ("a.txt", RasterDriver::GRASSASCIIGrid)] {
            for data_type in [DataType::F32, DataType::F64] {
                for nodata in [0.1, -9999.0, -9999.9, -3.4028235e38, f64::from(f32::MIN)] {
                    let dir = tempfile::tempdir().unwrap();
                    write_nodata(&dir, name, driver, data_type, [nodata, 5.0], nodata, true);
                    let path = dir.path().join(name);
                    let ds = crate::config::with_options(&fallback, || crate::open_raster(path.to_str().unwrap()).unwrap());
                    let label = format!("{} {data_type:?} {nodata}", driver.name());
                    let (declared, cell) = (ds.nodata().unwrap(), ds.raster.data.get_f64(0));
                    assert!(declared == cell || declared.is_nan() && cell.is_nan(), "{label}: {declared} and {cell}");
                    assert_eq!(ds.raster.data.get_f64(1), 5.0, "{label}");
                }
            }
        }
    }

    /// As GDAL 3.13.3 reads them: a void is -32767, the nodata value.
    #[test]
    fn dted_voids_read_back_as_the_nodata_value() {
        let dir = tempfile::tempdir().unwrap();
        for void in [-9999.0, f64::NAN] {
            write_nodata(&dir, "a.dt1", RasterDriver::DTED, DataType::F32, [void, 5.0], -9999.0, true);
            let ds = crate::open_raster(dir.path().join("a.dt1").to_str().unwrap()).unwrap();
            assert_eq!(ds.nodata(), Some(-32767.0));
            assert_eq!([ds.raster.data.get_f64(0), ds.raster.data.get_f64(1)], [-32767.0, 5.0], "{void}");
            let read = ds.read_window_f64(crate::Window::full(1, 2), &Default::default()).unwrap();
            assert!(read[0].is_nan() && read[1] == 5.0, "{void}: {read:?}");
        }
    }

    #[test]
    fn a_nodata_value_beyond_float32_is_not_written_as_infinity() {
        let dir = tempfile::tempdir().unwrap();
        write_nodata(&dir, "a.txt", RasterDriver::GRASSASCIIGrid, DataType::F32, [f64::INFINITY, 5.0], 1e39, true);
        let text = String::from_utf8(bytes(&dir, "a.txt")).unwrap();
        let null = text.lines().find_map(|line| line.strip_prefix("null: ")).unwrap();
        assert_eq!(null.parse(), Ok(1e39));
    }

    #[test]
    fn dted_keeps_an_undeclared_placeholder_as_an_elevation() {
        assert_eq!(dted(), [0x00, 0x05, 0xA7, 0x0F]);
    }

    #[test]
    fn pcraster_keeps_an_undeclared_placeholder_as_a_value() {
        let (min, cells) = pcraster(DataType::F32, [-9999.0, 1.5]);
        assert_eq!(cells, [0x00, 0x3C, 0x1C, 0xC6, 0x00, 0x00, 0xC0, 0x3F]);
        assert_eq!(min[..4], (-9999.0f32).to_le_bytes());
    }

    #[test]
    fn pcraster_writes_an_undeclared_nan_as_its_missing_value() {
        for (data_type, size) in [(DataType::F32, 4), (DataType::F64, 8)] {
            let (_, cells) = pcraster(data_type, [f64::NAN, 1.5]);
            assert_eq!(cells[..size], vec![0xFF; size], "{data_type:?}");
        }
    }

    const GRASS_HEADER: &str = "north: 1\nsouth: 0\neast: 2\nwest: 0\nrows: 1\ncols: 2\n";

    #[test]
    fn grass_ascii_has_no_null_line_for_an_undeclared_placeholder() {
        assert_eq!(grass(), format!("{GRASS_HEADER}type: float\n-9999 1.5\n"));
    }

    #[test]
    fn aig_and_grass_ascii_preserve_absent_nodata_on_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = [("TERRIO_WBRASTER_FALLBACK", "YES")];
        for (name, driver) in [("hdr.adf", RasterDriver::AIG), ("a.txt", RasterDriver::GRASSASCIIGrid)] {
            write_nodata(&dir, name, driver, DataType::F32, [-9999.0, 5.0], 0.0, false);
            let path = dir.path().join(name);
            let ds = crate::config::with_options(&fallback, || crate::open_raster(path.to_str().unwrap()).unwrap());
            assert_eq!(ds.nodata(), None, "{}", driver.name());
            let read = ds.read_window_f64(crate::Window::full(2, 1), &Default::default()).unwrap();
            assert_eq!(read, [-9999.0, 5.0], "{}", driver.name());
        }
    }

    #[test]
    fn legacy_aaigrid_fallback_preserves_absent_nodata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.txt");
        std::fs::write(&path, "ncols 2\nnrows 1\nxllcorner 0\nyllcorner 0\ncellsize 1\n-9999 5\n").unwrap();
        let fallback = [("TERRIO_WBRASTER_FALLBACK", "YES")];
        let ds = crate::config::with_options(&fallback, || crate::open_raster(path.to_str().unwrap()).unwrap());
        assert_eq!(ds.nodata(), None);
        let read = ds.read_window_f64(crate::Window::full(2, 1), &Default::default()).unwrap();
        assert_eq!(read, [-9999.0, 5.0]);
    }
}
