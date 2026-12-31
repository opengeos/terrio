# Native multidimensional arrays

The `multidim` API exposes scientific groups, named dimensions, coordinate arrays and numeric
variables independently of raster bands. Opening reads metadata; array elements are fetched
when a view is read. Rust, CLI/MCP, Python and JavaScript use the same pure-Rust implementation.
Existing `open_raster` and subdataset raster views continue to work.

```python
import terrio

cube = terrio.open_multidim("ocean.nc")
print(cube.array_paths)
a = cube["/science/temperature"]
print(a.shape, a.dimension_names, a.attributes, a.coordinates)
slab = a.isel("time", 2).isel("depth", 0).transpose(["lon", "lat"])
values = slab.read()  # writable NumPy array, in the variable's native numeric type
cube.write("ocean.zarr")
```

## Data model and reads

A dataset contains a root group. Groups contain attributes, locally defined dimensions, numeric
arrays and child groups. A dimension records its local name, absolute defining path, current
length, unlimited status and optional one-dimensional indexing variable. Arrays retain their
ordered dimension references, source chunk shape, attributes and coordinate-array references,
including CF auxiliary `coordinates` when available. Coordinates are arrays and remain lazy.
Anonymous HDF5/Zarr axes get stable names derived from the array name and axis position.

`isel(dimension, index)` removes one axis. `slice(dimension, start, count, step=1)` selects a
positive-stride range relative to the current view. `transpose` reorders the remaining axes.
All three construct lazy views; `read` materializes the selected values. Dimension selectors
accept either a local name or its absolute defining path; ambiguous or missing names are errors.
Indices are zero-based. Empty ranges and scalar arrays are supported.
For repeated dimension names, such as a covariance array with axes `[x, x]`, use
`isel_axis(axis, index)` and `slice_axis(axis, start, count, step=1)` in Rust/Python,
`iselAxis`/`sliceAxis` in JavaScript, or `--isel-axis`/`--slice-axis` in the CLI.
Axis positions refer to the current view and change after indexing or transposition.

Values retain the source's packed representation, original axis order, signedness and numeric
width, including exact 64-bit integers. Scale/offset, units, fill values and calendar metadata
remain attributes; CF masking, unpacking and date decoding are left to the caller. Floating
nonfinite attributes and CLI JSON values use `NaN`, `Infinity` and `-Infinity` strings. Rust
buffers and NumPy/JavaScript typed arrays keep the original floating-point values.
Original numeric attribute types are retained internally, so netCDF snapshots preserve
Float32 attributes and numeric nonfinite values without converting literal text `NaN` to a number.
netCDF-4 compound attributes read as objects of their fields and enum attributes as their
integers, as GDAL 3.13.3's `gdalmdiminfo` prints them. A netCDF snapshot writes them as
`gdalmdimtranslate -of netCDF` does: a compound as a compound of a named type of the same name
(nested compounds too) and an enum as its base integer type, with enum fields as their base type
and char fields as unsigned bytes. Compounds with array or vlen fields read as `null` and are
left out of snapshots, as GDAL leaves them out; compounds with string fields, and values that do
not fit their compound type, are written as JSON text. An object attribute of another source,
such as Zarr, has no type to write and is written as its JSON text. A snapshot stores
attributes in object headers, so an attribute larger than 64 KiB is an error.

Native reads support local netCDF classic/CDF-2/CDF-5, netCDF-4 and numeric HDF5, including JPSS
user blocks, plus local/remote Zarr v2/v3 using the existing codecs and store backends. netCDF/HDF5
hyperslabs read through range-backed storage. Zarr views fetch only source chunks containing selected elements, including sparse positive
strides; sharded stores fetch the selected inner chunks when their codecs permit range reads.
The source chunk is the minimum decompression unit. Array handles keep their source storage
alive after the parent dataset is released.

