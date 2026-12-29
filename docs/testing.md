# Testing Against GDAL

`python -m pytest python/tests/test_rasterize_background.py` checks shapefile elevation edits
over an existing DEM against GDAL's update rasterization: lines and polygons, signed values,
overlaps, replace/add and all-touched modes, exact samples, nodata masks, type, CRS,
geotransform and metadata. Native regressions retain untouched UInt64 samples above 2^53
without floating-point conversion. The `vector-ops` conformance suite also compares background
edits of real NLCD data with reprojected Tennessee counties.
The Python comparison uses the installed GDAL (locally verified with 3.12.1, with 3.12.2 in
CI); GDAL 3.13.3 is the shared rasterizer's algorithm reference. CLI background-retention
and packed-output regressions run even when GDAL is not installed.

The `vector-ops` conformance suite also checks polygon fill across two row stripes
against GDAL 3.13.3 (replace and add, with and without all-touched). Its clipped
polygon, hole and multipart fixture includes shared horizontal edges and
coordinates one ULP from pixel centers. The Rust rasterizer tests compare
active edges with the scalar scanline loop, including randomized rings and
large absolute stripe origins.

GDAL is terrio's reference: drivers and operations are compared with GDAL on real-world files.
The CI jobs use different reference environments:

| Checks | GDAL / PROJ | When they run |
|---|---|---|
| Native GDAL backend and real-data Rust/Python tests (`ci.yml`) | 3.12.2 / 9.8.1 | Daily on `main` and manual runs; PRs selected by changed backend paths or `ci:gdal` / `ci:all` (backend), and `ci:real-data` / `ci:all` (real-data) |
| Frozen EPSG point generation (`ci.yml`) | 3.13.3 / 9.9.1 | In the real-data job when reference points are not cached |
| Full conformance (`ci-extended.yml`) | 3.13.3 / 9.9.1 | Daily on `main`, manual runs, or PRs labeled `ci:conformance` or `ci:all` |
| Conformance subset (`ci-extended.yml`) | 3.13.3 / 9.9.1 | PRs labeled `ci:conformance-subset`, selecting suites from changed paths |

Suites that require GDAL 3.13 run in extended CI or locally with that version. The Python
tests set `TERRIO_GDAL_COMPAT=3.12` when rasterio's (or `osgeo.gdal`'s) GDAL is 3.12 or older, so that
terrio reproduces the GDAL they compare with (see [warp](cli.md#warp)). Full conformance on
pull requests compares the point cloud filters with PDAL's on `autzen_trim.las` only;
scheduled and manual full runs include the Madison lidar (4 million points) too
(`scripts/compare_pointclouds.py --quick` skips it).

## terrio-crs on PROJ 9.9.1, the GDAL reference on PROJ 9.8.1

terrio-crs's tables and PROJ references come from PROJ 9.9.1 (EPSG v13.108). The native
GDAL backend and real-data Rust/Python jobs retain GDAL 3.12.2 on PROJ 9.8.1
(opengeos/terrio#1076); extended conformance uses GDAL 3.13.3 on PROJ 9.9.1.
A comparison whose CRS answer depends on the registry or PROJ version is handled as follows;
none is changed to agree with the older database:
- **EPSG points** (`epsg_accuracy`, `epsg_accuracy_grids`): generated with GDAL 3.13.3 on PROJ
  9.9.1 (`scripts/gen_epsg_points.py`); the tests compare terrio with those frozen values.
- **CRS listing** (`--only crs-list`, `scripts/compare_crs_list_with_gdal.py`): with GDAL on PROJ
  9.8.1, the CRSs EPSG and ESRI added or changed since (in a name, deprecation, an area of use or
  its bounds, for example) are compared with PROJ 9.9.1's values instead of GDAL's, and reported as "not compared"
  against GDAL: GDAL must have each changed field's PROJ 9.8.1 value and terrio its PROJ 9.9.1
  value, and an added CRS must match PROJ 9.9.1's entry
  (`crates/terrio-crs/tests/data/crs_list_changes.json`, regenerated with
  `scripts/gen_crs_list_changes.py` from a dump of each PROJ). Any other field difference is
  reported as one. With GDAL on PROJ 9.9.1 all are compared with GDAL.
- **ISEA** (`--only isea`): PROJ 9.9 replaced the method, so the comparison runs only on a GDAL
  whose PROJ computes isea as the frozen corpus's PROJ does, and reports its cases as not compared
  on another.
- **Frozen GDAL fixtures** (GeoKeys, GDAL's PROJJSON, geocentric and projection references): they stay
  on GDAL 3.12.x and PROJ 9.8.1, and none differs because EPSG changed.

Moving the remaining GDAL 3.12.2 jobs to GDAL 3.13.3 on PROJ 9.9.1 is a separate decision.

## Polygon ring vertex preservation

`python -m pytest python/tests/test_vertical_ring_closure.py` checks closing edges and repeated
ring vertices. The `ring-vertices` conformance suite uses GDAL/OGR to inspect the exact stored
XYZ sequence in GeoPackage and FlatGeobuf after whole writes, streamed conversions and
read/write cycles, including degenerate rings, holes and MultiPolygons (issue #1562).

## GeoPackage feature ID preservation

`cargo test -p terrio --test merged geopackage::` includes the #1220 GeoJSON
fixture, default and opt-in readback, signed 64-bit IDs, spatial filtering,
separate layers, buffered writes and atomic refusal of conflicting IDs.
`python -m pytest python/tests/test_gpkg_preserve_fid.py` verifies the primary-key
declaration, rowid aliases and R-tree integrity with SQLite. The `gpkg` conformance
suite compares explicit feature IDs on create and append with `ogr2ogr -preserve_fid`.

## GeoPackage JSON fields

`cargo test -p terrio --test merged geopackage::` checks the OGR JSON subtype
through memory and streaming reads, schema export, streamed copies, and layer
updates. The `vector-dataset` suite compares a GDAL-written GeoPackage and a
Terrio-written copy with GDAL, including exact schema, JSON text, nulls, and
geometry. SQLite and GDAL also validate the copy. JSON subtype selection uses
the schema extension's `application/json` declaration, including for all-null
columns. Unmarked text with identical content remains an ordinary string.

## Declared FlatGeobuf output

`cargo test -p terrio --lib stream::flatgeobuf` checks the stored header, types,
coordinate vectors, order, index policy and spatial filtering. It also exercises
value and size refusals, preservation of an existing destination, and temporary
file cleanup. The `flatgeobuf-output` conformance suite opens a Terrio-written
empty and populated Polygon ZM layer in GDAL. It checks exact Int16, Float32 and
Boolean subtypes, values, coordinate bits and unindexed order. GDAL 3.10.3
exposes the native FlatGeobuf JSON column as an ordinary String. The GDAL
comparison checks the JSON text and accepts String with or without the JSON
subtype. The Rust header check requires the native FlatGeobuf JSON column type.
The suite compares every feature
of two Terrio-written copies of `UScounties.fgb` with the source in GDAL, including
a spatial filter on the indexed copy.

```sh
cargo build --release
cargo build --release -p terrio --example flatgeobuf_output
python scripts/conformance.py ../terrio-data --only flatgeobuf-output --strict
```

## Grid confinement and diagnostics

`python -m pytest python/tests/test_grid_policy.py` checks the Python confinement
binding with host-default and explicit search directories, registered GTX bytes,
path and parent-component refusals, and oversized sparse grids. Refusals must emit
one `UserWarning` whether transformation raises or returns infinite coordinates,
and must not reappear during an unrelated successful call. These check Terrio's
host policy, rather than GDAL conformance. The shared warning drain includes the
standalone CRS engine's grid diagnostics for CLI and language-binding callers.

## Parquet row group pruning

`cargo test -p terrio --lib drivers::vector::geoparquet` covers native GEOMETRY
and GEOGRAPHY statistics through feature and Arrow reads, including real HTTP
range requests, original feature IDs and exact selected values. Missing,
non-finite or wrapped bounds remain conservative. The fixtures supply geospatial
statistics independently of Terrio's writer and omit covering columns.
Invalid covering bounds fall back to usable native statistics. GEOGRAPHY reads
retain the existing WKB vertex bounds and planar geometry predicates; this
optimization does not add geodesic edge intersection semantics.

The sorted attribute conversion regression checks a plain remote Parquet file,
an AND predicate with equality and BETWEEN, output projection and transferred
bytes. Conversion uses statistics before reading predicate columns, then fetches
payload only for groups containing matching rows. Remote Parquet conversions can
use the streaming conversion path. Additional tests cover combined spatial and
attribute selections, FID, nulls, coercions and unsupported expressions.

Statistics pruning supports signed integers, floating-point values and string
equality. Ordered string pruning is restricted to digit-only literals because
OGR SQL's ASCII case folding and Parquet's byte ordering differ. Unsupported
types, inexact string statistics and expressions remain candidates and use the
ordinary SQL evaluator. These are Terrio I/O and predicate-semantics checks,
rather than numerical GDAL conformance claims.

The predicate chooses the rows of the candidate groups as the row group windows
reach them: a window's groups first, then, remote, as many as the prefetcher's
budget takes of the predicate columns, or, once every group of a choice kept
rows, of all the columns read, announced together in one round trip. On
unselective data, a conversion with a limit of one still reads every predicate
column. Predicate arrays are evaluated one record batch at a time. Selected file
row IDs require eight bytes per matching row, in addition to the row selections.
An unselective LIKE regression records this behavior with HTTP ranges and a
one-row conversion limit. Remote conversion
regressions also check credentialed STAC policy refusal before any request and
removal of a partial output after a corrupt Parquet page fails decoding. A streamed conversion that
fails after it started writing over an output that was already there leaves that file as it was, with
no temporary file, and one that succeeds writes the file a new output gets.

A bbox read of a GeoParquet file with a covering column through the Arrow stream
(`open_geoparquet`, `terrio.pyogrio`, `open_stream(bbox=...)`) reads the covering
column of the candidate row groups when it opens, then the other columns of the
row groups with rows in the rectangle only. It reads the covering column of every
candidate before the first batch.
`cargo test -p terrio --lib a_remote_bbox_read_fetches_only_the_covering_column`
checks over HTTP that row groups whose statistics overlap the rectangle but hold
none of its rows fetch no more of their other columns than the block or two a
neighbouring read covers. The covering column is announced to
the prefetcher within its budget
(`the_covering_pass_announces_within_the_prefetchers_budget`), and a failed
announcement loses only its prefetch
(`a_failed_covering_announcement_does_not_fail_the_open`).

## Repeated GeoParquet columns through Arrow

`python -m pytest python/tests/test_vector_duplicate_columns.py python/tests/test_pyogrio_arrow.py`
checks repeated attributes through Arrow stream export, `read_arrow` and Arrow-backed
dataframes. Generated suffixes reserve existing declared names and remain stable
when selecting a single column or filtering by bbox. Covering-struct and geometry
filters, multiple row groups, Snappy/Zstandard, nested types, nulls and field
metadata are covered. Native regressions run with
`cargo test -p terrio --lib drivers::vector::geoparquet_arrow::tests`.
This is Terrio's naming policy, checked against independently written positional
PyArrow columns, rather than a GDAL naming-conformance claim.
The Arrow filter uses geometry bounding boxes; this does not claim identical row selection to an exact
geometry-intersection filter.

## Input isolation and diagnostic privacy

`cargo test -p terrio --lib loaded_definitions_discard_saved_output_targets` checks
that loaded GDALG definitions discard embedded write/checkpoint destinations.
`cargo test -p terrio --lib ops::vrt::virtual_raster` checks that direct remote
VRTs reject local and ambiently credentialed sources. Query-bearing URLs preserve
provenance, STAC selectors keep their dispatch priority, and public remote subdataset
sources use the policy of their backing file. Public sources remain lazy;
consent can be granted and revoked, including for cached source reads. Remote XML
and decompressed archive members are refused above 64 MiB, including VRTs beneath
STAC-looking service paths. Remote JSON probes cannot spill VRT content into a
file-enabled reader, including long prologs, case variants and UTF-16 XML; ordinary
UTF-16 KML remains readable. These are Terrio host
policies, rather than GDAL numerical conformance claims. CLI pipeline tests and
`python/tests/test_pipeline.py` cover saved-output consent and overwrite behavior;
the Node pipeline tests check the same default and explicit byte-export opt-in.
The GDAL pipeline comparison explicitly allows saved outputs for its trusted
named-checkpoint cases, corresponding to GDAL's write-in-stream opt-in.
`cargo test -p terrio --lib document_caps_bound` checks initial HTTP bodies with
ignored ranges, large ingestion settings and missing Content-Length: declared
oversized bodies remain unread and unframed bodies stop after the cap plus one
sentinel byte. With the optional backend, the remote VRT tests also refuse GDAL
fallback under extensionless and misleading names, including long XML prologs.
Failed HTTP and archive-member prefix inspections must also refuse the GDAL
closure after a native parser refusal, preserving the original error.

`python/tests/test_pyogrio_buffer_routing.py` checks unsupported single-file and
multi-file ZIPs through paths, bytes, named buffers and open files. Reads and
layer inspection must name the archive (or `buffer`) rather than extracted or
spilled files. Explicit `/vsizip/.../member` refusals retain that virtual path,
including the GeoPackage layer-list shortcut. A malformed GeoJSON buffer retains
its parsing reason and caller-visible name. The native regression is
`cargo test -p terrio --lib vector_archive_member_refusals_name_the_requested_location`.

`python/tests/test_crs_input_safety.py` checks that Python CRS strings and dataset
metadata cannot implicitly read a host file. Literal EPSG/WKT/PROJ definitions
remain supported; trusted Rust and CLI file parsing has separate coverage in
`crates/terrio-crs/tests/definition_files.rs`. A stored definition whose `init` names
a file (`+init=FILE:KEY` in a `.prj` or a GeoParquet `crs`, whatever separators PROJ accepts
around it, as a JSON object of PROJ parameters, or in a WKT or PROJJSON PROJ4 extension or
PROJ-based method) is exported without a CRS through the Arrow stream, `to_geopandas` and
`terrio.pyogrio`, and is never given to pyproj, whose PROJ would open the file when it reads
the CRS or builds an operation from it: the test names a pipe that another process answers
and counts its opens. `+init=epsg:<code>` keeps its CRS, and so does a PROJ4 extension
without an `init`, such as Web Mercator's. Without pyproj, the Arrow stream does not pass such
a definition on either. The xarray accessor's CRS from CF grid-mapping attributes, read
through pyproj for CF names and for a `spatial_ref` or `crs_wkt` terrio refuses, gives no CRS
when an attribute pyproj parses (`crs_wkt`, `spatial_ref`, `geographic_crs_name`,
`geopotential_datum_name`) holds such a definition, as text, PROJ parameters or an
`auth:code` pair, without opening the file; other attributes, such as `comment`, are not read.
The PROJJSON of a `crs` attribute whose PROJ string has `+init=epsg:<code>` and another `init`
naming a file is written from terrio's reading of it, without opening the file.

`python/tests/test_input_container_safety.py` checks archive provenance, rooted
and escaping Zarr keys, normalized key collisions, and closed VRT source maps.
The VRT checks include unmapped local and remote sources, uploaded source bytes,
and explicit file-based opens. Core regressions cover archive extraction aliases,
portable remote download basenames, mask sources, and RPC DEM references.
The catalog tests keep VRT bytes in the closed-source-map opener for both reading
and overwrite inventory, including XML declarations and `GDAL:`/`NETCDF:` name
prefixes, prolog comments beyond the identification header, and rejected extra
document roots and GDAL-accepted case variants. Direct paths and
already-open native handles retain file-based lookup. Archive diagnostic tests
check formatted Python exception chains and native sidecar/directory failures
for private extraction paths. Named malformed CRS and MIF-header refusals remain
terminal under the optional GDAL fallback.

The Python tests of `driver=` lists include a derived one,
`test_a_driver_list_takes_a_dataset_only_for_the_driver_it_opens_with`: it gives each raster
dataset terrio writes (a file with the files beside it, or a directory) and an ERDAS Imagine file
the name of every raster driver, as local files and as zip archive members, and checks that
`terrio.check_drivers(path, [driver])` lets a dataset through only when
`DatasetReader(path, driver=[driver])` and `terrio.open_raster` open it with that driver. The
check knows the formats the readers find whatever the name: an Imagine file by its header, an
ENVI or EHdr data file by the header beside it, an SRTM tile by its name and size and a Zarr
store by its metadata files, in an archive's member as in the copy the readers extract, which
must hold the size the member declares. The native regressions are `cargo test -p terrio --lib -- a_format_a_reader_takes_whatever_its_name_is_identified_by_its_content an_archive_member_is_identified_as_its_extracted_copy_is a_member_holding_fewer_bytes_than_it_declares_is_refused`.

`python/tests/test_diagnostic_url_safety.py` uses a loopback range server and fake
credentials to check exceptions, multilayer warnings, notebook display logs, and
CLI stderr. It checks custom authentication parameter names as well as signed URL
parameters and userinfo. A successful raster read verifies that the network still
receives the original query. Diagnostic redaction never rewrites request URLs.
Standalone schemeless signed locations and percent-encoded credential separators
are redacted too. Literal `?` filenames, Windows verbatim prefixes and bare words
such as "unexpected token" remain intact when no credential parameter is present.
The same policy applies to schemeless `#` fragments. Bare schemeless suffixes
without a `name=value` credential parameter remain literal filenames or keys;
queries and fragments of locations with a URL scheme are always redacted.
An object whose key holds a `?` or `#` (terrio reads `s3://bucket/dem.tif?X-Amz-Signature=...`
as such a key) is requested with them percent-encoded (`%3F`, `%23`).
`cargo test -p terrio --lib without_what_follows` checks that the HTTP layer's messages name its
request URL without what follows them, and that the errors of its copy and batched deletion, and a
copy report's entries, name it as the rest of terrio does (`s3://bucket/dem.tif?<redacted>`).
An error that quotes a service's reply (a refused write, copy, deletion or service request) shows
the keys and URLs the request names, each URL a redirect led to among them, up to their `?` or `#`
wherever the reply repeats them, raw, XML-escaped (with entities or character references),
percent-decoded or percent-encoded, also where echoes overlap or run across the end of the quoted
excerpt; each test answers with a reply that does:
`cargo test -p terrio --lib -- quoted_replies refusals_quote`.
A JPEG 2000 file and a GRIB2 file cut short, read lazily through `terrio.rio.open`,
`terrio.open_raster(..., lazy=True)` and `terrio.info`, fail in their decoders, whose
errors name the file without its query; the whole exception chain is checked. The native
regressions are `cargo test -p terrio --lib the_error_of_a_remote_file_names_it_without_its_query`.
`cargo test -p terrio --lib outputs_without` writes to outputs that are not local (URLs
with a query or a password, a `/vsis3/` name) and to names whose query hides the extension,
through the raster, vector, in-memory, streamed vector and point cloud writers, and creates point
cloud files in a directory that does not exist: each error names the output without its userinfo,
query and fragment, and a local name, `?` included, as given.
`test_write_errors_redact_output_credentials` writes through `terrio.rio.open` to remote outputs,
with and without a driver, and checks the whole exception chain.
`cargo test -p terrio --lib a_user_name_before` and
`test_a_user_name_before_a_bucket_is_neither_named_nor_sent` read, list and copy to names with a
`user:password@` before a bucket or container (`/vsis3/`, `/vsiaz/`, `/vsigs/` and their URL forms):
each is refused without a request, and its error leaves that part out.
`cargo test -p terrio --lib refused_locations_are_named` opens EPT datasets in a remote archive and
in a byte range of a URL, which the EPT reader refuses, and checks that the refusal names them so.
`cargo test -p terrio --lib locations_without` opens missing names that terrio reads as local
paths but that are written as locations (URLs of schemes terrio does not read, such as `ftp://`
and `gcs://`, and `/vsi` prefixes it does not read, such as `/vsis3_streaming/`): alone, with
the extension of a reader that words its own errors (JPEG 2000, netCDF, HDF5, Arc/Info grid,
SRTM tile, Zarr store), or wrapped in a subdataset name (`NETCDF:"gcs://...":var`,
`GTIFF_DIR:1:...`). It also opens an `az://` location whose account name is not valid. The
opens are `open`, `open_raster` (eager and lazy), `open_vector` and `info::info_path` (on Unix,
without the `gdal` feature). It checks that each error names the location without its userinfo,
query and fragment, and that a local file name, `?` and `#` included, is shown as given.
`cargo test -p terrio --lib staging_errors_name` (requires `netcdf-hdf5`, on by default) writes a
netCDF snapshot, an incremental netCDF file, an XYZ file and dataset indexes (a GeoPackage when
`sqlite` is enabled, and a shapefile, whose files are staged in a directory) under
`ftp://user:FAKE-TOKEN@example.com/dir` and `ftp://example.com/dir` on Unix, which terrio reads as a
missing local directory: each error keeps its kind and names the directory as
`ftp://example.com/dir` without the staging path, while the error of a missing local directory still
names the staging path.

## Configuration alias precedence

`cargo test -p terrio --lib config::tests::` checks scope ordering, alias priority,
explicit unsets and thread isolation. `python/tests/test_config_alias_precedence.py`
adds 24 real-I/O checks: TIFF sidecar metadata and file discovery across both
aliases and nested scopes, restoration on exit, and HTTP User-Agent/retry
settings applied to a loopback server. Spare-reader tests hold the primary reader
on another thread and verify nested aliases and explicit unsets survive reopening.
Ordered worker snapshots retain the same scope boundaries; flattened
`thread_options()` remains an introspection API. Every scoped alias wins over process
environment values or outer scopes. This alias policy is specific to Terrio;
it is not a claim that GDAL understands the `TERRIO_` option names.

## Additional HTTPS trust

`python -m pytest python/tests/test_https_additional_ca.py` generates an ephemeral
CA and localhost certificate with OpenSSL, then reads real TIFF windows through
loopback HTTP and HTTPS range servers. It checks both CA option aliases, nested
scope isolation, untrusted issuers, hostname mismatches and malformed/missing
bundles. Warm-cache tests retain cached responses between trusted and untrusted
opens. The native constrained-anchor regression includes an unconstrained DER
copy of a public root and verifies that every compiled Mozilla anchor, including
its applied name constraints, remains unchanged. HTTP and HTTPS CONNECT proxy
tests verify tunneled reads, and a stalled TLS peer checks the handshake timeout.
The successful reads use partial byte ranges and transfer less than the source
file. These are native TLS trust-policy tests, not a GDAL
conformance claim. OpenSSL is only a test fixture generator, not a runtime
dependency.

## Legacy TLS servers

The `http` tests answer terrio's ClientHello as legacy servers do, from loopback TCP servers
without OpenSSL: with a `protocol_version` alert (a TLS 1.0 or 1.1 server), a
`handshake_failure` alert (no cipher suite in common), and by closing the connection without
a word (servers offering only CBC suites). Each error must name the cause on the default client
and on the `TERRIO_HTTP_UNSAFESSL` one, and the same close on plain HTTP must stay an HTTP
error. The certificate hints (SHA-1 or MD5 signed chains, RSA keys shorter than 2048 bits) are
checked from rustls' errors. The responses and errors were taken from OpenSSL 4.1 `s_server`
configured as each kind of server (`-tls1_1`, `-cipher AES128-SHA`, `-sigalgs RSA+SHA1`, a
1024-bit RSA key, a certificate signed with `-sha1`), and from `gis.police.pl` and
`uslugi.wrotamazowsza.pl`, which offer only `ECDHE-RSA-AES256-SHA384`.

## Failed native Zarr reads

`cargo test -p terrio --lib a_failed_waiting_read_cancels_a_stalled_response`
checks the shared waiting-worker path used by remote Zarr chunks and shard runs:
a failed request cancels a stalled response-header wait or a long retry delay,
including nested waiting workers and either request index failing. The initiating
HTTP error survives cancellation, and a subsequent request on the calling thread
still succeeds.

`python -m pytest python/tests/test_stac_geozarr.py` also reads a real two-chunk
Zarr store over loopback HTTP. One body stalls after its first byte while the
other chunk returns 400. Both chunk orders must return the 400 before the stalled
body is released, and rereading the same dataset after recovery must return all
four values exactly. These are Terrio cancellation and lifecycle checks, rather
than GDAL numerical conformance comparisons. Response waits use the existing
50 ms cancellation polling; DNS resolution, connection establishment and
non-HTTP computation are outside this cancellation mechanism.

## Server-runtime parallel range pieces (#865)

`cargo test -p terrio --lib sparse::tests::parallel_pieces` checks request-slot
allocation, exact range coverage, block alignment, partial final blocks, small
and already saturated rounds, large block sizes and overflow boundaries. The
shared `sparse::parallel_ranges` planner fills up to twelve slots, with pieces
of at least 1 MiB (the native HTTP client's pieces) or one larger block, so a
window's tile runs of under 2 MiB stay one request each, as terrio's Python
module sends them. Existing short ranges stay intact.

After rebuilding the Node package, run:

```sh
node --test --test-name-pattern='long adjacent tile runs' js/tests/node.test.mjs
```

The test serves an uncompressed tiled COG over real HTTP and gates responses
until another request starts, with a watchdog for the unfixed single request.
It checks concurrent pieces in a server runtime, the unchanged merged request
with a browser document present, exact UInt8 values, identical fetched bytes,
and no new requests on a warm read. Opening/header probes keep their existing
request growth policy.

`node --test --test-name-pattern='tile rows' js/tests/cog.test.mjs` reads a
window across four uncompressed 512 KiB tiles with terrio-js/cog, from one
handle and from four handles at once. Each read sends two requests, one per
tile row, and returns the full module's values exactly.

`node --test --test-name-pattern='runs the native reader sends' js/tests/zarr.test.mjs`
reads a window of four 128 KiB inner chunks of one Zarr shard with terrio-js/zarr
(the shard's index and one request for each row's pair of chunks), then the whole
shard (two requests), and compares the values exactly; shard reads are not split
further to fill the requests in flight. `cargo test -p terrio --test remote_zarr
caller_fetched_shard_reads` checks the same runs on the shared path, and
`cargo test -p terrio --lib sparse::object_tests` that a range inside a part
already fetched is not requested again.

A local comparison used the existing `usgs_dem.tif` fixture (3612 by 3612,
Float32, 51,486,544 bytes), Node.js 26.13.1 and geotiff.js 3.0.5. Baseline and
candidate used matching single-threaded core WASM release builds with
`--no-default-features` and no wasm-opt. The loopback server served a preloaded
file buffer. Each number is the median open-plus-first-read time from three
fresh processes, with libraries interleaved in rotating order:

| Per-connection response pacing | Baseline | Parallel pieces | geotiff.js |
| --- | ---: | ---: | ---: |
| Unrestricted loopback | 830 ms | 849 ms | 5022 ms |
| 64 KiB every 4 ms | 3194 ms | 955 ms | 5014 ms |

The unrestricted case has about 2.3% overhead in this run; the paced case
isolates a per-connection throughput bottleneck. Both Terrio builds made one
64 KiB opening request and fetched 38,182,736 response-body bytes for the read.
The candidate used twelve data requests in place of one. geotiff.js used two
opening requests (2048 bytes) and 192 data requests (38,162,102 bytes).

All 13,046,544 Float32 values were byte-identical to live GDAL 3.13.3, including
nodata samples. The Float32 type, nodata value, all six geotransform coefficients
and EPSG:4269 also matched exactly across both Terrio builds and geotiff.js.
These measurements cover this local-server fixture and the selected pacing
conditions; endpoint and network behavior determine the benefit elsewhere.
## Parallel range reads across fork

`cargo test -p terrio --lib a_fork_cancels_and_joins_parallel_range_requests`
runs a real Linux fork while two HTTP range responses are held open. The fork
cancels their response waits and joins the range workers before copying the
process. The child must run parallel work, and the parent must reread both
ranges correctly on the same reader after the server recovers. Four range
requests are observed: two abandoned requests, then two successful retries.

`cargo test -p terrio --lib waiting_workers_are_counted_cancelled_and_fall_back_during_a_fork`
checks the worker lifetime, cancellation, serial fallback while a fork is already
in progress, and a cancellation flag published after a fork inspects the
registry. The registry mutex joins the locks held across fork, including when
two threads fork concurrently.

Cancellation is process-wide: a libc fork from any application thread cancels
all active parallel range batches, including reads whose own callers never
fork. Those concurrent readers receive an I/O cancellation error and may retry
after the fork, as the recovery test does. Existing serial-read and Zarr fork
behavior is unchanged. Cancellation covers response waits and retry delays.
Because range workers are now counted, a fork also waits for their DNS and
connection setup phases, which cancellation cannot interrupt. The default
connection timeout is 30 seconds; DNS has no Terrio-configured timeout and can
hold the fork until the resolver returns. These are lifecycle and I/O checks,
not GDAL numerical comparisons.

## Remote-read locks across fork

`cargo test -p terrio --lib each_remote_read_lock_is_handed_off_across_a_fork`
runs on Unix, including macOS. It independently checks the file-cache, host/file
statistics, path-options (reader and writer), retry-warning and process-agent
locks. Direct probes verify that `http::hold_for_fork` holds every lock. Each
lock is then held alone by another thread while the process forks: the child's
snapshot must show that the holder began releasing it, and both child and parent
must be able to acquire it afterwards. The scenario runs in its own test process
with bounded timeouts.

This regression sends no remote requests and initializes no HTTP agents in the child. The
read-in-child test remains disabled on macOS because of an intermittent SIGTRAP
whose cause is unconfirmed (#696). Lock hand-off coverage does not establish that
system networking libraries are safe to call after a multithreaded fork.

## Mixed-validity coordinate batches

`python/tests/test_rio_transform_batch.py` verifies that rio coordinate and
geometry transforms fail in one native batch with `TransformError` (matching
rasterio) when any point fails or batch setup fails, without per-point retries.
Native `transform_points` retains its strict default and optional
`errcheck=False` mode in 2D and 3D (where valid points stay equal to the
all-valid batch and failed ordinates become positive infinity). Invalid CRS
definitions and array lengths still raise in the native API.

`python scripts/conformance.py DATA --only transform-batches --strict` requires
all 22 tests, including two 1,000-point Natural Earth populated-place batches
transformed to EPSG:3857 and EPSG:3395. Valid coordinates agree with GDAL via
rasterio within 1e-7 metres; inserting a NaN raises in both `terrio.rio.warp`
and rasterio, while `terrio.transform_points(..., errcheck=False)` preserves
the remaining 999 coordinates within 1e-7 metres. The reference for local
validation is GDAL 3.12.1. Timing is measured separately; the regression uses a
deterministic native-call count instead of a timing limit.

## Transformed polar bounds

`cargo test -p terrio-crs --lib transform_bounds` checks pole inclusion,
antimeridian-crossing expansion, explicit edge densification and diagnostics.
`python/tests/test_transform_bounds_poles.py` checks Python and xarray, including
the northern and southern NSIDC 25 km grid extents from #903, and
`python/tests/test_transform_bounds_antimeridian.py` checks antimeridian-crossing
boxes from #1613 across geographic, Web Mercator, UTM and polar CRSs.
`terrio info` and operations use the same CRS implementation.

`python scripts/conformance.py ../terrio-data --only transform-bounds --strict`
compares 48 polar and regional boxes with live GDAL via rasterio: four polar
stereographic CRSs, EPSG:4326/OGC:CRS84 targets, and 2, 21 or 40 interior points
per edge. Pole latitudes and full longitude endpoints must be exact; other
bounds allow absolute error of 1e-8 target units. Regional UTM checks also
require no warnings from synthetic pole probes. The reference for development
is GDAL 3.12.1 via rasterio 1.5.0. Non-identity antimeridian crossings into a
wrapping geographic target expand to the scalar `[-180°, 180°]` longitude range
(in the target's angular units) rather than returning wrapped `min_x > max_x`
bounds, which are outside this comparison's scope.
Poles on an edge retain GDAL's edge-sampling behavior; only an interior pole
forces the full longitude range. Sampling counts above 65,536 per edge are
refused. The conformance runner clears inherited pytest options and requires
all 48 comparison results in its JUnit report before declaring agreement.

## Polar-edge source windows

`python/tests/test_warp_polar_edge_windows.py` checks 15 tiles beside either pole,
including north-up and sheared grids. Its 60 parameterized checks cover nearest
and average, both compatibility selectors, ordinary/dense edge sampling and the
default policy as a control. Every covered center must be written, and the
chunk-dependent planner must include both stored longitude edges when adjacent
samples cross the cut. An orthographic control exercises invalid corners and
the interior-grid fallback without writing outside the projection's domain.

The lazy HTTP regression reads 802,816 bytes in two requests from a
12,978,366-byte global COG. The rectangular source window includes all longitude
columns but only the necessary latitude rows. More columns are read in the
affected chunks to retain their meridian side. These are coverage and I/O checks,
not a numerical GDAL parity claim; regional and multi-turn placement rules remain
separate.

## Supplied COG overviews

`python scripts/conformance.py DATA --only supplied-overviews --strict` runs
`scripts/compare_supplied_overviews_with_gdal.py` (osgeo, GDAL 3.13.3). Each of its four
cases writes a GeoTIFF whose overview bands GDAL created at `gdaladdo`'s ceil sizes and the
script then filled by hand. GDAL copies it to a COG with `OVERVIEWS=FORCE_USE_EXISTING`, and
terrio writes the same levels supplied as arrays (`Raster.write(overviews=[...])`). Level
sizes, nodata and a metadata item must be GDAL's. Samples must be exact for DEFLATE, ZSTD and
LZW. LERC levels must lie within `MAX_Z_ERROR` plus one Float32 spacing of the supplied
values (the decoded sample's rounding; GDAL's own levels need the same allowance), with nodata
pixels exact; the two LERC encoders' bytes are not compared.

## COG copies of source overviews

`python scripts/conformance.py DATA --only cog-copy-overviews --strict` runs
`scripts/compare_cog_copy_overviews_with_gdal.py` (osgeo, GDAL 3.13.3). Each of its 15 cases
builds a GeoTIFF with GDAL (overviews at `gdaladdo`'s sizes, factors 3 and 9, more levels than a
COG computes, a per-dataset mask with masks of its own at every level or written after the
overviews, an external `.ovr`, none at all) and converts it to a COG with GDAL's COG driver and with terrio's `convert` and
`Raster.write`, with `OVERVIEWS` left at `AUTO` or set to `FORCE_USE_EXISTING`,
`IGNORE_EXISTING` or `NONE`, and `OVERVIEW_COUNT`. The number and sizes of the levels, every
sample of every band at every level, every level's mask, nodata, geotransform, CRS, the COG's
`IMAGE_STRUCTURE` and the `RESAMPLING` of the first overview of band 1 are exactly GDAL's, and so
is the dataset metadata of `convert`'s output and of `Raster.write`'s when it copies overviews
(a lazy `Raster.write` of a source with none leaves the dataset's metadata items out, which the
comparison does not check). The `INTERLEAVE` of a band-interleaved source is not compared (terrio writes pixel
interleaved COGs; GDAL keeps the source's when the call gives no `COMPRESS`).

On the matrix fixtures (`~/.cache/terrio-bench/matrix/geotiff`) the 16 GeoTIFFs with overviews,
converted with default options, have every overview level (and the full-resolution image) equal
to `gdal_translate -of COG`'s, where terrio used to compute cubic overviews (5,418,546 of
22,282,240 overview values of `u16_deflate_p2` differed, by up to 156). Nodata, georeferencing,
metadata and `IMAGE_STRUCTURE` match too, but for the `INTERLEAVE` of the two band-interleaved
fixtures (see above).

## BigTIFF creation options

`python scripts/conformance.py DATA --only bigtiff --strict` runs
`scripts/compare_bigtiff_with_gdal.py` (osgeo, GDAL 3.13.3). Its 17 large cases create the same
empty image with GDAL (`SPARSE_OK=TRUE`, as `gdal_create`) and with `terrio create-raster`, on
both sides of the sizes where GDAL's choice changes: 4.2 GB of padded tiles for `IF_NEEDED`
and `NO` (uncompressed images only), 2 GB for `IF_SAFER` (compressed or not), strips unpadded,
every band counted. Each pair must be two classic TIFFs, two BigTIFFs or two refusals, and GDAL
must read terrio's file. Blocks of zeros are left out, so no file takes more than a few
megabytes. Its 16 small cases convert a Float32 raster to GeoTIFF and COG with each policy,
compressed or not: a classic TIFF unless `BIGTIFF=YES`, as GDAL's, read back by GDAL sample for
sample.

The unit tests of `drivers/gtiff_write.rs` hold the same thresholds, and the COG case GDAL's COG
driver measures (its overviews count, unpadded). Where GDAL writes a classic TIFF that later
fails past 4 GiB (`IF_NEEDED` with compression), terrio writes a BigTIFF when the file is known
to exceed 4 GiB (written whole, or a COG) or estimated to (rows written as they come, a quarter
more than the uncompressed samples): a known difference, which the suite's 4.2 GB DEFLATE case
reports as not compared.

## TIFF block metadata

`python scripts/conformance.py DATA --only tiff-block-tags --strict` requires
all 15 checks in `python/tests/test_rio_block_tags.py`, including corrupt-table
open-time refusal and propagation of a native corruption exception at the facade
query boundary. TIFF-domain
`BLOCK_OFFSET_x_y` and `BLOCK_SIZE_x_y` items match the file's chunk arrays and
GDAL exactly for tiles, strips, classic TIFF, BigTIFF, planar/interleaved bands,
complex samples, MemoryFile, overviews and real Landsat data. External overview
offsets refer to the `.ovr` file. Block items are queried individually and are
not enumerated in `tags()`.

The loopback HTTP COG test measures transferred bytes and requests. Opening
the dataset and querying all base blocks transfers less than one quarter of
the file; repeated queries send no additional requests. The implementation
reuses the lazy reader's chunk tables and does not decode pixels for metadata.
Local validation uses GDAL 3.12.1 through rasterio.

## Periodic geographic storage

`python/tests/test_warp_longitude_period.py` checks all 14 resamplers, both grid
policies, four destination CRSs, nodata, polar meridian pixels and the excluded
south latitude edge. Rust regressions also compare whole and small-memory
chunks, reversed source columns, and a 400-grad longitude period. Regional and
multi-turn source placement rules remain separate.

`cargo test -p terrio --lib chunk_dependent_windows_` warps a world source
symmetric about the 180° meridian, stored from 180° W and from 0°, and a regional
source from 120° E to 120° W, into UPS North windows on either side of it, with
chunk-dependent bilinear and cubic at the 3.12 kernel scales and exact
transformations. Windows touching the meridian, whose samples on it resolve to
180° E, and windows reaching 1 km across it give mirrored values within 1e-9. An
impulse beside the meridian, in the world or the regional source, reaches the same
three columns of the window across it as of the window 1 m short of it. With
`periodic_longitude` off, the windows touching and crossing the meridian keep the
stored span of the world source, and the impulse reaches more of their columns.
`cargo test -p terrio --lib a_regional_chunk_across_the_180th_meridian` checks the
source columns behind the scale of the window touching or crossing the meridian
from regional sources: its samples' arc a turn away, cut at the source's east edge
as the window 1 m short of the meridian has its columns cut, and the stored width
once the arc reaches both stored edges across a gap at the meridian.
`python -m pytest python/tests/test_warp_meridian_mirror_kernels.py` checks the
mirror windows of a 0.25° source through `reproject` and the block reads of a
`WarpedVRT`.

`python scripts/conformance.py DATA --only longitude-period --strict` requires
twelve real Natural Earth country-coverage comparisons. The same values stored
from 0° and from 180° W agree within 1e-8. Nearest, average and chunk-dependent
bilinear match GDAL 3.12.1 within 1e-6. Stable bilinear uses per-pixel scales and
differs from GDAL's chunk sampling by up to 0.411959 on this binary land field.
Exact `sum` differs by up to 0.010157 per Mercator pixel, while both retain the
same 15,276 source-pixel area total within 1e-6. These policy differences are
reported explicitly rather than treated as pixel-identical agreement.

`python/tests/test_warp_wider_source_placements.py` checks the 361-column source
from #884: its crossing 2-degree pixel sums to 20. Distinguishable edge values
check every area method under both sampling policies, with increasing and
decreasing source longitudes. The preferred placement keeps its existing
greatest-overlap rule; only the uncovered part uses another placement, clipped
to exclude duplicate longitudes. Quantiles retain their existing sample-count
policy, while average, RMS and mode retain coverage weights.

Four Natural Earth comparisons match independent column-area integrals and
Terrio's single-turn control within absolute 1e-9. Against GDAL 3.12.1, average
agrees within 1e-9; GDAL's approximate sum weights differ by up to 0.02785515
(a 0.03 absolute bound), rather than providing pixel-identical agreement.
The extra stored column duplicates the first column, so either preferred copy
represents the same field. These are
included in `longitude-period`. Rust tests independently check fractional clips
of tilted quadrilaterals within 1e-12 and require bit-for-bit equality between
whole-window and two strip-based sums. Loopback HTTP tests measure range traffic
under both grid policies: 1,916,928 bytes in two requests from a 9,749,624-byte
COG. Source windows remain rectangular and can span the
source's full longitude width, while retaining a bounded latitude window.

Nodata mode-tie regressions require source-column order after ownership clipping,
even when the preferred placement is at the high-column edge. Sources of 721 and
1081 columns exercise complete preferred placements under every area method and
both sampling policies. Chunk-dependent area windows include the final fractional
column of that placement, as stable windows do.

A 10,801 by 512 UInt16, three-turn local source uses one lazy reader and requests
749,632 decoded pixel bytes under either sampling policy. At a 262,144-byte planning
budget it makes 12 strip reads, versus one read at 64 MB. Measured local debug
warps, including opening that reader, took about 9 to 11 ms with the tight budget;
timings are observations, not test thresholds. These counts measure decoded read
requests, not filesystem traffic or a total-process memory ceiling.

`python/tests/test_warp_regional_longitudes.py` checks all 14 resamplers under both
grid policies for a Pacific source stored past 180 degrees and a rounded near-full world.
It separately checks meridian ownership and the rounded world's actual tiny gap. The two
regional Natural Earth nearest-neighbor comparisons match GDAL 3.12.1 exactly. A small
regional COG footprint a turn from its stored numbering transfers 147,456 of 13,107,613 bytes
under each policy in local validation, using range requests.

`python/tests/test_warp_meridian_footprints.py` adds 16 analytic checks across
both compatibility selectors and grid policies. Eight further curved-coarse
checks preserve sinusoidal min/max footprints whose corners extend beyond half
a turn from the center; proposed wraps must narrow the span and retain that
center. Three NSIDC pixels west of,
on and east of the cut keep bilinear/cubic sampling local; `sum` agrees with
their transformed quadrilateral areas within relative 1e-6 and absolute 1e-8.
Two UPS pixels with a corner at the pole and on the meridian retain mirrored
sum areas within relative 1e-8. The two additional real-data comparisons check
NSIDC bilinear and sum against GDAL within absolute 1e-8, under both policies
and both longitude storage layouts. A separate stable cubic comparison on
those three country-coverage samples measured a maximum absolute difference
of 0.032862 from GDAL 3.12.1; exact cubic agreement is not claimed.

The lazy HTTP test measures 212,992 bytes in two requests for a footprint
crossing 0° in a 2,089,218-byte COG. Both stored edges contribute without a
whole-file download. A contiguous source window crossing the cut can include
all columns, while retaining a narrow range of source rows.

A separate 129,600-column by 512-row COG measurement exposes that cost at a
larger width. The old one-sided result was 4.0 after 131,072 bytes in three
requests; the corrected result is 3.6 after 16,711,680 bytes in ten requests,
from an 84,831,353-byte file. The current rectangular source-window interface
reads the intervening columns of the selected tile-row band. Reading two
disjoint edge segments would require a separate source-window interface change;
this fix does not claim that boundary I/O is proportional to the output width.

The coarse bilinear regressions use an independent periodized triangular
filter, compare a rotated storage layout, and retain finite-clipping controls
for regional sources. A full-world filter on constant rows gives the global
mean. These replace finite-edge expectations that conflict with periodic
source extension, across both kernel versions and exact/approximate transforms.

## Declared vector feature cursors

`cargo test -p terrio --lib vector::cursor::tests` checks empty declarations, exact
ring coordinates, both FlatGeobuf index modes, signed GeoPackage IDs, locators,
and refusal of oversized or unsupported records. `cargo test -p terrio --test
vector_cursor_limits` tests a FlatGeobuf record with repeated references to one
coordinate array. On Linux, an isolated subprocess verifies refusal before the
decoded array would exceed its address-space limit. The `vector-cursor` conformance
suite compares the Rust cursor's declared field names and types, CRS authority
code, native GeoPackage IDs, field values, and geometry WKB against GDAL/OGR. It
uses `UScounties.fgb`, `countries.gpkg`, and an unindexed FlatGeobuf written by
GDAL from `countries.geojson` in a temporary directory. Run
`python scripts/conformance.py DATA --only vector-cursor --strict` with the GDAL
Python bindings installed. The real-data check only runs on explicit request.

## Vector source ranges

`python/tests/test_pyogrio_buffer_sources.py` compares named files with bytes,
bytearrays, memoryviews and streams, including KMZ, XLSX, newline-delimited
GeoJSON and DXF. It checks dataframes, layer listings and metadata, preserves
named file-object extensions for CSV, and verifies multi-layer KMZ containers.
These are Terrio path/buffer consistency checks, separate from the GDAL
comparisons below. Shared Rust byte-probe tests distinguish ZIP containers by
their directory entries without decompressing their contents; ordinary readers
still validate the selected dataset and enforce driver policy.

`cargo test -p terrio --test vector_stream_ranges` checks eager/streamed ranges,
STAC asset forwarding and MVT directories/tiles. The memory range tests exercise
filesystem-free codecs, including multi-layer and archive readers. Ranges count
live features after a driver's candidate filtering, once per selected layer.
Zero retains an empty layer with its schema. Pyogrio's compatibility facade
retains its separate convention that `max_features=0` means unbounded.

The Linux CSV regression measures the number of live input handles and the file
cursor after bounded and full reads. Schema discovery still scans the file;
the feature reader stops after its prefetched prefix for a bounded range. A
portable source counter also checks that a zero limit decodes no feature batches
and a satisfied limit never requests another batch.

FlatGeobuf streams scan features sequentially even when an index exists; indexed
bounding-box filtering happens before range counting, but does not use the index
to avoid those reads. No indexed-read byte reduction is claimed here. Without an
index, both eager and streamed readers retain all features as spatial candidates,
so a bounding box does not remove features on that path. Eager codec reads and
the GDAL fallback materialize a layer before slicing its feature range. A small
range therefore does not reduce their decoding memory or GDAL vector-budget
charges. Native Python `terrio.open_vector` keeps its existing whole-dataset API;
Python callers use the pyogrio facade for range parameters.
Skipping still decodes and discards the skipped live features, so its work grows
with the requested offset; this wrapper does not add indexed seeks for pagination.

`python scripts/conformance.py DATA --only vector-ranges --strict` compares
GeoJSON and multi-layer GeoPackage STAC assets with GDAL/OGR using 16 real Natural
Earth populated places. It checks 12 selected-layer/range combinations: order,
scalar values and EPSG:4326 exactly, and point coordinates within 1e-9 degrees.
Local validation uses GDAL 3.13.3 and finds zero coordinate difference.
The public Python tests also exercise archives and CLI layer selection; Node
checks byte ranges and rejects service options for in-memory files.

## GDAL backend date-times

The optional backend reads date-time fields using `OGR_F_GetFieldAsDateTimeEx`,
retaining GDAL's millisecond precision and raw timezone flag. UTC is written as
`Z`, explicit offsets are retained, and unknown/local zones remain unqualified.
Fractions are canonicalized to three decimal digits when nonzero; this does not
preserve the source's original text spelling or sub-millisecond precision.

`cargo test -p terrio --features gdal --test gdal_backend date_time_fields` checks
path and byte reads, fractional seconds, UTC, signed and quarter-hour offsets,
unzoned values and nulls. The native unit test
`gdal_backend::tests::datetime_field_keeps_gdal_timezone_flags` independently checks
GDAL-authored in-memory fields with unknown, local and explicit UTC flags.
These tests use GDAL itself as the typed-field reference; validation uses GDAL 3.13.3.

## CSV and TSV column collisions

`python/tests/test_csv_duplicate_headers.py` checks repeated and blank headers,
case-distinct names, pre-existing numeric suffixes, and mixed field types through
whole, streamed, paged and converted reads. Every source column retains its value
under a distinct name. CSV/TSV names are case-sensitive; generated suffixes skip
existing original names.

Writer checks cover ordinary self-conversion, append, bytes and CLI output.
Generated geometry columns normally use `WKT`, `X`, `Y`, `Z`. When attributes
collide, WKT uses `__terrio_wkt`, and a complete coordinate block uses
`__terrio_xy2_x`/`__terrio_xy2_y` or the corresponding `xy3` X/Y/Z block.
Occupied marker names get a common numeric suffix before the axis, for example
`__terrio_xy2_2_x`/`__terrio_xy2_2_y`. Native inference recognizes these reserved
headers only at the start of a file, with all possible-name options at their
defaults. Explicit possible-name options retain their existing matching rules.
Ordinary `X_2`, `Y_2`, `Z_2` and `WKT_2` attributes do not become geometry.
Other CSV consumers may need an explicit geometry-column hint for reserved names.
Original colliding attributes keep their names and values. This is Terrio's
lossless naming policy, not a claim to reproduce GDAL's duplicate-name spelling.

## CSV and TSV writing

`cargo test -p terrio --test merged csv_writing::` checks whole-file, byte and
streamed writes of point and polygon layers, with `.csv`, `.tsv` and uppercase
`.TSV` filenames. TSV defaults to tabs; explicit comma, semicolon, tab or pipe
options override the filename. Round trips check geometry and attribute values,
including quoted tabs, commas, quotes and newlines. CSV's inferred WKT column and
its existing CRS limitations are unchanged.

`ewkt_output_is_identical_whole_in_memory_and_streamed` checks that terrio's
`GEOMETRY=AS_EWKT` extension writes byte-identical whole, in-memory and streamed
(one feature per chunk) files from an EPSG:2180 layer with polygons, a multipolygon
and a null geometry, and that they read back with EPSG:2180. The `csv` unit tests
cover the refusal of a layer without an EPSG code, the absent CRS warning, SRID
precedence over `.prj` and WGS 84 inference, and mixed SRIDs.
`python/tests/test_csv_ewkt.py` checks the CLI output and its read-back from Python.
GDAL has no EWKT CSV output to compare with; PostGIS's EWKT input is the reference
for the `SRID=n;` syntax.

`python/tests/test_tsv_writing.py` checks Layer, VectorDataset, byte, convert and
CLI exports against CSV controls. The Node test `TSV byte output uses tabs and preserves polygon commas`
exercises the filesystem-free WebAssembly writer and reader with polygon WKT.
TSV is also an output of the registered `streams` conformance suite. On the real
country boundaries, whole and streamed TSV files are byte-identical and GDAL
3.12.1 reads all 176 features.

## Python warning attribution

`python/tests/test_native_warning_locations.py` checks warnings recorded in Rust
through direct bindings and pyogrio wrappers. It verifies the caller's filename and
line in functions and module-level code, module-specific error filters, and default
once-per-location suppression. The shared warning bridge skips Terrio's Python
frames using APIs available on Python 3.10 and later, without changing warning filters.
Attribution stops at the first frame outside the Terrio package, including a
third-party intermediary when one calls Terrio on the application's behalf.
Subprocess regressions also invoke the native binding and warning helper directly
from `atexit` and `_thread` callbacks, where no Python caller frame exists. These
calls must emit their warnings at the interpreter fallback location (`sys:1` or
`<sys>:0`, depending on CPython) without raising a frame lookup error. Thread
regressions also wait for callback completion without adding a Python wrapper frame.

`python/tests/test_pyogrio_datetime_filters.py` checks pandas 2 and 3 datetime parsing without
Terrio changing warning filters, including invalid input after mixed offsets and pandas-only
ISO forms. Standard ISO strings with a uniform offset pass directly to pandas after a distinct
value syntax scan. Other pandas 2 inputs inspect every distinct value so invalid strings retain
their original diagnostic; pandas 3 uses its parser directly. Reduced `YYYY`/`YYYY-MM` values
are parsed in a timezone-free batch, retaining valid results when one value is invalid.
Mixed UTC conversion on pandas 2 parses naive and aware strings in separate batches,
so a naive row cannot inherit an earlier row's offset. The regressions cover GeoJSON
reads in both row orders, signed and fractional-hour offsets, missing and repeated
values, duplicate indices, string storage types and millisecond output precision.
Python datetime output normalizes timestamp fractions to six digits before stdlib parsing
and attributes any precision warning to the caller. Other pandas-only ISO forms can still
require one pandas fallback per distinct value on older Python versions.
Regressions check bounded pandas calls for repeated and reduced-date inputs, the older stdlib
precision path, and the uniform-offset shortcut. The additional scan has a CPU cost; it is
not an end-to-end read benchmark or a timing gate.
Each live buffer-reference comparison owns its GDAL and Arrow state in a child process. The
GeoParquet case checks both ordinary buffers and Arrow dataframe reads with registered WKB
extension types, keeping the reference driver's registrations out of other tests.
`python/tests/test_geoparquet_arrow_crs.py` also isolates a registered WKB type
that discards its incoming extension metadata. Valid CRS metadata must survive;
null and rejected definitions stay absent, with the existing warnings. An uploaded
field's forged fallback value must not override native validation. The retained
metadata does not rebuild geometry or attribute buffers.
An explicit child assertion is a comparison difference; skipped references stay skipped.
Other exit codes, signals and the 60-second timeout are fixture setup errors, which the
conformance reporter records as suite errors instead of data differences.

## KMZ dataset-wide layer names

`python/tests/test_kmz_layer_names.py` checks whole-dataset naming across main
folders, main placemarks and linked documents, including ASCII case collisions, existing numbered names
and link order different from ZIP entry order. Every layer remains selectable by
name and converts to a distinct GeoPackage table through Python and CLI. The
shared reader's Rust tests retain the single-document suffix rules. Node checks
the same cross-document suffix collision through a frozen KMZ fixture. Layer
names follow Terrio's deterministic policy; this is not GDAL name equivalence.

## Vector byte packaging

`python/tests/test_vector_byte_packaging.py` reads default vector byte outputs
under their original filenames, checks explicit multi-file output names and
refuses ZIP input mislabeled as a standalone GML/MIF/TAB document. The Rust
memory tests also exercise the filesystem-free readers directly, and Node
checks GML documents, archive refusals and unsupported MapInfo byte writing.

`python/tests/test_mif_header.py` checks 51 combinations of wrong-format or
incomplete MIF content and legitimate empty layers through standalone bytes,
paths and ZIP members. MIF requires Version, Columns and Data declarations;
case-insensitive keywords, CRLF and UTF-8 BOMs remain supported. Zero-column
and declared-column headers followed by no objects retain their empty schema.
Node exercises the same header checks in the filesystem-free MIF reader.
Header recognition is a native policy in GDAL-enabled builds too: missing or
incomplete required declarations are terminal, while geometry errors can still
use the optional backend. This does not claim GDAL rejects every incomplete header.

`scripts/compare_vector_byte_packaging.py DATA --json`, registered as the
`vector-byte-packaging` conformance suite, compares GML documents and explicit
MIF/TAB ZIP archives with GDAL/OGR on 16 real Natural Earth populated places.
Counts, original scalar attributes, archive members and EPSG:4326 agree exactly;
GML also exposes its generated `gml_id` field, which the Python regression checks.
Coordinates allow 1e-6 degrees for MapInfo's storage grid. The script reports
the measured maximum and distinguishes exact coordinates from agreement within
that tolerance. The original comparisons were validated with GDAL 3.13.3;
the current suite, including the MIF header cases, was validated with GDAL 3.12.1.
The suite also compares three wrong-format payloads and two valid empty MIF
schemas with GDAL's explicitly selected MapInfo driver (locally GDAL 3.12.1).
Driver selection prevents a mislabeled GeoJSON file from being opened by GDAL's
separate GeoJSON driver.

Run `python scripts/conformance.py DATA --only vector-byte-packaging --strict`
to execute this suite and fail on differences or suite errors. Check its report
for skipped comparisons when reference dependencies or data are unavailable.

## Translate input-opening policy

Translate input-opening policy is tested with `cargo test -p terrio --lib ops::translate::tests`
and `cargo test -p terrio --features gdal --test gdal_backend translate_input_policy`.
The latter reads the generated `translate_complex_half.tif` fixture: GDAL 3.12.1 wrote
16 x 8 CFloat16 samples with real values 0..127 and imaginary values -real-1,
EPSG:32613 and transform `[500000,30,0,4100000,0,-30]`. The native lazy reader refuses
that sample type, so path and byte tests exercise a successful whole-read GDAL fallback,
including `GDAL:` paths and destination writes. Explicit levels are refused before fallback.
Default-feature tests cover lazy paths/bytes, streamed outputs, missing local files and the
shared terminal-error classification. Existing Python and Node overview regressions exercise
the same entry points through the bindings.

`cargo test -p terrio --lib vfs::tests` covers the shared local-path versus GDAL-name
classifier, including Windows drive, drive-relative, verbatim and UNC paths, URL schemes,
subdataset names and colon-free `/vsi` names. The GDAL backend tests also keep a TIFF
in GDAL's `/vsimem` under a `.grb` name: the native GRIB lazy opener returns `NotFound`,
while GDAL identifies the TIFF content and the whole-read translation succeeds.
The name deliberately exercises GRIB dispatch without requiring GDAL's optional GRIB
plugin. Explicit overview levels still refuse the whole read. On Windows,
`input_policy_keeps_missing_windows_paths_terminal` exercises `translate_path` with
drive-relative and verbatim missing paths and `OverviewSelection::Level(0)`.

## Updating the ordinary CI GDAL reference

`GDAL_REFERENCE_VERSION` in `.github/workflows/ci.yml` controls both micromamba GDAL
package pins, the external-overview comparison's exact version assertion, and the
GDAL component of the generated-data cache key. Its current value remains 3.12.2.
Changing it invalidates that workflow's dataset cache automatically.

The parity job separately pins rasterio 1.5.2 and rio-cogeo 7.0.4. Rasterio's wheel
bundles its own GDAL: changing the environment variable does not replace that library.
When upgrading, select and validate a compatible wheel; the assertion intentionally
fails if its bundled GDAL differs, including a development-version suffix.

The dataset cache keys in `ci.yml` and `ci-extended.yml` currently resolve to the same
value: both use GDAL 3.12.2, PROJ 9.8.1, and the same three hashed input files. This lets
the workflows share cached datasets within GitHub Actions cache access rules. Update
both workflows' reference pins and cache keys together when moving the reference;
a `ci.yml`-only version bump would make their keys diverge.

Coordinate upgrades with the PROJ reference and any regenerated reference data. Keep
historical GDAL version annotations attached to the results they describe; update
current-reference documentation and tests only after validating the new oracle.

## Warp grid consistency

The default warp policy retains pixels and validity across aligned independent tiles,
VRT windows and memory chunks. `python/tests/test_warp_grid_invariance.py` covers
all 14 resamplers, both kernel versions, exact/default approximate transforms,
interior nodata holes, dataset masks, binary alpha, masked arrays and explicit
configuration overrides. Rust's
`reprojected_samples_are_invariant_to_memory_chunks` checks a polar reprojection
with three working memory limits.

The `warp-grid` conformance suite uses a 256 × 256 crop of real USGS terrain,
prepared by GDAL with an interior nodata hole. It compares independent tiles and
WarpedVRT windows with their whole-grid output, requiring exact validity and an
absolute Float64 tolerance of 1e-7:

```sh
python scripts/conformance.py ../terrio-data --only warp-grid --strict
```

These are consistency checks, not comparisons with GDAL's chunk-dependent warp
values. Exact GDAL warp reference tests and the JSON raster conformance comparisons explicitly
select `TERRIO_WARP_GRID=GDAL`; the standalone rasterio/rioxarray comparison scripts
select that policy unless explicitly configured otherwise.
The default policy remains covered separately. Kernel version selects arithmetic
independently of grid policy. See [warp sampling](cli.md#warp) for per-call options.

Additional regressions check nearest centres next to integer boundaries and
300/360-degree output pixels through geographic and Web Mercator destinations,
with exact and default approximate transforms. Wide-footprint bilinear values use
analytic weights with absolute tolerance 1e-9. A fixed subpixel probe detects
periodic transforms that alias the primary approximation anchors; exact midpoint
checks distinguish longitude cuts from continuous coarse footprints.

## Test data

`scripts/fetch_test_data.sh DIR` downloads public data and derives copies in other formats with
GDAL:

- Natural Earth countries and populated places (Shapefile, zipped)
- USGS 3DEP 1 arc-second elevation tiles (GeoTIFF with LZW and a floating-point predictor)
- NASA ECOSTRESS land surface temperature and OPERA DSWx water (user-defined UTM, palette images)
- Landsat and SRTM GeoTIFFs, an NLCD land-cover subset (custom Albers)
- US counties (FlatGeobuf), New York City boroughs (ESRI `.prj` in US feet)
- Las Vegas buildings and roads, a hiking GPS trace (CSV), a Liechtenstein OpenStreetMap extract
- netCDF wind fields, and the same rasters rewritten by GDAL as Zarr, JPEG 2000, ERDAS Imagine,
  ENVI, Esri grids, GeoPackage tiles and more
- HDF5 and netCDF-4 products: JPSS ATMS and VIIRS sensor data records (NOAA open data) and a
  Sentinel-5P methane product with nested groups
- Sentinel-2 L1C and L2A band files (JPEG 2000 with GMLJP2 boxes) and GDAL's JPEG 2000 test files
- GeoTIFFs written by GDAL in each compression it offers beyond the common ones: JPEG (YCbCr and
  RGB), WebP, JPEG XL, LERC (with Deflate and Zstandard, lossy and with NaN masks) and LZMA
- GDAL's transformations of points of every EPSG CRS, without and with the grids of
  `scripts/proj_grids.txt` (`epsg_points.tsv`, `epsg_points_grids.tsv`, from
  `scripts/gen_epsg_points.py`), which `epsg_accuracy` and `epsg_accuracy_grids` check terrio
  against. They need PROJ 9.9.1, which terrio-crs's EPSG table comes from, with GDAL 3.13.3
  (the raster and vector comparisons stay on GDAL 3.12.2 and PROJ 9.8.1). When that GDAL is in
  another environment, `TERRIO_EPSG_POINTS_PYTHON` names its Python (`micromamba run -n NAME
  python`), as CI does. Points of an older PROJ are refused: delete them, and run the script again.

### Datum shift grids and PROJ directories

The real-data tests compare terrio with GDAL computed without datum shift grids, so the grid
search is switched off for them (`crates/terrio/tests/common/test_data.rs`). The EPSG tests do the
same, and the grid tests use only the `grids` directory of the test data. Grids found elsewhere
change results by centimetres (NAD27 and NAD83) to metres: PROJ's user directory
(`~/.local/share/proj`, which `projsync` and PROJ's network cache fill), `PROJ_DATA` and
`PROJ_LIB`. Conda's `proj-data` package puts about 390 grids in the PROJ data directory, and
GDAL reads them there. `scripts/gen_epsg_points.py` therefore searches a temporary directory
holding only PROJ's `proj.db` and `proj.ini`, so that its references do not depend on which
packages are installed. The Python grid test does the same for GDAL.

Python's test setup also initializes GDAL and Rasterio with a database-only PROJ directory
when a shared database is available, including when `PROJ_DATA` was already set. Without
one, optional reference wheels retain their bundled databases. Networking and user/grid
caches are isolated in both cases, including for CLI subprocesses, before either reference
library is imported. Grid-specific tests explicitly select their own directories instead.

Rasterio's GDAL and pyproj also keep the objects their PROJ builds from its database per thread,
so an earlier test can change how a later one builds a CRS from a code (#1218). A thread that has
looked datum EPSG:6326 up as a single datum builds EPSG:4326, 3857 and the other WGS 84 codes on
that datum, without the datum ensemble. Such a lookup comes with opening, through rasterio, a
GeoTIFF on the WGS 84 ellipsoid without a datum code, and with writing as WKT 1 a CRS on WGS 84
without an identifier, which `terrio.pyogrio` does through pyproj when it reads such a `.prj`. A
test that compares the PROJJSON of CRSs built from codes builds both values with the
`in_a_new_thread` fixture, in a thread of their own.

Transformations in the real-data Rust test binaries must go through the `data()` helper first,
which turns grid search and the network off. A test that transforms without calling `data()`
can see the machine's grids, depending on test order. No current test does this.

If the EPSG tests report a few hundred CRSs off by metres, or the warp or point-cloud tests are
off by centimetres, check for grids in those directories (`projsync` leaves them in the user
directory).

### CRS definition files and MCP grid paths

`cargo test -p terrio-crs --test definition_files --test grid_path_confinement`
checks regular CRS files, symlinks, literal-only parsing and grid path rules. The
FIFO definition regression runs the parser in a subprocess with a five-second
deadline, so a blocking open fails deterministically and is terminated. It failed
before the regular-file guard and now returns promptly.

`cargo test -p terrio-cli --test mcp crs_tools_confine_grids_to_host_search_directories`
uses the real MCP stdio server. An absolute path-named GTX grid is refused, while
the same transformation succeeds with a grid name in the host's `TERRIO_GRID_DIR`.
A direct CLI control retains the ordinary path-named grid behavior. This test
failed before MCP tool processes made their effective search directories explicit.

Independent local GDAL 3.13.3 controls identify a regular WKT file as EPSG:4979 and
transform `(0.25, 0.5, 100)` to `(0.25, 0.5, 122.5)` with the tiny GTX fixture,
exactly matching the direct CLI. The confinement policy deliberately differs from
PROJ's default path lookup; it does not change interpolation or coordinate math.

### Stored vector CRS definitions

`python/tests/test_unresolvable_vector_crs.py` checks that retained EPSG:5800 engineering
definitions cannot produce unreadable GeoJSON or TopoJSON through file, byte,
conversion and CLI writes. GML file, byte and stream reads warn once for an unresolved
name while retaining coordinates and attributes; short-code writes warn about the missing
definition. Known CRS names remain quiet and diagnostic URLs redact credentials.
Rust and Node regressions exercise the shared naming and GML warning behavior.

`python/tests/test_vector_stored_crs.py` checks actual GeoPackage SRS rows,
FlatGeobuf WKT headers and Shapefile projection sidecars. Prose warns and gives
no layer CRS; balanced but unparseable WKT remains on the layer while GeoPandas,
Arrow-table and Arrow-stream exports warn and omit the unusable CRS. Valid custom
Transverse Mercator, engineering and WKT2-only temporal definitions retain equivalent
CRS and values across those exports and pyogrio. Custom dynamic definitions also
retain their frame reference epoch instead of losing it through WKT1 conversion.
Unknown FlatGeobuf authority codes paired with usable projected or engineering WKT
export without warnings through all five Python surfaces while retaining the
layer's declared code. Rewriting a layer whose prose definition was ignored does
not carry that text into another format. The JavaScript regression checks the
native FlatGeobuf byte-read path, including retained incomplete and engineering
definitions without a Python parser.
Local GDAL 3.13.3 checks match geometry and attributes for six malformed-definition
fixtures. GDAL's CRS lookup/export can itself fail on incomplete Shapefile WKT or
an invalid FlatGeobuf CRS object; Terrio deliberately keeps dataframe export usable
with a warning and no consumer CRS. The registered Arrow suite also matches all
12 available comparisons on `countries.gpkg`, including CRS and native encodings.
The stream coverage includes `terrio.open_stream`, both directly into GeoPandas
and through `pyarrow.RecordBatchReader.from_stream`. Invalid WKT and unknown
authority codes without stored WKT warn once at export and use the same schema
on every batch, including empty streams. Without optional pyproj validation,
native metadata is retained. GeoParquet's native stream schema is unchanged.

### GeoJSON write CRS policy

`python/tests/test_geojson_write_crs.py` checks Layer, bytes, streamed convert,
CLI and pyogrio exports for EPSG, ESRI, custom WKT/PROJ and engineering CRSs.
Registered authorities are named without changing coordinates; unnamed retained
definitions are refused before the default writer creates or truncates a file.
This refusal is Terrio policy, not GDAL write equivalence. Rust also checks ESRI
aliases, IAU_2015 names and preservation of existing whole/streamed output files;
Node checks the filesystem-free byte writer and reader. Explicit RFC 7946 output
is compared with pyproj coordinates within 1e-6 degrees and refuses the local grid.

`python scripts/conformance.py DATA --only geojson-crs --strict` requires eight
real-data comparisons on US boundaries from `countries.gpkg`, projected by GDAL
to EPSG:32615 and ESRI:102003. GDAL reads all four export surfaces: CRS authority
and code, counts and scalar attributes are exact; coordinates allow 1e-7 metres.
Local GDAL 3.12.1 validation measures zero coordinate difference in all eight
cases. Missing input data is a suite error, and the runner requires all eight
JUnit cases to pass before declaring agreement.

## The conformance suite

CI passes `--baseline scripts/conformance-baseline.json`: suite errors, unexpected suite skips
and new differing cases fail the run. Known skips and differences remain visible in the report.
A subset run checks only its selected suites. Local `--strict` runs fail on any differing case,
including a known difference, but that option alone does not fail on skipped suites (suite errors
exit non-zero in every run). Inspect skipped statuses as well; a case reported as **not compared**
supplies no claim of equality with the reference.

Complex TIFF writes are checked with
`python scripts/conformance.py DATA --only complex-writes --strict`, using current
bindings and `landsat7.tif`. The suite checks whole/streamed GTiff/COG paths, complex
integer copies without Float32 precision loss, component rounding/saturation, masks,
types and georeferencing against GDAL (locally validated with 3.13.3). Its real-data
case derives complex integer components from Landsat pixels and keeps the crop's CRS
and transform. It checks samples and metadata, without claiming compressed byte identity.

JPEG 2000 creation options are checked with
`python scripts/conformance.py DATA --only jp2-writer --strict`, using the real
`landsat7.tif` fixture, current Python bindings, pytest and rasterio. Path and memory
writes check default lossless pixels, lossy quality/rate selection, reversible and
irreversible filters, progressive quality layers, invalid options, georeferencing,
types and independent GDAL decoding (reference: GDAL 3.13.3). Encoder byte identity
with GDAL is not claimed. The corresponding JavaScript/WASM regression is in
`js/tests/node.test.mjs`.

`python/tests/test_jp2_decode_reference.py` separately pins the four irreversible
9/7 cases whose live GDAL comparison permits sparse one-step differences on macOS
arm64. Frozen JP2 payloads and Linux reference arrays in
`python/tests/data/jp2_decode` require exact dtype, shape and samples through path
and memory reads on every platform, without importing rasterio. The reference
arrays agree exactly with GDAL 3.12.1 on Linux x86_64. Only the live GDAL comparison
retains its platform limits; Terrio's frozen-reference check has no tolerance.
The fixture README records inputs and regeneration instructions. These are
decoder references, not assertions of encoder byte stability.

LERC tiles are checked with `python scripts/conformance.py DATA --only lerc-writer --strict`,
using current Python bindings, pytest and rasterio (no test data). `test_gtiff_padding.py` writes
synthetic rasters whose right and bottom tiles are partial with GDAL and with Terrio, as GTiff and
COG, and reads each stored edge tile: the valid-pixel mask of every LERC blob, padding included,
and the padding bytes of uncompressed tiles must be GDAL's, at every level, and the pixels read
back must be GDAL's exactly (reference: GDAL 3.12.2, rasterio 1.5.2).

Standalone WebP creation options are checked with
`python scripts/conformance.py DATA --only webp-writer --strict`, using the
`landsat7.tif` downloaded by `scripts/fetch_test_data.sh`. Current Python bindings,
pytest and rasterio are required. Default/explicit lossless samples are exact;
requested lossy output changes with quality, keeps alpha exactly, and is decoded
independently with GDAL (validated locally with GDAL 3.13.3). Path and memory
outputs agree. Lossy byte streams, size and PSNR are not claimed to match libwebp.
Malformed `QUALITY` values, including empty strings and trailing text, must raise
an argument error through native, rio path and memory writes, even when lossless
output is selected. This is intentionally stricter than GDAL's numeric-prefix
parser. Complete numbers from 0 to 100, decimals and surrounding whitespace are
accepted; NaN retains the historical quality 75 default.
The shared lossy encoder is also checked through WebAssembly GeoTIFF tiles in
`js/tests/node.test.mjs`. General `toBytes` and `open` do not support WebP in that
build; `rasterTiles` can emit standalone WebP bytes through its callback.

`python/tests/test_webp_lossy_damage.py` checks the 30 seeded RGB tiles from #973
at 11 qualities, plus default lossy GeoTIFF WebP tiles and the reported quality
70/75 failures. Pillow/libwebp independently decodes standalone output, and GDAL
3.12.1 via rasterio decodes the TIFF tiles. Every control requires at least 30 dB
PSNR versus its input and no 16 by 16 macroblock with mean absolute error above
20 levels. These are corruption thresholds, not a claim of equal libwebp encoder
quality. The corrected shared fast encoder always signals skipped macroblocks
whose coefficient tokens are omitted, including a single skipped block. This
preserves token alignment without switching encoder methods or quality levels.

CityJSON uses its published schemas and specifications as the reference because
GDAL 3.13.3 has no CityJSON driver. Prepare the real CityJSON 1.1 Den Haag and 2.0
Delft/Rotterdam fixtures and versioned schemas outside the repository, then run:

```sh
python scripts/compare_cityjson.py ../terrio-data --fetch
python scripts/conformance.py ../terrio-data --only cityjson --strict
```

The script requires current Python bindings, `jsonschema` and `referencing`; it
checks the optimized CLI and Python path/bytes reads. With
`--node-package js/pkg-node/terrio.js` it also checks WebAssembly. The conformance
entrypoint includes Node when that package exists. Counts, XYZ, rings, object
identity/type, LoD, parents, attributes and semantics text are exact; source CRS is
checked separately. The reader exposes flat primitives, not a lossless city model.

The writer has a separate suite for both output versions:

```sh
python scripts/conformance.py ../terrio-data --only cityjson-write --strict
```

It validates the published schemas for every distinct output payload and compares
source and output flattened by the reader's shared Python reference traversal.
That oracle is independent of the Rust writer, but shared with the reader checks. CLI, Python paths/bytes
and optional Node/WASM are checked. Identical output bytes reuse their schema/oracle
result. Primitive structure, identity/type, parents, attributes, LoD, per-face
classification and CRS are exact. XYZ uses half an output quantization step plus
four floating-point ULPs; constant axes use ULPs only. The report records maximum
coordinate error rather than claiming an exact geometry round trip. The full Delft
model includes 54 GenericCityObjects, which 1.1 cannot represent: each API must
reject that conversion. A separately labelled subset without those objects is
validated as 1.1, while the complete model is validated as 2.0. No classification
or cross-object links are rewritten to create the subset. A generated sample also
covers all 33 core object types listed by the published 2.0 schema.

A local optimized run passed 56 comparisons across the real files, two cached
3DBAG pages and the core-type sample: 48 schema-valid outputs within the stated
coordinate tolerance and eight expected 1.1 rejection checks, reported separately from exact matches. Maximum observed
XYZ error was 8.89e-15 source units; metadata and primitive structure were exact.

CityGML uses the same specifications-first approach. Fetch the pinned citygml4j
2.0/3.0 building examples and their published schema dependencies into the external
data directory, then compare every explicit polygon against the source XML:

```sh
python scripts/compare_citygml.py ../terrio-data --fetch
python scripts/conformance.py ../terrio-data --only citygml --strict
```

The suite requires current Python bindings and `lxml`; Node/WASM is included when
the package exports `open` and Node is runnable. Both source files must pass XSD validation against
the cached OGC/W3C/OASIS schemas. XYZ, holes, owner/type, LoD, thematic face class
and direct scalar source properties (including units/code spaces) are exact. Rust regressions additionally check local
XLinks (including reversed surfaces), consecutive coordinate duplicates, implicit
matrices, inferred dimensions, UTF-16/Latin-1 input, authority-axis order, compound
CRSs and malformed input. The independent XML oracle covers the explicit polygon
geometry in the two published fixtures; it does not independently expand arbitrary
XLinks or implicit geometry.

CityGML dispatch and CRS-cache observations require Linux with `/proc/self/io`:
reproduce them with:

```sh
python scripts/benchmark_citygml_dispatch.py ../terrio-data
python scripts/benchmark_citygml_dispatch.py ../terrio-data --restrict-drivers
```

With a CityGML-only driver restriction, equal 32,834-byte generated files with
an early root or a root after a 32 KiB comment read 33,858 and 49,218 bytes,
respectively: one complete source read plus a 1 KiB or 16 KiB identification
prefix. Linux `/proc/self/io` counted three and eight read calls, respectively,
after subtracting counter-read overhead. After adding the bounded local-path
reader, an optimized run counted four and nine calls for these restricted cases,
and three calls without the restriction; source byte counts were unchanged.
Oversized sparse CityGML inputs (256 MiB + 1 byte) were rejected after reading
16 KiB for `.gml` and zero source bytes for `.citygml`. The driver restriction
added a 1 KiB identification read to each. These limits apply to native parsing;
the optional GDAL fallback can accept inputs that the native reader refuses. The extra prefix read is bounded even
when opening must inspect beyond it to find the root.

The native CityGML writer uses the same cached OGC schemas and real GML/CityJSON
fixtures. Run its independent XML comparison after building current bindings:

```sh
python scripts/conformance.py ../terrio-data --only citygml-write --strict
```

This suite needs `lxml`, `pyproj` and current Python bindings; Node/WASM is included
when a complete package supports the writer's version option. It checks the
actual native XML coordinates, rings, class, owning hierarchy, integer LoD and
CRS separately from the generic flat-field annotations. XYZ is exact: the writer
does not quantize. Samples include both published CityGML fixtures, Den Haag,
Delft, Rotterdam, optional cached 3DBAG pages and all 33 CityJSON core classes
exported as CityGML 3.0. Generated samples cover per-triangle fractional LoD
and semantics, plus both explicit 2.0 building LoD 0 property choices across
CLI, Python paths/bytes and Node/WASM. The 2.0 corpus conversions explicitly
select footprint as the fallback for unclassified CityJSON building LoD 0
faces; native source hints and GroundSurface/RoofSurface classification still
take precedence. Unavailable target-version class/LoD combinations are
explicit writer errors rather than silent reclassifications.

The checked-in native property-order tables can be regenerated from the official
schema cache; schema text and downloaded data stay outside the repository:

```sh
python scripts/generate_citygml_writer_profiles.py ../terrio-data/citymodels/gml-schemas/schemas.opengis.net/citygml crates/terrio/src/drivers/vector/citygml_write_profiles.rs
cargo fmt --all
```

The optional live 3DBAG bbox regression from PR #464 can also be cached externally:

```sh
python scripts/compare_cityjson.py ../terrio-data --fetch-3dbag
```

It follows pagination and assembles each API page using that page's original
transform, shifting only vertex indices. Available pages are included by the
`cityjson` conformance suite. The comparison checks skipped-ring/face diagnostics
and surviving semantic alignment in addition to schema validity and exact XYZ.
The live API can change; record the cached snapshot when reporting its results.

`scripts/conformance.py` runs every comparison below in one go (and the EPSG accuracy test) and
writes a Markdown report: for each suite and each format or operation, how many cases were
compared and how many came out identical, within tolerance or different, with the details of the
cases that are not identical. The [Conformance](conformance.md) page preserves a historical
snapshot of that report; write fresh local reports to a new file under `target/`:

Run in an isolated Python environment with GDAL 3.13.3 / PROJ 9.9.1 and the reference
packages used by [extended CI](https://github.com/opengeos/terrio/blob/main/.github/workflows/ci-extended.yml).
That workflow lists the micromamba environment, reference packages and data-fetch steps.
Install those prerequisites first, then build and install this checkout's Python bindings in
the same environment. New reports go under `CARGO_TARGET_DIR` (or ignored `target/`), leaving
the historical snapshot unchanged.

```sh
cargo build --release -p terrio-cli --bin terrio -p terrio --example xlsx_workbook --example shapefile_rows --example flatgeobuf_output
maturin develop --release -m python/Cargo.toml
python scripts/conformance.py ../terrio-data --terrio "${CARGO_TARGET_DIR:-target}/release/terrio" --baseline scripts/conformance-baseline.json --output "${CARGO_TARGET_DIR:-target}/conformance-current.md" --json "${CARGO_TARGET_DIR:-target}/conformance-current.json"
python scripts/conformance.py ../terrio-data --only ops,dem-calc   # some suites
python scripts/conformance.py ../terrio-data --remote --strict     # remote COGs too; fail on a difference
```

The `ops` report explicitly records the known footprint-edge weighting divergence from #703
for the DEM NAD83-to-UTM average/RMS and the 100 m aligned Mercator average cases. Their
original tolerances and full pixel/mask comparisons remain in force; results beyond tolerance
remain **differs**, including in `--strict` mode. The note explains the intentional area-overlap
rule rather than treating the outputs as pixel-identical or excluding edge pixels.

## What is compared

| Area | Script | Checks |
|---|---|---|
| Remaining analysis bindings | `scripts/compare_zonal_bindings_with_gdal.py` (`zonal-bindings`) | Twelve Python/Node cases: real counties on DEM/NLCD grids and Landsat pixel zones, both membership rules, multiple rasters/bands, seven statistics, empty/nodata zones, rounding and output CRS. GDAL masks + NumPy statistics: counts/nulls exact, relative 1e-10 or absolute 1e-9 floating tolerance, geometry XY 1e-12 source degrees / 1e-5 projected metres, exact Z presence and Z values within 1e-9 source units on 3D Landsat zones (including projected output). GeoJSON/FlatGeobuf countries split into exact recursive OGR parts with attributes, sequential IDs and CRS. Requires current bindings and GDAL 3.13; six cases without the optional Node package, built with `wasm-pack build js --release --target nodejs --out-dir pkg-node --out-name terrio --no-opt`. |
| RPF table of contents | `scripts/compare_rpftoc_with_gdal.py` (`rpftoc`) | Twenty-five cross-reads of flat two-scale Landsat mosaics, a historical polar frame, WI 3.5M and synthetic frames centered on both poles through CLI/MCP, Python native/bytes and Node (20 cases without the optional Node package). Exact samples, masks, palettes, types, nodata, CRS, GEOREF, classification and producer metadata; affine limit 1e-7 CRS units. Native reads stay below 1 KiB per frame. GDAL 3.13.3 requires an explicit 3.5M override to correct its verified fractional-scale truncation. Prepare external data with `scripts/make_rpftoc_fixtures.py DATA`; the suite requires GDAL 3.13 and current bindings. |
| Tile publication | `scripts/compare_tile_publication_with_gdal.py` (`tile-publication`) | Three real Landsat XYZ/TMS cases: exact PNG payloads, KML overlay bounds and complete local links, custom MapML substitutions, and GDAL cross-read STACTA grids and samples. One case corrects the independently verified GDAL default-256 scale defect for 64-pixel tiles. Seven Leaflet/OpenLayers pages were also checked in real Chrome on global XYZ/TMS, Mercator and anisotropic raster grids, including zoom changes, tile requests, rendered pixels and screenshots. Native tests cover typed STACTA in projected US feet and nondefault tile sizes. |
| Retile layouts | `scripts/compare_retile_with_gdal.py` (`retile`) | 28 Landsat/USGS DEM cases: samples, masks, nodata, types, georeferencing, band properties, filenames, edge crops, overlap, row directories, three recursive levels, all five kernels, COG, Byte, CSV extents and Shapefile indexes. Fourteen exact; fourteen account explicitly for GDAL six-decimal index-origin rounding, one-ULP bilinear Float32 differences and its verified COG Byte-conversion defect. The defect workaround compares native COG samples with GDAL GTiff retile and validates all native COG layouts fully. Six verifier tests reject excessive roundoff, nonfinite, mask and grid changes and incorrect reference workarounds. |
| Grouped/spatial SQL | `scripts/compare_grouped_spatial_sql_with_gdal.py` (`grouped-spatial-sql`) | Natural Earth grouped aggregates and six spatial functions against GDAL 3.13.3 SQLite, through CLI/MCP, conversion, Python and optional Node/WASM. Exact counts, nulls, text, source geometry WKB and CRS; numeric tolerance relative/absolute 1e-10, constructed point displacement 1e-7 CRS units, buffer symmetric-difference area relative 1e-7 and envelopes absolute 1e-7 source units. Two explicitly checked schema policies retain static numeric types for empty groups and all-null spatial expressions where SQLite infers String. Unordered GROUP BY compares complete rows with row order excluded. Duplicate output aliases are explicitly checked as intentional rejections across every surface. Missing optional Node validation is reported as not compared; explicit unavailable Node requests fail. Buffers retain MultiPolygon declarations and use shape-equivalence comparisons. |
| Dataset summaries | `scripts/compare_with_gdal.py` (`--pixels`) | size, bands, data types, nodata, geotransform, EPSG code, statistics, pixels; layers, feature counts, fields, extents, geometry types |
| Multidimensional mosaics | `scripts/compare_mdmosaic_with_gdal.py` | NOAA wind spatial tiles, gaps, overlap/nodata priority, irregular time ranges, nested selection, netCDF/Zarr snapshots and all ten numeric types. Exact values/coordinates/types/nodata/units; source-group and Float32 coordinate-type preservation reported within tolerance. Descending GDAL reference inputs are normalized for its invalid-VRT size/offset bug. Registered as `mdmosaic`. |
| Native multidimensional arrays | `scripts/compare_multidim_with_gdal.py` | GDAL MD and xarray: named axes, indexing variables, native slices/transposes, netCDF/Zarr coordinate/chunk preservation and damaged-unselected-chunk checks |
| NetCDF and HDF5 subdatasets | `scripts/compare_with_gdal.py --subdatasets` | the subdataset lists of netCDF (groups included) and HDF5 files, HDF5 metadata, then every subdataset's summary and pixels |
| Histograms | `scripts/compare_hist_with_gdal.py` | `terrio info --hist` vs `gdalinfo -hist` and `-json -hist`, byte for byte, with `-stats` and with histograms stored in `.aux.xml` sidecars, on every data type |
| Raster round trips | `scripts/raster_roundtrip.py` | GDAL writes → terrio reads; terrio writes → GDAL reads, pixel for pixel; COGs pass GDAL's validator |
| Window and overview reads | `scripts/compare_windows_with_gdal.py` | every overview level of every GeoTIFF, local and remote over `/vsicurl/` |
| Overview sum estimates | `scripts/compare_warp_sum_overviews.py` (`sum-overviews`) | GDAL 3.13.3 full-resolution NONE sums and overview sums multiplied explicitly by the exact source/overview pixel-area ratio. Controlled TIFFs and a real USGS DEM crop; values within 1e-8 / 1e-4 absolute, respectively; masks, nodata, type, CRS and geotransform match. Cropped cells, integer means and partly nodata blocks remain estimates of full-resolution totals. |
| Translations resized from overviews | `scripts/compare_translate_overviews_with_gdal.py` (`translate-overviews`) | `gdal_translate -outsize`, `-tr` and `-ovr` (AUTO, AUTO-n, NONE, levels) on level markers, real USGS terrain and Landsat RGB with an internal mask, every resampling: pixels, types, nodata, geotransforms; HTTP bytes of a real COG resized with AUTO against NONE |
| Indexed raster catalogs | `scripts/compare_catalogs_with_gdal.py` | Real DEM mosaics in GeoPackage/FlatGeobuf indexes: z-order, nodata, masks, partial alpha, mixed CRS and Terrio-written indexes read by GDAL GTI; an 8x8 HTTP query from 1,002 features checks opens/cache bounds and actual bytes for both implementations |
| Raster operations | `scripts/compare_ops_with_gdal.py` | translate, warp (all resampling methods), mosaic and VRT against `gdal_translate`, `gdalwarp`, `gdalbuildvrt`, `gdal_merge.py` |
| Raster comparison, pixel queries, XYZ | `scripts/compare_raster_query_with_gdal.py` | `terrio compare` vs `gdal raster compare` (report lines and exit status), `terrio pixel-info` vs `gdal raster pixel-info` (GeoJSON, CSV) and `gdallocationinfo` (text, `-valonly`), `terrio xyz` vs `gdal2xyz.py`, on real rasters and derived copies. Registered in conformance as `raster-query`. |
| Palette conversion | `scripts/compare_palette_with_gdal.py` | Landsat quantization at 5/8 bits, 2/17/256 colors and dithering, raster/text map lookup, nodata/masks/alpha, OPERA RGB/RGBA expansion and palette attachment: exact pixels, palette entries, masks, types, nodata, CRS and geotransform. Registered as `palette`. |
| Raster blending | `scripts/compare_blend_with_gdal.py` | Ten composition operators, 1–4 band Landsat images, OPERA GeoTIFF/PNG palettes and alpha/opacity boundaries; registered as `blend`, with documented GDAL reference-path normalizations. |
| Pixel-wise raster commands | `scripts/compare_raster_pixel_with_gdal.py` | `gdal raster unscale`, `nodata-to-alpha`, `reclassify` (inline and `@file` mappings, ranges, `NO_DATA`, `NAN`, `DEFAULT`, `PASS_THROUGH`, `--ot`) and `as-features` (polygons, points, tables, `--skip-nodata`, `--include-xy`, `--include-row-col`) on USGS, Landsat, ECOSTRESS, NLCD and Sentinel-5P data: size, type, nodata, CRS, color interpretations, scales and every pixel, or every feature's fields and vertices. Registered in conformance as `raster-pixel`. |
| Focal statistics, collars, enhancement | `scripts/compare_focal_with_gdal.py` | `gdal raster neighbors` (every kernel and method, matrices, types, nodata, the whole USGS DEM in strips), `nearblack` and `gdal raster clean-collar` (both algorithms, colors, thresholds, distances, alpha, masks, in-place updates) and `gdalenhance` (equalization, LUT file output and input) on Sentinel-2, Landsat 7 and USGS data: pixels, masks, type, nodata, geotransform, LUT text |
| Vector operations | `scripts/compare_vector_ops_with_gdal.py` | `ogr2ogr` filters, `gdal_rasterize` and `gdal_polygonize.py` |
| Raster/vector pipelines | `scripts/compare_pipeline_with_gdal.py` (`pipeline`) | Composed operations, physical masks, unreferenced TIFFs, real USGS DEM/county inputs, and saved GDALG definitions produced by both implementations. Pixels and masks exact, affine transforms within 1e-12, CRS equivalence, vector schema/attributes/validity and topological geometry equality or explicit tolerances: polygon relative symmetric-difference area 1e-7 (buffer 5e-4), line relative length 1e-8 and bidirectional vertex distance 1e-7, point displacement 1e-8. Derived band statistics and descriptions are checked on controlled fixtures. Six direct translate comparisons additionally cover statistics on whole copies, crops, resizes, type/scale/nodata changes; the nodata case explicitly checks the reference's stale-statistics policy difference. |
| Layer algebra | `scripts/compare_layer_algebra_with_gdal.py` (`layer-algebra`) | All seven operations, both lower-dimension settings, holes/collections/null/empty inputs and real projected Tennessee counties/Las Vegas roads. Schema, attributes, sequential IDs, CRS, geometry types and validity; exact normalized WKB or explicit polygon relative area tolerance 1e-7, line relative length 1e-8 with bidirectional vertex distance 1e-7 CRS units. |
| Coverage cleaning | `scripts/compare_coverage_clean_with_gdal.py` (`coverage-clean`) | GDAL 3.13.3 / GEOS 3.14.1: real projected Tennessee counties, overlapping boundaries, duplicates, contained features, enclosed gaps/inlets, snapping and all four overlap merge strategies. Schema, attributes, IDs, feature types and CRS; exact normalized WKB when equal, otherwise relative symmetric-difference area tolerance 1e-8. GDAL independently checks output coverage validity. Ordering-dependent results are reported separately: exact equivalent cyclic-input references or independent legal greedy-merge witnesses on GDAL-polygonized faces, with unchanged union and output correspondence. These cases do not claim per-feature geometry equality. |
| Vector topology | `scripts/compare_topology_with_gdal.py` | Tennessee county polygons and Las Vegas roads projected to metre-based CRSs: buffer, all four polygon overlays, dissolve, validity, repair of a deliberately corrupted county boundary and snap cleanup against GDAL/GEOS; attributes, source IDs and CRS, with relative symmetric-difference area tolerance 1e-7 (5e-4 for buffer curves). Registered in conformance as `topology`. |
| Analysis bindings | `scripts/compare_analysis_bindings_with_gdal.py` | Direct Python and Node APIs on real DEM contour lines (GDAL's line order, IDs, elevations, Z, direction and vertex order, pixel-scaled vertex distance), on a crop and on the whole DEM read by window in strips, contour polygons from interval and `MIN`/fixed/`MAX` levels (also on the whole DEM) (band order, `ID`/`ELEV_MIN`/`ELEV_MAX`, parts, rings and vertex order, Z, pixel-scaled vertex distance and relative area 1e-10), Landsat union/intersection footprints, county/road buffers, grouped dissolve, invalid-county diagnostics and repair. CRS and attributes are checked; relative symmetric-difference area limits are 5e-4 for buffer, 1e-7 for dissolve/repair and 1e-12 for footprints. Registered as `analysis-bindings`; optional Node checks require `js/pkg-node/terrio.js`. |
| Vector dataset commands | `scripts/compare_vector_dataset_with_gdal.py` | `concat` (all modes, source-layer fields, intersection, reprojection; also `ogrmerge.py -single`), `partition` (Hive and flat, string and integer fields, feature limits, patterns), `set-field-type` (a 77-conversion matrix of edge values, every type to every type, and conversions of real fields), `make-point` (GPS trace, places with Z), `create` (`--like`, `--schema`, fields) and `export-schema` (GeoPackage, Shapefile, GeoJSON, FlatGeobuf, GeoParquet) plus `rename-layer`, `edit` and `update`, against GDAL 3.13.3's vector commands/API, OGRLayer::Rename and `ogrinfo -json`; GeoPackage validity and R-tree checks, with exact JSON subtype, text and nulls; values exact, coordinates within 1e-9 degrees (or 1e-6 metres) after reprojection; Int16 and Float32 subtypes are reported within tolerance. Registered in conformance as `vector-dataset`. |
| Terrain and raster algebra | `scripts/compare_dem_calc_with_gdal.py` | every `gdaldem` mode and option, `gdal_calc.py` expressions, types, nodata and extents, `gdal_proximity.py`, `gdal_sieve.py` |
| STAC and GeoZarr | `scripts/compare_stac_geozarr.py` (`stac`, `stacta`, `geozarr`) | STACIT subdatasets, mosaic sizes, geotransforms, CRSs and windows on Earth Search; STACTA items (GDAL's test data and pyramids `gdal raster tile` writes from real rasters, local, over HTTP and with a missing tile): summaries, subdatasets, metadata, whole rasters, windows and overviews vs GDAL's STACTA driver; STAC footprint fields vs `ogrinfo`; GeoZarr stores read by GDAL and rioxarray, overviews vs `gdaladdo` |
| Remote Zarr stores | `scripts/compare_remote_zarr.py` | public cloud stores read in place (EOPF Sentinel-2 Zarr v2, EOPF GeoZarr v3 with shards and value codecs, NOAA HRRR on S3, CMIP6 on Google Cloud Storage, Daymet on Azure, a sharded store on a local port): sizes, geotransforms, nodata vs `gdalinfo` (`/vsicurl/`, `/vsis3/`, `/vsigs/`, `/vsiaz/`), windows vs `gdal_translate` and xarray, overviews vs xarray, bytes and requests fetched |
| GRIB | `scripts/compare_grib_with_gdal.py` (`OUT_DIR URL[#REGEX] ...`; registered in conformance as `grib`, on the repository's GRIB fixtures and the test data's GRIB files) | real products by URL (subsets of NOAA's GFS and HRRR by their `.idx` lines, MRMS, files GDAL writes), band by band: band count, size, geotransform, CRS, pixels, nodata, mask, description and `GRIB_*` metadata, from a file and as a URL |
| Tile archives | `scripts/compare_tiles_with_gdal.py` | MBTiles written by `gdal_translate`/`gdaladdo` and by terrio, pixel for pixel per zoom level; PMTiles pixels; vector tiles read by both tools and written by `ogr2ogr` and terrio: feature counts, areas, lengths per feature key |
| Point clouds | `scripts/compare_pointclouds.py` | every value vs laspy; headers, COPC queries, `writers.gdal` grids and reprojection vs PDAL |
| pyogrio signed buffers | `python/tests/test_pyogrio_buffer_sources.py::test_signed_buffers_match_gdal` (`pyogrio-buffers`) | GeoPackage, FlatGeobuf and GeoParquet bytes against the installed Pyogrio/GDAL reference: columns, values, dtypes, point geometries and CRS match. Missing reference drivers are reported as not compared. Warning text is outside this comparison. |
| Arrow | `scripts/compare_arrow_with_gdal.py` | `Layer.to_arrow()` (WKB and native GeoArrow) vs GDAL's Arrow streams, through pyarrow and GeoPandas; `terrio.from_arrow()` of GDAL's, GeoPandas' and terrio's tables; GDAL's `WriteArrow` of terrio's tables |
| GeoPackage updates and spatial filters | `scripts/compare_gpkg_with_gdal.py` | `--append`, `--overwrite` and added layers vs `ogr2ogr` (features, extents, counts, sequences, R-trees, `integrity_check`, `validate_gpkg.py`, rasters kept); `--spat` vs `ogr2ogr -spat`; timings on a large file |
| CAD drawings | `scripts/compare_cad_with_gdal.py` (`cad`) | Independent AutoCAD R2000 DWG files and public GDAL DXF fixtures (binary DXF, OCS, faces, solids, hatches and blocks), real OSM roads through DWG/DXF, and Terrio-authored DXF read by GDAL. Counts, types, layer names and coordinates; linear tolerance 1e-8 (zero-Z promotion to XYZ reported), curve Hausdorff tolerance 0.001 times diagonal and relative length/area tolerance 0.002; Z bounds separately. Independent DWG coordinates were checked with GDAL/libopencad; generated DWG is cross-read through DXF. GDAL uses unmerged blocks and an explicit UTF-8 override for the mislabeled Russian hatch fixture. |
| Vector conversions | `scripts/compare_with_gdal.py --roundtrip` | files converted by terrio, read back by GDAL |
| Streamed vector conversions | `scripts/compare_streams_with_gdal.py` | conversions read and written as streams vs the same conversions of whole layers (identical files) and read back by GDAL; with `--features N`, a synthetic layer converted by terrio and `ogr2ogr`, with time and peak memory |
| rasterio API | `scripts/compare_rio_with_rasterio.py` | `terrio.rio` vs rasterio: metadata, reads, masks, writes read back by rasterio, features, warping, merging, masking, warped VRTs, rasterio's documentation examples, and `terrio-rio` against rasterio's `rio` command line (see [Coming from rasterio](rasterio.md)) |
| Coordinate transformations | `crates/terrio-crs/tests/epsg_accuracy.rs` | a point per EPSG CRS, forward, inverse and between CRSs, vs GDAL |
| PROJ parameter exports | `python/tests/test_crs_proj_parameters.py` (`crs-parameters`) | Nine WGS 84 projected CRS cases read from exported PROJ strings versus the active rasterio GDAL oracle, forward coordinates within 1e-5 metres. Other regressions cover dictionary/WKT round trips, named datums and explicit shifts, warnings for unrepresentable datums, and boolean flags through Rust, CLI, Python and WebAssembly. |
| Chains through intermediate datums | `crates/terrio-crs/tests/crs_chains.rs`, `scripts/compare_chains_with_proj.py` | every pair of EPSG geographic 2D CRSs on two datums no transformation links directly whose areas overlap, and a projected CRS of each datum, without and with grids, vs GDAL |
| Datum shift grids, geoid models, epochs | `crates/terrio-crs/tests/epsg_accuracy_grids.rs`, `crates/terrio-crs/tests/crs_grids.rs`, `scripts/compare_crs_grids_with_gdal.py` | the same EPSG points with the grids of `scripts/proj_grids.txt`; random points through every grid (forward and inverse), legacy NTv2 and GTX files, NADCON5 and geocentric grids, compound CRSs and coordinate epochs, vs GDAL with the same grids |

A local HTTP check of XYZ `--skip 64` on the 51,486,544-byte USGS GeoTIFF
transferred 38,248,272 bytes in 9 requests before and after block-aware sampling.
All 3,249 output lines were byte-identical. One run of each optimized CLI took
3.89 s before and 1.07 s after; these are local observations rather than a timing
threshold in the test suite.

## Results

The [Conformance](conformance.md) page preserves the October 2026 snapshot; in short:

| Area | Agreement with GDAL |
|---|---|
| Raster drivers | Pixel-identical reads for every test file; terrio-written GTiff, COG, JP2, Zarr and Esri formats read back identically |
| Vector drivers | Identical layers, counts, fields, CRS, extents and geometry types for every file; files terrio writes read back by GDAL as `ogr2ogr`'s own conversions read back |
| Window reads | 160 of 160 local and 22 of 22 remote windows identical |
| `translate` | 100% identical pixels, nearest, bilinear, cubic and average alike (GDAL's resampling arithmetic) |
| `warp` | 21 of 28 cases identical; in the other 7, at most 7 pixels one float32 rounding step apart (source coordinates come from terrio's projection arithmetic, not PROJ's) |
| `mosaic` | 100% identical to `gdal_merge.py` and `gdalbuildvrt` |
| `convert` filters | 28 of 28 option cases identical to `ogr2ogr`, feature by feature |
| `rasterize` | 0 differing pixels in 18 cases |
| `polygonize` | Same polygon counts and areas per value; re-rasterizing reproduces the input |
| `dem` | 81 of 81 cases identical (every mode and option, on four DEMs); color relief VRTs read identically by GDAL to `gdaldem`'s, and `gdaldem`'s read by terrio as by GDAL |
| netCDF-4 and HDF5 | 116 of 116 subdataset checks identical (Sentinel-5P groups, JPSS ATMS and VIIRS products: lists, metadata, summaries, pixels); netCDF-4 written by terrio (`NC4`, `NC4C`, deflate) read by GDAL identically to the source and with the attributes GDAL writes |
| GRIB2 | Every band identical to GDAL 3.12's (pixels, nodata, masks, description, `GRIB_*` metadata; geotransform and CRS equal) on files GDAL writes in each of its encodings (simple, complex with spatial differencing, IEEE, PNG, JPEG 2000 lossless and lossy), on latitude/longitude (0-360 and across the antimeridian), Lambert conformal and polar stereographic grids, with bitmaps, and on NOAA's GFS, GEFS, HRRR and MRMS products (154 bands) |
| Histograms | 84 of 84 cases identical to `gdalinfo -hist` (21 rasters of every type) |
| `calc` | 35 of 37 cases identical; the other two within one float32 rounding step (NumPy's vectorized float32 `sin`, `exp`, `log10`, `arctan2`) |
| `proximity`, `sieve` | 13 of 13 cases identical |
| `compare`, `pixel-info`, `xyz` | GDAL 3.13.3: compare 20 of 21 and xyz 11 text cases identical, plus one shared refusal of non-finite integer nodata; one documented mask-count report difference; pixel-info 64 of 67 identical, 3 within 4e-14 relative (projection arithmetic, one scale/offset ULP) |
| `unscale`, `nodata-to-alpha`, `reclassify`, `as-features` | 30 of 31 cases identical to GDAL 3.13.3's `gdal raster` commands (pixels or features, types, nodata, CRS, color interpretations, scales and affine transforms); the Sentinel-5P case has identical pixels and metadata but a known default-grid difference (reported as within tolerance). An unexpected affine transform fails comparison. Known differences: netCDF default geotransform, selected bands vs GDAL reporting all bands, default layer names, unsupported as-features update/layer options and nodata-to-alpha masks (see [CLI scope](cli.md#as-features)); a missing reference netCDF driver is an explicit case error, and repeated bands, Float32 nodata-adjacent samples, packed grayscale color interpretations, Float64 input converted to Float32 working pixels, and OGR field types are covered. |
| `neighbors`, `nearblack`/`clean-collar`, `enhance` | 103 of 103 cases identical (27, 58 and 18) to `gdal raster neighbors`, `nearblack`, `gdal raster clean-collar` and `gdalenhance`, pixels and masks; one in-place alpha case compared with GDAL's new-file output (GDAL writes stale alpha values) |
| STAC and GeoZarr | 16 of 16 STAC checks (subdatasets, mosaics and windows identical to GDAL STACIT's, 328 footprint fields as `ogrinfo`'s), 99 of 99 STACTA checks (summaries, subdatasets and metadata as `gdalinfo`'s; whole rasters, windows and every overview identical to GDAL STACTA's on its 7 test items and on `gdal raster tile` pyramids of a DEM and a Landsat scene, local, over HTTP and with a missing tile) and 60 of 60 GeoZarr checks |
| Remote Zarr stores | 45 of 45 checks on six public and served stores: sizes, geotransforms and nodata as `gdalinfo`'s; every window identical to `gdal_translate`'s (`/vsicurl/`, `/vsis3/`, `/vsigs/`, `/vsiaz/`) and xarray's, GeoZarr multiscales overviews identical to xarray's levels; windows 2 to 15 times faster than GDAL's |
| Point clouds | 485 of 485 checks: every value identical to laspy; COPC queries and grids identical to PDAL |
| Arrow | 171 of 180 comparisons identical (geometries WKB-equal, values, CRS) on 9 files; the other 9 are 40 OSM multipolygons whose rings start at another vertex than GDAL's |
| GeoPackage updates, `--spat` | 12 of 12 cases identical |
| Coordinate transformations | Every EPSG CRS's forward and inverse points within 1 cm, without and with grids; 99.7 % of CRS-to-CRS points within 1 m |
| Datum shift grids, geoids, epochs | 250 of 250 cases (50,000 points) within 0.02 mm of GDAL with the same grids |

For all 25 RPF comparisons, build the Node package first:

```sh
wasm-pack build js --release --target nodejs --out-dir pkg-node --out-name terrio --no-opt
```

Without Node or `js/pkg-node/terrio.js`, the suite runs 20 CLI/MCP/Python cases.

The four Rust RPF tests that consume prepared CADRG files are explicitly ignored in
ordinary CI, whose reference is GDAL 3.12.2. Run them locally after preparation:

```sh
python scripts/make_rpftoc_fixtures.py ../terrio-data
TERRIO_TEST_DATA=/absolute/path/to/terrio-data cargo test -p terrio --lib rpftoc -- --include-ignored
python scripts/conformance.py ../terrio-data --only rpftoc --strict
```

Selecting these tests without the required files fails; it does not silently pass.
Fixture preparation compares every frame inventory with a fresh GDAL export;
missing frames are restored without replacing existing files, and unexpected
frame names are rejected. Counts may vary with source placement and are not
hardcoded. The polar sample is pinned to the GDAL 3.13.3 commit and its SHA-256 digest is
verified both after download and when using an existing fixture.

The direct footprint binding uses the materialized raster engine; contour reads the raster
by window a strip of rows at a time (see "Contours from lazily read rasters" below). A
cold-cache Python contour run at elevation 2500 on the real `usgs_dem.tif` served over local
HTTP, measured when contour still read the whole raster, read 16,384 bytes while opening lazily
and another 38,182,736 bytes during contour extraction (38,199,120 payload bytes total, two
range GETs, one source file; 51,486,544-byte file, 214 output contours). Contour
conformance compares lines in GDAL's order, vertex by vertex: the Euclidean distance between
corresponding vertices is bounded by the pixel-scaled tolerance, and vertex counts, IDs,
elevations and Z must be equal.

The direct zonal bindings use the existing eager raster engine. A cold-cache
zonal run on the same 51,486,544-byte HTTP-served USGS raster reads 16,384 bytes
at lazy open and another 38,182,736 during analysis: 38,199,120 bytes total,
two range GETs and one source file, even for one small zone. The adapters do not
provide windowed zonal execution.

### Contours from lazily read rasters

`terrio contour`, `terrio.contour` and the JavaScript `contour` read the band by window a strip
of rows at a time (`ops::contour::contour_lazy`). The unit test
`strips_of_any_height_give_the_in_memory_output` checks that strips of 1, 2, 5, 29 and 100 rows
give the in-memory output bit for bit, for lines and polygons from interval, fixed, `MIN`/`MAX`
and exponential levels. Peak resident memory, measured on Linux with an optimized build on a
14448 x 14448 Float32 DEM (the real `usgs_dem.tif` resampled 4x, tiled and compressed: 835 MB
of values, 342 MB on disk), against the previous whole-raster read and GDAL 3.13.3
`gdal_contour` (whose default block cache holds part of the raster):

| Run | Output | Whole raster | Strips | GDAL |
| --- | --- | --- | --- | --- |
| `--levels 3000` to GeoPackage | 162 lines, 275,804 vertices | 882 MiB | 189 MiB | 877 MiB |
| `-i 50` to GeoPackage | 5,548 lines, 9,139,967 vertices | 1,866 MiB | 1,120 MiB | 1,043 MiB |
| `-i 50` to FlatGeobuf | as above | | 905 MiB | |
| `-p -i 100` to GeoPackage | 29 bands, 9,265,190 vertices | | 998 MiB | 1,355 MiB |

Memory no longer grows with the raster: what remained was the output layer, built before it was
written, and for polygons the rings, which are nested after the last row as in GDAL. Line and band
counts and vertex totals equal GDAL's on this DEM.

Since then `ops::contour::contour_to_path`, which the CLI uses for a new or replaced file, writes the lines as
they are finished. The unit test `chunks_of_any_size_write_the_file_of_the_whole_layer` checks that
chunks of a line, of 5,000 bytes and of the whole layer give the file `write_vector` writes (for
GeoParquet, the same features: its pages can end elsewhere), and
`a_failed_read_leaves_the_output_as_it_was` that a read failing partway leaves no new file and
keeps an existing one. Peak resident memory with `-i 50`, on `usgs_dem.tif` resampled to 8192 x 8192
and 16384 x 16384 and on a synthetic 4096 x 4096 noisy DEM with `-i 10`, which gives a 1.6 GB file
of tiny lines:

| Output | Layer first | As finished |
| --- | --- | --- |
| 8192 x 8192 to GeoPackage | 414 MiB | 256 MiB |
| 8192 x 8192 to GeoJSON | 1,185 MiB | 423 MiB |
| 16384 x 16384 to GeoPackage | 673 MiB | 339 MiB |
| 16384 x 16384 to Shapefile | 911 MiB | 344 MiB |
| 4096 x 4096 noise to GeoPackage | 4,605 MiB | 547 MiB |

GeoPackage and FlatGeobuf keep the bounds of each line for the spatial index.

Bytes read over HTTP, measured with the optimized CLI against a local range server that counts
response bytes (each run in a new process, so caches start cold). The DEM was not read whole: only
the full-resolution tiles a strip needs were fetched, without the overviews. A pass reading the
range comes first when the levels depend on it and the band has no `STATISTICS_*` metadata. Its
tiles are fetched again by the contouring pass unless they fit the per-file HTTP block cache
(`TERRIO_HTTP_CACHE_SIZE`, 64 MiB by default), as `GDALComputeRasterMinMax` followed by
`GDALContourGenerateEx` reads the band twice through GDAL's block cache:

| Raster (file size) | Run | Requests | Bytes | Whole-raster read |
| --- | --- | --- | --- | --- |
| `usgs_dem.tif` with statistics (51,486,544) | `-i 100`, `--levels 2500` or `-p -i 250` | 36 | 38,199,120 | 2 requests, 51,486,544 bytes |
| the same without statistics (51,569,471) | `-i 100`, `--levels 2500` or `-p -i 250` | 36 | 38,216,511 | 2 requests, 51,569,471 bytes |
| the 14448 x 14448 DEM above, no statistics (342,359,260) | `--levels 3000` (one pass) | 230 | 343,145,692 | |
| the same | `-i 100` (range pass, then contours) | 458 | 686,275,000 | |

## Running the tests

```sh
scripts/fetch_test_data.sh ../terrio-data
TERRIO_TEST_DATA=../terrio-data cargo test --workspace
python scripts/compare_with_gdal.py ../terrio-data
```

The Rust tests hold expected values taken from GDAL, so they run without GDAL installed; the
comparison scripts need GDAL's Python bindings.

The `overviews` conformance suite compares `gdalwarp -ovr` with Terrio's automatic,
finer, full-resolution and explicit overview choices on synthetic level markers
and real USGS terrain, including forced levels with GCP, RPC and geolocation-array
georeferencing (the geolocation cases use the installed Python bindings with explicit arrays).
It also measures response bytes while downsampling a USGS
COG over HTTP; AUTO must fetch fewer than half the raster bytes of NONE.

```sh
python scripts/conformance.py ../terrio-data --only overviews --strict
```

Fill-nodata comparisons are part of the `dem-calc` conformance suite. To run just
these cases on the real USGS terrain, with holes and explicit validity masks:

```sh
python scripts/compare_dem_calc_with_gdal.py ../terrio-data --only fill-nodata
```

With GDAL 3.13 or later, they also compare what `gdal raster fill-nodata` keeps of a raster
without a geotransform: its description, scale, offset, color table, categories and metadata
items. Two differences are intended: Terrio keeps the unit, which GDAL 3.13.4 drops, and drops
the `STATISTICS_*` items, which GDAL keeps although they describe the unfilled band.

The catalog suite also supplies a lazy HTTP reader and a deferred URL through Python's
source mapping. Catalog construction transfers zero additional tile bytes; an 8x8 real-DEM
query must match GDAL exactly and transfer less than half of the 1.6 MB tile.
Catalog/VRT regressions additionally verify physical indexes and supplied source aliases,
nested masks and netCDF container overwrites; unknown inventories and cyclic references
must fail before opening the destination, without decoding source pixels.

The `vrt` conformance suite cross-reads GDAL/Terrio virtual rasters on USGS terrain,
including whole and cropped requests, derived bands, nodata, masks, full and
separable kernels, and affine/reprojection/GCP/TPS/homography/RPC transforms:

```sh
python scripts/conformance.py ../terrio-data --only vrt --strict
```

### Focal statistics, collars and enhancement against GDAL

```sh
cargo test -p terrio --lib -- neighbors nearblack enhance kernel
cargo test -p terrio-cli --test focal --test mcp
python -m pytest python/tests/test_focal.py
node --test --test-name-pattern='neighbors, collar' js/tests/node.test.mjs
python scripts/compare_focal_with_gdal.py ../terrio-data
python scripts/conformance.py ../terrio-data --only focal --strict
```

The `focal` suite runs 27 `gdal raster neighbors` cases (every built-in kernel, `equal` with
every method on a DEM with deliberate nodata holes, matrices, several kernels and methods at
once, output types and nodata, and two cases on the whole 3612x3612 USGS DEM, which Terrio
reads and writes in four strips), 58 `nearblack`/`gdal raster clean-collar` cases (the
Sentinel-2 L2A true-color image's orbit-edge collar and the Landsat 7 scene, also with an alpha
band and with a mask; both algorithms, colors, thresholds, distances, alpha, masks and in-place
updates, including preserving an existing mask without mask flags) and 18 `gdalenhance` cases (equalization, LUT file text and enhancement with a LUT
file read back, on Byte, UInt16 and Float32 inputs, plus six real-DEM-derived Float64 nodata conversion cases). All 103 are identical with tolerance 0:
every pixel, mask, type, nodata and geotransform, and LUT files token by token. One case is
compared differently: GDAL 3.12.2's in-place flood fill of a raster with an alpha band reads only
the color bands into its line buffer and writes the buffer's stale alpha values back on every
modified line (2,715,128 of the Landsat 7 scene's 4,180,977 alpha values become 0). That case
compares the color bands with GDAL's update and Terrio's alpha band with GDAL's output of the
same cleaning to a new file.

### Pansharpening against GDAL

The fetch script downloads Landsat 8 B8/B4/B3/B2 real image pairs from the public
[rio-pansharpen test fixtures](https://github.com/mapbox/rio-pansharpen/tree/f23d1edbedddf157ca5014ec805918cdf713bb7f/tests/fixtures/tiny_20_tiffs/LC81070352015122LGN00).
The comparison retains unequal pan/spectral resolutions and checks all six interpolation
methods, weights, output selection, bit depth, nodata borders, internal masks, integer
clipping and union/intersection extents against `gdal_pansharpen`. It also cross-reads
GDAL/Terrio pansharpened VRTs as full images and cropped requests, and exercises all six
resamplers on images spanning multiple 512-pixel interpolation blocks. No tolerance is allowed
for integer cases; the Float32 comparison allows 0.002, one ULP at the scene's radiometric scale.

```sh
python scripts/compare_pansharpen_with_gdal.py ../terrio-data
python scripts/conformance.py ../terrio-data --only pansharpen
```

A local HTTP range-server measurement on a 1024×1024 UInt16 Landsat pan and three
512×512 spectral TIFFs fetched 853,965 bytes for a 64×64 output window, versus
3,676,141 bytes for the whole VRT. Both touched four source TIFFs; the window made
eight source GETs and the whole image twelve (plus the VRT description). Source
headers are read at open; the Rust counting-reader regression verifies no pixel
reads at open and bounded interpolation margins for small windows. On that scene,
the development CLI's peak RSS fell from 125,544 KiB to 101,824 KiB with the shared
block implementation and streamed TIFF output, measured with two Rayon threads.
These are fixture measurements, not memory or transfer guarantees for every codec.

### Vector gridding and linear referencing against GDAL

`compare_vector_grid_with_gdal.py` grids Natural Earth's populated places (769 United States
places, above GDAL's 100-point quadtree threshold, and 89 Peruvian ones, below it), GDAL's
`gdal_grid` test points (a regular grid, with many equidistant points) and a 4,400-point subset
of the Autzen lidar (3D) with every algorithm, ellipse, rotation, point limit and per-quadrant
limit, and every option, and compares every pixel, the type, nodata and geotransform with
`gdal_grid` (run with `GDAL_USE_AVX=NO GDAL_USE_SSE=NO`, GDAL's double-precision code; one case
compares its default SIMD code within a tolerance). In a local environment with GDAL 3.13.3: 109
cases, 102 identical, 5 within tolerance (`linear` on scattered points, 4.7e-9 on populations of
1e7 and 1.7e-13 on elevations, identical in Float32; the SIMD `invdist`, single precision, up to
265 on populations) and 2 differing (`linear` on the regular grid off its nodes, 229 of 400 and
1261 of 2451 pixels, where qhull breaks co-circular ties differently). GDAL 3.12 scans every
point for a rotated ellipse where 3.13 searches its quadtree: against 3.12.2 a rotated
`average_distance` also differs, by 1.1e-15.

`compare_lineref_with_gdal.py` runs `ogrlineref` and `terrio lineref` on GDAL's test route and
milestones (geographic, reprojected to UTM, and as two routes told apart by a field, one drawn
backwards): the parts feature by feature, the printed positions and coordinates, and sublines
vertex by vertex. 72 cases: 69 identical, 3 within tolerance (the UTM lengths of a geographic
route's end parts, including the first-NULL-route case, 1.1e-11 to 3.8e-11, from
terrio's projection rather than PROJ). NULL middle parts are skipped identically to GDAL.

Linear referencing skips infinite milestone positions with a warning before part generation;
the GDAL 3.13.3 probe did not terminate within five seconds. NULL begin fields in position
lookup follow OGR numeric NULL-as-zero semantics. Coordinate/subline selection retains OGR
filter semantics, so NULL starts are not selected there. A GDAL NaN-scale GeoJSON probe returns
the final vertex for coordinates and the complete last part for multi-part sublines.
The core in-memory algorithm retains those results. Terrio's GeoJSON reader rejects bare
NaN tokens; SQLite/GeoPackage persists NaN as NULL.

A 10,001-point fixture with 10,000 coincident XY positions completes a 2x2 nearest grid with
a search ellipse in 0.094 seconds (78,364 KiB peak child RSS on this machine). This limited
probe does not establish bounds for larger duplicate-heavy inputs; quadtree order remains GDAL-compatible.

```sh
python scripts/compare_vector_grid_with_gdal.py ../terrio-data
python scripts/compare_lineref_with_gdal.py ../terrio-data
python scripts/conformance.py ../terrio-data --only vector-grid,lineref
cargo test -p terrio --lib -- vector_grid lineref
cargo test -p terrio-cli --test mcp vector_grid
python -m pytest python/tests/test_vector_grid.py
node --test --test-name-pattern='vectorGrid' js/tests/node.test.mjs
```

### Raster dataset masks against GDAL

```sh
cargo test -p terrio-cli --test raster_masks
cargo test -p terrio --lib masked_cogs_written_in_rows
python -m pytest python/tests/test_dataset_masks.py
python scripts/conformance.py ../terrio-data --only raster-masks --strict
```

The `raster-masks` suite compares synthetic Byte and real Landsat inputs with
internal and `.msk` masks: whole conversion, window/overview extraction, five
COG overview resamplers, and single-source, multiple-source and cutline warps.
Masks, types, nodata, CRS and geotransforms must agree exactly. Landsat bilinear and
average warps from a forced overview permit one value of rounding difference;
those cases must also match GDAL's `-wt Float32` output exactly. The same rounding
difference occurs without a source mask. GDAL 3.13.2 ignores a per-dataset mask
when adding a cutline, so those references supply the same binary mask as alpha
and compare the data bands exactly (or within the stated rounding bound).

A masked Landsat COG served locally transferred 283,197 bytes in six GETs for
whole conversion, 147,456 bytes in three GETs for a 17x19 window, and 65,536 bytes
in two GETs for a 16x16 window of its second overview. Each read one source COG;
the suite counts actual payload bytes and requires small reads to transfer less
than whole conversion. These are fixture measurements, not universal bounds.

## Build size and iteration speed

Development and test builds omit debug symbols by default. Enable full debugger
information with `CARGO_PROFILE_DEV_DEBUG=2 cargo test`; this increases disk use.
Incremental compilation remains available locally for repeated edits.

For several independent worktrees, use a shared compiler cache such as `sccache`
with `RUSTC_WRAPPER=sccache`. It caches dependencies; Rust incremental compilation
cannot be cached by sccache, so keep incremental compilation for repeated edits and
add `CARGO_INCREMENTAL=0` only for one-off builds that should fill the cache. Keep
each active worktree's target directory separate: a single shared Cargo target
directory serializes concurrent builds on its lock. Put build targets on disk rather
than a memory-backed `/tmp`, and limit aggregate build parallelism when running
multiple worktrees (for example, by lowering `CARGO_BUILD_JOBS` per worktree). Use
development WASM/Python builds for iteration; run optimized package builds for final
validation.

CI saves dependency caches for PR updates as well as main, disables incremental
compilation, and cancels obsolete runs when a PR receives a newer push. Release
profiles and the full validation matrix are unchanged.

Pull requests, merge queue commits and pushes to `main` run the fast Linux suite (`ubuntu-latest`,
`python (ubuntu-latest)`, `external COG overview parity`, `wasm` in `--dev` mode, `API docs and
packaging`, `reuse`, and `RustSec advisories`). Heavy cross-platform, real-data, feature-matrix,
conformance, and benchmark suites run **daily on `main`** via scheduled workflows (staggered between
03:00 and 06:30 UTC), and on pull requests when requested by label or when directly relevant files
change:

| Job | Pull requests | Daily (`main`) |
| --- | --- | --- |
| Core Linux (`ubuntu-latest`, `API docs and packaging` without `cargo publish --dry-run`) | Every non-doc PR (skipped when only documentation changed, except `docs/cli.md`, `README.md`, `LICENSE-THIRD-PARTY.md`) | 03:00 UTC (`ci.yml`) |
| `python (ubuntu-latest)` & `external COG overview parity` (`ci.yml`) | Every non-doc PR except `js/`/`web/`-only changes; tests run in parallel with `pytest-xdist` | 03:00 UTC (`ci.yml`) |
| `wasm` (`ci.yml`) | Every non-doc PR except `python/`/`scripts/`-only changes, using `--dev`; sub-bundles (`core`, `zarr`, `cog`, `geoparquet`, `terrio-crs` package) also run when `js/` or `Cargo.toml`/`Cargo.lock` changes; `--release` with `ci:wasm`, `ci:npm` or `ci:all` | 03:00 UTC (`ci.yml`, `--release` + all sub-bundles) |
| `real data vs GDAL` (`ci.yml`) | Label `ci:real-data` or `ci:all` (on open/push/reopen, or Run workflow) | 03:00 UTC (`ci.yml`) |
| `GDAL backend (feature build)` (`ci.yml`) | Label `ci:gdal` or `ci:all`, or changes to GDAL backend files or `Cargo.toml`/`Cargo.lock` | 03:00 UTC (`ci.yml`) |
| `Cargo features` (`ci.yml`) | Label `ci:features` or `ci:all`, or changes to `Cargo.toml`/`Cargo.lock` or `crates/terrio-crs/` | 03:00 UTC (`ci.yml`) |
| `MSRV (Rust 1.90)` (`ci.yml`) | Label `ci:msrv` or `ci:all`, or changes to `Cargo.toml`/`Cargo.lock` or `crates/terrio-crs/` | 03:00 UTC (`ci.yml`) |
| `Fuzz targets` (`ci.yml`) | Label `ci:fuzz` or `ci:all`, or changes to `fuzz/` or `Cargo.lock` | 03:00 UTC (`ci.yml`) |
| `cargo publish --dry-run` (`API docs and packaging` in `ci.yml`) | Label `ci:packaging` or `ci:all`, or changes to manifests, `LICENSE*`, `NOTICE` or `README.md` | 03:00 UTC (`ci.yml`) |
| macOS and Windows (`ci-platforms.yml`) | Label `ci:macos`, `ci:windows` or `ci:all` | 04:00 UTC |
| `npm package`, `HEC-RAS corpus`, `point clouds and conformance vs GDAL` (`ci-extended.yml`) | Label `ci:npm`, `ci:hecras`, `ci:conformance` (or `ci:conformance-subset` for changed-file suites only) or `ci:all` | 05:00 UTC |
| Instruction-count benchmarks (`bench.yml`) | Label `ci:bench` or `ci:all` (when Rust sources/manifests change) | 06:00 UTC, recorded in the [benchmark history](#benchmark-history-on-main) (`history` job) |
| Docs & `terrio.dev/web` (`docs.yml`) | Changes to `docs/`, `lite/`, `web/`, `ROADMAP.md`, `zensical.toml` (also on `push` to `main` for those paths) | 06:30 UTC |

For `ci-extended.yml`, `ci-platforms.yml`, and `bench.yml`, adding a `ci:*` label starts its jobs
immediately and reruns them on each push while it stays. For `ci.yml`, `ci:*` labels apply on PR
open, push, or reopen (or manual workflow re-run). All scheduled workflows can also be started by
hand from GitHub Actions (`Run workflow`). Add `ci:npm` to PRs that change the npm build or
WebAssembly-sensitive code, `ci:conformance` (or `ci:conformance-subset`) to GDAL-parity work,
`ci:real-data` for real-data regression checks, and `ci:bench` for performance-sensitive PRs.
When a daily scheduled run on `main` fails, `claude-fix-main.yml` automatically diagnoses it,
files a `daily-ci` tracking issue, and opens a linked fix pull request with the matching `ci:*`
labels when an automated source/test fix applies.

The RustSec advisories job (`audit` in `ci.yml`) runs on every pull request and
on pushes to `main`: advisories are published without the code changing. It runs
`cargo audit` on `Cargo.lock` and on `fuzz/Cargo.lock`, the fuzz targets'
lockfile, with `.cargo/audit.toml` (no ignored advisories). Any vulnerability
fails the job; unmaintained and unsound crates are listed without failing it.
Run `cargo audit` locally from the repository root, and
`cargo audit --file fuzz/Cargo.lock` to audit the fuzz targets' lockfile.

The fuzz targets job (`fuzz` in `ci.yml`) checks the targets in `fuzz/`, a
workspace of their own that `cargo fuzz` builds with a nightly toolchain, against
their lockfile as it is (`cargo check --locked`): a change that breaks a target,
or a dependency change that `fuzz/Cargo.lock` does not follow, fails it. To bring
that lockfile up to date, copy the root one over it and let Cargo remove what the
targets do not use, which keeps the crates the two share at the root's versions:

```sh
cp Cargo.lock fuzz/Cargo.lock
cargo update --manifest-path fuzz/Cargo.toml --workspace
```

## Performance on pull requests

Each pull request that changes Rust sources or manifests gets one comment comparing CPU, speed
and memory of two benchmark suites with main. `crates/terrio/benches/instructions.rs`: warp (4326
to UTM with nearest, bilinear and cubic, GDAL's chunk-dependent grid, and a half-pixel shift),
slope and hillshade, a DEFLATE + floating-point-predictor GeoTIFF read, and zonal statistics of
1024 polygons, each on 1 M synthetic pixels. `crates/terrio-cli/benches/cases.txt`: terrio
commands run in-process on 512 x 512 synthetic rasters and 1024 synthetic polygons
(`cli <case>` in the comment): reprojection, terrain, raster analysis, GeoTIFF decoding and
encoding in each compression, COG, Zarr and netCDF, vector conversions and geometry operations,
and a matrix of `matrix_*` cells over the input axes (UInt16 with 4 bands and nodata, Int16, COG
windows and overviews, Blosc and rechunked Zarr, Zarr overviews at 2048 px, warp options, mosaics
and VRTs, integer calc), so that a speed-up falls into a cell instead of needing a case of its own.
A case is one line, `<name> <terrio arguments>`, whose placeholders (`{dem}`, `{classes_lzw}`,
`{s2@2048}`, `{zones_fgb}`, `{out}`...) `crates/terrio-cli/benches/commands.rs` documents; a line
`input <name> <terrio arguments>` makes an input with a command, uncounted, and words
`KEY=VALUE` before a case's command set its environment. CPU is the
instructions executed and speed the estimated
cycles (instructions plus cache and RAM misses), both from Callgrind; memory is the peak heap of the
operation, the most heap memory it holds at once beyond its input, its output included (a counting
allocator in the benchmark keeps it, and reports it to DHAT). The `bench`
workflow runs both commits under Valgrind in two parallel jobs, and `bench comment` posts the table,
with what each benchmark runs and its exact change, and sets the `perf-regression` label when a
benchmark runs 10% or more instructions or estimated cycles, or needs 10% and 1 MB or more peak
heap. The Claude code review then adds, under the table, the likely cause of each flagged
benchmark in the diff, for the authors it reviews automatically; for a first-time contributor, a
maintainer starts it by removing and adding the `perf-regression` label again. The regular code
review leaves performance to this comment. The peak heap of a commit repeats exactly between runs
on one machine, instruction counts within 0.01% and estimated cycles within 0.1% (both commits run
on the same runner), where shared runners' timings vary by 10–30%. The check never fails a pull
request.

The counts cover every thread of the second of two runs of each operation (the first loads the
EPSG table, starts the thread pool and fills caches), with one worker thread. To run them
locally, install `valgrind` and the runner of the `gungraun` dev-dependency's version:

```sh
cargo install gungraun-runner --version 0.20.1 --locked
cargo bench -p terrio --bench instructions -- --save-baseline=main   # on main
cargo bench -p terrio --bench instructions -- --baseline=main        # on the branch
cargo bench -p terrio-cli --bench commands                           # the commands, likewise
```

Instructions are not time: memory stalls, SIMD width and contention are not counted. Confirm a
flagged change with a timing on real data before acting on it.

## Benchmark history on main

The daily `bench` run on main also keeps its results, so main can be compared with an earlier
main, not only a pull request with its base. Its `history` job, which alone holds `contents: write`
and `issues: write` and runs only on the schedule or by hand on main, runs
`scripts/bench_history.py`:

- **Record.** It turns the run's JSON into one record per commit, `runs/<sha>-<environment>.json`
  on the orphan `bench-data` branch: the commit, its committer date, its position on main's
  first-parent history, `git describe --tags` and its latest release tag, the run's date and link,
  the environment, and each benchmark's instructions, estimated cycles and peak heap. It then
  rebuilds `history.json`, every record in the order of main's first-parent history, with the
  release tags. A commit already recorded in that environment keeps its first record.
- **Environment.** The Rust toolchain (`rustc -V`), the gungraun and Valgrind versions, the
  architecture, and the CPU flags run-time dispatch reads (AVX2, BMI2, FMA, ERMS...; AVX-512,
  GFNI, VAES, SHA-NI and others are left out, as Valgrind hides them from the program). Any of
  these changes the counts without the code changing. The CPU vendor and model are recorded and
  shown, but runners of one feature set count alike, since Callgrind simulates fixed caches (an
  Intel Xeon 6973P-C and an AMD EPYC 9V74 matched on 64 of 66 benchmarks within 3%). A comparison
  of runs on different machine models (on the page, in the issue and on a pull request) says so:
  the metrics can be noisier.
- **Check.** It compares the run with the latest earlier run of main **in the same
  environment**, at 2% for instructions, 5% for estimated cycles and 5% and 64 KiB for peak heap
  (`--threshold`, `--cycles-threshold`, `--memory-threshold`, `--memory-floor`): counts repeat
  within 0.01%, 0.1% and exactly, but a change elsewhere can move the code's layout and the
  simulated cache misses by 1 to 2%, and a small heap change is rarely worth an issue. The first
  run of an environment, such as after a Rust release, is compared with the latest run of another
  one at 2.5 times the thresholds of CPU and speed; its regressions carry a note that the
  environment changed too. A commit recorded in two environments is not a regression. The job
  summary also lists what moved since the latest release: from the first run of the environment
  after the tag.
- **Issue.** Regressions go to one open issue labelled `perf-regression`, "Performance
  regressions on main": a section per commit range, with a compare link and a line to check per
  benchmark that got worse (`- [ ] cli clip: CPU +4.8%, speed +6.4%, memory +29%`). Check a line
  once it is inspected: fixed, accepted, or not a real regression. Each new range also comes as a
  comment with the full table, which notifies the issue's watchers. A hidden marker,
  `<!-- terrio-bench-item: <first old> <first new> <old> <new> -->`, keeps a range from being added
  twice, in an open or closed tracker; the job edits only
  its own lines and re-reads the body just before writing it, so ticks and notes stay. Once the
  tracker is closed, or near GitHub's limit of 65,536 characters for a body, the next regression
  opens a new one.
- **Bisection.** Run the workflow on main (`Run workflow`) with `ref` set to a commit of main's
  first-parent history in a range of the tracker (7 to 40 hex digits): it benchmarks and records
  that commit and narrows each range that holds it and still has a line to check, on the
  benchmarks still to check (a ticked one no longer counts), with a comment
  on the tracker: the range narrowed to the
  side where the regressed measures changed, and the next commit to try. About log2(n) runs find
  the commit among n. When measures moved at different commits (two steps), the range keeps the
  first and the comment names the range of the later one, to bisect separately. The commit must be in the environment of the range's ends; when the runner's
  differs, run the ends again with `ref` first.

The [benchmark history dashboard](bench/index.html) reads `history.json` in three views: a list of
the benchmarks with their CPU, speed and memory change since a release and the commits of their
steps (worst first, with a benchmark's charts on a click), a heatmap of benchmarks by runs with the
number of benchmarks each run made worse, and one chart of every benchmark with the movers in
colour. Filters choose regressions, improvements, benchmarks that regressed then recovered, a
release, an area or a name. A step compares a run with the previous run of its environment, as
`check`; the change over a range is carried across an environment change only through a commit
recorded in both, and otherwise starts again at 0. The dashboard reads
`raw.githubusercontent.com/<repo>/bench-data/history.json`, another repository's with
`?repo=<owner>/<name>` or any file with `?data=<url>`. To try it on a fork, enable the scheduled
workflows in the fork's Actions tab (GitHub disables them on forks), or run `bench` by hand on main.

```sh
# Record a run and compare it, as the history job does (bench-data checked out at ../bench-data):
cargo bench -p terrio --bench instructions -- --output-format=json > main.json
python3 scripts/bench_history.py record main.json --sha "$(git rev-parse HEAD)" --data ../bench-data
python3 scripts/bench_history.py check --sha "$(git rev-parse HEAD)" --data ../bench-data
python -m pytest scripts/tests/test_bench_history.py
```

## Native thread budget

`cargo test -p terrio --lib thread_limit` checks initialization, invalid and late requests,
concurrent pool use, and exact eager and lazy full-band TIFF values with one and two threads.
Linux repeats the bounded two-thread read after `fork()`. The
`bounded_background_work_and_pool_survive_fork` test exercises nested and background pool work
in the parent and child. Run the tests with `RAYON_NUM_THREADS=4` to check that an explicit limit
overrides the environment while an unset limit retains it.

For concurrent small-read latency, build the example and run it in fresh processes against a
large compressed GeoTIFF. Here `default` selects the environment's ordinary pool size.

```sh
cargo build --release -p terrio --example thread_limit_latency
RAYON_NUM_THREADS=8 target/release/examples/thread_limit_latency terrain.tif default 15
RAYON_NUM_THREADS=8 target/release/examples/thread_limit_latency terrain.tif 2 15
RAYON_NUM_THREADS=8 target/release/examples/thread_limit_latency terrain.tif scoped:2 15
```

The example disables terrio's decoded-block cache, warms the file cache and reports median and
95th-percentile latency in milliseconds. It reads a small window through its own handle and
samples it at roughly 1 ms intervals between reads while the first band is read on another
thread. Choose a raster with enough chunks that its full reads span many small-read samples.
The timings include contention with the full reader and vary with the file, machine and cache
state. The general `scripts/perf_matrix.py` threaded read cases compare the default path.

The dashboard also shows each exact table (remote reads, the memory of commands and of Python
operations), with every commit of main that changed one. `scripts/bench_suites.py` reads them from
main's history in the daily run and writes `suites.json` on `bench-data`; it measures nothing.

Valgrind runs one thread at a time, so it cannot show a gain from threads. `bench-timed.yml` times
those operations daily on main (07:00 UTC, 20 to 30 minutes): GeoTIFF and COG writes, Zarr reads
over HTTP and conversions, warped VRT reads and warps, FlatGeobuf reads, and a time series of remote
images read as one cube, each with terrio and GDAL 3.13.3 on the same runner, on every thread
(`scripts/perf_matrix.py` cells). Each figure is terrio's time over GDAL's in the same run, which
leaves out most of the runner's speed; `scripts/bench_timed.py` keeps every run in `timed.json` on
`bench-data`, and the dashboard shows the latest ratios with their range over the runs. Over five
runs on four CPU models most ratios moved by 3 to 21%, so they are shown and not checked: nothing
here opens or updates an issue.

## Exact tables, checked daily

The next three tests compare what they measure with a table in the repository. In `ci.yml`, they run on
daily (`schedule`) and manual (`workflow_dispatch`) runs, and on a pull request labelled `ci:all`
or from a `ci-fix/` branch (`ci.yml` has no `labeled` trigger, so adding `ci:all` to an open pull
request takes effect on the next push or re-run). In `ci-platforms.yml`, they run on daily and
manual runs, on a pull request labelled `ci:all` (which starts both platform jobs on its own), and
on a `ci-fix/` branch that also carries `ci:macos` or `ci:windows` (one of those labels is needed
to start a platform job for `ci-fix/`; `ci:macos` or `ci:windows` alone runs with the `pr`
profile). Other pull requests and pushes leave them out via nextest's `pr` profile
(`.config/nextest.toml`) and `PYTEST_ADDOPTS`. Locally, `cargo test -p terrio --test remote_budget`
and `cargo test -p terrio-cli --test memory_scaling` run them with default features, as does a plain
`cargo test` of each crate, as long as the `gdal` feature is not enabled (so `--all-features` skips
them); every local pytest run on Linux runs the Python one. A pull request that changes a value
should write its table again with the commands below (on Linux for `remote_budget` and the Python
table); otherwise the next daily run fails on it.

`exact-tables.yml` runs the two Rust tables alone on Linux, macOS and Windows, and the Python table
on Linux, in 10 to 15 minutes, where the full macOS run takes an hour and a half: by hand on any
branch (`gh workflow run exact-tables.yml --ref <branch>`), and at each push to a `ci-fix/` branch.

## Requests and bytes of remote reads

`crates/terrio/tests/remote_budget.rs` reads COGs (bands interleaved, and one plane per band), Zarr
stores (chunked, sharded, and with shards under 1 MiB), a GeoParquet file, FlatGeobuf files (opened,
streamed with a date field, and converted in a box) and a GeoPackage of 20 KB rows (converted) by URL
from a local port, and compares the requests and bytes each read
takes with the table in `crates/terrio/tests/data/remote_budget.txt`. The counts are exact: each case
has its own server, so caches start cold, and runs on one thread. The requests are every one
answered, a "not found" to a probe for a file the store does not have included. The server answers
each request after 100 ms, and the table also has each read's round trips: its longest chain of requests each
sent after an earlier one's answer. On a cloud store a read takes about its round trips times the
store's latency, plus its bytes over its bandwidth. Any change fails the test (where a read's
requests overlap, its round trips may differ by one; they are checked on Linux only, as other systems
schedule overlapping requests less evenly), so a pull request that changes how much a
remote read fetches, or how many answers it waits for, writes the table again on Linux, and the
table's diff shows what it saves or costs (updating requires Linux so non-Linux round-trip timing
cannot overwrite the Linux baseline):

```sh
TERRIO_UPDATE_REMOTE_BUDGET=1 cargo test -p terrio --features remote --test remote_budget
```

## Round trips of remote cubes

`python/tests/test_remote_cubes.py` computes small remote `open_stac` cubes from a local server that
answers each request after 200 ms: a mean over the dates, `zonal_stats`, a cube at the resolution of
an overview, one on a grid of the next UTM zone, and one of merged days. For each, it checks the
round trips: the longest chain of requests each sent after an earlier one's answer. dask computes the
chunks one after another, so the chain grows with each chunk that was not fetched ahead. The counts
move by a few between runs, so each case has a limit, set in the test. A mean takes 3 to 6 round
trips, 30 with nothing fetched ahead, and its limit is 15. It runs on Linux only.

## Peak memory at two sizes

`crates/terrio-cli/tests/memory_scaling.rs` runs commands (warp, Zarr, calc, polygonize, GeoJSON
to FlatGeobuf, Zarr to COG) in its process on inputs of 1,024 and 4,096 pixels on a side, and
compares the peak heap of each with the table in `crates/terrio-cli/tests/data/memory_scaling.txt`.
The peak counts every thread, with one worker thread and a 4 MiB block cache. A peak that moves by
more than 5% and 0.5 MiB fails the test; a pull request that changes one writes the table again.
Two cases depend on how fast threads run against each other: Zarr to COG runs in a
`with_thread_limit(1)`, where its peak is exact, and the large peak of `contour`, which reads strips
ahead, may move by a strip (8 MiB).

```sh
TERRIO_UPDATE_MEMORY_SCALING=1 cargo test -p terrio-cli --test memory_scaling
```

The two sizes show how a command's memory grows: one that holds its input grows 16 times, one that
works piece by piece would keep about the same peak. All grow today, between 6 and 16 times
(`calc` stops growing once the input is larger than the few strips it holds at once).

## Peak memory of Python operations at two sizes

`python/tests/test_memory_scaling.py` runs Python operations (`convert` to a COG, `warp`, `mosaic`,
`polygonize`, `open_vector` of a GeoJSON file, an xarray array written to Zarr, a `mosaic` resampled
to a COG and one to a VRT, `open_vector` of a FlatGeobuf file, the reprojection of an xarray array
in memory, `write_vector` to a GeoPackage) each in a child
process, on inputs of 1,024 and 4,096 pixels on a side, and compares the peak resident memory of
each with `python/tests/data/memory_scaling.txt`. The child runs on one thread, with a 4 MiB block
cache and no transparent huge pages, and counts from what it holds after a first run. A peak that
moves by more than 10% and 2 MiB fails the test; a pull request that changes one writes the table
again:

```sh
TERRIO_UPDATE_MEMORY_SCALING=1 pytest python/tests/test_memory_scaling.py
```

## Benchmark harness regressions

### CRS benchmark regressions (#266, #268)

```sh
cargo test -p terrio-crs --test crs_benchmark
```

The fixture `crates/terrio-crs/tests/data/crs_benchmark.json` retains the source
revision and oracle environment from rust-proj-capability: revision
`ddd9fac70ec370acd9651ebb8b46035207347ad5`, PROJ development version 9.10.0,
commit `5fa31c29f0a806568ed7bc76c1a557604db4a804`, pyproj 3.8.0. This is the
projection-suite operation oracle; the upstream CRS study uses a separate frozen
PROJ 9.9.0 oracle without grids.

Five 91-point graticules check Mollweide, Wagner IV/V, oblique ellipsoidal
orthographic and explicit-parallel Winkel Tripel. Forward tolerance is 1 mm;
inverse tolerance is 1e-7 degrees with longitude weighted by cos(latitude), or
1e-6 degrees at exact input poles (one last bit before asin moves Wagner IV
latitude by 8.5e-7 degrees between native/WASM math implementations).
Where PROJ refuses its own valid forward result at a pole or map boundary,
Terrio may refuse too or recover the original point within that tolerance.
The orthographic inverse uses an analytic ray–ellipsoid intersection and can
recover visible poles where the reference iteration fails. Additional round-trip
checks cover seven origins, three figures, local scales/rotations and false
offsets (1e-5 degrees at the ill-conditioned limb); outside-limb queries fail.
The five oracle comparisons are registered in the `crs` conformance suite.

PROJ's Mollweide iteration leaves a small nonzero x at the pole (112.5 m at
longitude -180 on a 6,371 km sphere). Terrio preserves this reference behavior;
this is not a claim of mathematical exactness. Winkel Tripel retains the CRS
default `lat_1=0`; an explicit `lat_1=acos(2/pi)` in degrees is used to compare
with the operation oracle. The separate default test guards this distinction.

With GDAL's Python bindings, NumPy, and PyYAML (`pip install pyyaml`) available, run:

```sh
python -m unittest discover -s scripts/tests -v
```

These tests exercise benchmark correctness gates, independent CPU-budget selection,
interleaved measurements and Linux affinity/background-load handling. They run in
CI's real-data job without downloading benchmark datasets or asserting timing
thresholds. Performance measurements remain an explicit local task; see
[Benchmarks](benchmarks.md) for the methodology and latest GDAL version used.

The VRT conformance suite also compares ordinary GeoTIFF warp output against GDAL
for multiband inputs with distinct per-band nodata, both jointly invalid and
independently invalid pixels, and a separate destination fill. Nearest and bilinear
cases require exact pixel agreement (tolerance 0).

Pansharpened VRT comparisons include repeated/reordered Int64 and UInt64 pan
passthrough bands above 2^53, checked in their native integer dtype with tolerance
zero. A counted-reader regression requests three passthrough output bands
sourced from two pan bands in a 2×2 window with one two-band read (64 native sample bytes),
rather than three one-band reads (96 bytes); no spectral pixels are fetched.

The `warp-policy` suite compares versioned kernels and PixelIsPoint metadata on
real USGS terrain. It selects Terrio's `3.12` or `3.13` kernel to match the installed
GDAL, checks nearest and four interpolation kernels at 10/25/60 m plus rotated
output grids, and checks GeoTIFF/COG translation. Raster type, CRS, corner transform,
nodata and validity are checked; interpolated Float32 elevations allow 0.002 m.

```sh
python scripts/conformance.py ../terrio-data --only warp-policy --strict
cargo test -p terrio --test crs_policy
cargo test -p terrio-cli --test mcp coordinate_operation_warnings_and_controls_reach_mcp
```

Known numerical limitation: on rotated grids whose output centres land exactly on
source centres, GDAL's optimized stretched Lanczos recurrence can differ from
Terrio's direct sinc evaluation. A 40×30 USGS case showed a maximum 2.54 m
difference; the fractional-origin rotated cases above agree exactly. This is
separate from the 3.13 scale change and is not claimed as pixel-identical parity.

The `warp-matrix` suite compares `warp` and `translate` with GDAL on small synthetic rasters. It
crosses the 14 resamplers with six source geotransforms (north-up, south-up, mirrored, rotated,
turned by 90 degrees, non-square), seven kinds of pixels (integer and floating-point types with
nodata, NaN, a dataset mask or an alpha band) and six output grids. It also covers sources with an
external `.ovr`, VRTs, resampled reads of whole rasters and fractional windows, and the area
resamplers on 0.1 m pixels, whose edges rounding moves by more than GDAL allows. No data is
downloaded:

```sh
python scripts/conformance.py ../terrio-data --only warp-matrix --strict
python scripts/compare_warp_matrix_with_gdal.py --only "rotated float32-nodata"
```

Integers, and resamplers that pick a source value, must agree exactly (a value halfway between two
integers may round either way), and other floating-point values within 1e-3. GDAL's area resamplers
misweigh or invent some pixels (see [Intentional
divergences](gdal.md#intentional-divergences-from-gdal)). Wherever one of them differs from terrio,
the script computes the source's exact overlap with the output pixel's footprint (for resamplers
other than `sum`, the box between two opposite corners, as in GDAL), and terrio must agree with it
at every such pixel. The report counts them. `sum` from overviews is left out: `sum-overviews`
covers it.

## Benchmark mismatch regressions

The `benchmark-metadata` conformance suite compares real SRTM Zarr output, a
four-tile USGS VRT and Natural Earth populated places in GeoPackage against GDAL.
It also checks a real SRTM crop with 1,599 assigned GCPs through COG conversion:

```sh
python scripts/conformance.py ../terrio-data --only benchmark-metadata --strict
```

It requires exact GCP coordinates and CRS, no invented affine, and exact colors,
field schemas, pixels, masks, attributes and normalized
geometries. The VRT reference explicitly disables GDAL 3.13's synthetic virtual
overviews to match Terrio's supported base-resolution output. The separate
[benchmark output investigation](benchmark-parity.md) records full numerical
errors and intentional differences; benchmark equivalence checks remain exact.

The `benchmark-compat` suite independently decodes native WebP and JPEG XL output
with GDAL, verifies lossless pixels and alpha, checks that WebP quality changes
lossy output, and compares both GDAL terrain arithmetic profiles (Horn and
Zevenbergen–Thorne). With GDAL 3.13 it also compares every COG overview on a real
DEM and an odd-sized optical crop:

```sh
python scripts/conformance.py ../terrio-data --only benchmark-compat --strict
```

The GDAL 3.13 COG profile supports nearest/average without alpha or explicit masks.
The GDAL 3.13 terrain profile covers slope and standard hillshade. Exactness on
these fixtures does not promise identical transcendental/SIMD rounding across
architectures. JPEG XL cases cover Byte/UInt16, one/three bands, strips and tiles;
macOS/Windows CI runs the matching native round-trip regression.

The benchmark compatibility suite also preserves entity text from GDAL-authored
TIFF metadata and asserts actual JPEG XL block dimensions. The portable GDAL 3.13
slope golden unit check permits one Float32 ULP for platform `atan` rounding; this
allowance does not apply to exact benchmark or conformance comparisons.

### Footprint attributes and singleparts (#275)

```sh
cargo test -p terrio --test merged processing::
cargo test -p terrio-cli --test processing
python scripts/conformance.py ../terrio-data --only footprint --strict
```

The GDAL comparison writes real DEM and Landsat footprints as Shapefiles in both
multipart and singlepart modes, with union/intersection band validity. Temporary
copies add a nodata stripe and a hole to exercise disconnected regions. It checks
feature counts, source-path and custom text fields, CRS and symmetric-difference
area (at most `max(1e-6, reference area * 1e-12)` per feature). Rust regressions
also cover holes, corner-touching regions, empty output schemas, field validation
and sequential singlepart IDs. Python and JavaScript also expose direct
footprint operations with band selection, union/intersection, an optional mask,
singlepart output and explicit text attributes. Unlike the CLI, they add no
source-path attribute automatically; callers provide it explicitly when needed.

### Zonal and point-sampling output controls (#280)

```sh
cargo test -p terrio --test merged -- processing:: raster_analysis::
cargo test -p terrio-cli --test processing --test raster_analysis
python scripts/conformance.py ../terrio-data --only analysis-output --strict
```

The `analysis-output` suite checks real Tennessee polygons and points across DEM,
Landsat and NLCD rasters. Independent GDAL/NumPy baseline checks cover pixel
selection, nodata and statistics. Output CRS comparisons use GDAL transformations
with a 1e-5 metre tolerance in EPSG:3857; rounded values, original attributes,
integer counts and nulls must match exactly. Rust/CLI regressions cover positive
and negative halfway rounding, huge finite values, Z/M preservation, precision
limits and errors before output creation. Decimal places affect only computed
numeric attributes, not coordinates or format-specific trailing-zero display.
The options also apply to Python's bundled CLI and MCP. Direct zonal statistics
are exposed as Python `zonal_stats` and JavaScript `zonalStats`; direct
point-sampling functions remain unavailable in the language bindings.

## Compound authority references

`cargo test -p terrio-crs --lib` (also with `--features wbprojection-fallback`)
checks compound EPSG URNs, invalid component roles and unrelated text. GML and
CityGML regressions keep both components and normalize horizontal axis order
without changing height. Python path/bytes and layer CRS arguments are covered
in `python/tests/test_compound_crs_urn.py`; Node covers shared parsing and GML XYZ.
The registered `compound-crs` suite runs
`scripts/compare_compound_crs_with_gdal.py`: three EPSG horizontal/vertical pairs
against GDAL 3.13.3 with `GML_REPORT_COMPD_CS=YES`, with exact component IDs,
2+1 axes and normalized XYZ. CRS
names and serialized PROJJSON text are deliberately outside that comparison.

## Engineering and vertical WKT keywords

`cargo test -p terrio-crs --test wkt_root_keywords` checks engineering roots,
case-insensitive keywords, vertical root identifiers and malformed syntax, both
with and without `wbprojection-fallback`. Python and Node share eleven GDAL
3.13.3-authored metadata references. Python also covers reader constructors and CLI
literal/file arguments. Compare independent GDAL identity and real USGS elevation
pixels with unchanged nodata and affine:

```sh
python scripts/conformance.py ../data --only wkt-keywords --strict
```

The registered comparison also writes each definition to GeoTIFF and COG, and
adds three engineering definitions with root EPSG:5800 identifiers. Across 14
definitions and both formats, native reads retain the exact input WKT and GDAL
reads equivalent CRS identities/kinds; USGS pixels, sample type, nodata and affine
are exact. Engineering-to-Earth transforms are unsupported and their refusal is
checked after each engineering round trip. Local validation uses GDAL 3.12.1;
the original eleven metadata references were authored by GDAL 3.13.3.

`python/tests/test_gtiff_engineering_crs.py` checks engineering roots, unit IDs,
root IDs and compact EPSG controls across whole, byte, lazy-streamed and rio
writes, with pyproj available and unavailable. GeoKeys must include user-defined
model type 32767 and a general citation, without a projected or geographic CRS
code for engineering definitions. The original writer failed all 48 initial
GeoKey cases; the expanded matrix has 138 cases. Node covers engineering WKT
through GeoTIFF/COG byte writing and reading in WebAssembly.
Engineering roots are refused before the legacy projection fallback, including
in unoptimized WebAssembly warps, where the fallback's large frame could exhaust
the stack. Node also checks that the dataset remains readable after this refusal.

## Stored raster CRS definitions

`python/tests/test_raster_stored_crs.py` checks JPEG 2000, Zarr and GeoPackage
rasters with LOCAL_CS, ENGCRS and ENGINEERINGCRS definitions. Each is tested
without an identifier, with unknown EPSG identifiers and with another authority.
Tests independently inspect the stored WKT, then check eager and lazy read-back
of the exact definition, grid, type and pixels. Engineering CRSs must still
refuse a warp to EPSG:4326. Registered EPSG:32615 controls retain their existing
behavior, including identifier fallback when Zarr or GeoPackage lacks a usable
definition. These are metadata-preservation checks, not a numerical GDAL claim.
Stored-definition fields containing a local filename are not resolved; tests
check both absence of a CRS and fallback to a separate valid EPSG identifier.

## Standalone CRS feature coverage

Run the standalone suite separately from the workspace to avoid Cargo feature
unification with Terrio, which enables the optional projection fallback:

```sh
TERRIO_TEST_DATA=../terrio-data cargo test -p terrio-crs
TERRIO_TEST_DATA=../terrio-data cargo test -p terrio-crs --all-features
```

Both runs exercise EPSG tables and grids; the data-dependent tests require the
reference datasets described above. The 117-method inventory explicitly checks
45 native methods with default features and 89 with `wbprojection-fallback`.
Unsupported methods must be refused in every tested encoding. The projection
conformance runner enables the fallback to retain Terrio's full coverage.

## Geocentric endpoints (#269)

`crates/terrio-crs/tests/data/geocentric_benchmark.json` retains the
`pair-4979-4978` fixture from rust-proj-capability revision
`ddd9fac70ec370acd9651ebb8b46035207347ad5`: its CRS-study oracle is PROJ 9.9.0,
pyproj 3.8.0, without grids. This is distinct from the projections-suite oracle.
The source point is longitude 147, latitude -42, height 100 on EPSG:4979,
transformed to EPSG:4978 with all three expected Cartesian components retained.

`geocentric_reference.json` adds 26 cases / 63 points frozen with GDAL 3.12.2 /
PROJ 9.8.1: forward/inverse, poles, centre/interior conventions, GRS80 and spherical
ellipsoids, linear units, axis options, prime meridians, WKT1/WKT2 without IDs,
projected composition, datum transformations and an ITRF2014-to-GDA2020 coordinate
epoch. Two custom geocentric TOWGS84 cases use explicit GDAL pipelines because
PROJ's CRS factory drops that declared transformation. Both the operation and
the exception are recorded; tolerances are not widened to hide it. Zero-valued
Helmert regressions retain the Cartesian datum operation across different
ellipsoids; an explicit GDAL no-op checks Cartesian vector preservation.

```sh
cargo test -p terrio-crs --test geocentric
cargo test -p terrio --test merged geocentric::
cargo test -p terrio-cli --test mcp
python scripts/conformance.py ../terrio-data --only geocentric --strict
python -m pytest python/tests/test_geocentric.py
node --test --test-name-pattern='geocentric XYZ' js/tests/node.test.mjs
```

The conformance suite compares the CLI to live GDAL for every stored case. It
reports nonzero component errors as within tolerance (1 mm Cartesian/projected
and height; 1e-8 degrees geographic), never as identical. The Rust tests also
check malformed definitions, nonfinite inputs, round trips, coordinate metadata,
vector Z and measure retention, and an actual MCP XYZ call through `--dim 3`.

## Shapefile dataset names

`python/tests/test_shapefile_dotted_names.py` verifies dotted stems through eager,
streamed, paged and metadata reads, plus Layer, conversion and CLI writes.
It checks matching SHP/SHX/DBF/PRJ/CPG components, uppercase sidecars and geometry
extensions, UTF-8 attributes, CRS and geometry. Neighboring datasets use different
attributes and CRS, and every neighbor component must remain byte-for-byte
unchanged. Dots in directory names and multiple dots in stems are included.
Explicit-driver controls cover extensionless and mismatched names, including
companion extensions: the geometry file is normalized to `.shp` and remains
distinct from SHX/DBF/PRJ/CPG outputs. Unknown dotted suffixes remain part of the
basename: `roads.v2` becomes `roads.v2.shp`, preserving neighboring `roads.*`.
Converting to an alias of the source reads the input whole before writing.
Error cleanup removes only normalized output components. These are dataset-identity
and file-preservation checks, not numerical GDAL parity.

## Shapefile archives (#278)

The public archive regression runs without optional Terrio features. It checks
point, Z point, line and polygon-with-hole geometries, scalar attributes/nulls,
EPSG:4326, required ZIP members, UTF-8 at the 254-byte boundary, overlong-URL
refusal and explicit unsupported output. Native runs also compare every member
with the existing filesystem writer. Z-only output must not invent M=0 values;
all-asterisk text must remain text rather than becoming a numeric null marker.
Z-only point, multipoint, line and polygon records omit optional M sections, as
GDAL does, and keep zero M bounds in the file header. Where filesystem output
has real M samples, the record M range excludes missing samples.

```sh
cargo test -p terrio --no-default-features --test shapefile_archive
CARGO_TARGET_WASM32_WASIP1_RUNNER=wasmtime cargo test -p terrio \
  --target wasm32-wasip1 --no-default-features --test shapefile_archive
# After rebuilding the JS package: actual wasm32-unknown-unknown execution in Node
node --test --test-name-pattern='Shapefile ZIP' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only shapefile-archives --strict
```

The `shapefile-archives` suite cross-reads the ZIPs with GDAL and Terrio on 16
Natural Earth places, Las Vegas roads and Tennessee counties each, using explicit
scalar test attributes. It checks nulls, EPSG:4326 and exact coordinates after
normalizing ring orientation/start, part order and the Polygon/single-part
MultiPolygon wrapper (the Shapefile record stores those identically). The Z/text
case also checks independent GDAL reads of Z without an invented M, and all-asterisk
text. These comparisons use exactly
representable real attributes; general DBF real precision is documented in
[the archive format policy](formats.md#shapefile-zip-output-in-memory).

## Shapefile self-touching rings (#308)

Esri allows a polygon ring that touches itself at a vertex to enclose a hole. Since
3.13.0, GDAL splits such a ring into an exterior and holes in `organizePolygons`,
for records of several parts; GDAL 3.12 keeps it as stored. Terrio reads these
rings as GDAL 3.13 does.

```sh
cargo test -p terrio --lib shapefile
python scripts/conformance.py ../terrio-data --only shapefile-rings --strict
```

The `shapefile-rings` suite writes 18 synthetic records with OGR (Esri holes, a
single-part record, rings stored from inside a hole, figure-eights, spikes,
same-direction loops, duplicate points, hole parts that are figure-eights or enclose an island, and stored holes touching
the exterior), checks in the `.shp` that the rings are stored as given, and compares
OGR's reading with Terrio's GeoPackage output, ISO WKB byte for byte. With GDAL 3.12
the reference is GDAL 3.13.1's reading, frozen in the script. One case is within
tolerance rather than identical: a hole part enclosing an island gives the same valid
polygons, but GEOS `MakeValid` returns both rings in the other direction and from
another start vertex.

With GDAL 3.13 or later, the suite also reads every record with
`OGR_ORGANIZE_POLYGONS` set to `DEFAULT`, `CCW_INNER_JUST_AFTER_CW_OUTER` and `SKIP`
(terrio: `--oo ORGANIZE_POLYGONS=...`), which GDAL splits the rings for too. With GDAL
3.13.3, 52 of these 54 cases are identical or within tolerance (the hole part enclosing
an island again, polygon by polygon for `SKIP`). Two `CCW_INNER_JUST_AFTER_CW_OUTER`
cases are known differences, reported as not compared: when GDAL splits a ring it
switches to `DEFAULT`, but the rings before the split one have no area, so they
enclose no other ring; terrio organizes the record as for `ONLY_CCW`. In one of them
GDAL also takes a ring whose first vertex is repeated for a self-touching ring.

## PMTiles decoded-byte limits (#279)

With `default-features = false, features = ["tiles"]`, native and WebAssembly
builds support uncompressed, gzip and Zstandard PMTiles payloads through the same
pure-Rust decoders. Brotli is unsupported. The sparse caller supplies fetched
ranges, including in browsers; no native filesystem or network support is needed.

```rust
use terrio::sparse::SparseFile;
use terrio::tiles::{PmTilesReadLimits, TileArchive};

let file = SparseFile::new(archive_length);
let limits = PmTilesReadLimits {
    root_directory: Some(8 * 1024 * 1024),
    leaf_directory: Some(8 * 1024 * 1024),
    metadata: Some(8 * 1024 * 1024),
    tile: Some(16 * 1024 * 1024),
};
// Fetch file.missing() ranges and insert them, retrying as described in sparse's docs.
let archive = TileArchive::from_sparse_with_limits(file.clone(), limits);
```

These are example caller policies, not defaults. `None` means unlimited; existing
`from_sparse` calls retain their behavior. Each limit applies separately to a
payload, including construction-time root and metadata decoding and later leaf,
single-tile and batched-tile decoding. Exactly-at-limit output succeeds;
`terrio::Error::DecodedLimitExceeded { resource, limit }` distinguishes refusal
from malformed data, unsupported codecs and missing sparse ranges. The bounded
reader probes one byte beyond the limit and stops without collecting the rest.
Limits cover decoded bytes before parsing, not codec working memory, parsed
objects, cumulative caches, image/MVT expansion or compressed input transfers.
Normal sparse block sizing/read-ahead still applies. These configurable limits
are currently a Rust API (including Rust compiled to WASM). Python, CLI and the
JavaScript remote wrappers retain their existing unlimited defaults. Malformed
PMTiles offset/range arithmetic is refused with `InvalidData`, including root,
metadata, leaf and tile locations and directory-relative offsets/tile runs.

The public-API regression constructs independent PMTiles with leaf directories,
raw/gzip/Zstandard payloads and a 1 MiB repeated tile. It checks all four limits
at the exact boundary and one byte over, a zero tile budget, unlimited defaults,
missing-range retries and measured fetched bytes (construction fetches under
20 KiB and the trailing 256 KiB is never fetched). Run natively or in WASI:

```sh
cargo test -p terrio --no-default-features --features tiles --test pmtiles_limits
CARGO_TARGET_WASM32_WASIP1_RUNNER=wasmtime cargo test -p terrio \
  --target wasm32-wasip1 --no-default-features --features tiles --test pmtiles_limits
cargo check -p terrio --target wasm32-unknown-unknown --no-default-features --features tiles
```

## CRS reading against PROJ's PROJJSON (#1058)

`projjson_corpus_epsg.jsonl.zst` and `projjson_corpus_esri.jsonl.zst` hold every CRS of terrio's EPSG table (geographic,
geocentric, projected, vertical and compound) and ESRI table, as PROJ 9.9.1
writes it in WKT 2 (`WKT2_2019`), GDAL WKT 1 and ESRI WKT 1: 35,354 texts, each
with the PROJJSON PROJ writes for it (pyproj 3.8.0, network off). The test reads
each text with `SpatialRef::from_wkt`, writes it with `to_projjson`, and compares
what the CRS is field by field: types, the IDs and names of CRSs, the names and
values of datums, ellipsoids and prime meridians, axis directions and units,
method names and IDs, and parameter values keyed by their ID (else their name),
in metres, degrees and unity within a relative 1e-9; a differing number records
the decade of its difference, and a value given with its unit on both sides is
compared with the unit's kind too. Usages, remarks, the names of axes and
conversions, the names of parameters (which key them only where they have no
ID), axis abbreviations, ensemble members and accuracy, and the IDs of objects
other than CRSs, methods and parameters are left out.

The fields that differ today are recorded, grouped by the set of differing
fields, in `projjson_corpus_diffs.tsv` (`projjson_corpus_diffs_fallback.tsv`
with `wbprojection-fallback`). The test fails on any change to them, better or
worse, so that a change to how a CRS is read lists every CRS it moves. After a
deliberate change, record it and review the diff of the recorded file:

```sh
PROJ_NETWORK=OFF python scripts/gen_projjson_corpus.py   # regenerate the corpus
TERRIO_RECORD=1 cargo test --release -p terrio-crs --test projjson_corpus
TERRIO_RECORD=1 cargo test --release -p terrio-crs --features wbprojection-fallback \
  --test projjson_corpus
```

The CRS model of #1058 step 2 (`src/model.rs`, read once from the WKT tree, used
only in tests until step 3) is checked against the same corpus by the unit tests
in `src/model/oracle_tests.rs`, which share the comparison
(`tests/support/projjson_compare.rs`). Each text is read into the model and
rendered as PROJJSON, without anything PROJ takes from its database. WKT 1
methods and parameters are named as EPSG names them by GDAL's table
(`projjson_gdal::method1`). CRS, datum and ellipsoid names stay as written. The
differences are recorded in `projjson_model_diffs.tsv`, one file for both
builds. A second test checks that the model reads every value at least as the
PROJJSON writer does. It leaves out names and identifiers, and what PROJ takes
from its database: a WKT 1 `GEOGCS`'s implicit axes and a substituted base
datum. It also leaves out conversions PROJ computes otherwise: from a PROJ4
extension, as another method, or under an ESRI method name GDAL's table lacks
(for step 5a). Record a deliberate change with:

```sh
TERRIO_RECORD=1 cargo test --release -p terrio-crs --lib model::
```

For #1058 step 6, `src/model/proj_string_tests.rs` checks the PROJ string terrio gives
WKT the corpus does not have (`model::wkt1_to_proj`, `model::wkt2_to_proj`): unusual WKT 1
and WKT 2 (refusals, grads and Paris, ESRI's compound CRS, geocentric CRSs, planetary and
polar axes, PROJ's own methods), malformed WKT, derived geographic CRSs (PROJ 9.9.0's own
rotated poles of the three conventions, `PROJ ob_tran`, netCDF CF and GRIB, in WKT 2:2019
and 2015, simplified or not) and bound CRSs (each kind of Helmert transformation, a grid's,
WGS 84 and other targets, GDAL's WKT 1 and derived source CRSs). Each text's PROJ string, or
its refusal, is recorded in `tests/data/wkt_proj_strings.tsv`, as terrio's tree readers gave
it when the model took their place (step 6d-4b, after the model's input had been compared
with theirs over the corpus and these texts since step 6a); re-record a deliberate change
with `TERRIO_RECORD=1`. The corpus's own texts are checked through the PROJJSON they give
(`projjson_corpus_diffs.tsv`). Malformed texts that PROJ 9.9.0 refuses or reads as the tree
readers did keep their reading (step 6d-1, backward compatibility). Where the model reads a
text as PROJ does and the tree readers did not, `where_the_model_reads_unusual_wkt1_otherwise`,
`where_the_model_reads_unusual_wkt2_otherwise` and `the_proj_string_is_read_as_proj_reads_it`
check PROJ 9.9.0's value. `the_model_refuses_wkt2_with_the_reader_s_message` checks each
refusal of a WKT 2 CRS's input, with the message the tree reader gave (step 6d-4a).

## PROJJSON parsing (#270)

`projjson_benchmark.json` retains `form-27700-projjson` from rust-proj-capability
revision `ddd9fac70ec370acd9651ebb8b46035207347ad5`, including its CRS-study
PROJ 9.9.0 / pyproj 3.8.0 no-grid oracle. The source is OGC:CRS84 at longitude
-1.5, latitude 52.5; the target is the complete British National Grid PROJJSON.
This reference is independent of the projections-suite nightly oracle.

`projjson_reference.json` freezes 18 cases / 40 points with GDAL 3.12.2 /
PROJ 9.8.1. Geographic/projected/ensemble and bound definitions are tested with
and without IDs, including US survey feet, north-first and west/south projected
axes, Paris prime meridian/grads and zero/three/seven-parameter Helmert cases.
Equivalent GDAL-exported WKT2 definitions and representable PROJ strings are
also compared with those coordinates. The tests isolate grid search paths for
the no-grid reference. Both oracle scripts copy the configured `proj.db` into
a temporary directory and exclude installed/cached grids with networking off. Component
allowances are 1 mm projected and 1e-8 degrees geographic; nonzero discrepancies
are reported as within tolerance rather than identical.

```sh
cargo test -p terrio-crs --test projjson
CARGO_TARGET_WASM32_WASIP1_RUNNER=wasmtime cargo test -p terrio-crs \
  --target wasm32-wasip1 --test projjson
cargo test -p terrio-cli --test mcp projjson
python -m pytest python/tests/test_projjson.py
node --test --test-name-pattern='PROJJSON CRS' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only projjson --strict
```

The live comparison sends full JSON definitions through the CLI and GDAL,
normalizing both to traditional GIS coordinate order. It also imports and validates
Terrio-exported WKT with GDAL, then compares its transformed coordinates with
the original JSON definitions. Rust regressions also
check file loading, malformed/unsupported definitions, wrong units/dimensions,
and that a root authority ID cannot overwrite a caller's false easting.
The live suite also repeats projected definitions with the geographic base's
optional `type` omitted. Rust, Python and Node regressions check code identification
from the definition with absent or false root IDs, while modified parameters
continue to control coordinates. Local validation uses GDAL 3.12.1.
`TERRIO_TEST_DATA="$PWD/../terrio-data" cargo test -p terrio-crs --test crs_grids projjson_identity`
adds the real NADCON `us_noaa_conus.tif` grid. Both an identified NAD27 UTM CRS and
a custom false easting agree with the WKT-only path and GDAL 3.12.1 within 1e-10
degrees. The test returns early without assertions unless the grid and legacy-grid directories are populated by
`scripts/fetch_test_data.sh`; no network access occurs during transformation.
The complete installed grid set is checked against WKT behavior. A child process isolates
`us_noaa_conus.tif` for the frozen GDAL coordinates, so additional NADCON5 grids cannot change
the operation behind that independent oracle.

PROJ-string export (`SpatialRef::to_proj4`) is compared with PROJ 9.9.1's strings of every 20th
EPSG, ESRI and IAU_2015 code, the codes behind each rule, custom definitions (bound CRSs among
them) and compound references, character for character, and reads back as the same conversion
(`cargo test -p terrio-crs --test proj_string_export`; regenerate with
`scripts/gen_proj_string_export.py`, pyproj 3.8.0; `--all PATH` and the ignored
`every_code_matches_proj` compare every code).

Projected CRSs given by WKT 1 and by PROJ's WKT 2 of them, with each order of an east-west and a
north-south `AXIS` (Transverse Mercator, south-orientated Transverse Mercator, Lambert Conformal
Conic, Krovak, Mercator and Polar Stereographic, 54 CRSs), place a point where PROJ 9.9.1 does with `always_xy`, as GDAL 3.10's
`gdaltransform` also does, within 1 mm. Both WKT versions write the `+axis` PROJ writes. Eighteen
geographic and geographic BOUNDCRS exports also match PROJ, including omission of their CS axes
and preservation of the bound datum shift (`cargo test -p
terrio-crs --test wkt1_axes`; regenerate with `scripts/gen_wkt1_axes.py`, pyproj 3.8.0).

WKT 1 projected CRSs with EPSG's parameter names (Albers, Equidistant Conic, Lambert 2SP, Hotine
variants A and B, polar stereographic variant B) and a `PROJCS` with two `UNIT` nodes place a point
where PROJ 9.9.1 does within 1 mm, or are refused where PROJ refuses (`--test wkt1_epsg_names`;
regenerate with `scripts/gen_wkt1_epsg_names.py`, pyproj 3.8.0).

WKT 2 `BOUNDCRS`s with a Helmert transformation, to WGS 84 and to ED50 and OSGB36 (with and
without their codes, three and seven parameters, position vector and coordinate frame, a
geographic and a projected source, over a source terrio identifies as EPSG:4277, over WKT 1
sources (GDAL's and Esri's, with and without a `TOWGS84` of their own, which the bound
transformation replaces), to a datum without transformations, each of the 25 Helmert methods
PROJ applies by its EPSG code alone, coordinate frame's full matrix with Saba to WGS 84's
rotations of hundreds of arc-seconds, Molodensky-Badekas about an evaluation point, and methods
by name alone), place points where PROJ 9.9.1 does, in WGS 84 and, both ways, in CRSs on the
target's datum (and without the shift in CRSs on the source's datum and in other CRSs of the
target's ellipsoid), within 1 mm. A time-dependent one's rates are left out, as PROJ leaves them
out; a time-specific Helmert transformation and a `BOUNDCRS` without its transformation are
refused, as PROJ refuses them (`cargo test -p terrio-crs --test wkt2_bound`; regenerate with
`scripts/gen_wkt2_bound.py`, pyproj 3.8.0).

WKTs whose root code is not the CRS their nodes describe (British National Grid declaring
EPSG:4277, a Lo19 declaring EPSG:1, a 2D NTF (Paris) in degrees declaring the compound EPSG:7400,
an unknown method declaring EPSG:27700) and ESRI's Monte Mario on a renamed datum are read and
identified by their content, placing points where PROJ 9.9.1 does within 1 mm, or refused where
PROJ refuses (`cargo test -p terrio-crs --test wkt_root_code`; regenerate with
`scripts/gen_wkt_root_code.py`, pyproj 3.8.0). WKT 2 Robinson, Sinusoidal, Mollweide, Eckert IV and
Natural Earth with an unused latitude of natural origin, on WGS 84 and a sphere, match PROJ's PROJ
string and point within 1 mm (`--test wkt2_world_latitude`; `scripts/gen_wkt2_world_latitude.py`).
South-orientated Transverse Mercator with a false easting and northing, which PROJ refuses, is
checked against EPSG method 9808 from its placement without them, in WKT 1, WKT 2, its strict WKT 1
and GeoKeys (`--test south_orientated_offsets`).

WKT read in full as PROJ 9.9.1 reads it (#1058 step 1b), each against values from pyproj 3.8.0
with `PROJ_NETWORK=OFF`:
- **Ellipsoids in another unit:** the 32 EPSG CRSs whose WKT 2 PROJ writes with an ellipsoid in
  another unit (EPSG:4157's Clarke 1858 in Clarke's feet), with and without their root `ID`, give
  PROJ's code, its semi-major axis in metres (`semi_major_axis`, `metres_per_unit`,
  `projection_params`, the PROJJSON written) and its point within 1 mm (`--test ellipsoid_units`;
  `scripts/gen_ellipsoid_units.py`).
- **Five more WKT 2 methods:** EPSG CRSs of Hyperbolic Cassini-Soldner (9833), Guam Projection
  (9831), Krovak Modified (1042, 1043), Lambert Conic Conformal (2SP Michigan) (1051) and Colombia
  Urban (1052), without their `ID`, and Krovak Modified with its evaluation point and
  coefficients, by their method's name and by its code alone, give PROJ's method and flag and its
  point within 1 mm; the PROJJSON of each one's PROJ string has PROJ's method and parameters
  (`--test wkt2_methods`; `scripts/gen_wkt2_methods.py`).
- **ESRI's `VERTCS`:** alone, in a `COMPD_CS` and in ESRI's compound CRS (`GEOGCS[...],VERTCS[...]`),
  with `Direction` -1, its declared code, PROJ's points from EPSG:9707, and the code PROJ identifies
  for every EPSG vertical CRS ESRI writes, in ESRI's WKT and GDAL's WKT 1 without `AUTHORITY`
  (`--test vertical_esri`; `scripts/gen_vertical_esri.py`; the names come from
  `scripts/gen_vertical_names.py`).
- **Bound CRS axes and the geographic CRS:** a `BOUNDCRS` has its source CRS's axes, and a WKT 1's
  geographic CRS is read from its `GEOGCS` node in `(`/`)` brackets too, not from a name's text
  (`--test horizontal_root`; `scripts/gen_horizontal_root.py`).
- **Keyword order:** of two datum, ellipsoid or base CRS nodes, the first in the WKT's order
  counts, whatever its keyword; British National Grid on such base CRSs places points as PROJ does
  within 1 mm (`--test keyword_order`; `scripts/gen_keyword_order.py`).

WKT that PROJ 9.9.1 reads, 26 CRSs (20 of which terrio refused), is read and places a point where
PROJ does, within 1 mm (1e-9 degrees for geographic CRSs), with PROJ's PROJ string (values within a
relative 1e-12) and PROJ's EPSG code where PROJ identifies one: ESRI's `Mercator_Variant_A` (EPSG
Guidance Note 7-2's Makassar / NEIEZ example, in metres and US survey feet, without a scale factor,
and with a latitude of origin and a standard parallel PROJ leaves out), EPSG's `Mercator (variant
A)` with a latitude of origin of 0, and geographic and projected WKT 1 and a WKT 2 with a node of an
unknown keyword (`rustgis:unapplied` as RustGIS marks the WKT 1 it converts a WKT 2 `BOUNDCRS` to,
on a datum and at the root, a hyphen, a dot, a leading digit, other letters, quoted runs, an empty
keyword, a vertical tab before it, text after a NUL, which was already ignored, and values whose
quote runs over a comma or a sibling node). EPSG:32631's PROJJSON with a `\u0000` in a parameter's
name is EPSG:32631 and places a point as PROJ does, within 1 mm. A bound CRS's PROJJSON with a NUL
in its name keeps its `+towgs84` (PROJ's PROJ string, a point in WGS 84 within 1e-8 degrees, its
GeoTIFF keys), and a stored WKT 1 with `TOWGS84` and a NUL in its name is written to PROJJSON as
PROJ's `BoundCRS`. GeoAsciiParamsTag ends at its first NUL, as GDAL 3.12.1 reads GeoTIFFs with such
citations (rasterio 1.5.0), and CRSs with a NUL in a name round-trip through GeoKeys (EPSG:32631,
UTM 32N with `+towgs84`) or, needing an ESRI PE citation (Mollweide), are refused, as GDAL 3.12.1
refuses to write them. Makassar / NEIEZ is EPSG:3002 and goes to WGS 84 as in PROJ, within 1e-8
degrees. A keyword with a space, a vertical tab, a NUL or an unclosed quote, and a value with an
unclosed quote, are refused, as PROJ refuses them, and EPSG's `Mercator (variant A)` with a latitude
of origin other than 0, which PROJ neither transforms nor writes as a PROJ string, is refused
(`cargo test -p terrio-crs --test wkt1_proj_reads`; regenerate with
`scripts/gen_wkt1_proj_reads.py`, pyproj 3.8.0).

WKTs that PROJ 9.9.1 does not resolve to their EPSG CRS place points where PROJ does: ESRI WKT 1,
renamed CRSs, renamed WKT 2 `GEODCRS`s with an ellipsoidal CS, ESRI compound CRSs, renamed WKT 2
CRSs on the WGS 84 and ETRS89 ensembles with their IDs, WKT 2 CRSs named by an alias (lon-first
Monte Mario (Rome); NAD83(2011) on a renamed datum, which terrio reads as no code), and custom
Transverse Mercator CRSs without code on NAD83, ED50, DHDN, OSGB36 and Monte Mario (Rome) given as
WKT 1 `GEOGCS` and WKT 2 `BASEGEOGCRS`, DHDN / 3-degree Gauss-Kruger zone 3 with another false
easting, and renamed ESRI WKTs with an ID of an authority PROJ does not know (`LOCAL`), which PROJ
places by the first CRS of the datum with transformations: for most WKTs the CRS of their code,
for ONGD14 its geocentric CRS. So do the WKTs it resolves (WKT 2 without IDs, WKT 2 with the
datum's ID). WKT 1 with the datum's `AUTHORITY` alone falls under one or the other, by its name.
The WKTs are variants of the 16 geographic CRSs whose ESRI or renamed WKT PROJ places through an
intermediate datum (Monte Mario (Rome), Tokyo 1892, DHDN, ...), of every 25th EPSG geographic 2D
CRS, and ESRI WKTs of eight projected CRSs (three with northing first). The points go to and from
WGS 84 and, for a sample, to ETRS89, NAD83 and ETRS89 / UTM zone 32N: 1,121 cases, all placed
within 1 mm of PROJ, 133 of them where PROJ places them otherwise than by the code, by 0.12 m to
about 390 m: through its search, through its ballpark into a CRS of a renamed datum (also under
the CRS's own name), or by its datum pivot (ESRI's ONGD14 to WGS 84 and its variants, ONGD14
renamed and with an ID of an unknown authority, by 1.2 m). None is pinned at the code's placement
any more. ATF (Paris) is left
out (its ESRI WKT is checked in `grads_and_prime_meridians`) (`cargo test -p terrio-crs --test wkt_unresolved`;
regenerate with `scripts/gen_wkt_unresolved.py`, pyproj 3.8.0; the names PROJ looks CRSs up by come
from `scripts/gen_crs_names.py`).

WKTs whose geographic CRS has no EPSG code of its own, with the datum known by its ID alone (WKT 2
`ID`, WKT 1 `AUTHORITY` on the `DATUM`, also under other CRS and datum names), by its name in a WKT
2 without IDs, or by ESRI's name (`D_Monte_Mario`, with and without the datum's or the CRS's code,
and under another `GEOGCS` name), of 20 EPSG CRSs on OSGB36, Monte Mario, ED50, DHDN, Amersfoort,
GGRS87, CH1903, Tokyo, HD72, AGD66 and NZGD49, and the two WKTs of opengeos/terrio#1012, place a
point in WGS 84 where PROJ 9.9.1 does without grids, by the transformation it uses, within 1 mm (178
cases). For OSGB36, DHDN and some CH1903 cases (37), PROJ's best transformation needs a grid (OSTN15,
BETA2007, CHENyx06), so with those grids installed PROJ may place these
points otherwise; the cases record it. Seven WKTs PROJ does not resolve to their code and places
through other datums or CRSs (the ESRI WKT 1 of EPSG:4806, 5132 and 7373, and of EPSG:4314, 31467,
4289 and 28992 renamed) are placed as PROJ places them, EPSG:7373's through its datum pivot, and
Amersfoort's by "Amersfoort to WGS 84 (4)" where its code goes through ETRS89-NLD [AGRS2010] (`cargo test -p
terrio-crs --test wkt_datum_shift`; regenerate with `scripts/gen_wkt_datum_shift.py`, pyproj 3.8.0).

Geocentric and geographic 3D CRSs beside a CRS without heights are placed as PROJ 9.9.1 places
them, without grids: every EPSG geocentric and geographic 3D CRS that is not deprecated, from
WGS 84 (2D) and (3D) at the centre of its area of use at 100 m and back into both (2,140 cases),
within 1 mm. Beside WGS 84 (2D), PROJ keeps the height through the datum shift (`push v_3` and
`pop v_3`) and runs only the transformations between geocentric CRSs on geocentric coordinates;
before opengeos/terrio#1012, item 8, 108 cases were off, by up to 48 m. Since item 70, a
geocentric CRS goes by the transformations PROJ lists for it, and each CRS by those PROJ lists in
each direction (GDA94 (geocentric), ONGD14 and LUREF were placed by other transformations, 2 mm to
1.7 m), and between 3D CRSs the height is kept across a leg PROJ keeps it across (PZ-90.11, 1 m)
(`cargo test -p terrio-crs --test geodetic_3d`; regenerate with
`scripts/gen_geodetic_3d.py`, PROJ 9.9.1).

Deprecated EPSG codes keep their own definition, as PROJ 9.9.1 gives it (`CRS.from_epsg`), not their
replacement's, which GDAL substitutes by default: every deprecated EPSG geographic, geocentric and
projected CRS with an area of use (509, of 524: 15 have none) places the centre of its area of use
from WGS 84 where PROJ does without grids, within 1 mm (1e-8 degrees for geographic longitudes and
latitudes), all 501 of them; PROJ cannot transform 8: terrio refuses the 6 PROJ cannot write as PROJ
strings (EPSG:3752's Mercator (variant A) with a latitude of origin among them) and transforms the
RRAF 1991 geocentric CRSs (EPSG:4384, 4972) by their datum's ballpark. NAD83(CSRS) 3D and
geocentric are placed as PROJ places them since opengeos/terrio#1012, item 8, and the RGNC 1991
geocentric CRSs, by the transformations PROJ lists for a geocentric CRS, since item 70. Their replacements are those PROJ lists
(`CRS.get_non_deprecated()`), and `SpatialRef::from_epsg_non_deprecated` gives a single replacement,
as GDAL does, also of a code terrio does not carry (EPSG:3752 gives 3994) (`cargo test -p terrio-crs
--test epsg_deprecated`; regenerate with `scripts/gen_epsg_deprecated.py`, pyproj 3.8.0). Where GDAL
3.12 would read a code as its single replacement, it is written to GeoKeys by the replacement's code
when that is the same CRS (definition, datum, transformations and area of use: EPSG:4329 as 4979),
else as WKT in a citation; read back, each places its point as the code does, but EPSG:6986, whose
WKT terrio reads about 0.3 m from PROJ (opengeos/terrio#1012, item 19). GeoKeys giving a deprecated
projected code are read as GDAL 3.12.2 reads them: alone, a single replacement's CRS (EPSG:4855 as
5105, 2036 as 2953, 3752 as 3994) in the keys' linear unit, another code its own; beside other keys,
its own (`geokeys_read_gdal`). The EPSG table itself is generated with
`OSR_USE_NON_DEPRECATED=NO` (`scripts/gen_epsg_table.py`), and so are the GDAL reference points of
`epsg_accuracy` (`scripts/gen_epsg_points.py`).

CRSs in grads, and prime meridians, place points where PROJ 9.9.1 does, both ways, within 1 mm and
1e-9 of a degree or grad: in WKT 1, NTF (Paris) (EPSG:4807) and its sixteen projected CRSs
(EPSG:27561-27594) as GDAL and ESRI write them, with their codes and without; geographic CRSs in
grads written by hand, with Paris, Ferro, Lisbon and Copenhagen meridians in grads, in degrees and
in sexagesimal degrees; ATF (Paris) (EPSG:27500); and Krovak East North (EPSG:5514) with its angles
in grads; in WKT 2, PROJ's WKT of EPSG:4807, 27572 and 27500, and geographic, geodetic, projected
and geocentric CRSs with prime meridians in their own unit, in their CRS's or base CRS's
(`ANGLEUNIT`, `UNIT` in grads, radians and gons) and in none; Paris near 2.33722917 in both; 116
WKTs (89 WKT 1, 27 WKT 2). EPSG:4807 and PROJ strings with `+pm=` within and just beyond 1e-10
radians of Paris and Greenwich, on both sides, and near Copenhagen transform with PROJ's prime
meridian, within 1e-12 degrees, and Paris is written as PROJ writes it in PROJ strings, WKT 1,
PROJJSON and GeoKeys. ESRI's WKT 1 of EPSG:4901 and 27500 is identified as its code and placed where
PROJ places the code. A WKT 2 prime meridian unit without its size is refused, as in PROJ
(`cargo test -p terrio-crs --test grads_and_prime_meridians`; regenerate with
`scripts/gen_grads_and_prime_meridians.py`, pyproj 3.8.0).

PROJ-string parameter values are refused where PROJ 9.9.1 refuses them: each method with each
common parameter unreadable (`abc`) or in radians (`0.5r`), scale factors PROJ may refuse, and
`+to_meter`, `+units`, `+vto_meter`, `+towgs84`, `+pm` and rotated-pole cases, 3,350 unique strings
in all, against whether PROJ accepts them (`cargo test -p terrio-crs --test proj_param_values`; regenerate with
`scripts/gen_proj_param_values.py`, pyproj 3.8.0). The strings that still differ are listed by
kind in the test, counted, and pinned as sorted rows in `proj_param_value_differences.tsv`.
This includes `h_0`, `t_epoch` and `dh`, plus a nonpositive `+k` fallback. Terrio retains its
strict rotated-pole `o_lat_p` validation where PROJ's CRS parser leaves the value unchecked.
The matrix does not verify `fouc_s`'s `n`, `rot_xy`, or the other `o_*` rotation parameters.
For scale factors with an `r` suffix, Terrio retains its numeric-alias/default policy, which
can differ from PROJ's numeric-prefix interpretation even when both accept the definition.
Literal PROJ `towgs84` lists require three or seven numeric elements. A refused WKT `PROJ4`
extension fails transformation setup rather than silently substituting the WKT nodes' conversion.
The acceptance generator intentionally does not overwrite the known-difference baseline.
When an intended behavior change changes that set, review the focused test's actual/expected
rows, edit only the approved rows in `proj_param_value_differences.tsv` (definition, tab,
PROJ's `OK`/`ERR` outcome), keep them sorted, and update the count in the test. Rerun the focused
test with default features and `--all-features`; unexpected changes require investigation.

PROJ-string ellipsoids are compared with PROJ 9.9.1 in 484 strings. Each of `laea`, `tmerc`,
`merc`, `ortho`, `geocent` and `longlat` (with a null `+towgs84`) is combined with `+R`,
`+ellps`, `+datum`, `+a`, `+b`, `+rf`, `+f`, `+es`, `+e` and the spherification flags, alone
and together. A few strings cover spherical orthographic (`+f=0`), `mill`, `cea`, the latitude of
`+R_lat_a` and `+R_lat_g` (unreadable, in radians, in DMS, beyond 90°) and `+datum=NAD27` beside
its own `+a` or `+rf`, which PROJ drops, and the datum shifts of `+datum=` names beside a
spherification flag. The test checks where PROJ places a point
(`Transformer.from_crs("EPSG:4326", CRS(s + " +type=crs"), always_xy=True)`, or from a
geographic CRS to EPSG:4326), within 1 mm. It also checks the axes of the ellipsoid the CRS
reports, and that terrio refuses the 37 strings PROJ refuses. 27 WKT 1 CRSs with such a `PROJ4`
extension are checked the same way (`Transformer.from_crs("EPSG:4326", CRS(wkt), always_xy=True)`;
PROJ computes on the extension as a pipeline step, and refuses to transform 5 of them). The WKT terrio
writes for every string reads back where PROJ places the string, and 9 normalized extensions it
writes are pinned with PROJ's coordinates of their WKT, which the generator checks against those of
the string
(`cargo test -p terrio-crs --test proj_ellipsoid_shape`; regenerate with
`scripts/gen_proj_ellipsoid_shape.py`, pyproj 3.8.0, no grids, `PROJ_NETWORK=OFF`).
The grids a height needs at a point (`Transformer::best_operation_grids_3d_at`) are checked without
any grid against those of the operation PROJ 9.9.1 uses with every grid present, for 508 points of
EPSG CRSs (21 differ, listed in the test: `cargo test -p terrio-crs --test grid_uses_3d`; regenerate
with `scripts/gen_grid_uses_3d.py`, `PROJ_NETWORK=ON`), and by registering the grids listed until
none is missing and comparing the heights with PROJ's (`--test grid_uses_3d_registered`).
The PROJ strings of the EPSG and ESRI registries (as `to_proj4` writes them, 9,873 CRSs) keep the
ellipsoid axes of their WKT, within 1e-6 m, under that reading. 22 CRSs whose string terrio reads
with other axes than its WKT's are pinned bit for bit to the axes terrio read before: Web Mercator
(`+a=6378137 +b=6378137 +nadgrids=@null +wktext`, a sphere to terrio, where PROJ reports WGS 84),
PROJ's `bess_nam`, `walbeck` and `clrk66`, and EPSG:3139 in links (`cargo test -p terrio-crs --test
proj_ellipsoid_registry`).

Strict WKT 1 export (`SpatialRef::to_wkt1_strict`) is compared with PROJ 9.9.1's `WKT1_GDAL`
(with GDAL's axes) of every 20th EPSG and ESRI code and every one PROJ refuses, character for
character, and of custom definitions and every 20th IAU_2015 CRS by whether PROJ has a WKT 1
without extension and by reading it back (`cargo test -p terrio-crs --test wkt1_strict_export`;
regenerate with `scripts/gen_wkt1_strict_export.py`, pyproj 3.8.0; `--all PATH` and the ignored
`every_code_matches_proj` compare every code). `--only wkt1-strict-export` has live PROJ (which
GDAL reads WKT with) read terrio's strict WKT 1 of every custom definition of that data, whose
points must transform as from the original within 1 mm or 1e-8 degrees
(`scripts/compare_wkt1_strict_with_proj.py`, needs pyproj).

The PROJ string GDAL exports (`SpatialRef::to_proj4_gdal`) is compared with GDAL 3.13.3 on PROJ
9.9.1 (`OSRExportToProj4`, `OSR_USE_NON_DEPRECATED=NO`, network off), character for character. The
fixture holds GDAL's string of 1,595 EPSG and ESRI codes (every fifth of the 6,596 GDAL adds a
`+towgs84` or geoid model to, every twentieth other one and those RustGIS named); all are compared
but the 5 ESRI codes terrio does not carry, which the test lists. A second fixture holds 13 of them
given as GDAL's WKT 1 and WKT 2, the WKT 1 without its root identifier or with a datum shift of its
own, ESRI's WKT and the PROJ string (76 cases); all are compared but 7 listed compound-CRS cases,
which must still give a string (`cargo test -p terrio-crs --test gdal_proj4_export`; regenerate the
table and both fixtures with `scripts/gen_gdal_towgs84.py`, GDAL 3.13.3 on PROJ 9.9.1 from
conda-forge and the `zstd` command).

The datum shift `terrio_crs::helmert_to_wgs84` gives is compared with PROJ 9.9.1's own pipelines
(pyproj 3.8.0's `TransformerGroup`, and `Transformer.from_crs` where the ballpark comes first,
network off, no grids) for the 725 EPSG geographic 2D CRSs other than WGS 84, deprecated ones too:
482 Helmert or zero shifts within 1e-12 times the larger of 1 and the parameter's magnitude, and
242 without one; MGI (Ferro) is the one known difference (`cargo test -p terrio-crs --test
helmert_to_wgs84`; regenerate with `scripts/gen_helmert_to_wgs84.py`, conda-forge `pyproj=3.8.0
proj=9.9.1`).

GeoTIFF GeoKeys (`SpatialRef::from_geokeys`, `SpatialRef::to_geokeys`) are compared with GDAL 3.12.1
(rasterio 1.5.0) on 376 CRSs (every 20th EPSG projected and geographic 2D code, rule codes, PROJ
strings of every method GeoTIFF names in other units and datums, ESRI codes, compound and geographic
3D CRSs): GDAL's GeoKeys must read as the CRS GDAL reads from them, and terrio's must hold GDAL's
model type, codes, method, linear unit and projection parameters and read back as the CRS (`cargo
test -p terrio-crs --test geokeys_gdal`; regenerate with `scripts/gen_geokeys_gdal.py`, rasterio
1.5.0, pyproj 3.8.0, numpy and tifffile). GeoKeys of user-defined projected CRSs as other
writers write them (ProjCenterEasting/NorthingGeoKey, a Hotine oblique Mercator without its
rectified grid angle, polar stereographic with a natural origin latitude and a standard parallel)
place a point where GDAL 3.12.2's reading of them does, within 1 mm (`--test geokeys_read_gdal`;
regenerate with `scripts/gen_geokeys_read_gdal.py`, GDAL 3.12.2 and pyproj).

Axis orders, conversion parameters and celestial bodies (`SpatialRef::axis_order`,
`projection_params`, `body`, `is_earth`) are compared with PROJ 9.9.1 on 866 CRSs:
- every 20th EPSG and ESRI code, and the codes behind each rule;
- custom PROJ strings and WKTs;
- compound references, every 20th IAU_2015 CRS and a CRS of every IAU_2015 body.

PROJ's values are the directions of `CRS.axis_info`, `proj_get_celestial_body_name`, and the
parameters of `CRS.to_proj4()` with the ellipsoid and prime meridian PROJ reports. The tolerances
are 1e-9° for angles (1e-8° for the prime meridian), 1 µm for lengths and 1e-12 for scale
factors and units. Run `cargo test -p terrio-crs --test crs_accessors`; regenerate with
`scripts/gen_crs_accessors.py` (pyproj 3.8.0). `--all PATH` and the ignored
`every_code_matches_proj` compare every code.

PROJJSON export (`SpatialRef::to_projjson`) has unit tests of each kind of CRS and refusal
(`cargo test -p terrio-crs --test projjson_export`); `--only projjson-export` compares it with
live PROJ's PROJJSON of 52 CRSs by meaning and has GDAL read those and every IAU_2015 CRS, whose
coordinates must match the originals' (`scripts/compare_projjson_export_with_gdal.py`); a case
with no point the original CRS transforms is reported as `not compared`, and a point only the
original transforms as `differs`.

Its keys are in PROJ's order without serde_json's `preserve_order` feature, which terrio-crs leaves
off (`cargo test -p terrio-crs --test projjson_key_order`). The key order of every kind of object
PROJ 9.9.1 writes for its registry CRSs is frozen in
`crates/terrio-crs/tests/data/projjson_key_order.txt`; regenerate it with
`scripts/gen_projjson_key_order.py` (pyproj 3.8.0, `PROJ_NETWORK=OFF`).

## IAU_2015 authority support (#271)

`iau-source.json` records the registry version, PROJ source revision and
attribution. `scripts/gen_iau_table.py` exports all 2,201 definitions from the
pinned PROJ 9.9.1 database, retaining their full WKT2 and celestial-body IDs.
`iau_benchmark.json` separately retains `pair-mars-iau` and its PROJ 9.9.0 oracle
from rust-proj-capability revision `ddd9fac70ec370acd9651ebb8b46035207347ad5`.

`iau_reference.json` contains 2,074 geographic/projected CRS pairs with two points
each, frozen against GDAL 3.12.2 / PROJ 9.8.1. It records forward and inverse
outputs separately, plus four cases for kilometres, US survey feet, offsets, a
Mars polar-radius sphere and a conformal sphere at a nonzero latitude. Projected
component errors are converted to metres before applying the 1 mm allowance;
inverse angular components allow 1e-8 degrees. Native Rust, Python and Node/WASM
exercise the full corpus, while CLI/MCP also verify the pinned Mars case and
cross-body refusal. The live `iau` conformance suite uses the public CLI.

The reference's own inverse is approximate for some definitions. Five inverse
samples are refused; the error text is retained in the fixture. Native refusal
or recovery of the original point within the angular allowance is permitted
only for these recorded reference refusals. The largest successful GDAL inverse
round-trip residual is 3.834276481 degrees for Eros `200043361`; tests compare
its actual inverse output with PROJ and do not claim exact original-point
recovery. Other boundary/domain differences retain the policies documented for
the individual projections.

```sh
cargo test -p terrio-crs --test iau
CARGO_TARGET_WASM32_WASIP1_RUNNER=wasmtime cargo test -p terrio-crs \
  --target wasm32-wasip1 --test iau
cargo test -p terrio-cli --test mcp iau
python -m pytest python/tests/test_iau.py
node --test --test-name-pattern='IAU_2015' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only iau --strict
```

The regression also checks every registry definition can initialize and reopen
its WKT, unknown codes/years, versioned authority forms, west-positive axes,
planetocentric latitude conversion and rejection of Earth datum operations on
planetary coordinates. The numerical fixes use PROJ's sixth-order meridian
series, inverse authalic-latitude refinement and inverse normalization order;
the copied formulas and tables are attributed in `NOTICE`.

The sixth-order meridian series also changes Earth calculations. A WGS 84
latitude sweep from -90 to 90 degrees in 0.001-degree increments, comparing
`Mlfn` before this change (d8411cd2) with the new series, measured a maximum
meridian-distance change of 4.920 micrometres and inverse-latitude change of
4.409e-11 degrees. Earth projections remain covered by the `proj_strings`
regressions registered in the conformance runner's CRS suite. These small
coordinate changes can affect integer raster rounding near half-integer
boundaries; the typed-storage warp regression compares every pixel exactly with
the previous Float64 buffer representation. Both runs retain the same logical output type,
resampling, nodata rules and chunk plan; only buffer storage changes. This keeps
multiple-source overlays and both memory budgets covered without coupling the
storage invariant to historical projection checksums. No pixel tolerance is
used in this differential storage test. An independent value guard,
`earth_meridian_and_inverse_values_match_proj` in `proj_strings.rs`, checks
nine frozen GDAL 3.12.2 / PROJ 9.8.1 points for UTM 10N, equidistant conic and
sinusoidal, covering both hemispheres and high latitudes. It uses reference
projected points for inverse checks, with allowances of 1 micrometre forward
and 1e-11 degrees inverse, and is registered separately in the CRS conformance suite.

## Perspective projection coverage (#272)

`perspective_benchmark.json` retains `seed-tpers` and `edge-tpers-back` from
rust-proj-capability revision `ddd9fac70ec370acd9651ebb8b46035207347ad5`, with
its original PROJ 9.9.0 oracle and complete parameters. The separate
`perspective_reference.json` is generated by `scripts/gen_perspective_reference.py`
with GDAL 3.12.2 / PROJ 9.8.1, without network access. It covers 20 near-sided and
tilted perspective configurations and 2,500 geographic samples. All aspects,
spherical/WGS84 figures, non-default centres, heights, tilt/azimuth, units,
false offsets and horizon-side/inverse-domain refusals are exercised.

Rust checks the full corpus, WKT2 imports, WKT1 reopening, the frozen benchmark
and invalid setup parameters. Python and Node/WASM check all defined coordinate
samples and representative domain failures. CLI/MCP check the benchmark and
backside refusal; the live `perspective` conformance suite compares PROJ-string
and WKT2 CLI inputs with GDAL over the full corpus. Projected errors allow 1 mm
in physical metres; inverse latitude and longitude weighted by cos(latitude)
allow 1e-8 degrees. No approximate inverse input recovery is claimed at poles.

```sh
cargo test -p terrio-crs --test perspective --test proj_strings
cargo test -p terrio-cli --test mcp tilted_perspective
python -m pytest python/tests/test_perspective.py
node --test --test-name-pattern='perspective projections' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only perspective --strict
```

## Interrupted Goode homolosine coverage (#272)

`igh_benchmark.json` retains `seed-igh` from rust-proj-capability revision
`ddd9fac70ec370acd9651ebb8b46035207347ad5`, with its PROJ 9.9.0 oracle.
`igh_reference.json` is generated by `scripts/gen_igh_reference.py` with pyproj
3.8.0 / PROJ 9.9.1, without network access: 8 configurations on a sphere and on
WGS 84 (central meridians 0, 147, -160 and 20; metres, kilometres and US survey
feet; false offsets) and 5,120 geographic samples, every 10 degrees of longitude
from the central meridian at 17 latitudes including the poles and each side of
the sinusoidal/Mollweide boundary, and each side of every interruption and of
the antimeridian. Each configuration has GDAL's WKT1, ESRI WKT1 and WKT2 as PROJ
writes them, and inverse points in each interruption, past the poles, on PROJ's
southern bound and past 180 degrees.

Rust checks the corpus in every encoding, the inverse refusals of the PROJ
strings, terrio's own WKT1, the fixture, and the refusal of the other Goode
homolosines; Python and Node/WASM check every sample and the inverse refusals;
CLI/MCP check the fixture and an interruption refusal. The live `igh`
conformance suite compares the PROJ string and the three WKT encodings with
GDAL, and the inverse refusals of the PROJ string. Inverse refusals are compared
on the PROJ strings only: a WKT's rounded unit (US survey feet) moves points on
an interruption's edge to either side of it.

```sh
cargo test -p terrio-crs --test igh --test proj_strings
cargo test -p terrio-cli --test mcp interrupted_goode
python -m pytest python/tests/test_igh.py
node --test --test-name-pattern='interrupted Goode' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only igh --strict
```

## General oblique transformation coverage (#272)

`ob_tran_benchmark.json` retains `seed-ob_tran-moll` from rust-proj-capability revision
`ddd9fac70ec370acd9651ebb8b46035207347ad5`, with its PROJ 9.9.0 oracle.
`ob_tran_reference.json` is generated by `scripts/gen_ob_tran_reference.py` with pyproj
3.8.0 / PROJ 9.9.1, without network access: 15 configurations on a sphere and on WGS 84 of
eight rotated projections (`moll`, `merc` with `lat_ts`, `eqc`, `sinu`, `ortho` with `lat_0`,
`robin`, `lcc` with two parallels, and `utm` on WGS 84 only, which PROJ refuses on a sphere),
with the pole given as `o_lat_p`/`o_lon_p`, as a centre and azimuth and as two equator points,
a transverse rotation, metres, kilometres and US survey feet, and false offsets. Each has 312
geographic samples, every 15 degrees from the central meridian at 13 latitudes including the
poles, with PROJ's forward refusals (`ortho`'s far side, `utm` far from its meridian), and
inverse points inside and beyond the rotated projection's domain. Each configuration has GDAL's
WKT1 and WKT2 as PROJ writes them. The generator checks that pyproj's CRS route is PROJ's
`ob_tran` operation itself, and that PROJ refuses the definitions the corpus lists as refused.

Mollweide inverses now accept and snap a rounding band around the antimeridian
(#357), including samples that the frozen PROJ oracle refuses. These are checked
against their original geographic coordinates, with longitude immaterial at a pole.
The live comparison verifies the edge analytically and reports these policy differences.

Rust checks the corpus in every encoding with its forward and inverse refusals, the fixture with
terrio's own WKT1, and the refused definitions; the rotated-pole tests check the other pole forms
for `longlat` against PROJ. Python and Node/WASM check every sample and PROJ's refusals; CLI/MCP
check the fixture and an inverse refusal. The live `ob_tran` conformance suite compares the PROJ
string and both WKT encodings with GDAL. Two inverse points of the spherical sinusoidal case are
refused by terrio where PROJ returns a point (see the CRS page); the Rust test and the
conformance suite check that terrio refuses them, and Python and Node/WASM leave them out.

```sh
cargo test -p terrio-crs --test ob_tran
cargo test -p terrio --test merged rotated_pole::
cargo test -p terrio-cli --test mcp oblique_mollweide
python -m pytest python/tests/test_ob_tran.py
node --test --test-name-pattern='general oblique' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only ob_tran --strict
```

## Quadrilateralized spherical cube coverage (#272)

`qsc_benchmark.json` retains `method-qsc` from rust-proj-capability revision
`ddd9fac70ec370acd9651ebb8b46035207347ad5`, with its PROJ 9.9.0 oracle.
`qsc_reference.json` is generated by `scripts/gen_qsc_reference.py` with pyproj 3.8.0 / PROJ
9.9.1, without network access: 16 configurations on a sphere and on WGS 84, the six cube face
centres, and two centres off them, in the front and back faces (PROJ picks the face and keeps
the central meridian), with metres, kilometres and US survey feet and false offsets. Each has 268
geographic samples, every 30 degrees from the central meridian at 17 latitudes including the
poles and each side of the cube corners' latitude, and each side of the face and area edges
(every 45 degrees from the central meridian), and inverse points on the face, on its areas'
edges and beyond it. PROJ refuses none of them. Each configuration has GDAL's WKT1, ESRI WKT1
and WKT2 as PROJ writes them. The generator checks that pyproj's CRS route is PROJ's `qsc`
operation itself.

Rust checks the corpus in every encoding and the fixture with terrio's own WKT1; Python and
Node/WASM check every sample and inverse point; CLI/MCP check the fixture forward and back. The
live `qsc` conformance suite compares the PROJ string and the three WKT encodings with GDAL. At
the antipode of the face centre (listed in the corpus as `antipodal_samples`) the inverse goes
through acos near 180 degrees, so the last bit of the northing (a WKT's rounded US survey foot,
or another platform's libm) moves it by about 1e-6 degrees: every check takes the inverse there
within 1e-5 degrees and checks it by its projection (1 mm).

```sh
cargo test -p terrio-crs --test qsc
cargo test -p terrio-cli --test mcp quadrilateralized
python -m pytest python/tests/test_qsc.py
node --test --test-name-pattern='quadrilateralized' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only qsc --strict
```

## HEALPix and rHEALPix coverage (#272)

`healpix_benchmark.json` retains `method-healpix` and `method-rhealpix` from rust-proj-capability
revision `ddd9fac70ec370acd9651ebb8b46035207347ad5`, with their PROJ 9.9.0 oracles.
`healpix_reference.json` is generated by `scripts/gen_healpix_reference.py` with pyproj 3.8.0 /
PROJ 9.9.1, without network access: 10 configurations (`healpix` with `rot_xy` 0, 30, -45 and
90; `rhealpix` with each polar square; central meridians; metres, kilometres and US survey feet;
false offsets) on a sphere and on WGS 84, and two on an ellipsoid of flattening 1/40, where PROJ
computes the authalic latitude in closed form and refines its inverse. Each has 300 geographic
samples, every 30 degrees from the central meridian at 17 latitudes including the poles and each
side of the polar caps' edge latitude, and each side of the caps' edges and middles; and 14
inverse points inside, on the edge of and outside the image. Each configuration has GDAL's WKT1,
ESRI WKT1 and WKT2 as PROJ writes them. The generator checks that pyproj's CRS route is PROJ's
operation itself.

Rust checks the corpus in every encoding and terrio's own WKT1, with PROJ's inverse refusals,
the fixtures, and the refusal of polar squares outside 0 to 3; Python and Node/WASM check every
sample and the inverse refusals; CLI/MCP check the fixtures. The live `healpix` conformance
suite compares the PROJ string and the three WKT encodings with GDAL; with a PROJ whose authalic
latitude differs from PROJ 9.8.1's (PROJ 9.4, for one), it leaves the ellipsoidal cases not
compared. On the samples on the edge of the image (listed in the corpus) an inverse may be
refused, by the platform's libm or by the US survey foot (see the CRS page), and an inverse that
is not refused must return the projected point. On Linux, 101 of the 1,386 edge samples are decided otherwise than PROJ, all in
the US survey foot PROJ strings.

```sh
cargo test -p terrio-crs --test healpix
cargo test -p terrio-cli --test mcp healpix
python -m pytest python/tests/test_healpix.py
node --test --test-name-pattern='HEALPix' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only healpix --strict
```

## ISEA coverage (#272)

`isea_reference.json` is generated by `scripts/gen_isea_reference.py` with pyproj 3.8.0 on
conda-forge's PROJ 9.9.1, without network access: 12 configurations, each on two figures (24 cases)
(the default; `+orient=pole`; `+lon_0=10`; `+orient=pole` with `+lon_0` and `+lat_0`; `+azi=30`;
`+resolution=5 +aperture=4`, which PROJ 9.9.1 ignores; `+lon_0=11.25`; `+orient_lat`, `+orient_lon`
and `+azi`; `+dual`; `+dual +net=a5 +lat_0=-30`; `+dual +net=crescent`; and `+dual +net=flower
+orient=pole`, whose `+orient` PROJ ignores) with metres, kilometres and US survey feet and false
offsets, on the authalic sphere of WGS 84 and on WGS 84. Each has 556 geographic samples, every 15
degrees of longitude at 19 latitudes including the poles and the latitudes of the face centres and
vertices, and 100 points spread over the sphere; and PROJ's inverse of each projected point, which
PROJ defines at every sample. Inverse points over and around the unfolded net (a grid of 377 per
configuration; 9,048 in all, 4,822 of them refused) are checked too. Each configuration has GDAL's
WKT1, ESRI WKT1 and WKT2 as PROJ writes them. The generator checks that pyproj's CRS route is PROJ's
operation itself, and which options PROJ refuses and reads.

Rust checks the corpus in every encoding and terrio's own WKT1, with PROJ's inverse refusals,
and the options PROJ refuses and reads; Python and Node/WASM check every sample and the
inverse refusals; CLI/MCP check a point forward and back on the sphere and on WGS 84. The live
`isea` conformance suite compares the PROJ string and the three WKT encodings with GDAL; with a
PROJ whose `isea` differs from PROJ 9.9.0's (PROJ 9.8 and earlier), it leaves every case not
compared.

```sh
cargo test -p terrio-crs --test isea
cargo test -p terrio-cli --test mcp isea
python -m pytest python/tests/test_isea.py
node --test --test-name-pattern='ISEA' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only isea --strict
```

## Vector geometry commands (#289)

`simplify`, `segmentize`, `convex-hull`, `concave-hull`, `swap-xy`, `set-geom-type`,
`combine` and `sort` have unit tests of GEOS/OGR behavior, with the simplifier, hulls
and STR packing implemented from JTS (see [provenance](jts-provenance.md)): ring endpoint
simplification, jump checks, OGR's segmentize direction and Z/M copies, `forceTo` dimensions,
Graham scan ring order, concave hull areas and Hilbert codes from GDAL's C code. There are CLI tests of the
streamed and whole-layer paths and refusals, and Python, Node/WASM and MCP tests. The
`vector-geom` conformance suite compares them on Tennessee and US counties, Las Vegas roads and
Natural Earth countries and places with `gdal vector` (GDAL 3.12.2) for simplify, segmentize,
swap-xy, set-geom-type and `ogr2ogr -simplify/-segmentize`, coordinate by coordinate; with
OGR's `ConvexHull` (canonical WKB), `ConcaveHull` (edge sets) and GEOS's `GEOSConcaveHullOfPolygons_r` (ctypes) for polygon hulls,
by edge sets; and, as GDAL 3.12 has no combine or sort, with Python references of GDAL 3.13's
algorithms (GEOS's own STR tree for `--method strtree`). It needs the `gdal` command and the
osgeo bindings and Shapely. Concave hulls must be valid, with relative symmetric-difference
area at most 1e-10 and scaled Hausdorff distance at most 1e-10 when edges differ.

```sh
cargo test -p terrio --lib -- ops::simplify ops::hull ops::vector_geom
cargo test -p terrio-cli --test processing
cargo test -p terrio-cli --test mcp vector_geometry
python -m pytest python/tests/test_vector_geom.py
node --test --test-name-pattern='vector geometry' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only vector-geom
```

## Packed unsigned TIFF output

`python scripts/conformance.py ../data --only packed-tiff --strict` checks GTiff
and COG writes and their Python/CLI copies against GDAL's TIFF decoder. The
reference is locally validated with GDAL 3.13.3. Twelve synthetic cases cover
1, 4, 7, 12, 24 and 31 bits, partial bytes, tile edges and generated COG overviews.
An available `esa_worldcover_colormap.tif` adds a real 7-bit palette COG crop,
checking exact base samples, masks, nodata, affine, CRS and the first 128 palette
entries. Native and GDAL readers also compare every stored overview's samples.
These are exact decoding/metadata checks, not compressed-byte or file-size claims.

Native tests check MSB order, padding at every row boundary, clipping at 31 bits,
and round trips at all widths 1–32 through stripes/tiles and pixel/band interleaving.
Python regressions check bit-width preservation, bilevel palette copies, explicit
width overrides and refusals. Node verifies the stored TIFF tags and values through
explicit exports and copies that inherit the source width.

Packed-TIFF copy regressions also check predictor aliases, compression enums and
NumPy dtype objects, nodata outside the stored bit domain, and shared readers with
wider overviews. Internal/external overview tests retain each image's photometric
tags and color table; the structure reader requests the base tags once and the
external tags once when needed (no pixel reads by that metadata helper). Bilevel
clipping is silent in GDAL 3.13.3, while wider streamed COG clipping warns on the
calling thread. The packed conformance comparison requires synthetic COG overviews
and verifies each overview's stored NBITS as well as its independently decoded values.
GTiff/COG translation-output regressions check that clipping warnings reach Python.
The native strip-writer test preserves parent diagnostics and relays worker warnings
on successful finish, failed sends and drop, while an incomplete new file is removed and a file
that was already there is kept with its `.aux.xml`.
Selected external-overview tag reads also preserve a missing-file error rather
than replacing it with a missing-image-directory diagnostic.
The four-bit bright-edge CUBIC control matches an independent GDAL 3.13.3 pyramid
exactly; Terrio reports encode-time clipping where the reference is quiet.
The native metadata regression also requires NBITS to share its band's existing
IMAGE_STRUCTURE domain with other items, preserving unrelated empty domains.
JPEG 2000 controls cover 15-bit whole copies and AUTO/explicit-base resampling,
with and without stored resolution levels. The registered `packed-tiff` suite includes
two JP2 AUTO controls and the overview-only source-mask case, alongside the earlier
14 comparisons (17 total). Its mask oracle is source validity, not GDAL's lossy COG
copy. Twelve additional nearest/cubic/Lanczos
controls at 128- and 384-square output exactly match GDAL 3.13.3 sample arrays.

Mask-pyramid regressions include sources whose base mask is absent but whose
overviews have masks. These cases compare the output with the source's validity:
GDAL 3.13.3's COG copier drops the overview-only masks. Missing physical masks
remain absent, so implicit nodata and alpha masks retain their flags and values;
no base-sized all-valid mask is allocated. Regressions cover both nodata and RGBA
sources. Other cases retain the GDAL-copy comparison. Run the mask controls with
`pytest python/tests/test_gtiff_packed_writer.py -k 'partial_and_overview_only_masks or overview_only_masks_keep_implicit_alpha'`.
They verify each overview's source validity while retaining the base's implicit
mask and flags.

Selected-overview COG copies are checked with internal and external three-level
UInt16 pyramids storing 9/9/12 bits. GDAL 3.13.3 independently checks the selected
pixels, the later level, the output width, rescaled affine/CRS and masks. A shared
Rust width-inheritance policy is exercised through native writes and the Python
copy adapter, including GTiff/COG default compression and ineffective uncompressed
predictors. Type promotion across incompatible native overview containers is not
part of these controls; native TIFF discovery filters those levels.

## Lazy GeoTIFF metadata and external overviews

The `lazy-geotiff` conformance suite runs the Rust regressions for sample bit
sizes, Float32 tag nodata, PAM overrides, band properties, RPC tags/sidecars,
file lists and external `.ovr` images. These are frozen GDAL reference checks;
they do not regenerate references with the GDAL installed at test time.
Metadata, selected pixel values and explicit masks use exact comparisons.
Float16 samples remain widened to Float32 in Terrio, with `sample_bits() == 16`;
GDAL 3.11 and later expose Float16 as a distinct data type.

GDAL 3.12.2 accepts external overview images of irregular aspect ratios,
equal dimensions and larger dimensions, when band count and sample type match.
The overview retains its own nodata and internal or `.ovr.msk` mask; a base
TIFF mask is not inherited by the external dataset. Its georeferencing is
scaled from the base raster. Internal overviews take precedence over `.ovr`.
External overview discovery applies to local files and adds one `.ovr` existence
probe per local open, and probes `.ovr.msk` only when `.ovr` exists. It does
not decode pixel chunks or probe remote paths. Under
`TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` (or `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`)
no `.ovr` is attached, and a reduced read takes the GeoTIFF's own pixels
(`an_ovr_is_not_read_under_empty_dir`). An external refresh over an extent still
reads the `.ovr` it refreshes, and no other sidecar (in `raster_manage`:
`external_overviews_are_refreshed_over_an_extent_under_empty_dir` and
`external_overviews_refreshed_under_empty_dir_read_no_other_sidecar`).

A GeoTIFF with a `.msk` sidecar mask takes the mask's overviews from its
`.msk.ovr` (GDAL 3.13.2): an `.ovr` level without an internal mask of its own
takes the `.msk.ovr` image of its size as its mask, else none (all valid), and
never reads an `.ovr.msk`. External overviews of such a GeoTIFF write that
`.msk.ovr` as GDAL builds it (`gdaladdo -ro`): after the data's levels, with the
same method, the mask band being its own mask; uncompressed levels cascade, each
from the previous one, and adding a level recomputes the levels the `.msk.ovr`
had. `tests/data/msk_overviews` holds a GDAL-built pyramid of two levels and
what GDAL reads of it (`scripts/make_msk_overviews_fixtures.py`); the tests read
it, build the same levels from its GeoTIFF and `.msk` and compare masks and data
exactly, and check that a cancelled rebuild keeps both sidecars. The
`raster-manage` suite compares `gdaladdo -ro` and `terrio overviews --external`
on a `.msk` raster, masks exactly. Known differences, outside the mask: GDAL
tags small sidecars `LAYOUT=COG`, and GDAL appends a new level after the
sidecar's, where terrio orders them largest first.

External average overviews follow GDAL 3.13.3's two passes (issue #1260). The
levels the `.ovr` does not have are built first: compressed and
pixel-interleaved, or with an alpha band, block by block, each from the previous level, whose pixels
GDAL weighs as masked (all valid in an `.ovr`) when the raster has an internal
or `.msk` mask; else band by band, which recomputes every level of the `.ovr`
with them (the levels it had keep their `RESAMPLING` item). Requested levels
the `.ovr` already had are then recomputed band by band: from full resolution,
or each from the previous one for averages of a raster without a mask or alpha
band. Rasters so wide that GDAL computes a band's levels block by block take
them in the order the `.ovr` lists them, each from the previous one only when
it is wider. `tests/data/ovr_rebuilds`
(`scripts/make_ovr_rebuild_fixtures.py`) holds the issue's 67 by 45 Byte
sources (no mask, internal mask, `.msk`) with seven GDAL builds, and the
digests of a 10,300 by 520 masked Float32 rebuild's data. At every level,
compared by size, `external_average_rebuilds_are_gdal_levels` matches the
builds' data and masks exactly and `wide_masked_ovr_rebuilds_take_the_sidecar_order`
the rebuild's data digests. A build that both adds levels
and requests existing ones reads the full-resolution image twice, as GDAL does.
Known differences: an RGBA raster's requested existing levels, where GDAL
cascades the alpha band on its own but not the colour bands, which terrio
computes with one schedule; and, as terrio orders an `.ovr`'s levels largest
first, a later build that recomputes them block by block in that order where
GDAL's own sidecar lists them as appended.

```sh
cargo test -p terrio --test external_overviews --test geotiff_nodata
cargo test -p terrio --test merged raster_manage::wide_masked_ovr_rebuilds_take_the_sidecar_order
python scripts/conformance.py ../terrio-data --only lazy-geotiff --strict
python scripts/make_msk_overviews_fixtures.py   # GDAL's Python bindings
python scripts/make_ovr_rebuild_fixtures.py     # GDAL's Python bindings, x86-64
```

### Reduced first-image masks

The `reduced-first-masks` conformance suite checks `NewSubfileType` mask association
for ordinary and reduced-resolution first TIFF images. Using a Landsat-derived
external overview pyramid, it compares pixels and masks before and after an
extent-limited external overview refresh with an equivalent ordinary-first-image
GDAL control. The refresh check changes base pixels inside the masked region and
verifies the reduced overview's updated values and mask. This checks decoding after
Terrio's refresh, not equivalence to GDAL's refresh algorithm. Internal reduced-first
TIFF overview creation and refresh remain outside this change: the existing writer
planner requires a full-resolution image. A reduced first image with a legacy mask
marked 4 is also covered.
A unique size-matching legacy mask remains usable for a reduced first image.
An unreduced first image still ignores a reduced mask and uses nodata/alpha validity.
GDAL 3.13.3 itself ignores first-image masks marked 5; Terrio deliberately
uses the image's own reduced-resolution flag rather than its position in the file,
following [TIFF 6.0 NewSubfileType](https://www.itu.int/itudoc/itu-t/com16/tiff-fx/docs/tiff6.pdf). Local validation uses
GDAL 3.13.3. The `lazy-geotiff` suite also checks own-mask detection and full-image
mask fallback when the smaller image has no mask.

The stored masked-external cubic 26×41 resampled-read case uses the separate
`expected_mask_control.json.gz` reference. Regenerate it with
`python scripts/make_resampled_reads_fixtures.py --mask-control` and GDAL 3.13.3.
The control changes only first-image/mask flags from 1/5 to 0/4, so GDAL weights the
stored mask. Its pixels match Terrio exactly; 488 samples differ from the historical
raw GDAL reference, which remains unchanged in `expected.json.gz`.

`LazyRaster::rpc`, `file_list` and `sample_bits` are Rust APIs. Python and
JavaScript exposure of these additional lazy-reader facts remains follow-up
work; the existing bindings retain their behavior.

### Chunk tables of lazy GeoTIFF reads (#348)

```sh
cargo test -p terrio --test tiff_chunk_tables
```

A lazy GeoTIFF keeps the tile or strip offsets and byte counts of each image
(full resolution or overview, `.ovr` levels included) after its first window
read, with the codec terrio decodes its chunks with, or the lack of one. The
tests drop every block of a sparse file but those of chunk data after a level's
first read: the next reads of the level (Deflate and LZW, pixel- and
band-interleaved, tiles and strips, classic and BigTIFF, sparse and edge chunks,
reordered and repeated bands, overviews, masks) must read nothing else and match
the source. Counting the bytes each thread allocates, a one-strip read of an
image of 65,536 strips must allocate less than a quarter of one copy of its
tables, as must a mask read (at full resolution, and sampled for an overview);
the first read of a level keeps one copy, shared with its codec; and returning
to a level after reading another must allocate at least its tables less than
its first read, for internal and `.ovr` overviews. Tables over the decoding
limits still fail every read. The table-reuse and allocation checks fail on the
code before the change. Additional tests switch between IFDs with different
codecs and strip geometry, and read windows, masks and overviews concurrently
through shared lazy handles, checking pixels, nodata, type and georeferencing.

Moving to another level still reads that image's directory and tables (the
`tiff` crate's `seek_to_image`), and the threads decoding the chunks of a
multi-chunk window of a local file or bytes in memory each open a decoder,
which reads the first image's tables (and the level's). Opening is unchanged.

## PAM band metadata (#1460)

Band descriptions, scales, offsets, units and metadata items (default and named
domains) in `.aux.xml` sidecars are read as GDAL 3.13.2 reads them, for GeoTIFF
and the formats read through PAM. `crates/terrio/tests/pam_band_metadata.rs`
holds frozen references measured with GDAL on the files the tests write: a
sidecar overrides a GeoTIFF's `GDAL_METADATA` item by item (keys compared
without case), and band by band for description, scale/offset and unit; a
`<Scale>` without `<Offset>` (or the reverse) sets the other to 1 or 0; items
come back sorted by upper-cased key. Writers that already emit a sidecar keep
these items, without a scale of 1 or an offset of 0, as GDAL writes them.

The `pam-metadata` conformance suite compares `terrio info --json` with
`gdalinfo -json` on GDAL-written sidecars (GeoTIFF, PNG, EHdr, JPEG), a
sidecar over a GeoTIFF's tag, a PNG copy terrio writes and the real files with
sidecars, exactly. It also compares the dataset items `terrio translate` copies
(#1521) with `gdal_translate`'s (GDAL 3.13.3), from VRT, ERDAS Imagine and
JPEG 2000 files holding them, to GeoTIFF and ERMapper (sidecar) outputs, with
no option and with each option that changes which items GDAL copies (`-ot` to
another type and to the source's, `-scale`, `-a_nodata`, `-srcwin`, `-projwin`,
`-outsize`, `-tr`, `-a_ullr`, `-a_srs`, `-ovr NONE`, `-b`), both outputs read by
GDAL, exactly; a JPEG 2000
source's `AREA_OR_POINT` is left out (`gdal_translate`'s GeoTIFF copy declares
`Area`, a known difference the suite reports in a case of its own). The rules
(`TIFFTAG_MINSAMPLEVALUE`/`TIFFTAG_MAXSAMPLEVALUE`, `NITF_BLOCKA_*`,
`NODATA_VALUES`, `CACHE_PATH`) are frozen in
`dataset_items_are_copied_as_gdal_translate_copies_them`, and
`dataset_items_agree_read_whole_by_window_and_by_strips` checks that whole,
window and strip-written outputs copy the same items.

The items, band descriptions and units that `terrio warp` and `terrio raster-clip` keep of
`usgs_dem.tif`, with items added, are compared exactly with those of `gdalwarp` and `gdal raster
clip` (GDAL 3.13.3): one source, `--nomd`, `--dstalpha`, two sources in both orders, a bounding box
and a polygon. The one difference allowed is the band unit of a bounding-box clip, which GDAL loses
(as `gdal_translate -srcwin` does) and terrio keeps. The sources have no dataset `STATISTICS_*` or
`TIFFTAG_*` items, which GDAL copies and terrio does not:

```sh
python scripts/conformance.py ../terrio-data --only pam-metadata --strict
```

## Floating-point window reads (#422)

```sh
cargo test -p terrio --lib float_read
cargo test -p terrio --test float_reads
cargo test -p terrio --features ndarray --test float_reads --test ndarray
python scripts/make_float_reads_fixtures.py                  # GDAL's Python bindings
python scripts/make_float_reads_fixtures.py --check-rasterio # rasterio
```

`LazyRaster::read_window_f32` and `read_window_f64`, their `RasterDataset` counterparts and
their `ndarray` arrays are library APIs, which `scripts/conformance.py` (a comparison of the
command line) does not reach: their GDAL references are frozen in `tests/data/float_reads`.
`scripts/make_float_reads_fixtures.py` writes the rasters with GDAL and, for 38 cases (a file,
bands, a window, an overview, unscaled or not), the values GDAL 3.13.2 reads with `ReadAsArray`
into `Float32` and `Float64` buffers, NaN where `GetMaskBand` is 0. The rasters hold Byte, Int8,
UInt16, Int16, UInt32, Int32, UInt64, Int64, Float32 and Float64 bands with nodata values at the
ends of their types' ranges, next to values that round alike, NaN, fractional (GDAL truncates
them to the type) and outside the type's range (masking nothing), Float32's -3.4e38, per-band
nodata values in a PAM `.aux.xml`, a virtual raster of UInt32, Float32 and Byte bands, internal
and `.msk` masks over nodata values, overviews with masks of their own, without (sampled from the
full-resolution mask) and with nodata values only, a band scale and offset, and a netCDF variable
packed with `scale_factor`, `add_offset` and `_FillValue`. Every value terrio reads, lazily and
from a dataset in memory, is compared bit for bit, NaN with NaN.

An overview without a mask of its own has the full-resolution mask sampled by nearest neighbour,
as `LazyRaster::read_mask` gives it and GDAL's decimated reads of the mask band (rasterio's
`out_shape`) give it; GDAL's overview band reports such an overview all valid. The reference is
the decimated read. A dataset read into memory keeps no mask, and a virtual raster of bands of
several types, read whole, holds them in one type, which their nodata values are then compared
in: the in-memory comparison leaves those cases out (25 of 38 compared).

Unscaled values are `value * scale + offset` computed in `Float64` and rounded to `Float32`;
the script checks them against `gdal_translate -unscale`, identical in `Float32`. In `Float64`,
GDAL 3.13.2 built by clang for arm64 (Homebrew) computes the expression with one fused
multiply-add, rounding once rather than twice: 9 of the 23 valid pixels of `scaled.tif` are one
ULP apart, each equal to `math.fma`. Rust does not fuse operations: terrio rounds twice on every
platform, as GDAL does where its compiler does not fuse them.

With `--check-rasterio`, the script compares the cases with rasterio's masked reads
(`read(masked=True, out_dtype=...)`, NaN-filled, overviews as decimated reads, unscaled with
`scales` and `offsets`): rasterio 1.4.3 (GDAL 3.10.3) read the 35 cases it can open identically;
its GDAL had no netCDF driver for the other 3.

## Resampled window reads (#429)

```sh
cargo test -p terrio --lib resampled_read
cargo test -p terrio --test merged resampled_reads::
cargo test -p terrio-cli --test translate_overviews
python scripts/make_resampled_reads_fixtures.py                  # GDAL's Python bindings
python scripts/make_resampled_reads_fixtures.py --check-rasterio # rasterio
python scripts/make_resampled_reads_fixtures.py --integer-windows # GDAL 3.13.2
python scripts/conformance.py ../terrio-data --only translate-overviews
```

The `integer-nodata-masks` conformance suite compares native Int64 and UInt64
GeoTIFF samples and masks with GDAL. It covers adjacent values beyond double
precision in full, cropped, overview, and nearest reads, plus nodata weights in
an Average read. The real-data case uses a window of `landsat7.tif` and a UInt64
derivative of its samples. Local reference validation uses GDAL 3.10.3 and 3.12.1.

The `exact-integer-nodata` conformance suite (`scripts/compare_exact_integer_nodata_with_gdal.py`)
checks exact 64-bit integer nodata round trips (`-9223372036854775806i64`,
`18446744073709551614u64`, and `±(2^53 + 1)` beside `f64`-colliding valid
neighbors) through `terrio convert` against GDAL 3.13.3 and independent raw
metadata inspection (TIFF `GDAL_NODATA` tag `42113` ASCII; Zarr v2 `.zarray` and
v3 `zarr.json` integer `fill_value`, plus GDAL `GetNoDataValueAsInt64` /
`GetNoDataValueAsUInt64`, `ReadAsArray()`, and `GetMaskBand().ReadAsArray()`):

- **GeoTIFF & COG:** All 5 signed/unsigned 64-bit cases compare against GDAL
  3.13 and raw TIFF tag inspection.
- **Zarr v2 & v3:** `Int64` cases and `UInt64 <= i64::MAX` (`2^53 + 1`) compare
  against GDAL 3.13 and raw JSON `fill_value`. GDAL 3.13's Zarr driver
  saturates `UInt64 > i64::MAX` (`18446744073709551614`) to `i64::MAX`
  (`9223372036854775807`) on write and read (due to signed 64-bit JSON integer
  handling), reporting all-valid masks; Terrio preserves the exact
  `18446744073709551614` `fill_value` and mask per the Zarr v2/v3 `uint64`
  specifications. Those 4 cases are reported as `not compared` against GDAL
  (while raw Terrio-written JSON `fill_value` is still checked as exact) and
  verified natively in Rust.
- **netCDF:** All 5 signed/unsigned 64-bit cases (`GTiff -> netCDF` and
  `netCDF -> GTiff`, 10 cases total) compare against GDAL 3.13 (`libgdal-netcdf`,
  verified locally with GDAL 3.13.4) when the GDAL `netCDF` driver is available;
  when absent, netCDF is reported as `not compared` and verified natively via
  `cargo test -p terrio --test exact_integer_nodata` and
  `cargo test -p terrio --lib drivers::netcdf`.

The Node.js regression `native 64-bit TIFF nodata masks preserve exact integer tags`
checks signed/unsigned BigInt pixels, native ASCII nodata tags, cropped masks and
combined reads through the WebAssembly bindings. Its four synthetic TIFF fixtures
were independently checked with GDAL 3.10.3.

`scripts/make_resampled_reads_fixtures.py` writes small GeoTIFFs with GDAL and, for 238 cases (a
file, bands, a window, an output size, a resampling, an overview selection), the pixels and mask
bands GDAL 3.13.2 reads, frozen in `tests/data/resampled_reads/expected.json.gz`. Pixels of several
bands are read through `GDALDatasetRasterIOEx`, a band alone through `GDALRasterIOEx`, and masks
through the bands' `GetMaskBand()`, called through `ctypes` with the floating-point window always
given, as rasterio calls them. GDAL's Python bindings omit the floating-point window for
whole-pixel windows, so nearest neighbour samples from the integer window rounded to the overview.
Selections other than `AUTO` are read as `gdal_translate -ovr` writes them. The rasters are Byte RGB with an internal
mask and mask overviews, and the same with overviews built before the mask; UInt16 of odd size,
Int16 and Float32 with nodata values (NaN included); Float32 with a `.ovr`; RGBA, and a UInt16
alpha band; a paletted band; a `.msk` sidecar; and two bands all valid. Every method is read at
whole and fractional windows, into smaller and larger outputs and outputs reduced on one axis,
and at the selection thresholds; 36 cases are also read from the rasters read into memory.

The separate integer-window nearest-neighbour cases use GDAL 3.13.2 band `RasterIO`
without a floating-point window. They compare exact pixels and masks, including off-origin
windows on odd-sized rasters with internal and external overviews, single-row and single-column
outputs, and explicitly selected levels. The issue #1219 cases also pin the default fractional
results using GDAL with its floating-point window set.

The fixtures pin GDAL's behaviour where it is not obvious:

- Full resolution is a candidate of `GDALBandGetBestOverviewLevel` (ratio 1), so a reduction
  within 0.1 of 1 reads it, and an overview reduced only on one axis (a single row) is never read.
- An overview without a mask of its own is all valid in resampling: its band's mask band is not
  the full-resolution mask. The mask band itself has the levels with masks of their own as
  overviews, else none, and is then resampled from full resolution.
- Cubic, cubic spline and Lanczos results are clamped to the band's `NBITS`: a GeoTIFF's internal
  mask (1 bit) reads as 0 and 1 with those kernels.
- An overview without a color table resamples its stored values. An overview with its own
  table uses that table for Average and RMS.
- GDAL 3.13 skips NaN values of a masked floating-point chunk (GDAL 3.12 sums them as NaN).
  Resampled reads and overviews follow the release `TERRIO_GDAL_COMPAT` selects (3.13 by default),
  and the test selects 3.13 explicitly.
  Mode fills a footprint without a valid pixel with 0 for a NaN nodata value (`GDALIsValueInRange`).

Values are compared bit for bit, but GDAL 3.13.2 built by clang for arm64 (Homebrew) contracts the
multiply-adds of its average and RMS kernels into fused ones, rounding a mean exactly between two
integers the other way: 13 average and RMS cases have up to 10 such values each, all within 1,
and one Float32 bilinear case a value one ULP away. The test allows those differences in at most
1% of a case's values. Rust does not fuse operations: terrio rounds as GDAL does where its compiler
does not fuse them (x86-64). With `--check-rasterio`, rasterio 1.4.3 (GDAL 3.10.3) agrees with the
`AUTO` cases but for the 8 Float32 NaN cases of 3.13's NaN skipping and one average.

The `translate-overviews` conformance suite (`scripts/compare_translate_overviews_with_gdal.py`)
compares `terrio translate` with `gdal_translate -outsize`, `-tr` and `-ovr` on levels holding
markers, real USGS terrain (Float32, nodata) and Landsat RGB (Byte, internal mask): pixels, types,
nodata and geotransforms, and the HTTP bytes of a real COG resized with `AUTO` and `NONE`.
Default-size source and georeferenced windows check that `AUTO-n` keeps the full-resolution
output size while explicit level numbers reduce it, including real terrain with nodata.
These default-size cases also compare equivalent CRSs and exact validity masks.
The OPERA water-class cases compare Average and RMS at integer and fractional windows,
with automatic overview selection and at full resolution. They require exact indices,
palette entries, masks, nodata, type, CRS and geotransform.
The `translate type` cases resample and change the data type in one step (`-r` with `-ot`), from
real terrain moved around its nodata value and a Landsat band, with every resampling method, from
an overview, at full resolution and upsampled. Their pixels are compared exactly: a valid pixel
that becomes nodata as it is rounded or clamped is only one value away from the right one.
The HTTP comparison records bytes and request counts for a 400 x 300 source window
with `NONE` and `AUTO-1`, checking the actual pixels at the unchanged output size.
`gdal_translate` reads its output in swaths of 128 rows (into a GeoTIFF of default layout), and in
blocks of 128 x 128 pixels when its bands are not the source's first ones in order, each a
`RasterIO` request of its own: at a swath's first row or a block's first column, an average, RMS
or mode output can come from the next source pixel (the request rounded to the level), where
terrio reads the output in one request, as rasterio does. The suite's outputs stay within one
swath and block for those methods.

### Resampled palette reads (#1387)

`python -m pytest python/tests/test_palette_resampled_reads.py` compares native Python
and `terrio.rio` window reads with GDAL 3.13. It covers the issue's Byte TIFF, a
UInt16 TIFF, PNG palette alpha, duplicate and unused entries, nodata, and TIFF
overviews with and without color tables. The translation comparisons also check
palette retention for GeoTIFF and PNG inputs. Palette Average and RMS count intersecting
pixels equally, skip entries with zero alpha and the nodata index, and search the
whole palette for the closest RGB color. The native unit test also checks duplicate
band requests, exact lowest-index ties and the implicit transparent fill.

### Resampled VRT source validity (#1386)

The native VRT regressions compare the issue's Float32 fixture with GDAL 3.13.2
for Average, RMS, Mode, Bilinear, Cubic, Cubic Spline and Lanczos. They check
fill values, band metadata, the output grid, nearest and 1:1 reads, and a
mosaic whose sources have different nodata values. The mosaic covers both
GDAL's source-overview path and its full-resolution compositing path. The
window tests count source reads and HTTP range bytes, including zero requests
to a disjoint source and a one-window read of the intersecting overview.

The `vrt` conformance suite compares the same seven kernels on real USGS
terrain with injected nodata regions and a GeoTIFF mask. It also checks
all-invalid cells, declared VRT nodata, and mosaics with and without overviews.
Each case compares pixel values, data type, nodata, mask, geotransform and CRS.
The suite reports exact pixel agreement separately from its `1e-5` absolute
tolerance on these cases.

## File management (#289)

`scripts/compare_vsi_with_gdal.py` (the `vsi` conformance suite) compares `terrio vsi` with
GDAL's `gdal vsi` (GDAL 3.13.3; the results are the same with 3.12.2 and 3.13.0): recursive long
listings (`-lR -f json`) of the test data directory (742 entries), its three Natural Earth and
NYC zip archives, a Zarr store and tar and tar.gz archives of it, with names, types and file
sizes identical and dates identical to the second; trees copied, extracted from a zip and
synchronized (with and without a trailing slash) by both tools, byte-identical; and, on a local
S3-compatible server, the same tree uploaded (directory markers included), listed, copied
server-side, downloaded, synchronized twice (no upload on the second run, as GDAL), deleted
recursively without touching the sibling `data2/` and `dirkeep` keys, and the whole bucket
refused. GDAL 3.13.3 review regressions also compare a query-bearing remote ZIP listing
and extracted real-file bytes, and recursive S3 deletion when an exact object and its
`prefix/` children coexist: only children are deleted, preserving the exact object and
neighboring prefixes. File moves remove the exact source object and preserve coexisting prefix children. Recursive deletion of a lone object fails without deleting it, matching GDAL 3.13.3. A missing local destination with a trailing slash fails without creating the directory. The local suite has 33 cases, including SOZip. Uploading the 7-file Natural Earth tree took terrio 10 requests and GDAL 20; the
recursive listing 3 requests each. With `--remote`, listings of public S3 (hrrrzarr), Google
Cloud Storage (CMIP6), Azure (Daymet, with a Planetary Computer SAS token), an HTML index page
(download.osgeo.org) and a remote zip archive compare identically; GDAL omits the directories
implied by object keys in recursive object store listings, which terrio lists as it does for
local directories. Listing Natural Earth's 4.9 MB remote `ne_10m_admin_0_countries.zip` takes
terrio 4 requests and about 32 KB.

A review regression fixture with an 8 MiB member served over local HTTP compares the previous
and updated VSI paths (body bytes counted by the client): copying a stored ZIP member uses
131 requests instead of 515, with the same 8,421,608 bytes received; listing the ZIP still uses
4 requests and 32,885 bytes. Recursive tar.gz extraction uses 3 requests instead of 273,
receiving 8,847,427 versus 8,847,361 bytes, including archive discovery. Both extracted members
have the source SHA-256. These are I/O counts, not timing benchmarks. ZIP directory parsing
uses a 64 KiB read buffer; compressed tar payload passes use a sequential response. A separate
HTTP regression withholds the response body and checks that metadata-only stat returns from
200 headers, preserving an unknown size when Content-Length is absent.

A three-member tar fixture (a small first member, an 8 MiB incompressible member, then a
small last member) checks targeted reads. Copying the first gzip member consumes 65,536
response-body bytes instead of 8,880,407, with two requests in both versions; metadata stops
at its header, and extraction makes a separate prefix pass. Copying the last plain-tar member
uses 4 requests and 98,304 bytes instead of 131 requests and 8,421,376 bytes, because prior
payloads are skipped with seeks. Both outputs match the source SHA-256. These client body-read
counts exclude any transport prefetch beyond the consumed stream and are not timing claims.

Request and I/O costs from #335, measured with the previous and updated CLI (`--stats`, a
connection-counting proxy, and `/proc` read counts) against nginx 1.29 (ranges honored) and
Python's `http.server` (ranges ignored): copying a typed 1 MB file uses 2 requests instead of 3
on both, with the same bytes; listings of `dir` and `dir/` still use 1. Extracting a 20-member
remote zip uses 3 requests and 4,465 bytes instead of 23 and 46,873, over 1 connection instead
of 23; a 5-file directory copy uses 1 connection instead of 6. Against a moto S3 server,
recursively deleting 200 objects uses 4 requests instead of 204, and a signed 6 MB upload reads
6.0 MB locally instead of 12.0 MB (a 20 MB upload still reads 40 MB). The mock S3 server of
`terrio-cli/tests/vsi.rs` checks 1,504 keys in 4 `DeleteObjects` requests and one `DELETE` (a key XML cannot carry), per-key failures,
the fallback to one `DELETE` per key, a 400 `MalformedXML` that fails without that fallback, and 36 upload requests over at most 3 connections; unit
regressions count requests and connections for plain HTTP stats and remote zip members, and
copies of `/vsimem/` archives and moves (none). `compare_vsi_with_gdal.py` reports the same 25
identical rows before and after.


```sh
python scripts/compare_vsi_with_gdal.py ../terrio-data --terrio target/release/terrio
# Add --remote to compare public cloud stores and HTTP sources.
python scripts/conformance.py ../terrio-data --only vsi
cargo test -p terrio --lib vsi::        # listings, copies, sync, refusals, links, archives
cargo test -p terrio-cli --test vsi     # S3 (local server): paging, uploads, ETag sync, bounded delete
pytest python/tests/test_vsi.py
node --test --test-name-pattern='vsi' js/tests/node.test.mjs
```


## Raster query I/O (#289)

A before/after local HTTP range-server probe uses the real 610,612-byte `cog.tif` fixture.
Ordinary lazy info opens use one request and 65,536 served body bytes in both builds.
Comparison of two distinct URLs for the same raster uses four requests and 1,221,224 bytes;
XYZ export with skip 3 uses two requests and 610,612 bytes. Reports and XYZ text agree in
the two builds. These are measurements for this fixture, not a claim for every raster.
Comparison-only out-of-line TIFF tags are now read by the comparison helper; ordinary lazy
opens do not fetch them. Comparison and XYZ strips reuse the shared block-aligned row sizing.

## Vector dataset commands (#289)

`concat`, `partition`, `set-field-type`, `make-point`, `create`, `export-schema`,
`rename-layer`, `edit` and `update` are checked against GDAL 3.13.3. The complete suite
requires GDAL 3.13 or newer and reports an explicit skip for older references. Renames use
OGRLayer::Rename, edits use `gdal vector edit`, and updates use GDAL's update API, with
GeoPackage validity and R-tree checks. The datasets include Las Vegas roads, countries,
counties, places and a GPS trace. GDAL's union layers merge later fields into the wrong
field when a source-layer field is added; that case compares with GDAL's output without
the source-layer field. The integer-subtype waiver applies only to values in field `i`;
feature counts, other values, field names, CRS and geometries remain strict gates.

```sh
cargo test -p terrio --lib -- vector_schema concat partition make_point
cargo test -p terrio-cli --test vector_dataset --test mcp
python scripts/conformance.py ../terrio-data --only vector-dataset --strict
python -m pytest python/tests/test_vector_dataset.py
node --test --test-name-pattern='vector dataset commands' js/tests/node.test.mjs
```

The vector-dataset comparison gives GDAL and Terrio the same installed PROJ grid
paths, disables grid downloads, and isolates per-user grid caches. This avoids
comparing results from different datum grids. Grid availability and network grid
reads are validated separately by the coordinate transformation suites. Unicode
rename fixtures are inventoried with SQLite and OGR's WKB parser: GDAL 3.13.3 can
raise `Cannot find table` during GPKG introspection for these names even in its own
outputs; table names, schema, attributes, CRS and geometries are still compared.

## Release rehearsal

The full release dry run is manual: select **Release dry run → Run workflow** in
GitHub Actions before tagging a release. It builds the complete cross-platform
wheel, CLI, installer and npm matrix without publishing. Pull requests retain the
normal CI checks, including Python, WASM, API documentation and package validation.



## Pixel-operation buffer checks

When changing typed output-buffer paths, measure peak RSS before and after with the same
multiband fixture, build profile and thread count. Compare every output pixel, type, nodata
value and georeferencing value as well as memory use. Record fixture details and observations
in the PR validation notes; they are not runtime or general memory guarantees. These operations
still materialize input and output, so eliminating intermediates does not make them streaming.

## Raster management (#289)

`scripts/compare_raster_manage_with_gdal.py` is registered as `raster-manage`.
With GDAL 3.13.3 it checks 21 cases: six creation types with two bands; nearest,
average and mode internal/external overview add/delete; metadata XML escaping;
nearest/bilinear/average updates of real DEM subsets; internal/external destination
masks; genuine fractional-cell average overlaps; and integer bounds/nodata
collisions. Values, masks, types, nodata, CRS, transforms and overview levels match
exactly in the final run. Complex overviews (#1222) add 28 cases that must match
exactly: 20 average and nearest cases, internal and external (`.ovr` interleaving and
compression compared), for `CInt16`, `CInt32`, `CFloat32` and `CFloat64` on two
pixel-interleaved bands of the DEM tiled to an odd 1531 by 1201 (levels 2, 4, 8 and
16, so non-integer ratios, cascaded averages and windows straddling GDAL's 512-row
chunks), and for the issue's 64 by 64 `CFloat32` fixture; plus eight real and complex
height-only cases that distinguish per-band and multiband cascade schedules. GDAL reports `LAYOUT=COG`
for small `.ovr` sidecars whose levels fit in a tile, of any band type, which terrio
does not write; the complex cases leave that item out. The script retains explicit numeric tolerances for future
non-exact fixtures and reports failures as differences.

A tiled 65,536 by 64 Float32 destination updated from a 128 by 16 source reports
78,608 KiB peak child RSS on this machine. The changed block window is 512 by 48;
its destination-row buffers still span the full width. This fixture is a measured
example, not a general memory bound. In-place edits require a whole-file copy.

```sh
python scripts/conformance.py ../terrio-data --only raster-manage --strict
pytest python/tests/test_raster_manage.py
cargo test -p terrio-cli --test raster_manage
```

### External EHdr overviews (#1221)

`cargo test -p terrio --test ehdr_overviews` checks native creation beside read-only
`.flt` and `.hdr` files, explicit overview windows, and monotonic progress with
byte-for-byte sidecar preservation on cancellation. The overview window also
succeeds with the full-resolution data file temporarily moved aside.

Run `cargo test -p terrio --test ehdr_overviews -- --ignored` with `gdaladdo`,
`gdalinfo` and `gdal_translate` to cross-read both builders' sidecars. The
`raster-manage` conformance suite includes this comparison. Odd-sized Float32 and
Int16 grids exercise nearest and average, uncompressed and DEFLATE sidecars, and
mixed-validity and all-nodata cells. Dimensions, type, nodata, validity and
integer samples must agree exactly. Float32 averages from independent builds
have a 4e-6 absolute tolerance. Reading the same sidecar through both readers
requires exact samples. The reference is GDAL 3.13.2.

## Raster blending (#289)

The `blend` conformance suite requires GDAL 3.13 or newer (older references are
explicitly skipped). It compares all ten operators with GDAL 3.13.3 on
Landsat-derived grayscale/RGB images, all 1–4 band combinations allowed by the
operator, controlled alpha and byte boundary samples, and opacity 0/37/100.
There are 420 cases, including OPERA-derived GeoTIFF/PNG palettes with transparent
nodata. Every pixel, type, nodata, CRS, geotransform and color interpretation is checked.
Source-over/HSV references use lazy GDALG per-band reads; generic references use
whole-dataset kernels. Gray-alpha source-over and unsafe mixed-band reference
inputs are expanded to RGBA and their output channels selected explicitly. These
normalizations avoid GDAL 3.13.3's documented bugs described in the CLI reference;
they do not waive numerical differences.

```sh
python scripts/conformance.py ../terrio-data --only blend --strict
cargo test -p terrio --lib ops::blend
cargo test -p terrio-cli --test focal blend
pytest python/tests/test_blend.py
node --test --test-name-pattern='raster blend' js/tests/node.test.mjs
```

A local HTTP range-server measurement of lazy `info` opened the 610,612-byte
`cog.tif` and the OPERA palette GeoTIFF with one GET and 65,536 response-body bytes
each after color-table retention. The table does not require pixel decoding; these
are observations for those two fixtures, not a bound for every palette TIFF.


## Footprint index creation (#289)

`compare_indexes_with_gdal.py` is registered as `indexes` and requires GDAL 3.13.
It checks real COG/USGS rasters, rotated DEM subsets, mixed source CRSs, typed metadata,
resolution filters, recursive discovery, multi-layer vector selection and GPKG/FGB/SHP
cross-reads. Schema, CRS and text/integer fields match exactly; real metadata fields
use 1e-12 relative/absolute tolerance. Vertex tolerance is 1e-8 index
CRS units, with common installed datum grids and network grid downloads disabled.
GTI band metadata, numeric grid-metadata values (independent of decimal spelling)
and shared-window pixel queries are exact. GDAL-authored GPKG cached
bounds round to 15 significant digits; GTI may consequently add one border row/column.
This default-grid difference is reported, limited to one pixel with affine coefficients
within 1e-12, and does not waive shared-window pixel equality. An explicit resolution/
bbox case requires identical dimensions. Supply these options for stable GTI extents.

```sh
python scripts/conformance.py ../terrio-data --only indexes --strict
cargo test -p terrio --lib ops::tile_index
cargo test -p terrio-cli --test tile_index --test mcp
pytest python/tests/test_tile_index.py
node --test --test-name-pattern='dataset indexes' js/tests/node.test.mjs
```

A local HTTP range-server probe of raster-index creation on `cog.tif` (610,612 bytes)
and `USGS_1_n40w106.tif` each used one GET and 65,536 served body bytes, matching
ordinary lazy info opens. Raster index construction never called the pixel source in
its panic-on-read unit fixture. These observations apply to lazy-capable readers;
formats whose reader lacks a metadata-only path may materialize the input.

## Palette validation

A local HTTP range test of Python masked-raster writes (512 × 512 RGB COG,
internal mask, uncompressed image blocks) transferred 853,046 bytes from one
source both for a pixel-only read and a mask-preserving write: two GET responses
versus three. Range caching covered the mask bytes in the pixel-read ranges.
The output mask and pixels were checked independently with GDAL 3.13.3.
This fixture is an I/O observation, not a general zero-overhead guarantee;
`test_remote_mask_write_io_and_tile_archive_refusal` measures response bytes and
source counts and confirms that the unsupported lazy tile-archive mask path
refuses the write without creating output.

Palette lookup uses a dense u16 cache at 5-bit precision (64 KiB). At 8 bits,
images up to 65,536 pixels use a pixel-bounded hash cache; larger images use a
32 MiB dense table. On the complete 2127 × 1564 Landsat RGB fixture, using a supplied
256-entry grayscale table and 8-bit diffusion, two local optimized CLI runs took
0.517/0.519 s with the previous capped hash cache and 0.284/0.289 s with the dense
cache. The output files were byte-identical. These timings are local observations,
not performance thresholds; the fixed-size cache avoids repeated linear palette
scans after 65,536 distinct query colors.

For full-precision palette mapping, images of up to 65,536 pixels use a sparse
cache bounded by their pixel count. Larger images retain the dense 32 MiB table;
5-bit mapping uses the 64 KiB table. This avoids the large fixed allocation on
small conversions without reintroducing capped-cache misses on large images.

Color-file reads enforce the 10 MiB accepted-text limit while streaming,
including sources without a size. A 64 MiB size-less HTTP response is cancelled
before completion; counters include the existing VSI metadata/index probes.
Local, in-memory and decompressed ZIP member regressions check exact-limit
success, oversized rejection and transport-error preservation. Malformed
text/XML channels outside 0–255 are rejected rather than wrapped.

## Area-matched COG overviews

GDAL has no area-matched overview method, so the registered `cog-area-matched` suite
(`scripts/compare_cog_area_matched_with_gdal.py`) uses GDAL as the reader and structural
reference. Each real raster with nodata (Float32 with NaN and with -inf, Float64, a paletted Byte
class raster) is written by `terrio convert -f COG --co OVERVIEW_RESAMPLING=AREA_MATCHED` (or
`AREA_MATCHED_MODE`) and by GDAL's COG driver with `average` (`mode`) and `nearest`. As GDAL reads
them, the overview sizes must equal GDAL's, the full-resolution band GDAL's, each level must keep
exactly `round(valid * w * h / (cols * rows))` valid cells, the band items `OVERVIEW_AREA_RATIOS`
and `OVERVIEW_BASE_VALID_PIXELS` must equal the values recomputed from the levels (ratios to
1e-12), GDAL's COG validator must report no error, and GDAL's COG driver must keep the items when
it converts the file again. Cases are reported within tolerance: the overview pixels differ from
those of every GDAL method by design. `python/tests/test_cog_area_matched.py` makes the same checks
through rasterio on a synthetic raster in the Python jobs.

## COG validation

The registered `cog-validate` suite compares GDAL 3.13.3's unified COG validator
with `validate-cog --profile gdal`, with full checks both enabled and disabled.
Real Landsat and USGS-derived COGs cover pixel/band/tile interleave, BigTIFF,
internal masks, external overviews and deliberate leader/trailer corruption.
Validity, exit status, finding counts, IFD offsets and first-block offsets must
agree exactly; diagnostic wording is not compared. Rust, Python and WASM
regressions exercise uploaded bytes and corrupt block boundaries. A counting
HTTP regression verifies automatic remote validation reads headers only while
explicit full checking detects a damaged trailer.

On the 1024×1024 random Float32 COG regression, automatic remote validation
transferred 65,536 bytes in one GET. Explicit full checking transferred
4,955,322 bytes in 76 GETs from the same source and detected the damaged final
trailer. These are observed transfer counts, not timing targets.

Local full validation also measures reads from the underlying file. On a
2048×2048 Float32 COG with 128-pixel tiles, the buffered path read 5,688,654
bytes; direct boundary reads read 7,897 bytes, with identical validation
results and one source-file open per call. The GDAL profile now uses direct
local reads for full checking. Python uploaded-byte validation borrows immutable
bytes instead of duplicating the full payload.

## GeoPackage repacking

`scripts/compare_gpkg_repack_with_gdal.py` is registered as `gpkg-repack`. GDAL 3.13.3
repacking (SQLite VACUUM) is compared on Natural Earth vector and USGS raster derivatives.
The suite checks all table records and SQL objects, rowids, text encoding, application/user
versions, auto-vacuum mode, page size, GDAL features/fields/CRS, and every raster pixel/mask.
R-tree and application triggers are exercised after repacking. Cases include WITHOUT ROWID,
expression/partial/collated indexes, 512/4096/65536-byte pages, both UTF-16 encodings, mixed
vector/raster files, and active/orphan-WAL and truncated-input refusal. An actual GDAL feature
update committed to an orphan WAL also exercises append refusal and post-checkpoint preservation.
Physical layouts/sizes may differ.

`interrupted_repack_restores_truncated_pages` stops before/during/after database writes,
checking exact recovery including truncated pages. Set `TERRIO_SQLITE_REFERENCE_PYTHON` to a
Python interpreter with the standard sqlite3 module to additionally recover these journals
with SQLite itself, for both rollback- and checkpointed-WAL file headers. Separate regressions
check renamed database refusal before journal creation, directory-sync failure before page
writes, planted journal links, and concurrent in-memory writes. The Python
`test_repack_refuses_database_locked_by_another_process` holds an exclusive SQLite
transaction in a separate process, verifies refusal without changing database bytes,
and retries successfully after release. It runs on the native macOS/Windows CI matrix
as well as Linux, exercising Windows byte-range locking when that matrix runs.

A local repack memory check used a Natural Earth GeoPackage derivative with 2,048 one-MiB
zero-filled BLOB rows and incremental auto-vacuum (2,155,819,008 bytes). Peak RSS measured
per child process with `wait4` fell from 8.27 to 6.04 GiB when all rows were live, and from
4.12 to 2.06 GiB after retaining every 128th BLOB row (19,722,240-byte compacted result).
Both before/after implementations passed SQLite integrity checks and streamed hashes of
every table value. These are single local observations, not a general memory bound; record
materialization still depends on the largest tree and row shape. The large generated files
are excluded from commits and CI.

## Multidimensional mosaic validation

The multidimensional mosaic HTTP regression serves two chunked numeric Zarr
stores and counts response bodies after coordinate planning. Reading the full
6 × 2 × 4 Int64 mosaic fetches 384 bytes in 12 chunk requests/files; reading one
time step and two X samples fetches 32 bytes in one chunk request/file. Values
are checked exactly. A separate damaged-chunk regression proves that metadata
and views outside that source extent do not read the damaged payload.

The multidimensional mosaic suite includes a Float32 0.1-degree coordinate grid
near 40 degrees with four missing rows, and CF bounds arrays with a shared,
unindexed size-two axis. Data values require zero tolerance. Float32 coordinate
preservation checks input samples exactly and permits reference-rounded generated gap
coordinate values; numeric differences and their maximum magnitude are reported.
Descending duplicate coordinates, coordinate memory limits before payload reads,
packing/unit mismatches and scalar Python input rejection have dedicated regressions.

Mosaic regressions reject mismatched CF validity bounds, missing-value markers,
unsigned interpretation and grid-mapping references. An off-grid singleton mixed
with a regular series is rejected by both GDAL 3.13.3 and Terrio, while axes
made entirely from singleton slices retain irregular-coordinate support. The
registered suite verifies this refusal without creating a Terrio destination.

Mosaic coordinate regressions preserve every supplied Float64 coordinate bit. The GDAL
comparison checks source coordinate samples exactly; generated gap coordinates match the
reference after rounding to the source type. GDAL's regenerated grid can differ from stored
Float32 samples by 3.05e-05 in the NOAA derivative; those coordinate-only differences are
reported within tolerance, while payload values still require exact equality.

Mosaic selection retains CF coordinate bounds and their indexing variables, rejecting
missing bounds targets. Nonzero per-row bounds are compared with GDAL's complete
output: GDAL 3.13.3 drops these dependencies for explicit array selection. Duplicate
and unsorted common axes are refused by both implementations. Nested selection checks
require the original `/science/wind` path and exclude a second eligible payload.
Equivalent integer/float metadata values are accepted without rounding large integers;
conflicting or missing `_CRS` attributes are rejected.

Mosaic dependency planning retains two-dimensional auxiliary coordinates, bounds and
scalar CRS definitions before accessing payloads. Bounds/auxiliary references must resolve
to consistent array paths across contributors; scalar CRS aliases are accepted only when
their metadata agrees. Extended grid-mapping coordinate tuples retain their declared order.
Tests cover conflicting CRS aliases, shadowed group names, missing dependencies and damaged
auxiliary payloads that remain unread until requested. Python/Node tests and netCDF/Zarr
round trips verify the dependency closure. The GDAL comparison checks actual bounds links,
source samples even where GDAL agrees, and exclusion of unselected two-dimensional arrays.

References retain local names when unambiguous and use absolute paths to prevent rebinding
by merged groups, following [CF group scoping](https://cfconventions.org/Data/cf-conventions/cf-conventions-1.8/cf-conventions.html#groups).
Terrio reopens these paths correctly. GDAL 3.13.3's `GetCoordinateVariables` does not resolve
absolute coordinate names; automatic discovery can omit such cross-group references,
although the arrays and reference attributes remain readable. Same-group auxiliary
coordinate discovery is checked independently through GDAL for both snapshot formats.

## Dataset identification (#289)

The `identify` conformance suite compares driver identification with GDAL 3.13.3
on real Landsat, USGS, OPERA, SRTM, netCDF/HDF5 and vector files, and raster encodings
derived from real imagery. The local run has 37 cases: 33 exact labels, three accepted
generic JP2/KML driver labels and one explicit non-comparison because the
reference build lacks Parquet. Companion-file encodings use `--deep`; renamed
GeoTIFFs and unknown inputs are also checked. Identification does not validate
payload values or metadata. Missing mandatory datasets fail the suite.

Core/API regressions check bounded prefixes, filename hints, compiled driver
availability, recursive scans stopping at Zarr directories, symlink loops, unknowns,
errors and MCP invocation. A local HTTP server serving a 64 MiB padded real GeoTIFF
checks one GET and 16,384 served bytes with ranges, and cancellation before the full
file is sent when ranges are ignored. Server buffering can send more than the
16 KiB retained by the identifier in the latter case.

```sh
python scripts/conformance.py ../terrio-data --only identify --strict
cargo test -p terrio --lib inspection::
cargo test -p terrio --lib bounded_prefixes_stop_even_when_ranges_are_ignored
cargo test -p terrio-cli --test inspection
pytest python/tests/test_inspection.py
node --test --test-name-pattern='identify inspects' js/tests/node.test.mjs
```


## Dataset file management (#289)

The `dataset-files` suite uses GDAL 3.13.3 and real Landsat/Natural Earth derivatives.
It compares encoded payload bytes, owned file inventories, every pixel or feature,
field types, nodata, masks, overviews, CRS, transforms and metadata after copies and
renames into a different folder, then checks deletion and unrelated siblings.
Coverage includes TIFF/PAM/overviews/masks, world-file-only TIFFs, RPCs, EHdr, ENVI
(including `.img` data), ERS, SAGA, Idrisi, HFA spill files, PNG/JPEG world files,
ASCII and Surfer grids, Zarr, Shapefile, MapInfo TAB/MIF, CSV, GeoPackage, GML,
MVT pyramids and VRT TIFF/netCDF references. GDAL reads MVT zoom-level directories;
the whole-pyramid reference copy uses `gdal vsi copy --recursive`.

The local run has 51 cases: 46 identical and five explicit metadata/reference
corrections. GDAL's generic copy loses the CSV CRS `.prj`, omits GML XSD schemas,
leaves the Idrisi reference-system name stale, and does not make the two VRT
reference cases independent of their originals. Terrio preserves source values
and metadata in those cases; they are reported within tolerance as behavior
differences rather than as identical. The derived WGS84 Idrisi fixture explicitly
sets zero WGS84 deltas because GDAL's writer can emit uninitialized tiny values.

A local HTTP server serves a padded 8 MiB real TIFF with overview, mask and PAM
sidecars. The suite measures successful/missing requests, bytes served and distinct
existing files, and bounds metadata overhead without assuming a content type.
The data, masks, overviews, georeferencing and metadata must remain exact.

GDAL source-resolution comparisons cover both integer `relativeToVRT` flags for sourced
bands and boolean flags for raw bands (relative by default when omitted), with distinct same-named assets in the working
and VRT directories. Native paths and encoded filename whitespace retain exact identity.

Core regressions cover source/hard-link aliases, batch preflight, stale sidecars,
file/directory collisions, nonregular inputs, symlink deletion, partial-stage
rollback, unavailable VRT references, raw VRT sources and CDATA/entity handling.
CLI/MCP, release-wheel Python and release WASM tests exercise the public surfaces.

VRT rename moves owned definitions but copies referenced assets, preserving other
users of those assets. The suite verifies native and read-only HTTP dependencies; HTTP references use
explicit external-reference permission. Core and binding regressions reject default
outside-tree references, symlink escapes, linked directory payloads and unrecognized
non-raw files. A permission-denied cleanup regression checks successful committed
copy/delete reports and structured recovery paths. Shared companion overwrite tests
include an absent target primary with a `.prj` still owned by another dataset.
VRT/GML definitions with no rebased references retain their original bytes.

Archive inventory probes serve the same padded 8 MiB TIFF from stored and deflated
ZIPs. The stored ZIP metadata probe transferred 360,684 bytes in 16 GETs, compared
with 8,716,760 bytes in 142 GETs before the bounded member reader. The deflated
probe transferred 120,211 bytes in 13 GETs. These are fixture-specific metadata
measurements; partial probes do not validate whole-member CRCs. The reader caches
at most 16 KiB of member content and streams/discards preceding bytes when a
compressed member needs a noncontiguous read. Complete copies retain archive
extractor integrity checks.

A separate local benchmark uses a generated 2,000-tile VRT from real 32×32 Landsat
subsets. Copying its 2,001 files took 155.04 seconds before path indexing and
2.62 seconds afterward, with all GDAL-read pixels and checksum 32088 unchanged.
Batch deletion of the 2,000 TIFFs took 13.66 versus 0.28 seconds and preserved an
unrelated file. These are local observations rather than general timing guarantees.

```sh
python scripts/conformance.py ../terrio-data --only dataset-files --strict
python -m pytest python/tests/test_dataset_files.py
```

## Parquet metadata aggregation

`scripts/compare_parquet_metadata_with_gdal.py` is registered as `parquet-metadata`.
With GDAL 3.13.3 and PyArrow, it compares Natural Earth partitions' row groups, column
paths/offsets/statistics, all Arrow values and GDAL properties/geometries. GeoParquet bounds
and encoded Arrow schema metadata are checked separately. GDAL's loss of CRS/type metadata
is reported as a reference correction rather than metadata-identical agreement. A local S3
server measures GET requests and downloaded bytes for a larger real-data derivative and
checks the uploaded metadata file by reading every value through Arrow.

The metadata command was [added in GDAL 3.13](https://gdal.org/en/stable/programs/gdal_driver_parquet_create_metadata_file.html).
The comparison suite explicitly skips its reference when that command is unavailable;
Rust and binding regressions remain independent of that reference command.

## Dataset content checking (#289)

The registered `dataset-check` suite compares with GDAL 3.13.3 on Landsat, USGS,
OPERA, SRTM, scientific wind arrays and vector datasets, plus derived real-data
fixtures. It has 30 cases: 29 matching read outcomes/I/O checks and one explicit Parquet
non-comparison because the reference build lacks that driver. It checks base-band
reads, damage in the last compressed tile, truncated GeoJSON, all requested
overviews/masks and every array in grouped scientific data. Auxiliary reads also
compare sample/mask counts with GDAL's Python API. The suite compares readability,
not pixel equality or checksums. Both readers accepting a malformed GeoPackage
geometry blob is recorded explicitly rather than claimed as corruption detection.

A local range-server probe of the real 610,612-byte `cog.tif` used two GETs and
610,612 served bytes for `info --stats`, and three GETs and 626,996 bytes for
`check`, with one raster worker. The extra GET and 16,384 bytes are the bounded
identification prefix before the ordinary lazy reader opens the source. These
are fixture-specific I/O counts, not a general request or memory guarantee.

A real wind-derived 2048×2048 Float32 Zarr array with four 1024×1024 storage
chunks checks HTTP payload requests. Before storage-chunk alignment, each chunk
was fetched 16 times (64 chunk GETs); the updated checker fetches each once
(four chunk GETs, 16,777,216 encoded payload bytes, excluding metadata).
Chunks that exceed the 8 MiB value budget can still be decoded repeatedly;
this bounds output buffers rather than codec working memory.

Core tests check late-window failures, bounded planning for million-column rasters,
repeated reads of oversized strips and preservation of every fallback reader error,
all-band/level/mask counts, scalar/empty scientific arrays and complete mixed
GeoPackage contents. CLI tests verify failure status and MCP discovery/invocation.
Python additionally checks an HDF5 user block beyond the identification prefix
(using GDAL and `h5repack`); uploaded and open scientific handles must read all arrays.
Focused Node tests read real COG, FlatGeobuf and scientific uploads when test data
is available.

```sh
python scripts/conformance.py ../terrio-data --only dataset-check --strict
cargo test -p terrio --lib check::
cargo test -p terrio-cli --test inspection
pytest python/tests/test_check.py
TERRIO_TEST_DATA=../terrio-data node --test --test-name-pattern='checkDataset' js/tests/node.test.mjs
```

## Seek-optimized ZIP archives (#289)

The `vsi` conformance suite includes SOZip create/list/optimize/validate cross-reads
against GDAL 3.13.3 using the real Natural Earth places files. A USGS DEM archived
with SOZip is served over local HTTP; a 256 x 256 window must match GDAL's source
window exactly, and the measured response bytes must be below one quarter of the
archive size. The local Terrio run compared with GDAL 3.13.3 transferred 3,028,167 bytes in 183 requests
from a 48,788,679-byte archive. This verifies lazy compressed-member access without
full extraction; these are I/O counts, not timing claims.

```sh
python scripts/conformance.py ../terrio-data --only vsi --strict
cargo test -p terrio --lib sozip
cargo test -p terrio-cli --test sozip
pytest python/tests/test_vsi.py
node --test --test-name-pattern='sozip' js/tests/node.test.mjs
```

Rust regressions cover exact and partial chunks, independent random reads, append
and overwrite behavior, ordinary ZIP interoperability, metadata properties, damaged
index offsets, index size arithmetic, and zero chunk sizes. Failed additions and
invalid optimization options must leave existing output bytes unchanged. The CLI
integration test exercises command parsing, exit statuses, JSON and MCP dispatch.

SOZip review regressions cover header-first index rejection with counted reads, small reads
from MiB chunks without full-chunk fetches, linear sequential reads, independent concurrent
reopens, forced ZIP64 descriptors on small members, archive comments, central extra-field
limits, DOS date bounds, directory local headers and credential-redacted diagnostics.
Validation uses streamed CRC checks and independent bounded decoders; it does not retain
whole uncompressed members or index offset tables.
Additional review regressions check recursive output exclusion, native/memory append
snapshot changes, actual-length Auto chunking, credential-free remote member names,
stored-member size/range checks, unexpected EOF and offset overflow. Append/optimize
share compression/index emission; validation and random readers reset reusable decoders.
Further regressions cover CP437 hidden-index names, Unix/remote literal backslashes
and directory KV properties retained during optimization. Empty native/memory output
placeholders are accepted as new archives and compared with GDAL using a real member.
Review regressions also cover non-leading ZIP64 index extra fields, the writer offset
budget, native advisory append locks, absent-output races in native/memory storage,
colon-containing path components and stale native reopens (including equal-length,
restored-mtime replacements). Native first opens retain their original handle; identity
checks add metadata checks without extra archive opens.


## GeoPackage stored tables

`gpkg-tables` in `scripts/conformance.py` (`scripts/compare_gpkg_tables.py`) compares
`terrio gpkg-tables --json` with SQLite on Natural Earth's `countries.gpkg` and the fixtures of
`crates/terrio/tests/data/gpkg_tables` and `sqlite_encodings` (UTF-8, UTF-16le and UTF-16be):
the tables of the schema, and for every rowid table the rowid, storage class and value of each
row, reals by their bits. The reference is Python's sqlite3 (`SELECT rowid, *`) and, for files
GDAL opens as GeoPackages, the same `typeof()` query run through GDAL 3.13.3's `ExecuteSQL`, its
reals printed with 17 significant digits. Every compared row is identical; the fixture's
`added_unread` table, a real default of a TEXT column added by `ALTER TABLE`, is refused by
design. No expected values are checked in: the Python tests compare the fixtures with sqlite3 at test
time, the Rust tests state what SQLite reads from the rows `generate.py` inserts, and both cover
the limits, the refusals, the write-ahead log and a file changed while it is read.

```sh
cargo test -p terrio --test merged gpkg_tables::
cargo test -p terrio-cli --test gpkg_tables
python scripts/conformance.py ../terrio-data --only gpkg-tables
pytest python/tests/test_gpkg_tables.py
node --test --test-name-pattern='GpkgTables' js/tests/node.test.mjs
```

## GeoPackage specification validation

`gpkg-validate` in `scripts/conformance.py` compares the public CLI with GDAL
3.13.3 on Natural Earth features and USGS raster-tile derivatives, using both
default and full checks. The reference must finish validation before its verdict
can be compared. Validity, completeness and every numeric requirement reported by
GDAL are checked, including under `python -O`; Terrio may report additional violations.
Cases where the GDAL CLI refuses to open the malformed input are marked not
compared; Terrio still checks the fixture's expected verdict. Diagnostic wording
is not compared. Internal comparisons additionally cover
SQLite constraints/indexes/encodings, view schemas/values, extension metadata,
geometry and tile payload corruption, and documented stricter specification
checks. Unsupported query forms produce incomplete reports.

```sh
cargo test -p terrio gpkg_validation --lib -- --include-ignored
cargo test -p terrio gpkg_validate --lib -- --include-ignored
python scripts/conformance.py ../terrio-data --only gpkg-validate
pytest python/tests/test_gpkg_validation.py
node --test --test-name-pattern='validateGpkg' js/tests/node.test.mjs
```

Public API tests exercise byte/path/memory equivalence, advisory/strict options,
ASCII/ICU case handling, incomplete SQL verdicts, filename checks and read-only
WAL/journal refusal. All native fixtures must be closed/checkpointed first.

Join evaluation scans each right-hand input once and retains its logical rows,
including geometry blobs; the leftmost source streams. The 2,000-row direct-table
and nested-view join regression checks result rows and actual full-image/root/page
walk counters. A 2 MiB unrelated BLOB must remain unvisited during query evaluation,
and a LIMIT 1 projection stops its single-table B-tree traversal early. This fixture
uses the Rust SQLite writer and runs in the default test suite without Python. A three-way Cartesian product also
must stop with an unsupported/incomplete result after the join's 1,000,000 work-unit
budget, counting cached right rows and candidate pairs across all levels. Multi-way
nested loops can otherwise grow as the product of input row counts. Regressions also
check that unevaluated view references and unsupported schema syntax cannot produce
a complete, valid verdict. Join work and the 128 MiB working-row budget are shared
across nested views and compound arms; regressions check both shared limits and
release of cached-byte reservations on failure.

GeoPackage review regressions additionally cover both required metadata/schema
extension targets, orphan registrations, Related Tables declaration targets and names,
uppercase metadata tables/columns, inline descending integer primary keys, native
file identity checks and non-UTF-8 CLI paths. Metadata/schema declarations follow
GeoPackage requirement 140/141 starting at version 1.2.1. Missing declared R-tree
objects and UNIQUE constraints are rejected even where GDAL misses them.

View-memory regressions cover ORDER BY, DISTINCT and compound sets inside a
right-hand view before its output reaches a join cache. An injected small budget
rejects each path and checks reservation release after failure. A large-payload
join also checks that cumulative candidate-copy accounting stops repeated BLOB
copies before exhausting the row-work allowance. Sorted LIMIT queries release
evicted rows while preserving top-k behavior.

Further payload regressions reject non-finite curve endpoints, partially NaN empty
points, short/open polygon rings, reversed/non-finite envelopes and coordinates
outside XY/Z/M envelope bounds. Tile dimensions are read from PNG/JPEG/WebP/TIFF
headers and compared with their matrix; tiny real PNG/TIFF replacements must fail.
Coverage ancillary rows are checked per registered coverage, with unit scale and
zero offset for float data. These checks are intentionally stricter than GDAL
where its validator only recognizes a signature or compares aggregate row counts.
`json_valid` uses iterative validation with SQLite's 1,000-container nesting limit;
real SQLite CHECK constraints are compared at depths 129, 1000 and 1001. A raw
NaN REAL record is normalized to SQLite NULL before view evaluation; min/max and
predicate behavior are compared with SQLite on a patched real GeoPackage. An
expensive LIKE predicate returns an incomplete verdict under the documented work
limit, while wildcard-only patterns use the direct matching path.

## JTS provenance replacement regressions

`docs/jts-provenance.md` maps the geometry replacements to pinned JTS 1.20.0
sources. `cargo test -p terrio --test merged jts_behavior::` replays the captured GEOS
simplification, convex/concave hull and STR ordering observations without native
reference libraries. `cargo test -p terrio --lib tiles::validity` checks recorded
integer-grid validity decisions. The existing `vector-geom` conformance suite
continues to compare the public CLI with GDAL/GEOS on real data.

`scripts/compare_jts_behavior.py` refreshes or checks the synthetic observations
against executable GEOS APIs and optionally JTS; see the provenance document for
commands and tolerances. MakeValid was excluded from the JTS replacement boundary; its later independent
replacement and dedicated checks are documented in
[the repair implementation record](make-valid-implementation.md).

The independent repair regressions run with
`cargo test -p terrio --lib tiles::repair`; encoder overflow/error propagation
checks run with `cargo test -p terrio --lib tiles::vector`. The 51-case observed
fixture is packaged once in `crates/terrio/tests/data/make-valid.json`; it is the
unchanged reviewed observation set from the independent handoff. No native GEOS
library is needed by these Rust tests. The normal fixture collector and tile
comparator are maintained; the one-off agent launcher and scaffold are archived.

`scripts/compare_make_valid_tiles.py` compares every feature geometry and presence
against GDAL across countries (Antarctica excluded), US counties and independently
authored invalid inputs. It requires a GDAL/Shapely environment and explicit
`--terrio`, `--data` (countries.geojson and UScounties.gpkg), and a fresh `--scratch`
directory. `--baseline-dir` can identify unchanged pre-existing synthetic clipping
differences by comparing the actual per-key geometries with frozen old outputs;
it does not waive every future difference for those keys. Reference-invalid
quantized geometries are compared structurally and reported as invalid. A separate
reported category permits only reassociation of an identical collinear ring: all
oriented integer rings and all non-collinear polygon groups must still match.
`scripts/reference/test_make_valid_tile_comparison.py` rejects broader changes.

## Vector clipping (#289)

`vector-clip` in `scripts/conformance.py` compares clipping of real Tennessee
county polygons, Las Vegas roads and Natural Earth populated places against
GDAL 3.13.3. Cases cover native bbox/WKT, unioned/filtered vector templates,
SQL template selection, raster bounds and transformed bbox/geometry inputs.
Schema, attributes grouped by source ID, CRS and declared type must match;
coverage is checked separately in each dimension so area cannot hide lost lines
or points. Polygon symmetric-difference area and line total-length differences
must be within 1e-9 relative, with coordinate-scaled Hausdorff distance <= 1e-9.
Points must match exactly. Multipart ordering and ring orientation are ignored.

The polygon engine uses an integer grid for topology. The clip operation restores
its result vertices from original floating vertices and robust edge intersections
to avoid amplifying grid rounding on shallow-angle cuts. A focused triangle
regression checks the cut area independently. Additional regressions cover hole
boundaries, tangencies, polygon-only contacts, mixed collections, Z/M interpolation,
CRS selection and CLI/MCP/output safety. Python and Node/WASM tests exercise bbox,
WKT/GeoJSON, templates, filters, uploaded raster bytes and invalid options.

A separately checked transformed-point boundary case compares the exact point
set against GDAL, including latitude 2 at the projected upper edge. The current
inverse Web Mercator implementation includes that point in both outputs; this
case has no missing-point tolerance exception.

Dense-template performance can be checked with
`scripts/bench_vector_clip.py ../terrio-data --kind roads` (or `--kind counties`).
The benchmark clips the real Las Vegas roads or Tennessee counties against a
10,001-vertex circular template, times only the CLI operations and verifies each
result against GDAL. Region and source point-in-polygon tests use indexed,
boundary-inclusive ray crossings. Untransformed regions are validated once per
clip call; a transformed region is validated again after reprojection.

One local optimized run with a 10,001-vertex template measured:

| Input | Features | Before | After |
|---|---:|---:|---:|
| Las Vegas roads | 78 | 1.56 s | 1.12 s |
| Tennessee counties | 95 | 1.73 s | 1.19 s |

Both outputs retain their GDAL comparison results. These timings are observations
from one local run; fixture preparation and comparison reads are excluded.

### Polygon coverage validation

`scripts/compare_coverage_with_gdal.py ../terrio-data --terrio target/release/terrio`
compares `terrio check-coverage` with GDAL 3.13.3's `gdal vector check-coverage`.
The `coverage` conformance suite registers the same comparisons. It checks all
95 Tennessee counties projected into EPSG:5070, and real-boundary splits,
duplicated polygons, consecutive repeated county vertices, overlapping county
parts, empty polygons and a ten-metre
gap with detection disabled, below threshold and above threshold. Duplicate Z, M
and ZM polygons verify that diagnostic edges are always XY. The 24 cases cover
each fixture
with and without `--include-valid`.

Invalid edge coordinates and multiplicity must match exactly. Line component
order and direction are ignored; no distance tolerance or approximate matching
is used. Empty schema, output feature IDs, CRS, geometry type and layer names are
also checked. As in GDAL, null/non-polygon inputs are rejected, source attributes
are omitted and output IDs are new. Empty polygon inputs remain valid.

Rust regressions cover matching edges, hole fillers, unmatched shared nodes,
duplicated and reversed rings, contained/overlapping polygons, narrow gaps,
XY diagnostics from Z/M inputs, null/non-polygon rejection and invalid distances. CLI tests
exercise gap/include-valid output and automatic MCP discovery. Python and WASM
checks exercise the shared validation API. Verifier regressions prove reordered
edges are accepted while moved/duplicated edges, changed IDs and changed schemas
are rejected. The prerequisite probe skips the suite when the GDAL command is
unavailable. The port's exact JTS sources and adaptations are recorded in
[jts-provenance.md](jts-provenance.md).

### Coverage simplification

`scripts/compare_coverage_simplify_with_gdal.py ../terrio-data --terrio target/release/terrio`
is registered as `coverage-simplify`. It compares projected Tennessee counties
at four tolerances, shared zigzags, small holes and polygon parts, empty polygons
Z/M/ZM polygons and active-layer copying of a ZM point layer. Consecutive repeated vertices are also compared at zero and high tolerance.
Cases run with exterior boundary
preservation both enabled and disabled. All retained edge coordinates and
multiplicity, per-feature geometry kinds, attributes, IDs, CRS, layer names and
declared layer types and GeoPackage Z/M flags must match exactly for these fixtures. Ring/component order and direction are
ignored. Inactive non-polygon geometry coordinates are checked by canonical ISO
WKB. GDAL independently validates every output polygon coverage.

The verifier has regressions for wrong declarations, changed feature geometry
kinds, moved vertices, changed attributes/IDs and moved inactive points. It also
checks that an unavailable reference command skips before dataset access.

Rust, CLI/MCP, Python and Node checks cover shared-edge consistency, boundary
preservation, triangle minima, preservation of holes/parts, empty inputs,
invalid inputs/tolerances and active-layer selection. Writer tests exercise
Unknown declarations in native and memory codecs, append/replacement semantics,
untouched data, format-option rejection and the in-place update path. The isolated
Linux measurement
`python scripts/measure_gpkg_declared_geometry.py --payload-mib 8` records
process read characters and file size, asserts reads stay below half the file,
and verifies the inode and untouched payload. This avoids unrelated reads from
parallel unit tests contaminating the measurement.

## Raster clipping

`raster-clip` in `scripts/conformance.py` compares `terrio raster-clip` with
`gdal raster clip` from GDAL 3.13.3 (`scripts/compare_raster_clip_with_gdal.py`) on
`usgs_dem.tif` with a Tennessee county moved onto it, and on synthetic UTM,
internal-mask and orthographic rasters. Cases cover bbox and `bbox_crs`; geometry
and `--like` with `--only-bbox` and as a mask, in the raster's CRS and another;
`--add-alpha`; outside extents refused and allowed; point, line and mixed
templates (GDAL ignores non-areal features); raster templates; and an
orthographic raster whose clip box is partly untransformable (32x53 at
(4750000, 3200000)). Size, geotransform, CRS, band count, data type, nodata, mask
flags, masks and every pixel are compared exactly; there is no tolerance. Cases
where both programs refuse are expected rejections. Known differences are
reported as not compared, with their differing pixels counted: an all-touched
polygon edge through pixel corners (1 of 357 pixels; GDAL's warp-cutline path
keeps 183, terrio 182); and the
dataset mask of a source clipped by a polygon, which terrio applies (as
`terrio warp` does) and GDAL 3.13.3 ignores: its warp drops a per-dataset mask
whenever a cutline is set, with or without all-touched, leaving the hidden
pixels' values and reading them as valid (25 of 357 pixels, all empty in terrio;
50 of 714 with `--add-alpha`). A bbox clip of a masked source keeps the window's
mask and is compared exactly. It also compares `terrio warp` with `gdalwarp` 3.13.3 on a sparse cross-CRS
cutline over `usgs_dem.tif`; its 1-row extent difference (`2160x2160` vs
`2160x2161`, from the curved Albers `EPSG:5070 -> EPSG:4269` densified edge in
`cutline_extent`) is reported as not compared. The reference run has 40 cases:
30 identical, 5 expected rejections, 5 not compared, 0 differ. The script needs
`osgeo` and `numpy`, not `shapely`.

## Separate-file raster tiles (#289)

`raster-tiles` in `scripts/conformance.py` compares XYZ/TMS folder output with
GDAL 3.13.3 on real Landsat RGB derivatives and USGS elevation. The 49 cases
include 48 exact comparisons of filenames, pixels, sample types, nodata/masks
and GeoTIFF grids/CRS, plus one explicitly reported policy difference.
Lower zooms built from the tiles below them (the default) match GDAL's generated
pyramid exactly with nearest resampling: 1,146,880 samples on a raster grid, and
351 tiles (77,004,800 samples) of a six-zoom WebMercatorQuad TMS pyramid. With
`--overview-source source`, the raster-grid pyramid's samples independently match
GDAL direct-source per-tile warps exactly. Interpolating kernels are not compared:
a separate bilinear probe of the WebMercatorQuad pyramid matched the maximum zoom
exactly, while about 3% of the zoom-12 pixels differed by 1 or 2 levels (up to 13 at zoom 8).
GDAL's `--no-alpha` output retains 15 zero-filled tiles even when all source
pixels are nodata and `--skip-blank` is requested. Terrio omits those tiles;
independent checks verify the source mask and both results. Valid zero-valued
GeoTIFF tiles must retain their zeros and remain present. Interpolating-kernel
agreement is not claimed by these nearest-neighbor checks.

Fixture preparation clears inherited nodata on the RGB source so explicit mask
and alpha behavior can be checked separately. The nodata derivative sets its own
nodata and hole. Interior Float32 nodata = -9999 and no-alpha PNG
nodata/alpha sources also match GDAL, including zero-filled invalid samples.
UInt32/Int32 alpha derivatives verify GDAL's 255-based alpha scale for wide
integer samples. A separate derivative sets nodata in only one RGB channel;
missing channels must become zero while the remaining valid channels keep the
pixel opaque. UInt16 RGB and Float32 DEM mask derivatives are cross-checked
against independent GDAL alpha warps, including stored masks, values/types and
georeferencing. GDAL 3.13.3 ignores a per-dataset mask when a source also has
nodata (and warns); Terrio combines those validity restrictions.

The counted remote check serves a real USGS-derived 2048 x 2048 COG without
stored overviews. One 128 x 128 tile transferred 196,608 bytes in three GETs
from a 10,780,400-byte file and matched GDAL exactly. A masked variant retained
its mask and values while also transferring 196,608 bytes in three GETs from a
10,790,324-byte COG. These counts cover HTTP response payloads, not HEAD requests, encoder memory or timing. This check
requires less than one quarter of the full file's bytes. Stored-overview policy
is not compared here: a separate probe found GDAL 3.13.3's raster tile command
reading a 512 x 512 stored overview for a native-resolution 2048 x 2048 raster
plan, whereas Terrio reads the native pixels.

`python -m unittest discover -s scripts/reference -p test_raster_tile_comparison.py`
checks that value-policy exceptions cannot hide missing tiles, shape/type/nodata
changes or dataset-mask differences. All tile structures and metadata are checked
before any value-only exception can be reported.

Rust regressions additionally check source-window/output budgets on a ten-billion
pixel procedural source, tile-sized source windows at every zoom of a pyramid
built from child tiles (and its agreement with direct-source averages), lossless
WebP tiles, parents rebuilt from existing tiles on resume, blank parents of blank
children, nodata/padded-edge alpha, grid arithmetic,
atomic publication, unfinished temporary files, non-overwriting resume and refusal
of preexisting symlinked output descendants. Additional regressions cover cubic
premultiplied RGBA, partial-channel nodata, typed masks with valid NaNs, mask
retention when alpha is removed, and an excluded maximum zoom retaining the lower
zoom's resampler. Python exercises loaded/lazy/path inputs and typed dataset masks;
JavaScript exercises incremental callbacks, partial-channel nodata and preservation
of the original callback exception. For `gdal_retile.py` grids and pyramids, see
the [retile section](cli.md#retile) of the CLI reference and the "Retile layouts"
row of the table above.

```sh
python scripts/conformance.py ../terrio-data --only raster-tiles --strict
cargo test -p terrio --lib ops::raster_tile
cargo test -p terrio-cli --test raster_tiles
pytest python/tests/test_raster_tiles.py
node --test --test-name-pattern='rasterTiles' js/tests/node.test.mjs
```

### Pipeline output memory

The pipeline masked-COG export path currently materializes the output pixels and
mask. A local Linux RSS measurement on 2026-10-31 used 4096×4096 Byte tiled TIFFs,
with identical pixels and an internal validity mask on one variant. Whole-image
COG export peaked at 86,484 KiB without a mask and 282,904 KiB with the mask;
these are single-run observations, not memory limits or general guarantees.
Both outputs passed full native COG validation and exact GDAL pixel/mask checks.
Input crop/window/overview reads remain lazy; this whole-output encoding limit
is distinct from the measured remote crop test.

Per-feature pipeline dissolve currently nodes each segment against overlapping
segment envelopes. High-degree hubs can therefore require quadratic work.
Single local optimized CLI runs on 1,000 and 2,000 unit spokes meeting at one
vertex took 0.279 and 1.358 seconds, including I/O. Both outputs retained all
spokes and total length; these measurements do not establish a latency bound.


### Coverage-cleaning runtime observation

Three warm local command runs with GDAL 3.13.3-derived inputs measured median
wall time, including reading and writing GeoPackages. The 95 Tennessee counties
were projected to EPSG:5070 (176,128-byte input); applying a 10-metre buffer to
each produced interacting overlaps (831,488-byte input). `clean-coverage` used
default snapping and no gap filling. The four strategies measured:

| Input | longest-border | max-area | min-area | min-index |
|---|---:|---:|---:|---:|
| 95 counties | 0.025 s | 0.025 s | 0.026 s | 0.025 s |
| 95 buffered counties | 0.380 s | 0.328 s | 0.331 s | 0.331 s |

These are observations from one local machine with warm files, not portable
performance thresholds or cold/remote I/O measurements. The conformance suite
also includes a 0.25-unit sliver next to a wider polygon with snapping distance
1: all four strategies are compared against GDAL, checking original-input face
classification after the sliver collapses.

## Projection edges, multi-layer streaming and TIFF reads (#357, #392, #432, #433)

The Mollweide/Wagner unit regressions check both signs of the antimeridian, rounding
inside and outside it, high auxiliary latitudes, and refusal beyond the eight-ulp
unit-radius band in projected elliptical coordinates. Rust, Python and
Node oblique-projection tests invert the original coordinates without retries. The
`ob_tran` conformance suite reports the deliberate difference from GDAL's strict domain.
Plain `moll`, `wag4` and `wag5` share this kernel policy; their edge acceptance is
covered by the direct unit regressions rather than the live oblique comparison.

`gpkg_layers_writer` exercises the public Rust writer with interleaved chunks, an empty
layer, 64-bit attributes, sequential IDs and invalid indices/schemas. Independent
GDAL 3.13.3 cross-reads of Natural Earth countries and populated places (176 and 7,342
features, streamed in seven-feature chunks) found exact attributes and geometry WKB,
equivalent geographic CRSs after ignoring axis declaration order, complete R-trees
and a successful SQLite integrity check. Native spatial-index packing and SQLite
page-directory construction also spill to disk: regressions check every R-tree shadow
row through four levels, stable ties across external merge runs, exact SQLite page
bytes at interior-node split boundaries, and propagation of spill read failures.
A two-layer export with fixed 1,000-feature chunks used 61.3, 73.4 and 62.6 MiB peak
RSS for 100,000, 1,000,000 and 10,000,000 total point features respectively in local
optimized runs. The 10-million-feature writer took 12.36 s and produced an
817,631,232-byte GeoPackage. A repeat using an on-disk temporary directory took
12.93 s with 23.9 MiB peak RSS, 7,904,978,355 logical bytes read and 8,069,801,456
logical bytes written (including the output), from Linux `/proc/self/io`. The
filesystem accounted for 8,072,683,520 bytes written and zero physical bytes read
because reads hit the cache. Temporary files use the configured temporary directory;
a RAM-backed temporary filesystem also consumes system memory outside process RSS.
GDAL confirmed both layers' counts and R-tree counts, and SQLite's
integrity check passed in each file. These observations complement the fixed sort-buffer
and page-buffer limits; they are not a portable RSS threshold. Small conversions
measured over 20 runs (after two warmups) took 25.78 → 26.35 ms for two points and
34.92 → 36.00 ms for 176 countries, before → after (medians). The existing `gpkg`
conformance suite cross-reads GeoPackage conversions and their R-tree spatial filters.

`raster_file_identity` replaces a TIFF with a different tile layout, then reads one
and several chunks through the old and new handles. It also unlinks an unread file.
Both uncompressed and DEFLATE sources keep their original samples.
`python/tests/test_raster_file_identity.py` compares this replacement scenario with
GDAL 3.13.3, with GDAL's block cache disabled; it is registered in the `windows`
conformance suite.
A local sampled XYZ export on the benchmark raster below opened its input 131 times
before the change and three times afterward, with byte-identical text output.

Mode regressions check counter reuse, first-to-lead ties, nodata, Byte mask semantics,
NaNs and parallel/serial equality on uneven grids. The `raster-manage` conformance
suite includes exact Byte/UInt16/Float32 mode comparisons on a 1023×1021 Landsat
subset at factors 2, 3 and 8, in addition to its existing DEM checks.

A local 40-logical-CPU Linux run of the 8192×8192 three-band Byte benchmark in #433
(pixel-interleaved, 512-pixel DEFLATE tiles, default overview factors) took 11.33 s
before the change and 1.07–1.10 s in three runs afterward (median 1.08 s, peak RSS
about 268 MiB). GDAL 3.13.3 took 2.94 s with one thread and 0.53 s with all cores.
Every band/overview pixel and mask matched GDAL exactly. These are local observations,
not timing thresholds or a claim that Terrio matches GDAL's all-core speed. Existing
Float64 overview arithmetic still limits exact handling of integers above 2^53.

## Two-point oblique Mercator coverage (#272)

`omerc_two_point_benchmark.json` retains `method-omerc-2pt` from
rust-proj-capability revision `ddd9fac70ec370acd9651ebb8b46035207347ad5`, with its
PROJ 9.9.0 oracle. `omerc_two_point_reference.json` is generated by
`scripts/gen_omerc_two_point_reference.py` with GDAL 3.12.2 / PROJ 9.8.1, without
network access: 12 lines on a sphere and on WGS 84 (both hemispheres, the points
swapped, across the antimeridian, near a meridian; metres, kilometres and US survey
feet; scale factors and false offsets) and 1,524 geographic samples, with GDAL's
WKT2, WKT1 and ESRI WKT1 of each, and six definitions PROJ refuses.

Rust checks the corpus in every encoding, terrio's own WKT1, the fixture and the
refusals; Python and Node/WASM check every sample and the refusals; CLI/MCP check
the fixture and a refusal. The live `omerc-two-point` conformance suite compares
the PROJ string and the three WKT encodings with GDAL, and the refusals. A forward
point fails at the two poles of the line. An additional Rust regression and six
live cases check those singularities, their finite neighbours, geographic poles,
ignored `lon_0`/`no_off` and `no_rot`, on spherical and WGS 84 figures.
A local GDAL 3.13.3 / PROJ 9.9.0 run matched all 24 live comparisons: 20 exact
and four within tolerance. Maximum projected component error was below 1.37e-8 m;
maximum inverse error was zero for the sampled coordinates. The frozen references
retain their original oracle versions.

```sh
cargo test -p terrio-crs --test omerc_two_point
cargo test -p terrio-cli --test mcp two_point_oblique_mercator
python -m pytest python/tests/test_omerc_two_point.py
node --test --test-name-pattern='two-point oblique Mercator' js/tests/node.test.mjs
python scripts/conformance.py ../terrio-data --only omerc-two-point --strict
```

### WFS services

GML axis-order regressions cover EPSG:6708 (N-E), EPSG:7792 (E-N) and EPSG:4326
with modern/legacy URNs, modern URLs, legacy dictionary URLs and short EPSG names.
Rust, Python and Node tests check reads and GML writes, including Z preservation.
The standalone CRS tests also cover compound/3D geographic CRSs and south-west/polar
axis controls. Run the local GDAL export/reprojection comparisons without contacting
public services:

```sh
cargo test -p terrio --lib drivers::vector::gml::tests
python -m pytest python/tests/test_gml_axis_order.py
node --test --test-name-pattern='GML projected' js/tests/node.test.mjs
python scripts/compare_wfs_with_gdal.py --terrio target/release/terrio
```

These generated controls compare GeoPackage, Shapefile and GML exports, plus
reprojection to EPSG:4326. They are also registered in the `wfs` conformance suite.
GDAL 3.12.1 cannot resolve legacy `epsg.xml#` dictionary URLs offline; these reference
reads are reported as not compared, while native unit/binding tests cover their XY behavior.

The GML open options (`SWAP_COORDINATES`, `INVERT_AXIS_ORDER_IF_LAT_LONG`, `GML_FIELDTYPES`,
`XSD`; issues #1510 and #1511) are checked on northing-first EPSG:2180 parcel fixtures with URN
and short `srsName` forms (`crates/terrio/tests/data/gml_options`). Rust tests cover files,
bytes, explicit schema paths and a loopback schema URL; the CLI test checks `--s-srs` with
`SWAP_COORDINATES` before `--t-srs`. The Python module compares 12 option sets with GDAL's GML
driver (locally GDAL 3.12.1): coordinates, CRS, field names, field types and the other values
are exact.
The text field `opis` is compared separately: GDAL drops an attribute's leading spaces and
terrio trims both ends of inferred text. That difference and GDAL keeping schema-declared types
under `GML_FIELDTYPES=ALWAYS_STRING` (where terrio reads every field as its source text) are
asserted by their own tests and reported as `differs` in the `wfs` conformance suite.

```sh
cargo test -p terrio --test merged gml_open_options::
cargo test -p terrio-cli --test gml_open_options
python -m pytest python/tests/test_gml_open_options.py
```

`cargo test -p terrio --test wfs_service --test remote_vector_response` exercises
HTTP request counts, WFS 1.0/1.1/2.0, empty schemas, axis order, paging, exceptions,
allowlists and allocation refusals. It also reproduces three server shapes from #1512:
MapServer binding `ms:` only in DescribeFeatureType, a GeoServer workspace whose prefix
is `wfs`, and geoportal2 advertising no paging and ignoring STARTINDEX, plus the
`WFS_PAGING_FALLBACK`, `WFS_VERSION` and `WFS_SRSNAME` options.
`cargo test -p terrio-cli --test mcp wfs_` checks that `--limit`, `--spat` and `--oo`
reach the GetFeature request. Linux also checks a sparse page under an
address-space limit in an isolated child process.

```sh
python scripts/compare_wfs_with_gdal.py --terrio target/release/terrio --remote
python scripts/conformance.py ../terrio-data --only wfs --remote --strict
```

The live comparison uses the public GeoServer, QGIS Server and MapServer endpoints
from #494/#495, and the Sopot MapServer and Glogow geoportal2 endpoints from #1512,
with GDAL 3.13.3 as the reference. It checks layer catalogs and all
features of the first layer: source IDs, field names, attribute values and CRS,
plus every linear geometry type and vertex within absolute 1e-8 CRS units. Linear
GML MultiSurface containers are compared as MultiPolygon; nonlinear curves remain
unsupported. terrio's GeoJSON output is reopened with `DATE_AS_STRING=YES` when the
reference has no temporal fields, so GDAL does not infer dates from schema strings.
Direct GML URLs have no companion XSD: integral values inferred as
integers instead of GDAL's schema-declared Real fields are reported explicitly as
a known schema difference. WFS service reads use DescribeFeatureType. Generated
numeric FIDs are excluded. Unreachable references are reported as **not compared**.
Without `--remote`, the suite records that no live comparison was performed.

The extensionless raster metadata regression compares the direct lazy reader with
`info` on uncached 1024×1024 GeoTIFF and COG URLs: each path opens one HTTP object
with one 16,384-byte range request. Repeating `info` uses the cache without another
request. The vector-content probe therefore reuses the raster reader's first
range. ArcGIS queries retain their original 6,000-byte identification prefix;
WFS GetFeature identification uses 16,384 bytes.

WFS identification without `--deep` also stays header-only: the regression serves
a capabilities document over 1 MiB and records one request consuming 16,384 bytes.
An explicit deep fallback may read the complete capabilities metadata when its
root cannot be recognized from that prefix.


### Cumulative viewshed

Build the optimized CLI and current Python bindings, and optionally the Node/WASM
package, then run:

```sh
python scripts/conformance.py ../terrio-data --only cumulative-viewshed --strict
```

The suite compares a real USGS DEM projected to 151 × 141 pixels with GDAL 3.13.3:
five cases through CLI, Python and, when built, Node/WASM (15 comparisons).
Observer spacings 10, 13, 17, 19, and 1000, observer/target heights and an explicit
curvature coefficient are exercised. Byte pixels, dimensions, types, nodata,
masks and CRS are exact; the geotransform allowance is 1e-8 pixels. The native
operation and GDAL both ignore curvature in cumulative mode: GDAL's temporary
rasters have no CRS from which to obtain the ellipsoid. Numeric nodata remains
an elevation, as in GDAL; this suite does not imply missing DEM pixels are safe.

Rust and binding regressions also cover a ridge with known visibility sums,
spacing zero, maximum-distance rejection and the normal/height modes. MCP executes
cumulative mode without observer coordinates. Execution is sequential, with
O(pixels) working memory and O(observers × pixels) work.

Cumulative normalization retains GDAL 3.13.3's binary64 arithmetic: a maximum
count of 7 maps to 255, while a maximum count of 25 maps to 254 because the
product rounds below 255 before flooring. Flat-raster regressions cover both.
Per-observer elevation/visibility buffers are reused and only the final dataset
is built. Work remains proportional to observers × pixels; for example, a
10,000 × 10,000 raster at spacing 10 needs a million observer sweeps. There is
no arbitrary work cutoff; crop or increase spacing for expensive workloads.

### Fractional and weighted zonal statistics

```sh
python scripts/conformance.py ../terrio-data --only fractional-zonal --strict
```

Requires current Python bindings, GDAL 3.13.3, exactextract 0.3.0, NumPy and Shapely;
Node/WASM is included when `js/pkg-node/terrio.js` is built. Six real-data cases
(USGS DEM and NLCD, each with coverage-only, positive weights and missing weights)
run through CLI, Python and optional Node/WASM. Zones include fractional edges,
holes, overlaps and multipolygons. GDAL and exactextract must first agree within
relative 2e-7 or absolute 1e-7; native results use the same allowance. Reference
coverage is Float32, while native overlay areas are binary64. Source geometry,
attributes, feature IDs, CRS, Real output types and null weighted statistics are
checked separately and exactly. These are numeric comparisons within tolerance,
not pixel-identical claims.

`frac_V` is compared with exactextract 0.3.0's `frac` alone (GDAL 3.13.3 has no such statistic),
on the NLCD cases, for the four most frequent classes of the clipped raster and one value it
lacks, within the allowance above.

Quantiles (`quantile_25`, `quantile_75`), `mode`, `minority`, `variety`, `variance` and `cv`
are compared with exactextract 0.3.0 on the same Float64 samples: quantiles, variance and cv
within the allowance above, and mode, minority and variety exactly, except where several values'
total coverages lie within the coverage tolerance of the winner's (relative 2e-7 or absolute
1e-7). There the choice depends on coverage rounding (terrio binary64, exactextract Float32: one
USGS DEM zone has 18 boundary cells at coverage 0.1, which the two compute 3e-8 apart), and terrio's
value must be one of the near-tied values; such cases are reported within tolerance. A local run
(2026-11-04) passed all 18 comparisons within tolerance, with one near-tied `minority` on each
USGS DEM case. The centre/all-touched suite (`zonal-bindings`) compares the same statistics
with GDAL masks + NumPy (`np.quantile(..., method="linear")`, mode/minority by pixel count with
ties to the larger/smaller value): 12 of 12 cases identical or within its tolerance, mode,
minority and variety exact.

Median uses exactextract on the same stored samples promoted to Float64, so its
integer/Float32 quantile cast does not truncate the fractional result. GDAL 3.13.3
advertises median but rejects it. Native empty zones keep null sums, while the
references return zero sums; dedicated native regressions retain that documented
policy. Weight rasters currently require identical grids and CRSs. Rasters are read
in strips; zones are computed once per grid as spans of covered pixels (fractional
coverages cropped per zone), shared across bands and rasters.

A local optimized run passed all 18 comparisons within the stated tolerance. Maximum
absolute errors were 0.00447 for coverage-only USGS statistics and 12.12 for sums
weighted by the raw elevation-derived weights (sums about 1.16e10); NLCD maxima
were 3.99e-5 and 0.00107, respectively.

The weighted median port is attributed in its SPDX header and both NOTICE files;
`reuse lint` checks the complete repository against REUSE 3.3.

The boundary fast path uses an R-tree of polygon edges and row scanline parity;
only boundary candidate cells require polygon overlay. It agrees with independent
per-cell overlays on interior, exterior, partial-cell and raster-surrounding shapes.
A local optimized 966 × 731 real NLCD run (706,146 pixels, count/mean/sum/stddev/median,
one fractional zone) took median 1.03 s before and 0.119 s afterward over three runs.
Peak RSS was 67.4–69.6 MiB before and 69.6–70.1 MiB afterward. Against exactextract
on the same samples promoted to Float64, the largest relative statistic error was
2.74e-10; maximum absolute sum error was 0.00761. These are local measurements,
not portable performance thresholds. Fractional masks retain binary64 coverage
(8 bytes/cell); existing binary membership masks remain Byte.

For a complete 966×731 NLCD window and count-only requests, three fresh-process
runs measured binary median 0.06796 s / peak RSS 44.2–44.7 MiB, and fractional
median 0.08048 s / peak RSS 49.6–50.6 MiB. Both counts matched the source's valid
pixel count. The masks themselves use 706,146 and 5,649,168 bytes respectively;
the process measurements include decoding and runtime overhead.

### OGC API Features

```sh
python scripts/conformance.py ../terrio-data --only oapif --remote --strict
```

The public-service suite compares CLI, Python and Node/WASM reads with GDAL
3.13.3 on pygeoapi Natural Earth lakes and PDOK BAG buildings. Five profiles
exercise three-feature paging with a four-feature limit, advertised schema,
spatial bounding boxes, preferred CRS fallback, projected storage CRS and
geographic authority axes. All source attributes/nulls, IDs carried as fields,
geometry types, vertices and equivalent CRS are checked. Coordinates allow
1e-8 source units; real attributes allow relative 1e-12 or absolute 1e-10.
Generated output FIDs are excluded because format conversion renumbers them.

Physical schema differences are explicit: the service returns a flattened
`verblijfsobject.href` array, preserved natively as JSON text and checked against
GDAL's StringList. The service schema's absent `verblijfsobject` field is retained
natively and checked to be null in every row. Native `documentdatum` follows the
advertised string type, compared with GDAL's inferred Date as ISO text. These are reported
as normalized agreement, not identical schemas. No source fields are dropped.
Unavailable public services are reported as not compared.

Native unit tests cover catalog paging, field union, local JSON references,
axis/bbox/datetime handling, resource limits and terminal paging errors. Native
HTTP tests measure seven requests including redirect/catalog/schema and three
item pages for a bounded range; metadata-only reads fetch no items or schemas.
Python and Node tests each observe four real localhost HTTP requests for
catalog/schema and two item pages. MCP checks bounded conversion and filtering
before a final feature limit.

A local pygeoapi lakes measurement fetched one metadata response (4,509 body
bytes) for layer listing, and four responses (32,622 body bytes) for the
four-feature read at page size three: metadata, schema and two item pages.
These are observed public-service response sizes, not fixed assertions.
All 15 CLI/Python/WASM comparisons passed: nine exact and six with the explicit
schema normalizations above; maximum observed coordinate error was zero.

### XLSX workbook interoperability

The `xlsx-workbook` conformance suite checks authored cells, formulas and caches,
styles, sheet views and print controls with openpyxl. It also edits an openpyxl
workbook and checks retained cells, charts, tables and conditional formatting,
including byte-for-byte preservation of chart, drawing, table and theme parts.
It does not evaluate formulas. Native unit tests also cover macro preservation
and malformed or oversized input.

Install openpyxl and build the CLI and workbook example in the same profile:

```sh
cargo build --release -p terrio-cli
cargo build --release -p terrio --example xlsx_workbook
python scripts/conformance.py ../terrio-data --only xlsx,xlsx-layout,xlsx-workbook --strict
```

The `xlsx` suite uses GDAL as the reference; `xlsx-layout` and `xlsx-workbook`
use openpyxl. Default CI runs `xlsx-workbook` with the debug example, while the
extended conformance job uses the release example.

## Vector layer selection

Rust regressions exercise native paths, spilled bytes, the codecs used by WASM,
and the optional GDAL backend. Python and Node regressions cover readers and
operations, including file bytes passed directly to JavaScript operations:

```sh
cargo test -p terrio --lib layer_selection
cargo test -p terrio --test merged layer_selection::
cargo test -p terrio --lib zip_layer_selection
cargo test -p terrio --lib named_layer
cargo test -p terrio --features gdal --test gdal_backend
pytest python/tests/test_layer_selection.py
node --test --test-name-pattern='single named layer' js/tests/node.test.mjs
```

### Deleted Shapefile records

The `shapefile-deleted` suite generates small OGR Shapefiles and marks DBF slots
deleted without repacking. It compares whole reads, streaming reads and live-feature pages against
OGR, retaining physical FIDs, exact scalar attributes/nulls and ISO WKB bytes.
Null geometry still counts as a live feature; both indexed and unindexed reads
are checked. Build the bridge in the same profile as the CLI:

```sh
cargo build --release -p terrio --example shapefile_rows
python scripts/conformance.py ../terrio-data --only shapefile-deleted --strict
```

The GDAL/OGR Python bindings (`osgeo`) are required; Terrio Python bindings and
downloaded data are not. The positional data-directory argument is required by the
conformance runner, but this suite generates its fixtures in a temporary directory.

### GeoPackage tile pyramids

The `gpkg-tiles` conformance suite has GDAL 3.13.3 write GeoPackage tile pyramids from a 700 x 600
crop of the real `landsat7.tif` in a temporary directory: PNG, JPEG and WebP tiles on the
raster's own grid (`TILING_SCHEME=CUSTOM`, partial right and bottom tiles, two overview levels),
WebP tiles on the `GoogleMapsCompatible` grid (an offset into the tile matrix, partial tiles with
alpha), lossless WebP tiles (GDAL's WEBP driver with `LOSSLESS=TRUE` in place of the PNG tiles, as
the GeoPackage driver writes lossy WebP only) and an RGBA pyramid with missing tiles. Size,
bands, geotransform, overview sizes, nodata and every sample of the whole raster, a window across
partial tiles, each overview and a nearest read decimated by 8 are identical to GDAL's. Lossy
JPEG and WebP tiles are decoded by each reader's own decoder; they are identical on these
fixtures, which is not a claim that the decoders agree on every stream. Native tests count the
tiles a window decodes and check that a table without an index on its tile keys finds the same
tiles, and fetch a tile pyramid served from a loopback server by range requests: a window, an
overview, a whole level and `info` equal the file on disk's, in a few requests that fetch part
of the file (`remote_tile_pyramids_are_read_by_range`):

```sh
cargo test -p terrio --lib drivers::gpkg::tests
python scripts/conformance.py ../terrio-data --only gpkg-tiles --strict
```

### PNG and JPEG reads

The `png-jpeg-reads` conformance suite (`scripts/compare_png_jpeg_with_gdal.py`) compares
terrio's lazy PNG and JPEG reads with GDAL's, with a tolerance of 0. It needs `osgeo`, NumPy and
the terrio Python bindings, but no downloaded data: GDAL writes its inputs in a temporary
directory.

- JPEG: baseline and progressive (`PROGRESSIVE=ON`) grayscale and 4:2:0 files of 1031 x 773,
  255 x 255, 256 x 255 and 254 x 256 (around the size where the first DCT-scaled overview
  appears), and 4:2:0 strips of 1024 x 1, 1024 x 2, 1024 x 3, 1 x 1024, 2 x 1024, 3 x 1024 and
  5 x 1024. GDAL writes only 4:2:0 and no restart interval, so 4:2:2, 4:4:0, 4:4:4 and
  restart-interval files are committed `cjpeg` output in `crates/terrio/tests/data/jpeg_sampling`
  (its README reproduces them byte for byte).
- Progressive smoothing: GDAL's progressive files with whole scans removed by the script (DC only,
  an unrefined DC, unrefined AC, omitted luma AC 6-63, omitted chroma AC), on 4:2:0 sizes whose
  luma block-row count is odd (40 x 17, 37 x 40, 299 x 105, 1031 x 773), plus the two `jpegtran`
  fixtures of `crates/terrio/tests/data/progressive_smoothing`. The comparison fails on a libjpeg
  warning, so these remain valid progressions. libjpeg-turbo smooths these color files, and
  `djpeg -nosmooth` output differs from them. On the grayscale files with removed scans,
  libjpeg-turbo's output equals `djpeg -nosmooth`; terrio's equals GDAL's.
- Restart resynchronization: the two restart-interval `cjpeg` files with an interval cut short
  by the following `SOS`, `DHT` or `EOI` (halfway or at its marker) or a restart marker
  renumbered two ahead, one behind or four ahead (`corrupt_restart`), and the 64 x 48 fixtures of
  `crates/terrio/tests/data/jpeg_restart_resync` made the same way. libjpeg warns ("Corrupt JPEG
  data") and resynchronizes as `jpeg_resync_to_restart` decides; the comparison requires that
  warning on these files only. `restart_resync_matches_libjpeg` checks the fixtures against
  libjpeg-turbo 3.2.1 `djpeg` output in `cargo test`.
- PNG: 1, 2, 4, 8 and 16-bit grayscale (8 and 16-bit also with a `tRNS` nodata value), 8 and
  16-bit gray+alpha, RGB and RGBA, 8 and 4-bit palettes with `tRNS` alpha, and an Adam7 RGB file
  the script writes itself, as GDAL does not write interlaced PNGs.
- Sidecars: a PNG with GDAL's `.ovr`, `.msk` and `.msk.ovr`, and a JPEG with an `.ovr`, whose
  levels replace the DCT-scaled ones.

Each file is compared on size, bands, data type, overview sizes, nodata, color table, file set
(`dataset_files` against `GetFileList()`, as sets), whether terrio reads it lazily (every file but
the Adam7 PNG), every band's mask, and every sample of the whole raster, a window read forward
and another backward on the same open raster, a single-band window, every overview
(`GetOverview(i)`) and a window of the first. With GDAL 3.12.1 (libjpeg-turbo 3.1.2, libpng
1.6.54) all 104 files are identical. The file set's order is not compared; `tests/file_list.rs`
and `tests/external_overviews.rs` pin GDAL's order.

```sh
python scripts/compare_png_jpeg_with_gdal.py
python scripts/conformance.py ../terrio-data --only png-jpeg-reads --strict
```

### GeoPackage feature pages

The `gpkg-paging` conformance suite compares the real `countries.gpkg` with GDAL
through Python path/byte inputs and a CLI conversion limit. FIDs and order,
attributes, geometry WKB, fields and CRS are exact for full, head, middle, tail,
empty and spatially filtered pages. CLI output-writer FID policy is outside this
comparison. Local validation uses GDAL 3.13.3.

Native tests cover layer selection, original row ordinals, primary keys with gaps,
UTF-16 text, overflow records, zero limits, and spatial matching with/without an
R-tree. A malformed record outside a requested Python page is not decoded; a
selected malformed record remains an error. A real-data test counts row decodes
at the SQLite traversal boundary rather than inferring them from returned features.
That external-data test is explicitly ignored unless requested; the synthetic
SQLite page test asserts decoder-call counts in every ordinary CI run. The spatial
page regression also asserts that only returned rows materialize their attributes,
both without an index and with deliberately loose R-tree boxes that include null
and nonmatching geometries. Borrowed geometry projection checks blob offsets
without decoding neighboring fields, including UTF-16 databases:

```sh
cargo test -p terrio --lib drivers::sqlite::tests
cargo test -p terrio --lib drivers::vector::gpkg_read::tests
TERRIO_GPKG_PAGING_DATA=../terrio-data/countries.gpkg \
  cargo test -p terrio --lib real_feature_pages_decode_only_requested_rows -- --ignored --nocapture
pytest python/tests/test_pyogrio_feature_range.py
python scripts/conformance.py ../terrio-data --only gpkg-paging --strict
```

The measured 176-feature countries table decodes three rows for an unfiltered three-feature
page after skipping 88, versus 176 for a full traversal. Metadata reads are outside
that feature-row count. Skipping visits leaf headers to count records without
decoding their payloads or reading their overflow chains. Spatial filters instead
read candidate geometry blobs and count matching geometries before materializing
the selected records' attributes. Candidate payloads can still read overflow pages;
this is not a geometry-only I/O guarantee. Byte and HTTP inputs
still obtain the SQLite snapshot; paging bounds decoding rather than input transfer.

The native ranged visitor decodes serially; unpaged full reads use the parallel
decoder. To measure the index-free trade-off, `vector_read_profile` was built
against both base commit `649d64cd` and the paging implementation. A GDAL 3.13.3
fixture contained 200,000 EPSG:3857 points at `(i, 0)`, with name/category text and
a floating value, and `SPATIAL_INDEX=NO`. Five alternating fresh-process runs
followed one warm-up per binary, with `RAYON_NUM_THREADS=4` and warm file caches.
Each requested one skipped match and three returned features; FIDs agreed exactly.

| Bounding-box matches | Before median (ms) | After median (ms) | Before peak RSS (MiB) | After peak RSS (MiB) |
|---|---:|---:|---:|---:|
| Early, x=0.5..1000 | 94.44 | 4.16 | 149.39 | 25.52 |
| Near the end, x=199990.5..200000 | 95.53 | 16.26 | 148.38 | 38.43 |

The late filter scans almost the whole layer before finding its result. These
point-workload measurements show the cost of that path alongside early stopping;
they are not throughput guarantees for other geometry or attribute workloads.
The example reports elapsed milliseconds, returned FIDs and Linux peak RSS:

```sh
cargo build --release -p terrio --example vector_read_profile
RAYON_NUM_THREADS=4 target/release/examples/vector_read_profile FILE.gpkg 1 3 0.5 -1 1000 1
RAYON_NUM_THREADS=4 target/release/examples/vector_read_profile FILE.gpkg 1 3 199990.5 -1 200000 1
```

### GeoPackage text encodings

`cargo test -p terrio --test merged sqlite_encodings::` reads the small SQLite-generated
snapshots in `crates/terrio/tests/data/sqlite_encodings`; it needs no Python
executable. The directory contains the generator and SHA-256 manifest for
regeneration. Tests cover non-ASCII schema names, UTF-8/UTF-16LE/UTF-16BE,
whole and R-tree-filtered eager/streamed reads, and malformed records. Unit tests
also exercise `IndexedLayer` and malformed R-tree child records.

The Rust vector/raster display readers return Unicode strings and replace invalid
text with U+FFFD, retaining the previous UTF-8 replacement policy and applying it
to UTF-16. This is not raw-byte text preservation or a guarantee about SQLite's
conversion of invalid text. Malformed CRS, geometry-column, layer-count and extent records propagate
errors instead of being treated as absent metadata. Genuinely absent optional
tables retain their fallback. This includes the optional raster metadata,
metadata-reference and per-tile ancillary tables. Metadata tables are decoded
whole: one malformed record can therefore fail an open even when it belongs to
an unrelated layer.

Validation decoding stays strict. Stored-row rewrite decoding is **now strict**:
rewriting a UTF-8 database with invalid text or malformed records fails rather
than silently re-encoding replacement text. Display reads remain lossy for
invalid Unicode. Record payload bytes not described by the header are rejected;
host sqlite3 3.54.0 rejects the tested surplus-byte records too.

Header encodings use SQLite's low two bits, with zero meaning UTF-8, consistently
across reads, inspection, validation expression evaluation and compaction.
Regression tests cover high-bit aliases and preserve UTF-16 rewrite refusal.

These error assertions cover the Rust decoders. With the `gdal` feature, public
eager opens may fall back to GDAL after a Rust error; the fallback keeps GDAL's
admission behavior. Native eager rejection is checked directly in unit tests,
and streamed GPKG reads continue to use the Rust reader in that build.

## NetCDF and HDF5 reader compatibility

The direct `netcdf-reader` and `hdf5-reader` dependencies share storage types and must use
compatible release lines. The optional, default-enabled HEC-RAS engine owns a separate reader
and may retain an older release. Check actual reads both with the default features and without
HEC-RAS:

```sh
cargo test -p terrio --lib multidim::netcdf
cargo test -p terrio --test hdf_readers
cargo test -p terrio --no-default-features --features netcdf-hdf5 --test hdf_readers
cargo test -p terrio --no-default-features --features hecras --test hdf_readers
```

The NetCDF regressions pass counted storage into `NcFile`, verify exact selected values and
check that a window reads only a fraction of the array bytes. The `hdf_readers` integration tests
check NetCDF raster values against the frozen GDAL 3.12.1-compatible expectations, selected
byte-backed arrays, HDF5 subdatasets and engine vector reads alongside direct raster reads.
Their dedicated CI target avoids unrelated full-feature unit-test modules in minimal builds.
`cargo hack check --each-feature` also checks isolated library feature builds. The real-file
HEC-RAS comparison remains `scripts/compare_hecras_with_h5py.py` on HEC-RAS 7.0.1 files.

## HDF5 resource limits

HDF5 allocation regressions run with `cargo test -p terrio --lib drivers::hdf5::tests`.
They refuse fill-only datasets and oversized scalar HDF-EOS5 text before reading their values,
through path and byte inputs, and check arithmetic overflow without allocating.
`crates/terrio/tests/data/hdf5_fill_only.h5` is a generated 1,400-byte file with no allocated
chunks. Recreate it with h5py by creating `grid` with `shape=(2**20, 2**20)`, `dtype="f8"`,
`chunks=(16, 16)` and `fillvalue=-9999`, without assigning any values. Its declared decoded
size is 8 TiB. These are resource-limit checks, independent of GDAL's allocation policy.
On 32-bit hosts, including wasm32, the 8 TiB fixture is refused by the address-space check
before the fallback budget runs. On 64-bit hosts without memory discovery, the 512 MiB
combined pixel-buffer budget refuses it. A host with a discovered limit permitting the
fixture checks its declared-size arithmetic without attempting the read. Synthetic budget
tests cover combined allocations, overflow and the fallback independently of the host's memory.
Scalar-text checks require filesystem support. A separate public WASM check used a 1,400-byte
fill-only file declaring 300 MiB of raw Float64 pixels: its 600 MiB combined raw/decoded
buffers were refused by the 512 MiB fallback budget, below the wasm32 address-space bound.

## HDF5 whole reads of non-chunked datasets

A whole non-chunked HDF5 dataset of a host-order type is read straight into its pixels. The unit
tests in `drivers::hdf5::tests` check that read against the whole read, with
`crates/terrio/tests/data/hdf5_layouts.h5` (5 KB, written with h5py 3.16) for the layouts that
reach it, and the `netcdf_hdf5_windows` integration test counts the buffers it allocates. Recreate
the file with h5py. `vals = (np.arange(24).reshape(2, 3, 4) * 3 - 20)`. `written_f4` and
`written_i2` are contiguous datasets of `vals` in the root group (`<f4` with `fillvalue=7.5`, and
`<i2` without a fill value). `fill_f4`
(shape `(2, 3, 4)`, `<f4`, `fillvalue=7.5`) and `fill_i2` (shape `(3, 4)`, `<i2`,
`fillvalue=-3`) are created without assigning values. `compact_f4` and `compact_i2` are `vals` in
a compact layout: `dcpl = h5py.h5p.create(h5py.h5p.DATASET_CREATE)`, `dcpl.set_layout(h5py.h5d.COMPACT)`,
`h5py.h5d.create(f.id, name, h5py.h5t.py_create(dtype), h5py.h5s.create_simple((2, 3, 4)), dcpl)`,
then assign `vals`. Big-endian and chunked datasets come from `hdf5_big_endian.h5` and
`hdf5_user_block.h5`.

## Rasterize background initialization

The `vector-ops` conformance suite includes 21 Natural Earth country comparisons for
nodata backgrounds, explicit zero initialization, multiple bands, additive burns and NaN,
with Int16, Float32 and Byte outputs. Run those cases alone with:

```sh
python scripts/compare_vector_ops_with_gdal.py ../terrio-data --only rasterize-nodata
```

Pixel values (NaNs equal), validity masks and types are exact; CRSs are equivalent and
geotransforms agree within 1e-12 source units. GeoTIFF is the GDAL pixel reference for COG
outputs because `gdal_rasterize` cannot create COGs directly. ENVI cases are labelled
`GTiff oracle`: GDAL converts the GeoTIFF rasterization to ENVI before comparison.
This checks Terrio's consistent background policy rather than GDAL's driver-dependent
ENVI initialization.

## Polar area footprints

`python -m pytest python/tests/test_warp_polar_area_footprints.py` checks all eight
non-sum area methods around EPSG:3031 and EPSG:3413 pole corners under both grid
policies. An analytic longitude-only field bounds the possible values and tests
mirror symmetry to absolute tolerance 1e-9. Off the singular corner, averages must agree with independently
computed `sum(field) / sum(valid)` to absolute tolerance 1e-10, including nodata.
The native `angular_pole_polygon_shares_match_independent_clipping` test compares
polygon-cell overlap against a separate clipping implementation to 1e-12, including
fractional ownership clips and reversed orientation. A loopback TIFF test verifies
partial range requests transfer less than the file while preserving pixel values.

The reference comparison used GDAL 3.12.1. On the issue's one-degree cosine field,
GDAL's EPSG:3031 southeast pole pixel averages +30.01092478 and its maximum is
+99.99619231, although that sector contains negative values. Its EPSG:3413
northwest pole pixel similarly includes positive field values. Terrio's
polygonal area policy intentionally differs here; these checks do not claim
pixel-identical GDAL output or exact curved-edge integration.

## Exact sum footprints

A reprojected `sum` uses quadrilaterals of exactly transformed output-pixel corners,
including their extrema in source-window bounds. This deliberately differs from GDAL
3.13.3's area kernel, even with `-et 0`: pixel equality is not a conformance claim for
this case. Existing `sum-overviews` comparisons still cover same-CRS controlled sums
and total tolerances for reprojected default grids.

A local GDAL 3.13.3 comparison used the 400 × 400 crop at source offset (1000, 1000)
of `USGS_1_n40w106.tif`, warped to EPSG:3857 on GDAL's 256 × 256 suggested grid, in
Float64 with full-resolution source pixels. At thresholds 0, 0.125 and 4, both totals
were exactly 526094763.3955078; maximum absolute per-pixel differences from GDAL were
0.003154 or less. Terrio's pixels were identical across those thresholds. This
single terrain crop does not establish a universal error bound against GDAL.

The curved-grid regression independently integrates the transformed tile outline,
and exercises `terrio.warp`, `WarpedVRT` and `reproject`. The polar source-window
regression covers extrema between sampled edge points: the prior window missed 68
exact corners, by up to about 39 source pixels. RPC/DEM chunk comparisons retain
complete 513-point batches; a bounded 64-entry cache reuses them across nearby
chunks and regions (about 560 KiB of sample storage per transformer). Cache eviction
only changes recomputation, never batch membership or pixels.

Indicative local single-thread timings (optimized bindings, one warmup and medians of
seven reads) for that synthetic 400 × 400 UTM source into a 256 × 256 Web Mercator
tile were 26.7 ms with exact corners/bounds versus 5.3 ms before at threshold 0.125;
at threshold 0, 26.4 versus 15.8 ms. A separate RPC/DEM probe using the Rust RPC
regression's 100 × 100 image and 300 × 260 DEM, median of five reads after warmup,
took 11.7 versus 7.5 ms at threshold 0.125, and 11.7 versus 11.7 ms at threshold 0.
These small local probes are not throughput guarantees; source-window corner scans
also add transformation work during chunk planning. The machine was not reserved.

The real fixed-grid crop is registered in `scripts/compare_warp_sum_overviews.py`
and the `sum-overviews` conformance suite, with the sum kernel's suggested grid
(rather than the nearest-neighbour grid, which can crop an edge). Run:

```sh
python scripts/conformance.py ../terrio-data --only sum-overviews --strict
```

A GDAL 3.13.3 run with the optimized CLI passed all 38 cases: 27 identical and 11
within their documented tolerances. The fixed-grid cases check size, type, nodata,
CRS, geotransform, masks, totals and bitwise threshold independence; they record
rather than require equality of pixels against GDAL.

A single-thread optimized Rust `warp` probe on the same 400 × 400 synthetic UTM
source, with the tile footprint rendered at 1024 × 1024, measured recursive
planning under smaller `memory_limit` values. Medians of three runs after warmup
were 0.398 s at 1 GB, 1.089 s at 1 MB, 2.297 s at 64 KB and 3.167 s at 4 KB.
Every run totaled 97275019.84721899. Thus many small chunks have a substantial
planning cost; the bounded RPC cache does not eliminate repeated pointwise corner
transforms. These are observations, not an invariant timing bound.

Bounds planning scans at most 512 corners at a time, including the final endpoint,
with roughly 17 KiB of coordinate/validity scratch rather than allocating an entire
output-width row before memory-limit splitting. The polar regression starts off a
global batch boundary and spans several batches; RPC batch membership stays global.

## Shapefile projection decoding warnings

`python/tests/test_native_warning_locations.py` runs late `__del__`, `atexit` and
`weakref.finalize` callbacks in child interpreters. A successful native read that
records a warning must still return its dataset when shutdown disables imports,
with default or ignored warnings. Existing caller-location, module-filter and
warnings-as-errors checks retain the normal warning policy outside teardown.

`python/tests/test_pyogrio_prj.py` checks invalid Latin-1 and UTF-16 sidecars through
whole, range, stream, ZIP path and ZIP byte reads. Reads retain their geometries
and attributes, leave the CRS absent, and issue one warning naming the sidecar
and the decoding reason. CLI inspection and conversion report the same warning.
Existing tests keep valid UTF-8 (including a BOM), empty and missing sidecars
unchanged. A present sidecar that cannot be read is diagnosed separately.

The Node test uses tiny GDAL 3.13.3-authored geometry fixtures under
`crates/terrio/tests/data/shapefile`, with deliberately non-UTF-8 projection bytes.
These check native warning policy, not equality to GDAL's metadata encoding policy.
A projection member with a deliberately wrong CRC checks the WASM memory codec's
read-error diagnostic; native extraction retains its fatal checksum refusal.
A separate native memory-codec regression keeps sidecar budget refusals terminal.

## JPEG 2000 channel roles

`python/tests/test_jp2_color_roles.py` checks UInt8/UInt16 path and MemoryFile writes,
independent GDAL reads, exact masks and a GDAL-authored BGR/ARGB reader regression.
It also checks inferred and alias drivers and absence of invented GeoJP2 transforms.
Encoded CDEF/COD checks cover channel associations and RGB component transforms;
small RGB subsets remain grayscale and duplicate RGB associations are rejected.
A GDAL-authored BGRA fixture checks stored 8/8/8/1-bit component precisions, alpha
promotion and masks. The native test checks full and selected-window component order.
Two Gray components with luminance in either component retain their CDEF association
through updates and `rio.shutil.copy` (including the alias driver); an explicit color-role
assignment still selects new associations. Inherited multispectral roles pin the disabled
multiple-component transform. Source-affine tests check rotated and south-up grids
through both file and byte exports. Unreferenced sources remain without a transform;
CRS-only sources retain their existing unit-pixel grid, as specified in #714.

The `jp2-colors` conformance suite writes real Landsat subsets through Python
paths/bytes, CLI and Node/WASM when its package is available. GDAL independently
checks exact values, types, masks, roles and either absence of georeferencing or exact
rotated/south-up affine grids with EPSG:32633; this does
not claim compressed-byte identity with GDAL's encoder. Copies of real two-component
subsets also check stored luminance associations through both path and open-reader
inputs and the JP2 alias driver. Run with GDAL 3.13.3:

```sh
python scripts/conformance.py ../terrio-data --only jp2-colors --strict
```

## Categorical Deflate output

Run `python scripts/conformance.py ../data --only deflate --strict` with current
Python bindings and GDAL. The five issue #712 patterns check the exact decoded
samples, mask, Byte type, nodata, affine and CRS through GDAL (locally validated
with GDAL 3.13.3). Three repeating-class TIFFs have an 8,500-byte ceiling; this
catches the previous 12–20 KiB outputs without asserting compressed-byte equality.
An available `esa_worldcover_colormap.tif` contributes a real-data crop, whose
pixel and georeferencing preservation is checked without a compression-ratio
promise. Palette preservation is outside this encoder comparison.

The native codec tests retain the original libdeflate byte goldens and add size
bounds for repeating rows, odd row widths and 32 KiB window crossings. Python
checks the default GTiff and COG writers; Node checks the WASM TIFF writer.
CPU timing is a measurement, not a CI threshold: compare repeated optimized
encodes on the same inputs. On a local 512-square tile benchmark, the new search
reduced squares from 4,870 to 1,220 compressed bytes and about 0.93 to 0.45 ms CPU;
a WorldCover tile stayed at 27,597 bytes and took about 2.62 versus 3.47 ms.
A half-zero/half-noise UInt16 control grew 72 bytes out of about 265 KiB. These
measurements describe the size/CPU tradeoff and are not universal speed claims.

## GeoPackage raster allocation checks

Run `cargo test -p terrio --lib drivers::gpkg::tests` and
`python -m pytest python/tests/test_gpkg_raster_limits.py`. Header-valid RGB TIFF,
RGB PNG and indexed PNG tiles with corrupt pixels must be refused by configured
band/byte limits before pixel decoding. The controls retain the decoder error
without those limits. Heterogeneous coverage tiles retain the first tile's returned
band count, while allocation checks account for the channels actually decoded.

Linux child processes constrain the usable-memory policy to 128 MiB: a 5000-square
Float32 result fits that policy, but its Float64 working grid does not. Tile and empty
table cases must return a resource error, while 1536-square controls preserve values.
A tiny destination also refuses a large TIFF tile's simultaneous Float32/Float64
buffers before decoding. These are allocation-policy checks, not process-memory caps.

GDAL 3.13.3 writes the Python coverage fixture. Its exact logical limits preserve
pixels, types, masks and nodata; the native API also checks its geotransform and CRS.
The Node suite checks Byte, UInt16, Int16 and Float32 GeoPackage byte round trips
at their exact limits and refuses one byte less. The registered raster round-trip
comparison can be focused with `python scripts/raster_roundtrip.py GPKG -v`.

## Resized UInt16-alpha allocation checks

`cargo test -p terrio --test declared_size resized_alpha_checks_the_source_and_conversion_together`
uses separate TIFF planes whose individual decoded strips fit a Linux child process's
32 MiB usable-memory policy. A 512-square mask must refuse its nearly 4096-square
UInt16 source and simultaneous Byte conversion before allocating the large source window.
Nearest, bilinear and average controls retain small-window values and Byte-alpha reads.
A two-window control allows the first conversion, then refuses the second peak while
the previously produced Byte output remains live.

`python -m pytest python/tests/test_resource_limits.py -k resized_alpha_source_memory`
checks the native Python mask API with GDAL 3.13.3-authored opaque UInt16 alpha strips.
The small-window mask matches GDAL before the large read is refused. This targets the
native path that converts source samples before resizing; the rio alpha fallback has
its own resampling/conversion path.

## Fallback header refusals

`fallback_pcraster_is_checked_before_whole_file_detection` in the `declared_size` suite
opens a complete PCRaster file with an unknown suffix at its exact logical limit and checks
pixels and geotransform. A one-byte limit must refuse it without a file-sized allocation
during format detection. The fallback's bounded signature check precedes its whole-file CSF
detector, including when the name is neither `.asc` nor `.txt`.

Default-feature native and fallback Esri/GRASS controls reject malformed UTF-8 headers and pixels with
limits unset, below the valid declaration and at its exact maximum sample size. An injected
header I/O error also remains an error in the unchanged fallback codec; partial preflight
does not make it a successful raster read. The existing valid-header/invalid-pixel control
retains the earlier declaration refusal.

The Python GeoPackage raster-limit suite includes a GDAL-authored mixed raster/vector file.
A complete check counts both before a limit is set. Under a raster refusal, raster-first
rendering and complete checking fail, while vector opens, loaded-vector rendering and
layer-selected vector clip templates retain the single polygon and its attribute.

The malformed ASCII preflight regression requires native codec rejection in default
builds. With the optional GDAL backend, successful fallback reads are compared with
a direct GDAL read for values, sample type, dimensions, georeferencing and nodata;
GDAL 3.13.3 can interpret an invalid pixel token as zero. A one-byte declaration
budget still refuses every such accepted fallback before decoding.


Known native Esri header keys without a value are ignored during preflight just as
in the native reader. The declaration regression checks bare `ncols`, `nrows` and
`nodata_value` lines, preserving valid Int32 pixels at the exact bound while a
one-byte bound refuses before allocating a 16 MiB encoded text row. HDF5/netCDF
component-band counts use checked arithmetic before declaration checks; a shared
boundary regression refuses complex-count overflow even with limits unset.

## Shapefile host memory reuse

`cargo test -p terrio --lib dbf_record_storage_is_built_on_the_calling_thread`
checks on glibc Linux that live DBF record vectors and their text/date values are constructed on
the calling thread, retaining deleted physical slots. The test failed with the
previous pool decoder. The existing `shapefile-deleted` conformance suite compares
physical FIDs, attributes/nulls and WKB against GDAL 3.13.3, including streamed reads
and paging with and without SHX.

On Linux/glibc, profile the read/drop/next-allocation workflow with:

```sh
cargo build --release -p terrio --example vector_memory_reuse
RAYON_NUM_THREADS=16 target/release/examples/vector_memory_reuse points.shp
```

The thread count fixes the old decoder's pool size for a before/after comparison;
the new glibc DBF path does not use the pool. Other native platforms retain parallel
DBF decoding, and WebAssembly retains its existing serial path.

The example reads through the library, drops the dataset, then retains 768 written
256-KiB buffers (192 MiB). It reports elapsed read time and Linux peak RSS before
and after each step; RSS is null on platforms without `/proc/self/status`.
Run each measurement in a fresh process. Compare default allocator settings with
`MALLOC_ARENA_MAX=1` and `MALLOC_MMAP_THRESHOLD_=4194304` as separate controls.
These variables change the whole host process and are not required by the reader.

The Python reproduction from [#729](https://github.com/opengeos/terrio/issues/729)
uses `terrio.open_vector`, `del dataset`, then 768 `bytearray(256 * 1024)` allocations.
A local Linux/glibc measurement used optimized bindings, 16 Rayon threads and three
fresh processes per case. GDAL 3.13.3 wrote the issue's six-field data shapes:
200,000 points and 80,000 rectangular polygons, with text, integer and real fields.
The table shows medians of peak RSS growth above the post-import baseline:

| Data | Decoder | Read peak growth | Peak growth after next 192 MiB | Read time |
| --- | --- | ---: | ---: | ---: |
| Points | Previous worker allocation | 180.7 MiB | 268.9 MiB | 62.5 ms |
| Points | Calling-thread allocation | 188.5 MiB | 215.1 MiB | 154.5 ms |
| Polygons | Previous worker allocation | 108.7 MiB | 230.2 MiB | 59.5 ms |
| Polygons | Calling-thread allocation | 118.5 MiB | 215.8 MiB | 94.9 ms |

The new default result approaches the single-arena control (212.8 MiB for points,
214.3 MiB for polygons). On this host the fixed-mmap control also reduced the old
decoder's final peak (208.0/208.1 MiB), unlike the original issue's measurement.
Allocator behavior varies by host and workload. This change improves reuse after
freeing records. The read's own peak increases by about 8 MiB for points and 10 MiB
for polygons in these runs, while the later peak drops by about 54 and 14 MiB.
There is no fixed RSS bound.
Serial DBF decoding trades parallel parsing throughput for allocation ownership.
RSS thresholds are deliberately not CI assertions; the calling-thread regression
and GDAL comparisons provide deterministic checks.

## Empty warp regions

`python/tests/test_region_warp_empty.py` checks zero-width, zero-height and
fully empty `RegionWarp` destinations across seven resamplers, both grid policies,
and one or two bands. Source planning returns an empty window. Warping returns
typed empty data and validity before source-window validation or row kernels,
even when a caller supplies a nonempty source window. The raster-backed private
`_warp_from` path skips source borrowing and reading for empty regions too.
Python preserves the
configured band axis in `(bands, height, width)` output arrays. The Rust regression
`empty_regions_return_typed_empty_outputs_even_with_nonempty_source_windows`
checks the public API directly. These are API invariants, not GDAL comparisons.

## TIFF LZW long matches

The private writer encoder finds a string of eight bytes or more from its first eight bytes in a
1024-entry table, then compares the match with the input a word at a time. A string that matches
only in part leads to its longest matching prefix through each code's parent. Every prefix of a
stored string is stored, so the code reached is the one the byte-by-byte search reaches: the jump
inserts nothing and emits nothing, and code assignment, width changes, clears, packing and EOI do
not depend on it. Its tables are reset per chunk and per dictionary clear (by an epoch number), and
are never shared between workers. `docs/lzw-encoder.md` describes the encoder's three tables and
`docs/tiff-lzw-long-match.md` the jump.

`cargo test -p terrio --lib tiff_lzw` compares every encode with weezl 0.2.1's bytes, including
mixed runs and copies, adversarial prefixes, the omitted seventeenth successor, the collision budget
and its fallback, and the wrap of the epoch number (`epoch_wraparound_clears_tables_and_matches_weezl`),
alongside the existing differential/property and writer golden suites.

## STAC mosaic band metadata

`python scripts/conformance.py . --only stac-metadata --terrio target/debug/terrio`
compares local two-band STAC 1.0 and 1.1 catalogs with the installed GDAL STACIT
driver. It checks descriptions, colour interpretations, shared metadata values,
pixels, data types, nodata, scale, offset and georeferencing. Additional raster
metadata and the warning for an unplaced asset are checked against the declared
STAC values. Raster scale and offset remain metadata items rather than applied
pixel transforms. Unset TIFF scale/offset and GDAL's explicit identity values
1/0 are treated as equivalent. The comparison uses generated local files and no network.

`cargo test -p terrio --lib stac::` covers missing projection-extension declarations,
invalid transforms, collection/asset/CRS filters, null band members and the
unprefixed STAC 1.1 `statistics` field.

## Native CPU thread caps

The native CPU-cap regression, filtered with `cpu_interleaved_reads_include_copy_workers`,
checks 12-band pixel-interleaved windows with caps of 1, 2 and 16, concurrent readers,
and reads after fork. Decoder and band-copy workers share the cap, counting the caller.
Pending-fork and occupied-pool controls check serial fallback and copy completion without
waiting for the CPU pool.


## Incremental NetCDF-4 writes

`cargo test -p terrio --test netcdf_incremental` exercises metadata-only declarations,
compressed out-of-order/overlapping windows, cross-chunk and partial edges, skipped typed fill,
scalar CRS, repeated dimensions, inherited dimension identity, exact signed Int64 values above
2^53, numeric attribute widths, empty/nonempty append and two update reopens. The prior byte
encoder supplies version-1 chunk B-tree input. Batch/window validation failures preserve extents
and values, dropped creations remain unpublished, and a concurrently created destination is
never replaced. Model-only two-dimensional and scalar auxiliary coordinates survive native
creation, streamed snapshots, byte reopening and Zarr exports. Group-shadowed conflicting
declarations, unresolved model references and mismatched `_FillValue` types are refused before
creating output; compatible explicit coordinate attributes retain their text. Declared empty
arrays and zero-count views refuse reads, while backed empty views succeed. Unix permission
checks compare streamed and compound-buffered output with ordinary file creation under inherited
permissions and child-process umasks 022, 027, 077, 0200 and 0700, and check private staging cleanup.
`cargo test -p terrio-cli --test multidim` covers schema/window/append commands
and MCP discovery/write annotations. Python checks the same APIs, dtype mismatches, inconsistent
record counts, fill, exact integers and byte-order normalization with
`python -m pytest python/tests/test_netcdf_incremental.py python/tests/test_multidim.py`.
`cargo test -p terrio --lib writers_refuse_remote_outputs` writes snapshots (`.nc`, `.zarr`), an
incremental netCDF file, an XYZ file, a dataset index, tile directories (through `DirectorySink`
and both `to_directory` functions, with options their plans refuse), a partitioned dataset, VRT
files (through `warp_to_path`, `VrtDataset::write`, `VrtCopySpec::write` and `PansharpenVrt::write`)
and an RPF table of contents to remote and virtual locations (`s3://`, `gs://`, `az://`, `https://`
and `/vsis3/` names, most with a signed query or a password, archive members and byte ranges such as
`out.zip!store.zarr`, `/vsizip/` and `/vsisubfile/`, and `s3://` and `az://` names whose bucket or
account is not valid, which `Location::parse` reads as local paths): each writer refuses its
non-local output before creating anything, naming it without its credentials, and no `s3:`, `gs:`,
`az:` or `https:` directory appears in the working directory. `write_raster` refuses such an `s3://`
name too, a Zarr store at a `gs://`, `https://` or signed S3 name (those at S3 and Azure names are
written, see below), a scheme terrio does not read (`ftp://`) still names a local path, and local
outputs named as an archive (`parts.zip`, `out.zip`) are still written. `rpftoc::create` refuses
input directories named as locations too, before reading anything, and names them without their
userinfo. `python -m pytest python/tests/test_vrt.py -k "named_as_a_location or remote_sources_and_cutlines"`
writes `.vrt` files with `terrio.mosaic`, `terrio.warp`, `terrio.pansharpen`, `terrio.dem` and
`terrio.rio.shutil.copy` to an `s3://` name and `http://` names with a password (including
query-suffixed `.vrt` names and remote sources/cutlines), whose directories exist in the working
directory, with the S3 endpoint at a loopback server: each is refused and named without the
password, no file is written and the server receives no request.

`cargo test -p terrio --lib zarr::destination` writes Zarr stores to an S3 service in memory, over the
formats, codecs, shards, bands, georeferencing conventions and layouts, whole and by blocks: the
objects are the files of the local store, byte for byte, each sent once after one listing, the metadata
documents last, and the store reads back with the same pixels. It also checks an upload answered 503
(sent again) and 403 (the write fails, warns of the objects left, and the store does not open), a
chunk written again with nodata (deleted), and the refusals: a prefix that is not empty or not
listed. Overviews are written too, from the chunks sent: no metadata document is requested. No real S3
or Azure service is written to.

Existing multidimensional snapshot and NetCDF reader tests remain required: they cover native
numeric and compound attribute snapshots (the latter use the compatible buffered encoder),
classic CDF and explicit byte exports. Library WASM builds and existing Node multidimensional
read/byte-export tests confirm that the native filesystem dependency does not enter WASM.
Native oracle and resource-measurement evidence is recorded separately from these portable tests;
prevalidation does not qualify an I/O failure as atomic or a process interruption as recoverable.

The synthetic native comparison requires NumPy, h5py and netCDF4-python, with no downloaded
data or GDAL. Run `python scripts/compare_incremental_netcdf.py --terrio target/release/terrio --json`
or `python scripts/conformance.py . --only netcdf-incremental` with the intended binary selected.
It reads all three mask resolutions with both native libraries, checks actual HDF5 scale targets,
exact numeric types/attributes/fill/coordinates, overlapping edge windows and streamed copies,
and appends complete batches to empty and populated netCDF-C files across two reopens.
The rejected-only native update must preserve the complete original file bytes.
An auxiliary-coordinate case checks model-only two-dimensional lat/lon and scalar height,
group-shadowed parent references, compatible explicit aliases and native snapshot metadata
with both libraries. Contradictory associations and mismatched fill types must fail before creation.
The private source-window regression records logical reads of a 16 MiB array, for explicit and
inferred chunks. A separate 16 MiB NetCDF payload uses counted reader storage to bound both the
largest physical range and total transferred bytes during a native snapshot.

The counted snapshot fixture measured 25,189,718 encoded source bytes and 16,777,216 numeric
payload bytes. Copying requested 25,628,672 source bytes after metadata, with a largest physical
range of 32,768 bytes. These counts include chunk-index traffic and qualify the fixture's I/O;
they do not promise that index memory or I/O is constant for arbitrary files.

The same native script includes an explicitly synthetic IMERG-layout HDF5 group: `Grid/lat`,
`Grid/lon`, and `Grid/precipitation` in time/lon/lat storage order, Float32 `mm/hr`, typed -9999
fill and valid zero. It checks a selected read and streamed NetCDF copy against the native
libraries, and refuses updates to the raw anonymous-axis HDF input before mutation. This fixture
does not qualify an actual IMERG provider granule or regional acquisition/registration route.

An optimized Linux run declared a 16 GiB UInt8 array (`[64, 16384, 16384]`, chunks
`[1, 256, 256]`, DEFLATE level 1) and submitted 1 GiB through a reused 8 MiB buffer, writing
four frames in 512-row stripes with alternating zero/xorshift-generated samples. Peak RSS was
24,636 KiB (about 24.1 MiB), process runtime 23.2096 s, and finalized output 985,687,942 bytes.
The source was generated in memory, with no source-file I/O; the counted-storage copy above
measures read traffic separately. This is one shared-host measurement, with no cross-library
speed or compression comparison. Index memory remains dependent on the file's chunk layout.
