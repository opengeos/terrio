# Benchmark output parity

The [2 November recheck](benchmark-253-current.md) passed all eight public cases from
[#253](https://github.com/opengeos/terrio/issues/253). Pixels and masks had to match exactly.
The checks allowed small differences in affine transforms and compared CRSs by meaning.
The [raw investigation](benchmark-parity-results.json) records the original differences
against GDAL 3.13.3 at `9ed48c6` and the results after each fix.

## November 2026 recheck

The [recheck at `328c3cc2`](benchmark-253-current.md), Terrio 0.6.1 against
GDAL 3.13.3 / PROJ 9.9.0, included fresh timings, independent one/two-CPU
tuning and complete single-thread error measurements over 508,051,812 raster
samples. All eight cases also match at CPU counts one, two, four and twelve,
including each tool against its own single-thread output. The
[raw evidence](benchmark-253-current.json) records these checks separately from
historical measurements and retains their commands and scope.

All 26 `benchmark-metadata` and `benchmark-compat` cases passed on 2 November (terrio 0.6.1).
The macOS and Windows CI jobs also passed the native GCP, WebP and eight-layout
JPEG XL regressions. These public fixtures do not reproduce the five unavailable
vendor cases.

In the [30 December run](conformance.md#benchmark-compatibility-and-codec-roundtrips)
(terrio 0.16.1), the USGS COG differed from GDAL in the number of overviews for band 1.

## Corrections

- **GCP-only TIFF to COG:** preserve all 1,599 GCPs, their CRS and pixels without
  inventing an affine transform. Full, window, overview, streamed and byte reads
  retain GCPs; crops/resizes adjust pixel/line coordinates. Assigning an affine
  transform clears inherited GCPs. The real SRTM reproduction exercises the ICEYE
  failure pattern without claiming access to that vendor asset.
- **SRTM to Zarr:** retain `COLOR_INTERPRETATION` as a scalar for a single band
  and an array for multiple bands. All 10,523,085 pixels and masks already agreed;
  the missing Gray interpretation is corrected. TIFF, Zarr and lazy band selection
  preserve explicit color roles.
- **Four-tile VRT:** inherit selected source color interpretations. All 52,012,944
  base pixels and masks agreed. The reference command explicitly disables GDAL's
  synthetic virtual overviews (`VRT_VIRTUAL_OVERVIEWS=NO`) to compare the supported
  base-resolution mosaic; exact overview checks remain enabled.
- **Populated places to GeoPackage:** DBF numeric fields with declared width ten
  or more retain Integer64 columns, even when current values fit 32 bits. All
  7,342 features, field definitions, attributes and normalized geometries agree.
- **COG overview pyramid:** COG overviews recursively reduce rounded levels and
  truncate halved dimensions, as GDAL's COG driver does. Every USGS base/overview
  pixel agreed, including the final 451² level. An odd-sized real optical crop also
  had a complete, exact pyramid. Streamed writes do not retain the whole raster;
  one-row and uneven slabs produce byte-identical files.
- **Slope and hillshade:** explicit `--kernel-version 3.13` reproduces GDAL's
  Float32 terrain arithmetic for slope and standard hillshade, Horn and
  Zevenbergen–Thorne. CLI, Rust, Python (`kernel_version`) and JavaScript
  (`kernelVersion`) expose the option; default `3.12` preserves existing results.
  Both full 14412² benchmark outputs now agree exactly with GDAL 3.13.3, including
  all 207,648,100 common-valid pixels and their masks. The benchmark chooses the
  installed reference version explicitly. Platform transcendental/SIMD rounding
  can vary; these measurements establish fixture-specific exactness. On x86,
  reciprocal-square-root estimates can differ between Intel and AMD CPUs even
  after refinement; non-x86 builds use scalar square roots. Hillshade is therefore
  not guaranteed bit-reproducible across CPUs or architectures.
- **WebP options:** independently reproduced ignored lossless/quality settings.
  Native pure Rust encoding now honors `WEBP_LOSSLESS=YES` and `WEBP_LEVEL=0..100`
  for Byte RGB/RGBA, including WASM. Lossless output preserves transparent color
  samples; lossy RGBA stores alpha losslessly. Independent GDAL reads verify the
  sample layout, alpha and masks; different quality requests produce different
  decoded images. Lossy WebP is not claimed pixel-identical to a different encoder.
- **JPEG XL:** added native round trips and independent GDAL decoding for Byte
  and UInt16, one/three bands, strips and tiles. All eight Linux variants preserve
  every sample. The matching eight native round trips also pass on macOS and
  Windows in [platform CI](https://github.com/opengeos/terrio/actions/runs/40162521926)
  at `4aa9762`. No decoder defect was reproduced on these fixtures; the unavailable
  vendor commands remain unverified.

## Residual numerical differences

| Case | Before | After, GDAL 3.13.3 and PROJ 9.9.0 on glibc 2.44 |
|---|---|---|
| Bilinear USGS warp | 12,551,806 differing valid pixels; max 7.502197 m | Matching 3.13 kernel: zero of 12,777,305 pixels; masks identical |
| Counties to EPSG:5070 | 95 differing geometries; max 7.21775e-9 m | Zero differing geometries; every coordinate bit-identical |
| Slope | 95,360,773 differing valid pixels; max four ULPs | Zero differences with 3.13 profile |
| Hillshade | 1,675 differing valid pixels; max one Byte level | Zero differences with 3.13 profile |

Two causes accounted for the last warp and county differences:

- **C library functions:** PROJ calls the C library's `asinh` and `atanh`, whose
  results change between glibc releases. Terrio carried translations matching glibc
  2.39, which rounded differently from glibc 2.44. On linux-gnu it now calls the
  installed C library, so it rounds as a PROJ using that library does. The same
  binary can therefore give different last bits under different glibc releases. Other
  platforms keep Rust's `f64` functions, so these results are not claimed there.
- **Inverted pipelines:** GDAL's reverse transformation inverts the forward pipeline,
  so PROJ divides by the forward `unitconvert` factor; multiplying by the reciprocal
  rounds about a tenth of the degrees differently. The warper's reverse
  transformation now does the same. Web Mercator and WGS 84 are excepted both ways, as GDAL does not invert a pipeline
  for that pair.
  Other Terrio transformations are unchanged, as `ogr2ogr` runs a forward pipeline.

These results are fixture-specific. Other CRS pairs can retain last-bit differences:
a NAD83 to EPSG:5070 warp of the same DEM still has 11 of 15,160,628 pixels differing
by one Float32 ULP (0.000244140625 m). Existing warp conformance keeps its explicit
0.002 m tolerance; the two cases above are checked exactly by `benchmark-compat`.

Error statistics use common-valid finite samples; differing masks and nonfinite
samples are counted separately. Relative error divides by the absolute reference
value, with a machine-tiny floor. ULP distances use the stored floating type and
identify signed zeros. Complex differences retain both components. Reports encode
nonfinite measurements explicitly as strings so their JSON remains valid.

## Reproduce

Use matching GDAL CLI/Python installations and `PROJ_DATA`, and keep outputs
outside the repository:

```sh
python scripts/conformance.py ../terrio-data --only benchmark-metadata --strict
python scripts/conformance.py ../terrio-data --only benchmark-compat --strict
python scripts/diagnose_benchmark_outputs.py terrio.tif gdal.tif --output differences.json
python scripts/diagnose_benchmark_outputs.py terrio.gpkg gdal.gpkg --key FIPS
python -m unittest discover -s scripts/tests -v
```

`benchmark-metadata` checks five exact metadata/GCP/conversion cases, one of them a Zarr
store without georeferencing copied to a GeoTIFF without a geotransform.
`benchmark-compat` checks recursive DEM/optical COGs, versioned terrain, WebP
lossless/quality/alpha and eight JPEG XL layouts using independent GDAL reads.
See [testing](testing.md#benchmark-mismatch-regressions) for supported scope.

## Remaining external scope

The exact ICEYE, vendor elevation and optical assets/commands were unavailable.
Their reported failure patterns now have independent regressions, but those
particular assets cannot be certified. The native JPEG XL regressions pass on macOS and Windows, but the precise vendor
failure still requires its reproduction.

## Earlier rechecks

Two rechecks preceded the [November run](#november-2026-recheck). The first,
[a full timed rerun](benchmark-253-rerun.md), predates the warp and county corrections above: six
cases passed exact validation, and background load withheld every speed ratio. The second, on
`afc7539a` ([raw results](benchmark-253-recheck.json)), passed all eight cases' output checks, but
other jobs were running, so seven had no speed ratio. It also found two faults in the comparison
scripts, not in terrio:

- `benchmark.py` asked only GDAL for average COG overviews. Terrio's default became cubic,
  matching GDAL's, in #406, so the overview comparison failed. Both now request average,
  and every level agrees. With neither requesting it, both use cubic and also agree. The
  large-mosaic COG case uses the same command and was not rerun; it is not among the eight
  cases, and its earlier timing is one of the withdrawn large-file results.
- `compare_warp_policy_with_gdal.py` turned the network off only for Terrio. With
  `PROJ_NETWORK=ON`, GDAL fetched a Colorado datum grid for NAD83 to WGS 84, and 15 of the
  22 cases differed. The reference now runs with the network off, and all 22 are identical.
