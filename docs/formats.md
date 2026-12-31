# Formats

Drivers are named as GDAL names them, so `-f GTiff` or `-f "ESRI Shapefile"` mean the same in
terrio. `terrio formats` prints this list.

Builds with the optional `gdal` feature also open every format GDAL reads, and write rasters with
GDAL's drivers (the formats marked * are written that way): see
[the GDAL backend](gdal.md#the-optional-gdal-backend).

## ECW and MrSID

terrio does not read ECW (`.ecw`) or MrSID (`.sid`) rasters. Both are proprietary formats that
need their vendor's SDK, which terrio does not include. Convert them to GeoTIFF first, with
software that includes the SDK, such as a GDAL build with the `ECW` or `MrSID` driver:

```sh
gdalinfo --formats | grep -iE "ecw|mrsid"   # whether this GDAL build has the driver
gdal_translate -of COG image.ecw image.tif
```

Most packaged GDAL builds do not have these drivers. A terrio built with the `gdal` feature against a
GDAL build that has them opens the files directly.

## Rasters

| Name | Format | Read | Write | Extensions |
|---|---|---|---|---|
| GTiff | GeoTIFF, BigTIFF | ✓ | ✓ | tif, tiff |
| COG | Cloud Optimized GeoTIFF | ✓ | ✓ | tif, tiff |
| JP2 | JPEG 2000 | ✓ | ✓ | jp2, j2k |
| Zarr | Zarr v2 and v3, GeoZarr (`spatial:`, `proj:`, `multiscales`); Icechunk repositories (read only) | ✓ | ✓ | zarr |
| netCDF | netCDF classic and netCDF-4 (groups included); writes CDF-1/2/5 and netCDF-4 | ✓ | ✓ | nc, nc4, cdf |
| HDF5 | HDF5 datasets, as GDAL's HDF5 driver reads them | ✓ | | h5, hdf5, he5 |
| HDF4 | HDF4 and HDF-EOS2 grids, swaths, datasets and images (MODIS), as GDAL's HDF4 driver reads them | ✓ | | hdf (by content) |
| GRIB | GRIB editions 1 and 2, as GDAL's GRIB driver reads them | ✓ | ✓ | grb, grb2, grib, grib2 |
| HFA | ERDAS Imagine (written with the `gdal` feature) | ✓ | ✓* | img |
| GPKG | GeoPackage tiles and gridded coverages | ✓ | ✓ | gpkg |
| PMTiles | PMTiles v3 raster tiles (PNG, JPEG, WebP; AVIF read) | ✓ | ✓ | pmtiles |
| MBTiles | MBTiles raster tiles (PNG, JPEG, WebP; AVIF read) | ✓ | ✓ | mbtiles |
| VRT | GDAL Virtual Raster | ✓ | ✓ | vrt |
| GTI | Indexed raster catalogs, local GeoPackage/FlatGeobuf footprints with lazy local/remote tiles | ✓ | | gti, gti.gpkg, gti.fgb, GTI: |
| STACIT | Mosaics of STAC items' assets (`STACIT:"search or items":asset=name`) | ✓ | | |
| STACTA | STAC items with tiled assets (`item.json`, `STACTA:"item.json":asset:tile_matrix_set`) | ✓ | | json |
| ENVI | ENVI labelled raster | ✓ | ✓ | envi, hdr, dat, bsq, bip |
| EHdr | Esri .hdr labelled (BIL, FLT) | ✓ | ✓ | bil, flt |
| AAIGrid | Esri ASCII grid | ✓ | ✓ | asc |
| AIG | Esri binary grid | ✓ | ✓ | adf |
| GRASSASCIIGrid | GRASS ASCII raster | ✓ | ✓ | |
| GSBG | Surfer grid | ✓ | ✓ | grd |
| PCRaster | PCRaster | ✓ | ✓ | map |
| SAGA | SAGA binary grid | ✓ | ✓ | sdat, sgrd |
| RST | Idrisi / TerrSet | ✓ | ✓ | rst, rdc |
| ERS | ER Mapper | ✓ | ✓ | ers |
| PNG | PNG with world file | ✓ | ✓ | png |
| JPEG | JPEG with world file | ✓ | ✓ | jpg, jpeg |
| WEBP | WebP with world file | ✓ | ✓ | webp |
| XYZ | XYZ ASCII grid | ✓ | ✓ | xyz |
| DTED | DTED elevation | ✓ | ✓ | dt0, dt1, dt2 |
| SRTMHGT | SRTM HGT tiles (`N37W120.hgt`, zipped or not; NASADEM `.hgts`, `.err`, `.img`, `.num` and water body `.raw`, `.swb` read) | ✓ | ✓ | hgt |

PNG, JPEG and WebP files are written with a world file (`.wld`) and the CRS in a `.aux.xml`
sidecar. JPEG files are written as GDAL's JPEG driver writes them: one band as grayscale, three as
YCbCr with 4:2:0 chroma subsampling (each 2 x 2 block's chroma averaged, as libjpeg averages it),
quantized at the `QUALITY` creation option (1 to 100, default 75) as libjpeg scales its tables,
with optimized Huffman tables. JPEG `QUALITY` accepts a complete finite number, allowing
surrounding whitespace and scientific notation. Values outside 1 to 100 and malformed text
are refused; valid fractional values are truncated for the integer encoder. The same validation
applies to MBTiles/PMTiles `QUALITY`. GeoTIFF/COG JPEG `QUALITY` and `JPEG_QUALITY`
retain their integer-only syntax: decimal and exponent spellings are refused there.
Other data types are rounded and saturated to Byte, with a warning naming the declared and the
written type, as GDAL warns before converting a type it cannot write; GDAL's 4-band (CMYK) and
12-bit JPEGs are not written (GDAL 3.13.3 writes Int16 and UInt16 as 12-bit, UInt16 with no type
warning). WebP files hold 3 (RGB) or 4 (RGBA) Byte bands of at most
16383 x 16383 pixels, as GDAL's WEBP driver requires. With no lossy options, files are
lossless, every sample kept, including RGB under fully transparent pixels. `LOSSLESS=NO`
or `QUALITY` without `LOSSLESS=YES` selects lossy VP8 encoding; `QUALITY` ranges from 0 to
100 (default 75). Explicit `LOSSLESS=YES` overrides quality. Alpha is kept exactly, including
in lossy output. `LOSSLESS` accepts YES/NO, TRUE/FALSE, ON/OFF and 1/0, in any case;
unrecognized values are refused, like GeoTIFF's `WEBP_LOSSLESS` (stricter than GDAL's parser).
The standalone default is lossless; GeoTIFF WebP tiles instead default to lossy. Whitespace
around `LOSSLESS` is ignored. Alpha in lossy files is compressed losslessly when that is
smaller, with raw storage as a fallback (one byte per pixel, plus ALPH headers and padding).
An alpha band that is opaque everywhere is left out, so the file reads back
as 3 bands. Both encoders are pure Rust; the lossy encoder is shared with GeoTIFF WebP tiles.
Its size and PSNR at a given quality differ from GDAL's libwebp. `EXACT` (0 or 1) is validated
but does not change encoding: lossless output always keeps transparent RGB, and lossy RGB
is approximate even under transparent pixels. Other libwebp tuning options remain ignored.
WebP files are read lossless or lossy, as 3 bands, or 4 with an alpha channel.

PNG image data is compressed at the `ZLEVEL` creation option, the Deflate level, from 1 (the
least effort) to 9 (the most), 6 by default; another value is refused. PNG holds Byte and UInt16
bands: Int8 is written as Byte and other types as UInt16, rounded and saturated, with a warning
naming the declared and the written type. GDAL 3.13.3 warns too, but writes those types as Byte.

Non-interlaced PNG and 1- or 3-component 8-bit Huffman baseline, extended sequential or
progressive JPEG files with integer component sampling ratios are read lazily by rows through
`LazyRaster::open` (and `open_raster_lazy_bytes`), so working memory follows the image width and
the rows a read decodes rather than the full image. PNG decodes one scanline at a time, except
that a band-subset read of a multi-band PNG keeps the strip's scanlines, for every band, so that
reading its other bands does not decode it again: at most 16 MiB per open raster, released when a
later read streams rows past the strip (or the stream restarts, or the raster is dropped). A VRT
keeps up to 32 sources open, each with its own cache. A taller strip is decoded row by row. Interlaced (Adam7)
PNGs and JPEGs outside those constraints (4-component CMYK/YCCK baseline or progressive JPEGs,
fractional sampling ratios, 12-bit, arithmetic-coded and lossless JPEGs, and streams whose headers
the lazy parser rejects) are read whole. Lazily read JPEG files expose libjpeg's DCT-scaled 1/2,
1/4 and 1/8 sizes as overviews for each factor where `width / factor >= 128 || height / factor >=
128`, the overview dimensions GDAL 3.13.3 reports. A `.ovr` beside a JPEG replaces those
overviews, as GDAL's JPEG driver prefers external overviews. The `png-jpeg-reads` suite of
`scripts/conformance.py` compares these reads with GDAL's with a tolerance of 0: every sample at
full resolution, by window (forward and backward) and band, and of every overview, on JPEGs with
each chroma sampling, a restart interval, threshold and strip sizes and progressive streams
whose omitted scans make libjpeg smooth blocks, and on PNGs of every colour type and bit depth
(see `docs/testing.md`). It found no difference with GDAL 3.12.1 (libjpeg-turbo 3.1.2).

A raster without a geotransform and without a CRS (`GEOREFERENCED=NO`, which `terrio.rio`,
`translate`, `convert` and pipelines give a source without a geotransform) is written to PNG,
JPEG and WebP without a world file, and to JPEG 2000 without a GeoJP2 box. A world file an earlier
write left at that path is removed after the image is successfully written: world files are named after the
image's stem, so `a.png` and `a.jpg` share `a.wld`. A CRS without a geotransform is written as
before. Every format that keeps a CRS or a nodata value in a `.aux.xml` sidecar (PNG, JPEG, WebP,
JPEG 2000 and the others that write one) also removes a sidecar an earlier write left at that path
when the new raster has neither, after the image is written: the sidecar is named after the whole
file name (`a.png.aux.xml`), and what it holds would be read as the new image's. If stale PAM
metadata cannot be removed, the new output is removed or invalidated before returning the error;
failures to invalidate it are included in the error.

Native TIFF readers limit each decoded tile or strip to 256 MiB by default. A
pixel-interleaved GeoTIFF of many bands can exceed it with ordinary tiles: a 256 x 256 tile
of 1,488 Float32 bands decodes to 390 MB. For trusted files with larger chunks, set the
`TERRIO_TIFF_MAX_CHUNK_BYTES` option to a positive number of bytes, in the environment or an
`Env` scope, for every reader opened without explicit limits (the command line, Python,
`terrio.rio` and `terrio.xarray` included); a raster keeps the limit it was opened with. Size
it to the chunk (tile width x height x bands x bytes per sample for a pixel-interleaved file)
rather than to an unbounded value: a header can declare a chunk up to the limit, and a read
decodes several chunks at once, so it may hold about the limit times the chunks decoded in
parallel, besides the window it returns. In
Rust, use `TiffReadLimits` with `LazyRaster::open_tiff_with_limits`
(or its bytes/sparse counterparts), or `terrio::open_raster_with_tiff_limits` for an
eager read. The override applies to parallel decoders too. It limits decoded chunks;
callers still choose the size of the returned raster/window allocation, which the
check below refuses when the process cannot hold it. The limit
also bounds LERC Deflate/Zstandard inflation and the decoded size declared by
embedded LERC and JPEG headers, before mask or pixel decoding. It is not a cap
on total process memory or the codec's working buffers.

An image stored as one strip (TIFF 6.0 allows it, and an image without `RowsPerStrip` is one)
can decode to more than the limit. A window of such a strip is read by the rows it needs, when
those rows, at the strip's full width and with all of its samples, fit the limit, and the strip
stores whole-byte samples of its type, most significant bit first, as BlackIsZero, RGB or a
palette. Uncompressed rows are read at their offsets in the file. A Deflate, LZW, Zstandard or
PackBits strip is decoded from its start to the window's last row, the rows before the window
dropped as they are decoded. A Zstandard stream is decoded up to its frame's window further, or
to the end of the frame when that comes first, since its decoder hands out bytes only once they
leave that window. Deflate, LZW and Zstandard strips may use horizontal differencing on integer
samples or the floating-point predictor on floating-point ones. The read then holds the window,
up to 8 MiB of stored bytes, 8 MiB of rows (or one row, when a row is larger) and the decoder's
state: about 17 MiB, whatever the strip's size; a row more with the floating-point predictor,
and the frame's window (at most 128 MiB) with Zstandard.

A window near the end of a compressed strip decodes the rows before it, so a compressed strip
is read by rows only when it declares at most four times the limit (1 GiB at the default 256
MiB), and only by a read that decodes at most that much in all, summed over the strips and
bands it reads, each strip from its start to the last row the read needs there: as much as a
window over four chunks at the limit decodes. That bounds the decoding a read does, however few
bytes the strips store. At the default limit, a read of the last pixel of a 1 GiB strip of
zeros, stored in 1 MB of Deflate or 33 KB of Zstandard, takes 0.2 to 0.4 s. A larger compressed
strip, or a read that would decode more, is refused at once, as before; raising the limit
raises the bound. An uncompressed strip is read by rows whatever its size, as nothing of it is
decoded. For files you do not trust, `TERRIO_MAX_DECLARED_BYTES` (below) bounds what a raster
declares further. A nearest-neighbour read smaller than the image reads the rows it samples the
same way, the strip once, holding one row at a time (a row must fit the limit); it decodes a
strip within the limit to its end, as a window does, and reads a strip that a sparse file
leaves out as nodata. A read of the whole strip, a window whose rows do not fit the limit, a
strip whose stored bytes cannot decode to its rows, and a strip of another compression or
layout (WhiteIsZero, YCbCr, CMYK, samples of less than a byte, complex or Float16 samples, or
`FillOrder` 2) are decoded whole, and refused over the limit, as before.

TIFF masks follow the image's own `NewSubfileType` reduced-resolution flag, including a
reduced first image with a reduced mask (flag 5) or a unique legacy mask (flag 4).
GDAL 3.13.3 ignores a first-image flag-5 mask; Terrio deliberately honors it, so masked
reads can differ from GDAL and Rasterio for these files. An unreduced image does not
inherit a reduced mask merely because their dimensions match.

A GeoTIFF read whole (`terrio::open_raster`, a lazy raster's `read`) or by window is refused
with a resource error (Python's `ResourceLimitError`) before its buffer is allocated when the
buffer is more than the memory the process can use (`terrio::usable_memory`: the physical memory,
or less under the memory limit of the process's cgroup or its address-space or resident-set
limit on Linux; under the process and job memory limits of its innermost job object, and its
virtual address space, on Windows; under its address-space limit on macOS); the message gives both
sizes. On other systems, and in WebAssembly, the usable memory is unknown and there is no
physical-memory refusal; allocation arithmetic, address-space checks and explicitly
configured limits still apply. A window that fits is read. The GeoTIFF and COG writers that
`translate`, `convert` and other operations stream their output to keep a row of their blocks of
every band until the row is complete, and hold it twice while a strip is appended to it: a raster
whose row cannot fit is refused when the writer is created, before its rows are gathered. A COG of
a few rows and thousands of bands, whose 512-row tiles hold every band, is
held whole. These checks refuse what cannot fit: a buffer about the size of the usable memory
passes them and can still exhaust it, with what the process holds besides.

`terrio.rio` preserves `ResourceLimitError` when constructing or closing whole and
streaming writers, after cleaning temporary outputs. Other allocation failures
retain their `RasterioIOError` wrapping.

For files you do not trust, two options bound what a raster may declare, whatever its driver:

| Option | Refuses a raster that declares more than |
|---|---|
| `TERRIO_MAX_DECLARED_BYTES` | this many bytes of pixels: width x height x bands x bytes per sample, in the type terrio reads the samples as (8 for GRIB's Float64 bands) |
| `TERRIO_MAX_BANDS` | this many bands (a complex band counts once) |

No read decodes more than its raster declares, so `TERRIO_MAX_DECLARED_BYTES` also bounds what a
read of GeoTIFF strips over the chunk limit decodes by rows, which is at most four times the chunk
limit, `TERRIO_TIFF_MAX_CHUNK_BYTES`, in any case (above).

The CLI and MCP take these limits from the process environment; MCP operators set
them on the server process, so the same admission policy covers every tool call.
See [remote-data limits](remote-data.md) for a CLI example and MCP configuration.

Both are unset by default. Each is a positive integer, set in the environment or in an `Env`
scope (or JavaScript's `pushConfig`/`popConfig`), whose value applies on its thread instead of
the environment's; any other value is an
invalid argument naming the option. A raster they refuse is a resource error naming the option,
raised when it is opened: by `open`, `open_raster`, `open_raster_lazy` and `LazyRaster::open`, the
format constructors (`LazyRaster::open_tiff`, `from_tiff_bytes`, `from_tiff_shared_bytes`,
`from_sparse`, `from_zarr_objects`, `from_tile_archive`, with or without explicit limits), a tile
archive's own opens (`tiles::open_dataset`, `TileArchive::into_dataset`), the opens of bytes in
`terrio::memory`, the VRT opens (pansharpened VRTs included, and `VrtDataset::materialize` before
it reads any source), the catalog opens and the GDAL backend.
The sources a VRT or a catalog opens are rasters opened too: each is checked when it is opened, a
VRT's when a read first needs it. Readers that read a header first refuse a raster before decoding
any of its pixels, including the ERDAS Imagine (`.img`) lazy-open APIs (`LazyRaster::open`,
`open_raster_lazy` and `memory::open_raster_lazy_bytes`), which read only the node tree and
metadata headers at open (eager opens, including `open_raster` and the in-memory `open_bytes` /
`open_raster_bytes` codec path, still preflight those headers before reading pixels).
Esri ASCII and GRASS ASCII grids, PCRaster, DTED and Esri binary grids preflight their headers
before allocating or parsing pixels. ASCII allocation bounds also apply when both
options are unset. The fallback Esri reader uses Float64 samples; the GRASS reader
uses a Float64 working buffer even when its output type is narrower. ASCII header
scans retain bounded prefixes and stream longer fields; they may read arbitrarily
long padding or unknown header lines to preserve the decoder's grammar. XYZ grids infer their size and sample type from coordinate
records and check before allocating the dense grid. Operations
that open a raster refuse it the same way, `info` included. These bounds and the checks above are
independent of `TERRIO_TIFF_MAX_CHUNK_BYTES`, which bounds each decoded chunk, and of
`TERRIO_WARP_SUM_MAX_BYTES`, which bounds what a `sum` warp holds: a read passes every one that
applies.

Opt-in fallback recognizes a PCRaster CSF signature from a bounded prefix even when the
filename has an unknown suffix, so identification does not first read its whole encoded file.
Malformed ASCII fields can end the declaration scan; the original codec still validates the
input and reports its error. A complete oversized header can be refused before invalid pixels.
Invalid UTF-8 during fallback identification can report the preflight I/O diagnostic instead
of the fallback reader's diagnostic; it does not add support for non-UTF-8 ASCII grids
to native readers. The optional GDAL backend retains its own parser rules; resource
refusals remain terminal.

For a GeoPackage holding both rasters and vector layers, raster-first path rendering and a
complete dataset check retain a refused raster's resource error. The vector layers remain
readable through vector opens and the GeoPackage's generic layer-preferring open. In Python,
pass an opened vector dataset to `render` to draw it explicitly; vector clip templates selected
with `like_layer` remain available too.

Native resampled UInt16-alpha mask reads also check their actual source windows before
reading and converting them to bytes. The working-set estimate includes simultaneously
retained source/conversion buffers, previously produced Byte output and caller-owned
pixel/mask buffers. Small mask outputs can therefore be refused when their source-window
conversion cannot fit, while small source windows and Byte-alpha reads keep their existing
paths. This remains an estimate of known buffers rather than a total-process memory cap.

GeoTIFF compression: none, LZW, Deflate (including the legacy code), PackBits, JPEG, WebP,
Zstandard, LZMA, LERC (alone, with Deflate or with Zstandard, lossless or not, with NaN masks) and
JPEG XL, with horizontal and floating-point predictors, tiled or striped, chunky or planar. JPEG
(in GeoTIFFs, GeoPackage and tile archive tiles, and `.jpg` files) is decoded exactly as GDAL's
libjpeg decodes it: the same integer IDCT, chroma upsampling and YCbCr conversion, so the pixels are
GDAL's. Lossy JPEG XL can differ from libjxl's by 1 in a few pixels. LERC (`--compress LERC`,
`LERC_DEFLATE`, `LERC_ZSTD`) and lossless JPEG XL (`JXL`, for Byte and UInt16) are written too.
Pixel-interleaved JPEG holds 1 to 4 Byte bands (libjpeg's limit): 2 or 4 bands are written with
the same tables (the luminance ones for each component), colour interpretation
(`PHOTOMETRIC=MINISBLACK` or `RGB`) and extra samples as GDAL writes them, each component a
separate scan (libjpeg writes one interleaved scan). An alpha band (`ALPHA=YES`) is one of those lossy components, as GDAL
writes it; a mask keeps transparency exact. Pixel-interleaved JPEG XL holds gray or RGB
colour channels and up to 4096 other samples as extra channels (alpha, or optional), as libtiff's
codec writes them: 3 or 4 bands are RGB(A) under `PHOTOMETRIC=RGB` (the default for 3 Byte bands)
and gray with 2 or 3 extra channels under `MINISBLACK` (the default otherwise). Alpha is written
among the first 64 extra samples only (a later one is refused), always as not premultiplied in the
codestream (`ExtraSamples` still records associated alpha);
LZMA is read, not written. Unsigned samples packed in 9 to 15 or 17 to 31 bits (GDAL's
`NBITS`, as GDAL writes Sentinel-2's 15-bit bands) are read as UInt16 or UInt32, as GDAL reads them,
in either bit order (`FillOrder`); packed signed samples and packed samples with a predictor are
not supported (GDAL writes neither). WhiteIsZero samples are read as stored, as GDAL reads them,
under every compression terrio reads: terrio decodes them itself (the `tiff` crate inverts those of
8 bits and more uncompressed or under LZW, Deflate and PackBits, and refuses some), and
`terrio.rio` gives those of at most 16 bits GDAL's inverted gray color table.

GeoTIFF and COG Deflate chunks (`DEFLATE`, `LERC_DEFLATE`) are compressed at the `ZLEVEL`
creation option, from 1 (the least effort) to 9 (the most), 6 by default, and Zstandard chunks
(`ZSTD`, `LERC_ZSTD`) at `ZSTD_LEVEL`, from 1 to 22, 9 by default. Without the `libzstd` feature,
as in the default build and in WebAssembly, the Zstandard encoder takes levels 1 to 4 and
compresses higher ones at 4. A `ZLEVEL` or `ZSTD_LEVEL` out of range is refused, whatever the
compression. A COG also takes GDAL's COG option `LEVEL`, ahead of either: the Deflate
level of `DEFLATE` and `LERC_DEFLATE`, the Zstandard level of `ZSTD` and `LERC_ZSTD`; other
compressions ignore it, as GDAL does.

A COG of three Byte bands compressed with JPEG is written in YCbCr, subsampled as with
`PHOTOMETRIC=YCBCR`, as GDAL's COG driver writes it; `PHOTOMETRIC=RGB` (an option GDAL's COG driver
does not have) keeps it RGB. A GeoTIFF's JPEG stays RGB unless `PHOTOMETRIC=YCBCR` is given. As
GDAL copies a raster, with `PHOTOMETRIC=RGB` given the first three bands read as red, green and
blue whatever the source's colour interpretations; in YCbCr, so do those of them that are
Undefined, and others, such as Gray, are kept. On a GeoTIFF that `terrio.rio` writes with
`photometric="ycbcr"`, the first three read back as red, green and blue whatever was set, as with
GDAL.

`SPARSE_OK=YES` leaves out of a GeoTIFF the blocks of its full-resolution image whose samples are
all nodata, or 0 without nodata, in every band the block holds: every band of the file, or, with
`INTERLEAVE=BAND`, only the block's own band, so that each band's blocks are left out on their own.
Their offset and byte count are 0. The samples must equal, bit for bit, the nodata that readers read
from the file's tag. A NaN nodata is written `nan`, so a block of a NaN with another sign or payload
is kept. The overviews and the mask are written whole. Every block is written when nodata is not a
value of the samples (a fraction or a value out of range for integers). Every block is also written,
with a warning:

- with a lossy compression (JPEG, WebP unless lossless, LERC with a `MAX_Z_ERROR` above 0),
  which stores a block of nodata only approximately;
- when a band's nodata in the file's `.aux.xml` sidecar differs from the file's nodata: bands of
  different nodata, or a sidecar of an earlier file that the writer keeps.

A COG writes every tile, and warns that it does.

terrio reads the pixels of a block left out of a GeoTIFF as nodata, or 0, whichever writer left it
out: read whole or by window, from an overview, or over HTTP. That nodata is the file's (exactly,
for 64-bit integer samples) or, in local reads, a band's own from the `.aux.xml` sidecar, as the
double terrio holds it.

`NBITS` writes unsigned samples packed into 1–8 bits for Byte, 9–16 bits for
UInt16 and 17–32 bits for UInt32. Rows begin on byte boundaries; bits are stored
most significant first. GTiff supports strips or tiles and COG is tiled. Both support pixel/band
interleaving and NONE, LZW, DEFLATE, PACKBITS or ZSTD compression. Packed samples require
`PREDICTOR=1` when compression uses a predictor; NONE ignores it. GDAL emits an
ignored-option warning for NONE, while Terrio retains its existing quiet behavior.
Signed, floating-point and complex `NBITS` requests are refused.
With GDAL 3.13 compatibility, the default, unscaled CUBIC/cubic-spline/Lanczos translation
to Byte/UInt16/UInt32 output respects the source packed domain, consistently for
eager and lazy reads. Signed/floating outputs and scaled
work retain their interpolation range before final conversion, as in GDAL 3.13.3.
Type-changing translations also retain interpolation precision for unpacked sources
before the final output conversion in that mode. With GDAL 3.12
compatibility selected, resampled values first round and clamp to the source type,
then scale or convert the result; convolution kernels also respect the stored
bit width. SUM retains its widened accumulation in both modes. Select the reference
version with `TERRIO_GDAL_COMPAT=3.12` or `3.13`.
Generated CUBIC overviews can reach a packed limit even when the base samples fit.
Values above the stored unsigned maximum are clipped, as in GDAL 3.13.3. Palettes
have exactly `2**NBITS` entries. Copies retain a compatible source bit width unless
the caller overrides `NBITS`; a bilevel palette therefore stays a two-entry palette.
Generic metadata inheritance trusts the source's declared width without scanning
pixels. Modified samples follow the same clipping policy; explicitly request the
container width (8, 16 or 32) to preserve values exceeding inherited packed limits.
This inheritance also covers unsigned widths reported by other supported sources,
including 15-bit JPEG 2000 windows copied to GeoTIFF or COG.
JPEG 2000 AUTO-resampled reads retain a uniform stored component precision across
resolution levels; mixed component precisions and palette-expanded pixels remain
conservative when no single stored width describes them.
Implicit inheritance is omitted when nodata cannot fit the stored domain. A COG copy
carrying wider source overviews uses their widest stored width by default; an explicit
narrower width is refused when copied descendant overview values would be clipped, in a COG
written with the raster read whole (`LazyRaster::write` over the source file or from a remote or
in-memory source, or the options of `LazyRaster::with_copied_overviews`). A COG written by `convert`, `translate` or `LazyRaster::write` to
another file copies overviews a strip at a time and clips their values with the full-resolution
image's warning instead.
The selected level becomes ordinary output input and follows the same explicit-width
clipping policy as the full-resolution image. Bilevel clipping
is silent, as in GDAL 3.13.3; wider packed domains report a clipping warning, including
when a COG is compressed on worker threads.
This applies to Rust, CLI/MCP, Python and JavaScript writes. Creating or refreshing
overviews later with the standalone overview tools still refuses packed samples;
a COG writer can generate its packed overviews while writing the new file. An opened
overview can be copied with its compatible later levels; the source base image is not
copied again. Native TIFF readers expose compatible decoded sample types only, so a
Byte/UInt16 mixture is not exposed as one overview pyramid.
When a copied source has overview masks but no base mask, the output preserves
those overview masks and leaves the base mask absent. Missing masks at other
levels also remain absent, retaining implicit nodata or alpha validity.
GDAL 3.13.3's COG copier drops overview-only masks; Terrio preserves their
validity rather than following that loss.

Deflate levels 6–9 supplement the bounded hash-chain search with up to four
run-boundary candidates. This keeps long matches across repeating categorical
rows instead of encoding each short uniform run separately. It can change the
compressed bytes and CPU cost; the decoded pixels are unchanged. Levels 1–5
add no run-boundary candidates. Compressed bytes need not match libdeflate or GDAL.

Within a `DEFLATE` chunk, at every level, the encoder also looks for a match one row back and takes
it where it is longer than the matches its hash chains (and, at levels 6–9, its run-boundary
candidates) find, so rows that repeat the row above, as in rasters of uniform blocks such as land
cover maps, classifications and masks, are coded as copies of whole rows.

### Overviews that keep the valid area

GDAL's `average` makes an overview pixel valid when any of its source pixels is, so the valid
area of a thin or ragged raster (a flood-depth grid, a river or burn mask) grows at every level,
and more at each coarser one. `nearest` keeps it on average, but drops or adds isolated pixels
along the margin. terrio's `OVERVIEW_RESAMPLING=AREA_MATCHED` (`overview_resampling`
`area_matched`), for GeoTIFF overviews at factors and COG overviews, keeps the area instead:

- Each level has GDAL's size, and each of its cells covers the source pixels whose centres fall in
  its footprint. A level keeps as many valid cells as cover the valid full-resolution area,
  rounded to the nearest cell: those covering the most valid pixels, ties going to the cells with
  the most kept neighbours, then to a deterministic hash of the cell. This favours connectivity
  without guaranteeing a connected margin, and two writes give the same file. A level is refused
  if too few footprints contain valid pixels to meet the rounded target without inventing values.
- A kept cell holds the mean of its valid pixels (rounded half to even for integer types), and
  others hold nodata. Means accumulate in `f64`, following the ported NumPy algorithm; Int64
  and UInt64 means can lose low bits, for example a constant `2^60 + 1` becomes `2^60`.
  `AREA_MATCHED_MODE` holds the most frequent class instead (of the cells of the level below,
  the lowest on ties), retaining native integer class values for categorical rasters.
  A kept cell with an undefined mean, such as opposite infinities, is refused rather than
  stored as NaN while counted as valid.
- The raster needs one shared nodata value across all bands (NaN is never valid). Distinct
  per-band declarations, per-dataset masks, alpha bands and complex bands are refused. A COG
  with these overviews is written whole, not a strip at a time.
- Each overview declares nodata, including Int64 and UInt64 levels, so readers mask cells
  excluded from the reported valid area.
- Each band's metadata records what its levels keep, as default-domain items that GDAL's COG and
  GTiff drivers copy with the band: `OVERVIEW_AREA_RATIOS`, the nominal area each level keeps
  over the valid full-resolution area (comma-separated, `1` when it is kept exactly), and
  `OVERVIEW_BASE_VALID_PIXELS`. A COG records the method as GDAL's COG driver records one,
  `IMAGE_STRUCTURE`'s `OVERVIEW_RESAMPLING=AREA_MATCHED`.
  Nominal area is the kept-cell count times the uniform overview-grid cell area (base pixel
  count divided by overview cell count), rather than the sum of selected source-footprint
  weights, which can differ on odd-sized grids.

```sh
terrio convert depth.tif depth_cog.tif -f COG --co COMPRESS=DEFLATE --co OVERVIEW_RESAMPLING=AREA_MATCHED
terrio info depth_cog.tif
```

The overview pixels differ from those of every GDAL method by design; the full-resolution image is
written as with any other method.

JPEG 2000 is decoded and encoded with the Rust port of OpenJPEG, the codec of GDAL's JP2OpenJPEG
driver, so pixels are GDAL's (Sentinel-2 L1C and L2A bands included). A window of a tiled file on
disk keeps the bytes of a tile it covers in part in the block cache (`TERRIO_CACHEMAX`) for the
reader's next windows, when they take at most a quarter of the cache and at most 16 MiB, so a
later window of the reader that shares such a tile does not read it again. A tile written in more
tile-parts than its headers declare (`TNsot`) is read whole. One case is not found at once: a remote
file without `TLM` markers whose tiles seem complete, but have another part further on. Looking for
such parts would cost a request for each, so a window can lack one, without an error, until a later
read meets it. A local copy of the file is read right. Georeferencing comes from
the GeoJP2 box or the GMLJP2 box (Sentinel-2's), a 1-bit alpha channel is promoted to 0 and 255 as
GDAL does. Files default to lossless output with a GeoJP2 box, and nodata in a `.aux.xml`
sidecar. The dataset metadata GDAL keeps in a JP2's GDAL metadata box (an `xml ` box written
with `WRITE_METADATA=YES`, before or after the codestream) is read, its default-domain items
and its named domains, under any `.aux.xml` sidecar's. A `WRITE_METADATA` value other than
`NO`, `FALSE`, `OFF` or `0` (empty included, as GDAL 3.12.1 reads it) writes the dataset's
default-domain items in that box rather than in the sidecar, as GDAL does: without
`AREA_OR_POINT`, which the GeoJP2 box describes, and without `TIFFTAG_RESOLUTIONUNIT`,
`TIFFTAG_YRESOLUTION` and `Corder`, which stay in the sidecar (GDAL writes the resolution in a
resolution box, which terrio does not write). Control characters other than tab, line feed and
carriage return are dropped from the box, as GDAL drops them; carriage returns, and in keys tabs
and line feeds too, are written as character references, which GDAL reads back unchanged. In a
box GDAL wrote, a raw tab, line feed or carriage return in a key reads as a space, and a raw
carriage return in a value as a line feed, as XML readers normalize them, where GDAL keeps them.
Leading whitespace of a value is not read back, as GDAL does not read it back either. A box
over 64 MiB or of more than 2^16 XML elements is ignored (GDAL reads it), and so is any later box.
`QUALITY` is a percentage of uncompressed size, as in
[GDAL's JP2OpenJPEG driver](https://gdal.org/en/stable/drivers/raster/jp2openjpeg.html#creation-options),
not a PSNR target: 25 requests roughly one quarter of the uncompressed size. Supply one
percentage or up to 100 strictly increasing comma-separated percentages for progressive
quality layers, each greater than 0 and at most 100. Targets are approximate and exclude
container overhead. Distinct percentages very close together may round to the same codec rate;
the ordering rule applies to the requested percentages. Rates that overflow the codec's
intermediate arithmetic are refused. The final quality defaults to 100; `REVERSIBLE=NO` alone instead uses
25. A final quality below 100 defaults to irreversible 9/7, while a final quality of 100
defaults to reversible 5/3. `REVERSIBLE=YES` explicitly selects 5/3 but is still lossy when
rate-limited below 100. Only reversible output ending at quality 100 is lossless.
Path and memory writes expose the same options, including JavaScript/WASM. Files are read in
place by window and resolution level, as GDAL reads them: the resolution
levels are the overviews (each halving the size, down to about 128 pixels, with GDAL's block
sizes), and a window decodes only the tiles, precincts and code blocks it covers, its tiles in
parallel, from local files, bytes or HTTP range requests. On a 10980 x 10980 Sentinel-2 band, a
1024 x 1024 window takes 0.05 s and 81 MB where decoding the whole band takes 0.5 s (6.3 s on one
thread) and 1.7 GB, and the smallest overview 0.05 s (GDAL: 0.09 s, 1.1 s and 0.33 s); every
window and overview is identical to GDAL's. GeoTIFFs compressed with JPEG XL are read tile by tile
the same way (JPEG XL files themselves are not a format terrio reads).

Supplied JPEG 2000 colour roles, including roles inherited from source files, are stored in channel-definition boxes. Three- and
four-band data marked undefined read back as Undefined while the file declares grayscale; RGB associations and
alpha can appear in any component order. The multiple-component transform is enabled
only for RGB in the first three components. Inherited multispectral Undefined roles therefore
disable that transform as well as declaring grayscale; encoded sizes can change. Non-RGB files declare grayscale with one
Y channel (a non-alpha channel with stored association 1, else the first gray channel,
else the first non-alpha component), as the format requires.
All-alpha inputs are rejected because they have no colour channel. Multiple alpha roles and signed
alpha samples are rejected; JPEG 2000 opacity requires an unsigned component. Updates and copies
retain the stored Y association even when both bands report Gray. Multiple gray roles
are normalized to that one Y association; for three or more components, both Terrio
and GDAL report these non-alpha components as undefined on readback. Undefined
three- and four-band inputs, including inherited roles, therefore declare grayscale rather than the
previous inferred sRGB, which changes their display in colour-aware readers.
One- and two-band RGB subsets write as grayscale. Larger RGB colour sets require
exactly one red, green and blue channel; incomplete or duplicate sets are rejected.
When any roles are supplied, omitted entries are unspecified. When none are supplied,
the existing band-count defaults apply (RGB for three or four components).
A new `terrio.rio` dataset reports these defaults before it is written, as the file reads
back: red, green and blue for three or four components (the fourth undefined), gray for one
or two, and undefined for more. Supplied back as reported, three or four components stay sRGB;
with the last of four made alpha, the file is sRGB with an opacity channel. Red, green and
alpha on three components are an incomplete RGB set and are rejected.
Decoding preserves stored component order,
as GDAL 3.13.3 does, instead of permuting BGR or ARGB samples into RGB order. Palette
decoding keeps its existing expansion. As with GDAL, grayscale images of one or two
components report gray for non-alpha channels; non-RGB images with more components
report undefined. JPEG 2000 byte exports in Python and WebAssembly also preserve
absence of georeferencing when neither a transform nor a CRS is supplied. CRS-only inputs
retain their existing unit-pixel grid. Both file and byte exports preserve full affine transforms, including rotated and south-up grids,
in the embedded GeoTIFF. Nodata and georeferencing follow the existing box/sidecar policy.

`JP2OpenJPEG` (the driver `terrio.rio` names for `.jp2` paths), `JPEG2000`, `JP2KAK`, `JP2ECW` and
`JP2MrSID` name the JP2 driver too, in any case: to write (`-f`, `driver=`), to read with a driver
named, and in the allowed drivers. A file written with any of them reads back as `JP2`. A CMAP box without a preceding PCLR
palette remains unsupported by the Rust OpenJPEG header parser; GDAL 3.13.3 accepts
the tested direct-mapping case. This existing limit is independent of CDEF band-order handling.

GRIB files (editions 1 and 2) are read as GDAL's GRIB driver reads them, also when found by
their content rather than their extension: each field of each GRIB2 message, and each GRIB1
message, is a Float64 band, in file order; the geotransform and CRS are GDAL's for regular,
rotated and Gaussian latitude/longitude grids (templates 3.0, 3.1 and 3.40, 0-360 longitudes
shifted and split at the antimeridian as GDAL does), Mercator (3.10), transverse Mercator (3.12),
polar stereographic (3.20) and Lambert conformal (3.30) grids, on every shape of the earth GRIB2
defines, and for GRIB1's latitude/longitude, Gaussian, rotated, polar stereographic, Lambert
conformal and Mercator grids. Simple packing (5.0), complex packing with and without spatial
differencing (5.2, 5.3), IEEE floats (5.4), JPEG 2000 (5.40), PNG (5.41) and CCSDS (5.42, with the
pure-Rust `rust-aec` decoder) are unpacked with GDAL's arithmetic (GRIB1 simple packing in double
precision, as degrib does), so the pixels are GDAL's: temperatures in Celsius (GDAL's default
`GRIB_NORMALIZE_UNITS=YES`), points a bitmap masks set to 9999 and complex packing's missing
values kept, both reported as the band's nodata. Bands carry GDAL's description (the level) and
metadata (`GRIB_ELEMENT`, `GRIB_UNIT`, `GRIB_COMMENT`, `GRIB_SHORT_NAME`, `GRIB_REF_TIME`,
`GRIB_VALID_TIME`, `GRIB_FORECAST_SECONDS`, `GRIB_DISCIPLINE`, `GRIB_IDS`, `GRIB_PDS_PDTN`,
`GRIB_PDS_TEMPLATE_NUMBERS` and, for common product templates, `GRIB_PDS_TEMPLATE_ASSEMBLED_VALUES`),
named from GDAL's GRIB2 and degrib's GRIB1 tables. Every allocation a header sizes is fallible: a
damaged file is an error, never an abort. Not read: other grids (Albers, Lambert azimuthal...),
spectral and run-length packings, GRIB1 complex packing; NDFD's and MOS's own product names.
Opened lazily (`terrio.rio.open`, `open_raster(..., lazy=True)`), only the bands read are decoded,
as GDAL decodes them. Remote files are read by range, message by message as GDAL reads them, with
no `.idx` or `.index` sidecar: at open one 16 KiB block per message for its section headers, then a
band's message when the band is read; a server that ignores range requests is refused. In a
message of several fields, each field after the first costs one more request of a few hundred
bytes: its sections come after the data of the field before it, which the open skips. Reading the
bands of such a message one at a time fetches the message for each; a read of several bands
fetches it once for the bands it decodes at once. A GRIB1 message whose nodata depends on its
values is read whole at open, and dropped once its nodata is known: reading its band fetches it
again.
Regular, nonempty local files are read by position in the same way, without holding the file in memory: at open the
section headers of each message (the whole message for a GRIB1 field whose nodata depends on its
values, one such message at a time; not the data of the fields of a GRIB2 message, which comes
before the next field's headers), then a band's message when the band is read. The open holds
one message's header at a time, and nothing it read is kept once the
file is open. Non-regular paths, such as FIFOs, and paths reporting zero size fall back to reading
the whole input into memory. The dataset keeps the file open until it is closed, as a lazy GeoTIFF reader does. A
read of several bands holds the messages of the bands it decodes at once: as many bands as hold in
256 MiB, counting their decoded Float64 values, the Float32 copies of the rows they keep in the
cache and those messages (at least one). The bands read are
kept in the process-wide [decoded block cache](remote-data.md#decoded-block-cache)
(`TERRIO_CACHEMAX`), with the decoded chunks of other files: a band is decoded anew when a read
needs rows of it that the cache no longer holds, because the bands one read asks for are larger than
the cache, or because other reads have since taken their place. A local file changed in place after
it is opened is not snapshotted (see the [decoded block cache](remote-data.md#decoded-block-cache)):
a read may combine bands decoded before the change with bands decoded from the new bytes, or fail,
so close its readers before changing it in place and open them again afterwards.

Terrio's GRIB driver limits each field to 16,777,216 points by default, including constant and
compressed fields. This is 128 MiB of decoded Float64 values; decoder buffers and multi-band reads
use additional memory. To allow larger fields, set the environment variable `TERRIO_GRIB_MAX_POINTS`
to a larger positive integer. The limit bounds what a decode allocates: it is checked on the
raster's grid (the first field's) when a file is opened, and on each field before it is decoded, for
local, remote and in-memory files. The variable is read from the process environment each time, and
a band in the block cache is checked again before a read takes it from there: a band decoded before
the limit was lowered, by any reader of the file, is refused as its decode would be.
A resource-limit or allocation refusal is not retried with GDAL, including when `open` detects a file by its content.

GRIB2 is written as GDAL's GRIB driver writes it (`terrio.rio.open(path, "w", driver="GRIB")`,
`terrio.rio.shutil.copy(..., driver="GRIB")`, `write_raster`), byte for byte: one message per band,
on latitude/longitude (3.0), transverse Mercator (3.12, UTM included), Lambert conformal with two
standard parallels (3.30) and Albers equal area (3.31) grids, with simple packing (5.0) or IEEE
floats (5.4) chosen as GDAL's `DATA_ENCODING=AUTO` chooses (IEEE for floating-point bands). The
options are GDAL's (`DISCIPLINE`, `IDS` and `IDS_*`, `PDS_PDTN`, `PDS_TEMPLATE_NUMBERS`, `INPUT_UNIT`,
`DATA_ENCODING`, `NBITS`, `DECIMAL_SCALE_FACTOR`, each also as `BAND_<n>_<KEY>`); the product ones
default to the bands' `GRIB_*` metadata, so a GRIB file copied to GRIB keeps its products, and
temperatures in Celsius are written in Kelvin. One deliberate difference: values spanning exactly a
power of two get the bit GDAL's packing leaves out (GDAL writes 0 for the largest). Not written:
complex packing (so bands whose nodata value occurs in the data are refused unless an encoding that
stores it as data is asked for), PNG and JPEG 2000 packing, Mercator, polar stereographic, Lambert
azimuthal equal area and one-parallel Lambert conformal grids, `PDS_TEMPLATE_ASSEMBLED_VALUES`, and
several fields in one message (`WRITE_SUBGRIDS`).

ERDAS Imagine (`.img`, HFA) rasters are read lazily in place, tile by tile, from local files and
in-memory buffers (including WebAssembly): lazy opens (`LazyRaster::open`, `open_raster_lazy` and
`memory::open_raster_lazy_bytes`) read only the HFA node tree, layer headers, georeferencing
(`Eprj_MapInfo` and single-step affine `XForm0` polynomials), CRS (`ProjectionX` ESRI PE string),
and (for local files) PAM `.aux.xml` sidecars without loading pixel data. A window read decodes
only the blocks it touches, supporting tiled and single-block layouts, uncompressed blocks for all
HFA pixel types — 1-, 2- and 4-bit unsigned (`NBITS`), Byte, Int8, UInt16, Int16, UInt32, Int32,
Float32, Float64, CFloat32 and CFloat64 — run-length compressed blocks for 1- through 32-bit
non-complex types (compressed 64-bit `Float64` and complex `CFloat32`/`CFloat64` blocks are
unsupported, matching GDAL 3.13.3), and per-band nodata. For local file-backed opens, external
`.ige` spill files (including >2 GiB rasters and their per-layer valid-block bitmaps) are also
supported; in-memory-only opens cannot access external `.ige` spill files or external sidecars.
Reduced-resolution overviews are exposed in GDAL's order from internal `Eimg_Layer_SubSample`
layers (`RRDNamesList` or direct children), and for local files from external `.rrd` and HFA
`.aux` sidecars (including renamed `.img`/`.rrd` pairs) or, when no HFA overviews are present,
external GeoTIFF `.ovr` sidecars. The metadata the file holds is read as GDAL reads it: the
dataset's items from the root's `GDAL_MetaData` table, and for each band the layer's name as its
description, its items from the layer's `GDAL_MetaData` table and its `LAYER_TYPE`; only a layer's
`Descriptor_Table` holds its color table and attribute table.

Raw-layout rasters (SRTM HGT tiles, EHdr, ENVI, SAGA, ERS, Idrisi and Surfer 6 binary grids) are
read in place, as GDAL's raw drivers read them: opening reads the header (for SRTM tiles, only the
file's name and size), and a window reads each row it covers at its offset in the data file, of the
bands asked for (pixel-interleaved files, BIP and Idrisi RGB, store the bands of a row together: a
window of one band reads the row's samples of every band). `terrio info` reads no pixels unless
asked for statistics, computed a strip of rows at a time, or a histogram, which reads the raster
whole, and `terrio convert` to a GeoTIFF or COG writes them a strip at a time (when named with
their formats' own extensions: an ENVI `.img` is read whole, then written). Remote SRTM tiles
(HTTP(S) and `s3://`) are read with range requests, once their first request has shown a tile's
name and size (the process-wide allow-list then applies to SRTMHGT, as for a local tile); remote
rasters of the other raw formats, and zipped tiles, are downloaded whole. The samples a read
returns, and each run of rows read, are checked against the memory the process can use and
allocated fallibly. A 512 x 512 window of a 0.5" tile (103.7 MB) reads 524,288 bytes and peaks at
31 MB, where reading the tile whole peaked at 211 MB; over HTTP, a summary of a 1" tile fetches its
first 16 KiB, as GDAL does, and a 300 x 20 window one more request (212,992 bytes in all; GDAL
262,144 in 12 requests).

netCDF variables are opened as `NETCDF:"file.nc":variable`, as in GDAL, and those below the
root group by their path, `NETCDF:"file.nc":/group/variable`. A file of several variables opens
its first and lists them all as subdatasets, as `gdalinfo` does: every variable of two or more
dimensions, in every group (root first, then each group in definition order), named by its full
path and described by its dimensions, standard name and type. A variable's last two dimensions
are its rows and columns and any others its bands, except for a 3-D variable whose last dimension
is named `bands` or `band`, as EMIT's L1B radiance and L2A reflectance,
`(downtrack, crosstrack, bands)`: that dimension is the bands and the first two the rows and
columns, as GDAL reads them. Coordinates are used for the geotransform when GDAL would (named
or marked as spatial axes, evenly spaced as GDAL checks them; longitudes over 180 shifted), and
the CRS from the grid mapping; otherwise rows are read bottom-up, as GDAL reads them. Without a
`_FillValue`, the type's default netCDF fill value is the nodata value, as GDAL reports it (not
for bytes, nor for netCDF-4 variables written without fill values). Variables georeferenced by
longitude and latitude arrays rather than axes get them as geolocation arrays (GDAL's
`GEOLOCATION` metadata, shown by `terrio info`): the CF `coordinates` attribute (relative or
absolute paths, as Sentinel-5P's), 2D `lon` and `lat` variables, NASA's ocean color level 2
(`navigation_data`) and EMIT (`location`, for 2-D variables and those of a trailing `bands`
dimension whose first two dimensions are named as the arrays') layouts, and irregular longitude
and latitude axes. Compound variables of a real and an imaginary member are read as complex bands
(see below).

netCDF files are written as GDAL writes rasters, with its creation options:

| Creation option | Values |
|---|---|
| `FORMAT` | `NC` (CDF-1, the default), `NC2` (CDF-2), `NC5` (CDF-5), `NC4` (netCDF-4) or `NC4C` (netCDF-4, classic model) |
| `COMPRESS` | `NONE` or `DEFLATE` (with the shuffle filter, as GDAL sets it; a classic format becomes `NC4C`, as in GDAL) |
| `ZLEVEL` | The deflate level, 1 (the default) to 9; another value is refused |
| `CHUNKING` | `YES` (compressed variables chunked by row, GDAL's default) or `NO` (one chunk per band) |
| `GROUP` | A netCDF-4 group for the variables, such as `/science/grid` (terrio's option; groups are created as needed, `FORMAT` defaults to `NC4`) |
| `APPEND_SUBDATASET` | `YES`: add the raster to an existing file (in its `GROUP`), as GDAL's option adds a variable. The file is written again with its rasters and the new one (one raster per group; its other variables and attributes, and its rasters' chunking and compression, are not kept: the creation options of this write apply to all) |

Several rasters go into one netCDF-4 file, each in its group with its own dimensions,
coordinate variables and grid mapping: with `terrio::write_netcdf_groups` in Rust,
`terrio.write_netcdf_groups` in Python, `NetcdfGroups` in JavaScript, or one `terrio convert`
at a time with `GROUP` and `APPEND_SUBDATASET=YES`. They read back as
`NETCDF:"file.nc":/group/Band1`, in terrio, GDAL (classic and multidimensional APIs), netCDF4
and xarray (`xr.open_dataset("file.nc", group="terrain/dem")`).

```sh
terrio convert dem.tif terrain.nc --co GROUP=/terrain/dem --co COMPRESS=DEFLATE
terrio convert slope.tif terrain.nc --co GROUP=/terrain/slope --co APPEND_SUBDATASET=YES
```

```python
terrio.write_netcdf_groups({"/terrain/dem": dem, "/terrain/slope": slope}, "terrain.nc", options={"COMPRESS": "DEFLATE"})
```

netCDF-4 files are HDF5 files written by terrio itself (no HDF5 or netCDF library): the
coordinate variables as dimension scales, the CF grid mapping, `_FillValue` and the other
attributes as GDAL writes them, unsigned and 64-bit types kept (`NC4`). GDAL and the netCDF
library read them as they read GDAL's own (values, georeferencing, CRS, nodata and attributes
are checked against GDAL's output in the conformance suite).

HDF5 files (`.h5`, `.hdf5`, `.he5`, and HDF5 files without a netCDF extension) are read as GDAL's
HDF5 driver reads them: each dataset of two or three dimensions and of a numeric type is a
subdataset, named `HDF5:"file.h5"://group/dataset` and listed in GDAL's order; a file with one
opens it, a file with several opens the first and lists them all, with every group's and
dataset's attributes as metadata (`group_subgroup_attribute=value`). A three-dimensional
dataset's first dimension is its bands; `_FillValue` is its nodata value. Files with a user
block (JPSS products) are read too. The CF `grid_mapping` of a two-dimensional dataset gives its
CRS, and NISAR's coordinates its geotransform, as GDAL 3.13 reads them.

A window of a netCDF variable or HDF5 dataset, named by a local or remote file with a recognized
netCDF or HDF5 extension (extensionless files open by content and decode whole) or by an explicit
`NETCDF:"file":variable` or `HDF5:"file"://dataset` name (a remote file is read by range requests,
its first 16 KiB showing netCDF or HDF5, as GDAL's `/vsicurl/` reads it, with a read-ahead for runs
of rows; one the window reader does not open is downloaded once per open; with GDAL built, eligible
failures fall back to GDAL, which downloads it again, while resource refusals are terminal), is read
from the chunks it covers, or the rows of a contiguous variable, not from the whole variable: the
lazy openers (`terrio.rio.open`, `LazyRaster::open`) do so for a plain numeric variable in the
standard layout (the last two dimensions as rows and columns), except that a full-extent window
requesting all bands in their natural order still takes the whole-dataset decoder and its whole-read
memory check. Complex, pixel-interleaved, half-float
and geolocated variables, HDF-EOS fields with their own dimension order, HDF5 datasets that are
one-dimensional or have more than three dimensions, one-dimensional netCDF variables,
user-block files opened through the HDF5 driver on targets without Unix or Windows positional
file storage (such as WASI, where the byte-backed copy is released after whole decoding) are
decoded whole, as `terrio::open_raster` decodes every variable. On targets without Unix or Windows
positional file storage (such as WASI), the netCDF window opener delegates to the ordinary open
path instead of reading bounded windows (without guaranteeing that netCDF-4 files open natively
there, since netCDF-4 also relies on positional file storage). Explicitly named scalar
(zero-dimensional) HDF5 datasets, scalar (zero-dimensional) netCDF variables, and character
variables of netCDF-4 files are refused natively at open rather than decoded whole (an eligible
GDAL fallback is separate). Under an eager budget (VRT and STAC sources) all eligible variables
are decoded whole. At open, the lazy reader probes the first raster pixel (and, for non-chunked
datasets, the final stored sample so truncated contiguous spans fail at open); for a chunked
dataset whose first-pixel probe did not touch a written chunk and whose chunk count is at most
16,384, it also probes at most the first written chunk in chunk-index order. This probe can detect
unsupported filters at open where whole-read fallbacks apply, but because it does not decode every
written chunk, filter or decode errors in later unprobed chunks can still surface on a subsequent
window read.

`terrio::open_raster` decodes HDF5 raster datasets whole. Before decoding, the declared raw and expanded
pixel buffers are each checked against the address space and the process's usable-memory
limit, when known. Their combined peak (raw, reordered, complex-component and decoded
pixel buffers) is also checked before decoding. Hosts without memory discovery (WASM, and
systems other than Linux, Windows and macOS) use a 512 MiB combined pixel-buffer budget,
even with the GDAL backend enabled. This budget excludes metadata,
input bytes and decoder scratch allocations; it is not a process-wide memory guarantee.
For ordinary standard-layout pixels, raw and decoded buffers coexist, so a 512 MiB combined
budget permits about 256 MiB of raw pixels. Reordering and complex components can add buffers.
Resource refusals are terminal, including when the optional GDAL backend is enabled.
HDF-EOS5 structure text is limited to 16 MiB before decoding on every HDF5 open, even
when selecting a subdataset that would not use it.

Product-specific georeferencing is read as GDAL's HDF5 driver reads it:

- HDF-EOS5 grids (`HDFEOS INFORMATION/StructMetadata.0`): the geotransform of the grid's corners
  (in packed degrees, minutes and seconds for geographic grids) and the CRS of its GCTP projection
  and sphere code (geographic, UTM, sinusoidal, polar stereographic, Lambert, Albers, transverse
  Mercator and the other GCTP projections GDAL reads; WGS 84 CRSs as EPSG codes), with the
  field's `XDim` and `YDim` as columns and rows and its other dimension, wherever it is, as bands.
  Checked on VIIRS Black Marble (geographic), VIIRS surface reflectance (sinusoidal) and AMSR2 sea
  ice (polar stereographic) products.
- HDF-EOS5 swaths: rows, columns and bands from the dimension maps, and the swath's `Longitude`
  and `Latitude` fields as geolocation arrays (GDAL's `GEOLOCATION` metadata, with the maps'
  offsets and increments); subdatasets described with their dimensions' names, as `gdalinfo`
  lists them (`[(nscans=1980)x(npixs=392)]`). Checked on an AMSR2 precipitation swath.
- COSMO-SkyMed, KOMPSAT-5 and COSMO-SkyMed Second Generation: the UTM (or UPS) projection and
  geotransform of geocoded products (GEC, GTC), WGS 84 for the others (whose corners GDAL gives
  as GCPs, which terrio does not model), and the I and Q bands of single-look complex products.
- ODIM radar composites (DWD's, for instance): the PROJ definition of `where/projdef` and the
  geotransform of its projected corners.

Compound datasets of a real and an imaginary member of the same type (`r`/`i`, as h5py and
NISAR write them) are complex datasets: GDAL's `CInt16`, `CInt32`, `CFloat32` (from 16- and
32-bit floats) and `CFloat64` bands, described `complex, 32-bit floating-point`. terrio holds
each complex band as two bands, its real parts then its imaginary parts (`RasterDataset::complex`),
reports the complex type and GDAL's band count in `terrio info` (statistics of the real parts, as
GDAL computes them), and writes complex GeoTIFFs (`SampleFormat` 5 and 6) that GDAL reads as
`CInt16`... `CFloat64`. Python's `read()` returns complex arrays. Other formats write the parts as
bands. Groups that contain themselves (hard links to an ancestor) are walked once.

HDF4 files, such as the land products of MODIS (HDF-EOS2), are found by their first bytes, whatever
their name (`.hdf` names HDF5 and HEC-RAS files too), and read as GDAL's HDF4 driver reads them: the
fields of a file's grids and swaths are subdatasets named `HDF4_EOS:EOS_GRID:"file.hdf":grid:field`
and `HDF4_EOS:EOS_SWATH:"file.hdf":swath:field`, and in a file without those its scientific datasets
and raster images are `HDF4_SDS:UNKNOWN:"file.hdf":0` and `HDF4_GR:UNKNOWN:"file.hdf":0`. A file
with several subdatasets opens as the first supported subdataset and lists them all, reading only
their descriptions. A grid has the geotransform and CRS of its structure (`StructMetadata.0`), as
HDF-EOS5 grids do; `_FillValue` is a field's nodata, `scale_factor` and `add_offset` its scale and
offset, which are reported and not applied (MODIS reflectance and vegetation indices keep the scale
of 10000 their files say), and the metadata includes the granule's (`CoreMetadata.0`,
`ArchiveMetadata.0`). A window reads the chunks it covers, several at once, from a local file, bytes
in memory, or a remote file by range requests, which GDAL's driver does not do (unnamed HTTP or S3
URLs without a `.hdf` suffix are not probed by the range opener and may fall back to downloading and
decoding the file whole; pass an explicit subdataset name to use range reads). Values are read
uncompressed or compressed with deflate, szip, skipping Huffman, n-bit, run lengths or, in images,
IMCOMP; not from JPEG images or from files beside the one opened, and tables (`Vdata`) are not read
as vector layers. One read may cover up to 1,048,576 chunks, written or not (a file holds at most
65,535); a window exceeding that limit (including the full-height internal read used for
column-first images) is refused, so request smaller parts where possible. Checked on MOD13A1,
MYD13Q1, MYD09A1, MYD09Q1 and MYD11A2 granules, every cell against GDAL 3.13.4.

A remote file is read by range in blocks of 4 KiB (up to 8 MiB, it is fetched whole). On a very fast
link larger blocks take less time for a file of tens of thousands of chunks: `terrio info` on a
MOD13A1 file of 57 MB, 50 ms away, took 1.4 s, and 0.8 s with 64 KiB, where nothing limited the
bandwidth, but at 100 Mbit/s 1.4 s, and 2.9 s with 64 KiB. `TERRIO_HTTP_BLOCK_SIZE=65536` sets that
size.

terrio differs from GDAL's reading of HDF4 where that is wrong:

- a `_FillValue` that is text and no number (the `NA` of the quality layers of MOD11 and MYD11) is
  no nodata, where GDAL takes 0, the best quality, for nodata;
- a field stored with its columns first keeps its rows and columns, and one of four dimensions has a
  band for every combination of the other two;
- longitude and latitude grids are on WGS 84, as in HDF-EOS5, where GDAL gives them a CRS on the
  Clarke 1866 ellipsoid whatever the file says, and the angles of a projection are packed degrees,
  minutes and seconds, as the format has them, not radians;
- of a file GDAL wrote with a dataset for each band, each has its own band's nodata and description;
- little-endian numbers are read, and the colours of images stored line by line or colour by colour.

GeoPackage rasters are written as GDAL writes them: Byte rasters (1 to 4 bands) as PNG tiles, or
JPEG with `--compress JPEG`; one-band Int16, UInt16 and Float32 rasters as gridded coverages
(16-bit PNG or float TIFF tiles), with every zoom level of the pyramid. A GeoPackage holding
vector layers and rasters opens as its layers, and `terrio info` lists its rasters as
subdatasets, opened as `GPKG:file.gpkg:table`. Written layers get an R-tree spatial index.
Writing a raster to an existing GeoPackage replaces the whole file, as GDAL does, with a warning
that names the other layers it drops.

GeoPackage raster declaration limits count the logical raster rather than padded tile storage.
A gridded coverage obtains its returned band count from its first tile's header, before decoding
pixels; indexed PNG tiles count their expanded RGBA channels. Allocation checks include the
Float64 grid, returned decoded tile and conversion buffers, band remapping and final typed output,
including an empty tile table. The SQLite input and encoded tiles remain in memory; these checks
are not a total-process memory cap or a bound on every codec-private temporary.

Zarr stores are read and written as GDAL writes them (`_CRS` and X/Y coordinate arrays) and as
xarray writes them (a CF `grid_mapping` variable with `crs_wkt` and `GeoTransform`). GeoZarr's
conventions are read too: [`spatial:`](https://github.com/zarr-conventions/spatial)
(`spatial:dimensions`, `spatial:transform` with pixel or node registration, `spatial:bbox`),
[`proj:`](https://github.com/zarr-conventions/proj) (`proj:code`, `proj:wkt2`, `proj:projjson`, and
the EOPF samples' `proj:epsg`) on the array, its group or the multiscales group (for the `y`, `x`
grids of an EOPF Sentinel-2 product, also the CRS its root group names), and
[`multiscales`](https://github.com/zarr-conventions/multiscales) layouts, whose lower-resolution
levels are the raster's overviews (`terrio info` lists them, `--overview N` reads one). A CF
`grid_mapping` variable without `crs_wkt` gives its CRS by its CF parameters, as GDAL reads them,
and coordinate arrays and grid mappings are looked for in the groups above the array too. Stores
are read chunk by chunk, local or remote (see [Remote data](remote-data.md)), with the codecs
none, zlib, gzip, Zstandard, LZ4 and Blosc, byte shuffle (numcodecs' `shuffle`, as netCDF and HDF5
files have), transposition, CRC32C checksums, v3 sharding
(`sharding_indexed`, inner chunks read by range), and the `scale_offset` and `cast_value` codecs
of the EOPF GeoZarr samples; `float16` arrays (NOAA's HRRR) are read as Float32. The `pcodec` codec
of numcodecs (numbers of 16 bits or more) is read in v3. A chunk whose
elements take more than 1 GiB as stored (for a shard read by parts, an inner chunk), or more than
512 MiB in a v2 chunk in Fortran order (GDAL counts the copy it transposes such a chunk into), is
refused at read, as GDAL refuses it, unless `TERRIO_ZARR_ALLOW_BIG_TILE_SIZE` (or GDAL's
`ZARR_ALLOW_BIG_TILE_SIZE`) is `YES`; chunk dimensions whose product overflows are an error. A
chunk in Fortran order, or transposed, is read in place, held once, and a chunk whose decoding
takes more than the memory the process can use is an error. A
chunk is decoded no further than the bytes of its elements and 64 bytes (a shard, than its inner
chunks at their largest encoded and its index): a codec's output past that is an error, and an
LZ4 or Blosc chunk stating a larger size is refused before that size is allocated. Arrays of more
than three dimensions (`time, level, y, x`) are rasters whose bands are every combination of the
other dimensions, the last varying fastest, as GDAL numbers them, each band's position given as
GDAL's `DIM_<name>_INDEX`, `DIM_<name>_VALUE` and `DIM_<name>_UNIT` band metadata (terrio's
`BAND_<n>_DIM_<name>_...` items); only the chunks of the bands read are fetched
(`terrio translate -b`). The creation
options say how a written store is compressed and georeferenced and whether it holds overviews (the last of a repeated option wins). A chunk of a raster with nodata (or of a v3 raster, whose fill is NaN or 0) that holds only the fill value is not written (a block written again removes such a chunk), so readers give the fill value for it; this was not compared with GDAL. The part of an edge chunk past the array holds the fill value too (NaN for a v3 float raster without nodata, where it held 0 before):

| Creation option | Values |
|---|---|
| `FORMAT` | `ZARR_V2` (default), `ZARR_V3` |
| `COMPRESS` | `NONE` (default), `GZIP`, `ZSTD` or `BLOSC` (both versions), or `ZLIB` (alias `DEFLATE`) and `LZ4` in v2 only, as GDAL's; the compression given apart (`compress=`) wins. `LZMA` is not written |
| `ZLIB_LEVEL`, `GZIP_LEVEL`, `ZSTD_LEVEL` | The level of `ZLIB` and `GZIP` (1 to 9, 6 by default) and `ZSTD` (1 to 22, 1 by default, where GDAL takes 13; above 4 without the `libzstd` feature, compressed at 4); the level given is written in the codec's metadata, as GDAL writes it; a level out of range is refused whatever the compression (GDAL 3.13.3 fails only when it compresses with that codec), and the levels of other codecs are not used |
| `BLOSC_CNAME`, `BLOSC_CLEVEL`, `BLOSC_SHUFFLE`, `BLOSC_BLOCKSIZE` | With `COMPRESS=BLOSC`, as GDAL's: the compressor (`lz4` by default, `lz4hc`, `blosclz`, `zlib`, `zstd`; not `snappy`), the level (1 to 9, 5 by default), the shuffle (`NONE`, `BYTE` by default, `BIT`, or 0, 1, 2) and the block size (0, by default: c-blosc's for the compressor and level). A bad value is refused before writing. The metadata is GDAL's, the shuffle of a v2 array as numcodecs' number (GDAL writes the option's text). The chunks decode as GDAL's, but their bytes are not the same: terrio's encoders are its own, and `lz4hc` is written as `lz4` (a valid stream, larger than the high-compression encoder's). `BLOSC_NUM_THREADS` is checked and unused: chunks are compressed in parallel by terrio's pool |
| `LZ4_ACCELERATION` | With `COMPRESS=LZ4` (v2 only, as in GDAL): 1 or more, recorded in the metadata; terrio's encoder has one speed |
| `BLOCKSIZE` | The chunk size along each dimension: `Y,X`, or `Band,Y,X` with several bands; another count, a single value included, is refused as GDAL 3.13.3 refuses it (terrio ignored `BLOCKSIZE` before); a 0 is the default of its dimension (the array's size, at most 256; a band: 1); applied to overviews too; a chunk over 1 GiB is refused |
| `SHARD_SIZE` | terrio's (GDAL 3.13.3 has no sharding option), Zarr v3 only: the chunks are written in shards (`sharding_indexed`) of this shape, with the codecs of `COMPRESS` inside, and the index at the end of the shard with a CRC32C (`bytes` + `crc32c`), as zarr-python writes it. One size for Y and X (`SHARD_SIZE=4096`), one for each dimension as `BLOCKSIZE` (`Band,Y,X` with several bands), or named ones (`y=8192,x=8192,band=4`, each named once); a 0, a dimension not named, and the band dimension with one size, are the chunk of that dimension. A size past an array (an overview's included) is that array rounded up to chunks, so `SHARD_SIZE=4096` writes one shard of a smaller raster; a size within it that is not a multiple of its dimension's chunk is refused before writing. Chunks all of the fill value (the nodata, else NaN for floats and 0 for integers) and those past the array's edge are absent from a shard's index, and a shard holding none is not written. Applied to every overview level; the coordinate arrays are not sharded. A file converted to a sharded store (`terrio convert`, `translate`) is written a strip of shard rows at a time, and a dask array (`to_raster`) a block of whole shards at a time, so memory holds a row of shards rather than the raster. Empty or `NONE`: no shards |
| `GEOREFERENCING_CONVENTION` | `GDAL` (default), `SPATIAL_PROJ` (GeoZarr, plus `_CRS` for GDAL 3.12), `CF` (rioxarray's `spatial_ref`) |
| `OVERVIEW_LEVELS` | `2,4,8`..., or `AUTO` (halving until 256 pixels): `ovr_<N>x` groups and a `multiscales` layout, as GDAL lays out Zarr overviews. Each level is resampled from the level above it, a strip at a time (compared with terrio's own whole write, not with `gdaladdo`): a file converted to Zarr (`terrio convert`, `translate`) and a dask array written by blocks (`to_raster`) are written with overviews in bounded memory, as the store written whole. A sharded store (`SHARD_SIZE`) is written the same way, a strip of whole shard rows at a time (each level's shards, as clamped to it), and a dask array's blocks are rounded to whole shards |
| `OVERVIEW_RESAMPLING` | `nearest` (default: pixel `floor(0.5 + i × ratio)` of the level above; the same as from full resolution when the sizes divide evenly), or any `terrio translate` method. Every method other than `nearest` resamples the level above, so each level after the first can differ from those terrio wrote from the full resolution before, even when the sizes divide evenly. The first level is unchanged |
| `MULTISCALES_LAYOUT` | terrio's: `GDAL` (default: the full resolution in the root group, overviews in `ovr_<N>x` groups), or `LEVEL_GROUPS`: every level, the full resolution first, in a child group of the multiscales group, as the [multiscales convention](https://github.com/zarr-conventions/multiscales)'s examples and the EOPF Sentinel-2 products lay them out, for `xr.open_datatree` (one node a level). The full resolution's layout entry has `asset` and `transform` (`scale` of 1, `translation`); each overview's has `asset`, `derived_from` (the level above), `transform` (`scale` relative to that level, `translation`) and `resampling_method`; with `GEOREFERENCING_CONVENTION=SPATIAL_PROJ` each also has its `spatial:shape` and `spatial:transform`. Without `OVERVIEW_LEVELS`, the full resolution alone is in its group under a layout of one level. terrio opens either layout at the root, at its full resolution with the other levels as overviews. A `LEVEL_GROUPS` root holds no array: readers that open the array at the root (terrio before this layout, and possibly GDAL and `rioxarray.open_rasterio`, which were not checked) find no data there, so `GDAL` is the layout for them |
| `MULTISCALES_LEVEL_NAMES` | With `MULTISCALES_LAYOUT=LEVEL_GROUPS`: the levels' group names, the full resolution first, one for each level (`r10m,r20m,r60m`), the spaces around each left out; `0,1,2`... by default. A name that is not a child group's (empty, `zarr.json`, starting with `.`, with `/` or `\` in it), that Windows refuses (with `<>:"\|?*` or a control character in it, ending in `.`, or a device name: `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `CLOCK$`, and `COM` or `LPT` with 1 to 9, `¹`, `²` or `³`), with `#` or `%` in it (which a URL of the store reads otherwise), or that repeats another, its case folded (`Ré` and `ré`, `Σ` and `ς`, `ß` and `ss`, as macOS and Windows hold both in one directory; Unicode normalization is not compared), is refused before writing, with the reason |
| `DIMENSION_NAMES` | The array's dimension names, separated by commas: bands, rows, columns (`time,y,x`), or rows and columns for one band, the spaces around each left out; `Band,Y,X` by default (`y,x` lower case with `GEOREFERENCING_CONVENTION=CF`). The rows' and columns' names also name the coordinate arrays and GeoZarr's `spatial:dimensions`, and are refused as `MULTISCALES_LEVEL_NAMES` are when they cannot name a directory, or repeat the array's name; refused too: `spatial_ref`, `ovr_*`, and names the reader takes for another axis (`x`, `lon`, `longitude`, `easting` for columns; `y`, `lat`, `latitude`, `northing` for rows), for the bands too. xarray's `to_raster` passes the array's own names |

```sh
terrio convert dem.tif dem.zarr --co FORMAT=ZARR_V3 --co GEOREFERENCING_CONVENTION=SPATIAL_PROJ --co OVERVIEW_LEVELS=AUTO
terrio convert dem.zarr preview.tif --overview 0
terrio convert dem.tif dem_levels.zarr --co FORMAT=ZARR_V3 --co GEOREFERENCING_CONVENTION=SPATIAL_PROJ --co OVERVIEW_LEVELS=2,4 --co MULTISCALES_LAYOUT=LEVEL_GROUPS
terrio convert dem.tif dem_sharded.zarr --co FORMAT=ZARR_V3 --co COMPRESS=ZSTD --co BLOCKSIZE=256,256 --co SHARD_SIZE=4096
```

### Icechunk

An [Icechunk](https://icechunk.io) repository (Zarr arrays with commits, branches and tags) is opened
as a Zarr store is: `terrio info repo`, or `terrio info 'ZARR:"repo":/group/array'` for one of its
arrays. It is read only, at the last commit of `main` when it was opened. A window reads the chunks it
covers, found through the repository's manifests.

Another branch, a tag or an earlier commit is chosen as in GDAL 3.14:

```sh
terrio info "ICECHUNK:s3://bucket/dem.icechunk?branch=dev"
terrio info "ICECHUNK:dem.icechunk?tag=v1"
terrio info "ICECHUNK:dem.icechunk?snapshot=K605T345WYHRPDVZS240"
```

`terrio info` lists the arrays of a group with the revision in their names
(`ZARR:"/vsiicechunk/{dem.icechunk?tag=v1}":/group/array`). A revision that the repository does not have,
or a misspelt one, is an error.

A local repository is known by its files, whatever its name. One on a server or an object store is
read in place, and known by a name ending in `.icechunk` (`s3://bucket/dem.icechunk`); name others
`ZARR:"s3://bucket/path"`, where a Zarr store is looked for first (a few more requests).

Format versions 1 and 2 (2.1 included) are read. The next version, whose format is not settled, is
refused with an error naming its number. In version 1, where a branch or a tag is a file, only names of
letters, digits, `-`, `_` and `.` are read.

Virtual chunks (parts of netCDF, HDF5 or TIFF files outside the repository) are read from `s3://`,
`gs://`, `az://` and `http(s)://` files. A chunk whose file changed since the commit is an error, when
the repository has the file's `ETag` or date and the server checks them. Local files and names relative
to a container of the repository's configuration (`vcc://`) are refused when a read needs one. The
official library reads the files as the repository's configuration says; terrio uses your own settings
(region, endpoint, keys). For a repository on a server, set `TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES`
to let it use your keys or headers for the files it names, as [for STAC](#stac): without it, such a read
is an error. Files on the repository's own `http(s)://` server get your headers without it, as the
repository does. Files that anyone may read need no keys (`AWS_NO_SIGN_REQUEST=YES` when you have some).

The reader is terrio's own, in pure Rust, from the format's
[specification](https://icechunk.io/en/stable/reference/spec/) and the FlatBuffers schemas of Icechunk
2.4.2. The official `icechunk` crate is asynchronous and adds about a hundred crates to terrio's, for
commits that terrio does not make; `icechunk-format` needs the C Zstandard library and a newer Rust
than terrio supports. `crates/terrio/src/drivers/icechunk.rs` says what to compare for a new version.

## STAC

[STAC](https://stacspec.org) documents, local or remote, open as datasets, as GDAL's STACIT driver
and GeoJSON driver read them:

- An Item, ItemCollection (a STAC API search result), Collection or Catalog is a vector layer of
  item footprints. Fields are the items' properties, their other members (`stac_version`, `links`,
  `stac_extensions`, `collection`) and each asset's members as `assets.<asset>.<member>`, as
  `ogrinfo` reads them. Search results are followed through their `next` links, collections
  through their `item` and `items` links, up to 1000 items.
- `terrio info item.json` lists the item's assets as subdatasets: `STAC:"item.json":asset` (or
  `item.json!asset`) opens one, its href resolved against the item's location. COGs are read in
  place.
- `terrio info` on an item collection or search lists GDAL STACIT's subdatasets: one mosaic per
  collection, asset and CRS. `STACIT:"source":asset=red` (with `collection=` and `crs=` filters,
  and terrio's `resolution=highest|lowest|average` and `max_items=N`) is a mosaic of the asset over
  the items: items drawn in ascending datetime order, at their average resolution, read by window
  from their files.
- Search pages are followed through `next` links that are `GET` or `POST` requests (with the
  link's `body`, `merge` and `headers`, as STAC API paginates `POST` searches), and
  `STACIT:"search-url":asset=red,method=POST` sends the URL's query parameters as a `POST` search
  body, as pystac-client builds it (`bbox`, `collections`, `ids` and `sortby` as arrays, `query`,
  `filter` and `intersects` as JSON, dates and months as RFC 3339 intervals).
- Assets on Microsoft Planetary Computer are signed: the Azure Blob Storage hrefs of items read
  from its API (or linking to it) get a SAS token from its token endpoint, as
  `planetary_computer.sign()` adds them, one per storage account and container, renewed before
  it expires. `PC_SDK_SUBSCRIPTION_KEY` is sent as the API key when set; `TERRIO_STAC_SIGN=none`
  (or `sign=none` in a `STACIT:` name) turns signing off, and `planetary_computer` signs every
  Azure Blob Storage href, of items read from files too.

- An item of the [tiled-assets](https://github.com/stac-extensions/tiled-assets) extension
  (asset templates such as `./{TileMatrixSet}/{TileMatrix}/{TileRow}/{TileCol}.tif` over OGC tile
  matrix sets) opens as one raster, as GDAL's STACTA driver opens it: its last tile matrix,
  over the tiles its `tiles:tile_matrix_links` limits allow, is the full resolution, and the
  others are its overviews (cut to its extent, as `gdal_translate -projwin` cuts them in GDAL's
  driver, when theirs differs). Windows read only the tiles they touch, local or remote. The band
  count, data type and nodata value are the asset template's `raster:bands` (or STAC 1.1
  `bands`), else those of a first tile; the item's properties (but `tiles:` and `proj:`) are its
  metadata. An item of several asset templates or tile matrix sets lists GDAL's subdatasets,
  `STACTA:"item.json":asset` or `STACTA:"item.json":asset:tile_matrix_set`, and opens as the first.
  A tile that cannot be opened is an error unless `GDAL_STACTA_SKIP_MISSING_METATILE=YES`, which
  reads it as nodata (0 without a nodata value). Bands of different `raster:bands` data types
  are read as one type, `Float64`, with the first band's nodata value. `gdal raster tile
  --webviewer stac` writes such items.

```sh
terrio info "https://earth-search.aws.element84.com/v1/search?collections=sentinel-2-l2a&bbox=-105.05,40.5,-104.95,40.6&datetime=2023-07-05"
terrio convert 'STACIT:"https://earth-search.aws.element84.com/v1/search?collections=sentinel-2-l2a&bbox=-105.05,40.5,-104.95,40.6&datetime=2023-07-05":asset=red' red.tif --srcwin 9980 9980 512 512
terrio info 'STAC:"https://earth-search.aws.element84.com/v1/collections/sentinel-2-l2a/items/S2B_13TDE_20230705_0_L2A":red'
# Planetary Computer: a POST search, its pages followed, its assets signed
terrio convert 'STACIT:"https://planetarycomputer.microsoft.com/api/stac/v1/search?collections=sentinel-2-l2a&bbox=-105.3,39.95,-105.2,40.05&datetime=2024-07-01/2024-07-10":asset=B04,method=POST' b04.tif --srcwin 5000 5000 512 512
# Tiled assets (STACTA): a pyramid written by GDAL, read by window and by overview
gdal raster tile --format GTiff --webviewer stac --max-zoom 12 landsat.tif pyramid
terrio info pyramid/stacta.json
terrio convert pyramid/stacta.json window.tif --srcwin 4000 3000 512 512
terrio convert 'STACTA:"https://example.com/pyramid/stacta.json":bands' preview.tif --overview 2
```

## Vectors

| Name | Format | Read | Write | Extensions |
|---|---|---|---|---|
| GPKG | GeoPackage | ✓ | ✓ | gpkg |
| Parquet | GeoParquet | ✓ | ✓ | parquet, geoparquet |
| FlatGeobuf | FlatGeobuf | ✓ | ✓ | fgb |
| ESRI Shapefile | Shapefile | ✓ | ✓ | shp |
| GeoJSON | GeoJSON | ✓ | ✓ | geojson, json |
| CityJSON | CityJSON 1.1 and 2.0 (flat XYZ view) | ✓ | ✓ | city.json, cityjson, json (by content) |
| CityGML | CityGML 2.0 and 3.0 (flat XYZ view) | ✓ | ✓ | citygml, gml/xml (by content) |
| INTERLIS | INTERLIS 2.3 transfer files (XTF), one layer per class, read without the `.ili` model | ✓ | — | xtf (by content) |
| WFS | Read-only WFS 1.0, 1.1 and 2.0 services | ✓ | — | WFS: endpoint or GetCapabilities URL |
| OAPIF | Read-only OGC API Features services | ✓ | — | OAPIF: service, collections or items URL |
| ESRIJSON | JSON of ArcGIS feature-service queries, from files and URLs | ✓ | — | json (by content), query URLs |
| ESRIPBF | Protocol buffers of ArcGIS feature-service queries, from files and URLs | ✓ | — | pbf (by content), query URLs |
| GeoJSONSeq | GeoJSON text sequences (a feature per line) | ✓ | ✓ | geojsonl, geojsons, geojsonseq |
| CSV | CSV with X/Y or WKT columns | ✓ | ✓ | csv, tsv |
| XLSX | Office Open XML spreadsheets, a layer per worksheet | ✓ | ✓ | xlsx, xlsm |
| KML | KML | ✓ | ✓ | kml |
| KMZ | Zipped KML | ✓ | ✓ | kmz |
| GML | GML | ✓ | ✓ | gml |
| GPX | GPS Exchange Format | ✓ | ✓ | gpx |
| DXF | AutoCAD DXF (ASCII and binary read; ASCII write) | ✓ | ✓ | dxf |
| DWG | AutoCAD DWG | ✓ | ✓ | dwg |
| TopoJSON | TopoJSON | ✓ | ✓ | topojson |
| MapInfo File | MapInfo TAB and interchange format | ✓ | ✓ | tab, mif |
| OSM | OpenStreetMap PBF and XML | ✓ | | osm.pbf, osm |
| HECRAS | HEC-RAS geometry and plan HDF5 (the `hecras` feature) | ✓ | | g##.hdf, p##.hdf (by content) |
| PMTiles | PMTiles v3 vector tiles (MVT) | ✓ | ✓ | pmtiles |
| MBTiles | MBTiles vector tiles (MVT) | ✓ | ✓ | mbtiles |
| MVT | Mapbox Vector Tiles: a tile, or a directory of tiles | ✓ | ✓ | mvt, z/x/y.pbf |

CSV/TSV, MapInfo MIF/MID, Shapefile DBF, FlatGeobuf, Parquet and Arrow imports
preserve every declared attribute column when names repeat. Repeated names gain
`_2`, `_3`, ... suffixes without taking another original column's name. Names
remain case-sensitive, and field order, types and values stay aligned. This is
Terrio's naming policy rather than a claim of identical naming in other readers.
GeoParquet Arrow exports also retain each physical column's own values and type.
Names are assigned before projection and bbox filtering, so `columns=["count_2"]`
selects the renamed second column consistently when the file declares `count` twice.
Empty GeoParquet attribute names receive `field_N` names, with collisions resolved by
the same suffix policy. Column selection prefers an exact resolved name before falling
back to case-insensitive matching, so `count_2` and `COUNT_2` remain independently selectable.

GeoJSON writing keeps coordinates in the layer's CRS by default and names a
registered CRS in a GeoJSON 2008 `crs` member (EPSG, ESRI and IAU_2015). WGS 84
needs no member. A retained definition without a usable authority code, such as
a custom projection or engineering grid, is refused instead of silently writing
it as WGS 84. Reproject with `Layer.to_crs("EPSG:4326")` or CLI
`--lco RFC7946=YES` when a transformation exists, or choose a format that stores
CRS definitions, such as GeoPackage. RFC 7946 output reprojects to WGS 84 and
omits the `crs` member. The pyogrio facade uses the same naming/refusal policy
and retains its explicit OGC CRS84 spelling for WGS 84.

GeoJSON and GeoJSON text sequence properties holding arrays are typed as GDAL's GeoJSON
reader types them: `IntegerList`, `Integer64List`, `RealList`, `StringList`, or `IntegerList`
of the `Boolean` subtype, by the arrays' elements and the values around them in feature order
(an integer and an integer list make an integer list, an empty array keeps a list's type); an
empty array alone, an array with a null or mixed elements, and an object are JSON. A list field
holds each value as a JSON array of its type, converted as GDAL converts it (a scalar becomes a
list of one, a boolean in a number list 0 or 1), and `VectorDataset.ogr_type` (Rust),
the streamed layers' `ogr_type`, `export-schema`, and the `list_types` of Python's
`VectorDataset` and `Layer` (JavaScript: the dataset's `listTypes`, by layer, then field, such as
`{ roads: { lanes: "IntegerList", flags: "IntegerList(Boolean)" } }`) report its OGR type. In
Python and JavaScript, the layers of a dataset read from a file and their `to_crs` keep these types;
a layer or dataset made by another operation, such as a SQL query, can report none. The
types and values are GDAL 3.13.2's, except that the reals of a string list are written as terrio
formats reals, not as the file spells them. OGC API Features properties holding arrays of
scalars are typed the same way, as GDAL's OAPIF driver types them, whether or not the
collection's schema declares them arrays.

Other formats record their lists too: GML (see [GML list properties](#gml-list-properties)),
GeoParquet and Parquet list columns, and the list fields of datasets read through the GDAL
fallback (a `GDAL:` path, or a format terrio has no driver for, such as an OGR SQLite file),
which keep the type GDAL reads, with the `Boolean`, `Int16` or `Float32` subtype. GeoParquet's
`List`, `LargeList` and `FixedSizeList` columns are typed as GDAL 3.13.3's Parquet driver types
them: of booleans `IntegerList(Boolean)`, of 8, 16 and 32-bit integers (but unsigned 32-bit)
`IntegerList`, of unsigned 32-bit and signed 64-bit integers `Integer64List`, of unsigned 64-bit
integers, decimals and doubles `RealList`, of half and single-precision reals
`RealList(Float32)`, and of strings `StringList`; a null element is 0 (`false`) in an integer
list and in a list of unsigned 64-bit integers, an empty string in a string list, and null in a
list of other reals or decimals, as is a real
that is not finite (GDAL reads NaN, which JSON cannot hold). Lists of lists, structs, binaries,
dates or dictionaries, list views and maps stay JSON text: GDAL makes JSON of lists of lists
and structs and of maps, a `StringList` of the raw bytes of binaries, and leaves the others out.
GDAL reads the value bit of a null element of a boolean list, which Parquet leaves undefined;
terrio reads `false`. The field operations do not change fields to lists or create them, and the
lists of other formats are still JSON text of type `String(JSON)`.

GeoParquet output holds the list fields of a file read by any of these formats as list columns,
of the types GDAL 3.13.3 writes: `list<int32>`, `list<int64>`, `list<double>`, `list<string>`, and
`list<bool>`, `list<int16>` or `list<float>` for the subtypes. `terrio convert` and
`terrio.convert`, the `write` and `to_bytes` of Python's `Layer`, the `write` of a dataset of one
layer, and JavaScript's `toBytes` do (Rust: `ParquetOptions::list_types`). `--append` keeps the
list columns of the file whose new values have the same type (integer lists read from 8- or 16-bit
Parquet columns are rewritten as `list<int32>`). The result of an SQL statement, and
features appended with values of another type, are JSON text.

A local vector file whose name points to no driver (`data`, `data.txt`, `data.xml`) is identified
by its first 16 KiB. A JSON root `type` of `FeatureCollection`, `Feature` or a geometry type is
read as GeoJSON, and an XML root element `FeatureCollection` as GML, as a remote response under
such a name is; CityJSON, CityGML, ESRI JSON and ESRI protocol buffers are read by their drivers.
Other content under such a name is not recognized: JSON whose root `type` is missing or lies past
those 16 KiB, and GPX, KML, OSM XML, TopoJSON and GeoJSON text sequences, which need their
extension. An allow-list judges the format the file holds: content whose driver it leaves out is
refused, naming that format. JSON without a root `type` in its first 16 KiB is named GeoJSON
too, so a list without GeoJSON refuses it as GeoJSON.

### CityJSON

The pure-Rust `CityJSON` reader accepts versions 1.1 and 2.0, including quantized XYZ
vertices, affine geometry templates, MultiSurface/CompositeSurface, Solid (all shells),
MultiSolid/CompositeSolid, MultiPoint and MultiLineString. Use `.city.json` or
`.cityjson`; `.json` is distinguished from GeoJSON by its root `type`, even when
the type follows a large vertex/object payload. Bounded header identification can
only report a root type present within its header limit.
The top-level `transform` object is required by both supported versions; template
vertices remain unquantized as specified.

The single `CityJSON` layer is a **flat vector view**: each face is a polygon with Z
and interior rings; lines and points are separate features. Nonspatial objects
remain null-geometry features. Fields are `city_id`, `city_type`, `lod`, `parents`
(a JSON array), `attributes` (a JSON object), `geometry_type` and `semantics` (the
source geometry's complete JSON semantics object, repeated on its primitives).
`surface_semantics` contains the JSON semantic record resolved for that particular
face (for example `RoofSurface` with its properties), or null for unclassified faces.
Rings with fewer than three distinct XYZ positions cannot form polygons in this
view. Degenerate interior rings are omitted; a degenerate exterior omits its face.
Surviving faces keep their original semantic records. Integer `skipped_rings` and
`skipped_faces` fields report totals for the source geometry, repeated on each
surviving primitive. If no primitive survives, a null-geometry feature retains the
object metadata and counts. These counts are not totals to sum across features.
The test is limited to distinct XYZ positions; collinear rings with at least three
distinct positions are retained. No area or general polygon-validity test is applied.
Invalid indices and malformed boundary/semantic nesting still fail explicitly.
`metadata.referenceSystem` supplies the CRS; absent CRS stays unknown. Coordinates
retain the source XYZ order rather than applying geographic axis swapping.
An explicitly declared CRS must be a supported string; malformed or unsupported
declarations fail instead of silently assigning an unknown or guessed CRS.

This view retains vertical faces but does not model solids, shell membership or
the object hierarchy as geometry. It does not preserve textures, materials,
extensions or general city-model metadata. CityJSONFeature sequences are outside
this reader. Unsupported geometry types and invalid vertex/template references
fail explicitly. Reading currently materializes the document and flat features;
there is no spatial/window index.
The flat view owns repeated attributes and semantics text. Its estimated feature
payload (text, coordinates and feature containers) is limited to 256 MiB; larger
expansions fail with a request to split the model. This is an expansion limit,
not a bound on total process memory or input parsing. Template vertices are
decoded once, and only referenced template coordinates are transformed per instance.
Whole source semantics are repeated as owned text. A local connected 1,000-face
CompositeSurface example used 68,723 input bytes and 26,966,000 bytes of owned field
text; larger single geometries can reach the expansion limit. Run
`python scripts/benchmark_json_dispatch.py DATA` to reproduce this observation.
The JSON parse also uses the existing GeoJSON allocation preflight; neither probe
nor payload accounting is a total resident-memory guarantee.
The `.city.json` extension selects the CityJSON driver for both reading and writing.

The `.json` root-type probe scans the already-read buffer without reopening the
file and borrows valid UTF-8; malformed UTF-8 is rejected without an owned decoded
copy. A local Linux development-build observation on equal 16,777,271-byte files
read 16,875,575–16,875,576 bytes in five calls for either root-type position,
including bounded header probes. Mean opens were 52 ms with an early type and
114 ms with a late type (three warmed runs). These observations are not performance
thresholds; the benchmark above records actual counters and timings.

The writer produces CityJSON 2.0 by default, or 1.1 with
`terrio convert input.city.json output.city.json --cityjson-version 1.1`.
Rust uses `VectorWriteOptions.cityjson_version`, Python uses `cityjson_version`
on `write_vector`, `convert`, layer/dataset `write` and layer `to_bytes`, and
JavaScript uses `toBytes("output.city.json", {cityjsonVersion: "1.1"})`.

Layers with `city_id` and `city_type` fields use the city-object convention:
`lod` is optional (null or empty text defaults to `"0"`), and `parents`, `attributes` and
`surface_semantics` contain JSON text when present. Other columns become object
attributes. Features sharing an ID are grouped by LoD and primitive type;
conflicting attributes, types or parents are errors. Core second-level types
(parts, installations, constructive elements, furnishings, rooms and building
subdivisions) require exactly one parent, as specified in CityJSON section 2.
This flat projection requires other core types to be unparented; it does not
reconstruct group membership or same-type transportation subdivisions.
Null-geometry objects remain.
Other layers become one `GenericCityObject` per feature, with generated IDs and
all columns as attributes. That generic type requires version 2.0. Several layers
can share a file when their CRSs are consistent and explicit IDs do not collide.

Polygons become `MultiSurface` (`CompositeSurface` for triangular `TINRelief`),
lines become `MultiLineString`, and points become `MultiPoint`. XYZ and holes are
retained; 2D input receives Z=0. A shared integer vertex pool and per-axis power-of-two
scales encode the coordinates within JavaScript's safe integer range. Quantization
can change the last floating-point bits; comparisons allow half a step plus four
ULPs (constant axes use ULPs only). Rings or lines that collapse are rejected.
Measured M coordinates are not representable and must be removed before writing.
A declared CRS needs a valid EPSG URI; unsupported or unregistered CRSs must be
reprojected first. Unknown CRS remains absent.

The writer retains supported per-face classification and properties, not source
solid/shell topology or semantic parent/child indices. It rebuilds object children
from the retained structural parent IDs. Group membership, same-type transportation
subdivisions, materials, textures, templates and extensions are not reconstructed. Supported
CityGML Window/Door objects use a lossy `BuildingConstructiveElement` projection,
with the original class in `terrio:sourceCityType`. This is Terrio’s identity-preserving
projection, not a normative CityGML-to-CityJSON equivalence: the CityJSON
[specification](https://www.cityjson.org/specs/2.0.2/#3.3) represents Window/Door
as surface semantics, while its core object types omit filling elements. Other
supported aliases are Room/Storey, BridgeConstructionElement, HollowSpace/TunnelRoom,
Square, GenericOccupiedSpace/GenericUnoccupiedSpace and the IntBuilding/Bridge/TunnelInstallation
classes. They retain the original type in `terrio:sourceCityType`. Other CityGML
classes, including traffic subdivisions and relief aggregations, fail explicitly.
Second-level target objects need their required containing parent; a standalone
Door, Window, installation or Storey is refused rather than assigned an invented parent.
Unsupported object/classification
types fail explicitly. Reader diagnostics are not city-model attributes and are
not written. Both `city_id` and `city_type` columns enable the flat city-model
interpretation. Without that pair, ordinary vector columns (including a lone
`city_id` or `city_type`) remain ordinary attributes on generated generic objects.
Null-valued columns remain explicit JSON null attributes. Conflicting values or
number types between the JSON attributes and scalar columns are rejected.
Writers build the complete vertex pool, JSON tree and output buffer in memory;
large models can require several times their encoded size. These are flat conversions, not lossless city-model round trips.

The [CityJSON 1.1](https://www.cityjson.org/specs/1.1.3/) and
[2.0 specifications](https://www.cityjson.org/specs/2.0.2/) and their published JSON
Schemas define conformance. GDAL 3.13.3 has no CityJSON driver.

### Curved geometries

Terrio represents the five ISO SQL/MM (GDAL RFC 49) circular-arc curve geometry types in its
native vector model (`CircularString`, `CompoundCurve`, `CurvePolygon`, `MultiCurve`, and
`MultiSurface`, with XY/XYZ/XYM/XYZM coordinates) and preserves exact circular-arc envelopes and
control-point reprojection.

- **Lossless curve I/O**: GeoPackage (ISO WKB with automatic `gpkg_geom_*` registration in
  `gpkg_extensions` and exact arc R-tree envelopes), GML 3.2 / XPlanGML (`gml:Curve`,
  `gml:CompositeCurve`, `gml:Arc`, `gml:ArcString`, `gml:Circle`, `gml:ArcByCenterPoint`,
  `gml:CircleByCenterPoint`, `gml:Polygon`/`gml:Surface`/`gml:PolygonPatch` with `gml:Ring`,
  `gml:MultiCurve`, `gml:MultiSurface`), GeoParquet WKB, ISO WKB / EWKB, ISO WKT / EWKT,
  and INTERLIS 2.3 `ARC` segments (read).
- **Linear-only formats** (GeoJSON, Shapefile, FlatGeobuf, KML, GPX, MapInfo, TopoJSON, MVT, etc.):
  curves are approximated on write at GDAL's default 4° arc step. Use
  `terrio set-geom-type --linear` or `--curve` (and `--geometry-type`) to convert explicitly.
- **Explicitly refused**: CityGML/CityJSON writers refuse non-linear curves rather than
  silently approximating city-model geometry.

### GML axis order

The simple-feature GML reader normalizes authority-order identifiers (URNs and
modern `/def/crs/` URLs) to GIS XY using the CRS's declared horizontal axes. This
includes latitude-first geographic CRSs and northing-first projected CRSs such as
EPSG:6708. Short `EPSG:` names and legacy `epsg.xml#` URLs retain XY order; easting-first
projected CRSs retain XY for every identifier form. Heights are preserved. The GML
writer names EPSG, ESRI and IAU_2015 authorities and emits authority-order coordinates
and envelopes for their URNs. A retained definition with no nameable authority is
refused before creating the GML or its schema file. This includes unregistered compound
CRSs such as `EPSG:6341+5773`; compound URNs are read but not written. Reproject to a named CRS or use
a format that stores the definition, such as GeoPackage. WFS 1.1/2.0
bounding boxes follow the advertised authority order; WFS 1.0 bounding boxes use XY.
CityGML currently applies authority-axis normalization only to EPSG identifiers;
its ESRI and IAU identifiers do not share the simple-feature GML axis handling.
Standalone layers with conflicting coordinate-axis declarations, including nested geometry
members, are refused. Unknown EPSG identifiers are written with short `EPSG:` names and XY
coordinates, preserving coordinate values on a local round trip; their custom CRS definition
cannot be reconstructed from the code alone. Writing such a name warns that Terrio will read
it without a CRS. Reading an unresolved simple `srsName` also warns, while retaining features
and coordinates. GeoJSON and TopoJSON refuse an unresolved CRS name before
creating output because their name-only metadata cannot preserve the definition.

Older Terrio versions wrote XY coordinates under northing-first projected EPSG URNs. Such
files can be read with `--oo SWAP_COORDINATES=NO` (see below; the warning that their coordinates
stay in file order is expected for them, and their CRS is correct), or with their `srsName` changed
to the short `EPSG:` form; the automatic axis handling honors the declared authority order and
cannot distinguish those old files from valid GML.

### GML streaming

Local GML feature collections are read a feature at a time, without a tree of the whole document,
by `terrio convert`, `open_vector`, and the stream readers (`terrio::stream::open_layers`, Python's
`open_stream` and `iter_features`). `terrio convert` and the stream readers hand on each batch of
features before the next is read, so their memory does not grow with the document; `open_vector`
returns whole layers, so its memory grows with the decoded features (not with the document's
tree). As GDAL's GML reader does, the document is read
twice: a first pass finds the layers (one per feature type, under `featureMember`, `member` or
`featureMembers`), their fields and types (from the application schema, or inferred from the
values) and their CRS (from the first geometry's `srsName`, or the collection's `boundedBy`); a
second pass decodes the features. Each layer opened as a stream reads the document again for its
own features. The features, fields, types and CRS are those of reading the whole document, the
open options included. A feature is held whole while it is decoded: a document with a feature
larger than 256 MiB is read whole instead. Keep the file unchanged while it streams: a stream stops with an error
when the file's length or modification time differs from the first pass's, but an edit that
keeps both is not detected.

These are read as a whole document tree, as before: CityGML models, UTF-16 documents, a document
whose root element is itself the feature, layers with a three-dimensional compound CRS, layers
whose geometries name another CRS or axis convention than the layer's (or more than 64 distinct
`srsName` values), and documents the first pass cannot read, whose whole reading reports the
error. Documents that are not UTF-8 stream as Latin-1, as they are read whole. The stream readers
stream local files named `.gml`; other GML sources (URLs, files in archives) are opened as
`open_vector` opens them, and their layers handed out from memory.

### GML open options

GML documents take GDAL's GML open options, by their GDAL names, through `terrio convert --oo`
and `terrio info --oo` (and so MCP), Python's `options` on `open_vector` and `info`, JavaScript's
`openOptions` on `openVector`, and Rust's `VectorOpenOptions::gml` (`terrio::GmlOpenOptions`). They
apply to GML files, GML bytes and GML documents read from a URL (a direct GetFeature URL
included). The `WFS:` service driver does not take them yet and refuses them with an error. In a build with the `gdal` feature, a GML
document terrio refuses is retried through GDAL (or the `TERRIO_WBVECTOR_FALLBACK` reader) only
under the default options: those readers would ignore options set here, so with any of them set
the refusal is returned instead.

| Option | Values | Meaning |
|---|---|---|
| `SWAP_COORDINATES` | `AUTO` (default), `YES`, `NO` | `AUTO` swaps a layer's coordinates when its `srsName` declares authority order (a URN or an OGC `/def/crs/` URL) and the CRS is north/east or latitude/longitude. `YES` swaps the first two coordinates of every geometry, whatever its `srsName` says or lacks; `NO` never swaps. |
| `INVERT_AXIS_ORDER_IF_LAT_LONG` | `YES` (default), `NO` | With `NO`, `SWAP_COORDINATES=AUTO` does not swap: coordinates keep the file's order. A layer whose authority-order coordinates stay in file order this way (or with `SWAP_COORDINATES=NO`) is read with a warning: unless the file wrote them east/north, its CRS no longer describes their order. |
| `GML_FIELDTYPES` | `AUTO` (default), `ALWAYS_STRING` | `ALWAYS_STRING` reads every attribute as a String field holding the element's text exactly as the document gives it: `0025` stays `0025`, `0.1500` stays `0.1500`, and surrounding spaces are kept. An empty element is null. A property repeated in a feature is a `StringList` whose items keep their text the same way. |
| `XSD` | path or HTTP(S) URL | The application schema to use instead of the `.xsd` file next to the document (and for bytes and URLs, which have none). A schema that cannot be read is an error (an argument error for a path, an HTTP error for a URL that cannot be fetched or is answered with an error status); one that does not describe a feature type falls back to inference with a warning. A relative path resolves against the working directory, not the document's directory. A local schema must be a regular file; the `.xsd` next to a document gets the same checks, and one they refuse is skipped with a warning. A schema is read up to 16 MiB, and neither a parse error nor the warning for a schema that does not describe a feature type quotes its text. URLs need the `remote` feature; WebAssembly builds have no file system for paths. |

`XSD` is an explicit read, like an input path or URL: a URL goes through the same HTTP client,
TLS, proxy and redirect settings as an input URL, and a path is not confined to a directory, as
input paths are not. The driver allow-list (`TERRIO_ALLOWED_DRIVERS`) does not apply to it, and its
errors say whether the location could be read and parsed. Services
that pass untrusted option dictionaries (an MCP host, a web service) should allowlist the
options they accept, and leave `XSD` out unless callers may read files and URLs. Restricted MCP tool calls
(`terrio mcp`) refuse `XSD`; the browser UI's runs accept it.

`GML_SWAP_COORDINATES` and `GML_INVERT_AXIS_ORDER_IF_LAT_LONG`, GDAL's configuration option
names, are accepted as aliases. To fix servers that write EPSG:2176-2180 northing first under a
short `EPSG:` name, or that declare the wrong CRS, combine the options with `--s-srs`, which
replaces the source CRS before `--t-srs` reprojects:

```sh
terrio convert parcels.gml parcels.gpkg --oo SWAP_COORDINATES=YES --s-srs EPSG:2180 --t-srs EPSG:4326
terrio convert parcels.gml parcels.csv --oo GML_FIELDTYPES=ALWAYS_STRING --oo XSD=describe_feature_type.xsd
```

Differences from GDAL (compared with 3.12.1): GDAL takes `GML_FIELDTYPES` only as a configuration option
and applies it only to fields found without a schema, keeping the types a schema declares; terrio
makes every field a string, schema or not, so that declared decimals keep their source text.
GDAL also drops an attribute's leading spaces, which `ALWAYS_STRING` keeps. With
`INVERT_AXIS_ORDER_IF_LAT_LONG=NO`, GDAL reports the CRS with its authority axis mapping;
terrio layers always use the traditional GIS order, so the coordinates no longer follow the
layer's CRS: override it with `--s-srs` in the same conversion that reprojects with `--t-srs`
(`--a-srs` assigns the output CRS after any reprojection, so use it only in a conversion that
does not reproject). Without a schema,
a number written with a leading zero (`0025`) is text, as in GDAL.

### GML write options and geometry-level GML

GML 3.2 output takes two layer creation options through `terrio convert --lco`, Python's `options`
on `write_vector` / `Layer.write` / `Layer.to_bytes`, JavaScript's `creationOptions`, and Rust's
`VectorWriteOptions::gml` (`terrio::GmlWriteOptions`):

| Option | Values | Meaning |
|---|---|---|
| `SRSNAME_FORMAT` | `OGC_URN` (default), `OGC_URL`, `SHORT` | How `srsName` is formatted (`urn:ogc:def:crs:EPSG::25832`, `http://www.opengis.net/def/crs/EPSG/0/25832`, or `EPSG:25832`). `OGC_URN` and `OGC_URL` swap XY for north/east authority CRSs; `SHORT` keeps traditional GIS XY order. |
| `COMPOUND_CURVE` | `COMPOSITE_CURVE` (default), `CURVE` | `COMPOSITE_CURVE` writes `CompoundCurve` geometries as `<gml:CompositeCurve>` of `<gml:curveMember>`s (and curved polygon rings as multiple `<gml:curveMember>`s), matching GDAL 3.13.3. `CURVE` writes a single `<gml:Curve>` with `<gml:segments>` (`<gml:LineStringSegment>` and `<gml:ArcString>`). |

Single GML, GeoJSON / JSON-FG, ISO WKB, PostGIS EWKB, and WKT geometries can also be parsed,
formatted, transformed, and converted without a layer wrapper:

- **Rust**: `Geometry::from_gml`, `Geometry::from_gml_with_options`, `Geometry::to_gml`,
  `Geometry::from_geojson`, `Geometry::to_geojson` (`GeoJsonGeometryOptions`), `Geometry::to_jsonfg`,
  `Geometry::from_wkb`, `Geometry::to_wkb`, `Geometry::from_ewkb`, `Geometry::to_ewkb`,
  `Geometry::is_curved`, `Geometry::has_arcs`, `Geometry::to_multi`, `Geometry::to_single`,
  `Geometry::force_to`, `Geometry::reproject`, and `Transformer::transform_geometry`.
- **Python**: `terrio.Geometry` (`from_gml`, `from_geojson`, `from_wkb`, `from_ewkb`, `from_wkt`,
  `to_gml`, `to_geojson`, `to_jsonfg`, `to_wkb`, `to_ewkb`, `to_wkt`, `to_linear`, `to_curve`,
  `to_multi`, `to_single`, `force_to`, `reproject`, `bounds`, `is_curved`, `has_arcs`, `has_z`,
  `has_m`) plus WKB-in/WKB-out functions (`gml_to_wkb`, `wkb_to_gml`, `geojson_to_wkb`,
  `wkb_to_geojson`, `reproject_wkb`, `to_linear_wkb`, `to_curve_wkb`, `is_curved_wkb`, `wkb_bounds`,
  `to_multi_wkb`, `to_single_wkb`, `force_to_wkb`, `wkb_to_ewkb`).
- **JavaScript / WebAssembly**: `Geometry` (`fromGml`, `fromGeojson`, `fromWkb`, `ewkbSrid`,
  `fromWkt`, `toGml`, `toGeojson`, `toJsonfg`, `toWkb`, `toEwkb`, `toWkt`, `toLinear`, `toCurve`,
  `toMulti`, `toSingle`, `forceTo`, `reproject`, `bounds`, `isCurved`, `hasArcs`, `hasZ`, `hasM`).

### GML list properties

GML properties are typed as GDAL's GML reader types them. A property the `.xsd` next to the file
declares with a `maxOccurs` other than `1` is an `IntegerList` (`xs:integer`, `xs:short`),
`Integer64List` (`xs:long`, `xs:unsignedLong`), `RealList` (`xs:decimal`, `xs:double`,
`xs:float`), `StringList` (`xs:string`) or `IntegerList` of the `Boolean` subtype (`xs:boolean`);
dates and times stay scalars. Without a schema (or from memory), a property repeated in a feature
becomes a list of the type of its values, inferred value by value in feature order as GDAL infers
it: an integer and an integer list make an integer list, integers and reals a real list, numbers
and text a string list, and repeated dates or times stay one date or time. A list field holds each
value as a JSON array of its type, converted as GDAL converts it (`atoi`, `atoll` and `CPLAtof`:
`8x` is 8, text 0, and an integer beyond 32 bits in an integer list is truncated as on Linux and
macOS), and `VectorDataset.ogr_type` (Rust), the streamed layers' `ogr_type`, and `export-schema`
report its OGR type. As in GDAL, an empty element is left out, an element of spaces is an empty
value, `xsi:nil="true"` first in a feature makes the list null (later, it is GDAL's null marker
text, or 0), a property declared or inferred as a scalar reads its first value, and a scalar that
GDAL's second inference pass makes a list while it reads the features is unset (or its one
number). The types and values match GDAL 3.13.2 for GML 2, GML 3 and GML 3.2, with and without the
schema (`tests/data/gml_lists`). Scalar types keep terrio's inference: times are text, booleans
without a schema are text, and a feature's `gml:boundedBy` is not read as fields. WFS layers keep
scalar fields, and the GML writer writes a list field as its JSON text.

For repeating scalar types without a GDAL list mapping, such as `xs:token`, the
reader infers the list type from the values. Element references use `maxOccurs`
from the reference and the element type from the resolved declaration; an absent
`maxOccurs` defaults to a scalar. Terrio resolves some custom element references
that GDAL rejects: their declared type is retained, so referenced `xs:string`
values `1, 2` remain a string list where GDAL instead infers an integer list after
discarding that schema. Declared scalar strings retain their whitespace according
to the schema's whitespace facet, as before; GDAL removes leading whitespace.

### INTERLIS

The `INTERLIS` reader takes INTERLIS 2.3 transfer files (XTF) in UTF-8, by
`.xtf` or by a `TRANSFER` root in the 2.3 namespace, without their `.ili` model.
Each class or association is a layer named `Topic.Class`, with `TID` first (an attribute named
`TID` is the column `TID_1`, and two attributes that both end up in `TID_1` are an error).
Simple values are text; a reference is the identifier, or an object when it has a
`BID`, an `ORDER_POS` or association attributes; structures, `BAG` and `LIST`
are always a JSON array of `{"Model.Struct": {...}}`. The first geometry
attribute of a class supplies the layer's geometry (Point for one `COORD`,
MultiPoint for several, MultiLineString/MultiCurve, MultiPolygon/MultiSurface,
or GeometryCollection when kinds mix); `ARC` segments (`C1`/`C2`, `A1`/`A2`,
optional `C3`) are preserved as circular-arc curve geometries. Without the
model, layers have no declared geometry type (features in one layer may mix
types) and no CRS. Unknown line forms, `XMLBLBOX`, one-dimensional coordinates
and incremental transfers are errors. Model validation is not done. To keep the
references as GeoPackage relations, or to type the columns with the `.ili` models,
use [`terrio interlis-import`](cli.md#interlis-import).

`terrio convert` and `open_layers` read a local file as a stream: one pass spools
the objects of each class to a temporary file, from which each layer is read in
batches, so memory does not grow with the file. The layers, values and errors are
those of the whole read, and an object larger than 256 MiB is refused. The
temporary files take space of the order of the data in the system's temporary
directory; where that is a memory file system, set `TMPDIR` to a disk.

`open_vector` holds the file in memory whole. Input already in memory is limited
to 256 MiB; a file read from its path, including the local copy of a remote one,
is not capped by size, but is refused up front when the system cannot grant about
three times its size, because municipal exchange files exceed 1 GB (about 3.3 GB
of memory for 1.26 GB). Don't open files from untrusted sources without a memory
limit.

### CityGML

The pure-Rust `CityGML` reader accepts 2.0 and 3.0 city models, using namespace
URIs rather than prefix names. `.gml` is distinguished from ordinary GML by the
root CityModel; `.citygml` selects this driver explicitly. Ordinary GML retains
its sibling application-schema lookup. XML and local geometry XLinks are parsed
without fetching external resources; invalid XML, duplicate IDs, unresolved
references, reference cycles and malformed coordinate lists fail explicitly.
Reference expansion is limited to 1,000,000 visits within expanded subtrees,
including acyclic branching graphs; ordinary inline traversal does not consume
this budget. Reference-expanded primitive conversions additionally have a 64 MiB
coordinate-text work budget; repeated references with an already validated
CRS/dimension reuse validation. A global nesting limit of 256 includes linked city objects. Repeated
object references share their feature records and accumulate parent IDs. Repeated source properties are retained as JSON arrays.

The `CityGML` layer uses the eight common flat fields described for CityJSON,
without its skipped-ring/face counters. Rings with fewer than three distinct XYZ
positions fail explicitly rather than being skipped. Polygon faces retain
Z and interior rings; solids (including interior shells), composite surfaces,
triangle/rectangle patches, linear curves and point collections become ordinary
primitives. Local polygon references shared by a solid and its thematic boundary
produce one face per owner/LoD/orientation, with the boundary's semantic record in
`surface_semantics`. `semantics` stays null because CityGML has no CityJSON-style
indexed semantics object. Nested city objects retain parent IDs and nonspatial
containers. Missing object IDs receive generated IDs. Object properties are JSON
text; measurement units and code spaces are retained with their values.

Affine implicit geometry uses its matrix before adding the reference point and
promotes positions to XYZ, using zero for an absent input Z. Conflicting anchor
and relative-geometry CRSs are rejected.
Explicit and inherited coordinate dimensions override dimensions inferred from
the CRS when omitted. Position-level CRS declarations, legacy compound OGC URNs and
geographic authority-axis order are supported. A flat layer requires a consistent
CRS; mixing unknown and known CRSs, or distinct CRSs, fails explicitly.

UTF-8, Latin-1 and UTF-16 XML are supported. Undeclared input that is not valid
UTF-8 intentionally falls back to Latin-1 for compatibility; declare Windows-1252
explicitly when its additional characters are intended. Other declared encodings recognized
by `encoding_rs`, including Windows-1252, are decoded using their declaration. Identification examines at most
16 KiB; opening a named `.gml` can inspect beyond a long leading comment.

This is a materialized vector view with a 256 MiB raw XML limit checked before
decoding/tree construction and the shared 256 MiB estimated flat-feature payload
limit. A separate 256 MiB estimate bounds XML tree storage, including element,
attribute and text allocations with capacity slack. Local CityGML paths are
size-checked before payload allocation. Oversized shared XML names with an
inconclusive 16 KiB root prefix are refused; identified non-CityGML XML keeps its
existing read policy. These are allocation safeguards, not a total process-memory
ceiling. Transcoding can allocate an additional UTF-8 buffer; for example, Latin-1
can expand to twice its source size. The raw input and decoded text are separate
from the XML-tree and flat-payload estimates. Reference expansion has whole-document totals of one million node visits
and 64 MiB of coordinate text parsed through XLinks. A shared primitive with
contradictory thematic classifications is rejected. It does not
retain solid/shell topology, full city-model hierarchy,
textures/materials, ADE semantics or general metadata for lossless round trips.
External geometry references, linked coordinate/ring content, nonlinear curve
segments, RasterRelief coverage data and DTD/entity declarations are outside this
native reader. Builds with the optional GDAL backend retain Terrio’s normal
fallback policy; an explicit
`GDAL:` input selects GDAL directly.

The native writer defaults to CityGML 3.0. Select 2.0 with
`terrio convert source.city.json output.citygml --citygml-version 2.0`,
Python `citygml_version="2.0"`, or JavaScript `citygmlVersion: "2.0"`.
For a `.gml` filename, select `--format CityGML` explicitly; the default `.gml`
writer remains ordinary GML. Version options on other formats are rejected.

CityGML 2.0 building LoD 0 distinguishes a ground footprint from a roof outline.
Native GML reads retain `lod0FootPrint`/`lod0RoofEdge` in `geometry_type` and the
writer preserves those hints. GroundSurface/RoofSurface classification also
selects the corresponding property. For an unclassified flat input, choose
`--citygml-lod0-surface footprint` or `roof-edge` (Python
`citygml_lod0_surface`, JavaScript `citygmlLod0Surface`); otherwise the writer
rejects the ambiguity. This fallback requires CityGML 2.0 and never overrides a
source property or classification. Conflicting source hints fail explicitly.

The writer groups the common flat fields by `city_id` and emits supported native
object types, owning relationships and geometry properties in schema order.
Ordinary vector features become GenericCityObject in 2.0 and GenericOccupiedSpace
in 3.0. Faces use MultiSurface, curves use MultiCurve, and compatible point
properties retain points. TINRelief requires triangles without holes. Coordinates
are written as full-precision floating-point XYZ without integer quantization;
missing Z becomes zero, while M and nonfinite values are rejected.

Typed JSON attributes and original object IDs/types are retained in standard
GenericAttributeSet annotations with code space `urn:terrio:citygml:flat-object`.
Each ordinary primitive has a GML name annotation with code space
`urn:terrio:citygml:flat-primitive` retaining its fractional LoD and per-face source
properties. TIN triangles use an ordered table on their containing
TriangulatedSurface, with code space `urn:terrio:citygml:flat-patches`, because
GML surface patches cannot carry names. The table must match the native triangle
count. The native LoD is the integer part; a relief object requires one
unambiguous integer LoD. A geometry-free ReliefFeature retains an explicit
source LoD or derives it from agreeing components. Terrio reads these annotations
back into the flat fields; other software can read the native objects and geometry
and access the JSON as generic text. Geometry is always in the native GML
coordinates, never in an annotation. Standard generic attributes from other
producers retain scalar types, whitespace and set code spaces too.

Native thematic boundaries are used where the target class and LoD allow them.
CityGML 3.0 LoD 1 unclassified faces use GenericThematicSurface boundaries.
This flat conversion does not reconstruct solids/shells, appearance, templates,
indexed semantic tables or ADEs. Target classes, owning relationships and
class/LoD/geometry combinations unavailable in the selected version fail
explicitly. Multiple owning parents are rejected. In particular, CityGML 3.0 has
one explicit point property per object at LoD 0; other point arrangements need an
implicit representation, which this flat writer does not reconstruct.

A declared CRS needs an EPSG identifier or registered EPSG compound components;
unknown CRS stays absent. Nonspatial models retain their CRS in a GML name
annotation with code space `urn:terrio:citygml:crs`, without inventing an envelope.
Create mode replaces the complete model. Layer append/overwrite modes refuse an
existing CityGML model before modifying it, because layer names are not persistent
city-model identifiers.

Conformance follows the OGC [CityGML 2.0 encoding](https://schemas.opengis.net/citygml/2.0/)
and [CityGML 3.0 encoding](https://docs.ogc.org/is/21-006r2/21-006r2.html) and published
schemas. GDAL 3.13.3's partial CityGML reader is informational.

### WFS

Native builds with HTTP support read WFS 1.0.0, 1.1.0, 2.0.0 and 2.0.2 simple features without
GDAL. Use a `WFS:` prefix before an HTTP(S) endpoint, or open a URL containing
`SERVICE=WFS` and `REQUEST=GetCapabilities` directly. The capabilities document is
identified as WFS, rather than GML feature data.

```sh
terrio info 'WFS:https://example.org/ows' --json
terrio info 'WFS:https://example.org/ows' --layer 'namespace:roads'
terrio convert 'WFS:https://example.org/ows' roads.gpkg --layer 'namespace:roads' --oo WFS_PAGE_SIZE=500
terrio convert 'WFS:https://example.org/ows' parcels.csv -f CSV --lco GEOMETRY=AS_WKT --layer parcels --limit 3
terrio convert 'WFS:https://example.org/ows' parcels.gpkg --layer parcels --spat 2066000 7253000 2068000 7255000 \
    --oo WFS_VERSION=1.1.0 --oo WFS_SRSNAME=EPSG:3857
```

The CLI's `--limit` becomes the request's `COUNT` (WFS 2) or `MAXFEATURES` (WFS 1) unless
`--where`, `--sql` or `--spat` has to see the features first. `--spat`, in the layer's CRS,
becomes its `BBOX` unless `--sql`, `--spat-srs` or `--s-srs` is given. The features are still
filtered locally afterwards, including by any `--where`. Some MapServer services label
northing-first coordinates with a short `EPSG:` code, so they are read northing first, as GDAL
reads them, and the local filter then keeps none of the features the server matched;
the reader warns when no returned feature intersects the box. In Rust and Python,
`VectorOpenOptions.max_features` and `spatial_filter` set them.
`info` and `list_layers` take a version from a `VERSION` parameter in the endpoint URL.

A service summary and `list_layers` fetch capabilities only. JSON summaries have
`metadata_only: true` and null feature counts, not zero; fields are empty until a
layer is read. Selecting a layer for CLI `info` reads its schema and features to
report actual counts. Reads use `DescribeFeatureType` and `GetFeature`, preserving
the source namespace-qualified names, declared fields, source `gml_id` and default
CRS. Numeric feature IDs are zero-based offsets in the query's response order;
skipping features retains their original offsets in both paging modes. Source
`gml_id` values provide the service's identifiers. Empty layers retain their
schema and CRS. A read without a layer selection reads all advertised layers.

`VectorOpenOptions.wfs` in Rust and the `options` mapping in Python accept the
same options as CLI/MCP `--oo`:

| Option | Default | Behavior |
| --- | --- | --- |
| `WFS_PAGE_SIZE` | 1000 | Positive feature count requested per page. |
| `WFS_PAGING` | automatic | WFS 2 pages when the service advertises `ImplementsResultPaging`, as GDAL 3.13.3 does; otherwise, and for WFS 1, one response is read. That response holds the whole layer, so a layer whose response exceeds the 64 MiB response limit fails with an error suggesting `WFS_PAGING=YES` or a narrower read. A server that caps it without reporting a total or default maximum returns fewer features without a warning. `YES` pages anyway and also requests the WFS 1 vendor paging extension; `NO` requests a single page of `WFS_PAGE_SIZE`, and a full one without a total warns. |
| `WFS_PAGING_FALLBACK` | `YES` | When a page repeats the previous one because the server ignores `STARTINDEX`, warn and read the layer again with one unpaged request. `NO` makes the repeat an error. |
| `WFS_MAX_VECTOR_BYTES` | 1073741824 | Positive retained-data estimate across selected layers, including dense attribute cells. |
| `WFS_VERSION` | the service's | `1.0.0`, `1.1.0`, `2.0.0` or `2.0.2`, requested in GetCapabilities and replacing a `VERSION` in the URL, like GDAL's `VERSION` in the connection string. A service that answers with another version is read with a warning. |
| `WFS_SRSNAME` | each layer's default CRS | The `SRSNAME` of GetFeature requests, also used for their `BBOX` and to check returned geometries, such as `urn:ogc:def:crs:EPSG::2180` or `EPSG:4326`. It needs WFS 1.1 or 2.0: WFS 1.0 GetFeature has no `SRSNAME` parameter and its `BBOX` carries no CRS, so a WFS 1.0 read refuses it. |

WFS 1 services can cap an unpaged response; enable paging only if the server
supports it. WFS 1 `numberOfFeatures` describes the returned page, so it is not
used as a total matching count. With paging disabled explicitly, the single response is limited to
`WFS_PAGE_SIZE` returned features unless a feature limit is supplied. Skip is
included in the requested count. An advertised matching count larger than an
unpaged read produces a warning when no explicit feature limit was requested, or when the
response is shorter than the limit. Without a matching count, an unpaged response as large
as the advertised default maximum (WFS 2 `CountDefault`, MapServer's `DefaultMaxFeatures`)
and shorter than any requested count also produces a warning.
Pages are retained in memory, with fallible
allocation checks. Each feature response is capped at 64 MiB and metadata at
16 MiB, also respecting `TERRIO_JSON_MAX_SIZE`. These limits bound individual
responses and estimated retained data, not total process memory. XML decoding also
preflights a workspace estimate of 64 times the response size plus retained data,
checking usable memory and virtual address space. A 64 MiB feature page therefore
requires a 4 GiB workspace estimate and may be refused before reaching its byte cap.
On platforms where allocations commit backing storage, this temporary reservation
also requires that commit capacity. Service errors and
malformed XML are errors. Spatial filters use the advertised
CRS and authority axis order; CRS84 keeps longitude first.

Feature type names are matched as GDAL 3.13.3 matches them, by name. A prefix that the
capabilities do not bind (MapServer declares `ms:` only in DescribeFeatureType and its
feature collections), or bind to an OGC namespace (a GeoServer workspace named `wfs`),
takes the target namespace of DescribeFeatureType, which the returned features must use.
The namespace of the capabilities root is not checked, since such a workspace rebinds it.

This driver reads inline GML 2/3/3.2 simple features. Local scalar restrictions
and feature-type extensions are resolved with a maximum derivation depth of 256.
Schemas supply field types and whitespace rules; other restriction facets are
not validated. Integer fields use signed 64-bit values; `xs:unsignedLong` is kept
as text to preserve its full range. The source `gml_id` field is nullable when
features omit source identifiers. Malformed numeric and boolean field values are errors.
Property namespaces follow schema qualification and element references. Standard
GML base metadata (`name`, `description`, `identifier`, `metaDataProperty` and
`boundedBy`) is omitted; `gml:id` is retained as `gml_id`, and application fields
with those local names remain fields. Imported application type
definitions, list/union property types and mixed geometry CRS/axis orders are
rejected. Transactions, complex or repeated properties, linked geometries, multiple geometry columns, nonlinear
curves and composite surface patches are unsupported and reported as errors.
It has no WebAssembly network interface: fetch a GetFeature response and open its
bytes as GML or GeoJSON there. An extensionless HTTP GetFeature URL returning
GeoJSON or GML also opens directly, using the detected response format; it reads
that response rather than discovering or paging the service, following the
corresponding file reader's schema inference and parsing rules. Query strings are
preserved for requests and omitted from dataset names. HTTP diagnostics mask the
credential parameter names recognized by the common HTTP layer; arbitrary vendor
query parameters can still appear in transport errors.

The protocol references are [OGC WFS 2.0](https://docs.ogc.org/is/09-025r2/09-025r2.html)
and [GDAL's WFS driver](https://gdal.org/en/stable/drivers/vector/wfs.html).

### OAPIF

The `OAPIF` driver reads OGC API Features services, collection URLs and items URLs when opened
with an explicit `OAPIF:` prefix (`OAPIF:https://service/collections`), or through JavaScript's
`openOapif` over `fetch`. `info` without `--layer` or `--oo`, and `list_layers`, inspect
`/collections` metadata without downloading features; `info` with `--layer` or `--oo` opens the
service and reads features. Data reads page through items using `next` links, honor advertised JSON
Schema scalar types and CRS axis rules, and support bounding-box, datetime, CRS and feature-range
options (`PAGE_SIZE`, `DATETIME`, `CRS`, `PREFERRED_CRS`, `SERVER_FEATURE_AXIS_ORDER`,
`IGNORE_SCHEMA`, `OAPIF_MAX_FEATURES`, `OAPIF_SKIP_FEATURES`, `OAPIF_MAX_PAGES`,
`OAPIF_MAX_VECTOR_BYTES`). See [OGC API Features](cli.md#ogc-api-features) for the supported scope,
schema and ID rules, and resource limits.

### ESRIJSON

The `ESRIJSON` driver reads the JSON of ArcGIS feature-service queries (`f=json`) as GDAL's
ESRIJSON driver does. A `.json` file, or one without an extension, is recognized by its first
6,000 bytes, as in GDAL: `geometryType`, `fieldAliases`, `esriFieldType` names, features with rings
or attributes, or a `spatialReference` by WKID; a file whose signs come later needs the `ESRIJSON:`
prefix. Opening judges the whole document: a GeoJSON or TopoJSON root `type` anywhere in it rules
ESRI JSON out, and a query URL's answer is judged the same way. `terrio identify` sees only the
first 16 KiB, so it can report ESRIJSON for a `.json` GeoJSON file with such signs and a root `type`
past that point, which still opens as GeoJSON. A `.geojson` file stays GeoJSON. A URL is read as a
query when it has a parameter `f=json`, `f=pjson` or `resultRecordCount=` and answers ESRI JSON;
`ESRIJSON:` before a URL or a path names the driver. Under an allow-list that leaves out the
ESRIJSON, ESRIPBF, GeoJSON and GML drivers, which read a query's answer (and GDAL, with the `gdal`
feature), `open_vector` and `list_layers` refuse such a URL before requesting it, and `open` and
`info` do too when the list leaves out every raster driver. A
document without `features`, such as a layer's description (a URL without its `/query`), is an
error.

```sh
terrio info "https://example.org/arcgis/rest/services/A/FeatureServer/0/query?where=1%3D1&outFields=*&f=json"
```

Without a `resultOffset` in the URL, the following pages are read while the service answers
`exceededTransferLimit`, asking for as many features as its first page holds unless the URL gives
a `resultRecordCount`. Format values are case-insensitive (`JSON`, `PJSON` and `PBF` also work).
The open option `FEATURE_SERVER_PAGING=YES` or `NO` decides otherwise, as in
GDAL. A page over `TERRIO_JSON_MAX_SIZE` (100 MiB by default) is an error, as are cumulative response bytes over
4 GiB (a transfer cap, not a decoded-memory bound), a page that adds nothing while saying there are more, a page with other fields than the
first, and a page the same as the one before it (a service that ignores the offset; rows without
an object id that happen to repeat a whole page need `FEATURE_SERVER_PAGING=NO` and an offset of
their own). Features without an object id are numbered by their place in the whole layer, or after
every object id when another feature's object id holds that number. As GDAL's documentation
advises, order by the layer's object id field (`orderByFields=OBJECTID+ASC` when it is named so) so
that pages don't overlap. Authentication goes in the URL (`token=`) or the usual HTTP options. All
the pages are held in memory, and `terrio info` reads them all to count the features: a
`resultOffset` in the URL describes just that page. In builds with the GDAL backend, an answer
recognized as a query's and found wrong stays an error rather than going to GDAL, which would read
what it can of it.

Fields follow `fields`, else `fieldAliases` (as text), else the attributes' values. Terrio has no
field subtypes: small integers are integers, single-precision numbers are reals, GUIDs are text,
and `esriFieldTypeTimeOnly` is text. `esriFieldTypeDate` values, milliseconds since 1970, are UTC
date-times. The object id field is kept, and gives the features their ids. Polygon rings are sorted
into polygons by containment, whatever their orientation. The CRS is the first known of `latestWkid`,
`wkid` and `wkt` (a WKID of 0 names none; GDAL 3.13.3 stops at an unknown `latestWkid`, with no
CRS); a WKID that is not an EPSG code is tried as an ESRI one. A service's error answer is an error with its message, and curve geometries
(`curvePaths`, `curveRings`) are refused rather than read without their arcs. Query URLs are not
read in WebAssembly builds, which have no network stack: fetch the JSON and open its bytes.

### ESRIPBF

The `ESRIPBF` driver reads the protocol buffer of the same queries (`f=pbf`), which GDAL has no
driver for. It gives the same fields, values and geometries as `ESRIJSON`, to the scale the service
quantizes coordinates to, in fewer bytes and faster to decode: use it for large queries, on services
that list `PBF` in their `supportedQueryFormats`. Single-precision fields keep digits that `f=json`
prints rounded to seven.

```sh
terrio convert "https://example.org/arcgis/rest/services/A/FeatureServer/0/query?where=1%3D1&outFields=*&orderByFields=OBJECTID&f=pbf" out.gpkg
```

A URL is read as a query when it has `f=pbf` and answers one, and paging works as above, with the
same `TERRIO_JSON_MAX_SIZE` cap on each page. Before decoding PBF, an address-space estimate of
64 times the encoded page size is checked, allowing for packed coordinate expansion and vector
growth. Decoded attribute cells are also checked against the usable-memory ceiling where
available. These conservative preflights are not a process-memory limit. A `.pbf` file, or one whose extension no driver
claims, is recognized by its content; `.pbf` names OpenStreetMap otherwise, and `.osm.pbf` always
names and opens OpenStreetMap. X and Y are differences from the previous vertex; Z and M are each
vertex's own, and an M of 0 is none, as the same answer in JSON gives it (a Z of 0 is the transform's
Z translate, as no answer seen leaves Z out that way). An answer with coordinates must have the
`transform` the format sends with them. The reader follows Esri's `FeatureCollection.proto`
(Apache-2.0; see [Acknowledgements](acknowledgements.md)).
`ESRIPBF:` before a URL or a path names the driver. A service answers a query it refuses with
nothing: from a URL whose path ends in `/query`, that is an error, and `f=json` shows the reason; a
JSON error answer is reported as this driver's. An answer with a count, ids or an extent
is refused, as are curve and shape-buffer geometries and a point with more than one vertex. The
format gives no field widths, which `f=json` does. Query URLs are not read in WebAssembly builds:
fetch the bytes and open them.

### Other vector formats

HEC-RAS geometry and plan files (`HECRAS`, which GDAL does not have) are recognized by content,
an HDF5 signature and the root `File Type` HEC-RAS writes, and give the mesh, 1D and 2D feature
layers with the results HEC-RAS stored; `open_raster` still reads them as HDF5. See
[HEC-RAS](hecras.md).

Layer and field models follow GDAL's: GPX has GDAL's five layers, KML has the LIBKML driver's
fields, OSM has the `points`, `lines`, `multilinestrings`, `multipolygons` and `other_relations`
layers, and shapefile field names are truncated and made unique as `ogr2ogr` does it. TopoJSON
files are written with a `crs` member naming their CRS, which GDAL reads (it assumes none
otherwise), and a CSV file's CRS is read from a `.prj` file next to it, as GDAL's CSV driver
reads it.

CSV/TSV exports do not write a `.prj` sidecar. When geometry is exported from a
layer with a known CRS, writers warn once that the CRS is not stored. This also
applies to byte exports and streamed conversions. Supply a matching `.prj`,
write EWKT (below) or use a format that stores CRS definitions. Without one, the
reader can infer WGS 84 for longitude/latitude-shaped coordinates, including a
local grid near its origin.

`--lco GEOMETRY=AS_EWKT` is a terrio extension: GDAL's CSV driver offers `AS_WKT`,
`AS_XY`, `AS_XYZ` and `AS_YX` and no EWKT (the layer creation option list of GDAL 3.13.0's
`ogrcsvdriver.cpp`, and of the 3.12.1 driver's metadata). It writes the WKT column as
PostGIS extended WKT, `SRID=2180;POLYGON ((...))`, with the EPSG code of the layer
CRS as the SRID, so that PostgreSQL's `COPY ... (FORMAT csv, HEADER)` loads the
column straight into a `geometry` column with its SRID. A null geometry is an empty
cell, which `COPY` loads as NULL. The writer does not warn about the CRS, since the
SRID records it. A layer without a CRS, or whose CRS has no EPSG code (a custom PROJ
or WKT definition, an ESRI or IAU code), is refused: assign one with `--a-srs` or
reproject with `--t-srs`. Whole, byte and streamed writes produce identical files.
When reading, a WKT column whose geometries all carry the same `SRID=n;` prefix gives
the layer EPSG:n. This takes precedence over a `.prj` sidecar and the WGS 84
inference, but not over an explicit CRS. Geometries with different SRIDs, or with and
without one, leave the CRS unset with a warning. `SRID=0;` counts as no SRID, and an
SRID that gives no EPSG CRS is reported and otherwise ignored (a `.prj` sidecar or the
WGS 84 inference then applies as without one). A `SRID=` prefix without an integer SRID
(`SRID=2180.0;`) leaves the CRS unset with a warning.
GDAL's CSV driver (checked with 3.12.1) ignores EWKT as invalid WKT, so it reads such a
file's geometry column as text only; use `AS_WKT` for files that GDAL should read.

CSV/TSV writers write each geometry as WKT in a leading `WKT` column by default.
A `.tsv` filename selects tab separators, including byte exports; `.csv` defaults
to commas. An explicit CSV `SEPARATOR` option overrides the filename on Rust, CLI,
Python and JavaScript writes (`--lco SEPARATOR=COMMA|SEMICOLON|TAB|PIPE`; Python
`options={"SEPARATOR": "SEMICOLON"}`; JavaScript `creationOptions: { SEPARATOR: "SEMICOLON" }`).

When attribute names also form a recognized coordinate pair, such as `lon`/`lat`
or `easting`/`northing`, the writer uses a distinct `__terrio_wkt` geometry column
(with a suffix if needed). Without an explicit `GEOM_POSSIBLE_NAMES`, readers
recognize it before inferring coordinates, even when X/Y/Z name options are set, so
the geometry and coordinate-named attributes both survive a round trip. An explicit
`GEOM_POSSIBLE_NAMES` selection takes precedence when the selected column holds WKT;
non-WKT selections retain X/Y fallback.
An entirely blank reserved WKT marker retains null geometry rather than turning
coordinate-named attributes into points.
Ordinary external CSV files without that selection retain their default X/Y precedence.
The reserved marker is a Terrio convention. Other CSV readers may require explicit
geometry-column options to distinguish it from coordinate-like attributes.

- **XLSX** workbooks are read and written without GDAL, in WebAssembly too, as GDAL's XLSX driver
  does: a layer per worksheet, feature ids that are row numbers, and the open options `HEADERS`
  (`AUTO`, `FORCE`, `DISABLE`) and `FIELD_TYPES` (`AUTO`, `STRING`). Formulas are not evaluated: a
  cell reads as its cached value. Beyond GDAL, sheets of coordinates become points when their
  columns are named (`--oo X_POSSIBLE_NAMES=lon --oo Y_POSSIBLE_NAMES=lat`, optionally
  `Z_POSSIBLE_NAMES`; `GEOM_POSSIBLE_NAMES` for WKT; `KEEP_GEOM_COLUMNS`), with no default names
  so that sheets stay attribute tables by default, and the `GEOMETRY` layer creation option
  (`AS_XY`, `AS_WKT`) writes geometries, which are otherwise left out as GDAL leaves them out.
  Differences from GDAL 3.13.3, on purpose but for one: repeated headings get unique names (`a`,
  `a_2`), as layers cannot repeat a name; `date1904` workbooks' dates are honored (GDAL reads them
  four years early); a boolean column that also holds other numbers becomes an integer field (GDAL
  keeps it boolean and loses the values); phonetic guides stay out of the text; and written sheet
  names are made valid and unique for Excel. The exception, whose cause in GDAL is not known:
  `HEADERS=DISABLE` applies here to sheets whose cells have no references, where GDAL was seen to
  ignore it. A layer without features is written without a header row, as GDAL writes it, so its
  fields are not kept. The first feature's nulls are written as blank cells, so that its row still
  marks the one above as a header; a layer whose first feature is all text reads back with
  `Field1`, `Field2` and its names as a first row, as in GDAL, unless read with `HEADERS=FORCE`.
  Layers have no time type, so a time of day reads as `HH:MM:SS` text and is written back as text.
  Beyond 2,000 fields, where GDAL fails, sheets still read. Cells out of column order are refused,
  where GDAL shifts the row's values. Excel's limits are refused when writing: 1,048,576 rows,
  16,384 columns and 32,767 characters per cell. Workbooks of more than 100 million cells, with
  rows, shared strings and repeated long strings counting towards that, of a sheet past Excel's row
  or column limit, or with a part that expands past 2 GiB, are refused when reading. Append and
  overwrite layer modes refuse an existing workbook, which they would rewrite without its layout.

  Beyond GDAL, `--oo HEADER_ROWS=n` reads a header of several rows, a merged heading naming each
  column under it and a column's headings joined with ` / ` (`Quantity / Phase Type / 1PH`), and
  `--oo RANGE=A5:K40` or `--oo FIRST_ROW=n` read a table that does not start at A1 (the later of
  the two sets the first row); feature ids stay the sheet's row numbers. The layer creation options
  `HEADER_STYLE=BOLD`, `FREEZE_HEADER=YES`, `AUTOFILTER=YES`, `COLUMN_WIDTH=AUTO|<n>`,
  `DATE_FORMAT`, `DATETIME_FORMAT` and `CREATION_TIME` (see [`terrio convert` options](cli.md#convert))
  lay out what is written; without them sheets are written as GDAL writes them. A date format must
  keep `dd` or `yy`, and a date-time format also `hh`, for the driver to read its cells back as
  dates.

  The Rust module `terrio::xlsx` writes workbooks laid out for people: cell formats, merged ranges,
  frozen panes, data tools and print setup. `Workbook::open` reads a workbook to edit: parts it
  does not model, such as charts and macros, a sheet's other elements, and unedited cells and
  settings are written back as they were, and after an edit the workbook asks Excel to recompute
  formulas when it opens the file, which a workbook set to calculate manually may not do until
  asked. A cell sharing another cell's formula reads as its cached value.

  A workbook opened is held in memory whole: its parts may expand to 8 GiB, and its cells are
  charged against a budget by the memory they take, which refuses a workbook whose cells would need
  more than about 3.7 GiB. Opening and saving peak at about twice that for the cells: a sheet of 2
  million cells took 0.9 to 1 GB, so the largest workbook opened takes about 8 GiB, about 16
  million empty cells or fewer with text. An edited setting is written from the model, so what it
  does not hold of that element is lost: a page setup's scale, for example. Editing comments writes
  them again as plain notes, dropping threaded comments. The cell holding a formula that other
  cells share, or an array formula, cannot be replaced, as they depend on it; the other cells of an
  array may be, but Excel computes them again from the array's formula. When reading sheets as flat
  vector layers (`open_vector`, `terrio convert`), the XLSX driver uses merges only in header rows
  and ignores styles and non-sheet parts; in the workbook API, `Workbook::add_layer` currently
  applies `GEOMETRY` and not yet the layer layout options
  ([#405](https://github.com/opengeos/terrio/issues/405)).

- **GeoPackage** layers are read with spatial filters through their R-tree index (`terrio convert
  --spat`, `VectorOpenOptions::spatial_filter`, Python's `open_vector(bbox=...)`): the
  candidates the index finds are read by feature id, then tested against the rectangle, giving the
  features `ogr2ogr -spat` gives. Native feature pages skip unselected SQLite payloads
  and stop at their limit; spatial filters count matching features before applying
  the range. Paths and byte inputs retain the same layer metadata and feature order.
  Byte inputs still hold the complete SQLite snapshot. Existing files are updated as `ogr2ogr` updates them:
  `--append` adds features to a layer (fields matched by name, new feature ids continuing the
  layer's sequence, its R-tree, `gpkg_contents` extent and `gpkg_ogr_contents` count updated),
  `--overwrite` replaces a layer, and layers are added to files holding other layers or rasters.
  Everything else in the file (tables, rasters, metadata, extensions, triggers, views) is kept.
  Files are changed in place, as SQLite changes them: rows are added to the table's b-tree
  (pages split as SQLite splits them), boxes inserted into the R-tree (nodes split as SQLite's
  R*-tree splits them), dropped layers' pages put on the freelist and reused, and only the pages
  that change are written, in a transaction protected by a rollback journal (`<file>-journal`,
  played back by SQLite, GDAL and terrio after a crash) and under SQLite's file locks. Appending
  1,000 points to a 2-million-point file takes about as long as `ogr2ogr -append`. Files with
  auto-vacuum, or with triggers on the layer other than GDAL's, are rewritten whole instead. A
  file with a write-ahead log (a `-wal` file that is not empty) is refused, on reading too, as its
  latest changes may be only in that log: run `PRAGMA wal_checkpoint(TRUNCATE)` on it in SQLite
  first (other checkpoints leave the log in place). Builds with the optional GDAL backend can
  read such a file through GDAL, which applies the log.
- **Native FlatGeobuf validation** rejects incomplete record framing, truncated indexes and
  payloads, mismatches with nonzero declared feature counts, and invalid declared coordinate
  dimensions or out-of-bounds/decreasing part ends. In builds with the optional GDAL backend,
  eager opens can retry a native refusal through GDAL and retain GDAL's admission behavior.
  Range-backed and streaming FlatGeobuf reads use the native checks in either build.
- **Feature cursors** in Rust (`terrio::vector::cursor`) read a named layer of a local
  FlatGeobuf or GeoPackage. They expose stored field and geometry declarations, even for
  empty layers. They can scan attributes without building geometries and reread a selected
  feature through an opaque token issued by the same cursor. Geometry reads keep ring closing
  coordinates and Z/M. The scan ordinal follows FlatGeobuf file order or signed SQLite rowid
  order. A GeoPackage declares a native feature ID only when it has an `INTEGER PRIMARY KEY`
  rowid alias. FlatGeobuf has no separate native ID. Keep the file unchanged while using a
  cursor. GeoPackage cursors require a checkpointed database and a rowid table with stored
  columns. Record and metadata limits are checked on encoded sizes, and the batch limit also
  charges decoded feature and value capacities. Each feature is also checked against that
  byte limit before allocating its decoded coordinates, parts, and attributes. The cursor
  refuses values it cannot preserve, such as oversized unsigned integers, unsupported geometry
  encodings, and WKB collections with mixed dimensional declarations. A GeoPackage REAL
  attribute that stores NaN is refused, because SQLite and GDAL read it as NULL; SQLite itself
  never stores one, so only other writers produce it. A FlatGeobuf Float64 NaN is kept as stored,
  while a Float32 NaN is refused because widening it would not preserve its payload. A GeoPackage
  `GEOMETRYCOLLECTION` column also admits its multipart subtypes. Scans with `GeometryRead::Omit`
  still read each record but do not decode its geometry, so a geometry that a decoding read
  refuses is reported only when that feature's geometry is decoded.
- **FlatGeobuf layer creation options** (`--lco`, Python and JavaScript `options`,
  `VectorWriteOptions::set_creation_options`) are GDAL 3.13.3's: `SPATIAL_INDEX=NO` writes no packed
  R-tree (the header declares an index node size of 0) and keeps the features in input order,
  where the default (`YES`) orders them along the Hilbert curve (unless any feature lacks a bounding
  box, in which case the writer omits the index and preserves input order even with
  `SPATIAL_INDEX=YES`, where GDAL refuses to write a feature without a geometry); `TITLE` and `DESCRIPTION` fill the
  header's `title` and `description` (empty leaves them out). The features and index bytes equal
  GDAL's for each option; the header differs as it does without options (the CRS is written as WKT1
  where GDAL writes WKT2, and the magic's patch byte is 0 where GDAL's is 1). `SPATIAL_INDEX` takes
  `YES`/`NO`, `TRUE`/`FALSE`, `ON`/`OFF` and `1`/`0` as GDAL's boolean options do; any other value
  GDAL warns about and indexes, and terrio refuses it. A file without an index reads locally and remotely like any
  other; a remote bounding-box read of it fetches the features in order and filters them.
  `TEMPORARY_DIR` is not taken: terrio spools beside the output.
- **Streaming**: GeoPackage, FlatGeobuf, GeoParquet, Shapefile, GeoJSON, GeoJSONSeq, CSV, INTERLIS and GML
  layers are read a chunk of features at a time (GeoPackages a leaf page of the table at a time,
  through the R-tree with `--spat`; GeoParquet a record batch at a time; GML a feature at a time,
  see [GML streaming](#gml-streaming)), and FlatGeobuf,
  GeoParquet, Shapefile, GeoJSON, GeoJSONSeq and CSV are written that way (see
  [convert](cli.md#convert)). Spatial index creation for FlatGeobuf also keeps per-feature
  bookkeeping in memory. GeoJSON, CSV and GML inputs are read twice, the first time to infer the
  fields, as GDAL does; CSV, Shapefile and GeoParquet outputs need the field widths, integer
  ranges and geometry types of all the features before the first is written, so the input is read
  twice for them too (GeoParquet only with integer, date or date-time fields, and not where it
  keeps the column types of a [GeoParquet input](#vectors)). GeoPackage outputs
  read the input once, their geometry type, Z, M and integer declarations gathered as the rows
  are written (twice for a layer with neither a geometry type nor a CRS, and with
  `preserve_declared_geometry_type`, which refuses a feature of another type before an existing
  output is replaced). FlatGeobuf outputs
  read the input once: their features are spooled to a temporary file next to the output, with
  the types of the features seen so far (re-encoded if a later feature widens them), then written
  in the order of the spatial index. A streamed file is identical to the one written from the
  whole layer. With Rust's `FeatureWriter::create_flatgeobuf`, a declared output schema fixes the
  header before the first row, including empty layers. Choose `FlatGeobufIndex::Required` for a
  spatial index or `Disabled` for input order and no per-feature index bookkeeping. The inferred
  default and explicit `Auto` write an index when every feature has an XY bounding box and the
  layer contains at least one feature. Indexed output is in Hilbert order. Index construction
  uses memory proportional to the number of features. The inferred writer (used by
  `terrio convert`) does not bound it. The declared writer (`create_flatgeobuf`) charges it to
  `max_index_bytes`: about 140 to 190 bytes per feature, so the default 512 MiB indexes roughly
  2.8 to 3.8 million features. Past that limit, a declared `Auto` writes the layer unindexed in
  input order and `Required` fails; raise `max_index_bytes` to index larger layers. The declared
  writer's other limits cover feature count, each feature's conservative encoded size and the
  combined size of the spool and staged output. The destination is replaced when the staged file
  is complete. See the Rust API documentation for declarations and admission limits.
- **GeoJSON feature ids** are read as GDAL reads them: integer `id` members become the feature
  ids, and string or mixed ones an `id` field. When writing GeoJSON or GeoJSONSeq, the `ID_FIELD`
  creation option (`GeoJsonOptions::id_field`) writes a field as each feature's `id` member
  instead of a property: a number for integer and boolean fields, a string otherwise, or as
  `ID_TYPE` (`GeoJsonOptions::id_type`: `String` or `Integer`) asks.
- **GeoJSONSeq** files hold a GeoJSON feature per line (RFC 8142, optionally with record
  separators), written in WGS 84 with counter-clockwise exterior rings, as GDAL's GeoJSONSeq
  driver writes them. The reader accepts Feature and bare geometry records. It refuses
  FeatureCollection records and other JSON values rather than converting them to empty
  features. This is a subset of RFC 8142's permitted GeoJSON text types. An empty sequence
  remains valid and contains zero features.
- **GeoParquet** is read in versions 1.0, 1.1 and 2.0, and written as GeoParquet 1.1 (2.0 with
  `GEOPARQUET_VERSION=2.0`, below): the CRS as PROJJSON (none for EPSG:4326, which
  the specification makes the default), a `geometry_bbox` covering column (Float32 as GDAL
  writes it, rounded outward so each box contains its geometry; a bounding-box read still
  tests the geometry, so its rows are exact), and row groups of 65536 rows with statistics,
  Snappy-compressed; the `COMPRESSION` (`ZSTD` with the zstd C library in builds with the
  `libzstd` feature, else with `zrip`, whose levels outside -7 to 4 are written at the
  nearest, so GDAL's default level for ZSTD, 9, is written at 4), `COMPRESSION_LEVEL` and
  `ROW_GROUP_SIZE` layer creation options change them, as GDAL's do. `zrip` compresses a row
  group's encoded pages after encoding them, so it holds the row group in memory both
  uncompressed and compressed meanwhile (the WebAssembly package included); a smaller
  `ROW_GROUP_SIZE` bounds that. Reading with a bounding box (`terrio convert --spat` on a Parquet
  input, or `VectorOpenOptions::spatial_filter`) skips the row groups and rows whose covering
  bounding box is outside it.
  Layers have no time type, so a time of day is read as `HH:MM:SS` text, with 3, 6 or 9 decimals
  where it has a fraction, and a duration as ISO 8601 text in seconds (`PT90S`, `-PT1.500S`). GDAL
  3.13.3 reads microsecond and nanosecond times as integers, and leaves durations out.
  A GeoParquet file converted to GeoParquet (`terrio convert`, `terrio.convert`, and the commands
  that change the geometries one by one, such as `simplify` and `vector-clip`, or join the fields of
  another layer to them, `spatial-join`, when streamed) keeps the Arrow type and the values
  of each attribute column, as GDAL does: lists (such as embeddings, `fixed_size_list<float>[768]`)
  and maps, `Float32` and small integers, decimals, dictionaries, and timestamps with their unit
  and time zone. A struct column (`names` of Overture Maps, say) stays one column. Its members are
  columns of their own (`names.primary`), each with its type, when `--select` names them, or when
  the struct's name would collide with the geometry, covering, or another output column. The columns
  are written from the features instead, with the types terrio's vector model
  has (a `Float32` is a `Float64`, a fixed-size list a list, a struct a column per member, and a list
  is JSON text after `--sql` and the commands named below), with a range of
  features, with `--sql`, with `--append` or an output that is the input
  (including `vector-clip`), by the operations that split features or add fields
  (`singlepart`, `vertices`, `is-valid`), by the commands that combine features
  (`dissolve`, and [`concat`](cli.md#concat) of files whose columns differ), where the layer is not [converted as a
  stream](cli.md#convert), for a file with an Arrow `Date64` column, and when
  sorting (`SORT_BY_BBOX=YES` or `sort`) a file with an 8- or 16-bit dictionary
  inside a list or struct. When sorting a GeoParquet source, top-level dictionary
  columns with 8- or 16-bit keys keep their values with 32-bit (`Int32`) keys.
  `GEOMETRY_ENCODING=GEOARROW` (also `GEOARROW_STRUCT`) writes the geometries in GeoArrow's
  native encoding of GeoParquet 1.1 instead of WKB: the coordinates are in a struct (with Z
  and M when the features have them), and the `geo` metadata names the type (`point`,
  `polygon`...). The covering column is that of WKB output. The features must share one
  geometry type (a type and its multi-part form count as the multi-part type) and the same
  dimensions; mixed types, geometry collections and features that differ in Z or in M are
  refused before the output is created. Vertices without Z (or M) inside a geometry that has
  some are written as NaN, where WKB writes 0. The `geo` metadata lists the stored type
  (`MultiPolygon` for polygons beside multipolygons), where GDAL lists each feature's own.
  As in WKB output, an empty geometry (one with no bounds) is written as null (GDAL keeps it
  empty) and takes no part in the type and dimension checks. GDAL writes only 2D and Z
  geometries unless `OGR_PARQUET_ALLOW_ALL_DIMS=YES`; terrio also writes M. `WKT` is refused.
  `GEOMETRY_ENCODING=GEOARROW_INTERLEAVED` writes the same columns with the coordinates of each
  vertex in a fixed-size list of 2 (x, y), 3 (plus Z) or 4 (Z and M) doubles instead of a struct,
  as GDAL 3.13.3 does (it recommends `GEOARROW`); the `geo` metadata then names `geoarrow.point`,
  `geoarrow.polygon`... where the struct layout has `point`, `polygon`. The restrictions of
  `GEOARROW` apply. The Arrow field names are GeoArrow's recommended `xy` and `xyz` (`xym` for
  M alone) and `vertices`/`rings`..., not the `element` of GDAL, which reads and writes the same
  values; a null geometry stays null, where GDAL writes a point with NaN coordinates. terrio reads
  the interleaved files of GDAL and of other GeoArrow writers.
  `GEOMETRY_NAME` names the geometry column (`geometry` by default, and the `geo` metadata's
  `primary_column`), `WRITE_COVERING_BBOX=YES|NO|AUTO` controls the covering column and its
  metadata (`AUTO` by default: written unless `USE_PARQUET_GEO_TYPES=ONLY` or `GEOPARQUET_VERSION=2.0`), and
  `COVERING_BBOX_NAME` names it (`<geometry name>_bbox` by default), as GDAL 3.13.3's do. A name
  that another column has (a field, or the geometry or covering column) is refused before the
  output is created, where GDAL writes two columns of one name. Without a source option GDAL keeps
  the geometry column name of a GeoParquet source (`geom` stays `geom`); terrio
  writes `geometry` unless `GEOMETRY_NAME` is given. A reader finds the geometry column through
  the `geo` metadata or the Parquet `Geometry` logical type. It finds the covering column only
  through the `geo` metadata. A file with a covering column but no `geo` metadata is read with
  that column's members as attributes. A file with neither covering column nor native
  geospatial statistics is read with a bounding box by testing each geometry, and no row group is
  skipped.
  `GEOPARQUET_VERSION=2.0` writes [GeoParquet 2.0.0](https://github.com/opengeospatial/geoparquet/blob/v2.0.0/format-specs/geoparquet.md)
  (`AUTO` by default, which is `1.1`): the geometries are WKB in a column of the Parquet `Geometry` logical type, whose
  bounds in each row group take the place of the covering column, which is written only with
  `WRITE_COVERING_BBOX=YES`. The option, its values and these defaults are those the documentation of
  GDAL 3.14 (in development) gives. `USE_PARQUET_GEO_TYPES=NO` or `ONLY` and the GeoArrow encodings, which the 2.0
  specification does not allow, are refused with it, as is a CRS that has no PROJJSON form. Curves are written
  in their linear form (arcs in steps of 4 degrees). Edges are
  written as planar and polygons in the order they have (no `orientation`), whatever the source declares.
  `--append` rewrites the file with the options it is given: without `GEOPARQUET_VERSION=2.0`, a 2.0 file becomes
  a 1.1 file.
  `USE_PARQUET_GEO_TYPES=AUTO|NO|YES|ONLY` (`AUTO` by default: `YES` for GeoParquet 2.0, else `NO`, as GDAL 3.13.3) controls whether WKB
  geometries are annotated with the Parquet `Geometry` logical type (carrying the CRS when not
  WGS 84 / OGC:CRS84) and per-row-group `geospatial_statistics` (bounding box, including Z and M
  ranges when present, and sorted ISO WKB geometry type codes). `YES` writes both the Parquet
  `Geometry` logical type/statistics and `geo` metadata of the version chosen. `ONLY` writes the Parquet
  `Geometry` logical type/statistics without `geo` metadata, and omits the covering bounding-box
  column when `WRITE_COVERING_BBOX` is `AUTO` (default), so readers can prune row groups from the
  native Parquet statistics without the extra column. `USE_PARQUET_GEO_TYPES=YES|ONLY` requires
  `GEOMETRY_ENCODING=WKB`. terrio also reads files that carry only the Parquet `Geometry` or
  `Geography` logical type without `geo` metadata.
  `SORT_BY_BBOX=YES` writes the features in the Hilbert order of the centres of their bounding
  boxes (the code of `terrio vector sort`, on the layer's extent), so that each row group covers a
  compact area and a bounding-box read skips the others; features with no bounding box go last.
  Values, CRS, `geo` metadata and covering column are those of an unsorted write; only the order
  of the rows changes (because GeoParquet does not store feature IDs and readers assign them from
  row positions, read-back feature IDs change when sorting moves a feature). The whole layer is
  held in memory to be sorted, about 330 bytes for a point with a few fields and 1.6 KB for a
  12-vertex polygon, and a streamed conversion (`terrio convert`) to sorted GeoParquet is refused
  with a resource-limit error once the features read would take more than half the memory the
  process can use (the sorted write also holds a row group copy, Arrow batches and the encoded
  file) when a memory limit is known; without a known limit (such as on WebAssembly), the whole
  layer is held and sorted with no limit. The Python and JavaScript writers, which already hold
  the layer, do not check it. GDAL 3.13.3 spills to a temporary GeoPackage and orders by the leaves
  of its R-tree: its order differs, and its row groups are not cut at its leaves.
- **MapInfo TAB** native tables (`.tab` with its `.dat`, `.map` and `.id`) are read with every
  object type and field type, in their charset, and seamless tables; they are written with their
  spatial index, which GDAL uses for spatial filters. Views and DBF-backed tables are not read.
- **Shapefile memory reuse**: on glibc Linux, whole-file DBF reads build record vectors, text and date values
  on the calling thread. On glibc this lets that thread reuse freed record storage after
  dropping the dataset, instead of leaving it in worker-thread malloc arenas. DBF decoding
  runs serially there, so text-heavy reads can take longer. Other native platforms retain
  parallel DBF decoding; WebAssembly retains its existing serial path. Terrio does not change the library
  host's allocator settings. See [memory validation](testing.md#shapefile-host-memory-reuse)
  for measurements and a profiling example.
- **Shapefile polygons** are made from their rings as GDAL's shapefile driver makes them. By
  default (`ONLY_CCW`), clockwise rings are exteriors and each counter-clockwise ring is a hole of
  the smallest exterior around it. The `ORGANIZE_POLYGONS` open option (`--oo`,
  `VectorOpenOptions::shapefile`) or the `OGR_ORGANIZE_POLYGONS` environment variable chooses one
  of GDAL's other methods. `DEFAULT` groups rings by containment, whatever their winding, so
  files that wind every ring one way keep their holes. `CCW_INNER_JUST_AFTER_CW_OUTER` makes each
  counter-clockwise ring a hole of the clockwise ring before it, and `SKIP` makes every ring a
  polygon. With every method, a ring of a multi-part record that touches itself at a vertex to
  enclose a hole is first split into its exterior and holes, as GDAL 3.13 does.
- **Shapefile MultiPatch** records (shape type 31) are read as 3D `MultiPolygon` geometries with Z
  (and M when present and above `-1e38`) across eager, ranged, streamed, spatially filtered,
  remote and archive reads; the layer geometry type is `MultiPolygon`. Outer and first rings start
  polygons, inner and plain rings attach as holes to the open ring polygon (or start a polygon when
  none is open), and triangle strips and triangle fans expand into individual triangle polygons.
  Unknown part types are skipped (closing any open ring polygon) while the remaining valid parts of
  the record are still decoded; records with no valid parts yield null geometries. MultiPatch
  writing is not supported; writing a read MultiPatch layer to Shapefile writes `PolygonZ` records
  instead.
- **Shapefile `.prj`** files give the layer the EPSG CRS they are identified as (see
  [Identification](crs.md#identification)), otherwise the definition they hold, as it is: one that
  has the form of a definition, which is WKT whose first keyword is a CRS's (WKT 1 or 2, such as
  `LOCAL_CS` or `ENGCRS`) with its brackets and quotes balanced and nothing after it but another
  definition (on the next line, or after a comma, as in `PROJCS[...],VERTCS[...]`), an OGC URN of a
  CRS (`urn:ogc:def:crs:IGNF::LAMB93`, or a combined one), or a single `AUTHORITY:CODE` of a known
  authority (EPSG, ESRI, IAU_2015, IGNF, NKG, NRCAN, OGC or PROJ), in either case, such as
  `IGNF:LAMB93`; or another definition terrio reads (see [Defining a CRS](crs.md#defining-a-crs)),
  such as a PROJ string. Any other text (prose, a URL, unbalanced WKT, WKT followed by prose; a file
  it names is not read) leaves the layer without a CRS, with a warning that quotes it. An empty
  `.prj` leaves it without one silently, as a missing `.prj` does, and a leading byte-order mark is
  skipped. A present `.prj` that cannot be read or is not UTF-8 warns with its sidecar path
  and the reason, and leaves the layer without a CRS. Native ZIP-path reads report the
  extracted temporary sidecar path; memory-codec reads report the archive member name.
  Projection encodings are not guessed; this applies to path, range, stream and archive
  byte reads. A memory-codec projection member that fails its read is diagnosed too.
  This diagnostic policy covers `.prj`; `.cpg` decoding is unchanged. On memory-codec
  reads, unreadable optional `.dbf` and `.cpg` members retain their existing missing-member
  behavior. Native archive integrity errors can refuse the whole read; resource-budget
  refusals remain fatal on both paths.
  Trailing NUL or DOS EOF padding is ignored. Reference syntax does not prove that a
  code exists: a well-formed unknown code from a known authority is retained here; Python's
  pyogrio interface warns and returns no CRS if pyproj cannot parse that reference.
- **Stored vector CRS definitions** in GeoPackage and FlatGeobuf follow the same
  definition-form check as Shapefile: prose and unbalanced WKT are ignored with a
  warning, while balanced definitions unsupported by Terrio remain stored. Redundant
  malformed definitions are ignored silently when FlatGeobuf declares an EPSG code. A
  recognized EPSG authority code takes precedence over the redundant definition.
  FlatGeobuf also retains declared EPSG codes absent from the local registry,
  including when its redundant WKT is absent or invalid.
  If Python cannot use a declared authority code but can parse the stored WKT,
  dataframe and Arrow exports use that WKT without a CRS warning; the original
  layer retains its declared code and definition.
  Python `Layer.to_geopandas()`, `Layer.to_arrow()`, Arrow stream export and
  `terrio.pyogrio` share optional pyproj validation. When a retained definition
  cannot be parsed, these exports warn and omit its CRS, preserving geometries,
  attributes and the original layer's definition. Valid custom and engineering
  CRSs remain usable. Without a working pyproj installation, retained definitions
  are passed through; the native Rust/JavaScript Arrow metadata remains portable
  and retains definitions that Terrio cannot parse.
- **OSM XML** (`.osm`) gives the same five layers as PBF, with tags in the file's order.
- **Document recognition**: KML, GPX and OSM XML require a `kml`, `gpx` or `osm` root
  element, respectively. Namespace prefixes are allowed. HTML error pages and other
  document kinds are refused with `InvalidData` rather than read as empty layers. KMZ
  main and linked layer documents require KML roots too. Zero bytes are not KML, GPX, OSM XML
  or PBF document. PBF requires an `OSMHeader` block; a header-only file is valid
  empty data. XML and GeoJSON-sequence syntax errors are terminal native document
  refusals and are not retried through the optional GDAL backend. Valid empty KML,
  GPX and OSM documents retain their existing layer counts. XML bytes may use UTF-8 or
  BOM-marked UTF-16. Input that exceeds an OSM PBF framing budget returns `ResourceLimit`,
  including non-PBF content whose leading bytes describe an excessive header length.
- **KML layer names** use the same ASCII case-insensitive collision rule as KMZ.
  Within one document, `Roads` followed by `roads` becomes `Roads` and `roads (2)`,
  preserving feature order and the original spelling before the suffix.
- **KMZ archives** are written as GDAL writes them, a `doc.kml` linking to one document per
  layer under `layers/`. Files given as KMZ resources (Rust `KmzOptions::resources`, CLI
  `--kmz-resource`, Python `kmz_resources`, JavaScript `kmzResources`), such as the icon images
  of `SYMBOL` styles, are packed beside those documents, so relative icon links resolve inside
  the archive.
- **A KMZ archive's main document** is its first KML file at the root of the archive, in the
  order of its entries, whatever its name (OGC KML 2.3, Annex C.1); a KML file in a folder is
  the main document only when the root holds none. An archive holding two entries with the same
  name is refused as invalid data (`InvalidDataError` in Python): which of them is meant is
  ambiguous.
- **KMZ archives are read within limits**, whether opened from a file or from memory: the zip
  archive limits of `/vsizip/` (`TERRIO_ZIP_MAX_ENTRIES`, `TERRIO_ZIP_MAX_RATIO`,
  `TERRIO_ZIP_MAX_SIZE`), and 512 MiB of decompressed text for the main document and the layer
  documents it links to together. Repeated links to a document read it once and emit its layers once.
  The first link supplies the default name for an unnamed root, or the member stem
  when that link is unnamed. Existing document and folder names are used; collisions,
  including ASCII case variants, receive the first free ` (2)`, ` (3)` suffix across
  the complete dataset, in main-document order followed by linked documents in link
  order. This makes every layer selectable by name and avoids duplicate table names
  when converting to GeoPackage. Set `TERRIO_KMZ_MAX_SIZE`
  to a byte count to change that budget;
  reading a KML document takes at least twice its size in memory, so in WebAssembly, whose
  memory is at most 4 GiB, a lower budget leaves room for the parsed layers. An archive past
  a limit is refused with a resource-limit error, which is not retried with GDAL. Zip archives
  opened from memory (Python and JavaScript byte reads) read their members within the same
  archive limits; an archive in another's member shares its `TERRIO_ZIP_MAX_SIZE`, and archives
  nest at most 8 deep. Gzip-compressed tar archives read through `/vsitar/` (`.tar.gz`, `.tgz`)
  also cap the decompressed stream, skipped members included, at `TERRIO_ZIP_MAX_SIZE` (default
  4 GiB) plus the tar framing of the entries read (2 KiB each for headers and padding, and 4 KiB
  more), which `TERRIO_ZIP_MAX_ENTRIES` bounds.
- **KML styles** (`<Style>`, `<StyleMap>`) are read into an `OGR_STYLE` field holding GDAL's style
  strings (`PEN(c:#FF0000FF,w:2.000000px);BRUSH(fc:#00FF0040)`), and written back as KML styles;
  OGR's null brush (`BRUSH(id:"ogr-brush-1")`) and null pen (`PEN(id:"ogr-pen-1")`) are written as
  PolyStyle `<fill>0</fill>` and `<outline>0</outline>`.
- **KML shared styles** are kept as GDAL's LIBKML driver keeps them: a placemark that only refers
  to a style of its document has `@id` in `OGR_STYLE`, and the definitions make the dataset's style
  table (Rust `VectorDataset::style_table`, Python `style_table`, JavaScript `styleTable`), a
  `StyleMap` standing for its `normal` style. Writing to KML or KMZ emits shared `<Style id>`
  elements: Rust takes the table in `VectorWriteOptions::style_table`, and Python, JavaScript `toBytes` and
  `terrio convert` pass it themselves. Other output formats, operations and CLI commands that work
  on layers get each feature's style in place of `@id` (`VectorDataset::resolve_styles`). Rust
  `write_vector` on `dataset.layers` without the table writes `@id` as it is, and so does a Python
  layer made by a method of another layer.
- **Known differences from GDAL 3.13** when reading KML styles, where KML says more than GDAL
  keeps: `<fill>0</fill>` reads as OGR's null brush (`BRUSH(id:"ogr-brush-1")`, without the
  PolyStyle color) and `<outline>0</outline>` as its null pen, where GDAL ignores both. A
  placemark's inline sub-styles merge field by field over its shared style, as KML viewers merge
  them, where GDAL takes the inline style alone. A `styleUrl` into another document of a KMZ
  resolves against that document, relative to the referring one, where GDAL keeps the URL.

### CAD drawings (DWG and DXF)

**The native reader skips what it cannot represent:** an entity outside the subset below is left
out, and a warning names how many of each type and the top-level entity holding the first one. In
a build with the optional GDAL backend, a drawing with such entities goes to GDAL when GDAL can
open it.

The default-enabled `cad` Cargo feature uses [acadrust](https://github.com/hakanaktt/acadrust)
without native libraries or its optional thread pool. It is included in the full JavaScript/WASM
module; the lighter `terrio-js/core` module leaves it out. File, remote/downloaded and byte inputs
use the same codecs. CLI/MCP `info` and `convert`, Rust, Python and JavaScript use the existing
vector APIs:

```sh
terrio info drawing.dwg
terrio convert drawing.dwg entities.geojson
terrio convert parcels.gpkg drawing.dxf
terrio convert drawing.dxf drawing.dwg
```

Input versions are those supported by acadrust 0.6.7 (R12 through R2018+); Terrio writes R2018
DWG and ASCII DXF. Each drawing becomes one `entities` layer, including model and paper space.
Fields are `Layer`, `EntityHandle`, `EntityType`, `Linetype`, `Text` and `PaperSpace` (1 for paper
space, null otherwise). Coordinates stay in drawing units, including Z and object-coordinate
system transformations. CAD coordinates are exposed as XYZ, including zero elevations. No CRS
is inferred or assigned. Assign a known source CRS explicitly before reprojection. CAD files are decoded in memory; the expansion budget does not limit the
upstream codec's input file size. Layer filters select `entities`; attribute filters such as
`--where "Layer = 'survey'"` select drawing layers.

Supported entities are POINT, LINE, straight and bulged LWPOLYLINE/POLYLINE, 3D polylines,
CIRCLE, ARC, ELLIPSE, TEXT/MTEXT, SOLID/TRACE, 3DFACE, polyface mesh POLYLINE, MESH (its base cage,
without subdivision) and HATCH with polyline, line or circular-arc boundaries. Meshes become 3D
multipolygons with one polygon per face; faces with fewer than three distinct corners are dropped.
INSERT expands block geometry (up to 32 levels, one million output features and a shared
work budget of one million entity visits/clones, including skipped leaves and generated segments);
unused block definitions are excluded. Empty ordinary block references are skipped silently; array
inserts and external/non-explodable references are skipped with the warning above, as is, under a
non-uniformly scaled INSERT, a nested reference to a block holding an entity refused before
expansion (thick entities, 3DSOLID, REGION, BODY); missing blocks and exceeded limits produce errors. Expanded entities
receive new handles. Viewports and
sequence markers carry no exported geometry.
Closed polylines remain lines. Curves are linearized at a maximum four-degree step; curve samples
can differ from GDAL's. Hatch rings are organized by containment into polygons with holes. Edge boundaries must be
listed in connected sequence; individual edges and the first edge may be reversed, but arbitrary
edge reordering is unsupported. Endpoint joins use an absolute tolerance of 1e-7 drawing units.
Unsupported entities (including splines, dimensions, ACIS solids and polygon meshes), hatches with
unsupported boundaries, fitted polylines and extruded/thick geometry are left out with the warning
above, as are meshes with no face of three distinct corners. Text is returned as raw CAD text; font
styles and MTEXT formatting are not interpreted. Styling, external references and CAD object dictionaries
are outside Terrio's vector model.

On export, points become POINT (or TEXT when the `Text` attribute is nonempty), lines become LINE
or 3D POLYLINE, and horizontal polygons become HATCH with their holes. Non-horizontal polygons
and measured coordinates are rejected. An explicit point `EntityType` of `POINT`, `TEXT` or
`MTEXT` overrides that default and preserves text entity kinds; an explicitly requested TEXT/MTEXT
can have an empty value. Multi-geometries/collections become separate entities, which can increase
feature counts. The same text/type attributes apply to every point member of a MultiPoint or
GeometryCollection.

Several input layers can share a drawing: the `Layer` attribute names the CAD layer, falling back
to the input layer name. Forbidden characters in `Layer`/`Linetype` names are rejected with a
field-specific error rather than silently renamed. `Text`, `Linetype` and `PaperSpace` are mapped
back; other GIS fields,
feature IDs, CRS and CAD-specific objects/styles are not preserved. Handles are newly allocated.
This is vector geometry interchange, not lossless CAD document editing. The optional STL,
COLLADA, OBJ, glTF/GLB and FBX importers in acadrust are not enabled by Terrio's `cad` feature.

## Tile archives

PMTiles (v3) and MBTiles archives hold raster tiles or Mapbox Vector Tiles (MVT) in the Web
Mercator tiling scheme (EPSG:3857). They open as GDAL's PMTiles, MBTiles and MVT drivers open
them:

- **Raster tiles** (PNG, JPEG, WebP, AVIF) open as a raster in EPSG:3857 at the resolution of the
  highest zoom level, with the lower zoom levels as overviews, read by window (only the tiles a
  window needs are fetched and decoded). MBTiles extents come from the `bounds` metadata, and
  MBTiles open as 4 bands (RGBA), as in GDAL's MBTiles driver; PMTiles extents are the header's
  bounds aligned on the pixel grid, with the bands of their tiles, as in GDAL's PMTiles driver.
- **Vector tiles** open as one layer per MVT layer the metadata declares (`vector_layers`), with
  every feature of the tiles of the highest zoom level, its geometry in EPSG:3857 clipped to its
  tile, an `mvt_id` field and the declared fields, typed with the tile statistics (`tilestats`)
  as GDAL types them. A single tile (`.mvt`, `.pbf`) is georeferenced when its path ends in
  `z/x/y.pbf`; a directory of `z/x/y.pbf` tiles with a `metadata.json` (as `ogr2ogr -f MVT`
  writes) opens like an archive.

AVIF tiles are decoded in pure Rust (WebAssembly included): the HEIF container by terrio, the
AV1 bitstream by `rusty_av1d` (a port of dav1d without its assembly), and YUV converted to RGB as
libavif's built-in converter does (bilinear chroma upsampling), so that the pixels are those GDAL's
AVIF driver reads (identical on 4:2:0, 4:2:2, 4:4:4, lossless, gray and alpha images). 8-bit
images only; grid images (large AVIF made of several tiles) are not read. GDAL's MBTiles driver
does not read AVIF tiles; terrio reads them in MBTiles and PMTiles archives.

Open options (`terrio convert --oo`, `VectorOpenOptions::tiles`): `ZOOM_LEVEL` (the zoom level
read; lower ones are overviews of rasters) and `CLIP=NO` (keep features whole, buffer included).

Rasters are written as GDAL's MBTiles driver writes them: reprojected to EPSG:3857 (bilinear) at
the zoom level whose resolution is closest to the source's (`ZOOM_LEVEL_STRATEGY=AUTO`, `LOWER`
or `UPPER`), with an alpha band when the source has one or is not in EPSG:3857, and placed on the
tile grid by whole pixels. Unlike `gdal_translate -of MBTiles`, the lower zoom levels are written
too, as `gdaladdo` would add them (and as GDAL's PMTiles driver writes them): down to the level
whose single tile covers the raster, or `--minzoom`. Creation options (`--co`): `TILE_FORMAT`
(`PNG`, `JPEG`, `WEBP` lossless), `QUALITY`, `RESAMPLING`, `ZOOM_LEVEL_STRATEGY`, `MINZOOM`,
`MAXZOOM`, `NAME`, `DESCRIPTION`, `TYPE`. Tile archives hold 1 to 4 Byte bands: convert other
data types first (`terrio translate --ot Byte --scale`).

Vector layers are written as GDAL's MVT writer writes them: reprojected to EPSG:3857, cut into
the tiles of zoom levels 0 to 5 (`--minzoom`, `--maxzoom`), each feature clipped to every tile it
touches with a buffer of 80 units (of 4096), quantized to the tile grid, polygons wound as the
specification asks, tiles over 500 kB encoded at lower resolutions then reduced to their largest
features. Invalid polygons are handled as GDAL handles them with GEOS: a polygon that is invalid
once quantized (rounding made its rings cross or touch, its parts overlap, or the source was
invalid) is replaced by GEOS's `MakeValid` of it (the "linework" method: the rings noded, faces
nested an even number of times kept), and an invalid polygon (crossing rings, overlapping parts)
is left out of the tiles where GEOS fails to clip it, as GDAL leaves it out. Layer creation options (`--lco`): `MINZOOM`, `MAXZOOM`, `EXTENT`, `BUFFER`,
`SIMPLIFICATION`, `SIMPLIFICATION_MAX_ZOOM`, `MAX_SIZE`, `MAX_FEATURES`, `NAME`, `DESCRIPTION`,
`TYPE`. The metadata holds `vector_layers` and `tilestats`, so that GDAL and MapLibre read the
fields and their types. `-f MVT` writes a directory of tiles with a `metadata.json`.

Existing archives are updated (`terrio convert --append`, `--overwrite`;
`tiles::update_raster`, `tiles::update_vector`; `write_vector(..., append=True)` in Python):

- **Rasters** are added as `gdalwarp` into an existing MBTiles file followed by `gdaladdo` add
  them: warped onto the pixel grid of the archive's highest zoom level and laid over its tiles
  where they are not transparent, the extent grown to hold them (GDAL keeps the extent), and the
  lower zoom levels computed again. Tiles keep their format (PNG, JPEG or WebP) and the archive
  its metadata.
- **Vector layers** are cut into the archive's zoom levels and tile extent; their features join
  the tiles' layers of the same name (`--append`) or replace those layers in every tile
  (`--overwrite`), other layers stay, and `vector_layers`, `tilestats`, bounds and zoom levels are
  merged. GDAL cannot update vector tiles: the result reads as the layers written at once.

Archives are rewritten whole and replace the original once complete (PMTiles cannot be updated
in place; MBTiles are written by terrio's SQLite writer).

Checked against GDAL 3.12 (`scripts/compare_tiles_with_gdal.py`): rasters written as MBTiles
have GDAL's size, geotransform, zoom levels and tiles, with identical pixels at full resolution
and overviews within one grey level for 99.8% to 100% of the pixels (GDAL's overview filter
rounds a little differently); vector tiles written by GDAL (and by Tippecanoe) read as GDAL reads
them, feature for feature; vector tiles written by terrio read in GDAL with GDAL's feature
counts and areas (and so do archives updated with `--append`: rasters identical at full
resolution to `gdalwarp` into GDAL's MBTiles, vector tiles to the layers written at once), invalid
polygons included: Natural Earth's countries (Sudan is invalid) at zoom
levels 0 to 6 and US counties at zoom levels 0 to 8 give GDAL's features and areas tile by tile
(all but one county at one zoom level, whose `MakeValid` output starts its rings elsewhere). GDAL 3.12 reads PMTiles vector tiles only: raster PMTiles follow GDAL's
development version.

## Arrow and GeoArrow

Vector layers convert to and from Apache Arrow record batches (`terrio::arrow`), with a
[GeoArrow](https://geoarrow.org) geometry column: WKB (`geoarrow.wkb`), or the native encodings
(`geoarrow.point`, `geoarrow.linestring`, `geoarrow.polygon` and their multi-part forms, with
separated or interleaved coordinates), the CRS as PROJJSON in the column's metadata. Python layers
take the Arrow PyCapsule interface (`Layer.to_arrow()`, `terrio.from_arrow()`); JavaScript and
Rust read and write Arrow IPC streams.

`terrio::arrow::write_geoparquet`, and Python's `write_vector` of Arrow data or a GeoDataFrame, write
record batches as GeoParquet with the column types they have, some of which a layer's fields do not
hold (lists, Float32, dictionaries...). When a column cannot be written as-is (such as `date64`, a
type Parquet does not store, or an empty, repeated, or reserved column name) or the write mode cannot
replace the output directly, `terrio::arrow::write_geoparquet` returns `Ok(false)` without writing a
file so callers can fall back to writing a `Layer`.

## Point clouds

| Name | Format | Read | Write | Extensions |
|---|---|---|---|---|
| LAS | ASPRS LAS 1.0 to 1.4, point formats 0 to 10 | ✓ | ✓ | las |
| LAZ | LASzip-compressed LAS | ✓ | ✓ | laz |
| COPC | Cloud Optimized Point Cloud | ✓ | ✓ | copc.laz |
| EPT | Entwine Point Tile | ✓ | ✓ | ept.json |
| PLY | Polygon File Format | ✓ | ✓ | ply |
| E57 | ASTM E57 3D imaging data | ✓ | ✓ | e57 |

See [Point Clouds](point-clouds.md).

## In WebAssembly

The browser and Node.js package reads from bytes, or by range with `openUrl` (and OGC API Features
with `openOapif`). GRIB files and HEC-RAS geometry and plan HDF5 files are read there too (the
full module), as are DWG and DXF drawings (read and written in the full module), XLSX workbooks,
and CityJSON and CityGML models. JPEG 2000 is read and written there with the same
codec as natively (written with a nodata value, it comes back as a zip archive of the JP2 file and
its `.aux.xml` sidecar), and GeoTIFFs in every compression above are read. Formats made
of several files (Shapefile, MapInfo MIF and TAB) are read from zip archives of their files;
OSM is read from PBF or XML bytes. GeoPackage (layers and rasters), PMTiles and MBTiles (raster
and vector tiles) are read from and written to bytes; MVT tiles are read from bytes.

## GML and MapInfo byte output

GML byte output is a standalone XML document on native and WebAssembly builds.
`layer.to_bytes("places.gml")` reads back through
`terrio.open_bytes(data, "places.gml")` under the same filename. The bytes omit
the `.xsd` sidecar; readers infer field types from the document, so the original
types are not guaranteed without the schema. Filesystem output with
`layer.write("places.gml")` writes the schema beside the GML.
`.gml.zip` byte output is refused with a hint to use a document filename.

Native MapInfo byte output requires an explicit **`.mif.zip`** or **`.tab.zip`**
filename. These archives contain the MIF/MID or TAB/DAT/MAP/ID members and use
MIME type `application/zip`. A `.zip` filename with an explicit MapInfo driver
defaults to MIF members. Bare `.mif` and `.tab` byte output is refused, while
filesystem writes retain their separate members. MapInfo byte writing remains
unavailable in WebAssembly; reading its archives is supported.

```python
data = layer.to_bytes("places.tab.zip")
restored = terrio.open_bytes(data, "places.tab.zip")
```

ZIP input labeled `.gml`, `.mif` or `.tab` is refused with a `.zip` filename
hint. This prevents a ZIP from being interpreted as an empty MIF layer or
malformed XML/TAB document. KMZ and XLSX retain their intrinsic ZIP packaging.

## Shapefile ZIP output in memory

Filesystem Shapefile readers find lowercase, uppercase and mixed-case component
extensions. Replacing a dataset removes superseded case spellings of its SHP,
SHX, DBF, CPG and PRJ components after creating the replacement files. A layer
without a CRS removes every matching PRJ spelling, so an old definition cannot
be attached to the new geometry. Dotted basenames remain intact.

Rust, Python and JavaScript/WASM use the same pure-Rust archive writer, including
builds with default features disabled. Request **`places.shp.zip`**, save that
filename, and use MIME type **`application/zip`**. The ZIP contains `places.shp`,
`places.shx`, `places.dbf`, `places.cpg` (`UTF-8`) and, when a CRS is present,
`places.prj`. Members can be obtained with any ZIP reader, without a filesystem.
A `.zip` name also works with an explicit Shapefile driver. The output holds
exactly one layer; select a layer before writing a multi-layer dataset.

```rust
let bytes = terrio::memory::write_vector_bytes(&layers, "places.shp.zip", &Default::default())?;
// Or write a single layer directly, without format inference:
let bytes = terrio::memory::write_shapefile_zip_bytes(&layers[0], "places")?;
```

```js
const filename = "places.shp.zip";
const bytes = dataset.toBytes(filename);
const download = new File([bytes], filename, { type: "application/zip" });
const again = terrio.open(bytes, filename);
```

```python
archive = layer.to_bytes("places.shp.zip")
again = terrio.open_bytes(archive, "places.shp.zip")
```

This enables filesystem-free Shapefile output on `wasm32-unknown-unknown` in both
the full and core JS modules, and in minimal Rust builds. Native builds produce
the same members. The bytes API now refuses bare `.shp` names with an error
pointing to `.shp.zip`, replacing native-only implicit ZIP output under a `.shp`
name. Filesystem writing to `.shp` continues to write separate members.

Supported geometries are Point/MultiPoint, lines and polygons (including
multipart features and polygon holes), XY or Z, plus null geometry. Collections,
mixed geometry families and M coordinates are refused by the archive writer.
Polygon rings are closed and oriented to Shapefile conventions. Shapefile stores
single-part MultiPolygon/Polygon (and MultiLineString/LineString) identically;
a single-part multi geometry can read back as its single form. Feature IDs are
record numbers, so keep stable application IDs in scalar attributes.

DBF supports text, integers, finite reals, booleans, dates and nulls. Names are
laundered to ten bytes with unique suffixes. Text widths grow to fit values up to
254 **UTF-8 bytes**. Longer values, including long URLs, are refused without
truncation: keep those values in a caller-owned sidecar keyed by a stable ID or
choose a format without DBF limits. Empty, trailing-space and NUL text are also
refused because DBF cannot distinguish them reliably from null/padding. Integers
requiring more than 18 decimal columns must be converted explicitly to text to
avoid being read as floating point. Reals use width 24 with 15 decimals and can
round; magnitudes below half of 1e-15 become zero. The archive writer refuses
values that overflow that fixed layout instead of reducing decimals or switching
to scientific notation. Convert those values to text. This is not
arbitrary-precision storage.
Blob, JSON/list and datetime fields require explicit conversion. Schema/value
mismatches and nonfinite real values are errors. These stricter archive policies
are shared by native and WASM; filesystem-member writing keeps its prior attribute conversion policy.
