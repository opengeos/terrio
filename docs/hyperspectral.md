# Hyperspectral data I/O

Terrio provides pure-Rust hyperspectral data I/O behind the `hyperspectral` Cargo feature (enabled by default in the Rust crate, CLI, Python wheels, and full `terrio-js`, and omitted from minimal Rust builds and `terrio-js/core`). It is designed as a drop-in data I/O engine for [HyperCoast](https://github.com/opengeos/HyperCoast) and general imaging spectroscopy workflows, without requiring `h5py`, `h5netcdf`, `netCDF4`, `rasterio`, `rioxarray`, or GDAL.

## Supported sensors

| Sensor | Input formats | Georeferencing | Wavelength source |
| --- | --- | --- | --- |
| **EMIT** | NetCDF-4 (`.nc`, local or remote HTTP/S3/GCS/Azure) | Pure-Rust GLT orthorectification to EPSG:4326 (or native 2-D swath with `ortho=False`) | `/sensor_band_parameters/wavelengths`, `fwhm`, `good_wavelengths` |
| **PACE OCI** | NetCDF-4 (`.nc`, L2 AOP and BGC) | 2-D curvilinear `latitude`/`longitude` swath | `/sensor_band_parameters/wavelength_3d` (3-D variables like `Rrs`) or single band (2-D variables like `chlor_a`) |
| **NEON AOP** | HDF5 (`.h5`, `.hdf5`) | Projected grid from `Coordinate_System` (`EPSG Code` / `Coordinate_System_String` + `Map_Info`) | `Reflectance/Metadata/Spectral_Data/Wavelength` and `FWHM` |
| **PRISMA L2D** | HDF-EOS5 (`.he5`) | Projected UTM grid from `Product_ULcorner_*`/`Product_LRcorner_*` + `Epsg_Code` | Merged VNIR + SWIR `List_Cw_Vnir`/`List_Cw_Swir` sorted ascending, scaled from `L2Scale*Min`/`Max` |
| **Planet Tanager** | HDF5 (`.h5`, `basic_*` and `ortho_*` radiance/SR) | 2-D swath or projected grid | `eo:bands` from sibling STAC JSON, inline `stac_item_json`, optional `stac_url`, or explicit `wavelengths` |
| **AVIRIS** | ENVI (`.hdr` + binary) or AVIRIS-3/5 NetCDF-4 (`.nc`) | Projected or geographic grid | ENVI `.hdr` `wavelength`/`fwhm`/`bbl` or NetCDF `wavelength` coordinate |
| **EnMAP** | GeoTIFF / COG with companion `*METADATA.xml` | Projected grid from GeoTIFF | XML `<wavelengthCenterOfBand>` and `<fwhmOfBand>` |
| **DESIS** | GeoTIFF / COG | Projected grid from GeoTIFF | GeoTIFF band metadata or embedded 235-band DESIS wavelength table |
| **Wyvern** | GeoTIFF / COG | Projected grid from GeoTIFF | Band descriptions (`Band_<nm>`) or embedded 23-band / 31-band Dragonette tables |

## Lazy execution model

Opening a `SpectralCube` reads only file headers, sensor metadata, wavelength arrays, and coordinate/GLT metadata. Pixel payloads stay lazy across:

- Band selection (`select_band_indices`, `select_wavelengths`, `select_wavelength_range`)
- Spatial cropping (`crop_bbox`), which crops an EMIT GLT before orthorectification so only the intersecting source swath window is read
- Point and pixel extraction (`extract_pixel`, `extract_point`)
- Remote NetCDF-4/HDF5 and COG sources over HTTP(S), S3, GCS, and Azure via range requests

Sensor auto-detection is best-effort (inspecting HDF5/NetCDF group layout first, then filename tokens and raster metadata); pass `sensor` explicitly when filenames or layouts are non-standard. Curvilinear swath cubes (such as PACE OCI or unorthorectified EMIT/Tanager) export to NetCDF-4 or Zarr with their 2-D `latitude`/`longitude` arrays; `to_raster` / `write_raster` returns `Unsupported` for swath cubes rather than writing an unprojected identity grid. EnMAP GeoTIFFs without a declared nodata tag default to `0.0` (matching HyperCoast).

## Python API

PyPI wheels include the `hyperspectral` feature by default, so `pip install terrio` provides both the low-level `SpectralCube` API and the `terrio.hyperspectral` module with xarray integration:

```python
import terrio
from terrio import hyperspectral as hs

# Auto-detect sensor and inspect metadata without reading pixels
cube = hs.open("EMIT_L2A_RFL_001_20240101.nc")
print(cube.sensor, cube.shape, cube.crs)

# Lazy wavelength selection and spatial crop
rgb = (
    cube
    .select_wavelengths([650.0, 560.0, 470.0], method="nearest")
    .crop_bbox(-118.2, 34.0, -118.0, 34.2)
)
arr = rgb.read()  # float32 NumPy array of shape (3, rows, cols)

# Extract a single spectral signature at (lat, lon)
profile = cube.extract_point(34.1, -118.1)

# Export directly to GeoTIFF/COG, NetCDF-4, or Zarr
rgb.write_raster("emit_rgb_cog.tif", driver="COG", compress="DEFLATE")
rgb.write_netcdf("emit_rgb.nc")
rgb.write_zarr("emit_rgb.zarr")

# Convert to a lazy xarray.Dataset with HyperCoast conventions
ds = hs.to_xarray(cube)  # dims: (latitude, longitude, wavelength) with .terrio CRS
```

Sensor-specific convenience helpers mirror HyperCoast's signatures: `read_emit`, `read_pace`, `read_neon`, `read_prisma`, `read_tanager`, `read_aviris`, `read_enmap`, `read_desis`, `read_wyvern`, `extract_spectrum`, `to_image`, and `to_netcdf`.

## Command line

The CLI and MCP server expose three hyperspectral commands:

```sh
# Inspect sensor, shape, CRS, and wavelength range
terrio hsinfo EMIT_L2A_RFL_001.nc --json

# Extract a spectral profile at a WGS 84 coordinate (JSON or CSV)
terrio hsextract EMIT_L2A_RFL_001.nc --lat 34.1 --lon -118.1 --csv

# Export selected wavelengths and a spatial subset to COG, NetCDF-4, or Zarr
terrio hsexport EMIT_L2A_RFL_001.nc rgb_cog.tif \
    --wavelengths 650,560,470 --bbox -118.2,34.0,-118.0,34.2 --format COG --compress DEFLATE
```

`hsinfo` and `hsextract` are marked read-only in `terrio mcp`.

## Rust API

```rust
use terrio::hyperspectral::{OpenOptions, WavelengthMethod, open};

let cube = open("EMIT_L2A_RFL_001.nc", &OpenOptions::default())?;
let rgb = cube
    .select_wavelengths(&[650.0, 560.0, 470.0], WavelengthMethod::Nearest)?
    .crop_bbox(-118.2, 34.0, -118.0, 34.2)?;
let pixels = rgb.read_f32()?; // [bands, rows, cols]
```

To build `terrio` without hyperspectral support:

```toml
terrio = { version = "0.11", default-features = false, features = ["geotiff"] }
```

To enable only the hyperspectral feature and its `netcdf-hdf5` dependency:

```toml
terrio = { version = "0.11", default-features = false, features = ["hyperspectral"] }
```

## JavaScript / WebAssembly

In the full `terrio-js` module (`terrio-js/core` omits `hyperspectral` to keep the core bundle small):

```js
import { openHyperspectral } from "terrio-js";

const cube = openHyperspectral(bytes, "EMIT_L2A_RFL_001.nc");
console.log(cube.sensor, cube.shape, cube.wavelengthsNm);
const sub = cube.selectWavelengths([650, 560, 470]);
const data = sub.read(); // Float32Array
const profile = cube.extractPoint(34.1, -118.1);
const geotiff = sub.toGeotiffBytes();
```
