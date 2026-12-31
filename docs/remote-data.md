# Remote Data

## Locations

| Form | Example |
|---|---|
| Local path | `data/dem.tif` |
| HTTP(S) | `https://example.com/dem.tif` |
| Amazon S3 | `s3://bucket/key.tif` |
| Google Cloud Storage | `gs://bucket/key.tif` (public buckets) |
| Azure Blob Storage | `az://container/blob.tif` (public, or with a SAS token) |
| Zip archive | `roads.zip` (its main dataset), `roads.zip!dir/roads.shp` |
| GDAL prefixes | `/vsicurl/URL`, `/vsis3/bucket/key`, `/vsigs/...`, `/vsiaz/...`, `/vsizip/archive.zip/member`, `/vsisubfile/OFFSET_LENGTH,PATH` |

Prefixes nest as in GDAL: `/vsizip//vsicurl/https://example.com/data.zip/roads.shp`,
`/vsisubfile/19444351_130499,/vsicurl/https://example.com/forecast.grib2`, and
`/vsisubfile/19444351,forecast.grib2` (omitting `_LENGTH`, or setting length to `0`, extends to the
end of the underlying file, matching GDAL).

`/vsisubfile/` reads only within `[OFFSET, OFFSET + LENGTH)`: local files are read by position,
remote objects (`http(s)://`, `s3://`, `gs://`, `az://`, `/vsicurl/`, `/vsis3/`, `/vsigs/`,
`/vsiaz/`) are read by bounded range requests using the same credentials, retries and block cache as
ordinary URLs, and sidecar files (`.aux.xml`, `.ovr`, `.msk`) are not probed. For `/vsisubfile/`
over `/vsizip/`, stored and SOZip members seek directly to `OFFSET`, while non-SOZip deflated
members decompress from the start of the member up to `OFFSET + LENGTH` and stop there without
retaining bytes outside the requested slice. GeoTIFF and GRIB
subfiles are opened in place (a single GRIB2 message up to 1 MiB is fetched in one range request;
larger GeoTIFF and GRIB subfiles read headers and tiles/messages on demand within the byte range).
Offsets past the end of the underlying file and malformed specifications are refused; a length
extending past EOF is clamped to the remaining bytes. Remote VRT and STAC isolation rules apply to
`/vsisubfile/` targets, so a remote document cannot reference `/vsisubfile/0_100,/local/file`.

An archive named without a member opens its main dataset: the first file, by name, of the first
kind found among vector layers, rasters and point clouds (LAS, LAZ, COPC, PLY, E57), so
`terrio info tile.las.zip` reads the LAS file inside.

Archives with duplicate member names are refused as invalid data before reading or extracting
members. This applies to whole archives, `/vsizip/` members, byte buffers, and XLSX or KMZ
containers, including duplicate names outside the selected dataset. A later entry cannot silently
replace an earlier one. The optional GDAL backend does not retry these ambiguous archives.

A member is extracted only if it holds the bytes its headers declare, no more and no fewer, the
rule `terrio.vsi_read` and the `terrio vsi` commands already apply: the driver lists identify an
archive's member by its declared size (an SRTM tile by its name and size), so the copy the readers
open must hold that size.

## Reading in place

GeoTIFFs and COGs are opened lazily: `terrio info` fetches the header only, and window or overview
reads fetch only the tiles they touch, merging adjacent ranges into one request (including GeoTIFF
members of seek-optimized ZIP archives, SOZip, over `/vsizip//vsicurl/`). PMTiles archives,
Zarr stores, JPEG 2000, GRIB, SRTM HGT, STAC tiled assets, COPC and EPT are read in place too
(below), and WFS (`WFS:`), OGC API Features (`OAPIF:`) and ArcGIS feature-service queries
(`ESRIJSON`, `ESRIPBF`) are read page by page (see [Formats](formats.md#vectors)). Other formats are downloaded to a temporary
directory first; a remote shapefile is read in place (below), and downloaded with its `.shx`,
`.dbf`, `.prj` and `.cpg` only when it cannot be.

A reader that knows the ranges it will read (a COG window's tiles, a GeoParquet filter's columns,
PMTiles tiles, FlatGeobuf features) prefetches them: when they fit in the block cache
(`TERRIO_HTTP_CACHE_SIZE`), they are requested together (8 requests in flight at a time, up to
32 for many separate ranges from a file whose fastest response took 4 ms or more, while
`TERRIO_HTTP_MULTIRANGE` is on, the default), wherever they are in the file, the oldest blocks
outside them dropped to make room; a larger prefetch, and reads without one, are fetched in
batches of half the cache as they are read. A reader that stops before reading all it prefetched
has still downloaded it: up to the cache's size, where a batch of half the cache was the most before.

A full lazy TIFF open reads the image-directory chain, including overview and mask metadata.
An unreadable directory or required next-directory pointer fails the open with its read cause;
it does not silently return partial metadata. This can reject damaged TIFFs whose base image
another reader can recover. File inventory, copy, rename and deletion use first-image metadata
and do not require readable later directories. Failed HTTP directory reads, including short
range responses, do not trigger a whole-file retry during translation.
Best-effort metadata queries and eager first-image reads retain the metadata collected before
a later directory fails. The native eager pixel decoder still requires the first directory's
final pointer. Translation through the optional GDAL backend can recover a base image that
GDAL can read despite that missing pointer.

```sh
terrio info https://prd-tnm.s3.amazonaws.com/StagedProducts/Elevation/1/TIFF/current/n40w106/USGS_1_n40w106.tif
terrio convert https://.../B04.tif window.tif --srcwin 4096 4096 512 512
terrio convert https://.../B04.tif preview.tif --overview 2
```

PMTiles archives are read in place too: opening fetches the header, root directory and metadata;
reads fetch the leaf directories and tiles they need, by range requests. A raster archive's zoom
levels are its overviews; a vector archive's layers are read from the tiles of one zoom level
(`--oo ZOOM_LEVEL=N`), only those in a spatial filter (`--spat`) when there is one. MBTiles are
SQLite files and are downloaded first.

GeoPackage feature layers read as streams (`terrio.open_stream`, and `terrio convert` to an
output written as a stream; GeoPackage, CSV, Shapefile and GeoParquet outputs, whose conversion
may read the input twice, are converted whole) from a URL whose file name ends in `.gpkg` are read
in place too, page by page through the block cache, in blocks of 4 KiB unless
`TERRIO_HTTP_BLOCK_SIZE` (or `CPL_VSIL_CURL_CHUNK_SIZE`) sets them. Opening reads the header and
the schema, then fetches the first page of each GeoPackage table together. A bbox read fetches the
R-tree's nodes a level at a time, then the pages of the rows it finds, a level of the table's tree
at a time; each round of requests asks for at most a quarter of the cache, as a whole read does for
the table's pages, and from the third round of a long table on, for the pages of the next round as
well when the table's interior pages lie among its leaves (as rows written in order leave them), about
three quarters of the cache in all, so that a round costs one round trip. The overflow pages of
rows longer than a page come with the pages holding them, a quarter of the cache at a time for
longer rows; when they lie among the table's leaves (as rows written in order leave them, and at
least two thirds of the pages between a window's first and last leaf are leaves and their overflow
pages), a round is that range of pages, up to half the cache. Past a jump in a chain of them, a
page, then runs twice as long each time it goes on in order. A `-wal` file beside a remote
GeoPackage is not read. `terrio.sql` downloads the file first. So does `terrio.open_vector`,
except with a `bbox` (and without `skip_features` or `max_features`): the layers are read as above
when each has an R-tree, the box does not hold a layer's extent, and the R-trees find, in the box,
rows that are on at most half of the file's pages (counted from the rows' ids and the layer's
feature count in `gpkg_ogr_contents`). Otherwise (a table without an R-tree or a feature count, a
box that holds the extent or selects much of the file) the file is downloaded, as it would be read
once anyway.