String, compound and other unsupported payload types/encodings are reported in
`unsupported_arrays`; numeric siblings remain accessible. General string/compound reads are
outside this initial numeric API. Scalar netCDF character placeholders used for grid mappings
are retained as UInt8 with their metadata. netCDF/HDF5 paths are local files; in-memory bytes
support browser and Python callers. Remote Zarr stores retain their existing range-reading path.

## Snapshots

`Dataset.write(destination)` chooses netCDF-4 for `.nc` and Zarr v2 for `.zarr`. The destination
must be a new local path: a remote destination (a URL, `s3://`, `/vsis3/`...) or a member of an
archive is refused before anything is written. `_FillValue` must be numeric (or a floating
nonfinite marker) and representable in the array's numeric type; an explicitly declared `_FillValue`
attribute type must match the array type. A fill read with another type, which netCDF-C permits, is
written in the array type when its value is representable there. Explicit chunk shapes need one
positive size per dimension. Snapshots preserve groups, numeric values/types, coordinate variables, attribute
values and source chunk shapes where the destination permits them. netCDF output clamps chunks
to fixed-axis lengths, while retaining chunk sizes on unlimited axes and the unlimited flags.
Zarr output uses
standard `_ARRAY_DIMENSIONS` names and stores dimension identity, inherited coordinate
references and unlimited provenance in `_terrio_dimensions` JSON attributes. A reserved
`_terrio_attribute_types` map retains original numeric attribute widths across netCDF–Zarr
snapshots; `_ARRAY_DIMENSIONS`, `_terrio_dimensions` and `_terrio_attribute_types` are
consumed and removed from the public group and array attributes on reopen. Other readers can
ignore these extensions. Source compression settings are not copied; snapshots are uncompressed.

Zarr snapshots iterate source chunks and keep one output chunk in memory. When the source
has no chunk shape, inferred chunks are capped at 8 MiB in both snapshot formats;
source-declared chunk shapes are preserved where valid. Native netCDF snapshots stream
source hyperslabs through the incremental writer, with payload memory bounded by active chunks
plus the submitted window and backend index metadata. Compound-attribute snapshots retain the
existing buffered encoder because the native backend cannot declare shaped compound attributes.
Native nonscalar netCDF output uses chunked storage even for fixed-shape, uncompressed arrays.
Only inferred chunks have the 8 MiB cap; callers can supply larger explicit chunks.
Explicit netCDF byte exports and WASM serialization also materialize the encoded output. A snapshot containing an
unsupported payload fails explicitly rather than silently dropping that array.
Native snapshots stage their output before publishing it to a new destination. An unreadable
source chunk leaves no partial destination; an existing destination is never replaced.
On Unix, native netCDF files use ordinary new-file permissions filtered by the caller's umask;
incomplete output stays inside a private neighboring staging directory until publication.
Windows staging uses tempfile's inherited ACL policy.

Model `ArrayInfo.coordinates` auxiliary references are exported as CF `coordinates` metadata;
dimension indexing variables remain implicit. If both the model and an explicit attribute
declare auxiliaries, their group-resolved targets must agree. Compatible explicit text is retained,
including relative and absolute references; contradictory model associations, and model references
that resolve to no array, fail before output creation. Attribute-only auxiliary metadata remains supported when the model lists
only indexing variables or has no coordinate references. NetCDF and Zarr share this reconciliation.
Generated reference tokens containing whitespace are refused. A group name containing spaces
remains supported when an unambiguous local coordinate name can be emitted.
Importers add resolved auxiliary targets to the model. An explicit token that resolves to no
array in the dataset is copied verbatim and does not take part in the comparison, so a partially
resolved imported attribute, such as `coordinates="lat missing"` with an existing auxiliary `lat`,
re-exports unchanged.

Python `open_multidim` accepts a path, netCDF/HDF5 bytes, or a dictionary of Zarr keys and bytes.
`to_bytes()` writes netCDF-4 bytes; `to_zarr_store()` returns a Zarr key/value dictionary.

