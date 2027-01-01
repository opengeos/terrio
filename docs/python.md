# Python

Python bindings for [terrio](https://github.com/opengeos/terrio): read, write, convert and
reproject geospatial rasters and vector datasets in Rust, without installing GDAL. Wheels need
only NumPy (and the small `affine` package).

```sh
pip install terrio
```

The [quickstart notebook](notebooks.md) runs these functions on real data, in Google Colab or locally.

Coming from rasterio? `import terrio.rio as rasterio` runs typical rasterio scripts unchanged: see
[Coming from rasterio](rasterio.md). `terrio.compat.install()` goes further: `import rasterio`,
`rioxarray` and `pyogrio` then resolve to `terrio.rio`, `terrio.xarray` and `terrio.pyogrio`.

Working with xarray? `terrio.xarray.open_rasterio` (or `xr.open_dataset(path, engine="terrio")`)
opens rasters lazily as DataArrays, as rioxarray does, and the `.terrio` accessor has rioxarray's
`.rio` methods (`clip`, `reproject`, `to_raster`...): see [xarray](xarray.md).

## Rasters

```python
import terrio

dem = terrio.open_raster("dem.tif")
dem.width, dem.height, dem.count, dem.dtype  # dtype is a NumPy name: "float32", "uint8"...
dem.crs, dem.transform, dem.bounds, dem.nodata
elevation = dem.read(1)  # numpy array (rows, cols) of the raster's own dtype
everything = dem.read()  # (bands, rows, cols)

# GeoTIFFs and COGs, local or remote, can be read by window: only the tiles a window needs are
# decoded, and fetched with HTTP range requests.
cog = terrio.open_raster("https://example.com/cog.tif", lazy=True)
cog.overviews  # [(width, height), ...] of the overviews, largest first
tile = cog.read(1, window=(1024, 1024, 512, 512))  # (col_off, row_off, width, height)
thumb = cog.read(overview=2)
# An output of another size, as GDAL's RasterIO (gdal_translate -outsize, rasterio's out_shape)
# reads it: from the overview it chooses, so only that overview's tiles are fetched.
small = cog.read_resampled((512, 512), resampling="average")  # size is (width, height)
masks = cog.read_resampled_masks((512, 512), resampling="average")  # 0 invalid, 255 valid
pixels, valid = cog.read_resampled_with_masks((512, 512), resampling="average")  # both at once
part = cog.read_resampled((256, 256), band=1, window=(100.5, 200.25, 4096, 4096), overview="AUTO-1")
# PMTiles and MBTiles raster tiles too: zoom levels are overviews (PMTiles read in place).
tiles = terrio.open_raster("https://example.com/tiles.pmtiles", lazy=True)
# JPEG 2000 (Sentinel-2 bands) too: resolution levels are overviews, windows decode their tiles.
b04 = terrio.open_raster("T10SEG_20240630T185919_B04.jp2", lazy=True)
patch = b04.read(1, window=(2000, 6000, 1024, 1024))
# A VRT too: it has its first source's overviews, each read from its sources' own (see
# cli.md#serialized-virtual-rasters).
mosaic = terrio.open_raster("mosaic.vrt", lazy=True)
preview = mosaic.read_resampled((512, 512), resampling="average")
mask = terrio.open_raster("masked.tif").read_mask()  # a GeoTIFF's internal mask, or None; lazy or not

# A GeoTIFF larger than memory, written in rows (band after band, from the top).
w = terrio.GeoTiffWriter("big.tif", 100000, 80000, 1, "uint16", transform, crs="EPSG:32610",
                         compress="DEFLATE", tile_size=512, mask=True)
for rows, valid in row_blocks:  # (1, n, 100000) uint16 and (n, 100000) uint8 arrays
    w.write(rows, valid)
w.close()

out = terrio.Raster.from_array(elevation * 3.28084, dem.transform, crs=dem.crs, nodata=dem.nodata)
out.write("dem_feet.tif", compress="DEFLATE")
out.write("dem_feet_cog.tif", driver="COG")
out.write("dem.zarr", options={"FORMAT": "ZARR_V3", "GEOREFERENCING_CONVENTION": "SPATIAL_PROJ"})  # GeoZarr

# STAC: a mosaic of an asset over a search's items (or an item's asset, 'STAC:"item.json":red'), read by window.
red = terrio.open_raster('STACIT:"https://earth-search.aws.element84.com/v1/search?collections=sentinel-2-l2a&bbox=-105.05,40.5,-104.95,40.6&datetime=2023-07-05":asset=red', lazy=True)
terrio.open_raster("landsat.tif").write("landsat.pmtiles")  # Byte rasters as tiles (or .mbtiles)
```

`Raster.from_array` declares a nodata value only when you pass `nodata`. NaN in float data is a pixel value; it is nodata only with `nodata=float("nan")`. A value the dtype cannot hold (-9999 or 1.5 on `uint8`), or, on an integer dtype, an integer that a 64-bit float cannot hold exactly (other than the largest `int64` and `uint64`, which work), gives a `UserWarning`, and the raster has no nodata value: integers are not clamped or rounded. On `float32` the nearest float32 is declared, as that is what the pixels hold: 0.1 becomes 0.10000000149011612. `terrio.rio` and `terrio.xarray` preserve their dataset's declared nodata value as given, without dropping out-of-range values or rounding float32.

Complex GeoTIFF/COG writes accept NumPy `complex64` and `complex128` through
`terrio.rio.open`, `Raster.from_array`, and the row writers. Each complex band remains
one TIFF band, with paired real and imaginary components. `terrio.rio.shutil.copy`
preserves CInt16 and CInt32 sample types as well; its CInt32 copy reads precise
components before the normal rasterio-compatible `complex64` conversion can round them.
For explicit integer-complex output, use `dtype="complex_int16"` in `terrio.rio`, or
`Raster.from_array(array, transform, complex_dtype="CInt16")` / `"CInt32"`.
Integer components are rounded and saturated, as GDAL 3.13.3 converts them.
`raster.read(out_dtype="complex128")` (and `np.asarray(raster, dtype="complex128")`)
preserves every Int32 component on direct `Raster` and `terrio.rio` dataset reads;
the default complex dtype remains compatible with rasterio. `WarpedVRT` currently
does not support complex working dtypes, so this guarantee does not cover VRT reads.
Converting CInt32 to `float64` or a 32-bit-or-wider integer output reads the components
without a float32 intermediate. Unsigned outputs preserve exactly representable positive
components; their final signed-to-unsigned conversion follows the existing cast policy.
A narrower real dtype, such as `float32`, first passes through complex64, which can round Int32 components above 2^24. Use
`raster.read(out_dtype="complex128").real` to retain exact real components of any type.
Updates retain the physical complex sample type. Integer-complex writers keep components in complex128 buffers, so CInt16 output rounds
once from the input precision and CInt32 output retains every integer component. Memory,
spill-file selection and slab accounting include their 16 bytes per complex sample.
`Raster.from_array` retains a native component buffer in addition to the input array;
a non-contiguous complex input also needs a contiguous NumPy copy during construction.
These constructor copies are not admitted against the read working-memory limit.
Complex `terrio.rio` reads support unresampled windows and nearest-neighbour resampling;
other interpolation methods compute real and imaginary components separately. Their complex
results have not been validated against GDAL.
Complex output supports NONE, LZW, DEFLATE, PACKBITS and ZSTD compression.

## Vector data

```python
ds = terrio.open_vector("countries.gpkg")  # or .shp, .geojson, .fgb, .parquet, .xlsx, .dxf, .dwg, .city.json, .citygml, .kml, .zip, WFS:, OAPIF:...
layer = ds.layers[0]  # also ds["countries"]
layer.name, layer.crs, layer.geometry_type, layer.fields, len(layer), layer.bounds
collection = layer.to_geojson()  # a GeoJSON FeatureCollection dict
wkb = layer.to_wkb()  # one WKB geometry per feature
columns = layer.columns()  # attribute values by field
gdf = layer.to_geopandas()  # with geopandas installed

terrio.write_vector(layer.to_crs("EPSG:3857"), "countries_3857.fgb")
terrio.write_vector(collection, "countries.geojson")  # GeoJSON dicts, GeoDataFrames, Arrow...

# GeoPackages (and GeoParquet files) are read by bounding box through their spatial index.
europe = terrio.open_vector("counties.gpkg", bbox=(-10, 35, 30, 60))
# Existing GeoPackages are updated: features appended to a layer (new ids, R-tree, extent and
# feature count updated, as GDAL does), layers replaced or added, other tables kept.
terrio.write_vector(layer, "world.gpkg", append=True)
terrio.convert("more.shp", "world.gpkg", nln="countries", overwrite=True)
```

Use `preserve_fid=True` on `write_vector`, `convert`, `Layer.write`,
`Layer.to_bytes` or `VectorDataset.write` to use feature IDs as GeoPackage
primary keys, including IDs substituted by a reader. Conflicting key attributes and
duplicate IDs raise an error. See the [GeoPackage write options](rust.md#writing)
for GeoJSON limitations, precedence and signed IDs. A field named as the primary key column
(`fid`, ignoring case) that is not an integer field with unique, non-null values raises
`InvalidArgumentError`, as GDAL refuses it; `options={"FID": "gpkg_fid"}` names the key column
otherwise and keeps the field.

The GeoPackage is changed in place, as SQLite changes it: only the pages that change are written (new
rows, R-tree nodes, the tables describing the layer), in a transaction protected by a rollback
journal, so appending to a large GeoPackage costs about as much as the features appended, and a
process stopped in the middle leaves the file as it was (SQLite, GDAL and terrio play the journal
back).

Driver open options go in `options` on `open_vector` and `info`, by their GDAL names, as `terrio
convert --oo` takes them (`HEADERS`, `FIELD_TYPES`, `HEADER_ROWS`, `FIRST_ROW` and `RANGE` for XLSX;
`X_POSSIBLE_NAMES` and `Y_POSSIBLE_NAMES` for CSV and XLSX; `ZOOM_LEVEL` and `CLIP` for vector tiles;
`WFS_*`; `SWAP_COORDINATES`, `INVERT_AXIS_ORDER_IF_LAT_LONG`, `GML_FIELDTYPES` and `XSD` for GML,
see [GML open options](formats.md#gml-open-options); and `DATETIME`, `CRS`, `PAGE_SIZE`,
`IGNORE_SCHEMA` and `OAPIF_*` limits for OAPIF);
`write_vector`, `Layer.write`, `Layer.to_bytes`, `VectorDataset.write` and `convert` take
`cityjson_version`, `citygml_version` and `citygml_lod0_surface` for CityJSON and CityGML writes,
and layer creation options in `options`, by their GDAL names, as `terrio convert --lco` takes
them (`GEOMETRY`, `SEPARATOR` for CSV; `RFC7946`, `ID_FIELD`, `ID_TYPE` for GeoJSON;
`GEOMETRY`, `HEADER_STYLE`, `FREEZE_HEADER`, `AUTOFILTER`, `COLUMN_WIDTH` and the date formats
for XLSX; `FID`, the primary key column, for GeoPackage; `SRSNAME_FORMAT` and `COMPOUND_CURVE` for GML; `COMPRESSION`, `COMPRESSION_LEVEL` and
`ROW_GROUP_SIZE`, `GEOMETRY_ENCODING`, `SORT_BY_BBOX`, `GEOMETRY_NAME`, `WRITE_COVERING_BBOX`, `COVERING_BBOX_NAME`, `USE_PARQUET_GEO_TYPES` and `GEOPARQUET_VERSION` for GeoParquet; `SPATIAL_INDEX`, `TITLE` and `DESCRIPTION` for FlatGeobuf;
`MINZOOM`, `MAXZOOM`, `EXTENT`, `BUFFER`, `SIMPLIFICATION`... for vector tiles; see
[`--lco`](cli.md#convert)). A name no writer of the output takes, or a name given twice (names
are case-insensitive), raises `InvalidArgumentError`; as with `--lco`, outputs other than XLSX and
vector tiles accept both the CSV and the GeoJSON names, and each applies to its own format
only. On `convert`, `options` holds raster creation options for a raster input and layer
creation options for a vector input:

```python
layer.write("points.csv", options={"GEOMETRY": "AS_XY", "SEPARATOR": "SEMICOLON"})
terrio.convert("parcels.gpkg", "parcels.csv", options={"GEOMETRY": "AS_EWKT"})
```

HEC-RAS geometry and plan HDF files (the package is built with the `hecras` feature) read as
vector layers this way, with the results HEC-RAS stored joined by open options
(see [HEC-RAS](hecras.md)):

```python
plan = terrio.open_vector(
    "BaldEagleDamBrk.p03.hdf",
    layers=["mesh_cells", "cross_sections"],
    options={"CELL_SUMMARIES": "Maximum Water Surface", "XS_RESULTS": "Water Surface", "TIME_STEP": "12"},
)
terrio.info("BaldEagleDamBrk.p03.hdf", layers=["mesh_cells"], options={"CELL_ATTRIBUTES": "MINIMUM_ELEVATION"})
```

### Vector inputs

Every operation that takes vector data (`zonal_stats` zones, `warp`'s `cutline`, `rasterize`,
`clip_vector`, `pixel_info`'s `position_dataset`, `PointCloud.overlay`, the vector operations...)
takes it in any of these forms:

```python
"zones.gpkg"; pathlib.Path("zones.gpkg")        # a file (a URL only as str: pathlib mangles //)
layer; dataset; [layer1, layer2]                # terrio Layers and VectorDatasets
gdf; gdf.geometry; pyarrow_table                # GeoPandas objects, Arrow data (GeoArrow, WKB)
shapely.box(0, 0, 1, 1); [geom1, geom2]         # Shapely geometries, alone or in a sequence
{"type": "Polygon", ...}; '{"type": ...}'       # GeoJSON geometries, Features, FeatureCollections
"POLYGON ((0 0, 1 0, 1 1, 0 0))"                # WKT (or EWKT)
(0, 0, 1, 1)                                    # (xmin, ymin, xmax, ymax) bounds
```

A `str` is a path unless it has the shape of JSON (`{`, `[`) or WKT and is no existing file; text
of that shape that does not parse is an error naming both readings. Bounds out of order are put
in order with a warning: `xmin > xmax` longitudes cross the antimeridian (two boxes split at
±180°, as GeoJSON reads such a `bbox`), other values and `ymin > ymax` are swapped.

Files, Layers, GeoPandas objects and Arrow data carry their CRS; geometries given alone are in
EPSG:4326, as GeoJSON's are, unless the operation says otherwise (`clip_vector`'s `geometry`
takes WKT and Shapely geometries in the input's CRS).

### Layer selection

An empty `layers` request keeps all layers. Duplicate requests do not duplicate
output, and source order is retained. Every requested name must match; readers,
rendering and filtering report `no layer named NAME (layers: AVAILABLE)` for a
missing name. A file with exactly one layer also accepts the filename without its
extension, without renaming the layer. This alias is a Terrio extension to GDAL
3.13.3's layer-name lookup. Native GeoPackage table names remain case-insensitive.
For ZIP archives, selection uses the main dataset member's filename (for example,
`member` for `member.shp` inside `archive.zip`), rather than the archive's name.

HEC-RAS, WFS and OAPIF retain their driver-specific selection rules and error
messages. HEC-RAS requires stored layer names; it does not accept filename aliases.

The filename alias is available while opening a path. A `VectorDataset` or `Layer`
does not retain its source filename: use its actual layer names in subsequent
operations. For a file `map.geojson` containing one layer named `roads`:

```python
ds = terrio.open_vector("map.geojson", layers=["map"])  # selects roads
terrio.render("map.geojson", layers=["map"])           # filename alias works
terrio.render(ds, layers=["roads"])                   # actual name on a dataset
# terrio.render(ds, layers=["map"]) raises: no layer named map (layers: roads)
```

### pyogrio inputs

`terrio.pyogrio` accepts bytes, byte arrays, memory views and readable file objects for recognized
vector formats, including GeoPackage, FlatGeobuf, GeoParquet, GeoJSON and recognized XML formats
such as KML, GML, GPX and OSM. The core's byte identifiers choose the temporary filename; the
ordinary reader validates the dataset and applies the same driver restrictions as a named file.
Content without a recognizable signature, such as CSV, still needs a named file. For formats
whose layer name comes from the filename, such as GeoParquet, anonymous buffers use `data`.

```python
import io
from pathlib import Path
from terrio import pyogrio

data = Path("roads.gpkg").read_bytes()
frame = pyogrio.read_dataframe(io.BytesIO(data))
layers = pyogrio.list_layers("published.zip")  # dataset beside a README or license
```

Archives without a member use the core's main-dataset selection, so ancillary files do not hide
the dataset. Collections of root-level shapefiles still expose one layer per shapefile.
Datetime parsing preserves uniform UTC offsets, converts mixed offsets to UTC by default, and
preserves individual offsets with `mixed_offsets_as_utc=False`. Terrio does not change warning
filters during parsing on pandas 2 or 3; pandas can still manage its own warning filters.
Preserving individual offsets also accepts the ISO UTC suffix `Z` on Python 3.10.
When naive and timezone-aware strings appear together, the default treats naive
values as UTC before conversion. With `mixed_offsets_as_utc=False`, naive values
remain naive and aware values retain their offsets in the object column.

`read_dataframe` reads a field that holds lists (a GeoParquet list column such as an embedding, a
GeoJSON array) as one NumPy array per feature, of the type of the field: `int32`, `int64`,
`float32`, `float64` or strings, booleans as `int32`. A missing real is NaN, a missing list None.
`numpy.stack(frame["embedding"])` makes one matrix of lists of the same length.

### Streams

Layers larger than memory are read a chunk of features at a time with `terrio.open_stream`
(GeoPackage, FlatGeobuf, GeoParquet, Shapefile, GeoJSON, GeoJSONSeq and CSV; other formats are
read whole and handed out in chunks), and `terrio.convert` streams vector conversions between
those formats (GeoPackage outputs included), as the command line does:

```python
stream = terrio.open_stream("buildings.gpkg", "buildings", batch_size=100_000)
stream.name, stream.crs, stream.fields, stream.geometry_type
for chunk in stream:  # terrio.Layer chunks of at most 100,000 features
    gdf = chunk.to_geopandas()

for feature in terrio.iter_features("buildings.fgb"):  # GeoJSON-like dicts, one at a time
    print(feature["properties"])

# Arrow record batches, read as the consumer asks for them.
reader = pa.RecordBatchReader.from_stream(terrio.open_stream("buildings.parquet"))
for batch in reader:
    ...

terrio.convert("buildings.gpkg", "buildings.parquet", where="height > 10")  # in bounded memory
```

`bbox=(min_x, min_y, max_x, max_y)` reads only the features a GeoPackage's R-tree or a
GeoParquet file's bounding boxes find. The Arrow stream has the schema `Layer.to_arrow()` gives
(WKB geometries); a layer with date fields is read twice, once to choose their Arrow types.

`columns=[...]` keeps only those fields (the geometry is always read).

A GeoParquet stream's Arrow export hands out the record batches the file holds, without
converting them to features, so it is the fastest way to load GeoParquet into pyarrow, GeoPandas,
Polars or DuckDB. Its row groups are decoded in parallel as the consumer asks for batches, a
window at a time, and a URL is read by range requests: the footer, then only the column chunks of
the row groups the filter keeps.

```python
import geopandas
import pyarrow as pa

stream = terrio.open_stream("buildings.parquet", columns=["height"], bbox=(5.0, 45.0, 6.0, 46.0))
gdf = geopandas.GeoDataFrame.from_arrow(stream)
for batch in pa.RecordBatchReader.from_stream(terrio.open_stream("https://host/buildings.parquet")):
    ...
```

The columns keep the file's Arrow types (structs and lists included), as GDAL's Arrow stream
hands them out; the geometry columns are tagged as GeoArrow extension types (`geoarrow.wkb`, or
the file's native encoding) with their CRS, and the bounding-box covering column is left out
unless `columns` names it. Iterating the stream instead gives `Layer` chunks, whose struct
columns are flattened into `name.member` fields, as GDAL's features have them.

Python GeoParquet C-stream geometry fields also carry `terrio:geoarrow:metadata`, a
JSON copy of the validated GeoArrow extension metadata. It preserves the accepted,
null or rejected CRS decision when a registered PyArrow type consumes the standard
extension keys without exposing that metadata again. Terrio constructs this key
from its validated output schema; uploaded field metadata cannot supply the decision.
The pyogrio adapter prefers standard metadata, then this key, then the registered
type's serializer. Consumers that save the stream schema may retain the key in their
output. Ordinary `Layer` and `Layer.to_arrow()` exports do not add it.

### NumPy arrays

`Layer.from_arrays` makes a layer from coordinates and offsets in NumPy arrays, without Arrow, GeoPandas
or Shapely. Every function that takes vector data takes the layer:

```python
# Triangles: coordinates of shape (n, 3, 2), and a value for each.
layer = terrio.Layer.from_arrays(triangles, fields={"k": np.arange(len(triangles))}, crs="EPSG:2056")
top = terrio.rasterize(layer, attribute="k", te=bounds, ts=(1250, 1250), ot="Int32", nodata=-1)

# Polygons of any size: coordinates of shape (n, 2); ring i is coords[offsets[i]:offsets[i + 1]].
layer = terrio.Layer.from_arrays(coords, offsets, fields={"name": names, "height": heights})

# With holes: polygon i has the rings polygons[i]:polygons[i + 1], its exterior first.
layer = terrio.Layer.from_arrays(coords, (rings, polygons))

# What shapely.to_ragged_array returns.
kind, coords, offsets = shapely.to_ragged_array(geometries)
layer = terrio.Layer.from_arrays(coords, offsets, geometry_type=kind.name)
```

The offsets start at 0 and end at the number of coordinates (or rings, or polygons), so `n` parts take
`n + 1` of them; others are refused. `geometry_type` also takes `"Point"`, `"LineString"`,
`"MultiPoint"` and `"MultiLineString"`. Rings may be closed or not, and a third column gives heights.
Points with both X and Y set to NaN keep their row and fields with a null geometry.
Fields are arrays of integers, reals, booleans or text; masked values become null. In Rust,
`terrio::vector::ragged::geometries_from_ragged` makes the geometries.

### Arrow

Layers convert to and from [Apache Arrow](https://arrow.apache.org) through the
[Arrow PyCapsule interface](https://arrow.apache.org/docs/format/CDataInterface/PyCapsuleInterface.html),
so pyarrow, GeoPandas, Polars, DuckDB and GDAL exchange them without copying through Python and
terrio needs none of them:

```python
table = layer.to_arrow()  # a terrio.ArrowTable
pyarrow_table = pa.table(table)  # or table.to_pyarrow(); pa.table(layer) works too
gdf = geopandas.GeoDataFrame.from_arrow(table)  # geometries and CRS included
df = polars.DataFrame(table)

native = layer.to_arrow(geometry_encoding="geoarrow")  # geoarrow.multipolygon...
interleaved = layer.to_arrow(geometry_encoding="geoarrow", coordinates="interleaved")

layer = terrio.from_arrow(pyarrow_table)  # also GeoDataFrame.to_arrow(), Polars, record batches
layer = terrio.from_arrow(gdal_layer)  # an osgeo.ogr.Layer exports its Arrow stream
terrio.write_vector(pyarrow_table, "out.gpkg", layer_name="countries")
```

The attributes become typed columns (integers as `int64`, reals as `double`, `bool`, `string`,
`binary`, dates as `date32`, date-times as millisecond timestamps, UTC when they have time zones)
and the geometries a [GeoArrow](https://geoarrow.org) column: ISO WKB (`geoarrow.wkb`) by default,
which holds any geometry (including Z and M dimensions; absent Z or M ordinates within a
mixed-dimension geometry are written as `0.0`), or the native encodings for layers of one geometry
type (a type and its multi-part form are written as the multi-part form). The CRS is in the
column's metadata, as
PROJJSON. On import, the geometry column is found by its GeoArrow metadata (WKB, WKT or native),
GDAL's `ogc.wkb`, GeoParquet `geo` metadata (as `pyarrow.parquet` keeps it), or a binary column
named `geometry` or `wkb_geometry`; struct columns are flattened and lists become JSON, as in GDAL.

A GeoDataFrame given to `write_vector`, or to another function that takes vector data, goes through
Arrow too, with GeoPandas 1.0 or later and pyarrow. Its index becomes a column when GeoPandas'
`to_file` writes it: when it has a name or does not hold integers; a named index whose name matches
a column with different values is refused. A frame with a column of dicts or of mixed types goes
through its `__geo_interface__`; several geometry columns, and columns of times, durations or
periods, are refused. GeoParquet output takes dicts, times, durations and periods too:
`write_vector` writes the columns of a GeoDataFrame or of Arrow data to a GeoParquet file with the
types they have: lists such as embeddings, single-precision reals, small integers, categories,
decimals, structs, times and time zones, which a `Layer`'s fields do not hold. With `SORT_BY_BBOX`,
top-level categories (dictionaries) with 8- or 16-bit keys are written with `Int32` keys, keeping
their values while widening the key type. The columns go through a `Layer`, as for the other
formats (losing their Arrow types), when the file is appended to, when overwriting an existing file
that cannot be replaced safely (such as a nonempty hard-linked file), when `SORT_BY_BBOX` meets an
8- or 16-bit dictionary nested inside a list or struct, or when a column is a `date64`, has a type
Parquet does not store, has no name, or shares the name of another column.

`scripts/compare_arrow_with_gdal.py` checks both directions on real files against GDAL's Arrow
streams (`ogr.Layer.GetArrowStreamAsPyArrow`, `ogr.Layer.WriteArrow`), pyarrow and GeoPandas:
geometries are WKB-identical and attribute values equal.

### Vector datasets

```python
merged = terrio.concat(["countries.gpkg", "us_counties.gpkg"], "merged.gpkg", mode="single",
                       source_layer_field_name="source", dst_crs="EPSG:3857")
files = terrio.partition("counties.gpkg", "out", ["STATE"], feature_limit=1000)  # paths written
typed = terrio.set_field_type("countries.gpkg", "Integer64", field_name="POP_EST")
points = terrio.make_point("trace.csv", "longitude", "latitude", crs="EPSG:4326")  # a Layer
schema = terrio.export_schema("countries.gpkg")  # the OGR_SCHEMA dict
terrio.create_vector("empty.gpkg", schema=schema)
terrio.create_vector("sites.gpkg", output_layer="sites", geometry_type="POINT", crs="EPSG:4326",
                     fields=["name:STRING(80)", "visits:INTEGER"])
```

These are `terrio concat`, `partition`, `set-field-type`, `make-point`, `export-schema` and
`create` (GDAL's `gdal vector` commands of the same names); sources are paths or vector data in
memory (`VectorDataset`, `Layer`, lists of layers, GeoJSON). `concat` returns the layers it joins,
so it holds them in memory; to join large files, `terrio.concat(files, "all.parquet", mode="single",
load=False)` returns `None` and writes them a part at a time, as the command does when the output is
one layer, every source is a local non-OSM file (not `/vsi*` or in-memory data), and the formats
can be read and written as a stream (otherwise the sources are read whole). Conversion
warnings are issued as `UserWarning`s. See [Vector datasets](cli.md#vector-datasets) for the options, GDAL's rules
and the differences. Filesystem `partition` is unavailable in Pyodide;
the remaining imported APIs remain available.

#### Renaming and updating vector datasets

`rename_layer`, `edit_vector` and `update_vector` accept the same vector sources as
`concat`. They return a new `VectorDataset` for memory inputs. For local files,
`rename_layer(path, in_place=True, ...)` and `edit_vector(path, in_place=True, ...)`
change a GeoPackage; `update_vector(source, destination_path, ...)` updates an
existing destination. Read-only files and active SQLite journals are refused.

```python
renamed = terrio.rename_layer(countries, ascii=True, lower_case=True)
assigned = terrio.edit_vector(renamed, crs="EPSG:4326")
updated = terrio.update_vector(changes, renamed, key=["name"], mode="merge")
terrio.edit_vector("countries.gpkg", in_place=True, metadata=["SOURCE=survey"])
```

Rename options mirror the CLI: `input_layer`, `output_layer`, `ascii`, `lower_case`,
`filename_compatible`, `reserved_characters`, `replacement_character`, `max_length`.
Edit supports `active_layer`, `crs` (`"none"` removes it), `geometry_type`,
`unset_fid`, dataset/layer `metadata` and `unset_metadata` lists. Metadata edits
require file paths because the memory model does not retain dataset metadata.
Assigning a CRS changes its declaration without transforming coordinates.
Update supports `input_layer`, `output_layer`, `key` and `mode` (`merge`,
`update-only`, `append-only`); missing layer selections in multilayer datasets fail.
File edits materialize the dataset and require space for a neighboring temporary
copy. See the [CLI documentation](cli.md#edit) for atomicity and metadata preservation limits.

The vector dataset copy operations `concat`, `rename_layer` and `edit_vector` refuse an
existing destination path. Choose a new output path; use `in_place=True` for supported
GeoPackage edits.

### SQL queries

`terrio.sql(src, query, layers=None, nlt=None)` returns a `Layer`. Inputs may be a vector path,
`VectorDataset`, `Layer`, list of layers, or GeoJSON. It implements the shared
[SQL subset](sql.md), including computed columns, DISTINCT, grouped summaries,
attribute joins and the documented spatial functions. As in GDAL's OGR SQL, the result keeps
the geometry without the query naming it; `nlt="NONE"` drops it (as `ogr2ogr -sql ... -nlt
NONE`), and a single-layer query of a GeoParquet path then leaves its geometry column unread
unless it uses it (joins and WHERE clauses with spatial functions read the layer whole first).
`terrio.convert(..., nlt="NONE")` drops the geometry of a conversion the same way, leaving it
unread in streamed conversions without `sql`.

```python
result = terrio.sql("countries.gpkg", "SELECT ADMIN, POP_EST/1000000.0 AS millions FROM countries")
summary = terrio.sql("countries.gpkg", "SELECT COUNT(*) AS n, SUM(POP_EST) AS population FROM countries")
table = terrio.sql("countries.parquet", "SELECT ADMIN FROM countries WHERE POP_EST > 1e8", nlt="NONE")
```

Raw GeoJSON inputs use the layer name `layer`; use `Layer.from_geojson(..., name=...)`
(Python) or `fromGeoJSON(src, name)` (JavaScript) to assign another name.

### Vector geometry operations

`simplify`, `segmentize`, `convex_hull`, `concave_hull`, `swap_xy`, `set_geom_type`, `combine`
and `sort` run the [vector geometry commands](cli.md#vector-geometry-commands) (GDAL 3.13's
`gdal vector` commands of those names) and return a `Layer`. Inputs may be a vector path,
`VectorDataset`, `Layer`, list of layers, or GeoJSON, with a single layer, or the one `layer=`
names. `convert(..., simplify=TOLERANCE)` and `convert(..., segmentize=MAX_LENGTH)` are
`ogr2ogr`'s `-simplify` and `-segmentize`. `simplify(..., method="douglas-peucker")` runs
Douglas-Peucker instead of the topology-preserving simplifier (see
[simplify](cli.md#vector-geometry-commands)), and `simplify_wkb` runs it directly on WKB: Arrow
binary arrays (pyarrow `binary`, `large_binary`, `binary_view`, a ChunkedArray of one) or
sequences of `bytes`, in parallel over features, returning the same kind of array (a
`terrio.ArrowArray` when pyarrow is not installed) and, with `stats=True`, counts of vertices and
collapsed rings.

```python
groups = terrio.combine("places.gpkg", group_by=["adm0_a3"])
hulls = terrio.concave_hull(groups, 0.3, allow_holes=True)
simple = terrio.simplify("counties.gpkg", 0.01)
fast = terrio.simplify("counties.gpkg", 0.01, method="douglas-peucker")
wkb, counts = terrio.simplify_wkb(table["geometry"], 0.1, stats=True)  # a pyarrow binary column
dense = terrio.segmentize(simple, 0.1)
multi = terrio.set_geom_type("roads.gpkg", multi=True, dim="XYZ")
ordered = terrio.sort(multi, method="strtree")
```

For per-geometry codecs (such as GML and JSON-FG) without layer wrappers, `terrio.Geometry`,
`terrio.Transformer` (a reusable coordinate operation built once and applied across many
geometries or WKB payloads), and the WKB-in/WKB-out functions (`gml_to_wkb`, `wkb_to_gml`,
`geojson_to_wkb`, `wkb_to_geojson`, `reproject_wkb`, `to_linear_wkb`, `to_curve_wkb`,
`is_curved_wkb`, `wkb_bounds`, `to_multi_wkb`, `to_single_wkb`, `force_to_wkb`, `wkb_to_ewkb`)
preserve circular-arc curves and Z/M dimensions. The WKB-input functions and
`Transformer.transform_wkb` accept a single bytes-like payload (`bytes`, `bytearray`, or
`memoryview`), a sequence of `bytes | None`, or an Arrow binary array (processed in parallel with
the GIL released); text-input functions (`gml_to_wkb`, `geojson_to_wkb`) accept `str` or a sequence
of `str | None`.

```python
wkb = terrio.gml_to_wkb(gml_fragment)
fg_json = terrio.wkb_to_geojson(wkb, allow_curve=True)
wkb_25832 = terrio.reproject_wkb(wkb, "EPSG:31467", "EPSG:25832", only_best=True)
tx = terrio.Transformer("EPSG:25832", "EPSG:4326", only_best=True)
wkb_4326 = tx.transform_wkb(wkb_25832)
ewkb = terrio.wkb_to_ewkb(wkb_25832, srid=25832)
multi_wkb = terrio.to_multi_wkb(wkb_25832)
bbox = terrio.wkb_bounds(wkb_25832)  # exact arc bounds
```

## Operations

The operations take the command-line options as keyword arguments. Inputs are paths or objects
in memory; outputs are returned, and also written when a destination is given.

```python
terrio.info("dem.tif", stats=True)  # the same dict as `terrio info --json`
terrio.convert("countries.shp", "europe.gpkg", where="CONTINENT = 'Europe'", select=["NAME"])
terrio.convert("https://example.com/cog.tif", "window.tif", srcwin=(0, 0, 512, 512))
terrio.convert("big.tif", "copy.tif", compress="DEFLATE")  # read and written by strips, as `terrio convert`
terrio.translate("dem.tif", "small.tif", outsize=("25%", "25%"), resampling="average")
terrio.translate("cog.tif", "full.tif", outsize=(512, 512), resampling="average", overview="NONE")
terrio.warp("dem.tif", "dem_4326.tif", t_srs="EPSG:4326", resampling="bilinear")
terrio.mosaic(["n40w106.tif", "n40w107.tif"], "mosaic.tif")  # read and written by strips, lazy result
terrio.rasterize("counties.gpkg", "pop.tif", attribute="POPULATION", tr=(0.01, 0.01), ot="Int32")
polygons = terrio.polygonize("landcover.tif", connectedness=8)
shade = terrio.dem("dem.tif", "hillshade", z=2, multidirectional=True)  # like gdaldem
terrio.dem("dem.tif", "color-relief", "relief.tif", color_file="colors.txt", alpha=True)  # by strips, lazy result
ndvi = terrio.calc("(B - A * 1.0) / (B + A * 1.0)", A="landsat.tif", A_band=3, B="landsat.tif", B_band=4,
                   type="Float32")  # like gdal_calc.py, with NumPy's typing rules
dist = terrio.proximity("roads.tif", values=[1], distunits="GEO")
clean = terrio.sieve("landcover.tif", threshold=10, connectedness=8)
max5 = terrio.neighbors("dem.tif", kernel="equal", size=5, method="max")  # like gdal raster neighbors
edges = terrio.neighbors("image.tif", kernel=["gaussian", "edge2"], band=2, ot="Float32")
collar = terrio.clean_collar("scene.tif", "clean.tif", add_alpha=True)  # like gdal raster clean-collar
masked = terrio.nearblack("scene.tif", "nb.tif", colors=["0,0,0"], add_mask=True)  # like nearblack
text = terrio.enhance_luts("image.tif", config="lut.txt")  # gdalenhance -equalize -config lut.txt
eq = terrio.enhance("image.tif", "eq.tif", equalize=True)  # or config="lut.txt", src_scale=(0, 4000)
xs, ys = terrio.transform_points([699960], [3900000], "EPSG:32610", "EPSG:4326")
xs, ys, hs = terrio.transform_points([-100], [40], "EPSG:4979", "EPSG:4326+5773", [100])  # EGM96
xs, ys, hs = terrio.transform_points([135], [-25], "EPSG:7912", "EPSG:7843", [0], s_coord_epoch=2010.0)
terrio.set_grid_search_paths(["/data/proj-grids"])  # grids are then read only from these (and registered ones)
terrio.confine_grid_search_paths()  # preserve effective directories; refuse path-named grids
terrio.register_grid("tiny.gtx", grid_bytes)  # encoded GeoTIFF, NTv2 or GTX bytes
albers = terrio.list_crs("albers", authority="EPSG", kind="projected")  # registry CRSs, for a CRS picker
meta = terrio.crs_info("EPSG:4326")  # epsg, authority, name, wkt, proj4, projjson, axes
same = terrio.crs_equals("EPSG:4326", "OGC:CRS84", ignore_axis_order=True)
proj4 = terrio.crs_to_proj4("EPSG:32610")  # also crs_to_proj4_gdal, crs_to_projjson, crs_to_wkt1_strict

data = open("dem.tif", "rb").read()
raster = terrio.open_bytes(data, "dem.tif")  # from bytes; to bytes with raster.to_bytes("x.tif")
```

`transform_points` raises on failed points by default. Pass `errcheck=False` to
set every output ordinate of a failed point to positive infinity and continue
with the same transformer. Invalid CRS definitions, operation setup and unequal
array lengths still raise. The rasterio-compatible `terrio.rio.warp.transform`
and `terrio.rio.warp.transform_geom` helpers raise `TransformError` when any
point fails to transform, matching rasterio's failure behavior.
The `errcheck` option currently applies to Python. JavaScript `transformPoints`
retains its strict failure policy; adding the equivalent optional batch policy
to that binding remains a follow-up.

Raster operations with `dst` and the standard output keywords accept `options={...}`, just
like `Raster.write(options=...)` and CLI `--co`. This includes streamed terrain/warp outputs,
mask-writing operations, palette operations and `create_raster`. The options apply to the
destination write; they do not change an in-memory result when `dst` is omitted.
Raster creation-option mappings (including `Raster.write`, grouped netCDF and streaming writers)
reject duplicate names that differ only in case, such as `COMPRESS` and
`compress`, so conflicting aliases cannot depend on a writer's precedence rules.
`create_raster` requires `dst` whenever file-output options, including `options`, are supplied.
For GeoTIFF/COG, `compress` overrides `options["COMPRESS"]`, and `bigtiff=True` forces BigTIFF
even with `options={"BIGTIFF": "NO"}`. `options["BIGTIFF"]` takes GDAL's `YES`, `NO`,
`IF_NEEDED` (the default) and `IF_SAFER`, chosen as GDAL chooses (see `terrio::BigTiffPolicy`).
Explicit block-size creation options override `tile_size`:
`BLOCKXSIZE`/`BLOCKYSIZE` for tiled GeoTIFF, or `BLOCKSIZE` for COG. Otherwise `tile_size`
supplies the tile dimensions. These GeoTIFF/COG precedence rules also apply to `Raster.write`.
Other formats use their own writer rules; for example, netCDF's `options["COMPRESS"]`
takes precedence over `compress`.
In `calc`, `options` is an output keyword rather than a raster variable name.
`dem` refuses a non-default value for an option that the product does not use, such as
`percent=True` with `"aspect"`, and `warp` a `wo` key it does not support (it has `SOURCE_EXTRA`,
`SAMPLE_STEPS=ALL` and `CUTLINE_ALL_TOUCHED`).

VRT outputs from `pansharpen`, `mosaic`, `warp` and color-relief reject `options` because they
describe a virtual operation rather than a driver's pixel storage. Treat creation options as trusted writer
configuration: internal `@`-prefixed keys can name local source files, as with `Raster.write`
and CLI `--co`. Services accepting untrusted dictionaries should allowlist supported options.

```python
terrio.dem("dem.tif", "slope", "slope.tif", options={"COMPRESS": "DEFLATE", "TILED": "YES"})
terrio.translate("dem.tif", "terrain.nc", options={"FORMAT": "NC4", "COMPRESS": "DEFLATE"})
terrio.translate("dem.tif", "terrain.zarr", options={"FORMAT": "ZARR_V3"})
```

`translate` reads rasters by window as `terrio translate` does: a path or a lazy `Raster` is read
for the output alone (the tiles its window touches), from the stored resolution `overview` selects,
as `gdal_translate -ovr`: `"AUTO"` (the default, the overview GDAL's RasterIO chooses for the output
size), `"AUTO-n"`, `"NONE"` (full resolution) or a level from 0. A `Raster` in memory is
translated at full resolution: open it with `terrio.open_raster(path, lazy=True)` for its
overviews to be used, since `open_raster(path)` reads it into memory without them.
Whatever its source, a window read at its own size at a fractional offset is resampled there by
`resampling`, as `terrio translate` describes.
With `"AUTO-n"` and no `outsize` or `tr`, the output keeps the full-resolution window size,
matching GDAL 3.13.3; explicit level numbers use the selected level's resolution.
`"AUTO-0"` is `"AUTO"` in translate and all other resampled readers, including whole-read
fallbacks where `"AUTO"` is accepted. A full-resolution output can use more memory than the
previous overview-sized output; specify `outsize` or `tr` to limit it.
With `dst`, the file holds what `terrio translate` writes with the same options: a COG copies the
overviews of a source that has them, as `gdal_translate -of COG` does, a GeoTIFF or COG keeps the
source's dataset mask (other formats refuse a masked source), and a source without a geotransform
gives an output without one. A path `src` and a lossless GeoTIFF or COG `dst` (named `.tif` or `.tiff`, with
creation options that leave the pixels as they are, and not an existing file the command writes in
place, as for `mosaic` below) is the command's file byte for byte, written a strip of rows at a time,
and the `Raster` returned is opened lazily on it, which must stay in place: a 32768² UInt16 COG
took 0.4 GB instead of 5.1 GB (a source only GDAL reads, and a complex one, are still read whole).
Being the file's, that `Raster` has its mask and overviews, and for a source without a geotransform
none either (`has_transform` false, pixels of 1 after a resize, where `translate` without `dst`
scales the pixel grid). Each keeps its file open: thousands of them held at once reach the process's
limit of open files. The `Raster` returned is read from memory instead when the allowed raster
drivers (`set_allowed_drivers`) leave out GeoTIFF, as for a `Raster` source, other formats and
names, and a lossy compression, which are translated whole in memory and then written; that
`Raster` holds the pixels alone (open `dst` for its mask and overviews).

`mosaic` given paths and a lossless GeoTIFF or COG `dst` (named `.tif` or `.tiff`, with creation options that leave
the pixels as they are, and not an existing file that the command writes in place: hard-linked, of
another group, or in a folder that refuses new files) writes the file `terrio mosaic` writes with
the same options (the same bytes), reading the sources by windows and writing it a strip of rows at a
time, so that neither the sources nor the mosaic are held whole (sources in different CRSs, and a
`dst` that is one of the sources, are read whole). The `Raster` it returns is opened lazily on `dst`,
which must stay in place; for a COG, reads at a lower resolution use its overviews, as on any COG
opened. `Raster` sources (alone or mixed with paths), other formats and names, and a lossy compression (JPEG, WEBP, `NBITS`, LERC with
`MAX_Z_ERROR`...) are mosaicked in memory and then written, the mosaic returned in memory.

`clean_collar` and `nearblack` return a Byte `Raster`; a mask (`add_mask`, or an input's mask
kept by `clean_collar`) needs `dst`, which holds it, and the returned `Raster` is then read from
`dst` (`has_mask`, `read_mask`). In-place updates are a command-line feature
(`terrio clean-collar --update`). See [neighbors](cli.md#neighbors),
[clean-collar](cli.md#clean-collar-and-nearblack) and [enhance](cli.md#enhance) for the
options, GDAL's arithmetic and the known differences.

### Warp progress and cancellation

Pass `progress` to `terrio.warp`, `terrio.rio.warp.reproject`, `WarpedVRT`, or
`WarpedVRT.read` to receive a nondecreasing fraction from 0 to 1. Reports arrive
at the start, between chunks or regions, periodically across output rows on slow
chunks, and reach 1 before publication or returning. Writing a warped VRT
reports 0 and 1 around planning. The callback runs synchronously during the
call. Returning `None` or a truthy value continues, and any other falsy value
raises `terrio.errors.CancelledError`. Exceptions from the callback propagate to
the caller. Cancellation, including at 1, leaves the destination untouched (and
does not cache half-computed blocks in `WarpedVRT`).
JavaScript uses a stricter cancellation rule: only the boolean `false` cancels.

```python
def report(fraction):
    """Print the completed fraction of the warp."""
    print(f"{fraction:.0%}")

terrio.warp("dem.tif", "dem_4326.tif", t_srs="EPSG:4326", progress=report)
```

To cancel `terrio.rio` reads and warps without changing rasterio-compatible
callers, use `terrio.CancelToken` and `terrio.cancel_scope` (also re-exported
from `terrio.rio`). `cancel_scope` is stored in a `contextvars.ContextVar`, so
it propagates into worker threads launched with `asyncio.to_thread` or
`contextvars.copy_context().run` and composes cleanly when nested:

```python
import asyncio
import terrio
import terrio.rio as rio
from terrio.rio.vrt import WarpedVRT

def read_tile(path):
    with rio.open(path) as src, WarpedVRT(src, crs="EPSG:4326") as vrt:
        return vrt.read(1)

# Bound a read by wall-clock timeout (checked natively without holding the GIL):
async def bounded(path):
    with terrio.cancel_scope(timeout=1.0):
        return await asyncio.to_thread(read_tile, path)

# Or cancel from another thread with a shared token:
token = terrio.CancelToken()
# Worker: with terrio.cancel_scope(token): read_tile(path)
# Caller: token.cancel()
```

`cancel_scope` accepts `token` (a `CancelToken`), `timeout` (seconds from scope
entry on the monotonic clock), or `deadline` (an absolute `time.monotonic()`
timestamp). `WarpedVRT` reads, `terrio.rio.warp.reproject`, resampled
`DatasetReader.read`, and `terrio.warp` check the active scope across chunks and
output rows and raise `terrio.errors.CancelledError` when cancelled. Subsequent
reads on an open `DatasetReader` or `WarpedVRT` after a cancelled read continue
to work cleanly.

### Warp source overviews

```python
lazy = terrio.open_raster("large-cog.tif", lazy=True)
preview = terrio.warp(lazy, ts=(256, 256))  # AUTO by default
finer = terrio.warp(lazy, ts=(256, 256), overview="AUTO-1")
full = terrio.warp(lazy, ts=(256, 256), overview="NONE")
level = terrio.warp(lazy, overview=1)       # levels start at 0
```

Paths, lazy `Raster` objects, and mixed/repeated inputs in mosaics retain their
stored overviews. Selection precedes pixel reads and does not alter the output grid
computed from the original metadata. Only the source resolution changes. Loaded rasters
have no stored overviews: a requested numeric level warns and uses full resolution.
With `resampling="sum"`, an overview has one pixel per block of the source's pixels, which
counts for the source pixels it stands for, `(W / w) * (H / h)` for a `w` x `h` overview of a
`W` x `H` source, so that the sum estimates the source's total at the overview's cost:
`"AUTO"`, `"AUTO-n"` and a level (`overview=1`) read an overview so, and `"NONE"` sums the
full resolution exactly. The estimate's accuracy is described under
[Warp source overviews](cli.md#warp-source-overviews): exact up to rounding for an `average`
overview of floating-point data without nodata when the footprint covers complete overview
cells. Cropping through those cells makes even the total approximate; rounded integer means,
partly nodata blocks and other overview resamplings also introduce approximation.
In a partly valid average-overview block, the valid-pixel mean is also applied to
invalid pixels; small nodata holes can disappear into it. The measured 1.4% to 2.6%
excess in the CLI guide is not a bound: the separate raster in
[#707](https://github.com/opengeos/terrio/issues/707) has 7.9% nodata and overcounts by
7.1% at ×64, versus 0.03% at ×8. An internal mask has the same limitation when its
overview stores only binary validity, without the fraction of valid source pixels. For
complete cells holding exact averages of constant positive valid values, an invalid
fraction `p` wholly in partly valid cells gives relative excess `p / (1 - p)` over the
valid total, rather than `p`; with variable values the nodata fraction alone does not
bound the relative error. Output pixels can also become valid where a full-resolution
sum has no valid source contribution. Select a finer `overview=n` (zero is the first
and finest overview) or `"AUTO-n"`, which can reduce the effect, or `overview="NONE"` for valid
totals and full-resolution nodata coverage. Finer independently built overviews need not
improve the error monotonically when values vary. The mean-based formulas do not apply
to nearest overviews, which may select nodata from a partly valid block.

Give a coarse `sum` a floating-point `ot`: a
`"UInt16"` output stores 65535 for any larger sum. For paths and lazy inputs, a `sum` of one source without a cutline
reads the window of an output too coarse to be split into chunks a strip of rows at a time, as
`terrio warp` does (see [Warp source overviews](cli.md#warp-source-overviews)). The working-memory estimate applies per strip, with at least one row; two strips overlap during reading and computation, in addition to output and decoder buffers. An unmasked, already loaded `Raster` reuses its resident pixels and does not use strip reads or this source-read budget. For paths and lazy inputs, a `sum` whose
source pixels held at once would exceed 4 GiB (of several sources, the window the output takes
from one of them) raises `ResourceLimitError` (a `MemoryError`) before they are read, and so do a `sum` read
of a `WarpedVRT` and a `sum` `terrio.rio.warp.reproject` of a band or dataset: `overview=n` sums a
level (for the `terrio.rio` ones, a source opened with `overview_level=n`, whose pixels count
the same way), and the `TERRIO_WARP_SUM_MAX_BYTES` environment variable, a positive integer
byte count, changes the budget. A `sum` read of a `WarpedVRT` warps a region whose source
window's working memory exceeds its `warp_mem_limit` (64 MB by default) a part at a time, each
part from its own window, with the same pixels, bit for bit: a reduced read of a large source
without overviews holds one part's window at a time, and the budget applies to each part's
window. A single output pixel cannot be split. A region remains whole when either half cannot
be transformed, or when it has several bands with source and output nodata values; these
exceptions can exceed `warp_mem_limit` or cause the sum budget to reject the read. A `sum` read
of a `WarpedVRT` takes a source window in its own type when the VRT's `dtype` holds every value of it (uint16 or
float32 in float64), as its kernel reads each value as a float64 either way; a `dtype` that does
not (float64 in float32, floats in an integer type) converts the window first, and counts it in
both types, which the conversion holds at once. Part sizing deliberately uses the working type's
width, following GDAL's working-memory estimate even when the source type is narrower.
Splitting can read overlapping source tiles repeatedly. The decoded-tile cache normally reuses
them, but a tile larger than its capacity is decoded for each part that needs it. For example,
a 4096 × 4096 Float32 tile exceeds the default 64 MiB cache once entry overhead is included.
Set `TERRIO_CACHEMAX` before opening the source (for example, `128M`) to retain such tiles,
with that additional memory cost, or use a source with smaller tiles or overviews. The warp
memory limit bounds part windows, not codec buffers or the separate decoded-tile cache.
Calls with loaded inputs reuse their existing pixels, including repeated references.
File GCPs/RPCs of the first path are retained in mixed path/`Raster` calls.

A `sum` transforms the corners of each output pixel exactly, whatever the error threshold (`et`,
or `tolerance` in `terrio.rio`), so that each source pixel counts for its share of the output
pixel's area: see [warp](cli.md#warp).

### Geolocation-array warping

`terrio.warp(path, geoloc=True, t_srs="EPSG:4326")` requires the longitude/latitude arrays
already exposed by netCDF/HDF-EOS drivers. Arrays are also used automatically when present.
For coordinate rasters held separately or in memory, supply the first source's arrays directly:

```python
out = terrio.warp(source, t_srs="EPSG:4326", geolocation={
    "x": longitude_raster, "y": latitude_raster,
    "pixel_step": 2, "line_step": 2, "pixel_center": True,
})
```

`x` and `y` each accept a raster or a path. `x_band` and `y_band` select their 1-based
coordinate bands (default 1). Optional `srs` defaults to EPSG:4326;
`pixel_offset`/`line_offset` default to 0 and steps to 1. The center shift is half an array
step. Invalid coordinate cells remain empty. See [CLI warping](cli.md#warp) for the supported
subset and comparison behavior at swath boundaries.

### Fill nodata

```python
filled = terrio.fill_nodata("dem.tif", "filled.tif", max_distance=100,
                           smoothing_iterations=1)
nearest = terrio.fill_nodata("image.tif", band=2, mask="validity.tif",
                            interpolation="nearest")
```

Inputs and masks may also be `terrio.Raster` objects. The result is a new, single-band
raster, retaining the selected band's type, nodata, georeferencing, description, unit,
scale, offset, color interpretation, color table, categories and attribute table. The mask is zero
at holes and nonzero at donors; without it, the source mask or nodata defines holes.
Distances are in pixels; zero searches the whole image. Smoothing affects only filled
pixels and preserves the first/last rows. Valid source samples remain unchanged.

`interpolate_na` fills the missing pixels from all the valid ones, without a search distance:

```python
filled = terrio.interpolate_na("dem.tif", "filled.tif", method="linear")  # or nearest, cubic
```

`nearest`, the default, keeps the band's type. `linear` and `cubic` return Float64 and leave nodata
outside the convex hull of the valid pixels. `band` and `mask` are as above, and
`nan_missing=True` also fills NaN pixels. See
[CLI](cli.md#interpolate-na), and [xarray](xarray.md#interpolating-nodata) for DataArrays.

### Pansharpening

```python
sharp = terrio.pansharpen("pan.tif", "rgbnir.tif", bands=[1, 2, 3], bitdepth=12, nodata=0)
sharp = terrio.pansharpen("pan.tif", ["red.tif", "green.tif", "blue.tif"], weights=[0.6, 0.3, 0.1])
virtual = terrio.pansharpen("pan.tif", ["red.tif", "green.tif", "blue.tif"], "sharp.vrt")
window = virtual.read(window=(100, 200, 64, 64))  # pixel windows read on demand
```

All spectral inputs contribute to intensity; `bands` selects/reorders output bands from
the flattened input sequence. See [pansharpen](cli.md#pansharpen) for interpolation,
working types, nodata, bit depth and extent handling.

### Viewshed

```python
visible = terrio.viewshed("dem_utm.tif", 500000, 4400000, oz=2, tz=0, md=5000)
height = terrio.viewshed("dem_utm.tif", 500000, 4400000, om="GROUND", cc=0)
cumulative = terrio.viewshed("dem_utm.tif", 0, 0, om="ACCUM", os=10)
```

`om="NORMAL"` returns visibility; `DEM` and `GROUND` return minimum visible elevation
or height above the DEM. `cc` is 1 minus refraction. For cumulative visibility, `os`
sets observer spacing in pixels (default 10). Python retains its positional
coordinates: pass `0, 0` placeholders for ACCUM; the CLI permits omitting them.
See [viewshed](cli.md#viewshed) for units, curvature, radius cropping and input nodata behavior.

### Vector gridding and linear referencing

```python
temp = terrio.vector_grid("stations.gpkg", "temp.tif", algorithm="invdist", zfield="temp",
                          power=2, radius=50000, max_points=12)
dem = terrio.vector_grid("samples.gpkg", algorithm="linear", extent=(636000, 848930, 637180, 849500),
                         resolution=(5, 5))
parts = terrio.lineref_create("path.shp", "mstones.shp", "pos", 1000, "parts.gpkg")
pos = terrio.lineref_position(parts, -1.4345, 51.9497)
(x, y, z), = terrio.lineref_coordinates(parts, 15977.724709)
sub = terrio.lineref_subline(parts, 13300, 17400)
```

`vector_grid` takes the algorithm (a name or a GDAL string) and its parameters as keywords
(`power`, `smoothing`, `radius`, `radius1`, `radius2`, `angle`, `min_points`, `max_points`,
`min_points_per_quadrant`, `max_points_per_quadrant`, `nodata`), with `zfield`, `zoffset`,
`zmultiply`, `layers`, `sql`, `where`, `bbox`, `extent`, `size`, `resolution`, `ot` and `crs`.
See [vector-grid](cli.md#vector-grid) and [lineref](cli.md#lineref).

Repeated lookups should reuse `terrio.open_vector(parts_path)` or a Layer. Passing a path,
serialized bytes or GeoJSON each time reopens/reparses the input.

### Compare, pixel info and XYZ

```python
report = terrio.compare("reference.tif", "output.tif", skip_binary=True)
print(report["difference_count"], [d["message"] for d in report["differences"]])
print(report["bands"][0]["pixels_differing"], report["bands"][0]["max_abs_diff"])

values = terrio.pixel_info("dem.tif", [(-105.5, 39.5, "site A")], position_crs="EPSG:4326", resampling="bilinear")
print(values["features"][0]["properties"]["bands"][0]["raw_value"])
print(terrio.pixel_info("dem.tif", position_dataset="sites.gpkg", format="csv"))

terrio.xyz("dem.tif", "dem.xyz", skip_nodata=True)  # number of lines written
text = terrio.xyz("dem.tif", srcwin=(0, 0, 10, 10))
```

`compare` takes paths or `Raster`s (two paths for the binary, RPC and subdataset comparisons)
and returns `terrio compare --json`'s report. `pixel_info` returns GeoJSON (a dict), `json` (a
list), or `csv`, `text` and `value` strings; `xyz` returns the line count written to `dst`, or
the text. See [compare](cli.md#compare), [pixel-info](cli.md#pixel-info) and [xyz](cli.md#xyz)
for options, GDAL agreement and differences.

`pixel_info(..., format="value", field_sep="|")` selects the separator between
band values. `pixel_info(..., dst="samples.gpkg", output_format="GPKG")` also
writes a vector layer of sample points and returns the requested report as usual.
Missing/off-raster samples are retained as null values. Input paths cannot be used
as the output. JavaScript hosts can serialize the GeoJSON result through a Dataset
when they need file bytes; direct local file paths are a native API feature.

### Pixel-wise operations

```python
physical = terrio.unscale("packed.tif", ot="Float64")          # value * scale + offset
rgba = terrio.nodata_to_alpha("landsat.tif", "rgba.tif")       # nodata to an alpha band
groups = terrio.reclassify("nlcd.tif", "11=1;[21,25)=2;DEFAULT=0", ot="Byte")
groups = terrio.reclassify("nlcd.tif", "@mapping.txt")         # one entry per line
pixels = terrio.as_features("dem.tif", "pixels.gpkg", geometry_type="polygon", include_xy=True)
```

These follow GDAL's `gdal raster unscale`, `nodata-to-alpha`, `reclassify` and `as-features`;
see [unscale](cli.md#unscale), [nodata-to-alpha](cli.md#nodata-to-alpha),
[reclassify](cli.md#reclassify) and [as-features](cli.md#as-features).

### Raster management

`create_raster(dst=None, *, like=None, size=None, band_count=None, ot=None,
crs=None, bbox=None, nodata=None, burn=None, metadata=None, ...)` creates an
in-memory raster or a file. File creation accepts writer options, overwrite,
copy_metadata and copy_overviews. `edit_raster(path, ...)` changes CRS, transform,
GCPs, nodata, metadata, statistics and histograms in place. `move_raster(path,
t_srs, s_srs=None, error_threshold=None, ...)` reports georeferencing changes,
and applies them only when the affine error is below the supplied threshold.
Both operations preserve pixel values.

`add_overviews`, `delete_overviews` and `refresh_overviews` manage internal or
external GeoTIFF levels. `update_raster(src, dst, ...)` warps valid source
pixels into an existing file and returns its changed window, or None for no
overlap. Their keyword options follow the CLI, including compression, partial
refresh, clipping geometry and overview updates. Local writable little-endian
GeoTIFFs are required for in-place changes; external overview updates can fail
after the base update commits. External overviews (`external=True`) write only
the `.ovr` sidecar (and, for a `.msk` sidecar mask, the mask's overviews in its
`.msk.ovr`, as GDAL does), so the source may be read-only, as with `gdaladdo
-ro`, and may be any local raster format Terrio reads (such as GeoTIFF, VRT,
EHdr, ENVI, JPEG 2000, PNG, JPEG, Imagine, or AAIGrid). Lazily read formats
stream windows without loading the full raster into memory; eager-only formats
are bounded by `TERRIO_OVERVIEW_MAX_EAGER_BYTES` (256 MiB by default; `0`
refuses eager-only formats). The budget covers the eager sources a VRT, or the
items a `STACIT:` mosaic, keeps open together, closing held ones to make room,
and refuses a raster from its header where its reader checks one first (such as
AAIGrid, interlaced PNG, and JPEG of any frame type read whole); other eager
readers are refused once decoded. An external refresh over an extent (`bbox` or
`like`) keeps the `.ovr`'s pixels outside it, for every one of these formats: it
reads that `.ovr` under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` too (in place
of a VRT's or JPEG 2000 file's own levels), while the `.msk`, `.aux.xml`, world
file and `.ovr.msk` beside the raster still follow the option. It is refused for
a raster with overviews of its own (a GeoTIFF's internal ones, an Imagine file's;
under `EMPTY_DIR` an Imagine file's `.rrd` or `.aux` overviews are not read, so
its `.ovr` is refreshed), and when the `.ovr` is not read as the raster's
overviews (unreadable, or of other bands or another data type).
Terrio and GDAL read the `.ovr` written beside any of these formats when they
open the raster, except that under `EMPTY_DIR` an ordinary Terrio open does not
look for it (only the refresh attaches it). Internal overviews
(`external=False`) remain GeoTIFF-only. A refresh over an extent, internal or
external, is refused for a raster without a geotransform of its own, as by GDAL
3.13.3 ("Dataset has no geotransform").

`add_overviews(..., progress=callback)` calls `callback(fraction)` as the
overviews are computed, with a fraction from 0 to 1 that never decreases (1 once
every overview is computed, before they are written). A falsy return value other
than `None` cancels, as with GDAL's Python callbacks, raising
`terrio.errors.CancelledError`; an exception the callback raises cancels too and
propagates. A cancellation changes no file: an existing `.ovr` (and `.msk.ovr`)
stays as it was.

```python
def report(fraction):
    print(f"{fraction:.0%}")
    return not stop_requested()

terrio.add_overviews("dem.tif", resampling="average", external=True,
                     compression="DEFLATE", progress=report)
```

COG validation also accepts uploaded TIFF `bytes`. Use
`terrio.validate_cog(data, profile="gdal", full_check=True)` for GDAL 3.13
structural rules and compressed-block leader, trailer, order and mask checks.
The result remains `(valid, errors, warnings)`; the default `rio-cogeo` profile
preserves existing behavior. Automatic full checking applies to local paths
and bytes, and stays off for URLs.

GDAL COG full checking examines blocks in the main TIFF and its internal overviews.
External `.ovr` sidecars make the report invalid and receive header checks only.
Explicit full checks of URLs can make several boundary requests per stored block;
the cost grows with the number of blocks, so automatic mode leaves them off.
Remote full checks stop with an error after 10,000 boundary read calls (excluding
header/table reads and configured HTTP retries); download larger files to validate
their full layout locally.
Full block validation stops at 1,000 findings and reports the limit; remaining
blocks need not be checked once the file is already invalid.
The GDAL profile limits total parsed GDAL metadata to 4 MiB per file and XML nesting
to 128 levels. The default rio-cogeo profile ignores this metadata tag.

### Pictures of data

`terrio.render(src, *, width=None, height=None, max_size=1024, bands=None, colormap=None,
stretch="auto", layers=None, attribute=None)` returns a PNG of a raster or vector dataset. `src`
accepts a path (a raster, or else a vector dataset), a `Raster`, or vector layers (`VectorDataset`,
`Layer`, a list of layers, or GeoJSON as a mapping or as text). A raster is read from its coarsest overview that still has
the pixels needed, so a remote COG transfers a small part of itself. The options are those of
[`terrio preview`](cli.md#preview). See [Layer selection](#layer-selection) for
filename aliases and selecting layers from materialized datasets.

```python
png = terrio.render("https://example.com/dem.tif", colormap="terrain", max_size=512)
open("dem.png", "wb").write(png)
terrio.render("countries.gpkg", attribute="POP_EST", colormap="viridis")
```

In Jupyter, a `Raster` and a `terrio.rio` dataset display as a picture of up to 512 pixels a side
(their `_repr_png_`), without matplotlib; a closed dataset, or one that cannot be drawn, falls back
to its text form.

### Indexed color conversion

`terrio.rgb_to_palette(src, dst=None, *, color_count=256, bit_depth=5,
 dither=True, color_map=None, output_nodata=None, mask=None)` returns an indexed
Byte `Raster`. `src` accepts a path or Raster; `color_map` accepts a palette
raster/path, encoded color-file bytes, or a sequence of RGBA integer entries.
`mask` is a two-dimensional uint8 validity array. `palette_to_rgb(src, dst=None,
rgba=False)` expands to RGB/RGBA; `attach_palette(src, color_map, dst=None)`
changes only the table. `read_color_table(source, filename=None)` returns integer
RGBA lists; `filename` supplies the format hint for encoded bytes.

The three conversion functions accept output format/compression/tile options
and `overwrite=False`. Existing outputs need `overwrite=True`; source path
aliases are protected. Operations materialize the input/output. See
[Palette conversion](cli.md#palette-conversion) for validity rules, formats and
GDAL differences.

Python `Raster.write` and `to_bytes` retain dataset masks for GeoTIFF/COG
outputs, whether the raster was opened lazily or whole. Other writers omit separate
dataset masks, as before; explicit masks passed to unsupported writers are rejected. Any raster with a dataset mask, including materialized
results, is refused for PMTiles/MBTiles writes and their byte serialization,
since that streaming path supports alpha bands rather than separate masks.
Normal raster writes materialize the full raster and its mask; remote inputs
therefore fetch the selected image blocks and mask blocks.

### Serialized VRTs and uploaded sources

```python
virtual = terrio.warp("dem.tif", "projected.vrt", t_srs="EPSG:3857", ts=(512, 512))
window = virtual.read(1, window=(32, 48, 128, 128))
uploaded = terrio.open_vrt(xml, {"dem.tif": image_bytes})
```

`open_vrt` accepts source names mapped to file bytes, paths or `PathLike` objects;
every referenced name, including masks and RPC DEMs, must appear in the map.
Missing entries raise an error without resolving host files or URLs. Supplied
path values explicitly authorize those paths; source windows remain lazy.
Only referenced entries are opened. A source supplied as bytes that is itself
a VRT is opened against the same map (up to 8 levels, without cycles), and bytes
of a STAC, STACTA or STACIT document are refused.
`open_raster(path, lazy=True)` also opens VRT files
lazily. The [serialized VRT support](cli.md#serialized-virtual-rasters) lists the
supported transformers, built-in functions, kernels and masks.

`clip_raster(src, bbox=...)` clips a raster as `gdal raster clip` does: a bounding box (`bbox`,
in `bbox_crs`), or a polygon (`geometry`, in `geometry_crs`, or the areal features of `like`).
A bounding box, any region with `only_bbox=True`, or a polygon that is an axis-aligned rectangle, keeps the
window it covers (the rectangle path); another polygon, or any region with `add_alpha=True`, is warped: it
keeps the pixels the polygon touches and sets the rest to nodata (0 without one), or to 0 in a new alpha
band with `add_alpha=True`. A region reaching beyond the raster is an error unless
`allow_bbox_outside_source=True`, which pads with nodata (0 without one). A template collection
holding a point or line beside its polygon widens the `only_bbox` window, as in GDAL, and cannot be a
polygon mask. A source with a dataset mask, a path or a `Raster` opened lazily or whole, keeps the
window's mask on the rectangle path (padding is masked): the returned `Raster` has it, and so has a
GeoTIFF or COG `dst`; another format raises. The polygon and alpha path applies the
mask instead. `warp(cutline_all_touched=True)` masks with the same
all-touched rule.

## Analysis and topology

`contour`, `footprint`, `sample`, `zonal_stats`, `buffer`, `centroid`, `vertices`, `clean`,
`dissolve`, `overlay`, `make_valid`, `check_geometry`,
`singlepart`, `clip_vector`, `clip_raster`, `layer_algebra`, `spatial_join`, `check_coverage`,
`simplify_coverage`, `clean_coverage`, `blend`, `identify`, `check_dataset`, `pipeline`, `raster_tiles`, `retile`,
`raster_index`, `vector_index` and `rpftoc_create` follow the matching
[commands](cli.md); see `help(terrio.contour)` for each one's arguments. `list_layers(path)` and
`write_raster(raster, path, ...)` are the plain I/O helpers.

`pipeline` treats loaded GDALG JSON as data: saved write destinations are discarded
and named materialization becomes an in-memory snapshot. Set
`allow_saved_outputs=True` only for a definition whose destinations and overwrite
options you trust. `write=True` remains the separate choice to write those outputs;
explicit command strings retain their requested outputs.

`zonal_stats` reads rasters lazily (paths, URLs, STAC assets or `Raster` objects) and accepts
labelled inputs: dicts, or a pandas DataFrame, with `raster`, `time`, `label` and `band`. It
summarizes every band of each raster unless `bands` (or a labelled input's `band`) selects some:

```python
# items: pystac Items, e.g. from pystac_client's search(...).items()
rows = [{"raster": item.assets[band].href, "time": item.datetime.date().isoformat(), "label": band}
        for item in items for band in ["red", "nir"]]
stats = terrio.zonal_stats(zones, rows, stats=["mean", "quantile_25", "quantile_75", "mode"])
# fields named 2024_07_01_red_mean, 2024_07_01_nir_mean, ...
```

Statistics include `variance`, `cv`, `quantile_P`, `mode`, `minority`, `variety`, `valid_fraction`
(the share of a zone that its valid pixels cover, to leave out cloudy dates) and `frac_V`
(the share of a zone equal to the value V, such as `frac_41` for a land-cover class); see the
[command](cli.md#zonal-stats). For coverage-weighted zonal statistics, use `fractional=True`. A second aligned raster
can be supplied as `weights=...`, with `weight_band=1`, then select `weighted_mean`,
`weighted_sum` or `weighted_stddev` in `stats`. See the
[formulas and limits](cli.md#fractional-coverage-and-weighting-rasters).

### Computing statistics from arrays you produce

`ZonalReducer` gives the results of `zonal_stats` for arrays you compute yourself, a strip at a
time, such as a band index over a scene, without writing them to a raster first. Zones are
computed once for the grid; `windows()` lists the `(x, y, width, height)` strips that hold zone
pixels (in strips of `strip_rows` rows, set when the reducer is created: by default terrio's
strip size for one float64 band of this width; give a tiled source's block height to read each
block once), and `stream()` reduces
one band fed those strips in order. Statistics that keep values (median, quantiles, mode, minority,
variety, `frac_V`) hold each open zone's values in each stream, 8 bytes per pixel (16 with `fractional`): feed
streams one at a time to bound them. In a stream fed arrays of one 8- or 16-bit integer type, a zone
of at least 256 or 65,536 pixels counts them in a histogram of 2 or 512 KiB instead.

```python
reducer = terrio.ZonalReducer(zones, width, height, transform, "EPSG:32631", stats=["mean", "median"])
stream = reducer.stream()
for i, (x, y, w, h) in enumerate(reducer.windows()):
    red, nir = (a.astype("float64") for a in read_strip(x, y, w, h))  # shape (h, w); no uint16 wrap
    stream.add(i, (nir - red) / (nir + red))  # 0/0 is NaN, left out
ndvi = stream.finish()  # {"mean": array, "median": array}, one value per zone
```

`finish()` returns one array per statistic: `count` and `variety` are int64 (`count` is float64
with `fractional=True`), the others float64 with NaN where a zone has no valid pixels (0 for `valid_fraction`). Weighted
statistics take each window's weights, `stream.add(i, values, weights, weight_nodata)`, an array
of the same shape read as a weighting raster's pixels. `t_srs` and `decimal_places` are not
supported: the results are unrounded arrays, without geometries.

## Native multidimensional arrays

See [Native multidimensional arrays](multidim.md) for scientific groups, named dimensions,
lazy coordinate arrays, time/depth slicing, transposition and netCDF/Zarr numeric snapshots.

### Multidimensional mosaics

`terrio.mosaic_multidim(sources, dst=None, *, arrays=None)` builds a lazy
coordinate-aligned mosaic. Each source can be a `MultidimDataset`, a scientific
path/bytes, or a Zarr key/value dictionary. Read coordinate-aligned views through
`output.array(name)`, or write a new netCDF/Zarr snapshot with `dst` or `write`.
Source handles stay alive through the mosaic. See
[Multidimensional mosaics](cli.md#multidimensional-mosaics) for alignment,
priority, type preservation and supported scope.

## Indexed raster catalogs

```python
catalog = terrio.open_catalog("tiles.gti.gpkg", cache_size=16, sort_field="priority")
window = catalog.read(1, window=(100, 200, 256, 256))
```

Catalogs select features through the GeoPackage/FlatGeobuf spatial index and cache a bounded
number of source datasets. `terrio.open_raster("GTI:tiles.gpkg", lazy=True)` also works with
catalog defaults. For in-memory indexes and named source rasters:

```python
catalog = terrio.open_catalog(index_layer, {"left.tif": left, "right.tif": right},
                             tr=(30, 30), sort_field="priority", cache_size=16)
```

The source mapping accepts `Raster` objects and paths, including `PathLike` values. Paths
are opened only when selected and close on cache eviction. Supplied lazy rasters retain their
window/overview reads; loaded buffers and existing readers remain shared with the caller.
Replacing or deleting the original Python object does not replace the catalog's handle.

Options include `layer`, `location_field`, `sort_field`, `sort_descending`, `tr`, `te`, `srs`,
`bands`, `ot`, `nodata`, `alpha_band`, `cache_size` and `resampling`. Missing grid characteristics
come from index metadata or one tile header. Dataset masks, source nodata and zero alpha are
transparent. See [CLI catalogs](cli.md#catalog) for the supported GTI subset.

## File management

```python
terrio.vsi_list("s3://bucket/prefix", recursive=True)        # gdal vsi list
terrio.vsi_list("/vsizip/data.zip", recursive=True, depth=2)
terrio.vsi_copy("data", "s3://bucket/prefix", recursive=True)  # gdal vsi copy
terrio.vsi_sync("data/", "s3://bucket/prefix", recursive=True, strategy="ETag")
terrio.vsi_move("s3://bucket/old", "s3://bucket/new")
terrio.vsi_delete("s3://bucket/prefix", recursive=True)
terrio.vsi_write("/vsimem/a.txt", b"bytes"); terrio.vsi_read("/vsimem/a.txt")
terrio.vsi_stat("gs://bucket/key")  # None when nothing is there
```

The `terrio vsi` commands as functions: entries are dictionaries (`name`, `type`, `size`,
`modified` in seconds since the epoch, `last_modification_date`, `permissions`, `etag`), and the
copy, sync, move and delete functions return a report (`copied`, `bytes`, `unchanged`,
`deleted`, `errors`). `/vsimem/` files last as long as the process. Locations, semantics and the
refusals of dangerous deletions are those of [vsi](cli.md#vsi).

VSI listing bindings return structured flat entries. Nested tree presentation (`--tree`)
is currently available through the CLI; JSON serialization flags apply to CLI output.

### Seek-optimized ZIP archives

```python
terrio.sozip_create(["roads.gpkg", "dem.tif"], "data.zip", junk_paths=True)
terrio.sozip_list("data.zip")  # dictionaries with names, sizes and SOZip chunk sizes
terrio.sozip_validate("data.zip")  # valid, sozip_files, messages, errors
terrio.sozip_optimize("plain.zip", "seek.zip", enable="yes", chunk_size=65536)
```

The four functions share the [CLI options and limitations](cli.md#vsi-sozip).
Creation and optimization return `added`, `seek_optimized` and `bytes` counts.
Native outputs are replaced only after the entire operation succeeds.

### Dataset file management

`terrio.dataset_files(source, *, format=None)` returns the driver, owned files and a
`directory` flag. `dataset_copy(source, destination, *, format=None, overwrite=False, allow_external_references=False)`
and `dataset_rename(source, destination, *, format=None, overwrite=False, allow_external_references=False)` manage the complete file set and return affected paths
and copied bytes. Paths may be strings or `os.PathLike` values, including VSI paths.
`dataset_delete(sources, *, format=None)` preflights all inputs and returns a
list of reports. VRT references stay in the source directory tree by default;
`allow_external_references=True` permits trusted external assets. Deleting a VRT
preserves referenced rasters. Reports include `recovery_files`: a nonempty list
means the operation committed but cleanup left staged files. I/O releases the GIL.
See the [CLI file-management section](cli.md#dataset-copy-dataset-rename-dataset-delete-dataset-files) for staging, rollback, overwrite and format rules.

`parquet_create_metadata(inputs, output, *, overwrite=False)` accepts a sequence of string
or pathlib partition paths and returns a dictionary containing `files`, `row_groups`,
`rows`, `bytes` and `omitted_metadata_keys`. It writes a metadata-only file with relative
partition references, merged GeoParquet bounds/types and regenerated Arrow schema metadata.
Inputs, including referenced column files, are protected from overwrite. Schemas and CRS
must agree; data pages are not validated. See [CLI supported scope](cli.md#parquet-metadata-files).

### GeoPackage maintenance

`gpkg_repack(path)` compacts a native or `/vsimem/` GeoPackage in place and returns
`bytes_before`, `bytes_after`, `page_size`, `pages_before` and `pages_after`.
`gpkg_repack_bytes(data)` returns a compacted `bytes` copy of a self-contained GeoPackage,
leaving the input unchanged. Both preserve encoded table/index records and schema SQL.
See [supported scope and storage safety](cli.md#geopackage-repacking).

`import_interlis_gpkg(src, dst, *, epsg=None, models=None, ili2db=False)` imports an INTERLIS 2.3 (XTF) file as a
GeoPackage with its relations and returns the counts of what was written and left unrelated.
`models` is a list of `.ili` files or directories (paths, not bytes) that types the columns, and
`ili2db=True` writes the [layout of ili2gpkg](cli.md#the-layout-of-ili2gpkg). See
[INTERLIS import](cli.md#interlis-import).

### GeoPackage stored tables

```python
db = terrio.open_gpkg_tables("data.gpkg", max_rows=1_000_000)
print(db.encoding)  # "UTF-8", "UTF-16le" or "UTF-16be"
for table in db.tables():
    print(table["name"], table["kind"], table["columns"], table["rowid_column"])
for rowid, values in db.rows("gpkg_contents"):
    print(rowid, values)  # values: None, int, float, str and bytes, as sqlite3 reads them
```

`open_gpkg_tables(source, *, max_rows=None, max_record_bytes=None, max_row_bytes=None,
max_total_bytes=None, max_schema_bytes=None)` opens a GeoPackage or any SQLite database (a path,
`/vsimem/` path, URL or `bytes`) to read its stored tables apart from its vector layers: the
catalog and extension tables included. `tables()` lists them; `rows(table)` returns a
`StoredRows` iterator of `(rowid, values)` tuples that reads the table as it is iterated, with
each value in its SQLite storage class. Going past a limit raises `ResourceLimitError`; a
`WITHOUT ROWID` or virtual table, a pending write-ahead log or hot journal raise
`UnsupportedError`. See [the policies and limits](cli.md#geopackage-stored-tables).

## STAC items

```python
item = terrio.create_stac_raster("scene.tif", datetime="2024-06-01T10:30:00Z")  # a dict
terrio.create_stac_raster("scene.tif", "items/scene.json", datetime="2024-06-01T10:30:00Z", with_proj=True)  # also written
terrio.create_stac_pointcloud("tile.copc.laz", "items/tile.json", with_pointcloud=True)
```

`a_srs="EPSG:3089"` gives the CRS of a file with none or a wrong one.

A list of paths makes an ItemCollection, returned and written as its name says: `.geojson`, `.ndjson`,
`.parquet` ([STAC GeoParquet](cli.md#stac-outputs)) or a folder with a file per item. A dataset that
cannot be described is left out with a warning:

```python
from pathlib import Path

dems = sorted(Path("dems").glob("*.tif"))
items = terrio.create_stac_raster(dems, "dems.parquet", datetime="2026-01-01", with_proj=True)
```

`asset_base_url="https://example.com/dems/"` links the assets to where the files are published instead of
the local copies. `jobs` sets how many are read at once; see the defaults and
[the memory they need](cli.md#speed-and-memory).

`create_stac_raster` returns the STAC 1.1 Item of the raster at a path, or of an open `terrio.Raster`
(which needs `id` and `asset_href`), and `create_stac_pointcloud` that of the point cloud at a path;
`pystac.Item.from_dict(item)` takes it. `datetime` is one time or `"START/END"`; `start_datetime` and
`end_datetime` also give an interval, which `datetime` can then stand for. Extensions are off by default: `with_proj` adds the projection
one, `with_raster` and `with_eo` those of rasters, and `with_pointcloud` a point cloud's point count,
dimensions and statistics (`with_classification` counts the points of each class). Every pixel, or with `with_pointcloud` every point, is read for statistics
(`stats="exact"`, recommended for DEMs); `stats="sample"` estimates those of a raster from a small
overview, enough for imagery, and `stats="none"` reads only the header. See the options and defaults of
[`terrio stac raster`](cli.md#stac-raster) and [`terrio stac pointcloud`](cli.md#stac-pointcloud).

```python
report = terrio.validate_stac(item)  # or a path or URL
print(report["valid"], [(e["path"], e["message"]) for e in report["errors"]])
terrio.validate_stac("https://example.com/stac/collections/dem/items/a", check_links=True)
```

The published wheels do not include `validate_stac`, which raises `UnsupportedError` in them. It needs a
build with the `stac-validate` feature, from a clone of the repository: `maturin build --release --features
stac-validate` in `python/` (see [the installation](installation.md#with-stac-validation)). It checks an
item, collection, catalog or list of them (NDJSON and STAC GeoParquet included) against the schemas of STAC
and its extensions, as [`terrio stac validate`](cli.md#stac-validate) does. An invalid document does not
raise, but one that cannot be read, or whose `type` is not that of an item, collection, catalog or list of
them, does. A schema that is not part of terrio is an error in the report unless `download_schemas=True`
allows its download.

## COG validation

```python
ok, errors, warnings = terrio.validate_cog("dem.tif")  # rio_cogeo.cog_validate's result
terrio.validate_cog("https://example.com/dem.tif", strict=True)  # warnings fail too
```

The checks and messages of `rio_cogeo.cogeo.cog_validate`, read from the file's structure without
GDAL, for local files (a `str` or `os.PathLike`), URLs and S3 objects (range requests). See
[Rust](rust.md#reading-windows-lazily).

## GeoPackage validation

```python
report = terrio.validate_gpkg("data.gpkg", full_check=True, strict=False)
report_from_bytes = terrio.validate_gpkg(gpkg_bytes, unicode_case=False)
print(report["valid"], report["complete"], report["errors"])
```

Returns a dictionary with `valid`, `complete`, `version`, `errors`, `warnings` and
`unsupported_checks`. Paths accept native or `/vsimem/` files; uploaded bytes are
also supported. The [CLI reference](cli.md#geopackage-validation) documents the
supported rules, SQL subset, case options, memory use and checkpoint requirement.

## Runtime configuration

Configuration options are environment variables, process-wide, or scoped with
`terrio.rio.Env`. These functions inspect and limit what a process reads:

```python
from terrio.rio import Env

with Env(GDAL_HTTP_TIMEOUT="30"):
    terrio.config_options()  # {"GDAL_HTTP_TIMEOUT": "30"}: what this thread's scopes set

# Options for the files under one prefix, as GDAL's VSISetPathSpecificOption.
terrio.set_path_specific_option("/vsis3/my-bucket/", "AWS_REGION", "us-west-2")
terrio.get_path_specific_option("/vsis3/my-bucket/a.tif", "AWS_REGION")  # "us-west-2"
terrio.clear_path_specific_options()

# Count what remote reads and writes transfer, in total and by host and file.
terrio.reset_network_stats()
terrio.info("https://example.com/cog.tif")
terrio.network_stats()  # {"request_count": 1, "received_bytes": 16384, "sent_bytes": 0, "hosts": {...}, ...}
terrio.clear_http_cache()

# The cache of decoded GeoTIFF/COG chunks (GDAL's GetCacheMax/SetCacheMax): TERRIO_CACHEMAX, else
# GDAL_CACHEMAX, else 64 MiB; 0 turns it off. It also keeps the bands lazy GRIB reads decode and
# the Zarr chunks a window read covers in part, for as long as their array is open: a chunk
# rewritten in the store meanwhile is read anew only by an array opened after the change.
terrio.block_cache_max()  # 67108864
terrio.set_block_cache_max(256 << 20)
terrio.clear_block_cache()

# Limit the drivers this process may open, for files you do not trust.
terrio.identify_drivers("data.gpkg")  # (["GPKG"], "GPKG"): by name, by content
terrio.check_drivers("data.gpkg", ["GPKG"])  # raises UnsupportedError for another driver
terrio.set_allowed_drivers(["GTiff"], kind="raster")
terrio.allowed_drivers("raster")  # ["GTIFF"]
```

`set_allowed_drivers` lasts for the process: later calls narrow the list, and lifting it with
`None` raises `InvalidArgumentError`. Without `kind`, the list applies to every kind of dataset:
rasters, vectors and point clouds (`kind` is `"raster"`, `"vector"` or `"pointcloud"`).
`GDAL_HTTP_HEADERS` set for a prefix is sent only to that prefix, never to another host a redirect
leads to. `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO`, in the environment or in an `Env`, keeps reads from
following a redirect to another origin at all. See [Remote Data](remote-data.md) for the options
themselves.

The `TERRIO_ALLOWED_DRIVERS` option limits the drivers too, in the environment or in an `Env`. A
driver must then be in both lists, and `allowed_drivers()` gives the drivers both allow. The
option's value is a comma-separated list of driver names in any case. Set but empty, it allows no
driver. In an `Env` it only narrows the list outside, and unset there, it leaves that list in
force. `allowed_drivers()` is the way to see what the option allows: `terrio.pyogrio`'s
`get_gdal_config_option` reports a set but empty value as unset (`None`), and `config_options()`
shows only the values `Env` scopes hold, `''` where a scope allows nothing. See
[Allowed drivers](remote-data.md#allowed-drivers).

GeoTIFF readers refuse a tile or strip that decodes to more than 256 MiB
(`ResourceLimitError`), a bound on what a malformed header can make a read allocate. A
pixel-interleaved file of many bands reaches it with ordinary tiles. For trusted files, the
`TERRIO_TIFF_MAX_CHUNK_BYTES` option, a positive number of bytes, raises it for the rasters
opened while it is set, in the environment or an `Env`. Size it to the file's chunks (tile
width x height x bands x bytes per sample when pixel-interleaved), not to an unbounded value:
a read may hold about the limit times the chunks it decodes in parallel. The refusal names the
option:

```python
with Env(TERRIO_TIFF_MAX_CHUNK_BYTES=str(1 << 30)):
    da = terrio.xarray.open_rasterio("pixel_interleaved_1488_bands.tif")
```

An image stored as one strip larger than the limit is read by the rows a window needs, when
those rows fit the limit as they are stored: at the strip's full width and with all of its
samples, whatever width and bands the window returns. Uncompressed, Deflate, LZW, Zstandard
and PackBits strips of the sample layouts [Rasters](formats.md#rasters) lists are read so,
decoded from the start of the strip to the window's last row. A nearest-neighbour
`read_resampled` (or `terrio.rio`'s `read(out_shape=...)`) smaller than the image reads the
rows it samples the same way, a row at a time. Reading the whole strip is still refused, and
so is a read that would decode more than four times the limit (1 GiB by default) by rows,
summed over the compressed strips and bands it reads, each from its start to the last row it
needs there, or a compressed strip that declares more: that bounds the decoding a read does
(a read of the last pixel of a 1 GiB strip of zeros takes 0.2 to 0.4 s). An uncompressed
strip is read by rows whatever its size. For files you do not trust,
`TERRIO_MAX_DECLARED_BYTES` (below) bounds what a raster declares further (see
[Rasters](formats.md#rasters)).

A GeoTIFF read whole or by window (`terrio.open_raster`, `Raster.read`, `terrio.rio`'s `read`)
raises `ResourceLimitError` before its buffer is allocated when the process cannot hold it (more
than the physical memory, or than the limit of its cgroup or its address space), and so does
`terrio.translate` or `convert` to a GeoTIFF or COG whose writer would hold a row of blocks of
every band that cannot fit. `terrio.rio` preserves `ResourceLimitError` (a `MemoryError`)
through open, read, resampled read and mask reads, so callers can distinguish a resource refusal
from an ordinary `RasterioIOError`. For files you do not trust, `TERRIO_MAX_DECLARED_BYTES` (width x height x bands x bytes
per sample) and `TERRIO_MAX_BANDS`, positive integers in the environment or an `Env`, refuse a
raster that declares more when it is opened, whatever its format, with `ResourceLimitError`
naming the option. No read decodes more than its raster declares, so
`TERRIO_MAX_DECLARED_BYTES` also bounds what a read of strips over the chunk limit decodes by
rows. See [Rasters](formats.md#rasters) for declaration checks and reader details:

```python
with Env(TERRIO_MAX_DECLARED_BYTES=str(1 << 30), TERRIO_MAX_BANDS="64"):
    src = rio.open("upload.tif")  # ResourceLimitError when it declares more
```

## Typing

The package ships type stubs (`py.typed`), checked with `mypy --strict` and `stubtest`:

```sh
cd python && mypy --strict tests/typing/usage.py
cd "$(mktemp -d)" && python -m mypy.stubtest terrio  # outside the source tree
```

Errors raise `terrio.TerrioError` subclasses, which also derive from the matching built-in
exceptions: `NotFoundError` is a `FileNotFoundError`, `TerrioIOError` an `OSError`, and
`InvalidArgumentError`, `CRSError`, `UnsupportedError` and `InvalidDataError` are `ValueError`s.
`ResourceLimitError` is a `MemoryError`: reading exceeded a resource budget or available
allocation capacity, including decoded-byte limits.

## Building from source

```sh
cd python
uv venv && uv pip install maturin numpy pytest
uv run maturin develop --release
uv run pytest
```

## OGC API Features

`open_vector` reads explicit `OAPIF:` URLs through the shared Rust reader:

```python
places = terrio.open_vector(
    "OAPIF:https://demo.pygeoapi.io/master/collections/lakes",
    options={"PAGE_SIZE": "3", "OAPIF_MAX_FEATURES": "4"},
)
places.layers[0].write("lakes.gpkg")
```

Use `layers` and `bbox` for collection and spatial selection. The GDAL-style
open options, CRS/axis rules, schema handling and bounded eager paging are
described in the [CLI OGC API Features section](cli.md#ogc-api-features). `OAPIF_SKIP_FEATURES` and
`OAPIF_MAX_FEATURES` apply a per-collection range.