A GeoPackage tile pyramid at a URL (a file name ending in `.gpkg`, a query string aside, or a
`GPKG:<URL>:<table>` name) opened as a raster, and `terrio info` of one, are read by window and
overview through the same page reader and block cache. Opening fetches the header and the tables
the raster is described by (`gpkg_contents`, `gpkg_tile_matrix_set`, `gpkg_tile_matrix`,
`gpkg_spatial_ref_sys` and the metadata) and the first page of the index on the tiles' keys; a
window then fetches the index pages that name the tiles it covers and the pages of those tiles
together (a level of the tiles' b-tree at a time, then their overflow pages), and an overview is
a lower zoom level read the same way. The values equal the file's on disk. A gridded coverage
and a tile table without an index of exactly its keys (zoom level, column, row) are still downloaded whole; a `.aux.xml`
beside the file is not looked for.

A shapefile at a URL or in S3 (a file name ending in `.shp`) read with a bbox (`terrio.open_vector`
and `terrio.open_stream` with `bbox`, `terrio convert --spat`) is read in place when it has an
`.shx` and a `.qix` quadtree, as GDAL reads it through `/vsicurl/`. Opening requests the first
bytes of the `.qix` (a shapefile without one is streamed, below, after that one request),
then those of the `.shp`, `.shx` and `.dbf` and the whole `.prj` and `.cpg`, in one round. The
`.qix` nodes the box intersects are then read (a subtree of at most 2 MiB that the search enters
is fetched whole), the `.shx` entries of the records they list are fetched together, then those
records of the `.shp` and their `.dbf` rows together, each in as few requests as the files'
layout allows, in blocks of 8 KiB unless `TERRIO_HTTP_BLOCK_SIZE` (or `CPL_VSIL_CURL_CHUNK_SIZE`)
sets them. Values, feature ids, `skip` and `max` are those of the local file. The `.shp` and `.dbf`
are streamed instead (below) when the shapefile has no usable `.shx` or `.qix` (missing, malformed,
or for another number of shapes), when there is no bbox, and, without `max`, when the records and rows
would cost as much as half of the `.shp` and `.dbf`, counting each request as 16 KiB and the blocks around each
record (a box over a large share of an unsorted shapefile). `terrio.list_layers` of such a URL
requests the first bytes of the `.shp` only, and `terrio info` (and `terrio.info`, without layers or
open options) the headers of the `.shp`, `.shx` and `.dbf` and the whole `.prj` and `.cpg`, in one
round, with no `.qix` needed: the feature count is the `.shx`'s and the extent the `.shp` header's,
as `ogrinfo -so` reports them (see [`info`](cli.md#info)); a type with Z or M values also requests
its first records. The read by range needs the `.shp`, `.shx`, `.dbf`
and `.qix` (requested in the case of the `.shp`'s extension: `FOO.SHP` takes `FOO.QIX`), and takes
the `.prj` and `.cpg` when they are there (a 404 or 403 for either reads as absent, as a download
does). When any of the four is missing, any other request for a sidecar fails (a 403 or 410 as well
as a 404 or a 503 for the four, any status but 404 and 403 for the `.prj` and `.cpg`) or any request
of the read fails, the `.shp` and `.dbf` are streamed, whatever the read had fetched.

A shapefile at a URL not read so, with or without a bbox, is read as GDAL reads one through
`/vsicurl/` without a `.qix`: after the first bytes of the `.shp`, `.shx` and `.dbf` and the whole
`.prj` and `.cpg`, in one round, the rest of the `.shp` and of the `.dbf` is requested once each, the
two at once, and decoded as it arrives, without a copy on disk and without the rest of the `.shx`.
`terrio.open_stream` holds about 3.5 MiB of each file besides its batches (2.5 MiB of transfer
queue, a transfer waiting while it is full, and a 1 MiB read buffer); a dropped stream stops each
transfer when it next hands on 256 KiB. The files are downloaded as before when opening fails: the
`.shx` or `.dbf` is missing or a request for the first bytes of a file or for a sidecar fails (a
404 or 403 for the `.prj` or `.cpg` reads as absent). Once the transfers have started, a failure or
a response cut short fails the read. A bbox read of the whole `.shp` and `.dbf` transfers
the bytes GDAL does; fetching only the `.dbf` rows of the records in the box would save bytes, but
their scattered requests cost more than the bytes they save on a fast link.

A FlatGeobuf file at a URL whose file name ends in `.fgb`, or names no format and whose first bytes
are FlatGeobuf's (an object key without an extension; not a feature service's request),
converted by `terrio convert` or `terrio.convert` to an output written as a stream, or opened by
`terrio.open_stream` without a bbox, is read without its spatial index: its first bytes, then its
features in one request that starts with the first batch, which a chunk of features at a time takes
as the features arrive (the transfer stays a few MiB ahead of the decoding), so the first batch comes
after its own bytes rather than the whole file's; `--spat` filters the features as they are read. A `convert` of a file
with an index whose `--spat` rectangle is in the layer's CRS and finds at most 16 MiB of features
(their sizes in the file, from a search of the index) reads the index by range requests and fetches
only the features found, as a bbox read does, and holds them in memory; the search's requests are
served from the cache to that read. The streamed features are read instead when the file has no index,
when the filter has a CRS of its own (`--spat-srs`, `--s-srs`), when the reader has a feature
range, when the search finds more than 16 MiB of features or would read more than 4 MiB of the
index (or over 65,536 disjoint runs), when the filter's share of the file's extent estimates over
32 MiB of feature data (not searched), or when a request of the search fails. This applies to
`convert` only: `terrio.open_stream` and `terrio.open_vector` read through the index with any bbox
that does not contain the file's extent. A conversion to an output that profiles the layer first
downloads it once to a temporary file, and so does a stream without a bbox whose Arrow schema
depends on the values (a geometry encoding other than WKB, or date fields), whose first batch comes
after the whole download: the pass that profiles the layer and the stream read the same copy. With a bbox, the
layer found through the index is read once and the profile pass reads it where it is, so its
features are fetched once, whatever the block cache holds; a stream with `columns`, or a feature
range, still profiles through a second read, which the block cache serves only while the features
found fit in it. A read given a spatial filter (`VectorOpenOptions::spatial_filter`, the `bbox` of
`terrio.open_stream` and `terrio.open_vector`) reads the index by range requests and fetches only
the features found, unless the filter contains the extent in the file's header (every feature is
inside it, and GDAL skips the index then too): the file is then read without its index, each
feature checked against the filter (a stream as the features arrive, and so is
`terrio.open_vector`). Without a filter, `terrio.open_vector` of a FlatGeobuf URL decodes the layer
from the features as they arrive, as a stream does, in two requests that fetch the header and the
features but not the index (the bytes GDAL reads, in far fewer requests): the file is neither
downloaded nor held in memory beside the layer. A file without an index read with a filter is still
downloaded to a temporary file, which `terrio.open_vector` reads into memory.

A GeoJSON, GeoJSON text sequence or CSV file at a URL (or in S3) whose file name ends in
`.geojson`, `.geojsonl`, `.geojsons`, `.geojsonseq`, `.csv` or `.tsv` (a query string aside) is
downloaded once to a temporary file, as any remote file is, and read from it as a stream:
`terrio.open_stream` and `terrio convert` (to any output written as a stream; those that profile
the layer first read the copy again, not the URL) hold a batch of features at a time, not the
document. A `.geojson` document that names `stac_version` or `asset_templates` (or may name them
with an escape, such as `\u005f`) may be a STAC document and is read whole, as before, from its own
download (one that names them only after its first 16 KiB is downloaded twice). A document that
`terrio.open_vector` reads otherwise than feature by feature (one with an integer past the 64-bit
range, a member of `features` that is not a feature, a repeated `features` member or text after
the document) is read whole from the copy, as `terrio.open_vector` reads it. `terrio.open_vector`
of a URL downloads and reads the file whole.

```sh
# A 30 GB archive of terrain tiles: the header and one tile for info, a few tiles for a window.
terrio info https://r2-public.protomaps.com/protomaps-sample-datasets/terrarium_z9.pmtiles
terrio convert https://r2-public.protomaps.com/protomaps-sample-datasets/terrarium_z9.pmtiles \
  window.tif --srcwin 30000 45000 512 512
terrio convert https://.../tiles.pmtiles world.tif --overview 6
terrio convert --oo ZOOM_LEVEL=5 https://.../zcta.pmtiles zcta_z5.gpkg
```

Zarr stores (v2 and v3, GeoZarr included) are read in place over HTTP(S), S3, Google Cloud
Storage and Azure: opening reads the metadata (all of it in one request when the store has
consolidated metadata, v2's `.zmetadata` or the `consolidated_metadata` of a v3 root group), and a
window reads only the chunks it touches, in parallel: up to 32 requests in flight a read,
whatever the number of cores (natively; in WebAssembly, as many as the thread pool runs), fewer
when their chunks would take more than half the memory the process can use, and none more once
one fails. Reads running at once (threads of a Python program, a tile server) each have their
own. In a sharded v3 array, a window reads each shard's index, then the inner chunks it needs,
nearby ones in one range request; a window covering every inner chunk of a shard asks for the
first MiB of the shard together with its index, so that a shard under 1 MiB takes one round. Missing chunks read as the fill value. A store is recognized by
a path component ending in `.zarr`, or named as GDAL names it: `ZARR:"store"` or `ZARR:"store":/group/array`, the store a URL, an `s3://`, `gs://`
or `az://` object or a `/vsicurl/`, `/vsis3/`, `/vsigs/` or `/vsiaz/` name. A path may also name
an array or a group inside the store (`.../S2A_....zarr/measurements/reflectance/r10m/b02`); the
coordinate arrays and the GeoZarr attributes of the groups above it are found as GDAL finds them.
Without consolidated metadata, a remote group is listed as GDAL lists it on `/vsis3/`,
`/vsigs/` and `/vsiaz/`: by the object store's listing of its "subdirectories" (Amazon S3 and
S3-compatible services, signed when credentials are set; Google Cloud Storage; Azure Blob
Storage, with a SAS token that allows listing). A plain HTTP server cannot be listed: there,
name the array, unless the store holds one named after it, as GDAL writes stores. `terrio info`
on a group lists its arrays of two or more dimensions as GDAL's subdatasets
(`ZARR:"store":/path`), unless it holds a single 2D array.

The dimensions of an array other than x and y are its bands. Positions after its name, from 0, fix
the first of them, as GDAL names a slice: `ZARR:"store":/temperature_2m:3990:4` is one band, the
run 3990 at the lead time 4, and `ZARR:"store":/temperature_2m:3990` has a band per lead time (GDAL
3.13.3 needs a position for each of these dimensions). An array of more than 65,536 bands, such as
a long archive of forecasts, opens only so.

```sh
# An OME-Zarr image on EBI's S3-compatible store, without consolidated metadata
AWS_S3_ENDPOINT=https://uk1s3.embassy.ebi.ac.uk AWS_NO_SIGN_REQUEST=YES AWS_VIRTUAL_HOSTING=FALSE \
  terrio info s3://idr/zarr/v0.4/idr0062A/6001240.zarr    # subdatasets /0, /1, /2, /labels/0/0...
```

```sh
# Sentinel-2 L2A from the EOPF sample service (Zarr v2): a window fetches 1 chunk of 2048 x 2048.
terrio info "https://data.eodc.eu/collections/EOPF_ZARR/products/cpm_v270/S02MSIL2A/.../S2C_MSIL2A_....zarr/measurements/reflectance/r10m/b02"
terrio translate "https://.../S2C_MSIL2A_....zarr/measurements/reflectance/r10m/b02" b02.tif --srcwin 4900 5100 1000 700
# NOAA HRRR on S3, CMIP6 on Google Cloud Storage (time steps as bands), Daymet on Azure.
AWS_NO_SIGN_REQUEST=YES terrio info 'ZARR:"/vsis3/hrrrzarr/sfc/20240101/20240101_00z_anl.zarr/2m_above_ground/TMP/2m_above_ground/TMP"'
terrio translate 'ZARR:"gs://cmip6/CMIP6/CMIP/NOAA-GFDL/GFDL-CM4/historical/r1i1p1f1/Amon/tas/gr1/v20180701":/tas' tas.tif -b 1980 --srcwin 0 0 288 180
AZURE_STORAGE_SAS_TOKEN=... terrio info 'ZARR:"az://daymeteuwest/daymet-zarr/daily/hi.zarr":/tmax'
# ECMWF AIFS forecasts, runs of 61 lead times: one run at one of them (requires curl and jq).
aifs_store=$(curl -fsS https://stac.dynamical.org/ecmwf-aifs-single-forecast/collection.json \
  | jq -er '.assets["icechunk-https"].href // error("STAC collection has no icechunk-https asset")') &&
  terrio info "ZARR:\"$aifs_store\":/temperature_2m:3990:4"
```

From Python, `terrio.open_raster(url, lazy=True).read(1, window=(x, y, w, h), overview=0)`; Zarr
stores, local or remote, open lazily with `terrio.open` too.

JPEG 2000 files (`.jp2`, `.j2k`) are read in place too, by window and resolution level: decoding a
window reads the header of each tile part before those it needs, skipping their data, and fetches
the tiles it decodes. A 1024 x 1024 window of a 26 MB Sentinel-2 band fetches 3.4 MB (GDAL: 3.0 MB);
files with TLM markers are not read faster, as the OpenJPEG port does not use them.

```sh
B04=https://storage.googleapis.com/gcp-public-data-sentinel-2/tiles/10/S/EG/S2B_MSIL1C_20240630T185919_N0510_R013_T10SEG_20240630T211017.SAFE/GRANULE/L1C_T10SEG_A038220_20240630T190812/IMG_DATA/T10SEG_20240630T185919_B04.jp2
terrio info $B04                                          # overviews 5490, 2745, 1373, 687
terrio convert $B04 window.tif --srcwin 2000 6000 1024 1024
terrio convert $B04 small.tif --overview 3
```

GRIB files (`.grib2`, `.grb2`, `.grib`, `.grb`) are read in place too, message by message as GDAL
reads them: opening reads one 16 KiB block per message for its section headers (and a few
hundred bytes for each further field of a message of several fields, past the data of the field
before it), finding each message after the previous one by its length, and reading a band
fetches its message alone. No `.idx` or `.index` sidecar is requested, and a server that ignores
range requests is refused.
A remote GRIB file whose name has no GRIB extension (NOAA's `gfs.t00z.pgrb2.0p25.f000`) is
recognized by its first bytes and read by range in the same way.

## Writing GeoTIFFs and COGs

A GeoTIFF or COG is written to S3 (`s3://`), to the S3-compatible service of `AWS_S3_ENDPOINT`, or to
Azure Blob Storage, by the commands and functions that write rasters (not yet `terrio palette` and
`terrio preview`, nor `create-raster --copy-overviews`):

```sh
terrio convert dem.tif s3://bucket/dem.tif -f COG
terrio dem slope dem.tif az://container/slope.tif
```

The file is written to a temporary file, then sent: the object is the file written to disk with the same
options, and one that is there is replaced only once the new one is complete. A file over 16 MiB is sent
in parts of 8 MiB (more above 78 GiB), up to eight at once, or whole when the store refuses the parts. The parts of an upload to S3 that fails are
removed, which needs the `s3:AbortMultipartUpload` permission; those of a process that is killed stay until
a lifecycle rule of the bucket removes them. The temporary directory (`TERRIO_TMPDIR` or `CPL_TMPDIR` names
another, which is better if `/tmp` is in memory) needs room for the file, and for a COG about as much again
while it is laid out. Files whose nodata values, category names or color table need an `.aux.xml` file are
refused, before anything is written. An object is not updated in place. The other locations are refused as
[for Zarr stores](#writing-zarr-stores).

In Python, `terrio.write_raster`, `terrio.convert`, `terrio.GeoTiffWriter`, `terrio.rio` and the
`to_raster` of xarray write to these stores. A raster that `terrio.rio` does not hold in memory needs
room for its pixels in the temporary directory too. A mask asked in a `.msk` file is refused.

## Writing GeoParquet files

A GeoParquet file is written to S3 (`s3://`), to the S3-compatible service of `AWS_S3_ENDPOINT`, or to
Azure Blob Storage, by the commands and functions that write vectors (`terrio convert`, `terrio.write_vector`,
`terrio.convert`, `write_vector` and `FeatureWriter` of the Rust crate):

```sh
terrio convert buildings.fgb s3://bucket/buildings.parquet
```

The file is written to a temporary file, then sent as [a GeoTIFF is](#writing-geotiffs-and-cogs): the object
is the file written to disk with the same options (compression, row group size, geometry encoding...), and
one that is there is replaced only once the new one is complete. The temporary directory needs room for the
file. An object is replaced whole, not appended to or updated (`--append`, `--overwrite`), and the other
vector formats are refused as [for Zarr stores](#writing-zarr-stores).

## Writing Zarr stores

A raster is written as a Zarr store to S3 (`s3://`), to the S3-compatible service of
`AWS_S3_ENDPOINT`, or to Azure Blob Storage, without a local copy:

```sh
terrio convert dem.tif s3://bucket/dem.zarr --co FORMAT=ZARR_V3 --co COMPRESS=ZSTD --co SHARD_SIZE=2048
terrio convert dem.tif az://container/dem.zarr
```

The objects are the files of the store written to disk with the same options. Chunks, or shards,
are sent as they are compressed, up to 32 at once, and the metadata documents last, once every
chunk is there: a store that opens holds all its pixels (a Zarr v2 store may lack its `.zmetadata`
if the write stopped just before it). The prefix must be empty, which one listing request checks,
so the credentials must allow listing, and reading when overviews are computed. A failed write
leaves the objects it sent, with a warning: delete them (`terrio vsi delete -r`) before writing
there again. Overviews (`--co OVERVIEW_LEVELS=AUTO`) are computed from the level above, whose
chunks are read back from the store unless the raster is in memory. The other locations are refused
(`https://` names other than Azure Blob Storage's, and `gs://`: Google Cloud Storage is written as
`s3://` with `AWS_S3_ENDPOINT=https://storage.googleapis.com` and HMAC keys), as are the
formats other than Zarr, [GeoTIFF](#writing-geotiffs-and-cogs) and [GeoParquet](#writing-geoparquet-files), whose outputs are local
([`terrio vsi copy`](cli.md#vsi) uploads them).

## STAC

STAC items, item collections, collections and STAC API searches are read from their URLs (see
[Formats](formats.md#stac)). Opening an asset (`STAC:"item-url":asset`) or a mosaic
(`STACIT:"search-url":asset=red`) fetches the STAC JSON (every page of a search, up to 1000 items)
and then only the headers of the COGs, then a window read fetches only the tiles of the items it
touches:

```sh
Q="https://earth-search.aws.element84.com/v1/search?collections=sentinel-2-l2a&bbox=-105.05,40.5,-104.95,40.6&datetime=2023-07-05"
terrio info "STACIT:\"$Q\""                                  # subdatasets: one per asset (and CRS)
terrio info "STACIT:\"$Q\":asset=red"                        # a 20982 x 20982 mosaic of four tiles
terrio convert "STACIT:\"$Q\":asset=red" red.tif --srcwin 9980 9980 512 512
```

The mosaics and windows are those of GDAL's STACIT driver (`gdal_translate -srcwin` on the same
subdataset returns the same pixels).

Microsoft Planetary Computer's assets are signed with its SAS tokens, as the `planetary-computer`
Python package signs them, so its searches and items open as they are (`PC_SDK_SUBSCRIPTION_KEY`
is sent as the API key when set; `TERRIO_STAC_SIGN=none` turns signing off):

```sh
PC="https://planetarycomputer.microsoft.com/api/stac/v1"
terrio info "STAC:\"$PC/collections/sentinel-2-l2a/items/S2B_MSIL2A_20240709T174909_R141_T13TDE_20240710T000454\":B04"
terrio convert "STACIT:\"$PC/search?collections=sentinel-2-l2a&bbox=-105.3,39.95,-105.2,40.05&datetime=2024-07-01/2024-07-10\":asset=B04,method=POST" b04.tif --srcwin 5000 5000 512 512
```

`method=POST` sends the search as a `POST` request, as pystac-client does, and `POST` pages are
followed through their `next` links as `GET` pages are.

A STAC document chooses where its links lead, so links are followed with limits:

- a STAC document opened by its name (a `.json` or `.geojson` URL or file, not a `STAC:` or
  `STACIT:` name) follows links only when no allow-list restricts the drivers or one names `STAC`
  or `STACIT`; otherwise it is read as the GeoJSON it is, its own features, with no request but its
  own;
- links lead to the document's own origin only (`TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES` allows
  others), and another origin gets no header, neither a previous page's nor one the link supplies;
  a link's requests follow redirects to that origin only (each redirect is checked before it is
  followed, for ranged reads, requests with headers and `POST` requests alike), and a redirect to
  another origin is an error unless `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`;
- a search made with `GET` is not continued with a `POST` its page asks for
  (`TERRIO_STAC_ALLOW_POST=YES` allows it); one made with `method=POST` is;
- a STAC document that is not on the local file system does not name local files: an asset href
  of a remote item that is a local path, a `file://` URL or a `/vsizip/` path into a local archive
  is an error for `STAC:` and is left out of a `STACIT:` mosaic (STACTA items are held to the same
  rule), and a remote document's links never lead to local files, even with
  `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`.

Remote STAC documents, STACIT mosaics and STACTA tile templates require
`TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES` before their cloud assets can use configured
credentials. This includes S3 keys and shared AWS profiles, Azure SAS/bearer tokens, and configured
HTTP headers (including path-specific headers). Any custom header is treated as potential
authentication because API keys can use arbitrary names. Ordinary HTTP document/asset chains on
the same origin retain their header authentication; cloud URI assets require consent even in the same
bucket/account. Cloud URI document chains also require consent for configured HTTP headers.
Local documents retain credentialed access.
For catalog-link traversal, the exemption uses each fetched document's final response origin,
including after redirects. Subdataset names keep the caller's requested location, so a redirect
does not add a server-issued signed URL to those names. These names are live references; reopening
can observe changed server results. Following a
cross-origin child requires `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES` and already sends configured
headers to that child. Nested raster/asset-selected documents instead retain their selecting
origin throughout the scoped asset read. Actual clients check the credentials they resolved before
sending each request. Redirect crossings remain attached to deferred readers and cached downloads.
A cache origin change discards older parts, and document reads reject mixed-origin bytes.
Once that asset chain crosses origins, nested sources
require consent for configured headers even if they point back to the original origin.

Checks run while parsing the document, including assets that were not selected, so metadata listing
also requires consent when such assets are declared. Deferred mosaic opens and concrete tile URLs
and nested native raster sources are checked too. Cached readers retain the original consent
requirement, even after credentials are removed or unsigned reads are enabled. Export, overview
metadata and resampled reads enforce it before source I/O; parallel readers carry the policy and
the options in effect when the read starts. Native object fetchers keep the headers, credentials
and endpoints captured when they are created; a later `terrio.rio.Env` scope does not replace those
request settings. STAC credential consent remains a read-time decision: an active read's
`TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS` setting can grant or revoke permission without changing
the captured credentials. Sharing uses owned alpha metadata rather than seeking the TIFF again. Azure URI documents retain provider authentication for relative targets within the
configured endpoint, including after a same-origin path redirect. Without credentials,
public cloud hrefs remain usable. With AWS credentials configured, `AWS_NO_SIGN_REQUEST=YES` keeps
public S3 reads unsigned and does not require the opt-in (custom authentication headers still need
consent). A signature already in an href and public Planetary Computer signing are not ambient user
credentials.

Refusals are terminal. Named `STAC:`, `STACIT:` and `STACTA:` documents are not reinterpreted by
GDAL after a native error, for local and remote document locations alike; individual raster assets
can use the GDAL backend with explicit credential consent when selected by a remote document. Every
such GDAL asset read requires the opt-in, even for an apparently public URL: GDAL can follow nested
sources or use credentials unknown to the native reader. Public formats handled by native readers
retain unsigned access without the opt-in. Recognized remote STAC reader errors, including malformed
JSON that identifies STAC metadata, also do not select a second pointer parser. Ordinary non-STAC
remote documents retain their existing fallback behavior. Remote STAC reader errors that would
otherwise permit pointer fallback are reported as `InvalidArgument`, preserving the redacted
native cause. Malformed JSON containing a STAC marker is conservatively treated as a pointer
document, even when that marker cannot be verified as a top-level field. Explicit `GDAL:` opens delegate to GDAL's
own policies. The optional backend additionally checks its explicitly configured cloud credential
sources and credential-bearing keys in the selected AWS profile and selected
credential/configuration files. Existing credential files that cannot be read are treated
conservatively as configured; the check does not query an identity metadata service to discover
credentials. See [GDAL's cloud authentication
options](https://gdal.org/en/stable/user/virtual_file_systems.html). The opt-in never permits an
asset href pointing directly at a local file. Consenting to a GDAL asset read also trusts the nested
sources GDAL follows; native per-source checks cannot run inside GDAL.

A STAC item of tiled assets (GDAL's STACTA, see [Formats](formats.md#stac)) opens from its URL
or as `STACTA:"item-url":asset`: the item is fetched, then the headers of the first tile when the
item does not declare its bands, and a window read fetches only the tiles (and, for COG tiles, the
blocks of them) it touches, at full resolution or at an overview's tile matrix:

```sh
terrio info "https://example.com/pyramid/stacta.json"
terrio convert "STACTA:\"https://example.com/pyramid/stacta.json\":bands" w.tif --srcwin 4000 3000 512 512
```

## Amazon S3

Requests are signed (AWS Signature Version 4) when credentials are found, and unsigned otherwise:

- `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`;
- or a profile in `~/.aws/credentials` and `~/.aws/config` (`AWS_PROFILE`,
  `AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONFIG_FILE`);
- `AWS_NO_SIGN_REQUEST=YES` forces unsigned requests for public buckets;
- `AWS_REGION` sets the region; requests are retried in the bucket's region when S3 reports
  another;
- `AWS_S3_ENDPOINT`, `AWS_HTTPS` and `AWS_VIRTUAL_HOSTING` target S3-compatible services.

## Azure

`AZURE_STORAGE_ACCOUNT` names the account; `AZURE_STORAGE_SAS_TOKEN` authorizes private
containers. `AZURE_STORAGE_ACCESS_TOKEN` is sent as a bearer token to `/vsiaz/` and `az://` blobs
only, and only to the configured endpoint: `<AZURE_STORAGE_ACCOUNT>.blob.core.windows.net`, or the
`BlobEndpoint` of `AZURE_STORAGE_CONNECTION_STRING`, or `CPL_AZURE_ENDPOINT`. As with GDAL's
`/vsiaz/`, the account for the token comes from the configuration: `az://account/container/blob`
without `AZURE_STORAGE_ACCOUNT` is read without it. An account taken from the path must be an
account name (3 to 24 lowercase letters and digits): a name that would reach another host
(`az://host.example?x=/container/blob`, `az://user@host/...`) fails at open, before any request.

## HTTP settings

The GDAL variable is read when the terrio one is not set.

| Variable | GDAL equivalent | Default |
|---|---|---|
| `TERRIO_HTTP_TIMEOUT` (seconds, per request) | `GDAL_HTTP_TIMEOUT` | none |
| `TERRIO_HTTP_CONNECTTIMEOUT` (seconds) | `GDAL_HTTP_CONNECTTIMEOUT` | 30 |
| `TERRIO_HTTP_MAX_RETRY` | `GDAL_HTTP_MAX_RETRY` | 3 |
| `TERRIO_HTTP_RETRY_DELAY` (seconds, doubled each retry) | `GDAL_HTTP_RETRY_DELAY` | 0.5 |
| `TERRIO_HTTP_BLOCK_SIZE` (bytes) | `CPL_VSIL_CURL_CHUNK_SIZE` | 65536 |
| `TERRIO_HTTP_CACHE_SIZE` (bytes): the block cache of each open file, and the process-wide cache | `CPL_VSIL_CURL_CACHE_SIZE` | 67108864; in a process that can use less than 1 GiB (a cgroup's memory limit) the open files share an eighth of that memory, the files read least recently giving their blocks back first, and the process-wide cache has a quarter of that again |
| `TERRIO_HTTP_USERAGENT` | `GDAL_HTTP_USERAGENT` | `terrio/VERSION` |
| `TERRIO_HTTP_CAINFO` (additional PEM CA bundle) | `GDAL_HTTP_CAINFO` | none |
| `TERRIO_HTTP_UNSAFESSL=YES` (do not verify TLS certificates or hostnames; takes precedence over a CA bundle, and its connections and cached bytes never mix with verified ones) | `GDAL_HTTP_UNSAFESSL` | off |
| `TERRIO_HTTP_MULTIRANGE`: `PARALLEL` requests the byte runs of one read up to 8 at once (more when there are more runs and the file's fastest response took 4 ms or more, 24 over that in the whole process); `SERIAL` one after another; `SINGLE_GET` (one multipart request in GDAL, not supported) as `SERIAL`; any other value is `PARALLEL` | `GDAL_HTTP_MULTIRANGE` | `PARALLEL`; unset (or another value), a remote GeoParquet file's runs are not split into pieces (each is one request) while the file's fastest response took 150 ms or more |
| `TERRIO_HTTP_LOG=YES` (log each request) | `CPL_CURL_VERBOSE` | off |
| `TERRIO_JSON_MAX_SIZE` (bytes; `K`, `M`, `G` suffixes): the largest JSON document fetched whole | `CPL_JSON_MAX_SIZE` | 100 MB |

Transient errors (connection failures, HTTP 429, 500, 502, 503, 504) are retried with backoff.
For reads, a response's `Retry-After` (seconds or a date, at most 60 s) is the shortest wait before that retry.
Signatures and SAS tokens are hidden in logs and error messages.

Native HTTPS reads trust the compiled Mozilla roots by default. To add a private
or organization CA, set `TERRIO_HTTP_CAINFO` to a PEM certificate bundle. Its
certificates supplement the compiled roots, retaining Mozilla-applied name
constraints even when a public root is duplicated in the bundle. Certificate-chain
and hostname verification remain enabled. The CLI and MCP use the same native HTTP client.
Python can scope the setting to a read:

```python
import terrio.rio as rio

with rio.Env(TERRIO_HTTP_CAINFO="/absolute/path/to/organization-ca.pem"):
    with rio.open("https://data.example.org/elevation.tif") as dataset:
        values = dataset.read(1, window=((0, 128), (0, 128)))
```

`GDAL_HTTP_CAINFO` is an alias with the usual scoped-option precedence. Rust
callers can set `http::HttpOptions::ca_bundle` for an explicit client.

Missing, empty or malformed explicit bundle files refuse HTTPS rather than falling back to
default trust; plain HTTP is unaffected. Blank option values are treated as unset,
while an existing empty file is an error. Bundle paths must be absolute; a relative
path refuses HTTPS rather than depending on a mutable working directory. Bundles are read
when a connection pool is built, and different bundle paths isolate connections
and cached responses. HTTP and HTTPS CONNECT proxies are supported; SOCKS support
is not enabled for this connector.
To rotate a bundle in a running process, configure a new path; editing a file
does not reload existing pools, including a pool retaining a failed bundle load.
This option does not read `SSL_CERT_FILE`,
`SSL_CERT_DIR` or the system trust store. Browser/WebAssembly reads continue to
use the browser's TLS and trust configuration.

For servers with a certificate that cannot be verified (a self-signed test
server, say), `TERRIO_HTTP_UNSAFESSL=YES` disables certificate-chain and hostname
verification for terrio's HTTPS reads. Its alias is `GDAL_HTTP_UNSAFESSL`, which
GDAL maps to curl's `CURLOPT_SSL_VERIFYPEER=0` and `CURLOPT_SSL_VERIFYHOST=0`.
Handshake signatures are still validated. The option is off by default, takes
precedence over `TERRIO_HTTP_CAINFO`, and connections and cached bytes made under
it never mix with verified ones. **Warning:** with it set, any server can
impersonate any host, so only use it against servers you control.

### Servers with legacy TLS

Native HTTPS uses rustls, which speaks TLS 1.3, and TLS 1.2 with ECDHE key exchange and
AES-GCM or ChaCha20-Poly1305 cipher suites. It has no setting that lowers this, so some
servers that OpenSSL reaches cannot be read natively:

| The server needs | OpenSSL 3 | terrio's error says |
|---|---|---|
| TLS 1.0 or 1.1 | `SECLEVEL=0` | the server refused TLS 1.2 and 1.3 |
| CBC, static RSA or finite-field DHE cipher suites only | default | the server shares no cipher suite, or closed the connection during the TLS handshake |
| SHA-1 handshake signatures | `SECLEVEL=0` | the server shares no cipher suite |
| An RSA key shorter than 2048 bits | `SECLEVEL=1` | a signature of the server did not verify |
| A certificate chain signed with SHA-1 or MD5 | `SECLEVEL=0` | a certificate is signed with SHA-1 |

The last case alone can be read natively, with `TERRIO_HTTP_UNSAFESSL=YES`, which skips
certificate verification altogether (see the warning above). For the others, ask the server's
operator for TLS 1.2 or 1.3 with modern cipher suites, read the server through a
TLS-terminating proxy on a trusted network (a local `stunnel` or `nginx` that connects to the
server with OpenSSL and serves plain HTTP or modern TLS to terrio), or use a terrio built with
the `gdal` feature and a `GDAL:` path, whose curl and OpenSSL take their usual settings (an
`OPENSSL_CONF` file with `CipherString = DEFAULT@SECLEVEL=1`, say).

Redirects are followed, up to 10 of them. `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO` keeps the
requests of a read on the origin of its URL (scheme, host and port): a redirect to another origin
is refused before anything is sent there, by an error naming the option, and redirects within the
origin are still followed. Any other value does the same, except `YES` (`TRUE`, `ON`, `1`) and an
empty or blank value: these, and the option unset (the default), follow redirects to any origin.
S3 bucket-region discovery also obeys this rule: set `AWS_REGION` to the bucket's region
before opening a non-default-region bucket under `NO`, since changing from the global Amazon
endpoint to its regional host changes the origin.
The optional GDAL backend cannot enforce this policy for its opaque nested reads. While
origin-only redirects are selected, GDAL reads (including automatic fallbacks and explicit
`GDAL:` opens) are refused; native readers continue to work.
The option applies to every request a read sends: ranged reads, files and documents fetched
whole, listings of object stores, WFS and feature-service requests, and the token fetch that
signs STAC assets. It is read when a file is opened or fetched, from the environment (the CLI)
or, for the calling thread, from `terrio.rio.Env` or `config::push_scope`. A STAC link follows
`TERRIO_STAC_FOLLOW_CROSS_ORIGIN` ([STAC](#stac)); with `YES`, it follows redirects as a read
does, so this option keeps it on its origin too. OGC API Features requests stay on their origin
either way. In WebAssembly, `openUrl` sends its requests through the host's `fetch`, which
follows redirects itself; a `fetch` that refuses them (`redirect: "error"`) keeps reads on their
origin.

The first request of a remote file asks for its first 16,384 bytes, as GDAL's `/vsicurl/` does: a
file that is not what its name says (64 MiB of noise named `.tif`, say) is refused after them, not
downloaded. A feature-service query (`f=json`, `f=pjson`, `f=pbf` or `resultRecordCount=`) or a WFS
`GetFeature` URL is not requested at all when no allowed driver could read its answer: for a vector
open, when the list leaves out the ESRIJSON, ESRIPBF, GeoJSON and GML drivers (and GDAL, with the
`gdal` feature), and for `open` and `info`, every raster driver too. A remote `.json` or `.geojson`
document opened as a raster is identified by its first 32,768 bytes, as GDAL's STACTA and STACIT
drivers identify one: unless they show a STAC document, it is refused after them rather than fetched
whole to be read as GeoJSON. A remote file opened as a raster whose name points to no raster driver
(`x`, `x.bin`, `dir.json/x`, a vector file's name) or to a labelled raw raster, read with a `.hdr` a
remote file comes without (ENVI's `.dat`, `.bsq`, `.bip`; EHdr's `.bil`, `.flt`), is judged by its
first 16,384 bytes too: it is downloaded whole only when they show a format the whole read takes
under that name (PNG, JPEG, TIFF, HDF5, netCDF or GRIB named for no raster driver, or a Surfer 6
binary grid under either). Other documents and STAC items are refused after that probe (GDAL refuses
a document after 49,152 bytes). Whole-raster and generic dataset opens intentionally download the
complete extensionless image, including TIFF. For large remote TIFFs, use `open_raster(...,
lazy=True)` or `rio.open`: their window and overview reads work by range under any name. `info`
judges the names it reads by content alone the same way. The refusal, and the errors of a whole read
that follows, name the dataset as it was given, not its local copy. With
`TERRIO_WBRASTER_FALLBACK=YES` (for `info`, also `TERRIO_WBVECTOR_FALLBACK=YES`), a file named for
no driver is still downloaded whole, for their detection. Files read whole (PNG, JPEG, vector files)
are downloaded by range, and a server that ignores ranges is refused for a file more than ten times
the first request, as GDAL refuses it. What requests return is kept process-wide, as GDAL's
`/vsicurl/` cache keeps it, so a file opened again costs no request for the bytes already read;
entries are keyed by the URL and by the headers and credentials sent, so bytes fetched with a
credential are never returned to an open without it. Each entry records the file's validator (its
`ETag`, else its `Last-Modified` date): bytes received with another validator (or with one where the
parts held had none) replace the parts held, so an entry never holds parts of two versions of a
file, and a reader does not take a part of another version than the one it opened. A server that
sends a validator on some responses and none on others thus makes the parts held be dropped, and
fetched again, at each switch. As with GDAL's cache, an open of a file whose first bytes are cached
sends no request for them and so starts from the cached version; a remote GRIB open that then finds
another version while reading its headers opens the new one. The headers and credentials a file's
requests carry (path-specific options included) are read when it is opened, as GDAL's `/vsicurl/`
handle reads its options when it is created: an option changed while a file is open applies to the
next open, not to the open file's later reads. `terrio.clear_http_cache()` empties the cache (GDAL's
`VSICurlClearCache`).

A remote Zarr store's metadata documents (`zarr.json`, `.zmetadata`, `.zarray`, `.zattrs`,
`.zgroup`) are kept in the same cache, and so are the documents a store answers as missing (up to
1024 of them, the oldest dropped first): a store opened again requests its chunks, and no metadata,
until `clear_http_cache()` runs or the cache's size drops the document. As with GDAL, a store whose
metadata changed on its server (a consolidated `.zmetadata` rewritten, an array resized) is opened
as it was until the cache is cleared; a document found missing stays missing the same way, except
that an open that finds no Zarr metadata (a store not written yet), or whose lookup fails, keeps
none of its misses, so that the next open looks for the store again. A v2 store without consolidated
metadata keeps its misses as any other store, but for its `.zmetadata`, looked for again at each
open in case the store was being written; an array added later to such a store is found once a
`.zmetadata` lists it, or after the cache is cleared. An object written or deleted through terrio is
dropped from the cache, as GDAL does. The region of an S3 bucket learned from a redirect (when
`AWS_REGION` names another region, or none) is kept too, as GDAL keeps it, until the cache is
cleared, and used over `AWS_REGION` by the bucket's stores, STAC objects and single files (GeoTIFF
and other range reads) opened later: they send their requests to the regional endpoint from the
first, unless `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN` keeps their reads on their origin. A single file of
a bucket that has moved since is followed to its new region, which is kept instead. A 403 is kept as
missing only for a request that sends no credentials; a failed request, and a document whose body is
not JSON, are not kept. Documents are not kept under a STAC asset read policy, nor when a response
came from another origin than the store's URL. Unlike a GeoTIFF's cached header, which a later range
request to the same URL checks against its validator, a store's metadata is never requested again to
compare: its chunks are read as they are on the server, whatever the cached metadata says, until
`clear_http_cache()` runs.

Bodies fetched whole are capped: a JSON document at `CPL_JSON_MAX_SIZE` (GDAL's 100 MB), a page of
an object store's listing (remote Zarr groups) at 64 MiB, a STAC signing token response at 64 KiB.
A larger `.json` or `.geojson` file that starts as a JSON object and shows no STAC in its first
64 KiB is copied whole to the temporary directory and opened from there, unless the option is set:
the limit it sets then applies to every JSON document.

## Decoded block cache

Native parallel TIFF reads also retain spare decoders so that later windows avoid rereading
their chunk tables. This is separate from the decoded block cache. All readers share a
256 MiB spare-decoder budget by default. Set `TERRIO_TIFF_SPARE_CACHEMAX` before the first
window read to change it (bytes, optional `K`, `M`, or `G` suffixes); `0` disables spare
retention. Invalid values use the default. This process-wide setting ignores thread-local
`terrio.rio.Env` options. A larger budget can avoid repeatedly reopening decoders when several
large rasters are read in turn, at the cost of retaining more memory.

Positive budgets retain one reader's own spares even when they alone exceed the budget,
up to one per worker thread. Idle decoders of other readers are evicted least recently used
first. Each spare is charged for its chunk tables, retained JPEG coding tables and a fixed
16 KiB overhead. Accounting uses loaded directory metadata without copying or rereading
the JPEG table payload. Active decoders, the reader's primary decoder, archive buffers and other allocations
are outside this budget; it does not cap total process memory. An uncountable decoder is
dropped rather than retained without its chunk tables being charged.

The decoded tiles and strips of lazy GeoTIFF and COG reads, remote or local, are kept in memory
process-wide, as GDAL's block cache keeps the blocks it decodes. A window read again decodes only
the chunks no longer in the cache: the least recently used are dropped first when the cache is
full, a chunk larger than the cache is never kept, and a size of 0 keeps none. A read of a whole
image of more than one chunk (the full resolution or an overview) in all its bands in order, or in
any of them when each band is stored in its own plane, keeps none of its chunks, whatever the
thread count and codec, as GDAL 3.13.3's multi-threaded read of a whole image
(`GDAL_NUM_THREADS` above 1, for the codecs it decodes in threads) skips its block cache: the
returned array already holds the pixels, and the cache would double the read's memory. A second
whole read decodes the image again. 8-bit CMYK images, which GDAL reads through their RGBA bands,
keep their chunks.

Lazy Zarr reads keep, in the same cache, the decoded chunks (or inner chunks of a shard) that a
window covers only in part: those along its edges, which an adjacent tile of a grid shares (and,
when a chunk holds several bands and the read asks for some of them, every chunk it reads). A later
window of the same open array places them from memory, without fetching or decoding them again. An
open array (each level of a multiscale store is one) keeps at most 16 MiB of chunks, or a quarter of
the cache (`TERRIO_CACHEMAX` or `GDAL_CACHEMAX`) when that is more, dropping its least recently used
first: under the default 64 MiB, 16 MiB; under 512 MiB, 128 MiB. A cache size of 0 keeps none. A
read keeps none of the chunks it covers whole (a later window overlapping such chunks reads them
again), and a read whose decoded values take more than a quarter of the array's share (or of the
cache, when smaller) keeps none at all (a decimated read: the values of the window it
samples): the largest reads, such as that of a whole array, add nothing to the cache. The arrays
open at once of one array in a local directory (a dataset per thread) share what they keep, and
that share: a chunk one decoded is placed from memory by the others, and the chunks go with the last
of them. A chunk is kept with the identity, size and change and modification times of its file
(its length and modification time elsewhere than on Unix) and placed only while the file has them:
a chunk rewritten since is read anew by the others, as is a shard's index. An array places the
chunks it kept itself as it read them, as when it is the only one open. A chunk kept from a file
whose newest time is less than 2 seconds before the read is not shared: the others read it from the
file, so that a rewrite of the same size within a tick of the file system's
clock (a few milliseconds on the common ones, up to 2 seconds on others) cannot leave them a chunk
served from memory. A file system whose clock differs from the reader's by more than that (a
network share) weakens the
guarantee by the difference. Arrays of a store in memory or a remote store keep their own, as
before.

Lazy GRIB reads keep the bands they decode in the same cache, alongside the decoded chunks of other
formats and files: they all make room for one another, the least recently used first. A read shares
the cache equally among the bands it asks for. Of each band it decodes, a read keeps the rows it
needs and as many of those after them (then before them) as its share holds, decoded and in one
piece: as Float32 (4 bytes a point) when each value of the rows it would keep is one, as the values
of most GRIB2 fields are (a unit conversion, `GRIB_NORMALIZE_UNITS`, for one, makes others), else as
Float64 (8 bytes); the whole band when its values, with the small overhead the cache counts for each
chunk, fit. A read that needs none of a band's rows, as a window below a grid shorter than the dataset
does, keeps none. A later read of rows the cache still holds decodes nothing; a read of rows it no
longer holds decodes the band again. That happens to any band once later reads have taken its place
in the cache, and, read window by window, to a band whose values, or those of the bands one read
asks for together, exceed `TERRIO_CACHEMAX`. With the default 64 MiB, three 2048 x 2048 fields of
Float32 values (16 MiB each) read together as 512 x 512 windows by one reader are each decoded once;
a 7200 x 3601 field of Float64 values (198 MiB) read as 512 x 512 windows is decoded 4 times in rows
of windows and 60 times in columns, and the four 3600 x 1801 fields of Float64 values (50 MiB each)
of a file read together, 16 and 128 times; read one after the other, with nothing else read
meanwhile, each is decoded once. A `TERRIO_CACHEMAX` larger than those values keeps them whole.

| Variable | GDAL equivalent | Default |
|---|---|---|
| `TERRIO_CACHEMAX` (bytes; `K`, `M`, `G` suffixes; 0 turns the cache off) | `GDAL_CACHEMAX` (a plain integer below 100000 is megabytes; a `%` value is ignored) | 64 MiB |

The size is read from the process environment at first use. Options set for one thread (Python's
`terrio.rio.Env`) do not change it.

`terrio::block_cache::set_max_bytes` and `clear` change the size and empty the cache at run time.
The chunks belong to the open reader that decoded them. On Unix, a local GRIB file's bands belong to
the version of the file read (its device, inode, size, and modification and change times) and to how
its values are decoded (`GRIB_NORMALIZE_UNITS`): the readers of that version open at once (such as
those Python opens to read a raster from several threads) share them until the last is closed, once
the file has gone unchanged for 2 seconds. A reader opened sooner after a change keeps its bands to
itself, since a second change within the same tick of the file's timestamps would leave its version
as it was. A reader that misses a band another reader of the file is decoding to keep whole waits
for it (30 seconds at most in all for one read) and reads it from the cache, rather than decode it
too; a reader on a thread of a rayon pool decodes it itself. A band counts as kept whole when its
share holds it as Float32 if its values are expected to be (a GRIB2 field whose units are not
converted), else as Float64; a reader that waited for a band then kept in part (values expected to
be Float32 that were not) decodes it itself when it needs other rows. A band a read keeps only in
part (larger than its share of the cache) is neither waited for nor shared that way: each reader
that needs rows the cache does not hold decodes it. The open readers of a remote GRIB file share its
bands in the same way when their requests carry the same credentials, headers and TLS settings (as
the HTTP cache above keys a file), the file has the same length and the same validator (its `ETag`,
else its `Last-Modified` date, as each open saw it), and `terrio::http::clear_cache` did not run
between their opens or during one. A reader keeps its own bands from then on if, at open or later, a
response it fetched came from another origin than the file's (a redirect), or a request it made
carried other credentials, headers or TLS settings than its open's (path-specific options, read anew
for each band fetched, changed), or if it reads under a STAC asset read policy. It shares none of
the bands it fetched in that state. A read of a shared band runs the consent check a read of the
file's cached bytes runs. Of N threads, each with its own dataset of a remote file, one fetches and
decodes a band the others then read from the cache. A remote GRIB file replaced on its server while
its readers are open is another version once a response shows its new validator: a reader whose open
received the new version shares no band with the readers of the original, and each band request of a
reader carries the validator its open saw (in `If-Range` when it is a strong `ETag`, otherwise
compared with the response's), so that a band read after the replacement fails with an error saying
the file changed rather than being decoded under the original's header. Open the file again to read
the new version. Validators are compared only for responses from the file's own origin, and an
`ETag` is never compared with a date. A whole file sent in answer to `If-Range` without the tag sent
is taken as a change too, so a proxy that strips the `ETag` from such responses makes band reads
fail. An open that takes all its headers from the HTTP cache above sends no request, so it opens the
cached version and shares its bands with the original's readers until a band request finds the
change; `terrio::http::clear_cache` makes the next open fetch fresh headers. A server that sends
neither an `ETag` nor a `Last-Modified` date gives nothing to compare: its readers of a file of the
same length share bands across a replacement until the cache is cleared or the last reader of the
original closes. When another file is renamed over a local file's path, an open reader goes on
reading the original and a reader opened afterwards reads the replacement. A file changed in place
is not snapshotted: a read may combine cached chunks of the old pixels with chunks decoded from the
new ones. A GRIB reader opened after the change is not given bands of the old bytes, unless the
file's times come from a network file system's server whose clock is more than 2 seconds behind the
reader's. So close its readers before changing it in place and open them again afterwards. A remote
file opened again decodes its chunks anew (but for the bands of a remote GRIB file another open
reader shares, above), from the bytes the HTTP cache above may still hold for its URL:
`terrio::http::clear_cache` (Python: `terrio.clear_http_cache()`) drops them.

## Allowed drivers

`TERRIO_ALLOWED_DRIVERS` limits the drivers datasets may be opened with, for files you do not trust:

- **Value.** A comma-separated list of driver names, in any case (`GTiff`, `gtiff`), where
  `JP2OpenJPEG`, `JPEG2000`, `JP2KAK`, `JP2ECW` and `JP2MRSID` all name `JP2`. Unset, it restricts
  nothing. Set but empty or blank, or to bytes that are not UTF-8, it allows no driver.
- **Scope.** It applies to every kind of dataset, rasters, vectors and point clouds alike.
- **Writes and appends.** The list restricts readers, not output encoders. Writing a new dataset
  does not require its output driver to be allowed. An EPT append reads the existing dataset and
  its tiles: EPT and, for LASzip tiles, LAZ must be allowed before locking the dataset or recovering
  an interrupted update, including the codecs declared by committed staged metadata. Direct
  GeoPackage encoder writes, including vector `convert --append`, do not consult the reader list.
  That encoder updates SQLite tables directly, without opening the target through a Terrio dataset
  reader. EPT append uses Terrio readers to inspect existing tiles, so the reader policy applies.
  Operations that open the existing GeoPackage to rewrite it (`repack`, layer renames and
  `edit_in_place`) do check the vector list. The list is not a filesystem write policy.
- **With `set_allowed_drivers`.** When a list is also set with
  `terrio::formats::set_allowed_drivers` (Python: `terrio.set_allowed_drivers`), a driver must be
  in both. That function keeps a list for each kind, rasters, vectors and point clouds, and a list
  set without a kind applies to all three.
- **Set for one thread** (Python's `terrio.rio.Env`, `terrio::config::push_scope`), it only narrows
  the list outside the scope, the environment's and an outer scope's: the scope allows the drivers
  both name. A scope that unsets the option leaves the list outside in force. The environment's
  list applies even when it is set after the scope. Zonal statistics applies the calling
  thread's scoped options when it opens and reads raster paths on helper threads. A read of an
  EPT point cloud applies them when it fetches and reads the nodes.

`terrio::formats::allowed_drivers` (Python: `terrio.allowed_drivers()`) gives the drivers allowed on
the calling thread.

## Declared sizes

A file of a few hundred kilobytes can declare gigabytes of pixels. For files you do not trust,
these options bound what a raster may declare; a raster that declares more is refused when it is
opened, with a resource error (Python's `ResourceLimitError`) naming the option:

| Variable | Refuses a raster declaring more than | Default |
|---|---|---|
| `TERRIO_MAX_DECLARED_BYTES` | this many bytes of pixels (width x height x bands x bytes per sample) | unset |
| `TERRIO_MAX_BANDS` | this many bands | unset |

Each is a positive integer, set in the environment or for one thread (Python's `terrio.rio.Env`,
`terrio::config::push_scope`), where it applies instead of the environment's value. See
[Rasters](formats.md#rasters) for the opens that apply them and the readers that refuse a raster
only once read.

CLI commands use these process-environment settings rather than per-command flags,
so one policy applies to every raster-opening operation. For example:

```sh
TERRIO_MAX_DECLARED_BYTES=1073741824 TERRIO_MAX_BANDS=64 terrio info dem.tif
```

For MCP, put the same variables in the server process's environment (the `env` entry
in the client's server configuration), or export them before starting the server.
They apply to every tool call handled by that server; individual tool arguments do
not expose separate limit settings.

## Managing files

`terrio vsi` lists, copies, synchronizes, moves and deletes files on these locations and in
`/vsimem/` and tar archives (`/vsitar/`), as `gdal vsi` does: S3 objects are written with signed
requests (single `PUT`s up to 5 GiB, in parts above, server-side copies within S3), Azure blobs with a SAS token;
Google Cloud Storage and plain HTTP servers are read only. Write redirects stay on the
same origin (scheme, host and port); a redirect to another origin is refused before
forwarding the body or signing another request. S3 bucket-region discovery still uses
the store’s own endpoint. See [vsi](cli.md#vsi).

```sh
terrio vsi list -lR s3://bucket/prefix
terrio vsi sync -r --strategy ETag local_dir/ s3://bucket/prefix
```

## Remote VRT definitions

Direct remote VRT opens retain at most 64 MiB of XML, including decompressed
archive members. Direct HTTP document redirects set the base for relative sources;
the policy retains the caller-selected origin and cloud provider context. A remote
VRT cannot name local files. Sources that use ambient cloud credentials require
`TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES`,
the same opt-in as remote STAC assets. Public HTTP sources and ordinary same-origin
HTTP authentication remain supported. Crossing origins during a redirect chain
revokes the same-origin authentication exemption, even if the chain returns to its
starting origin. The source policy stays attached to the lazy raster through later
window, overview and mask reads. Local VRTs retain their
filesystem source resolution. Remote VRT errors are terminal, including unsupported
VRT features: the optional GDAL backend does not retry them with an opaque source
parser. This also applies to VRT content under extensionless or misleading remote
names. An XML prefix whose root cannot be identified within the bounded inspection
is conservatively refused by the fallback. An unavailable remote or archive-member
prefix also prevents an opaque retry, even for an otherwise eligible non-VRT
format or a directory-like archive member: a successful prefix read is required
to exclude VRT content. Use a `.vrt` filename for native remote
VRT reads; URL queries and fragments do not affect filename recognition.
Named VRTs also keep this reader under STAC-looking `/collections/` or `/search`
paths. VRT content discovered while probing a remote JSON document is refused
before any file-enabled byte fallback; use a `.vrt` location to read its sources.
Remote XML whose encoding or structure cannot be inspected safely is also refused
by this probe, including non-VRT XML with an unsupported encoding label.