```js
import { openMultidim } from "terrio-js";

const cube = openMultidim(bytes); // netCDF/HDF5 bytes or a Zarr key/Uint8Array object
const slice = cube.array("/temperature").isel("time", 2).transpose(["lon", "lat"]);
console.log(slice.shape, slice.dimensionNames);
const values = slice.read(); // flat native TypedArray; Int64/UInt64 use BigInt typed arrays
const netcdf = cube.toBytes();
const zarrFiles = cube.toZarrStore();
```

JavaScript `shape` is a native-width typed array: `Uint32Array` in the 32-bit modules
and `BigUint64Array` in `terrio-js/memory64`. For small dimensions,
`Array.from(array.shape, Number)` provides ordinary numbers in either module.
Keep BigInt dimensions when they exceed JavaScript's safe integer range. Numeric
array samples retain their native typed arrays, including exact Int64/UInt64 values.

Rust entry points are `terrio::multidim::{open, open_bytes, open_zarr_store}`. `Dataset::array`
returns a cloneable handle; `Array::view` exposes lazy indexing/slicing/transposition and
`View::read` returns an exact little-endian `Buffer`. `Buffer::data` converts to the shared typed
numeric buffer without passing through floating point. `Array::from_bytes` supports constructing
numeric in-memory datasets with explicit `ArrayInfo` and dimensions.

```sh
terrio mdinfo ocean.nc --json
terrio mdread ocean.nc --array /temperature --isel time=2 --isel depth=0 \
  --slice lat=10,20 --slice lon=20,30,2 --transpose lon,lat
terrio mdconvert ocean.nc ocean.zarr
terrio mdmosaic west.nc east.nc combined.zarr
```

`mdread` emits the selected shape, dimensions, type and row-major values as JSON. Indexing is
applied before ranges, then transposition. The MCP tools are `mdinfo`, `mdread`, `mdconvert` and `mdmosaic`;
the first two have read-only annotations. JSON reads default to at most 1,000,000 selected
elements, checked before payload reads; use selectors to reduce the result, increase
`--max-elements`, or explicitly set `--max-elements 0` for an unrestricted CLI read.

## Conformance

`scripts/compare_multidim_with_gdal.py` compares real NOAA wind, JPSS HDF5, Sentinel-5P methane
and GDAL-derived SRTM Zarr data with GDAL's multidimensional API and xarray. It checks native
values/types, named axes, coordinate associations, selected/transposed reads, numeric snapshots,
source chunk shapes and unlimited-axis metadata. A chunked four-dimensional cube built from real
wind data exercises time/depth slices and verifies that corrupted unselected netCDF/Zarr chunks
are skipped. Run it through `scripts/conformance.py --only multidim`.

The supported model follows the numeric subset of
[GDAL's multidimensional data model](https://gdal.org/en/stable/user/multidim_raster_data_model.html).

The range-read regression uses a 4,322,152-byte chunked cube: metadata requests 19,144
bytes, a 16×16 slab requests another 121,696 bytes (including chunk-index metadata), and a
subsequent whole-array read requests 4,313,952 bytes. The selected read requests about 2.8%
of the whole-read bytes while returning the same native values.

A local HTTP Zarr regression reads two UInt16 values 1,000 positions apart using exactly
two chunk requests and four payload bytes after metadata, while skipping a corrupted intervening
chunk. Sparse strided reads keep chunk-sized temporary buffers plus the selected result, rather
than allocating the full bounding rectangle.


CLI selections apply in fixed groups: `--isel`, `--slice`, `--isel-axis`,
`--slice-axis`, then `--transpose`, regardless of flag order. Numeric axes
refer to the view remaining after earlier groups and earlier indexing entries.

Arrays sharing a named dimension in one group must declare the same length.
Conflicting metadata is rejected rather than silently renaming dimensions and
changing coordinate identity. Open a selected array or subgroup directly with
a Zarr selector to inspect it independently of an inconsistent sibling.


In-memory netCDF/HDF5 opens copy the encoded input into one owned storage buffer
shared by both metadata readers; they do not promise zero-copy storage. HDF5 userblock
prefixes are omitted from that buffer. Lazy selections avoid decoding unselected payloads,
but retain the encoded input. Prefer local file paths for large netCDF/HDF5 files.

Zarr snapshots stage payloads before exclusively creating the destination and
moving entries into it. Publication is not an atomic directory swap: coordinate
concurrent readers until the write returns. A process interruption can leave a
partial destination that must be removed before retrying. This preserves the
no-clobber guarantee even when another process creates an empty destination.

Named CLI transposition rejects ambiguous dimension names with an explicit error;
use unique full dimension paths when available. Repeated identical dimension paths
cannot be transposed by name.

## JavaScript ownership and worker conformance

`MultidimArray.read()` returns a JS-owned copy, not a borrowed view of WebAssembly
linear memory. Each read has independent storage. Mutating or transferring its
buffer does not change the source. A returned copy remains valid after subsequent
reads, WebAssembly memory growth, and disposal of every dataset/array handle.
Int64 and UInt64 copies remain BigInt typed arrays; do not convert them through Number.
Packing attributes do not trigger scaling or masking: the fill sentinel remains a
native sample. Decode CF conventions explicitly in the consumer if needed.

Dataset, array, and derived view wrappers own Rust resources. Call `free()` on each
wrapper in `finally` blocks, including intermediate selections. Derived views retain
source storage through shared Rust ownership (Arc); they can still read after their
parent dataset, array and intermediate views are freed. Releasing a dataset alone
therefore need not release the encoded input. Do not call methods on freed wrappers.
Releasing all wrappers allows reuse of allocations; it does not promise that the
WebAssembly heap high-water mark shrinks.

Pass bytes into a module worker, open and select there, free wrappers there, then
transfer the JS-owned result buffer with `postMessage(result, [result.buffer])`.
Transfer detaches the sender's buffer. WASM wrappers cannot be transferred. Worker
termination cancels synchronous work by ending the worker; an AbortSignal alone
cannot interrupt synchronous decoding. See `js/examples/scientific-worker.mjs` for
a minimal single-threaded example using the existing `openMultidim` API.

The independent fixture generator follows the h5netcdf/NumPy mechanism in
`scripts/compare_multidim_with_gdal.py`:

```sh
python js/tests/scientific-fixtures.py
node js/tests/scientific-browser.mjs js/pkg/terrio.js js/pkg/terrio_bg.wasm
```

The checked-in fixture is synthetic: a non-square Int16 packed cube with gzip
chunks `(1,2,2)`, a fill sentinel, coordinate/calendar attributes, and UInt16,
Int64, UInt64 and Float64 siblings. Expectations come from explicit source values,
not a Terrio round trip. All comparisons are exact (including NaN identity).
The runner takes a wasm-bindgen **web** module and matching WASM paths; adjust them
to the full upstream build output. It follows `PLAYWRIGHT_MODULE` and `BROWSERS` from
`js/tests/browser.mjs`. Missing artifacts or features fail rather than skip.
It runs on a plain origin without COOP/COEP, checks main-thread and worker reads,
forces one page of memory growth, transfers inputs/results, checks detachment,
repeats three jobs per worker, and verifies retained copies after termination.
It reports fixture bytes and direct conformance elapsed time; this timing is not
a decode benchmark or a retained-memory/leak measurement. Byte-based opens still
receive the whole encoded file; these tests make no HTTP range-I/O claim.
The runner also reports module initialization separately.

### Repeated initialization and decode lifecycle measurements

The same runner starts five fresh module workers and performs one first decode
plus twenty warm open/read/free cycles in each. Override the counts explicitly:

```sh
SCIENTIFIC_COLD_SAMPLES=10 SCIENTIFIC_WARM_SAMPLES=50 node js/tests/scientific-browser.mjs js/pkg/terrio.js js/pkg/terrio_bg.wasm
```

JSON output includes sample counts, median, nearest-rank p95 and maximum times
for initialization (module import plus WASM initialization), cached initialization
(repeated import and init in the same worker), first decode, and
warm decode. Decode timing includes opening the encoded file, selecting `sample`,
copying its native values to JavaScript and freeing both wrappers. Raw timings
and memory counters before/after each worker's loop are retained in the output.
Cold means a fresh worker/module instance; browser HTTP and compiled-module
caches are not flushed. This is a small synthetic lifecycle workload, not a
representative large-file throughput benchmark. Warm samples are pooled across
workers and remain correlated; the output makes no statistical significance claim.

Memory counters report WASM linear-memory capacity and, where the browser exposes
it in workers, JS used/total heap bytes (`null` otherwise). These are not live Rust
allocation counts, peak RSS or retained-input measurements. No forced GC is used;
capacity growth or a nonshrinking heap alone is not evidence of a leak. Benchmark
workers do not execute the conformance suite's explicit `memory.grow`. Worker
startup, termination and input transfer are outside the timed decode sections.


## Incremental native NetCDF-4 writes

`NetcdfWriter` declares dimensions and arrays without allocating their payloads, writes arbitrary
windows, and reopens supported NetCDF-4 files for updates and shared record appends. It uses
`rust-hdf5` for native HDF5 encoding and chunk indexes, with pure-Rust DEFLATE. The existing
readers, classic CDF writers, Zarr stores and JavaScript/WASM byte APIs remain available.
The incremental filesystem API is native only and writes local files, refusing a remote destination;
Pyodide and JavaScript continue to use byte exports.

Declare a schema with the existing Rust `Dataset`, `Group`, `Dimension` and `ArrayInfo` types and
`Array::declare(info)`, which has no readable payload. `Group::set_attribute_type` and
`Array::set_attribute_type` declare numeric attribute widths and validate representability.
`Dataset::from_schema_json` is the shared declaration format used by Python and the CLI:

```python
import numpy as np
import terrio

schema = {
    "dimensions": [
        {"name": "time", "size": 0, "unlimited": True, "indexing_variable": "time"},
        {"name": "station", "size": 2},
    ],
    "arrays": [
        {"name": "time", "data_type": "Int64", "dimensions": ["time"], "chunks": [3]},
        {"name": "value", "data_type": "Float32", "dimensions": ["time", "station"],
         "chunks": [3, 2], "attributes": {"_FillValue": "NaN", "valid_range": [-1, 5]},
         "attribute_types": {"valid_range": "Float32"}},
        {"name": "mask", "data_type": "Byte", "dimensions": ["time", "station"],
         "chunks": [3, 2], "attributes": {"_FillValue": 255}},
    ],
}
with terrio.NetcdfWriter.create("observations.nc", schema, deflate=1) as writer:
    writer.append("time", {
        "time": np.array([0, 3600], dtype="int64"),
        "value": np.array([[0, -1], [2, 3]], dtype="float32"),
        "mask": np.zeros((2, 2), dtype="uint8"),
    })
with terrio.NetcdfWriter.open_update("observations.nc") as writer:
    writer.write_window("mask", [1, 1], np.array([[1]], dtype="uint8"))
```

Groups accept `attributes`, `attribute_types`, `dimensions`, `arrays` and child `groups`.
Child groups declare a local `name`; arrays reference visible dimensions by local name or
absolute defining path. Dimension `indexing_variable` may be a local or absolute array path.
Scalar arrays have no dimensions. Numeric attribute types use the same names as array types.
Nonfinite floating attributes and fill use the strings `NaN`, `Infinity` and `-Infinity`.
Integers stay integers, including signed and unsigned 64-bit values beyond f64 precision.
Unknown schema fields and inconsistent shared dimension declarations are errors.

Rust `NetcdfWriter::create_with_options(path, &schema, NetcdfOptions { deflate: Some(1) })`
selects DEFLATE level 0–9; `create` defaults to uncompressed chunks. Explicit chunks are retained
on unlimited axes and clamped to fixed-axis lengths. Inferred chunks have at most 8 MiB of
decoded payload. `write_window(array, start, &Buffer)` checks exact dtype, byte length and all
bounds before writing. Windows can arrive out of order, overlap and cross chunk boundaries.
Unwritten elements keep the typed `_FillValue`, or zero when no fill is declared.
Rank-zero arrays and partial edge chunks are supported. The submitted window can itself be
large: callers control its size. Backend chunk-index metadata grows with chunk count, depending on storage layout;
this API does not promise constant total memory independent of file size.

`append(dimension, &[ArrayAppend { array, data: &buffer }, ...])` requires every numeric array
sharing the selected unlimited dimension, including its coordinate, bounds and masks, exactly
once. All batches must have the same positive record count and cover every other current axis.
Repeated occurrences of the record dimension in one array are refused. The complete batch is
validated before any extent changes. Reopening validates actual HDF5 `DIMENSION_LIST` object
identity and shared current/maximum extents, rather than accepting matching lengths alone.
Existing dimension objects and prefix values are retained. Classic CDF files, anonymous HDF5
axes, unsupported payloads/metadata and inconsistent scale relationships cannot be updated.
The supported native layouts include Terrio's previous version-1 chunk B-tree files and
netCDF-C files whose arrays use only DEFLATE, shuffle, Fletcher-32, SZIP, N-bit, scale-offset or
LZF filters. Other filters, such as Zstandard, LZ4, Blosc or bzip2, are refused before the file
is opened for mutation. Incremental create/update refuses compound
attributes before opening for mutation; ordinary snapshot copies preserve them through the
existing buffered encoder.

Creation uses a neighboring staging directory, owner-restricted on Unix. Explicit `close()` finalizes HDF5 metadata,
synchronizes the file, and publishes it without replacing an existing destination, including
one created concurrently. Dropping a new writer, or raising inside its Python context, discards
staged output. Interruption can leave the staging directory and its file, but publishes no new destination.
Unreadable source chunks during `Dataset::write`, `mdconvert` or `mdmosaic` leave
no published destination. File close does not synchronize the containing directory; applications
needing that durability must supply their own publication policy.

Updates require exclusive access until close and change the existing file in place. The backend
is opened for mutation only after a complete write/append preflight succeeds. A session containing
only rejected operations or zero-sized windows leaves the original file bytes untouched. Validation
errors after accepted operations do not add further mutations. An I/O error during a window or append can leave
some chunks written, unequal extents or incomplete trailing records; the writer then refuses
further mutations. Close finalizes what the backend can write and reports failure. Process
interruption before successful close can leave a file with missing/unfinalized metadata, which
may be unreadable. There is no rollback, transaction, multiwriter or crash recovery guarantee.
Use an application-level copy/staging policy when old-or-new publication is required. Handle
explicit close errors; flush and automatic drop cannot report successful finalization.

CLI commands expose the same operations as MCP tools with write annotations:

```sh
terrio mdcreate observations.nc schema.json --deflate 1
terrio mdwrite observations.nc --array mask --start 1,1 --shape 1,1 \
  --data-type Byte --data mask-window.bin
terrio mdappend observations.nc --dimension time --batches batch.json
```

Window data is row-major little-endian numeric bytes in a regular file whose size must equal
the declared type and shape; other files are refused before reading. Append JSON is a list of objects with
`array`, `data_type`, `shape` and `data` (a raw byte file path, relative to the batch JSON;
absolute paths and `..` components are refused).
For example, one coordinate entry is
`{"array":"time","data_type":"Int64","shape":[2],"data":"time.bin"}`; include the value
and mask entries in the same list. Each CLI update closes before returning.
